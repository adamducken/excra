use super::{
    ResolvedHtml, atomic_write, follow_redirect_with_html, local_link, missing_local_page,
    page_kind,
};
use crate::imports::identifier_key;
use crate::sections::{Section, SectionFilter, strip_numeric_id_suffix};
use html_to_markdown_rs::visitor::{HtmlVisitor, NodeContext, VisitResult};
use html_to_markdown_rs::{
    CodeBlockStyle, ConversionOptions, HeadingStyle, WhitespaceMode, convert,
};
use std::borrow::Cow;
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
    pub(crate) matched_members: Vec<String>,
    pub(crate) searched_sections: Vec<Section>,
    pub(crate) incomplete_search: Option<String>,
    pub(crate) missing_cached_asset: Option<PathBuf>,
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
            matched_members: Vec::new(),
            searched_sections: Vec::new(),
            incomplete_search: None,
            missing_cached_asset: None,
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
                    matched_members: Vec::new(),
                    searched_sections: Vec::new(),
                    incomplete_search: None,
                    missing_cached_asset: None,
                });
            }
            ResolvedHtml::Canonical(html) => html,
        },
    };
    if filter.has_members() {
        let filtered = markdown_members_from_html_in_docs(
            Some(docs),
            page,
            &html,
            &filter.members,
            filter.signatures_only,
        )?;
        return Ok(PageMarkdown {
            markdown: written.markdown,
            content: filtered.content,
            filtered: true,
            included_sections: filtered.included_sections,
            omitted_sections: Vec::new(),
            matched_members: filtered.matched_members,
            searched_sections: filtered.searched_sections,
            incomplete_search: filtered.incomplete_search,
            missing_cached_asset: filtered.missing_cached_asset,
        });
    }
    let filtered = markdown_sections_from_html(page, &html, filter)?;
    Ok(PageMarkdown {
        markdown: written.markdown,
        content: filtered.content,
        filtered: true,
        included_sections: filtered.included_sections,
        omitted_sections: filtered.omitted_sections,
        matched_members: Vec::new(),
        searched_sections: Vec::new(),
        incomplete_search: None,
        missing_cached_asset: None,
    })
}

#[derive(Debug)]
struct FilteredMarkdown {
    content: String,
    included_sections: Vec<Section>,
    omitted_sections: Vec<Section>,
}

#[derive(Debug)]
struct MemberMarkdown {
    content: String,
    included_sections: Vec<Section>,
    matched_members: Vec<String>,
    searched_sections: Vec<Section>,
    incomplete_search: Option<String>,
    missing_cached_asset: Option<PathBuf>,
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
        page_filter: Some(PageFilter::Sections(SectionFilterState::new(
            filter.clone(),
        ))),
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
    let Some(PageFilter::Sections(state)) = visitor.lock().unwrap().page_filter.take() else {
        unreachable!("section filter state is present");
    };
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

#[cfg(test)]
fn markdown_members_from_html(
    page: &Path,
    html: &str,
    members: &[String],
    signatures_only: bool,
) -> Result<MemberMarkdown, String> {
    markdown_members_from_html_in_docs(None, page, html, members, signatures_only)
}

fn markdown_members_from_html_in_docs(
    docs: Option<&Path>,
    page: &Path,
    html: &str,
    members: &[String],
    signatures_only: bool,
) -> Result<MemberMarkdown, String> {
    let raw_main = html
        .split_once("<main>")
        .and_then(|(_, main)| main.rsplit_once("</main>").map(|(content, _)| content))
        .ok_or_else(|| format!("{} has no rustdoc main content", page.display()))?;
    let (main, incomplete_search, missing_cached_asset) = if page_kind(page) == Some("type") {
        let layout = scan_main_content_direct_children(raw_main);
        let (extra_impls, incomplete_search, missing_cached_asset) =
            load_type_alias_inherent_impls(docs, page, html, &layout.scripts);
        (
            inject_type_alias_impls(raw_main, &layout, &extra_impls),
            incomplete_search,
            missing_cached_asset,
        )
    } else {
        (Cow::Borrowed(raw_main), None, None)
    };
    let plan = scan_member_matches(page, &main, members)?;
    if !plan.saw_main_content {
        return Err(format!(
            "{} has no rustdoc main-content section",
            page.display()
        ));
    }
    let matched_members: Vec<String> = plan
        .target_keys
        .iter()
        .filter(|key| plan.matched_keys.contains(key.as_str()))
        .cloned()
        .collect();
    if matched_members.is_empty() {
        return Ok(MemberMarkdown {
            content: String::new(),
            included_sections: Vec::new(),
            matched_members,
            searched_sections: plan.searched_sections,
            incomplete_search,
            missing_cached_asset,
        });
    }
    let included_sections = plan
        .searched_sections
        .iter()
        .copied()
        .filter(|section| plan.matched_sections.contains(section))
        .collect();
    let searched_sections = plan.searched_sections.clone();
    let is_trait_page = page_kind(page) == Some("trait");
    let visitor = Arc::new(Mutex::new(CodeLinks {
        skip_ui: true,
        page_filter: Some(PageFilter::Members(Box::new(MemberRenderState::new(
            is_trait_page,
            signatures_only,
            plan,
        )))),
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
    let mut content = convert(&main, options)
        .map_err(|error| format!("cannot convert {}: {error}", page.display()))?
        .content
        .ok_or_else(|| format!("no Markdown returned for {}", page.display()))?;
    let Some(PageFilter::Members(state)) = visitor.lock().unwrap().page_filter.take() else {
        unreachable!("member render state is present");
    };
    let trimmed_end = content.trim_end();
    if trimmed_end.is_empty() {
        return Err(format!("empty Markdown returned for {}", page.display()));
    }
    content.truncate(trimmed_end.len());
    content.push('\n');
    append_type_identities(&mut content, &state.type_identities);
    Ok(MemberMarkdown {
        content,
        included_sections,
        matched_members,
        searched_sections,
        incomplete_search,
        missing_cached_asset,
    })
}

struct TypeImplScript {
    src: Option<String>,
    self_path: String,
}

#[derive(Default)]
struct MainContentLayout {
    scripts: Vec<TypeImplScript>,
    implementations_list_close: Option<usize>,
    trait_impls_pos: Option<usize>,
    first_script_pos: Option<usize>,
    section_close_pos: Option<usize>,
}

fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn tag_attribute<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let name_bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = &bytes[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if let Some(&quote @ (b'"' | b'\'')) = bytes.get(i) {
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                let val = &attrs[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(val)
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Some(&attrs[val_start..i])
            }
        } else {
            None
        };
        if key.eq_ignore_ascii_case(name_bytes) {
            return value;
        }
    }
    None
}

fn extract_rustdoc_vars(html: &str) -> (Option<String>, String) {
    let head = html
        .split_once("<head>")
        .and_then(|(_, rest)| rest.split_once("</head>").map(|(head, _)| head))
        .unwrap_or(html);
    let mut rest = head;
    while let Some(pos) = rest.find("<meta ") {
        let after = &rest[pos..];
        let Some(end) = find_tag_end(after, 6) else {
            break;
        };
        let attrs = &after[6..end];
        if tag_attribute(attrs, "name") == Some("rustdoc-vars") {
            let current_crate = tag_attribute(attrs, "data-current-crate").map(str::to_string);
            let root_path = tag_attribute(attrs, "data-root-path")
                .unwrap_or_default()
                .to_string();
            return (current_crate, root_path);
        }
        rest = &after[end + 1..];
    }
    (None, String::new())
}

fn rewrite_relative_hrefs(html: &str, root_path: &str) -> String {
    if root_path.is_empty() {
        return html.to_string();
    }
    let mut out = String::with_capacity(html.len() + 64);
    let mut rest = html;
    while let Some(pos) = rest.find("href=\"") {
        let value_start = pos + "href=\"".len();
        out.push_str(&rest[..value_start]);
        let after = &rest[value_start..];
        let Some(value_end) = after.find('"') else {
            out.push_str(after);
            return out;
        };
        let href = &after[..value_end];
        let is_relative = !href.is_empty()
            && !href.starts_with('#')
            && !href.starts_with('/')
            && !href.contains("://")
            && !href.starts_with("mailto:");
        if is_relative {
            out.push_str(root_path);
        }
        out.push_str(href);
        out.push('"');
        rest = &after[value_end + 1..];
    }
    out.push_str(rest);
    out
}

fn parse_type_impl_js(
    js: &str,
    current_crate: &str,
    self_path: &str,
    root_path: &str,
) -> Result<Vec<String>, String> {
    let (json_start, expect_close_paren) =
        if let Some((_, rest)) = js.split_once("Object.fromEntries(") {
            (rest.trim_start(), true)
        } else if let Some((_, rest)) = js.split_once("var type_impls =") {
            (rest.trim_start(), false)
        } else {
            return Err("unrecognized rustdoc type-alias data format".into());
        };
    let mut stream =
        serde_json::Deserializer::from_str(json_start).into_iter::<serde_json::Value>();
    let value = stream
        .next()
        .ok_or_else(|| "empty rustdoc type-alias data payload".to_string())?
        .map_err(|error| format!("invalid rustdoc type-alias JSON: {error}"))?;
    let trailing = json_start[stream.byte_offset()..].trim_start();
    if expect_close_paren && !trailing.starts_with(')') {
        return Err("malformed Object.fromEntries payload in type-alias data".into());
    }
    let crate_impls = match &value {
        serde_json::Value::Array(entries) => {
            let mut matched = None;
            for entry in entries {
                let pair = entry
                    .as_array()
                    .filter(|arr| arr.len() == 2)
                    .ok_or_else(|| "unexpected entry shape in type-alias data".to_string())?;
                let crate_name = pair[0]
                    .as_str()
                    .ok_or_else(|| "non-string crate name in type-alias data".to_string())?;
                let impls = pair[1]
                    .as_array()
                    .ok_or_else(|| "non-array impl list in type-alias data".to_string())?;
                if crate_name == current_crate {
                    matched = Some(impls);
                }
            }
            matched
        }
        serde_json::Value::Object(map) => match map.get(current_crate) {
            Some(entry) => Some(
                entry
                    .as_array()
                    .ok_or_else(|| "non-array impl list in type-alias data".to_string())?,
            ),
            None => None,
        },
        _ => return Err("unexpected root value in type-alias data".into()),
    };
    let Some(crate_impls) = crate_impls else {
        return Ok(Vec::new());
    };
    let mut snippets = Vec::new();
    for record in crate_impls {
        let fields = record
            .as_array()
            .filter(|arr| arr.len() >= 3)
            .ok_or_else(|| "unexpected impl record shape in type-alias data".to_string())?;
        let html = fields[0]
            .as_str()
            .ok_or_else(|| "non-string impl HTML in type-alias data".to_string())?;
        let is_trait = match &fields[1] {
            serde_json::Value::String(_) => true,
            serde_json::Value::Number(_)
            | serde_json::Value::Null
            | serde_json::Value::Bool(false) => false,
            _ => return Err("unexpected impl kind marker in type-alias data".into()),
        };
        let mut applies = false;
        for target in &fields[2..] {
            let target_path = target
                .as_str()
                .ok_or_else(|| "non-string alias path in type-alias data".to_string())?;
            if target_path == self_path {
                applies = true;
            }
        }
        if !is_trait && applies {
            snippets.push(rewrite_relative_hrefs(html, root_path));
        }
    }
    Ok(snippets)
}

fn load_type_alias_inherent_impls(
    docs: Option<&Path>,
    page: &Path,
    html: &str,
    scripts: &[TypeImplScript],
) -> (Vec<String>, Option<String>, Option<PathBuf>) {
    if scripts.is_empty() {
        return (Vec::new(), None, None);
    }
    let (meta_crate, root_path) = extract_rustdoc_vars(html);
    let mut snippets = Vec::new();
    let mut issues = Vec::new();
    let mut missing_cached_asset = None;
    for script in scripts {
        let Some(src) = script.src.as_deref() else {
            issues.push("type-alias script tag missing src attribute".to_string());
            continue;
        };
        let Some(docs_root) = docs else {
            issues.push(format!(
                "cannot resolve type-alias data '{src}' without docs root"
            ));
            continue;
        };
        let Some(parent) = page.parent() else {
            issues.push(format!("cannot resolve type-alias data '{src}'"));
            continue;
        };
        let resolved = match local_link(docs_root, parent, src) {
            Ok(item) => item.page,
            Err(error) => {
                if missing_cached_asset.is_none()
                    && let Some(missing) = missing_local_page(docs_root, parent, src)
                {
                    missing_cached_asset = Some(missing);
                }
                issues.push(error);
                continue;
            }
        };
        let js = match fs::read_to_string(&resolved) {
            Ok(content) => content,
            Err(error) => {
                if error.kind() == std::io::ErrorKind::NotFound && missing_cached_asset.is_none() {
                    missing_cached_asset = Some(resolved.clone());
                }
                issues.push(format!("cannot read {}: {error}", resolved.display()));
                continue;
            }
        };
        let current_crate = meta_crate
            .as_deref()
            .or_else(|| script.self_path.split("::").next())
            .unwrap_or_default();
        match parse_type_impl_js(&js, current_crate, &script.self_path, &root_path) {
            Ok(found) => snippets.extend(found),
            Err(error) => issues.push(error),
        }
    }
    let incomplete = (!issues.is_empty()).then(|| {
        format!(
            "incomplete search: type-alias implementation data could not be read ({})",
            issues.join("; ")
        )
    });
    (snippets, incomplete, missing_cached_asset)
}

fn is_void_html_tag(tag_name: &str) -> bool {
    matches!(
        tag_name.to_ascii_lowercase().as_str(),
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_text_html_tag(tag_name: &str) -> bool {
    matches!(
        tag_name.to_ascii_lowercase().as_str(),
        "script" | "style" | "textarea" | "title" | "xmp" | "iframe" | "noembed" | "noframes"
    )
}

fn find_raw_text_end(html: &str, start: usize, tag_name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let tag_bytes = tag_name.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && bytes.get(i + 1) == Some(&b'/')
            && bytes.len() >= i + 2 + tag_bytes.len()
            && bytes[i + 2..i + 2 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
            && bytes
                .get(i + 2 + tag_bytes.len())
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            && let Some(end) = find_tag_end(html, i + 2)
        {
            return Some(end + 1);
        }
        i += 1;
    }
    None
}

fn parse_tag_name(html: &str, name_start: usize, tag_end: usize) -> &str {
    let mut end = name_start;
    let bytes = html.as_bytes();
    while end < tag_end
        && !bytes[end].is_ascii_whitespace()
        && bytes[end] != b'/'
        && bytes[end] != b'>'
    {
        end += 1;
    }
    &html[name_start..end]
}

fn find_matching_close_tag(html: &str, open_tag_end: usize, tag_name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut depth = 1usize;
    let mut i = open_tag_end;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            let end = html[i + 4..].find("-->")?;
            i += 4 + end + 3;
            continue;
        }
        if !bytes
            .get(i + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/')
        {
            i += 1;
            continue;
        }
        let closing = bytes.get(i + 1) == Some(&b'/');
        let name_start = if closing { i + 2 } else { i + 1 };
        let end = find_tag_end(html, name_start)?;
        let current_name = parse_tag_name(html, name_start, end);
        let self_closing = !closing
            && (html[name_start..end].trim_end().ends_with('/') || is_void_html_tag(current_name));
        if current_name.eq_ignore_ascii_case(tag_name) {
            if closing {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            } else if !self_closing {
                depth += 1;
            }
        } else if !closing && !self_closing && is_raw_text_html_tag(current_name) {
            i = find_raw_text_end(html, end + 1, current_name)?;
            continue;
        }
        i = end + 1;
    }
    None
}

fn find_main_content_open(main: &str) -> Option<usize> {
    let bytes = main.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if main[i..].starts_with("<!--") {
            let end = main[i + 4..].find("-->")?;
            i += 4 + end + 3;
            continue;
        }
        if !bytes
            .get(i + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/')
        {
            i += 1;
            continue;
        }
        let closing = bytes.get(i + 1) == Some(&b'/');
        let name_start = if closing { i + 2 } else { i + 1 };
        let end = find_tag_end(main, name_start)?;
        if !closing {
            let tag = parse_tag_name(main, name_start, end);
            let attrs = &main[name_start + tag.len()..end];
            if tag.eq_ignore_ascii_case("section")
                && tag_attribute(attrs, "id") == Some("main-content")
            {
                return Some(end + 1);
            }
            if is_raw_text_html_tag(tag) {
                i = find_raw_text_end(main, end + 1, tag)?;
                continue;
            }
        }
        i = end + 1;
    }
    None
}

fn scan_main_content_direct_children(main: &str) -> MainContentLayout {
    let mut layout = MainContentLayout::default();
    let Some(body_start) = find_main_content_open(main) else {
        return layout;
    };
    let bytes = main.as_bytes();
    let mut i = body_start;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if main[i..].starts_with("<!--") {
            let Some(end) = main[i + 4..].find("-->") else {
                break;
            };
            i += 4 + end + 3;
            continue;
        }
        if !bytes
            .get(i + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/')
        {
            i += 1;
            continue;
        }
        let closing = bytes.get(i + 1) == Some(&b'/');
        let name_start = if closing { i + 2 } else { i + 1 };
        let Some(end) = find_tag_end(main, name_start) else {
            break;
        };
        let tag = parse_tag_name(main, name_start, end);
        if closing {
            if tag.eq_ignore_ascii_case("section") {
                layout.section_close_pos = Some(i);
                break;
            }
            i = end + 1;
            continue;
        }
        let attrs = &main[name_start + tag.len()..end];
        let self_closing = attrs.trim_end().ends_with('/') || is_void_html_tag(tag);
        if tag.eq_ignore_ascii_case("div")
            && tag_attribute(attrs, "id") == Some("implementations-list")
            && !self_closing
            && layout.implementations_list_close.is_none()
        {
            layout.implementations_list_close = find_matching_close_tag(main, end + 1, "div");
        } else if tag.eq_ignore_ascii_case("h2")
            && tag_attribute(attrs, "id") == Some("trait-implementations")
        {
            layout.trait_impls_pos.get_or_insert(i);
        } else if tag.eq_ignore_ascii_case("script") {
            layout.first_script_pos.get_or_insert(i);
            if let Some(self_path) = tag_attribute(attrs, "data-self-path")
                && !self_path.is_empty()
            {
                layout.scripts.push(TypeImplScript {
                    src: tag_attribute(attrs, "src").map(str::to_string),
                    self_path: self_path.to_string(),
                });
            }
        }
        if self_closing {
            i = end + 1;
        } else if is_raw_text_html_tag(tag) {
            let Some(after) = find_raw_text_end(main, end + 1, tag) else {
                break;
            };
            i = after;
        } else if let Some(close_pos) = find_matching_close_tag(main, end + 1, tag)
            && let Some(close_end) = find_tag_end(main, close_pos + 2)
        {
            i = close_end + 1;
        } else {
            break;
        }
    }
    layout
}

fn inject_type_alias_impls<'a>(
    main: &'a str,
    layout: &MainContentLayout,
    snippets: &[String],
) -> Cow<'a, str> {
    if snippets.is_empty() {
        return Cow::Borrowed(main);
    }
    let joined = snippets.concat();
    if let Some(close_pos) = layout.implementations_list_close {
        let mut out = String::with_capacity(main.len() + joined.len());
        out.push_str(&main[..close_pos]);
        out.push_str(&joined);
        out.push_str(&main[close_pos..]);
        return Cow::Owned(out);
    }
    if let Some(pos) = layout
        .trait_impls_pos
        .or(layout.first_script_pos)
        .or(layout.section_close_pos)
    {
        let block = format!(
            "<h2 id=\"implementations\" class=\"section-header\">Implementations<a href=\"#implementations\" class=\"anchor\">§</a></h2><div id=\"implementations-list\">{joined}</div>"
        );
        let mut out = String::with_capacity(main.len() + block.len());
        out.push_str(&main[..pos]);
        out.push_str(&block);
        out.push_str(&main[pos..]);
        return Cow::Owned(out);
    }
    Cow::Borrowed(main)
}

fn scan_member_matches(
    page: &Path,
    main: &str,
    members: &[String],
) -> Result<MemberMatchPlan, String> {
    let visitor = Arc::new(Mutex::new(MemberScanState::new(members)));
    let visitor_handle: Arc<Mutex<dyn HtmlVisitor>> =
        Arc::clone(&visitor) as Arc<Mutex<dyn HtmlVisitor>>;
    convert(
        main,
        ConversionOptions {
            extract_metadata: false,
            visitor: Some(visitor_handle),
            ..Default::default()
        },
    )
    .map_err(|error| format!("cannot scan {}: {error}", page.display()))?;
    let state = std::mem::take(&mut *visitor.lock().unwrap());
    Ok(state.plan)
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

#[derive(Debug, Default)]
struct MemberMatchPlan {
    target_keys: Vec<String>,
    saw_main_content: bool,
    searched_sections: Vec<Section>,
    matched_sections: HashSet<Section>,
    matched_impls: HashSet<usize>,
    matched_items: HashSet<(Section, Option<usize>, usize)>,
    matched_keys: HashSet<String>,
}

fn match_method_section(
    ctx: &NodeContext<'_>,
    section: Section,
    target_keys: &[String],
) -> Option<String> {
    let class = ctx
        .attributes()
        .get("class")
        .map(String::as_str)
        .unwrap_or("");
    if class.split_whitespace().any(|part| part == "trait-impl") {
        return None;
    }
    let id = ctx.attributes().get("id")?.as_str();
    let raw_name = match section {
        Section::RequiredMethods => id
            .strip_prefix("tymethod.")
            .or_else(|| id.strip_prefix("method."))?,
        Section::ProvidedMethods | Section::Implementations => id.strip_prefix("method.")?,
        _ => return None,
    };
    let key = identifier_key(strip_numeric_id_suffix(raw_name));
    target_keys
        .iter()
        .find(|target| target.as_str() == key.as_ref())
        .cloned()
}

fn searchable_section(ctx: &NodeContext<'_>, has_class: impl Fn(&str) -> bool) -> Option<Section> {
    if ctx.tag_name != "h2" || !has_class("section-header") {
        return None;
    }
    match ctx
        .attributes()
        .get("id")
        .and_then(|id| Section::from_rustdoc_id(id))
    {
        Some(
            section @ (Section::RequiredMethods
            | Section::ProvidedMethods
            | Section::Implementations),
        ) => Some(section),
        _ => None,
    }
}

#[derive(Debug)]
enum MemberContainer {
    Methods {
        depth: usize,
        section: Section,
        next_item: usize,
        last_bare_matched: bool,
    },
    Implementations {
        depth: usize,
    },
}

#[derive(Debug)]
struct MemberImplBlock {
    depth: usize,
    index: usize,
    items_depth: Option<usize>,
    next_item: usize,
    last_bare_matched: bool,
}

#[derive(Debug, Default)]
struct MemberDomCursor {
    content_depth: Option<usize>,
    current_section: Option<Section>,
    container: Option<MemberContainer>,
    next_impl_index: usize,
    impl_block: Option<MemberImplBlock>,
}

impl MemberDomCursor {
    fn try_enter_main_content(&mut self, ctx: &NodeContext<'_>) -> bool {
        if ctx.tag_name == "section"
            && ctx
                .attributes()
                .get("id")
                .is_some_and(|id| id == "main-content")
        {
            self.content_depth = Some(ctx.depth);
            true
        } else {
            false
        }
    }

    fn reset_top_level(&mut self) {
        self.container = None;
        self.impl_block = None;
    }

    fn try_enter_container(
        &mut self,
        ctx: &NodeContext<'_>,
        has_class: impl Fn(&str) -> bool,
    ) -> bool {
        if ctx.tag_name != "div" {
            return false;
        }
        if has_class("methods")
            && let Some(section @ (Section::RequiredMethods | Section::ProvidedMethods)) =
                self.current_section
        {
            self.container = Some(MemberContainer::Methods {
                depth: ctx.depth,
                section,
                next_item: 0,
                last_bare_matched: false,
            });
            return true;
        }
        if self.current_section == Some(Section::Implementations)
            && ctx
                .attributes()
                .get("id")
                .is_some_and(|id| id == "implementations-list")
        {
            self.container = Some(MemberContainer::Implementations { depth: ctx.depth });
            return true;
        }
        false
    }

    fn is_impl_list_child(&self, depth: usize) -> bool {
        matches!(
            self.container,
            Some(MemberContainer::Implementations { depth: list_depth }) if depth == list_depth + 1
        )
    }

    fn enter_impl_block(&mut self, depth: usize, keep: impl FnOnce(usize) -> bool) -> bool {
        self.impl_block = None;
        let index = self.next_impl_index;
        self.next_impl_index += 1;
        if !keep(index) {
            return false;
        }
        self.impl_block = Some(MemberImplBlock {
            depth,
            index,
            items_depth: None,
            next_item: 0,
            last_bare_matched: false,
        });
        true
    }

    fn try_enter_impl_items(
        &mut self,
        ctx: &NodeContext<'_>,
        has_class: impl Fn(&str) -> bool,
    ) -> bool {
        if let Some(block) = &mut self.impl_block
            && block.items_depth.is_none()
            && ctx.depth == block.depth + 1
            && ctx.tag_name == "div"
            && has_class("impl-items")
        {
            block.items_depth = Some(ctx.depth);
            block.last_bare_matched = false;
            return true;
        }
        false
    }

    fn item_slot(
        &mut self,
        depth: usize,
    ) -> Option<(Section, Option<usize>, &mut usize, &mut bool)> {
        match &mut self.container {
            Some(MemberContainer::Methods {
                depth: container_depth,
                section,
                next_item,
                last_bare_matched,
            }) if depth == *container_depth + 1 => {
                Some((*section, None, next_item, last_bare_matched))
            }
            Some(MemberContainer::Implementations { .. }) => {
                let block = self.impl_block.as_mut()?;
                if block.items_depth.is_some_and(|d| depth == d + 1) {
                    Some((
                        Section::Implementations,
                        Some(block.index),
                        &mut block.next_item,
                        &mut block.last_bare_matched,
                    ))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn exit(&mut self, depth: usize) {
        if self.content_depth == Some(depth) {
            self.content_depth = None;
            self.current_section = None;
            self.container = None;
            self.impl_block = None;
            return;
        }
        if let Some(block) = &mut self.impl_block {
            if block.items_depth == Some(depth) {
                block.items_depth = None;
                block.last_bare_matched = false;
            }
            if block.depth == depth {
                self.impl_block = None;
            }
        }
        if self
            .container
            .as_ref()
            .is_some_and(|container| match container {
                MemberContainer::Methods { depth: d, .. }
                | MemberContainer::Implementations { depth: d } => *d == depth,
            })
        {
            self.container = None;
        }
    }
}

#[derive(Debug)]
struct ScanMethodToggle {
    depth: usize,
    section: Section,
    impl_index: Option<usize>,
    item_index: usize,
}

#[derive(Debug, Default)]
struct MemberScanState {
    plan: MemberMatchPlan,
    cursor: MemberDomCursor,
    method_toggle: Option<ScanMethodToggle>,
}

impl MemberScanState {
    fn new(members: &[String]) -> Self {
        let mut target_keys = Vec::with_capacity(members.len());
        for member in members {
            let key = identifier_key(member).into_owned();
            if !target_keys.contains(&key) {
                target_keys.push(key);
            }
        }
        Self {
            plan: MemberMatchPlan {
                target_keys,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn record_match(
        &mut self,
        section: Section,
        impl_index: Option<usize>,
        item_index: usize,
        key: String,
    ) {
        self.plan.matched_sections.insert(section);
        if let Some(impl_index) = impl_index {
            self.plan.matched_impls.insert(impl_index);
        }
        self.plan
            .matched_items
            .insert((section, impl_index, item_index));
        self.plan.matched_keys.insert(key);
    }
}

impl HtmlVisitor for MemberScanState {
    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        if excluded_ui(ctx)
            || matches!(ctx.tag_name.as_ref(), "head" | "script" | "style" | "aside")
        {
            return VisitResult::Skip;
        }
        let class = ctx
            .attributes()
            .get("class")
            .map(String::as_str)
            .unwrap_or("");
        let has_class = |name: &str| class.split_whitespace().any(|part| part == name);

        let Some(content_depth) = self.cursor.content_depth else {
            if self.cursor.try_enter_main_content(ctx) {
                self.plan.saw_main_content = true;
            }
            return VisitResult::Continue;
        };

        if ctx.depth == content_depth + 1 {
            self.cursor.reset_top_level();
            self.method_toggle = None;
            if ctx.tag_name == "h2" && has_class("section-header") {
                self.cursor.current_section = searchable_section(ctx, has_class);
                if let Some(section) = self.cursor.current_section
                    && !self.plan.searched_sections.contains(&section)
                {
                    self.plan.searched_sections.push(section);
                }
                return VisitResult::Skip;
            }
            return if self.cursor.try_enter_container(ctx, has_class) {
                VisitResult::Continue
            } else {
                VisitResult::Skip
            };
        }

        if let Some(toggle) = &self.method_toggle {
            if ctx.depth == toggle.depth + 1 {
                return if ctx.tag_name == "summary" {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.depth == toggle.depth + 2 && ctx.tag_name == "section" {
                let (section, impl_index, item_index) =
                    (toggle.section, toggle.impl_index, toggle.item_index);
                if let Some(key) = match_method_section(ctx, section, &self.plan.target_keys) {
                    self.record_match(section, impl_index, item_index, key);
                }
            }
            return VisitResult::Skip;
        }

        if self.cursor.is_impl_list_child(ctx.depth) {
            self.method_toggle = None;
            return if ctx.tag_name == "details" && self.cursor.enter_impl_block(ctx.depth, |_| true)
            {
                VisitResult::Continue
            } else {
                VisitResult::Skip
            };
        }
        if self.cursor.try_enter_impl_items(ctx, has_class) {
            return VisitResult::Continue;
        }
        if let Some((section, impl_index, next_item, _)) = self.cursor.item_slot(ctx.depth) {
            if ctx.tag_name == "details" {
                let item_index = *next_item;
                *next_item += 1;
                self.method_toggle = Some(ScanMethodToggle {
                    depth: ctx.depth,
                    section,
                    impl_index,
                    item_index,
                });
                return VisitResult::Continue;
            }
            if ctx.tag_name == "section" {
                let item_index = *next_item;
                *next_item += 1;
                if let Some(key) = match_method_section(ctx, section, &self.plan.target_keys) {
                    self.record_match(section, impl_index, item_index, key);
                }
            }
        }
        VisitResult::Skip
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>, _: &str) -> VisitResult {
        if self.cursor.content_depth == Some(ctx.depth)
            || self
                .method_toggle
                .as_ref()
                .is_some_and(|toggle| toggle.depth == ctx.depth)
        {
            self.method_toggle = None;
        }
        self.cursor.exit(ctx.depth);
        VisitResult::Continue
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TypeIdentity {
    text: String,
    title: String,
}

#[derive(Debug)]
struct MemberRenderState {
    is_trait_page: bool,
    signatures_only: bool,
    plan: MemberMatchPlan,
    cursor: MemberDomCursor,
    in_declaration: bool,
    in_trait_decl_depth: Option<usize>,
    docblock_depth: Option<usize>,
    signature_header_depth: Option<usize>,
    trait_decl_raw: String,
    trait_decl_link_start: Option<usize>,
    trait_decl_links: Vec<(usize, TypeIdentity)>,
    type_identities: Vec<TypeIdentity>,
    seen_identities: HashSet<TypeIdentity>,
}

impl MemberRenderState {
    fn new(is_trait_page: bool, signatures_only: bool, plan: MemberMatchPlan) -> Self {
        Self {
            is_trait_page,
            signatures_only,
            plan,
            cursor: MemberDomCursor::default(),
            in_declaration: false,
            in_trait_decl_depth: None,
            docblock_depth: None,
            signature_header_depth: None,
            trait_decl_raw: String::new(),
            trait_decl_link_start: None,
            trait_decl_links: Vec::new(),
            type_identities: Vec::new(),
            seen_identities: HashSet::new(),
        }
    }

    fn note_link_start(&mut self) {
        if self.in_trait_decl_depth.is_some() {
            self.trait_decl_link_start = Some(self.trait_decl_raw.len());
        }
    }

    fn record_trait_decl_text(&mut self, text: &str) {
        if self.in_trait_decl_depth.is_some() {
            self.trait_decl_raw.push_str(text);
        }
    }

    fn push_type_identity(&mut self, identity: TypeIdentity) {
        if self.seen_identities.insert(identity.clone()) {
            self.type_identities.push(identity);
        }
    }

    fn record_link(
        &mut self,
        ctx: &NodeContext<'_>,
        href: &str,
        rendered: &str,
        title: Option<&str>,
    ) {
        let Some(title) = title.map(str::trim).filter(|value| !value.is_empty()) else {
            self.trait_decl_link_start = None;
            return;
        };
        let display = rendered.trim();
        if display.is_empty() {
            self.trait_decl_link_start = None;
            return;
        }
        let is_self_fn_anchor = href.starts_with('#')
            && ctx
                .attributes()
                .get("class")
                .is_some_and(|classes| classes.split_whitespace().any(|class| class == "fn"));
        if is_self_fn_anchor {
            self.trait_decl_link_start = None;
            return;
        }
        let identity = TypeIdentity {
            text: display.to_string(),
            title: title.to_string(),
        };
        if self.in_trait_decl_depth.is_some() {
            let offset = self
                .trait_decl_link_start
                .take()
                .unwrap_or(self.trait_decl_raw.len());
            self.trait_decl_links.push((offset, identity));
        } else if self.signature_header_depth.is_some() {
            self.push_type_identity(identity);
        }
    }

    fn commit_trait_decl_links(&mut self) {
        if self.trait_decl_links.is_empty() && self.trait_decl_raw.is_empty() {
            return;
        }
        let header_end = strip_trait_body(&self.trait_decl_raw).len();
        let pending = std::mem::take(&mut self.trait_decl_links);
        self.trait_decl_raw.clear();
        self.trait_decl_link_start = None;
        for (offset, identity) in pending {
            if offset < header_end {
                self.push_type_identity(identity);
            }
        }
    }

    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        let class = ctx
            .attributes()
            .get("class")
            .map(String::as_str)
            .unwrap_or("");
        let has_class = |name: &str| class.split_whitespace().any(|part| part == name);

        let Some(content_depth) = self.cursor.content_depth else {
            if self.cursor.try_enter_main_content(ctx) {
                self.in_declaration = true;
            }
            return VisitResult::Continue;
        };

        if ctx.depth == content_depth + 1 {
            self.commit_trait_decl_links();
            self.in_trait_decl_depth = None;
            self.docblock_depth = None;
            self.signature_header_depth = None;
            self.cursor.reset_top_level();

            if ctx.tag_name == "div" && has_class("main-heading") {
                self.cursor.current_section = None;
                return VisitResult::Continue;
            }
            if ctx.tag_name == "pre" && has_class("item-decl") {
                if self.is_trait_page && self.in_declaration {
                    self.in_trait_decl_depth = Some(ctx.depth);
                    return VisitResult::Continue;
                }
                return VisitResult::Skip;
            }
            if self.in_declaration
                && ((ctx.tag_name == "span" && has_class("item-info"))
                    || (ctx.tag_name == "div" && has_class("impl-restriction")))
            {
                return VisitResult::Continue;
            }
            if (ctx.tag_name == "details" && (has_class("top-doc") || has_class("big-toggle")))
                || (ctx.tag_name == "h2" && has_class("section-header"))
            {
                self.in_declaration = false;
            }
            if ctx.tag_name == "h2" && has_class("section-header") {
                if let Some(section) = searchable_section(ctx, has_class)
                    && self.plan.matched_sections.contains(&section)
                {
                    self.cursor.current_section = Some(section);
                    return VisitResult::Continue;
                }
                self.cursor.current_section = None;
                return VisitResult::Skip;
            }
            return if self.cursor.try_enter_container(ctx, has_class) {
                VisitResult::Continue
            } else {
                VisitResult::Skip
            };
        }

        if self.in_trait_decl_depth.is_some() {
            return if ctx.tag_name == "details" && has_class("type-contents-toggle") {
                VisitResult::Skip
            } else {
                VisitResult::Continue
            };
        }

        if self.cursor.is_impl_list_child(ctx.depth) {
            return if ctx.tag_name == "details"
                && self
                    .cursor
                    .enter_impl_block(ctx.depth, |index| self.plan.matched_impls.contains(&index))
            {
                VisitResult::Continue
            } else {
                VisitResult::Skip
            };
        }
        if self.cursor.try_enter_impl_items(ctx, has_class) {
            return VisitResult::Continue;
        }
        if let Some((section, impl_index, next_item, last_bare_matched)) =
            self.cursor.item_slot(ctx.depth)
        {
            if ctx.tag_name == "details" {
                let item_index = *next_item;
                *next_item += 1;
                *last_bare_matched = false;
                return if self
                    .plan
                    .matched_items
                    .contains(&(section, impl_index, item_index))
                {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.tag_name == "section" {
                let item_index = *next_item;
                *next_item += 1;
                let matched = self
                    .plan
                    .matched_items
                    .contains(&(section, impl_index, item_index));
                *last_bare_matched = matched;
                return if matched {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.tag_name == "span" && has_class("item-info") {
                return if *last_bare_matched {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            *last_bare_matched = false;
            return VisitResult::Skip;
        }

        if ctx.tag_name == "div" && has_class("docblock") {
            if self.signatures_only {
                return VisitResult::Skip;
            }
            if self.docblock_depth.is_none() {
                self.docblock_depth = Some(ctx.depth);
            }
            return VisitResult::Continue;
        }
        if self.docblock_depth.is_none()
            && self.signature_header_depth.is_none()
            && has_class("code-header")
            && ((ctx.tag_name == "h3"
                && self
                    .cursor
                    .impl_block
                    .as_ref()
                    .is_some_and(|block| block.items_depth.is_none()))
                || (ctx.tag_name == "h4" && self.cursor.container.is_some()))
        {
            self.signature_header_depth = Some(ctx.depth);
        }
        VisitResult::Continue
    }

    fn visit_code_block(&mut self, code: &str) -> Option<VisitResult> {
        if self.in_trait_decl_depth.is_some() {
            self.commit_trait_decl_links();
            return Some(VisitResult::Custom(format_trait_header(code)));
        }
        None
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>) {
        if self.docblock_depth == Some(ctx.depth) {
            self.docblock_depth = None;
        }
        if self.signature_header_depth == Some(ctx.depth) {
            self.signature_header_depth = None;
        }
        if self.cursor.content_depth == Some(ctx.depth) {
            self.commit_trait_decl_links();
            self.in_declaration = false;
            self.in_trait_decl_depth = None;
            self.docblock_depth = None;
            self.signature_header_depth = None;
        } else if self.in_trait_decl_depth == Some(ctx.depth) {
            self.commit_trait_decl_links();
            self.in_trait_decl_depth = None;
        }
        self.cursor.exit(ctx.depth);
    }
}

fn inline_code_span(text: &str) -> String {
    let delimiter = "`".repeat(
        text.split(|character| character != '`')
            .map(str::len)
            .max()
            .unwrap_or(0)
            + 1,
    );
    if text.starts_with('`') || text.ends_with('`') {
        format!("{delimiter} {text} {delimiter}")
    } else {
        format!("{delimiter}{text}{delimiter}")
    }
}

fn append_type_identities(content: &mut String, identities: &[TypeIdentity]) {
    if identities.is_empty() {
        return;
    }
    content.push_str("\n## Referenced Types (rustdoc identities)\n\n");
    for identity in identities {
        content.push_str("- ");
        content.push_str(&inline_code_span(&identity.text));
        content.push_str(" -> ");
        content.push_str(&inline_code_span(&identity.title));
        content.push('\n');
    }
}

fn format_trait_header(code: &str) -> String {
    let stripped = strip_trait_body(code).trim();
    let header = stripped.replace("\n\nwhere", "\nwhere");
    let fence_len = header
        .split(|ch| ch != '`')
        .map(str::len)
        .max()
        .unwrap_or(0)
        .max(2)
        + 1;
    let fence = "`".repeat(fence_len);
    format!("\n\n{fence}rust\n{header}\n{fence}\n\n")
}

fn strip_trait_body(code: &str) -> &str {
    let trimmed = code.trim_end();
    if !trimmed.ends_with('}') {
        return trimmed;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut last_top_open = None;
    let mut last_top_close = None;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                let mut comment_depth = 1usize;
                while i < bytes.len() && comment_depth > 0 {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        comment_depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        comment_depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'r' => {
                let mut j = i + 1;
                while bytes.get(j) == Some(&b'#') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'"') {
                    let hashes = j - (i + 1);
                    i = j + 1;
                    while i < bytes.len() {
                        if bytes[i] == b'"'
                            && bytes
                                .get(i + 1..i + 1 + hashes)
                                .is_some_and(|slice| slice.iter().all(|&b| b == b'#'))
                        {
                            i += 1 + hashes;
                            break;
                        }
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                if bytes.get(i + 1) == Some(&b'\\') {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i = (i + 2).min(bytes.len());
                        } else if bytes[i] == b'\'' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                } else if let Some(ch) = trimmed[i + 1..].chars().next()
                    && bytes.get(i + 1 + ch.len_utf8()) == Some(&b'\'')
                {
                    i += 1 + ch.len_utf8() + 1;
                } else {
                    i += 1;
                }
            }
            b'{' => {
                if brace_depth == 0 {
                    last_top_open = Some(i);
                }
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                if brace_depth > 0 {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        last_top_close = Some(i);
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if let (Some(open), Some(close)) = (last_top_open, last_top_close)
        && close + 1 == trimmed.len()
    {
        return trimmed[..open].trim_end();
    }
    trimmed
}

#[derive(Debug)]
enum PageFilter {
    Sections(SectionFilterState),
    Members(Box<MemberRenderState>),
}

// Rustdoc links type names inside signatures. Keep their text inside code.
#[derive(Debug, Default)]
struct CodeLinks {
    depth: usize,
    link_text: Option<String>,
    raw_code: Option<String>,
    skip_ui: bool,
    page_filter: Option<PageFilter>,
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
        if let Some(PageFilter::Members(state)) = &mut self.page_filter
            && let Some(result) = state.visit_code_block(code)
        {
            return result;
        }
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
        if let Some(filter) = &mut self.page_filter {
            let result = match filter {
                PageFilter::Sections(state) => state.visit_element_start(ctx),
                PageFilter::Members(state) => state.visit_element_start(ctx),
            };
            match result {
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
            if let Some(PageFilter::Members(state)) = &mut self.page_filter {
                state.note_link_start();
            }
            self.link_text = Some(String::new());
        }
        VisitResult::Continue
    }

    fn visit_text(&mut self, _: &NodeContext<'_>, text: &str) -> VisitResult {
        if let Some(link_text) = &mut self.link_text {
            link_text.push_str(text);
        }
        if let Some(PageFilter::Members(state)) = &mut self.page_filter {
            state.record_trait_decl_text(text);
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
            if let Some(PageFilter::Members(state)) = &mut self.page_filter {
                state.trait_decl_link_start = None;
            }
        }
        if code_node(ctx) {
            self.depth -= 1;
        }
        if let Some(filter) = &mut self.page_filter {
            match filter {
                PageFilter::Sections(state) => {
                    if let Some(result) = state.visit_element_end(ctx) {
                        return result;
                    }
                }
                PageFilter::Members(state) => state.visit_element_end(ctx),
            }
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
        ctx: &NodeContext<'_>,
        href: &str,
        text: &str,
        title: Option<&str>,
    ) -> VisitResult {
        if self.depth > 0 {
            let rendered = self.link_text.take().unwrap_or_else(|| text.into());
            if let Some(PageFilter::Members(state)) = &mut self.page_filter {
                state.record_link(ctx, href, &rendered, title);
            }
            VisitResult::Custom(rendered)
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

    #[test]
    fn strip_trait_body_handles_const_braces_comments_strings_chars_and_lifetimes() {
        assert_eq!(
            strip_trait_body("pub trait Itertools: Iterator {\n    fn a(&self);\n}\n"),
            "pub trait Itertools: Iterator"
        );
        assert_eq!(
            strip_trait_body(
                "pub unsafe trait Complex<'a, const N: usize = { 1 + 1 }>: 'a + 'static\n\nwhere\n    [u8; { 2 + 2 }]: Sized,\n\n{\n    const S: &str = \"}\";\n    const R: &str = r#\"}\"#;\n    const C: char = '{';\n    const E: char = '\\u{7b}';\n    // }\n    /* { /* } */ */\n    fn run(&'a self);\n}"
            ),
            "pub unsafe trait Complex<'a, const N: usize = { 1 + 1 }>: 'a + 'static\n\nwhere\n    [u8; { 2 + 2 }]: Sized,"
        );
        assert_eq!(
            strip_trait_body("pub trait Alias = Send + Sync;"),
            "pub trait Alias = Send + Sync;"
        );
        let formatted = format_trait_header(
            "pub trait WithWhere<T>\n\nwhere\n    T: Clone,\n\n{\n    fn f(&self);\n}",
        );
        assert_eq!(
            formatted,
            "\n\n```rust\npub trait WithWhere<T>\nwhere\n    T: Clone,\n```\n\n"
        );
    }

    #[test]
    fn html_member_filtering_selects_exact_trait_and_inherent_methods_with_conditions() {
        let trait_html = r##"<html><body><main><div class="width-limiter"><section id="main-content" class="content">
            <div class="main-heading"><div class="rustdoc-breadcrumbs"><a href="index.html">demo</a></div><h1>Trait <span class="trait">FromDer</span></h1><span class="sub-heading"><a class="src" href="../src/demo/lib.rs.html#1-30">Source</a></span></div>
            <pre class="rust item-decl"><code>pub trait FromDer&lt;'a, E = Error&gt;: <a class="trait" href="trait.Sized.html">Sized</a><div class="where">where
    E: Clone,</div>{
<details class="toggle type-contents-toggle"><summary class="hideme"><span>Show 50 methods</span></summary>    fn other(&amp;self);
    fn from_der(bytes: &amp;'a [u8]) -&gt; Result&lt;Self, E&gt;;
</details>}</code></pre>
            <span class="item-info"><div class="stab portability">Available on feature <code>der</code>.</div></span>
            <div class="impl-restriction">Cannot be implemented outside crate.</div>
            <details class="toggle top-doc" open><div class="docblock"><p>Trait prose.</p><section id="tymethod.forged" class="method"><h4 class="code-header">fn forged()</h4></section></div></details>
            <h2 id="required-methods" class="section-header">Required Methods<a href="#required-methods" class="anchor">§</a></h2>
            <div class="methods">
                <details class="toggle method-toggle" open><summary><section id="tymethod.skip_me" class="method"><h4 class="code-header">fn skip_me(&amp;self)</h4></section></summary><div class="docblock"><p>Skipped required doc.</p></div></details>
                <details class="toggle method-toggle" open><summary><section id="tymethod.from_der" class="method"><a class="src rightside" href="../src/demo/lib.rs.html#10">Source</a><h4 class="code-header">fn <a href="#tymethod.from_der" class="fn">from_der</a>(bytes: &amp;'a [u8]) -&gt; Result&lt;Self, E&gt;</h4></section><span class="item-info"><div class="stab deprecated">Deprecated: use parse</div></span></summary><div class="docblock"><p>Parses DER bytes.</p><section id="method.forged_in_doc" class="method"><h4 class="code-header">fn forged_in_doc()</h4></section></div></details>
                <section id="tymethod.match" class="method deprecated"><a class="src rightside" href="../src/demo/lib.rs.html#12">Source</a><h4 class="code-header">fn <a href="#tymethod.match" class="fn">match</a>(&amp;self)</h4></section><span class="item-info"><div class="stab deprecated">Deprecated bare</div></span>
                <section id="tymethod.unmatched_bare" class="method"><h4 class="code-header">fn unmatched_bare(&amp;self)</h4></section><span class="item-info"><div class="stab deprecated">Unmatched bare badge</div></span>
            </div>
            <h2 id="provided-methods" class="section-header">Provided Methods<a href="#provided-methods" class="anchor">§</a></h2>
            <div class="methods">
                <details class="toggle method-toggle" open><summary><section id="method.café" class="method"><a class="src rightside" href="../src/demo/lib.rs.html#20">Source</a><h4 class="code-header">fn <a href="#method.café" class="fn">café</a>(&amp;self)<div class="where">where
    Self: Send,</div></h4></section></summary><span class="item-info"><div class="stab portability">Portability after summary</div></span><div class="docblock"><p>Unicode provided doc.</p></div></details>
            </div>
            <h2 id="implementations" class="section-header">Implementations<a href="#implementations" class="anchor">§</a></h2>
            <div id="implementations-list">
                <details class="toggle implementors-toggle" open><summary><section id="impl-dyn+FromDer" class="impl"><h3 class="code-header">impl dyn FromDer&lt;'_&gt;</h3></section></summary><div class="impl-items"><section id="method.on_dyn" class="method"><h4 class="code-header">pub fn on_dyn(&amp;self)</h4></section></div></details>
            </div>
            <h2 id="foreign-impls" class="section-header">Implementations on Foreign Types<a href="#foreign-impls" class="anchor">§</a></h2>
            <div id="foreign-impls-list"><details class="toggle implementors-toggle" open><summary><section id="impl-FromDer-for-BTreeSet" class="impl"><h3 class="code-header">impl FromDer for BTreeSet</h3></section></summary><div class="impl-items"><section id="method.from_der" class="method"><h4 class="code-header">fn from_der(foreign: bool)</h4></section></div></details></div>
        </section></div></main></body></html>"##;

        let res = markdown_members_from_html(
            Path::new("trait.FromDer.html"),
            trait_html,
            &["from_der".into()],
            false,
        )
        .unwrap();
        assert_eq!(res.matched_members, vec!["from_der"]);
        assert_eq!(res.included_sections, vec![Section::RequiredMethods]);
        assert_eq!(
            res.searched_sections,
            vec![
                Section::RequiredMethods,
                Section::ProvidedMethods,
                Section::Implementations
            ]
        );
        assert!(
            res.content
                .contains("pub trait FromDer<'a, E = Error>: Sized\nwhere\n    E: Clone,"),
            "{}",
            res.content
        );
        assert!(
            res.content.contains("Available on feature"),
            "{}",
            res.content
        );
        assert!(
            res.content.contains("Cannot be implemented outside crate."),
            "{}",
            res.content
        );
        assert!(
            res.content.contains("## Required Methods"),
            "{}",
            res.content
        );
        assert!(
            res.content
                .contains("fn from_der(bytes: &'a [u8]) -> Result<Self, E>"),
            "{}",
            res.content
        );
        assert!(
            res.content.contains("Deprecated: use parse"),
            "{}",
            res.content
        );
        assert!(res.content.contains("Parses DER bytes."), "{}", res.content);
        assert!(!res.content.contains("Trait prose."), "{}", res.content);
        assert!(!res.content.contains("fn other(&self)"), "{}", res.content);
        assert!(!res.content.contains("skip_me"), "{}", res.content);
        assert!(
            !res.content.contains("Unmatched bare badge"),
            "{}",
            res.content
        );
        assert!(
            !res.content.contains("## Provided Methods"),
            "{}",
            res.content
        );
        assert!(!res.content.contains("BTreeSet"), "{}", res.content);
        assert!(!res.content.contains("foreign: bool"), "{}", res.content);

        // Raw identifier + NFD Unicode + impl dyn Trait + signatures-only.
        let multi = markdown_members_from_html(
            Path::new("trait.FromDer.html"),
            trait_html,
            &["r#match".into(), "cafe\u{0301}".into(), "on_dyn".into()],
            true,
        )
        .unwrap();
        assert_eq!(multi.matched_members, vec!["match", "café", "on_dyn"]);
        assert_eq!(
            multi.included_sections,
            vec![
                Section::RequiredMethods,
                Section::ProvidedMethods,
                Section::Implementations
            ]
        );
        assert!(
            multi.content.contains("fn match(&self)"),
            "{}",
            multi.content
        );
        assert!(
            multi.content.contains("Deprecated bare"),
            "{}",
            multi.content
        );
        assert!(
            multi.content.contains("fn café(&self) where Self: Send,"),
            "{}",
            multi.content
        );
        assert!(
            multi.content.contains("Portability after summary"),
            "{}",
            multi.content
        );
        assert!(
            !multi.content.contains("Unicode provided doc."),
            "{}",
            multi.content
        );
        assert!(
            multi.content.contains("impl dyn FromDer<'_>"),
            "{}",
            multi.content
        );
        assert!(
            multi.content.contains("pub fn on_dyn(&self)"),
            "{}",
            multi.content
        );

        // Forged methods inside docblocks are never matched.
        let forged = markdown_members_from_html(
            Path::new("trait.FromDer.html"),
            trait_html,
            &["forged".into(), "forged_in_doc".into()],
            false,
        )
        .unwrap();
        assert!(forged.matched_members.is_empty());
        assert!(forged.included_sections.is_empty());

        // Struct with multiple inherent impls (two defining `new` with deduplicated IDs, one unrelated),
        // associated consts, deref-methods, trait-implementations, and blanket-implementations.
        let struct_html = r##"<html><body><main><div class="width-limiter"><section id="main-content" class="content">
            <div class="main-heading"><h1>Struct <span class="struct">Multi</span></h1><span class="sub-heading"><a class="src" href="../src/demo/lib.rs.html#1">Source</a></span></div>
            <pre class="rust item-decl"><code>pub struct Multi&lt;T&gt; { pub hidden_in_member_view: T }</code></pre>
            <span class="item-info"><div class="stab deprecated">Deprecated struct</div></span>
            <h2 id="fields" class="fields section-header">Fields<a href="#fields" class="anchor">§</a></h2>
            <span id="structfield.hidden_in_member_view" class="structfield section-header"><code>hidden_in_member_view: T</code></span>
            <span class="item-info"><div class="stab deprecated">Deprecated field leak</div></span>
            <span class="item-info"><div class="stab portability">Field portability leak</div></span>
            <h2 id="implementations" class="section-header">Implementations<a href="#implementations" class="anchor">§</a></h2>
            <div id="implementations-list">
                <section id="impl-empty" class="impl"><h3 class="code-header">impl Empty</h3></section>
                <details class="toggle implementors-toggle" open><summary><section id="impl-Multi-u8" class="impl"><a class="src rightside" href="../src/demo/lib.rs.html#10-20">Source</a><h3 class="code-header">impl&lt;T&gt; Multi&lt;T&gt;<div class="where">where
    T: AsRef&lt;str&gt; + ?Sized,</div></h3><div class="docblock"><p>Impl doc u8.</p></div></section></summary>
                    <div class="impl-items">
                        <details class="toggle" open><summary><section id="associatedconstant.new" class="associatedconstant"><h4 class="code-header">pub const new: usize = 0</h4></section></summary><div class="docblock"><p>Const doc.</p></div></details>
                        <details class="toggle method-toggle" open><summary><section id="method.new" class="method"><a class="src rightside" href="../src/demo/lib.rs.html#12">Source</a><h4 class="code-header">pub fn new(x: &amp;T) -&gt; Self</h4></section></summary><div class="docblock"><p>First new doc.</p></div></details>
                        <section id="method.other" class="method"><h4 class="code-header">pub fn other(&amp;self)</h4></section>
                    </div>
                </details>
                <details class="toggle implementors-toggle" open><summary><section id="impl-Multi-skip" class="impl"><h3 class="code-header">impl Multi&lt;bool&gt;</h3></section></summary>
                    <div class="impl-items"><section id="method.only_bool" class="method"><h4 class="code-header">pub fn only_bool(&amp;self)</h4></section></div>
                </details>
                <details class="toggle implementors-toggle" open><summary><section id="impl-Multi-u16" class="impl"><a class="src rightside" href="../src/demo/lib.rs.html#30-40">Source</a><h3 class="code-header">impl Multi&lt;u16&gt;</h3></section></summary>
                    <div class="impl-items"><section id="method.new-1" class="method"><a class="src rightside" href="../src/demo/lib.rs.html#32">Source</a><h4 class="code-header">pub fn new(x: u16) -&gt; Self</h4></section></div>
                </details>
            </div>
            <details class="toggle big-toggle" open><summary><h2 id="deref-methods-%5Bu8%5D" class="section-header"><span>Methods from Deref&lt;Target = [u8]&gt;</span></h2></summary><div class="impl-items"><section id="method.len" class="method"><h4 class="code-header">pub fn len(&amp;self) -&gt; usize</h4></section></div></details>
            <h2 id="trait-implementations" class="section-header">Trait Implementations</h2><div id="trait-implementations-list"><section id="method.fmt" class="method trait-impl"><h4 class="code-header">fn fmt(&amp;self)</h4></section></div>
            <h2 id="blanket-implementations" class="section-header">Blanket Implementations</h2><div id="blanket-implementations-list"><section id="method.into" class="method trait-impl"><h4 class="code-header">fn into(self)</h4></section></div>
        </section></div></main></body></html>"##;

        let both = markdown_members_from_html(
            Path::new("struct.Multi.html"),
            struct_html,
            &["new".into()],
            false,
        )
        .unwrap();
        assert_eq!(both.matched_members, vec!["new"]);
        assert_eq!(both.included_sections, vec![Section::Implementations]);
        assert!(
            both.content.contains("Deprecated struct"),
            "{}",
            both.content
        );
        assert!(
            !both.content.contains("hidden_in_member_view"),
            "{}",
            both.content
        );
        assert!(
            both.content
                .contains("impl<T> Multi<T> where T: AsRef<str> + ?Sized,"),
            "{}",
            both.content
        );
        assert!(both.content.contains("Impl doc u8."), "{}", both.content);
        assert!(
            both.content.contains("pub fn new(x: &T) -> Self"),
            "{}",
            both.content
        );
        assert!(both.content.contains("First new doc."), "{}", both.content);
        assert!(both.content.contains("impl Multi<u16>"), "{}", both.content);
        assert!(
            both.content.contains("pub fn new(x: u16) -> Self"),
            "{}",
            both.content
        );
        assert!(!both.content.contains("impl Empty"), "{}", both.content);
        assert!(
            !both.content.contains("impl Multi<bool>"),
            "{}",
            both.content
        );
        assert!(!both.content.contains("pub const new"), "{}", both.content);
        assert!(!both.content.contains("pub fn other"), "{}", both.content);
        assert!(
            !both.content.contains("Deprecated field leak"),
            "{}",
            both.content
        );
        assert!(
            !both.content.contains("Field portability leak"),
            "{}",
            both.content
        );

        let sig_only = markdown_members_from_html(
            Path::new("struct.Multi.html"),
            struct_html,
            &["new".into()],
            true,
        )
        .unwrap();
        assert!(
            !sig_only.content.contains("Impl doc u8."),
            "{}",
            sig_only.content
        );
        assert!(
            !sig_only.content.contains("First new doc."),
            "{}",
            sig_only.content
        );
        assert!(
            sig_only.content.contains("Deprecated struct"),
            "{}",
            sig_only.content
        );
        assert!(
            !sig_only.content.contains("Deprecated field leak"),
            "{}",
            sig_only.content
        );
        assert!(
            !sig_only.content.contains("Field portability leak"),
            "{}",
            sig_only.content
        );

        // Deref / trait impl / blanket impl methods are not matched.
        let outside = markdown_members_from_html(
            Path::new("struct.Multi.html"),
            struct_html,
            &["len".into(), "fmt".into(), "into".into()],
            false,
        )
        .unwrap();
        assert!(outside.matched_members.is_empty());
        assert_eq!(outside.searched_sections, vec![Section::Implementations]);

        let err = markdown_members_from_html(
            Path::new("broken.html"),
            "<main><pre>pub struct Broken;</pre></main>",
            &["new".into()],
            false,
        )
        .unwrap_err();
        assert!(err.contains("has no rustdoc main-content section"), "{err}");
    }

    #[test]
    fn member_type_identities_keep_selected_signature_titles_and_exclude_noise() {
        // 1. Struct method: SpanTrace::status + blake3-style non-importable alias + unlinked type
        //    + docblock/badge/tooltip/same-name collision guards.
        let struct_html = r##"<html><body><main><div class="width-limiter"><section id="main-content" class="content">
            <div class="main-heading"><h1>Struct <span class="struct">SpanTrace</span></h1></div>
            <pre class="rust item-decl"><code>pub struct SpanTrace { inner: <a class="struct" href="struct.DeclOnly.html" title="struct demo::DeclOnly">DeclOnly</a> }</code></pre>
            <span class="item-info"><div class="stab deprecated">See <code><a class="struct" href="struct.BadgeOnly.html" title="struct demo::BadgeOnly">BadgeOnly</a></code></div></span>
            <h2 id="implementations" class="section-header">Implementations<a href="#implementations" class="anchor">§</a></h2>
            <div id="implementations-list">
                <details class="toggle implementors-toggle" open><summary><section id="impl-SpanTrace" class="impl"><h3 class="code-header">impl <a class="struct" href="struct.SpanTrace.html" title="struct tracing_error::SpanTrace">SpanTrace</a></h3><div class="docblock"><p>Impl doc <code><a class="struct" href="struct.ImplDocOnly.html" title="struct demo::ImplDocOnly">ImplDocOnly</a></code></p></div></section></summary>
                    <div class="impl-items">
                        <details class="toggle method-toggle" open><summary><section id="method.status" class="method"><h4 class="code-header">pub fn <a href="#method.status" class="fn" title="fn tracing_error::SpanTrace::status">status</a>(&amp;self, raw: <a class="struct" href="struct.type.html" title="struct demo::r#type">r#type</a>, ext: UnlinkedSpan) -&gt; <a class="struct" href="struct.SpanTraceStatus.html" title="struct tracing_error::SpanTraceStatus">SpanTraceStatus</a> <a href="#" class="tooltip" data-notable-ty="SpanTraceStatus">ⓘ</a></h4></section></summary>
                            <div class="docblock"><p>See <code><a class="struct" href="struct.DocOnly.html" title="struct demo::DocOnly">DocOnly</a></code> and <a class="enum" href="enum.ProseOnly.html" title="enum demo::ProseOnly">ProseOnly</a>.</p><pre><code><a class="struct" href="struct.ExampleOnly.html" title="struct demo::ExampleOnly">ExampleOnly</a></code></pre></div>
                        </details>
                        <details class="toggle method-toggle" open><summary><section id="method.update_mmap_rayon" class="method"><h4 class="code-header">pub fn <a href="#method.update_mmap_rayon" class="fn">update_mmap_rayon</a>(&amp;mut self, p: impl <a class="trait" href="https://doc.rust-lang.org/std/convert/trait.AsRef.html" title="trait core::convert::AsRef">AsRef</a>&lt;<a class="struct" href="https://doc.rust-lang.org/std/path/struct.Path.html" title="struct std::path::Path">Path</a>&gt;) -&gt; <a class="type" href="https://doc.rust-lang.org/core/io/error/type.Result.html" title="type core::io::error::Result">Result</a>&lt;&amp;mut Self&gt;</h4></section></summary></details>
                        <details class="toggle method-toggle" open><summary><section id="method.collision" class="method"><h4 class="code-header">pub fn <a href="#method.collision" class="fn">collision</a>&lt;I&gt;() where I: <a class="trait" href="trait.Iterator.html" title="trait core::iter::traits::iterator::Iterator">Iterator</a>&lt;<a class="associatedtype" href="trait.Iterator.html#associatedtype.Item" title="type core::iter::traits::iterator::Iterator::Item">Item</a> = <a class="associatedtype" href="trait.IntoIterator.html#associatedtype.Item" title="type core::iter::traits::collect::IntoIterator::Item">Item</a>&gt;, <a class="struct" href="struct.EmptyTitle.html" title="   ">EmptyTitle</a>, <a class="struct" href="struct.EmptyText.html" title="struct demo::EmptyText">   </a></h4></section></summary></details>
                        <details class="toggle method-toggle" open><summary><section id="method.unselected" class="method"><h4 class="code-header">pub fn <a href="#method.unselected" class="fn">unselected</a>() -&gt; <a class="struct" href="struct.UnselectedOnly.html" title="struct demo::UnselectedOnly">UnselectedOnly</a></h4></section></summary></details>
                    </div>
                </details>
                <details class="toggle implementors-toggle" open><summary><section id="impl-Plain" class="impl"><h3 class="code-header">impl Plain</h3></section></summary>
                    <div class="impl-items">
                        <section id="method.no_links" class="method"><h4 class="code-header">pub fn <a href="#method.no_links" class="fn">no_links</a>(&amp;self) -&gt; usize</h4></section>
                    </div>
                </details>
            </div>
        </section></div></main></body></html>"##;

        let status = markdown_members_from_html(
            Path::new("struct.SpanTrace.html"),
            struct_html,
            &["status".into()],
            false,
        )
        .unwrap();
        assert!(
            status.content.contains(
                "#### `pub fn status(&self, raw: r#type, ext: UnlinkedSpan) -> SpanTraceStatus`"
            ),
            "{}",
            status.content
        );
        let (_, referenced) = status
            .content
            .split_once("## Referenced Types (rustdoc identities)\n\n")
            .expect("referenced types section present");
        assert_eq!(
            referenced,
            "- `SpanTrace` -> `struct tracing_error::SpanTrace`\n- `r#type` -> `struct demo::r#type`\n- `SpanTraceStatus` -> `struct tracing_error::SpanTraceStatus`\n"
        );

        // Non-importable rustdoc identity preserved verbatim (`type core::io::error::Result`).
        let mmap = markdown_members_from_html(
            Path::new("struct.SpanTrace.html"),
            struct_html,
            &["update_mmap_rayon".into()],
            true,
        )
        .unwrap();
        assert!(
            mmap.content
                .contains("- `Result` -> `type core::io::error::Result`\n")
                && mmap
                    .content
                    .contains("- `AsRef` -> `trait core::convert::AsRef`\n")
                && mmap
                    .content
                    .contains("- `Path` -> `struct std::path::Path`\n"),
            "{}",
            mmap.content
        );

        // Same display text with two distinct titles keeps both pairs; empty text/title skipped.
        let collision = markdown_members_from_html(
            Path::new("struct.SpanTrace.html"),
            struct_html,
            &["collision".into()],
            true,
        )
        .unwrap();
        let (_, collision_refs) = collision
            .content
            .split_once("## Referenced Types (rustdoc identities)\n\n")
            .expect("referenced types section present");
        assert_eq!(
            collision_refs,
            "- `SpanTrace` -> `struct tracing_error::SpanTrace`\n- `Iterator` -> `trait core::iter::traits::iterator::Iterator`\n- `Item` -> `type core::iter::traits::iterator::Iterator::Item`\n- `Item` -> `type core::iter::traits::collect::IntoIterator::Item`\n"
        );

        // Zero titled links omits the Referenced Types section entirely.
        let no_links = markdown_members_from_html(
            Path::new("struct.SpanTrace.html"),
            struct_html,
            &["no_links".into()],
            true,
        )
        .unwrap();
        assert!(
            !no_links.content.contains("Referenced Types"),
            "{}",
            no_links.content
        );

        // 2. Trait page: header supertrait + const-generic brace + where bound are kept,
        //    while unselected required method inside trait body `{ ... }` is NOT leaked!
        let trait_html = r##"<html><body><main><div class="width-limiter"><section id="main-content" class="content">
            <div class="main-heading"><h1>Trait <span class="trait">Sample</span></h1></div>
            <pre class="rust item-decl"><code>pub trait Sample&lt;T, const N: usize = { 1 + 1 }&gt;: <a class="trait" href="trait.Super.html" title="trait demo::Super">Super</a>
<div class="where">where
    T: <a class="trait" href="trait.Bound.html" title="trait demo::Bound">Bound</a>,</div>{
    // Required methods
    fn <a href="#tymethod.unselected_req" class="fn">unselected_req</a>(&amp;self) -&gt; <a class="struct" href="struct.LeakedReq.html" title="struct demo::LeakedReq">LeakedReq</a>;
    fn <a href="#tymethod.selected_req" class="fn">selected_req</a>(&amp;self) -&gt; <a class="enum" href="enum.KeptReq.html" title="enum demo::KeptReq">KeptReq</a>;
<details class="toggle type-contents-toggle"><summary class="hideme"><span>Show 1 method</span></summary>    fn <a href="#method.prov" class="fn">prov</a>(&amp;self) -&gt; <a class="struct" href="struct.LeakedProv.html" title="struct demo::LeakedProv">LeakedProv</a> { ... }</details>}</code></pre>
            <h2 id="required-methods" class="section-header">Required Methods</h2>
            <div class="methods">
                <section id="tymethod.unselected_req" class="method"><h4 class="code-header">fn <a href="#tymethod.unselected_req" class="fn">unselected_req</a>(&amp;self) -&gt; <a class="struct" href="struct.LeakedReq.html" title="struct demo::LeakedReq">LeakedReq</a></h4></section>
                <section id="tymethod.selected_req" class="method"><h4 class="code-header">fn <a href="#tymethod.selected_req" class="fn">selected_req</a>(&amp;self) -&gt; <a class="enum" href="enum.KeptReq.html" title="enum demo::KeptReq">KeptReq</a></h4></section>
            </div>
        </section></div></main></body></html>"##;

        let trait_res = markdown_members_from_html(
            Path::new("trait.Sample.html"),
            trait_html,
            &["selected_req".into()],
            true,
        )
        .unwrap();
        assert!(
            trait_res
                .content
                .contains("- `Super` -> `trait demo::Super`\n")
                && trait_res
                    .content
                    .contains("- `Bound` -> `trait demo::Bound`\n")
                && trait_res
                    .content
                    .contains("- `KeptReq` -> `enum demo::KeptReq`\n"),
            "{}",
            trait_res.content
        );
        assert!(
            !trait_res.content.contains("LeakedReq") && !trait_res.content.contains("LeakedProv"),
            "{}",
            trait_res.content
        );

        // Inline code span handles backticks safely.
        assert_eq!(inline_code_span("SpanTraceStatus"), "`SpanTraceStatus`");
        assert_eq!(inline_code_span("`quoted`"), "`` `quoted` ``");
    }

    #[test]
    fn type_alias_inherent_impl_loader_parses_data_filters_traits_and_discloses_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path();
        let crate_dir = docs.join("demo");
        let js_dir = docs.join("type.impl/demo");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::create_dir_all(&js_dir).unwrap();

        let inherent_str = r##"<details class="toggle implementors-toggle" open><summary><section id="impl-Generic%3CString%3E" class="impl"><a class="src rightside" href="src/demo/lib.rs.html#1">Source</a><h3 class="code-header">impl <a class="struct" href="demo/struct.Generic.html" title="struct demo::Generic">Generic</a>&lt;String&gt;</h3></section></summary><div class="impl-items"><details class="toggle method-toggle" open><summary><section id="method.only_str" class="method"><h4 class="code-header">pub fn <a href="#method.only_str" class="fn">only_str</a>(&amp;self) -&gt; &amp;str</h4></section></summary><div class="docblock"><p>String specialization.</p></div></details></div></details>"##;
        let inherent_u32 = r##"<details class="toggle implementors-toggle" open><summary><section id="impl-Generic%3Cu32%3E" class="impl"><h3 class="code-header">impl Generic&lt;u32&gt;</h3></section></summary><div class="impl-items"><section id="method.only_u32" class="method"><h4 class="code-header">pub fn <a href="#method.only_u32" class="fn">only_u32</a>(&amp;self) -&gt; u32</h4></section></div></details>"##;
        let trait_clone = r##"<details class="toggle implementors-toggle" open><summary><section id="impl-Clone" class="impl"><h3 class="code-header">impl Clone for Generic&lt;String&gt;</h3></section></summary><div class="impl-items"><section id="method.clone" class="method"><h4 class="code-header">fn <a href="#method.clone" class="fn">clone</a>(&amp;self) -&gt; Self</h4></section></div></details>"##;

        let js_payload = serde_json::json!([[
            "demo",
            [
                [inherent_str, 0, "demo::Str"],
                [inherent_u32, 0, "demo::Num"],
                [trait_clone, "Clone", "demo::Str"]
            ]
        ]]);
        let js_path = js_dir.join("struct.Generic.js");
        fs::write(
            &js_path,
            format!(
                "(function() {{\n    var type_impls = Object.fromEntries({js_payload});\n}})()\n"
            ),
        )
        .unwrap();

        let page_path = crate_dir.join("type.Str.html");
        let html_no_static_list = r#"<html><head><meta name="rustdoc-vars" data-root-path="../" data-current-crate="demo"></head><body><main><div class="width-limiter"><section id="main-content" class="content"><div class="main-heading"><h1>Type Alias <span class="type">Str</span></h1></div><pre class="rust item-decl"><code>pub type Str = Generic&lt;String&gt;;</code></pre><script src="../type.impl/demo/struct.Generic.js" data-self-path="demo::Str" async></script></section></div></main></body></html>"#;

        let found = markdown_members_from_html_in_docs(
            Some(docs),
            &page_path,
            html_no_static_list,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert_eq!(found.matched_members, vec!["only_str"]);
        assert_eq!(found.searched_sections, vec![Section::Implementations]);
        assert!(found.incomplete_search.is_none());
        assert!(
            found.content.contains("pub fn only_str(&self) -> &str")
                && found.content.contains("../src/demo/lib.rs.html#1")
                && found
                    .content
                    .contains("- `Generic` -> `struct demo::Generic`"),
            "{}",
            found.content
        );

        // Incompatible specialized impl and trait impl are excluded.
        let excluded = markdown_members_from_html_in_docs(
            Some(docs),
            &page_path,
            html_no_static_list,
            &["only_u32".into(), "clone".into()],
            false,
        )
        .unwrap();
        assert!(excluded.matched_members.is_empty());
        assert!(excluded.incomplete_search.is_none());

        // Plain object format (`var type_impls = {...};`) also parses as data.
        let obj_js = format!(
            "var type_impls = {};",
            serde_json::json!({"demo": [[inherent_str, null, "demo::Str"]]})
        );
        let parsed_obj = parse_type_impl_js(&obj_js, "demo", "demo::Str", "../").unwrap();
        assert_eq!(parsed_obj.len(), 1);
        assert!(parsed_obj[0].contains("../src/demo/lib.rs.html#1"));

        // Corrupt/unrecognized companion file discloses incomplete search.
        fs::write(&js_path, "not valid rustdoc type impls").unwrap();
        let corrupt = markdown_members_from_html_in_docs(
            Some(docs),
            &page_path,
            html_no_static_list,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert!(corrupt.matched_members.is_empty());
        assert!(
            corrupt
                .incomplete_search
                .as_deref()
                .is_some_and(|msg| msg.contains("incomplete search") && msg.contains("type-alias")),
            "{:?}",
            corrupt.incomplete_search
        );

        // Path escaping docs root or missing src discloses incomplete search.
        let escape_html = r#"<html><head><meta name="rustdoc-vars" data-root-path="../" data-current-crate="demo"></head><body><main><div class="width-limiter"><section id="main-content" class="content"><script src="../../../outside.js" data-self-path="demo::Str"></script><script data-self-path="demo::Str"></script></section></div></main></body></html>"#;
        let escaped = markdown_members_from_html_in_docs(
            Some(docs),
            &page_path,
            escape_html,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert!(escaped.incomplete_search.is_some());

        // Error cases in parse_type_impl_js.
        for bad in [
            "Object.fromEntries(not_json);",
            "Object.fromEntries([123]);",
            "Object.fromEntries([[1, []]]);",
            "Object.fromEntries([[\"demo\", [[\"html\", {}, \"demo::Str\"]]]]);",
            "Object.fromEntries([[\"demo\", []]]",
        ] {
            assert!(
                parse_type_impl_js(bad, "demo", "demo::Str", "").is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn type_alias_direct_child_scanner_ignores_docblocks_and_non_type_pages() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path();
        let crate_dir = docs.join("demo");
        let js_dir = docs.join("type.impl/demo");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::create_dir_all(&js_dir).unwrap();

        let inherent_str = r##"<details class="toggle implementors-toggle" open><summary><section id="impl-Generic%3CString%3E" class="impl"><h3 class="code-header">impl Generic&lt;String&gt;</h3></section></summary><div class="impl-items"><section id="method.only_str" class="method"><h4 class="code-header">pub fn <a href="#method.only_str" class="fn">only_str</a>(&amp;self) -&gt; &amp;str</h4></section></div></details>"##;
        let js_payload = serde_json::json!([["demo", [[inherent_str, 0, "demo::Str"]]]]);
        let js_path = js_dir.join("struct.Generic.js");
        fs::write(
            &js_path,
            format!("var type_impls = Object.fromEntries({js_payload});"),
        )
        .unwrap();

        // Non-`type` pages never load type.impl scripts even if a docblock embeds one.
        let struct_page = crate_dir.join("struct.Forged.html");
        let forged_struct_html = r#"<html><head><meta name="rustdoc-vars" data-root-path="../" data-current-crate="demo"></head><body><main><div class="width-limiter"><section id="main-content" class="content"><div class="main-heading"><h1>Struct <span class="struct">Forged</span></h1></div><details class="toggle top-doc" open><div class="docblock"><script src="../type.impl/demo/struct.Generic.js" data-self-path="demo::Str"></script></div></details><h2 id="trait-implementations" class="section-header">Trait Implementations</h2><div id="trait-implementations-list"></div></section></div></main></body></html>"#;
        let forged = markdown_members_from_html_in_docs(
            Some(docs),
            &struct_page,
            forged_struct_html,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert!(forged.matched_members.is_empty());
        assert!(forged.missing_cached_asset.is_none());

        // Type-alias pages skip docblock scripts, raw-text tags, void tags, comments,
        // bare `<`, and fake `implementations-list` / `trait-implementations` markers,
        // and only inspect `<head>` for `rustdoc-vars`.
        let type_page = crate_dir.join("type.Str.html");
        let tricky_type_html = r#"<html><head><meta name='rustdoc-vars' data-root-path=../ data-current-crate="demo"></head><body><main><div class="width-limiter"><!-- before --><style>body { content: "<section id=\"main-content\">"; }</style><section id="main-content" class="content"><!-- inside --><div class="main-heading"><h1>Type Alias <span class="type">Str</span></h1></div><pre class="rust item-decl"><code>pub type Str = Generic&lt;String&gt;;</code></pre><details class="toggle top-doc" open><div class="docblock"><p>a < b</p><br><!-- doc --><script>var s = "</details>";</script><textarea></details></textarea><div id="implementations-list"></div><h2 id="trait-implementations"></h2><script src="../type.impl/demo/struct.Forged.js" data-self-path="demo::Forged"></script><meta name="rustdoc-vars" data-current-crate="evil"></div></details><script src="../type.impl/demo/struct.Generic.js" data-self-path="demo::Str" async></script></section></div></main></body></html>"#;
        let found = markdown_members_from_html_in_docs(
            Some(docs),
            &type_page,
            tricky_type_html,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert_eq!(found.matched_members, vec!["only_str"]);
        assert!(found.incomplete_search.is_none());
        assert!(found.missing_cached_asset.is_none());

        // Direct-child `#implementations-list` receives appended type-alias impls.
        let with_existing_list = r#"<html><head><meta name="rustdoc-vars" data-root-path="../" data-current-crate="demo"></head><body><main><div class="width-limiter"><section id="main-content" class="content"><div class="main-heading"><h1>Type Alias <span class="type">Str</span></h1></div><h2 id="implementations" class="section-header">Implementations</h2><div id="implementations-list"><div class="existing"></div></div><script src="../type.impl/demo/struct.Generic.js" data-self-path="demo::Str"></script></section></div></main></body></html>"#;
        let appended = markdown_members_from_html_in_docs(
            Some(docs),
            &type_page,
            with_existing_list,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert_eq!(appended.matched_members, vec!["only_str"]);

        // Direct-child `#trait-implementations` receives the injected block before it.
        let with_trait_impls = r#"<html><head><meta name="rustdoc-vars" data-root-path="../" data-current-crate="demo"></head><body><main><div class="width-limiter"><section id="main-content" class="content"><div class="main-heading"><h1>Type Alias <span class="type">Str</span></h1></div><h2 id="trait-implementations" class="section-header">Trait Implementations</h2><div id="trait-implementations-list"></div><script src="../type.impl/demo/struct.Generic.js" data-self-path="demo::Str"></script></section></div></main></body></html>"#;
        let before_traits = markdown_members_from_html_in_docs(
            Some(docs),
            &type_page,
            with_trait_impls,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert_eq!(before_traits.matched_members, vec!["only_str"]);

        // Deleting the cached companion `.js` records `missing_cached_asset` for cache repair.
        fs::remove_file(&js_path).unwrap();
        let missing = markdown_members_from_html_in_docs(
            Some(docs),
            &type_page,
            tricky_type_html,
            &["only_str".into()],
            false,
        )
        .unwrap();
        assert!(missing.matched_members.is_empty());
        assert!(missing.incomplete_search.is_some());
        assert_eq!(
            missing.missing_cached_asset.as_deref(),
            Some(js_path.as_path())
        );

        // `tag_attribute` handles boolean, single-quoted, unquoted, and missing attributes.
        assert_eq!(
            tag_attribute(" async data-x='1' id=foo ", "id"),
            Some("foo")
        );
        assert_eq!(tag_attribute(" async data-x='1' ", "data-x"), Some("1"));
        assert_eq!(tag_attribute(" async ", "async"), None);
        assert_eq!(tag_attribute(" id=\"x\" ", "missing"), None);
    }
}
