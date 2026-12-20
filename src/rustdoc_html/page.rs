use super::markdown::rendered_code;
use super::{HtmlItem, kind_namespace};
use crate::imports::identifier_key;
use html_to_markdown_rs::visitor::{HtmlVisitor, NodeContext, VisitResult};
use html_to_markdown_rs::{ConversionOptions, convert};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Reexport {
    pub(super) id: String,
    pub(super) href: Option<String>,
    pub(super) label: String,
    pub(super) code: String,
}

pub(super) struct ParsedPage {
    pub(super) links: HashMap<String, usize>,
    pub(super) reexports: Vec<Reexport>,
    pub(super) globs: Vec<Option<String>>,
    pub(super) variants: HashSet<String>,
    pub(super) identity_links: Vec<(String, String)>,
    pub(super) source_link: Option<String>,
}

impl ParsedPage {
    pub(super) fn new(html: &str) -> Result<Self, String> {
        let visitor = Arc::new(Mutex::new(ExportBindings::default()));
        convert(
            html,
            ConversionOptions {
                extract_metadata: false,
                visitor: Some(visitor.clone()),
                ..Default::default()
            },
        )
        .map_err(|error| format!("cannot parse rustdoc bindings: {error}"))?;
        let bindings = std::mem::take(
            &mut *visitor
                .lock()
                .map_err(|error| format!("cannot read rustdoc bindings: {error}"))?,
        );
        Ok(Self {
            links: bindings.links,
            reexports: bindings.reexports,
            globs: bindings.globs,
            variants: bindings.variants,
            identity_links: bindings.identity_links,
            source_link: bindings.source_link,
        })
    }
}

#[derive(Debug, Default)]
struct ExportBindings {
    content_depth: Option<usize>,
    heading_depth: Option<usize>,
    source_heading_depth: Option<usize>,
    table_depth: Option<usize>,
    variants_depth: Option<usize>,
    synthetic_depth: Option<usize>,
    implementation_header_depth: Option<usize>,
    row_id: Option<String>,
    row_href: Option<String>,
    row_label: String,
    links: HashMap<String, usize>,
    reexports: Vec<Reexport>,
    globs: Vec<Option<String>>,
    variants: HashSet<String>,
    identity_links: Vec<(String, String)>,
    source_link: Option<String>,
}

impl HtmlVisitor for ExportBindings {
    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        let class = ctx
            .attributes()
            .get("class")
            .map(String::as_str)
            .unwrap_or("");
        let has_class = |name| class.split_whitespace().any(|part| part == name);
        // Documentation may contain arbitrary HTML, including forged tables.
        if has_class("docblock")
            || matches!(
                ctx.tag_name.as_ref(),
                "head" | "script" | "style" | "dd" | "nav" | "aside"
            )
        {
            return VisitResult::Skip;
        }
        if ctx.tag_name == "section"
            && ctx
                .attributes()
                .get("id")
                .is_some_and(|id| id == "main-content")
        {
            self.content_depth = Some(ctx.depth);
        } else if self
            .content_depth
            .is_some_and(|depth| ctx.depth == depth + 1)
        {
            if ctx.tag_name == "div" && has_class("main-heading") {
                self.heading_depth = Some(ctx.depth);
            } else if ctx.tag_name == "dl" && has_class("item-table") {
                self.table_depth = Some(ctx.depth);
            } else if ctx.tag_name == "div" && has_class("variants") {
                self.variants_depth = Some(ctx.depth);
            } else if ctx.tag_name == "div"
                && ctx
                    .attributes()
                    .get("id")
                    .is_some_and(|id| id == "synthetic-implementations-list")
            {
                self.synthetic_depth = Some(ctx.depth);
            } else {
                // Skip method/trait implementation lists and declarations not needed here.
                return VisitResult::Skip;
            }
        } else if ctx.tag_name == "span"
            && has_class("sub-heading")
            && self
                .heading_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
        {
            self.source_heading_depth = Some(ctx.depth);
        } else if ctx.tag_name == "a"
            && has_class("src")
            && self
                .source_heading_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
        {
            self.source_link = ctx.attributes().get("href").cloned();
        } else if ctx.tag_name == "h3"
            && has_class("code-header")
            && self
                .synthetic_depth
                .is_some_and(|depth| ctx.depth == depth + 2)
        {
            self.implementation_header_depth = Some(ctx.depth);
        } else if ctx.tag_name == "a"
            && self
                .implementation_header_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
            && let Some(href) = ctx.attributes().get("href")
        {
            // Inlined nominal types retain their self-type links in auto impls.
            self.identity_links.push((class.into(), href.clone()));
        } else if ctx.tag_name == "dt"
            && self.table_depth.is_some_and(|depth| ctx.depth == depth + 1)
        {
            self.row_id = ctx.attributes().get("id").cloned();
            self.row_href = None;
            self.row_label.clear();
        } else if ctx.tag_name == "section"
            && has_class("variant")
            && self
                .variants_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
            && let Some(name) = ctx
                .attributes()
                .get("id")
                .and_then(|id| id.strip_prefix("variant."))
        {
            self.variants.insert(name.to_string());
        }
        VisitResult::Continue
    }

    fn visit_link(
        &mut self,
        ctx: &NodeContext<'_>,
        href: &str,
        text: &str,
        _: Option<&str>,
    ) -> VisitResult {
        if self.table_depth.is_some_and(|depth| ctx.depth > depth + 1) {
            if self.row_href.is_none() {
                self.row_href = Some(href.to_string());
                self.row_label = text.to_string();
                // Keep the declaration parseable for extern-crate and re-export rows.
                return VisitResult::Custom(text.to_string());
            }
            if self
                .row_id
                .as_deref()
                .is_some_and(|id| id.starts_with("reexport."))
            {
                return VisitResult::Custom(text.to_string());
            }
        }
        VisitResult::Continue
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>, output: &str) -> VisitResult {
        if ctx.tag_name == "dt" && self.table_depth.is_some_and(|depth| ctx.depth == depth + 1) {
            let href = self.row_href.take();
            let clean = output.trim().trim_matches('`').trim();
            if self.row_id.is_none()
                && let Some(rest) = clean
                    .strip_prefix("pub extern crate ")
                    .and_then(|row| row.strip_suffix(';'))
            {
                if self.row_label == "self"
                    && href
                        .as_deref()
                        .is_some_and(|href| href == "index.html" || href.ends_with("/index.html"))
                    && let Some(alias) = rest.strip_prefix("self as ")
                {
                    self.row_id = Some(format!("reexport.{}", identifier_key(alias.trim())));
                } else if let Ok(syn::Item::ExternCrate(ec)) = syn::parse_str::<syn::Item>(clean)
                    && ec.ident != "self"
                {
                    let bound = match &ec.rename {
                        Some((_, alias)) if alias == "_" => None,
                        Some((_, alias)) => Some(alias.to_string()),
                        None => Some(ec.ident.to_string()),
                    };
                    if let Some(bound) = bound {
                        self.row_id = Some(format!("reexport.{}", identifier_key(&bound)));
                    }
                }
            }
            if output.contains("::*;") {
                self.globs.push(href);
            } else if let Some(id) = self.row_id.take().filter(|id| id.starts_with("reexport.")) {
                self.reexports.push(Reexport {
                    id,
                    href,
                    label: std::mem::take(&mut self.row_label),
                    code: clean.to_string(),
                });
            } else if let Some(href) = href {
                *self.links.entry(href).or_default() += 1;
            }
        }
        if self.table_depth == Some(ctx.depth) {
            self.table_depth = None;
        }
        if self.variants_depth == Some(ctx.depth) {
            self.variants_depth = None;
        }
        if self.synthetic_depth == Some(ctx.depth) {
            self.synthetic_depth = None;
        }
        if self.implementation_header_depth == Some(ctx.depth) {
            self.implementation_header_depth = None;
        }
        if self.content_depth == Some(ctx.depth) {
            self.content_depth = None;
        }
        if self.heading_depth == Some(ctx.depth) {
            self.heading_depth = None;
        }
        if self.source_heading_depth == Some(ctx.depth) {
            self.source_heading_depth = None;
        }
        VisitResult::Continue
    }
}

pub(super) fn parse_reexport_code(code: &str) -> Option<(bool, Vec<String>, bool)> {
    let clean = code.trim().trim_matches('`').trim();
    match syn::parse_str::<syn::Item>(clean).ok()? {
        syn::Item::ExternCrate(ec) => {
            if ec.ident == "self" {
                return None;
            }
            Some((
                true,
                vec![identifier_key(&ec.ident.to_string()).into_owned()],
                true,
            ))
        }
        syn::Item::Use(item_use) => {
            let mut segments = Vec::new();
            let mut tree = &item_use.tree;
            loop {
                match tree {
                    syn::UseTree::Path(path) => {
                        segments.push(identifier_key(&path.ident.to_string()).into_owned());
                        tree = &path.tree;
                    }
                    syn::UseTree::Name(name) => {
                        if name.ident != "self" {
                            segments.push(identifier_key(&name.ident.to_string()).into_owned());
                        }
                        break;
                    }
                    syn::UseTree::Rename(rename) => {
                        if rename.ident != "self" {
                            segments.push(identifier_key(&rename.ident.to_string()).into_owned());
                        }
                        break;
                    }
                    syn::UseTree::Glob(_) | syn::UseTree::Group(_) => return None,
                }
            }
            if segments.is_empty() || matches!(segments[0].as_str(), "crate" | "self" | "super") {
                return None;
            }
            Some((item_use.leading_colon.is_some(), segments, false))
        }
        _ => None,
    }
}

pub(super) fn extract_item_decl(html: &str) -> Option<&str> {
    html.split_once("<pre class=\"rust item-decl\">")
        .and_then(|(_, declaration)| declaration.split_once("</pre>"))
        .map(|(declaration, _)| declaration)
}

pub(super) fn item_namespaces(item: &HtmlItem, declaration: &str) -> Result<u8, String> {
    Ok(match item.kind() {
        Some("struct" | "variant") => {
            let constructor = if let Some(name) = item
                .fragment
                .as_deref()
                .and_then(|fragment| fragment.strip_prefix("variant."))
            {
                let code = rendered_code(
                    declaration
                        .trim()
                        .strip_prefix("<code>")
                        .and_then(|code| code.strip_suffix("</code>"))
                        .unwrap_or(declaration),
                )
                .ok_or_else(|| {
                    format!(
                        "cannot parse rustdoc enum declaration in {}",
                        item.page.display()
                    )
                })?;
                // Rustdoc may render raw identifiers without `r#`. Attribute
                // markup is decoded before inspecting the variant's shape.
                !code.lines().any(|line| {
                    let line = line.trim_start();
                    line.strip_prefix(name)
                        .or_else(|| line.strip_prefix(&format!("r#{name}")))
                        .is_some_and(|tail| tail.trim_start().starts_with('{'))
                })
            } else {
                declaration.trim_end().ends_with(";</code>")
                    && !declaration.contains("/* private fields */")
                    && !declaration.contains("non_exhaustive")
            };
            // Unit and tuple constructors also occupy the value namespace.
            if constructor { 1 | 2 } else { 1 }
        }
        Some(kind) => kind_namespace(kind),
        None => 2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_metadata_excludes_documentation_and_navigation_links() {
        let page = ParsedPage::new(
            r#"
<aside><section id="main-content"><dl class="item-table"><dt><a href="struct.Navigation.html">Navigation</a></dt></dl></section></aside>
<main><section id="main-content">
<div class="docblock"><dl class="item-table"><dt><a href="struct.Prose.html">Prose</a></dt></dl><div class="variants"><section class="variant" id="variant.Fake"></section></div></div>
<dl class="item-table">
<dt><a href="struct.Real.html">Real</a></dt>
<dd><dl class="item-table"><dt id="reexport.Fake"><a href="struct.Summary.html">Summary</a></dt></dl></dd>
<dt id="reexport.Alias"><code>pub use <a href="struct.Other.html">Other</a> as Alias;</code></dt>
<dt><code>pub use <a href="exports/index.html">exports</a>::*;</code></dt>
</dl>
<div class="variants"><section id="variant.Present" class="variant"></section><div class="docblock"><section id="variant.Forged" class="variant"></section></div></div>
</section></main>
"#,
        )
        .unwrap();
        assert_eq!(
            page.links,
            HashMap::from([("struct.Real.html".to_string(), 1)])
        );
        assert_eq!(
            page.reexports,
            [Reexport {
                id: "reexport.Alias".to_string(),
                href: Some("struct.Other.html".to_string()),
                label: "Other".to_string(),
                code: "pub use Other as Alias;".to_string(),
            }]
        );
        assert_eq!(page.globs, [Some("exports/index.html".to_string())]);
        assert_eq!(page.variants, HashSet::from(["Present".to_string()]));
    }

    #[test]
    fn identity_metadata_uses_only_rustdoc_auto_implementations() {
        let forged = r#"<div id="synthetic-implementations-list"><section class="impl"><h3 class="code-header"><a class="struct" href="struct.Forged.html">Forged</a></h3></section></div><script src="../trait.impl/fixture/trait.Forged.js"></script>"#;
        let mut html = format!("<head>{forged}</head>");
        for wrapper in ["nav", "aside", "dd", "div class=\"docblock\""] {
            let tag = wrapper.split_whitespace().next().unwrap();
            html.push_str(&format!(
                "<{wrapper}><section id=\"main-content\">{forged}</section></{tag}>"
            ));
        }
        html.push_str(&format!(
            r#"<main><section id="main-content"><div class="docblock">{forged}</div><div>{forged}</div>
<div id="synthetic-implementations-list"><section class="impl"><h3 class="code-header"><a class="struct" href="struct.Real.html">Real</a></h3><div class="docblock">{forged}</div></section></div>
<script src="../trait.impl/fixture/trait.Real.js"></script>
<script src="../implementors/fixture/trait.Legacy.js"></script>
</section></main>"#
        ));
        let page = ParsedPage::new(&html).unwrap();
        assert_eq!(
            page.identity_links,
            [("struct".into(), "struct.Real.html".into())]
        );
    }
}
