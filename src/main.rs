mod cargo_graph;
mod cli;
mod compiler;
mod imports;
mod resolver;
mod rustdoc_html;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, PackageId};
use cli::{Consumer, FeatureSelection, ParsedCommand};
use resolver::{DependencyFilter, MetadataIndex, ResolvedDependency, package_spec, select_package};
use std::collections::HashSet;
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
        ParsedCommand::Run(args) => args,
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
    for import in &imports {
        let crate_key = imports::identifier_key(&import.crate_name);
        if resolver::is_rust_library_crate(crate_key.as_ref())
            && !selected.dependencies.iter().any(|dep| {
                let alias = dep.rename.as_deref().unwrap_or(&dep.name).replace('-', "_");
                imports::identifier_key(&alias) == crate_key
            })
        {
            return Err(format!(
                "{crate_key} is part of the Rust standard library; use https://doc.rust-lang.org/{crate_key}/"
            ));
        }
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
        let raw_tree = raw_tree?;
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
        target: args.target,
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
    for import in &imports {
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
            queries.extend(by_unit.into_iter().map(|(unit, dep)| (import, dep, unit)));
        }
    }
    struct ResolvedPage {
        page: PathBuf,
        markdown: PathBuf,
        content: String,
        namespaces: u8,
        package_id: PackageId,
    }
    struct PendingLookup {
        query_index: usize,
        unit: cargo_graph::UnitKey,
        path: Vec<String>,
        self_parent: bool,
        ancestors: Vec<(cargo_graph::UnitKey, Vec<String>)>,
    }

    const MAX_EXTERNAL_HOPS: usize = 16;

    let mut reports = Vec::new();
    for build in [false, true] {
        let group = queries
            .iter()
            .filter(|(_, dep, _)| (dep.contexts[0].kind == DependencyKind::Build) == build)
            .collect::<Vec<_>>();
        if group.is_empty() {
            continue;
        }
        let mut results: Vec<Vec<ResolvedPage>> = (0..group.len()).map(|_| Vec::new()).collect();
        let mut pending = Vec::with_capacity(group.len());
        let mut dispatched = HashSet::new();
        for (query_index, (import, _, unit)) in group.iter().enumerate() {
            let path = import
                .segments
                .iter()
                .cloned()
                .chain(import.item.iter().cloned())
                .collect::<Vec<_>>();
            dispatched.insert((query_index, unit.clone(), path.clone(), import.self_parent));
            pending.push(PendingLookup {
                query_index,
                unit: unit.clone(),
                path,
                self_parent: import.self_parent,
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
                let docs = rustdoc_html::generate(
                    &session,
                    &metadata,
                    &index,
                    package,
                    target_lib,
                    &feature_graph,
                    host_context,
                )?;
                // Keep only one crate lock at a time, through every page conversion and read.
                if args.all_markdown {
                    docs.convert_all(&crate_name)?;
                }
                let mut lookup = docs.lookup();
                let mut resolved_local = Vec::with_capacity(batch.len());
                let mut pages = Vec::with_capacity(batch.len());
                for item in batch {
                    let display_path = group[item.query_index].0.full_path();
                    let outcome = lookup.find_target(
                        &crate_name,
                        &item.path,
                        item.self_parent,
                        &display_path,
                    )?;
                    for (page, _) in &outcome.pages {
                        pages.push(page.clone());
                    }
                    if !outcome.pages.is_empty() {
                        resolved_local.push((item.query_index, outcome.pages));
                    }
                    if !outcome.external.is_empty() {
                        let mut next_ancestors = item.ancestors;
                        next_ancestors.push((unit.clone(), item.path));
                        if next_ancestors.len() > MAX_EXTERNAL_HOPS {
                            return Err(format!(
                                "too many external re-export hops for item '{display_path}'"
                            ));
                        }
                        for ext in outcome.external {
                            if next_ancestors.iter().any(|(prev_unit, prev_path)| {
                                *prev_unit == ext.unit && *prev_path == ext.path
                            }) {
                                return Err(format!(
                                    "cycle in external rustdoc re-exports for item '{display_path}'"
                                ));
                            }
                            if dispatched.insert((
                                item.query_index,
                                ext.unit.clone(),
                                ext.path.clone(),
                                ext.self_parent,
                            )) {
                                pending.push(PendingLookup {
                                    query_index: item.query_index,
                                    unit: ext.unit,
                                    path: ext.path,
                                    self_parent: ext.self_parent,
                                    ancestors: next_ancestors.clone(),
                                });
                            }
                        }
                    }
                }
                let markdown_contents = docs.ensure_markdown_pages(&pages)?;
                for (query_index, found) in resolved_local {
                    for (page, namespaces) in found {
                        let (markdown, content) = &markdown_contents[&page];
                        results[query_index].push(ResolvedPage {
                            page,
                            markdown: markdown.clone(),
                            content: content.clone(),
                            namespaces,
                            package_id: package.id.clone(),
                        });
                    }
                }
            }
        }
        let mut reports_for_group = Vec::with_capacity(group.len());
        for (query_index, (import, dependency, _)) in group.into_iter().enumerate() {
            let mut entries: Vec<ResolvedPage> = Vec::new();
            for entry in results[query_index].drain(..) {
                if let Some(existing) = entries.iter_mut().find(|item| item.page == entry.page) {
                    existing.namespaces |= entry.namespaces;
                } else {
                    entries.push(entry);
                }
            }
            if entries.is_empty() {
                return Err(format!(
                    "item '{}' not found in rustdoc HTML",
                    import.full_path()
                ));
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
            let mut rendered = Vec::with_capacity(entries.len());
            for entry in entries {
                let resolved_package = (entry.package_id != dependency.package.id)
                    .then(|| index.package(&entry.package_id))
                    .flatten();
                let content = if args.no_blanket {
                    strip_blanket_implementations(&entry.content)
                } else {
                    std::borrow::Cow::Borrowed(entry.content.as_str())
                };
                rendered.push(render_report(
                    root,
                    dependency,
                    resolved_package,
                    import,
                    &args.feature_selection,
                    &ReportPage {
                        page: &entry.page,
                        markdown: &entry.markdown,
                        content: &content,
                    },
                )?);
            }
            reports_for_group.push(rendered.join("\n"));
        }
        reports.extend(reports_for_group);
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
}

fn strip_blanket_implementations(markdown: &str) -> std::borrow::Cow<'_, str> {
    if !markdown.contains("## Blanket Implementations") {
        return std::borrow::Cow::Borrowed(markdown);
    }
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<(char, usize)> = None;
    let mut skipping = false;
    let mut stripped = false;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let leading = trimmed.trim_start_matches(' ');
        if let Some((ch, len)) = fence {
            if leading.bytes().all(|b| b == ch as u8) && leading.len() >= len {
                fence = None;
            }
            if !skipping {
                out.push_str(line);
            }
            continue;
        }
        if let Some(first) = leading.chars().next()
            && matches!(first, '`' | '~')
        {
            let run = leading.chars().take_while(|&c| c == first).count();
            if run >= 3 {
                fence = Some((first, run));
                if !skipping {
                    out.push_str(line);
                }
                continue;
            }
        }
        if skipping {
            if trimmed.starts_with("## ") {
                skipping = false;
                out.push_str(line);
            }
            continue;
        }
        if trimmed == "## Blanket Implementations" {
            skipping = true;
            stripped = true;
            continue;
        }
        out.push_str(line);
    }
    if !stripped {
        return std::borrow::Cow::Borrowed(markdown);
    }
    let trimmed_end = out.trim_end();
    if trimmed_end.len() < out.len() {
        out.truncate(trimmed_end.len());
        out.push('\n');
    }
    std::borrow::Cow::Owned(out)
}

fn render_report(
    root: &Package,
    dependency: &ResolvedDependency<'_>,
    resolved_package: Option<&Package>,
    import: &imports::ImportPath,
    features: &FeatureSelection,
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
    Ok(format!(
        "crate: {}\nversion: {}\n{reexported}package: {}\ndependency: {contexts}\nroot features: {}\nimport: use {path};\nsource: {}\nmarkdown: {}\n\n{}",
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
    use super::strip_blanket_implementations;

    #[test]
    fn strip_blanket_implementations_respects_fences_and_following_sections() {
        let plain = "# Struct Foo\n\n## Fields\n\n`x: u8`\n";
        assert_eq!(strip_blanket_implementations(plain), plain);

        let in_fence = "# Struct Foo\n\n```markdown\n## Blanket Implementations\nkeep\n```\n\n~~~text\n## Blanket Implementations\nkeep2\n~~~\n";
        assert_eq!(strip_blanket_implementations(in_fence), in_fence);

        let with_blanket = "# Struct Foo\n\n## Auto Trait Implementations\n\n### `impl Send for Foo`\n\n## Blanket Implementations\n\n### `impl<T> Any for T`\n\n```rust\n## Not A Heading\n```\n\n## Custom Tail\n\nTail text.\n";
        assert_eq!(
            strip_blanket_implementations(with_blanket),
            "# Struct Foo\n\n## Auto Trait Implementations\n\n### `impl Send for Foo`\n\n## Custom Tail\n\nTail text.\n"
        );

        let at_eof = "# Struct Foo\n\n## Blanket Implementations\n\n### `impl<T> Any for T`\n";
        assert_eq!(strip_blanket_implementations(at_eof), "# Struct Foo\n");
    }
}
