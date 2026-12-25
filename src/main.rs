mod cargo_graph;
mod cli;
mod compiler;
mod imports;
mod resolver;
mod rustdoc_html;
mod sections;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package};
use cli::{Consumer, FeatureSelection, ParsedCommand};
use resolver::{DependencyFilter, MetadataIndex, ResolvedDependency, package_spec, select_package};
use sections::{Section, SectionFilter};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let result = if compiler::is_wrapper() {
        compiler::run_wrapper()
    } else {
        run().map(|()| ExitCode::SUCCESS)
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("excra: {message}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let args = match cli::parse_command()? {
        ParsedCommand::Run(args) => *args,
        ParsedCommand::Help => return write_output(&[cli::usage()]),
        ParsedCommand::Skill => {
            return stdout_result(
                io::stdout()
                    .lock()
                    .write_all(include_bytes!("../excra-skill.md")),
            );
        }
    };
    let parsed = imports::parse_use_input(&args.use_line)?;
    let imports = parsed.imports;
    if args.section_filter.has_members() && imports.len() != 1 {
        return Err(format!(
            "--member requires a single owner path (got {} imports)",
            imports.len()
        ));
    }
    let requested_manifest = args.root.join("Cargo.toml");
    let manifest = requested_manifest
        .canonicalize()
        .map_err(|error| format!("cannot read {}: {error}", requested_manifest.display()))?;

    // Wave 0: workspace discovery overlaps with Cargo config loading and rustdoc probing.
    let (base, config_and_rustdoc) = std::thread::scope(|scope| {
        let base_handle = scope.spawn(|| {
            metadata_for(
                &manifest,
                &manifest,
                args.target.as_deref(),
                &FeatureSelection::default(),
                true,
            )
        });
        let config_handle = scope.spawn(|| -> Result<_, String> {
            let config = cargo_graph::CargoConfig::load(&manifest)?;
            let rustdoc = cargo_graph::RustdocIdentity::probe(&manifest, &config);
            Ok((config, rustdoc))
        });
        (
            base_handle.join().expect("metadata thread panicked"),
            config_handle.join().expect("config thread panicked"),
        )
    });
    let base = base?;
    let (config, rustdoc) = config_and_rustdoc?;

    let selected = select_package(&base, &manifest, args.package.as_deref())?;
    let proc_macro = selected.targets.iter().any(|target| target.is_proc_macro());
    let has_binary = selected.targets.iter().any(|target| target.is_bin());
    let mixed = proc_macro && has_binary;
    if mixed && args.consumer.is_none() {
        return Err("selected package contains a proc-macro library and a binary; pass --consumer lib or --consumer bin".into());
    }
    if !mixed && args.consumer.is_some() {
        return Err(
            "--consumer applies to packages containing both a proc-macro library and a binary"
                .into(),
        );
    }
    let workspace_settings = rustdoc_html::workspace_manifest_settings(&base)?;
    let resolver_version = workspace_settings.resolver_version;
    let dev_profile = workspace_settings.dev_profile;
    // Resolver 1 treats package/feature as a dependency feature. The
    // selected manifest already scopes unqualified features to this member.
    let metadata_features = if resolver_version == "1" {
        args.feature_selection.clone()
    } else {
        package_features(selected, &args.feature_selection)
    };
    let compiler = compiler::Context::new(&manifest, &base, &config)?;
    let selected_manifest = selected.manifest_path.clone().into_std_path_buf();
    let selected_spec = package_spec(selected);
    let target_directory = base.target_directory.clone().into_std_path_buf();
    let targeted = cargo_graph::targeted(args.target.as_deref(), &config);
    let session_cache = cargo_graph::session_cache_key(
        &manifest,
        &base,
        selected,
        args.target.as_deref(),
        args.include_dev,
        &args.feature_selection,
        &metadata_features,
        &resolver_version,
        targeted,
        &config,
        &compiler,
        &rustdoc,
    );
    drop(base);

    let default_context = compiler::Context::default();
    let tree_request = cargo_graph::TreeRequest {
        selection: &args.feature_selection,
        target: args.target.as_deref(),
        include_dev: args.include_dev,
        context: &default_context,
    };

    let (metadata, raw_tree, target_platform, rustc_version, host_platform) = if let Some(cached) =
        session_cache.as_ref().and_then(|key| key.load(targeted))
    {
        (
            cached.metadata,
            cached.raw_tree,
            cached.target_platform,
            cached.rustc_version,
            cached.host_platform,
        )
    } else {
        // Wave 1: full metadata, root cargo tree, and compiler/platform probes run concurrently.
        let (metadata, raw_tree, probes) = std::thread::scope(|scope| {
            let metadata_handle = scope.spawn(|| {
                metadata_for(
                    &selected_manifest,
                    &manifest,
                    None,
                    &metadata_features,
                    false,
                )
            });
            let tree_handle = scope.spawn(|| {
                cargo_graph::raw_tree(&manifest, &selected_manifest, &selected_spec, &tree_request)
            });
            let probe_handle = scope.spawn(|| -> Result<_, String> {
                let target_probe = cargo_graph::raw_platform_in(
                    &manifest,
                    &target_directory,
                    args.target.as_deref(),
                    &default_context,
                )?;
                let rustc_version = cargo_graph::compiler_version_in(
                    &manifest,
                    &target_directory,
                    args.target.as_deref(),
                )?;
                let host_probe = if targeted {
                    Some(cargo_graph::raw_host_platform_in(
                        &manifest,
                        &target_directory,
                        &rustc_version,
                    )?)
                } else {
                    None
                };
                Ok((target_probe, rustc_version, host_probe))
            });
            (
                metadata_handle.join().expect("metadata thread panicked"),
                tree_handle.join().expect("cargo tree thread panicked"),
                probe_handle.join().expect("platform probe thread panicked"),
            )
        });
        let metadata = metadata?;
        let raw_tree = match raw_tree {
            Ok(raw_tree) => raw_tree,
            Err(_) => {
                cargo_graph::raw_tree(&manifest, &selected_manifest, &selected_spec, &tree_request)?
            }
        };
        let (target_probe, rustc_version, host_probe) = probes?;
        let target_platform = cargo_graph::parse_platform_output(&target_probe)?;
        let host_platform = if let Some(host_probe) = host_probe.as_deref() {
            cargo_graph::parse_platform_output(host_probe)?
        } else {
            target_platform.clone()
        };
        if let Some(key) = &session_cache {
            key.save(
                &manifest,
                &config,
                &metadata,
                &raw_tree,
                &target_probe,
                &rustc_version,
                host_probe.as_deref(),
            );
        }
        (
            metadata,
            raw_tree,
            target_platform,
            rustc_version,
            host_platform,
        )
    };
    let root = select_package(&metadata, &manifest, args.package.as_deref())?;
    let index = MetadataIndex::new(&metadata);
    let feature_graph =
        cargo_graph::parse_features_output(&manifest, &metadata, root, &tree_request, &raw_tree)?;

    let session = cargo_graph::CargoSession {
        manifest,
        target: args.target.clone(),
        config,
        resolver_version,
        dev_profile,
        targeted,
        compiler,
        rustc_version,
        target_platform,
        host_platform,
        rustdoc,
    };
    let feature_graph = if args.consumer == Some(Consumer::Binary) {
        cargo_graph::binary_features(
            &session,
            &metadata,
            &index,
            root,
            &metadata_features,
            args.include_dev,
            &feature_graph,
        )?
    } else {
        feature_graph
    };
    let dependencies = resolver::package_dependencies_for_platform(
        &metadata,
        &root.id,
        DependencyFilter {
            include_dev: args.include_dev,
            include_build: args.include_build,
        },
        &session.target_platform,
        &session.host_platform,
        &feature_graph,
    );

    let mut queries = Vec::new();
    for (import_index, import) in imports.iter().enumerate() {
        for dependency in
            resolver::resolve_dependency(&metadata.packages, &dependencies, &import.crate_name)
                .map_err(|error| error.to_string())?
        {
            let mut by_unit: Vec<(cargo_graph::UnitKey, ResolvedDependency<'_>)> = Vec::new();
            for context in dependency.contexts {
                let unit = feature_graph
                    .direct_dependency(&dependency.package.id, context.kind)
                    .expect("dependency contexts were filtered against the feature graph");
                if let Some((_, resolved)) = by_unit.iter_mut().find(|(key, resolved)| {
                    key == &unit
                        && (resolved.contexts[0].kind == DependencyKind::Build)
                            == (context.kind == DependencyKind::Build)
                }) {
                    resolved.contexts.push(context);
                } else {
                    by_unit.push((
                        unit,
                        ResolvedDependency {
                            package: dependency.package,
                            target: dependency.target,
                            contexts: vec![context],
                        },
                    ));
                }
            }
            queries.extend(
                by_unit
                    .into_iter()
                    .map(|(unit, dep)| (import_index, import, dep, unit)),
            );
        }
    }
    type AncestorKey = (
        cargo_graph::UnitKey,
        Option<rustdoc_html::HtmlItem>,
        Vec<String>,
        u8,
    );
    type DispatchedKey = (
        usize,
        Option<usize>,
        cargo_graph::UnitKey,
        Option<rustdoc_html::HtmlItem>,
        Vec<String>,
        bool,
    );
    struct ResolvedPage {
        page: PathBuf,
        fragment: Option<String>,
        markdown: PathBuf,
        content: String,
        filtered: bool,
        included_sections: Vec<Section>,
        omitted_sections: Vec<Section>,
        matched_members: Vec<String>,
        searched_sections: Vec<Section>,
        incomplete_search: Option<String>,
        namespaces: u8,
        unit: cargo_graph::UnitKey,
    }
    struct PendingLookup {
        query_index: usize,
        unit: cargo_graph::UnitKey,
        start: Option<rustdoc_html::HtmlItem>,
        path: Vec<String>,
        self_parent: bool,
        namespaces: u8,
        ancestors: Vec<AncestorKey>,
        barrier: Option<usize>,
    }
    struct PrefixBarrier {
        query_index: usize,
        parent_barrier: Option<usize>,
        remaining_path: Vec<String>,
        self_parent: bool,
        final_namespaces: u8,
        ancestors: Vec<AncestorKey>,
        resolved: Vec<(cargo_graph::UnitKey, rustdoc_html::HtmlItem)>,
        in_flight: usize,
        deferred_miss: Option<DeferredLookupMiss>,
    }

    const MAX_EXTERNAL_HOPS: usize = 16;

    #[derive(Debug, Clone)]
    enum DeferredLookupMiss {
        NoMemberPage(String),
        VariantOwner(String),
        NonOwner(String),
    }

    let mut import_matched = vec![false; imports.len()];
    let mut import_verified_owner = vec![false; imports.len()];
    let mut import_deferred_miss: Vec<Option<DeferredLookupMiss>> = vec![None; imports.len()];
    let mut import_miss_contexts: Vec<Vec<ItemMissContext>> =
        (0..imports.len()).map(|_| Vec::new()).collect();
    let mut any_complete_member_owner = false;
    let mut incomplete_member_matches: Vec<IncompleteMemberMatch> = Vec::new();
    let mut reports = Vec::new();
    for build in [false, true] {
        let group = queries
            .iter()
            .filter(|(_, _, dep, _)| (dep.contexts[0].kind == DependencyKind::Build) == build)
            .collect::<Vec<_>>();
        if group.is_empty() {
            continue;
        }
        let mut results: Vec<Vec<ResolvedPage>> = (0..group.len()).map(|_| Vec::new()).collect();
        let mut pending = Vec::with_capacity(group.len());
        let mut barriers: Vec<PrefixBarrier> = Vec::new();
        let mut dispatched: HashMap<DispatchedKey, u8> = HashMap::new();
        for (query_index, (_, import, _, unit)) in group.iter().enumerate() {
            let path = import
                .segments
                .iter()
                .cloned()
                .chain(import.item.iter().cloned())
                .collect::<Vec<_>>();
            let namespaces = if import.self_parent || args.section_filter.has_members() {
                1
            } else {
                1 | 2 | 4
            };
            dispatched.insert(
                (
                    query_index,
                    None,
                    unit.clone(),
                    None,
                    path.clone(),
                    import.self_parent,
                ),
                namespaces,
            );
            pending.push(PendingLookup {
                query_index,
                unit: unit.clone(),
                start: None,
                path,
                self_parent: import.self_parent,
                namespaces,
                ancestors: Vec::new(),
                barrier: None,
            });
        }
        let enqueue_pending = |dispatched: &mut HashMap<DispatchedKey, u8>,
                               pending: &mut Vec<PendingLookup>,
                               query_index: usize,
                               barrier: Option<usize>,
                               unit: cargo_graph::UnitKey,
                               start: Option<rustdoc_html::HtmlItem>,
                               path: Vec<String>,
                               self_parent: bool,
                               namespaces: u8,
                               ancestors: Vec<AncestorKey>|
         -> bool {
            let key = (
                query_index,
                barrier,
                unit.clone(),
                start.clone(),
                path.clone(),
                self_parent,
            );
            let seen_ns = dispatched.entry(key).or_insert(0);
            let new_ns = namespaces & !*seen_ns;
            if new_ns == 0 {
                return false;
            }
            *seen_ns |= new_ns;
            if let Some(existing) = pending.iter_mut().find(|queued| {
                queued.query_index == query_index
                    && queued.barrier == barrier
                    && queued.unit == unit
                    && queued.start == start
                    && queued.path == path
                    && queued.self_parent == self_parent
            }) {
                existing.namespaces |= new_ns;
                false
            } else {
                pending.push(PendingLookup {
                    query_index,
                    unit,
                    start,
                    path,
                    self_parent,
                    namespaces: new_ns,
                    ancestors,
                    barrier,
                });
                true
            }
        };
        while !pending.is_empty() {
            let mut batches: Vec<(cargo_graph::UnitKey, Vec<PendingLookup>)> = Vec::new();
            for item in pending.drain(..) {
                if let Some((_, batch)) = batches.iter_mut().find(|(key, _)| *key == item.unit) {
                    batch.push(item);
                } else {
                    let unit = item.unit.clone();
                    batches.push((unit, vec![item]));
                }
            }
            for (unit, batch) in batches {
                let package = index
                    .package(&unit.0)
                    .ok_or_else(|| format!("package {} missing from Cargo metadata", unit.0))?;
                let target_lib = resolver::library_target(package)?;
                let host_context = unit.1;
                let crate_name = target_lib.name.replace('-', "_");
                let mut docs = rustdoc_html::generate(
                    &session,
                    &metadata,
                    &index,
                    package,
                    target_lib,
                    &feature_graph,
                    host_context,
                )?;
                // Keep only one crate lock at a time, through repair, page conversion, and read.
                let mut repaired = false;
                let (
                    resolved_local,
                    pages,
                    batch_external,
                    batch_competitions,
                    batch_barrier_hits,
                    batch_barrier_done,
                    batch_verified_owners,
                    batch_deferred_misses,
                    batch_miss_units,
                ) = loop {
                    let mut lookup = docs.lookup();
                    let mut resolved_local = Vec::with_capacity(batch.len());
                    let mut pages: Vec<PathBuf> = Vec::with_capacity(batch.len());
                    let mut batch_external = Vec::new();
                    let mut batch_competitions = Vec::new();
                    let mut batch_barrier_hits = Vec::new();
                    let mut batch_barrier_done = Vec::new();
                    let mut batch_verified_owners = Vec::new();
                    let mut batch_deferred_misses = Vec::new();
                    let mut batch_miss_units = Vec::new();
                    let mut missing_cached = None;
                    for item in &batch {
                        let import_index = group[item.query_index].0;
                        let display_path = group[item.query_index].1.full_path();
                        let lookup_res = match &item.start {
                            Some(start) => lookup.find_target_from(
                                start.clone(),
                                &item.path,
                                item.self_parent,
                                item.namespaces,
                                &display_path,
                            ),
                            None => lookup.find_target(
                                &crate_name,
                                &item.path,
                                item.self_parent,
                                item.namespaces,
                                &display_path,
                            ),
                        };
                        let outcome = match lookup_res {
                            Ok(outcome) => outcome,
                            Err(rustdoc_html::LookupError::MissingCachedPage(path)) => {
                                missing_cached = Some(path);
                                break;
                            }
                            Err(rustdoc_html::LookupError::NoMemberPage(message)) => {
                                let deferred = DeferredLookupMiss::NoMemberPage(message);
                                if let Some(barrier_id) = item.barrier {
                                    batch_barrier_done.push((barrier_id, Some(deferred)));
                                } else {
                                    batch_deferred_misses.push((import_index, deferred));
                                }
                                continue;
                            }
                            Err(rustdoc_html::LookupError::NonOwnerBinding(message)) => {
                                let deferred = DeferredLookupMiss::NonOwner(message);
                                if let Some(barrier_id) = item.barrier {
                                    batch_barrier_done.push((barrier_id, Some(deferred)));
                                } else {
                                    batch_deferred_misses.push((import_index, deferred));
                                }
                                continue;
                            }
                            Err(error) => return Err(error.to_string()),
                        };
                        if let Some(competition) = outcome.competition {
                            let mut next_ancestors = item.ancestors.clone();
                            next_ancestors.push((
                                unit.clone(),
                                item.start.clone(),
                                item.path.clone(),
                                item.namespaces,
                            ));
                            if next_ancestors.len() > MAX_EXTERNAL_HOPS {
                                return Err(format!(
                                    "too many external re-export hops for item '{display_path}'"
                                ));
                            }
                            for ext in &competition.external_prefixes {
                                if next_ancestors.iter().any(
                                    |(prev_unit, prev_start, prev_path, prev_ns)| {
                                        *prev_unit == ext.unit
                                            && prev_start.is_none()
                                            && *prev_path == ext.path
                                            && (prev_ns & 1) != 0
                                    },
                                ) {
                                    return Err(format!(
                                        "cycle in external rustdoc re-exports for item '{display_path}'"
                                    ));
                                }
                            }
                            batch_competitions.push((
                                item.query_index,
                                item.barrier,
                                competition,
                                next_ancestors,
                            ));
                            continue;
                        }
                        if let Some(barrier_id) = item.barrier {
                            for matched in outcome.pages {
                                batch_barrier_hits.push((barrier_id, matched.item));
                            }
                            if !outcome.external.is_empty() {
                                let mut next_ancestors = item.ancestors.clone();
                                next_ancestors.push((
                                    unit.clone(),
                                    item.start.clone(),
                                    item.path.clone(),
                                    item.namespaces,
                                ));
                                if next_ancestors.len() > MAX_EXTERNAL_HOPS {
                                    return Err(format!(
                                        "too many external re-export hops for item '{display_path}'"
                                    ));
                                }
                                for ext in outcome.external {
                                    if next_ancestors.iter().any(
                                        |(prev_unit, prev_start, prev_path, prev_ns)| {
                                            *prev_unit == ext.unit
                                                && prev_start.is_none()
                                                && *prev_path == ext.path
                                                && (prev_ns & ext.namespaces) != 0
                                        },
                                    ) {
                                        return Err(format!(
                                            "cycle in external rustdoc re-exports for item '{display_path}'"
                                        ));
                                    }
                                    batch_external.push((
                                        item.query_index,
                                        Some(barrier_id),
                                        ext,
                                        next_ancestors.clone(),
                                    ));
                                }
                            }
                            batch_barrier_done.push((barrier_id, None));
                            continue;
                        }
                        if outcome.matched_variant && args.section_filter.has_members() {
                            batch_deferred_misses.push((
                                import_index,
                                DeferredLookupMiss::VariantOwner(format!(
                                    "item '{display_path}' is an enum variant, not a type or trait owner for --member"
                                )),
                            ));
                            continue;
                        }
                        if outcome.verified_member_owner {
                            batch_verified_owners.push(import_index);
                        }
                        if outcome.pages.is_empty()
                            && outcome.external.is_empty()
                            && !outcome.verified_member_owner
                        {
                            batch_miss_units.push((import_index, item.query_index, unit.clone()));
                        }
                        for matched in &outcome.pages {
                            if !pages.contains(&matched.item.page) {
                                pages.push(matched.item.page.clone());
                            }
                        }
                        if !outcome.pages.is_empty() {
                            resolved_local.push((item.query_index, outcome.pages));
                        }
                        if !outcome.external.is_empty() {
                            let mut next_ancestors = item.ancestors.clone();
                            next_ancestors.push((
                                unit.clone(),
                                item.start.clone(),
                                item.path.clone(),
                                item.namespaces,
                            ));
                            if next_ancestors.len() > MAX_EXTERNAL_HOPS {
                                return Err(format!(
                                    "too many external re-export hops for item '{display_path}'"
                                ));
                            }
                            for ext in outcome.external {
                                if next_ancestors.iter().any(
                                    |(prev_unit, prev_start, prev_path, prev_ns)| {
                                        *prev_unit == ext.unit
                                            && prev_start.is_none()
                                            && *prev_path == ext.path
                                            && (prev_ns & ext.namespaces) != 0
                                    },
                                ) {
                                    return Err(format!(
                                        "cycle in external rustdoc re-exports for item '{display_path}'"
                                    ));
                                }
                                batch_external.push((
                                    item.query_index,
                                    None,
                                    ext,
                                    next_ancestors.clone(),
                                ));
                            }
                        }
                    }
                    if let Some(path) = missing_cached {
                        drop(lookup);
                        if !repaired {
                            repaired = true;
                            docs.regenerate(&crate_name)?;
                            continue;
                        }
                        return Err(format!(
                            "cached rustdoc HTML page {} is unavailable (missing from documentation cache after regeneration)",
                            path.display()
                        ));
                    }
                    break (
                        resolved_local,
                        pages,
                        batch_external,
                        batch_competitions,
                        batch_barrier_hits,
                        batch_barrier_done,
                        batch_verified_owners,
                        batch_deferred_misses,
                        batch_miss_units,
                    );
                };
                for import_index in batch_verified_owners {
                    import_verified_owner[import_index] = true;
                }
                for (import_index, deferred) in batch_deferred_misses {
                    let slot = &mut import_deferred_miss[import_index];
                    if matches!(slot, None | Some(DeferredLookupMiss::NonOwner(_))) {
                        *slot = Some(deferred);
                    }
                }
                for (import_index, query_index, provider_unit) in batch_miss_units {
                    let (_, _, dependency, direct_unit) = &group[query_index];
                    let context = dependency_context_label(dependency);
                    let list = &mut import_miss_contexts[import_index];
                    if !list.iter().any(|existing| {
                        existing.context == context
                            && existing.direct_unit == *direct_unit
                            && existing.provider_unit == provider_unit
                    }) {
                        list.push(ItemMissContext {
                            context,
                            direct_unit: direct_unit.clone(),
                            provider_unit,
                        });
                    }
                }
                for (barrier_id, hit_item) in batch_barrier_hits {
                    let resolved = &mut barriers[barrier_id].resolved;
                    if !resolved
                        .iter()
                        .any(|(u, existing)| *u == unit && *existing == hit_item)
                    {
                        resolved.push((unit.clone(), hit_item));
                    }
                }
                for (query_index, barrier_id, ext, next_ancestors) in batch_external {
                    if enqueue_pending(
                        &mut dispatched,
                        &mut pending,
                        query_index,
                        barrier_id,
                        ext.unit,
                        None,
                        ext.path,
                        ext.self_parent,
                        ext.namespaces,
                        next_ancestors,
                    ) && let Some(barrier_id) = barrier_id
                    {
                        barriers[barrier_id].in_flight += 1;
                    }
                }
                let mut completed_barriers = Vec::new();
                for (query_index, parent_barrier, competition, next_ancestors) in batch_competitions
                {
                    let mut initial_resolved = Vec::new();
                    for local in competition.local_prefix {
                        if !initial_resolved
                            .iter()
                            .any(|(u, existing)| *u == unit && *existing == local.item)
                        {
                            initial_resolved.push((unit.clone(), local.item));
                        }
                    }
                    let child_id = barriers.len();
                    barriers.push(PrefixBarrier {
                        query_index,
                        parent_barrier,
                        remaining_path: competition.remaining_path,
                        self_parent: competition.self_parent,
                        final_namespaces: competition.final_namespaces,
                        ancestors: next_ancestors.clone(),
                        resolved: initial_resolved,
                        in_flight: 0,
                        deferred_miss: None,
                    });
                    for ext in competition.external_prefixes {
                        if enqueue_pending(
                            &mut dispatched,
                            &mut pending,
                            query_index,
                            Some(child_id),
                            ext.unit,
                            None,
                            ext.path,
                            false,
                            1,
                            next_ancestors.clone(),
                        ) {
                            barriers[child_id].in_flight += 1;
                        }
                    }
                    if barriers[child_id].in_flight == 0 {
                        completed_barriers.push(child_id);
                    }
                }
                for (barrier_id, deferred) in batch_barrier_done {
                    if let Some(deferred) = deferred
                        && matches!(
                            barriers[barrier_id].deferred_miss,
                            None | Some(DeferredLookupMiss::NonOwner(_))
                        )
                    {
                        barriers[barrier_id].deferred_miss = Some(deferred);
                    }
                    barriers[barrier_id].in_flight -= 1;
                    if barriers[barrier_id].in_flight == 0 {
                        completed_barriers.push(barrier_id);
                    }
                }
                while let Some(barrier_id) = completed_barriers.pop() {
                    let query_index = barriers[barrier_id].query_index;
                    let parent_barrier = barriers[barrier_id].parent_barrier;
                    let resolved = std::mem::take(&mut barriers[barrier_id].resolved);
                    if resolved.len() > 1 {
                        return Err(format!(
                            "ambiguous rustdoc HTML matches for item '{}'; cannot establish one canonical definition",
                            group[query_index].1.full_path()
                        ));
                    }
                    if let Some((winner_unit, winner_item)) = resolved.into_iter().next() {
                        let remaining_path =
                            std::mem::take(&mut barriers[barrier_id].remaining_path);
                        let self_parent = barriers[barrier_id].self_parent;
                        let final_namespaces = barriers[barrier_id].final_namespaces;
                        let ancestors = std::mem::take(&mut barriers[barrier_id].ancestors);
                        let spawned = enqueue_pending(
                            &mut dispatched,
                            &mut pending,
                            query_index,
                            parent_barrier,
                            winner_unit,
                            Some(winner_item),
                            remaining_path,
                            self_parent,
                            final_namespaces,
                            ancestors,
                        );
                        if !spawned && let Some(parent_id) = parent_barrier {
                            barriers[parent_id].in_flight -= 1;
                            if barriers[parent_id].in_flight == 0 {
                                completed_barriers.push(parent_id);
                            }
                        }
                    } else if let Some(parent_id) = parent_barrier {
                        if let Some(deferred) = barriers[barrier_id].deferred_miss.take()
                            && matches!(
                                barriers[parent_id].deferred_miss,
                                None | Some(DeferredLookupMiss::NonOwner(_))
                            )
                        {
                            barriers[parent_id].deferred_miss = Some(deferred);
                        }
                        barriers[parent_id].in_flight -= 1;
                        if barriers[parent_id].in_flight == 0 {
                            completed_barriers.push(parent_id);
                        }
                    } else if let Some(deferred) = barriers[barrier_id].deferred_miss.take() {
                        let import_index = group[query_index].0;
                        let slot = &mut import_deferred_miss[import_index];
                        if matches!(slot, None | Some(DeferredLookupMiss::NonOwner(_))) {
                            *slot = Some(deferred);
                        }
                    } else {
                        let (import_index, _, dependency, direct_unit) = &group[query_index];
                        let context = dependency_context_label(dependency);
                        let list = &mut import_miss_contexts[*import_index];
                        if !list.iter().any(|existing| {
                            existing.context == context
                                && existing.direct_unit == *direct_unit
                                && existing.provider_unit == *direct_unit
                        }) {
                            list.push(ItemMissContext {
                                context,
                                direct_unit: direct_unit.clone(),
                                provider_unit: direct_unit.clone(),
                            });
                        }
                    }
                }
                if args.all_markdown {
                    docs.convert_all(&crate_name)?;
                }
                let mut markdown_contents =
                    docs.ensure_markdown_pages(&pages, &args.section_filter)?;
                if !repaired
                    && markdown_contents
                        .values()
                        .any(|page_md| page_md.missing_cached_asset.is_some())
                {
                    docs.regenerate(&crate_name)?;
                    if args.all_markdown {
                        docs.convert_all(&crate_name)?;
                    }
                    markdown_contents = docs.ensure_markdown_pages(&pages, &args.section_filter)?;
                }
                for (query_index, found) in resolved_local {
                    for matched in found {
                        let page_md = &markdown_contents[&matched.item.page];
                        results[query_index].push(ResolvedPage {
                            page: matched.item.page,
                            fragment: matched.item.fragment,
                            markdown: page_md.markdown.clone(),
                            content: page_md.content.clone(),
                            filtered: page_md.filtered,
                            included_sections: page_md.included_sections.clone(),
                            omitted_sections: page_md.omitted_sections.clone(),
                            matched_members: page_md.matched_members.clone(),
                            searched_sections: page_md.searched_sections.clone(),
                            incomplete_search: page_md.incomplete_search.clone(),
                            namespaces: matched.namespaces,
                            unit: unit.clone(),
                        });
                    }
                }
            }
        }
        let mut reports_for_group = Vec::with_capacity(group.len());
        for (query_index, (import_index, import, dependency, direct_unit)) in
            group.into_iter().enumerate()
        {
            let mut entries: Vec<ResolvedPage> = Vec::new();
            for entry in results[query_index].drain(..) {
                if let Some(existing) = entries.iter_mut().find(|item| {
                    item.unit == entry.unit
                        && item.page == entry.page
                        && item.fragment == entry.fragment
                }) {
                    existing.namespaces |= entry.namespaces;
                } else {
                    entries.push(entry);
                }
            }
            if entries.is_empty() {
                continue;
            }
            let mut seen_namespaces = 0u8;
            for entry in &entries {
                if seen_namespaces & entry.namespaces != 0 {
                    return Err(format!(
                        "ambiguous rustdoc HTML matches for item '{}'; cannot establish one canonical definition",
                        import.full_path()
                    ));
                }
                seen_namespaces |= entry.namespaces;
            }
            entries.sort_by(|left, right| {
                left.namespaces
                    .trailing_zeros()
                    .cmp(&right.namespaces.trailing_zeros())
                    .then_with(|| left.page.cmp(&right.page))
                    .then_with(|| left.fragment.cmp(&right.fragment))
            });
            import_matched[*import_index] = true;
            let direct_features = unit_feature_summary(&index, &feature_graph, direct_unit);
            if args.section_filter.has_members() {
                let context_label = dependency_context_label(dependency);
                let mut complete_entries = Vec::new();
                for entry in entries {
                    let missing = args
                        .section_filter
                        .members
                        .iter()
                        .filter(|member| {
                            let key = imports::identifier_key(member);
                            !entry
                                .matched_members
                                .iter()
                                .any(|found| found == key.as_ref())
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    if missing.is_empty() {
                        any_complete_member_owner = true;
                        complete_entries.push(entry);
                    } else {
                        let same_unit = entry.unit == *direct_unit;
                        let provider_features = if same_unit {
                            direct_features.clone()
                        } else {
                            unit_feature_summary(&index, &feature_graph, &entry.unit)
                        };
                        incomplete_member_matches.push(IncompleteMemberMatch {
                            context: context_label.clone(),
                            missing,
                            searched_sections: entry.searched_sections,
                            incomplete_search: entry.incomplete_search,
                            direct_features: direct_features.clone(),
                            provider_features,
                            same_unit,
                        });
                    }
                }
                entries = complete_entries;
                if entries.is_empty() {
                    continue;
                }
            }
            let mut rendered = Vec::with_capacity(entries.len());
            for entry in entries {
                let same_unit = entry.unit == *direct_unit;
                let resolved_package = (entry.unit.0 != dependency.package.id)
                    .then(|| index.package(&entry.unit.0))
                    .flatten();
                let provider_features = if same_unit {
                    direct_features.clone()
                } else {
                    unit_feature_summary(&index, &feature_graph, &entry.unit)
                };
                rendered.push(render_report(
                    root,
                    dependency,
                    resolved_package,
                    import,
                    &args.feature_selection,
                    &args.section_filter,
                    &ReportPage {
                        page: &entry.page,
                        markdown: &entry.markdown,
                        content: &entry.content,
                        filtered: entry.filtered,
                        included_sections: &entry.included_sections,
                        omitted_sections: &entry.omitted_sections,
                        matched_members: &entry.matched_members,
                        direct_features: direct_features.as_ref(),
                        provider_features: provider_features.as_ref(),
                        same_unit,
                    },
                )?);
            }
            reports_for_group.push(rendered.join("\n"));
        }
        reports.extend(reports_for_group);
    }
    for (import_index, import) in imports.iter().enumerate() {
        if !import_matched[import_index] {
            if let Some(deferred) = &import_deferred_miss[import_index] {
                return match deferred {
                    DeferredLookupMiss::NoMemberPage(message) => {
                        if !args.section_filter.has_members()
                            && let Some(hint) = member_owner_hint(import, &args)
                        {
                            Err(format!("{message}; {hint}"))
                        } else {
                            Err(message.clone())
                        }
                    }
                    DeferredLookupMiss::VariantOwner(message)
                    | DeferredLookupMiss::NonOwner(message) => Err(message.clone()),
                };
            }
            let message = format!("item '{}' not found in rustdoc HTML", import.full_path());
            if !args.section_filter.has_members()
                && import_verified_owner[import_index]
                && let Some(hint) = member_owner_hint(import, &args)
            {
                return Err(format!("{message}; {hint}"));
            }
            let miss_summaries = import_miss_contexts[import_index]
                .iter()
                .map(|miss| {
                    let same_unit = miss.direct_unit == miss.provider_unit;
                    let direct = unit_feature_summary(&index, &feature_graph, &miss.direct_unit);
                    let provider = if same_unit {
                        direct.clone()
                    } else {
                        unit_feature_summary(&index, &feature_graph, &miss.provider_unit)
                    };
                    ItemMissSummary {
                        context: miss.context.clone(),
                        direct_features: direct,
                        provider_features: provider,
                        same_unit,
                    }
                })
                .collect::<Vec<_>>();
            return Err(format_item_not_found_error(
                &import.full_path(),
                &miss_summaries,
            ));
        }
    }
    if args.section_filter.has_members() && !any_complete_member_owner {
        return Err(format_incomplete_members_error(
            &imports[0].full_path(),
            &incomplete_member_matches,
        ));
    }
    for glob in &parsed.skipped_globs {
        eprintln!("excra: note: skipped glob import '{glob}' (glob imports are not expanded)");
    }
    write_output(&reports)
}

fn write_output(reports: &[String]) -> Result<(), String> {
    let mut stdout = BufWriter::new(io::stdout().lock());
    let write = (|| -> io::Result<()> {
        for (index, report) in reports.iter().enumerate() {
            if index > 0 {
                stdout.write_all(b"\n")?;
            }
            stdout.write_all(report.as_bytes())?;
        }
        stdout.write_all(b"\n")?;
        stdout.flush()
    })();
    stdout_result(write)
}

fn stdout_result(write: io::Result<()>) -> Result<(), String> {
    match write {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(format!("cannot write to stdout: {error}")),
    }
}

fn package_features(package: &Package, selection: &FeatureSelection) -> FeatureSelection {
    // Cargo metadata otherwise enables defaults on every workspace member.
    let mut features = selection
        .features
        .iter()
        .map(|feature| {
            if feature.contains('/') {
                feature.clone()
            } else {
                format!("{}/{feature}", package.name)
            }
        })
        .collect::<Vec<_>>();
    if selection.all_features {
        features.extend(
            package
                .features
                .keys()
                .map(|name| format!("{}/{name}", package.name)),
        );
    } else if !selection.no_default_features && package.features.contains_key("default") {
        features.push(format!("{}/default", package.name));
    }
    FeatureSelection {
        features,
        no_default_features: true,
        all_features: false,
    }
}

fn metadata_for(
    manifest: &Path,
    invocation_manifest: &Path,
    target: Option<&str>,
    features: &FeatureSelection,
    no_dependencies: bool,
) -> Result<Metadata, String> {
    let mut command = MetadataCommand::new();
    command.cargo_path("cargo");
    command.manifest_path(manifest);
    command.current_dir(invocation_manifest.parent().expect("manifest has a parent"));
    if no_dependencies {
        command.no_deps();
    }
    let mut options = vec!["--locked".to_string()];
    if let Some(target) = target {
        options.extend(["--filter-platform".into(), target.into()]);
    }
    options.extend(features.cargo_args());
    command.other_options(options);
    command
        .exec()
        .map_err(|error| cargo_failure("failed to read Cargo metadata", &error.to_string()))
}

pub(crate) fn cargo_failure(context: &str, error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    let hint = if lower.contains("lock file")
        && (lower.contains("needs to be updated")
            || lower.contains("needs to be generated")
            || lower.contains("--locked"))
    {
        "; Cargo.lock is missing or stale; run `cargo check` or `cargo build`, then retry"
    } else {
        ""
    };
    format!("{context}: {error}{hint}")
}

const MAX_ACTIVE_FEATURES_DISPLAY: usize = 24;
const MAX_INACTIVE_CANDIDATES_DISPLAY: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnitFeatureSummary {
    package_name: String,
    package_version: String,
    host: bool,
    active: Vec<String>,
    inactive_candidates: Vec<String>,
    inactive_omitted: usize,
}

fn dependency_context_label(dependency: &ResolvedDependency<'_>) -> String {
    dependency
        .contexts
        .iter()
        .map(|context| context.label())
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_internal_feature(name: &str) -> bool {
    name.starts_with('_') || name == "rustc-dep-of-std"
}

fn build_unit_feature_summary<'a>(
    package_name: &str,
    package_version: &str,
    host: bool,
    raw_active: &[String],
    declared: impl IntoIterator<Item = &'a str>,
) -> UnitFeatureSummary {
    let mut active = raw_active.to_vec();
    active.sort();
    active.dedup();
    let active_set: HashSet<&str> = active.iter().map(String::as_str).collect();
    let mut public_inactive = Vec::new();
    let mut internal_inactive = Vec::new();
    for feature in declared {
        if active_set.contains(feature) {
            continue;
        }
        if is_internal_feature(feature) {
            internal_inactive.push(feature.to_string());
        } else {
            public_inactive.push(feature.to_string());
        }
    }
    public_inactive.sort();
    public_inactive.dedup();
    internal_inactive.sort();
    internal_inactive.dedup();
    public_inactive.extend(internal_inactive);
    let total_inactive = public_inactive.len();
    let inactive_omitted = total_inactive.saturating_sub(MAX_INACTIVE_CANDIDATES_DISPLAY);
    public_inactive.truncate(MAX_INACTIVE_CANDIDATES_DISPLAY);
    UnitFeatureSummary {
        package_name: package_name.to_string(),
        package_version: package_version.to_string(),
        host,
        active,
        inactive_candidates: public_inactive,
        inactive_omitted,
    }
}

fn unit_feature_summary(
    index: &MetadataIndex<'_>,
    feature_graph: &cargo_graph::FeatureGraph,
    unit: &cargo_graph::UnitKey,
) -> Option<UnitFeatureSummary> {
    let package = index.package(&unit.0)?;
    let active = feature_graph.unit_features(unit)?;
    Some(build_unit_feature_summary(
        package.name.as_str(),
        &package.version.to_string(),
        unit.1,
        active,
        package.features.keys().map(String::as_str),
    ))
}

fn format_feature_list(features: &[String], cap: usize, extra_omitted: usize) -> String {
    if features.is_empty() {
        return "(none)".to_string();
    }
    let shown = features.len().min(cap);
    let omitted = features.len().saturating_sub(cap) + extra_omitted;
    let mut out = features[..shown].join(", ");
    if omitted > 0 {
        out.push_str(&format!(" (+{omitted} more)"));
    }
    out
}

fn format_single_unit_miss(prefix: &str, unit: &UnitFeatureSummary, show_host: bool) -> String {
    let host_suffix = if show_host {
        if unit.host { " (host)" } else { " (target)" }
    } else {
        ""
    };
    let active = format_feature_list(&unit.active, MAX_ACTIVE_FEATURES_DISPLAY, 0);
    if unit.inactive_candidates.is_empty() {
        format!(
            "{prefix}{} {}{host_suffix} active features: {active}",
            unit.package_name, unit.package_version
        )
    } else {
        let inactive = format_feature_list(
            &unit.inactive_candidates,
            MAX_INACTIVE_CANDIDATES_DISPLAY,
            unit.inactive_omitted,
        );
        format!(
            "{prefix}{} {}{host_suffix} active features: {active}; inactive feature candidates: {inactive}",
            unit.package_name, unit.package_version
        )
    }
}

fn format_unit_miss_features(
    direct: Option<&UnitFeatureSummary>,
    provider: Option<&UnitFeatureSummary>,
    same_unit: bool,
) -> Option<String> {
    if same_unit {
        return direct
            .or(provider)
            .map(|unit| format_single_unit_miss("", unit, false));
    }
    let show_host = direct.zip(provider).is_some_and(|(d, p)| d.host != p.host);
    let mut parts = Vec::new();
    if let Some(provider) = provider {
        parts.push(format_single_unit_miss("provider ", provider, show_host));
    }
    if let Some(direct) = direct {
        parts.push(format_single_unit_miss(
            "direct dependency ",
            direct,
            show_host,
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

struct ReportPage<'a> {
    page: &'a Path,
    markdown: &'a Path,
    content: &'a str,
    filtered: bool,
    included_sections: &'a [Section],
    omitted_sections: &'a [Section],
    matched_members: &'a [String],
    direct_features: Option<&'a UnitFeatureSummary>,
    provider_features: Option<&'a UnitFeatureSummary>,
    same_unit: bool,
}

struct IncompleteMemberMatch {
    context: String,
    missing: Vec<String>,
    searched_sections: Vec<Section>,
    incomplete_search: Option<String>,
    direct_features: Option<UnitFeatureSummary>,
    provider_features: Option<UnitFeatureSummary>,
    same_unit: bool,
}

struct ItemMissContext {
    context: String,
    direct_unit: cargo_graph::UnitKey,
    provider_unit: cargo_graph::UnitKey,
}

struct ItemMissSummary {
    context: String,
    direct_features: Option<UnitFeatureSummary>,
    provider_features: Option<UnitFeatureSummary>,
    same_unit: bool,
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':' | b',' | b'+')
        })
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn member_owner_hint(import: &imports::ImportPath, args: &cli::Args) -> Option<String> {
    if import.self_parent || import.segments.is_empty() {
        return None;
    }
    let member = import.item.as_deref()?;
    let owner = format!("{}::{}", import.crate_name, import.segments.join("::"));
    let mut command = format!("excra '{owner}' --member {}", shell_quote(member));
    if args.root != Path::new(".") {
        command.push_str(" --root ");
        command.push_str(&shell_quote(&args.root.to_string_lossy()));
    }
    if let Some(package) = &args.package {
        command.push_str(" --package ");
        command.push_str(&shell_quote(package));
    }
    if let Some(target) = &args.target {
        command.push_str(" --target ");
        command.push_str(&shell_quote(target));
    }
    if let Some(consumer) = &args.consumer {
        command.push_str(match consumer {
            Consumer::Library => " --consumer lib",
            Consumer::Binary => " --consumer bin",
        });
    }
    if !args.feature_selection.features.is_empty() {
        command.push_str(" --features ");
        command.push_str(&shell_quote(&args.feature_selection.features.join(",")));
    }
    if args.feature_selection.all_features {
        command.push_str(" --all-features");
    }
    if args.feature_selection.no_default_features {
        command.push_str(" --no-default-features");
    }
    if args.include_dev {
        command.push_str(" --include-dev");
    }
    if args.include_build {
        command.push_str(" --include-build");
    }
    if args.section_filter.signatures_only {
        command.push_str(" --signatures-only");
    }
    Some(format!("for a method on '{owner}', try: {command}"))
}

fn format_searched_scope(searched_sections: &[Section]) -> String {
    if searched_sections.is_empty() {
        "no inherent or trait method sections on this page".to_string()
    } else {
        let sections = searched_sections
            .iter()
            .map(|section| section.canonical_name())
            .collect::<Vec<_>>()
            .join(", ");
        format!("searched: {sections}")
    }
}

fn format_item_not_found_error(path: &str, misses: &[ItemMissSummary]) -> String {
    let base = format!("item '{path}' not found in rustdoc HTML");
    if misses.is_empty() {
        return base;
    }
    if let [single] = misses {
        return match format_unit_miss_features(
            single.direct_features.as_ref(),
            single.provider_features.as_ref(),
            single.same_unit,
        ) {
            Some(features) => format!("{base} ({features})"),
            None => base,
        };
    }
    let details = misses
        .iter()
        .filter_map(|entry| {
            format_unit_miss_features(
                entry.direct_features.as_ref(),
                entry.provider_features.as_ref(),
                entry.same_unit,
            )
            .map(|features| format!("{}: {features}", entry.context))
        })
        .collect::<Vec<_>>();
    if details.is_empty() {
        base
    } else {
        format!("{base} ({})", details.join("; "))
    }
}

fn format_missing_members_error(
    owner: &str,
    missing: &[&str],
    searched_sections: &[Section],
    incomplete_search: Option<&str>,
    feature_context: Option<&str>,
) -> String {
    let subject = if missing.len() == 1 {
        format!("member '{}'", missing[0])
    } else {
        let list = missing
            .iter()
            .map(|member| format!("'{member}'"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("members {list}")
    };
    let mut clauses = vec![format_searched_scope(searched_sections)];
    if let Some(note) = incomplete_search {
        clauses.push(note.to_string());
    }
    clauses.push("trait impls, deref targets, and extension traits are not searched".to_string());
    if let Some(features) = feature_context {
        clauses.push(features.to_string());
    }
    format!("{subject} not found on '{owner}' ({})", clauses.join("; "))
}

fn format_incomplete_members_error(owner: &str, matches: &[IncompleteMemberMatch]) -> String {
    if let [single] = matches {
        let missing = single
            .missing
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let features = format_unit_miss_features(
            single.direct_features.as_ref(),
            single.provider_features.as_ref(),
            single.same_unit,
        );
        return format_missing_members_error(
            owner,
            &missing,
            &single.searched_sections,
            single.incomplete_search.as_deref(),
            features.as_deref(),
        );
    }
    let details = matches
        .iter()
        .map(|entry| {
            let missing = entry
                .missing
                .iter()
                .map(|member| format!("'{member}'"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut clauses = vec![format_searched_scope(&entry.searched_sections)];
            if let Some(note) = &entry.incomplete_search {
                clauses.push(note.clone());
            }
            if let Some(features) = format_unit_miss_features(
                entry.direct_features.as_ref(),
                entry.provider_features.as_ref(),
                entry.same_unit,
            ) {
                clauses.push(features);
            }
            format!(
                "{}: missing {missing} ({})",
                entry.context,
                clauses.join("; ")
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "requested members not all found on any single resolved owner of '{owner}' ({details}; trait impls, deref targets, and extension traits are not searched)"
    )
}

fn format_section_metadata(
    filter: &SectionFilter,
    included: &[Section],
    omitted: &[Section],
    matched_members: &[String],
) -> String {
    let mut out = String::new();
    if filter.has_members() {
        let matched = filter
            .members
            .iter()
            .filter(|member| {
                let key = imports::identifier_key(member);
                matched_members.iter().any(|found| found == key.as_ref())
            })
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !matched.is_empty() {
            out.push_str("members: ");
            out.push_str(&matched.join(", "));
            out.push('\n');
        }
    }
    if included.is_empty() {
        out.push_str("sections: (none matched)\n");
    } else {
        out.push_str("sections: ");
        for (index, section) in included.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            out.push_str(section.canonical_name());
        }
        out.push('\n');
    }
    if !omitted.is_empty() {
        out.push_str("omitted sections: ");
        for (index, section) in omitted.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            out.push_str(section.canonical_name());
        }
        out.push('\n');
    }
    if filter.signatures_only {
        out.push_str("detail: signatures-only\n");
    }
    out
}

fn render_report(
    root: &Package,
    dependency: &ResolvedDependency<'_>,
    resolved_package: Option<&Package>,
    import: &imports::ImportPath,
    features: &FeatureSelection,
    section_filter: &SectionFilter,
    doc: &ReportPage<'_>,
) -> Result<String, String> {
    if doc.content.trim().is_empty() {
        return Err(format!("empty Markdown in {}", doc.markdown.display()));
    }
    let contexts = dependency_context_label(dependency);
    let path = if import.self_parent {
        format!("{}::{{self}}", import.full_path())
    } else {
        import.full_path()
    };
    let host_differs = !doc.same_unit
        && doc
            .direct_features
            .zip(doc.provider_features)
            .is_some_and(|(direct, provider)| direct.host != provider.host);
    let reexported = resolved_package
        .map(|pkg| {
            let host_note = if host_differs {
                if doc.provider_features.is_some_and(|provider| provider.host) {
                    " (host)"
                } else {
                    " (target)"
                }
            } else {
                ""
            };
            format!(
                "re-exported from: {} {}{host_note}\n",
                pkg.name, pkg.version
            )
        })
        .unwrap_or_default();
    let mut dep_features = String::new();
    if let Some(direct) = doc.direct_features {
        dep_features.push_str("dependency features: ");
        dep_features.push_str(&format_feature_list(
            &direct.active,
            MAX_ACTIVE_FEATURES_DISPLAY,
            0,
        ));
        dep_features.push('\n');
    }
    if !doc.same_unit
        && let Some(provider) = doc.provider_features
    {
        let host_label = if host_differs {
            if provider.host {
                " (host)"
            } else {
                " (target)"
            }
        } else {
            ""
        };
        dep_features.push_str(&format!(
            "provider features{host_label}: {}\n",
            format_feature_list(&provider.active, MAX_ACTIVE_FEATURES_DISPLAY, 0)
        ));
    }
    let section_metadata = if doc.filtered {
        format_section_metadata(
            section_filter,
            doc.included_sections,
            doc.omitted_sections,
            doc.matched_members,
        )
    } else {
        String::new()
    };
    Ok(format!(
        "crate: {}\nversion: {}\n{reexported}package: {}\ndependency: {contexts}\nroot features: {}\n{dep_features}import: use {path};\nsource: {}\nmarkdown: {}\n{section_metadata}\n{}",
        dependency.target.name.replace('-', "_"),
        dependency.package.version,
        root.name,
        features.label(),
        doc.page.display(),
        doc.markdown.display(),
        doc.content,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        IncompleteMemberMatch, ItemMissSummary, MAX_ACTIVE_FEATURES_DISPLAY,
        MAX_INACTIVE_CANDIDATES_DISPLAY, build_unit_feature_summary, format_feature_list,
        format_incomplete_members_error, format_item_not_found_error, format_missing_members_error,
        format_section_metadata, format_unit_miss_features, member_owner_hint,
    };
    use crate::cli::{Args, Consumer, FeatureSelection};
    use crate::imports::parse_use_line;
    use crate::sections::{Section, SectionFilter};
    use std::path::PathBuf;

    fn default_args() -> Args {
        Args {
            root: PathBuf::from("."),
            use_line: String::new(),
            package: None,
            target: None,
            consumer: None,
            include_dev: false,
            include_build: false,
            all_markdown: false,
            section_filter: SectionFilter::default(),
            feature_selection: FeatureSelection::default(),
        }
    }

    #[test]
    fn formats_filtered_section_metadata() {
        let filter = SectionFilter {
            signatures_only: true,
            ..Default::default()
        };
        assert_eq!(
            format_section_metadata(
                &filter,
                &[Section::Declaration, Section::Implementations],
                &[Section::Doc, Section::BlanketImplementations],
                &[],
            ),
            "sections: declaration, implementations\nomitted sections: doc, blanket-implementations\ndetail: signatures-only\n"
        );
        assert_eq!(
            format_section_metadata(&SectionFilter::default(), &[], &[Section::Declaration], &[]),
            "sections: (none matched)\nomitted sections: declaration\n"
        );
        assert_eq!(
            format_section_metadata(&SectionFilter::default(), &[Section::Declaration], &[], &[]),
            "sections: declaration\n"
        );

        let mut member_filter = SectionFilter {
            signatures_only: true,
            ..Default::default()
        };
        member_filter.add_members(&["r#match".into(), "as_second".into()]);
        assert_eq!(
            format_section_metadata(
                &member_filter,
                &[Section::ProvidedMethods],
                &[],
                &["match".into()],
            ),
            "members: r#match\nsections: provided-methods\ndetail: signatures-only\n"
        );
    }

    #[test]
    fn formats_member_owner_hints_and_missing_member_errors() {
        let plain = default_args();
        assert_eq!(
            member_owner_hint(
                &parse_use_line("itertools::Itertools::intersperse").unwrap(),
                &plain,
            )
            .as_deref(),
            Some(
                "for a method on 'itertools::Itertools', try: excra 'itertools::Itertools' --member intersperse"
            )
        );
        assert_eq!(
            member_owner_hint(
                &parse_use_line("jiff::timestamp::Timestamp::from_second").unwrap(),
                &plain,
            )
            .as_deref(),
            Some(
                "for a method on 'jiff::timestamp::Timestamp', try: excra 'jiff::timestamp::Timestamp' --member from_second"
            )
        );
        let mut with_flags = default_args();
        with_flags.root = PathBuf::from("/tmp/my workspace");
        with_flags.package = Some("app".into());
        with_flags.target = Some("x86_64-unknown-linux-gnu".into());
        with_flags.consumer = Some(Consumer::Binary);
        with_flags.feature_selection = FeatureSelection {
            features: vec!["unicode-width/cjk".into()],
            all_features: false,
            no_default_features: true,
        };
        with_flags.include_dev = true;
        with_flags.include_build = true;
        with_flags.section_filter.signatures_only = true;
        with_flags
            .section_filter
            .add_include(&[Section::Implementations]);
        assert_eq!(
            member_owner_hint(
                &parse_use_line("pretty_assertions::StrComparison::new").unwrap(),
                &with_flags,
            )
            .as_deref(),
            Some(
                "for a method on 'pretty_assertions::StrComparison', try: excra 'pretty_assertions::StrComparison' --member new --root '/tmp/my workspace' --package app --target x86_64-unknown-linux-gnu --consumer bin --features unicode-width/cjk --no-default-features --include-dev --include-build --signatures-only"
            )
        );
        assert_eq!(
            member_owner_hint(&parse_use_line("itertools::Itertools").unwrap(), &plain),
            None
        );
        assert_eq!(
            member_owner_hint(
                &parse_use_line("use itertools::Itertools::self;").unwrap(),
                &plain,
            ),
            None
        );

        assert_eq!(
            format_missing_members_error(
                "unicode_width::UnicodeWidthChar",
                &["width_cjk"],
                &[Section::RequiredMethods],
                None,
                None,
            ),
            "member 'width_cjk' not found on 'unicode_width::UnicodeWidthChar' (searched: required-methods; trait impls, deref targets, and extension traits are not searched)"
        );
        assert_eq!(
            format_missing_members_error(
                "jiff::Timestamp",
                &["foo", "bar"],
                &[Section::Implementations],
                None,
                None,
            ),
            "members 'foo', 'bar' not found on 'jiff::Timestamp' (searched: implementations; trait impls, deref targets, and extension traits are not searched)"
        );
        assert_eq!(
            format_missing_members_error("probe::Empty", &["foo"], &[], None, None),
            "member 'foo' not found on 'probe::Empty' (no inherent or trait method sections on this page; trait impls, deref targets, and extension traits are not searched)"
        );
        assert_eq!(
            format_incomplete_members_error(
                "api::Split",
                &[
                    IncompleteMemberMatch {
                        context: "normal".into(),
                        missing: vec!["close".into()],
                        searched_sections: vec![Section::Implementations],
                        incomplete_search: None,
                        direct_features: None,
                        provider_features: None,
                        same_unit: true,
                    },
                    IncompleteMemberMatch {
                        context: "build".into(),
                        missing: vec!["open".into()],
                        searched_sections: vec![Section::RequiredMethods],
                        incomplete_search: None,
                        direct_features: None,
                        provider_features: None,
                        same_unit: true,
                    },
                ],
            ),
            "requested members not all found on any single resolved owner of 'api::Split' (normal: missing 'close' (searched: implementations); build: missing 'open' (searched: required-methods); trait impls, deref targets, and extension traits are not searched)"
        );
    }

    #[test]
    fn formats_unit_feature_summaries_and_miss_diagnostics() {
        // Inactive candidates demote `_`-prefixed and `rustc-dep-of-std` behind public features and cap at 12.
        let mut declared: Vec<String> = (0..13).map(|i| format!("feat_{i:02}")).collect();
        declared.extend([
            "_internal".into(),
            "__bench".into(),
            "rustc-dep-of-std".into(),
            "active_b".into(),
            "active_a".into(),
        ]);
        let summary = build_unit_feature_summary(
            "demo",
            "1.2.3",
            false,
            &["active_b".into(), "active_a".into(), "active_a".into()],
            declared.iter().map(String::as_str),
        );
        assert_eq!(summary.active, vec!["active_a", "active_b"]);
        assert_eq!(
            summary.inactive_candidates.len(),
            MAX_INACTIVE_CANDIDATES_DISPLAY
        );
        assert_eq!(summary.inactive_candidates[0], "feat_00");
        assert_eq!(summary.inactive_candidates[11], "feat_11");
        assert_eq!(summary.inactive_omitted, 4);
        assert_eq!(
            format_unit_miss_features(Some(&summary), Some(&summary), true).as_deref(),
            Some(
                "demo 1.2.3 active features: active_a, active_b; inactive feature candidates: feat_00, feat_01, feat_02, feat_03, feat_04, feat_05, feat_06, feat_07, feat_08, feat_09, feat_10, feat_11 (+4 more)"
            )
        );

        // Active feature display caps cleanly at MAX_ACTIVE_FEATURES_DISPLAY.
        let many_active: Vec<String> = (0..26).map(|i| format!("a{i:02}")).collect();
        assert!(
            format_feature_list(&many_active, MAX_ACTIVE_FEATURES_DISPLAY, 0)
                .ends_with("a23 (+2 more)")
        );
        assert_eq!(
            format_feature_list(&[], MAX_ACTIVE_FEATURES_DISPLAY, 0),
            "(none)"
        );

        // Zero inactive features omits candidate clause; internal features appear after public when space allows.
        let all_on = build_unit_feature_summary("small", "0.1.0", false, &["std".into()], ["std"]);
        assert_eq!(
            format_unit_miss_features(Some(&all_on), Some(&all_on), true).as_deref(),
            Some("small 0.1.0 active features: std")
        );
        let unicode_width = build_unit_feature_summary(
            "unicode-width",
            "0.2.3",
            false,
            &[],
            [
                "cjk",
                "core",
                "default",
                "no_std",
                "rustc-dep-of-std",
                "std",
            ],
        );
        assert_eq!(
            unicode_width.inactive_candidates,
            vec![
                "cjk",
                "core",
                "default",
                "no_std",
                "std",
                "rustc-dep-of-std"
            ]
        );

        // External re-export miss distinguishes provider from direct dependency (and host vs target).
        let direct = build_unit_feature_summary(
            "facade",
            "1.0.0",
            false,
            &["default".into()],
            ["default", "full"],
        );
        let provider = build_unit_feature_summary("inner", "0.2.0", true, &[], ["extra", "_priv"]);
        assert_eq!(
            format_unit_miss_features(Some(&direct), Some(&provider), false).as_deref(),
            Some(
                "provider inner 0.2.0 (host) active features: (none); inactive feature candidates: extra, _priv; direct dependency facade 1.0.0 (target) active features: default; inactive feature candidates: full"
            )
        );
        assert_eq!(
            format_incomplete_members_error(
                "facade::Widget",
                &[IncompleteMemberMatch {
                    context: "normal".into(),
                    missing: vec!["extra".into()],
                    searched_sections: vec![Section::Implementations],
                    incomplete_search: None,
                    direct_features: Some(direct.clone()),
                    provider_features: Some(provider.clone()),
                    same_unit: false,
                }],
            ),
            "member 'extra' not found on 'facade::Widget' (searched: implementations; trait impls, deref targets, and extension traits are not searched; provider inner 0.2.0 (host) active features: (none); inactive feature candidates: extra, _priv; direct dependency facade 1.0.0 (target) active features: default; inactive feature candidates: full)"
        );

        // Multi-context incomplete match includes per-context feature summaries.
        let target_unit = build_unit_feature_summary(
            "split",
            "0.1.0",
            false,
            &["client".into()],
            ["client", "server"],
        );
        let host_unit = build_unit_feature_summary(
            "split",
            "0.1.0",
            true,
            &["server".into()],
            ["client", "server"],
        );
        let multi_err = format_incomplete_members_error(
            "split::Api",
            &[
                IncompleteMemberMatch {
                    context: "normal".into(),
                    missing: vec!["serve".into()],
                    searched_sections: vec![Section::Implementations],
                    incomplete_search: None,
                    direct_features: Some(target_unit.clone()),
                    provider_features: Some(target_unit.clone()),
                    same_unit: true,
                },
                IncompleteMemberMatch {
                    context: "build".into(),
                    missing: vec!["connect".into()],
                    searched_sections: vec![Section::Implementations],
                    incomplete_search: None,
                    direct_features: Some(host_unit.clone()),
                    provider_features: Some(host_unit.clone()),
                    same_unit: true,
                },
            ],
        );
        assert!(
            multi_err.contains("normal: missing 'serve' (searched: implementations; split 0.1.0 active features: client; inactive feature candidates: server)"),
            "{multi_err}"
        );
        assert!(
            multi_err.contains("build: missing 'connect' (searched: implementations; split 0.1.0 active features: server; inactive feature candidates: client)"),
            "{multi_err}"
        );

        // Whole-item miss formatting: empty, single, and multi-context.
        assert_eq!(
            format_item_not_found_error("demo::Missing", &[]),
            "item 'demo::Missing' not found in rustdoc HTML"
        );
        assert_eq!(
            format_item_not_found_error(
                "demo::Missing",
                &[ItemMissSummary {
                    context: "normal".into(),
                    direct_features: None,
                    provider_features: None,
                    same_unit: true,
                }],
            ),
            "item 'demo::Missing' not found in rustdoc HTML"
        );
        assert_eq!(
            format_item_not_found_error(
                "split::ServerRequest",
                &[ItemMissSummary {
                    context: "normal".into(),
                    direct_features: Some(target_unit.clone()),
                    provider_features: Some(target_unit.clone()),
                    same_unit: true,
                }],
            ),
            "item 'split::ServerRequest' not found in rustdoc HTML (split 0.1.0 active features: client; inactive feature candidates: server)"
        );
        assert_eq!(
            format_item_not_found_error(
                "split::Missing",
                &[
                    ItemMissSummary {
                        context: "normal".into(),
                        direct_features: Some(target_unit),
                        provider_features: None,
                        same_unit: true,
                    },
                    ItemMissSummary {
                        context: "build".into(),
                        direct_features: Some(host_unit),
                        provider_features: None,
                        same_unit: true,
                    },
                ],
            ),
            "item 'split::Missing' not found in rustdoc HTML (normal: split 0.1.0 active features: client; inactive feature candidates: server; build: split 0.1.0 active features: server; inactive feature candidates: client)"
        );
        assert_eq!(
            format_item_not_found_error(
                "split::NoneInfo",
                &[
                    ItemMissSummary {
                        context: "normal".into(),
                        direct_features: None,
                        provider_features: None,
                        same_unit: true,
                    },
                    ItemMissSummary {
                        context: "build".into(),
                        direct_features: None,
                        provider_features: None,
                        same_unit: true,
                    },
                ],
            ),
            "item 'split::NoneInfo' not found in rustdoc HTML"
        );
    }
}
