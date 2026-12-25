use super::page::{ParsedPage, Reexport, extract_item_decl, item_namespaces, parse_reexport_code};
use super::source::{
    ImportKind, ItemIdentity, SourceBindings, SourcePath, complete_for_name, declared_reexport,
    inlined_external_module, item_identity, omitted_source_glob_namespaces, reexport_targets,
    resolve_source_path, source_bindings, source_glob_bindings, source_struct_namespaces,
};
use super::syntax::{
    ModuleDeriveScope, SourceContext, contains_glob, documented, has_possible_macro_use,
    item_attributes, module_items, safe_item_attributes,
};
use super::{
    ExternalCrate, HtmlItem, is_external_url, kind_namespace, local_link, missing_local_page,
    normalize_lexically, page_kind, read_html,
};
use crate::cargo_graph::UnitKey;
#[cfg(test)]
use crate::imports::ImportPath;
use crate::imports::identifier_key;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LookupError {
    MissingCachedPage(PathBuf),
    NoMemberPage(String),
    NonOwnerBinding(String),
    Other(String),
}

impl fmt::Display for LookupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCachedPage(path) => write!(
                formatter,
                "cached rustdoc HTML page {} is unavailable (missing from documentation cache)",
                path.display()
            ),
            Self::NoMemberPage(message) | Self::NonOwnerBinding(message) | Self::Other(message) => {
                formatter.write_str(message)
            }
        }
    }
}

impl From<String> for LookupError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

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
    pub(crate) namespaces: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatchedPage {
    pub(crate) item: HtmlItem,
    pub(crate) namespaces: u8,
}

#[derive(Debug, Clone)]
pub(crate) struct PrefixCompetition {
    pub(crate) local_prefix: Vec<MatchedPage>,
    pub(crate) external_prefixes: Vec<ExternalTarget>,
    pub(crate) remaining_path: Vec<String>,
    pub(crate) self_parent: bool,
    pub(crate) final_namespaces: u8,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LookupOutcome {
    pub(crate) pages: Vec<MatchedPage>,
    pub(crate) external: Vec<PendingExternal>,
    pub(crate) competition: Option<PrefixCompetition>,
    pub(crate) verified_member_owner: bool,
    pub(crate) matched_variant: bool,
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
    unavailable: Option<LookupError>,
}

struct Bindings {
    explicit: Vec<(HtmlItem, u8)>,
    external: Vec<(ExternalTarget, u8)>,
    unlinked_named: bool,
    omitted_glob: u8,
    globs: Vec<Option<String>>,
    shadowed: u8,
    uncertain_documented: u8,
    uncertain_explicit: u8,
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
    completed: HashMap<(HtmlItem, String, u8), Result<CandidateSet, LookupError>>,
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
        let namespaces = if import.self_parent { 1 } else { 1 | 2 | 4 };
        let outcome = self
            .find_target(
                crate_name,
                &path,
                import.self_parent,
                namespaces,
                &import.full_path(),
            )
            .map_err(|error| error.to_string())?;
        if outcome.pages.is_empty() {
            return Err(format!(
                "item '{}' not found in rustdoc HTML",
                import.full_path()
            ));
        }
        Ok(outcome
            .pages
            .into_iter()
            .map(|matched| matched.item.page)
            .collect())
    }

    pub(crate) fn find_target(
        &mut self,
        crate_name: &str,
        path: &[String],
        self_parent: bool,
        allowed_namespaces: u8,
        display_path: &str,
    ) -> Result<LookupOutcome, LookupError> {
        let start = HtmlItem::new(self.docs.join(crate_name).join("index.html"));
        self.find_target_from(start, path, self_parent, allowed_namespaces, display_path)
    }

    pub(crate) fn find_target_from(
        &mut self,
        start: HtmlItem,
        path: &[String],
        self_parent: bool,
        allowed_namespaces: u8,
        display_path: &str,
    ) -> Result<LookupOutcome, LookupError> {
        let mut item = start;
        if path.is_empty() {
            item = self.follow_redirect(&item)?;
            if self_parent && !matches!(item.kind(), Some("index" | "enum" | "trait")) {
                return Err(LookupError::NonOwnerBinding(format!(
                    "item '{display_path}' cannot be a self import parent; expected a module, enum, or trait"
                )));
            }
            let ns = allowed_namespaces & 1;
            let matched_variant = item.kind() == Some("variant");
            let pages = if ns != 0 {
                vec![MatchedPage {
                    item,
                    namespaces: ns,
                }]
            } else {
                Vec::new()
            };
            return Ok(LookupOutcome {
                pages,
                external: Vec::new(),
                competition: None,
                verified_member_owner: false,
                matched_variant,
            });
        }
        let mut inlined_origin = if item.fragment.is_none() && item.kind() == Some("index") {
            inlined_external_module(self.docs, self.external_crates, &self.source_context, &item)
        } else {
            None
        };
        let mut external = Vec::new();
        let last = path.len() - 1;
        for (index, segment) in path[..last].iter().enumerate() {
            item = self.follow_redirect(&item)?;
            let name = identifier_key(segment);
            if item.fragment.is_some() || !matches!(item.kind(), Some("index" | "enum")) {
                let message = format!("item '{display_path}' has no rustdoc HTML page");
                return Err(LookupError::NonOwnerBinding(message));
            }
            if let Some((origin_unit, origin_path)) = &inlined_origin {
                let (has_nonlocal_reexport, has_nonlocal_glob) =
                    self.inlined_page_delegation_info(&item, name.as_ref(), 1)?;
                if has_nonlocal_reexport {
                    let mut target_path = origin_path.clone();
                    target_path.extend_from_slice(&path[index..]);
                    external.push(PendingExternal {
                        unit: origin_unit.clone(),
                        path: target_path,
                        self_parent,
                        namespaces: allowed_namespaces,
                    });
                    return Ok(LookupOutcome {
                        pages: Vec::new(),
                        external,
                        competition: None,
                        verified_member_owner: false,
                        matched_variant: false,
                    });
                }
                let local_candidates = self.candidates(&item, name.as_ref(), 1);
                match local_candidates {
                    Ok(candidates)
                        if !candidates.local.is_empty() || !candidates.external.is_empty() =>
                    {
                        if let Some(outcome) = self.advance_intermediate(
                            candidates,
                            &mut item,
                            &mut inlined_origin,
                            name.as_ref(),
                            &path[index + 1..],
                            self_parent,
                            allowed_namespaces,
                            display_path,
                            &mut external,
                        )? {
                            return Ok(outcome);
                        }
                        continue;
                    }
                    Ok(_) if !has_nonlocal_glob => {
                        return Ok(LookupOutcome {
                            pages: Vec::new(),
                            external,
                            competition: None,
                            verified_member_owner: false,
                            matched_variant: false,
                        });
                    }
                    Ok(_) => {
                        let mut target_path = origin_path.clone();
                        target_path.extend_from_slice(&path[index..]);
                        external.push(PendingExternal {
                            unit: origin_unit.clone(),
                            path: target_path,
                            self_parent,
                            namespaces: allowed_namespaces,
                        });
                        return Ok(LookupOutcome {
                            pages: Vec::new(),
                            external,
                            competition: None,
                            verified_member_owner: false,
                            matched_variant: false,
                        });
                    }
                    Err(LookupError::Other(message))
                        if has_nonlocal_glob
                            || message.contains("has no link")
                            || message.contains("is unavailable") =>
                    {
                        let mut target_path = origin_path.clone();
                        target_path.extend_from_slice(&path[index..]);
                        external.push(PendingExternal {
                            unit: origin_unit.clone(),
                            path: target_path,
                            self_parent,
                            namespaces: allowed_namespaces,
                        });
                        return Ok(LookupOutcome {
                            pages: Vec::new(),
                            external,
                            competition: None,
                            verified_member_owner: false,
                            matched_variant: false,
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            let candidates = self.candidates(&item, name.as_ref(), 1)?;
            if let Some(outcome) = self.advance_intermediate(
                candidates,
                &mut item,
                &mut inlined_origin,
                name.as_ref(),
                &path[index + 1..],
                self_parent,
                allowed_namespaces,
                display_path,
                &mut external,
            )? {
                return Ok(outcome);
            }
        }
        item = self.follow_redirect(&item)?;
        if item.fragment.is_some() || !matches!(item.kind(), Some("index" | "enum")) {
            let message = format!("item '{display_path}' has no rustdoc HTML page");
            if !self_parent
                && item.fragment.is_none()
                && matches!(
                    item.kind(),
                    Some("struct" | "trait" | "union" | "type" | "primitive")
                )
            {
                return Err(LookupError::NoMemberPage(message));
            }
            return Err(LookupError::NonOwnerBinding(message));
        }
        let terminal_ns = if self_parent {
            allowed_namespaces & 1
        } else {
            allowed_namespaces
        };
        if terminal_ns == 0 {
            return Ok(LookupOutcome {
                pages: Vec::new(),
                external,
                competition: None,
                verified_member_owner: false,
                matched_variant: false,
            });
        }
        let terminal = identifier_key(&path[last]);
        if let Some((origin_unit, origin_path)) = &inlined_origin {
            let (has_nonlocal_reexport, has_nonlocal_glob) =
                self.inlined_page_delegation_info(&item, terminal.as_ref(), terminal_ns)?;
            if has_nonlocal_reexport || has_nonlocal_glob {
                let (pages, local_ns, matched_variant) = self.direct_local_terminal_pages(
                    &item,
                    terminal.as_ref(),
                    terminal_ns,
                    self_parent,
                    display_path,
                )?;
                let remaining_ns = terminal_ns & !local_ns;
                if remaining_ns != 0 {
                    let mut target_path = origin_path.clone();
                    target_path.push(path[last].clone());
                    external.push(PendingExternal {
                        unit: origin_unit.clone(),
                        path: target_path,
                        self_parent,
                        namespaces: remaining_ns,
                    });
                }
                return Ok(LookupOutcome {
                    pages,
                    external,
                    competition: None,
                    verified_member_owner: false,
                    matched_variant,
                });
            }
        }
        let candidates = match self.candidates(&item, terminal.as_ref(), terminal_ns) {
            Ok(candidates) => candidates,
            Err(LookupError::Other(message))
                if inlined_origin.is_some()
                    && (message.contains("has no link") || message.contains("is unavailable")) =>
            {
                let (origin_unit, origin_path) = inlined_origin.expect("checked is_some");
                let mut target_path = origin_path;
                target_path.push(path[last].clone());
                external.push(PendingExternal {
                    unit: origin_unit,
                    path: target_path,
                    self_parent,
                    namespaces: terminal_ns,
                });
                return Ok(LookupOutcome {
                    pages: Vec::new(),
                    external,
                    competition: None,
                    verified_member_owner: false,
                    matched_variant: false,
                });
            }
            Err(error) => return Err(error),
        };
        for (target, ns) in candidates.external {
            let next_ns = ns & terminal_ns;
            if next_ns != 0 {
                external.push(PendingExternal {
                    unit: target.unit,
                    path: target.path,
                    self_parent,
                    namespaces: next_ns,
                });
            }
        }
        let mut pages: Vec<MatchedPage> = Vec::with_capacity(candidates.local.len());
        let mut matched_variant = false;
        for (candidate, ns) in candidates.local {
            let active_ns = ns & terminal_ns;
            if active_ns == 0 {
                continue;
            }
            let candidate = self.follow_redirect(&candidate)?;
            if self_parent && !matches!(candidate.kind(), Some("index" | "enum" | "trait")) {
                return Err(LookupError::NonOwnerBinding(format!(
                    "item '{display_path}' cannot be a self import parent; expected a module, enum, or trait"
                )));
            }
            if candidate.kind() == Some("variant") {
                matched_variant = true;
            }
            if let Some(existing) = pages.iter_mut().find(|entry| entry.item == candidate) {
                existing.namespaces |= active_ns;
            } else {
                pages.push(MatchedPage {
                    item: candidate,
                    namespaces: active_ns,
                });
            }
        }
        let verified_member_owner =
            item.kind() == Some("enum") && !self_parent && pages.is_empty() && external.is_empty();
        Ok(LookupOutcome {
            pages,
            external,
            competition: None,
            verified_member_owner,
            matched_variant,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_intermediate(
        &mut self,
        candidates: CandidateSet,
        item: &mut HtmlItem,
        inlined_origin: &mut Option<(UnitKey, Vec<String>)>,
        name: &str,
        remaining_path: &[String],
        self_parent: bool,
        allowed_namespaces: u8,
        display_path: &str,
        external: &mut Vec<PendingExternal>,
    ) -> Result<Option<LookupOutcome>, LookupError> {
        let total = candidates.local.len() + candidates.external.len();
        if total == 0 {
            return Ok(Some(LookupOutcome {
                pages: Vec::new(),
                external: std::mem::take(external),
                competition: None,
                verified_member_owner: false,
                matched_variant: false,
            }));
        }
        if candidates.local.len() > 1 {
            return Err(LookupError::Other(format!(
                "ambiguous rustdoc HTML matches for item '{display_path}'; cannot establish one canonical definition"
            )));
        }
        if total > 1 {
            let mut local_prefix = Vec::new();
            let mut external_prefixes = Vec::new();
            if let [(next, _)] = candidates.local.as_slice() {
                let next = self.follow_redirect(next)?;
                if let Some((unit, target_path)) = inlined_external_module(
                    self.docs,
                    self.external_crates,
                    &self.source_context,
                    &next,
                ) {
                    if candidates
                        .external
                        .iter()
                        .all(|(target, _)| target.unit == unit && target.path == target_path)
                    {
                        *inlined_origin = Some((unit, target_path));
                        *item = next;
                        return Ok(None);
                    }
                    external_prefixes.push(ExternalTarget {
                        unit,
                        path: target_path,
                    });
                } else {
                    local_prefix.push(MatchedPage {
                        item: next,
                        namespaces: 1,
                    });
                }
            }
            for (target, _) in candidates.external {
                if !external_prefixes.contains(&target) {
                    external_prefixes.push(target);
                }
            }
            return Ok(Some(LookupOutcome {
                pages: Vec::new(),
                external: std::mem::take(external),
                competition: Some(PrefixCompetition {
                    local_prefix,
                    external_prefixes,
                    remaining_path: remaining_path.to_vec(),
                    self_parent,
                    final_namespaces: allowed_namespaces,
                }),
                verified_member_owner: false,
                matched_variant: false,
            }));
        }
        if let [(target, _)] = candidates.external.as_slice() {
            let mut next_path = target.path.clone();
            next_path.extend_from_slice(remaining_path);
            external.push(PendingExternal {
                unit: target.unit.clone(),
                path: next_path,
                self_parent,
                namespaces: allowed_namespaces,
            });
            return Ok(Some(LookupOutcome {
                pages: Vec::new(),
                external: std::mem::take(external),
                competition: None,
                verified_member_owner: false,
                matched_variant: false,
            }));
        }
        let next = self.follow_redirect(&candidates.local[0].0)?;
        if let Some((unit, target_path)) =
            inlined_external_module(self.docs, self.external_crates, &self.source_context, &next)
        {
            *inlined_origin = Some((unit, target_path));
        } else if let Some((_, origin_path)) = inlined_origin {
            if next.kind() == Some("index") {
                origin_path.push(name.to_string());
            } else {
                *inlined_origin = None;
            }
        }
        *item = next;
        Ok(None)
    }

    fn inlined_page_delegation_info(
        &mut self,
        item: &HtmlItem,
        name: &str,
        namespaces: u8,
    ) -> Result<(bool, bool), LookupError> {
        let page = self.page(&item.page)?;
        let reexport_id = format!("reexport.{name}");
        let has_nonlocal_reexport = page.reexports.iter().any(|reexport| {
            let matches_id = reexport.id == reexport_id
                || reexport
                    .id
                    .strip_prefix(&format!("{reexport_id}-"))
                    .is_some_and(|suffix| {
                        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                    });
            if !matches_id {
                return false;
            }
            match reexport.href.as_deref() {
                None => true,
                Some(href) if is_external_url(href) => {
                    let kind = page_kind(Path::new(href.split('#').next().unwrap_or(href)));
                    kind.is_none_or(|kind| {
                        let kind_ns = if matches!(kind, "struct" | "enum") {
                            1 | 2
                        } else {
                            kind_namespace(kind)
                        };
                        kind_ns & namespaces != 0
                    })
                }
                Some(_) => false,
            }
        });
        let has_nonlocal_glob = page
            .globs
            .iter()
            .any(|glob| glob.as_deref().is_none_or(is_external_url));
        Ok((has_nonlocal_reexport, has_nonlocal_glob))
    }

    fn direct_local_terminal_pages(
        &mut self,
        item: &HtmlItem,
        name: &str,
        terminal_ns: u8,
        self_parent: bool,
        display_path: &str,
    ) -> Result<(Vec<MatchedPage>, u8, bool), LookupError> {
        let directory = item.page.parent().expect("page has a parent");
        let page = self.page(&item.page)?;
        let mut raw = Vec::new();
        if terminal_ns & 1 != 0 {
            let module = format!("{name}/index.html");
            if page.links.contains_key(&module) {
                let candidate = directory.join(&module);
                if !candidate.is_file() {
                    return Err(LookupError::MissingCachedPage(candidate));
                }
                raw.push(HtmlItem::new(candidate));
            }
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
            let kind_ns = if kind == "struct" {
                1 | 2
            } else {
                kind_namespace(kind)
            };
            if kind_ns & terminal_ns == 0 {
                continue;
            }
            let file = format!("{kind}.{name}.html");
            if page.links.contains_key(&file) {
                let candidate = directory.join(&file);
                if !candidate.is_file() {
                    return Err(LookupError::MissingCachedPage(candidate));
                }
                raw.push(HtmlItem::new(candidate));
            }
        }
        let reexport_id = format!("reexport.{name}");
        for reexport in &page.reexports {
            let matches_id = reexport.id == reexport_id
                || reexport
                    .id
                    .strip_prefix(&format!("{reexport_id}-"))
                    .is_some_and(|suffix| {
                        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                    });
            if !matches_id {
                continue;
            }
            if let Some(href) = reexport.href.as_deref()
                && !is_external_url(href)
            {
                raw.push(self.resolve_local_link(directory, href)?);
            }
        }
        let mut pages: Vec<MatchedPage> = Vec::new();
        let mut covered_ns = 0u8;
        let mut matched_variant = false;
        for candidate in raw {
            let candidate = self.follow_redirect(&candidate)?;
            let item_ns = if matches!(candidate.kind(), Some("struct" | "variant")) {
                let decl = self.item_decl(&candidate.page)?;
                item_namespaces(&candidate, decl.as_deref().unwrap_or_default())?
            } else {
                item_namespaces(&candidate, "")?
            };
            let active_ns = item_ns & terminal_ns;
            if active_ns == 0 {
                continue;
            }
            if self_parent && !matches!(candidate.kind(), Some("index" | "enum" | "trait")) {
                return Err(LookupError::NonOwnerBinding(format!(
                    "item '{display_path}' cannot be a self import parent; expected a module, enum, or trait"
                )));
            }
            if candidate.kind() == Some("variant") {
                matched_variant = true;
            }
            covered_ns |= active_ns;
            if let Some(existing) = pages.iter_mut().find(|entry| entry.item == candidate) {
                existing.namespaces |= active_ns;
            } else {
                pages.push(MatchedPage {
                    item: candidate,
                    namespaces: active_ns,
                });
            }
        }
        Ok((pages, covered_ns, matched_variant))
    }

    fn resolve_local_link(&self, directory: &Path, href: &str) -> Result<HtmlItem, LookupError> {
        local_link(self.docs, directory, href).map_err(|message| {
            if let Some(missing) = missing_local_page(self.docs, directory, href) {
                LookupError::MissingCachedPage(missing)
            } else {
                LookupError::Other(message)
            }
        })
    }

    fn read_cached_html(&self, page: &Path) -> Result<String, LookupError> {
        read_html(page).map_err(|message| {
            if fs::metadata(page)
                .err()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
                && normalize_lexically(page).starts_with(normalize_lexically(self.docs))
            {
                LookupError::MissingCachedPage(page.to_path_buf())
            } else {
                LookupError::Other(message)
            }
        })
    }

    fn page(&self, path: &Path) -> Result<Rc<ParsedPage>, LookupError> {
        self.source_context.parsed_page(path).map_err(|message| {
            if fs::metadata(path)
                .err()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
                && normalize_lexically(path).starts_with(normalize_lexically(self.docs))
            {
                LookupError::MissingCachedPage(path.to_path_buf())
            } else {
                LookupError::Other(message)
            }
        })
    }

    fn item_decl(&mut self, path: &Path) -> Result<Option<String>, LookupError> {
        if let Some(decl) = self.item_decls.get(path) {
            return Ok(decl.clone());
        }
        let html = self.read_cached_html(path)?;
        let decl = extract_item_decl(&html).map(str::to_string);
        self.item_decls.insert(path.to_path_buf(), decl.clone());
        Ok(decl)
    }

    fn follow_redirect(&mut self, item: &HtmlItem) -> Result<HtmlItem, LookupError> {
        let mut item = item.clone();
        let mut visited = HashSet::new();
        loop {
            match self.redirects.get(&item.page) {
                Some(RedirectTarget::Canonical) => return Ok(item),
                Some(RedirectTarget::Redirect(next)) => {
                    if !visited.insert(item.page.clone()) {
                        return Err(LookupError::Other("cycle in rustdoc HTML redirects".into()));
                    }
                    item = HtmlItem {
                        page: next.page.clone(),
                        fragment: next.fragment.clone().or(item.fragment),
                    };
                    continue;
                }
                None => {}
            }
            let html = self.read_cached_html(&item.page)?;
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
                return Err(LookupError::Other("cycle in rustdoc HTML redirects".into()));
            }
            let href = html
                .split_once("URL=")
                .and_then(|(_, tail)| tail.split('"').next())
                .ok_or_else(|| {
                    LookupError::Other(format!(
                        "{} is not a rustdoc HTML page",
                        item.page.display()
                    ))
                })?;
            let next =
                self.resolve_local_link(item.page.parent().expect("page has a parent"), href)?;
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
        namespaces: u8,
    ) -> Result<CandidateSet, LookupError> {
        let item = self.follow_redirect(item)?;
        let key = (item.clone(), name.to_string(), namespaces);
        if let Some(result) = self.completed.get(&key) {
            return result.clone();
        }
        let result = self.collect_candidates(&item, name, namespaces).and_then(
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
                    return Err(LookupError::Other(format!(
                        "ambiguous rustdoc HTML matches for '{name}'; cannot establish one canonical definition"
                    )));
                }
                if let Some(error) = unavailable {
                    return Err(error);
                }
                if uncertain && (!items.is_empty() || !external.is_empty()) {
                    return Err(LookupError::Other(format!(
                        "cannot establish binding '{name}' through a glob: source bindings are incomplete"
                    )));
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
        namespaces: u8,
    ) -> Result<CollectedCandidates, LookupError> {
        let mut pending = vec![(root.clone(), namespaces, 0)];
        let mut visited: HashMap<(PathBuf, u8), u8> = HashMap::new();
        let mut candidates: HashMap<HtmlItem, u8> = HashMap::new();
        let mut external_candidates: HashMap<ExternalTarget, u8> = HashMap::new();
        let mut matched_namespaces = 0;
        let mut uncertain_match = false;
        let mut incomplete_namespaces = 0;
        let mut unavailable: Option<LookupError> = None;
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
                uncertain_explicit,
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
                return Err(LookupError::Other(format!(
                    "binding '{name}' has no available rustdoc HTML page; cannot establish a glob match"
                )));
            }
            for (item, binding_namespaces) in explicit {
                let active = binding_namespaces & namespaces;
                if active != 0 {
                    matched_namespaces |= active;
                    uncertain_match |= active & (uncertain | uncertain_explicit) != 0;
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
                        Err(LookupError::Other(format!(
                            "rustdoc glob re-export has no link; cannot establish binding '{name}'"
                        )))
                    },
                    |href| {
                        self.resolve_local_link(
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
            Some(LookupError::Other(format!(
                "rustdoc re-export for '{name}' has no link; no available rustdoc HTML page for that binding"
            )))
        } else if omitted_glob & matched_namespaces != 0 {
            Some(LookupError::Other(format!(
                "cannot establish a unique binding for '{name}': a glob omitted from rustdoc may also supply it"
            )))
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
    ) -> Result<Bindings, LookupError> {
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
            if namespaces & 1 != 0
                && let Some(&count) = page.links.get(&format!("{name}/index.html"))
            {
                let module = directory.join(name).join("index.html");
                if !module.is_file() {
                    return Err(LookupError::MissingCachedPage(module));
                }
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
                let kind_ns = if kind == "struct" {
                    1 | 2
                } else {
                    kind_namespace(kind)
                };
                if kind_ns & namespaces == 0 {
                    continue;
                }
                let file = format!("{kind}.{name}.html");
                if let Some(&count) = page.links.get(&file) {
                    let candidate = directory.join(&file);
                    if !candidate.is_file() {
                        return Err(LookupError::MissingCachedPage(candidate));
                    }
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
                    if let Some(kind) = kind {
                        let kind_ns = if matches!(kind, "struct" | "enum") {
                            1 | 2
                        } else {
                            kind_namespace(kind)
                        };
                        if kind_ns & namespaces == 0 {
                            continue;
                        }
                    }
                    if !is_external_url(href) {
                        candidates.push((
                            self.resolve_local_link(directory, href)?,
                            Some(label.clone()),
                        ));
                        continue;
                    }
                    if let Some((target, ext_ns)) =
                        self.resolve_external_reexport(directory, name, code, namespaces)
                    {
                        if ext_ns & namespaces != 0 {
                            external_bindings.push((target, ext_ns & namespaces));
                        }
                        continue;
                    }
                    candidates.push((
                        self.resolve_local_link(directory, href)?,
                        Some(label.clone()),
                    ));
                    continue;
                }
                if let Some((target, ext_ns)) =
                    self.resolve_external_reexport(directory, name, code, namespaces)
                {
                    if ext_ns & namespaces != 0 {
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
                if is_variant || enum_name != Some(&label) {
                    // Bare enum re-export labels can name an intermediate alias
                    // (which may collide with a variant name) or a renamed
                    // variant. Resolve the source path first so real enum
                    // aliases are not misread as variants and ambiguous
                    // variant re-exports fail closed in type-only lookups.
                    let proven_enum = matches!(
                        resolve_source_path(
                            docs,
                            &self.source_context,
                            directory.strip_prefix(docs).expect("page is inside docs"),
                            false,
                            vec![name.into()],
                            1,
                            &mut HashSet::new(),
                        ),
                        Some(SourcePath::Local(path))
                            if path.last().map(String::as_str) == enum_name
                    );
                    if !proven_enum {
                        if is_variant && enum_name != Some(&label) {
                            candidate.fragment = Some(format!("variant.{label}"));
                        } else if type_only {
                            return Err(LookupError::NonOwnerBinding(format!(
                                "item '{name}' has no rustdoc HTML page for child traversal"
                            )));
                        }
                    }
                }
            }
            let mut item_ns = if matches!(candidate.kind(), Some("struct" | "variant")) {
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
                item_ns = source;
            }
            let active_ns = item_ns & namespaces;
            if active_ns != 0 {
                ordinary_bindings += usize::from(label.is_none());
                bindings.push((candidate, active_ns));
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
            if source.glob_count > globs.len() || source.has_opaque_glob {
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
                // Compare glob origins per namespace so disjoint type/value
                // definitions remain valid while same-namespace conflicts fail.
                let remaining = relevant & !source.shadowed;
                if source.glob_count > 1 && remaining != 0 {
                    let mut all_resolved_unique = true;
                    let mut any_resolved = false;
                    for ns in [1u8, 2, 4] {
                        if remaining & ns == 0 {
                            continue;
                        }
                        if let Some(origins) = source_glob_bindings(
                            docs,
                            &self.source_context,
                            &module,
                            &module,
                            name,
                            ns,
                            &mut HashSet::new(),
                        ) {
                            if origins.len() > 1 {
                                return Err(LookupError::Other(format!(
                                    "ambiguous rustdoc HTML matches for '{name}' from distinct glob definitions"
                                )));
                            }
                            if origins.len() == 1 {
                                any_resolved = true;
                            }
                        } else {
                            all_resolved_unique = false;
                        }
                    }
                    if all_resolved_unique && any_resolved && inline_glob != 0 {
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
            return Err(LookupError::Other(format!(
                "ambiguous rustdoc HTML matches for '{name}': multiple definitions share a page"
            )));
        }
        Ok(Bindings {
            explicit: bindings,
            external: external_bindings,
            unlinked_named,
            omitted_glob,
            globs,
            shadowed: (source.shadowed & relevant) | (visible & !inline_glob),
            uncertain_documented: source.uncertain_documented & relevant,
            uncertain_explicit: inline_glob & !source.complete,
            unavailable: source.public,
            source_complete: source.complete,
        })
    }

    fn lookup_external_unit(&self, parent: &UnitKey, crate_name: &str) -> Option<UnitKey> {
        let mut matches = self
            .external_crates
            .iter()
            .filter(|dep| dep.parent == *parent && dep.name == crate_name)
            .map(|dep| &dep.unit);
        let first = matches.next()?;
        if matches.any(|other| other != first) {
            return None;
        }
        Some(first.clone())
    }

    fn remap_root_extern_crate(
        &self,
        relative: &Path,
        mut segments: Vec<String>,
    ) -> Option<Option<Vec<String>>> {
        let root_name = relative.iter().next()?.to_str()?;
        let (_, root_items) = module_items(self.docs, &self.source_context, Path::new(root_name))?;
        let mut crates = root_items.items().iter().filter_map(|item| match item {
            syn::Item::ExternCrate(ec)
                if identifier_key(
                    &ec.rename
                        .as_ref()
                        .map_or(&ec.ident, |(_, ident)| ident)
                        .to_string(),
                ) == segments[0] =>
            {
                Some(ec)
            }
            _ => None,
        });
        let Some(external) = crates.next() else {
            if !self.source_context.extern_crates.contains(&segments[0])
                && !self.source_context.complete_items(root_items.items())
            {
                return None;
            }
            return Some(Some(segments));
        };
        if crates.next().is_some()
            || !self.source_context.plain_attributes(&external.attrs)
            || self.source_context.enabled(&external.attrs) != Some(true)
        {
            return None;
        }
        if external.ident == "self" {
            return Some(None);
        }
        segments[0] = identifier_key(&external.ident.to_string()).into_owned();
        Some(Some(segments))
    }

    fn external_reexport_namespaces(
        &self,
        relative: &Path,
        name: &str,
        target_unit: &UnitKey,
        target_path: &[String],
        requested: u8,
    ) -> Option<u8> {
        if target_path.is_empty() {
            return Some(requested & 1);
        }
        if requested == 1 {
            return Some(1);
        }
        let (module, module_items) = module_items(self.docs, &self.source_context, relative)?;
        let parent_unit = self.source_context.unit.as_ref()?;
        let items = module_items.items();
        let (expanded_uses, explained_macros) =
            collect_macro_use_items(items, &self.source_context);
        let mut found_mask = 0u8;
        let mut found_any = false;
        let mut conditional_named_match = false;
        let mut eval_use = |use_item: &syn::ItemUse, force_conditional: bool| -> Option<()> {
            let mut targets = Vec::new();
            reexport_targets(&use_item.tree, &mut Vec::new(), name, &mut targets);
            let non_glob: Vec<_> = targets
                .into_iter()
                .filter(|(kind, _)| *kind != ImportKind::Glob)
                .collect();
            if non_glob.is_empty() {
                return Some(());
            }
            if !self.source_context.plain_attributes(&use_item.attrs) {
                if matches!(use_item.vis, syn::Visibility::Public(_))
                    && self.source_context.enabled(&use_item.attrs) != Some(false)
                {
                    return None;
                }
                return Some(());
            }
            let enabled = match self.source_context.enabled(&use_item.attrs) {
                Some(false) => return Some(()),
                Some(true) if !force_conditional => Some(true),
                _ => None,
            };
            if !documented(&use_item.vis, &use_item.attrs) {
                return Some(());
            }
            if enabled.is_none() {
                if non_glob
                    .iter()
                    .any(|(kind, _)| *kind == ImportKind::SelfOnly)
                {
                    return None;
                }
                for (kind, src_path) in non_glob {
                    let allowed = kind.namespaces() & requested;
                    if allowed == 0 {
                        continue;
                    }
                    let mut matched_bits = 0u8;
                    for ns in [1u8, 2, 4] {
                        if allowed & ns == 0 {
                            continue;
                        }
                        if self.use_target_matches_external(
                            relative,
                            &module,
                            parent_unit,
                            target_unit,
                            target_path,
                            use_item.leading_colon.is_some(),
                            &src_path,
                            ns,
                        ) {
                            matched_bits |= ns;
                        }
                    }
                    if matched_bits == requested {
                        conditional_named_match = true;
                    }
                }
                return Some(());
            }
            for (kind, src_path) in non_glob {
                let allowed = kind.namespaces() & requested;
                if allowed == 0 {
                    continue;
                }
                let mut matched_bits = 0u8;
                for ns in [1u8, 2, 4] {
                    if allowed & ns == 0 {
                        continue;
                    }
                    if self.use_target_matches_external(
                        relative,
                        &module,
                        parent_unit,
                        target_unit,
                        target_path,
                        use_item.leading_colon.is_some(),
                        &src_path,
                        ns,
                    ) {
                        matched_bits |= ns;
                    }
                }
                if matched_bits != 0 {
                    found_any = true;
                    found_mask |= matched_bits;
                }
            }
            Some(())
        };
        for ast_item in items {
            if let syn::Item::Use(use_item) = ast_item {
                eval_use(use_item, false)?;
            }
        }
        for (use_item, is_conditional) in &expanded_uses {
            eval_use(use_item, *is_conditional)?;
        }
        if found_any {
            if found_mask != requested
                && !complete_for_name(
                    &self.source_context,
                    &module,
                    items,
                    name,
                    requested & !found_mask,
                )
            {
                return None;
            }
            return Some(found_mask);
        }
        if conditional_named_match
            && items_safe_for_named_external(items, &self.source_context, &explained_macros)
        {
            return Some(requested);
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn use_target_matches_external(
        &self,
        relative: &Path,
        module: &Path,
        parent_unit: &UnitKey,
        target_unit: &UnitKey,
        target_path: &[String],
        leading_colon: bool,
        src_path: &[String],
        ns: u8,
    ) -> bool {
        let resolved = if leading_colon
            && !self.source_context.edition_2015
            && !matches!(
                src_path.first().map(String::as_str),
                Some("crate" | "self" | "super")
            ) {
            self.remap_root_extern_crate(relative, src_path.to_vec())
                .flatten()
                .map(SourcePath::External)
        } else {
            resolve_source_path(
                self.docs,
                &self.source_context,
                module,
                leading_colon,
                src_path.to_vec(),
                ns,
                &mut HashSet::new(),
            )
        };
        matches!(
            resolved,
            Some(SourcePath::External(ext))
                if ext.split_first().is_some_and(|(crate_name, tail)| {
                    tail == target_path
                        && self.lookup_external_unit(parent_unit, crate_name).as_ref()
                            == Some(target_unit)
                })
        )
    }

    fn resolve_external_reexport(
        &self,
        directory: &Path,
        name: &str,
        code: &str,
        namespaces: u8,
    ) -> Option<(ExternalTarget, u8)> {
        let (leading_colon, mut segments, is_extern_crate) = parse_reexport_code(code)?;
        let parent_unit = self.source_context.unit.as_ref()?;
        let relative = directory.strip_prefix(self.docs).ok()?;
        let qualified_local = matches!(segments[0].as_str(), "crate" | "self" | "super");
        if is_extern_crate {
            let unit = self.lookup_external_unit(parent_unit, &segments[0])?;
            return Some((
                ExternalTarget {
                    unit,
                    path: Vec::new(),
                },
                namespaces & 1,
            ));
        }
        if leading_colon && !self.source_context.edition_2015 && !qualified_local {
            segments = self.remap_root_extern_crate(relative, segments)??;
        } else {
            match resolve_source_path(
                self.docs,
                &self.source_context,
                relative,
                leading_colon,
                segments,
                namespaces,
                &mut HashSet::new(),
            ) {
                Some(SourcePath::External(external)) => segments = external,
                Some(SourcePath::Local(_)) | None => return None,
            }
        }
        let crate_name = segments.first()?;
        let unit = self.lookup_external_unit(parent_unit, crate_name)?;
        let tail = &segments[1..];
        let ext_ns = self.external_reexport_namespaces(relative, name, &unit, tail, namespaces)?;
        Some((
            ExternalTarget {
                unit,
                path: tail.to_vec(),
            },
            ext_ns,
        ))
    }
}

fn parse_zero_arg_macro_items(
    mac: &syn::ItemMacro,
    context: &SourceContext,
) -> Option<Vec<syn::Item>> {
    if !mac.mac.path.is_ident("macro_rules")
        || !context.plain_attributes(&mac.attrs)
        || context.enabled(&mac.attrs) != Some(true)
    {
        return None;
    }
    let parse_rules = |input: syn::parse::ParseStream<'_>| -> syn::Result<Option<Vec<syn::Item>>> {
        let mut parsed = Vec::new();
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
                return Ok(None);
            }
            if !pat_content.is_empty() {
                return Ok(None);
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
                return Ok(None);
            }
            while !body_content.is_empty() {
                let item: syn::Item = body_content.parse()?;
                if matches!(item, syn::Item::Macro(ref inner) if inner.ident.is_none()) {
                    return Ok(None);
                }
                parsed.push(item);
            }
            if input.peek(syn::Token![;]) {
                let _: syn::Token![;] = input.parse()?;
            } else if !input.is_empty() {
                return Ok(None);
            }
        }
        Ok(saw_rule.then_some(parsed))
    };
    syn::parse::Parser::parse2(parse_rules, mac.mac.tokens.clone())
        .ok()
        .flatten()
}

fn parse_cfg_if_items(mac: &syn::ItemMacro) -> Option<Vec<syn::Item>> {
    if !mac
        .mac
        .path
        .segments
        .last()
        .is_some_and(|seg| seg.ident == "cfg_if")
    {
        return None;
    }
    let parse_branches =
        |input: syn::parse::ParseStream<'_>| -> syn::Result<Option<Vec<syn::Item>>> {
            let mut parsed = Vec::new();
            let mut saw_branch = false;
            while !input.is_empty() {
                if saw_branch {
                    let _: syn::Token![else] = input.parse()?;
                    if input.peek(syn::Token![if]) {
                        let _: syn::Token![if] = input.parse()?;
                        let _ = syn::Attribute::parse_outer(input)?;
                    }
                } else {
                    let _: syn::Token![if] = input.parse()?;
                    let _ = syn::Attribute::parse_outer(input)?;
                }
                saw_branch = true;
                let body;
                syn::braced!(body in input);
                while !body.is_empty() {
                    let item: syn::Item = body.parse()?;
                    if matches!(item, syn::Item::Macro(ref inner) if inner.ident.is_none()) {
                        return Ok(None);
                    }
                    parsed.push(item);
                }
            }
            Ok(saw_branch.then_some(parsed))
        };
    syn::parse::Parser::parse2(parse_branches, mac.mac.tokens.clone())
        .ok()
        .flatten()
}

fn macro_body_item_is_safe(item: &syn::Item, context: &SourceContext) -> bool {
    match item {
        syn::Item::Use(use_item) => {
            !contains_glob(&use_item.tree) && context.plain_attributes(&use_item.attrs)
        }
        _ => item_attributes(item).is_some_and(|attrs| {
            !has_possible_macro_use(attrs, context)
                && attrs
                    .iter()
                    .all(|attr| context.is_plain_non_derive_attribute(attr))
        }),
    }
}

fn collect_macro_use_items(
    items: &[syn::Item],
    context: &SourceContext,
) -> (Vec<(Rc<syn::ItemUse>, bool)>, HashSet<usize>) {
    let mut expanded = Vec::new();
    let mut explained = HashSet::new();
    let mut local_macros: HashMap<String, (Vec<Rc<syn::ItemUse>>, bool)> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        match item {
            syn::Item::Macro(mac) => {
                if let Some(ident) = &mac.ident {
                    let name = identifier_key(&ident.to_string()).into_owned();
                    if let Some(body) = parse_zero_arg_macro_items(mac, context) {
                        let body_safe = body
                            .iter()
                            .all(|body_item| macro_body_item_is_safe(body_item, context));
                        let uses = body
                            .into_iter()
                            .filter_map(|item| match item {
                                syn::Item::Use(use_item) => Some(Rc::new(use_item)),
                                _ => None,
                            })
                            .collect();
                        local_macros.insert(name, (uses, body_safe));
                    } else {
                        local_macros.remove(&name);
                    }
                } else if mac.mac.tokens.is_empty()
                    && let Some((uses, body_safe)) = mac.mac.path.get_ident().and_then(|ident| {
                        local_macros.get(identifier_key(&ident.to_string()).as_ref())
                    })
                    && context.plain_attributes(&mac.attrs)
                {
                    let enabled = context.enabled(&mac.attrs);
                    if enabled != Some(false) {
                        let conditional = enabled != Some(true);
                        expanded.extend(uses.iter().map(|u| (Rc::clone(u), conditional)));
                    }
                    if *body_safe {
                        explained.insert(idx);
                    }
                } else if context.plain_attributes(&mac.attrs)
                    && let Some(branch_items) = parse_cfg_if_items(mac)
                {
                    let body_safe = branch_items
                        .iter()
                        .all(|branch_item| macro_body_item_is_safe(branch_item, context));
                    if context.enabled(&mac.attrs) != Some(false) {
                        for branch_item in branch_items {
                            if let syn::Item::Use(use_item) = branch_item {
                                expanded.push((Rc::new(use_item), true));
                            }
                        }
                    }
                    if body_safe {
                        explained.insert(idx);
                    }
                } else {
                    local_macros.clear();
                }
            }
            syn::Item::Mod(module) if has_possible_macro_use(&module.attrs, context) => {
                local_macros.clear();
            }
            syn::Item::ExternCrate(ec) if has_possible_macro_use(&ec.attrs, context) => {
                local_macros.clear();
            }
            _ => {}
        }
    }
    (expanded, explained)
}

fn items_safe_for_named_external(
    items: &[syn::Item],
    context: &SourceContext,
    explained_macros: &HashSet<usize>,
) -> bool {
    let derive_scope =
        ModuleDeriveScope::from_items_ignoring_macros(items, context, explained_macros);
    items.iter().enumerate().all(|(idx, item)| {
        explained_macros.contains(&idx)
            || derive_scope.is_impl_only_macro_invocation(item)
            || item_attributes(item)
                .is_some_and(|attrs| safe_item_attributes(attrs, &derive_scope, true))
    })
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
                .candidates(
                    &HtmlItem::new(crate_dir.join("index.html")),
                    "Item",
                    1 | 2 | 4,
                )
                .unwrap_err()
                .to_string();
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
            let result = lookup.candidates(&root, "Item", 1 | 2 | 4).unwrap();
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
            assert_eq!(lookup.candidates(&root, "Item", 1 | 2 | 4).unwrap(), result);
            assert_eq!(lookup.expansions, 2 * levels + 2);
            assert_eq!(
                lookup.candidates(&root, "Item", 1).unwrap(),
                CandidateSet {
                    local: vec![(HtmlItem::new(definition), 1)],
                    external: Vec::new(),
                }
            );
            assert_eq!(lookup.expansions, 2 * (2 * levels + 2));
            let missing = lookup.candidates(&root, "Missing", 1 | 2 | 4).unwrap();
            assert!(missing.local.is_empty() && missing.external.is_empty());
            assert_eq!(lookup.expansions, 3 * (2 * levels + 2));
            assert_eq!(lookup.source_context.cache.borrow().pages.len(), parsed);
            fs::remove_file(docs.join("src/source.rs.html")).unwrap();
            let mut lookup = HtmlLookup::new(docs, &[], &context);
            assert!(
                lookup
                    .candidates(&root, "Item", 1 | 2 | 4)
                    .unwrap_err()
                    .to_string()
                    .contains("source bindings are incomplete")
            );
            assert_eq!(
                lookup
                    .candidates(
                        &HtmlItem::new(crate_dir.join("leaf/index.html")),
                        "Item",
                        1 | 2 | 4,
                    )
                    .unwrap(),
                result
            );
        }
    }

    #[test]
    fn macro_use_item_parsers_handle_zero_arg_and_cfg_if_macros() {
        let context = SourceContext {
            cfg: Some(vec!["doc".parse().unwrap(), "unix".parse().unwrap()]),
            ..SourceContext::default()
        };

        // Zero-arg macros with different delimiters and `cfg_if!` with if / else if / else.
        let file = syn::parse_file(
            r#"
macro_rules! m_paren { () => { pub use ::inner::A; }; }
macro_rules! m_brack { [] => ( pub use ::inner::B; ); }
macro_rules! m_brace { {} => [ pub use ::inner::C; ] }
m_paren!();
#[cfg(unknown_flag)]
m_brack!();
m_brace!();
cfg_if::cfg_if! {
    if #[cfg(unix)] {
        pub use ::inner::D;
    } else if #[cfg(windows)] {
        pub use ::inner::E;
    } else {
        pub struct Helper;
    }
}
"#,
        )
        .unwrap();
        let (uses, explained) = collect_macro_use_items(&file.items, &context);
        assert_eq!(uses.len(), 5);
        assert_eq!(explained.len(), 4);
        assert!(items_safe_for_named_external(
            &file.items,
            &context,
            &explained
        ));

        // Macros with arguments, nested macro invocations, globs, or unsafe attributes are NOT explained.
        let unsafe_file = syn::parse_file(
            r#"
macro_rules! with_arg { ($x:ident) => { pub use ::inner::$x; }; }
macro_rules! with_glob { () => { pub use ::inner::*; }; }
macro_rules! with_nested { () => { nested!(); }; }
macro_rules! good { () => { pub use ::inner::A; }; }
with_glob!();
#[macro_use]
mod shadow {}
good!();
with_nested!();
with_arg!(X);
cfg_if! {
    if #[cfg(unix)] {
        nested!();
    }
}
"#,
        )
        .unwrap();
        let (uses, explained) = collect_macro_use_items(&unsafe_file.items, &context);
        assert_eq!(uses.len(), 1); // only `with_glob!` parsed its body, but it is NOT explained
        assert!(explained.is_empty());
        assert!(!items_safe_for_named_external(
            &unsafe_file.items,
            &context,
            &explained
        ));
    }
}
