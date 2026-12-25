use super::markdown::rendered_code;
use super::page::ParsedPage;
use super::source::{SourcePath, reexport_targets, resolve_source_path};
use super::{HtmlItem, attribute, local_link, read_html, type_kind};
use crate::cargo_graph::{CargoConfig, UnitKey};
use crate::imports::identifier_key;
use cargo_metadata::Package;
use cargo_platform::{Cfg, CfgExpr};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub(super) fn source_link_cached(
    docs: &Path,
    context: &SourceContext,
    page: &Path,
) -> Option<HtmlItem> {
    let page_data = context.parsed_page(page).ok()?;
    let source = local_link(docs, page.parent()?, page_data.source_link.as_deref()?).ok()?;
    source.page.strip_prefix(docs.join("src")).ok()?;
    Some(source)
}

#[cfg(test)]
pub(super) fn source_link(docs: &Path, page: &Path) -> Option<HtmlItem> {
    source_link_cached(docs, &SourceContext::default(), page)
}

pub(super) fn source_file(page: &Path) -> Option<syn::File> {
    let html = read_html(page).ok()?;
    let body = html.split_once("<body ")?.1.split_once('>')?.0;
    let classes = attribute(body, "class")?
        .split_whitespace()
        .collect::<Vec<_>>();
    if !classes.contains(&"rustdoc") || !classes.contains(&"src") {
        return None;
    }
    let code = html
        .split_once("<pre class=\"rust\"><code>")?
        .1
        .split_once("</code>")?
        .0;
    let snippet = code
        .split_inclusive('\n')
        .map(|line| line.split_once("</a>").map_or(line, |(_, code)| code))
        .collect::<String>();
    syn::parse_file(&rendered_code(&snippet)?).ok()
}

#[derive(Default)]
pub(super) struct SourceContext {
    pub(super) cfg: Option<Vec<Cfg>>,
    pub(super) unit: Option<UnitKey>,
    pub(super) edition_2015: bool,
    pub(super) external_source: Option<PathBuf>,
    pub(super) serde_crates: Vec<String>,
    pub(super) extern_crates: HashSet<String>,
    pub(super) cache: RefCell<SourceCache>,
}

#[derive(Default)]
pub(super) struct SourceCache {
    pub(super) paths: HashMap<SourceQuery, Option<SourcePath>>,
    pub(super) globs: HashMap<SourceQuery, Option<HashSet<SourcePath>>>,
    pub(super) files: HashMap<PathBuf, Option<Rc<syn::File>>>,
    pub(super) pages: HashMap<PathBuf, Rc<ParsedPage>>,
    pub(super) cycles: usize,
    #[cfg(test)]
    pub(super) expansions: usize,
    #[cfg(test)]
    pub(super) module_reads: usize,
}

#[derive(Clone)]
pub(super) struct ModuleItems {
    file: Rc<syn::File>,
    inline_path: Vec<usize>,
}

impl ModuleItems {
    pub(super) fn from_file(file: Rc<syn::File>) -> Self {
        Self {
            file,
            inline_path: Vec::new(),
        }
    }

    pub(super) fn items(&self) -> &[syn::Item] {
        let mut current = self.file.items.as_slice();
        for &index in &self.inline_path {
            match &current[index] {
                syn::Item::Mod(module) => {
                    current = module
                        .content
                        .as_ref()
                        .expect("inline module has content")
                        .1
                        .as_slice();
                }
                _ => unreachable!("inline path points to module"),
            }
        }
        current
    }
}

#[derive(PartialEq, Eq, Hash)]
pub(super) struct SourceQuery {
    pub(super) docs: PathBuf,
    pub(super) module: PathBuf,
    pub(super) absolute: bool,
    pub(super) path: Vec<String>,
    pub(super) namespaces: u8,
    pub(super) from: Option<PathBuf>,
}

impl SourceContext {
    pub(super) fn parsed_page(&self, path: &Path) -> Result<Rc<ParsedPage>, String> {
        if let Some(page) = self.cache.borrow().pages.get(path) {
            return Ok(Rc::clone(page));
        }
        let parsed = Rc::new(ParsedPage::new(&read_html(path)?)?);
        self.cache
            .borrow_mut()
            .pages
            .insert(path.to_path_buf(), Rc::clone(&parsed));
        Ok(parsed)
    }

    pub(super) fn module_source(&self, docs: &Path, path: &Path) -> Option<Rc<syn::File>> {
        if let Some(syntax) = self.cache.borrow().files.get(path) {
            return syntax.as_ref().map(Rc::clone);
        }
        let syntax = if self.external_source.is_some() {
            external_source_file(path)
        } else {
            source_link_cached(docs, self, path).and_then(|source| source_file(&source.page))
        }
        .map(|mut file| {
            file.items = self.active_items(file.items);
            Rc::new(file)
        });
        let mut cache = self.cache.borrow_mut();
        #[cfg(test)]
        {
            cache.module_reads += 1;
        }
        cache
            .files
            .insert(path.to_path_buf(), syntax.as_ref().map(Rc::clone));
        syntax
    }

    pub(super) fn module_source_html(&self, html_source: &Path) -> Option<Rc<syn::File>> {
        if let Some(syntax) = self.cache.borrow().files.get(html_source) {
            return syntax.as_ref().map(Rc::clone);
        }
        let syntax = source_file(html_source).map(|mut file| {
            file.items = self.active_items(file.items);
            Rc::new(file)
        });
        let mut cache = self.cache.borrow_mut();
        #[cfg(test)]
        {
            cache.module_reads += 1;
        }
        cache
            .files
            .insert(html_source.to_path_buf(), syntax.as_ref().map(Rc::clone));
        syntax
    }

    pub(super) fn for_lookup(&self) -> Self {
        Self {
            cfg: self.cfg.clone(),
            unit: self.unit.clone(),
            edition_2015: self.edition_2015,
            external_source: self.external_source.clone(),
            serde_crates: self.serde_crates.clone(),
            extern_crates: self.extern_crates.clone(),
            ..Default::default()
        }
    }

    pub(super) fn new(
        mut cfg: Vec<Cfg>,
        features: &[String],
        package: &Package,
        configuration: &CargoConfig,
        host: bool,
        serde_crates: Vec<String>,
        extern_crates: HashSet<String>,
    ) -> Self {
        // The platform probe supplies compiler cfg, not arbitrary rustdoc or
        // build-script cfg. Such contexts must remain unknown to this pass.
        let custom = package
            .targets
            .iter()
            .any(|target| target.is_custom_build())
            || std::env::vars_os().any(|(name, value)| {
                if value.is_empty() {
                    return false;
                }
                let name = name.to_string_lossy();
                matches!(
                    name.as_ref(),
                    "RUSTC"
                        | "RUSTDOC"
                        | "RUSTC_WRAPPER"
                        | "RUSTC_WORKSPACE_WRAPPER"
                        | "CARGO_BUILD_RUSTC"
                        | "CARGO_BUILD_RUSTDOC"
                        | "CARGO_BUILD_RUSTC_WRAPPER"
                        | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                ) || ((matches!(name.as_ref(), "RUSTFLAGS" | "RUSTDOCFLAGS")
                    || name.ends_with("_RUSTFLAGS")
                    || name.ends_with("_RUSTDOCFLAGS"))
                    && flags_change_cfg(&value.to_string_lossy()))
            })
            || configuration.files.iter().any(|file| {
                let table = &file.table;
                let build = table.get("build");
                [
                    "rustc",
                    "rustdoc",
                    "rustc-wrapper",
                    "rustc-workspace-wrapper",
                ]
                .iter()
                .any(|key| {
                    build
                        .and_then(|build| build.get(key))
                        .and_then(toml::Value::as_str)
                        .is_some_and(|value| !value.is_empty())
                }) || build.is_some_and(config_flags_change_cfg)
                    || table
                        .get("target")
                        .and_then(toml::Value::as_table)
                        .is_some_and(|targets| targets.values().any(config_flags_change_cfg))
            });
        let cfg = if custom {
            None
        } else {
            cfg.push("doc".parse().unwrap());
            cfg.extend(features.iter().map(|feature| {
                Cfg::KeyPair(
                    cargo_platform::Ident {
                        name: "feature".into(),
                        raw: false,
                    },
                    feature.clone(),
                )
            }));
            Some(cfg)
        };
        Self {
            cfg,
            unit: Some((package.id.clone(), host)),
            edition_2015: package.edition.as_str() == "2015",
            serde_crates,
            extern_crates,
            ..Default::default()
        }
    }

    pub(super) fn matches(&self, expression: &CfgExpr) -> Option<bool> {
        match expression {
            CfgExpr::True => Some(true),
            CfgExpr::False => Some(false),
            CfgExpr::Value(value) => {
                let name = match value {
                    Cfg::Name(name) | Cfg::KeyPair(name, _) => name,
                };
                modeled_cfg(name.as_str())
                    .then(|| self.cfg.as_ref().map(|cfg| cfg.contains(value)))
                    .flatten()
            }
            CfgExpr::Not(expression) => self.matches(expression).map(|value| !value),
            CfgExpr::All(expressions) | CfgExpr::Any(expressions) => {
                let all = matches!(expression, CfgExpr::All(_));
                let mut result = Some(all);
                for expression in expressions {
                    match self.matches(expression) {
                        Some(value) if value != all => return Some(value),
                        None => result = None,
                        _ => {}
                    }
                }
                result
            }
        }
    }

    pub(super) fn enabled(&self, attributes: &[syn::Attribute]) -> Option<bool> {
        let mut result = Some(true);
        for attribute in attributes
            .iter()
            .filter(|attribute| attribute.path().is_ident("cfg"))
        {
            let enabled = match &attribute.meta {
                syn::Meta::List(list) => list
                    .tokens
                    .to_string()
                    .parse::<CfgExpr>()
                    .ok()
                    .and_then(|expression| self.matches(&expression)),
                _ => None,
            };
            match enabled {
                Some(false) => return Some(false),
                None => result = None,
                _ => {}
            }
        }
        result
    }

    pub(super) fn active_items(&self, items: Vec<syn::Item>) -> Vec<syn::Item> {
        items
            .into_iter()
            .filter(|item| {
                let attrs = match item {
                    syn::Item::Macro(item) => Some(item.attrs.as_slice()),
                    _ => item_attributes(item),
                };
                attrs.is_none_or(|attrs| self.enabled(attrs) != Some(false))
            })
            .map(|mut item| {
                match &mut item {
                    syn::Item::ForeignMod(block) => {
                        block.items.retain(|item| {
                            foreign_attributes(item)
                                .is_none_or(|attrs| self.enabled(attrs) != Some(false))
                        });
                    }
                    syn::Item::Mod(module) => {
                        if let Some((_, mod_items)) = &mut module.content {
                            *mod_items = self.active_items(std::mem::take(mod_items));
                        }
                    }
                    _ => {}
                }
                item
            })
            .collect()
    }

    pub(super) fn is_plain_non_derive_attribute(&self, attribute: &syn::Attribute) -> bool {
        is_plain_non_derive_attribute_in_context(attribute, Some(self))
    }

    pub(super) fn plain_attributes(&self, attributes: &[syn::Attribute]) -> bool {
        plain_attributes_in_context(attributes, Some(self))
    }

    pub(super) fn complete_items(&self, items: &[syn::Item]) -> bool {
        let scope = ModuleDeriveScope::from_items(items, self);
        plain_items_in_scope(items, &scope)
            && items.iter().all(|item| {
                if scope.is_impl_only_macro_invocation(item) {
                    return true;
                }
                item_attributes(item).is_some_and(|attrs| self.enabled(attrs) == Some(true))
                    && match item {
                        syn::Item::ForeignMod(block) => block.items.iter().all(|item| {
                            foreign_attributes(item)
                                .is_some_and(|attrs| self.enabled(attrs) == Some(true))
                        }),
                        _ => true,
                    }
            })
    }
}

fn modeled_cfg(name: &str) -> bool {
    matches!(
        name,
        "doc"
            | "test"
            | "unix"
            | "windows"
            | "feature"
            | "target_arch"
            | "target_os"
            | "target_env"
            | "target_vendor"
            | "target_family"
            | "target_endian"
            | "target_pointer_width"
    )
}

fn flags_change_cfg(flags: &str) -> bool {
    flags.contains("--target")
        || flags.contains('@')
        || (flags.contains("--cfg")
            && flags
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .any(modeled_cfg))
}

fn config_flags_change_cfg(section: &toml::Value) -> bool {
    ["rustflags", "rustdocflags"].iter().any(|key| {
        section.get(key).is_some_and(|flags| match flags {
            toml::Value::String(flags) => flags_change_cfg(flags),
            toml::Value::Array(flags) => flags
                .iter()
                .map(toml::Value::as_str)
                .collect::<Option<Vec<_>>>()
                .is_none_or(|flags| flags_change_cfg(&flags.join("\x1f"))),
            _ => true,
        })
    })
}

fn is_builtin_derive_name(name: &str) -> bool {
    matches!(
        name,
        "Debug" | "Clone" | "Copy" | "PartialEq" | "Eq" | "PartialOrd" | "Ord" | "Hash" | "Default"
    )
}

fn is_neutral_tool_path(path: &syn::Path) -> bool {
    path.segments.len() == 2
        && path
            .segments
            .first()
            .is_some_and(|seg| matches!(seg.ident.to_string().as_str(), "clippy" | "rustfmt"))
}

fn is_neutral_doc_meta(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::NameValue(_) => true,
        syn::Meta::Path(_) => false,
        syn::Meta::List(list) => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|nested| {
                nested.iter().all(|item| {
                    let path = item.path();
                    !(path.is_ident("hidden")
                        || path.is_ident("inline")
                        || path.is_ident("no_inline")
                        || path.is_ident("html_no_source"))
                })
            }),
    }
}

fn split_top_level_comma(tokens: &str) -> (&str, Option<&str>) {
    let bytes = tokens.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return (&tokens[..i], Some(&tokens[i + 1..])),
            _ => {}
        }
        i += 1;
    }
    (tokens, None)
}

fn parse_cfg_attr_list(
    list: &syn::MetaList,
    context: Option<&SourceContext>,
) -> Option<(Option<bool>, Vec<syn::Meta>)> {
    let raw = list.tokens.to_string();
    let (pred_str, _) = split_top_level_comma(&raw);
    let pred_val = pred_str
        .trim()
        .parse::<CfgExpr>()
        .ok()
        .and_then(|expr| context.and_then(|ctx| ctx.matches(&expr)));
    let nested = list
        .parse_args_with(|input: syn::parse::ParseStream<'_>| {
            if input.peek(syn::LitBool) {
                let _: syn::LitBool = input.parse()?;
            } else {
                let _: syn::Meta = input.parse()?;
            }
            if input.is_empty() {
                return Ok(Vec::new());
            }
            let _: syn::Token![,] = input.parse()?;
            let items =
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated(input)?;
            Ok(items.into_iter().collect::<Vec<_>>())
        })
        .ok()?;
    Some((pred_val, nested))
}

fn is_binding_neutral_meta(meta: &syn::Meta, context: Option<&SourceContext>) -> bool {
    let path = meta.path();
    if is_neutral_tool_path(path) {
        return true;
    }
    if [
        "allow",
        "warn",
        "deny",
        "forbid",
        "expect",
        "deprecated",
        "macro_use",
        "no_std",
        "no_main",
        "no_core",
        "recursion_limit",
        "type_length_limit",
        "feature",
        "debugger_visualizer",
        "inline",
        "cold",
        "must_use",
        "repr",
        "non_exhaustive",
        "crate_name",
        "crate_type",
        "windows_subsystem",
    ]
    .iter()
    .any(|name| path.is_ident(name))
    {
        return true;
    }
    if path.is_ident("doc") {
        return is_neutral_doc_meta(meta);
    }
    if path.is_ident("cfg_attr")
        && let syn::Meta::List(list) = meta
        && let Some((pred, nested)) = parse_cfg_attr_list(list, context)
    {
        return pred == Some(false)
            || nested
                .iter()
                .all(|item| is_binding_neutral_meta(item, context));
    }
    false
}

fn is_plain_non_derive_attribute_in_context(
    attribute: &syn::Attribute,
    context: Option<&SourceContext>,
) -> bool {
    if is_neutral_tool_path(attribute.path()) {
        return true;
    }
    if [
        "doc",
        "cfg",
        "allow",
        "warn",
        "deny",
        "forbid",
        "deprecated",
        "path",
        "macro_export",
        "macro_use",
        "no_std",
        "no_main",
        "no_core",
        "recursion_limit",
        "type_length_limit",
        "feature",
        "debugger_visualizer",
        "crate_name",
        "crate_type",
        "windows_subsystem",
        "expect",
        "inline",
        "cold",
        "must_use",
        "repr",
        "non_exhaustive",
        "proc_macro",
        "proc_macro_attribute",
        "proc_macro_derive",
    ]
    .iter()
    .any(|name| attribute.path().is_ident(name))
    {
        return true;
    }
    if attribute.path().is_ident("cfg_attr")
        && let syn::Meta::List(list) = &attribute.meta
        && let Some((pred, nested)) = parse_cfg_attr_list(list, context)
    {
        return pred == Some(false)
            || nested
                .iter()
                .all(|item| is_binding_neutral_meta(item, context));
    }
    false
}

fn plain_attributes_in_context(
    attributes: &[syn::Attribute],
    context: Option<&SourceContext>,
) -> bool {
    attributes.iter().all(|attribute| {
        is_plain_non_derive_attribute_in_context(attribute, context)
            || attribute.path().is_ident("derive")
    })
}

pub(super) fn plain_attributes(attributes: &[syn::Attribute]) -> bool {
    plain_attributes_in_context(attributes, None)
}

pub(super) struct ModuleDeriveScope<'a> {
    context: &'a SourceContext,
    serde_crates: &'a [String],
    has_glob_or_macro: bool,
    shadowed: HashSet<String>,
    std_derives: HashMap<String, (String, bool)>,
    serde_derives: HashMap<String, (String, bool)>,
    impl_only_macro_indices: HashSet<usize>,
    items_ptr: *const syn::Item,
    items_len: usize,
}

fn macro_rules_is_impl_only(mac: &syn::ItemMacro, context: &SourceContext) -> bool {
    if !mac.mac.path.is_ident("macro_rules")
        || !context.plain_attributes(&mac.attrs)
        || context.enabled(&mac.attrs) != Some(true)
    {
        return false;
    }
    let parse_rules = |input: syn::parse::ParseStream<'_>| -> syn::Result<bool> {
        let mut saw_rule = false;
        while !input.is_empty() {
            saw_rule = true;
            let pat_content;
            if input.peek(syn::token::Paren) {
                syn::parenthesized!(pat_content in input);
            } else if input.peek(syn::token::Bracket) {
                syn::bracketed!(pat_content in input);
            } else if input.peek(syn::token::Brace) {
                syn::braced!(pat_content in input);
            } else {
                return Ok(false);
            }
            if !pat_content.is_empty() {
                return Ok(false);
            }
            let _: syn::Token![=>] = input.parse()?;
            let body_content;
            if input.peek(syn::token::Brace) {
                syn::braced!(body_content in input);
            } else if input.peek(syn::token::Paren) {
                syn::parenthesized!(body_content in input);
            } else if input.peek(syn::token::Bracket) {
                syn::bracketed!(body_content in input);
            } else {
                return Ok(false);
            }
            let mut saw_impl = false;
            while !body_content.is_empty() {
                let item: syn::Item = body_content.parse()?;
                let syn::Item::Impl(imp) = item else {
                    return Ok(false);
                };
                if !context.plain_attributes(&imp.attrs)
                    || context.enabled(&imp.attrs) != Some(true)
                    || imp
                        .items
                        .iter()
                        .any(|member| matches!(member, syn::ImplItem::Macro(_)))
                {
                    return Ok(false);
                }
                saw_impl = true;
            }
            if !saw_impl {
                return Ok(false);
            }
            if input.peek(syn::Token![;]) {
                let _: syn::Token![;] = input.parse()?;
            } else if !input.is_empty() {
                return Ok(false);
            }
        }
        Ok(saw_rule)
    };
    syn::parse::Parser::parse2(parse_rules, mac.mac.tokens.clone()).unwrap_or(false)
}

fn inline_mod_cannot_export_macros(
    items: &[syn::Item],
    prefix: &[String],
    leading: bool,
    context: &SourceContext,
) -> bool {
    if leading || prefix.len() != 1 {
        return false;
    }
    let name = &prefix[0];
    let mut mods = items.iter().filter_map(|item| match item {
        syn::Item::Mod(m) if identifier_key(&m.ident.to_string()) == *name => Some(m),
        _ => None,
    });
    let Some(module) = mods.next() else {
        return false;
    };
    if mods.next().is_some()
        || !context.plain_attributes(&module.attrs)
        || context.enabled(&module.attrs) != Some(true)
    {
        return false;
    }
    let Some((_, mod_items)) = &module.content else {
        return false;
    };
    mod_items.iter().all(|item| match item {
        syn::Item::Use(_) | syn::Item::Macro(_) | syn::Item::ExternCrate(_) => false,
        syn::Item::Fn(func) => {
            procedural_macro(func).is_none()
                && context.plain_attributes(&func.attrs)
                && context.enabled(&func.attrs) == Some(true)
        }
        _ => item_attributes(item).is_some_and(|attrs| {
            context.plain_attributes(attrs) && context.enabled(attrs) == Some(true)
        }),
    })
}

fn meta_has_possible_macro_use(meta: &syn::Meta, context: &SourceContext) -> bool {
    if meta.path().is_ident("macro_use") {
        return true;
    }
    if meta.path().is_ident("cfg_attr") {
        return match meta {
            syn::Meta::List(list) => match parse_cfg_attr_list(list, Some(context)) {
                Some((pred, nested)) => {
                    pred != Some(false)
                        && nested
                            .iter()
                            .any(|item| meta_has_possible_macro_use(item, context))
                }
                None => true,
            },
            _ => true,
        };
    }
    false
}

pub(super) fn has_possible_macro_use(attrs: &[syn::Attribute], context: &SourceContext) -> bool {
    attrs
        .iter()
        .any(|attr| meta_has_possible_macro_use(&attr.meta, context))
}

impl<'a> ModuleDeriveScope<'a> {
    pub(super) fn from_items(items: &'a [syn::Item], context: &'a SourceContext) -> Self {
        Self::from_items_with_ignored(items, context, None)
    }

    pub(super) fn from_items_ignoring_macros(
        items: &'a [syn::Item],
        context: &'a SourceContext,
        ignored_macros: &HashSet<usize>,
    ) -> Self {
        Self::from_items_with_ignored(items, context, Some(ignored_macros))
    }

    fn from_items_with_ignored(
        items: &'a [syn::Item],
        context: &'a SourceContext,
        ignored_macros: Option<&HashSet<usize>>,
    ) -> Self {
        let mut scope = Self {
            context,
            serde_crates: &context.serde_crates,
            has_glob_or_macro: false,
            shadowed: HashSet::new(),
            std_derives: HashMap::new(),
            serde_derives: HashMap::new(),
            impl_only_macro_indices: HashSet::new(),
            items_ptr: items.as_ptr(),
            items_len: items.len(),
        };
        let mut local_impl_only_macros = HashSet::new();
        for (idx, item) in items.iter().enumerate() {
            match item {
                syn::Item::Use(import) => {
                    let mut prefix = Vec::new();
                    scope.collect_use(
                        items,
                        &import.tree,
                        &mut prefix,
                        import.leading_colon.is_some(),
                    );
                }
                syn::Item::Macro(mac) => {
                    if let Some(ident) = &mac.ident {
                        let name = identifier_key(&ident.to_string()).into_owned();
                        if macro_rules_is_impl_only(mac, context) {
                            local_impl_only_macros.insert(name.clone());
                        } else {
                            local_impl_only_macros.remove(&name);
                        }
                        scope.shadow_name(name);
                    } else if mac.mac.tokens.is_empty()
                        && mac.mac.path.get_ident().is_some_and(|ident| {
                            local_impl_only_macros
                                .contains(identifier_key(&ident.to_string()).as_ref())
                        })
                        && context.plain_attributes(&mac.attrs)
                        && context.enabled(&mac.attrs) == Some(true)
                    {
                        scope.impl_only_macro_indices.insert(idx);
                    } else if !ignored_macros.is_some_and(|ignored| ignored.contains(&idx)) {
                        local_impl_only_macros.clear();
                        scope.has_glob_or_macro = true;
                    }
                }
                syn::Item::Mod(module) => {
                    if has_possible_macro_use(&module.attrs, context) {
                        local_impl_only_macros.clear();
                        scope.has_glob_or_macro = true;
                    }
                    scope.shadow_name(identifier_key(&module.ident.to_string()).into_owned());
                }
                syn::Item::ExternCrate(ec) => {
                    if has_possible_macro_use(&ec.attrs, context) {
                        local_impl_only_macros.clear();
                        scope.has_glob_or_macro = true;
                    }
                    let bound = ec.rename.as_ref().map_or(&ec.ident, |(_, ident)| ident);
                    scope.shadow_name(identifier_key(&bound.to_string()).into_owned());
                }
                _ => {
                    if let Some((ident, _, _)) = declaration_binding(item) {
                        scope.shadow_name(identifier_key(&ident.to_string()).into_owned());
                    }
                }
            }
        }
        scope
    }

    pub(super) fn is_impl_only_macro_invocation(&self, item: &syn::Item) -> bool {
        if self.impl_only_macro_indices.is_empty() {
            return false;
        }
        let base = self.items_ptr as usize;
        let addr = (item as *const syn::Item) as usize;
        let stride = std::mem::size_of::<syn::Item>();
        if addr < base || stride == 0 {
            return false;
        }
        let offset = addr - base;
        if !offset.is_multiple_of(stride) {
            return false;
        }
        let idx = offset / stride;
        idx < self.items_len && self.impl_only_macro_indices.contains(&idx)
    }

    fn shadow_name(&mut self, name: String) {
        self.std_derives.remove(&name);
        self.serde_derives.remove(&name);
        self.shadowed.insert(name);
    }

    fn collect_use(
        &mut self,
        items: &[syn::Item],
        tree: &syn::UseTree,
        prefix: &mut Vec<String>,
        leading: bool,
    ) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(identifier_key(&path.ident.to_string()).into_owned());
                self.collect_use(items, &path.tree, prefix, leading);
                prefix.pop();
            }
            syn::UseTree::Name(name) => {
                let ident = identifier_key(&name.ident.to_string()).into_owned();
                if ident == "self" {
                    if let Some(bound) = prefix.last().cloned() {
                        self.shadow_name(bound);
                    }
                    return;
                }
                self.record_use_binding(prefix, &ident, ident.clone(), leading);
            }
            syn::UseTree::Rename(rename) => {
                let target = identifier_key(&rename.ident.to_string()).into_owned();
                let bound = identifier_key(&rename.rename.to_string()).into_owned();
                if bound == "_" {
                    return;
                }
                if target == "self" {
                    self.shadow_name(bound);
                    return;
                }
                self.record_use_binding(prefix, &target, bound, leading);
            }
            syn::UseTree::Glob(_) => {
                if !inline_mod_cannot_export_macros(items, prefix, leading, self.context) {
                    self.has_glob_or_macro = true;
                }
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.collect_use(items, item, prefix, leading);
                }
            }
        }
    }

    fn record_use_binding(
        &mut self,
        prefix: &[String],
        target: &str,
        bound: String,
        leading: bool,
    ) {
        let is_std = matches!(prefix.first().map(String::as_str), Some("core" | "std"))
            && is_builtin_derive_name(target);
        let is_serde = prefix.len() == 1
            && self.serde_crates.iter().any(|name| name == &prefix[0])
            && matches!(target, "Serialize" | "Deserialize");
        if is_std && !self.shadowed.contains(&bound) {
            self.std_derives.insert(bound, (prefix[0].clone(), leading));
        } else if is_serde && !self.shadowed.contains(&bound) {
            self.serde_derives
                .insert(bound, (prefix[0].clone(), leading));
        } else {
            self.shadow_name(bound);
        }
    }

    fn is_serde_derive_path(&self, path: &syn::Path) -> bool {
        let segments = path
            .segments
            .iter()
            .map(|seg| identifier_key(&seg.ident.to_string()).into_owned())
            .collect::<Vec<_>>();
        match segments.as_slice() {
            [name] if path.leading_colon.is_none() => {
                self.serde_derives.get(name).is_some_and(|(root, leading)| {
                    !self.shadowed.contains(name) && (*leading || !self.shadowed.contains(root))
                })
            }
            [crate_name, item] => {
                self.serde_crates.iter().any(|name| name == crate_name)
                    && (path.leading_colon.is_some() || !self.shadowed.contains(crate_name))
                    && matches!(item.as_str(), "Serialize" | "Deserialize")
            }
            _ => false,
        }
    }

    fn is_safe_derive_path(&self, path: &syn::Path) -> bool {
        if self.is_serde_derive_path(path) {
            return true;
        }
        let segments = path
            .segments
            .iter()
            .map(|seg| identifier_key(&seg.ident.to_string()).into_owned())
            .collect::<Vec<_>>();
        match segments.as_slice() {
            [name] if path.leading_colon.is_none() => {
                if self.shadowed.contains(name) {
                    return false;
                }
                self.std_derives
                    .get(name)
                    .is_some_and(|(root, leading)| *leading || !self.shadowed.contains(root))
                    || (!self.has_glob_or_macro && is_builtin_derive_name(name))
            }
            [first, .., last] if matches!(first.as_str(), "core" | "std") => {
                (path.leading_colon.is_some() || !self.shadowed.contains(first))
                    && is_builtin_derive_name(last)
            }
            _ => false,
        }
    }
}

fn parse_derive_meta_paths(meta: &syn::Meta) -> Option<Vec<syn::Path>> {
    let syn::Meta::List(list) = meta else {
        return None;
    };
    list.parse_args_with(syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated)
        .ok()
        .map(|paths| paths.into_iter().collect())
}

fn meta_has_serde_derive(meta: &syn::Meta, scope: &ModuleDeriveScope<'_>) -> bool {
    if meta.path().is_ident("derive") {
        return parse_derive_meta_paths(meta)
            .is_some_and(|paths| paths.iter().any(|path| scope.is_serde_derive_path(path)));
    }
    if meta.path().is_ident("cfg_attr")
        && let syn::Meta::List(list) = meta
        && let Some((Some(true), nested)) = parse_cfg_attr_list(list, Some(scope.context))
    {
        return nested.iter().any(|item| meta_has_serde_derive(item, scope));
    }
    false
}

pub(super) fn has_serde_derive(
    attributes: &[syn::Attribute],
    scope: &ModuleDeriveScope<'_>,
) -> bool {
    attributes
        .iter()
        .any(|attr| meta_has_serde_derive(&attr.meta, scope))
}

fn safe_item_meta(
    meta: &syn::Meta,
    scope: &ModuleDeriveScope<'_>,
    require_safe_derives: bool,
    has_serde: bool,
) -> bool {
    if is_binding_neutral_meta(meta, Some(scope.context)) {
        return true;
    }
    if meta.path().is_ident("serde") {
        return has_serde;
    }
    if meta.path().is_ident("derive") {
        if !require_safe_derives {
            return true;
        }
        return parse_derive_meta_paths(meta)
            .is_some_and(|paths| paths.iter().all(|path| scope.is_safe_derive_path(path)));
    }
    if meta.path().is_ident("cfg_attr")
        && let syn::Meta::List(list) = meta
        && let Some((pred, nested)) = parse_cfg_attr_list(list, Some(scope.context))
    {
        return pred == Some(false)
            || nested
                .iter()
                .all(|item| safe_item_meta(item, scope, require_safe_derives, has_serde));
    }
    false
}

pub(super) fn safe_item_attributes(
    attributes: &[syn::Attribute],
    scope: &ModuleDeriveScope<'_>,
    require_safe_derives: bool,
) -> bool {
    let has_serde = has_serde_derive(attributes, scope);
    attributes.iter().all(|attribute| {
        if scope.context.is_plain_non_derive_attribute(attribute) {
            return true;
        }
        safe_item_meta(&attribute.meta, scope, require_safe_derives, has_serde)
    })
}

pub(super) fn item_attributes(item: &syn::Item) -> Option<&[syn::Attribute]> {
    Some(match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) if item.ident.is_some() => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        // Macro expansion can introduce bindings absent from this source.
        _ => return None,
    })
}

pub(super) fn plain_items_in_scope(items: &[syn::Item], scope: &ModuleDeriveScope<'_>) -> bool {
    items.iter().all(|item| {
        if scope.is_impl_only_macro_invocation(item) {
            return true;
        }
        item_attributes(item).is_some_and(|attrs| {
            // Built-in standard derives and crates.io serde derives only emit
            // trait impls; unknown procedural derives can introduce bindings.
            safe_item_attributes(attrs, scope, true)
                && match item {
                    syn::Item::ForeignMod(block) => block.items.iter().all(|item| {
                        foreign_binding(item).is_some()
                            && foreign_attributes(item)
                                .is_some_and(|attrs| scope.context.plain_attributes(attrs))
                    }),
                    _ => true,
                }
        })
    })
}

pub(super) fn foreign_attributes(item: &syn::ForeignItem) -> Option<&[syn::Attribute]> {
    Some(match item {
        syn::ForeignItem::Fn(item) => &item.attrs,
        syn::ForeignItem::Static(item) => &item.attrs,
        syn::ForeignItem::Type(item) => &item.attrs,
        syn::ForeignItem::Macro(item) => &item.attrs,
        _ => return None,
    })
}

pub(super) fn foreign_binding(
    item: &syn::ForeignItem,
) -> Option<(&syn::Ident, u8, &syn::Visibility)> {
    Some(match item {
        syn::ForeignItem::Fn(item) => (&item.sig.ident, 2, &item.vis),
        syn::ForeignItem::Static(item) => (&item.ident, 2, &item.vis),
        syn::ForeignItem::Type(item) => (&item.ident, 1, &item.vis),
        _ => return None,
    })
}

pub(super) fn unconditional_attributes(attributes: &[syn::Attribute]) -> bool {
    plain_attributes(attributes)
        && !attributes
            .iter()
            .any(|attribute| attribute.path().is_ident("cfg"))
}

pub(super) fn procedural_macro(item: &syn::ItemFn) -> Option<(syn::Ident, &'static str)> {
    for attribute in &item.attrs {
        if attribute.path().is_ident("proc_macro_derive") {
            let arguments = attribute
                .parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
                .ok()?;
            let syn::Meta::Path(name) = arguments.first()? else {
                return None;
            };
            return Some((name.get_ident()?.clone(), "derive"));
        }
        if attribute.path().is_ident("proc_macro_attribute") {
            return Some((item.sig.ident.clone(), "attr"));
        }
        if attribute.path().is_ident("proc_macro") {
            return Some((item.sig.ident.clone(), "macro"));
        }
    }
    None
}

pub(super) fn declaration(item: &syn::Item) -> Option<(syn::Ident, &'static str)> {
    let (ident, kind) = match item {
        syn::Item::Const(item) => (&item.ident, "constant"),
        syn::Item::Enum(item) => (&item.ident, "enum"),
        syn::Item::Fn(item) => {
            return Some(procedural_macro(item).unwrap_or_else(|| (item.sig.ident.clone(), "fn")));
        }
        syn::Item::Macro(item) => (item.ident.as_ref()?, "macro"),
        syn::Item::Mod(item) => (&item.ident, "index"),
        syn::Item::Static(item) => (&item.ident, "static"),
        syn::Item::Struct(item) => (&item.ident, "struct"),
        syn::Item::Trait(item) => (&item.ident, "trait"),
        syn::Item::TraitAlias(item) => (&item.ident, "traitalias"),
        syn::Item::Type(item) => (&item.ident, "type"),
        syn::Item::Union(item) => (&item.ident, "union"),
        _ => return None,
    };
    Some((ident.clone(), kind))
}

pub(super) fn external_source_file(source: &Path) -> Option<syn::File> {
    let syntax = syn::parse_file(&fs::read_to_string(source).ok()?).ok()?;
    unconditional_attributes(&syntax.attrs).then_some(syntax)
}

pub(super) fn module_items(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
) -> Option<(PathBuf, ModuleItems)> {
    module_items_with_visited(docs, context, module, &mut HashSet::new())
}

pub(super) fn module_items_with_visited(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    visited: &mut HashSet<(PathBuf, String, u8)>,
) -> Option<(PathBuf, ModuleItems)> {
    let components = module
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()?;
    let mut directory = docs.join(components.first()?);
    let mut source_directory = context
        .external_source
        .as_ref()
        .and_then(|source| source.parent())
        .map(Path::to_path_buf);
    let index = directory.join("index.html");
    let syntax =
        context.module_source(docs, context.external_source.as_deref().unwrap_or(&index))?;
    if !context.plain_attributes(&syntax.attrs) {
        return None;
    }
    let mut source_html_dir = if context.external_source.is_none() {
        source_link_cached(docs, context, &index)
            .and_then(|source| child_source_html_dir(&source.page))
    } else {
        None
    };
    let mut current = ModuleItems::from_file(syntax);
    for (index, name) in components[1..].iter().enumerate() {
        let items = current.items();
        let non_module = items.iter().any(|item| {
            declaration(item).is_some_and(|(ident, kind)| {
                kind != "index" && type_kind(kind) && identifier_key(&ident.to_string()) == *name
            })
        });
        let aliased = items.iter().any(|item| {
            let syn::Item::Use(item) = item else {
                return false;
            };
            let mut targets = Vec::new();
            reexport_targets(&item.tree, &mut Vec::new(), name, &mut targets);
            !targets.is_empty()
        });
        let mut modules = items
            .iter()
            .enumerate()
            .filter_map(|(pos, item)| match item {
                syn::Item::Mod(module) if identifier_key(&module.ident.to_string()) == *name => {
                    Some((pos, module))
                }
                _ => None,
            });
        let Some((mod_pos, module)) = modules.next() else {
            if !aliased || non_module {
                return None;
            }
            let scope = directory.strip_prefix(docs).ok()?;
            let SourcePath::Local(mut path) = resolve_source_path(
                docs,
                context,
                scope,
                false,
                vec![name.to_string()],
                1,
                visited,
            )?
            else {
                return None;
            };
            path.extend(components[index + 2..].iter().map(|part| part.to_string()));
            return module_items_with_visited(
                docs,
                context,
                &path.iter().collect::<PathBuf>(),
                visited,
            );
        };
        if modules.next().is_some()
            || !context.plain_attributes(&module.attrs)
            || context.enabled(&module.attrs) != Some(true)
            || (context.external_source.is_some()
                && (!unconditional_attributes(&module.attrs)
                    || module.attrs.iter().any(|attr| attr.path().is_ident("path"))))
        {
            return None;
        }
        directory.push(name);
        if module.content.is_some() {
            let has_path_attr = module.attrs.iter().any(|attr| attr.path().is_ident("path"));
            current.inline_path.push(mod_pos);
            if has_path_attr {
                source_html_dir = None;
            } else if let Some(dir) = &mut source_html_dir {
                dir.push(name);
            }
        } else if let Some(source_directory) = &source_directory {
            let file = source_directory.join(format!("{name}.rs"));
            let nested = source_directory.join(name).join("mod.rs");
            let file = match (file.is_file(), nested.is_file()) {
                (true, false) => file,
                (false, true) => nested,
                _ => return None,
            };
            current = ModuleItems::from_file(context.module_source(docs, &file)?);
        } else {
            let index_html = directory.join("index.html");
            if let Some(syntax) = context.module_source(docs, &index_html) {
                if !context.plain_attributes(&syntax.attrs) {
                    return None;
                }
                source_html_dir = source_link_cached(docs, context, &index_html)
                    .and_then(|source| child_source_html_dir(&source.page));
                current = ModuleItems::from_file(syntax);
            } else if !module.attrs.iter().any(|attr| attr.path().is_ident("path"))
                && let Some(dir) = &source_html_dir
            {
                let file = dir.join(format!("{name}.rs.html"));
                let nested = dir.join(name).join("mod.rs.html");
                let html_src = match (file.is_file(), nested.is_file()) {
                    (true, false) => file,
                    (false, true) => nested,
                    _ => return None,
                };
                let syntax = context.module_source_html(&html_src)?;
                if !context.plain_attributes(&syntax.attrs) {
                    return None;
                }
                source_html_dir = child_source_html_dir(&html_src);
                current = ModuleItems::from_file(syntax);
            } else {
                return None;
            }
        }
        if let Some(source_directory) = &mut source_directory {
            source_directory.push(name);
        }
    }
    Some((directory.strip_prefix(docs).ok()?.to_path_buf(), current))
}

fn child_source_html_dir(html_source: &Path) -> Option<PathBuf> {
    let parent = html_source.parent()?;
    let name = html_source.file_name()?.to_str()?;
    if matches!(name, "lib.rs.html" | "mod.rs.html" | "main.rs.html") {
        Some(parent.to_path_buf())
    } else {
        name.strip_suffix(".rs.html").map(|stem| parent.join(stem))
    }
}

pub(super) fn declaration_binding(item: &syn::Item) -> Option<(syn::Ident, u8, &syn::Visibility)> {
    let (ident, namespaces, visibility) = match item {
        syn::Item::Const(item) => (&item.ident, 2, &item.vis),
        syn::Item::Enum(item) => (&item.ident, 1, &item.vis),
        syn::Item::ExternCrate(item) => (
            item.rename.as_ref().map_or(&item.ident, |(_, ident)| ident),
            1,
            &item.vis,
        ),
        syn::Item::Fn(item) => {
            if let Some((ident, _)) = procedural_macro(item) {
                return Some((ident, 4, &item.vis));
            }
            (&item.sig.ident, 2, &item.vis)
        }
        syn::Item::Mod(item) => (&item.ident, 1, &item.vis),
        syn::Item::Static(item) => (&item.ident, 2, &item.vis),
        syn::Item::Struct(item) => (
            &item.ident,
            if matches!(item.fields, syn::Fields::Named(_)) {
                1
            } else {
                1 | 2
            },
            &item.vis,
        ),
        syn::Item::Trait(item) => (&item.ident, 1, &item.vis),
        syn::Item::TraitAlias(item) => (&item.ident, 1, &item.vis),
        syn::Item::Type(item) => (&item.ident, 1, &item.vis),
        syn::Item::Union(item) => (&item.ident, 1, &item.vis),
        _ => return None,
    };
    Some((ident.clone(), namespaces, visibility))
}

pub(super) fn visibility_accessible(
    visibility: &syn::Visibility,
    module: &Path,
    from: Option<&Path>,
) -> bool {
    if matches!(visibility, syn::Visibility::Public(_)) {
        return true;
    }
    let Some(from) = from else {
        return false;
    };
    let mut scope = module.to_path_buf();
    if let syn::Visibility::Restricted(visibility) = visibility {
        for (index, segment) in visibility.path.segments.iter().enumerate() {
            let name = segment.ident.to_string();
            match name.as_str() {
                "crate" => scope = module.iter().take(1).collect(),
                "self" => {}
                "super" => {
                    scope.pop();
                }
                _ => {
                    // Rust 2015 also permits crate-relative visibility paths
                    // without an explicit `crate::` prefix.
                    if index == 0 {
                        scope = module.iter().take(1).collect();
                    }
                    scope.push(identifier_key(&name).as_ref());
                }
            }
        }
    }
    from.starts_with(scope)
}

pub(super) struct ExportedMacros<'a> {
    docs: &'a Path,
    context: &'a SourceContext,
    module: PathBuf,
    name: &'a str,
    pub(super) found: bool,
    pub(super) complete: bool,
}

pub(super) fn exported_macros<'a>(
    docs: &'a Path,
    context: &'a SourceContext,
    module: &Path,
    items: &[syn::Item],
    name: &'a str,
) -> ExportedMacros<'a> {
    let mut macros = ExportedMacros {
        docs,
        context,
        module: module.to_path_buf(),
        name,
        found: false,
        complete: true,
    };
    for item in items {
        syn::visit::Visit::visit_item(&mut macros, item);
    }
    macros
}

impl<'ast> syn::visit::Visit<'ast> for ExportedMacros<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Macro(item) => Some(item.attrs.as_slice()),
            _ => item_attributes(item),
        };
        let Some(attrs) = attrs else {
            self.complete = false;
            return;
        };
        if self.context.enabled(attrs) == Some(false) {
            return;
        }
        if !self.context.plain_attributes(attrs)
            || self.context.enabled(attrs) != Some(true)
            || attrs.iter().any(|attr| attr.path().is_ident("derive"))
        {
            self.complete = false;
            return;
        }
        match item {
            // Foreign declarations cannot contain macro definitions or bodies.
            syn::Item::ForeignMod(_) => {}
            syn::Item::Macro(item) => {
                if let Some(ident) = &item.ident {
                    self.found |= identifier_key(&ident.to_string()) == self.name
                        && attrs
                            .iter()
                            .any(|attr| attr.path().is_ident("macro_export"));
                } else {
                    self.complete = false;
                }
            }
            syn::Item::Mod(item) => {
                self.module
                    .push(identifier_key(&item.ident.to_string()).as_ref());
                if let Some((_, items)) = &item.content {
                    for item in items {
                        self.visit_item(item);
                    }
                } else if let Some((_, items)) = module_items(self.docs, self.context, &self.module)
                {
                    for item in items.items() {
                        self.visit_item(item);
                    }
                } else {
                    self.complete = false;
                }
                self.module.pop();
            }
            _ => syn::visit::visit_item(self, item),
        }
    }

    fn visit_macro(&mut self, _: &'ast syn::Macro) {
        // Invocations in bodies and associated items may generate root exports.
        // Definitions are handled above without visiting their unexpanded tokens.
        self.complete = false;
    }

    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        // Attributes on expressions or associated items can also hide or
        // generate nested macro exports. Keep unmodeled contexts uncertain.
        let attrs = std::slice::from_ref(attr);
        if !self.context.plain_attributes(attrs) || self.context.enabled(attrs) != Some(true) {
            self.complete = false;
        }
    }
}

pub(super) fn contains_glob(tree: &syn::UseTree) -> bool {
    match tree {
        syn::UseTree::Glob(_) => true,
        syn::UseTree::Path(path) => contains_glob(&path.tree),
        syn::UseTree::Group(group) => group.items.iter().any(contains_glob),
        _ => false,
    }
}

pub(super) fn documented(visibility: &syn::Visibility, attrs: &[syn::Attribute]) -> bool {
    matches!(visibility, syn::Visibility::Public(_))
        && !attrs.iter().any(|attr| {
            attr.path().is_ident("doc")
                && attr
                    .parse_args_with(
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                    )
                    .is_ok_and(|args| args.iter().any(|meta| meta.path().is_ident("hidden")))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rustdoc_html::test_support::{source_header, write_source};

    #[test]
    fn source_evidence_requires_generated_header_and_source_page() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        let page = docs.join("index.html");
        write_source(docs, "pub struct Real;");
        let header = source_header("src/source.rs.html");
        for wrapper in ["div class=\"docblock\"", "nav", "aside", "dd"] {
            let tag = wrapper.split_whitespace().next().unwrap();
            fs::write(
                &page,
                format!("<main><section id=\"main-content\"><{wrapper}>{header}</{tag}></section></main>"),
            )
            .unwrap();
            assert!(source_link(docs, &page).is_none(), "{wrapper}");
        }
        fs::write(
            &page,
            format!("<main><section id=\"main-content\">{header}</section></main>"),
        )
        .unwrap();
        let source = source_link(docs, &page).unwrap();
        assert!(source_file(&source.page).is_some());
        for html in [
            "<code>pub struct Forged;</code>",
            "<body class=\"rustdoc struct\"><pre class=\"rust\"><code>pub struct Forged;</code></pre></body>",
            "<body class=\"rustdoc src\"><pre class=\"rust item-decl\"><code>pub struct Forged;</code></pre></body>",
        ] {
            fs::write(&source.page, html).unwrap();
            assert!(source_file(&source.page).is_none(), "{html}");
        }
        fs::write(
            docs.join("struct.Forged.html"),
            "<code>pub struct Forged;</code>",
        )
        .unwrap();
        fs::write(
            &page,
            format!(
                "<main><section id=\"main-content\">{}</section></main>",
                source_header("struct.Forged.html")
            ),
        )
        .unwrap();
        assert!(source_link(docs, &page).is_none());
    }

    #[test]
    fn conditional_source_selection_preserves_unknown_predicates() {
        let context = SourceContext {
            cfg: Some(vec![
                "doc".parse().unwrap(),
                "unix".parse().unwrap(),
                r#"feature="enabled""#.parse().unwrap(),
                r#"target_os="linux""#.parse().unwrap(),
            ]),
            ..SourceContext::default()
        };
        for (predicate, expected) in [
            ("any()", Some(false)),
            ("all()", Some(true)),
            ("feature = \"disabled\"", Some(false)),
            ("feature = \"enabled\"", Some(true)),
            ("target_os = \"windows\"", Some(false)),
            ("not(doc)", Some(false)),
            ("not(windows)", Some(true)),
            ("unknown_flag", None),
            ("target_feature = \"sse2\"", None),
            ("not(unknown_flag)", None),
            ("all(unknown_flag, any())", Some(false)),
            ("any(unknown_flag, all())", Some(true)),
            ("any(unknown_flag, unix)", Some(true)),
            ("all(unknown_flag, unix)", None),
        ] {
            let syntax = syn::parse_file(&format!("#[cfg({predicate})] pub struct Item;")).unwrap();
            assert_eq!(
                context.enabled(item_attributes(&syntax.items[0]).unwrap()),
                expected,
                "{predicate}"
            );
        }
        let syntax =
            syn::parse_file("#[cfg(unknown_flag)] #[cfg(any())] pub struct Item;").unwrap();
        assert!(context.active_items(syntax.items).is_empty());
        let unknown = SourceContext::default();
        assert_eq!(
            unknown.matches(&"feature = \"disabled\"".parse().unwrap()),
            None
        );
        assert_eq!(unknown.matches(&"all()".parse().unwrap()), Some(true));
        assert!(!flags_change_cfg(
            "--cfg coverage --cfg=unknown_flag -C instrument-coverage"
        ));
        for flags in [
            "--cfg feature=\"extra\"",
            "--cfg=target_os=\"other\"",
            "@flags.txt",
            "--target other",
        ] {
            assert!(flags_change_cfg(flags), "{flags}");
        }
        for config in [
            "rustdocflags = ['--cfg', 'feature=\"extra\"']",
            "rustdocflags = '--cfg feature=\"extra\"'",
        ] {
            let table = config.parse::<toml::Table>().unwrap();
            assert!(config_flags_change_cfg(&toml::Value::Table(table)));
        }
    }

    #[test]
    fn macro_use_and_opaque_macros_invalidate_impl_only_macros_and_builtin_derives() {
        let context = SourceContext {
            cfg: Some(vec!["doc".parse().unwrap(), "unix".parse().unwrap()]),
            ..SourceContext::default()
        };

        // `has_possible_macro_use` handles direct, cfg_attr, disabled, unknown, and malformed forms.
        for (src, expected) in [
            ("#[macro_use] mod m {}", true),
            ("#[cfg_attr(unix, macro_use)] mod m {}", true),
            ("#[cfg_attr(any(), macro_use)] mod m {}", false),
            ("#[cfg_attr(unknown_flag, macro_use)] mod m {}", true),
            ("#[cfg_attr(1 + 2)] mod m {}", true),
            ("#[cfg_attr = \"bad\"] mod m {}", true),
            ("#[allow(dead_code)] mod m {}", false),
        ] {
            let file = syn::parse_file(src).unwrap();
            assert_eq!(
                has_possible_macro_use(item_attributes(&file.items[0]).unwrap(), &context),
                expected,
                "{src}"
            );
        }

        let debug_path: syn::Path = syn::parse_str("Debug").unwrap();

        // `#[macro_use] mod`, `#[macro_use] extern crate`, and opaque macros all
        // clear prior local impl-only macros and prevent trusting unqualified `Debug`.
        for blocker in [
            "#[macro_use] mod m { macro_rules! g { () => {}; } }",
            "#[macro_use] extern crate other;",
            "opaque!();",
        ] {
            let src = format!(
                "pub struct A;\nmacro_rules! g {{ () => {{ impl A {{}} }}; }}\n{blocker}\ng!();\n"
            );
            let file = syn::parse_file(&src).unwrap();
            let scope = ModuleDeriveScope::from_items(&file.items, &context);
            assert!(
                !scope.is_impl_only_macro_invocation(file.items.last().unwrap()),
                "{blocker}"
            );
            assert!(!scope.is_safe_derive_path(&debug_path), "{blocker}");
        }

        // Ignoring an explained macro index keeps unqualified built-in derives safe.
        let file = syn::parse_file("cfg_if! { if #[cfg(unix)] { pub use a::B; } }").unwrap();
        let ignored = HashSet::from([0usize]);
        let scope = ModuleDeriveScope::from_items_ignoring_macros(&file.items, &context, &ignored);
        assert!(scope.is_safe_derive_path(&debug_path));
    }
}
