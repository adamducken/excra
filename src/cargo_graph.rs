use crate::cli::FeatureSelection;
use crate::compiler::Context;
use crate::resolver::package_spec;
use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, PackageId};
use cargo_platform::{Cfg, Platform};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) const LOCKFILE_PATH_ENV: &str = "CARGO_RESOLVER_LOCKFILE_PATH";

fn cargo_version(manifest: &Path) -> Result<((u64, u64), bool), String> {
    let output = Command::new("cargo")
        .current_dir(manifest.parent().expect("manifest has a parent"))
        .arg("--version")
        .output()
        .map_err(|error| format!("cannot run cargo --version: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cannot read Cargo version: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let version = String::from_utf8_lossy(&output.stdout);
    version
        .split_whitespace()
        .nth(1)
        .and_then(|version| {
            let mut parts = version.split('.');
            let release = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
            let nightly = version.ends_with("-nightly") || version.ends_with("-dev");
            Some((release, nightly))
        })
        .ok_or_else(|| format!("unexpected Cargo version: {version}"))
}

pub(crate) fn configured_lockfile(
    manifest: &Path,
    configuration: &[(PathBuf, String)],
) -> Result<Option<PathBuf>, String> {
    let from_env = std::env::var_os(LOCKFILE_PATH_ENV);
    let from_config = configuration.iter().rev().find_map(|(file, contents)| {
        let table = contents.parse::<toml::Table>().ok()?;
        let setting = table.get("resolver")?.get("lockfile-path")?.as_str()?;
        Some(file.parent()?.parent()?.join(setting))
    });
    if from_env.is_none() && from_config.is_none() || cargo_version(manifest)?.0 < (1, 97) {
        return Ok(None);
    }
    Ok(from_env
        .map(|setting| {
            manifest
                .parent()
                .expect("manifest has a parent")
                .join(setting)
        })
        .or(from_config))
}

pub(crate) struct TargetPlatform {
    pub(crate) name: String,
    pub(crate) cfg: Vec<Cfg>,
}

impl TargetPlatform {
    pub(crate) fn matches(&self, platform: Option<&Platform>) -> bool {
        platform.is_none_or(|platform| platform.matches(&self.name, &self.cfg))
    }
}

pub(crate) fn platform(
    manifest: &Path,
    metadata: &Metadata,
    target: Option<&str>,
) -> Result<TargetPlatform, String> {
    platform_with_context(manifest, metadata, target, &Context::default())
}

pub(crate) fn platform_with_context(
    manifest: &Path,
    metadata: &Metadata,
    target: Option<&str>,
    context: &Context,
) -> Result<TargetPlatform, String> {
    parse_platform(&probe(
        manifest,
        metadata,
        target,
        context,
        &["--print", "cfg", "--print", "target-libdir"],
    )?)
}

pub(crate) fn host_triple(manifest: &Path, metadata: &Metadata) -> Result<String, String> {
    reported_host(&compiler_version(manifest, metadata)?).map(str::to_string)
}

pub(crate) fn reported_host(version: &str) -> Result<&str, String> {
    version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or_else(|| "Cargo's compiler did not report a host target".into())
}

pub(crate) fn compiler_version(manifest: &Path, metadata: &Metadata) -> Result<String, String> {
    probe(manifest, metadata, None, &Context::default(), &["-vV"])
}

pub(crate) fn host_platform(
    manifest: &Path,
    metadata: &Metadata,
    target: Option<&str>,
) -> Result<TargetPlatform, String> {
    if !targeted(target, &cargo_configuration(manifest)?) {
        return platform(manifest, metadata, None);
    }
    let host = host_triple(manifest, metadata)?;
    parse_platform(&probe(
        manifest,
        metadata,
        Some(&host),
        &Context::without_target_flags(),
        &["--print", "cfg", "--print", "target-libdir"],
    )?)
}

pub(crate) fn targeted(target: Option<&str>, configuration: &[(PathBuf, String)]) -> bool {
    target.is_some()
        || std::env::var_os("CARGO_BUILD_TARGET").is_some()
        || configuration.iter().any(|(_, contents)| {
            contents
                .parse::<toml::Table>()
                .ok()
                .and_then(|config| config.get("build")?.get("target").cloned())
                .is_some_and(|target| match target {
                    toml::Value::Array(targets) => !targets.is_empty(),
                    _ => true,
                })
        })
}

fn probe(
    manifest: &Path,
    metadata: &Metadata,
    target: Option<&str>,
    context: &Context,
    rustc_args: &[&str],
) -> Result<String, String> {
    let directory = metadata.target_directory.join("excra");
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let probe = tempfile::TempDir::new_in(&directory).map_err(|error| error.to_string())?;
    fs::write(
        probe.path().join("Cargo.toml"),
        "[package]\nname = \"excra-platform\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n",
    )
    .and_then(|()| fs::write(probe.path().join("lib.rs"), ""))
    .map_err(|error| format!("cannot prepare Cargo platform probe: {error}"))?;
    // Cargo supplies the effective target, compiler, configuration, and flags.
    // --print does not compile the probe or any consuming application code.
    let mut command = Command::new("cargo");
    command
        .current_dir(manifest.parent().expect("manifest has a parent"))
        .args(["rustc", "--offline", "--lib", "--manifest-path"])
        .arg(probe.path().join("Cargo.toml"));
    isolate_artifacts(&mut command, directory.join("platform").as_std_path());
    if let Some(target) = target {
        command.args(["--target", target]);
    }
    context.apply(&mut command);
    command.env(LOCKFILE_PATH_ENV, probe.path().join("Cargo.lock"));
    let output = command
        .arg("--")
        .args(rustc_args)
        .output()
        .map_err(|error| format!("cannot read Cargo target configuration: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cannot read Cargo target configuration: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(crate) fn isolate_artifacts(command: &mut Command, directory: &Path) {
    // Cargo 1.91 and later can put intermediates outside --target-dir.
    command
        .arg("--target-dir")
        .arg(directory)
        .env("CARGO_BUILD_BUILD_DIR", directory);
}

pub(crate) fn cargo_configuration(manifest: &Path) -> Result<Vec<(PathBuf, String)>, String> {
    let manifest = std::path::absolute(manifest).map_err(|error| error.to_string())?;
    let invocation = manifest.parent().expect("manifest has a parent");
    let mut directories = invocation
        .ancestors()
        .map(|directory| directory.join(".cargo"))
        .collect::<Vec<_>>();
    if let Some(home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
    {
        // Every Cargo subprocess runs from this directory, including when
        // excra itself was invoked elsewhere with --root.
        directories.push(invocation.join(home));
    }
    let mut configuration = Vec::new();
    let mut active = HashSet::new();
    // Merge from the least specific directory; each file overrides includes.
    let paths = directories
        .into_iter()
        .rev()
        .map(|directory| {
            let legacy = directory.join("config");
            if legacy.is_file() {
                legacy
            } else {
                directory.join("config.toml")
            }
        })
        .collect::<Vec<_>>();
    for path in &paths {
        read_configuration(path, true, false, &mut active, &mut configuration)?;
    }
    let tables = configuration
        .iter()
        .filter_map(|(_, contents)| contents.parse::<toml::Table>().ok())
        .collect::<Vec<_>>();
    if tables.iter().any(|table| table.contains_key("include")) {
        let (version, nightly) = cargo_version(&manifest)?;
        let unstable = || {
            std::env::var("CARGO_UNSTABLE_CONFIG_INCLUDE")
                .ok()
                .and_then(|value| value.parse::<bool>().ok())
                .or_else(|| {
                    tables
                        .iter()
                        .rev()
                        .find_map(|table| table.get("unstable")?.get("config-include")?.as_bool())
                })
                .unwrap_or(false)
        };
        if version >= (1, 94) || nightly && unstable() {
            configuration.clear();
            for path in &paths {
                read_configuration(path, true, true, &mut active, &mut configuration)?;
            }
        }
    }
    Ok(configuration)
}

fn read_configuration(
    path: &Path,
    optional: bool,
    load_includes: bool,
    active: &mut HashSet<PathBuf>,
    configuration: &mut Vec<(PathBuf, String)>,
) -> Result<(), String> {
    // Keep the logical origin (including symlinks) for Cargo-relative paths;
    // canonicalization below is only for detecting recursive includes.
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if optional && error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let canonical = path.canonicalize().map_err(|error| error.to_string())?;
    if !active.insert(canonical.clone()) {
        return Err(format!(
            "recursive Cargo configuration include: {}",
            path.display()
        ));
    }
    let table = contents
        .parse::<toml::Table>()
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    if load_includes && let Some(includes) = table.get("include") {
        let entries = includes
            .as_array()
            .map_or_else(|| std::slice::from_ref(includes), Vec::as_slice);
        for include in entries {
            let name = include
                .as_str()
                .or_else(|| include.get("path").and_then(toml::Value::as_str))
                .ok_or_else(|| {
                    format!("invalid Cargo configuration include in {}", path.display())
                })?;
            let optional = include
                .get("optional")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            read_configuration(
                &path
                    .parent()
                    .expect("configuration has a parent")
                    .join(name),
                optional,
                true,
                active,
                configuration,
            )?;
        }
    }
    active.remove(&canonical);
    configuration.push((path, contents));
    Ok(())
}

pub(crate) type UnitKey = (PackageId, bool);

#[derive(Clone)]
pub(crate) struct Unit {
    pub(crate) package: PackageId,
    pub(crate) host: bool,
    pub(crate) features: Vec<String>,
    pub(crate) dependencies: Vec<(DependencyKind, UnitKey)>,
}

pub(crate) struct FeatureGraph {
    root: UnitKey,
    units: HashMap<UnitKey, Unit>,
    #[cfg(test)]
    output_rows: usize,
}

impl FeatureGraph {
    pub(crate) fn root_is_host(&self) -> bool {
        self.root.1
    }

    pub(crate) fn direct_dependency(
        &self,
        package: &PackageId,
        kind: DependencyKind,
    ) -> Option<UnitKey> {
        self.units[&self.root]
            .dependencies
            .iter()
            .find(|(edge_kind, (id, _))| *edge_kind == kind && id == package)
            .map(|(_, key)| key.clone())
    }

    pub(crate) fn closure(&self, key: UnitKey) -> Result<Vec<&Unit>, String> {
        let mut pending = vec![key];
        let mut visited = HashSet::new();
        let mut units = Vec::new();
        while let Some(key) = pending.pop() {
            if !visited.insert(key.clone()) {
                continue;
            }
            let unit = self
                .units
                .get(&key)
                .ok_or_else(|| format!("package {} missing from Cargo feature context", key.0))?;
            pending.extend(
                unit.dependencies
                    .iter()
                    .filter(|(kind, _)| *kind != DependencyKind::Development)
                    .map(|(_, key)| key.clone()),
            );
            units.push(unit);
        }
        units.sort_by(|left, right| {
            left.package
                .repr
                .cmp(&right.package.repr)
                .then(left.host.cmp(&right.host))
        });
        Ok(units)
    }
}

pub(crate) fn binary_features(
    manifest: &Path,
    metadata: &Metadata,
    root: &Package,
    selection: &FeatureSelection,
    target: Option<&str>,
    include_dev: bool,
    library: &FeatureGraph,
) -> Result<FeatureGraph, String> {
    // Cargo tree selects a proc-macro package's library even when that package
    // also has a binary. A regular synthetic root exposes the binary's edges.
    let workspace_path = metadata.workspace_root.join("Cargo.toml");
    let workspace = fs::read_to_string(&workspace_path)
        .map_err(|error| format!("cannot read {workspace_path}: {error}"))?
        .parse::<toml::Table>()
        .map_err(|error| format!("cannot parse {workspace_path}: {error}"))?;
    let mut synthetic = format!(
        "[package]\nname = 'excra-consumer'\nversion = '0.0.0'\nedition = '{}'\n[workspace]\nresolver = '{}'\n",
        root.edition, crate::rustdoc_html::resolver_version(metadata)?,
    )
    .parse::<toml::Table>()
    .expect("synthetic consumer manifest is valid");
    if let Some(version) = &root.rust_version {
        table_entry(&mut synthetic, "package").insert(
            "rust-version".into(),
            toml::Value::String(version.to_string()),
        );
    }
    for section in ["patch", "replace"] {
        if let Some(mut entries) = workspace.get(section).cloned() {
            let tables = entries
                .as_table_mut()
                .expect("Cargo already validated overrides");
            for (_, entry) in tables.iter_mut() {
                if section == "replace" {
                    absolutize_dependency_path(entry, metadata.workspace_root.as_std_path());
                } else {
                    for (_, dependency) in entry
                        .as_table_mut()
                        .expect("Cargo already validated patches")
                        .iter_mut()
                    {
                        absolutize_dependency_path(
                            dependency,
                            metadata.workspace_root.as_std_path(),
                        );
                    }
                }
            }
            synthetic.insert(section.into(), entries);
        }
    }
    let feature_table = root
        .features
        .iter()
        .map(|(name, values)| (name.clone(), feature_values(values)))
        .collect::<toml::Table>();
    synthetic.insert("features".into(), toml::Value::Table(feature_table));
    let mut host_alias = "__excra_proc_macro".to_string();
    while root
        .dependencies
        .iter()
        .any(|dependency| dependency.rename.as_ref().unwrap_or(&dependency.name) == &host_alias)
    {
        host_alias.push('_');
    }
    let host_dependency = toml::Table::from_iter([
        ("package".into(), toml::Value::String(root.name.to_string())),
        (
            "path".into(),
            toml::Value::String(root.manifest_path.parent().unwrap().to_string()),
        ),
        ("default-features".into(), toml::Value::Boolean(false)),
        (
            "features".into(),
            feature_values(&library.units[&library.root].features),
        ),
    ]);
    synthetic.insert(
        "dependencies".into(),
        toml::Value::Table(toml::Table::from_iter([(
            host_alias,
            toml::Value::Table(host_dependency),
        )])),
    );
    let prefix = format!("{}/", root.name);
    let selection = FeatureSelection {
        features: selection
            .features
            .iter()
            .map(|feature| feature.strip_prefix(&prefix).unwrap_or(feature).to_string())
            .collect(),
        ..selection.clone()
    };
    let forwarded = selection
        .features
        .iter()
        .filter_map(|feature| feature.split_once('/'))
        .collect::<Vec<_>>();
    let host = (!forwarded.is_empty())
        .then(|| host_platform(manifest, metadata, target))
        .transpose()?;
    let mut host_seeds = Vec::new();
    for dependency in &root.dependencies {
        let section = match dependency.kind {
            DependencyKind::Normal => "dependencies",
            DependencyKind::Build => "build-dependencies",
            DependencyKind::Development => "dev-dependencies",
            _ => {
                return Err(format!(
                    "unsupported dependency kind for {}",
                    dependency.name
                ));
            }
        };
        let mut spec = toml::Table::from_iter([
            (
                "package".into(),
                toml::Value::String(dependency.name.clone()),
            ),
            (
                "version".into(),
                toml::Value::String(dependency.req.to_string()),
            ),
            (
                "default-features".into(),
                toml::Value::Boolean(dependency.uses_default_features),
            ),
            ("optional".into(), toml::Value::Boolean(dependency.optional)),
            ("features".into(), feature_values(&dependency.features)),
        ]);
        if let Some(path) = &dependency.path {
            spec.insert("path".into(), toml::Value::String(path.to_string()));
        } else if let Some(registry) = &dependency.registry {
            spec.insert(
                "registry-index".into(),
                toml::Value::String(registry.clone()),
            );
        } else if let Some(git) = dependency
            .source
            .as_ref()
            .and_then(|source| source.repr.strip_prefix("git+"))
        {
            let (url, parameters) = crate::rustdoc_html::git_location(git)?;
            spec.insert("git".into(), toml::Value::String(url));
            spec.extend(
                parameters
                    .into_iter()
                    .map(|(key, value)| (key, toml::Value::String(value))),
            );
        }
        let alias = dependency.rename.as_ref().unwrap_or(&dependency.name);
        if dependency.kind == DependencyKind::Normal
            && host
                .as_ref()
                .is_some_and(|host| host.matches(dependency.target.as_ref()))
        {
            let features = forwarded
                .iter()
                .filter(|(name, feature)| {
                    if *name == alias {
                        return true;
                    }
                    // Weak forwarding must not create a host edge. Metadata may
                    // list an inactive optional dependency, so check Cargo's tree.
                    name.strip_suffix('?') == Some(alias.as_str())
                        && library.units[&library.root]
                            .dependencies
                            .iter()
                            .any(|(kind, key)| {
                                *kind == DependencyKind::Normal
                                    && library.units[key].features.iter().any(|f| f == feature)
                                    && metadata.packages.iter().any(|package| {
                                        package.id == key.0
                                            && package.name == dependency.name
                                            && dependency.req.matches(&package.version)
                                    })
                            })
                })
                .map(|(_, feature)| toml::Value::String((*feature).into()))
                .collect::<Vec<_>>();
            if !features.is_empty() {
                host_seeds.push((dependency.target.as_ref(), alias, spec.clone(), features));
            }
        }
        dependency_table(&mut synthetic, dependency.target.as_ref(), section)
            .insert(alias.clone(), toml::Value::Table(spec));
    }
    // A CLI alias/feature enables the feature in both units of the original
    // package. Cargo cannot forward that spelling through the proc-macro edge.
    for (platform, alias, mut seed, features) in host_seeds {
        seed.insert("optional".into(), toml::Value::Boolean(false));
        seed.insert("default-features".into(), toml::Value::Boolean(false));
        seed.insert("features".into(), toml::Value::Array(Vec::new()));
        let spec = dependency_table(&mut synthetic, platform, "build-dependencies")
            .entry(alias)
            .or_insert(toml::Value::Table(seed));
        spec["features"]
            .as_array_mut()
            .expect("dependency features are an array")
            .extend(features);
    }
    let directory = metadata.target_directory.join("excra");
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let temporary = tempfile::TempDir::new_in(directory).map_err(|error| error.to_string())?;
    let synthetic_manifest = temporary.path().join("Cargo.toml");
    let synthetic_lockfile = temporary.path().join("Cargo.lock");
    let configuration = cargo_configuration(manifest)?;
    let lockfile = configured_lockfile(manifest, &configuration)?.unwrap_or_else(|| {
        metadata
            .workspace_root
            .join("Cargo.lock")
            .into_std_path_buf()
    });
    fs::create_dir(temporary.path().join("src"))
        .and_then(|()| fs::write(temporary.path().join("src/lib.rs"), ""))
        .and_then(|()| fs::write(&synthetic_manifest, synthetic.to_string()))
        .and_then(|()| fs::copy(lockfile, &synthetic_lockfile))
        .map_err(|error| format!("cannot prepare binary feature context: {error}"))?;
    let mut options = vec!["--offline".into()];
    options.extend(selection.cargo_args());
    let resolved = MetadataCommand::new()
        .cargo_path("cargo")
        .manifest_path(&synthetic_manifest)
        .current_dir(manifest.parent().expect("manifest has a parent"))
        .env(LOCKFILE_PATH_ENV, &synthetic_lockfile)
        .other_options(options)
        .exec()
        .map_err(|error| format!("cannot resolve binary feature context: {error}"))?;
    let mut context = Context::default();
    context.lockfile = Some(synthetic_lockfile);
    let graph = features_with_context(
        manifest,
        &resolved,
        resolved.root_package().expect("synthetic root exists"),
        &selection,
        target,
        include_dev,
        &context,
    )?;
    let original = metadata
        .packages
        .iter()
        .map(|package| &package.id)
        .collect::<HashSet<_>>();
    if let Some(unit) = graph
        .units
        .values()
        .find(|unit| unit.package != graph.root.0 && !original.contains(&unit.package))
    {
        return Err(format!(
            "binary feature context changed Cargo dependency resolution for {}",
            unit.package
        ));
    }
    Ok(graph)
}

fn feature_values(features: &[String]) -> toml::Value {
    toml::Value::Array(features.iter().cloned().map(toml::Value::String).collect())
}

fn table_entry<'a>(table: &'a mut toml::Table, key: &str) -> &'a mut toml::Table {
    table
        .entry(key)
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .expect("manifest section is a table")
}

fn dependency_table<'a>(
    manifest: &'a mut toml::Table,
    platform: Option<&Platform>,
    section: &str,
) -> &'a mut toml::Table {
    let parent = if let Some(platform) = platform {
        table_entry(table_entry(manifest, "target"), &platform.to_string())
    } else {
        manifest
    };
    table_entry(parent, section)
}

fn absolutize_dependency_path(dependency: &mut toml::Value, base: &Path) {
    if let Some(path) = dependency
        .as_table_mut()
        .and_then(|table| table.get_mut("path"))
        && let Some(relative) = path.as_str()
    {
        *path = toml::Value::String(base.join(relative).to_string_lossy().into_owned());
    }
}

pub(crate) fn features(
    manifest: &Path,
    metadata: &Metadata,
    root: &Package,
    selection: &FeatureSelection,
    target: Option<&str>,
    include_dev: bool,
) -> Result<FeatureGraph, String> {
    features_with_context(
        manifest,
        metadata,
        root,
        selection,
        target,
        include_dev,
        &Context::default(),
    )
}

pub(crate) fn features_with_context(
    manifest: &Path,
    metadata: &Metadata,
    root: &Package,
    selection: &FeatureSelection,
    target: Option<&str>,
    include_dev: bool,
    context: &Context,
) -> Result<FeatureGraph, String> {
    let command = || {
        let mut command = Command::new("cargo");
        command
            .current_dir(manifest.parent().expect("manifest has a parent"))
            .args([
                "tree",
                "--offline",
                "--locked",
                "--color",
                "never",
                "--manifest-path",
            ])
            .arg(&root.manifest_path)
            .args(["--package", &package_spec(root), "--edges"])
            .arg(if include_dev {
                "normal,build,dev"
            } else {
                "normal,build"
            })
            .args(selection.cargo_args());
        if let Some(target) = target {
            command.args(["--target", target]);
        }
        context.apply(&mut command);
        command
    };
    // Repeated rows still carry edges and features; expand each Cargo unit once.
    let output = tree_output(command().args(["--charset", "ascii", "--format", "\t{p}\t{f}"]))?;
    let mut by_name: HashMap<String, Vec<&Package>> = HashMap::new();
    for package in &metadata.packages {
        by_name
            .entry(format!("{} v{}", package.name, package.version))
            .or_default()
            .push(package);
    }
    let mut labels = HashMap::new();
    for line in output
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(_, tail)| tail))
    {
        let label = line.split('\t').next().unwrap_or(line);
        let name = label.split(" (").next().unwrap_or(label);
        let candidates = by_name
            .get(name)
            .ok_or_else(|| format!("Cargo tree package '{label}' missing from metadata"))?;
        if let [package] = candidates.as_slice() {
            labels.insert(label.to_string(), *package);
        } else if !labels.contains_key(label) {
            // Let Cargo identify its display labels for source collisions.
            for package in candidates {
                let mut inverted = command();
                inverted.args([
                    "--invert",
                    &package_spec(package),
                    "--depth",
                    "0",
                    "--prefix",
                    "none",
                    "--format",
                    "{p}",
                ]);
                let result = inverted.output().map_err(|error| error.to_string())?;
                if result.status.success() {
                    for label in String::from_utf8_lossy(&result.stdout).lines() {
                        labels.insert(label.to_string(), *package);
                    }
                }
            }
        }
    }
    parse_tree(&output, &labels)
}

fn tree_output(command: &mut Command) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("cannot run cargo tree: {error}"))?;
    if !output.status.success() {
        return Err(crate::cargo_failure(
            "cannot read Cargo feature contexts",
            &String::from_utf8_lossy(&output.stderr),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_tree(output: &str, labels: &HashMap<String, &Package>) -> Result<FeatureGraph, String> {
    let mut units: HashMap<UnitKey, Unit> = HashMap::new();
    let mut stack: Vec<UnitKey> = Vec::new();
    let mut kinds = Vec::new();
    let mut repeated = Vec::new();
    let mut root = None;
    for line in output.lines() {
        let Some((prefix, body)) = line.split_once('\t') else {
            let (offset, kind) = if let Some(offset) = line.find("[build-dependencies]") {
                (offset, DependencyKind::Build)
            } else if let Some(offset) = line.find("[dev-dependencies]") {
                (offset, DependencyKind::Development)
            } else {
                return Err(format!("unexpected cargo tree output: {line}"));
            };
            let entry = kinds
                .get_mut(offset / 4)
                .ok_or_else(|| format!("invalid cargo tree dependency section: {line}"))?;
            *entry = kind;
            continue;
        };
        let depth = prefix.len() / 4;
        if prefix.len() % 4 != 0 || depth > stack.len() {
            return Err(format!("invalid cargo tree depth: {line}"));
        }
        stack.truncate(depth);
        kinds.truncate(depth);
        let (label, feature_names) = body
            .split_once('\t')
            .ok_or_else(|| format!("missing cargo tree features: {line}"))?;
        let package = labels
            .get(label)
            .ok_or_else(|| format!("cannot identify Cargo package '{label}'"))?;
        let kind = kinds.last().copied().unwrap_or(DependencyKind::Normal);
        let host = (kind != DependencyKind::Development
            && stack.last().is_some_and(|(_, host)| *host))
            || kind == DependencyKind::Build
            || package.targets.iter().any(|target| target.is_proc_macro());
        let key = (package.id.clone(), host);
        // Cargo can deduplicate a proc-macro root's normal/dev subtree even
        // across host/target units. Replay its edges in the consuming context.
        if feature_names.ends_with(" (*)") && !units.contains_key(&key) {
            repeated.push(((package.id.clone(), !host), key.clone()));
        }
        let features = feature_names
            .strip_suffix(" (*)")
            .unwrap_or(feature_names)
            .split(',')
            .filter(|feature| !feature.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        let unit = units.entry(key.clone()).or_insert_with(|| Unit {
            package: package.id.clone(),
            host,
            features: features.clone(),
            dependencies: Vec::new(),
        });
        if unit.features != features {
            return Err(format!(
                "inconsistent Cargo feature context for {}",
                package.id
            ));
        }
        if let Some(parent) = stack.last() {
            let dependencies = &mut units
                .get_mut(parent)
                .expect("parent unit exists")
                .dependencies;
            if !dependencies.contains(&(kind, key.clone())) {
                dependencies.push((kind, key.clone()));
            }
        } else if root.replace(key.clone()).is_some() {
            return Err("expected one selected Cargo package".into());
        }
        stack.push(key);
        kinds.push(DependencyKind::Normal);
    }
    while let Some((source, destination)) = repeated.pop() {
        let mut unit = units
            .get(&source)
            .ok_or_else(|| format!("missing repeated Cargo feature context for {}", source.0))?
            .clone();
        unit.host = destination.1;
        for (kind, child) in &mut unit.dependencies {
            let source_child = child.clone();
            let proc_macro = labels.values().any(|package| {
                package.id == child.0 && package.targets.iter().any(|target| target.is_proc_macro())
            });
            child.1 = (unit.host && *kind != DependencyKind::Development)
                || *kind == DependencyKind::Build
                || proc_macro;
            if !units.contains_key(child) {
                repeated.push((source_child, child.clone()));
            }
        }
        units.insert(destination, unit);
    }
    Ok(FeatureGraph {
        root: root.ok_or_else(|| "Cargo tree did not report a selected package".to_string())?,
        units,
        #[cfg(test)]
        output_rows: output.lines().count(),
    })
}

fn parse_platform(output: &str) -> Result<TargetPlatform, String> {
    let mut cfg = Vec::new();
    let mut name = None;
    for line in output.lines() {
        if let Ok(value) = line.parse::<Cfg>() {
            cfg.push(value);
        } else if let Some(target) = Path::new(line)
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
        {
            if name.replace(target.to_string()).is_some() {
                return Err("expected one Cargo target; use --target for one target".into());
            }
        } else {
            return Err(format!("unexpected Cargo target configuration: {line}"));
        }
    }
    let name = name.ok_or_else(|| "Cargo did not report a target library directory".to_string())?;
    Ok(TargetPlatform { name, cfg })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_include_cycles_fail_explicitly() {
        let dir = tempfile::TempDir::new().unwrap();
        let first = dir.path().join("first.toml");
        let second = dir.path().join("second.toml");
        for include in ["first.toml", "second.toml"] {
            fs::write(&first, format!("include = ['{include}']\n")).unwrap();
            fs::write(&second, "include = ['first.toml']\n").unwrap();
            let error =
                read_configuration(&first, false, true, &mut HashSet::new(), &mut Vec::new())
                    .unwrap_err();
            assert!(
                error.contains("recursive Cargo configuration include"),
                "{error}"
            );
            assert!(error.contains("first.toml"), "{error}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn repeated_configuration_includes_keep_their_logical_origins() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(
            root.join("shared.toml"),
            "[build]\nrustc-workspace-wrapper = './wrapper'\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../shared.toml", root.join("nested/shared.toml")).unwrap();
        let path = root.join("config.toml");
        fs::write(
            &path,
            "include = ['shared.toml', 'nested/shared.toml', 'shared.toml']\n",
        )
        .unwrap();
        let mut configuration = Vec::new();
        read_configuration(&path, false, true, &mut HashSet::new(), &mut configuration).unwrap();
        assert_eq!(
            configuration
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            [
                root.join("shared.toml"),
                root.join("nested/shared.toml"),
                root.join("shared.toml"),
                path
            ]
        );
    }

    #[test]
    fn layered_graphs_keep_all_edges_with_linear_output() {
        for levels in [14, 24] {
            let dir = tempfile::TempDir::new().unwrap();
            let root = dir.path();
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n[workspace]\nresolver = \"3\"\n[dependencies]\nn0a = { path = \"n0a\" }\nn0b = { path = \"n0b\" }\n",
            )
            .unwrap();
            fs::write(root.join("lib.rs"), "").unwrap();
            for level in 0..levels {
                for side in ["a", "b"] {
                    let name = format!("n{level}{side}");
                    let directory = root.join(&name);
                    fs::create_dir(&directory).unwrap();
                    let mut manifest = format!(
                        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n"
                    );
                    if level + 1 < levels {
                        let next = level + 1;
                        manifest.push_str(&format!(
                            "[dependencies]\nn{next}a = {{ path = \"../n{next}a\" }}\nn{next}b = {{ path = \"../n{next}b\" }}\n"
                        ));
                    }
                    fs::write(directory.join("Cargo.toml"), manifest).unwrap();
                    fs::write(directory.join("lib.rs"), "").unwrap();
                }
            }
            let manifest = root.join("Cargo.toml");
            let metadata = cargo_metadata::MetadataCommand::new()
                .manifest_path(&manifest)
                .other_options(vec!["--offline".into()])
                .exec()
                .unwrap();
            let graph = features(
                &manifest,
                &metadata,
                metadata.root_package().unwrap(),
                &FeatureSelection::default(),
                None,
                false,
            )
            .unwrap();
            assert_eq!(graph.units.len(), 2 * levels + 1);
            assert_eq!(
                graph.closure(graph.root.clone()).unwrap().len(),
                2 * levels + 1
            );
            let edges = graph
                .units
                .values()
                .map(|unit| unit.dependencies.len())
                .sum::<usize>();
            assert_eq!(edges, 4 * levels - 2);
            assert_eq!(graph.output_rows, edges + 1);
        }
    }

    #[test]
    fn deduplicated_trees_preserve_shared_host_and_target_subtrees() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("lib.rs"), "").unwrap();
        for (name, dependencies) in [
            (
                "bridge",
                "[dependencies]\nshared = { path = \"../shared\" }\n",
            ),
            (
                "shared",
                "[dependencies]\nleaf = { path = \"../leaf\" }\n[features]\nhost = [\"leaf/host\"]\ntarget = [\"leaf/target\"]\n",
            ),
            ("leaf", "[features]\nhost = []\ntarget = []\n"),
        ] {
            fs::create_dir(root.join(name)).unwrap();
            fs::write(root.join(name).join("lib.rs"), "").unwrap();
            fs::write(root.join(name).join("Cargo.toml"), format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n{dependencies}"
            )).unwrap();
        }
        let manifest = root.join("Cargo.toml");
        for resolver in ["1", "2", "3"] {
            fs::write(&manifest, format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n[workspace]\nresolver = \"{resolver}\"\n[dependencies]\nbridge = {{ path = \"bridge\" }}\nshared = {{ path = \"shared\", features = [\"target\"] }}\n[build-dependencies]\nbridge = {{ path = \"bridge\" }}\nshared = {{ path = \"shared\", features = [\"host\"] }}\n"
            )).unwrap();
            let metadata = cargo_metadata::MetadataCommand::new()
                .manifest_path(&manifest)
                .other_options(vec!["--offline".into()])
                .exec()
                .unwrap();
            for target in [None, Some("x86_64-pc-windows-gnu")] {
                let graph = features(
                    &manifest,
                    &metadata,
                    metadata.root_package().unwrap(),
                    &FeatureSelection::default(),
                    target,
                    false,
                )
                .unwrap();
                for host in [false, true] {
                    let bridge = metadata
                        .packages
                        .iter()
                        .find(|package| package.name == "bridge")
                        .unwrap();
                    let units = graph.closure((bridge.id.clone(), host)).unwrap();
                    assert_eq!(
                        units.len(),
                        3,
                        "resolver {resolver}, host {host}, {target:?}"
                    );
                    for name in ["shared", "leaf"] {
                        let package = metadata
                            .packages
                            .iter()
                            .find(|package| package.name == name)
                            .unwrap();
                        let unit = units
                            .iter()
                            .find(|unit| unit.package == package.id)
                            .unwrap();
                        assert_eq!(unit.host, host);
                        let expected = if resolver == "1" {
                            vec!["host", "target"]
                        } else if host {
                            vec!["host"]
                        } else {
                            vec!["target"]
                        };
                        assert_eq!(unit.features, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn platform_output_matches_names_and_cfg_and_rejects_multiple_targets() {
        let platform = parse_platform(
            "unix\ntarget_os=\"linux\"\n/opt/rust/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
        )
        .unwrap();
        assert!(platform.matches(None));
        assert!(platform.matches(Some(&"cfg(unix)".parse().unwrap())));
        assert!(platform.matches(Some(&"x86_64-unknown-linux-gnu".parse().unwrap())));
        assert!(!platform.matches(Some(&"cfg(windows)".parse().unwrap())));
        assert!(parse_platform("").is_err());
        assert!(parse_platform("invalid output").is_err());
        assert!(parse_platform("/rust/lib/triple/lib\n/rust/lib/other/lib\n").is_err());
    }

    #[test]
    fn malformed_feature_trees_and_missing_units_fail_explicitly() {
        let metadata = cargo_metadata::MetadataCommand::new()
            .no_deps()
            .exec()
            .unwrap();
        let package = metadata.root_package().unwrap();
        let labels = HashMap::from([("root".to_string(), package)]);
        for (tree, message) in [
            ("", "did not report a selected package"),
            ("unexpected", "unexpected cargo tree output"),
            (
                "[build-dependencies]",
                "invalid cargo tree dependency section",
            ),
            ("\troot", "missing cargo tree features"),
            ("\tunknown\t", "cannot identify Cargo package"),
            ("    \troot\t", "invalid cargo tree depth"),
            ("x\troot\t", "invalid cargo tree depth"),
            ("\troot\t\n\troot\t", "expected one selected Cargo package"),
            (
                "\troot\ta\n`-- \troot\tb",
                "inconsistent Cargo feature context",
            ),
        ] {
            let error = parse_tree(tree, &labels).err().unwrap();
            assert!(error.contains(message), "{error}");
        }
        let graph = parse_tree("\troot\ta\n`-- \troot\ta", &labels).unwrap();
        assert_eq!(graph.closure((package.id.clone(), false)).unwrap().len(), 1);
        assert!(graph.closure((package.id.clone(), true)).is_err());
    }
}
