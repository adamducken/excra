use super::syntax::{
    ModuleDeriveScope, SourceContext, SourceQuery, contains_glob, declaration, declaration_binding,
    documented, exported_macros, foreign_attributes, foreign_binding, has_serde_derive,
    item_attributes, module_items, module_items_with_visited, plain_items_in_scope,
    safe_item_attributes, visibility_accessible,
};
use super::{ExternalCrate, HtmlItem, kind_namespace, local_link, page_kind};
use crate::cargo_graph::UnitKey;
use crate::imports::identifier_key;
use cargo_metadata::PackageId;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum ItemIdentity {
    Page(HtmlItem),
    External {
        package: PackageId,
        path: Vec<String>,
        kind: String,
        fragment: Option<String>,
    },
}

pub(super) fn item_identity(
    docs: &Path,
    external_crates: &[ExternalCrate],
    context: &SourceContext,
    item: &HtmlItem,
    visited: &mut HashSet<HtmlItem>,
) -> Result<ItemIdentity, String> {
    if !visited.insert(item.clone()) {
        return Ok(ItemIdentity::Page(item.clone()));
    }
    let page = context.parsed_page(&item.page)?;
    let directory = item.page.parent().expect("page has a parent");
    let kind = page_kind(&item.page).unwrap_or_default();
    for (link_kind, href) in &page.identity_links {
        if link_kind == kind
            && let Ok(mut definition) = local_link(docs, directory, href)
        {
            definition.fragment = item.fragment.clone();
            return Ok(ItemIdentity::Page(definition));
        }
    }
    if let Some(definition) = declared_reexport(docs, external_crates, context, item) {
        return match definition {
            ItemIdentity::Page(definition) => {
                item_identity(docs, external_crates, context, &definition, visited)
            }
            external => Ok(external),
        };
    }
    Ok(ItemIdentity::Page(item.clone()))
}

pub(super) enum ExternalDefinition {
    Item(Vec<String>),
    Reexport(Vec<String>),
    OtherKind,
}

// Resolve source exports before comparing kinds. A known different kind is
// irrelevant to this page; missing or conditional evidence stays unknown.
pub(super) fn external_definition(
    source: &Path,
    edition_2015: bool,
    path: &[String],
    kind: &str,
) -> Option<ExternalDefinition> {
    if path.is_empty() {
        return Some(if kind == "index" {
            ExternalDefinition::Item(Vec::new())
        } else {
            ExternalDefinition::OtherKind
        });
    }
    let context = SourceContext {
        edition_2015,
        external_source: Some(source.to_path_buf()),
        ..Default::default()
    };
    let docs = source.parent()?;
    let mut requested = vec!["crate".into()];
    requested.extend_from_slice(path);
    let path = match resolve_source_path(
        docs,
        &context,
        Path::new("external"),
        false,
        requested,
        kind_namespace(kind),
        &mut HashSet::new(),
    )? {
        SourcePath::Local(path) => path,
        SourcePath::External(path) => return Some(ExternalDefinition::Reexport(path)),
    };
    let (name, parents) = path.split_last()?;
    let (_, module_items) = module_items(docs, &context, &parents.iter().collect::<PathBuf>())?;
    let items = module_items.items();
    if !context.complete_items(items) {
        return None;
    }
    let mut kinds = HashSet::new();
    for item in items {
        if let Some((ident, kind)) = declaration(item)
            && identifier_key(&ident.to_string()) == *name
        {
            if item_attributes(item)?
                .iter()
                .any(|attribute| attribute.path().is_ident("cfg"))
            {
                return None;
            }
            kinds.insert(kind);
        }
    }
    if parents.len() == 1 && !kinds.contains(&kind) {
        let macros = exported_macros(docs, &context, Path::new(&parents[0]), items, name);
        if !macros.complete {
            return None;
        }
        if macros.found {
            kinds.insert("macro");
        }
    }
    if kinds.contains(&kind) {
        Some(ExternalDefinition::Item(path[1..].to_vec()))
    } else if !kinds.is_empty() {
        Some(ExternalDefinition::OtherKind)
    } else {
        None
    }
}

pub(super) fn struct_namespaces(
    item: &syn::ItemStruct,
    context: &SourceContext,
    module: &Path,
    from: Option<&Path>,
) -> u8 {
    let constructor = !matches!(item.fields, syn::Fields::Named(_))
        && (from.is_some()
            || !item
                .attrs
                .iter()
                .any(|attr| attr.path().is_ident("non_exhaustive")))
        && item.fields.iter().all(|field| {
            context.enabled(&field.attrs) == Some(false)
                || visibility_accessible(&field.vis, module, from)
        });
    if constructor { 1 | 2 } else { 1 }
}

pub(super) fn source_struct_namespaces(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    name: &str,
) -> Option<u8> {
    let (from, _) = module_items(docs, context, module)?;
    let SourcePath::Local(path) = resolve_source_path(
        docs,
        context,
        &from,
        false,
        vec![name.to_string()],
        1,
        &mut HashSet::new(),
    )?
    else {
        return None;
    };
    let (name, parents) = path.split_last()?;
    let (module, module_items) = module_items(docs, context, &parents.iter().collect::<PathBuf>())?;
    let mut declarations = module_items.items().iter().filter_map(|item| match item {
        syn::Item::Struct(item) if identifier_key(&item.ident.to_string()) == *name => Some(item),
        _ => None,
    });
    let item = declarations.next()?;
    let derive_scope = ModuleDeriveScope::from_items(module_items.items(), context);
    if declarations.next().is_some()
        || !safe_item_attributes(&item.attrs, &derive_scope, false)
        || context.enabled(&item.attrs) != Some(true)
    {
        return None;
    }
    Some(struct_namespaces(item, context, &module, Some(&from)))
}

pub(super) fn source_import_namespaces(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    absolute: bool,
    mut path: Vec<String>,
    exported: bool,
) -> Option<u8> {
    let mut variant = None;
    let target = resolve_source_path(
        docs,
        context,
        module,
        absolute,
        path.clone(),
        1 | 2 | 4,
        &mut HashSet::new(),
    )
    .or_else(|| {
        // Enum variants are not modules, so resolve their enum separately.
        variant = path.pop();
        resolve_source_path(
            docs,
            context,
            module,
            absolute,
            path,
            1,
            &mut HashSet::new(),
        )
    })?;
    let SourcePath::Local(path) = target else {
        return None;
    };
    let (from, _) = module_items(docs, context, module)?;
    local_source_namespaces(
        docs,
        context,
        &path,
        variant.as_deref(),
        (!exported).then_some(from.as_path()),
    )
    .filter(|namespaces| *namespaces != 0)
}

pub(super) fn local_source_namespaces(
    docs: &Path,
    context: &SourceContext,
    path: &[String],
    variant: Option<&str>,
    from: Option<&Path>,
) -> Option<u8> {
    let (name, parents) = path.split_last()?;
    let (module, module_items) = module_items(docs, context, &parents.iter().collect::<PathBuf>())?;
    let items = module_items.items();
    if !context.complete_items(items) {
        return None;
    }
    let mut namespaces = 0;
    for item in items {
        if let Some(variant) = variant {
            if let syn::Item::Enum(item) = item
                && identifier_key(&item.ident.to_string()) == *name
            {
                let derive_scope = ModuleDeriveScope::from_items(items, context);
                let has_serde = has_serde_derive(&item.attrs, &derive_scope);
                for item in &item.variants {
                    if identifier_key(&item.ident.to_string()) == variant {
                        if !item.attrs.iter().all(|attr| {
                            context.is_plain_non_derive_attribute(attr)
                                || (has_serde && attr.path().is_ident("serde"))
                        }) || context.enabled(&item.attrs) != Some(true)
                        {
                            return None;
                        }
                        namespaces |= if matches!(item.fields, syn::Fields::Named(_)) {
                            1
                        } else {
                            1 | 2
                        };
                    }
                }
            }
        } else if let Some((ident, binding_namespaces, _)) = declaration_binding(item)
            && identifier_key(&ident.to_string()) == *name
        {
            namespaces |= if let syn::Item::Struct(item) = item {
                struct_namespaces(item, context, &module, from)
            } else {
                binding_namespaces
            };
        } else if let syn::Item::ForeignMod(block) = item {
            for item in &block.items {
                if let Some((ident, binding_namespaces, _)) = foreign_binding(item)
                    && identifier_key(&ident.to_string()) == *name
                {
                    namespaces |= binding_namespaces;
                }
            }
        } else if let syn::Item::Macro(item) = item
            && item
                .ident
                .as_ref()
                .is_some_and(|ident| identifier_key(&ident.to_string()) == *name)
        {
            namespaces |= 4;
        }
    }
    if parents.len() == 1 && variant.is_none() {
        let macros = exported_macros(docs, context, Path::new(&parents[0]), items, name);
        if macros.found {
            namespaces |= 4;
        }
        if !macros.complete && namespaces & 4 == 0 {
            return None;
        }
    }
    Some(namespaces)
}

#[derive(Default)]
pub(super) struct SourceBindings {
    pub(super) shadowed: u8,
    pub(super) uncertain_documented: u8,
    pub(super) public: u8,
    pub(super) complete: u8,
    pub(super) undocumented: u8,
    pub(super) glob_count: usize,
    pub(super) has_opaque_glob: bool,
}

// Source bindings still shadow globs when rustdoc omits their pages. Imports
// whose target namespaces cannot be proved conservatively block all three.
pub(super) fn source_bindings(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    items: &[syn::Item],
    name: &str,
    namespaces: u8,
) -> SourceBindings {
    let mut source = SourceBindings::default();
    let mut uncertain_imports = 0;
    let derive_scope = ModuleDeriveScope::from_items(items, context);
    for item in items {
        let Some(attrs) =
            item_attributes(item).filter(|attrs| safe_item_attributes(attrs, &derive_scope, false))
        else {
            if let syn::Item::Use(use_item) = item
                && contains_glob(&use_item.tree)
                && matches!(use_item.vis, syn::Visibility::Public(_))
                && context.enabled(&use_item.attrs) != Some(false)
            {
                source.has_opaque_glob = true;
            }
            continue;
        };
        if let syn::Item::ForeignMod(block) = item {
            for item in &block.items {
                let Some(attrs) =
                    foreign_attributes(item).filter(|attrs| context.plain_attributes(attrs))
                else {
                    continue;
                };
                if let Some((ident, namespaces, visibility)) = foreign_binding(item)
                    && identifier_key(&ident.to_string()) == name
                {
                    if !documented(visibility, attrs) {
                        source.undocumented |= namespaces;
                    }
                    source.shadowed |= namespaces;
                    if matches!(visibility, syn::Visibility::Public(_)) {
                        source.public |= namespaces;
                    }
                }
            }
            continue;
        }
        if let syn::Item::Use(item) = item {
            let mut targets = Vec::new();
            reexport_targets(&item.tree, &mut Vec::new(), name, &mut targets);
            let visible = documented(&item.vis, &item.attrs);
            for (kind, path) in targets {
                if kind == ImportKind::Glob {
                    source.glob_count += usize::from(visible);
                    continue;
                }
                if kind == ImportKind::SelfOnly {
                    // A grouped self binding imports only the type namespace.
                    source.shadowed |= 1;
                    if matches!(item.vis, syn::Visibility::Public(_)) {
                        source.public |= 1;
                    }
                    if !visible {
                        source.undocumented |= 1;
                    }
                    continue;
                }
                let known_namespaces = source_import_namespaces(
                    docs,
                    context,
                    module,
                    item.leading_colon.is_some(),
                    path.clone(),
                    false,
                );
                let namespaces = known_namespaces.unwrap_or(1 | 2 | 4);
                if !visible {
                    source.undocumented |= namespaces;
                }
                source.shadowed |= namespaces;
                if matches!(item.vis, syn::Visibility::Public(_)) {
                    source.public |= source_import_namespaces(
                        docs,
                        context,
                        module,
                        item.leading_colon.is_some(),
                        path,
                        true,
                    )
                    .unwrap_or(0);
                }
                if known_namespaces.is_none() {
                    uncertain_imports |= namespaces;
                    if visible {
                        source.uncertain_documented |= namespaces;
                    }
                }
            }
            continue;
        }
        let Some((ident, namespaces, visibility)) = declaration_binding(item) else {
            continue;
        };
        if identifier_key(&ident.to_string()) == name {
            if !documented(visibility, attrs) {
                source.undocumented |= namespaces;
            }
            source.shadowed |= namespaces;
            if matches!(visibility, syn::Visibility::Public(_)) {
                source.public |= if let syn::Item::Struct(item) = item {
                    struct_namespaces(item, context, module, None)
                } else {
                    namespaces
                };
            }
        }
    }
    let mut complete = 0u8;
    for ns in [1u8, 2, 4] {
        if namespaces & ns != 0 && complete_for_name(context, module, items, name, ns) {
            complete |= ns;
        }
    }
    if namespaces & 4 != 0 && module.components().count() == 1 {
        let macros = exported_macros(docs, context, module, items, name);
        if macros.found {
            source.shadowed |= 4;
            source.public |= 4;
        }
        if !macros.complete {
            complete &= !4;
        }
    }
    source.complete = complete & !uncertain_imports;
    source
}

pub(super) fn omitted_source_glob_namespaces(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    items: &[syn::Item],
    name: &str,
    namespaces: u8,
) -> u8 {
    [1, 2, 4]
        .into_iter()
        .filter(|namespace| namespaces & namespace != 0)
        .filter(|&namespace| {
            items.iter().any(|item| {
                let syn::Item::Use(item) = item else {
                    return false;
                };
                if documented(&item.vis, &item.attrs) {
                    return false;
                }
                let mut targets = Vec::new();
                reexport_targets(&item.tree, &mut Vec::new(), name, &mut targets);
                targets.into_iter().any(|(kind, mut path)| {
                    if kind != ImportKind::Glob {
                        return false;
                    }
                    path.pop();
                    let mut visited = HashSet::new();
                    let Some(SourcePath::Local(target)) = resolve_source_path(
                        docs,
                        context,
                        module,
                        item.leading_colon.is_some(),
                        path,
                        1,
                        &mut visited,
                    ) else {
                        return true;
                    };
                    source_glob_bindings(
                        docs,
                        context,
                        &target.iter().collect::<PathBuf>(),
                        module,
                        name,
                        namespace,
                        &mut visited,
                    )
                    .is_none_or(|bindings| !bindings.is_empty())
                })
            })
        })
        .fold(0, |all, namespace| all | namespace)
}

pub(super) fn declared_reexport(
    docs: &Path,
    external_crates: &[ExternalCrate],
    context: &SourceContext,
    item: &HtmlItem,
) -> Option<ItemIdentity> {
    let relative = item.page.strip_prefix(docs).ok()?;
    let kind = page_kind(&item.page)?;
    let (module, name) = if kind == "index" {
        let module = relative.parent()?;
        (module.parent()?, module.file_name()?.to_str()?)
    } else {
        (
            relative.parent()?,
            item.page.file_stem()?.to_str()?.split_once('.')?.1,
        )
    };
    let (module, module_items) = module_items(docs, context, module)?;
    let items = module_items.items();
    // A declaration shadows a glob in its own namespace.
    if items.iter().any(|item| {
        declaration(item).is_some_and(|(ident, declared)| {
            declared == kind && identifier_key(&ident.to_string()) == name
        })
    }) {
        return None;
    }
    let mut targets = Vec::new();
    for item in items {
        if let syn::Item::Use(item) = item
            && matches!(item.vis, syn::Visibility::Public(_))
        {
            let mut origins = Vec::new();
            reexport_targets(&item.tree, &mut Vec::new(), name, &mut origins);
            targets.extend(
                origins
                    .into_iter()
                    .filter(|(import, _)| import.namespaces() & kind_namespace(kind) != 0)
                    .map(|(import, path)| {
                        (
                            import == ImportKind::Glob,
                            item.leading_colon.is_some(),
                            path,
                            context.plain_attributes(&item.attrs)
                                && context.enabled(&item.attrs) == Some(true),
                        )
                    }),
            );
        }
    }
    targets.sort_by_key(|(glob, _, _, _)| *glob);
    let mut resolved = Vec::new();
    'targets: for (glob, absolute, path, unconditional) in targets {
        if glob && resolved.iter().any(|(glob, _)| !glob) {
            continue;
        }
        if !unconditional {
            return None;
        }
        if glob && !context.complete_items(items) {
            // Expansions may introduce an explicit binding that shadows a glob.
            return None;
        }
        let namespaces = kind_namespace(kind);
        let target = resolve_source_path(
            docs,
            context,
            &module,
            absolute,
            path,
            namespaces,
            &mut HashSet::new(),
        )?;
        let definition = match target {
            SourcePath::External(mut path) => {
                // --no-deps may omit both the external page and its source.
                let mut parent = context.unit.as_ref()?;
                let mut visited = HashSet::new();
                loop {
                    let (crate_name, external_path) = path.split_first()?;
                    let mut packages = external_crates
                        .iter()
                        .filter(|dep| dep.parent == *parent && dep.name == *crate_name);
                    let package = packages.next()?;
                    if packages.any(|other| other.unit != package.unit) {
                        return None;
                    }
                    if !visited.insert((package.unit.clone(), external_path.to_vec())) {
                        return None;
                    }
                    let path = match external_definition(
                        &package.source,
                        package.edition_2015,
                        external_path,
                        kind,
                    )? {
                        ExternalDefinition::Item(path) => path,
                        ExternalDefinition::Reexport(next) => {
                            parent = &package.unit;
                            path = next;
                            continue;
                        }
                        ExternalDefinition::OtherKind => continue 'targets,
                    };
                    break ItemIdentity::External {
                        package: package.unit.0.clone(),
                        path,
                        kind: kind.to_string(),
                        fragment: item.fragment.clone(),
                    };
                }
            }
            SourcePath::Local(path) => {
                let (name, parents) = path.split_last()?;
                let mut page = docs.to_path_buf();
                page.extend(parents);
                page = if kind == "index" {
                    page.join(name).join("index.html")
                } else {
                    page.join(format!("{kind}.{name}.html"))
                };
                if !page.is_file() {
                    return None;
                }
                ItemIdentity::Page(HtmlItem {
                    page,
                    fragment: item.fragment.clone(),
                })
            }
        };
        resolved.push((glob, definition));
    }
    let explicit = resolved.iter().any(|(glob, _)| !glob);
    let definitions = resolved
        .into_iter()
        .filter(|(glob, _)| !explicit || !glob)
        .map(|(_, definition)| definition)
        .collect::<HashSet<_>>();
    if definitions.len() == 1 {
        let definition = definitions.into_iter().next()?;
        if definition != ItemIdentity::Page(item.clone()) {
            return Some(definition);
        }
    }
    None
}

pub(super) fn inlined_external_module(
    docs: &Path,
    external_crates: &[ExternalCrate],
    context: &SourceContext,
    item: &HtmlItem,
) -> Option<(UnitKey, Vec<String>)> {
    inlined_external_module_inner(docs, external_crates, context, item, &mut HashSet::new())
}

fn inlined_external_module_inner(
    docs: &Path,
    external_crates: &[ExternalCrate],
    context: &SourceContext,
    item: &HtmlItem,
    visited: &mut HashSet<PathBuf>,
) -> Option<(UnitKey, Vec<String>)> {
    if item.fragment.is_some() || page_kind(&item.page) != Some("index") {
        return None;
    }
    if !visited.insert(item.page.clone()) {
        return None;
    }
    let relative = item.page.strip_prefix(docs).ok()?;
    let module_dir = relative.parent()?;
    let parent_dir = module_dir.parent()?;
    if parent_dir.as_os_str().is_empty() {
        return None;
    }
    let name = module_dir.file_name()?.to_str()?;
    let (parent_module, module_items) = module_items(docs, context, parent_dir)?;
    let items = module_items.items();
    // A local `mod <name>` declaration owns this module.
    if items.iter().any(|item| {
        declaration(item).is_some_and(|(ident, declared)| {
            declared == "index" && identifier_key(&ident.to_string()) == name
        })
    }) {
        return None;
    }
    let parent_unit = context.unit.as_ref()?;
    let lookup_crate = |crate_name: &str| -> Option<&ExternalCrate> {
        let mut matches = external_crates
            .iter()
            .filter(|dep| dep.parent == *parent_unit && dep.name == crate_name);
        let first = matches.next()?;
        if matches.any(|other| other.unit != first.unit) {
            return None;
        }
        Some(first)
    };
    let mut targets = Vec::new();
    for ast_item in items {
        match ast_item {
            syn::Item::Use(use_item) if matches!(use_item.vis, syn::Visibility::Public(_)) => {
                let mut origins = Vec::new();
                reexport_targets(&use_item.tree, &mut Vec::new(), name, &mut origins);
                targets.extend(
                    origins
                        .into_iter()
                        .filter(|(import, _)| import.namespaces() & 1 != 0)
                        .map(|(import, path)| {
                            (
                                import == ImportKind::Glob,
                                use_item.leading_colon.is_some(),
                                path,
                                context.plain_attributes(&use_item.attrs)
                                    && context.enabled(&use_item.attrs) == Some(true),
                            )
                        }),
                );
            }
            syn::Item::ExternCrate(ec) if matches!(ec.vis, syn::Visibility::Public(_)) => {
                let bound = ec.rename.as_ref().map_or(&ec.ident, |(_, alias)| alias);
                if identifier_key(&bound.to_string()) == name && ec.ident != "self" {
                    targets.push((
                        false,
                        true,
                        vec![identifier_key(&ec.ident.to_string()).into_owned()],
                        context.plain_attributes(&ec.attrs)
                            && context.enabled(&ec.attrs) == Some(true),
                    ));
                }
            }
            _ => {}
        }
    }
    targets.sort_by_key(|(glob, _, _, _)| *glob);
    let total_targets = targets.len();
    let mut resolved: Vec<(bool, (UnitKey, Vec<String>))> = Vec::new();
    for (glob, absolute, path, unconditional) in targets {
        if glob && resolved.iter().any(|(is_glob, _)| !is_glob) {
            continue;
        }
        if !unconditional {
            return None;
        }
        if glob && !complete_for_name(context, &parent_module, items, name, 1) {
            return None;
        }
        let target = resolve_source_path(
            docs,
            context,
            &parent_module,
            absolute,
            path,
            1,
            &mut HashSet::new(),
        )?;
        match target {
            SourcePath::External(ext_path) => {
                let (crate_name, tail) = ext_path.split_first()?;
                let dep = lookup_crate(crate_name)?;
                if glob && total_targets > 1 {
                    match external_definition(&dep.source, dep.edition_2015, tail, "index") {
                        Some(ExternalDefinition::OtherKind) => continue,
                        Some(ExternalDefinition::Item(_) | ExternalDefinition::Reexport(_)) => {}
                        None => return None,
                    }
                }
                resolved.push((glob, (dep.unit.clone(), tail.to_vec())));
            }
            SourcePath::Local(local_path) => {
                let (local_name, parents) = local_path.split_last()?;
                let mut page = docs.to_path_buf();
                page.extend(parents);
                page = page.join(local_name).join("index.html");
                if !page.is_file() {
                    return None;
                }
                let delegated = inlined_external_module_inner(
                    docs,
                    external_crates,
                    context,
                    &HtmlItem::new(page),
                    visited,
                )?;
                resolved.push((glob, delegated));
            }
        }
    }
    let explicit = resolved.iter().any(|(glob, _)| !glob);
    let unique = resolved
        .into_iter()
        .filter(|(glob, _)| !explicit || !glob)
        .map(|(_, target)| target)
        .collect::<HashSet<_>>();
    if unique.len() == 1 {
        unique.into_iter().next()
    } else {
        None
    }
}

pub(super) fn complete_for_name(
    context: &SourceContext,
    scope: &Path,
    items: &[syn::Item],
    name: &str,
    namespaces: u8,
) -> bool {
    let derive_scope = ModuleDeriveScope::from_items(items, context);
    if !plain_items_in_scope(items, &derive_scope) {
        return false;
    }
    items.iter().all(|item| {
        if derive_scope.is_impl_only_macro_invocation(item) {
            return true;
        }
        let Some(attrs) = item_attributes(item) else {
            return false;
        };
        if context.enabled(attrs) == Some(true) {
            return match item {
                syn::Item::ForeignMod(block) => block.items.iter().all(|foreign| {
                    let Some(f_attrs) = foreign_attributes(foreign) else {
                        return false;
                    };
                    context.enabled(f_attrs) == Some(true)
                        || !foreign_binding(foreign).is_some_and(|(ident, binding, _)| {
                            binding & namespaces != 0 && identifier_key(&ident.to_string()) == name
                        })
                }),
                _ => true,
            };
        }
        // Item has unknown `#[cfg(...)]`: safe only if it cannot introduce a
        // binding for `name` in any of `namespaces`.
        match item {
            syn::Item::Use(use_item) => {
                let mut targets = Vec::new();
                reexport_targets(&use_item.tree, &mut Vec::new(), name, &mut targets);
                !targets
                    .iter()
                    .any(|(kind, _)| kind.namespaces() & namespaces != 0)
            }
            syn::Item::ExternCrate(ec) => {
                namespaces & 1 == 0
                    || identifier_key(
                        &ec.rename
                            .as_ref()
                            .map_or(&ec.ident, |(_, ident)| ident)
                            .to_string(),
                    ) != name
            }
            syn::Item::ForeignMod(block) => block.items.iter().all(|foreign| {
                !foreign_binding(foreign).is_some_and(|(ident, binding, _)| {
                    binding & namespaces != 0 && identifier_key(&ident.to_string()) == name
                })
            }),
            syn::Item::Macro(mac) => match &mac.ident {
                Some(ident) => namespaces & 4 == 0 || identifier_key(&ident.to_string()) != name,
                None => false,
            },
            syn::Item::Mod(module) => {
                let same_mod_name =
                    namespaces & 1 != 0 && identifier_key(&module.ident.to_string()) == name;
                let could_export_root_macro =
                    namespaces & 4 != 0 && scope.components().count() == 1;
                !same_mod_name && !could_export_root_macro
            }
            syn::Item::Impl(_) => true,
            _ => !declaration_binding(item).is_some_and(|(ident, binding, _)| {
                binding & namespaces != 0 && identifier_key(&ident.to_string()) == name
            }),
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum SourcePath {
    Local(Vec<String>),
    External(Vec<String>),
}

pub(super) fn resolve_source_path(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    absolute: bool,
    path: Vec<String>,
    namespaces: u8,
    visited: &mut HashSet<(PathBuf, String, u8)>,
) -> Option<SourcePath> {
    let key = SourceQuery {
        docs: docs.to_path_buf(),
        module: module.to_path_buf(),
        absolute,
        path: path.clone(),
        namespaces,
        from: None,
    };
    if let Some(result) = context.cache.borrow().paths.get(&key) {
        return result.clone();
    }
    let cycles = context.cache.borrow().cycles;
    #[cfg(test)]
    {
        context.cache.borrow_mut().expansions += 1;
    }
    let result =
        resolve_source_path_uncached(docs, context, module, absolute, path, namespaces, visited);
    let mut cache = context.cache.borrow_mut();
    // A cycle depends on the active branch. Never publish that branch's
    // incomplete result as a completed resolution for another branch.
    if cache.cycles == cycles {
        cache.paths.insert(key, result.clone());
    }
    result
}

fn resolve_source_path_uncached(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    absolute: bool,
    mut path: Vec<String>,
    namespaces: u8,
    visited: &mut HashSet<(PathBuf, String, u8)>,
) -> Option<SourcePath> {
    let mut base = module
        .iter()
        .map(|part| part.to_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    let external_only = absolute && !context.edition_2015;
    let mut implicit_external = !absolute
        && !context.edition_2015
        && !matches!(path.first()?.as_str(), "crate" | "self" | "super");
    if absolute
        || (context.edition_2015 && !matches!(path.first()?.as_str(), "crate" | "self" | "super"))
    {
        base.truncate(1);
    }
    match path.first()?.as_str() {
        "crate" => {
            base.truncate(1);
            path.remove(0);
        }
        "self" => {
            path.remove(0);
        }
        "super" => {
            while path.first().is_some_and(|part| part == "super") {
                if base.len() <= 1 {
                    return None;
                }
                base.pop();
                path.remove(0);
            }
        }
        _ => {}
    }
    while let Some(name) = path.first() {
        let scope = base.iter().collect::<PathBuf>();
        let (scope, module_items) = module_items_with_visited(docs, context, &scope, visited)?;
        let items = module_items.items();
        base = scope
            .iter()
            .map(|part| part.to_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?;
        let mut crates = items.iter().filter_map(|item| match item {
            syn::Item::ExternCrate(item)
                if identifier_key(
                    &item
                        .rename
                        .as_ref()
                        .map_or(&item.ident, |(_, ident)| ident)
                        .to_string(),
                ) == *name =>
            {
                Some(item)
            }
            _ => None,
        });
        if let Some(external) = crates.next() {
            if crates.next().is_some()
                || !context.plain_attributes(&external.attrs)
                || context.enabled(&external.attrs) != Some(true)
            {
                return None;
            }
            if external.ident == "self" {
                path[0] = "crate".into();
                return resolve_source_path(
                    docs, context, &scope, false, path, namespaces, visited,
                );
            }
            path[0] = identifier_key(&external.ident.to_string()).into_owned();
            return Some(SourcePath::External(path));
        }
        if external_only {
            return complete_for_name(context, &scope, items, name, 1)
                .then_some(SourcePath::External(path));
        }
        let requested = if path.len() > 1 { 1 } else { namespaces };
        let mut aliases = Vec::new();
        let mut globs = Vec::new();
        let mut has_self_extern_reexport = false;
        for item in items {
            if let syn::Item::Use(item) = item {
                let mut targets = Vec::new();
                reexport_targets(&item.tree, &mut Vec::new(), name, &mut targets);
                for (kind, target) in targets {
                    if kind.namespaces() & requested == 0 {
                        continue;
                    }
                    if kind == ImportKind::Glob {
                        globs.push((item, target));
                    } else {
                        if !context.plain_attributes(&item.attrs)
                            || context.enabled(&item.attrs) != Some(true)
                        {
                            return None;
                        }
                        if item.leading_colon.is_none()
                            && !context.edition_2015
                            && target.len() == 1
                            && target[0] == *name
                        {
                            has_self_extern_reexport = true;
                            continue;
                        }
                        aliases.push((item.leading_colon.is_some(), target, kind.namespaces()));
                    }
                }
            }
        }
        let shadowed = scope_shadows_external(items, name, requested);
        let mut target = None;
        if (!aliases.is_empty() || (!shadowed && !globs.is_empty()))
            && !visited.insert((scope.clone(), name.clone(), requested))
        {
            context.cache.borrow_mut().cycles += 1;
            return None;
        }
        if !aliases.is_empty() {
            let mut definitions = HashSet::new();
            for (absolute, alias_path, kind_ns) in aliases {
                let definition = resolve_source_path(
                    docs,
                    context,
                    &scope,
                    absolute,
                    alias_path,
                    requested & kind_ns,
                    &mut visited.clone(),
                )?;
                if let SourcePath::Local(path) = &definition
                    && local_source_namespaces(docs, context, path, None, Some(&scope))
                        .is_some_and(|binding| binding & requested == 0)
                {
                    continue;
                }
                // Unknown namespaces remain candidates, so they cannot certify
                // another alias as the only origin in the requested namespace.
                definitions.insert(definition);
            }
            if definitions.len() > 1 {
                return None;
            }
            target = definitions.into_iter().next();
        }
        if target.is_none() && !shadowed && !globs.is_empty() {
            if !context.complete_items(items) {
                return None;
            }
            let mut definitions = HashSet::new();
            for (import, mut path) in globs {
                path.pop();
                // This import cannot establish its own leading module name.
                if import.leading_colon.is_none() && path.first() == Some(name) {
                    continue;
                }
                let SourcePath::Local(module) = resolve_source_path(
                    docs,
                    context,
                    &scope,
                    import.leading_colon.is_some(),
                    path,
                    1,
                    &mut visited.clone(),
                )?
                else {
                    return None;
                };
                definitions.extend(source_glob_bindings(
                    docs,
                    context,
                    &module.iter().collect::<PathBuf>(),
                    &scope,
                    name,
                    requested,
                    &mut visited.clone(),
                )?);
            }
            if definitions.len() > 1 {
                return None;
            }
            target = definitions.into_iter().next();
        }
        if let Some(target) = target {
            let suffix = &path[1..];
            return match target {
                SourcePath::External(mut target) => {
                    target.extend_from_slice(suffix);
                    Some(SourcePath::External(target))
                }
                SourcePath::Local(target) if suffix.is_empty() => Some(SourcePath::Local(target)),
                SourcePath::Local(mut target) => {
                    let root = PathBuf::from(target.first()?);
                    target[0] = "crate".into();
                    target.extend_from_slice(suffix);
                    resolve_source_path(docs, context, &root, false, target, namespaces, visited)
                }
            };
        }
        if (implicit_external || has_self_extern_reexport)
            && !shadowed
            && !(path.len() == 1
                && base.len() == 1
                && exported_macros(docs, context, &scope, items, name).found)
        {
            let proven_root_self_extern = has_self_extern_reexport
                && base.len() == 1
                && path.len() == 1
                && !context.edition_2015
                && requested & 1 != 0
                && context.extern_crates.contains(name);
            if !proven_root_self_extern
                && !complete_for_name(context, &scope, items, name, requested)
            {
                return None;
            }
            if base.len() > 1 && !context.edition_2015 {
                let (_, root_items) =
                    module_items_with_visited(docs, context, Path::new(&base[0]), visited)?;
                let mut root_crates = root_items.items().iter().filter_map(|item| match item {
                    syn::Item::ExternCrate(ec)
                        if identifier_key(
                            &ec.rename
                                .as_ref()
                                .map_or(&ec.ident, |(_, ident)| ident)
                                .to_string(),
                        ) == *name =>
                    {
                        Some(ec)
                    }
                    _ => None,
                });
                if let Some(external) = root_crates.next() {
                    if root_crates.next().is_some()
                        || !context.plain_attributes(&external.attrs)
                        || context.enabled(&external.attrs) != Some(true)
                    {
                        return None;
                    }
                    if external.ident == "self" {
                        path[0] = "crate".into();
                        return resolve_source_path(
                            docs,
                            context,
                            Path::new(&base[0]),
                            false,
                            path,
                            namespaces,
                            visited,
                        );
                    }
                    path[0] = identifier_key(&external.ident.to_string()).into_owned();
                } else if !context.extern_crates.contains(name)
                    && !context.complete_items(root_items.items())
                {
                    return None;
                }
            }
            return Some(SourcePath::External(path));
        }
        base.push(path.remove(0));
        implicit_external = false;
    }
    Some(SourcePath::Local(base))
}

// A glob can import only proven public bindings. Empty sets mean absence;
// unknown source, inaccessible bindings, and ambiguous aliases stay uncertain.
pub(super) fn source_glob_bindings(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    from: &Path,
    name: &str,
    namespaces: u8,
    visited: &mut HashSet<(PathBuf, String, u8)>,
) -> Option<HashSet<SourcePath>> {
    let key = SourceQuery {
        docs: docs.to_path_buf(),
        module: module.to_path_buf(),
        absolute: false,
        path: vec![name.to_string()],
        namespaces,
        from: Some(from.to_path_buf()),
    };
    if let Some(result) = context.cache.borrow().globs.get(&key) {
        return result.clone();
    }
    let cycles = context.cache.borrow().cycles;
    #[cfg(test)]
    {
        context.cache.borrow_mut().expansions += 1;
    }
    let result =
        source_glob_bindings_uncached(docs, context, module, from, name, namespaces, visited);
    let mut cache = context.cache.borrow_mut();
    if cache.cycles == cycles {
        cache.globs.insert(key, result.clone());
    }
    result
}

fn source_glob_bindings_uncached(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
    from: &Path,
    name: &str,
    namespaces: u8,
    visited: &mut HashSet<(PathBuf, String, u8)>,
) -> Option<HashSet<SourcePath>> {
    let mut definitions = HashSet::new();
    let mut pending = vec![(module.to_path_buf(), namespaces)];
    let mut seen = HashMap::<PathBuf, u8>::new();
    while let Some((module, namespaces)) = pending.pop() {
        let (module, module_items) =
            module_items_with_visited(docs, context, &module, &mut visited.clone())?;
        let items = module_items.items();
        let expanded = seen.entry(module.clone()).or_default();
        let namespaces = namespaces & !*expanded;
        if namespaces == 0 {
            continue;
        }
        *expanded |= namespaces;
        if !context.complete_items(items) {
            return None;
        }
        let mut shadowed = 0;
        let mut record = |ident: &syn::Ident, binding, imported, visibility: &syn::Visibility| {
            if binding & namespaces != 0 && identifier_key(&ident.to_string()) == name {
                // An inaccessible constructor still shadows globs in its own
                // defining module, but is not imported by another module.
                shadowed |= binding;
                if imported & namespaces == 0 {
                    return Some(());
                }
                if !matches!(visibility, syn::Visibility::Public(_)) {
                    return None;
                }
                let mut path = module
                    .iter()
                    .map(|part| part.to_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()?;
                path.push(name.to_string());
                definitions.insert(SourcePath::Local(path));
            }
            Some(())
        };
        for item in items {
            if let Some((ident, binding, visibility)) = declaration_binding(item) {
                let imported = if let syn::Item::Struct(item) = item {
                    struct_namespaces(item, context, &module, Some(from))
                } else {
                    binding
                };
                record(&ident, binding, imported, visibility)?;
            } else if let syn::Item::ForeignMod(block) = item {
                for item in &block.items {
                    if let Some((ident, binding, visibility)) = foreign_binding(item) {
                        record(ident, binding, binding, visibility)?;
                    }
                }
            }
        }
        if namespaces & 4 != 0 && module.components().count() == 1 {
            let macros = exported_macros(docs, context, &module, items, name);
            if !macros.complete {
                return None;
            }
            if macros.found {
                definitions.insert(SourcePath::Local(vec![
                    module.to_str()?.into(),
                    name.into(),
                ]));
                shadowed |= 4;
            }
        }
        let mut globs = Vec::new();
        for item in items {
            let syn::Item::Use(item) = item else {
                continue;
            };
            let mut targets = Vec::new();
            reexport_targets(&item.tree, &mut Vec::new(), name, &mut targets);
            for (kind, path) in targets {
                if kind == ImportKind::Glob {
                    if matches!(item.vis, syn::Visibility::Public(_)) {
                        globs.push((item.leading_colon.is_some(), path));
                    }
                    continue;
                }
                let namespaces = namespaces & kind.namespaces();
                if namespaces == 0 {
                    continue;
                }
                let target = resolve_source_path(
                    docs,
                    context,
                    &module,
                    item.leading_colon.is_some(),
                    path,
                    namespaces,
                    &mut visited.clone(),
                )?;
                let SourcePath::Local(path) = &target else {
                    return None;
                };
                let binding =
                    local_source_namespaces(docs, context, path, None, Some(&module))? & namespaces;
                if binding != 0 {
                    if !matches!(item.vis, syn::Visibility::Public(_)) {
                        return None;
                    }
                    let imported = local_source_namespaces(docs, context, path, None, Some(from))?;
                    if imported & namespaces != 0 {
                        definitions.insert(target);
                    }
                    shadowed |= binding;
                }
            }
        }
        let remaining = namespaces & !shadowed;
        if remaining == 0 {
            continue;
        }
        for (absolute, mut path) in globs {
            path.pop();
            let SourcePath::Local(path) = resolve_source_path(
                docs,
                context,
                &module,
                absolute,
                path,
                1,
                &mut visited.clone(),
            )?
            else {
                return None;
            };
            pending.push((path.iter().collect::<PathBuf>(), remaining));
        }
    }
    Some(definitions)
}

pub(super) fn scope_shadows_external(items: &[syn::Item], name: &str, namespaces: u8) -> bool {
    items.iter().any(|item| match item {
        syn::Item::ForeignMod(block) => block.items.iter().any(|item| {
            foreign_binding(item).is_some_and(|(ident, binding, _)| {
                namespaces & binding != 0 && identifier_key(&ident.to_string()) == name
            })
        }),
        syn::Item::Macro(item) => {
            namespaces & 4 != 0
                && item
                    .ident
                    .as_ref()
                    .is_some_and(|ident| identifier_key(&ident.to_string()) == name)
        }
        _ => declaration_binding(item).is_some_and(|(ident, binding, _)| {
            namespaces & binding != 0 && identifier_key(&ident.to_string()) == name
        }),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ImportKind {
    Named,
    SelfOnly,
    Glob,
}

impl ImportKind {
    pub(super) fn namespaces(self) -> u8 {
        if self == Self::SelfOnly { 1 } else { 1 | 2 | 4 }
    }
}

pub(super) fn reexport_targets(
    tree: &syn::UseTree,
    prefix: &mut Vec<String>,
    name: &str,
    targets: &mut Vec<(ImportKind, Vec<String>)>,
) {
    match tree {
        syn::UseTree::Path(path) => {
            prefix.push(identifier_key(&path.ident.to_string()).into_owned());
            reexport_targets(&path.tree, prefix, name, targets);
            prefix.pop();
        }
        syn::UseTree::Group(group) => {
            for tree in &group.items {
                reexport_targets(tree, prefix, name, targets);
            }
        }
        syn::UseTree::Name(item) if item.ident == "self" => {
            if prefix.last().is_some_and(|part| part == name) {
                targets.push((ImportKind::SelfOnly, prefix.clone()));
            }
        }
        syn::UseTree::Name(item) if identifier_key(&item.ident.to_string()) == name => {
            let mut path = prefix.clone();
            path.push(name.to_string());
            targets.push((ImportKind::Named, path));
        }
        syn::UseTree::Rename(item) if identifier_key(&item.rename.to_string()) == name => {
            let mut path = prefix.clone();
            if item.ident == "self" {
                targets.push((ImportKind::SelfOnly, path));
            } else {
                path.push(identifier_key(&item.ident.to_string()).into_owned());
                targets.push((ImportKind::Named, path));
            }
        }
        syn::UseTree::Glob(_) => {
            let mut path = prefix.clone();
            path.push(name.to_string());
            targets.push((ImportKind::Glob, path));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rustdoc_html::generate::is_crates_io_source;
    use crate::rustdoc_html::test_support::{source_header, write_source};
    use std::fs;

    #[test]
    fn external_exports_keep_kind_guards_and_unknown_source_evidence() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = dir.path().join("lib.rs");
        let path = vec!["Item".into()];
        fs::write(
            &source,
            "mod nested { #[macro_export] macro_rules! Item { () => {}; } }",
        )
        .unwrap();
        assert!(matches!(
            external_definition(&source, false, &path, "index"),
            Some(ExternalDefinition::OtherKind)
        ));
        assert!(matches!(
            external_definition(&source, false, &path, "macro"),
            Some(ExternalDefinition::Item(actual)) if actual == path
        ));
        for contents in [
            "#![cfg(feature = \"enabled\")] pub fn Item() {}",
            "#[cfg(feature = \"enabled\")] pub fn Item() {}",
            "mod inner { #[cfg(feature = \"enabled\")] pub fn actual() {} } pub use inner::actual as Item;",
            "#[cfg(feature = \"enabled\")] mod inner { pub fn Item() {} } pub use inner::*;",
            "mod inner; pub use inner::Item;",
            "#[path = \"other.rs\"] mod inner; pub use inner::Item;",
            "macro_rules! generate { () => { pub fn Item() {} }; } generate!();",
            "pub use missing as Item; pub use Item as missing;",
        ] {
            fs::write(&source, contents).unwrap();
            assert!(
                external_definition(&source, false, &path, "fn").is_none(),
                "{contents}"
            );
        }
    }

    #[test]
    fn external_reexport_chains_stop_at_cycles_and_uncertain_definitions() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        write_source(docs, "pub use first::Item;");
        fs::create_dir(docs.join("api")).unwrap();
        fs::write(
            docs.join("api/index.html"),
            format!(
                "<main><section id=\"main-content\">{}</section></main>",
                source_header("../src/source.rs.html")
            ),
        )
        .unwrap();
        let package = |name: &str| PackageId { repr: name.into() };
        let context = SourceContext {
            unit: Some((package("api"), false)),
            ..Default::default()
        };
        let crates = [
            ("api", "first", "first"),
            ("first", "inner", "second"),
            ("second", "inner", "first"),
        ]
        .map(|(parent, name, dependency)| ExternalCrate {
            parent: (package(parent), false),
            name: name.into(),
            unit: (package(dependency), false),
            source: docs.join(format!("{dependency}.rs")),
            edition_2015: false,
        });
        fs::write(docs.join("first.rs"), "pub use inner::Item;").unwrap();
        let item = HtmlItem::new(docs.join("api/fn.Item.html"));
        for contents in [
            "pub use inner::Item;",
            "#[cfg(feature = \"unknown\")] pub fn Item() {}",
            "pub struct Item;",
        ] {
            fs::write(docs.join("second.rs"), contents).unwrap();
            assert!(
                declared_reexport(docs, &crates, &context, &item).is_none(),
                "{contents}"
            );
        }
        fs::write(docs.join("second.rs"), "pub fn Item() {}").unwrap();
        assert!(matches!(
            declared_reexport(docs, &crates, &context, &item),
            Some(ItemIdentity::External { package: id, path, .. })
                if id == package("second") && path == ["Item"]
        ));
    }

    #[test]
    fn local_glob_origins_preserve_namespaces_and_require_complete_public_evidence() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        fs::create_dir(docs.join("fixture")).unwrap();
        fs::write(
            docs.join("fixture/index.html"),
            format!(
                "<main><section id=\"main-content\">{}</section></main>",
                source_header("../src/source.rs.html")
            ),
        )
        .unwrap();
        for (source, namespaces, expected) in [
            ("pub mod nested {}", 1, Some(vec!["fixture/nested"])),
            (
                "pub mod origin { pub mod nested {} } pub use origin::nested;",
                1,
                Some(vec!["fixture/origin/nested"]),
            ),
            (
                "pub mod origin { pub mod nested {} } pub fn nested() {} pub use origin::*;",
                1,
                Some(vec!["fixture/origin/nested"]),
            ),
            (
                "pub mod origin { pub mod nested {} } pub fn nested() {} pub use origin::*;",
                2,
                Some(vec!["fixture/nested"]),
            ),
            (
                "pub mod origin { pub mod nested {} } pub fn nested() {} pub use origin::*;",
                3,
                Some(vec!["fixture/nested", "fixture/origin/nested"]),
            ),
            (
                "unsafe extern \"C\" { pub fn nested(); }",
                2,
                Some(vec!["fixture/nested"]),
            ),
            (
                "pub mod origin { pub mod nested {} } pub mod a { pub use crate::b::*; pub use crate::origin::*; } pub mod b { pub use crate::a::*; } pub use a::*;",
                1,
                Some(vec!["fixture/origin/nested"]),
            ),
            (
                "pub mod a { pub mod nested {} } pub mod b { pub mod nested {} } pub use a::*; pub use b::*;",
                1,
                Some(vec!["fixture/a/nested", "fixture/b/nested"]),
            ),
            (
                "pub mod a { pub use crate::b::*; } pub mod b { pub use crate::a::*; } pub use a::*;",
                1,
                Some(vec![]),
            ),
            ("mod nested {}", 1, None),
            (
                "pub mod origin { pub mod nested {} } use origin::nested;",
                1,
                None,
            ),
            ("#[cfg(unknown_flag)] pub mod nested {}", 1, None),
            ("pub use ::external::*;", 1, None),
            ("pub use ::external::nested;", 1, None),
            (
                "pub use missing as nested; pub use nested as missing;",
                1,
                None,
            ),
        ] {
            write_source(docs, source);
            let context = SourceContext::default();
            let actual = source_glob_bindings(
                docs,
                &context,
                Path::new("fixture"),
                Path::new("fixture"),
                "nested",
                namespaces,
                &mut HashSet::new(),
            );
            let expected = expected.map(|paths| {
                paths
                    .into_iter()
                    .map(|path| SourcePath::Local(path.split('/').map(str::to_string).collect()))
                    .collect()
            });
            assert_eq!(actual, expected, "{namespaces}: {source}");
        }
    }

    #[test]
    fn glob_constructor_visibility_and_cache_follow_the_importing_scope() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = dir.path().join("lib.rs");
        fs::write(
            &source,
            "pub mod values { pub fn Item() {} }\n\
             pub mod types {\n\
                 pub struct Item(u8);\n\
                 pub use crate::values::*;\n\
                 pub mod child { pub use super::Item; pub use crate::values::*; }\n\
             }\n\
             pub mod legacy { pub struct Item(pub(in legacy) u8); pub mod child {} }",
        )
        .unwrap();
        let context = SourceContext {
            external_source: Some(source),
            edition_2015: true,
            ..Default::default()
        };
        for (module, owner) in [
            ("fixture/types", "types"),
            ("fixture/types/child", "types"),
            ("fixture/legacy", "legacy"),
        ] {
            let constructor =
                SourcePath::Local(vec!["fixture".into(), owner.into(), "Item".into()]);
            let child = format!("fixture/{owner}/child");
            for from in ["fixture", &child, "fixture"] {
                let expected = if from == "fixture" {
                    HashSet::new()
                } else {
                    HashSet::from([constructor.clone()])
                };
                assert_eq!(
                    source_glob_bindings(
                        dir.path(),
                        &context,
                        Path::new(module),
                        Path::new(from),
                        "Item",
                        2,
                        &mut HashSet::new(),
                    ),
                    Some(expected),
                    "{module} imported from {from}",
                );
            }
        }
    }

    #[test]
    fn local_glob_origins_expand_shared_layers_without_revisiting_every_route() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        fs::create_dir(docs.join("fixture")).unwrap();
        fs::write(
            docs.join("fixture/index.html"),
            format!(
                "<main><section id=\"main-content\">{}</section></main>",
                source_header("../src/source.rs.html")
            ),
        )
        .unwrap();
        let mut source = "pub mod leaf { pub mod nested {} }\n".to_string();
        for level in 0..30 {
            let imports = if level == 0 {
                "pub use crate::leaf::*;".to_string()
            } else {
                format!(
                    "pub use crate::a{}::*; pub use crate::b{}::*;",
                    level - 1,
                    level - 1
                )
            };
            for side in ["a", "b"] {
                source.push_str(&format!("pub mod {side}{level} {{ {imports} }}\n"));
            }
        }
        source.push_str("pub use a29::*; pub use b29::*;");
        write_source(docs, &source);
        assert_eq!(
            source_glob_bindings(
                docs,
                &SourceContext::default(),
                Path::new("fixture"),
                Path::new("fixture"),
                "nested",
                1,
                &mut HashSet::new()
            ),
            Some(HashSet::from([SourcePath::Local(vec![
                "fixture".into(),
                "leaf".into(),
                "nested".into()
            ])]))
        );
    }

    #[test]
    fn mixed_alias_glob_layers_share_completed_source_resolutions() {
        for levels in [4, 8, 16] {
            let dir = tempfile::TempDir::new().unwrap();
            let docs = dir.path();
            fs::create_dir(docs.join("fixture")).unwrap();
            fs::write(
                docs.join("fixture/index.html"),
                format!(
                    "<main><section id=\"main-content\">{}</section></main>",
                    source_header("../src/source.rs.html")
                ),
            )
            .unwrap();
            let mut source = "pub mod leaf { pub mod M0 { pub struct Item; } }".to_string();
            for level in 1..=levels {
                let previous = level - 1;
                let imports = if level == 1 {
                    "pub use crate::leaf::*;".to_string()
                } else {
                    format!("pub use crate::a{previous}::*; pub use crate::b{previous}::*;")
                };
                for side in ["a", "b"] {
                    source.push_str(&format!(
                        "pub mod {side}{level} {{ {imports} pub use M{previous} as M{level}; }}"
                    ));
                }
            }
            source.push_str(&format!("pub use a{levels}::*; pub use b{levels}::*;"));
            write_source(docs, &source);
            let context = SourceContext::default();
            let resolve = || {
                resolve_source_path(
                    docs,
                    &context,
                    Path::new("fixture"),
                    false,
                    vec![format!("M{levels}"), "Item".into()],
                    1,
                    &mut HashSet::new(),
                )
            };
            let expected = Some(SourcePath::Local(
                ["fixture", "leaf", "M0", "Item"]
                    .map(str::to_string)
                    .to_vec(),
            ));
            assert_eq!(resolve(), expected);
            let expansions = context.cache.borrow().expansions;
            assert!(expansions <= 40 * levels, "{levels}: {expansions}");
            assert_eq!(resolve(), expected);
            assert_eq!(context.cache.borrow().expansions, expansions);
        }
    }

    #[test]
    fn source_cache_separates_namespaces_and_does_not_publish_cycle_failures() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        fs::create_dir(docs.join("fixture")).unwrap();
        fs::write(
            docs.join("fixture/index.html"),
            format!(
                "<main><section id=\"main-content\">{}</section></main>",
                source_header("../src/source.rs.html")
            ),
        )
        .unwrap();
        write_source(
            docs,
            "pub mod origin { pub struct Item { pub field: u8 } } pub use origin::Item as Alias; pub fn Alias() {}",
        );
        let context = SourceContext::default();
        let mut active = HashSet::from([(PathBuf::from("fixture"), "Alias".into(), 1)]);
        assert_eq!(
            resolve_source_path(
                docs,
                &context,
                Path::new("fixture"),
                false,
                vec!["Alias".into()],
                1,
                &mut active,
            ),
            None
        );
        assert!(context.cache.borrow().paths.is_empty());
        for (namespaces, path) in [
            (1, vec!["fixture", "origin", "Item"]),
            (2, vec!["fixture", "Alias"]),
        ] {
            let expected = SourcePath::Local(path.into_iter().map(str::to_string).collect());
            assert_eq!(
                resolve_source_path(
                    docs,
                    &context,
                    Path::new("fixture"),
                    false,
                    vec!["Alias".into()],
                    namespaces,
                    &mut HashSet::new(),
                ),
                Some(expected.clone())
            );
            assert_eq!(
                source_glob_bindings(
                    docs,
                    &context,
                    Path::new("fixture"),
                    Path::new("fixture"),
                    "Alias",
                    namespaces,
                    &mut HashSet::new(),
                ),
                Some(HashSet::from([expected]))
            );
        }
    }

    #[test]
    fn cyclic_source_aliases_and_parent_paths_stop_without_identity_evidence() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        fs::create_dir(docs.join("fixture")).unwrap();
        fs::write(
            docs.join("fixture/index.html"),
            format!(
                "<main><section id=\"main-content\">{}</section></main>",
                source_header("../src/source.rs.html")
            ),
        )
        .unwrap();
        write_source(docs, "use b as a; use a as b;");
        let context = SourceContext::default();
        for path in [vec!["a", "item"], vec!["super", "item"]] {
            assert_eq!(
                resolve_source_path(
                    docs,
                    &context,
                    Path::new("fixture"),
                    false,
                    path.into_iter().map(str::to_string).collect(),
                    1 | 2 | 4,
                    &mut HashSet::new()
                ),
                None
            );
        }
        for module in ["fixture/a", "fixture/a/item"] {
            assert!(module_items(docs, &context, Path::new(module)).is_none());
        }
        for declaration in [
            "pub struct Original; pub use Original as alias;",
            "pub mod original {} #[cfg(unknown_flag)] pub use original as alias;",
            "pub mod original {} #[cfg_attr(all(), doc(inline))] pub use original as alias;",
        ] {
            write_source(docs, declaration);
            let context = SourceContext::default();
            assert!(module_items(docs, &context, Path::new("fixture/alias")).is_none());
        }
    }

    #[test]
    fn safe_derives_and_serde_helpers_enforce_provenance_and_shadowing() {
        assert!(is_crates_io_source(
            "registry+https://github.com/rust-lang/crates.io-index"
        ));
        assert!(is_crates_io_source("sparse+https://index.crates.io/"));
        assert!(!is_crates_io_source("git+https://example.com/serde.git"));

        let mut context = SourceContext {
            cfg: Some(Vec::new()),
            serde_crates: vec!["serde".into()],
            ..Default::default()
        };
        let clean: syn::File = syn::parse_str(
            r#"
            use std::fmt::Debug;
            use serde::{Deserialize, Serialize as Ser};
            #[derive(Debug, Clone, core::cmp::Eq, Ser, Deserialize, ::serde::Serialize)]
            #[serde(rename_all = "camelCase")]
            pub struct Clean { pub x: u8 }
            "#,
        )
        .unwrap();
        assert!(context.complete_items(&clean.items));

        // Without crates.io serde provenance, serde derives and #[serde(...)] are rejected.
        context.serde_crates.clear();
        assert!(!context.complete_items(&clean.items));
        let scope_no_serde = ModuleDeriveScope::from_items(&clean.items, &context);
        assert!(!safe_item_attributes(
            item_attributes(&clean.items[2]).unwrap(),
            &scope_no_serde,
            false
        ));

        // Unknown derive macros remain incomplete even when serde is available.
        context.serde_crates = vec!["serde".into()];
        let custom: syn::File = syn::parse_str(
            r#"
            #[derive(Debug, UnknownDerive)]
            pub struct Custom;
            "#,
        )
        .unwrap();
        assert!(!context.complete_items(&custom.items));
        let scope_custom = ModuleDeriveScope::from_items(&custom.items, &context);
        assert!(safe_item_attributes(
            item_attributes(&custom.items[0]).unwrap(),
            &scope_custom,
            false
        ));

        // Local shadowing or glob imports prevent trusting unqualified derives.
        let shadowed: syn::File = syn::parse_str(
            r#"
            use other::{self, Debug as _, serde as _};
            struct Debug;
            mod serde {}
            macro_rules! Clone { () => {}; }
            #[derive(Debug, Clone, serde::Serialize)]
            pub struct Shadowed;
            "#,
        )
        .unwrap();
        assert!(!context.complete_items(&shadowed.items));

        let globbed: syn::File = syn::parse_str(
            r#"
            use other::*;
            use other::inner::{self as inner_alias};
            #[derive(Debug)]
            pub struct Globbed;
            "#,
        )
        .unwrap();
        assert!(!context.complete_items(&globbed.items));

        // Private-field tuple structs with verified #[serde(...)] keep their
        // in-module constructor namespace so source_bindings and HTML visible
        // namespaces stay consistent.
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("lib.rs");
        fs::write(
            &source,
            r#"
            use serde::{Deserialize, Serialize};
            #[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
            #[serde(transparent)]
            pub struct Severity(i32);
            #[derive(Deserialize, Serialize)]
            pub enum Kind {
                #[serde(rename = "error")]
                Error,
            }
            "#,
        )
        .unwrap();
        let file_context = SourceContext {
            external_source: Some(source),
            cfg: Some(Vec::new()),
            serde_crates: vec!["serde".into()],
            ..Default::default()
        };
        assert_eq!(
            source_struct_namespaces(temp.path(), &file_context, Path::new("demo"), "Severity"),
            Some(1 | 2)
        );
        assert_eq!(
            local_source_namespaces(
                temp.path(),
                &file_context,
                &["demo".into(), "Kind".into()],
                Some("Error"),
                None,
            ),
            Some(1 | 2)
        );
    }

    #[test]
    fn self_extern_reexport_resolves_without_breaking_real_alias_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("lib.rs");
        fs::write(
            &source,
            r#"
            #![cfg_attr(docsrs, feature(doc_cfg))]
            pub use origin;
            pub use origin as second;
            pub use b as a;
            pub use a as b;
            pub mod sub {
                pub use super::origin;
            }
            "#,
        )
        .unwrap();
        let context = SourceContext {
            external_source: Some(source),
            cfg: Some(vec!["doc".parse().unwrap()]),
            extern_crates: HashSet::from(["origin".into()]),
            ..Default::default()
        };
        assert_eq!(
            resolve_source_path(
                temp.path(),
                &context,
                Path::new("dep"),
                false,
                vec!["origin".into()],
                1,
                &mut HashSet::new(),
            ),
            Some(SourcePath::External(vec!["origin".into()]))
        );
        assert_eq!(
            resolve_source_path(
                temp.path(),
                &context,
                Path::new("dep"),
                false,
                vec!["second".into()],
                1,
                &mut HashSet::new(),
            ),
            Some(SourcePath::External(vec!["origin".into()]))
        );
        assert_eq!(
            resolve_source_path(
                temp.path(),
                &context,
                Path::new("dep/sub"),
                false,
                vec!["super".into(), "origin".into()],
                1,
                &mut HashSet::new(),
            ),
            Some(SourcePath::External(vec!["origin".into()]))
        );
        // Real alias cycle fails closed and increments cycle counter.
        assert_eq!(
            resolve_source_path(
                temp.path(),
                &context,
                Path::new("dep"),
                false,
                vec!["a".into()],
                1,
                &mut HashSet::new(),
            ),
            None
        );
        assert!(context.cache.borrow().cycles > 0);
    }
}
