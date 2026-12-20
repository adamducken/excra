use super::page::{ParsedPage, Reexport, extract_item_decl, item_namespaces, parse_reexport_code};
use super::source::{
    ItemIdentity, SourceBindings, SourcePath, declared_reexport, item_identity,
    omitted_source_glob_namespaces, resolve_source_path, source_bindings, source_glob_bindings,
    source_struct_namespaces,
};
use super::syntax::{SourceContext, contains_glob, declaration_binding, documented, module_items};
use super::{
    ExternalCrate, HtmlItem, is_external_url, local_link, page_kind, read_html, type_kind,
};
use crate::cargo_graph::UnitKey;
#[cfg(test)]
use crate::imports::ImportPath;
use crate::imports::identifier_key;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ExternalTarget {
    pub(crate) unit: UnitKey,
    pub(crate) path: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PendingExternal {
    pub(crate) unit: UnitKey,
    pub(crate) path: Vec<String>,
    pub(crate) self_parent: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LookupOutcome {
    pub(crate) pages: Vec<(PathBuf, u8)>,
    pub(crate) external: Vec<PendingExternal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateSet {
    local: Vec<(HtmlItem, u8)>,
    external: Vec<(ExternalTarget, u8)>,
}

struct CollectedCandidates {
    local: Vec<(HtmlItem, u8)>,
    external: Vec<(ExternalTarget, u8)>,
    uncertain: bool,
    unavailable: Option<String>,
}

struct Bindings {
    explicit: Vec<(HtmlItem, u8)>,
    external: Vec<(ExternalTarget, u8)>,
    unlinked_named: bool,
    omitted_glob: u8,
    globs: Vec<Option<String>>,
    shadowed: u8,
    uncertain_documented: u8,
    unavailable: u8,
    source_complete: u8,
}

enum RedirectTarget {
    Canonical,
    Redirect(HtmlItem),
}

pub(crate) struct HtmlLookup<'a> {
    docs: &'a Path,
    external_crates: &'a [ExternalCrate],
    source_context: SourceContext,
    redirects: HashMap<PathBuf, RedirectTarget>,
    item_decls: HashMap<PathBuf, Option<String>>,
    completed: HashMap<(HtmlItem, String, bool), Result<CandidateSet, String>>,
    #[cfg(test)]
    expansions: usize,
}

impl<'a> HtmlLookup<'a> {
    pub(super) fn new(
        docs: &'a Path,
        external_crates: &'a [ExternalCrate],
        source_context: &'a SourceContext,
    ) -> Self {
        Self {
            docs,
            external_crates,
            source_context: source_context.for_lookup(),
            redirects: HashMap::new(),
            item_decls: HashMap::new(),
            completed: HashMap::new(),
            #[cfg(test)]
            expansions: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn find_pages(
        &mut self,
        crate_name: &str,
        import: &ImportPath,
    ) -> Result<Vec<PathBuf>, String> {
        let path = import
            .segments
            .iter()
            .cloned()
            .chain(import.item.iter().cloned())
            .collect::<Vec<_>>();
        let outcome =
            self.find_target(crate_name, &path, import.self_parent, &import.full_path())?;
        if outcome.pages.is_empty() {
            return Err(format!(
                "item '{}' not found in rustdoc HTML",
                import.full_path()
            ));
        }
        Ok(outcome.pages.into_iter().map(|(page, _)| page).collect())
    }

    pub(crate) fn find_target(
        &mut self,
        crate_name: &str,
        path: &[String],
        self_parent: bool,
        display_path: &str,
    ) -> Result<LookupOutcome, String> {
        let mut item = HtmlItem::new(self.docs.join(crate_name).join("index.html"));
        if path.is_empty() {
            item = self.follow_redirect(&item)?;
            return Ok(LookupOutcome {
                pages: vec![(item.page, 1)],
                external: Vec::new(),
            });
        }
        let mut external = Vec::new();
        let last = path.len() - 1;
        for (index, segment) in path[..last].iter().enumerate() {
            item = self.follow_redirect(&item)?;
            let name = identifier_key(segment);
            if item.fragment.is_some() || !matches!(item.kind(), Some("index" | "enum")) {
                return Err(format!("item '{display_path}' has no rustdoc HTML page"));
            }
            let candidates = self.candidates(&item, name.as_ref(), true)?;
            for (target, _) in candidates.external {
                let mut next_path = target.path;
                next_path.extend_from_slice(&path[index + 1..]);
                external.push(PendingExternal {
                    unit: target.unit,
                    path: next_path,
                    self_parent,
                });
            }
            match candidates.local.as_slice() {
                [(next, _)] => item = next.clone(),
                [] => {
                    return Ok(LookupOutcome {
                        pages: Vec::new(),
                        external,
                    });
                }
                _ => {
                    return Err(format!(
                        "ambiguous rustdoc HTML matches for item '{display_path}'; cannot establish one canonical definition"
                    ));
                }
            }
        }
        item = self.follow_redirect(&item)?;
        if item.fragment.is_some() || !matches!(item.kind(), Some("index" | "enum")) {
            return Err(format!("item '{display_path}' has no rustdoc HTML page"));
        }
        let terminal = identifier_key(&path[last]);
        let candidates = self.candidates(&item, terminal.as_ref(), self_parent)?;
        for (target, _) in candidates.external {
            external.push(PendingExternal {
                unit: target.unit,
                path: target.path,
                self_parent,
            });
        }
        let mut pages: Vec<(PathBuf, u8)> = Vec::with_capacity(candidates.local.len());
        for (candidate, ns) in candidates.local {
            let candidate = self.follow_redirect(&candidate)?;
            if self_parent && !matches!(candidate.kind(), Some("index" | "enum" | "trait")) {
                return Err(format!(
                    "item '{display_path}' cannot be a self import parent; expected a module, enum, or trait"
                ));
            }
            if let Some(existing) = pages.iter_mut().find(|(page, _)| page == &candidate.page) {
                existing.1 |= ns;
            } else {
                pages.push((candidate.page, ns));
            }
        }
        Ok(LookupOutcome { pages, external })
    }

    fn page(&self, path: &Path) -> Result<Rc<ParsedPage>, String> {
        self.source_context.parsed_page(path)
    }

    fn item_decl(&mut self, path: &Path) -> Result<Option<String>, String> {
        if let Some(decl) = self.item_decls.get(path) {
            return Ok(decl.clone());
        }
        let html = read_html(path)?;
        let decl = extract_item_decl(&html).map(str::to_string);
        self.item_decls.insert(path.to_path_buf(), decl.clone());
        Ok(decl)
    }

    fn follow_redirect(&mut self, item: &HtmlItem) -> Result<HtmlItem, String> {
        let mut item = item.clone();
        let mut visited = HashSet::new();
        loop {
            match self.redirects.get(&item.page) {
                Some(RedirectTarget::Canonical) => return Ok(item),
                Some(RedirectTarget::Redirect(next)) => {
                    if !visited.insert(item.page.clone()) {
                        return Err("cycle in rustdoc HTML redirects".into());
                    }
                    item = HtmlItem {
                        page: next.page.clone(),
                        fragment: next.fragment.clone().or(item.fragment),
                    };
                    continue;
                }
                None => {}
            }
            let html = read_html(&item.page)?;
            if html.contains("<main") {
                if matches!(page_kind(&item.page), Some("struct" | "enum")) {
                    self.item_decls
                        .entry(item.page.clone())
                        .or_insert_with(|| extract_item_decl(&html).map(str::to_string));
                }
                self.redirects
                    .insert(item.page.clone(), RedirectTarget::Canonical);
                return Ok(item);
            }
            if !visited.insert(item.page.clone()) {
                return Err("cycle in rustdoc HTML redirects".into());
            }
            let href = html
                .split_once("URL=")
                .and_then(|(_, tail)| tail.split('"').next())
                .ok_or_else(|| format!("{} is not a rustdoc HTML page", item.page.display()))?;
            let next = local_link(
                self.docs,
                item.page.parent().expect("page has a parent"),
                href,
            )?;
            self.redirects
                .insert(item.page.clone(), RedirectTarget::Redirect(next.clone()));
            item = HtmlItem {
                page: next.page,
                fragment: next.fragment.or(item.fragment),
            };
        }
    }

    fn candidates(
        &mut self,
        item: &HtmlItem,
        name: &str,
        type_only: bool,
    ) -> Result<CandidateSet, String> {
        let item = self.follow_redirect(item)?;
        let key = (item.clone(), name.to_string(), type_only);
        if let Some(result) = self.completed.get(&key) {
            return result.clone();
        }
        let result = self.collect_candidates(&item, name, type_only).and_then(
            |CollectedCandidates {
                 local: mut items,
                 mut external,
                 uncertain,
                 unavailable,
             }| {
                items.sort_by(|left, right| left.0.cmp(&right.0));
                if items.len() > 1 {
                    let mut by_identity: HashMap<ItemIdentity, usize> = HashMap::new();
                    let mut distinct: Vec<(HtmlItem, u8)> = Vec::new();
                    for (candidate, ns) in items {
                        let identity = item_identity(
                            self.docs,
                            self.external_crates,
                            &self.source_context,
                            &candidate,
                            &mut HashSet::new(),
                        )?;
                        if let Some(&existing) = by_identity.get(&identity) {
                            distinct[existing].1 |= ns;
                        } else {
                            by_identity.insert(identity, distinct.len());
                            distinct.push((candidate, ns));
                        }
                    }
                    items = distinct;
                }
                external.sort_by(|left, right| left.0.cmp(&right.0));
                let mut seen_namespaces = 0u8;
                let mut same_namespace_conflict = false;
                for (_, ns) in &items {
                    if seen_namespaces & *ns != 0 {
                        same_namespace_conflict = true;
                    }
                    seen_namespaces |= *ns;
                }
                for (target, ns) in &external {
                    if target.path.is_empty() {
                        if seen_namespaces & *ns != 0 {
                            same_namespace_conflict = true;
                        }
                        seen_namespaces |= *ns;
                    }
                }
                if same_namespace_conflict {
                    return Err(format!(
                        "ambiguous rustdoc HTML matches for '{name}'; cannot establish one canonical definition"
                    ));
                }
                if let Some(error) = unavailable {
                    return Err(error);
                }
                if uncertain && (!items.is_empty() || !external.is_empty()) {
                    return Err(format!(
                        "cannot establish binding '{name}' through a glob: source bindings are incomplete"
                    ));
                }
                items.sort_by(|left, right| {
                    left.1
                        .trailing_zeros()
                        .cmp(&right.1.trailing_zeros())
                        .then_with(|| left.0.cmp(&right.0))
                });
                Ok(CandidateSet {
                    local: items,
                    external,
                })
            },
        );
        self.completed.insert(key, result.clone());
        result
    }

    fn collect_candidates(
        &mut self,
        root: &HtmlItem,
        name: &str,
        type_only: bool,
    ) -> Result<CollectedCandidates, String> {
        let mut pending = vec![(root.clone(), if type_only { 1 } else { 1 | 2 | 4 }, 0)];
        let mut visited: HashMap<(PathBuf, u8), u8> = HashMap::new();
        let mut candidates: HashMap<HtmlItem, u8> = HashMap::new();
        let mut external_candidates: HashMap<ExternalTarget, u8> = HashMap::new();
        let mut matched_namespaces = 0;
        let mut uncertain_match = false;
        let mut incomplete_namespaces = 0;
        let mut unavailable = None;
        let mut unavailable_namespaces = 0;
        let mut unlinked_named = false;
        let mut omitted_glob = 0;
        while let Some((item, namespaces, uncertain)) = pending.pop() {
            let item = match self.follow_redirect(&item) {
                Ok(item) => item,
                Err(error) => {
                    unavailable.get_or_insert(error);
                    unavailable_namespaces |= namespaces;
                    continue;
                }
            };
            if item.fragment.is_some() {
                continue;
            }
            let seen = visited.entry((item.page.clone(), uncertain)).or_default();
            let namespaces = namespaces & !*seen;
            if namespaces == 0 {
                continue;
            }
            *seen |= namespaces;
            #[cfg(test)]
            {
                self.expansions += 1;
            }
            let Bindings {
                explicit,
                external,
                unlinked_named: missing_link,
                omitted_glob: omitted_source_glob,
                globs,
                shadowed,
                uncertain_documented,
                unavailable: omitted_public,
                source_complete,
            } = match self.bindings(&item, name, namespaces, item != *root) {
                Ok(bindings) => bindings,
                Err(error) if item == *root => return Err(error),
                Err(error) => {
                    unavailable.get_or_insert(error);
                    unavailable_namespaces |= namespaces;
                    continue;
                }
            };
            let visible = explicit
                .iter()
                .fold(0, |all, (_, namespaces)| all | namespaces)
                | external
                    .iter()
                    .fold(0, |all, (_, namespaces)| all | namespaces);
            if item != *root {
                // Explicit HTML bindings remain available; absent entries on
                // a terminal glob page need source evidence too.
                incomplete_namespaces |= namespaces & !source_complete & !visible;
            }
            let missing = if item == *root {
                if visible == 0 {
                    shadowed
                } else {
                    shadowed & !uncertain_documented
                }
            } else {
                omitted_public
            } & !visible;
            unlinked_named |= missing_link;
            omitted_glob |= omitted_source_glob;
            if !missing_link && missing & namespaces != 0 {
                return Err(format!(
                    "binding '{name}' has no available rustdoc HTML page; cannot establish a glob match"
                ));
            }
            for (item, binding_namespaces) in explicit {
                let active = binding_namespaces & namespaces;
                if active != 0 {
                    matched_namespaces |= active;
                    uncertain_match |= active & uncertain != 0;
                    *candidates.entry(item).or_default() |= active;
                }
            }
            for (target, binding_namespaces) in external {
                let active = binding_namespaces & namespaces;
                if active != 0 {
                    matched_namespaces |= active;
                    uncertain_match |= active & uncertain != 0;
                    *external_candidates.entry(target).or_default() |= active;
                }
            }
            let remaining = namespaces & !shadowed;
            if remaining == 0 {
                continue;
            }
            for href in globs {
                let target = href.map_or_else(
                    || {
                        Err(format!(
                            "rustdoc glob re-export has no link; cannot establish binding '{name}'"
                        ))
                    },
                    |href| {
                        local_link(
                            self.docs,
                            item.page.parent().expect("page has a parent"),
                            &href,
                        )
                    },
                );
                match target {
                    Ok(page) => {
                        pending.push((page, remaining, uncertain | (remaining & !source_complete)))
                    }
                    Err(error) => {
                        unavailable.get_or_insert(error);
                        unavailable_namespaces |= remaining;
                    }
                }
            }
        }
        let unavailable = if unlinked_named {
            Some(format!(
                "rustdoc re-export for '{name}' has no link; no available rustdoc HTML page for that binding"
            ))
        } else if omitted_glob & matched_namespaces != 0 {
            Some(format!(
                "cannot establish a unique binding for '{name}': a glob omitted from rustdoc may also supply it"
            ))
        } else {
            unavailable.filter(|_| {
                (candidates.is_empty() && external_candidates.is_empty())
                    || unavailable_namespaces & matched_namespaces != 0
            })
        };
        Ok(CollectedCandidates {
            local: candidates.into_iter().collect(),
            external: external_candidates.into_iter().collect(),
            uncertain: uncertain_match || incomplete_namespaces & matched_namespaces != 0,
            unavailable,
        })
    }

    fn bindings(
        &mut self,
        item: &HtmlItem,
        name: &str,
        namespaces: u8,
        through_glob: bool,
    ) -> Result<Bindings, String> {
        let docs = self.docs;
        let type_only = namespaces == 1;
        let page = self.page(&item.page)?;
        let directory = item.page.parent().expect("page has a parent");
        let mut candidates = Vec::new();
        let mut external_bindings = Vec::new();
        let mut unlinked_named = false;
        let mut repeated_row = false;
        if page_kind(&item.page) == Some("enum") {
            if page.variants.contains(name) {
                candidates.push((
                    HtmlItem {
                        page: item.page.clone(),
                        fragment: Some(format!("variant.{name}")),
                    },
                    None,
                ));
            }
        } else {
            let module = directory.join(name).join("index.html");
            if module.is_file()
                && let Some(&count) = page.links.get(&format!("{name}/index.html"))
            {
                repeated_row |= count > 1;
                candidates.push((HtmlItem::new(module), None));
            }
            for kind in [
                "struct",
                "enum",
                "union",
                "trait",
                "type",
                "traitalias",
                "fn",
                "constant",
                "static",
                "macro",
                "attr",
                "derive",
                "primitive",
            ] {
                if type_only && !type_kind(kind) {
                    continue;
                }
                let file = format!("{kind}.{name}.html");
                let candidate = directory.join(&file);
                if candidate.is_file()
                    && let Some(&count) = page.links.get(&file)
                {
                    repeated_row |= count > 1;
                    candidates.push((HtmlItem::new(candidate), None));
                }
            }
            let reexport_id = format!("reexport.{name}");
            for Reexport {
                id,
                href,
                label,
                code,
            } in &page.reexports
            {
                if id != &reexport_id
                    && !id
                        .strip_prefix(&format!("{reexport_id}-"))
                        .is_some_and(|suffix| {
                            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                        })
                {
                    continue;
                }
                if let Some(href) = href {
                    let kind = page_kind(Path::new(href.split('#').next().unwrap_or(href)));
                    if type_only && kind.is_some_and(|kind| !type_kind(kind)) {
                        continue;
                    }
                    if !is_external_url(href) {
                        candidates.push((local_link(docs, directory, href)?, Some(label.clone())));
                        continue;
                    }
                    if let Some(target) =
                        self.resolve_external_reexport(item, directory, &page, code, namespaces)
                    {
                        let ext_ns = if target.path.is_empty() {
                            1
                        } else {
                            namespaces
                        };
                        if !type_only || ext_ns & 1 != 0 {
                            external_bindings.push((target, ext_ns & namespaces));
                        }
                        continue;
                    }
                    candidates.push((local_link(docs, directory, href)?, Some(label.clone())));
                    continue;
                }
                if let Some(target) =
                    self.resolve_external_reexport(item, directory, &page, code, namespaces)
                {
                    let ext_ns = if target.path.is_empty() {
                        1
                    } else {
                        namespaces
                    };
                    if !type_only || ext_ns & 1 != 0 {
                        external_bindings.push((target, ext_ns & namespaces));
                    }
                } else {
                    unlinked_named = true;
                }
            }
        }
        let globs = page.globs.clone();
        let mut bindings = Vec::new();
        let mut ordinary_bindings = 0;
        for (candidate, label) in candidates {
            let mut candidate = self.follow_redirect(&candidate)?;
            // Older rustdoc links a re-exported variant to the bare enum
            // page. The anchor names the original item even after a rename.
            if let Some(label) = &label
                && candidate.kind() == Some("enum")
            {
                let label = identifier_key(label);
                let is_variant = self
                    .page(&candidate.page)?
                    .variants
                    .contains(label.as_ref());
                let enum_name = candidate
                    .page
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.strip_prefix("enum."));
                if is_variant && enum_name != Some(&label) {
                    candidate.fragment = Some(format!("variant.{label}"));
                } else if type_only && (is_variant || enum_name != Some(&label)) {
                    // A chain of aliases or a variant named like its enum is
                    // ambiguous from the anchor alone. Require a proven parent.
                    let parent = resolve_source_path(
                        docs,
                        &self.source_context,
                        directory.strip_prefix(docs).expect("page is inside docs"),
                        false,
                        vec![name.into()],
                        1,
                        &mut HashSet::new(),
                    );
                    if !matches!(parent, Some(SourcePath::Local(path)) if path.last().map(String::as_str) == enum_name)
                    {
                        return Err(format!(
                            "item '{name}' has no rustdoc HTML page for child traversal"
                        ));
                    }
                }
            }
            if !type_only || candidate.kind().is_some_and(type_kind) {
                let mut namespaces = if matches!(candidate.kind(), Some("struct" | "variant")) {
                    let decl = self.item_decl(&candidate.page)?;
                    item_namespaces(&candidate, decl.as_deref().unwrap_or_default())?
                } else {
                    item_namespaces(&candidate, "")?
                };
                if candidate.kind() == Some("struct")
                    && let Some(source) = source_struct_namespaces(
                        docs,
                        &self.source_context,
                        directory.strip_prefix(docs).expect("page is inside docs"),
                        name,
                    )
                {
                    namespaces = source;
                }
                ordinary_bindings += usize::from(label.is_none());
                bindings.push((candidate, namespaces));
            }
        }
        let follows_globs = through_glob || !globs.is_empty();
        let local_visible = bindings
            .iter()
            .fold(0, |all, (_, namespaces)| all | namespaces);
        let external_root_visible = external_bindings
            .iter()
            .filter(|(target, _)| target.path.is_empty())
            .fold(0, |all, (_, namespaces)| all | namespaces);
        let visible = local_visible | external_root_visible;
        let relevant = if follows_globs {
            namespaces
        } else {
            namespaces & visible
        };
        let mut source = SourceBindings::default();
        let mut omitted_glob = 0;
        let mut inline_glob = 0;
        if page_kind(&item.page) == Some("enum") {
            source.complete = 1 | 2 | 4;
        } else if relevant != 0
            && let Some((module, module_items)) = module_items(
                docs,
                &self.source_context,
                directory.strip_prefix(docs).expect("page is inside docs"),
            )
            && (follows_globs
                || module_items.items().iter().any(|item| {
                    matches!(
                        item,
                        syn::Item::Use(import)
                            if documented(&import.vis, &import.attrs)
                                && contains_glob(&import.tree)
                    )
                }))
        {
            let items = module_items.items();
            source = source_bindings(docs, &self.source_context, &module, items, name, relevant);
            if source.glob_count > globs.len() {
                // Rustdoc lists inlined glob items as ordinary rows, even when
                // a private declaration or a named re-export takes precedence.
                let (ordinary, named) = bindings.split_at_mut(ordinary_bindings);
                let masked = named
                    .iter()
                    .fold(source.undocumented, |mask, (_, ns)| mask | ns);
                for (_, ns) in ordinary.iter_mut() {
                    *ns &= !masked;
                    inline_glob |= *ns & !source.shadowed;
                }
                // When the winning named import was also inlined, its local
                // page may have been overwritten. Use the original page.
                if repeated_row
                    && let [(candidate, ns)] = ordinary
                    && *ns & source.shadowed != 0
                    && let Some(ItemIdentity::Page(origin)) = declared_reexport(
                        docs,
                        self.external_crates,
                        &self.source_context,
                        candidate,
                    )
                {
                    *candidate = self.follow_redirect(&origin)?;
                    repeated_row = false;
                }
                // Rustdoc may collapse two definitions onto one filename or
                // omit the inlined row altogether, depending on import order.
                let remaining = relevant & !source.shadowed;
                if source.glob_count > 1
                    && remaining != 0
                    && let Some(origins) = source_glob_bindings(
                        docs,
                        &self.source_context,
                        &module,
                        &module,
                        name,
                        remaining,
                        &mut HashSet::new(),
                    )
                {
                    if origins.len() > 1 {
                        return Err(format!(
                            "ambiguous rustdoc HTML matches for '{name}' from distinct glob definitions"
                        ));
                    }
                    if origins.len() == 1 && inline_glob != 0 {
                        repeated_row = false;
                    }
                }
            }
            if follows_globs || source.glob_count > 0 {
                omitted_glob = omitted_source_glob_namespaces(
                    docs,
                    &self.source_context,
                    &module,
                    items,
                    name,
                    relevant & !source.shadowed,
                );
            }
        }
        if repeated_row {
            return Err(format!(
                "ambiguous rustdoc HTML matches for '{name}': multiple definitions share a page"
            ));
        }
        Ok(Bindings {
            explicit: bindings,
            external: external_bindings,
            unlinked_named,
            omitted_glob,
            globs,
            shadowed: (source.shadowed & relevant) | (visible & !inline_glob),
            uncertain_documented: source.uncertain_documented & relevant,
            unavailable: source.public,
            source_complete: source.complete,
        })
    }

    fn resolve_external_reexport(
        &self,
        item: &HtmlItem,
        directory: &Path,
        page: &ParsedPage,
        code: &str,
        namespaces: u8,
    ) -> Option<ExternalTarget> {
        let (leading_colon, mut segments, is_extern_crate) = parse_reexport_code(code)?;
        let parent_unit = self.source_context.unit.as_ref()?;
        if !leading_colon && !is_extern_crate {
            if page
                .links
                .contains_key(&format!("{}/index.html", segments[0]))
            {
                return None;
            }
            let relative = directory.strip_prefix(self.docs).ok()?;
            match resolve_source_path(
                self.docs,
                &self.source_context,
                relative,
                false,
                segments.clone(),
                namespaces,
                &mut HashSet::new(),
            ) {
                Some(SourcePath::Local(_)) => return None,
                Some(SourcePath::External(external)) => segments = external,
                None => {
                    if let Some((_, module_items)) =
                        module_items(self.docs, &self.source_context, relative)
                        && module_items.items().iter().any(|item| {
                            !matches!(item, syn::Item::ExternCrate(_))
                                && declaration_binding(item).is_some_and(|(ident, _, _)| {
                                    identifier_key(&ident.to_string()) == segments[0]
                                })
                        })
                    {
                        return None;
                    }
                }
            }
        }
        let crate_name = segments.first()?;
        let lookup_unit = |unit: &UnitKey| -> Option<UnitKey> {
            let mut matches = self
                .external_crates
                .iter()
                .filter(|dep| dep.parent == *unit && dep.name == *crate_name)
                .map(|dep| &dep.unit);
            let first = matches.next()?;
            if matches.any(|other| other != first) {
                return None;
            }
            Some(first.clone())
        };
        let unit = lookup_unit(parent_unit).or_else(|| {
            let ItemIdentity::External { package, .. } =
                declared_reexport(self.docs, self.external_crates, &self.source_context, item)?
            else {
                return None;
            };
            lookup_unit(&(package, parent_unit.1))
        })?;
        Some(ExternalTarget {
            unit,
            path: segments[1..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rustdoc_html::test_support::{source_header, write_source};
    use std::fs;

    #[test]
    fn failed_glob_redirects_and_bindings_do_not_certify_another_candidate() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        let crate_dir = docs.join("fixture");
        for module in ["local", "broken"] {
            fs::create_dir_all(crate_dir.join(module)).unwrap();
        }
        write_source(docs, "pub mod local { pub struct Item; } pub mod broken {}");
        fs::write(
            crate_dir.join("index.html"),
            format!(
                r#"<main><section id="main-content">{}<dl class="item-table">
<dt><code>pub use <a href="local/index.html">local</a>::*;</code></dt>
<dt><code>pub use <a href="broken/index.html">broken</a>::*;</code></dt>
</dl></section></main>"#,
                source_header("../src/source.rs.html")
            ),
        )
        .unwrap();
        fs::write(
            crate_dir.join("local/index.html"),
            r#"<main><section id="main-content"><dl class="item-table"><dt><a href="struct.Item.html">Item</a></dt></dl></section></main>"#,
        )
        .unwrap();
        fs::write(
            crate_dir.join("local/struct.Item.html"),
            r#"<main><pre class="rust item-decl"><code>pub struct Item;</code></pre></main>"#,
        )
        .unwrap();
        for (html, message) in [
            (r#"<meta content="URL=missing.html">"#, "unavailable"),
            (r#"<meta content="URL=index.html">"#, "cycle"),
            (
                r#"<main><section id="main-content"><dl class="item-table"><dt id="reexport.Item"><code>pub use <a href="missing.html">Missing</a> as Item;</code></dt></dl></section></main>"#,
                "unavailable",
            ),
        ] {
            fs::write(crate_dir.join("broken/index.html"), html).unwrap();
            let context = SourceContext::default();
            let mut lookup = HtmlLookup::new(docs, &[], &context);
            let error = lookup
                .candidates(&HtmlItem::new(crate_dir.join("index.html")), "Item", false)
                .unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn brace_lookup_reads_only_the_root_source_for_direct_functions() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        let crate_dir = docs.join("fixture");
        fs::create_dir(&crate_dir).unwrap();
        let functions = (0..6)
            .map(|index| format!("function{index}"))
            .collect::<Vec<_>>();
        let mut source = String::new();
        let mut links = String::new();
        for name in &functions {
            source.push_str(&format!("pub fn {name}() {{}}\n"));
            links.push_str(&format!(r#"<dt><a href="fn.{name}.html">{name}</a></dt>"#));
            fs::write(crate_dir.join(format!("fn.{name}.html")), "<main></main>").unwrap();
        }
        write_source(docs, "pub fn child() {}");
        fs::rename(
            docs.join("src/source.rs.html"),
            docs.join("src/child.rs.html"),
        )
        .unwrap();
        for index in 0..60 {
            let module = crate_dir.join(format!("module{index}"));
            fs::create_dir(&module).unwrap();
            source.push_str(&format!("pub mod module{index};\n"));
            fs::write(
                module.join("index.html"),
                format!(
                    r#"<main><section id="main-content">{}</section></main>"#,
                    source_header("../../src/child.rs.html")
                ),
            )
            .unwrap();
        }
        write_source(docs, &source);
        fs::write(crate_dir.join("index.html"), format!(
            r#"<main><section id="main-content">{}<dl class="item-table">{links}</dl></section></main>"#,
            source_header("../src/source.rs.html")
        )).unwrap();
        let context = SourceContext::default();
        let mut lookup = HtmlLookup::new(docs, &[], &context);
        let imports =
            crate::imports::parse_use_lines(&format!("use fixture::{{{}}};", functions.join(", ")))
                .unwrap();
        for (name, import) in functions.iter().zip(imports) {
            assert_eq!(
                lookup.find_pages("fixture", &import).unwrap(),
                vec![crate_dir.join(format!("fn.{name}.html"))]
            );
        }
        assert_eq!(lookup.source_context.cache.borrow().module_reads, 1);
    }

    #[test]
    fn shared_glob_graphs_expand_each_page_once_and_reuse_completed_lookups() {
        for levels in [15, 30, 60] {
            let dir = tempfile::TempDir::new().unwrap();
            let docs = dir.path();
            let crate_dir = docs.join("fixture");
            let write_module = |name: &str, body: String| {
                let directory = crate_dir.join(name);
                fs::create_dir_all(&directory).unwrap();
                let source = if name.is_empty() {
                    "../src/source.rs.html"
                } else {
                    "../../src/source.rs.html"
                };
                fs::write(directory.join("index.html"), format!("<main><section id=\"main-content\">{}<dl class=\"item-table\">{body}</dl></section></main>", source_header(source))).unwrap();
            };
            let glob = |href: &str| {
                format!("<dt><code>pub use <a href=\"{href}\">module</a>::*;</code></dt>")
            };
            write_module(
                "leaf",
                "<dt><a href=\"struct.Item.html\">Item</a></dt>".to_string()
                    + &glob("../index.html"),
            );
            let definition = crate_dir.join("leaf/struct.Item.html");
            fs::write(
                &definition,
                "<main><pre class=\"rust item-decl\"><code>pub struct Item;</code></pre></main>",
            )
            .unwrap();
            let mut source = "pub mod leaf { pub struct Item; }".to_string();
            for level in 0..levels {
                let previous = if level == 0 {
                    vec!["leaf".to_string()]
                } else {
                    vec![format!("a{}", level - 1), format!("b{}", level - 1)]
                };
                let exports = previous
                    .iter()
                    .map(|name| glob(&format!("../{name}/index.html")))
                    .collect::<String>();
                for side in ["a", "b"] {
                    write_module(&format!("{side}{level}"), exports.clone());
                    source.push_str(&format!("pub mod {side}{level} {{}}"));
                }
            }
            write_source(docs, &source);
            write_module(
                "",
                glob(&format!("a{}/index.html", levels - 1))
                    + &glob(&format!("b{}/index.html", levels - 1)),
            );
            let root = HtmlItem::new(crate_dir.join("index.html"));
            let context = SourceContext::default();
            let mut lookup = HtmlLookup::new(docs, &[], &context);
            let result = lookup.candidates(&root, "Item", false).unwrap();
            assert_eq!(
                result,
                CandidateSet {
                    local: vec![(HtmlItem::new(definition.clone()), 1 | 2)],
                    external: Vec::new(),
                }
            );
            assert_eq!(lookup.expansions, 2 * levels + 2);
            let parsed = lookup.source_context.cache.borrow().pages.len();
            assert_eq!(parsed, 2 * levels + 2);
            assert_eq!(lookup.candidates(&root, "Item", false).unwrap(), result);
            assert_eq!(lookup.expansions, 2 * levels + 2);
            assert_eq!(
                lookup.candidates(&root, "Item", true).unwrap(),
                CandidateSet {
                    local: vec![(HtmlItem::new(definition), 1)],
                    external: Vec::new(),
                }
            );
            assert_eq!(lookup.expansions, 2 * (2 * levels + 2));
            let missing = lookup.candidates(&root, "Missing", false).unwrap();
            assert!(missing.local.is_empty() && missing.external.is_empty());
            assert_eq!(lookup.expansions, 3 * (2 * levels + 2));
            assert_eq!(lookup.source_context.cache.borrow().pages.len(), parsed);
            fs::remove_file(docs.join("src/source.rs.html")).unwrap();
            let mut lookup = HtmlLookup::new(docs, &[], &context);
            assert!(
                lookup
                    .candidates(&root, "Item", false)
                    .unwrap_err()
                    .contains("source bindings are incomplete")
            );
            assert_eq!(
                lookup
                    .candidates(
                        &HtmlItem::new(crate_dir.join("leaf/index.html")),
                        "Item",
                        false
                    )
                    .unwrap(),
                result
            );
        }
    }
}
