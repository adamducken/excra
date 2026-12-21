mod cargo_graph;
mod cli;
mod compiler;
mod imports;
mod resolver;
mod rustdoc_html;
mod sections;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, PackageId};
use cli::{Consumer, FeatureSelection, ParsedCommand};
use resolver::{DependencyFilter, MetadataIndex, ResolvedDependency, package_spec, select_package};
use sections::{Section, SectionFilter};
use std::collections::HashMap;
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
                let rustc_version = cargo_graph::compiler_version_in(&manifest, &target_directory)?;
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
    struct ResolvedPage {
        page: PathBuf,
        markdown: PathBuf,
        content: String,
        filtered: bool,
        included_sections: Vec<Section>,
        omitted_sections: Vec<Section>,
        matched_members: Vec<String>,
        searched_sections: Vec<Section>,
        namespaces: u8,
        package_id: PackageId,
    }
    struct PendingLookup {
        query_index: usize,
        unit: cargo_graph::UnitKey,
        path: Vec<String>,
        self_parent: bool,
        namespaces: u8,
        ancestors: Vec<(cargo_graph::UnitKey, Vec<String>, u8)>,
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
        let mut dispatched: HashMap<(usize, cargo_graph::UnitKey, Vec<String>, bool), u8> =
            HashMap::new();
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
                (query_index, unit.clone(), path.clone(), import.self_parent),
                namespaces,
            );
            pending.push(PendingLookup {
                query_index,
                unit: unit.clone(),
                path,
                self_parent: import.self_parent,
                namespaces,
                ancestors: Vec::new(),
            });
        }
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
                    batch_verified_owners,
                    batch_deferred_misses,
                ) = loop {
                    let mut lookup = docs.lookup();
                    let mut resolved_local = Vec::with_capacity(batch.len());
                    let mut pages = Vec::with_capacity(batch.len());
                    let mut batch_external = Vec::new();
                    let mut batch_verified_owners = Vec::new();
                    let mut batch_deferred_misses = Vec::new();
                    let mut missing_cached = None;
                    for item in &batch {
                        let import_index = group[item.query_index].0;
                        let display_path = group[item.query_index].1.full_path();
                        let outcome = match lookup.find_target(
                            &crate_name,
                            &item.path,
                            item.self_parent,
                            item.namespaces,
                            &display_path,
                        ) {
                            Ok(outcome) => outcome,
                            Err(rustdoc_html::LookupError::MissingCachedPage(path)) => {
                                missing_cached = Some(path);
                                break;
                            }
                            Err(rustdoc_html::LookupError::NoMemberPage(message)) => {
                                batch_deferred_misses.push((
                                    import_index,
                                    DeferredLookupMiss::NoMemberPage(message),
                                ));
                                continue;
                            }
                            Err(rustdoc_html::LookupError::NonOwnerBinding(message)) => {
                                batch_deferred_misses
                                    .push((import_index, DeferredLookupMiss::NonOwner(message)));
                                continue;
                            }
                            Err(error) => return Err(error.to_string()),
                        };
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
                        for (page, _) in &outcome.pages {
                            pages.push(page.clone());
                        }
                        if !outcome.pages.is_empty() {
                            resolved_local.push((item.query_index, outcome.pages));
                        }
                        if !outcome.external.is_empty() {
                            let mut next_ancestors = item.ancestors.clone();
                            next_ancestors.push((unit.clone(), item.path.clone(), item.namespaces));
                            if next_ancestors.len() > MAX_EXTERNAL_HOPS {
                                return Err(format!(
                                    "too many external re-export hops for item '{display_path}'"
                                ));
                            }
                            for ext in outcome.external {
                                if next_ancestors
                                    .iter()
                                    .any(|(prev_unit, prev_path, prev_ns)| {
                                        *prev_unit == ext.unit
                                            && *prev_path == ext.path
                                            && (prev_ns & ext.namespaces) != 0
                                    })
                                {
                                    return Err(format!(
                                        "cycle in external rustdoc re-exports for item '{display_path}'"
                                    ));
                                }
                                batch_external.push((
                                    item.query_index,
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
                        batch_verified_owners,
                        batch_deferred_misses,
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
                for (query_index, ext, next_ancestors) in batch_external {
                    let key = (
                        query_index,
                        ext.unit.clone(),
                        ext.path.clone(),
                        ext.self_parent,
                    );
                    let seen_ns = dispatched.entry(key).or_insert(0);
                    let new_ns = ext.namespaces & !*seen_ns;
                    if new_ns != 0 {
                        *seen_ns |= new_ns;
                        if let Some(existing) = pending.iter_mut().find(|queued| {
                            queued.query_index == query_index
                                && queued.unit == ext.unit
                                && queued.path == ext.path
                                && queued.self_parent == ext.self_parent
                        }) {
                            existing.namespaces |= new_ns;
                        } else {
                            pending.push(PendingLookup {
                                query_index,
                                unit: ext.unit,
                                path: ext.path,
                                self_parent: ext.self_parent,
                                namespaces: new_ns,
                                ancestors: next_ancestors,
                            });
                        }
                    }
                }
                if args.all_markdown {
                    docs.convert_all(&crate_name)?;
                }
                let markdown_contents = docs.ensure_markdown_pages(&pages, &args.section_filter)?;
                for (query_index, found) in resolved_local {
                    for (page, namespaces) in found {
                        let page_md = &markdown_contents[&page];
                        results[query_index].push(ResolvedPage {
                            page,
                            markdown: page_md.markdown.clone(),
                            content: page_md.content.clone(),
                            filtered: page_md.filtered,
                            included_sections: page_md.included_sections.clone(),
                            omitted_sections: page_md.omitted_sections.clone(),
                            matched_members: page_md.matched_members.clone(),
                            searched_sections: page_md.searched_sections.clone(),
                            namespaces,
                            package_id: package.id.clone(),
                        });
                    }
                }
            }
        }
        let mut reports_for_group = Vec::with_capacity(group.len());
        for (query_index, (import_index, import, dependency, _)) in group.into_iter().enumerate() {
            let mut entries: Vec<ResolvedPage> = Vec::new();
            for entry in results[query_index].drain(..) {
                if let Some(existing) = entries.iter_mut().find(|item| item.page == entry.page) {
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
            });
            import_matched[*import_index] = true;
            if args.section_filter.has_members() {
                let context_label = dependency
                    .contexts
                    .iter()
                    .map(|context| context.label())
                    .collect::<Vec<_>>()
                    .join(", ");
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
                        incomplete_member_matches.push(IncompleteMemberMatch {
                            context: context_label.clone(),
                            missing,
                            searched_sections: entry.searched_sections,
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
                let resolved_package = (entry.package_id != dependency.package.id)
                    .then(|| index.package(&entry.package_id))
                    .flatten();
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
            return Err(message);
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

struct ReportPage<'a> {
    page: &'a Path,
    markdown: &'a Path,
    content: &'a str,
    filtered: bool,
    included_sections: &'a [Section],
    omitted_sections: &'a [Section],
    matched_members: &'a [String],
}

struct IncompleteMemberMatch {
    context: String,
    missing: Vec<String>,
    searched_sections: Vec<Section>,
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

fn format_missing_members_error(
    owner: &str,
    missing: &[&str],
    searched_sections: &[Section],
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
    let scope = format_searched_scope(searched_sections);
    format!(
        "{subject} not found on '{owner}' ({scope}; trait impls, deref targets, and extension traits are not searched)"
    )
}

fn format_incomplete_members_error(owner: &str, matches: &[IncompleteMemberMatch]) -> String {
    if let [single] = matches {
        let missing = single
            .missing
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        return format_missing_members_error(owner, &missing, &single.searched_sections);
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
            format!(
                "{}: missing {missing} ({})",
                entry.context,
                format_searched_scope(&entry.searched_sections)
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
    let contexts = dependency
        .contexts
        .iter()
        .map(|context| context.label())
        .collect::<Vec<_>>()
        .join(", ");
    let path = if import.self_parent {
        format!("{}::{{self}}", import.full_path())
    } else {
        import.full_path()
    };
    let reexported = resolved_package
        .map(|pkg| format!("re-exported from: {} {}\n", pkg.name, pkg.version))
        .unwrap_or_default();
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
        "crate: {}\nversion: {}\n{reexported}package: {}\ndependency: {contexts}\nroot features: {}\nimport: use {path};\nsource: {}\nmarkdown: {}\n{section_metadata}\n{}",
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
        IncompleteMemberMatch, format_incomplete_members_error, format_missing_members_error,
        format_section_metadata, member_owner_hint,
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
            ),
            "member 'width_cjk' not found on 'unicode_width::UnicodeWidthChar' (searched: required-methods; trait impls, deref targets, and extension traits are not searched)"
        );
        assert_eq!(
            format_missing_members_error(
                "jiff::Timestamp",
                &["foo", "bar"],
                &[Section::Implementations],
            ),
            "members 'foo', 'bar' not found on 'jiff::Timestamp' (searched: implementations; trait impls, deref targets, and extension traits are not searched)"
        );
        assert_eq!(
            format_missing_members_error("probe::Empty", &["foo"], &[]),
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
                    },
                    IncompleteMemberMatch {
                        context: "build".into(),
                        missing: vec!["open".into()],
                        searched_sections: vec![Section::RequiredMethods],
                    },
                ],
            ),
            "requested members not all found on any single resolved owner of 'api::Split' (normal: missing 'close' (searched: implementations); build: missing 'open' (searched: required-methods); trait impls, deref targets, and extension traits are not searched)"
        );
    }
}
