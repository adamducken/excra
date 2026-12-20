use crate::cargo_graph::{
    self, CargoConfig, CargoSession, FeatureGraph, TreeRequest, Unit, UnitKey,
};
use crate::cli::FeatureSelection;
#[cfg(test)]
use crate::imports::ImportPath;
use crate::imports::identifier_key;
use crate::resolver::{MetadataIndex, library_target, package_spec};
use crate::sections::{Section, SectionFilter};
use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, PackageId, Target};
use cargo_platform::{Cfg, CfgExpr};
use html_to_markdown_rs::visitor::{HtmlVisitor, NodeContext, VisitResult};
use html_to_markdown_rs::{
    CodeBlockStyle, ConversionOptions, HeadingStyle, WhitespaceMode, convert,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub(crate) struct PageMarkdown {
    pub(crate) markdown: PathBuf,
    pub(crate) content: String,
    pub(crate) filtered: bool,
    pub(crate) included_sections: Vec<Section>,
    pub(crate) omitted_sections: Vec<Section>,
}

pub(crate) struct Documentation {
    pub(crate) directory: PathBuf,
    fresh: bool,
    external_crates: Vec<ExternalCrate>,
    source_context: SourceContext,
    _generation_lock: fs::File,
}

impl Documentation {
    pub(crate) fn lookup(&self) -> HtmlLookup<'_> {
        HtmlLookup::new(&self.directory, &self.external_crates, &self.source_context)
    }

    pub(crate) fn convert_all(&self, crate_name: &str) -> Result<(), String> {
        convert_crate(
            &self.directory,
            &self.directory.join(crate_name),
            self.fresh,
        )
    }

    pub(crate) fn ensure_markdown_pages(
        &self,
        pages: &[PathBuf],
        filter: &SectionFilter,
    ) -> Result<HashMap<PathBuf, PageMarkdown>, String> {
        ensure_markdown_pages(&self.directory, pages, self.fresh, filter)
    }
}

struct ExternalCrate {
    parent: UnitKey,
    name: String,
    unit: UnitKey,
    source: PathBuf,
    edition_2015: bool,
}

pub(crate) fn generate(
    session: &CargoSession,
    metadata: &Metadata,
    index: &MetadataIndex<'_>,
    package: &Package,
    target_lib: &Target,
    graph: &FeatureGraph,
    host_context: bool,
) -> Result<Documentation, String> {
    let manifest = &session.manifest;
    let configuration = &session.config;
    let mut compiler = session.compiler.clone();
    let targeted = session.targeted;
    let rustc_version = &session.rustc_version;
    let host = if host_context && targeted {
        Some(cargo_graph::reported_host(rustc_version)?)
    } else {
        None
    };
    let target = host.or(session.target.as_deref());
    let suppress_target_flags = host_context && targeted;
    compiler.suppress_target_flags = suppress_target_flags;
    let effective_target = if !compiler.workspace_enabled() {
        if suppress_target_flags {
            session.host_platform.clone()
        } else {
            session.target_platform.clone()
        }
    } else {
        cargo_graph::platform_in(
            manifest,
            metadata.target_directory.as_std_path(),
            target,
            &compiler,
        )?
    };
    let units = graph.closure((package.id.clone(), host_context))?;
    let contents = documentation_manifest(
        index,
        &session.resolver_version,
        session.dev_profile.as_ref(),
        &units,
        package,
        host_context,
    )?;
    let configured_lockfile = cargo_graph::configured_lockfile(manifest, configuration)?;
    let lockfile = configured_lockfile.clone().unwrap_or_else(|| {
        metadata
            .workspace_root
            .join("Cargo.lock")
            .into_std_path_buf()
    });
    let lock = fs::read(&lockfile)
        .map_err(|error| format!("cannot read {}: {error}", lockfile.display()))?;
    let mut identity = std::collections::hash_map::DefaultHasher::new();
    // Invalidate compiled artifacts and Markdown from older generation logic.
    (env!("CARGO_PKG_VERSION"), "docs-v11").hash(&mut identity);
    rustc_version.hash(&mut identity);
    let rustdoc = &session.rustdoc.executable;
    rustdoc.hash(&mut identity);
    // A wrapper can change the API while forwarding the same version string.
    if let Some(path) = &session.rustdoc.resolved_path {
        path.hash(&mut identity);
        session.rustdoc.file_fingerprint.hash(&mut identity);
    }
    if let Some(stdout) = &session.rustdoc.version_stdout {
        stdout.hash(&mut identity);
    } else {
        // Some rustdoc wrappers only accept documentation invocations.
        std::env::var_os("PATH").hash(&mut identity);
    }
    cargo_graph::hash_rustc_executables(manifest, configuration, &mut identity);
    package_spec(package).hash(&mut identity);
    package.manifest_path.hash(&mut identity);
    contents.hash(&mut identity);
    target.hash(&mut identity);
    effective_target.name.hash(&mut identity);
    targeted.hash(&mut identity);
    suppress_target_flags.hash(&mut identity);
    for name in [
        "CARGO_BUILD_TARGET",
        "RUSTFLAGS",
        "RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_BUILD_RUSTDOCFLAGS",
        "RUSTC",
        "RUSTDOC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTDOC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "RUSTUP_TOOLCHAIN",
    ] {
        name.hash(&mut identity);
        std::env::var_os(name).hash(&mut identity);
    }
    let target_flags = cargo_graph::target_flag_env_vars();
    target_flags.hash(&mut identity);
    cargo_graph::dev_profile_env_vars().hash(&mut identity);
    let directories = std::iter::once(manifest.parent().expect("manifest has a parent")).chain(
        units.iter().filter_map(|unit| {
            index
                .package(&unit.package)?
                .manifest_path
                .parent()
                .map(|dir| dir.as_std_path())
        }),
    );
    let response_files =
        cargo_graph::collect_response_files(directories, configuration, &target_flags);
    let mut response_hasher = std::collections::hash_map::DefaultHasher::new();
    for path in &response_files {
        path.hash(&mut response_hasher);
        cargo_graph::hash_file(path, &mut response_hasher);
    }
    let response_hash = response_hasher.finish();
    response_hash.hash(&mut identity);
    hash_closure_lockfile(&lock, &units, index, &mut identity);
    configuration.hash_contents(&mut identity);
    compiler.hash(&mut identity);
    let generation = metadata.target_directory.join("excra").join(format!(
        "docs-{}-{:016x}",
        package.name,
        identity.finish()
    ));
    // Share Cargo's project build directory so compiled dependency artifacts
    // are reused bidirectionally with `cargo check` / `cargo build`. Isolate
    // intermediates only when Cargo's own fingerprints cannot track our
    // self-wrapper routing env vars or edited `@response` file contents.
    let shared_build: PathBuf = if compiler.workspace_enabled() || !response_files.is_empty() {
        let mut build_identity = std::collections::hash_map::DefaultHasher::new();
        (env!("CARGO_PKG_VERSION"), "build-v2").hash(&mut build_identity);
        rustc_version.hash(&mut build_identity);
        compiler.hash(&mut build_identity);
        response_hash.hash(&mut build_identity);
        for name in [
            "RUSTC",
            "CARGO_BUILD_RUSTC",
            "RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "RUSTUP_TOOLCHAIN",
        ] {
            name.hash(&mut build_identity);
            std::env::var_os(name).hash(&mut build_identity);
        }
        metadata
            .target_directory
            .join("excra")
            .join(format!("build-{:016x}", build_identity.finish()))
            .into_std_path_buf()
    } else {
        metadata
            .build_directory
            .as_deref()
            .unwrap_or(metadata.target_directory.as_path())
            .as_std_path()
            .to_path_buf()
    };
    fs::create_dir_all(&generation)
        .map_err(|error| format!("cannot create {generation}: {error}"))?;
    let generation_lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(generation.join(".lock"))
        .map_err(|error| format!("cannot open documentation cache lock: {error}"))?;
    generation_lock
        .lock()
        .map_err(|error| format!("cannot lock documentation cache: {error}"))?;
    let generated_manifest = generation.join("Cargo.toml");
    let generated_lockfile = generation.join("Cargo.lock");
    let verified_stamp = generation.join(".verified");
    let doc_ready_stamp = generation.join(".doc-ready");
    if fs::read_to_string(&generated_manifest).ok().as_deref() != Some(&contents) {
        let _ = fs::remove_file(&verified_stamp);
        let _ = fs::remove_file(&doc_ready_stamp);
        atomic_write(generated_lockfile.as_std_path(), |file| {
            file.write_all(&lock)
        })
        .and_then(|()| atomic_write(generation.join("lib.rs").as_std_path(), |_| Ok(())))
        .and_then(|()| {
            atomic_write(generated_manifest.as_std_path(), |file| {
                file.write_all(contents.as_bytes())
            })
        })
        .map_err(|error| format!("cannot prepare documentation manifest: {error}"))?;
    }
    drop(lock);
    if configured_lockfile.is_some() {
        compiler.lockfile = Some(generated_lockfile.clone().into_std_path_buf());
    }
    let already_verified = generated_lockfile.is_file()
        && fs::read_to_string(&verified_stamp).ok().as_deref() == Some(package.id.repr.as_str());
    if !already_verified {
        // The copied lockfile pins the original registry versions and Git revisions.
        let mut metadata_command = MetadataCommand::new();
        metadata_command
            .cargo_path("cargo")
            .manifest_path(&generated_manifest)
            .current_dir(manifest.parent().expect("manifest has a parent"))
            .other_options(vec!["--offline".into()]);
        if configured_lockfile.is_some() {
            metadata_command.env(
                cargo_graph::LOCKFILE_PATH_ENV,
                generated_lockfile.as_std_path(),
            );
        }
        let generated_metadata = metadata_command
            .exec()
            .map_err(|error| format!("cannot resolve documentation manifest: {error}"))?;
        let generated_index = MetadataIndex::new(&generated_metadata);
        let documented = generated_index.package(&package.id).ok_or_else(|| {
            format!(
                "documented package {} missing from isolated graph",
                package.id
            )
        })?;
        let default_features = FeatureSelection::default();
        let generated_graph = cargo_graph::features_with_context(
            manifest,
            &generated_metadata,
            generated_metadata
                .root_package()
                .expect("documentation manifest has a root package"),
            &TreeRequest {
                selection: &default_features,
                target,
                include_dev: false,
                context: &compiler,
            },
        )?;
        let expected = units
            .iter()
            .map(|unit| {
                (
                    unit.package.clone(),
                    unit.host,
                    unit.features.clone(),
                    !targeted || !unit.host,
                    compiler.workspace_enabled() && index.workspace_members.contains(&unit.package),
                )
            })
            .collect::<HashSet<_>>();
        let proc_macro = target_lib.is_proc_macro();
        let actual = generated_graph
            .closure((documented.id.clone(), proc_macro))?
            .into_iter()
            .map(|unit| {
                (
                    unit.package.clone(),
                    host_context || unit.host,
                    unit.features.clone(),
                    !suppress_target_flags && (!targeted || !unit.host),
                    generated_index
                        .package(&unit.package)
                        .is_some_and(|package| compiler.wraps(package)),
                )
            })
            .collect::<HashSet<_>>();
        if actual != expected {
            return Err(format!(
                "documentation graph changed Cargo package, host, feature, or compiler flag context (including workspace wrappers) for {}",
                package.id
            ));
        }
        atomic_write(verified_stamp.as_std_path(), |file| {
            file.write_all(package.id.repr.as_bytes())
        })
        .map_err(|error| format!("cannot save documentation verification stamp: {error}"))?;
    }
    let crate_dir_name = target_lib.name.replace('-', "_");
    let all_immutable = !configuration.has_source_replacement()
        && units.iter().all(|unit| {
            index
                .package(&unit.package)
                .is_some_and(|pkg| pkg.source.is_some())
        });
    let cached_docs = if already_verified && all_immutable {
        fs::read_to_string(&doc_ready_stamp)
            .ok()
            .map(|relative| generation.as_std_path().join(relative.trim()))
            .filter(|dir| {
                dir.starts_with(generation.as_std_path())
                    && dir.join(&crate_dir_name).join("index.html").is_file()
            })
    } else {
        None
    };
    let (docs, fresh) = if let Some(docs) = cached_docs {
        (docs, true)
    } else {
        static CARGO_PRE_191_WARNED: AtomicBool = AtomicBool::new(false);
        if !compiler.workspace_enabled()
            && response_files.is_empty()
            && metadata.build_directory.is_none()
            && !CARGO_PRE_191_WARNED.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "excra: note: Cargo < 1.91 does not support shared build directories (CARGO_BUILD_BUILD_DIR); intermediates stay isolated under target/excra"
            );
        }
        let mut command = Command::new("cargo");
        command.current_dir(manifest.parent().expect("manifest has a parent"));
        command
            .args([
                "doc",
                "--offline",
                "--locked",
                "--no-deps",
                "--lib",
                "--message-format=json",
                "--manifest-path",
            ])
            .arg(&generated_manifest);
        command.args(["--package", &package_spec(package)]);
        cargo_graph::isolate_artifacts_split(
            &mut command,
            generation.join("build").as_std_path(),
            &shared_build,
        );
        if let Some(target) = target {
            command.args(["--target", target]);
        }
        compiler.apply(&mut command);
        crate::compiler::validate_documentation_html(&mut command, rustdoc)?;
        let output = command
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| format!("cannot run cargo doc: {error}"))?;
        let docs = documentation_dir(&String::from_utf8_lossy(&output.stdout), &package.id.repr);
        if !output.status.success() {
            return Err(format!(
                "cargo doc failed for {} {}",
                package.name, package.version
            ));
        }
        let (docs, fresh) = docs?;
        if all_immutable
            && let Ok(relative) = docs.strip_prefix(generation.as_std_path())
            && let Some(relative) = relative.to_str()
        {
            let _ = atomic_write(doc_ready_stamp.as_std_path(), |file| {
                file.write_all(relative.as_bytes())
            });
        }
        (docs, fresh)
    };
    let mut external_crates = Vec::new();
    for unit in &units {
        let platform = if unit.host {
            &session.host_platform
        } else {
            &effective_target
        };
        let Some(node) = index.node(&unit.package) else {
            continue;
        };
        for dependency in &node.deps {
            if !dependency.dep_kinds.iter().any(|kind| {
                kind.kind == DependencyKind::Normal && platform.matches(kind.target.as_ref())
            }) {
                continue;
            }
            // Cargo's unit edges exclude optional dependencies inactive here,
            // even when another host/target unit enables the same package.
            let Some((_, key)) = unit
                .dependencies
                .iter()
                .find(|(kind, key)| *kind == DependencyKind::Normal && key.0 == dependency.pkg)
            else {
                continue;
            };
            let Some(package) = index.package(&dependency.pkg) else {
                continue;
            };
            let Ok(library) = library_target(package) else {
                continue;
            };
            external_crates.push(ExternalCrate {
                parent: (unit.package.clone(), unit.host),
                name: dependency.name.replace('-', "_"),
                unit: key.clone(),
                edition_2015: package.edition.as_str() == "2015",
                source: library.src_path.clone().into_std_path_buf(),
            });
        }
    }
    let parent_unit = (package.id.clone(), host_context);
    let mut serde_crates = Vec::new();
    if !configuration.has_source_replacement() {
        for external in &external_crates {
            if external.parent == parent_unit
                && let Some(dep_pkg) = index.package(&external.unit.0)
                && matches!(dep_pkg.name.as_str(), "serde" | "serde_derive")
                && dep_pkg
                    .source
                    .as_ref()
                    .is_some_and(|source| is_crates_io_source(&source.repr))
                && !serde_crates.contains(&external.name)
            {
                serde_crates.push(external.name.clone());
            }
        }
    }
    Ok(Documentation {
        directory: docs,
        fresh,
        source_context: SourceContext::new(
            effective_target.cfg,
            &units
                .iter()
                .find(|unit| unit.package == package.id && unit.host == host_context)
                .expect("documented unit is in closure")
                .features,
            package,
            configuration,
            host_context,
            serde_crates,
        ),
        external_crates,
        _generation_lock: generation_lock,
    })
}

fn hash_closure_lockfile(
    lock: &[u8],
    units: &[&Unit],
    index: &MetadataIndex<'_>,
    identity: &mut impl Hasher,
) {
    let mut closure_names = HashSet::with_capacity(units.len());
    for unit in units {
        if let Some(package) = index.package(&unit.package) {
            closure_names.insert((package.name.as_str(), package.version.to_string()));
            if package.source.is_none() {
                package.manifest_path.hash(identity);
                cargo_graph::hash_file(package.manifest_path.as_std_path(), identity);
            }
        }
    }
    if let Ok(text) = std::str::from_utf8(lock)
        && let Ok(table) = text.parse::<toml::Table>()
    {
        "lock-closure-v1".hash(identity);
        table.get("version").map(ToString::to_string).hash(identity);
        if let Some(packages) = table.get("package").and_then(toml::Value::as_array) {
            for entry in packages {
                let name = entry.get("name").and_then(toml::Value::as_str);
                let version = entry.get("version").and_then(toml::Value::as_str);
                if let (Some(name), Some(version)) = (name, version)
                    && closure_names.contains(&(name, version.to_string()))
                {
                    entry.to_string().hash(identity);
                }
            }
        }
    } else {
        "lock-raw".hash(identity);
        lock.hash(identity);
    }
}

fn documentation_manifest(
    index: &MetadataIndex<'_>,
    resolver: &str,
    dev_profile: Option<&toml::Table>,
    units: &[&Unit],
    package: &Package,
    host: bool,
) -> Result<String, String> {
    let selected = units
        .iter()
        .find(|unit| unit.package == package.id && unit.host == host)
        .expect("selected unit is in closure");
    let mut first_position = HashMap::with_capacity(units.len());
    for (pos, unit) in units.iter().enumerate() {
        first_position.entry(&unit.package).or_insert(pos);
    }
    let profile_section = dev_profile_section(dev_profile, units, index);
    let mut manifest = format!(
        "[package]\nname = \"excra-doc\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
         [lib]\npath = \"lib.rs\"\n[workspace]\nresolver = {}\n\
         {profile_section}\
         [dependencies]\n\
         documented = {{ package = {}, {}, default-features = false, features = {} }}\n",
        quoted(resolver),
        quoted(&package.name),
        dependency_source(package)?,
        serde_json::to_string(&selected.features).expect("feature names serialize"),
    );
    for build in [false, true] {
        if build {
            manifest.push_str("[build-dependencies]\n");
        }
        for unit in units {
            if unit.package == package.id && unit.host == host
                || if build {
                    !unit.host
                } else {
                    !host && unit.host
                }
            {
                continue;
            }
            let dependency = index.package(&unit.package).ok_or_else(|| {
                format!(
                    "feature context package {} missing from metadata",
                    unit.package
                )
            })?;
            // Cargo requires one alias per source identity across dependency kinds.
            let alias = if unit.package == package.id {
                "documented".to_string()
            } else {
                format!("node_{}", first_position[&unit.package])
            };
            let source = dependency_source(dependency)?;
            manifest.push_str(&format!(
                "{alias} = {{ package = {}, {source}, default-features = false, features = {} }}\n",
                quoted(&dependency.name),
                serde_json::to_string(&unit.features).expect("feature names serialize"),
            ));
        }
    }
    Ok(manifest)
}

pub(crate) struct WorkspaceManifestSettings {
    pub(crate) resolver_version: String,
    pub(crate) dev_profile: Option<toml::Table>,
}

pub(crate) fn workspace_manifest_settings(
    metadata: &Metadata,
) -> Result<WorkspaceManifestSettings, String> {
    let manifest = metadata.workspace_root.join("Cargo.toml");
    let contents = fs::read_to_string(&manifest)
        .map_err(|error| format!("cannot read workspace manifest: {error}"))?;
    let manifest_table = contents
        .parse::<toml::Table>()
        .map_err(|error| format!("cannot parse workspace manifest: {error}"))?;
    let dev_profile = manifest_table
        .get("profile")
        .and_then(|profile| profile.get("dev"))
        .and_then(toml::Value::as_table)
        .cloned();
    for section in ["workspace", "package"] {
        if let Some(resolver) = manifest_table
            .get(section)
            .and_then(|section| section.get("resolver"))
            .and_then(toml::Value::as_str)
        {
            return Ok(WorkspaceManifestSettings {
                resolver_version: resolver.to_string(),
                dev_profile,
            });
        }
    }
    let edition = metadata
        .packages
        .iter()
        .find(|package| package.manifest_path == manifest)
        .map(|package| package.edition.as_str());
    let resolver_version = match edition {
        Some("2024") => "3",
        Some("2021") => "2",
        _ => "1",
    }
    .to_string();
    Ok(WorkspaceManifestSettings {
        resolver_version,
        dev_profile,
    })
}

fn dev_profile_section(
    dev_profile: Option<&toml::Table>,
    units: &[&Unit],
    index: &MetadataIndex<'_>,
) -> String {
    let Some(dev_profile) = dev_profile else {
        return String::new();
    };
    let mut filtered = dev_profile.clone();
    if let Some(toml::Value::Table(packages)) = filtered.get_mut("package") {
        packages.retain(|spec, _| profile_package_spec_matches(spec, units, index));
        if packages.is_empty() {
            filtered.remove("package");
        }
    }
    if filtered.is_empty() {
        return String::new();
    }
    let mut dev = toml::Table::new();
    dev.insert("dev".into(), toml::Value::Table(filtered));
    let mut profile = toml::Table::new();
    profile.insert("profile".into(), toml::Value::Table(dev));
    let mut rendered = profile.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    rendered
}

fn profile_package_spec_matches(spec: &str, units: &[&Unit], index: &MetadataIndex<'_>) -> bool {
    if spec == "*" {
        return true;
    }
    let (url_part, name, version) = parse_profile_package_spec(spec);
    units.iter().any(|unit| {
        let Some(package) = index.package(&unit.package) else {
            return false;
        };
        if name.is_some_and(|expected| package.name.as_str() != expected) {
            return false;
        }
        if version
            .is_some_and(|expected| !version_spec_matches(&package.version.to_string(), expected))
        {
            return false;
        }
        let Some(url) = url_part else {
            return true;
        };
        let normalized_url = normalize_spec_url(url);
        let source_matches = package.source.as_ref().is_some_and(|source| {
            let raw = source.repr.as_str();
            let stripped = raw
                .strip_prefix("registry+")
                .or_else(|| raw.strip_prefix("sparse+"))
                .or_else(|| raw.strip_prefix("git+"))
                .unwrap_or(raw);
            let base = stripped.split(['?', '#']).next().unwrap_or(stripped);
            normalize_spec_url(base) == normalized_url || normalize_spec_url(raw) == normalized_url
        });
        let path_matches = package.source.is_none()
            && url::Url::parse(url.strip_prefix("path+").unwrap_or(url))
                .ok()
                .and_then(|parsed| parsed.to_file_path().ok())
                .is_some_and(|spec_dir| {
                    package
                        .manifest_path
                        .parent()
                        .is_some_and(|dir| dir.as_std_path() == spec_dir)
                });
        source_matches || path_matches
    })
}

fn parse_profile_package_spec(spec: &str) -> (Option<&str>, Option<&str>, Option<&str>) {
    if spec.contains("://") {
        let Some((url, fragment)) = spec.split_once('#') else {
            return (Some(spec), url_last_segment(spec), None);
        };
        if let Some((name, version)) = fragment.split_once(['@', ':']) {
            return (Some(url), Some(name), Some(version));
        }
        if fragment
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            return (Some(url), url_last_segment(url), Some(fragment));
        }
        return (Some(url), Some(fragment), None);
    }
    match spec.split_once(['@', ':']) {
        Some((name, version)) => (None, Some(name), Some(version)),
        None => (None, Some(spec), None),
    }
}

fn url_last_segment(url: &str) -> Option<&str> {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    let segment = base.trim_end_matches('/').rsplit('/').next()?;
    let name = segment.strip_suffix(".git").unwrap_or(segment);
    (!name.is_empty()).then_some(name)
}

fn normalize_spec_url(url: &str) -> &str {
    let trimmed = url.trim_end_matches('/');
    trimmed.strip_suffix(".git").unwrap_or(trimmed)
}

fn version_spec_matches(actual: &str, requested: &str) -> bool {
    actual == requested
        || actual
            .strip_prefix(requested)
            .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('+'))
}

fn quoted(value: &str) -> String {
    serde_json::to_string(value).expect("strings serialize")
}

fn dependency_source(package: &Package) -> Result<String, String> {
    let Some(source) = &package.source else {
        return Ok(format!(
            "path = {}",
            quoted(
                package
                    .manifest_path
                    .parent()
                    .expect("manifest has a parent")
                    .as_str()
            )
        ));
    };
    let version = format!("version = {}", quoted(&format!("={}", package.version)));
    if let Some(index) = source.repr.strip_prefix("registry+").or_else(|| {
        source
            .repr
            .starts_with("sparse+")
            .then_some(source.repr.as_str())
    }) {
        return Ok(format!("{version}, registry-index = {}", quoted(index)));
    }
    if let Some(git) = source.repr.strip_prefix("git+") {
        let (url, query) = git_location(git)?;
        let mut source = format!("{version}, git = {}", quoted(&url));
        for (key, value) in query {
            source.push_str(&format!(", {key} = {}", quoted(&value)));
        }
        return Ok(source);
    }
    Err(format!("unsupported Cargo source: {source}"))
}

pub(crate) fn git_location(git: &str) -> Result<(String, Vec<(String, String)>), String> {
    let mut url =
        url::Url::parse(git).map_err(|error| format!("invalid Cargo git source: {error}"))?;
    let mut query = Vec::new();
    for (key, value) in url.query_pairs() {
        if !matches!(key.as_ref(), "branch" | "tag" | "rev") {
            return Err(format!("unsupported Cargo git source parameter: {key}"));
        }
        query.push((key.into_owned(), value.into_owned()));
    }
    url.set_fragment(None);
    url.set_query(None);
    Ok((url.into(), query))
}

fn collect_html_files(
    directory: &Path,
    crate_fresh: bool,
    out: &mut Vec<(u64, PathBuf)>,
) -> Result<(), String> {
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if file_type.is_dir() {
            collect_html_files(&path, crate_fresh, out)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "html")
        {
            let size = if crate_fresh {
                0
            } else {
                entry.metadata().map_or(0, |meta| meta.len())
            };
            out.push((size, path));
        }
    }
    Ok(())
}

fn convert_crate(docs: &Path, directory: &Path, crate_fresh: bool) -> Result<(), String> {
    let mut files = Vec::new();
    collect_html_files(directory, crate_fresh, &mut files)?;
    if files.len() <= 1 {
        for (_, path) in files {
            write_markdown_impl(docs, &path, crate_fresh)?;
        }
        return Ok(());
    }
    if !crate_fresh {
        // Start largest pages first to minimize parallel straggler tail.
        files.sort_unstable_by_key(|left| std::cmp::Reverse(left.0));
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(files.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let first_error = Mutex::new(None::<String>);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((_, path)) = files.get(index) else {
                        break;
                    };
                    if let Err(error) = write_markdown_impl(docs, path, crate_fresh) {
                        failed.store(true, Ordering::Relaxed);
                        let mut slot = first_error.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        break;
                    }
                }
            });
        }
    });
    if let Some(error) = first_error.into_inner().unwrap() {
        return Err(error);
    }
    Ok(())
}

fn documentation_dir(output: &str, package: &str) -> Result<(PathBuf, bool), String> {
    let mut directories = Vec::new();
    let mut invalid_html = false;
    let mut fresh = true;
    for line in output.lines() {
        let artifact: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("cannot read Cargo documentation artifact: {error}"))?;
        if artifact["reason"] == "compiler-message" {
            if let Some(rendered) = artifact["message"]["rendered"].as_str() {
                eprint!("{rendered}");
            }
            invalid_html |= artifact["package_id"] == package
                && artifact["message"]["code"]["code"] == "rustdoc::invalid_html_tags"
                && artifact["message"]["message"]
                    .as_str()
                    .is_none_or(unsafe_invalid_html_tag);
        }
        if artifact["reason"] != "compiler-artifact" || artifact["package_id"] != package {
            continue;
        }
        if let Some(files) = artifact["filenames"].as_array() {
            for path in files.iter().filter_map(serde_json::Value::as_str) {
                let path = Path::new(path);
                if path.file_name().is_some_and(|name| name == "index.html") {
                    fresh &= artifact["fresh"].as_bool().unwrap_or(false);
                    directories.push(
                        path.parent()
                            .and_then(Path::parent)
                            .ok_or_else(|| {
                                format!("invalid documentation artifact: {}", path.display())
                            })?
                            .canonicalize()
                            .map_err(|error| error.to_string())?,
                    );
                }
            }
        }
    }
    if invalid_html {
        return Err("invalid documentation HTML; cannot trust rustdoc API bindings".into());
    }
    directories.sort();
    directories.dedup();
    match directories.as_slice() {
        [docs] => Ok((docs.clone(), fresh)),
        _ => Err("expected one rustdoc HTML output directory; use --target for one target".into()),
    }
}

fn unsafe_invalid_html_tag(message: &str) -> bool {
    let Some(tag) = message
        .strip_prefix("unclosed HTML tag `")
        .and_then(|rest| rest.strip_suffix('`'))
    else {
        // Any unopened closing tag (e.g. `</div>`, `</details>`) or unexpected
        // invalid-HTML diagnostic can break out of rustdoc's docblock wrappers.
        return true;
    };
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "div"
            | "details"
            | "section"
            | "main"
            | "dl"
            | "dt"
            | "dd"
            | "nav"
            | "aside"
            | "script"
            | "style"
            | "textarea"
            | "title"
            | "xmp"
            | "iframe"
            | "noembed"
            | "noframes"
            | "plaintext"
            | "noscript"
            | "template"
            | "table"
            | "form"
            | "article"
            | "header"
            | "footer"
            | "body"
            | "html"
            | "head"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct HtmlItem {
    page: PathBuf,
    fragment: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum ItemIdentity {
    Page(HtmlItem),
    External {
        package: PackageId,
        path: Vec<String>,
        kind: String,
        fragment: Option<String>,
    },
}

fn item_identity(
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

fn source_link_cached(docs: &Path, context: &SourceContext, page: &Path) -> Option<HtmlItem> {
    let page_data = context.parsed_page(page).ok()?;
    let source = local_link(docs, page.parent()?, page_data.source_link.as_deref()?).ok()?;
    source.page.strip_prefix(docs.join("src")).ok()?;
    Some(source)
}

#[cfg(test)]
fn source_link(docs: &Path, page: &Path) -> Option<HtmlItem> {
    source_link_cached(docs, &SourceContext::default(), page)
}

fn source_file(page: &Path) -> Option<syn::File> {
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

fn rendered_code(html: &str) -> Option<String> {
    let visitor = Arc::new(Mutex::new(CodeLinks {
        raw_code: Some(String::new()),
        ..Default::default()
    }));
    convert(
        &format!("<pre><code>{html}</code></pre>"),
        ConversionOptions {
            whitespace_mode: WhitespaceMode::Strict,
            visitor: Some(visitor.clone()),
            ..Default::default()
        },
    )
    .ok()?;
    visitor.lock().ok()?.raw_code.take()
}

#[derive(Default)]
struct SourceContext {
    cfg: Option<Vec<Cfg>>,
    unit: Option<UnitKey>,
    edition_2015: bool,
    external_source: Option<PathBuf>,
    serde_crates: Vec<String>,
    cache: RefCell<SourceCache>,
}

#[derive(Default)]
struct SourceCache {
    paths: HashMap<SourceQuery, Option<SourcePath>>,
    globs: HashMap<SourceQuery, Option<HashSet<SourcePath>>>,
    files: HashMap<PathBuf, Option<Rc<syn::File>>>,
    pages: HashMap<PathBuf, Rc<ParsedPage>>,
    cycles: usize,
    #[cfg(test)]
    expansions: usize,
    #[cfg(test)]
    module_reads: usize,
}

#[derive(Clone)]
struct ModuleItems {
    file: Rc<syn::File>,
    inline_path: Vec<usize>,
}

impl ModuleItems {
    fn from_file(file: Rc<syn::File>) -> Self {
        Self {
            file,
            inline_path: Vec::new(),
        }
    }

    fn items(&self) -> &[syn::Item] {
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
struct SourceQuery {
    docs: PathBuf,
    module: PathBuf,
    absolute: bool,
    path: Vec<String>,
    namespaces: u8,
    from: Option<PathBuf>,
}

impl SourceContext {
    fn parsed_page(&self, path: &Path) -> Result<Rc<ParsedPage>, String> {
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

    fn module_source(&self, docs: &Path, path: &Path) -> Option<Rc<syn::File>> {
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

    fn module_source_html(&self, html_source: &Path) -> Option<Rc<syn::File>> {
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

    fn for_lookup(&self) -> Self {
        Self {
            cfg: self.cfg.clone(),
            unit: self.unit.clone(),
            edition_2015: self.edition_2015,
            external_source: self.external_source.clone(),
            serde_crates: self.serde_crates.clone(),
            ..Default::default()
        }
    }

    fn new(
        mut cfg: Vec<Cfg>,
        features: &[String],
        package: &Package,
        configuration: &CargoConfig,
        host: bool,
        serde_crates: Vec<String>,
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
            ..Default::default()
        }
    }

    fn matches(&self, expression: &CfgExpr) -> Option<bool> {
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

    fn enabled(&self, attributes: &[syn::Attribute]) -> Option<bool> {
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

    fn active_items(&self, items: Vec<syn::Item>) -> Vec<syn::Item> {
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

    fn complete_items(&self, items: &[syn::Item]) -> bool {
        let scope = ModuleDeriveScope::from_items(items, self);
        plain_items_in_scope(items, &scope)
            && items.iter().all(|item| {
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

fn is_crates_io_source(source: &str) -> bool {
    matches!(
        source,
        "registry+https://github.com/rust-lang/crates.io-index" | "sparse+https://index.crates.io/"
    )
}

fn is_builtin_derive_name(name: &str) -> bool {
    matches!(
        name,
        "Debug" | "Clone" | "Copy" | "PartialEq" | "Eq" | "PartialOrd" | "Ord" | "Hash" | "Default"
    )
}

fn is_plain_non_derive_attribute(attribute: &syn::Attribute) -> bool {
    [
        "doc",
        "cfg",
        "allow",
        "warn",
        "deny",
        "forbid",
        "deprecated",
        "path",
        "macro_export",
        "no_std",
        "no_main",
        "recursion_limit",
        "type_length_limit",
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
}

fn plain_attributes(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().all(|attribute| {
        is_plain_non_derive_attribute(attribute) || attribute.path().is_ident("derive")
    })
}

struct ModuleDeriveScope<'a> {
    serde_crates: &'a [String],
    has_glob_or_macro: bool,
    shadowed: HashSet<String>,
    std_derives: HashMap<String, (String, bool)>,
    serde_derives: HashMap<String, (String, bool)>,
}

impl<'a> ModuleDeriveScope<'a> {
    fn from_items(items: &'a [syn::Item], context: &'a SourceContext) -> Self {
        let mut scope = Self {
            serde_crates: &context.serde_crates,
            has_glob_or_macro: false,
            shadowed: HashSet::new(),
            std_derives: HashMap::new(),
            serde_derives: HashMap::new(),
        };
        for item in items {
            match item {
                syn::Item::Use(import) => {
                    let mut prefix = Vec::new();
                    scope.collect_use(&import.tree, &mut prefix, import.leading_colon.is_some());
                }
                syn::Item::Macro(mac) => {
                    if let Some(ident) = &mac.ident {
                        scope.shadow_name(identifier_key(&ident.to_string()).into_owned());
                    } else {
                        scope.has_glob_or_macro = true;
                    }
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

    fn shadow_name(&mut self, name: String) {
        self.std_derives.remove(&name);
        self.serde_derives.remove(&name);
        self.shadowed.insert(name);
    }

    fn collect_use(&mut self, tree: &syn::UseTree, prefix: &mut Vec<String>, leading: bool) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(identifier_key(&path.ident.to_string()).into_owned());
                self.collect_use(&path.tree, prefix, leading);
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
            syn::UseTree::Glob(_) => self.has_glob_or_macro = true,
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.collect_use(item, prefix, leading);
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

fn parse_derive_paths(attribute: &syn::Attribute) -> Option<Vec<syn::Path>> {
    attribute
        .parse_args_with(syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated)
        .ok()
        .map(|paths| paths.into_iter().collect())
}

fn has_serde_derive(attributes: &[syn::Attribute], scope: &ModuleDeriveScope<'_>) -> bool {
    attributes.iter().any(|attr| {
        attr.path().is_ident("derive")
            && parse_derive_paths(attr)
                .is_some_and(|paths| paths.iter().any(|path| scope.is_serde_derive_path(path)))
    })
}

fn safe_item_attributes(
    attributes: &[syn::Attribute],
    scope: &ModuleDeriveScope<'_>,
    require_safe_derives: bool,
) -> bool {
    let has_serde = has_serde_derive(attributes, scope);
    attributes.iter().all(|attribute| {
        if is_plain_non_derive_attribute(attribute) {
            return true;
        }
        if attribute.path().is_ident("serde") {
            return has_serde;
        }
        if attribute.path().is_ident("derive") {
            if !require_safe_derives {
                return true;
            }
            return parse_derive_paths(attribute)
                .is_some_and(|paths| paths.iter().all(|path| scope.is_safe_derive_path(path)));
        }
        false
    })
}

fn item_attributes(item: &syn::Item) -> Option<&[syn::Attribute]> {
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

fn plain_items_in_scope(items: &[syn::Item], scope: &ModuleDeriveScope<'_>) -> bool {
    items.iter().all(|item| {
        item_attributes(item).is_some_and(|attrs| {
            // Built-in standard derives and crates.io serde derives only emit
            // trait impls; unknown procedural derives can introduce bindings.
            safe_item_attributes(attrs, scope, true)
                && match item {
                    syn::Item::ForeignMod(block) => block.items.iter().all(|item| {
                        foreign_binding(item).is_some()
                            && foreign_attributes(item).is_some_and(plain_attributes)
                    }),
                    _ => true,
                }
        })
    })
}

fn foreign_attributes(item: &syn::ForeignItem) -> Option<&[syn::Attribute]> {
    Some(match item {
        syn::ForeignItem::Fn(item) => &item.attrs,
        syn::ForeignItem::Static(item) => &item.attrs,
        syn::ForeignItem::Type(item) => &item.attrs,
        syn::ForeignItem::Macro(item) => &item.attrs,
        _ => return None,
    })
}

fn foreign_binding(item: &syn::ForeignItem) -> Option<(&syn::Ident, u8, &syn::Visibility)> {
    Some(match item {
        syn::ForeignItem::Fn(item) => (&item.sig.ident, 2, &item.vis),
        syn::ForeignItem::Static(item) => (&item.ident, 2, &item.vis),
        syn::ForeignItem::Type(item) => (&item.ident, 1, &item.vis),
        _ => return None,
    })
}

fn unconditional_attributes(attributes: &[syn::Attribute]) -> bool {
    plain_attributes(attributes)
        && !attributes
            .iter()
            .any(|attribute| attribute.path().is_ident("cfg"))
}

fn procedural_macro(item: &syn::ItemFn) -> Option<(syn::Ident, &'static str)> {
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

fn declaration(item: &syn::Item) -> Option<(syn::Ident, &'static str)> {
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

fn external_source_file(source: &Path) -> Option<syn::File> {
    let syntax = syn::parse_file(&fs::read_to_string(source).ok()?).ok()?;
    unconditional_attributes(&syntax.attrs).then_some(syntax)
}

enum ExternalDefinition {
    Item(Vec<String>),
    Reexport(Vec<String>),
    OtherKind,
}

// Resolve source exports before comparing kinds. A known different kind is
// irrelevant to this page; missing or conditional evidence stays unknown.
fn external_definition(
    source: &Path,
    edition_2015: bool,
    path: &[String],
    kind: &str,
) -> Option<ExternalDefinition> {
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

fn module_items(
    docs: &Path,
    context: &SourceContext,
    module: &Path,
) -> Option<(PathBuf, ModuleItems)> {
    module_items_with_visited(docs, context, module, &mut HashSet::new())
}

fn module_items_with_visited(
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
    if !plain_attributes(&syntax.attrs) {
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
            || !plain_attributes(&module.attrs)
            || context.enabled(&module.attrs) != Some(true)
            || (context.external_source.is_some()
                && (!unconditional_attributes(&module.attrs)
                    || module.attrs.iter().any(|attr| attr.path().is_ident("path"))))
        {
            return None;
        }
        directory.push(name);
        if module.content.is_some() {
            current.inline_path.push(mod_pos);
            if let Some(dir) = &mut source_html_dir {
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
                if !plain_attributes(&syntax.attrs) {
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
                if !plain_attributes(&syntax.attrs) {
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

fn declaration_binding(item: &syn::Item) -> Option<(syn::Ident, u8, &syn::Visibility)> {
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

fn visibility_accessible(visibility: &syn::Visibility, module: &Path, from: Option<&Path>) -> bool {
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

fn struct_namespaces(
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

fn source_struct_namespaces(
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

struct ExportedMacros<'a> {
    docs: &'a Path,
    context: &'a SourceContext,
    module: PathBuf,
    name: &'a str,
    found: bool,
    complete: bool,
}

fn exported_macros<'a>(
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
        if !plain_attributes(attrs)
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
        if !plain_attributes(attrs) || self.context.enabled(attrs) != Some(true) {
            self.complete = false;
        }
    }
}

fn source_import_namespaces(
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

fn local_source_namespaces(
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
                            is_plain_non_derive_attribute(attr)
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

fn contains_glob(tree: &syn::UseTree) -> bool {
    match tree {
        syn::UseTree::Glob(_) => true,
        syn::UseTree::Path(path) => contains_glob(&path.tree),
        syn::UseTree::Group(group) => group.items.iter().any(contains_glob),
        _ => false,
    }
}

fn documented(visibility: &syn::Visibility, attrs: &[syn::Attribute]) -> bool {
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

#[derive(Default)]
struct SourceBindings {
    shadowed: u8,
    uncertain_documented: u8,
    public: u8,
    complete: u8,
    undocumented: u8,
    glob_count: usize,
}

// Source bindings still shadow globs when rustdoc omits their pages. Imports
// whose target namespaces cannot be proved conservatively block all three.
fn source_bindings(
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
            continue;
        };
        if let syn::Item::ForeignMod(block) = item {
            for item in &block.items {
                let Some(attrs) = foreign_attributes(item).filter(|attrs| plain_attributes(attrs))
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
    let mut complete = if context.complete_items(items) {
        1 | 2 | 4
    } else {
        0
    };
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

fn omitted_source_glob_namespaces(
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

fn declared_reexport(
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
                            plain_attributes(&item.attrs)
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SourcePath {
    Local(Vec<String>),
    External(Vec<String>),
}

fn resolve_source_path(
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
                || !plain_attributes(&external.attrs)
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
            return context
                .complete_items(items)
                .then_some(SourcePath::External(path));
        }
        let requested = if path.len() > 1 { 1 } else { namespaces };
        let mut aliases = Vec::new();
        let mut globs = Vec::new();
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
                        if !plain_attributes(&item.attrs)
                            || context.enabled(&item.attrs) != Some(true)
                        {
                            return None;
                        }
                        aliases.push((item.leading_colon.is_some(), target));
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
            for (absolute, alias_path) in aliases {
                let definition = resolve_source_path(
                    docs,
                    context,
                    &scope,
                    absolute,
                    alias_path,
                    requested,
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
        if implicit_external
            && !shadowed
            && !(path.len() == 1
                && base.len() == 1
                && exported_macros(docs, context, &scope, items, name).found)
        {
            return context
                .complete_items(items)
                .then_some(SourcePath::External(path));
        }
        base.push(path.remove(0));
        implicit_external = false;
    }
    Some(SourcePath::Local(base))
}

// A glob can import only proven public bindings. Empty sets mean absence;
// unknown source, inaccessible bindings, and ambiguous aliases stay uncertain.
fn source_glob_bindings(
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

fn scope_shadows_external(items: &[syn::Item], name: &str, namespaces: u8) -> bool {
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
enum ImportKind {
    Named,
    SelfOnly,
    Glob,
}

impl ImportKind {
    fn namespaces(self) -> u8 {
        if self == Self::SelfOnly { 1 } else { 1 | 2 | 4 }
    }
}

fn reexport_targets(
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

impl HtmlItem {
    fn new(page: PathBuf) -> Self {
        Self {
            page,
            fragment: None,
        }
    }

    fn kind(&self) -> Option<&str> {
        self.fragment
            .as_deref()
            .and_then(|fragment| fragment.split('.').next())
            .or_else(|| page_kind(&self.page))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Reexport {
    id: String,
    href: Option<String>,
    label: String,
    code: String,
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

struct ParsedPage {
    links: HashMap<String, usize>,
    reexports: Vec<Reexport>,
    globs: Vec<Option<String>>,
    variants: HashSet<String>,
    identity_links: Vec<(String, String)>,
    source_link: Option<String>,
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

impl ParsedPage {
    fn new(html: &str) -> Result<Self, String> {
        let visitor = Arc::new(Mutex::new(ExportBindings::default()));
        convert(
            html,
            ConversionOptions {
                extract_metadata: false,
                visitor: Some(visitor.clone()),
                ..Default::default()
            },
        )
        .map_err(|error| format!("cannot parse rustdoc bindings: {error}"))?;
        let bindings = std::mem::take(
            &mut *visitor
                .lock()
                .map_err(|error| format!("cannot read rustdoc bindings: {error}"))?,
        );
        Ok(Self {
            links: bindings.links,
            reexports: bindings.reexports,
            globs: bindings.globs,
            variants: bindings.variants,
            identity_links: bindings.identity_links,
            source_link: bindings.source_link,
        })
    }
}

#[derive(Debug, Default)]
struct ExportBindings {
    content_depth: Option<usize>,
    heading_depth: Option<usize>,
    source_heading_depth: Option<usize>,
    table_depth: Option<usize>,
    variants_depth: Option<usize>,
    synthetic_depth: Option<usize>,
    implementation_header_depth: Option<usize>,
    row_id: Option<String>,
    row_href: Option<String>,
    row_label: String,
    links: HashMap<String, usize>,
    reexports: Vec<Reexport>,
    globs: Vec<Option<String>>,
    variants: HashSet<String>,
    identity_links: Vec<(String, String)>,
    source_link: Option<String>,
}

impl HtmlVisitor for ExportBindings {
    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        let class = ctx
            .attributes()
            .get("class")
            .map(String::as_str)
            .unwrap_or("");
        let has_class = |name| class.split_whitespace().any(|part| part == name);
        // Documentation may contain arbitrary HTML, including forged tables.
        if has_class("docblock")
            || matches!(
                ctx.tag_name.as_ref(),
                "head" | "script" | "style" | "dd" | "nav" | "aside"
            )
        {
            return VisitResult::Skip;
        }
        if ctx.tag_name == "section"
            && ctx
                .attributes()
                .get("id")
                .is_some_and(|id| id == "main-content")
        {
            self.content_depth = Some(ctx.depth);
        } else if self
            .content_depth
            .is_some_and(|depth| ctx.depth == depth + 1)
        {
            if ctx.tag_name == "div" && has_class("main-heading") {
                self.heading_depth = Some(ctx.depth);
            } else if ctx.tag_name == "dl" && has_class("item-table") {
                self.table_depth = Some(ctx.depth);
            } else if ctx.tag_name == "div" && has_class("variants") {
                self.variants_depth = Some(ctx.depth);
            } else if ctx.tag_name == "div"
                && ctx
                    .attributes()
                    .get("id")
                    .is_some_and(|id| id == "synthetic-implementations-list")
            {
                self.synthetic_depth = Some(ctx.depth);
            } else {
                // Skip method/trait implementation lists and declarations not needed here.
                return VisitResult::Skip;
            }
        } else if ctx.tag_name == "span"
            && has_class("sub-heading")
            && self
                .heading_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
        {
            self.source_heading_depth = Some(ctx.depth);
        } else if ctx.tag_name == "a"
            && has_class("src")
            && self
                .source_heading_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
        {
            self.source_link = ctx.attributes().get("href").cloned();
        } else if ctx.tag_name == "h3"
            && has_class("code-header")
            && self
                .synthetic_depth
                .is_some_and(|depth| ctx.depth == depth + 2)
        {
            self.implementation_header_depth = Some(ctx.depth);
        } else if ctx.tag_name == "a"
            && self
                .implementation_header_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
            && let Some(href) = ctx.attributes().get("href")
        {
            // Inlined nominal types retain their self-type links in auto impls.
            self.identity_links.push((class.into(), href.clone()));
        } else if ctx.tag_name == "dt"
            && self.table_depth.is_some_and(|depth| ctx.depth == depth + 1)
        {
            self.row_id = ctx.attributes().get("id").cloned();
            self.row_href = None;
            self.row_label.clear();
        } else if ctx.tag_name == "section"
            && has_class("variant")
            && self
                .variants_depth
                .is_some_and(|depth| ctx.depth == depth + 1)
            && let Some(name) = ctx
                .attributes()
                .get("id")
                .and_then(|id| id.strip_prefix("variant."))
        {
            self.variants.insert(name.to_string());
        }
        VisitResult::Continue
    }

    fn visit_link(
        &mut self,
        ctx: &NodeContext<'_>,
        href: &str,
        text: &str,
        _: Option<&str>,
    ) -> VisitResult {
        if self.table_depth.is_some_and(|depth| ctx.depth > depth + 1) {
            if self.row_href.is_none() {
                self.row_href = Some(href.to_string());
                self.row_label = text.to_string();
                // Keep the declaration parseable for extern-crate and re-export rows.
                return VisitResult::Custom(text.to_string());
            }
            if self
                .row_id
                .as_deref()
                .is_some_and(|id| id.starts_with("reexport."))
            {
                return VisitResult::Custom(text.to_string());
            }
        }
        VisitResult::Continue
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>, output: &str) -> VisitResult {
        if ctx.tag_name == "dt" && self.table_depth.is_some_and(|depth| ctx.depth == depth + 1) {
            let href = self.row_href.take();
            let clean = output.trim().trim_matches('`').trim();
            if self.row_id.is_none()
                && let Some(rest) = clean
                    .strip_prefix("pub extern crate ")
                    .and_then(|row| row.strip_suffix(';'))
            {
                if self.row_label == "self"
                    && href
                        .as_deref()
                        .is_some_and(|href| href == "index.html" || href.ends_with("/index.html"))
                    && let Some(alias) = rest.strip_prefix("self as ")
                {
                    self.row_id = Some(format!("reexport.{}", identifier_key(alias.trim())));
                } else if let Ok(syn::Item::ExternCrate(ec)) = syn::parse_str::<syn::Item>(clean)
                    && ec.ident != "self"
                {
                    let bound = match &ec.rename {
                        Some((_, alias)) if alias == "_" => None,
                        Some((_, alias)) => Some(alias.to_string()),
                        None => Some(ec.ident.to_string()),
                    };
                    if let Some(bound) = bound {
                        self.row_id = Some(format!("reexport.{}", identifier_key(&bound)));
                    }
                }
            }
            if output.contains("::*;") {
                self.globs.push(href);
            } else if let Some(id) = self.row_id.take().filter(|id| id.starts_with("reexport.")) {
                self.reexports.push(Reexport {
                    id,
                    href,
                    label: std::mem::take(&mut self.row_label),
                    code: clean.to_string(),
                });
            } else if let Some(href) = href {
                *self.links.entry(href).or_default() += 1;
            }
        }
        if self.table_depth == Some(ctx.depth) {
            self.table_depth = None;
        }
        if self.variants_depth == Some(ctx.depth) {
            self.variants_depth = None;
        }
        if self.synthetic_depth == Some(ctx.depth) {
            self.synthetic_depth = None;
        }
        if self.implementation_header_depth == Some(ctx.depth) {
            self.implementation_header_depth = None;
        }
        if self.content_depth == Some(ctx.depth) {
            self.content_depth = None;
        }
        if self.heading_depth == Some(ctx.depth) {
            self.heading_depth = None;
        }
        if self.source_heading_depth == Some(ctx.depth) {
            self.source_heading_depth = None;
        }
        VisitResult::Continue
    }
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
    fn new(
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

fn is_external_url(href: &str) -> bool {
    href.starts_with("http://") || href.starts_with("https://")
}

fn parse_reexport_code(code: &str) -> Option<(bool, Vec<String>, bool)> {
    let clean = code.trim().trim_matches('`').trim();
    match syn::parse_str::<syn::Item>(clean).ok()? {
        syn::Item::ExternCrate(ec) => {
            if ec.ident == "self" {
                return None;
            }
            Some((
                true,
                vec![identifier_key(&ec.ident.to_string()).into_owned()],
                true,
            ))
        }
        syn::Item::Use(item_use) => {
            let mut segments = Vec::new();
            let mut tree = &item_use.tree;
            loop {
                match tree {
                    syn::UseTree::Path(path) => {
                        segments.push(identifier_key(&path.ident.to_string()).into_owned());
                        tree = &path.tree;
                    }
                    syn::UseTree::Name(name) => {
                        if name.ident != "self" {
                            segments.push(identifier_key(&name.ident.to_string()).into_owned());
                        }
                        break;
                    }
                    syn::UseTree::Rename(rename) => {
                        if rename.ident != "self" {
                            segments.push(identifier_key(&rename.ident.to_string()).into_owned());
                        }
                        break;
                    }
                    syn::UseTree::Glob(_) | syn::UseTree::Group(_) => return None,
                }
            }
            if segments.is_empty() || matches!(segments[0].as_str(), "crate" | "self" | "super") {
                return None;
            }
            Some((item_use.leading_colon.is_some(), segments, false))
        }
        _ => None,
    }
}

fn extract_item_decl(html: &str) -> Option<&str> {
    html.split_once("<pre class=\"rust item-decl\">")
        .and_then(|(_, declaration)| declaration.split_once("</pre>"))
        .map(|(declaration, _)| declaration)
}

fn item_namespaces(item: &HtmlItem, declaration: &str) -> Result<u8, String> {
    Ok(match item.kind() {
        Some("struct" | "variant") => {
            let constructor = if let Some(name) = item
                .fragment
                .as_deref()
                .and_then(|fragment| fragment.strip_prefix("variant."))
            {
                let code = rendered_code(
                    declaration
                        .trim()
                        .strip_prefix("<code>")
                        .and_then(|code| code.strip_suffix("</code>"))
                        .unwrap_or(declaration),
                )
                .ok_or_else(|| {
                    format!(
                        "cannot parse rustdoc enum declaration in {}",
                        item.page.display()
                    )
                })?;
                // Rustdoc may render raw identifiers without `r#`. Attribute
                // markup is decoded before inspecting the variant's shape.
                !code.lines().any(|line| {
                    let line = line.trim_start();
                    line.strip_prefix(name)
                        .or_else(|| line.strip_prefix(&format!("r#{name}")))
                        .is_some_and(|tail| tail.trim_start().starts_with('{'))
                })
            } else {
                declaration.trim_end().ends_with(";</code>")
                    && !declaration.contains("/* private fields */")
                    && !declaration.contains("non_exhaustive")
            };
            // Unit and tuple constructors also occupy the value namespace.
            if constructor { 1 | 2 } else { 1 }
        }
        Some(kind) => kind_namespace(kind),
        None => 2,
    })
}

fn page_kind(page: &Path) -> Option<&str> {
    page.file_name()?.to_str()?.split('.').next()
}

fn kind_namespace(kind: &str) -> u8 {
    if type_kind(kind) {
        1
    } else if matches!(kind, "macro" | "attr" | "derive") {
        4
    } else {
        2
    }
}

fn type_kind(kind: &str) -> bool {
    matches!(
        kind,
        "index"
            | "struct"
            | "enum"
            | "union"
            | "trait"
            | "type"
            | "traitalias"
            | "primitive"
            | "variant"
    )
}

enum ResolvedHtml {
    Canonical(String),
    Redirect(PathBuf),
}

fn follow_redirect_with_html(docs: &Path, page: &Path) -> Result<ResolvedHtml, String> {
    let html = read_html(page)?;
    if html.contains("<main") {
        return Ok(ResolvedHtml::Canonical(html));
    }
    let mut visited = HashSet::from([page.to_path_buf()]);
    let href = html
        .split_once("URL=")
        .and_then(|(_, tail)| tail.split('"').next())
        .ok_or_else(|| format!("{} is not a rustdoc HTML page", page.display()))?;
    let mut item = local_link(docs, page.parent().expect("page has a parent"), href)?;
    loop {
        let html = read_html(&item.page)?;
        if html.contains("<main") {
            return Ok(ResolvedHtml::Redirect(item.page));
        }
        if !visited.insert(item.page.clone()) {
            return Err("cycle in rustdoc HTML redirects".into());
        }
        let href = html
            .split_once("URL=")
            .and_then(|(_, tail)| tail.split('"').next())
            .ok_or_else(|| format!("{} is not a rustdoc HTML page", item.page.display()))?;
        let next = local_link(docs, item.page.parent().expect("page has a parent"), href)?;
        item = HtmlItem {
            page: next.page,
            fragment: next.fragment.or(item.fragment),
        };
    }
}

#[cfg(test)]
fn follow_item_redirect(docs: &Path, item: &HtmlItem) -> Result<HtmlItem, String> {
    let mut item = item.clone();
    let mut visited = HashSet::new();
    loop {
        let html = read_html(&item.page)?;
        if html.contains("<main") {
            return Ok(item);
        }
        if !visited.insert(item.page.clone()) {
            return Err("cycle in rustdoc HTML redirects".into());
        }
        let href = html
            .split_once("URL=")
            .and_then(|(_, tail)| tail.split('"').next())
            .ok_or_else(|| format!("{} is not a rustdoc HTML page", item.page.display()))?;
        let next = local_link(docs, item.page.parent().expect("page has a parent"), href)?;
        item = HtmlItem {
            page: next.page,
            fragment: next.fragment.or(item.fragment),
        };
    }
}

fn attribute<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    html.split_once(&format!("{name}=\""))?.1.split('"').next()
}

fn local_link(docs: &Path, directory: &Path, href: &str) -> Result<HtmlItem, String> {
    if is_external_url(href) {
        return Err(format!(
            "rustdoc link '{href}' is unavailable (points outside local crate documentation)"
        ));
    }
    let (path, fragment) = match href.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment.to_string())),
        None => (href, None),
    };
    let path = directory.join(path);
    let path = path
        .canonicalize()
        .map_err(|error| format!("rustdoc link '{href}' is unavailable: {error}"))?;
    if !path.starts_with(docs) {
        return Err(format!(
            "rustdoc link '{href}' leaves the local documentation"
        ));
    }
    Ok(HtmlItem {
        page: path,
        fragment,
    })
}

fn read_html(page: &Path) -> Result<String, String> {
    fs::read_to_string(page)
        .map_err(|error| format!("cannot read rustdoc HTML {}: {error}", page.display()))
}

pub(crate) fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().expect("file has a parent"))?;
    write(temporary.as_file_mut())?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn write_markdown(docs: &Path, page: &Path) -> Result<PathBuf, String> {
    write_markdown_impl(docs, page, false).map(|written| written.markdown)
}

struct WrittenMarkdown {
    markdown: PathBuf,
    content: Option<String>,
    html: Option<String>,
    redirect: bool,
}

fn markdown_is_fresh(page: &Path, markdown: &Path) -> bool {
    let (Ok(html), Ok(md)) = (fs::metadata(page), fs::metadata(markdown)) else {
        return false;
    };
    if !md.is_file() || md.len() == 0 {
        return false;
    }
    matches!((html.modified(), md.modified()), (Ok(html), Ok(md)) if md >= html)
}

fn write_markdown_impl(
    docs: &Path,
    page: &Path,
    crate_fresh: bool,
) -> Result<WrittenMarkdown, String> {
    let markdown = page.with_extension("md");
    if crate_fresh && markdown_is_fresh(page, &markdown) {
        return Ok(WrittenMarkdown {
            markdown,
            content: None,
            html: None,
            redirect: false,
        });
    }
    let (content, html, redirect) = match follow_redirect_with_html(docs, page)? {
        ResolvedHtml::Redirect(source) => {
            let relative = url::Url::from_file_path(&markdown)
                .ok()
                .zip(url::Url::from_file_path(source.with_extension("md")).ok())
                .and_then(|(base, target)| base.make_relative(&target))
                .ok_or_else(|| {
                    format!("cannot link {} to canonical Markdown", markdown.display())
                })?;
            let content = format!("[Open the canonical documentation](<{relative}>)\n");
            if fs::read_to_string(&markdown).is_ok_and(|saved| saved == content) {
                return Ok(WrittenMarkdown {
                    markdown,
                    content: Some(content),
                    html: None,
                    redirect: true,
                });
            }
            (content, None, true)
        }
        ResolvedHtml::Canonical(html) => {
            if markdown_is_fresh(page, &markdown) {
                return Ok(WrittenMarkdown {
                    markdown,
                    content: None,
                    html: Some(html),
                    redirect: false,
                });
            }
            let content = markdown_content_from_html(page, &html)?;
            (content, Some(html), false)
        }
    };
    atomic_write(&markdown, |file| file.write_all(content.as_bytes()))
        .map_err(|error| format!("cannot write {}: {error}", markdown.display()))?;
    Ok(WrittenMarkdown {
        markdown,
        content: Some(content),
        html,
        redirect,
    })
}

fn ensure_markdown_pages(
    docs: &Path,
    pages: &[PathBuf],
    crate_fresh: bool,
    filter: &SectionFilter,
) -> Result<HashMap<PathBuf, PageMarkdown>, String> {
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for page in pages {
        if seen.insert(page) {
            unique.push(page);
        }
    }
    if unique.len() <= 1 {
        let mut map = HashMap::with_capacity(unique.len());
        for page in unique {
            map.insert(
                page.clone(),
                ensure_markdown_content(docs, page, crate_fresh, filter)?,
            );
        }
        return Ok(map);
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(unique.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let results = Mutex::new(HashMap::with_capacity(unique.len()));
    let error = Mutex::new(None::<String>);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&page) = unique.get(index) else {
                        break;
                    };
                    match ensure_markdown_content(docs, page, crate_fresh, filter) {
                        Ok(loaded) => {
                            results.lock().unwrap().insert(page.clone(), loaded);
                        }
                        Err(message) => {
                            failed.store(true, Ordering::Relaxed);
                            let mut slot = error.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(message);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(message) = error.into_inner().unwrap() {
        return Err(message);
    }
    Ok(results.into_inner().unwrap())
}

fn ensure_markdown_content(
    docs: &Path,
    page: &Path,
    crate_fresh: bool,
    filter: &SectionFilter,
) -> Result<PageMarkdown, String> {
    let written = write_markdown_impl(docs, page, crate_fresh)?;
    if !filter.is_filtered() || written.redirect {
        let content = match written.content {
            Some(content) => content,
            None => fs::read_to_string(&written.markdown)
                .map_err(|error| format!("cannot read {}: {error}", written.markdown.display()))?,
        };
        return Ok(PageMarkdown {
            markdown: written.markdown,
            content,
            filtered: false,
            included_sections: Vec::new(),
            omitted_sections: Vec::new(),
        });
    }
    let html = match written.html {
        Some(html) => html,
        None => match follow_redirect_with_html(docs, page)? {
            ResolvedHtml::Redirect(_) => {
                let content = match written.content {
                    Some(content) => content,
                    None => fs::read_to_string(&written.markdown).map_err(|error| {
                        format!("cannot read {}: {error}", written.markdown.display())
                    })?,
                };
                return Ok(PageMarkdown {
                    markdown: written.markdown,
                    content,
                    filtered: false,
                    included_sections: Vec::new(),
                    omitted_sections: Vec::new(),
                });
            }
            ResolvedHtml::Canonical(html) => html,
        },
    };
    let filtered = markdown_sections_from_html(page, &html, filter)?;
    Ok(PageMarkdown {
        markdown: written.markdown,
        content: filtered.content,
        filtered: true,
        included_sections: filtered.included_sections,
        omitted_sections: filtered.omitted_sections,
    })
}

#[derive(Debug)]
struct FilteredMarkdown {
    content: String,
    included_sections: Vec<Section>,
    omitted_sections: Vec<Section>,
}

fn markdown_content_from_html(page: &Path, html: &str) -> Result<String, String> {
    let main = html
        .split_once("<main>")
        .and_then(|(_, main)| main.rsplit_once("</main>").map(|(content, _)| content))
        .ok_or_else(|| format!("{} has no rustdoc main content", page.display()))?;
    let options = ConversionOptions {
        whitespace_mode: WhitespaceMode::Strict,
        heading_style: HeadingStyle::Atx,
        code_block_style: CodeBlockStyle::Backticks,
        code_language: "rust".into(),
        extract_metadata: false,
        visitor: Some(Arc::new(Mutex::new(CodeLinks {
            skip_ui: true,
            ..Default::default()
        }))),
        ..Default::default()
    };
    let content = convert(main, options)
        .map_err(|error| format!("cannot convert {}: {error}", page.display()))?
        .content
        .ok_or_else(|| format!("no Markdown returned for {}", page.display()))?;
    if content.trim().is_empty() {
        return Err(format!("empty Markdown returned for {}", page.display()));
    }
    Ok(content)
}

fn markdown_sections_from_html(
    page: &Path,
    html: &str,
    filter: &SectionFilter,
) -> Result<FilteredMarkdown, String> {
    let main = html
        .split_once("<main>")
        .and_then(|(_, main)| main.rsplit_once("</main>").map(|(content, _)| content))
        .ok_or_else(|| format!("{} has no rustdoc main content", page.display()))?;
    let visitor = Arc::new(Mutex::new(CodeLinks {
        skip_ui: true,
        section_filter: Some(SectionFilterState::new(filter.clone())),
        ..Default::default()
    }));
    let visitor_handle: Arc<Mutex<dyn HtmlVisitor>> =
        Arc::clone(&visitor) as Arc<Mutex<dyn HtmlVisitor>>;
    let options = ConversionOptions {
        whitespace_mode: WhitespaceMode::Strict,
        heading_style: HeadingStyle::Atx,
        code_block_style: CodeBlockStyle::Backticks,
        code_language: "rust".into(),
        extract_metadata: false,
        visitor: Some(visitor_handle),
        ..Default::default()
    };
    let mut content = convert(main, options)
        .map_err(|error| format!("cannot convert {}: {error}", page.display()))?
        .content
        .ok_or_else(|| format!("no Markdown returned for {}", page.display()))?;
    let state = visitor
        .lock()
        .unwrap()
        .section_filter
        .take()
        .expect("section filter state is present");
    if !state.saw_main_content {
        return Err(format!(
            "{} has no rustdoc main-content section",
            page.display()
        ));
    }
    let trimmed_end = content.trim_end();
    if trimmed_end.is_empty() {
        return Err(format!("empty Markdown returned for {}", page.display()));
    }
    content.truncate(trimmed_end.len());
    content.push('\n');
    Ok(FilteredMarkdown {
        content,
        included_sections: state.included_sections,
        omitted_sections: state.omitted_sections,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveSection {
    Known(Section),
    Unknown,
}

#[derive(Debug)]
struct SectionFilterState {
    filter: SectionFilter,
    saw_main_content: bool,
    content_depth: Option<usize>,
    current_section: Option<ActiveSection>,
    big_toggle_depth: Option<usize>,
    big_toggle_included: bool,
    included_sections: Vec<Section>,
    omitted_sections: Vec<Section>,
}

impl SectionFilterState {
    fn new(filter: SectionFilter) -> Self {
        Self {
            filter,
            saw_main_content: false,
            content_depth: None,
            current_section: None,
            big_toggle_depth: None,
            big_toggle_included: true,
            included_sections: Vec::new(),
            omitted_sections: Vec::new(),
        }
    }

    fn record_and_check(&mut self, section: Section) -> bool {
        let included = self.filter.includes(section);
        let list = if included {
            &mut self.included_sections
        } else {
            &mut self.omitted_sections
        };
        if !list.contains(&section) {
            list.push(section);
        }
        included
    }

    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        let class = ctx
            .attributes()
            .get("class")
            .map(String::as_str)
            .unwrap_or("");
        let has_class = |name: &str| class.split_whitespace().any(|part| part == name);

        let Some(content_depth) = self.content_depth else {
            if ctx.tag_name == "section"
                && ctx
                    .attributes()
                    .get("id")
                    .is_some_and(|id| id == "main-content")
            {
                self.saw_main_content = true;
                self.content_depth = Some(ctx.depth);
            }
            return VisitResult::Continue;
        };

        if ctx.depth == content_depth + 1 {
            self.big_toggle_depth = None;
            self.big_toggle_included = true;

            if ctx.tag_name == "script" {
                return VisitResult::Skip;
            }
            if ctx.tag_name == "div" && has_class("main-heading") {
                self.current_section = None;
                return VisitResult::Continue;
            }
            if ctx.tag_name == "pre" && has_class("item-decl") {
                let section =
                    if self.current_section == Some(ActiveSection::Known(Section::AliasedType)) {
                        Section::AliasedType
                    } else {
                        self.current_section = None;
                        Section::Declaration
                    };
                return if self.record_and_check(section) {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if (ctx.tag_name == "span" && has_class("item-info"))
                || (ctx.tag_name == "div" && has_class("impl-restriction"))
            {
                let included = match self.current_section {
                    Some(ActiveSection::Known(section)) => self.filter.includes(section),
                    Some(ActiveSection::Unknown) => self.filter.includes_unknown(),
                    None => self.record_and_check(Section::Declaration),
                };
                return if included {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.tag_name == "details" && has_class("top-doc") {
                self.current_section = None;
                return if self.record_and_check(Section::Doc) {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.tag_name == "details" && has_class("big-toggle") {
                self.current_section = None;
                self.big_toggle_depth = Some(ctx.depth);
                self.big_toggle_included = true;
                return VisitResult::Continue;
            }
            if ctx.tag_name == "h2" && has_class("section-header") {
                let active = ctx
                    .attributes()
                    .get("id")
                    .and_then(|id| Section::from_rustdoc_id(id))
                    .map_or(ActiveSection::Unknown, ActiveSection::Known);
                self.current_section = Some(active);
                let included = match active {
                    ActiveSection::Known(section) => self.record_and_check(section),
                    ActiveSection::Unknown => self.filter.includes_unknown(),
                };
                return if included {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }

            let included = match self.current_section {
                Some(ActiveSection::Known(section)) => self.filter.includes(section),
                Some(ActiveSection::Unknown) => self.filter.includes_unknown(),
                None => true,
            };
            if !included {
                return VisitResult::Skip;
            }
            if self.filter.signatures_only && ctx.tag_name == "div" && has_class("docblock") {
                return VisitResult::Skip;
            }
            return VisitResult::Continue;
        }

        if let Some(big_depth) = self.big_toggle_depth {
            if ctx.depth == big_depth + 2 && ctx.tag_name == "h2" && has_class("section-header") {
                let active = ctx
                    .attributes()
                    .get("id")
                    .and_then(|id| Section::from_rustdoc_id(id))
                    .map_or(ActiveSection::Unknown, ActiveSection::Known);
                let included = match active {
                    ActiveSection::Known(section) => self.record_and_check(section),
                    ActiveSection::Unknown => self.filter.includes_unknown(),
                };
                self.big_toggle_included = included;
                return if included {
                    VisitResult::Continue
                } else {
                    VisitResult::Skip
                };
            }
            if ctx.depth == big_depth + 1 && !self.big_toggle_included {
                return VisitResult::Skip;
            }
        }

        if self.filter.signatures_only && ctx.tag_name == "div" && has_class("docblock") {
            return VisitResult::Skip;
        }
        VisitResult::Continue
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>) -> Option<VisitResult> {
        if self.content_depth == Some(ctx.depth) {
            self.content_depth = None;
            self.current_section = None;
            self.big_toggle_depth = None;
            self.big_toggle_included = true;
            return None;
        }
        if self.big_toggle_depth == Some(ctx.depth) {
            let included = self.big_toggle_included;
            self.big_toggle_depth = None;
            self.big_toggle_included = true;
            if !included {
                return Some(VisitResult::Custom(String::new()));
            }
        }
        None
    }
}

// Rustdoc links type names inside signatures. Keep their text inside code.
#[derive(Debug, Default)]
struct CodeLinks {
    depth: usize,
    link_text: Option<String>,
    raw_code: Option<String>,
    skip_ui: bool,
    section_filter: Option<SectionFilterState>,
}

fn excluded_ui(ctx: &NodeContext<'_>) -> bool {
    if matches!(
        ctx.tag_name.as_ref(),
        "nav" | "rustdoc-topbar" | "button" | "rustdoc-toolbar"
    ) {
        return true;
    }
    if let Some(classes) = ctx.attributes().get("class") {
        let has = |name| classes.split_whitespace().any(|class| class == name);
        if has("sidebar-resizer") || has("skip-main-content") || has("hideme") {
            return true;
        }
        if ctx.tag_name == "a" && has("anchor") {
            return true;
        }
    }
    false
}

impl HtmlVisitor for CodeLinks {
    fn visit_code_block(
        &mut self,
        _: &NodeContext<'_>,
        _: Option<&str>,
        code: &str,
    ) -> VisitResult {
        if let Some(raw_code) = &mut self.raw_code {
            // Source recovery needs decoded code before Markdown adds fences
            // or normalizes final line breaks.
            raw_code.clear();
            raw_code.push_str(code);
            VisitResult::Skip
        } else {
            VisitResult::Continue
        }
    }

    fn visit_heading(
        &mut self,
        ctx: &NodeContext<'_>,
        level: u32,
        text: &str,
        _: Option<&str>,
    ) -> VisitResult {
        if code_node(ctx) {
            let delimiter = "`".repeat(
                text.split(|character| character != '`')
                    .map(str::len)
                    .max()
                    .unwrap_or(0)
                    + 1,
            );
            VisitResult::Custom(format!(
                "\n\n{} {delimiter}{text}{delimiter}\n\n",
                "#".repeat(level as usize)
            ))
        } else {
            VisitResult::Continue
        }
    }

    fn visit_element_start(&mut self, ctx: &NodeContext<'_>) -> VisitResult {
        if self.skip_ui && excluded_ui(ctx) {
            return VisitResult::Skip;
        }
        if let Some(state) = &mut self.section_filter {
            match state.visit_element_start(ctx) {
                VisitResult::Continue => {}
                other => return other,
            }
        }
        if code_node(ctx) {
            self.depth += 1;
        }
        if self.depth > 0 && ctx.tag_name == "a" {
            if ctx.attributes().contains_key("data-notable-ty") {
                return VisitResult::Skip;
            }
            self.link_text = Some(String::new());
        }
        VisitResult::Continue
    }

    fn visit_text(&mut self, _: &NodeContext<'_>, text: &str) -> VisitResult {
        if let Some(link_text) = &mut self.link_text {
            link_text.push_str(text);
        }
        VisitResult::Continue
    }

    fn visit_summary(&mut self, _: &NodeContext<'_>, text: &str) -> VisitResult {
        if self.skip_ui && (text.starts_with('#') || text.contains("\n#")) {
            VisitResult::Custom(format!("\n\n{text}\n\n"))
        } else {
            VisitResult::Continue
        }
    }

    fn visit_element_end(&mut self, ctx: &NodeContext<'_>, output: &str) -> VisitResult {
        if ctx.tag_name == "a" {
            self.link_text = None;
        }
        if code_node(ctx) {
            self.depth -= 1;
        }
        if let Some(state) = &mut self.section_filter
            && let Some(result) = state.visit_element_end(ctx)
        {
            return result;
        }
        if self.skip_ui && section_header_span(ctx) {
            let trimmed = output.trim();
            if !trimmed.is_empty() {
                return VisitResult::Custom(format!("\n\n{trimmed}\n\n"));
            }
        }
        VisitResult::Continue
    }

    fn visit_link(
        &mut self,
        _: &NodeContext<'_>,
        _: &str,
        text: &str,
        _: Option<&str>,
    ) -> VisitResult {
        if self.depth > 0 {
            VisitResult::Custom(self.link_text.take().unwrap_or_else(|| text.into()))
        } else {
            VisitResult::Continue
        }
    }
}

fn section_header_span(ctx: &NodeContext<'_>) -> bool {
    ctx.tag_name == "span"
        && ctx.attributes().get("class").is_some_and(|classes| {
            classes
                .split_whitespace()
                .any(|class| class == "section-header")
        })
}

fn code_node(ctx: &NodeContext<'_>) -> bool {
    matches!(ctx.tag_name.as_ref(), "pre" | "code")
        || ctx.attributes().get("class").is_some_and(|classes| {
            classes
                .split_whitespace()
                .any(|class| class == "code-header")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_header(href: &str) -> String {
        format!(
            "<div class=\"main-heading\"><span class=\"sub-heading\"><a class=\"src\" href=\"{href}\">Source</a></span></div>"
        )
    }

    fn write_source(docs: &Path, source: &str) {
        fs::create_dir_all(docs.join("src")).unwrap();
        let source = source
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        fs::write(
            docs.join("src/source.rs.html"),
            format!("<body class=\"rustdoc src\"><main><section id=\"main-content\"><pre class=\"rust\"><code>{source}</code></pre></section></main></body>"),
        )
        .unwrap();
    }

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
    fn recovered_source_preserves_backticks_entities_and_line_breaks() {
        let dir = tempfile::TempDir::new().unwrap();
        for source in [
            "//! ```rust\n//! let x = 1;\n//! ```\npub struct Item;\n",
            "const TEXT: &str = \"``` &lt; < > & ```````\";\n\n",
            "\n\n    pub struct Indented;\n\n\n",
            "pub struct NoFinalNewline;",
            "",
        ] {
            let html = source
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            assert_eq!(
                rendered_code(&format!("<span class=\"kw\">{html}</span>")),
                Some(source.to_string()),
                "{source:?}",
            );
            write_source(dir.path(), source);
            assert!(
                source_file(&dir.path().join("src/source.rs.html")).is_some(),
                "{source:?}"
            );
        }
        assert_eq!(
            rendered_code("pub fn <a href=\"fn.item.html\">item</a>() {}\n"),
            Some("pub fn item() {}\n".into()),
        );
    }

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
    fn export_metadata_excludes_documentation_and_navigation_links() {
        let page = ParsedPage::new(
            r#"
<aside><section id="main-content"><dl class="item-table"><dt><a href="struct.Navigation.html">Navigation</a></dt></dl></section></aside>
<main><section id="main-content">
<div class="docblock"><dl class="item-table"><dt><a href="struct.Prose.html">Prose</a></dt></dl><div class="variants"><section class="variant" id="variant.Fake"></section></div></div>
<dl class="item-table">
<dt><a href="struct.Real.html">Real</a></dt>
<dd><dl class="item-table"><dt id="reexport.Fake"><a href="struct.Summary.html">Summary</a></dt></dl></dd>
<dt id="reexport.Alias"><code>pub use <a href="struct.Other.html">Other</a> as Alias;</code></dt>
<dt><code>pub use <a href="exports/index.html">exports</a>::*;</code></dt>
</dl>
<div class="variants"><section id="variant.Present" class="variant"></section><div class="docblock"><section id="variant.Forged" class="variant"></section></div></div>
</section></main>
"#,
        )
        .unwrap();
        assert_eq!(
            page.links,
            HashMap::from([("struct.Real.html".to_string(), 1)])
        );
        assert_eq!(
            page.reexports,
            [Reexport {
                id: "reexport.Alias".to_string(),
                href: Some("struct.Other.html".to_string()),
                label: "Other".to_string(),
                code: "pub use Other as Alias;".to_string(),
            }]
        );
        assert_eq!(page.globs, [Some("exports/index.html".to_string())]);
        assert_eq!(page.variants, HashSet::from(["Present".to_string()]));
    }

    #[test]
    fn identity_metadata_uses_only_rustdoc_auto_implementations() {
        let forged = r#"<div id="synthetic-implementations-list"><section class="impl"><h3 class="code-header"><a class="struct" href="struct.Forged.html">Forged</a></h3></section></div><script src="../trait.impl/fixture/trait.Forged.js"></script>"#;
        let mut html = format!("<head>{forged}</head>");
        for wrapper in ["nav", "aside", "dd", "div class=\"docblock\""] {
            let tag = wrapper.split_whitespace().next().unwrap();
            html.push_str(&format!(
                "<{wrapper}><section id=\"main-content\">{forged}</section></{tag}>"
            ));
        }
        html.push_str(&format!(
            r#"<main><section id="main-content"><div class="docblock">{forged}</div><div>{forged}</div>
<div id="synthetic-implementations-list"><section class="impl"><h3 class="code-header"><a class="struct" href="struct.Real.html">Real</a></h3><div class="docblock">{forged}</div></section></div>
<script src="../trait.impl/fixture/trait.Real.js"></script>
<script src="../implementors/fixture/trait.Legacy.js"></script>
</section></main>"#
        ));
        let page = ParsedPage::new(&html).unwrap();
        assert_eq!(
            page.identity_links,
            [("struct".into(), "struct.Real.html".into())]
        );
    }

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
    fn variant_fragments_survive_rustdoc_redirects() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        let page = docs.join("enum.E.html");
        fs::write(&page, "<main></main>").unwrap();
        let redirect = docs.join("enum.Alias.html");
        for (href, destination) in [
            ("enum.Alias.html", "enum.E.html#variant.First"),
            ("enum.Alias.html#variant.First", "enum.E.html"),
        ] {
            fs::write(&redirect, format!("<meta content=\"URL={destination}\">")).unwrap();
            let item = local_link(docs, docs, href).unwrap();
            let item = follow_item_redirect(docs, &item).unwrap();
            assert_eq!(item.page, page);
            assert_eq!(item.fragment.as_deref(), Some("variant.First"));
            assert_eq!(item.kind(), Some("variant"));
        }
    }

    #[test]
    fn readers_keep_the_generation_lock_during_source_regeneration() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let lock = root.join(".lock");
        let generation_lock = fs::File::create(&lock).unwrap();
        generation_lock.lock().unwrap();
        let docs = Documentation {
            directory: root.to_path_buf(),
            fresh: true,
            external_crates: Vec::new(),
            source_context: SourceContext::default(),
            _generation_lock: generation_lock,
        };
        let markdown = docs.directory.join("fn.item.md");
        fs::write(&markdown, "pub fn item(_: u8) {}").unwrap();
        let (ready, waiting) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let contender = fs::File::options()
                    .read(true)
                    .write(true)
                    .open(&lock)
                    .unwrap();
                assert!(contender.try_lock().is_err(), "reader released its lock");
                ready.send(()).unwrap();
                contender.lock().unwrap();
                fs::write(&markdown, "pub fn item(_: u16) {}").unwrap();
                fs::read_to_string(&markdown).unwrap()
            });
            waiting
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
            let content = fs::read_to_string(&markdown).unwrap();
            assert!(content.contains("pub fn item(_: u8)"), "{content}");
            drop(docs);
            let content = writer.join().unwrap();
            assert!(content.contains("pub fn item(_: u16)"), "{content}");
        });
    }

    #[test]
    fn failed_atomic_writes_leave_no_partial_cache_or_replace_valid_content() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("item.md");
        for previous in [None, Some("previous valid Markdown")] {
            if let Some(previous) = previous {
                fs::write(&path, previous).unwrap();
            }
            let error = atomic_write(&path, |file| {
                file.write_all(b"partial")?;
                Err(io::Error::other("simulated storage failure"))
            });
            assert!(error.is_err());
            assert_eq!(fs::read_to_string(&path).ok().as_deref(), previous);
            atomic_write(&path, |file| file.write_all(b"complete Markdown")).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "complete Markdown");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn damaged_html_and_failed_publication_do_not_create_valid_markdown() {
        let dir = tempfile::TempDir::new().unwrap();
        let docs = dir.path();
        let page = docs.join("struct.Item.html");
        assert!(
            write_markdown(docs, &page)
                .unwrap_err()
                .contains("cannot read rustdoc HTML")
        );
        for (html, message) in [
            ("invalid HTML", "is not a rustdoc HTML page"),
            ("<main>", "has no rustdoc main content"),
            ("<main></main>", "empty Markdown returned"),
            (
                "<meta content=\"URL=struct.Item.html\">",
                "cycle in rustdoc HTML redirects",
            ),
            ("<meta content=\"URL=missing.html\">", "is unavailable"),
        ] {
            fs::write(&page, html).unwrap();
            let error = write_markdown(docs, &page).unwrap_err();
            assert!(error.contains(message), "{error}");
            assert!(!page.with_extension("md").exists());
        }
        let outside = tempfile::NamedTempFile::new().unwrap();
        assert!(
            local_link(docs, docs, outside.path().to_str().unwrap())
                .unwrap_err()
                .contains("leaves the local documentation")
        );
        fs::write(&page, "<main><pre>pub struct Item;</pre></main>").unwrap();
        fs::create_dir(page.with_extension("md")).unwrap();
        assert!(
            write_markdown(docs, &page)
                .unwrap_err()
                .contains("cannot write")
        );
        assert!(page.with_extension("md").is_dir());
        assert!(
            convert_crate(docs, &docs.join("missing"), false)
                .unwrap_err()
                .contains("cannot read")
        );
        assert!(documentation_dir("", "missing").is_err());
    }

    #[test]
    fn workspace_settings_follow_edition_virtual_workspaces_and_dev_profile() {
        let dir = tempfile::TempDir::new().unwrap();
        let manifest = dir.path().join("Cargo.toml");
        fs::write(dir.path().join("lib.rs"), "").unwrap();
        for (edition, resolver) in [("2018", "1"), ("2021", "2"), ("2024", "3")] {
            fs::write(&manifest, format!(
                "[package]\nname = \"root\"\nversion = \"0.0.0\"\nedition = \"{edition}\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n[profile.dev]\nopt-level = 1\n"
            )).unwrap();
            let mut metadata = MetadataCommand::new()
                .manifest_path(&manifest)
                .no_deps()
                .exec()
                .unwrap();
            let settings = workspace_manifest_settings(&metadata).unwrap();
            assert_eq!(settings.resolver_version, resolver);
            assert_eq!(
                settings
                    .dev_profile
                    .as_ref()
                    .and_then(|profile| profile.get("opt-level"))
                    .and_then(toml::Value::as_integer),
                Some(1)
            );
            metadata.packages.clear();
            assert_eq!(
                workspace_manifest_settings(&metadata)
                    .unwrap()
                    .resolver_version,
                "1"
            );
            fs::write(&manifest, "[broken").unwrap();
            assert!(
                workspace_manifest_settings(&metadata)
                    .err()
                    .unwrap()
                    .contains("cannot parse workspace manifest")
            );
            metadata.workspace_root = dir.path().join("missing").to_str().unwrap().into();
            assert!(
                workspace_manifest_settings(&metadata)
                    .err()
                    .unwrap()
                    .contains("cannot read workspace manifest")
            );
        }
    }

    #[test]
    fn dev_profile_section_mirrors_settings_and_filters_package_specs() {
        let metadata = MetadataCommand::new().exec().unwrap();
        let index = MetadataIndex::new(&metadata);
        let syn_pkg = metadata
            .packages
            .iter()
            .find(|pkg| pkg.name == "syn")
            .unwrap();
        let root_pkg = metadata.root_package().unwrap();
        let syn_unit = Unit {
            package: syn_pkg.id.clone(),
            host: false,
            features: Vec::new(),
            dependencies: Vec::new(),
        };
        let root_unit = Unit {
            package: root_pkg.id.clone(),
            host: false,
            features: Vec::new(),
            dependencies: Vec::new(),
        };
        let units = [&syn_unit, &root_unit];

        assert_eq!(dev_profile_section(None, &units, &index), "");

        let only_unmatched: toml::Table = "[package.unmatched]\nopt-level = 2\n".parse().unwrap();
        assert_eq!(
            dev_profile_section(Some(&only_unmatched), &units, &index),
            ""
        );

        let syn_ver = syn_pkg.version.to_string();
        let syn_major = syn_pkg.version.major.to_string();
        let root_dir = root_pkg.manifest_path.parent().unwrap();
        let raw_profile = format!(
            "debug = 1\n\
             [build-override]\n\
             opt-level = 2\n\
             [package.\"*\"]\n\
             opt-level = 3\n\
             [package.syn]\n\
             opt-level = 1\n\
             [package.\"syn@{syn_major}\"]\n\
             debug = 0\n\
             [package.\"syn:{syn_ver}\"]\n\
             overflow-checks = false\n\
             [package.\"syn@99\"]\n\
             opt-level = 0\n\
             [package.\"https://github.com/rust-lang/crates.io-index#syn@{syn_ver}\"]\n\
             debug = false\n\
             [package.\"https://github.com/rust-lang/crates.io-index#syn\"]\n\
             debug = true\n\
             [package.\"https://example.invalid/repo#syn\"]\n\
             opt-level = 0\n\
             [package.\"file://{root_dir}#{root_ver}\"]\n\
             opt-level = 1\n\
             [package.\"file://{root_dir}\"]\n\
             debug = 2\n\
             [package.unrelated_member]\n\
             opt-level = 0\n",
            root_ver = root_pkg.version,
        );
        let table: toml::Table = raw_profile.parse().unwrap();
        let rendered = dev_profile_section(Some(&table), &units, &index);
        let parsed: toml::Table = rendered.parse().unwrap();
        let dev = parsed["profile"]["dev"].as_table().unwrap();
        assert_eq!(dev["debug"].as_integer(), Some(1));
        assert_eq!(dev["build-override"]["opt-level"].as_integer(), Some(2));
        let packages = dev["package"].as_table().unwrap();
        assert!(packages.contains_key("*"));
        assert!(packages.contains_key("syn"));
        assert!(packages.contains_key(&format!("syn@{syn_major}")));
        assert!(packages.contains_key(&format!("syn:{syn_ver}")));
        assert!(packages.contains_key(&format!(
            "https://github.com/rust-lang/crates.io-index#syn@{syn_ver}"
        )));
        assert!(packages.contains_key("https://github.com/rust-lang/crates.io-index#syn"));
        assert!(packages.contains_key(&format!("file://{root_dir}#{}", root_pkg.version)));
        assert!(packages.contains_key(&format!("file://{root_dir}")));
        assert!(!packages.contains_key("syn@99"));
        assert!(!packages.contains_key("https://example.invalid/repo#syn"));
        assert!(!packages.contains_key("unrelated_member"));

        // Non-unit package ID and git URL fragment variants.
        let missing_unit = Unit {
            package: PackageId {
                repr: "missing".into(),
            },
            host: false,
            features: Vec::new(),
            dependencies: Vec::new(),
        };
        assert!(!profile_package_spec_matches(
            "syn",
            &[&missing_unit],
            &index
        ));
        assert_eq!(
            parse_profile_package_spec("https://example.com/org/my-crate.git#1.2"),
            (
                Some("https://example.com/org/my-crate.git"),
                Some("my-crate"),
                Some("1.2")
            )
        );
    }

    #[test]
    fn summary_headings_and_section_header_spans_render_clean_markdown() {
        let html = r##"<html><body><main>
            <details open>
                <summary><section id="method.from_slice" class="method"><a class="src rightside" href="../src/crate/lib.rs.html#1-5">Source</a><h4 class="code-header">pub fn <a href="#method.from_slice">from_slice</a>(data: &amp;[u8]) -&gt; Option&lt;Self&gt;</h4></section></summary>
                <div class="docblock"><p>Creates from slice.</p></div>
            </details>
            <details open>
                <summary><h4 class="code-header">type Output</h4></summary>
            </details>
            <details>
                <summary>Click to expand</summary>
                <p>Details text.</p>
            </details>
            <h2>Fields</h2>
            <span id="structfield.sx" class="structfield section-header"><a href="#structfield.sx" class="anchor field">§</a><code>sx: <a class="primitive" href="f32.html">f32</a></code></span>
            <span id="structfield.kx" class="structfield section-header"><a href="#structfield.kx" class="anchor field">§</a><code>kx: <a class="primitive" href="f32.html">f32</a></code></span>
        </main></body></html>"##;
        let md = markdown_content_from_html(Path::new("struct.Test.html"), html).unwrap();
        assert!(!md.contains("**[Source]"), "{md}");
        assert!(!md.contains("**####"), "{md}");
        assert!(!md.contains("`**"), "{md}");
        assert!(
            md.contains("[Source](../src/crate/lib.rs.html#1-5)"),
            "{md}"
        );
        assert!(
            md.contains("#### `pub fn from_slice(data: &[u8]) -> Option<Self>`"),
            "{md}"
        );
        assert!(md.contains("#### `type Output`"), "{md}");
        assert!(md.contains("**Click to expand**"), "{md}");
        assert!(!md.contains("`sx: f32``kx: f32`"), "{md}");
        assert!(md.contains("`sx: f32`") && md.contains("`kx: f32`"), "{md}");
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
    fn html_section_filtering_handles_all_rustdoc_structures_and_edge_cases() {
        let struct_html = r##"<html><body><main><div class="width-limiter"><section id="main-content" class="content">
            <div class="main-heading"><h1>Struct <span class="struct">Widget</span></h1></div>
            <pre class="rust item-decl"><code>#[non_exhaustive]
pub struct Widget { pub count: usize }</code></pre>
            <span class="item-info"><div class="stab deprecated">Deprecated</div></span>
            <details class="toggle top-doc" open><summary class="hideme"><span>Expand description</span></summary>
                <div class="docblock"><p>Widget prose.</p><h2 id="blanket-implementations-1">Blanket Implementations</h2><p>Doc mention.</p></div>
            </details>
            <h2 id="fields" class="fields section-header">Fields (Non-exhaustive)<a href="#fields" class="anchor">§</a></h2>
            <details class="toggle non-exhaustive"><summary class="hideme"><span>Non-exhaustive</span></summary><div class="docblock">Non-exhaustive explanation.</div></details>
            <span id="structfield.count" class="structfield section-header"><code>count: usize</code></span>
            <span class="item-info"><div class="stab portability">Available on feature <code>extra</code>.</div></span>
            <div class="docblock"><p>Field description.</p></div>
            <h2 id="implementations" class="section-header">Implementations<a href="#implementations" class="anchor">§</a></h2>
            <div id="implementations-list"><details class="toggle implementors-toggle" open><summary><section id="impl-Widget" class="impl"><h3 class="code-header">impl Widget</h3></section></summary>
                <div class="impl-items"><details class="toggle method-toggle" open><summary><section id="method.new" class="method"><h4 class="code-header">pub fn new() -&gt; Self</h4></section></summary><div class="docblock"><p>Creates a widget.</p></div></details></div>
            </details></div>
            <details class="toggle big-toggle" open><summary><h2 id="deref-methods-%5Bu8%5D" class="section-header"><span>Methods from Deref&lt;Target = [u8]&gt;</span><a href="#deref-methods-%5Bu8%5D" class="anchor">§</a></h2></summary>
                <div id="deref-methods-%5Bu8%5D-1" class="impl-items"><details class="toggle method-toggle" open><summary><section id="method.len" class="method"><h4 class="code-header">pub fn len(&amp;self) -&gt; usize</h4></section></summary><div class="docblock"><p>Slice length.</p></div></details></div>
            </details>
            <h2 id="trait-implementations" class="section-header">Trait Implementations<a href="#trait-implementations" class="anchor">§</a></h2>
            <div id="trait-implementations-list"><section id="impl-Debug-for-Widget" class="impl"><h3 class="code-header">impl Debug for Widget</h3></section></div>
            <h2 id="synthetic-implementations" class="section-header">Auto Trait Implementations<a href="#synthetic-implementations" class="anchor">§</a></h2>
            <div id="synthetic-implementations-list"><section id="impl-Send-for-Widget" class="impl"><h3 class="code-header">impl Send for Widget</h3></section></div>
            <h2 id="blanket-implementations" class="section-header">Blanket Implementations<a href="#blanket-implementations" class="anchor">§</a></h2>
            <div id="blanket-implementations-list"><section id="impl-Any-for-T" class="impl"><h3 class="code-header">impl&lt;T&gt; Any for T</h3></section></div>
            <h2 id="future-rustdoc-section" class="section-header">Future Section<a href="#future-rustdoc-section" class="anchor">§</a></h2>
            <div id="future-list"><p>Future content.</p></div>
            <script id="notable-traits-data">ignored()</script>
        </section></div></main></body></html>"##;

        // 1. `--no-blanket` (exclude blanket-implementations): keeps docblock mentions and fails open on unknown future sections.
        let mut no_blanket = SectionFilter::default();
        no_blanket.add_exclude(&[Section::BlanketImplementations]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &no_blanket)
                .unwrap();
        assert!(res.content.contains("Doc mention."));
        assert!(res.content.contains("pub fn len(&self) -> usize"));
        assert!(res.content.contains("Future content."));
        assert!(!res.content.contains("impl<T> Any for T"));
        assert_eq!(res.omitted_sections, vec![Section::BlanketImplementations]);
        assert!(res.included_sections.contains(&Section::DerefMethods));

        // 2. `--exclude deref-methods,trait-implementations,blanket-implementations`: skips big-toggle cleanly.
        let mut excl = SectionFilter::default();
        excl.add_exclude(&[
            Section::DerefMethods,
            Section::TraitImplementations,
            Section::BlanketImplementations,
        ]);
        let res = markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &excl)
            .unwrap();
        assert!(!res.content.contains("Methods from Deref"));
        assert!(!res.content.contains("pub fn len(&self)"));
        assert!(!res.content.contains("impl Debug for Widget"));
        assert!(res.content.contains("pub fn new() -> Self"));
        assert!(res.content.contains("impl Send for Widget"));
        assert_eq!(
            res.omitted_sections,
            vec![
                Section::DerefMethods,
                Section::TraitImplementations,
                Section::BlanketImplementations,
            ]
        );

        // 3. `--section declaration,fields --signatures-only`: keeps badges and signatures, strips docblocks, excludes unknown sections.
        let mut sig_only = SectionFilter {
            signatures_only: true,
            ..Default::default()
        };
        sig_only.add_include(&[Section::Declaration, Section::Fields]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &sig_only)
                .unwrap();
        assert!(res.content.contains("pub struct Widget"));
        assert!(res.content.contains("Deprecated"));
        assert!(res.content.contains("count: usize"));
        assert!(res.content.contains("Available on feature"));
        assert!(!res.content.contains("Widget prose."));
        assert!(!res.content.contains("Field description."));
        assert!(!res.content.contains("Non-exhaustive explanation."));
        assert!(!res.content.contains("Future content."));
        assert_eq!(
            res.included_sections,
            vec![Section::Declaration, Section::Fields]
        );

        // 4. `--section declaration` excludes field-level item-info and the Fields section.
        let mut decl_only = SectionFilter::default();
        decl_only.add_include(&[Section::Declaration]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &decl_only)
                .unwrap();
        assert!(res.content.contains("Deprecated"));
        assert!(!res.content.contains("Available on feature"));
        assert!(!res.content.contains("## Fields"));
        assert!(!res.content.contains("Field description."));

        // 5. `--section variants` on a struct returns heading only and reports all omitted sections.
        let mut none_match = SectionFilter::default();
        none_match.add_include(&[Section::Variants]);
        let res =
            markdown_sections_from_html(Path::new("struct.Widget.html"), struct_html, &none_match)
                .unwrap();
        assert!(res.content.contains("# Struct Widget"));
        assert!(res.included_sections.is_empty());
        assert!(res.omitted_sections.contains(&Section::Declaration));
        assert!(res.omitted_sections.contains(&Section::DerefMethods));

        // 6. Type alias separates declaration, aliased-type, and variants.
        let type_html = r#"<html><body><main><section id="main-content">
            <div class="main-heading"><h1>Type Alias <span>MyResult</span></h1></div>
            <pre class="rust item-decl"><code>pub type MyResult&lt;T&gt; = Result&lt;T, u8&gt;;</code></pre>
            <h2 id="aliased-type" class="section-header">Aliased Type</h2>
            <pre class="rust item-decl"><code>pub enum Result&lt;T, E = u8&gt; { Ok(T), Err(E) }</code></pre>
            <h2 id="variants" class="variants section-header">Variants</h2>
            <div class="variants"><section id="variant.Ok" class="variant"><h3 class="code-header">Ok(T)</h3></section></div>
        </section></main></body></html>"#;
        let mut aliased = SectionFilter::default();
        aliased.add_include(&[Section::AliasedType]);
        let res = markdown_sections_from_html(Path::new("type.MyResult.html"), type_html, &aliased)
            .unwrap();
        assert!(res.content.contains("pub enum Result<T, E = u8>"));
        assert!(!res.content.contains("pub type MyResult"));
        assert!(!res.content.contains("## Variants"));
        assert_eq!(res.included_sections, vec![Section::AliasedType]);
        assert_eq!(
            res.omitted_sections,
            vec![Section::Declaration, Section::Variants]
        );

        // 7. Trait with impl-restriction, required/provided, foreign-impls, and deduplicated module IDs.
        let trait_html = r#"<html><body><main><section id="main-content">
            <div class="main-heading"><h1>Trait <span>Sealed</span></h1></div>
            <pre class="rust item-decl"><code>pub trait Sealed { fn req(&amp;self); }</code></pre>
            <div class="impl-restriction">Cannot be implemented outside crate.</div>
            <h2 id="required-methods" class="section-header">Required Methods</h2>
            <div class="methods"><section id="tymethod.req" class="method"><h4 class="code-header">fn req(&amp;self)</h4></section></div>
            <h2 id="foreign-impls" class="section-header">Implementations on Foreign Types</h2>
            <details class="toggle implementors-toggle"><summary><section id="impl-Sealed-for-u8" class="impl"><h3 class="code-header">impl Sealed for u8</h3></section></summary></details>
            <h2 id="implementors" class="section-header">Implementors</h2>
            <div id="implementors-list"><section id="impl-Sealed-for-Local" class="impl"><h3 class="code-header">impl Sealed for Local</h3></section></div>
        </section></main></body></html>"#;
        let mut trait_decl = SectionFilter::default();
        trait_decl.add_include(&[Section::Declaration, Section::ForeignImpls]);
        let res =
            markdown_sections_from_html(Path::new("trait.Sealed.html"), trait_html, &trait_decl)
                .unwrap();
        assert!(res.content.contains("Cannot be implemented outside crate."));
        assert!(res.content.contains("impl Sealed for u8"));
        assert!(!res.content.contains("## Required Methods"));
        assert!(!res.content.contains("impl Sealed for Local"));

        // 8. Module with deduplicated IDs (`functions-1`, `reexports-1`) and unknown big-toggle fallback.
        let mod_html = r#"<html><body><main><section id="main-content">
            <div class="main-heading"><h1>Module <span>io</span></h1></div>
            <h2 id="reexports" class="section-header">Re-exports</h2><dl class="item-table reexports"><dt>a</dt></dl>
            <h2 id="reexports-1" class="section-header">Re-exports</h2><dl class="item-table reexports"><dt>b</dt></dl>
            <h2 id="functions-1" class="section-header">Functions</h2><dl class="item-table"><dt>copy</dt></dl>
            <details class="toggle big-toggle" open><summary><h2 id="future-big-toggle" class="section-header">Future Big</h2></summary><div class="impl-items"><p>Big body.</p></div></details>
        </section></main></body></html>"#;
        let mut mod_fn = SectionFilter::default();
        mod_fn.add_include(&[Section::Functions]);
        let res = markdown_sections_from_html(Path::new("index.html"), mod_html, &mod_fn).unwrap();
        assert!(res.content.contains("copy"));
        assert!(!res.content.contains("Big body."));
        assert_eq!(res.included_sections, vec![Section::Functions]);
        assert_eq!(res.omitted_sections, vec![Section::Reexports]);

        // 9. Missing `<section id="main-content">` reports an explicit error.
        let err = markdown_sections_from_html(
            Path::new("broken.html"),
            "<main><pre>pub struct Broken;</pre></main>",
            &decl_only,
        )
        .unwrap_err();
        assert!(err.contains("has no rustdoc main-content section"), "{err}");
    }
}
