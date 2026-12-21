mod generate;
mod lookup;
mod markdown;
mod page;
mod source;
mod syntax;

pub(crate) use generate::{generate, git_location, workspace_manifest_settings};
pub(crate) use lookup::LookupError;

use crate::cargo_graph::UnitKey;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub(super) struct ExternalCrate {
    pub(super) parent: UnitKey,
    pub(super) name: String,
    pub(super) unit: UnitKey,
    pub(super) source: PathBuf,
    pub(super) edition_2015: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct HtmlItem {
    pub(crate) page: PathBuf,
    pub(crate) fragment: Option<String>,
}

impl HtmlItem {
    pub(super) fn new(page: PathBuf) -> Self {
        Self {
            page,
            fragment: None,
        }
    }

    pub(super) fn kind(&self) -> Option<&str> {
        self.fragment
            .as_deref()
            .and_then(|fragment| fragment.split('.').next())
            .or_else(|| page_kind(&self.page))
    }
}

pub(super) fn is_external_url(href: &str) -> bool {
    href.starts_with("http://") || href.starts_with("https://")
}

pub(super) fn page_kind(page: &Path) -> Option<&str> {
    page.file_name()?.to_str()?.split('.').next()
}

pub(super) fn kind_namespace(kind: &str) -> u8 {
    if type_kind(kind) {
        1
    } else if matches!(kind, "macro" | "attr" | "derive") {
        4
    } else {
        2
    }
}

pub(super) fn type_kind(kind: &str) -> bool {
    matches!(
        kind,
        "index"
            | "struct"
            | "enum"
            | "union"
            | "trait"
            | "type"
            | "traitalias"
            | "primitive"
            | "variant"
    )
}

pub(super) enum ResolvedHtml {
    Canonical(String),
    Redirect(PathBuf),
}

pub(super) fn follow_redirect_with_html(docs: &Path, page: &Path) -> Result<ResolvedHtml, String> {
    let html = read_html(page)?;
    if html.contains("<main") {
        return Ok(ResolvedHtml::Canonical(html));
    }
    let mut visited = HashSet::from([page.to_path_buf()]);
    let href = html
        .split_once("URL=")
        .and_then(|(_, tail)| tail.split('"').next())
        .ok_or_else(|| format!("{} is not a rustdoc HTML page", page.display()))?;
    let mut item = local_link(docs, page.parent().expect("page has a parent"), href)?;
    loop {
        let html = read_html(&item.page)?;
        if html.contains("<main") {
            return Ok(ResolvedHtml::Redirect(item.page));
        }
        if !visited.insert(item.page.clone()) {
            return Err("cycle in rustdoc HTML redirects".into());
        }
        let href = html
            .split_once("URL=")
            .and_then(|(_, tail)| tail.split('"').next())
            .ok_or_else(|| format!("{} is not a rustdoc HTML page", item.page.display()))?;
        let next = local_link(docs, item.page.parent().expect("page has a parent"), href)?;
        item = HtmlItem {
            page: next.page,
            fragment: next.fragment.or(item.fragment),
        };
    }
}

#[cfg(test)]
pub(super) fn follow_item_redirect(docs: &Path, item: &HtmlItem) -> Result<HtmlItem, String> {
    let mut item = item.clone();
    let mut visited = HashSet::new();
    loop {
        let html = read_html(&item.page)?;
        if html.contains("<main") {
            return Ok(item);
        }
        if !visited.insert(item.page.clone()) {
            return Err("cycle in rustdoc HTML redirects".into());
        }
        let href = html
            .split_once("URL=")
            .and_then(|(_, tail)| tail.split('"').next())
            .ok_or_else(|| format!("{} is not a rustdoc HTML page", item.page.display()))?;
        let next = local_link(docs, item.page.parent().expect("page has a parent"), href)?;
        item = HtmlItem {
            page: next.page,
            fragment: next.fragment.or(item.fragment),
        };
    }
}

pub(super) fn attribute<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    html.split_once(&format!("{name}=\""))?.1.split('"').next()
}

pub(super) fn local_link(docs: &Path, directory: &Path, href: &str) -> Result<HtmlItem, String> {
    if is_external_url(href) {
        return Err(format!(
            "rustdoc link '{href}' is unavailable (points outside local crate documentation)"
        ));
    }
    let (path, fragment) = match href.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment.to_string())),
        None => (href, None),
    };
    let path = directory.join(path);
    let path = path
        .canonicalize()
        .map_err(|error| format!("rustdoc link '{href}' is unavailable: {error}"))?;
    if !path.starts_with(docs) {
        return Err(format!(
            "rustdoc link '{href}' leaves the local documentation"
        ));
    }
    Ok(HtmlItem {
        page: path,
        fragment,
    })
}

pub(super) fn missing_local_page(docs: &Path, directory: &Path, href: &str) -> Option<PathBuf> {
    if is_external_url(href) {
        return None;
    }
    let path = href.split_once('#').map_or(href, |(path, _)| path);
    let joined = normalize_lexically(&directory.join(path));
    let docs_normalized = normalize_lexically(docs);
    if !joined.starts_with(&docs_normalized) {
        return None;
    }
    match fs::metadata(&joined) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(joined),
        _ => None,
    }
}

pub(super) fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub(super) fn read_html(page: &Path) -> Result<String, String> {
    fs::read_to_string(page)
        .map_err(|error| format!("cannot read rustdoc HTML {}: {error}", page.display()))
}

pub(crate) fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().expect("file has a parent"))?;
    write(temporary.as_file_mut())?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
pub(super) mod test_support {
    use std::fs;
    use std::path::Path;

    pub(super) fn source_header(href: &str) -> String {
        format!(
            "<div class=\"main-heading\"><span class=\"sub-heading\"><a class=\"src\" href=\"{href}\">Source</a></span></div>"
        )
    }

    pub(super) fn write_source(docs: &Path, source: &str) {
        fs::create_dir_all(docs.join("src")).unwrap();
        let source = source
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        fs::write(
            docs.join("src/source.rs.html"),
            format!("<body class=\"rustdoc src\"><main><section id=\"main-content\"><pre class=\"rust\"><code>{source}</code></pre></section></main></body>"),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn variant_fragments_survive_rustdoc_redirects() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        let page = docs.join("enum.E.html");
        fs::write(&page, "<main></main>").unwrap();
        let redirect = docs.join("enum.Alias.html");
        for (href, destination) in [
            ("enum.Alias.html", "enum.E.html#variant.First"),
            ("enum.Alias.html#variant.First", "enum.E.html"),
        ] {
            fs::write(&redirect, format!("<meta content=\"URL={destination}\">")).unwrap();
            let item = local_link(docs, docs, href).unwrap();
            let item = follow_item_redirect(docs, &item).unwrap();
            assert_eq!(item.page, page);
            assert_eq!(item.fragment.as_deref(), Some("variant.First"));
            assert_eq!(item.kind(), Some("variant"));
        }
    }

    #[test]
    fn failed_atomic_writes_leave_no_partial_cache_or_replace_valid_content() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("item.md");
        for previous in [None, Some("previous valid Markdown")] {
            if let Some(previous) = previous {
                fs::write(&path, previous).unwrap();
            }
            let error = atomic_write(&path, |file| {
                file.write_all(b"partial")?;
                Err(io::Error::other("simulated storage failure"))
            });
            assert!(error.is_err());
            assert_eq!(fs::read_to_string(&path).ok().as_deref(), previous);
            atomic_write(&path, |file| file.write_all(b"complete Markdown")).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "complete Markdown");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
