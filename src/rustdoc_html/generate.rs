use super::lookup::HtmlLookup;
use super::markdown::{PageMarkdown, convert_crate, ensure_markdown_pages};
use super::syntax::SourceContext;
use super::{ExternalCrate, atomic_write};
use crate::cargo_graph::{self, CargoSession, FeatureGraph, TreeRequest, Unit};
use crate::cli::FeatureSelection;
use crate::resolver::{MetadataIndex, library_target, package_spec};
use crate::sections::SectionFilter;
use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, Target};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

type DocFingerprintRecord = (String, u64, usize);

struct DocInvocation {
    cwd: PathBuf,
    generated_manifest: PathBuf,
    generation: PathBuf,
    shared_build: PathBuf,
    shared_build_active: bool,
    target: Option<String>,
    effective_target_name: String,
    crate_dir_name: String,
    package_spec: String,
    package_id_repr: String,
    package_name: String,
    package_version: String,
    compiler: crate::compiler::Context,
    rustdoc: OsString,
    all_immutable: bool,
    doc_ready_stamp: PathBuf,
}

impl DocInvocation {
    fn shared_state_paths(&self) -> (PathBuf, PathBuf) {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.package_spec.hash(&mut hasher);
        self.target.hash(&mut hasher);
        self.effective_target_name.hash(&mut hasher);
        let key = format!("{:016x}", hasher.finish());
        let dir = self.shared_build.join(".excra-doc-state");
        (
            dir.join(format!("{key}.lock")),
            dir.join(format!("{key}.owner")),
        )
    }

    fn doc_fingerprint_path(&self) -> PathBuf {
        self.generation.join(".doc-fingerprint")
    }

    fn doc_fingerprint_snapshot(&self) -> (u64, usize) {
        let mut entries = Vec::new();
        let mut profile_dirs = vec![self.shared_build.join("debug")];
        let targeted_dir = self
            .shared_build
            .join(&self.effective_target_name)
            .join("debug");
        if targeted_dir != profile_dirs[0] {
            profile_dirs.push(targeted_dir);
        }
        let legacy_prefix = format!("{}-", self.package_name);
        for profile_dir in profile_dirs {
            // Cargo < 1.100: debug/.fingerprint/<pkg>-<hash>/doc-*
            let legacy = profile_dir.join(".fingerprint");
            if let Ok(read_dir) = fs::read_dir(&legacy) {
                for entry in read_dir.filter_map(Result::ok) {
                    if entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(&legacy_prefix))
                    {
                        collect_doc_fingerprint_dir(
                            &entry.path(),
                            &self.shared_build,
                            &mut entries,
                        );
                    }
                }
            }
            // Cargo 1.100+: debug/build/<pkg>/<hash>/fingerprint/doc-*
            let units = profile_dir.join("build").join(&self.package_name);
            if let Ok(read_dir) = fs::read_dir(&units) {
                for entry in read_dir.filter_map(Result::ok) {
                    let fp_dir = entry.path().join("fingerprint");
                    if fp_dir.is_dir() {
                        collect_doc_fingerprint_dir(&fp_dir, &self.shared_build, &mut entries);
                    }
                }
            }
        }
        entries.sort();
        let count = entries.len();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        entries.hash(&mut hasher);
        (hasher.finish(), count)
    }

    fn remove_cached_crate_docs(&self, saved_relative_docs: Option<&str>) {
        let mut candidates = Vec::new();
        if let Some(relative) = saved_relative_docs {
            let dir = self.generation.join(relative);
            if dir.starts_with(&self.generation) {
                candidates.push(dir.join(&self.crate_dir_name));
            }
        }
        candidates.push(self.generation.join("build/doc").join(&self.crate_dir_name));
        candidates.push(
            self.generation
                .join("build")
                .join(&self.effective_target_name)
                .join("doc")
                .join(&self.crate_dir_name),
        );
        for crate_dir in candidates {
            let _ = fs::remove_dir_all(crate_dir);
        }
    }

    fn run(&self, force_regenerate: bool) -> Result<(PathBuf, bool), String> {
        // Serialize shared-build doc ownership checks across generations that
        // share CARGO_BUILD_BUILD_DIR. Lock ordering is always:
        // generation/.lock -> shared_build/.excra-doc-state/<key>.lock -> Cargo lock.
        let (lock_path, owner_path) = self.shared_state_paths();
        let _owner_lock = if self.shared_build_active
            && let Some(parent) = lock_path.parent()
            && fs::create_dir_all(parent).is_ok()
            && let Ok(file) = fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
            && file.lock().is_ok()
        {
            Some(file)
        } else {
            None
        };
        let generation_id = self.generation.to_string_lossy();
        let saved_record = fs::read_to_string(self.doc_fingerprint_path())
            .ok()
            .and_then(|raw| serde_json::from_str::<DocFingerprintRecord>(&raw).ok());
        let must_regenerate = if self.shared_build_active {
            let owner_matches =
                fs::read_to_string(&owner_path).ok().as_deref() == Some(generation_id.as_ref());
            let current_snapshot = self.doc_fingerprint_snapshot();
            let snapshot_matches = saved_record
                .as_ref()
                .is_some_and(|(_, hash, count)| *count > 0 && (*hash, *count) == current_snapshot);
            force_regenerate || !owner_matches || !snapshot_matches
        } else {
            force_regenerate
        };
        if must_regenerate {
            let _ = fs::remove_file(self.doc_fingerprint_path());
            self.remove_cached_crate_docs(
                saved_record
                    .as_ref()
                    .map(|(relative, _, _)| relative.as_str()),
            );
        }

        let mut command = Command::new("cargo");
        command.current_dir(&self.cwd);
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
            .arg(&self.generated_manifest);
        command.args(["--package", &self.package_spec]);
        cargo_graph::isolate_artifacts_split(
            &mut command,
            &self.generation.join("build"),
            &self.shared_build,
        );
        if let Some(target) = &self.target {
            command.args(["--target", target]);
        }
        self.compiler.apply(&mut command);
        crate::compiler::validate_documentation_html(&mut command, &self.rustdoc)?;
        let output = command
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| format!("cannot run cargo doc: {error}"))?;
        let docs = documentation_dir(
            &String::from_utf8_lossy(&output.stdout),
            &self.package_id_repr,
        );
        if !output.status.success() {
            return Err(format!(
                "cargo doc failed for {} {}",
                self.package_name, self.package_version
            ));
        }
        let (docs, fresh) = docs?;
        if let Ok(relative) = docs.strip_prefix(&self.generation)
            && let Some(relative) = relative.to_str()
        {
            if self.shared_build_active {
                let (fingerprint_hash, fingerprint_count) = self.doc_fingerprint_snapshot();
                let record: DocFingerprintRecord =
                    (relative.to_string(), fingerprint_hash, fingerprint_count);
                if let Ok(bytes) = serde_json::to_vec(&record) {
                    let _ =
                        atomic_write(&self.doc_fingerprint_path(), |file| file.write_all(&bytes));
                }
                if let Some(parent) = owner_path.parent()
                    && fs::create_dir_all(parent).is_ok()
                {
                    let _ =
                        atomic_write(&owner_path, |file| file.write_all(generation_id.as_bytes()));
                }
            }
            if self.all_immutable {
                let _ = atomic_write(&self.doc_ready_stamp, |file| {
                    file.write_all(relative.as_bytes())
                });
            }
        }
        Ok((docs, fresh && !must_regenerate))
    }
}

type DocFingerprintEntry = (PathBuf, Option<(u64, u64)>, Option<(u64, u32)>);

fn collect_doc_fingerprint_dir(dir: &Path, base: &Path, out: &mut Vec<DocFingerprintEntry>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut files = Vec::new();
    let mut has_doc_file = false;
    for entry in read_dir.filter_map(Result::ok) {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("doc-") {
            has_doc_file = true;
            files.push(entry.path());
        } else if name_str == "invoked.timestamp" {
            files.push(entry.path());
        }
    }
    if !has_doc_file {
        return;
    }
    for path in files {
        let relative = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
        let fp = cargo_graph::file_fingerprint(&path);
        let mtime = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|dur| (dur.as_secs(), dur.subsec_nanos()));
        out.push((relative, fp, mtime));
    }
}

pub(crate) struct Documentation {
    pub(crate) directory: PathBuf,
    fresh: bool,
    external_crates: Vec<ExternalCrate>,
    source_context: SourceContext,
    invocation: Option<DocInvocation>,
    _generation_lock: fs::File,
}

impl Documentation {
    pub(crate) fn lookup(&self) -> HtmlLookup<'_> {
        HtmlLookup::new(&self.directory, &self.external_crates, &self.source_context)
    }

    pub(crate) fn convert_all(&mut self, crate_name: &str) -> Result<(), String> {
        convert_crate(
            &self.directory,
            &self.directory.join(crate_name),
            self.fresh,
        )?;
        self.fresh = true;
        Ok(())
    }

    pub(crate) fn ensure_markdown_pages(
        &self,
        pages: &[PathBuf],
        filter: &SectionFilter,
    ) -> Result<HashMap<PathBuf, PageMarkdown>, String> {
        ensure_markdown_pages(&self.directory, pages, self.fresh, filter)
    }

    pub(crate) fn regenerate(&mut self, crate_name: &str) -> Result<(), String> {
        let invocation = self
            .invocation
            .as_ref()
            .ok_or_else(|| "documentation cache cannot be regenerated".to_string())?;
        let _ = fs::remove_file(&invocation.doc_ready_stamp);
        let _ = fs::remove_file(self.directory.join(crate_name).join("index.html"));
        let (docs, _) = invocation.run(true)?;
        self.directory = docs;
        self.fresh = false;
        Ok(())
    }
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
    (env!("CARGO_PKG_VERSION"), "docs-v12").hash(&mut identity);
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
        (env!("CARGO_PKG_VERSION"), "build-v3").hash(&mut build_identity);
        rustc_version.hash(&mut build_identity);
        compiler.hash(&mut build_identity);
        cargo_graph::hash_rustc_executables(manifest, configuration, &mut build_identity);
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
            index.package(&unit.package).is_some_and(|pkg| {
                pkg.source.is_some() && !pkg.targets.iter().any(|target| target.is_custom_build())
            })
        });
    let invocation = DocInvocation {
        cwd: manifest
            .parent()
            .expect("manifest has a parent")
            .to_path_buf(),
        generated_manifest: generated_manifest.clone().into_std_path_buf(),
        generation: generation.clone().into_std_path_buf(),
        shared_build,
        shared_build_active: metadata.build_directory.is_some(),
        target: target.map(str::to_string),
        effective_target_name: effective_target.name.clone(),
        crate_dir_name: crate_dir_name.clone(),
        package_spec: package_spec(package),
        package_id_repr: package.id.repr.clone(),
        package_name: package.name.to_string(),
        package_version: package.version.to_string(),
        compiler,
        rustdoc: rustdoc.clone(),
        all_immutable,
        doc_ready_stamp: doc_ready_stamp.clone().into_std_path_buf(),
    };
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
        if !invocation.compiler.workspace_enabled()
            && response_files.is_empty()
            && metadata.build_directory.is_none()
            && !CARGO_PRE_191_WARNED.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "excra: note: Cargo < 1.91 does not support shared build directories (CARGO_BUILD_BUILD_DIR); intermediates stay isolated under target/excra"
            );
        }
        invocation.run(false)?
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
        invocation: Some(invocation),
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
    let mut owning_workspaces = BTreeSet::new();
    for unit in units {
        if let Some(package) = index.package(&unit.package) {
            closure_names.insert((package.name.as_str(), package.version.to_string()));
            if package.source.is_none() {
                package.manifest_path.hash(identity);
                cargo_graph::hash_file(package.manifest_path.as_std_path(), identity);
                if let Some(workspace_manifest) =
                    cargo_graph::owning_workspace_manifest(package.manifest_path.as_std_path())
                {
                    owning_workspaces.insert(workspace_manifest);
                }
            }
        }
    }
    owning_workspaces.len().hash(identity);
    for workspace_manifest in owning_workspaces {
        workspace_manifest.hash(identity);
        cargo_graph::hash_file(&workspace_manifest, identity);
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
        if let Some(wildcard) = packages.remove("*").and_then(|value| match value {
            toml::Value::Table(table) => Some(table),
            _ => None,
        }) {
            // Cargo's wildcard applies only to non-workspace members. Because the
            // synthetic workspace makes every package an external dependency,
            // expand overrides per package in the closure so original members
            // keep base dev profile settings while nonmembers merge wildcard +
            // any specific overrides.
            let mut seen = HashSet::with_capacity(units.len());
            let mut expanded = toml::Table::new();
            for unit in units {
                if !seen.insert(&unit.package) {
                    continue;
                }
                let Some(package) = index.package(&unit.package) else {
                    continue;
                };
                let mut merged = if index.workspace_members.contains(&package.id) {
                    toml::Table::new()
                } else {
                    wildcard.clone()
                };
                for (spec, override_value) in packages.iter() {
                    if profile_package_spec_matches_package(spec, package)
                        && let Some(override_table) = override_value.as_table()
                    {
                        for (key, value) in override_table {
                            merged.insert(key.clone(), value.clone());
                        }
                    }
                }
                if !merged.is_empty() {
                    expanded.insert(package_spec(package), toml::Value::Table(merged));
                }
            }
            *packages = expanded;
        } else {
            packages.retain(|spec, _| profile_package_spec_matches(spec, units, index));
        }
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
    units.iter().any(|unit| {
        index
            .package(&unit.package)
            .is_some_and(|package| profile_package_spec_matches_package(spec, package))
    })
}

fn profile_package_spec_matches_package(spec: &str, package: &Package) -> bool {
    if spec == "*" {
        return true;
    }
    let (url_part, name, version) = parse_profile_package_spec(spec);
    if name.is_some_and(|expected| package.name.as_str() != expected) {
        return false;
    }
    if version.is_some_and(|expected| !version_spec_matches(&package.version.to_string(), expected))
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

pub(super) fn documentation_dir(output: &str, package: &str) -> Result<(PathBuf, bool), String> {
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

pub(super) fn is_crates_io_source(source: &str) -> bool {
    matches!(
        source,
        "registry+https://github.com/rust-lang/crates.io-index" | "sparse+https://index.crates.io/"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo_graph::Unit;
    use crate::resolver::MetadataIndex;
    use cargo_metadata::PackageId;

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
            invocation: None,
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

        // Wildcard overrides expand to non-workspace members only and merge
        // with more specific overrides without leaking onto workspace members.
        let wildcard_profile: toml::Table = "[package.\"*\"]\n\
             debug-assertions = false\n\
             opt-level = 3\n\
             [package.syn]\n\
             opt-level = 1\n"
            .parse()
            .unwrap();
        let rendered = dev_profile_section(Some(&wildcard_profile), &units, &index);
        let parsed: toml::Table = rendered.parse().unwrap();
        let packages = parsed["profile"]["dev"]["package"].as_table().unwrap();
        assert!(!packages.contains_key("*"));
        assert!(!packages.contains_key(&package_spec(root_pkg)));
        let syn_override = packages[&package_spec(syn_pkg)].as_table().unwrap();
        assert_eq!(syn_override["debug-assertions"].as_bool(), Some(false));
        assert_eq!(syn_override["opt-level"].as_integer(), Some(1));
        assert_eq!(
            dev_profile_section(Some(&wildcard_profile), &[&root_unit], &index),
            ""
        );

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
}
