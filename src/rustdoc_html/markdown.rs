use super::{ResolvedHtml, atomic_write, follow_redirect_with_html};
use crate::sections::{Section, SectionFilter};
use html_to_markdown_rs::visitor::{HtmlVisitor, NodeContext, VisitResult};
use html_to_markdown_rs::{
    CodeBlockStyle, ConversionOptions, HeadingStyle, WhitespaceMode, convert,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub(crate) struct PageMarkdown {
    pub(crate) markdown: PathBuf,
    pub(crate) content: String,
    pub(crate) filtered: bool,
    pub(crate) included_sections: Vec<Section>,
    pub(crate) omitted_sections: Vec<Section>,
}

fn collect_html_files(
    directory: &Path,
    crate_fresh: bool,
    out: &mut Vec<(u64, PathBuf)>,
) -> Result<(), String> {
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if file_type.is_dir() {
            collect_html_files(&path, crate_fresh, out)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "html")
        {
            let size = if crate_fresh {
                0
            } else {
                entry.metadata().map_or(0, |meta| meta.len())
            };
            out.push((size, path));
        }
    }
    Ok(())
}

pub(super) fn convert_crate(
    docs: &Path,
    directory: &Path,
    crate_fresh: bool,
) -> Result<(), String> {
    let mut files = Vec::new();
    collect_html_files(directory, crate_fresh, &mut files)?;
    if files.len() <= 1 {
        for (_, path) in files {
            write_markdown_impl(docs, &path, crate_fresh)?;
        }
        return Ok(());
    }
    if !crate_fresh {
        // Start largest pages first to minimize parallel straggler tail.
        files.sort_unstable_by_key(|left| std::cmp::Reverse(left.0));
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(files.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let first_error = Mutex::new(None::<String>);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((_, path)) = files.get(index) else {
                        break;
                    };
                    if let Err(error) = write_markdown_impl(docs, path, crate_fresh) {
                        failed.store(true, Ordering::Relaxed);
                        let mut slot = first_error.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        break;
                    }
                }
            });
        }
    });
    if let Some(error) = first_error.into_inner().unwrap() {
        return Err(error);
    }
    Ok(())
}

pub(super) fn rendered_code(html: &str) -> Option<String> {
    let visitor = Arc::new(Mutex::new(CodeLinks {
        raw_code: Some(String::new()),
        ..Default::default()
    }));
    convert(
        &format!("<pre><code>{html}</code></pre>"),
        ConversionOptions {
            whitespace_mode: WhitespaceMode::Strict,
            visitor: Some(visitor.clone()),
            ..Default::default()
        },
    )
    .ok()?;
    visitor.lock().ok()?.raw_code.take()
}

#[cfg(test)]
pub(crate) fn write_markdown(docs: &Path, page: &Path) -> Result<PathBuf, String> {
    write_markdown_impl(docs, page, false).map(|written| written.markdown)
}

struct WrittenMarkdown {
    markdown: PathBuf,
    content: Option<String>,
    html: Option<String>,
    redirect: bool,
}

fn markdown_is_fresh(page: &Path, markdown: &Path) -> bool {
    let (Ok(html), Ok(md)) = (fs::metadata(page), fs::metadata(markdown)) else {
        return false;
    };
    if !md.is_file() || md.len() == 0 {
        return false;
    }
    matches!((html.modified(), md.modified()), (Ok(html), Ok(md)) if md >= html)
}

fn write_markdown_impl(
    docs: &Path,
    page: &Path,
    crate_fresh: bool,
) -> Result<WrittenMarkdown, String> {
    let markdown = page.with_extension("md");
    if crate_fresh && markdown_is_fresh(page, &markdown) {
        return Ok(WrittenMarkdown {
            markdown,
            content: None,
            html: None,
            redirect: false,
        });
    }
    let (content, html, redirect) = match follow_redirect_with_html(docs, page)? {
        ResolvedHtml::Redirect(source) => {
            let relative = url::Url::from_file_path(&markdown)
                .ok()
                .zip(url::Url::from_file_path(source.with_extension("md")).ok())
                .and_then(|(base, target)| base.make_relative(&target))
                .ok_or_else(|| {
                    format!("cannot link {} to canonical Markdown", markdown.display())
                })?;
            let content = format!("[Open the canonical documentation](<{relative}>)\n");
            if fs::read_to_string(&markdown).is_ok_and(|saved| saved == content) {
                return Ok(WrittenMarkdown {
                    markdown,
                    content: Some(content),
                    html: None,
                    redirect: true,
                });
            }
            (content, None, true)
        }
        ResolvedHtml::Canonical(html) => {
            let content = markdown_content_from_html(page, &html)?;
            (content, Some(html), false)
        }
    };
    atomic_write(&markdown, |file| file.write_all(content.as_bytes()))
        .map_err(|error| format!("cannot write {}: {error}", markdown.display()))?;
    Ok(WrittenMarkdown {
        markdown,
        content: Some(content),
        html,
        redirect,
    })
}

pub(super) fn ensure_markdown_pages(
    docs: &Path,
    pages: &[PathBuf],
    crate_fresh: bool,
    filter: &SectionFilter,
) -> Result<HashMap<PathBuf, PageMarkdown>, String> {
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for page in pages {
        if seen.insert(page) {
            unique.push(page);
        }
    }
    if unique.len() <= 1 {
        let mut map = HashMap::with_capacity(unique.len());
        for page in unique {
            map.insert(
                page.clone(),
                ensure_markdown_content(docs, page, crate_fresh, filter)?,
            );
        }
        return Ok(map);
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(unique.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let results = Mutex::new(HashMap::with_capacity(unique.len()));
    let error = Mutex::new(None::<String>);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&page) = unique.get(index) else {
                        break;
                    };
                    match ensure_markdown_content(docs, page, crate_fresh, filter) {
                        Ok(loaded) => {
                            results.lock().unwrap().insert(page.clone(), loaded);
                        }
                        Err(message) => {
                            failed.store(true, Ordering::Relaxed);
                            let mut slot = error.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(message);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(message) = error.into_inner().unwrap() {
        return Err(message);
    }
    Ok(results.into_inner().unwrap())
}

fn ensure_markdown_content(
    docs: &Path,
    page: &Path,
    crate_fresh: bool,
    filter: &SectionFilter,
) -> Result<PageMarkdown, String> {
    let written = write_markdown_impl(docs, page, crate_fresh)?;
    if !filter.is_filtered() || written.redirect {
        let content = match written.content {
            Some(content) => content,
            None => fs::read_to_string(&written.markdown)
                .map_err(|error| format!("cannot read {}: {error}", written.markdown.display()))?,
        };
        return Ok(PageMarkdown {
            markdown: written.markdown,
            content,
            filtered: false,
            included_sections: Vec::new(),
            omitted_sections: Vec::new(),
        });
    }
    let html = match written.html {
        Some(html) => html,
        None => match follow_redirect_with_html(docs, page)? {
            ResolvedHtml::Redirect(_) => {
                let content = match written.content {
                    Some(content) => content,
                    None => fs::read_to_string(&written.markdown).map_err(|error| {
                        format!("cannot read {}: {error}", written.markdown.display())
                    })?,
                };
                return Ok(PageMarkdown {
                    markdown: written.markdown,
                    content,
                    filtered: false,
                    included_sections: Vec::new(),
                    omitted_sections: Vec::new(),
                });
            }
            ResolvedHtml::Canonical(html) => html,
        },
    };
    let filtered = markdown_sections_from_html(page, &html, filter)?;
    Ok(PageMarkdown {
        markdown: written.markdown,
        content: filtered.content,
        filtered: true,
        included_sections: filtered.included_sections,
        omitted_sections: filtered.omitted_sections,
    })
}

#[derive(Debug)]
struct FilteredMarkdown {
    content: String,
    included_sections: Vec<Section>,
    omitted_sections: Vec<Section>,
}

fn markdown_content_from_html(page: &Path, html: &str) -> Result<String, String> {
    let main = html
        .split_once("<main>")
        .and_then(|(_, main)| main.rsplit_once("</main>").map(|(content, _)| content))
        .ok_or_else(|| format!("{} has no rustdoc main content", page.display()))?;
    let options = ConversionOptions {
        whitespace_mode: WhitespaceMode::Strict,
        heading_style: HeadingStyle::Atx,
        code_block_style: CodeBlockStyle::Backticks,
        code_language: "rust".into(),
        extract_metadata: false,
        visitor: Some(Arc::new(Mutex::new(CodeLinks {
            skip_ui: true,
            ..Default::default()
        }))),
        ..Default::default()
    };
    let content = convert(main, options)
        .map_err(|error| format!("cannot convert {}: {error}", page.display()))?
        .content
        .ok_or_else(|| format!("no Markdown returned for {}", page.display()))?;
    if content.trim().is_empty() {
        return Err(format!("empty Markdown returned for {}", page.display()));
    }
    Ok(content)
}

fn markdown_sections_from_html(
    page: &Path,
    html: &str,
    filter: &SectionFilter,
) -> Result<FilteredMarkdown, String> {
    let main = html
        .split_once("<main>")
        .and_then(|(_, main)| main.rsplit_once("</main>").map(|(content, _)| content))
        .ok_or_else(|| format!("{} has no rustdoc main content", page.display()))?;
    let visitor = Arc::new(Mutex::new(CodeLinks {
        skip_ui: true,
        section_filter: Some(SectionFilterState::new(filter.clone())),
        ..Default::default()
    }));
    let visitor_handle: Arc<Mutex<dyn HtmlVisitor>> =
        Arc::clone(&visitor) as Arc<Mutex<dyn HtmlVisitor>>;
    let options = ConversionOptions {
        whitespace_mode: WhitespaceMode::Strict,
        heading_style: HeadingStyle::Atx,
        code_block_style: CodeBlockStyle::Backticks,
        code_language: "rust".into(),
        extract_metadata: false,
        visitor: Some(visitor_handle),
        ..Default::default()
    };
    let mut content = convert(main, options)
        .map_err(|error| format!("cannot convert {}: {error}", page.display()))?
        .content
        .ok_or_else(|| format!("no Markdown returned for {}", page.display()))?;
    let state = visitor
        .lock()
        .unwrap()
        .section_filter
        .take()
        .expect("section filter state is present");
    if !state.saw_main_content {
        return Err(format!(
            "{} has no rustdoc main-content section",
            page.display()
        ));
    }
    let trimmed_end = content.trim_end();
    if trimmed_end.is_empty() {
        return Err(format!("empty Markdown returned for {}", page.display()));
    }
    content.truncate(trimmed_end.len());
    content.push('\n');
    Ok(FilteredMarkdown {
        content,
        included_sections: state.included_sections,
        omitted_sections: state.omitted_sections,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveSection {
    Known(Section),
    Unknown,
}

#[derive(Debug)]
struct SectionFilterState {
    filter: SectionFilter,
    saw_main_content: bool,
    content_depth: Option<usize>,
    current_section: Option<ActiveSection>,
    big_toggle_depth: Option<usize>,
    big_toggle_included: bool,
    item_table_depth: Option<usize>,
    included_sections: Vec<Section>,
    omitted_sections: Vec<Section>,
}

impl SectionFilterState {
    fn new(filter: SectionFilter) -> Self {
        Self {
            filter,
            saw_main_content: false,
            content_depth: None,
            current_section: None,
            big_toggle_depth: None,
            big_toggle_included: true,
            item_table_depth: None,
            included_sections: Vec::new(),
            omitted_sections: Vec::new(),
        }
    }

    fn record_and_check(&mut self, section: Section) -> bool {
        let included = self.filter.includes(section);
        let list = if included {
            &mut self.included_sections
        } else {
            &mut self.omitted_sections
        };
        if !list.contains(&section) {
            list.push(section);
        }
        included
    }

    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        let class = ctx
            .attributes()
            .get("class")
            .map(String::as_str)
            .unwrap_or("");
        let has_class = |name: &str| class.split_whitespace().any(|part| part == name);

        let Some(content_depth) = self.content_depth else {
            if ctx.tag_name == "section"
                && ctx
                    .attributes()
                    .get("id")
                    .is_some_and(|id| id == "main-content")
            {
                self.saw_main_content = true;
                self.content_depth = Some(ctx.depth);
            }
            return VisitResult::Continue;
        };

        if ctx.depth == content_depth + 1 {
            self.big_toggle_depth = None;
            self.big_toggle_included = true;
            self.item_table_depth = None;

            if ctx.tag_name == "script" {
                return VisitResult::Skip;
            }
            if ctx.tag_name == "div" && has_class("main-heading") {
                self.current_section = None;
                return VisitResult::Continue;
            }
            if ctx.tag_name == "pre" && has_class("item-decl") {
                let section =
                    if self.current_section == Some(ActiveSection::Known(Section::AliasedType)) {
                        Section::AliasedType
                    } else {
                        self.current_section = None;
                        Section::Declaration
                    };
                return if self.record_and_check(section) {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if (ctx.tag_name == "span" && has_class("item-info"))
                || (ctx.tag_name == "div" && has_class("impl-restriction"))
            {
                let included = match self.current_section {
                    Some(ActiveSection::Known(section)) => self.filter.includes(section),
                    Some(ActiveSection::Unknown) => self.filter.includes_unknown(),
                    None => self.record_and_check(Section::Declaration),
                };
                return if included {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.tag_name == "details" && has_class("top-doc") {
                self.current_section = None;
                return if self.record_and_check(Section::Doc) {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.tag_name == "details" && has_class("big-toggle") {
                self.current_section = None;
                self.big_toggle_depth = Some(ctx.depth);
                self.big_toggle_included = true;
                return VisitResult::Continue;
            }
            if ctx.tag_name == "h2" && has_class("section-header") {
                let active = ctx
                    .attributes()
                    .get("id")
                    .and_then(|id| Section::from_rustdoc_id(id))
                    .map_or(ActiveSection::Unknown, ActiveSection::Known);
                self.current_section = Some(active);
                let included = match active {
                    ActiveSection::Known(section) => self.record_and_check(section),
                    ActiveSection::Unknown => self.filter.includes_unknown(),
                };
                return if included {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }

            let included = match self.current_section {
                Some(ActiveSection::Known(section)) => self.filter.includes(section),
                Some(ActiveSection::Unknown) => self.filter.includes_unknown(),
                None => true,
            };
            if !included {
                return VisitResult::Skip;
            }
            if ctx.tag_name == "dl" && has_class("item-table") {
                self.item_table_depth = Some(ctx.depth);
            }
            if self.filter.signatures_only && ctx.tag_name == "div" && has_class("docblock") {
                return VisitResult::Skip;
            }
            return VisitResult::Continue;
        }

        if let Some(big_depth) = self.big_toggle_depth {
            if ctx.depth == big_depth + 2 && ctx.tag_name == "h2" && has_class("section-header") {
                let active = ctx
                    .attributes()
                    .get("id")
                    .and_then(|id| Section::from_rustdoc_id(id))
                    .map_or(ActiveSection::Unknown, ActiveSection::Known);
                let included = match active {
                    ActiveSection::Known(section) => self.record_and_check(section),
                    ActiveSection::Unknown => self.filter.includes_unknown(),
                };
                self.big_toggle_included = included;
                return if included {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.depth == big_depth + 1 && !self.big_toggle_included {
                return VisitResult::Skip;
            }
        }

        if self.filter.signatures_only
            && ((ctx.tag_name == "div" && has_class("docblock"))
                || (ctx.tag_name == "dd"
                    && self
                        .item_table_depth
                        .is_some_and(|depth| ctx.depth == depth + 1)))
        {
            return VisitResult::Skip;
        }
        VisitResult::Continue
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>) -> Option<VisitResult> {
        if self.content_depth == Some(ctx.depth) {
            self.content_depth = None;
            self.current_section = None;
            self.big_toggle_depth = None;
            self.big_toggle_included = true;
            self.item_table_depth = None;
            return None;
        }
        if self.item_table_depth == Some(ctx.depth) {
            self.item_table_depth = None;
        }
        if self.big_toggle_depth == Some(ctx.depth) {
            let included = self.big_toggle_included;
            self.big_toggle_depth = None;
            self.big_toggle_included = true;
            if !included {
                return Some(VisitResult::Custom(String::new()));
            }
        }
        None
    }
}

// Rustdoc links type names inside signatures. Keep their text inside code.
#[derive(Debug, Default)]
struct CodeLinks {
    depth: usize,
    link_text: Option<String>,
    raw_code: Option<String>,
    skip_ui: bool,
    section_filter: Option<SectionFilterState>,
}

fn excluded_ui(ctx: &NodeContext<'_>) -> bool {
    if matches!(
        ctx.tag_name.as_ref(),
        "nav" | "rustdoc-topbar" | "button" | "rustdoc-toolbar"
    ) {
        return true;
    }
    if let Some(classes) = ctx.attributes().get("class") {
        let has = |name| classes.split_whitespace().any(|class| class == name);
        if has("sidebar-resizer") || has("skip-main-content") || has("hideme") {
            return true;
        }
        if ctx.tag_name == "a" && has("anchor") {
            return true;
        }
    }
    false
}

impl HtmlVisitor for CodeLinks {
    fn visit_code_block(
        &mut self,
        _: &NodeContext<'_>,
        _: Option<&str>,
        code: &str,
    ) -> VisitResult {
        if let Some(raw_code) = &mut self.raw_code {
            // Source recovery needs decoded code before Markdown adds fences
            // or normalizes final line breaks.
            raw_code.clear();
            raw_code.push_str(code);
            VisitResult::Skip
        } else {
            VisitResult::Continue
        }
    }

    fn visit_heading(
        &mut self,
        ctx: &NodeContext<'_>,
        level: u32,
        text: &str,
        _: Option<&str>,
    ) -> VisitResult {
        if code_node(ctx) {
            let delimiter = "`".repeat(
                text.split(|character| character != '`')
                    .map(str::len)
                    .max()
                    .unwrap_or(0)
                    + 1,
            );
            VisitResult::Custom(format!(
                "\n\n{} {delimiter}{text}{delimiter}\n\n",
                "#".repeat(level as usize)
            ))
        } else {
            VisitResult::Continue
        }
    }

    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        if self.skip_ui && excluded_ui(ctx) {
            return VisitResult::Skip;
        }
        if let Some(state) = &mut self.section_filter {
            match state.visit_element_start(ctx) {
                VisitResult::Continue => {}
                other => return other,
            }
        }
        if code_node(ctx) {
            self.depth += 1;
        }
        if self.depth > 0 && ctx.tag_name == "a" {
            if ctx.attributes().contains_key("data-notable-ty") {
                return VisitResult::Skip;
            }
            self.link_text = Some(String::new());
        }
        VisitResult::Continue
    }

    fn visit_text(&mut self, _: &NodeContext<'_>, text: &str) -> VisitResult {
        if let Some(link_text) = &mut self.link_text {
            link_text.push_str(text);
        }
        VisitResult::Continue
    }

    fn visit_summary(&mut self, _: &NodeContext<'_>, text: &str) -> VisitResult {
        if self.skip_ui && (text.starts_with('#') || text.contains("\n#")) {
            VisitResult::Custom(format!("\n\n{text}\n\n"))
        } else {
            VisitResult::Continue
        }
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>, output: &str) -> VisitResult {
        if ctx.tag_name == "a" {
            self.link_text = None;
        }
        if code_node(ctx) {
            self.depth -= 1;
        }
        if let Some(state) = &mut self.section_filter
            && let Some(result) = state.visit_element_end(ctx)
        {
            return result;
        }
        if self.skip_ui && section_header_span(ctx) {
            let trimmed = output.trim();
            if !trimmed.is_empty() {
                return VisitResult::Custom(format!("\n\n{trimmed}\n\n"));
            }
        }
        VisitResult::Continue
    }

    fn visit_link(
        &mut self,
        _: &NodeContext<'_>,
        _: &str,
        text: &str,
        _: Option<&str>,
    ) -> VisitResult {
        if self.depth > 0 {
            VisitResult::Custom(self.link_text.take().unwrap_or_else(|| text.into()))
        } else {
            VisitResult::Continue
        }
    }
}

fn section_header_span(ctx: &NodeContext<'_>) -> bool {
    ctx.tag_name == "span"
        && ctx.attributes().get("class").is_some_and(|classes| {
            classes
                .split_whitespace()
                .any(|class| class == "section-header")
        })
}

fn code_node(ctx: &NodeContext<'_>) -> bool {
    matches!(ctx.tag_name.as_ref(), "pre" | "code")
        || ctx.attributes().get("class").is_some_and(|classes| {
            classes
                .split_whitespace()
                .any(|class| class == "code-header")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rustdoc_html::generate::documentation_dir;
    use crate::rustdoc_html::local_link;
    use crate::rustdoc_html::syntax::source_file;
    use crate::rustdoc_html::test_support::write_source;

    #[test]
    fn recovered_source_preserves_backticks_entities_and_line_breaks() {
        let dir = tempfile::TempDir::new().unwrap();
        for source in [
            "//! ```rust\n//! let x = 1;\n//! ```\npub struct Item;\n",
            "const TEXT: &str = \"``` &lt; < > & ```````\";\n\n",
            "\n\n    pub struct Indented;\n\n\n",
            "pub struct NoFinalNewline;",
            "",
        ] {
            let html = source
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            assert_eq!(
                rendered_code(&format!("<span class=\"kw\">{html}</span>")),
                Some(source.to_string()),
                "{source:?}",
            );
            write_source(dir.path(), source);
            assert!(
                source_file(&dir.path().join("src/source.rs.html")).is_some(),
                "{source:?}"
            );
        }
        assert_eq!(
            rendered_code("pub fn <a href=\"fn.item.html\">item</a>() {}\n"),
            Some("pub fn item() {}\n".into()),
        );
    }

    #[test]
    fn damaged_html_and_failed_publication_do_not_create_valid_markdown() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        let page = docs.join("struct.Item.html");
        assert!(
            write_markdown(docs, &page)
                .unwrap_err()
                .contains("cannot read rustdoc HTML")
        );
        for (html, message) in [
            ("invalid HTML", "is not a rustdoc HTML page"),
            ("<main>", "has no rustdoc main content"),
            ("<main></main>", "empty Markdown returned"),
            (
                "<meta content=\"URL=struct.Item.html\">",
                "cycle in rustdoc HTML redirects",
            ),
            ("<meta content=\"URL=missing.html\">", "is unavailable"),
        ] {
            fs::write(&page, html).unwrap();
            let error = write_markdown(docs, &page).unwrap_err();
            assert!(error.contains(message), "{error}");
            assert!(!page.with_extension("md").exists());
        }
        let outside = tempfile::NamedTempFile::new().unwrap();
        assert!(
            local_link(docs, docs, outside.path().to_str().unwrap())
                .unwrap_err()
                .contains("leaves the local documentation")
        );
        fs::write(&page, "<main><pre>pub struct Item;</pre></main>").unwrap();
        fs::create_dir(page.with_extension("md")).unwrap();
        assert!(
            write_markdown(docs, &page)
                .unwrap_err()
                .contains("cannot write")
        );
        assert!(page.with_extension("md").is_dir());
        assert!(
            convert_crate(docs, &docs.join("missing"), false)
                .unwrap_err()
                .contains("cannot read")
        );
        assert!(documentation_dir("", "missing").is_err());
    }

    #[test]
    fn summary_headings_and_section_header_spans_render_clean_markdown() {
        let html = r##"<html><body><main>
            <details open>
                <summary><section id="method.from_slice" class="method"><a class="src rightside" href="../src/crate/lib.rs.html#1-5">Source</a><h4 class="code-header">pub fn <a href="#method.from_slice">from_slice</a>(data: &amp;[u8]) -&gt; Option&lt;Self&gt;</h4></section></summary>
                <div class="docblock"><p>Creates from slice.</p></div>
            </details>
            <details open>
                <summary><h4 class="code-header">type Output</h4></summary>
            </details>
            <details>
                <summary>Click to expand</summary>
                <p>Details text.</p>
            </details>
            <h2>Fields</h2>
            <span id="structfield.sx" class="structfield section-header"><a href="#structfield.sx" class="anchor field">§</a><code>sx: <a class="primitive" href="f32.html">f32</a></code></span>
            <span id="structfield.kx" class="structfield section-header"><a href="#structfield.kx" class="anchor field">§</a><code>kx: <a class="primitive" href="f32.html">f32</a></code></span>
        </main></body></html>"##;
        let md = markdown_content_from_html(Path::new("struct.Test.html"), html).unwrap();
        assert!(!md.contains("**[Source]"), "{md}");
        assert!(!md.contains("**####"), "{md}");
        assert!(!md.contains("`**"), "{md}");
        assert!(
            md.contains("[Source](../src/crate/lib.rs.html#1-5)"),
            "{md}"
        );
        assert!(
            md.contains("#### `pub fn from_slice(data: &[u8]) -> Option<Self>`"),
            "{md}"
        );
        assert!(md.contains("#### `type Output`"), "{md}");
        assert!(md.contains("**Click to expand**"), "{md}");
        assert!(!md.contains("`sx: f32``kx: f32`"), "{md}");
        assert!(md.contains("`sx: f32`") && md.contains("`kx: f32`"), "{md}");
    }

    #[test]
    fn html_section_filtering_handles_all_rustdoc_structures_and_edge_cases() {
        let struct_html = r##"<html><body><main><div class="width-limiter"><section id="main-content" class="content">
            <div class="main-heading"><h1>Struct <span class="struct">Widget</span></h1></div>
            <pre class="rust item-decl"><code>#[non_exhaustive]
pub struct Widget { pub count: usize }</code></pre>
            <span class="item-info"><div class="stab deprecated">Deprecated</div></span>
            <details class="toggle top-doc" open><summary class="hideme"><span>Expand description</span></summary>
                <div class="docblock"><p>Widget prose.</p><h2 id="blanket-implementations-1">Blanket Implementations</h2><p>Doc mention.</p></div>
            </details>
            <h2 id="fields" class="fields section-header">Fields (Non-exhaustive)<a href="#fields" class="anchor">§</a></h2>
            <details class="toggle non-exhaustive"><summary class="hideme"><span>Non-exhaustive</span></summary><div class="docblock">Non-exhaustive explanation.</div></details>
            <span id="structfield.count" class="structfield section-header"><code>count: usize</code></span>
            <span class="item-info"><div class="stab portability">Available on feature <code>extra</code>.</div></span>
            <div class="docblock"><p>Field description.</p></div>
            <h2 id="implementations" class="section-header">Implementations<a href="#implementations" class="anchor">§</a></h2>
            <div id="implementations-list"><details class="toggle implementors-toggle" open><summary><section id="impl-Widget" class="impl"><h3 class="code-header">impl Widget</h3></section></summary>
                <div class="impl-items"><details class="toggle method-toggle" open><summary><section id="method.new" class="method"><h4 class="code-header">pub fn new() -&gt; Self</h4></section></summary><div class="docblock"><p>Creates a widget.</p></div></details></div>
            </details></div>
            <details class="toggle big-toggle" open><summary><h2 id="deref-methods-%5Bu8%5D" class="section-header"><span>Methods from Deref&lt;Target = [u8]&gt;</span><a href="#deref-methods-%5Bu8%5D" class="anchor">§</a></h2></summary>
                <div id="deref-methods-%5Bu8%5D-1" class="impl-items"><details class="toggle method-toggle" open><summary><section id="method.len" class="method"><h4 class="code-header">pub fn len(&amp;self) -&gt; usize</h4></section></summary><div class="docblock"><p>Slice length.</p></div></details></div>
            </details>
            <h2 id="trait-implementations" class="section-header">Trait Implementations<a href="#trait-implementations" class="anchor">§</a></h2>
            <div id="trait-implementations-list"><section id="impl-Debug-for-Widget" class="impl"><h3 class="code-header">impl Debug for Widget</h3></section></div>
            <h2 id="synthetic-implementations" class="section-header">Auto Trait Implementations<a href="#synthetic-implementations" class="anchor">§</a></h2>
            <div id="synthetic-implementations-list"><section id="impl-Send-for-Widget" class="impl"><h3 class="code-header">impl Send for Widget</h3></section></div>
            <h2 id="blanket-implementations" class="section-header">Blanket Implementations<a href="#blanket-implementations" class="anchor">§</a></h2>
            <div id="blanket-implementations-list"><section id="impl-Any-for-T" class="impl"><h3 class="code-header">impl&lt;T&gt; Any for T</h3></section></div>
            <h2 id="future-rustdoc-section" class="section-header">Future Section<a href="#future-rustdoc-section" class="anchor">§</a></h2>
            <div id="future-list"><p>Future content.</p></div>
            <script id="notable-traits-data">ignored()</script>
        </section></div></main></body></html>"##;

        // 1. `--no-blanket` (exclude blanket-implementations): keeps docblock mentions and fails open on unknown future sections.
        let mut no_blanket = SectionFilter::default();
        no_blanket.add_exclude(&[Section::BlanketImplementations]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &no_blanket)
                .unwrap();
        assert!(res.content.contains("Doc mention."));
        assert!(res.content.contains("pub fn len(&self) -> usize"));
        assert!(res.content.contains("Future content."));
        assert!(!res.content.contains("impl<T> Any for T"));
        assert_eq!(res.omitted_sections, vec![Section::BlanketImplementations]);
        assert!(res.included_sections.contains(&Section::DerefMethods));

        // 2. `--exclude deref-methods,trait-implementations,blanket-implementations`: skips big-toggle cleanly.
        let mut excl = SectionFilter::default();
        excl.add_exclude(&[
            Section::DerefMethods,
            Section::TraitImplementations,
            Section::BlanketImplementations,
        ]);
        let res = markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &excl)
            .unwrap();
        assert!(!res.content.contains("Methods from Deref"));
        assert!(!res.content.contains("pub fn len(&self)"));
        assert!(!res.content.contains("impl Debug for Widget"));
        assert!(res.content.contains("pub fn new() -> Self"));
        assert!(res.content.contains("impl Send for Widget"));
        assert_eq!(
            res.omitted_sections,
            vec![
                Section::DerefMethods,
                Section::TraitImplementations,
                Section::BlanketImplementations,
            ]
        );

        // 3. `--section declaration,fields --signatures-only`: keeps badges and signatures, strips docblocks, excludes unknown sections.
        let mut sig_only = SectionFilter {
            signatures_only: true,
            ..Default::default()
        };
        sig_only.add_include(&[Section::Declaration, Section::Fields]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &sig_only)
                .unwrap();
        assert!(res.content.contains("pub struct Widget"));
        assert!(res.content.contains("Deprecated"));
        assert!(res.content.contains("count: usize"));
        assert!(res.content.contains("Available on feature"));
        assert!(!res.content.contains("Widget prose."));
        assert!(!res.content.contains("Field description."));
        assert!(!res.content.contains("Non-exhaustive explanation."));
        assert!(!res.content.contains("Future content."));
        assert_eq!(
            res.included_sections,
            vec![Section::Declaration, Section::Fields]
        );

        // 4. `--section declaration` excludes field-level item-info and the Fields section.
        let mut decl_only = SectionFilter::default();
        decl_only.add_include(&[Section::Declaration]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &decl_only)
                .unwrap();
        assert!(res.content.contains("Deprecated"));
        assert!(!res.content.contains("Available on feature"));
        assert!(!res.content.contains("## Fields"));
        assert!(!res.content.contains("Field description."));

        // 5. `--section variants` on a struct returns heading only and reports all omitted sections.
        let mut none_match = SectionFilter::default();
        none_match.add_include(&[Section::Variants]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &none_match)
                .unwrap();
        assert!(res.content.contains("# Struct Widget"));
        assert!(res.included_sections.is_empty());
        assert!(res.omitted_sections.contains(&Section::Declaration));
        assert!(res.omitted_sections.contains(&Section::DerefMethods));

        // 6. Type alias separates declaration, aliased-type, and variants.
        let type_html = r#"<html><body><main><section id="main-content">
            <div class="main-heading"><h1>Type Alias <span>MyResult</span></h1></div>
            <pre class="rust item-decl"><code>pub type MyResult&lt;T&gt; = Result&lt;T, u8&gt;;</code></pre>
            <h2 id="aliased-type" class="section-header">Aliased Type</h2>
            <pre class="rust item-decl"><code>pub enum Result&lt;T, E = u8&gt; { Ok(T), Err(E) }</code></pre>
            <h2 id="variants" class="variants section-header">Variants</h2>
            <div class="variants"><section id="variant.Ok" class="variant"><h3 class="code-header">Ok(T)</h3></section></div>
        </section></main></body></html>"#;
        let mut aliased = SectionFilter::default();
        aliased.add_include(&[Section::AliasedType]);
        let res = markdown_sections_from_html(Path::new("type.MyResult.html"), type_html, &aliased)
            .unwrap();
        assert!(res.content.contains("pub enum Result<T, E = u8>"));
        assert!(!res.content.contains("pub type MyResult"));
        assert!(!res.content.contains("## Variants"));
        assert_eq!(res.included_sections, vec![Section::AliasedType]);
        assert_eq!(
            res.omitted_sections,
            vec![Section::Declaration, Section::Variants]
        );

        // 7. Trait with impl-restriction, required/provided, foreign-impls, and deduplicated module IDs.
        let trait_html = r#"<html><body><main><section id="main-content">
            <div class="main-heading"><h1>Trait <span>Sealed</span></h1></div>
            <pre class="rust item-decl"><code>pub trait Sealed { fn req(&amp;self); }</code></pre>
            <div class="impl-restriction">Cannot be implemented outside crate.</div>
            <h2 id="required-methods" class="section-header">Required Methods</h2>
            <div class="methods"><section id="tymethod.req" class="method"><h4 class="code-header">fn req(&amp;self)</h4></section></div>
            <h2 id="foreign-impls" class="section-header">Implementations on Foreign Types</h2>
            <details class="toggle implementors-toggle"><summary><section id="impl-Sealed-for-u8" class="impl"><h3 class="code-header">impl Sealed for u8</h3></section></summary></details>
            <h2 id="implementors" class="section-header">Implementors</h2>
            <div id="implementors-list"><section id="impl-Sealed-for-Local" class="impl"><h3 class="code-header">impl Sealed for Local</h3></section></div>
        </section></main></body></html>"#;
        let mut trait_decl = SectionFilter::default();
        trait_decl.add_include(&[Section::Declaration, Section::ForeignImpls]);
        let res =
            markdown_sections_from_html(Path::new("trait.Sealed.html"), trait_html, &trait_decl)
                .unwrap();
        assert!(res.content.contains("Cannot be implemented outside crate."));
        assert!(res.content.contains("impl Sealed for u8"));
        assert!(!res.content.contains("## Required Methods"));
        assert!(!res.content.contains("impl Sealed for Local"));

        // 8. Module with deduplicated IDs (`functions-1`, `reexports-1`), item-table summaries, and unknown big-toggle fallback.
        let mod_html = r#"<html><body><main><section id="main-content">
            <div class="main-heading"><h1>Module <span>io</span></h1></div>
            <details class="toggle top-doc" open><div class="docblock"><p>Module overview prose.</p></div></details>
            <h2 id="reexports" class="section-header">Re-exports</h2><dl class="item-table reexports"><dt id="reexport.a"><code>pub use inner::a;</code></dt><dd>Reexport summary prose.</dd></dl>
            <h2 id="reexports-1" class="section-header">Re-exports</h2><dl class="item-table reexports"><dt>b</dt></dl>
            <h2 id="functions-1" class="section-header">Functions</h2><dl class="item-table"><dt><a href="fn.copy.html">copy</a></dt><dd>Function summary prose.</dd></dl>
            <details class="toggle big-toggle" open><summary><h2 id="future-big-toggle" class="section-header">Future Big</h2></summary><div class="impl-items"><p>Big body.</p></div></details>
        </section></main></body></html>"#;
        let mut mod_fn = SectionFilter::default();
        mod_fn.add_include(&[Section::Functions]);
        let res = markdown_sections_from_html(Path::new("index.html"), mod_html, &mod_fn).unwrap();
        assert!(res.content.contains("copy"));
        assert!(res.content.contains("Function summary prose."));
        assert!(!res.content.contains("Big body."));
        assert_eq!(res.included_sections, vec![Section::Functions]);
        assert_eq!(res.omitted_sections, vec![Section::Doc, Section::Reexports]);

        let mod_sig_only = SectionFilter {
            signatures_only: true,
            ..Default::default()
        };
        let res =
            markdown_sections_from_html(Path::new("index.html"), mod_html, &mod_sig_only).unwrap();
        assert!(res.content.contains("pub use inner::a;"), "{}", res.content);
        assert!(
            res.content.contains("[copy](fn.copy.html)"),
            "{}",
            res.content
        );
        assert!(
            !res.content.contains("Module overview prose."),
            "{}",
            res.content
        );
        assert!(
            !res.content.contains("Reexport summary prose."),
            "{}",
            res.content
        );
        assert!(
            !res.content.contains("Function summary prose."),
            "{}",
            res.content
        );

        // 9. Missing `<section id="main-content">` reports an explicit error.
        let err = markdown_sections_from_html(
            Path::new("broken.html"),
            "<main><pre>pub struct Broken;</pre></main>",
            &decl_only,
        )
        .unwrap_err();
        assert!(err.contains("has no rustdoc main-content section"), "{err}");
    }
}
