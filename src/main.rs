mod cargo_graph;
mod cli;
mod compiler;
mod imports;
mod resolver;
mod rustdoc_html;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package};
use cli::{Consumer, FeatureSelection, ParsedCommand};
use resolver::{DependencyFilter, ResolvedDependency, select_package};
use std::collections::HashMap;
use std::io::{self, Write};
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
        ParsedCommand::Help => return write_output(&cli::usage()),
    };
    let imports = imports::parse_use_lines(&args.use_line)?;
    let requested_manifest = args.root.join("Cargo.toml");
    let manifest = requested_manifest
        .canonicalize()
        .map_err(|error| format!("cannot read {}: {error}", requested_manifest.display()))?;
    let base = metadata_for(
        &manifest,
        &manifest,
        args.target.as_deref(),
        &FeatureSelection::default(),
        true,
    )?;
    let selected = select_package(&base, &manifest, args.package.as_deref())?;
    // Resolver 1 treats package/feature as a dependency feature. The
    // selected manifest already scopes unqualified features to this member.
    let metadata_features = if rustdoc_html::resolver_version(&base)? == "1" {
        args.feature_selection.clone()
    } else {
        package_features(selected, &args.feature_selection)
    };
    let metadata = metadata_for(
        selected.manifest_path.as_std_path(),
        &manifest,
        None,
        &metadata_features,
        false,
    )?;
    let root = select_package(&metadata, &manifest, args.package.as_deref())?;
    let proc_macro = root.targets.iter().any(|target| target.is_proc_macro());
    let has_binary = root.targets.iter().any(|target| target.is_bin());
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
    let target_platform = cargo_graph::platform(&manifest, &metadata, args.target.as_deref())?;
    let host_platform = cargo_graph::host_platform(&manifest, &metadata, args.target.as_deref())?;
    let feature_graph = cargo_graph::features(
        &manifest,
        &metadata,
        root,
        &args.feature_selection,
        args.target.as_deref(),
        args.include_dev,
    )?;
    let feature_graph = if args.consumer == Some(Consumer::Binary) {
        cargo_graph::binary_features(
            &manifest,
            &metadata,
            root,
            &metadata_features,
            args.target.as_deref(),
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
        &target_platform,
        &host_platform,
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
            let docs = rustdoc_html::generate(
                &manifest,
                &metadata,
                args.target.as_deref(),
                dependency,
                &feature_graph,
                host_context,
            )?;
            // Keep only one crate lock at a time, through every page read.
            let mut lookup = docs.lookup();
            let crate_name = dependency.target.name.replace('-', "_");
            for (index, (import, dependency, _)) in queries {
                let page = lookup.find_page(&crate_name, import)?;
                let markdown = page.with_extension("md");
                reports_for_group[index] = render_report(
                    root,
                    dependency,
                    import,
                    &args.feature_selection,
                    &page,
                    &markdown,
                )?;
            }
        }
        reports.extend(reports_for_group);
    }
    write_output(&reports.join("\n"))
}

fn write_output(output: &str) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    match writeln!(stdout, "{output}").and_then(|()| stdout.flush()) {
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
) -> Result<String, String> {
    let content = std::fs::read_to_string(markdown)
        .map_err(|error| format!("cannot read {}: {error}", markdown.display()))?;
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
