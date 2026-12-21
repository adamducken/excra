use crate::cargo_graph::CargoConfig;
use cargo_metadata::{Metadata, Package};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const MEMBERS: &str = "EXCRA_COMPILER_WORKSPACE_MEMBERS";
const GENERAL: &str = "EXCRA_COMPILER_GENERAL_WRAPPER";
const WORKSPACE: &str = "EXCRA_COMPILER_WORKSPACE_WRAPPER";
const HTML_RUSTDOC: &str = "EXCRA_HTML_RUSTDOC";

#[derive(Clone, Default, Hash)]
pub(crate) struct Context {
    pub(crate) suppress_target_flags: bool,
    pub(crate) lockfile: Option<PathBuf>,
    executable: Option<PathBuf>,
    general: Option<OsString>,
    workspace: Option<OsString>,
    members: Vec<PathBuf>,
    encoded_members: String,
}

impl Context {
    pub(crate) fn without_target_flags() -> Self {
        Self {
            suppress_target_flags: true,
            ..Self::default()
        }
    }

    pub(crate) fn new(
        manifest: &Path,
        metadata: &Metadata,
        configuration: &CargoConfig,
    ) -> Result<Self, String> {
        let workspace = wrapper(
            manifest,
            configuration,
            "rustc-workspace-wrapper",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        );
        let general = wrapper(
            manifest,
            configuration,
            "rustc-wrapper",
            "RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
        );
        let Some(workspace) = workspace else {
            return Ok(Self {
                general,
                ..Self::default()
            });
        };
        let workspace_ids = metadata.workspace_members.iter().collect::<HashSet<_>>();
        let mut members = metadata
            .packages
            .iter()
            .filter(|package| workspace_ids.contains(&package.id))
            .map(|package| {
                package
                    .manifest_path
                    .parent()
                    .expect("manifest has a parent")
                    .as_std_path()
                    .canonicalize()
                    .map_err(|error| error.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        members.sort();
        Ok(Self {
            suppress_target_flags: false,
            lockfile: None,
            executable: Some(std::env::current_exe().map_err(|error| error.to_string())?),
            general,
            workspace: Some(workspace),
            encoded_members: serde_json::to_string(&members).map_err(|error| error.to_string())?,
            members,
        })
    }

    pub(crate) fn apply(&self, command: &mut Command) {
        if let Some(lockfile) = &self.lockfile {
            command.env(crate::cargo_graph::LOCKFILE_PATH_ENV, lockfile);
        }
        if self.suppress_target_flags {
            // An empty encoded value overrides every source of target flags.
            command.env("CARGO_ENCODED_RUSTFLAGS", "");
        }
        if let Some(executable) = &self.executable {
            command
                .env("RUSTC_WRAPPER", executable)
                .env("RUSTC_WORKSPACE_WRAPPER", "")
                .env(MEMBERS, &self.encoded_members)
                .env(GENERAL, self.general.as_deref().unwrap_or_default())
                .env(WORKSPACE, self.workspace.as_deref().unwrap_or_default());
        }
    }

    pub(crate) fn wraps(&self, package: &Package) -> bool {
        if self.members.is_empty() {
            return false;
        }
        package
            .manifest_path
            .parent()
            .and_then(|path| path.as_std_path().canonicalize().ok())
            .is_some_and(|path| self.members.binary_search(&path).is_ok())
    }

    pub(crate) fn workspace_enabled(&self) -> bool {
        self.workspace.is_some()
    }

    pub(crate) fn wrapper_enabled(&self) -> bool {
        self.workspace.is_some() || self.general.is_some()
    }
}

fn wrapper(
    manifest: &Path,
    configuration: &CargoConfig,
    key: &str,
    environment: &str,
    build_environment: &str,
) -> Option<OsString> {
    let configured = if let Some(value) =
        std::env::var_os(environment).or_else(|| std::env::var_os(build_environment))
    {
        Some((
            value,
            manifest
                .parent()
                .expect("manifest has a parent")
                .to_path_buf(),
        ))
    } else {
        configuration.files.iter().rev().find_map(|file| {
            let value = file.table.get("build")?.get(key)?.as_str()?;
            Some((
                OsString::from(value),
                file.path.parent()?.parent()?.to_path_buf(),
            ))
        })
    };
    configured.and_then(|(value, base)| {
        if value.is_empty() {
            return None;
        }
        // Cargo searches PATH for bare executable names; other config paths
        // are relative to the directory containing the .cargo directory.
        let path = Path::new(&value);
        Some(if path.components().count() > 1 && path.is_relative() {
            base.join(path).into_os_string()
        } else {
            value
        })
    })
}

pub(crate) fn rustdoc_executable(manifest: &Path, configuration: &CargoConfig) -> OsString {
    wrapper(
        manifest,
        configuration,
        "rustdoc",
        "RUSTDOC",
        "CARGO_BUILD_RUSTDOC",
    )
    .unwrap_or_else(|| "rustdoc".into())
}

pub(crate) fn rustc_executables(manifest: &Path, configuration: &CargoConfig) -> Vec<OsString> {
    let mut executables = vec![
        wrapper(
            manifest,
            configuration,
            "rustc",
            "RUSTC",
            "CARGO_BUILD_RUSTC",
        )
        .unwrap_or_else(|| "rustc".into()),
    ];
    for (key, env, build_env) in [
        (
            "rustc-wrapper",
            "RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
        ),
        (
            "rustc-workspace-wrapper",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        ),
    ] {
        if let Some(value) = wrapper(manifest, configuration, key, env, build_env) {
            executables.push(value);
        }
    }
    executables
}

pub(crate) fn validate_documentation_html(
    command: &mut Command,
    rustdoc: &OsStr,
) -> Result<(), String> {
    command
        .env(
            "RUSTDOC",
            std::env::current_exe().map_err(|error| error.to_string())?,
        )
        .env(HTML_RUSTDOC, rustdoc);
    Ok(())
}

pub(crate) fn is_wrapper() -> bool {
    std::env::var_os(MEMBERS).is_some() || std::env::var_os(HTML_RUSTDOC).is_some()
}

pub(crate) fn run_wrapper() -> Result<ExitCode, String> {
    // Cargo's rustc wrapper protocol starts with the compiler executable;
    // its direct rustdoc invocation starts with options. Both inherit our env.
    if let Some(rustdoc) = std::env::var_os(HTML_RUSTDOC)
        && std::env::args_os()
            .nth(1)
            .is_none_or(|argument| argument.as_encoded_bytes().starts_with(b"-"))
    {
        let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
        let private = "--document-private-items";
        if arguments.iter().any(|argument| {
            argument == private
                || argument
                    .to_str()
                    .and_then(|argument| argument.strip_prefix('@'))
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .is_some_and(|contents| contents.lines().any(|line| line == private))
        }) {
            return Err(format!("{private} is incompatible with public API lookup"));
        }
        // Comment HTML must not escape rustdoc's wrappers and forge metadata.
        // Force diagnostics despite crate lint levels or --cap-lints, without
        // replacing any configured rustdoc flags or package selection.
        let mut command = Command::new(&rustdoc);
        command
            .args(arguments)
            .arg("--force-warn=rustdoc::invalid_html_tags")
            .env_remove(HTML_RUSTDOC)
            .env("RUSTDOC", &rustdoc);
        return exec_or_status(command, "cannot run rustdoc");
    }
    let members: Vec<PathBuf> =
        serde_json::from_str(&std::env::var(MEMBERS).map_err(|error| error.to_string())?)
            .map_err(|error| format!("invalid compiler wrapper routing: {error}"))?;
    let mut arguments = std::env::args_os().skip(1);
    let compiler = arguments.next().ok_or("missing wrapped compiler")?;
    let arguments = arguments.collect::<Vec<_>>();
    // Informational probes use Cargo's workspace wrapper even when they inherit
    // package context. Print modes that compile retain membership routing.
    let probe = arguments.iter().enumerate().any(|(index, argument)| {
        if matches!(argument.to_str(), Some("-vV" | "-V" | "--version")) {
            return true;
        }
        let print = if argument == "--print" {
            arguments.get(index + 1).and_then(|value| value.to_str())
        } else {
            argument
                .to_str()
                .and_then(|value| value.strip_prefix("--print="))
        };
        print.is_some_and(|value| {
            !matches!(
                value.split('=').next(),
                Some("link-args" | "native-static-libs")
            )
        })
    });
    let member = probe
        || std::env::var_os("CARGO_MANIFEST_DIR").is_none_or(|directory| {
            Path::new(&directory)
                .canonicalize()
                .is_ok_and(|path| members.contains(&path))
        });
    let general = std::env::var_os(GENERAL).filter(|value| !value.is_empty());
    let workspace = std::env::var_os(WORKSPACE).filter(|value| !value.is_empty());
    let mut invocation = Vec::new();
    invocation.extend(general.iter().cloned());
    if member {
        invocation.extend(workspace.iter().cloned());
    }
    invocation.push(compiler);
    let mut command = Command::new(&invocation[0]);
    command
        .args(&invocation[1..])
        .args(arguments)
        .env_remove(HTML_RUSTDOC)
        .env_remove(MEMBERS)
        .env_remove(GENERAL)
        .env_remove(WORKSPACE)
        .env("RUSTC_WRAPPER", general.as_deref().unwrap_or_default())
        .env(
            "RUSTC_WORKSPACE_WRAPPER",
            workspace.as_deref().unwrap_or_default(),
        );
    exec_or_status(command, "cannot run compiler wrapper")
}

fn exec_or_status(mut command: Command, context: &str) -> Result<ExitCode, String> {
    #[cfg(unix)]
    if std::env::var_os("LLVM_PROFILE_FILE").is_none() {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        return Err(format!("{context}: {error}"));
    }
    let status = command
        .status()
        .map_err(|error| format!("{context}: {error}"))?;
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}
