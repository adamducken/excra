use icu_normalizer::ComposingNormalizer;
use std::borrow::Cow;
use syn::{ItemUse, UseTree};

#[derive(Debug, Clone)]
pub(crate) struct ImportPath {
    pub(crate) crate_name: String,
    pub(crate) segments: Vec<String>,
    pub(crate) item: Option<String>,
    pub(crate) self_parent: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedUse {
    pub(crate) imports: Vec<ImportPath>,
    pub(crate) skipped_globs: Vec<String>,
}

pub(crate) fn identifier_key(name: &str) -> Cow<'_, str> {
    let stripped = name.strip_prefix("r#").unwrap_or(name);
    if stripped.is_ascii() {
        return Cow::Borrowed(stripped);
    }
    ComposingNormalizer::new_nfc().normalize(stripped)
}

impl ImportPath {
    pub(crate) fn full_path(&self) -> String {
        let capacity = self.crate_name.len()
            + self.segments.iter().map(|s| s.len() + 2).sum::<usize>()
            + self.item.as_ref().map_or(0, |item| item.len() + 2);
        let mut out = String::with_capacity(capacity);
        out.push_str(&self.crate_name);
        for segment in &self.segments {
            out.push_str("::");
            out.push_str(segment);
        }
        if let Some(item) = &self.item {
            out.push_str("::");
            out.push_str(item);
        }
        out
    }
}

#[cfg(test)]
pub(crate) fn parse_use_line(line: &str) -> Result<ImportPath, String> {
    let mut imports = parse_use_lines(line)?;
    if imports.len() != 1 {
        return Err("expected one import path".to_string());
    }
    Ok(imports.remove(0))
}

#[cfg(test)]
pub(crate) fn parse_use_lines(line: &str) -> Result<Vec<ImportPath>, String> {
    Ok(parse_use_input(line)?.imports)
}

pub(crate) fn parse_use_input(line: &str) -> Result<ParsedUse, String> {
    let item = parse_item_use(line)?;

    let mut imports = Vec::new();
    let mut skipped_globs = Vec::new();
    collect_use_tree(
        &item.tree,
        &mut Vec::new(),
        &mut imports,
        &mut skipped_globs,
    )?;
    if imports.is_empty() {
        if !skipped_globs.is_empty() {
            return Err("glob imports are not supported".to_string());
        }
        return Err(format!("expected external use path, got '{line}'"));
    }
    Ok(ParsedUse {
        imports,
        skipped_globs,
    })
}

fn parse_item_use(line: &str) -> Result<ItemUse, String> {
    let text = line.trim();
    match syn::parse_str::<ItemUse>(text)
        .or_else(|_| syn::parse_str::<ItemUse>(&format!("{text}\n;")))
    {
        Ok(item) => return Ok(item),
        Err(raw_err) if starts_like_use_item(text) => {
            return Err(format!("invalid use import syntax: {raw_err}"));
        }
        Err(_) => {}
    }

    syn::parse_str::<ItemUse>(&format!("use {text}"))
        .or_else(|_| syn::parse_str::<ItemUse>(&format!("use {text}\n;")))
        .map_err(|err| format!("invalid use import syntax: {err}"))
}

fn starts_like_use_item(text: &str) -> bool {
    text.starts_with("use ")
        || text.starts_with("use::")
        || text.starts_with("pub ")
        || text.starts_with("pub(")
}

fn collect_use_tree(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    imports: &mut Vec<ImportPath>,
    skipped_globs: &mut Vec<String>,
) -> Result<(), String> {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            let result = collect_use_tree(&path.tree, prefix, imports, skipped_globs);
            prefix.pop();
            result
        }
        UseTree::Name(name) => emit_path(prefix, name.ident.to_string(), imports),
        UseTree::Rename(rename) => emit_path(prefix, rename.ident.to_string(), imports),
        UseTree::Glob(_) => {
            if prefix.is_empty() {
                return Err("glob imports are not supported".to_string());
            }
            if matches!(prefix[0].as_str(), "crate" | "self" | "super") {
                return Err("only external crate use paths are supported".to_string());
            }
            skipped_globs.push(format!("{}::*", prefix.join("::")));
            Ok(())
        }
        UseTree::Group(group) => {
            for item in &group.items {
                collect_use_tree(item, prefix, imports, skipped_globs)?;
            }
            Ok(())
        }
    }
}

fn emit_path(prefix: &[String], item: String, imports: &mut Vec<ImportPath>) -> Result<(), String> {
    let mut parts = prefix.to_vec();
    let self_parent = item == "self";
    if self_parent {
        if parts.is_empty() {
            return Err("only external crate use paths are supported".to_string());
        }
    } else {
        parts.push(item);
    }

    if matches!(parts[0].as_str(), "crate" | "self" | "super") {
        return Err("only external crate use paths are supported".to_string());
    }

    let crate_name = parts[0].replace('-', "_");
    let (segments, item) = if parts.len() == 1 {
        (Vec::new(), None)
    } else {
        (
            parts[1..parts.len() - 1].to_vec(),
            Some(parts.last().expect("parts has len >= 2").clone()),
        )
    };
    imports.push(ImportPath {
        crate_name,
        segments,
        item,
        self_parent,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_use() {
        let import = parse_use_line("use syn::ItemUse;").unwrap();
        assert_eq!(import.crate_name, "syn");
        assert_eq!(import.segments, Vec::<String>::new());
        assert_eq!(import.item.as_deref(), Some("ItemUse"));
        assert!(!import.self_parent);

        let import = parse_use_line("use syn::ItemUse").unwrap();
        assert_eq!(import.full_path(), "syn::ItemUse");
    }

    #[test]
    fn parses_complete_imports_and_shorthand_with_trailing_comments() {
        for line in [
            "use api::Api; /* API */",
            "use api::Api; // API",
            "use api::Api // API",
            "api::Api; /* API */",
            "api::Api // API",
        ] {
            assert_eq!(parse_use_line(line).unwrap().full_path(), "api::Api");
        }
    }

    #[test]
    fn preserves_raw_spelling_and_exposes_unraw_lookup_key() {
        let import = parse_use_line("use r#type::r#match::r#loop;").unwrap();
        assert_eq!(import.full_path(), "r#type::r#match::r#loop");
        assert_eq!(identifier_key(&import.crate_name), "type");
        assert_eq!(identifier_key(&import.segments[0]), "match");
        assert_eq!(identifier_key(import.item.as_deref().unwrap()), "loop");
    }

    #[test]
    fn parses_visible_use_items() {
        for line in [
            "pub(crate) use syn::ItemUse;",
            "pub(super) use syn::ItemUse;",
            "pub(in crate::module) use syn::ItemUse;",
            "pub(crate) use syn::ItemUse",
        ] {
            let import = parse_use_line(line).unwrap();
            assert_eq!(import.full_path(), "syn::ItemUse");
        }
    }

    #[test]
    fn parses_alias_without_use_or_semicolon() {
        let import = parse_use_line("syn::ItemUse as IU").unwrap();
        assert_eq!(import.crate_name, "syn");
        assert_eq!(import.item.as_deref(), Some("ItemUse"));
    }

    #[test]
    fn parses_alias_inside_braces() {
        let imports = parse_use_lines("use syn::{ItemUse as IU, UseTree};").unwrap();
        assert_eq!(
            imports
                .iter()
                .map(ImportPath::full_path)
                .collect::<Vec<_>>(),
            vec!["syn::ItemUse", "syn::UseTree"]
        );
        assert!(!imports[0].self_parent);
    }

    #[test]
    fn parses_alias_to_underscore() {
        let import = parse_use_line("use syn::ItemUse as _;").unwrap();
        assert_eq!(import.full_path(), "syn::ItemUse");
    }

    #[test]
    fn parses_nested_single_brace_use() {
        let import = parse_use_line("use syn::{item::UseTree};").unwrap();
        assert_eq!(import.crate_name, "syn");
        assert_eq!(import.segments, vec!["item"]);
        assert_eq!(import.item.as_deref(), Some("UseTree"));
    }

    #[test]
    fn parses_multi_item_brace_use() {
        let imports = parse_use_lines("use syn::{ItemUse, item::UseTree};").unwrap();
        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0].item.as_deref(), Some("ItemUse"));
        assert_eq!(imports[1].segments, vec!["item"]);
        assert_eq!(imports[1].item.as_deref(), Some("UseTree"));

        let err = parse_use_line("use syn::{ItemUse, UseTree};").unwrap_err();
        assert_eq!(err, "expected one import path");
    }

    #[test]
    fn parses_nested_groups_comments_trailing_commas_and_self() {
        let imports = parse_use_lines(
            "use tokio::{
                sync::{
                    self,
                    Mutex, // shared lock
                    mpsc::Sender,
                },
                task::JoinHandle,
            };",
        )
        .unwrap();
        assert_eq!(
            imports
                .iter()
                .map(ImportPath::full_path)
                .collect::<Vec<_>>(),
            vec![
                "tokio::sync",
                "tokio::sync::Mutex",
                "tokio::sync::mpsc::Sender",
                "tokio::task::JoinHandle"
            ]
        );
        assert!(imports[0].self_parent);
        assert!(imports[1..].iter().all(|import| !import.self_parent));
    }

    #[test]
    fn preserves_self_parent_constraints_for_trailing_and_renamed_self() {
        for line in [
            "use api::module::self;",
            "use api::module::self as Renamed;",
            "use api::module::{self as Renamed};",
        ] {
            let import = parse_use_line(line).unwrap();
            assert_eq!(import.full_path(), "api::module");
            assert!(import.self_parent);
        }
    }

    #[test]
    fn rejects_glob_use() {
        let err = parse_use_line("use syn::*;").unwrap_err();
        assert_eq!(err, "glob imports are not supported");
        let err = parse_use_input("use syn::{*, item::*};").unwrap_err();
        assert_eq!(err, "glob imports are not supported");
        let err = parse_use_input("use crate::*;").unwrap_err();
        assert_eq!(err, "only external crate use paths are supported");
    }

    #[test]
    fn resolves_concrete_items_and_records_skipped_globs_in_mixed_trees() {
        let parsed =
            parse_use_input("use rue_core::{channel::Link, crypto::{self, PhoneRoot}, types::*};")
                .unwrap();
        assert_eq!(
            parsed
                .imports
                .iter()
                .map(ImportPath::full_path)
                .collect::<Vec<_>>(),
            vec![
                "rue_core::channel::Link",
                "rue_core::crypto",
                "rue_core::crypto::PhoneRoot",
            ]
        );
        assert_eq!(parsed.skipped_globs, vec!["rue_core::types::*"]);
    }

    #[test]
    fn parses_absolute_crate_root_and_grouped_self_imports() {
        for line in ["use ::syn::ItemUse;", "use::syn::ItemUse;"] {
            let import = parse_use_line(line).unwrap();
            assert_eq!(import.full_path(), "syn::ItemUse");
            assert!(!import.self_parent);
        }

        let bare = parse_use_line("pub use encoding_rs as encoding;").unwrap();
        assert_eq!(bare.crate_name, "encoding_rs");
        assert!(bare.segments.is_empty());
        assert_eq!(bare.item, None);
        assert!(!bare.self_parent);
        assert_eq!(bare.full_path(), "encoding_rs");

        let root_self = parse_use_lines("pub use ropey::{self, Rope};").unwrap();
        assert_eq!(root_self.len(), 2);
        assert_eq!(root_self[0].full_path(), "ropey");
        assert_eq!(root_self[0].item, None);
        assert!(root_self[0].self_parent);
        assert_eq!(root_self[1].full_path(), "ropey::Rope");
        assert!(!root_self[1].self_parent);

        let mixed_roots = parse_use_lines("pub use {regex, tree_house::tree_sitter};").unwrap();
        assert_eq!(
            mixed_roots
                .iter()
                .map(ImportPath::full_path)
                .collect::<Vec<_>>(),
            vec!["regex", "tree_house::tree_sitter"]
        );

        for local in [
            "use self;",
            "use {self};",
            "use crate;",
            "use super;",
            "use self::Thing;",
            "use ::crate::Thing;",
            "use ::self::Thing;",
        ] {
            let err = parse_use_line(local).unwrap_err();
            assert_eq!(
                err, "only external crate use paths are supported",
                "{local}"
            );
        }

        let err = parse_use_input("use {};").unwrap_err();
        assert!(err.contains("expected external use path"), "{err}");
    }

    #[test]
    fn rejects_empty_path_segments_and_empty_brace_items() {
        let err = parse_use_line("use syn::::ItemUse;").unwrap_err();
        assert!(err.contains("invalid use import syntax"));

        let err = parse_use_lines("use syn::{ItemUse,,UseTree};").unwrap_err();
        assert!(err.contains("invalid use import syntax"));

        let err = parse_use_line("use:::syn::ItemUse;").unwrap_err();
        assert!(err.contains("invalid use import syntax"));
    }

    #[test]
    fn full_path_joins_all_segments() {
        let import = ImportPath {
            crate_name: "tokio".into(),
            segments: vec!["sync".into(), "mpsc".into()],
            item: Some("Sender".into()),
            self_parent: false,
        };
        assert_eq!(import.full_path(), "tokio::sync::mpsc::Sender");
    }
}
