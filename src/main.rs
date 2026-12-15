mod cargo_graph;
mod cli;
mod compiler;
mod imports;
mod resolver;
mod rustdoc_html;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package};
use cli::{Consumer, FeatureSelection, ParsedCommand};
use resolver::{DependencyFilter, MetadataIndex, ResolvedDependency, package_spec, select_package};
use std::collections::HashMap;
use std::io::{self, BufWriter, Write};
use std::path::Path;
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
    };
    let imports = imports::parse_use_lines(&args.use_line)?;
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
    let resolver_version = rustdoc_html::resolver_version(&base)?;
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
    drop(base);

    let targeted = cargo_graph::targeted(args.target.as_deref(), &config);
    let default_context = compiler::Context::default();
    let tree_request = cargo_graph::TreeRequest {
        selection: &args.feature_selection,
        target: args.target.as_deref(),
        include_dev: args.include_dev,
        context: &default_context,
    };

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
            let target_platform = cargo_graph::platform_in(
                &manifest,
                &target_directory,
                args.target.as_deref(),
                &default_context,
            )?;
            let rustc_version = cargo_graph::compiler_version_in(&manifest, &target_directory)?;
            let host_platform = if targeted {
                cargo_graph::host_platform_in(&manifest, &target_directory, &rustc_version)?
            } else {
                target_platform.clone()
            };
            Ok((target_platform, rustc_version, host_platform))
        });
        (
            metadata_handle.join().expect("metadata thread panicked"),
            tree_handle.join().expect("cargo tree thread panicked"),
            probe_handle.join().expect("platform probe thread panicked"),
        )
    });
    let metadata = metadata?;
    let (target_platform, rustc_version, host_platform) = probes?;
    let root = select_package(&metadata, &manifest, args.package.as_deref())?;
    let index = MetadataIndex::new(&metadata);
    let feature_graph =
        cargo_graph::parse_features_output(&manifest, &metadata, root, &tree_request, &raw_tree?)?;

    let session = cargo_graph::CargoSession {
        manifest,
        target: args.target,
        config,
        resolver_version,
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
    let mut reports = Vec::new();
    for build in [false, true] {
        let group = queries
            .iter()
            .filter(|(_, dep, _)| (dep.contexts[0].kind == DependencyKind::Build) == build)
            .collect::<Vec<_>>();
        if group.is_empty() {
            continue;
        }
        let mut reports_for_group = vec![String::new(); group.len()];
        let mut by_unit = HashMap::new();
        for (index, query) in group.into_iter().enumerate() {
            by_unit
                .entry(query.2.clone())
                .or_insert_with(Vec::new)
                .push((index, query));
        }
        for (unit, queries) in by_unit {
            let (_, (_, dependency, _)) = queries[0];
            let host_context = unit.1;
            let crate_name = dependency.target.name.replace('-', "_");
            let docs = rustdoc_html::generate(
                &session,
                &metadata,
                &index,
                dependency,
                &feature_graph,
                host_context,
            )?;
            // Keep only one crate lock at a time, through every page conversion and read.
            if args.all_markdown {
                docs.convert_all(&crate_name)?;
            }
            let mut lookup = docs.lookup();
            let mut resolved_pages = Vec::with_capacity(queries.len());
            let mut pages = Vec::with_capacity(queries.len());
            for (query_index, (import, dependency, _)) in queries {
                let page = lookup.find_page(&crate_name, import)?;
                pages.push(page.clone());
                resolved_pages.push((query_index, import, dependency, page));
            }
            let markdown_contents = docs.ensure_markdown_pages(&pages)?;
            for (query_index, import, dependency, page) in resolved_pages {
                let (markdown, content) = &markdown_contents[&page];
                reports_for_group[query_index] = render_report(
                    root,
                    dependency,
                    import,
                    &args.feature_selection,
                    &page,
                    markdown,
                    content,
                )?;
            }
        }
        reports.extend(reports_for_group);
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

fn render_report(
    root: &Package,
    dependency: &ResolvedDependency<'_>,
    import: &imports::ImportPath,
    features: &FeatureSelection,
    page: &Path,
    markdown: &Path,
    content: &str,
) -> Result<String, String> {
    if content.trim().is_empty() {
        return Err(format!("empty Markdown in {}", markdown.display()));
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
    Ok(format!(
        "crate: {}\nversion: {}\npackage: {}\ndependency: {contexts}\nroot features: {}\nimport: use {path};\nsource: {}\nmarkdown: {}\n\n{content}",
        dependency.target.name.replace('-', "_"),
        dependency.package.version,
        root.name,
        features.label(),
        page.display(),
        markdown.display(),
    ))
}
