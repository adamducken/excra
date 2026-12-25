use crate::cli::FeatureSelection;
use crate::compiler::Context;
use crate::resolver::{MetadataIndex, package_spec};
use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, PackageId};
use cargo_platform::{Cfg, Platform};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

pub(crate) const LOCKFILE_PATH_ENV: &str = "CARGO_RESOLVER_LOCKFILE_PATH";

pub(crate) fn hash_file(path: &Path, hasher: &mut impl Hasher) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        false.hash(hasher);
        return false;
    };
    true.hash(hasher);
    let mut buffer = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        match file.read(&mut buffer) {
            Ok(0) => {
                total.hash(hasher);
                return true;
            }
            Ok(read) => {
                hasher.write(&buffer[..read]);
                total += read as u64;
            }
            Err(_) => {
                false.hash(hasher);
                return false;
            }
        }
    }
}

pub(crate) fn file_fingerprint(path: &Path) -> Option<(u64, u64)> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut buffer = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            total.hash(&mut hasher);
            return Some((total, hasher.finish()));
        }
        hasher.write(&buffer[..read]);
        total += read as u64;
    }
}

pub(crate) fn executable_fingerprint(path: &Path) -> Option<(u64, u64)> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    // Hash full contents for scripts/wrappers; use stat metadata for large binaries like rustup.
    if metadata.len() <= 262_144 {
        return file_fingerprint(path);
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    metadata.len().hash(&mut hasher);
    if let Ok(modified) = metadata.modified()
        && let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        since_epoch.as_secs().hash(&mut hasher);
        since_epoch.subsec_nanos().hash(&mut hasher);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.ino().hash(&mut hasher);
        metadata.ctime().hash(&mut hasher);
        metadata.ctime_nsec().hash(&mut hasher);
    }
    Some((metadata.len(), hasher.finish()))
}

pub(crate) struct RustdocIdentity {
    pub(crate) executable: OsString,
    pub(crate) resolved_path: Option<PathBuf>,
    pub(crate) file_fingerprint: Option<(u64, u64)>,
    pub(crate) version_stdout: Option<Vec<u8>>,
}

impl RustdocIdentity {
    pub(crate) fn probe(manifest: &Path, configuration: &CargoConfig) -> Self {
        let executable = crate::compiler::rustdoc_executable(manifest, configuration);
        let resolved_path = resolve_executable(manifest, Path::new(&executable));
        let file_fingerprint = resolved_path.as_deref().and_then(executable_fingerprint);
        let version_stdout = Command::new(&executable)
            .current_dir(manifest.parent().expect("manifest has a parent"))
            .arg("-vV")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| output.stdout);
        Self {
            executable,
            resolved_path,
            file_fingerprint,
            version_stdout,
        }
    }
}

pub(crate) fn resolve_executable(manifest: &Path, executable: &Path) -> Option<PathBuf> {
    let cwd = manifest.parent()?;
    if executable.components().count() > 1 {
        return Some(cwd.join(executable));
    }
    let mut name = executable.to_path_buf();
    if cfg!(windows) && name.extension().is_none() {
        name.set_extension("exe");
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| cwd.join(dir).join(&name))
        .find(|path| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                path.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            path.is_file()
        })
}

pub(crate) fn collect_response_files<'a>(
    directories: impl Iterator<Item = &'a Path> + Clone,
    configuration: &CargoConfig,
    target_flags: &[(OsString, OsString)],
) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    let mut collect_argument = |flag: &str| {
        if let Some(file) = flag.strip_prefix('@') {
            for file in std::iter::once(file).chain(file.strip_prefix("shell:")) {
                if Path::new(file).is_absolute() {
                    paths.insert(PathBuf::from(file));
                } else {
                    paths.extend(directories.clone().map(|dir| dir.join(file)));
                }
            }
        }
    };
    for (name, separator) in [
        ("CARGO_ENCODED_RUSTFLAGS", '\x1f'),
        ("RUSTFLAGS", ' '),
        ("CARGO_BUILD_RUSTFLAGS", ' '),
        ("CARGO_ENCODED_RUSTDOCFLAGS", '\x1f'),
        ("RUSTDOCFLAGS", ' '),
        ("CARGO_BUILD_RUSTDOCFLAGS", ' '),
    ] {
        if let Ok(flags) = std::env::var(name) {
            flags.split(separator).for_each(&mut collect_argument);
        }
    }
    for (_, flags) in target_flags {
        flags
            .to_string_lossy()
            .split(' ')
            .for_each(&mut collect_argument);
    }
    for file in &configuration.files {
        let table = &file.table;
        let build = table.get("build").into_iter();
        let targets = table
            .get("target")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|table| table.values());
        for flags in build
            .chain(targets)
            .flat_map(|table| [table.get("rustflags"), table.get("rustdocflags")])
            .flatten()
        {
            if let Some(flags) = flags.as_str() {
                flags.split(' ').for_each(&mut collect_argument);
            } else if let Some(flags) = flags.as_array() {
                flags
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .for_each(&mut collect_argument);
            }
        }
    }
    paths
}

pub(crate) fn target_flag_env_vars() -> Vec<(OsString, OsString)> {
    let mut target_flags = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            name.starts_with("CARGO_TARGET_")
                && (name.ends_with("_RUSTFLAGS") || name.ends_with("_RUSTDOCFLAGS"))
        })
        .collect::<Vec<_>>();
    target_flags.sort();
    target_flags
}

pub(crate) fn dev_profile_env_vars() -> Vec<(OsString, OsString)> {
    let mut profile_vars = std::env::vars_os()
        .filter(|(name, _)| name.to_string_lossy().starts_with("CARGO_PROFILE_DEV_"))
        .collect::<Vec<_>>();
    profile_vars.sort();
    profile_vars
}

pub(crate) fn hash_rustc_executables(
    manifest: &Path,
    configuration: &CargoConfig,
    hasher: &mut impl Hasher,
) {
    let executables = crate::compiler::rustc_executables(manifest, configuration);
    executables.len().hash(hasher);
    for executable in executables {
        executable.hash(hasher);
        let resolved = resolve_executable(manifest, Path::new(&executable));
        resolved.hash(hasher);
        resolved
            .as_deref()
            .and_then(executable_fingerprint)
            .hash(hasher);
    }
}

pub(crate) struct SessionCacheKey {
    path: PathBuf,
}

pub(crate) struct CachedWave1 {
    pub(crate) metadata: Metadata,
    pub(crate) raw_tree: String,
    pub(crate) target_platform: TargetPlatform,
    pub(crate) rustc_version: String,
    pub(crate) host_platform: TargetPlatform,
}

const SESSION_CACHE_MAGIC: &[u8; 9] = b"EXCRASES1";

#[allow(clippy::too_many_arguments)]
pub(crate) fn session_cache_key(
    manifest: &Path,
    base: &Metadata,
    selected: &Package,
    target: Option<&str>,
    include_dev: bool,
    feature_selection: &FeatureSelection,
    metadata_features: &FeatureSelection,
    resolver_version: &str,
    targeted: bool,
    config: &CargoConfig,
    compiler: &Context,
    rustdoc: &RustdocIdentity,
) -> Option<SessionCacheKey> {
    let configured_lockfile = configured_lockfile(manifest, config).ok()?;
    let lockfile = configured_lockfile
        .unwrap_or_else(|| base.workspace_root.join("Cargo.lock").into_std_path_buf());
    if !lockfile.is_file() {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (env!("CARGO_PKG_VERSION"), "session-v3").hash(&mut hasher);
    manifest.hash(&mut hasher);
    selected.manifest_path.hash(&mut hasher);
    package_spec(selected).hash(&mut hasher);
    target.hash(&mut hasher);
    include_dev.hash(&mut hasher);
    feature_selection.hash(&mut hasher);
    metadata_features.hash(&mut hasher);
    resolver_version.hash(&mut hasher);
    targeted.hash(&mut hasher);
    base.target_directory.hash(&mut hasher);
    base.build_directory.hash(&mut hasher);
    lockfile.hash(&mut hasher);
    if !hash_file(&lockfile, &mut hasher) {
        return None;
    }
    let workspace_manifest = base.workspace_root.join("Cargo.toml").into_std_path_buf();
    workspace_manifest.hash(&mut hasher);
    if !hash_file(&workspace_manifest, &mut hasher) {
        return None;
    }
    let mut member_manifests = base
        .packages
        .iter()
        .map(|package| package.manifest_path.as_std_path())
        .collect::<Vec<_>>();
    member_manifests.sort();
    member_manifests.dedup();
    member_manifests.len().hash(&mut hasher);
    for path in &member_manifests {
        path.hash(&mut hasher);
        if !hash_file(path, &mut hasher) {
            return None;
        }
    }
    config.hash_contents(&mut hasher);
    compiler.hash(&mut hasher);
    rustdoc.executable.hash(&mut hasher);
    rustdoc.resolved_path.hash(&mut hasher);
    rustdoc.file_fingerprint.hash(&mut hasher);
    rustdoc.version_stdout.hash(&mut hasher);
    hash_rustc_executables(manifest, config, &mut hasher);
    if let Some(dir) = manifest.parent() {
        for ancestor in dir.ancestors() {
            for name in ["rust-toolchain.toml", "rust-toolchain"] {
                let path = ancestor.join(name);
                if path.is_file() {
                    path.hash(&mut hasher);
                    hash_file(&path, &mut hasher);
                }
            }
        }
    }
    let mut env_vars = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            name.starts_with("CARGO_")
                || name.starts_with("RUST")
                || name == "PATH"
                || name == "HOME"
        })
        .collect::<Vec<_>>();
    env_vars.sort();
    env_vars.hash(&mut hasher);
    let target_flags = target_flag_env_vars();
    let dirs = [
        manifest.parent().expect("manifest has a parent"),
        selected
            .manifest_path
            .parent()
            .expect("manifest has a parent")
            .as_std_path(),
    ];
    for response in collect_response_files(dirs.into_iter(), config, &target_flags) {
        response.hash(&mut hasher);
        hash_file(&response, &mut hasher);
    }
    let cache_dir = base.target_directory.join("excra").into_std_path_buf();
    let path = cache_dir.join(format!("session-{:016x}.bin", hasher.finish()));
    Some(SessionCacheKey { path })
}

impl SessionCacheKey {
    pub(crate) fn load(&self, targeted: bool) -> Option<CachedWave1> {
        let mut file = fs::File::open(&self.path).ok()?;
        let mut magic = [0u8; 9];
        file.read_exact(&mut magic).ok()?;
        if &magic != SESSION_CACHE_MAGIC {
            return None;
        }
        let watched_files: Vec<(PathBuf, Option<(u64, u64)>)> =
            serde_json::from_slice(&read_frame(&mut file)?).ok()?;
        let watched_existence: Vec<(PathBuf, bool)> =
            serde_json::from_slice(&read_frame(&mut file)?).ok()?;
        let watched_dirs: Vec<(PathBuf, Vec<String>)> =
            serde_json::from_slice(&read_frame(&mut file)?).ok()?;
        for (path, expected) in watched_files {
            if file_fingerprint(&path) != expected {
                return None;
            }
        }
        for (path, expected) in watched_existence {
            if path.is_file() != expected {
                return None;
            }
        }
        for (dir, expected) in watched_dirs {
            if sorted_dir_entries(&dir) != expected {
                return None;
            }
        }
        let metadata: Metadata = serde_json::from_slice(&read_frame(&mut file)?).ok()?;
        let raw_tree = String::from_utf8(read_frame(&mut file)?).ok()?;
        let target_probe = String::from_utf8(read_frame(&mut file)?).ok()?;
        let rustc_version = String::from_utf8(read_frame(&mut file)?).ok()?;
        let host_probe = String::from_utf8(read_frame(&mut file)?).ok()?;
        let target_platform = parse_platform(&target_probe).ok()?;
        let host_platform = if targeted {
            parse_platform(&host_probe).ok()?
        } else {
            target_platform.clone()
        };
        Some(CachedWave1 {
            metadata,
            raw_tree,
            target_platform,
            rustc_version,
            host_platform,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn save(
        &self,
        manifest: &Path,
        config: &CargoConfig,
        metadata: &Metadata,
        raw_tree: &str,
        target_probe: &str,
        rustc_version: &str,
        host_probe: Option<&str>,
    ) {
        let Some(parent) = self.path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let mut watched_file_paths = BTreeSet::new();
        let mut watched_existence = Vec::new();
        let mut watched_dirs = Vec::new();
        let source_replaced = config.has_source_replacement();
        for package in &metadata.packages {
            if package.source.is_some() && !source_replaced {
                continue;
            }
            let manifest_path = package.manifest_path.as_std_path();
            watched_file_paths.insert(manifest_path.to_path_buf());
            if let Some(workspace_manifest) = owning_workspace_manifest(manifest_path) {
                watched_file_paths.insert(workspace_manifest);
            }
            if let Some(dir) = manifest_path.parent() {
                for rel in ["src/lib.rs", "src/main.rs", "build.rs"] {
                    let path = dir.join(rel);
                    watched_existence.push((path.clone(), path.is_file()));
                }
                let bin_dir = dir.join("src/bin");
                watched_dirs.push((bin_dir.clone(), sorted_dir_entries(&bin_dir)));
            }
            for target in &package.targets {
                let path = target.src_path.as_std_path();
                watched_existence.push((path.to_path_buf(), path.is_file()));
            }
        }
        let target_flags = target_flag_env_vars();
        let dirs = std::iter::once(manifest.parent().expect("manifest has a parent")).chain(
            metadata
                .packages
                .iter()
                .filter_map(|package| package.manifest_path.parent().map(|dir| dir.as_std_path())),
        );
        watched_file_paths.extend(collect_response_files(dirs, config, &target_flags));
        let watched_files = watched_file_paths
            .into_iter()
            .map(|path| {
                let fp = file_fingerprint(&path);
                (path, fp)
            })
            .collect::<Vec<_>>();
        let (Ok(f0), Ok(f1), Ok(f2), Ok(f3)) = (
            serde_json::to_vec(&watched_files),
            serde_json::to_vec(&watched_existence),
            serde_json::to_vec(&watched_dirs),
            serde_json::to_vec(metadata),
        ) else {
            return;
        };
        let _ = crate::rustdoc_html::atomic_write(&self.path, |file| {
            file.write_all(SESSION_CACHE_MAGIC)?;
            write_frame(file, &f0)?;
            write_frame(file, &f1)?;
            write_frame(file, &f2)?;
            write_frame(file, &f3)?;
            write_frame(file, raw_tree.as_bytes())?;
            write_frame(file, target_probe.as_bytes())?;
            write_frame(file, rustc_version.as_bytes())?;
            write_frame(file, host_probe.unwrap_or_default().as_bytes())
        });
    }
}

fn read_frame(file: &mut fs::File) -> Option<Vec<u8>> {
    let mut len_bytes = [0u8; 8];
    file.read_exact(&mut len_bytes).ok()?;
    let len = usize::try_from(u64::from_le_bytes(len_bytes)).ok()?;
    if len > 256 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn write_frame(file: &mut fs::File, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(&(bytes.len() as u64).to_le_bytes())?;
    file.write_all(bytes)
}

fn sorted_dir_entries(dir: &Path) -> Vec<String> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

pub(crate) fn owning_workspace_manifest(manifest_path: &Path) -> Option<PathBuf> {
    let contents = fs::read_to_string(manifest_path).ok()?;
    let table = contents.parse::<toml::Table>().ok()?;
    if table.contains_key("workspace") {
        return None;
    }
    let package_dir = manifest_path.parent()?;
    if let Some(workspace) = table
        .get("package")
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str)
    {
        let candidate = package_dir.join(workspace).join("Cargo.toml");
        return Some(candidate.canonicalize().unwrap_or(candidate));
    }
    for ancestor in package_dir.ancestors().skip(1) {
        let candidate = ancestor.join("Cargo.toml");
        if candidate.is_file()
            && fs::read_to_string(&candidate)
                .ok()
                .and_then(|raw| raw.parse::<toml::Table>().ok())
                .is_some_and(|ancestor_table| ancestor_table.contains_key("workspace"))
        {
            return Some(candidate.canonicalize().unwrap_or(candidate));
        }
    }
    None
}

pub(crate) struct CargoSession {
    pub(crate) manifest: PathBuf,
    pub(crate) target: Option<String>,
    pub(crate) config: CargoConfig,
    pub(crate) resolver_version: String,
    pub(crate) dev_profile: Option<toml::Table>,
    pub(crate) targeted: bool,
    pub(crate) compiler: Context,
    pub(crate) rustc_version: String,
    pub(crate) target_platform: TargetPlatform,
    pub(crate) host_platform: TargetPlatform,
    pub(crate) rustdoc: RustdocIdentity,
}

pub(crate) struct TreeRequest<'a> {
    pub(crate) selection: &'a FeatureSelection,
    pub(crate) target: Option<&'a str>,
    pub(crate) include_dev: bool,
    pub(crate) context: &'a Context,
}

pub(crate) struct ConfigFile {
    pub(crate) path: PathBuf,
    pub(crate) raw: String,
    pub(crate) table: toml::Table,
}

type CargoVersion = ((u64, u64), bool);

pub(crate) struct CargoConfig {
    pub(crate) files: Vec<ConfigFile>,
    cargo_version: OnceLock<Result<CargoVersion, String>>,
}

impl CargoConfig {
    pub(crate) fn load(manifest: &Path) -> Result<Self, String> {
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
        let mut files = Vec::new();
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
            read_configuration(path, true, false, &mut active, &mut files)?;
        }
        let config = Self {
            files,
            cargo_version: OnceLock::new(),
        };
        if config
            .files
            .iter()
            .any(|file| file.table.contains_key("include"))
        {
            let (version, nightly) = config.cargo_version(&manifest)?;
            let unstable = || {
                std::env::var("CARGO_UNSTABLE_CONFIG_INCLUDE")
                    .ok()
                    .and_then(|value| value.parse::<bool>().ok())
                    .or_else(|| {
                        config.files.iter().rev().find_map(|file| {
                            file.table.get("unstable")?.get("config-include")?.as_bool()
                        })
                    })
                    .unwrap_or(false)
            };
            if version >= (1, 94) || nightly && unstable() {
                let mut files = Vec::new();
                for path in &paths {
                    read_configuration(path, true, true, &mut active, &mut files)?;
                }
                return Ok(Self {
                    files,
                    cargo_version: config.cargo_version,
                });
            }
        }
        Ok(config)
    }

    pub(crate) fn cargo_version(&self, manifest: &Path) -> Result<CargoVersion, String> {
        self.cargo_version
            .get_or_init(|| cargo_version(manifest))
            .clone()
    }

    pub(crate) fn hash_contents(&self, hasher: &mut impl Hasher) {
        self.files.len().hash(hasher);
        for file in &self.files {
            file.path.hash(hasher);
            file.raw.hash(hasher);
        }
    }

    pub(crate) fn has_source_replacement(&self) -> bool {
        let env_replaced = std::env::vars_os().any(|(name, _)| {
            let name = name.to_string_lossy();
            name.starts_with("CARGO_SOURCE_")
                && (name.ends_with("_DIRECTORY") || name.ends_with("_LOCAL_REGISTRY"))
        });
        env_replaced
            || self.files.iter().any(|file| {
                file.table
                    .get("source")
                    .and_then(toml::Value::as_table)
                    .is_some_and(|sources| {
                        sources.values().any(|entry| {
                            entry.get("directory").is_some()
                                || entry.get("local-registry").is_some()
                        })
                    })
            })
    }
}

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
    configuration: &CargoConfig,
) -> Result<Option<PathBuf>, String> {
    let from_env = std::env::var_os(LOCKFILE_PATH_ENV);
    let from_config = configuration.files.iter().rev().find_map(|file| {
        let setting = file.table.get("resolver")?.get("lockfile-path")?.as_str()?;
        Some(file.path.parent()?.parent()?.join(setting))
    });
    if from_env.is_none() && from_config.is_none()
        || configuration.cargo_version(manifest)?.0 < (1, 97)
    {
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

#[derive(Clone)]
pub(crate) struct TargetPlatform {
    pub(crate) name: String,
    pub(crate) cfg: Vec<Cfg>,
}

impl TargetPlatform {
    pub(crate) fn matches(&self, platform: Option<&Platform>) -> bool {
        platform.is_none_or(|platform| platform.matches(&self.name, &self.cfg))
    }
}

pub(crate) fn raw_platform_in(
    manifest: &Path,
    target_directory: &Path,
    target: Option<&str>,
    context: &Context,
) -> Result<String, String> {
    probe(
        manifest,
        target_directory,
        target,
        context,
        &["--print", "cfg", "--print", "target-libdir"],
    )
}

pub(crate) fn platform_in(
    manifest: &Path,
    target_directory: &Path,
    target: Option<&str>,
    context: &Context,
) -> Result<TargetPlatform, String> {
    parse_platform(&raw_platform_in(
        manifest,
        target_directory,
        target,
        context,
    )?)
}

pub(crate) fn reported_host(version: &str) -> Result<&str, String> {
    version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or_else(|| "Cargo's compiler did not report a host target".into())
}

pub(crate) fn compiler_version_in(
    manifest: &Path,
    target_directory: &Path,
    target: Option<&str>,
) -> Result<String, String> {
    probe(
        manifest,
        target_directory,
        target,
        &Context::default(),
        &["-vV"],
    )
}

pub(crate) fn raw_host_platform_in(
    manifest: &Path,
    target_directory: &Path,
    rustc_version: &str,
) -> Result<String, String> {
    let host = reported_host(rustc_version)?;
    probe(
        manifest,
        target_directory,
        Some(host),
        &Context::without_target_flags(),
        &["--print", "cfg", "--print", "target-libdir"],
    )
}

pub(crate) fn parse_platform_output(output: &str) -> Result<TargetPlatform, String> {
    parse_platform(output)
}

pub(crate) fn targeted(target: Option<&str>, configuration: &CargoConfig) -> bool {
    target.is_some()
        || std::env::var_os("CARGO_BUILD_TARGET").is_some()
        || configuration.files.iter().any(|file| {
            file.table
                .get("build")
                .and_then(|build| build.get("target"))
                .is_some_and(|target| match target {
                    toml::Value::Array(targets) => !targets.is_empty(),
                    _ => true,
                })
        })
}

pub(crate) fn ensure_cargo_target_initialized(
    manifest: &Path,
    target_directory: &Path,
    build_directory: Option<&Path>,
    target: Option<&str>,
) -> Result<(), String> {
    let need_target = !target_directory.exists();
    let need_build = build_directory.is_some_and(|dir| dir != target_directory && !dir.exists());
    if !need_target && !need_build {
        return Ok(());
    }
    let probe = tempfile::TempDir::new()
        .map_err(|error| format!("cannot prepare Cargo target probe: {error}"))?;
    fs::write(
        probe.path().join("Cargo.toml"),
        "[package]\nname = \"excra-target-init\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n",
    )
    .and_then(|()| fs::write(probe.path().join("lib.rs"), ""))
    .map_err(|error| format!("cannot prepare Cargo target probe: {error}"))?;
    let mut command = Command::new("cargo");
    command
        .current_dir(manifest.parent().expect("manifest has a parent"))
        .args(["rustc", "--offline", "--lib", "--manifest-path"])
        .arg(probe.path().join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target_directory)
        .env(LOCKFILE_PATH_ENV, probe.path().join("Cargo.lock"));
    if let Some(target) = target {
        command.args(["--target", target]);
    }
    if let Some(build_directory) = build_directory {
        command.env("CARGO_BUILD_BUILD_DIR", build_directory);
    } else {
        command.env("CARGO_BUILD_BUILD_DIR", target_directory);
    }
    let output = command
        .args(["--", "--print", "cfg"])
        .output()
        .map_err(|error| format!("cannot initialize Cargo target directory: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cannot initialize Cargo target directory: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

fn probe(
    manifest: &Path,
    target_directory: &Path,
    target: Option<&str>,
    context: &Context,
    rustc_args: &[&str],
) -> Result<String, String> {
    ensure_cargo_target_initialized(manifest, target_directory, None, target)?;
    let directory = target_directory.join("excra");
    let probe = tempfile::TempDir::new().map_err(|error| error.to_string())?;
    fs::write(
        probe.path().join("Cargo.toml"),
        "[package]\nname = \"excra-platform\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n",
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
    isolate_artifacts(&mut command, &directory.join("platform"));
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
    isolate_artifacts_split(command, directory, directory);
}

pub(crate) fn isolate_artifacts_split(
    command: &mut Command,
    target_directory: &Path,
    build_directory: &Path,
) {
    // Cargo 1.91 and later separate intermediates (CARGO_BUILD_BUILD_DIR) from
    // final outputs (--target-dir, including doc/). Documentation commands pass
    // the project's shared build directory so Cargo reuses compiled artifacts
    // while keeping rendered HTML/Markdown isolated per cache key. Older Cargo
    // ignores CARGO_BUILD_BUILD_DIR and keeps both under --target-dir.
    command
        .arg("--target-dir")
        .arg(target_directory)
        .env("CARGO_BUILD_BUILD_DIR", build_directory);
}

fn read_configuration(
    path: &Path,
    optional: bool,
    load_includes: bool,
    active: &mut HashSet<PathBuf>,
    configuration: &mut Vec<ConfigFile>,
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
    configuration.push(ConfigFile {
        path,
        raw: contents,
        table,
    });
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

    pub(crate) fn unit_features(&self, key: &UnitKey) -> Option<&[String]> {
        self.units.get(key).map(|unit| unit.features.as_slice())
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
    session: &CargoSession,
    metadata: &Metadata,
    index: &MetadataIndex<'_>,
    root: &Package,
    selection: &FeatureSelection,
    include_dev: bool,
    library: &FeatureGraph,
) -> Result<FeatureGraph, String> {
    let manifest = &session.manifest;
    let target = session.target.as_deref();
    let configuration = &session.config;
    let resolver_version = &session.resolver_version;
    let host = &session.host_platform;
    // Cargo tree selects a proc-macro package's library even when that package
    // also has a binary. A regular synthetic root exposes the binary's edges.
    let workspace_path = metadata.workspace_root.join("Cargo.toml");
    let workspace = fs::read_to_string(&workspace_path)
        .map_err(|error| format!("cannot read {workspace_path}: {error}"))?
        .parse::<toml::Table>()
        .map_err(|error| format!("cannot parse {workspace_path}: {error}"))?;
    let mut synthetic = format!(
        "[package]\nname = 'excra-consumer'\nversion = '0.0.0'\nedition = '{}'\n[workspace]\nresolver = '{resolver_version}'\n",
        root.edition,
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
            && !forwarded.is_empty()
            && host.matches(dependency.target.as_ref())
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
                                    && index.package(&key.0).is_some_and(|package| {
                                        package.name == dependency.name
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
    let temporary = tempfile::TempDir::new().map_err(|error| error.to_string())?;
    let synthetic_manifest = temporary.path().join("Cargo.toml");
    let synthetic_lockfile = temporary.path().join("Cargo.lock");
    let lockfile = configured_lockfile(manifest, configuration)?.unwrap_or_else(|| {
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
        &TreeRequest {
            selection: &selection,
            target,
            include_dev,
            context: &context,
        },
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

#[cfg(test)]
pub(crate) fn features(
    manifest: &Path,
    metadata: &Metadata,
    root: &Package,
    selection: &FeatureSelection,
    target: Option<&str>,
    include_dev: bool,
) -> Result<FeatureGraph, String> {
    let context = Context::default();
    features_with_context(
        manifest,
        metadata,
        root,
        &TreeRequest {
            selection,
            target,
            include_dev,
            context: &context,
        },
    )
}

fn tree_command(
    manifest: &Path,
    root_manifest: &Path,
    root_spec: &str,
    request: &TreeRequest<'_>,
) -> Command {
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
        .arg(root_manifest)
        .args(["--package", root_spec, "--edges"])
        .arg(if request.include_dev {
            "normal,build,dev"
        } else {
            "normal,build"
        })
        .args(request.selection.cargo_args());
    if let Some(target) = request.target {
        command.args(["--target", target]);
    }
    request.context.apply(&mut command);
    command
}

pub(crate) fn raw_tree(
    manifest: &Path,
    root_manifest: &Path,
    root_spec: &str,
    request: &TreeRequest<'_>,
) -> Result<String, String> {
    let mut command = tree_command(manifest, root_manifest, root_spec, request);
    // Repeated rows still carry edges and features; expand each Cargo unit once.
    tree_output(command.args(["--charset", "ascii", "--format", "\t{p}\t{f}"]))
}

pub(crate) fn parse_features_output(
    manifest: &Path,
    metadata: &Metadata,
    root: &Package,
    request: &TreeRequest<'_>,
    output: &str,
) -> Result<FeatureGraph, String> {
    let root_spec = package_spec(root);
    let mut by_name: HashMap<String, Vec<&Package>> =
        HashMap::with_capacity(metadata.packages.len());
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
                let mut inverted = tree_command(
                    manifest,
                    root.manifest_path.as_std_path(),
                    &root_spec,
                    request,
                );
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
    parse_tree(output, &labels)
}

pub(crate) fn features_with_context(
    manifest: &Path,
    metadata: &Metadata,
    root: &Package,
    request: &TreeRequest<'_>,
) -> Result<FeatureGraph, String> {
    let output = raw_tree(
        manifest,
        root.manifest_path.as_std_path(),
        &package_spec(root),
        request,
    )?;
    parse_features_output(manifest, metadata, root, request, &output)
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
    let proc_macros = if !repeated.is_empty() {
        labels
            .values()
            .filter(|package| package.targets.iter().any(|target| target.is_proc_macro()))
            .map(|package| &package.id)
            .collect::<HashSet<_>>()
    } else {
        HashSet::new()
    };
    while let Some((source, destination)) = repeated.pop() {
        let mut unit = units
            .get(&source)
            .ok_or_else(|| format!("missing repeated Cargo feature context for {}", source.0))?
            .clone();
        unit.host = destination.1;
        for (kind, child) in &mut unit.dependencies {
            let source_child = child.clone();
            let proc_macro = proc_macros.contains(&child.0);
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
                .map(|file| file.path.clone())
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
