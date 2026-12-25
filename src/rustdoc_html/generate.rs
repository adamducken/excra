use super::lookup::HtmlLookup;
use super::markdown::{PageMarkdown, convert_crate, ensure_markdown_pages};
use super::syntax::SourceContext;
use super::{ExternalCrate, atomic_write};
use crate::cargo_graph::{self, CargoSession, FeatureGraph, TreeRequest, Unit};
use crate::cli::FeatureSelection;
use crate::resolver::{MetadataIndex, library_target, package_spec};
use crate::sections::SectionFilter;
use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, Target};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

type DocFingerprintRecord = (String, u64, usize);
const MAX_VERIFIED_DEP_FILES: usize = 256;

type DocReadyRecord = (
    String,
    Vec<(String, Option<String>)>,
    Vec<(PathBuf, Option<(u64, u64)>)>,
);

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
    transitive_packages: HashMap<String, usize>,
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
                    if entry.file_name().to_str().is_some_and(|name| {
                        name.strip_prefix(&legacy_prefix).is_some_and(|hash| {
                            hash.len() >= 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                    }) {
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

    fn remove_cached_crate_docs(&self, saved_relative_docs: Option<&str>) -> BTreeSet<PathBuf> {
        let mut candidates = Vec::new();
        if let Some(relative) = saved_relative_docs
            && let Some(doc_dir) =
                validated_doc_dir(&self.generation, relative, &self.effective_target_name)
            && let Some(crate_dir) =
                validated_crate_doc_dir(&self.generation, &doc_dir, &self.crate_dir_name)
        {
            candidates.push(crate_dir);
        }
        for relative in [
            "build/doc".to_string(),
            format!("build/{}/doc", self.effective_target_name),
        ] {
            if let Some(doc_dir) =
                validated_doc_dir(&self.generation, &relative, &self.effective_target_name)
                && let Some(crate_dir) =
                    validated_crate_doc_dir(&self.generation, &doc_dir, &self.crate_dir_name)
                && !candidates.contains(&crate_dir)
            {
                candidates.push(crate_dir);
            }
        }
        let mut preserved_markdown = BTreeSet::new();
        for crate_dir in candidates {
            collect_markdown_relatives_no_symlinks(&crate_dir, &crate_dir, &mut preserved_markdown);
            remove_tree_no_symlinks(&self.generation, &crate_dir);
        }
        preserved_markdown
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
        let preserved_markdown = if must_regenerate {
            let _ = fs::remove_file(self.doc_fingerprint_path());
            self.remove_cached_crate_docs(
                saved_record
                    .as_ref()
                    .map(|(relative, _, _)| relative.as_str()),
            )
        } else {
            BTreeSet::new()
        };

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
        let stdout = String::from_utf8_lossy(&output.stdout);
        let docs = documentation_dir(&stdout, &self.package_id_repr);
        if !output.status.success() {
            return Err(format!(
                "cargo doc failed for {} {}",
                self.package_name, self.package_version
            ));
        }
        let (docs, fresh) = docs?;
        if !preserved_markdown.is_empty()
            && let Some(crate_dir) =
                validated_crate_doc_dir(&self.generation, &docs, &self.crate_dir_name)
        {
            let mut refresh_pages = Vec::new();
            for relative_md in preserved_markdown {
                let candidate_html = crate_dir.join(relative_md.with_extension("html"));
                if path_is_safe_file_inside(&crate_dir, &candidate_html) {
                    refresh_pages.push(candidate_html);
                }
            }
            if !refresh_pages.is_empty() {
                let _ =
                    ensure_markdown_pages(&docs, &refresh_pages, false, &SectionFilter::default());
            }
        }
        if let Ok(relative) = docs.strip_prefix(&self.generation)
            && let Some(relative) = relative.to_str()
            && validated_doc_dir(&self.generation, relative, &self.effective_target_name).is_some()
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
                if let Some(record) =
                    build_doc_ready_record(relative, &self.cwd, &stdout, &self.transitive_packages)
                    && let Ok(bytes) = serde_json::to_vec(&record)
                {
                    let _ = atomic_write(&self.doc_ready_stamp, |file| file.write_all(&bytes));
                } else {
                    let _ = fs::remove_file(&self.doc_ready_stamp);
                }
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
        if let Some(crate_dir) =
            validated_crate_doc_dir(&invocation.generation, &self.directory, crate_name)
        {
            let index = crate_dir.join("index.html");
            if path_is_safe_file_inside(&crate_dir, &index) {
                let _ = fs::remove_file(index);
            }
        }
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
    (env!("CARGO_PKG_VERSION"), "docs-v13").hash(&mut identity);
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
    host_context.hash(&mut identity);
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
    // intermediates when Cargo's own fingerprints cannot track wrapper script
    // edits or edited `@response` file contents.
    let shared_build: PathBuf = if compiler.wrapper_enabled() || !response_files.is_empty() {
        let mut build_identity = std::collections::hash_map::DefaultHasher::new();
        (env!("CARGO_PKG_VERSION"), "build-v4").hash(&mut build_identity);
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
    cargo_graph::ensure_cargo_target_initialized(
        manifest,
        metadata.target_directory.as_std_path(),
        metadata.build_directory.as_deref().map(|p| p.as_std_path()),
        target,
    )?;
    fs::create_dir_all(&generation)
        .map_err(|error| format!("cannot create {generation}: {error}"))?;
    let generation = generation
        .as_std_path()
        .canonicalize()
        .unwrap_or_else(|_| generation.into_std_path_buf());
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
        atomic_write(&generated_lockfile, |file| file.write_all(&lock))
            .and_then(|()| atomic_write(&generation.join("lib.rs"), |_| Ok(())))
            .and_then(|()| {
                atomic_write(&generated_manifest, |file| {
                    file.write_all(contents.as_bytes())
                })
            })
            .map_err(|error| format!("cannot prepare documentation manifest: {error}"))?;
    }
    drop(lock);
    if configured_lockfile.is_some() {
        compiler.lockfile = Some(generated_lockfile.clone());
    }
    let verified_value = format!("{}:{host_context}", package.id.repr);
    let already_verified = generated_lockfile.is_file()
        && fs::read_to_string(&verified_stamp).ok().as_deref() == Some(verified_value.as_str());
    if !already_verified {
        // The copied lockfile pins the original registry versions and Git revisions.
        let mut metadata_command = MetadataCommand::new();
        metadata_command
            .cargo_path("cargo")
            .manifest_path(&generated_manifest)
            .current_dir(manifest.parent().expect("manifest has a parent"))
            .other_options(vec!["--offline".into()]);
        if configured_lockfile.is_some() {
            metadata_command.env(cargo_graph::LOCKFILE_PATH_ENV, &generated_lockfile);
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
        atomic_write(&verified_stamp, |file| {
            file.write_all(verified_value.as_bytes())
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
    let mut transitive_units = HashSet::new();
    let mut transitive_packages: HashMap<String, usize> = HashMap::new();
    for unit in &units {
        if unit.package == package.id && unit.host == host_context {
            continue;
        }
        let unit_id = (
            unit.package.repr.as_str(),
            unit.host && targeted,
            unit.features.as_slice(),
        );
        if transitive_units.insert(unit_id) {
            *transitive_packages
                .entry(unit.package.repr.clone())
                .or_default() += 1;
        }
    }
    let cwd = manifest
        .parent()
        .expect("manifest has a parent")
        .to_path_buf();
    let invocation = DocInvocation {
        cwd: cwd.clone(),
        generated_manifest: generated_manifest.clone(),
        generation: generation.clone(),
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
        transitive_packages,
        doc_ready_stamp: doc_ready_stamp.clone(),
    };
    let cached_docs = if already_verified && all_immutable {
        load_verified_doc_ready(
            &generation,
            &cwd,
            &doc_ready_stamp,
            &effective_target.name,
            &crate_dir_name,
        )
    } else {
        None
    };
    let (docs, fresh) = if let Some(docs) = cached_docs {
        (docs, true)
    } else {
        static CARGO_PRE_191_WARNED: AtomicBool = AtomicBool::new(false);
        if !invocation.compiler.wrapper_enabled()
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
    let extern_crates = external_crates
        .iter()
        .filter(|external| external.parent == parent_unit)
        .map(|external| external.name.clone())
        .collect();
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
            extern_crates,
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
    let profile_section = dev_profile_section(dev_profile, units, index, host);
    let mut manifest = format!(
        "[package]\nname = \"excra-doc\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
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
    host_context: bool,
) -> String {
    let Some(dev_profile) = dev_profile else {
        return String::new();
    };
    let mut filtered = dev_profile.clone();
    let build_override = filtered
        .get("build-override")
        .and_then(toml::Value::as_table)
        .cloned();
    if host_context {
        // The isolated manifest places the documented host crate and its
        // normal dependencies under `[dependencies]`, where Cargo applies
        // `[profile.dev]` instead of `[profile.dev.build-override]`.
        // Promote Cargo's effective build-override settings (default
        // `opt-level = 0`, overlaid by explicit `build-override` keys) while
        // preserving higher-precedence specific `[profile.dev.package.<spec>]`
        // overrides.
        if filtered.contains_key("opt-level")
            && !build_override
                .as_ref()
                .is_some_and(|table| table.contains_key("opt-level"))
        {
            filtered.insert("opt-level".into(), toml::Value::Integer(0));
        }
        if let Some(table) = &build_override {
            for (key, value) in table {
                filtered.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(toml::Value::Table(packages)) = filtered.get_mut("package") {
        let wildcard = packages.remove("*").and_then(|value| match value {
            toml::Value::Table(table) => Some(table),
            _ => None,
        });
        if let Some(wildcard) = wildcard {
            // Cargo's wildcard applies to all non-workspace members (including
            // build/proc-macro dependencies) and overrides `build-override`,
            // while specific `package.<spec>` overrides apply on top.
            let mut seen = HashSet::with_capacity(units.len());
            let mut expanded = toml::Table::new();
            for unit in units {
                if !seen.insert(&unit.package) {
                    continue;
                }
                let Some(package) = index.package(&unit.package) else {
                    continue;
                };
                let mut merged = if !index.workspace_members.contains(&package.id) {
                    wildcard.clone()
                } else {
                    toml::Table::new()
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
            | "caption"
            | "colgroup"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "object"
            | "marquee"
            | "applet"
            | "svg"
            | "math"
            | "desc"
            | "foreignobject"
            | "annotation-xml"
            | "mi"
            | "mo"
            | "mn"
            | "ms"
            | "mtext"
            | "select"
            | "listing"
            | "frameset"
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

fn is_single_normal_segment(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    let mut components = Path::new(segment).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn path_has_no_internal_symlinks(root: &Path, relative: &Path) -> bool {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(segment) = component else {
            return false;
        };
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    true
}

fn validated_doc_dir(
    canonical_generation: &Path,
    relative: &str,
    effective_target_name: &str,
) -> Option<PathBuf> {
    let trimmed = relative.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rel_path = Path::new(trimmed);
    let mut segments = Vec::new();
    for component in rel_path.components() {
        match component {
            Component::Normal(segment) => segments.push(segment.to_str()?),
            _ => return None,
        }
    }
    let valid_layout = match segments.as_slice() {
        ["build", "doc"] => true,
        ["build", target, "doc"] => {
            *target == effective_target_name || is_single_normal_segment(target)
        }
        _ => false,
    };
    if !valid_layout || !path_has_no_internal_symlinks(canonical_generation, rel_path) {
        return None;
    }
    Some(canonical_generation.join(rel_path))
}

fn validated_crate_doc_dir(
    canonical_generation: &Path,
    doc_dir: &Path,
    crate_dir_name: &str,
) -> Option<PathBuf> {
    if !is_single_normal_segment(crate_dir_name) {
        return None;
    }
    let rel_doc = doc_dir.strip_prefix(canonical_generation).ok()?;
    let rel_crate = rel_doc.join(crate_dir_name);
    if !path_has_no_internal_symlinks(canonical_generation, &rel_crate) {
        return None;
    }
    Some(canonical_generation.join(rel_crate))
}

fn path_is_safe_file_inside(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    if !path_has_no_internal_symlinks(root, relative) {
        return false;
    }
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn collect_markdown_relatives_no_symlinks(
    crate_root: &Path,
    directory: &Path,
    out: &mut BTreeSet<PathBuf>,
) {
    let Ok(meta) = fs::symlink_metadata(directory) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_markdown_relatives_no_symlinks(crate_root, &path, out);
        } else if file_type.is_file()
            && path.extension().is_some_and(|ext| ext == "md")
            && let Ok(relative) = path.strip_prefix(crate_root)
        {
            out.insert(relative.to_path_buf());
        }
    }
}

fn remove_tree_no_symlinks(canonical_generation: &Path, target: &Path) {
    let Ok(relative) = target.strip_prefix(canonical_generation) else {
        return;
    };
    if !path_has_no_internal_symlinks(canonical_generation, relative) {
        return;
    }
    remove_dir_contents_no_symlinks(target);
}

fn remove_dir_contents_no_symlinks(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        // Never follow symlinks when deleting; only unlink the link itself if inside a recursed dir.
        return;
    }
    if !file_type.is_dir() {
        let _ = fs::remove_file(path);
        return;
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.filter_map(Result::ok) {
            let Ok(entry_type) = entry.file_type() else {
                continue;
            };
            let entry_path = entry.path();
            if entry_type.is_symlink() || !entry_type.is_dir() {
                let _ = fs::remove_file(entry_path);
            } else {
                remove_dir_contents_no_symlinks(&entry_path);
            }
        }
    }
    let _ = fs::remove_dir(path);
}

fn dep_info_path_for_artifact(artifact: &Path) -> Option<PathBuf> {
    let parent = artifact.parent()?;
    let stem = artifact.file_stem()?.to_str()?;
    let has_lib_prefix = !matches!(
        artifact.extension().and_then(|ext| ext.to_str()),
        Some("dll" | "exe")
    );
    if has_lib_prefix && let Some(trimmed) = stem.strip_prefix("lib") {
        let candidate = parent.join(format!("{trimmed}.d"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let direct = parent.join(format!("{stem}.d"));
    if direct.is_file() {
        return Some(direct);
    }
    let trimmed = if has_lib_prefix {
        stem.strip_prefix("lib").unwrap_or(stem)
    } else {
        stem
    };
    Some(parent.join(format!("{trimmed}.d")))
}

fn parse_dep_info_file(
    path: &Path,
    env_deps: &mut BTreeMap<String, Option<String>>,
    file_deps: &mut BTreeSet<PathBuf>,
) -> bool {
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    let mut saw_rule = false;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("# env-dep:") {
            let (name, value) = match rest.split_once('=') {
                Some((name, value)) => (name.to_string(), Some(value.to_string())),
                None => (rest.to_string(), None),
            };
            if name.is_empty() {
                return false;
            }
            if let Some(existing) = env_deps.get(&name)
                && existing != &value
            {
                return false;
            }
            env_deps.insert(name, value);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some((lhs, rhs)) = split_dep_info_rule(line) {
            saw_rule = true;
            if rhs.trim().is_empty() {
                let dep = unescape_dep_info_path(lhs);
                if !dep.is_empty() {
                    file_deps.insert(PathBuf::from(dep));
                }
            } else {
                for token in split_dep_info_tokens(rhs) {
                    if !token.is_empty() {
                        file_deps.insert(PathBuf::from(token));
                    }
                }
            }
        }
    }
    saw_rule
}

fn split_dep_info_rule(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b':' {
            // Skip Windows drive letter like `C:\...`
            if i == 1
                && bytes[0].is_ascii_alphabetic()
                && matches!(bytes.get(2), Some(b'\\' | b'/'))
            {
                i += 1;
                continue;
            }
            return Some((&line[..i], &line[i + 1..]));
        }
        i += 1;
    }
    None
}

fn split_dep_info_tokens(rhs: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                if next == ' ' || next == '\\' {
                    current.push(next);
                } else {
                    current.push('\\');
                    current.push(next);
                }
            } else {
                current.push('\\');
            }
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn unescape_dep_info_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.trim().chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                if next == ' ' || next == '\\' {
                    out.push(next);
                } else {
                    out.push('\\');
                    out.push(next);
                }
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn build_doc_ready_record(
    relative: &str,
    cwd: &Path,
    cargo_json_stdout: &str,
    transitive_packages: &HashMap<String, usize>,
) -> Option<DocReadyRecord> {
    let mut env_deps = BTreeMap::new();
    let mut file_deps = BTreeSet::new();
    let mut verified_dep_files: HashMap<String, HashSet<PathBuf>> = HashMap::new();
    for line in cargo_json_stdout.lines() {
        let Ok(artifact) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if artifact["reason"] != "compiler-artifact" {
            continue;
        }
        let Some(pkg_id) = artifact["package_id"].as_str() else {
            continue;
        };
        if !transitive_packages.contains_key(pkg_id) {
            continue;
        }
        let Some(files) = artifact["filenames"].as_array() else {
            continue;
        };
        for file in files.iter().filter_map(serde_json::Value::as_str) {
            let Some(dep_info) = dep_info_path_for_artifact(Path::new(file)) else {
                continue;
            };
            if dep_info.is_file() {
                if !parse_dep_info_file(&dep_info, &mut env_deps, &mut file_deps) {
                    return None;
                }
                verified_dep_files
                    .entry(pkg_id.to_string())
                    .or_default()
                    .insert(dep_info);
            }
        }
    }
    // Fail closed if any transitive unit lacked verifiable dep-info or has too many files.
    if !transitive_packages.iter().all(|(pkg, expected)| {
        verified_dep_files
            .get(pkg)
            .is_some_and(|files| files.len() >= *expected)
    }) || file_deps.len() > MAX_VERIFIED_DEP_FILES
    {
        return None;
    }
    let mut fingerprinted_files = Vec::with_capacity(file_deps.len());
    for file in file_deps {
        let resolved = if file.is_relative() {
            cwd.join(&file)
        } else {
            file
        };
        let fp = cargo_graph::file_fingerprint(&resolved)?;
        fingerprinted_files.push((resolved, Some(fp)));
    }
    Some((
        relative.to_string(),
        env_deps.into_iter().collect(),
        fingerprinted_files,
    ))
}

fn load_verified_doc_ready(
    canonical_generation: &Path,
    cwd: &Path,
    stamp_path: &Path,
    effective_target_name: &str,
    crate_dir_name: &str,
) -> Option<PathBuf> {
    let raw = fs::read_to_string(stamp_path).ok()?;
    let (relative, env_deps, file_deps): DocReadyRecord = serde_json::from_str(&raw).ok()?;
    let doc_dir = validated_doc_dir(canonical_generation, &relative, effective_target_name)?;
    let crate_dir = validated_crate_doc_dir(canonical_generation, &doc_dir, crate_dir_name)?;
    if !path_is_safe_file_inside(&crate_dir, &crate_dir.join("index.html")) {
        return None;
    }
    for (name, expected) in &env_deps {
        match (std::env::var_os(name), expected) {
            (None, None) => {}
            (Some(actual), Some(expected))
                if actual.to_str().is_some_and(|value| value == expected) => {}
            _ => return None,
        }
    }
    for (path, expected_fp) in &file_deps {
        let resolved = if path.is_relative() {
            cwd.join(path)
        } else {
            path.clone()
        };
        if cargo_graph::file_fingerprint(&resolved) != *expected_fp {
            return None;
        }
    }
    Some(doc_dir)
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

        assert_eq!(dev_profile_section(None, &units, &index, false), "");

        let only_unmatched: toml::Table = "[package.unmatched]\nopt-level = 2\n".parse().unwrap();
        assert_eq!(
            dev_profile_section(Some(&only_unmatched), &units, &index, false),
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
        let rendered = dev_profile_section(Some(&table), &units, &index, false);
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
        let rendered = dev_profile_section(Some(&wildcard_profile), &units, &index, false);
        let parsed: toml::Table = rendered.parse().unwrap();
        let packages = parsed["profile"]["dev"]["package"].as_table().unwrap();
        assert!(!packages.contains_key("*"));
        assert!(!packages.contains_key(&package_spec(root_pkg)));
        let syn_override = packages[&package_spec(syn_pkg)].as_table().unwrap();
        assert_eq!(syn_override["debug-assertions"].as_bool(), Some(false));
        assert_eq!(syn_override["opt-level"].as_integer(), Some(1));
        assert_eq!(
            dev_profile_section(Some(&wildcard_profile), &[&root_unit], &index, false),
            ""
        );

        // Host context promotes build-override onto the base dev profile (for
        // workspace members), while Cargo's `package."*"` beats `build-override`
        // for non-workspace dependencies and specific `package.<spec>` overrides
        // apply on top of `package."*"`.
        let host_profile: toml::Table = "debug-assertions = true\n\
             opt-level = 2\n\
             [build-override]\n\
             debug-assertions = false\n\
             [package.\"*\"]\n\
             debug-assertions = true\n\
             opt-level = 1\n\
             [package.syn]\n\
             opt-level = 3\n"
            .parse()
            .unwrap();
        let host_rendered = dev_profile_section(Some(&host_profile), &units, &index, true);
        let host_parsed: toml::Table = host_rendered.parse().unwrap();
        let host_dev = host_parsed["profile"]["dev"].as_table().unwrap();
        assert_eq!(host_dev["debug-assertions"].as_bool(), Some(false));
        assert_eq!(host_dev["opt-level"].as_integer(), Some(0));
        assert!(
            !host_dev["package"]
                .as_table()
                .unwrap()
                .contains_key(&package_spec(root_pkg))
        );
        let host_syn = host_dev["package"][&package_spec(syn_pkg)]
            .as_table()
            .unwrap();
        assert_eq!(host_syn["debug-assertions"].as_bool(), Some(true));
        assert_eq!(host_syn["opt-level"].as_integer(), Some(3));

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
    #[cfg(unix)]
    fn cache_cleanup_and_stamps_reject_escapes_and_internal_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let outside = root.join("outside");
        fs::create_dir_all(outside.join("demo")).unwrap();
        let sentinel = outside.join("demo/keep.txt");
        fs::write(&sentinel, "do not delete").unwrap();

        let generation = root.join("gen");
        fs::create_dir_all(generation.join("build")).unwrap();
        let canonical_gen = generation.canonicalize().unwrap();

        // Reject traversal, absolute paths, and non-doc layouts.
        for bad in [
            "../outside",
            "/tmp/outside",
            "build/../../outside",
            "other/doc",
            "",
        ] {
            assert!(
                validated_doc_dir(&canonical_gen, bad, "x86_64-unknown-linux-gnu").is_none(),
                "{bad}"
            );
        }

        // Reject symlinked intermediate directory (`gen/build/doc -> outside`).
        symlink(&outside, canonical_gen.join("build/doc")).unwrap();
        assert!(
            validated_doc_dir(&canonical_gen, "build/doc", "x86_64-unknown-linux-gnu").is_none()
        );
        remove_tree_no_symlinks(&canonical_gen, &canonical_gen.join("build/doc/demo"));
        assert!(
            sentinel.is_file(),
            "symlink traversal must not delete outside files"
        );

        // Reject symlinked crate directory inside a real doc dir (`gen/build/doc/demo -> outside/demo`).
        fs::remove_file(canonical_gen.join("build/doc")).unwrap();
        fs::create_dir_all(canonical_gen.join("build/doc")).unwrap();
        symlink(outside.join("demo"), canonical_gen.join("build/doc/demo")).unwrap();
        assert!(
            validated_crate_doc_dir(&canonical_gen, &canonical_gen.join("build/doc"), "demo")
                .is_none()
        );
        remove_tree_no_symlinks(&canonical_gen, &canonical_gen.join("build/doc/demo"));
        assert!(
            sentinel.is_file(),
            "crate symlink must not delete outside target"
        );

        // A symlink inside a real crate dir is unlinked without deleting its target.
        fs::remove_file(canonical_gen.join("build/doc/demo")).unwrap();
        fs::create_dir_all(canonical_gen.join("build/doc/demo")).unwrap();
        symlink(
            outside.join("demo"),
            canonical_gen.join("build/doc/demo/escape"),
        )
        .unwrap();
        remove_tree_no_symlinks(&canonical_gen, &canonical_gen.join("build/doc/demo"));
        assert!(
            sentinel.is_file(),
            "nested symlink target must remain intact"
        );
        assert!(!canonical_gen.join("build/doc/demo").exists());
    }

    #[test]
    fn dep_info_parser_tracks_env_and_escaped_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let dep_file = dir.path().join("inner-123.d");
        fs::write(
            &dep_file,
            "/tmp/out/inner-123.d: /tmp/my\\ dir/lib.rs /tmp/inc.rs\n\
             /tmp/my\\ dir/lib.rs:\n\
             /tmp/inc.rs:\n\
             # env-dep:ITEM_PATH=/tmp/inc.rs\n\
             # env-dep:UNSET_VAR\n",
        )
        .unwrap();
        let mut envs = BTreeMap::new();
        let mut files = BTreeSet::new();
        assert!(parse_dep_info_file(&dep_file, &mut envs, &mut files));
        assert_eq!(
            envs.get("ITEM_PATH"),
            Some(&Some("/tmp/inc.rs".to_string()))
        );
        assert_eq!(envs.get("UNSET_VAR"), Some(&None));
        assert!(files.contains(Path::new("/tmp/my dir/lib.rs")));
        assert!(files.contains(Path::new("/tmp/inc.rs")));
    }

    #[test]
    fn unsafe_invalid_html_tag_rejects_scope_barriers_and_allows_rust_generics() {
        for tag in [
            "object",
            "marquee",
            "applet",
            "svg",
            "math",
            "desc",
            "foreignObject",
            "annotation-xml",
            "mi",
            "caption",
            "td",
            "th",
            "select",
            "listing",
            "frameset",
        ] {
            assert!(
                unsafe_invalid_html_tag(&format!("unclosed HTML tag `{tag}`")),
                "{tag}"
            );
        }
        assert!(!unsafe_invalid_html_tag("unclosed HTML tag `T`"));
        assert!(!unsafe_invalid_html_tag("unclosed HTML tag `u8`"));
    }

    #[test]
    fn doc_fingerprint_snapshot_ignores_hyphen_prefixed_sibling_crates() {
        let dir = tempfile::TempDir::new().unwrap();
        let shared = dir.path().join("shared");
        let foo_fp = shared.join("debug/.fingerprint/foo-0123456789abcdef");
        let sibling_fp = shared.join("debug/.fingerprint/foo-bar-fedcba9876543210");
        fs::create_dir_all(&foo_fp).unwrap();
        fs::write(foo_fp.join("doc-lib-foo"), b"v1").unwrap();

        let invocation = DocInvocation {
            cwd: dir.path().to_path_buf(),
            generated_manifest: dir.path().join("Cargo.toml"),
            generation: dir.path().join("gen"),
            shared_build: shared.clone(),
            shared_build_active: false,
            target: None,
            package_name: "foo".to_string(),
            package_spec: "foo@0.1.0".to_string(),
            package_id_repr: "path+file:///tmp/foo#0.1.0".to_string(),
            package_version: "0.1.0".to_string(),
            crate_dir_name: "foo".to_string(),
            effective_target_name: "foo".to_string(),
            compiler: crate::compiler::Context::default(),
            rustdoc: OsString::from("rustdoc"),
            all_immutable: false,
            transitive_packages: HashMap::new(),
            doc_ready_stamp: dir.path().join(".doc-ready"),
        };

        let before = invocation.doc_fingerprint_snapshot();
        assert_eq!(before.1, 1);

        fs::create_dir_all(&sibling_fp).unwrap();
        fs::write(sibling_fp.join("doc-lib-foo_bar"), b"sibling").unwrap();
        let after_sibling = invocation.doc_fingerprint_snapshot();
        assert_eq!(before, after_sibling);

        fs::write(foo_fp.join("doc-lib-foo"), b"v2-changed").unwrap();
        let after_self_change = invocation.doc_fingerprint_snapshot();
        assert_ne!(before, after_self_change);
    }

    #[test]
    fn doc_ready_tracks_distinct_units_dll_stems_and_relative_dep_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let cwd = dir.path().join("workspace");
        let deps = dir.path().join("deps");
        let generation = dir.path().join("gen");
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::create_dir_all(&deps).unwrap();
        fs::create_dir_all(generation.join("build/doc/demo")).unwrap();
        fs::write(
            generation.join("build/doc/demo/index.html"),
            "<html></html>",
        )
        .unwrap();

        // `.dll` stems keep a leading `lib` in crate names like `libfoo`, while
        // `.rmeta`/`.rlib` strip Cargo's `lib` prefix first.
        let dll_dep = deps.join("libfoo-aaaa1111.d");
        let rmeta_dep = deps.join("libfoo-bbbb2222.d");
        fs::write(&dll_dep, "out: src/host.rs\n").unwrap();
        fs::write(&rmeta_dep, "out: src/target.rs\n").unwrap();
        fs::write(cwd.join("src/host.rs"), "pub fn host() {}\n").unwrap();
        fs::write(cwd.join("src/target.rs"), "pub fn target() {}\n").unwrap();

        assert_eq!(
            dep_info_path_for_artifact(&deps.join("libfoo-aaaa1111.dll")),
            Some(dll_dep.clone())
        );
        assert_eq!(
            dep_info_path_for_artifact(&deps.join("liblibfoo-bbbb2222.rmeta")),
            Some(rmeta_dep.clone())
        );
        assert_eq!(
            dep_info_path_for_artifact(&deps.join("libmissing-cccc3333.dll")),
            Some(deps.join("libmissing-cccc3333.d"))
        );
        assert_eq!(
            dep_info_path_for_artifact(&deps.join("libmissing-dddd4444.rlib")),
            Some(deps.join("missing-dddd4444.d"))
        );

        let pkg_id = "path+file:///tmp/libfoo#0.1.0".to_string();
        let expected = HashMap::from([(pkg_id.clone(), 2usize)]);

        // Only 1 unit reported when 2 are expected must fail closed.
        let one_unit_json = serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": pkg_id,
            "filenames": [deps.join("libfoo-aaaa1111.dll")]
        })
        .to_string();
        assert!(build_doc_ready_record("build/doc", &cwd, &one_unit_json, &expected).is_none());

        // Both units reported with relative `.d` paths resolve against `cwd` and verify.
        let two_units_json = format!(
            "{one_unit_json}\n{}",
            serde_json::json!({
                "reason": "compiler-artifact",
                "package_id": pkg_id,
                "filenames": [deps.join("liblibfoo-bbbb2222.rmeta")]
            })
        );
        let record = build_doc_ready_record("build/doc", &cwd, &two_units_json, &expected).unwrap();
        let stamp = generation.join(".doc-ready");
        fs::write(&stamp, serde_json::to_vec(&record).unwrap()).unwrap();
        let canonical_gen = generation.canonicalize().unwrap();
        assert!(load_verified_doc_ready(&canonical_gen, &cwd, &stamp, "demo", "demo").is_some());

        // Editing one of the relative `.d` inputs invalidates `.doc-ready`.
        fs::write(cwd.join("src/host.rs"), "pub fn host_changed() {}\n").unwrap();
        assert!(load_verified_doc_ready(&canonical_gen, &cwd, &stamp, "demo", "demo").is_none());

        // Synthetic documentation manifest stays compatible with pre-1.85 toolchains.
        let metadata = MetadataCommand::new().exec().unwrap();
        let index = MetadataIndex::new(&metadata);
        let root_pkg = metadata.root_package().unwrap();
        let unit = Unit {
            package: root_pkg.id.clone(),
            host: false,
            features: Vec::new(),
            dependencies: Vec::new(),
        };
        let rendered =
            documentation_manifest(&index, "2", None, &[&unit], root_pkg, false).unwrap();
        assert!(rendered.contains("edition = \"2021\""), "{rendered}");
        assert!(!rendered.contains("edition = \"2024\""), "{rendered}");
    }
}
