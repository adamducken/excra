use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

fn member(root: &Path, name: &str, manifest: &str, source: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.join("src")).unwrap();
    fs::write(path.join("Cargo.toml"), manifest).unwrap();
    fs::write(path.join("src/lib.rs"), source).unwrap();
}

fn project() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
members = ["app", "build-api"]
exclude = ["api", "inner", "dev-api"]
resolver = "3"
"#,
    )
    .unwrap();
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2024"
[dependencies]
alias = { package = "api", path = "../api", default-features = false }
[dev-dependencies]
dev_api = { package = "dev-api", path = "../dev-api", default-features = false, features = ["enabled"] }
[build-dependencies]
build_api = { package = "build-api", path = "../build-api", default-features = false, features = ["enabled"] }
[features]
default = ["alias/base"]
extra = ["alias/extra"]
"#,
        "",
    );
    member(
        root,
        "api",
        r#"
[package]
name = "api"
version = "1.2.3"
edition = "2024"
[dependencies]
inner = { path = "../inner" }
[features]
default = ["off"]
off = []
base = []
extra = []
"#,
        r#"
//! Example API documentation.
/// A **record** with a field and a method.
#[derive(Debug)]
pub struct Record {
    /// The stored value.
    pub value: u8,
}
impl Record {
    /// Read the stored value.
    pub fn read(&self) -> u8 { self.value }
    pub const LIMIT: u8 = 8;
}
pub mod nested { /// A nested item.
    pub struct Item;
}
pub mod r#type { pub struct r#match; }
mod hidden { pub struct Original; }
pub use hidden::Original as Renamed;
pub use inner as external;
pub use inner::Kind;
pub trait Worker { fn run(&self) -> u8; }
pub type Number = u8;
pub const LIMIT: u8 = 8;
pub static VALUE: u8 = 2;
pub union Bits { pub byte: u8, pub number: u16 }
#[macro_export] macro_rules! create { () => { 1 }; }
pub struct Mixed;
#[macro_export] macro_rules! Mixed { () => { 1 }; }
#[cfg(feature = "base")] pub fn baseline(value: u8) -> u8 { value }
#[cfg(feature = "extra")] pub struct Extra;
#[cfg(feature = "off")] pub struct Off;
#[cfg(doc)] pub struct DocOnly;
#[doc(hidden)] pub struct Hidden;
"#,
    );
    member(
        root,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "/// A choice.\npub enum Kind { /// First choice.\nOne, Two }\n",
    );
    for name in ["dev-api", "build-api"] {
        member(
            root,
            name,
            &format!(
                r#"
[package]
name = "{name}"
version = "0.1.0"
edition = "2024"
[features]
default = ["off"]
off = []
enabled = []
"#
            ),
            "#[cfg(feature = \"enabled\")] pub struct Enabled;\n#[cfg(feature = \"off\")] pub struct Off;\n",
        );
    }
    fs::write(root.join("app/build.rs"), "fn main() {}\n").unwrap();
    let output = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    dir
}

fn query(root: &Path, import: &str, flags: &[&str]) -> Output {
    query_command(root, import, flags).output().unwrap()
}

fn query_command(root: &Path, import: &str, flags: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_excra"));
    command
        .arg(import)
        .arg("--root")
        .arg(root)
        .args(["--package", "app"])
        .args(flags)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TERM_COLOR", "never")
        .env("RUSTC_BOOTSTRAP", "0");
    command
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn failure(output: Output) -> String {
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    String::from_utf8(output.stderr).unwrap()
}

fn paths(report: &str, label: &str) -> Vec<PathBuf> {
    report
        .lines()
        .filter_map(|line| line.strip_prefix(label))
        .map(PathBuf::from)
        .collect()
}

#[test]
fn stable_rustdoc_pages_become_saved_markdown_with_api_details() {
    let dir = project();
    let lock = fs::read(dir.path().join("Cargo.lock")).unwrap();
    let report = success(query(
        dir.path(),
        "use alias::{Record, baseline, Worker, Number, LIMIT, VALUE, Bits, create};",
        &[],
    ));
    for text in [
        "crate: api",
        "version: 1.2.3",
        "dependency: normal",
        "pub struct Record",
        "pub value: u8",
        "The stored value.",
        "Read the stored value.",
        "fn read",
        "Trait Implementations",
        "Debug",
        "pub fn baseline",
        "fn run",
        "pub type Number",
        "pub const LIMIT",
        "pub static VALUE",
        "pub union Bits",
        "macro_rules! create",
    ] {
        assert!(report.contains(text), "missing {text}");
    }
    assert!(!report.contains("Copy item path"));
    assert!(!report.contains("Skip to main content"));
    assert!(report.contains("```"));
    let html = paths(&report, "source: ");
    let markdown = paths(&report, "markdown: ");
    assert_eq!(html.len(), 8);
    assert_eq!(markdown.len(), 8);
    for (html, markdown) in html.iter().zip(&markdown) {
        assert!(html.is_file());
        assert_eq!(html.extension().unwrap(), "html");
        assert_eq!(markdown, &html.with_extension("md"));
        let content = fs::read_to_string(markdown).unwrap();
        assert!(!content.trim().is_empty());
        assert!(report.contains(&content));
    }
    assert_eq!(fs::read(dir.path().join("Cargo.lock")).unwrap(), lock);
}

#[test]
fn modules_raw_identifiers_reexports_and_variants_follow_html() {
    let dir = project();
    let report = success(query(
        dir.path(),
        "use alias::{nested::{self, Item}, r#type::r#match, Renamed as Local, Kind::One, DocOnly};",
        &[],
    ));
    for text in [
        "import: use alias::nested::{self};",
        "pub struct Item",
        "import: use alias::r#type::r#match;",
        "# Struct match",
        "pub struct Renamed",
        "pub enum Kind",
        "First choice.",
        "pub struct DocOnly",
    ] {
        assert!(report.contains(text), "missing {text}");
    }
    assert!(failure(query(dir.path(), "use alias::Hidden;", &[])).contains("not found"));
    let external = success(query(dir.path(), "use alias::external::Kind;", &[]));
    assert!(
        external.contains("re-exported from: inner 0.1.0"),
        "{external}"
    );
    assert!(external.contains("pub enum Kind"), "{external}");
    assert!(external.contains("First choice."), "{external}");
    assert!(
        paths(&external, "source: ")[0].ends_with("inner/enum.Kind.html"),
        "{external}"
    );
    let external_root = success(query(dir.path(), "use alias::external::{self};", &[]));
    assert!(
        paths(&external_root, "source: ")[0].ends_with("inner/index.html"),
        "{external_root}"
    );
    assert!(failure(query(dir.path(), "use alias::external::Missing;", &[])).contains("not found"));
    assert!(failure(query(dir.path(), "use alias::nested::Missing;", &[])).contains("not found"));
}

#[test]
fn unicode_identifiers_resolve_equivalent_nfc_spellings_and_preserve_reports() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub struct Café;
pub mod café {
    pub enum Choix { Café, Autre }
    pub mod entrée { pub struct Élément; }
}
pub mod a { #[doc(inline)] pub use crate::Café as Résumé; }
pub mod b { #[doc(inline)] pub use crate::Café as Résumé; }
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
"#,
    )
    .unwrap();
    let composed =
        "use alias::{Café, café::{self, Choix::Café as Variant, entrée::Élément}, Résumé};";
    let decomposed = "use alias::{r#Cafe\u{301}, r#cafe\u{301}::{self, Choix::r#Cafe\u{301} as Variant, entre\u{301}e::E\u{301}le\u{301}ment}, Re\u{301}sume\u{301}};";
    fs::write(root.join("app/src/lib.rs"), decomposed).unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let canonical = success(query(root, composed, &[]));
    let equivalent = success(query(root, decomposed, &[]));
    assert_eq!(
        paths(&canonical, "source: "),
        paths(&equivalent, "source: ")
    );
    assert_eq!(paths(&equivalent, "source: ").len(), 5);
    assert!(equivalent.contains("import: use alias::r#Cafe\u{301};"));
    assert!(equivalent.contains("import: use alias::r#cafe\u{301}::{self};"));
    assert!(equivalent.contains("import: use alias::r#cafe\u{301}::Choix::r#Cafe\u{301};"));
    assert!(equivalent.contains("import: use alias::Re\u{301}sume\u{301};"));
}

#[test]
fn private_documentation_mode_is_rejected() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        "struct Secret; mod inner { pub struct Exposed; } pub struct Public;",
    )
    .unwrap();
    let response = root.join("rustdoc-args");
    fs::write(&response, "--document-private-items\n").unwrap();
    for (item, flags) in [
        ("Secret", "--document-private-items".to_string()),
        ("inner::Exposed", format!("@{}", response.display())),
        ("Public", "--document-private-items".to_string()),
    ] {
        let output = query_command(root, &format!("use alias::{item};"), &[])
            .env("RUSTDOCFLAGS", flags)
            .output()
            .unwrap();
        let error = failure(output);
        assert!(
            error.contains("--document-private-items is incompatible with public API lookup"),
            "{error}"
        );
    }
    let report = success(query(root, "use alias::Public;", &[]));
    assert!(report.contains("pub struct Public"), "{report}");
}

#[test]
fn documentation_html_cannot_introduce_reexports_globs_or_variants() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
//! <dl><dt id="reexport.Ghost"><a href="struct.Real.html">Real</a></dt></dl>
//! <dl class="item-table reexports"><dt id="reexport.Forged"><code>pub use <a href="struct.Real.html">Real</a> as Forged;</code></dt></dl>
//! <dl><dt><code>pub use <a href="hidden/index.html">hidden</a>::*;</code></dt></dl>
//! <dl class="item-table"><dt><code>pub extern crate <a href="index.html">self</a> as fake;</code></dt></dl>
pub extern crate self as facade;
pub struct Real;
pub mod hidden { pub struct Leaked; }
pub mod exports { pub struct Genuine; }
#[doc(no_inline)] pub use exports::Genuine as Alias;
#[doc(no_inline)] pub use exports::*;
/// <section id="variant.Phantom" class="variant"><h3>Phantom</h3></section>
pub enum E {
    /// <section id="variant.Invented" class="variant"><h3>Invented</h3></section>
    Present,
}
"#,
    )
    .unwrap();
    let report = success(query(
        root,
        "use alias::{Real, Alias, Genuine, E::Present, facade, facade::Real as ViaFacade};",
        &[],
    ));
    let pages = paths(&report, "source: ");
    assert!(pages[4].ends_with("api/index.html"));
    assert_eq!(pages[0], pages[5]);
    for name in [
        "Ghost",
        "Forged",
        "fake",
        "Leaked",
        "E::Phantom",
        "E::Invented",
    ] {
        fs::write(root.join("app/src/lib.rs"), format!("use alias::{name};")).unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!checked.status.success(), "{name}: {checked:?}");
        assert!(
            String::from_utf8_lossy(&checked.stderr).contains("unresolved import"),
            "{name}: {checked:?}"
        );
        let error = failure(query(root, &format!("use alias::{name};"), &[]));
        assert!(error.contains("not found"), "{name}: {error}");
    }
}

#[test]
fn escaped_documentation_wrappers_are_rejected_even_when_lints_are_suppressed() {
    let dir = project();
    let root = dir.path();
    for (declaration, payload, name) in [
        (
            "",
            r#"</div></details><dl class="item-table reexports"><dt id="reexport.Item"><code>pub use <a class="struct" href="original/struct.Secret.html">Secret</a> as Item;</code></dt></dl><details><div class="docblock">"#,
            "Item",
        ),
        (
            "",
            r#"</div></details><dl class="item-table reexports"><dt><code>pub use <a href="original/index.html">original</a>::*;</code></dt></dl><details><div class="docblock">"#,
            "Secret",
        ),
        (
            "pub enum E { Present }",
            r#"</div></details><div class="variants"><section id="variant.Invented" class="variant"></section></div><details><div class="docblock">"#,
            "E::Invented",
        ),
    ] {
        fs::write(
            root.join("api/src/lib.rs"),
            if declaration.is_empty() {
                format!(
                    "#![allow(rustdoc::invalid_html_tags)]\n//! {payload}\n\
                     pub mod original {{ pub struct Secret {{ pub forged: u8 }} }}"
                )
            } else {
                format!("#![allow(rustdoc::invalid_html_tags)]\n/// {payload}\n{declaration}")
            },
        )
        .unwrap();
        for _ in 0..2 {
            let output = query_command(root, &format!("use alias::{name};"), &[])
                .env("CARGO_ENCODED_RUSTDOCFLAGS", "--cap-lints\x1fallow")
                .output()
                .unwrap();
            let error = failure(output);
            assert!(
                error.contains("invalid documentation HTML"),
                "{name}: {error}"
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn html_validation_preserves_configured_rustdoc_executables() {
    use std::os::unix::fs::PermissionsExt;

    let dir = project();
    let root = dir.path();
    let rustdoc = root.join("rustdoc-wrapper");
    fs::write(&rustdoc, "#!/bin/sh\nexec rustdoc --cfg wrapped \"$@\"\n").unwrap();
    fs::set_permissions(&rustdoc, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    for setting in ["RUSTDOC", "CARGO_BUILD_RUSTDOC", "config"] {
        fs::write(
            root.join("api/src/lib.rs"),
            "#![allow(unexpected_cfgs)]\n#[cfg(wrapped)] pub struct Wrapped;",
        )
        .unwrap();
        let mut command = query_command(root, "use alias::Wrapped;", &[]);
        command
            .env_remove("RUSTDOC")
            .env_remove("CARGO_BUILD_RUSTDOC");
        if setting == "config" {
            fs::write(
                root.join(".cargo/config.toml"),
                "[build]\nrustdoc = \"./rustdoc-wrapper\"\n",
            )
            .unwrap();
        } else {
            command.env(setting, &rustdoc);
        }
        let report = success(command.output().unwrap());
        assert!(report.contains("pub struct Wrapped"), "{setting}: {report}");
        fs::write(
            root.join("api/src/lib.rs"),
            "//! </div></details>\npub struct Wrapped;",
        )
        .unwrap();
        let error = failure(command.output().unwrap());
        assert!(
            error.contains("invalid documentation HTML"),
            "{setting}: {error}"
        );
    }
}

#[test]
fn cached_docs_respect_root_features_and_do_not_add_dependency_defaults() {
    let dir = project();
    let report = success(query(
        dir.path(),
        "use alias::Extra;",
        &["--features", "extra"],
    ));
    assert!(report.contains("root features: --features extra"));
    let saved = paths(&report, "markdown: ")[0].clone();
    assert!(failure(query(dir.path(), "use alias::Extra;", &[])).contains("not found"));
    assert!(saved.is_file());
    assert!(failure(query(dir.path(), "use alias::Off;", &[])).contains("not found"));
    assert!(
        failure(query(
            dir.path(),
            "use alias::baseline;",
            &["--no-default-features"]
        ))
        .contains("not found")
    );
    let report = success(query(dir.path(), "use alias::Extra;", &["--all-features"]));
    assert!(report.contains("root features: --all-features"));
}

#[test]
fn dev_and_build_docs_require_opt_in_and_use_resolved_features() {
    let dir = project();
    for (name, flag, context) in [
        ("dev_api", "--include-dev", "dev"),
        ("build_api", "--include-build", "build"),
    ] {
        assert!(failure(query(dir.path(), &format!("use {name}::Enabled;"), &[])).contains(flag));
        let report = success(query(dir.path(), &format!("use {name}::Enabled;"), &[flag]));
        assert!(
            report.contains(&format!("dependency: {context}")),
            "{report}"
        );
        assert!(report.contains("pub struct Enabled"));
        assert!(
            failure(query(dir.path(), &format!("use {name}::Off;"), &[flag])).contains("not found")
        );
    }
    let report = success(query(
        dir.path(),
        "use alias::Record;",
        &["--all-features", "--include-dev", "--include-build"],
    ));
    assert!(report.contains("pub struct Record"));
}

#[test]
fn external_build_only_packages_are_documented_in_isolation() {
    let dir = project();
    let manifest = dir.path().join("Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("members = [\"app\", \"build-api\"]", "members = [\"app\"]")
            .replace(
                "exclude = [\"api\", \"inner\", \"dev-api\"]",
                "exclude = [\"api\", \"inner\", \"dev-api\", \"build-api\"]",
            ),
    )
    .unwrap();
    let report = success(query(
        dir.path(),
        "use build_api::Enabled;",
        &["--include-build"],
    ));
    assert!(report.contains("pub struct Enabled"));
    assert!(report.contains("dependency: build"));
}

#[test]
fn configured_build_directory_is_shared_for_docs_while_probes_stay_isolated() {
    let dir = project();
    let root = dir.path();
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[build]\nbuild-dir = 'shared-build'\n",
    )
    .unwrap();
    let report = success(
        query_command(root, "use alias::Record;", &[])
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .output()
            .unwrap(),
    );
    let page = paths(&report, "source: ").remove(0);
    let doc_target = page.ancestors().nth(3).unwrap().to_path_buf();
    let shared_build = root.join("shared-build");
    let probe_build = root.join("target/excra/platform");
    assert!(
        !fs::read_dir(root.join("target/excra"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with("build-")),
        "shared-target must not create target/excra/build-*"
    );
    // Cargo 1.100 moved debug/.fingerprint/<package>-<hash> to
    // debug/build/<package>/<hash>/fingerprint.
    let has_fingerprint = |build: &Path, package: &str| {
        let debug = build.join("debug");
        let legacy = debug.join(".fingerprint");
        let prefix = format!("{package}-");
        if legacy.is_dir()
            && fs::read_dir(legacy).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&prefix)
            })
        {
            return true;
        }
        let units = debug.join("build").join(package);
        units.is_dir()
            && fs::read_dir(units)
                .unwrap()
                .any(|entry| entry.unwrap().path().join("fingerprint").is_dir())
    };
    assert!(
        ![".fingerprint", "deps", "build"]
            .iter()
            .any(|dir| doc_target.join("debug").join(dir).exists()),
        "isolated doc target must not store compiled debug intermediates"
    );
    assert!(
        has_fingerprint(&shared_build, "api"),
        "missing api fingerprint in {shared_build:?}"
    );
    assert!(
        !has_fingerprint(&shared_build, "excra-platform"),
        "shared build directory must not receive excra-platform probes"
    );
    assert!(
        has_fingerprint(&probe_build, "excra-platform"),
        "missing probe fingerprint in {probe_build:?}"
    );
}

#[test]
fn only_the_requested_crate_is_documented_completely_and_builds_are_reused() {
    let dir = project();
    fs::write(
        dir.path().join("app/src/lib.rs"),
        "compile_error!(\"the consuming app must not be documented\");",
    )
    .unwrap();
    fs::write(
        dir.path().join("app/build.rs"),
        "fn main() { panic!(\"the consuming app must not be built\"); }",
    )
    .unwrap();
    fs::write(
        dir.path().join("api/build.rs"),
        r#"
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("build-count");
    let previous = std::fs::read_to_string(&path).unwrap_or_default();
    std::fs::write(path, format!("{previous}built\n")).unwrap();
}
"#,
    )
    .unwrap();
    let unrelated = TempDir::new().unwrap();
    member(
        unrelated.path(),
        "unrelated",
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "compile_error!(\"unrelated dependencies must not be built\");",
    );
    let manifest = dir.path().join("app/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest).unwrap().replace(
            "[dependencies]",
            &format!(
                "[dependencies]\nunrelated = {{ path = {:?} }}",
                unrelated.path().join("unrelated")
            ),
        ),
    )
    .unwrap();
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(lock.status.success());

    let first = query(dir.path(), "use alias::Record;", &[]);
    let progress = String::from_utf8_lossy(&first.stderr);
    assert!(progress.contains("Documenting api"), "{progress}");
    assert!(!progress.contains("Documenting app"));
    let report = success(first);
    assert!(!report.contains("pub trait Worker"));
    let page = paths(&report, "source: ")[0].clone();
    let crate_docs = page.parent().unwrap();
    for file in [
        "index.html",
        "all.html",
        "struct.Record.html",
        "struct.Record.md",
        "trait.Worker.html",
        "nested/struct.Item.html",
    ] {
        assert!(crate_docs.join(file).is_file(), "missing {file}");
    }
    assert!(
        !crate_docs.join("trait.Worker.md").exists(),
        "default on-demand query should not convert unrequested sibling pages"
    );
    let docs = crate_docs.parent().unwrap();
    for crate_name in ["app", "inner", "unrelated", "dev_api", "build_api"] {
        assert!(!docs.join(crate_name).exists(), "documented {crate_name}");
    }
    let html_time = fs::metadata(&page).unwrap().modified().unwrap();
    let markdown_time = fs::metadata(page.with_extension("md"))
        .unwrap()
        .modified()
        .unwrap();
    let second = query(dir.path(), "use alias::nested::Item;", &[]);
    let progress = String::from_utf8_lossy(&second.stderr);
    assert!(!progress.contains("Documenting api"), "{progress}");
    let report = success(second);
    assert_eq!(
        paths(&report, "source: ")[0].parent().unwrap(),
        crate_docs.join("nested")
    );
    assert!(crate_docs.join("nested/struct.Item.md").is_file());
    assert_eq!(fs::metadata(&page).unwrap().modified().unwrap(), html_time);
    assert_eq!(
        fs::metadata(page.with_extension("md"))
            .unwrap()
            .modified()
            .unwrap(),
        markdown_time
    );
    let all = query(dir.path(), "use alias::Record;", &["--all-markdown"]);
    let progress = String::from_utf8_lossy(&all.stderr);
    assert!(!progress.contains("Documenting api"), "{progress}");
    let _ = success(all);
    for file in [
        "index.md",
        "all.md",
        "fn.baseline.md",
        "trait.Worker.md",
        "enum.Kind.md",
        "struct.Renamed.md",
        "nested/index.md",
        "nested/struct.Item.md",
    ] {
        assert!(crate_docs.join(file).is_file(), "missing {file}");
    }
    assert_eq!(
        fs::metadata(page.with_extension("md"))
            .unwrap()
            .modified()
            .unwrap(),
        markdown_time
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("build-count")).unwrap(),
        "built\n"
    );
    let source = dir.path().join("api/src/lib.rs");
    fs::write(
        &source,
        fs::read_to_string(&source).unwrap().replace(
            "A **record** with a field and a method.",
            "Updated record documentation.",
        ),
    )
    .unwrap();
    let updated = success(query(dir.path(), "use alias::Record;", &[]));
    assert!(updated.contains("Updated record documentation."));
    assert_eq!(paths(&updated, "source: ")[0], page);
}

#[test]
fn an_external_package_used_normally_and_for_builds_has_both_reports() {
    let dir = project();
    let manifest = dir.path().join("app/Cargo.toml");
    fs::write(&manifest, fs::read_to_string(&manifest).unwrap().replace(
        "[build-dependencies]",
        "[build-dependencies]\nalias = { package = \"api\", path = \"../api\", default-features = false }"
    )).unwrap();
    let report = success(query(
        dir.path(),
        "use alias::Record;",
        &["--include-build"],
    ));
    assert!(report.contains("dependency: normal"));
    assert!(report.contains("dependency: build"));
    assert_eq!(paths(&report, "markdown: ").len(), 2);
}

#[test]
fn explicit_and_cargo_configured_targets_find_the_generated_docs() {
    let dir = project();
    let output = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(output.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let report = success(query(dir.path(), "use alias::Record;", &["--target", host]));
    assert!(
        paths(&report, "source: ")[0]
            .to_string_lossy()
            .contains(host)
    );
    let report = success(query(
        dir.path(),
        "use build_api::Enabled;",
        &["--target", host, "--include-build"],
    ));
    assert!(
        paths(&report, "source: ")[0]
            .to_string_lossy()
            .contains(host)
    );
    let default = success(query(dir.path(), "use alias::Record;", &[]));
    let default_page = paths(&default, "source: ")[0].clone();
    fs::create_dir(dir.path().join(".cargo")).unwrap();
    fs::write(
        dir.path().join(".cargo/config.toml"),
        format!("[build]\ntarget = \"{host}\"\n"),
    )
    .unwrap();
    let report = success(query(dir.path(), "use alias::Record;", &[]));
    assert_ne!(paths(&report, "source: ")[0], default_page);
    assert!(
        paths(&report, "source: ")[0]
            .to_string_lossy()
            .contains(host)
    );
}

#[test]
fn included_target_changes_select_the_current_cargo_documentation_artifact() {
    let dir = project();
    let root = dir.path();
    let output = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(output.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    fs::create_dir_all(root.join(".cargo/nested")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "include = ['selection.toml', { path = 'optional.toml', optional = true }]\n",
    )
    .unwrap();
    fs::write(
        root.join(".cargo/selection.toml"),
        "include = [{ path = 'nested/target.toml' }]\n",
    )
    .unwrap();
    let config = root.join(".cargo/nested/target.toml");
    fs::write(&config, "[build]\n").unwrap();
    let source = root.join("api/src/lib.rs");
    fs::write(&source, "pub fn item(_: u8) {}").unwrap();
    let native = success(query(root, "use alias::item;", &[]));
    assert!(native.contains("pub fn item(_: u8)"), "{native}");
    let native_page = paths(&native, "source: ")[0].clone();
    fs::write(&config, format!("[build]\ntarget = '{host}'\n")).unwrap();
    fs::write(&source, "pub fn item(_: u16) {}").unwrap();
    let targeted = success(query(root, "use alias::item;", &[]));
    assert!(targeted.contains("pub fn item(_: u16)"), "{targeted}");
    let targeted_page = paths(&targeted, "source: ")[0].clone();
    assert!(targeted_page.ends_with(Path::new(host).join("doc/api/fn.item.html")));
    let generation = |page: &Path| {
        page.ancestors()
            .find(|directory| directory.join(".lock").is_file())
            .unwrap()
            .to_path_buf()
    };
    assert_ne!(generation(&native_page), generation(&targeted_page));

    // A stale native output must not outrank the current Cargo artifact,
    // including when Cargo reuses an already generated target page.
    let stale_page = generation(&targeted_page).join("build/doc/api/fn.item.html");
    fs::create_dir_all(stale_page.parent().unwrap()).unwrap();
    fs::copy(&native_page, &stale_page).unwrap();
    let cached = success(query(root, "use alias::item;", &[]));
    assert!(cached.contains("pub fn item(_: u16)"), "{cached}");
    assert_eq!(paths(&cached, "source: ")[0], targeted_page);

    fs::write(&config, "[build]\n").unwrap();
    fs::write(&source, "pub fn item(_: u32) {}").unwrap();
    let native_again = success(query(root, "use alias::item;", &[]));
    assert!(
        native_again.contains("pub fn item(_: u32)"),
        "{native_again}"
    );
    assert_eq!(paths(&native_again, "source: ")[0], native_page);
}

#[test]
fn host_documentation_preserves_compiler_flag_routing() {
    let output = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(output.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let target_flags = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        host.replace('-', "_").to_uppercase()
    );
    for source in [
        "plain",
        "encoded",
        "build-env",
        "target-env",
        "build",
        "triple",
        "cfg",
    ] {
        let dir = project();
        let root = dir.path();
        member(
            root,
            "app",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[build-dependencies]\nalias = { package = \"api\", path = \"../api\" }\n",
            "",
        );
        member(
            root,
            "api",
            "[package]\nname = \"api\"\nversion = \"1.2.3\"\nedition = \"2024\"\n[dependencies]\ninner = { path = \"../inner\" }\n[build-dependencies]\ninner = { path = \"../inner\" }\n[target.'cfg(host_flag)'.dependencies]\npositive = { path = '../positive' }\n[target.'cfg(not(host_flag))'.dependencies]\nnegative = { path = '../negative' }\n",
            "pub use inner::Kind;",
        );
        member(
            root,
            "inner",
            "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            "#![allow(unexpected_cfgs)]\npub enum Kind { Base, #[cfg(host_flag)] Flagged }",
        );
        for (name, item) in [("positive", "Positive"), ("negative", "Negative")] {
            member(
                root,
                name,
                &format!(
                    "[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\n"
                ),
                &format!("pub struct {item};"),
            );
        }
        success(
            Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        fs::create_dir(root.join(".cargo")).unwrap();
        for selection in ["native", "cli", "config", "env"] {
            let predicate = if selection == "native" {
                "host_flag"
            } else {
                "not(host_flag)"
            };
            fs::write(root.join("app/Cargo.toml"), format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[target.'cfg({predicate})'.build-dependencies]\nalias = {{ package = \"api\", path = \"../api\" }}\n"
            )).unwrap();
            let mut config = match source {
                "build" => "[build]\nrustflags = ['--cfg', 'host_flag']\n".to_string(),
                "triple" => format!("[target.{host}]\nrustflags = ['--cfg', 'host_flag']\n"),
                "cfg" => "[target.'cfg(all())']\nrustflags = ['--cfg', 'host_flag']\n".to_string(),
                _ => String::new(),
            };
            if selection == "config" {
                if source != "build" {
                    config.push_str("[build]\n");
                }
                config.push_str(&format!("target = '{host}'\n"));
            }
            fs::write(root.join(".cargo/config.toml"), config).unwrap();
            let build = if selection == "native" {
                "fn main() { let _ = inner::Kind::Flagged; }"
            } else {
                "fn main() { match inner::Kind::Base { inner::Kind::Base => () } }"
            };
            fs::write(root.join("api/build.rs"), build).unwrap();
            fs::write(
                root.join("app/build.rs"),
                build.replace("inner::", "alias::"),
            )
            .unwrap();
            let mut check = Command::new("cargo");
            check
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root);
            let mut query = query_command(root, "use alias::Kind;", &["--include-build"]);
            for command in [&mut check, &mut query] {
                for name in [
                    "RUSTFLAGS",
                    "CARGO_ENCODED_RUSTFLAGS",
                    "CARGO_BUILD_RUSTFLAGS",
                    "CARGO_BUILD_TARGET",
                    &target_flags,
                ] {
                    command.env_remove(name);
                }
                match source {
                    "plain" => {
                        command.env("RUSTFLAGS", "--cfg host_flag");
                    }
                    "encoded" => {
                        command.env("CARGO_ENCODED_RUSTFLAGS", "--cfg\x1fhost_flag");
                    }
                    "build-env" => {
                        command.env("CARGO_BUILD_RUSTFLAGS", "--cfg host_flag");
                    }
                    "target-env" => {
                        command.env(&target_flags, "--cfg host_flag");
                    }
                    _ => {}
                }
                if selection == "cli" {
                    command.args(["--target", host]);
                } else if selection == "env" {
                    command.env("CARGO_BUILD_TARGET", host);
                }
            }
            success(check.output().unwrap());
            let output = query.output().unwrap();
            assert!(output.status.success(), "{source}/{selection}: {output:?}");
            let report = success(output);
            assert!(
                report.contains(&format!("dependency: build (cfg({predicate}))\n")),
                "{report}"
            );
            assert!(
                report.contains("pub enum Kind"),
                "{source}/{selection}: {report}"
            );
            assert_eq!(
                report.contains("Flagged"),
                selection == "native",
                "{source}/{selection}: {report}"
            );
        }
    }
}

#[test]
fn proc_macro_host_graphs_preserve_conditional_transitive_dependencies() {
    let version = success(Command::new("rustc").arg("-vV").output().unwrap());
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    for flags in ["plain", "encoded", "configured"] {
        let dir = project();
        let root = dir.path();
        member(
            root,
            "app",
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[lib]\nproc-macro = true\n[dependencies]\nalias = { package = 'api', path = '../api' }\n",
            "",
        );
        member(
            root,
            "api",
            "[package]\nname = 'api'\nversion = '1.2.3'\nedition = '2024'\n[dependencies]\ninner = { path = '../inner' }\n[target.'cfg(host_flag)'.dependencies]\npositive = { path = '../positive' }\n[target.'cfg(not(host_flag))'.dependencies]\nnegative = { path = '../negative' }\n",
            "pub use inner::Kind;",
        );
        fs::write(root.join("inner/src/lib.rs"), "#![allow(unexpected_cfgs)]\n#[cfg(host_flag)] pub struct Kind { pub target_flag: u8 }\n#[cfg(not(host_flag))] pub struct Kind { pub host_default: u8 }\n").unwrap();
        for (name, field) in [("positive", "target_flag"), ("negative", "host_default")] {
            member(
                root,
                name,
                &format!(
                    "[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\n"
                ),
                &format!("pub struct Kind {{ pub {field}: u8 }}"),
            );
        }
        success(
            Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        fs::create_dir(root.join(".cargo")).unwrap();
        for selection in ["native", "cli", "config"] {
            let mut config = String::from("[build]\n");
            if flags == "configured" {
                config.push_str("rustflags = ['--cfg', 'host_flag']\n");
            }
            if selection == "config" {
                config.push_str(&format!("target = '{host}'\n"));
            }
            fs::write(root.join(".cargo/config.toml"), config).unwrap();
            let mut check = Command::new("cargo");
            check
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root);
            let mut query = query_command(root, "use alias::Kind;", &[]);
            for command in [&mut check, &mut query] {
                for name in [
                    "RUSTFLAGS",
                    "CARGO_ENCODED_RUSTFLAGS",
                    "CARGO_BUILD_RUSTFLAGS",
                    "CARGO_BUILD_TARGET",
                ] {
                    command.env_remove(name);
                }
                if flags == "plain" {
                    command.env("RUSTFLAGS", "--cfg host_flag");
                }
                if flags == "encoded" {
                    command.env("CARGO_ENCODED_RUSTFLAGS", "--cfg\x1fhost_flag");
                }
                if selection == "cli" {
                    command.args(["--target", host]);
                }
            }
            success(check.output().unwrap());
            let report = success(query.output().unwrap());
            assert_eq!(
                report.contains("pub target_flag: u8"),
                selection == "native",
                "{flags}/{selection}: {report}"
            );
            assert_eq!(
                report.contains("pub host_default: u8"),
                selection != "native",
                "{flags}/{selection}: {report}"
            );
        }
    }
}

#[test]
fn documentation_honors_default_and_custom_cargo_home_configuration() {
    let dir = project();
    let mut command = Command::new(env!("CARGO_BIN_EXE_excra"));
    command
        .args(["use alias::Record;", "--root"])
        .arg(dir.path())
        .args(["--package", "app"])
        .env("CARGO_NET_OFFLINE", "true")
        .env("RUSTC_BOOTSTRAP", "0")
        .env_remove("CARGO_HOME");
    let default = success(command.output().unwrap());
    let default_page = paths(&default, "source: ")[0].clone();

    let output = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(output.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let home = TempDir::new().unwrap();
    fs::write(
        home.path().join("config.toml"),
        format!("[build]\ntarget = \"{host}\"\n"),
    )
    .unwrap();
    command.env("CARGO_HOME", home.path());
    let custom = success(command.output().unwrap());
    let custom_page = paths(&custom, "source: ")[0].clone();
    assert_ne!(custom_page, default_page);
    assert!(custom_page.to_string_lossy().contains(host));
    assert!(custom_page.with_extension("md").is_file());
}

#[test]
#[cfg(unix)]
fn every_subprocess_uses_path_cargo_even_when_cargo_env_selects_another_wrapper() {
    use std::os::unix::fs::PermissionsExt;

    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        "#![allow(unexpected_cfgs)]\npub struct Record;\nimpl Record {\n#[cfg(path_cargo)] pub fn path_only() {}\n#[cfg(env_cargo)] pub fn env_only() {}\n}",
    )
    .unwrap();
    let bin = root.join("cargo-wrappers");
    fs::create_dir(&bin).unwrap();
    for (name, log, flag) in [
        ("cargo", "EXCRA_PATH_CARGO_LOG", "path_cargo"),
        ("env-cargo", "EXCRA_ENV_CARGO_LOG", "env_cargo"),
    ] {
        let script = bin.join(name);
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"${log}\"\nexport RUSTFLAGS='--cfg {flag}'\nexport RUSTDOCFLAGS='--cfg {flag}'\nexec \"$EXCRA_REAL_CARGO\" \"$@\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::var_os("PATH").unwrap();
    let calls = root.join("path-cargo.log");
    let ignored = root.join("env-cargo.log");
    let mut command = query_command(root, "use alias::Record;", &[]);
    command
        .env(
            "PATH",
            std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&path)))
                .unwrap(),
        )
        .env("CARGO", bin.join("env-cargo"))
        .env("EXCRA_REAL_CARGO", env!("CARGO"))
        .env("EXCRA_PATH_CARGO_LOG", &calls)
        .env("EXCRA_ENV_CARGO_LOG", &ignored);
    let report = success(command.output().unwrap());
    assert!(report.contains("pub fn path_only()"), "{report}");
    assert!(!report.contains("env_only"), "{report}");
    assert!(
        !ignored.exists(),
        "CARGO wrapper ran: {:?}",
        fs::read_to_string(ignored)
    );
    let calls = fs::read_to_string(calls).unwrap();
    for subcommand in ["metadata", "rustc", "tree", "doc"] {
        assert!(calls.lines().any(|line| line == subcommand), "{calls}");
    }
}

#[test]
#[cfg(unix)]
fn isolated_docs_preserve_workspace_wrapper_membership_and_composition() {
    use std::os::unix::fs::PermissionsExt;

    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['app', 'api', 'inner']\nexclude = ['outside']\nresolver = '3'\n",
    )
    .unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nalias = { package = 'api', path = '../api' }\n").unwrap();
    fs::write(
        root.join("app/src/lib.rs"),
        "pub fn item() -> alias::Item { alias::Item { expected: 1 } }",
    )
    .unwrap();
    fs::write(root.join("api/Cargo.toml"), "[package]\nname = 'api'\nversion = '1.2.3'\nedition = '2024'\n[dependencies]\ninner = { path = '../inner' }\noutside = { path = '../outside' }\n").unwrap();
    fs::write(
        root.join("api/src/lib.rs"),
        "pub use inner::Item; pub use outside::External;",
    )
    .unwrap();
    fs::write(
        root.join("inner/src/lib.rs"),
        r#"
#![allow(unexpected_cfgs)]
#[cfg(workspace_flag)] pub struct Item { pub expected: u8 }
#[cfg(not(workspace_flag))] pub struct Item { pub incorrect: u16 }
"#,
    )
    .unwrap();
    member(
        root,
        "outside",
        "[package]\nname = 'outside'\nversion = '0.1.0'\nedition = '2024'\n",
        r#"
#![allow(unexpected_cfgs)]
#[cfg(workspace_flag)] pub struct External { pub incorrect_external: u16 }
#[cfg(not(workspace_flag))] pub struct External {
    pub expected_external: u8,
    #[cfg(general_flag)] pub general: bool,
}
"#,
    );
    fs::create_dir(root.join(".cargo")).unwrap();
    for (name, flag) in [
        ("workspace-wrapper", "workspace_flag"),
        ("general-wrapper", "general_flag"),
    ] {
        let wrapper = root.join(name);
        fs::write(&wrapper, format!("#!/bin/sh\nexec \"$@\" --cfg {flag}\n")).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    }
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    for mode in [
        "environment",
        "composed",
        "build-environment",
        "configuration",
        "included-configuration",
        "print-link-args",
        "print-link-args-split",
        "print-native-static-libs",
        "external-request",
    ] {
        if mode == "external-request" {
            fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = ['app', 'inner']\nexclude = ['api', 'outside']\nresolver = '3'\n").unwrap();
        }
        let config = root.join(".cargo/config.toml");
        let mut contents = String::from(match mode {
            "configuration" => {
                "[build]\nrustc-workspace-wrapper = 'workspace-wrapper'\nrustc-wrapper = './general-wrapper'\n"
            }
            "included-configuration"
            | "print-link-args"
            | "print-link-args-split"
            | "print-native-static-libs" => "include = ['wrappers.toml']\n",
            _ => "",
        });
        contents.push_str(match mode {
            "print-link-args" => "[build]\nrustflags = ['--print=link-args']\n",
            "print-link-args-split" => "[build]\nrustflags = ['--print', 'link-args']\n",
            "print-native-static-libs" => "[build]\nrustflags = ['--print=native-static-libs']\n",
            _ => "",
        });
        fs::write(&config, contents).unwrap();
        fs::write(root.join(".cargo/wrappers.toml"), "[build]\nrustc-workspace-wrapper = './workspace-wrapper'\nrustc-wrapper = './general-wrapper'\n").unwrap();
        let configure = |command: &mut Command| {
            for name in [
                "RUSTC_WRAPPER",
                "RUSTC_WORKSPACE_WRAPPER",
                "CARGO_BUILD_RUSTC_WRAPPER",
                "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            ] {
                command.env_remove(name);
            }
            match mode {
                "environment" | "composed" | "external-request" => {
                    command.env("RUSTC_WORKSPACE_WRAPPER", "./workspace-wrapper");
                }
                "build-environment" => {
                    command.env("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "./workspace-wrapper");
                }
                "configuration" => {
                    let mut path = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                        .collect::<Vec<_>>();
                    path.insert(0, root.to_path_buf());
                    command.env("PATH", std::env::join_paths(path).unwrap());
                }
                _ => {}
            }
            if mode == "composed" || mode == "external-request" {
                command.env("RUSTC_WRAPPER", "./general-wrapper");
            }
            if mode == "build-environment" {
                command.env("CARGO_BUILD_RUSTC_WRAPPER", "./general-wrapper");
            }
            command.current_dir(root);
        };
        let mut ordinary = Command::new("cargo");
        ordinary.args([
            "doc",
            "--offline",
            "--locked",
            "--no-deps",
            "--package",
            "api",
        ]);
        configure(&mut ordinary);
        success(ordinary.output().unwrap());
        let expected = fs::read_to_string(root.join("target/doc/api/struct.Item.html")).unwrap();
        assert!(expected.contains("expected"), "{mode}");
        assert!(!expected.contains("incorrect"), "{mode}");
        let expected =
            fs::read_to_string(root.join("target/doc/api/struct.External.html")).unwrap();
        assert!(expected.contains("expected_external"), "{mode}");
        assert!(!expected.contains("incorrect_external"), "{mode}");
        let mut command = query_command(root, "use alias::{Item, External};", &[]);
        configure(&mut command);
        let report = success(command.output().unwrap());
        assert!(report.contains("pub expected: u8"), "{mode}: {report}");
        assert!(
            report.contains("pub expected_external: u8"),
            "{mode}: {report}"
        );
        assert!(!report.contains("incorrect"), "{mode}: {report}");
        assert_eq!(
            report.contains("pub general: bool"),
            mode != "environment",
            "{mode}: {report}"
        );
    }
}

#[test]
#[cfg(unix)]
fn compiler_wrapper_distinguishes_probes_with_inherited_package_context() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let member = root.join("member");
    let outside = root.join("outside");
    fs::create_dir(&member).unwrap();
    fs::create_dir(&outside).unwrap();
    let compiler = root.join("compiler");
    let wrapper = root.join("wrapper");
    fs::write(&compiler, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    fs::write(&wrapper, "#!/bin/sh\nexec \"$@\" --cfg workspace_flag\n").unwrap();
    for script in [&compiler, &wrapper] {
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (arguments, probe) in [
        (vec!["-vV"], true),
        (vec!["--print=cfg"], true),
        (vec!["--print", "cfg", "--print", "target-libdir"], true),
        (vec!["--print=file-names", "--print=link-args"], true),
        (vec!["lib.rs", "--emit=metadata"], false),
        (vec!["lib.rs", "--print=link-args"], false),
        (vec!["lib.rs", "--print", "link-args"], false),
        (vec!["lib.rs", "--print=link-args=output.txt"], false),
        (vec!["lib.rs", "--print=native-static-libs"], false),
        (vec!["lib.rs", "--print", "native-static-libs"], false),
    ] {
        for directory in [Some(&member), Some(&outside), None] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_excra"));
            command
                .arg(&compiler)
                .args(&arguments)
                .env(
                    "EXCRA_COMPILER_WORKSPACE_MEMBERS",
                    serde_json::to_string(&[member.canonicalize().unwrap()]).unwrap(),
                )
                .env("EXCRA_COMPILER_GENERAL_WRAPPER", "")
                .env("EXCRA_COMPILER_WORKSPACE_WRAPPER", &wrapper);
            if let Some(directory) = directory {
                command.env("CARGO_MANIFEST_DIR", directory);
            } else {
                command.env_remove("CARGO_MANIFEST_DIR");
            }
            let output = success(command.output().unwrap());
            assert_eq!(
                output.contains("workspace_flag"),
                probe || directory != Some(&outside),
                "{arguments:?}, {directory:?}: {output}"
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn cargo_include_behavior_follows_the_active_toolchain() {
    let dir = project();
    let root = dir.path();
    let toolchains = [("nightly-2025-09-10", false), ("1.95.0", true)];
    fs::create_dir(root.join(".cargo")).unwrap();
    for (toolchain, loads_include) in toolchains {
        let installed = Command::new("rustup")
            .args(["run", toolchain, "cargo", "--version"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !installed {
            continue;
        }
        let check = || {
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "-p", "app"])
                .env("RUSTUP_TOOLCHAIN", toolchain)
                .env_remove("CARGO_UNSTABLE_CONFIG_INCLUDE")
                .current_dir(root)
                .output()
                .unwrap()
        };
        let ask = || {
            query_command(root, "alias::Record", &[])
                .env("RUSTUP_TOOLCHAIN", toolchain)
                .env_remove("CARGO_UNSTABLE_CONFIG_INCLUDE")
                .output()
                .unwrap()
        };
        fs::write(
            root.join(".cargo/config.toml"),
            "include = ['later.toml']\n",
        )
        .unwrap();
        if loads_include {
            assert!(!check().status.success());
            assert!(failure(ask()).contains("later.toml"));
        } else {
            success(check());
            success(ask());
        }
        let included = root.join(".cargo/later.toml");
        fs::write(
            &included,
            "[build]\nrustc-workspace-wrapper = './missing-wrapper'\n",
        )
        .unwrap();
        if loads_include {
            assert!(!check().status.success());
            assert!(failure(ask()).contains("missing-wrapper"));
        } else {
            success(check());
            success(ask());
            fs::write(
                root.join(".cargo/config.toml"),
                "include = ['later.toml']\n[unstable]\nconfig-include = true\n",
            )
            .unwrap();
            assert!(!check().status.success());
            assert!(failure(ask()).contains("missing-wrapper"));
        }
        fs::remove_file(included).unwrap();
    }
}

#[test]
#[cfg(unix)]
fn repeated_configuration_includes_preserve_workspace_wrapper_precedence() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let parent = dir.path();
    let root = parent.join("child");
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::create_dir(parent.join(".cargo")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['app', 'api', 'inner']\nresolver = '3'\n",
    )
    .unwrap();
    for (name, dependencies, source) in [
        (
            "app",
            "[dependencies]\nalias = { package = 'api', path = '../api' }\n",
            "",
        ),
        (
            "api",
            "[dependencies]\ninner = { path = '../inner' }\n",
            "pub use inner::Item;",
        ),
        (
            "inner",
            "",
            "#![allow(unexpected_cfgs)]\n#[cfg(one)] pub struct Item { pub expected: u8 }\n#[cfg(not(one))] pub struct Item { pub incorrect: u64 }\n",
        ),
    ] {
        member(
            &root,
            name,
            &format!(
                "[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n{dependencies}"
            ),
            source,
        );
    }
    for flag in ["one", "two"] {
        let wrapper = parent.join(format!("{flag}-wrapper"));
        fs::write(&wrapper, format!("#!/bin/sh\nexec \"$@\" --cfg {flag}\n")).unwrap();
        fs::set_permissions(wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        parent.join(".cargo/shared.toml"),
        "[build]\nrustc-workspace-wrapper = './one-wrapper'\n",
    )
    .unwrap();
    fs::write(
        parent.join(".cargo/config.toml"),
        "include = ['shared.toml']\n[build]\nrustc-workspace-wrapper = './two-wrapper'\n",
    )
    .unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "include = ['../../.cargo/shared.toml']\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&root)
            .output()
            .unwrap(),
    );
    success(
        Command::new("cargo")
            .args([
                "doc",
                "--offline",
                "--locked",
                "--no-deps",
                "--package",
                "api",
            ])
            .current_dir(&root)
            .output()
            .unwrap(),
    );
    let expected = fs::read_to_string(root.join("target/doc/api/struct.Item.html")).unwrap();
    assert!(expected.contains("expected"));
    assert!(!expected.contains("incorrect"));
    let report = success(query(&root, "use alias::Item;", &[]));
    assert!(report.contains("pub expected: u8"), "{report}");
    assert!(!report.contains("incorrect"), "{report}");
}

#[test]
#[cfg(unix)]
fn relative_cargo_home_preserves_workspace_wrappers_from_both_invocation_directories() {
    use std::os::unix::fs::PermissionsExt;

    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['app', 'api', 'inner']\nresolver = '3'\n",
    )
    .unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nalias = { package = 'api', path = '../api' }\n").unwrap();
    fs::write(
        root.join("app/src/lib.rs"),
        "pub fn item() -> alias::Item { alias::Item { expected: 1 } }",
    )
    .unwrap();
    fs::write(root.join("api/src/lib.rs"), "pub use inner::Item;").unwrap();
    fs::write(
        root.join("inner/src/lib.rs"),
        "#![allow(unexpected_cfgs)]\n#[cfg(wrapper_flag)] pub struct Item { pub expected: u64 }\n#[cfg(not(wrapper_flag))] pub struct Item { pub incorrect: u8 }",
    )
    .unwrap();
    let wrapper = root.join("workspace-wrapper");
    fs::write(&wrapper, "#!/bin/sh\nexec \"$@\" --cfg wrapper_flag\n").unwrap();
    fs::set_permissions(wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let home = root.join("custom-cargo-home");
    fs::create_dir(&home).unwrap();
    let wrappers = "[build]\nrustc-workspace-wrapper = './workspace-wrapper'\n";
    fs::write(home.join("wrappers.toml"), wrappers).unwrap();
    for config in [wrappers, "include = ['wrappers.toml']\n"] {
        fs::write(home.join("config.toml"), config).unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--package", "app"])
                .env("CARGO_HOME", "custom-cargo-home")
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let mut pages = Vec::new();
        for caller in [root, root.parent().unwrap()] {
            let report = success(
                query_command(root, "use alias::Item;", &[])
                    .env("CARGO_HOME", "custom-cargo-home")
                    .current_dir(caller)
                    .output()
                    .unwrap(),
            );
            assert!(report.contains("pub expected: u64"), "{report}");
            assert!(!report.contains("incorrect"), "{report}");
            pages.push(paths(&report, "source: "));
        }
        assert_eq!(pages[0], pages[1]);
    }
}

#[test]
fn configured_lockfiles_are_preserved() {
    let version = Command::new("cargo").arg("--version").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let mut version = version.split_whitespace().nth(1).unwrap().split('.');
    let major: u32 = version.next().unwrap().parse().unwrap();
    let minor: u32 = version.next().unwrap().parse().unwrap();
    if (major, minor) < (1, 97) {
        return;
    }
    for setting in [false, true] {
        let dir = project();
        let root = dir.path();
        fs::create_dir(root.join("pins")).unwrap();
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "[resolver]\nlockfile-path = 'pins/Cargo.lock'\n",
        )
        .unwrap();
        let directory = if setting {
            fs::create_dir(root.join("environment")).unwrap();
            "environment"
        } else {
            "pins"
        };
        let lockfile = root.join(directory).join("Cargo.lock");
        fs::rename(root.join("Cargo.lock"), &lockfile).unwrap();
        let original = fs::read(&lockfile).unwrap();
        let configure = |command: &mut Command| {
            command.env_remove("CARGO_RESOLVER_LOCKFILE_PATH");
            if setting {
                command.env("CARGO_RESOLVER_LOCKFILE_PATH", "environment/Cargo.lock");
            }
        };
        let mut query = query_command(root, "use alias::Record;", &[]);
        configure(&mut query);
        success(query.output().unwrap());
        assert_eq!(fs::read(&lockfile).unwrap(), original);

        let mut query = query_command(root, "use alias::Missing;", &[]);
        configure(&mut query);
        assert!(failure(query.output().unwrap()).contains("Missing"));
        assert_eq!(fs::read(&lockfile).unwrap(), original);

        let mut build = Command::new("cargo");
        build
            .current_dir(root)
            .args(["build", "--offline", "--locked", "-p", "app"]);
        configure(&mut build);
        let output = build.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&lockfile).unwrap(), original);
        assert!(!root.join("Cargo.lock").exists());
        if setting {
            assert!(!root.join("pins/Cargo.lock").exists());
        }
    }
}

#[test]
fn missing_or_stale_lockfiles_are_not_changed() {
    let dir = project();
    let lock = fs::read(dir.path().join("Cargo.lock")).unwrap();
    let manifest = dir.path().join("api/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("1.2.3", "1.2.4"),
    )
    .unwrap();
    assert!(
        failure(query(dir.path(), "use alias::Record;", &[]))
            .contains("Cargo.lock is missing or stale")
    );
    assert_eq!(fs::read(dir.path().join("Cargo.lock")).unwrap(), lock);
    fs::remove_file(dir.path().join("Cargo.lock")).unwrap();
    assert!(
        failure(query(dir.path(), "use alias::Record;", &[]))
            .contains("Cargo.lock is missing or stale")
    );
    assert!(!dir.path().join("Cargo.lock").exists());
}

#[test]
fn active_dependency_aliases_can_use_standard_library_names() {
    let dir = project();
    let root = dir.path();
    let manifest = root.join("app/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("alias", "core"),
    )
    .unwrap();
    fs::write(root.join("app/src/lib.rs"), "pub use core::Record;").unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let report = success(query(root, "core::Record", &[]));
    assert!(report.contains("pub struct Record"), "{report}");
    assert!(failure(query(root, "std::fmt::Debug", &[])).contains("standard library"));
}

#[test]
fn bad_imports_missing_packages_and_cargo_errors_are_explicit() {
    let dir = project();
    assert!(
        failure(query(dir.path(), "use inner::Kind;", &[])).contains("not a direct dependency")
    );
    assert!(failure(query(dir.path(), "use alias::*;", &[])).contains("glob imports"));
    let mixed_glob = query(dir.path(), "use alias::{Record, nested::*};", &[]);
    let mixed_glob_stderr = String::from_utf8_lossy(&mixed_glob.stderr).into_owned();
    let mixed_glob_report = success(mixed_glob);
    assert!(
        mixed_glob_report.contains("pub struct Record"),
        "{mixed_glob_report}"
    );
    assert!(
        mixed_glob_stderr.contains("skipped glob import 'alias::nested::*'"),
        "{mixed_glob_stderr}"
    );
    assert!(failure(query(dir.path(), "use std::fmt::Debug;", &[])).contains("standard library"));
    let mixed = success(query(dir.path(), "use alias::Mixed;", &[]));
    assert_eq!(paths(&mixed, "source: ").len(), 2, "{mixed}");
    assert!(mixed.contains("pub struct Mixed"), "{mixed}");
    assert!(mixed.contains("macro_rules! Mixed"), "{mixed}");
    assert!(
        failure(query(dir.path(), "use alias::Record;", &["--bad"])).contains("unknown argument")
    );
    assert!(
        failure(query(
            dir.path(),
            "use alias::Record;",
            &["--package", "missing"]
        ))
        .contains("not found in workspace")
    );
    assert!(
        failure(query(
            &dir.path().join("missing"),
            "use alias::Record;",
            &[]
        ))
        .contains("cannot read")
    );
    let output = Command::new(env!("CARGO_BIN_EXE_excra"))
        .args(["use alias::Record;", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(failure(output).contains("virtual workspace root"));
    fs::write(
        dir.path().join("api/src/lib.rs"),
        "compile_error!(\"broken dependency\");",
    )
    .unwrap();
    let error = failure(query(dir.path(), "use alias::Record;", &[]));
    assert!(error.contains("cargo doc failed"));
    assert!(error.contains("broken dependency"));
    assert!(!error.contains("Cargo.lock is missing or stale"));
}

#[test]
fn closed_stdout_does_not_panic() {
    let dir = project();
    let query = query_command(dir.path(), "use alias::Record;", &[]);
    let mut help = Command::new(env!("CARGO_BIN_EXE_excra"));
    help.arg("--help");
    let mut skill = Command::new(env!("CARGO_BIN_EXE_excra"));
    skill.arg("--skill");
    for mut command in [help, skill, query] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = command.stdout(Stdio::from(writer)).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
    }
}

#[test]
fn skill_prints_markdown_outside_a_project() {
    let dir = TempDir::new().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_excra"))
        .arg("--skill")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.stderr.is_empty());
    assert_eq!(success(output), include_str!("../excra-skill.md"));
}

#[test]
fn help_and_relative_member_roots_work() {
    let output = Command::new(env!("CARGO_BIN_EXE_excra"))
        .arg("--help")
        .output()
        .unwrap();
    let help = success(output);
    assert!(help.contains("usage: excra"));
    assert!(help.contains("--skill"));
    let dir = project();
    let output = Command::new(env!("CARGO_BIN_EXE_excra"))
        .args(["use alias::Record;", "--root", "app"])
        .current_dir(dir.path())
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert!(success(output).contains("pub struct Record"));
}

#[test]
fn native_only_library_targets_are_unavailable_to_rust_imports() {
    let dir = project();
    let root = dir.path();
    let manifest = root.join("api/Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    for (types, supported) in [
        ("'cdylib'", false),
        ("'staticlib'", false),
        ("'rlib'", true),
        ("'cdylib', 'rlib'", true),
    ] {
        fs::write(
            &manifest,
            format!("{original}\n[lib]\ncrate-type = [{types}]\n"),
        )
        .unwrap();
        let output = query(root, "use alias::Record;", &[]);
        if supported {
            let report = success(output);
            assert!(report.contains("pub struct Record"), "{types}: {report}");
        } else {
            let error = failure(output);
            assert!(
                error.contains("no Rust-linkable library target"),
                "{types}: {error}"
            );
        }
    }
}

#[test]
fn default_package_selection_follows_the_member_manifest() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    member(
        root,
        ".",
        "[package]\nname = 'top'\nversion = '0.1.0'\nedition = '2024'\n\
         [workspace]\nmembers = ['app', 'top-api', 'member-api']\n\
         [dependencies]\napi = { path = 'top-api', package = 'top-api' }",
        "",
    );
    member(
        root,
        "app",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n\
         [dependencies]\napi = { path = '../member-api', package = 'member-api' }",
        "",
    );
    for (name, ty) in [("top-api", "u64"), ("member-api", "u8")] {
        member(
            root,
            name,
            &format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'"),
            &format!("pub fn item(_: {ty}) {{}}"),
        );
    }
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    for (directory, package, ty) in [
        (root.to_path_buf(), "top", "u64"),
        (root.join("app"), "app", "u8"),
    ] {
        let report = success(
            Command::new(env!("CARGO_BIN_EXE_excra"))
                .arg("use api::item;")
                .current_dir(directory)
                .env("CARGO_NET_OFFLINE", "true")
                .output()
                .unwrap(),
        );
        assert!(
            report
                .lines()
                .any(|line| line == format!("package: {package}")),
            "{report}"
        );
        assert!(
            report.contains(&format!("pub fn item(_: {ty})")),
            "{report}"
        );
    }
}

#[test]
fn documentation_selects_the_source_when_name_and_version_collide() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"api\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nalias = { package = \"review_api\", path = \"../api\" }\n",
        "pub use alias::Item;",
    );
    member(
        root,
        "api",
        "[package]\nname = \"review_api\"\nversion = \"1.0.0\"\nedition = \"2024\"\n[dependencies]\ninner = { package = \"review_api\", version = \"1.0.0\" }\n",
        "pub struct Item { pub inner: inner::Item }",
    );
    member(
        root,
        "vendor/review_api-1.0.0",
        "[package]\nname = \"review_api\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        "pub struct Item;",
    );
    fs::write(
        root.join("vendor/review_api-1.0.0/.cargo-checksum.json"),
        r#"{"package":null,"files":{}}"#,
    )
    .unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = {:?}\n",
            root.join("vendor")
        ),
    )
    .unwrap();
    let locked = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(locked.status.success());
    let report = success(query(root, "use alias::Item;", &["--all-markdown"]));
    assert!(report.contains("pub inner: Item"), "{report}");
}

#[test]
fn signature_links_preserve_pointer_token_boundaries() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub struct Item;
impl Item {
    pub const TEXT: &str = "a  b";
    pub fn slice<'a>(_: &'a mut [u8]) -> &'a mut [u8] { todo!() }
    pub fn pointer(&self, value: *const u8) -> *const u8 { value }
    pub fn mut_pointer(&self, value: *mut Item) -> *mut Item { value }
    pub fn generic<T>(&self, value: T) -> T { value }
}
/// See [Item].
pub fn pointer(value: *const Item) -> *const Item { value }
"#,
    )
    .unwrap();
    let report = success(query(dir.path(), "use alias::{Item, pointer};", &[]));
    let saved = fs::read_to_string(&paths(&report, "markdown: ")[0]).unwrap();
    for signature in [
        r#"`pub const TEXT: &str = "a  b"`"#,
        "`pub fn slice<'a>(_: &'a mut [u8]) -> &'a mut [u8]`",
    ] {
        assert!(
            report.contains(signature) && saved.contains(signature),
            "{report}"
        );
    }
    for signature in [
        "pub fn pointer(&self, value: *const u8) -> *const u8",
        "pub fn mut_pointer(&self, value: *mut Item) -> *mut Item",
        "pub fn pointer(value: *const Item) -> *const Item",
    ] {
        assert!(report.contains(signature), "missing {signature}: {report}");
    }
    assert!(report.contains("[Item](struct.Item.html"), "{report}");
    assert!(
        report.contains("#### `pub fn generic<T>(&self, value: T) -> T`"),
        "{report}"
    );
}

#[test]
fn irrelevant_external_macro_reexports_do_not_block_local_modules() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod concat { pub struct Item; }
#[doc(no_inline)] pub use core::concat;
#[doc(no_inline)] pub use core::concat as OnlyExternal;
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("app/src/lib.rs"),
        "use alias::concat::{self, Item};",
    )
    .unwrap();
    let checked = Command::new("cargo")
        .args(["check", "--offline", "--locked", "--package", "app"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(checked.status.success(), "{:?}", checked);
    for import in ["use alias::concat::{self};", "use alias::concat::Item;"] {
        let report = success(query(dir.path(), import, &[]));
        assert!(report.contains("Item"), "{report}");
    }
    let error = failure(query(dir.path(), "use alias::OnlyExternal;", &[]));
    assert!(error.contains("rustdoc link 'https://doc.rust-lang.org/"));
    assert!(error.contains("is unavailable"));
}

#[test]
fn unavailable_globs_do_not_block_independent_local_bindings() {
    for (source, external) in [("std::fmt", "Formatter"), ("inner", "Kind")] {
        for nested in [false, true] {
            let dir = project();
            let root = dir.path();
            if source == "inner" {
                let inner = root.join("inner/src/lib.rs");
                fs::write(
                    &inner,
                    "#![doc(html_root_url = \"https://example.invalid/inner/\")]\n".to_string()
                        + &fs::read_to_string(&inner).unwrap(),
                )
                .unwrap();
            }
            let glob = format!("#[doc(no_inline)] pub use {source}::*;");
            let glob = if nested {
                format!("pub mod exports {{ {glob} }}\n#[doc(no_inline)] pub use exports::*;")
            } else {
                glob
            };
            let source = format!(
                "{glob}\npub struct Local {{ pub value: u8 }}\npub mod nested {{ pub struct Item; }}"
            );
            fs::write(root.join("api/src/lib.rs"), &source).unwrap();
            fs::write(
                root.join("app/src/lib.rs"),
                "use alias::{Local, nested::Item};",
            )
            .unwrap();
            success(
                Command::new("cargo")
                    .args(["check", "--offline", "--locked", "--package", "app"])
                    .current_dir(root)
                    .output()
                    .unwrap(),
            );
            let report = success(query(root, "use alias::{Local, nested::Item};", &[]));
            assert!(report.contains("pub struct Local"), "{report}");
            assert!(report.contains("pub struct Item"), "{report}");
            let error = failure(query(root, &format!("use alias::{external};"), &[]));
            assert!(
                error.contains("rustdoc link") && error.contains("is unavailable"),
                "{error}"
            );

            fs::write(
                root.join("api/src/lib.rs"),
                source + "\npub mod values { pub fn Local() {} }\n#[doc(no_inline)] pub use values::*;",
            )
            .unwrap();
            assert!(failure(query(root, "use alias::Local;", &[])).contains("unavailable"));
        }
    }
}

#[test]
fn unlinked_reexports_cannot_hide_competing_definitions() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("inner/src/lib.rs"),
        "pub fn item() {} pub fn Item() {}",
    )
    .unwrap();
    let api = root.join("api/src/lib.rs");
    fs::write(
        &api,
        "pub mod local { pub fn item() {} }\n\
         #[doc(no_inline)] pub use local::*;\n\
         #[doc(no_inline)] pub use inner::*;",
    )
    .unwrap();
    let error = failure(query(root, "use alias::item;", &[]));
    assert!(error.contains("glob re-export has no link"), "{error}");

    fs::write(
        &api,
        "pub struct Item { pub field: u8 }\n#[doc(no_inline)] pub use inner::Item;",
    )
    .unwrap();
    let both = success(query(root, "use alias::Item;", &[]));
    assert_eq!(paths(&both, "source: ").len(), 2, "{both}");
    assert!(both.contains("pub struct Item"), "{both}");
    assert!(both.contains("pub fn Item()"), "{both}");

    // Same-namespace conflict across crates via globs must remain ambiguous.
    fs::write(
        &api,
        "pub mod local { pub struct Item; }\n\
         pub mod ext { #[doc(no_inline)] pub use inner::Item; }\n\
         #[doc(no_inline)] pub use local::*;\n\
         #[doc(no_inline)] pub use ext::*;",
    )
    .unwrap();
    assert!(failure(query(root, "use alias::Item;", &[])).contains("ambiguous"));

    // Unresolvable external re-exports (like std) still fail and cannot hide competing items.
    fs::write(
        &api,
        "pub struct Item { pub field: u8 }\n#[doc(no_inline)] pub use std::fmt::write as Item;",
    )
    .unwrap();
    let error = failure(query(root, "use alias::Item;", &[]));
    assert!(
        error.contains("has no link") || error.contains("unavailable"),
        "{error}"
    );
}

#[test]
fn facade_crates_traverse_multihop_extern_crate_and_html_root_url_reexports() {
    let dir = project();
    let root = dir.path();
    member(
        root,
        "leaf",
        "[package]\nname = \"leaf\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
        "#![doc(html_root_url = \"https://example.invalid/leaf/\")]\n/// Deep leaf type.\npub struct Deep { pub x: u8 }\n",
    );
    fs::write(
        root.join("inner/Cargo.toml"),
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nleaf = { path = \"../leaf\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("inner/src/lib.rs"),
        "#![doc(html_root_url = \"https://example.invalid/inner/\")]\npub use ::leaf as deep;\npub struct InnerOnly;\npub struct Secret { pub from_external: u8 }\n",
    )
    .unwrap();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub use ::inner as component;
pub extern crate inner as extern_inner;
#[doc(no_inline)]
pub use std::fmt as std_fmt;
pub mod local_shadow {
    pub mod inner {
        pub struct Secret { pub from_local: u16 }
    }
    #[doc(no_inline)]
    pub use inner::Secret;
    #[doc(hidden)]
    pub use inner::Secret as HiddenSecret;
}
"#,
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let deep = success(query(root, "use alias::component::deep::Deep;", &[]));
    assert!(deep.contains("re-exported from: leaf 0.2.0"), "{deep}");
    assert!(deep.contains("Deep leaf type."), "{deep}");
    assert!(
        paths(&deep, "source: ")[0].ends_with("leaf/struct.Deep.html"),
        "{deep}"
    );

    let via_extern = success(query(root, "use alias::extern_inner::InnerOnly;", &[]));
    assert!(
        via_extern.contains("re-exported from: inner 0.1.0"),
        "{via_extern}"
    );
    assert!(via_extern.contains("pub struct InnerOnly"), "{via_extern}");

    let bare_root = success(query(root, "use alias::component;", &[]));
    assert!(
        paths(&bare_root, "source: ")[0].ends_with("inner/index.html"),
        "{bare_root}"
    );

    // std re-exports still fail cleanly with no link / unavailable.
    let std_err = failure(query(root, "use alias::std_fmt::Debug;", &[]));
    assert!(
        std_err.contains("has no link") || std_err.contains("unavailable"),
        "{std_err}"
    );

    // Local module named `inner` must resolve locally and never jump to external `inner::Secret`.
    let local_secret = success(query(root, "use alias::local_shadow::Secret;", &[]));
    assert!(
        local_secret.contains("pub from_local: u16"),
        "{local_secret}"
    );
    assert!(!local_secret.contains("from_external"), "{local_secret}");
    assert!(
        failure(query(root, "use alias::local_shadow::HiddenSecret;", &[])).contains("not found")
    );
}

#[test]
fn unavailable_globs_cannot_hide_competing_definitions() {
    for nested in [false, true] {
        let dir = project();
        let root = dir.path();
        fs::write(
            root.join("inner/src/lib.rs"),
            "#![doc(html_root_url = \"https://example.invalid/inner/\")]\npub struct Item { pub external: u64 }",
        )
        .unwrap();
        let external = "#[doc(no_inline)] pub use inner::*;";
        let external = if nested {
            format!("pub mod exports {{ {external} }}\n#[doc(no_inline)] pub use exports::*;")
        } else {
            external.to_string()
        };
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                "pub mod local {{ pub struct Item {{ pub local: u8 }} }}\n\
                 #[doc(no_inline)] pub use local::*;\n{external}"
            ),
        )
        .unwrap();
        fs::write(
            root.join("app/src/lib.rs"),
            "pub fn item(_: alias::Item) {}",
        )
        .unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!checked.status.success());
        assert!(
            String::from_utf8_lossy(&checked.stderr).contains("ambiguous"),
            "{checked:?}"
        );
        let error = failure(query(root, "use alias::Item;", &[]));
        assert!(
            error.contains("unavailable") || error.contains("ambiguous"),
            "{error}"
        );
        let report = success(query(root, "use alias::local::Item;", &[]));
        assert!(report.contains("pub local: u8"), "{report}");
    }
}

#[test]
fn omitted_private_globs_do_not_block_direct_declarations() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
use std::fmt::*;
mod types {
    macro_rules! dummy { () => { pub struct Other; }; }
    dummy!();
}
use crate::types::*;
macro_rules! make_root {
    ($name:ident) => {
        pub struct $name(pub u8);
    };
}
make_root!(Generated);
#[cfg_attr(all(), allow(dead_code))]
pub struct Attributed;
pub struct Api;
pub fn example() {}
"#,
    )
    .unwrap();
    let report = success(query(
        root,
        "use alias::{Api, example, Generated, Attributed};",
        &[],
    ));
    assert!(report.contains("pub struct Api"), "{report}");
    assert!(report.contains("pub fn example()"), "{report}");
    assert!(report.contains("pub struct Generated(pub u8)"), "{report}");
    assert!(report.contains("pub struct Attributed"), "{report}");
}

#[test]
fn omitted_source_globs_can_compete_with_documented_globs() {
    let dir = project();
    let root = dir.path();
    fs::write(root.join("app/src/lib.rs"), "pub use alias::item;").unwrap();
    for omitted in [
        "#[doc(hidden)] #[doc(no_inline)] pub use beta::*;",
        "use beta::*;",
    ] {
        for name in ["item", "other"] {
            fs::write(
                root.join("api/src/lib.rs"),
                format!(
                    "pub mod alpha {{ pub fn item(_: u8) {{}} }}\n\
                         pub mod beta {{ pub fn {name}(_: u16) {{}} }}\n\
                         #[doc(no_inline)] pub use alpha::*;\n{omitted}"
                ),
            )
            .unwrap();
            let checked = Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap();
            let output = query(root, "use alias::item;", &[]);
            if name == "item" {
                assert!(!checked.status.success());
                assert!(
                    String::from_utf8_lossy(&checked.stderr).contains("ambiguous"),
                    "{checked:?}"
                );
                let error = failure(output);
                assert!(error.contains("glob omitted from rustdoc"), "{error}");
            } else {
                success(checked);
                let report = success(output);
                assert!(report.contains("pub fn item(_: u8)"), "{report}");
            }
        }
    }
}

#[test]
fn source_globs_resolve_with_fenced_docs_and_backtick_literals() {
    let dir = project();
    let root = dir.path();
    for prefix in [
        "//! Example:\n//! ```rust\n//! let x = 1;\n//! ```",
        "const TEXT: &str = \"```\";",
        "const TEXT: &str = \"``````` &lt; < > &\";",
    ] {
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                "{prefix}\npub mod inner {{ pub struct Item; }}\n\
                 #[doc(no_inline)] pub use inner::*;\n\n"
            ),
        )
        .unwrap();
        fs::write(root.join("app/src/lib.rs"), "pub use alias::Item;").unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let report = success(query(root, "use alias::Item;", &["--all-markdown"]));
        assert!(report.contains("pub struct Item"), "{prefix}: {report}");
    }
}

#[test]
fn terminal_globs_preserve_hidden_public_bindings_and_private_shadowing() {
    let dir = project();
    let root = dir.path();
    for binding in [
        "#[doc(hidden)] pub struct Item { pub actual: u64 }",
        "#[doc(hidden)] pub fn Item() {}",
        "struct Item;",
        "macro_rules! define { () => { #[doc(hidden)] pub struct Item; }; } define!();",
    ] {
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                "pub mod hidden {{ {binding} }}\n\
                 pub mod shown {{ pub struct Item {{ pub wrong: u8 }} pub struct Control; }}\n\
                 #[doc(no_inline)] pub use hidden::*;\n\
                 #[doc(no_inline)] pub use shown::*;"
            ),
        )
        .unwrap();
        fs::write(
            root.join("app/src/lib.rs"),
            if binding.contains("pub fn") {
                "use alias::Item; pub fn probe(_: Item) { Item(); }"
            } else {
                "use alias::Item; pub fn probe(_: Item) {}"
            },
        )
        .unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(
            checked.status.success(),
            binding == "struct Item;" || binding.contains("pub fn"),
            "{binding}: {checked:?}"
        );
        let output = query(root, "use alias::Item;", &[]);
        if binding == "struct Item;" {
            assert!(success(output).contains("pub wrong: u8"));
        } else {
            let error = failure(output);
            assert!(
                error.contains("no available rustdoc HTML page")
                    || error.contains("source bindings are incomplete")
                    || error.contains("ambiguous"),
                "{binding}: {error}"
            );
        }
        if !binding.contains("define!") {
            let report = success(query(root, "use alias::Control;", &[]));
            assert!(report.contains("pub struct Control"), "{report}");
        }
    }
}

#[test]
fn local_non_inlined_globs_resolve_concrete_names_and_preserve_precedence() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod one {
    pub struct Item;
    pub struct Shadowed { pub from_glob: u8 }
    pub struct Clash;
    pub enum Choice { Variant }
    #[doc(no_inline)] pub use Choice::*;
    #[doc(no_inline)] pub use super::two::*;
}
pub mod two {
    pub struct Second;
    pub struct Clash;
    #[doc(no_inline)] pub use super::one::*;
}
#[doc(no_inline)] pub use one::*;
#[doc(no_inline)] pub use two::*;
pub struct Shadowed { pub explicit: u8 }
#[macro_export] macro_rules! exported { () => { 1 }; }
pub mod macros { #[doc(no_inline)] pub use crate::exported as Shared; }
#[doc(no_inline)] pub use macros::*;
pub mod Shared { pub struct Nested; }
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("app/src/lib.rs"),
        "use alias::{Item, Second, Shadowed, Variant, Shared::{self, Nested}};",
    )
    .unwrap();
    let checked = Command::new("cargo")
        .args(["check", "--offline", "--locked", "--package", "app"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(checked.status.success(), "{:?}", checked);
    let report = success(query(
        dir.path(),
        "use alias::{Item, Second, Shadowed, Variant, Shared::{self, Nested}};",
        &[],
    ));
    for text in [
        "pub struct Item",
        "pub struct Second",
        "pub explicit: u8",
        "pub enum Choice",
        "pub struct Nested",
    ] {
        assert!(report.contains(text), "missing {text}: {report}");
    }
    assert!(!report.contains("pub from_glob"), "{report}");
    let clash = query(dir.path(), "use alias::Clash;", &[]);
    assert_eq!(clash.status.code(), Some(2), "use alias::Clash;: {clash:?}");
    assert!(failure(clash).contains("ambiguous"));
    let shared = success(query(dir.path(), "use alias::Shared;", &[]));
    assert_eq!(paths(&shared, "source: ").len(), 2, "{shared}");
    assert!(shared.contains("# Module Shared"), "{shared}");
    assert!(shared.contains("macro_rules! exported"), "{shared}");
    assert!(failure(query(dir.path(), "use alias::Missing;", &[])).contains("not found"));
    assert!(failure(query(dir.path(), "use alias::*;", &[])).contains("glob imports"));
}

#[test]
fn omitted_bindings_shadow_globs_without_substituting_another_definition() {
    let dir = project();
    let root = dir.path();
    for nested in [false, true] {
        for binding in [
            "#[doc(hidden)] pub struct Item { pub actual: u64 }",
            "#[derive(Debug)] #[doc(hidden)] pub struct Item { pub actual: u64 }",
            "struct Item;",
            "mod local { pub struct Item; } use local::Item;",
            "mod local { pub struct Item; } #[doc(hidden)] pub use local::Item;",
            "#[doc(hidden)] pub struct Actual { pub actual: u64 } pub use Actual as Item;",
            "#[doc(hidden)] pub struct Actual { pub actual: u64 } #[doc(no_inline)] pub use Actual as Item;",
            "#[doc(hidden)] pub mod local { pub struct Actual { pub actual: u64 } } #[doc(no_inline)] pub use local::Actual as Item;",
            "pub fn Item() {} #[doc(hidden)] pub struct Actual { pub actual: u64 } pub use Actual as Item;",
        ] {
            let source = format!(
                "pub mod origin {{ pub struct Item {{ pub wrong: u8 }} pub struct Control; }}\n\
                 #[doc(no_inline)] pub use origin::*;\n{binding}"
            );
            let source = if nested {
                format!("pub mod nested {{ {source} }}")
            } else {
                source
            };
            fs::write(root.join("api/src/lib.rs"), source).unwrap();
            let prefix = if nested { "alias::nested" } else { "alias" };
            let import = format!("use {prefix}::Item;");
            fs::write(root.join("app/src/lib.rs"), &import).unwrap();
            let checked = Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap();
            assert_eq!(
                checked.status.success(),
                binding.contains("doc(hidden)"),
                "{binding}: {checked:?}"
            );
            let output = query(root, &import, &[]);
            assert!(
                !output.status.success(),
                "{binding} (nested={nested}): {output:?}"
            );
            let error = failure(output);
            assert!(
                error.contains("no available rustdoc HTML page"),
                "{binding}: {error}"
            );
            // Derives may generate extra bindings. The explicit path remains
            // available even when the glob's complete binding set is unknown.
            let control = if binding.contains("derive") {
                "origin::Control"
            } else {
                "Control"
            };
            let report = success(query(root, &format!("use {prefix}::{control};"), &[]));
            assert!(
                paths(&report, "source: ")[0].ends_with("origin/struct.Control.html"),
                "{report}"
            );
        }
    }
}

#[test]
fn foreign_bindings_shadow_globs_and_keep_their_namespace_and_cfg() {
    let dir = project();
    let root = dir.path();
    for nested in [false, true] {
        for (binding, available) in [
            ("#[doc(hidden)] pub fn item(arg: u64);", false),
            ("#[doc(hidden)] pub static item: u64;", false),
            ("fn item(arg: u64);", false),
            ("#[cfg(any())] #[doc(hidden)] pub fn item(arg: u64);", true),
            ("#[cfg(all())] #[doc(hidden)] pub static item: u64;", false),
            (
                "#[cfg_attr(all(), doc(hidden))] pub fn item(arg: u64);",
                false,
            ),
        ] {
            let source = format!(
                "pub mod origin {{ pub fn item(_: u8) {{}} pub struct Control; }}\n\
                 #[doc(no_inline)] pub use origin::*;\n\
                 unsafe extern \"C\" {{ {binding} }}"
            );
            let source = format!(
                "{source}\npub mod independent {{ {source} pub mod item {{ pub struct Nested; }} }}"
            );
            fs::write(
                root.join("api/src/lib.rs"),
                if nested {
                    format!("pub mod scope {{ {source} }}")
                } else {
                    source
                },
            )
            .unwrap();
            let prefix = if nested { "alias::scope" } else { "alias" };
            success(
                Command::new("cargo")
                    .args(["check", "--offline", "--locked", "--package", "api"])
                    .current_dir(root)
                    .output()
                    .unwrap(),
            );
            let output = query(root, &format!("use {prefix}::item;"), &[]);
            if available {
                let report = success(output);
                assert!(report.contains("pub fn item(_: u8)"), "{report}");
            } else {
                let error = failure(output);
                assert!(
                    error.contains("no available rustdoc HTML page")
                        || error.contains("source bindings are incomplete"),
                    "{binding}: {error}"
                );
            }
            let report = success(query(
                root,
                &format!("use {prefix}::independent::item::Nested;"),
                &[],
            ));
            assert!(report.contains("pub struct Nested"), "{report}");
            let report = success(query(root, &format!("use {prefix}::origin::Control;"), &[]));
            assert!(report.contains("pub struct Control"), "{report}");
        }
    }
}

#[test]
fn exported_macros_shadow_globs_at_the_crate_root() {
    let dir = project();
    let root = dir.path();
    for (binding, available) in [
        (
            "#[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; }",
            false,
        ),
        (
            "pub mod nested { #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; } }",
            false,
        ),
        ("pub mod nested;", false),
        (
            "pub fn define() { #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; } }",
            false,
        ),
        (
            "macro_rules! install { () => {{ #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; } }}; } pub fn define() { install!(); }",
            false,
        ),
        (
            "macro_rules! install { () => {{ #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; } }}; } pub fn define() { let _ = install!(); }",
            false,
        ),
        (
            "macro_rules! install { () => { fn define() { #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; } } }; } pub struct Setup; impl Setup { install!(); }",
            false,
        ),
        (
            "macro_rules! install { () => { fn define() { #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; } } }; } pub trait Setup { install!(); }",
            false,
        ),
        (
            "#[cfg(any())] #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; }",
            true,
        ),
        ("macro_rules! Item { () => { 2u64 }; }", true),
        (
            "macro_rules! unused { () => { #[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; } }; }",
            true,
        ),
    ] {
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                "#[macro_export] macro_rules! Visible {{ () => {{ 1u8 }}; }}\n\
                 #[doc(no_inline)] pub use Visible as Direct;\n\
                 pub mod origin {{ #[doc(no_inline)] pub use crate::Visible as Item; pub struct Control; }}\n\
                 #[doc(no_inline)] pub use origin::*;\n{binding}\n{}",
                if binding == "pub mod nested;" {
                    "#[doc(no_inline)] pub use Extra as NestedAlias;"
                } else {
                    ""
                }
            ),
        )
        .unwrap();
        fs::write(
            root.join("api/src/nested.rs"),
            "#[doc(hidden)] #[macro_export] macro_rules! Item { () => { 2u64 }; }\n\
             #[macro_export] macro_rules! Extra { () => { 3u8 }; }\n\
             #[doc(no_inline)] pub use crate::origin::*;",
        )
        .unwrap();
        fs::write(
            root.join("app/src/lib.rs"),
            format!(
                "pub fn value() -> {} {{ alias::Item!() }}",
                if available { "u8" } else { "u64" }
            ),
        )
        .unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let output = query(root, "use alias::Item;", &[]);
        if available {
            let report = success(output);
            assert!(
                paths(&report, "source: ")[0].ends_with("macro.Visible.html"),
                "{binding}: {report}"
            );
        } else {
            let error = failure(output);
            assert!(
                error.contains("no available rustdoc HTML page")
                    || error.contains("source bindings are incomplete"),
                "{binding}: {error}"
            );
        }
        let report = success(query(root, "use alias::Control;", &[]));
        assert!(report.contains("pub struct Control"), "{report}");
        let report = success(query(root, "use alias::Direct;", &[]));
        assert!(report.contains("macro_rules!"), "{report}");
        let report = success(query(root, "use alias::Visible;", &[]));
        assert!(
            paths(&report, "source: ")[0].ends_with("macro.Visible.html"),
            "{report}"
        );
        if binding == "pub mod nested;" {
            let report = success(query(root, "use alias::NestedAlias;", &[]));
            assert!(report.contains("macro_rules! Extra"), "{report}");
            let report = success(query(root, "use alias::nested::Item;", &[]));
            assert!(
                paths(&report, "source: ")[0].ends_with("macro.Visible.html"),
                "{report}"
            );
        }
    }
}

#[test]
fn uncertain_source_bindings_never_substitute_glob_definitions() {
    let dir = project();
    let root = dir.path();
    for nested in [false, true] {
        for glob_attr in [
            "#[doc(no_inline)]",
            "#[doc(inline)]",
            "#[cfg_attr(all(), doc(inline))]",
        ] {
            for binding in [
                "#[cfg_attr(all(), doc(hidden))] pub struct Item { pub actual: u64 }",
                "macro_rules! define { () => { #[doc(hidden)] pub struct Item { pub actual: u64 } }; } define!();",
            ] {
                let source = format!(
                    "pub mod origin {{ pub struct Item {{ pub wrong: u8 }} pub struct Control; }}\n\
                     {glob_attr} pub use origin::*;\n\
                     #[doc(no_inline)] pub use origin::Control;\n{binding}"
                );
                let source = if nested {
                    format!("pub mod nested {{ {source} }}")
                } else {
                    source
                };
                fs::write(root.join("api/src/lib.rs"), source).unwrap();
                let prefix = if nested { "alias::nested" } else { "alias" };
                fs::write(
                    root.join("app/src/lib.rs"),
                    format!("pub fn item() -> {prefix}::Item {{ {prefix}::Item {{ actual: 1 }} }}"),
                )
                .unwrap();
                success(
                    Command::new("cargo")
                        .args(["check", "--offline", "--locked", "--package", "app"])
                        .current_dir(root)
                        .output()
                        .unwrap(),
                );
                let error = failure(query(root, &format!("use {prefix}::Item;"), &[]));
                assert!(
                    error.contains("cannot establish binding"),
                    "{glob_attr} / {binding}: {error}"
                );
                let report = success(query(root, &format!("use {prefix}::Control;"), &[]));
                assert!(report.contains("pub struct Control"), "{report}");
            }
        }
    }
}

#[test]
fn documentation_source_links_cannot_supply_glob_binding_evidence() {
    let dir = project();
    let root = dir.path();
    for genuine_source in [false, true] {
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                r#"{}
//! <a class="src" href="struct.Control.html">Source</a>
pub struct Control;
pub mod origin {{ pub struct Item {{ pub wrong: u8 }} }}
#[doc(no_inline)] pub use origin::*;
#[doc(hidden)] pub struct Item {{ pub actual: u64 }}
"#,
                if genuine_source {
                    ""
                } else {
                    "#![doc(html_no_source)]"
                }
            ),
        )
        .unwrap();
        fs::write(
            root.join("app/src/lib.rs"),
            "pub fn item() -> alias::Item { alias::Item { actual: 1 } }",
        )
        .unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let error = failure(query(root, "use alias::Item;", &[]));
        assert!(
            error.contains(if genuine_source {
                "no available rustdoc HTML page"
            } else {
                "source bindings are incomplete"
            }),
            "{error}"
        );
    }
}

#[test]
fn inactive_conditional_bindings_allow_globs_but_enabled_hidden_bindings_block_them() {
    let dir = project();
    let root = dir.path();
    // This fixture checks the default compiler context. Coverage instruments
    // excra itself already; its inherited compiler wrapper must not change it.
    let (active_platform, inactive_platform) = if cfg!(windows) {
        ("windows", "unix")
    } else {
        ("unix", "windows")
    };
    for nested in [false, true] {
        for (predicate, flags, active) in [
            ("any()", &[][..], false),
            ("feature = \"extra\"", &[][..], false),
            ("feature = \"extra\"", &["--features", "extra"][..], true),
            (inactive_platform, &[][..], false),
            (active_platform, &[][..], true),
            ("not(doc)", &[][..], false),
            ("doc", &[][..], true),
        ] {
            let source = format!(
                "pub mod origin {{ pub struct Item {{ pub right: u8 }} }}\n\
                 #[doc(no_inline)] pub use origin::*;\n\
                 #[cfg({predicate})] #[doc(hidden)] pub struct Item {{ pub actual: u64 }}"
            );
            fs::write(
                root.join("api/src/lib.rs"),
                if nested {
                    format!("pub mod nested {{ {source} }}")
                } else {
                    source
                },
            )
            .unwrap();
            let prefix = if nested { "alias::nested" } else { "alias" };
            if !predicate.contains("doc") {
                fs::write(
                    root.join("app/src/lib.rs"),
                    format!(
                        "pub fn item() -> {prefix}::Item {{ {prefix}::Item {{ {}: 1 }} }}",
                        if active { "actual" } else { "right" }
                    ),
                )
                .unwrap();
                success(
                    Command::new("cargo")
                        .args(["check", "--offline", "--locked", "--package", "app"])
                        .args(flags)
                        .env_remove("RUSTC_WRAPPER")
                        .current_dir(root)
                        .output()
                        .unwrap(),
                );
            }
            let output = query_command(root, &format!("use {prefix}::Item;"), flags)
                .env_remove("RUSTC_WRAPPER")
                .output()
                .unwrap();
            if active {
                let error = failure(output);
                assert!(
                    error.contains("no available rustdoc HTML page"),
                    "{predicate}: {error}"
                );
            } else {
                let report = success(output);
                assert!(report.contains("pub right: u8"), "{predicate}: {report}");
                assert!(
                    paths(&report, "source: ")[0].ends_with("origin/struct.Item.html"),
                    "{report}"
                );
            }
        }
    }
    // Rustdoc flags can enable a feature outside Cargo's feature graph. Never
    // infer that such a declaration is inactive from metadata alone.
    fs::write(root.join("api/src/lib.rs"), "pub mod origin { pub struct Item { pub wrong: u8 } }\n#[doc(no_inline)] pub use origin::*;\n#[cfg(feature = \"injected\")] #[doc(hidden)] pub struct Item { pub actual: u64 }").unwrap();
    let error = failure(
        query_command(root, "use alias::Item;", &[])
            .env_remove("RUSTC_WRAPPER")
            .env("RUSTDOCFLAGS", "--cfg feature=\"injected\"")
            .output()
            .unwrap(),
    );
    assert!(error.contains("no available rustdoc HTML page"), "{error}");
}

#[test]
fn deeply_layered_glob_reexports_resolve_to_one_item() {
    let dir = project();
    let levels = 30;
    let mut source = "pub mod leaf { pub struct Item; }\n".to_string();
    for level in 0..levels {
        let previous = if level == 0 {
            vec!["leaf".to_string()]
        } else {
            vec![format!("a{}", level - 1), format!("b{}", level - 1)]
        };
        let exports = previous
            .iter()
            .map(|name| format!("#[doc(no_inline)] pub use crate::{name}::*;"))
            .collect::<String>();
        for side in ["a", "b"] {
            source.push_str(&format!("pub mod {side}{level} {{ {exports} }}\n"));
        }
    }
    source.push_str(&format!(
        "#[doc(no_inline)] pub use a{}::*;\n#[doc(no_inline)] pub use b{}::*;",
        levels - 1,
        levels - 1
    ));
    fs::write(dir.path().join("api/src/lib.rs"), source).unwrap();
    let report = success(query(dir.path(), "use alias::Item;", &[]));
    assert_eq!(paths(&report, "source: ").len(), 1);
    assert!(report.contains("pub struct Item"), "{report}");
}

#[test]
fn mixed_alias_glob_layers_resolve_to_the_shared_definition() {
    let dir = project();
    let root = dir.path();
    let levels = 12;
    let mut source = "pub mod leaf { pub mod M0 { pub struct Item; } }\n".to_string();
    for level in 1..=levels {
        let previous = level - 1;
        let imports = if level == 1 {
            "pub use crate::leaf::*;".to_string()
        } else {
            format!("pub use crate::a{previous}::*; pub use crate::b{previous}::*;")
        };
        for side in ["a", "b"] {
            source.push_str(&format!(
                "pub mod {side}{level} {{ {imports} #[doc(inline)] pub use M{previous} as M{level}; }}\n"
            ));
        }
    }
    source.push_str(&format!(
        "#[doc(no_inline)] pub use a{levels}::*;\n#[doc(no_inline)] pub use b{levels}::*;"
    ));
    fs::write(root.join("api/src/lib.rs"), source).unwrap();
    let import = format!("use alias::M{levels}::Item;");
    fs::write(root.join("app/src/lib.rs"), &import).unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let report = success(query(root, &import, &[]));
    assert_eq!(paths(&report, "source: ").len(), 1);
    assert!(report.contains("pub struct Item"), "{report}");
}

#[test]
fn inlined_reexport_pages_share_item_identity_without_hiding_real_conflicts() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub mod a {
    pub struct Item;
    pub enum Choice { First, Second }
    pub trait Trait {}
    pub type Alias = u8;
    pub fn function() {}
    pub const VALUE: u8 = 1;
    pub static STATIC: u8 = 1;
    pub mod nested { pub struct Nested; }
    #[doc(inline)] pub use Item as Renamed;
}
pub mod b { #[doc(inline)] pub use crate::a::*; }
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
pub mod one { pub struct Clash; pub fn conflict() {} pub const CONSTANT: u8 = 1; }
pub mod two { pub struct Clash; pub fn conflict() {} pub const CONSTANT: u8 = 1; }
pub mod same_line { pub mod one { pub struct Same; pub fn same() {} } pub mod two { pub struct Same; pub fn same() {} } #[doc(no_inline)] pub use one::*; #[doc(no_inline)] pub use two::*; }
#[doc(no_inline)] pub use one::*;
#[doc(no_inline)] pub use two::*;
pub mod first { #[doc(no_inline)] pub use crate::a::Choice::First as Variant; }
pub mod second { #[doc(no_inline)] pub use crate::a::Choice::Second as Variant; }
#[doc(no_inline)] pub use first::*;
#[doc(no_inline)] pub use second::*;
pub struct Namespace;
#[macro_export] macro_rules! Namespace { () => { 1 }; }
"#,
    )
    .unwrap();
    let import = "use alias::{Item, Renamed, Choice::{self, First}, Trait, Alias, function, VALUE, STATIC, nested::Nested};";
    fs::write(root.join("app/src/lib.rs"), import).unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let report = success(query(root, import, &[]));
    assert_eq!(paths(&report, "source: ").len(), 10, "{report}");
    for name in [
        "Clash",
        "conflict",
        "CONSTANT",
        "same_line::Same",
        "same_line::same",
        "Variant",
    ] {
        let error = failure(query(root, &format!("use alias::{name};"), &[]));
        assert!(error.contains("ambiguous"), "{name}: {error}");
    }
    let namespace = success(query(root, "use alias::Namespace;", &[]));
    assert_eq!(paths(&namespace, "source: ").len(), 2, "{namespace}");
    assert!(namespace.contains("pub struct Namespace"), "{namespace}");
    assert!(namespace.contains("macro_rules! Namespace"), "{namespace}");
}

#[test]
fn documentation_html_cannot_merge_distinct_structs_or_traits() {
    let dir = project();
    let root = dir.path();
    for injected in [false, true] {
        let struct_doc = if injected {
            r#"/// <div id="synthetic-implementations-list"><a class="struct" href="../shared/struct.Shared.html">Shared</a></div>"#
        } else {
            ""
        };
        let trait_doc = if injected {
            r#"/// <script src="../../trait.impl/api/shared/trait.SharedTrait.js"></script>"#
        } else {
            ""
        };
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                r#"
pub mod a {{
    {struct_doc}
    pub struct Clash {{ pub first: u8 }}
    {trait_doc}
    pub trait TraitClash {{ fn first(&self); }}
}}
pub mod b {{
    {struct_doc}
    pub struct Clash {{ pub second: u64 }}
    {trait_doc}
    pub trait TraitClash {{ fn second(&self); }}
}}
pub mod shared {{ pub struct Shared; pub trait SharedTrait {{}} }}
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
"#
            ),
        )
        .unwrap();
        for name in ["Clash", "TraitClash"] {
            let import = format!("use alias::{name};");
            fs::write(root.join("app/src/lib.rs"), &import).unwrap();
            let checked = Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap();
            assert!(!checked.status.success());
            assert!(String::from_utf8_lossy(&checked.stderr).contains("ambiguous"));
            let error = failure(query(root, &import, &[]));
            assert!(error.contains("ambiguous"), "{injected}: {name}: {error}");
        }
    }
}

#[test]
fn scoped_aliases_and_edition_2015_roots_share_canonical_reexport_identity() {
    let dir = project();
    let root = dir.path();
    let manifest = root.join("api/Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(root.join("inner/src/lib.rs"), "pub fn item() {}").unwrap();
    for out_of_line in [false, true] {
        for (edition, body) in [
            (
                "2024",
                "use crate::source as local; #[doc(inline)] pub use local::item;",
            ),
            (
                "2024",
                "use super::source::{self as first}; use self::first as local; #[doc(inline)] pub use local::item;",
            ),
            (
                "2024",
                "pub mod imports { pub use crate::source as local; } #[doc(inline)] pub use imports::local::item;",
            ),
            (
                "2024",
                "pub use crate::source::item as local; #[doc(inline)] pub use self::local as item;",
            ),
            (
                "2024",
                "use inner as local; #[doc(inline)] pub use local::item;",
            ),
            ("2015", "#[doc(inline)] pub use source::item;"),
            ("2015", "#[doc(inline)] pub use ::source::item;"),
            (
                "2015",
                "use source as local; #[doc(inline)] pub use self::local::item;",
            ),
            (
                "2015",
                "use upstream as local; #[doc(inline)] pub use self::local::item;",
            ),
        ] {
            fs::write(
                &manifest,
                original.replace("edition = \"2024\"", &format!("edition = \"{edition}\"")),
            )
            .unwrap();
            let mut source =
                "extern crate inner as upstream;\npub mod source { pub fn item() {} }\n"
                    .to_string();
            for name in ["a", "b"] {
                fs::write(root.join(format!("api/src/{name}.rs")), body).unwrap();
                source.push_str(&if out_of_line {
                    format!("pub mod {name};\n")
                } else {
                    format!("pub mod {name} {{ {body} }}\n")
                });
            }
            source.push_str("#[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;");
            fs::write(root.join("api/src/lib.rs"), source).unwrap();
            fs::write(root.join("app/src/lib.rs"), "use alias::item;").unwrap();
            success(
                Command::new("cargo")
                    .args(["check", "--offline", "--locked", "--package", "app"])
                    .current_dir(root)
                    .output()
                    .unwrap(),
            );
            let report = success(query(root, "use alias::item;", &[]));
            assert_eq!(
                paths(&report, "source: ").len(),
                1,
                "{edition}: {body}: {report}"
            );
            assert!(report.contains("pub fn item()"), "{report}");
        }
    }
    fs::write(&manifest, original).unwrap();
    fs::write(root.join("api/src/lib.rs"), "pub mod source { pub fn item() {} }\npub mod a { use crate::source as local; #[doc(inline)] pub use local::item; }\npub mod b { use inner as local; #[doc(inline)] pub use local::item; }\n#[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;").unwrap();
    let error = failure(query(root, "use alias::item;", &[]));
    assert!(error.contains("ambiguous"), "{error}");
}

#[test]
fn glob_imported_module_aliases_follow_their_canonical_origins() {
    let dir = project();
    let root = dir.path();
    for (imports, origin, field) in [
        ("pub use crate::original::*;", "original", "correct: u8"),
        (
            "pub use crate::first::*; pub use crate::second::*;",
            "original",
            "correct: u8",
        ),
        (
            "pub use crate::other::*; pub use crate::original::nested;",
            "original",
            "correct: u8",
        ),
        (
            "pub use crate::values::*; pub use crate::original::*;",
            "original",
            "correct: u8",
        ),
        (
            "pub use crate::original::nested; pub use crate::values::nested;",
            "original",
            "correct: u8",
        ),
        (
            "pub use crate::values::nested; pub use crate::original::nested;",
            "original",
            "correct: u8",
        ),
        (
            "pub use crate::original::nested as common; pub use crate::values::nested as common; pub use common as nested;",
            "original",
            "correct: u8",
        ),
        (
            "pub use crate::original::*; pub use crate::values::nested;",
            "original",
            "correct: u8",
        ),
        (
            "pub use crate::other::*; pub mod nested { pub struct Item { pub local: u16 } }",
            "a",
            "local: u16",
        ),
        ("pub use crate::cycle_one::*;", "original", "correct: u8"),
    ] {
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                r#"
pub mod original {{ pub mod nested {{ pub struct Item {{ pub correct: u8 }} }} }}
pub mod other {{ pub mod nested {{ pub struct Item {{ pub wrong: u64 }} }} }}
pub mod values {{ pub fn nested() {{}} }}
pub mod first {{ pub use crate::original::*; }}
pub mod second {{ pub use crate::first::*; pub use crate::original::*; }}
pub mod cycle_one {{ pub use crate::cycle_two::*; pub use crate::original::*; }}
pub mod cycle_two {{ pub use crate::cycle_one::*; }}
pub mod a {{ {imports} #[doc(inline)] pub use nested as Alias; }}
pub mod b {{ #[doc(inline)] pub use crate::{origin}::nested as Alias; }}
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
"#
            ),
        )
        .unwrap();
        let import = "use alias::Alias::Item;";
        fs::write(
            root.join("app/src/lib.rs"),
            "use alias::Alias::{self, Item};",
        )
        .unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let report = success(query(root, import, &[]));
        assert_eq!(paths(&report, "source: ").len(), 1, "{imports}: {report}");
        assert!(
            report.contains(&format!("pub {field}")),
            "{imports}: {report}"
        );
        let report = success(query(root, "use alias::Alias::{self};", &[]));
        assert_eq!(paths(&report, "source: ").len(), 1, "{imports}: {report}");
        assert!(report.contains("# Module"), "{imports}: {report}");
        if imports.contains("values") {
            let output = query(root, "use alias::Alias;", &[]);
            if output.status.success() {
                let report = success(output);
                assert_eq!(paths(&report, "source: ").len(), 2, "{imports}: {report}");
                assert!(report.contains("# Module"), "{imports}: {report}");
                assert!(report.contains("pub fn"), "{imports}: {report}");
            } else {
                let error = failure(output);
                assert!(
                    error.contains("ambiguous") || error.contains("no available rustdoc HTML page"),
                    "{imports}: {error}"
                );
            }
        }
    }
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub mod original { pub mod nested { pub struct Item; } }
pub mod other { pub mod nested { pub struct Item; } }
pub mod a { pub use crate::original::*; #[doc(inline)] pub use nested as Alias; }
pub mod b { pub use crate::other::*; #[doc(inline)] pub use nested as Alias; }
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
"#,
    )
    .unwrap();
    let checked = Command::new("cargo")
        .args(["check", "--offline", "--locked", "--package", "app"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(!checked.status.success());
    assert!(String::from_utf8_lossy(&checked.stderr).contains("ambiguous"));
    let error = failure(query(root, "use alias::Alias::Item;", &[]));
    assert!(error.contains("ambiguous"), "{error}");
    let error = failure(query(root, "use alias::Alias::{self};", &[]));
    assert!(error.contains("ambiguous"), "{error}");
}

#[test]
fn harmless_attributes_do_not_disable_explicit_reexport_identity() {
    let dir = project();
    let root = dir.path();
    for (crate_attrs, unrelated) in [
        ("#![no_std]", ""),
        ("", "#[derive(Debug)] pub struct Unrelated;"),
        (
            "#![no_std]\n#![recursion_limit = \"128\"]",
            "#[derive(Debug, Clone)] pub struct Unrelated;",
        ),
    ] {
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                r#"
{crate_attrs}
pub fn source() {{}}
pub mod a {{ {unrelated} #[doc(inline)] pub use crate::source as Alias; }}
pub mod b {{ {unrelated} #[doc(inline)] pub use crate::source as Alias; }}
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
"#
            ),
        )
        .unwrap();
        fs::write(root.join("app/src/lib.rs"), "use alias::Alias;").unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let report = success(query(root, "use alias::Alias;", &[]));
        assert_eq!(paths(&report, "source: ").len(), 1, "{report}");
        assert!(report.contains("pub fn Alias"), "{report}");
    }
}

#[test]
fn external_facade_and_macro_exports_share_their_canonical_definitions() {
    let dir = project();
    let root = dir.path();
    let manifest = root.join("inner/Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(root.join("inner/src/internal.rs"), "pub fn original() {}").unwrap();
    for (proc_macro, source, left, right, name, usage, kind) in [
        (
            false,
            "mod internal { pub fn item() {} } pub use internal::item;",
            "item",
            "item",
            "item",
            "pub fn call() { alias::item(); }",
            "fn",
        ),
        (
            false,
            "mod internal; pub use internal::original as first; pub use first as second;",
            "first",
            "second",
            "item",
            "pub fn call() { alias::item(); }",
            "fn",
        ),
        (
            false,
            "mod internal { pub fn original() {} } pub mod facade { pub use crate::internal::original as item; } pub use facade::*;",
            "item",
            "facade::item",
            "item",
            "pub fn call() { alias::item(); }",
            "fn",
        ),
        (
            false,
            "mod nested { #[macro_export] macro_rules! Foo { () => { 1u8 }; } }",
            "Foo",
            "Foo",
            "Foo",
            "pub fn value() -> u8 { alias::Foo!() }",
            "macro",
        ),
        (
            false,
            "mod nested { #[macro_export] macro_rules! Foo { () => { 1u8 }; } } pub use crate::Foo as Other;",
            "Foo",
            "Other",
            "Foo",
            "pub fn value() -> u8 { alias::Foo!() }",
            "macro",
        ),
        (
            true,
            "#[proc_macro_derive(Foo, attributes(helper))] pub fn derive_foo(_: proc_macro::TokenStream) -> proc_macro::TokenStream { proc_macro::TokenStream::new() }",
            "Foo",
            "Foo",
            "Foo",
            "#[derive(alias::Foo)] #[helper] pub struct Value;",
            "derive",
        ),
        (
            true,
            "#[proc_macro_attribute] pub fn Foo(_: proc_macro::TokenStream, item: proc_macro::TokenStream) -> proc_macro::TokenStream { item }",
            "Foo",
            "Foo",
            "Foo",
            "#[alias::Foo] pub struct Value;",
            "attr",
        ),
        (
            true,
            "#[proc_macro] pub fn Foo(_: proc_macro::TokenStream) -> proc_macro::TokenStream { \"1u8\".parse().unwrap() }",
            "Foo",
            "Foo",
            "Foo",
            "pub fn value() -> u8 { alias::Foo!() }",
            "macro",
        ),
    ] {
        fs::write(
            &manifest,
            if proc_macro {
                format!("{original}\n[lib]\nproc-macro = true\n")
            } else {
                original.clone()
            },
        )
        .unwrap();
        fs::write(root.join("inner/src/lib.rs"), source).unwrap();
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                "pub mod a {{ #[doc(inline)] pub use inner::{left} as {name}; }}\n\
                 pub mod b {{ #[doc(inline)] pub use inner::{right} as {name}; }}\n\
                 #[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;"
            ),
        )
        .unwrap();
        fs::write(root.join("app/src/lib.rs"), usage).unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let report = success(query(root, &format!("use alias::{name};"), &[]));
        let pages = paths(&report, "source: ");
        assert_eq!(pages.len(), 1, "{source}: {report}");
        assert!(
            pages[0].ends_with(format!("{kind}.{name}.html")),
            "{report}"
        );
    }
}

#[test]
fn reexport_chains_across_packages_share_only_the_defining_identity() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['app', 'api', 'facade', 'leaf', 'other']\nresolver = '3'\n",
    )
    .unwrap();
    member(
        root,
        "app",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nalias = { package = 'api', path = '../api' }\n",
        "pub fn probe() -> u8 { alias::item() }",
    );
    member(
        root,
        "api",
        "[package]\nname = 'api'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\norigin = { package = 'facade', path = '../facade' }\nleaf = { path = '../leaf' }\n",
        "pub mod a { #[doc(inline)] pub use origin::Alias as item; }\n\
         pub mod b { #[doc(inline)] pub use leaf::item; }\n\
         #[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;",
    );
    for name in ["leaf", "other"] {
        member(
            root,
            name,
            &format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n"),
            "pub fn item() -> u8 { 1 }",
        );
    }
    for defining in ["leaf", "other"] {
        member(
            root,
            "facade",
            &format!(
                "[package]\nname = 'facade'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\norigin = {{ package = '{defining}', path = '../{defining}' }}\n"
            ),
            "mod nested { pub use origin::item as Value; } pub use nested::Value as Alias;",
        );
        success(
            Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        for module in ["a", "b"] {
            let report = success(query(root, &format!("use alias::{module}::item;"), &[]));
            assert!(
                paths(&report, "source: ")[0].ends_with(format!("{module}/fn.item.html")),
                "{report}"
            );
        }
        let output = query(root, "use alias::item;", &[]);
        if defining == "leaf" {
            success(checked);
            let report = success(output);
            assert_eq!(paths(&report, "source: ").len(), 1, "{report}");
            assert!(report.contains("pub fn item() -> u8"), "{report}");
        } else {
            assert!(!checked.status.success());
            assert!(String::from_utf8_lossy(&checked.stderr).contains("ambiguous"));
            let error = failure(output);
            assert!(error.contains("ambiguous"), "{error}");
        }
    }
}

#[test]
fn external_identities_use_active_target_and_host_dependency_units() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['app', 'api']\nresolver = '3'\n",
    )
    .unwrap();
    for (version, result) in [("1.0.0", "u8"), ("2.0.0", "u16")] {
        let name = format!("vendor/leaf-{version}");
        member(
            root,
            &name,
            &format!("[package]\nname = 'leaf'\nversion = '{version}'\nedition = '2024'\n"),
            &format!("pub fn item() -> {result} {{ 1 }}"),
        );
        fs::write(
            root.join(name).join(".cargo-checksum.json"),
            r#"{"package":null,"files":{}}"#,
        )
        .unwrap();
    }
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = 'vendored'\n[source.vendored]\ndirectory = {:?}\n",
            root.join("vendor")
        ),
    )
    .unwrap();
    let (result, other_target) = if cfg!(windows) {
        ("u16", "x86_64-unknown-linux-gnu")
    } else {
        ("u8", "x86_64-pc-windows-gnu")
    };
    for optional in [false, true] {
        member(
            root,
            "api",
            &format!(
                "[package]\nname = 'api'\nversion = '0.1.0'\nedition = '2024'\n\
                 [features]\nenabled = {}\n\
                 [target.'cfg(unix)'.dependencies]\ninner = {{ package = 'leaf', version = '=1.0.0', optional = {optional} }}\n\
                 [target.'cfg(windows)'.dependencies]\ninner = {{ package = 'leaf', version = '=2.0.0', optional = {optional} }}\n",
                if optional { "['dep:inner']" } else { "[]" }
            ),
            "pub mod a { #[doc(inline)] pub use inner::item; }\n\
             pub mod b { #[doc(inline)] pub use inner::item; }\n\
             #[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;",
        );
        for build in [false, true] {
            member(
                root,
                "app",
                &format!(
                    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[{}dependencies]\nalias = {{ package = 'api', path = '../api', features = ['enabled'] }}\n",
                    if build { "build-" } else { "" }
                ),
                if build { "" } else { "pub use alias::item;" },
            );
            fs::write(
                root.join("app/build.rs"),
                if build {
                    format!("fn main() {{ let _: {result} = alias::item(); }}")
                } else {
                    "fn main() {}".into()
                },
            )
            .unwrap();
            success(
                Command::new("cargo")
                    .args(["generate-lockfile", "--offline"])
                    .current_dir(root)
                    .output()
                    .unwrap(),
            );
            success(
                Command::new("cargo")
                    .args(["check", "--offline", "--locked", "--package", "app"])
                    .current_dir(root)
                    .output()
                    .unwrap(),
            );
            let flags = if build {
                vec!["--include-build", "--target", other_target]
            } else {
                vec![]
            };
            let report = success(query(root, "use alias::item;", &flags));
            assert_eq!(paths(&report, "source: ").len(), 1, "{report}");
            assert!(
                report.contains(&format!("pub fn item() -> {result}")),
                "{report}"
            );
            assert!(
                report.contains(if build {
                    "dependency: build"
                } else {
                    "dependency: normal"
                }),
                "{report}"
            );
        }
    }
}

#[test]
fn distinct_external_facade_exports_remain_ambiguous() {
    let dir = project();
    let root = dir.path();
    for (source, first, second, kind) in [
        (
            "mod one { pub fn item() {} } mod two { pub fn item() {} } pub use one::item as First; pub use two::item as Second;",
            "First",
            "Second",
            "fn",
        ),
        (
            "mod one { #[macro_export] macro_rules! First { () => { 1u8 }; } } mod two { #[macro_export] macro_rules! Second { () => { 2u8 }; } }",
            "First",
            "Second",
            "macro",
        ),
    ] {
        fs::write(root.join("inner/src/lib.rs"), source).unwrap();
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                "pub mod a {{ #[doc(inline)] pub use inner::{first} as Item; }}\n\
                 pub mod b {{ #[doc(inline)] pub use inner::{second} as Item; }}\n\
                 #[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;"
            ),
        )
        .unwrap();
        fs::write(root.join("app/src/lib.rs"), "use alias::Item;").unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!checked.status.success(), "{kind}: {checked:?}");
        assert!(String::from_utf8_lossy(&checked.stderr).contains("ambiguous"));
        let error = failure(query(root, "use alias::Item;", &[]));
        assert!(error.contains("ambiguous"), "{kind}: {error}");
    }
}

#[test]
fn external_inlined_aliases_share_identity_without_merging_distinct_definitions() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("inner/src/lib.rs"),
        r#"
pub struct Record;
pub enum Choice { One, Two }
pub trait Trait {}
pub type Alias = u8;
pub fn function() {}
pub const VALUE: u8 = 1;
pub static STATIC: u8 = 1;
pub mod nested { pub mod deeper { pub struct Nested; } }
pub fn first() {}
pub fn second() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub mod a {
    #[doc(inline)] pub use inner::*;
    #[doc(inline)] pub use inner::function as Renamed;
}
pub mod b {
    #[doc(inline)] pub use inner::*;
    #[doc(inline)] pub use inner::function as Renamed;
}
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
pub mod first { #[doc(inline)] pub use inner::first as Conflict; }
pub mod second { #[doc(inline)] pub use inner::second as Conflict; }
#[doc(no_inline)] pub use first::*;
#[doc(no_inline)] pub use second::*;
pub mod local_one {
    mod inner { pub fn function() {} }
    #[doc(inline)] pub use inner::function as LocalConflict;
}
pub mod local_two {
    mod inner { pub fn function() {} }
    #[doc(inline)] pub use inner::function as LocalConflict;
}
#[doc(no_inline)] pub use local_one::*;
#[doc(no_inline)] pub use local_two::*;
pub mod imported_one {
    mod hidden { pub mod scope { pub fn function() {} } }
    use hidden::scope as inner;
    #[doc(inline)] pub use inner::function as ImportedConflict;
}
pub mod imported_two {
    mod hidden { pub mod scope { pub fn function() {} } }
    use hidden::scope as inner;
    #[doc(inline)] pub use inner::function as ImportedConflict;
}
#[doc(no_inline)] pub use imported_one::*;
#[doc(no_inline)] pub use imported_two::*;
// Expansion-dependent exports need their own scope: other glob lookups
// cannot prove the absence of hidden bindings in these modules.
pub mod generated {
pub mod generated_one {
    macro_rules! local { () => { mod inner { pub fn function() {} } }; }
    local!();
    #[doc(inline)] pub use self::inner::function as GeneratedConflict;
    #[doc(inline)] pub use ::inner::function as GeneratedAbsolute;
}
pub mod generated_two {
    macro_rules! local { () => { mod inner { pub fn function() {} } }; }
    local!();
    #[doc(inline)] pub use self::inner::function as GeneratedConflict;
    #[doc(inline)] pub use ::inner::function as GeneratedAbsolute;
}
#[doc(no_inline)] pub use generated_one::*;
#[doc(no_inline)] pub use generated_two::*;
}
pub mod absolute_one {
    pub mod inner { pub fn function() {} }
    #[doc(inline)] pub use ::inner::function as Absolute;
    #[doc(inline)] pub use ::inner::function as AbsoluteConflict;
}
pub mod absolute_two {
    pub mod inner { pub fn function() {} }
    #[doc(inline)] pub use ::inner::function as Absolute;
    #[doc(inline)] pub use crate::absolute_one::inner::function as AbsoluteConflict;
}
#[doc(no_inline)] pub use absolute_one::*;
#[doc(no_inline)] pub use absolute_two::*;
"#,
    )
    .unwrap();
    let import = "use alias::{Record, Choice::{self, One}, Trait, Alias, function, Renamed, Absolute, generated::GeneratedAbsolute, VALUE, STATIC, nested::{self, deeper::Nested}};";
    fs::write(root.join("app/src/lib.rs"), import).unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let report = success(query(root, import, &[]));
    assert_eq!(paths(&report, "source: ").len(), 13, "{report}");
    for name in [
        "Conflict",
        "LocalConflict",
        "ImportedConflict",
        "generated::GeneratedConflict",
        "AbsoluteConflict",
    ] {
        fs::write(root.join("app/src/lib.rs"), format!("use alias::{name};")).unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!checked.status.success(), "{name}: {checked:?}");
        assert!(
            String::from_utf8_lossy(&checked.stderr).contains("ambiguous"),
            "{name}: {checked:?}"
        );
        let error = failure(query(root, &format!("use alias::{name};"), &[]));
        assert!(error.contains("ambiguous"), "{name}: {error}");
    }
}

#[test]
fn inactive_and_macro_reexports_do_not_merge_distinct_modules() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("inner/src/lib.rs"),
        r#"
pub mod one { pub mod M { pub struct Item { pub first: u8 } } }
pub mod two { pub mod M { pub struct Item { pub second: u16 } } }
#[macro_export] macro_rules! make { () => {} }
pub fn function() {}
pub mod separate;
"#,
    )
    .unwrap();
    fs::write(root.join("inner/src/separate.rs"), "pub fn function() {}").unwrap();
    for attribute in ["#[cfg(any())]", "#[doc(inline)]", "#[doc(no_inline)]"] {
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                r#"
pub mod a {{
    #[doc(inline)] pub use inner::one::*;
    {attribute} pub use inner::make as M;
    #[doc(inline)] pub use inner::function as Alias;
    #[doc(inline)] pub use inner::separate::function as Separate;
}}
pub mod b {{
    #[doc(inline)] pub use inner::two::*;
    {attribute} pub use inner::make as M;
    #[doc(inline)] pub use inner::function as Alias;
    #[doc(inline)] pub use inner::separate::function as Separate;
}}
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
"#
            ),
        )
        .unwrap();
        fs::write(root.join("app/src/lib.rs"), "use alias::M::Item;").unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!checked.status.success(), "{attribute}: {checked:?}");
        assert!(
            String::from_utf8_lossy(&checked.stderr).contains("ambiguous"),
            "{checked:?}"
        );
        let error = failure(query(root, "use alias::M::Item;", &[]));
        assert!(error.contains("ambiguous"), "{attribute}: {error}");
        let report = success(query(root, "use alias::{Alias, Separate};", &[]));
        assert!(report.contains("pub fn Alias"), "{report}");
        assert!(report.contains("pub fn Separate"), "{report}");
    }
}

#[test]
fn conditional_module_declarations_do_not_unify_distinct_active_definitions() {
    let dir = project();
    let root = dir.path();
    for (inactive_file, active_file) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let mut source = "pub mod common { pub fn item(_: u8) {} }\n".to_string();
        for (name, argument) in [("a", "u16"), ("b", "u32")] {
            let inactive = "pub use crate::common::item;";
            let active = format!("pub fn item(_: {argument}) {{}}");
            fs::write(root.join(format!("api/src/inactive_{name}.rs")), inactive).unwrap();
            fs::write(root.join(format!("api/src/{name}.rs")), &active).unwrap();
            if inactive_file {
                source.push_str(&format!(
                    "#[cfg(any())] #[path = \"inactive_{name}.rs\"] pub mod {name};\n"
                ));
            } else {
                source.push_str(&format!("#[cfg(any())] pub mod {name} {{ {inactive} }}\n"));
            }
            if active_file {
                source.push_str(&format!("#[cfg(all())] pub mod {name};\n"));
            } else {
                source.push_str(&format!("#[cfg(all())] pub mod {name} {{ {active} }}\n"));
            }
        }
        source.push_str("#[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;");
        fs::write(root.join("api/src/lib.rs"), source).unwrap();
        fs::write(root.join("app/src/lib.rs"), "use alias::item;").unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!checked.status.success(), "{checked:?}");
        assert!(
            String::from_utf8_lossy(&checked.stderr).contains("ambiguous"),
            "{checked:?}"
        );
        let error = failure(query(root, "use alias::item;", &[]));
        assert!(
            error.contains("ambiguous"),
            "{inactive_file}/{active_file}: {error}"
        );
    }
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
#![allow(unexpected_cfgs)]
pub mod common { pub fn item(_: u8) {} }
#[cfg(excra_disabled)] pub mod a { pub use crate::common::item; }
#[cfg(excra_disabled)] pub mod b { pub use crate::common::item; }
macro_rules! define {
    () => { pub mod a { pub fn item(_: u16) {} } pub mod b { pub fn item(_: u32) {} } };
}
define!();
#[doc(no_inline)] pub use a::*;
#[doc(no_inline)] pub use b::*;
"#,
    )
    .unwrap();
    let error = failure(query(root, "use alias::item;", &[]));
    assert!(error.contains("ambiguous"), "{error}");
}

#[test]
fn inlined_module_aliases_follow_out_of_line_and_nested_sources() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        "pub mod a;\npub mod b;\n#[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;",
    )
    .unwrap();
    fs::write(
        root.join("api/src/a.rs"),
        "pub mod separate;\npub mod nested { pub mod deeper { pub struct Item; } }",
    )
    .unwrap();
    fs::create_dir(root.join("api/src/a")).unwrap();
    fs::write(
        root.join("api/src/a/separate.rs"),
        "pub struct Item;\npub fn function() {}",
    )
    .unwrap();
    fs::write(
        root.join("api/src/b.rs"),
        "#[doc(inline)] pub use crate::a::*;",
    )
    .unwrap();
    let import = "use alias::{separate::{self, Item, function}, nested::{self, deeper::{self, Item as Nested}}};";
    fs::write(root.join("app/src/lib.rs"), import).unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let report = success(query(root, import, &[]));
    assert_eq!(paths(&report, "source: ").len(), 6, "{report}");
}

#[test]
fn inlined_module_aliases_keep_glob_source_evidence_and_shadowing() {
    for out_of_line in [false, true] {
        let dir = project();
        let root = dir.path();
        let original = r#"
pub mod origin { pub struct Item { pub correct: u64 } pub struct Hidden; pub fn foreign() {} }
#[doc(no_inline)] pub use origin::*;
#[doc(hidden)] pub struct Actual;
pub use Actual as Hidden;
unsafe extern "C" { #[doc(hidden)] pub fn foreign(value: u64); }
pub use super::sibling::Unit as Explicit;
pub mod deep {
    pub mod origin { pub struct Deep; }
    #[doc(no_inline)] pub use origin::*;
}
"#;
        let declaration = if out_of_line {
            fs::create_dir_all(root.join("api/src/outer")).unwrap();
            fs::write(root.join("api/src/outer/original.rs"), original).unwrap();
            "pub mod original;".to_string()
        } else {
            format!("pub mod original {{ {original} }}")
        };
        fs::write(
            root.join("api/src/lib.rs"),
            format!(
                "pub mod outer {{ pub mod sibling {{ pub struct Unit; }} {declaration} }}\n\
                 #[cfg(any())] pub use nonexistent::Module as renamed;\n\
                 #[cfg(all())] #[doc(inline)] pub use outer::original as renamed;\n\
                 #[doc(inline)] pub use renamed as chained;"
            ),
        )
        .unwrap();
        fs::write(
            root.join("app/src/lib.rs"),
            "use alias::{outer::original::Item, renamed::Item as Alias};\n\
             pub fn item(_: Item) -> Alias { Alias { correct: 1 } }\n\
             pub fn explicit() -> alias::renamed::Explicit { alias::renamed::Explicit }",
        )
        .unwrap();
        success(
            Command::new("cargo")
                .args(["check", "--offline", "--locked", "--package", "app"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let mut pages = Vec::new();
        for prefix in ["alias::outer::original", "alias::renamed", "alias::chained"] {
            let report = success(query(root, &format!("use {prefix}::Item;"), &[]));
            assert!(report.contains("pub correct: u64"), "{report}");
            pages.push(paths(&report, "source: ")[0].clone());
            let report = success(query(root, &format!("use {prefix}::Explicit;"), &[]));
            assert!(report.contains("pub struct"), "{report}");
            let report = success(query(root, &format!("use {prefix}::deep::Deep;"), &[]));
            assert!(report.contains("pub struct Deep"), "{report}");
            for name in ["Hidden", "foreign"] {
                let error = failure(query(root, &format!("use {prefix}::{name};"), &[]));
                assert!(error.contains("no available rustdoc HTML page"), "{error}");
            }
        }
        assert!(pages.iter().all(|page| page == &pages[0]), "{pages:?}");
    }
}

#[test]
fn macro_definitions_with_shared_source_spans_remain_ambiguous() {
    let dir = project();
    let root = dir.path();
    member(
        root,
        "macros",
        "[package]\nname = \"macros\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n",
        r#"
use proc_macro::{Delimiter, Group, TokenStream, TokenTree};
#[proc_macro_attribute]
pub fn duplicate(_: TokenStream, item: TokenStream) -> TokenStream {
    let mut out = TokenStream::new();
    for name in ["a", "b"] {
        out.extend(format!("pub mod {name}").parse::<TokenStream>().unwrap());
        out.extend([TokenTree::Group(Group::new(Delimiter::Brace, item.clone()))]);
    }
    out
}
"#,
    );
    let manifest = root.join("api/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest).unwrap().replace(
            "[dependencies]",
            "[dependencies]\nmacros = { path = \"../macros\" }",
        ),
    )
    .unwrap();
    for source in [
        "#[macros::duplicate]\npub fn conflict() {}\n#[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;",
        "pub mod a { include!(\"shared.rs\"); }\npub mod b { include!(\"shared.rs\"); }\n#[doc(no_inline)] pub use a::*;\n#[doc(no_inline)] pub use b::*;",
    ] {
        fs::write(root.join("api/src/lib.rs"), source).unwrap();
        fs::write(root.join("api/src/shared.rs"), "pub fn conflict() {}").unwrap();
        fs::write(root.join("app/src/lib.rs"), "use alias::conflict;").unwrap();
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!checked.status.success(), "{checked:?}");
        assert!(
            String::from_utf8_lossy(&checked.stderr).contains("ambiguous"),
            "{checked:?}"
        );
        let error = failure(query(root, "use alias::conflict;", &[]));
        assert!(error.contains("ambiguous"), "{error}");
    }
}

#[test]
fn glob_shadowing_tracks_type_and_value_constructor_namespaces() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod values {
    pub const Unit: u8 = 1;
    pub const Tuple: u8 = 1;
    pub const NamedUnit: u8 = 1;
    pub fn Record() {}
    pub struct Combined(pub u8);
    pub fn UnitVariant() {}
    pub fn TupleVariant() {}
    pub fn RecordVariant() {}
    pub fn EmptyRecordVariant() {}
    pub fn AttributedRecord() {}
    pub fn DeprecatedRecord() {}
    pub fn r#type() {}
}
#[doc(no_inline)] pub use values::*;
pub struct Unit;
pub struct Tuple(pub u8);
pub mod original { pub struct Unit; }
#[doc(no_inline)] pub use original::Unit as NamedUnit;
pub struct Record { pub value: u8 }
pub struct Combined { pub value: u8 }
pub enum E {
    UnitVariant, TupleVariant(u8), RecordVariant { value: u8 }, EmptyRecordVariant {},
    #[non_exhaustive] AttributedRecord { value: u8 },
    #[deprecated] DeprecatedRecord { value: u8 },
    #[non_exhaustive] r#type { value: u8 },
}
#[doc(no_inline)] pub use E::{UnitVariant, TupleVariant, RecordVariant, EmptyRecordVariant, AttributedRecord, DeprecatedRecord, r#type};
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("app/src/lib.rs"),
        "use alias::{Unit, Tuple, NamedUnit, Record, Combined, UnitVariant, TupleVariant, RecordVariant, EmptyRecordVariant, AttributedRecord, DeprecatedRecord, r#type};\nfn probe() { let _: Unit = Unit; let _: Tuple = Tuple(0); let _: NamedUnit = NamedUnit; Record(); Combined(0); RecordVariant(); EmptyRecordVariant(); AttributedRecord(); DeprecatedRecord(); r#type(); }",
    )
    .unwrap();
    let checked = Command::new("cargo")
        .args(["check", "--offline", "--locked", "--package", "app"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");
    let report = success(query(
        dir.path(),
        "use alias::{Unit, Tuple, NamedUnit, UnitVariant, TupleVariant};",
        &[],
    ));
    assert_eq!(paths(&report, "source: ").len(), 5, "{report}");
    assert!(report.contains("pub struct Unit"), "{report}");
    assert!(report.contains("pub struct Tuple"), "{report}");
    assert!(report.contains("pub enum E"), "{report}");
    for name in [
        "Record",
        "Combined",
        "RecordVariant",
        "EmptyRecordVariant",
        "AttributedRecord",
        "DeprecatedRecord",
        "r#type",
    ] {
        let report = success(query(dir.path(), &format!("use alias::{name};"), &[]));
        assert_eq!(paths(&report, "source: ").len(), 2, "{name}: {report}");
        assert!(
            report.contains("pub fn") || report.contains("pub struct Combined(pub u8)"),
            "{name}: {report}"
        );
    }
}

#[test]
fn tuple_constructor_shadowing_respects_the_importing_scope() {
    let dir = project();
    let root = dir.path();
    for inline in ["", "#[doc(no_inline)]"] {
        for (fields, accessible) in [
            ("u8", false),
            ("pub u8", true),
            ("pub(crate) u8", true),
            ("pub(super) u8", true),
            ("pub(in crate::types) u8", false),
        ] {
            fs::write(
                root.join("api/src/lib.rs"),
                format!(
                    "pub mod values {{ pub fn Item() {{}} }}\n\
                     pub mod types {{\n\
                         pub struct Item({fields});\n\
                         pub mod child {{ pub use super::Item; #[doc(no_inline)] pub use crate::values::*; pub fn construct() {{ let _: Item = Item(0); }} }}\n\
                         #[doc(no_inline)] pub use crate::values::*;\n\
                     }}\n\
                     {inline} pub use types::Item;\n\
                     #[doc(no_inline)] pub use values::*;\n{}",
                    if accessible { "pub fn construct() { let _: Item = Item(0); }" } else { "" },
                ),
            )
            .unwrap();
            fs::write(
                root.join("app/src/lib.rs"),
                if accessible {
                    "use alias::Item; pub fn probe(_: Item) {}"
                } else {
                    "use alias::Item; pub fn probe(_: Item) { Item(); }"
                },
            )
            .unwrap();
            success(
                Command::new("cargo")
                    .args(["check", "--offline", "--locked", "--package", "app"])
                    .current_dir(root)
                    .output()
                    .unwrap(),
            );
            let report = success(query(root, "use alias::Item;", &[]));
            if accessible {
                assert_eq!(
                    paths(&report, "source: ").len(),
                    1,
                    "{fields}/{inline}: {report}"
                );
                assert!(
                    report.contains("pub struct Item"),
                    "{fields}/{inline}: {report}"
                );
                assert!(
                    !report.contains("pub fn Item()"),
                    "{fields}/{inline}: {report}"
                );
            } else {
                assert_eq!(
                    paths(&report, "source: ").len(),
                    2,
                    "{fields}/{inline}: {report}"
                );
                assert!(
                    report.contains("pub struct Item"),
                    "{fields}/{inline}: {report}"
                );
                assert!(
                    report.contains("pub fn Item()"),
                    "{fields}/{inline}: {report}"
                );
            }
            for scope in ["types", "types::child"] {
                let report = success(query(root, &format!("use alias::{scope}::Item;"), &[]));
                assert!(
                    report.contains("pub struct Item"),
                    "{fields}/{scope}: {report}"
                );
            }
        }
    }
}

#[test]
fn variant_reexports_keep_their_identity_during_path_traversal() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub enum E { First, Other }
#[doc(no_inline)] pub use E::First as Alias;
#[doc(no_inline)] pub use E::First;
#[doc(no_inline)] pub use E as EnumAlias;
pub mod variants { #[doc(no_inline)] pub use super::E::*; }
#[doc(no_inline)] pub use variants::*;
pub mod one { #[doc(no_inline)] pub use super::E::First as Conflict; }
pub mod two { #[doc(no_inline)] pub use super::E::Other as Conflict; }
#[doc(no_inline)] pub use one::*;
#[doc(no_inline)] pub use two::*;
"#,
    )
    .unwrap();
    let valid = "use alias::{Alias, First, E::Other, EnumAlias::Other as Renamed};";
    fs::write(dir.path().join("app/src/lib.rs"), valid).unwrap();
    let check = || {
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(dir.path())
            .output()
            .unwrap()
    };
    let checked = check();
    assert!(checked.status.success(), "{checked:?}");
    let report = success(query(dir.path(), valid, &[]));
    assert!(report.contains("pub enum E"), "{report}");
    for name in ["Alias", "First", "variants::First"] {
        let import = format!("use alias::{name}::Other;");
        fs::write(dir.path().join("app/src/lib.rs"), &import).unwrap();
        let checked = check();
        assert!(!checked.status.success(), "{import}: {checked:?}");
        assert!(String::from_utf8_lossy(&checked.stderr).contains("E0432"));
        assert!(failure(query(dir.path(), &import, &[])).contains("has no rustdoc HTML page"));
    }
    assert!(failure(query(dir.path(), "use alias::Conflict;", &[])).contains("ambiguous"));
    if Command::new("rustup")
        .args(["run", "1.90.0", "rustdoc", "-V"])
        .output()
        .is_ok_and(|output| output.status.success())
    {
        let legacy = |import: &str| {
            query_command(dir.path(), import, &[])
                .env("RUSTUP_TOOLCHAIN", "1.90.0")
                .output()
                .unwrap()
        };
        success(legacy(valid));
        for name in ["First", "Alias"] {
            let error = failure(legacy(&format!("alias::{name}::Other")));
            assert!(error.contains("has no rustdoc HTML page"), "{error}");
        }
    }
}

#[test]
fn non_inlined_reexports_participate_in_namespace_and_ambiguity_checks() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod original { pub enum Mixed { Variant } }
#[doc(no_inline)] pub use original::Mixed;
#[macro_export] macro_rules! Mixed { () => { 1 }; }
#[doc(no_inline)] pub use Mixed as OnlyMacroAndType;
#[macro_export] macro_rules! make { () => { 1 }; }
#[doc(no_inline)] pub use make as OnlyMacro;
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("app/src/lib.rs"),
        "use alias::Mixed::{self, Variant};\nuse alias::OnlyMacroAndType::{self as Renamed};",
    )
    .unwrap();
    let checked = Command::new("cargo")
        .args(["check", "--offline", "--locked", "--package", "app"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");
    for name in ["Mixed", "OnlyMacroAndType"] {
        let both = success(query(dir.path(), &format!("use alias::{name};"), &[]));
        assert_eq!(paths(&both, "source: ").len(), 2, "{name}: {both}");
        assert!(both.contains("pub enum Mixed"), "{name}: {both}");
        assert!(both.contains("macro_rules! Mixed"), "{name}: {both}");
        let report = success(query(
            dir.path(),
            &format!("use alias::{name}::{{self}};"),
            &[],
        ));
        assert_eq!(paths(&report, "source: ").len(), 1, "{name}: {report}");
        assert!(report.contains("pub enum Mixed"));
    }
    assert!(success(query(dir.path(), "use alias::OnlyMacro;", &[])).contains("macro_rules! make"));
    assert!(failure(query(dir.path(), "use alias::OnlyMacro::{self};", &[])).contains("not found"));
}

#[test]
fn self_imports_require_module_enum_or_trait_parents() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod module {}
pub enum Enum { Variant }
pub trait Trait {}
pub struct Item;
pub union Bits { pub value: u8 }
pub type Alias = Item;
pub mod globbed { pub mod Item {} }
#[doc(no_inline)] pub use globbed::*;
#[doc(no_inline)] pub use module as ModuleAlias;
#[doc(no_inline)] pub use Enum as EnumAlias;
#[doc(no_inline)] pub use Trait as TraitAlias;
#[doc(no_inline)] pub use Item as ItemAlias;
#[doc(no_inline)] pub use Bits as BitsAlias;
#[doc(no_inline)] pub use Alias as TypeAlias;
#[doc(no_inline)] pub use Enum::Variant as VariantAlias;
#[doc(no_inline)] pub use Enum::*;
"#,
    )
    .unwrap();
    let valid = "use alias::{module::{self}, Enum::self as Renamed, Trait::{self}, ModuleAlias::{self}, EnumAlias::{self}, TraitAlias::{self}};";
    fs::write(dir.path().join("app/src/lib.rs"), valid).unwrap();
    let check = || {
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(dir.path())
            .output()
            .unwrap()
    };
    let checked = check();
    assert!(checked.status.success(), "{checked:?}");
    let report = success(query(dir.path(), valid, &[]));
    for text in ["# Module module", "pub enum Enum", "pub trait Trait"] {
        assert!(report.contains(text), "missing {text}: {report}");
    }
    for name in [
        "Item",
        "Bits",
        "Alias",
        "ItemAlias",
        "BitsAlias",
        "TypeAlias",
        "Enum::Variant",
        "Variant",
        "VariantAlias",
    ] {
        let import = format!("use alias::{name}::{{self}};");
        fs::write(dir.path().join("app/src/lib.rs"), &import).unwrap();
        let checked = check();
        assert!(!checked.status.success(), "{import}: {checked:?}");
        assert!(String::from_utf8_lossy(&checked.stderr).contains("E0432"));
        assert!(failure(query(dir.path(), &import, &[])).contains("self import parent"));
    }
    assert!(
        success(query(
            dir.path(),
            "use alias::{Item, Bits, Alias, Enum::Variant};",
            &[],
        ))
        .contains("pub struct Item")
    );
}

#[test]
fn markdown_redirects_link_to_the_canonical_markdown_page() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        "mod imp { pub struct Item; } pub use imp::Item;",
    )
    .unwrap();
    let report = success(query(root, "use alias::Item;", &["--all-markdown"]));
    let canonical = paths(&report, "markdown: ").remove(0);
    let redirect = canonical.with_file_name("imp").join("struct.Item.md");
    let content = fs::read_to_string(&redirect).unwrap();
    let link = content
        .split_once("](<")
        .unwrap()
        .1
        .strip_suffix(">)\n")
        .unwrap();
    let destination = redirect
        .parent()
        .unwrap()
        .join(link)
        .canonicalize()
        .unwrap();
    assert_eq!(destination, canonical);
    assert!(
        fs::read_to_string(destination)
            .unwrap()
            .contains("pub struct Item")
    );
}

#[test]
fn empty_cached_markdown_is_repaired_and_concurrent_queries_are_complete() {
    let dir = project();
    let mut first = query_command(dir.path(), "use alias::Record;", &[]);
    let mut second = query_command(dir.path(), "use alias::Record;", &[]);
    let first = first
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let second = second
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let first = success(first.wait_with_output().unwrap());
    let second = success(second.wait_with_output().unwrap());
    assert!(first.contains("pub struct Record"));
    assert_eq!(first, second);
    let markdown = &paths(&first, "markdown: ")[0];
    fs::write(markdown, "").unwrap();
    let repaired = success(query(dir.path(), "use alias::Record;", &[]));
    assert!(repaired.contains("pub struct Record"));
    assert!(!fs::read_to_string(markdown).unwrap().is_empty());
}

#[test]
fn boolean_dependency_predicates_match_cargo() {
    let dir = project();
    let root = dir.path();
    fs::write(root.join("app/src/lib.rs"), "pub use alias::Record;").unwrap();
    for (predicate, active) in [
        ("true", true),
        ("false", false),
        ("any(true, r#match)", true),
        ("all(true, r#match)", false),
        ("all(not(false), any(false, true))", true),
        ("any(not(true), all(true, false))", false),
    ] {
        fs::write(root.join("app/Cargo.toml"), format!(
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n\
             [target.'cfg({predicate})'.dependencies]\nalias = {{ package = 'api', path = '../api' }}\n",
        )).unwrap();
        success(
            Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(checked.status.success(), active, "{predicate}: {checked:?}");
        let output = query(root, "use alias::Record;", &[]);
        if active {
            let report = success(output);
            assert!(
                report.contains("pub struct Record"),
                "{predicate}: {report}"
            );
        } else {
            let error = failure(output);
            assert!(
                error.contains("not a direct dependency"),
                "{predicate}: {error}"
            );
        }
    }
}

#[test]
fn inactive_platform_dependencies_and_coalesced_contexts_are_filtered() {
    let dir = project();
    let root = dir.path();
    member(
        root,
        "windows-api",
        "[package]\nname = \"windows-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct WindowsOnly;",
    );
    let manifest = root.join("app/Cargo.toml");
    let additions = r#"
[target.'cfg(windows)'.dependencies]
windows_api = { package = "windows-api", path = "../windows-api" }
alias = { package = "api", path = "../api", default-features = false }
[target.'cfg(windows)'.dev-dependencies]
alias = { package = "api", path = "../api", default-features = false }
[target.'cfg(windows)'.build-dependencies]
windows_api = { package = "windows-api", path = "../windows-api" }
build_api = { package = "build-api", path = "../build-api", default-features = false, features = ["enabled"] }
"#;
    fs::write(
        &manifest,
        fs::read_to_string(&manifest).unwrap() + additions,
    )
    .unwrap();
    let locked = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(locked.status.success());
    let version = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    // The fixture's inactive predicate must be opposite the compiler host.
    if cfg!(windows) {
        fs::write(
            &manifest,
            fs::read_to_string(&manifest)
                .unwrap()
                .replace("cfg(windows)", "cfg(unix)"),
        )
        .unwrap();
    }
    for flags in [vec![], vec!["--target", host], vec!["--include-dev"]] {
        assert!(
            failure(query(root, "use windows_api::WindowsOnly;", &flags))
                .contains("not a direct dependency")
        );
        let report = success(query(root, "use alias::Record;", &flags));
        assert!(report.contains("dependency: normal\n"), "{report}");
    }
    // A build dependency's predicate and documentation use the compiler host,
    // even when the selected consumer target has the opposite OS.
    let other_target = if cfg!(windows) {
        "x86_64-unknown-linux-gnu"
    } else {
        "x86_64-pc-windows-gnu"
    };
    let flags = ["--target", other_target, "--include-build"];
    let report = success(query(root, "use build_api::Enabled;", &flags));
    assert!(report.contains("dependency: build\n"), "{report}");
    assert!(report.contains("pub struct Enabled"));
    assert!(
        failure(query(
            root,
            "use windows_api::WindowsOnly;",
            &["--include-build"]
        ))
        .contains("not a direct dependency")
    );
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        format!("[build]\ntarget = \"{host}\"\n"),
    )
    .unwrap();
    assert!(
        failure(query(root, "use windows_api::WindowsOnly;", &[]))
            .contains("not a direct dependency")
    );
    let mut command = query_command(root, "use windows_api::WindowsOnly;", &[]);
    command.env("CARGO_BUILD_TARGET", host);
    assert!(failure(command.output().unwrap()).contains("not a direct dependency"));
}

#[test]
fn features_are_selected_per_package_platform_and_normal_build_dev_context() {
    let dir = project();
    let root = dir.path();
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2024"
[dependencies]
alias = { package = "api", path = "../api", default-features = false, features = ["normal"] }
[build-dependencies]
alias = { package = "api", path = "../api", default-features = false, features = ["build"] }
[dev-dependencies]
alias = { package = "api", path = "../api", default-features = false, features = ["dev"] }
[target.'cfg(target_os = "none")'.dependencies]
alias = { package = "api", path = "../api", default-features = false, features = ["inactive"] }
"#,
        "pub use alias::Normal;",
    );
    fs::write(
        root.join("app/build.rs"),
        "fn main() { let _ = alias::Build; }",
    )
    .unwrap();
    member(
        root,
        "api",
        r#"
[package]
name = "api"
version = "1.2.3"
edition = "2024"
[features]
normal = []
build = []
dev = []
unselected = []
inactive = []
"#,
        r#"
pub struct Record;
#[cfg(feature = "normal")] pub struct Normal;
#[cfg(feature = "build")] pub struct Build;
impl Record {
    #[cfg(feature = "normal")] pub fn normal() {}
    #[cfg(feature = "build")] pub fn build() {}
    #[cfg(feature = "dev")] pub fn dev() {}
    #[cfg(feature = "unselected")] pub fn unselected() {}
    #[cfg(feature = "inactive")] pub fn inactive() {}
}

"#,
    );
    let unselected = root.join("build-api/Cargo.toml");
    fs::write(
        &unselected,
        fs::read_to_string(&unselected).unwrap()
            + "\n[dependencies]\napi = { path = \"../api\", features = [\"unselected\"] }\n",
    )
    .unwrap();
    let checked = Command::new("cargo")
        .args(["check", "--offline", "--package", "app"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let version = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    for target_flags in [vec![], vec!["--target", host]] {
        for include_dev in [false, true] {
            let mut flags = target_flags.clone();
            flags.push("--include-build");
            if include_dev {
                flags.push("--include-dev");
            }
            let report = success(query(root, "use alias::Record;", &flags));
            let pages = paths(&report, "markdown: ");
            assert_eq!(pages.len(), 2);
            for (page, build) in pages.iter().zip([false, true]) {
                let content = fs::read_to_string(page).unwrap();
                for (feature, enabled) in [
                    ("normal", !build),
                    ("build", build),
                    ("dev", !build && include_dev),
                    ("unselected", false),
                    ("inactive", false),
                ] {
                    assert_eq!(
                        content.contains(&format!("fn {feature}(")),
                        enabled,
                        "{feature}: {content}"
                    );
                }
            }
        }
    }
}

#[test]
fn isolated_docs_preserve_unified_transitive_features_and_resolver_policy() {
    for resolver in ["1", "2", "3"] {
        let dir = project();
        let root = dir.path();
        fs::write(root.join("Cargo.toml"), format!(
            "[workspace]\nmembers = [\"app\"]\nexclude = [\"api\", \"inner\"]\nresolver = \"{resolver}\"\n"
        )).unwrap();
        member(
            root,
            "app",
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2024"
[dependencies]
alias = { package = "api", path = "../api" }
inner = { path = "../inner" }
[features]
default = ["inner/extra"]
[build-dependencies]
inner = { path = "../inner", features = ["host"] }
"#,
            "pub use alias::{Kind::Extra as Variant, Extra};",
        );
        member(
            root,
            "api",
            r#"
[package]
name = "api"
version = "1.2.3"
edition = "2024"
[dependencies]
inner = { path = "../inner" }
[build-dependencies]
inner = { path = "../inner" }
"#,
            "pub use inner::{Kind, Extra};",
        );
        fs::write(
            root.join("api/build.rs"),
            "fn main() { let _ = inner::Host; }",
        )
        .unwrap();
        member(
            root,
            "inner",
            r#"
[package]
name = "inner"
version = "0.1.0"
edition = "2024"
[features]
extra = []
host = []
"#,
            r#"
pub enum Kind {
    Base,
    #[cfg(feature = "extra")] Extra,
    #[cfg(feature = "host")] Host,
}
#[cfg(feature = "extra")] pub struct Extra;
#[cfg(feature = "host")] pub struct Host;
"#,
        );
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            checked.status.success(),
            "{}",
            String::from_utf8_lossy(&checked.stderr)
        );
        let report = success(query(root, "use alias::{Kind, Kind::Extra, Extra};", &[]));
        assert!(report.contains("pub struct Extra"), "{report}");
        let pages = paths(&report, "markdown: ");
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0], pages[1]);
        let content = fs::read_to_string(&pages[0]).unwrap();
        assert!(content.contains("Extra"), "{content}");
        assert_eq!(content.contains("Host"), resolver == "1", "{content}");
        let generation = pages[0]
            .ancestors()
            .find(|path| path.join("Cargo.toml").is_file())
            .unwrap();
        let manifest = fs::read_to_string(generation.join("Cargo.toml"))
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        assert_eq!(manifest["workspace"]["resolver"].as_str(), Some(resolver));
    }
}

#[test]
fn git_siblings_keep_resolved_sources_revisions_and_unified_features() {
    let dir = TempDir::new().unwrap();
    let repository = dir.path().join("repository");
    fs::create_dir(&repository).unwrap();
    fs::write(
        repository.join("Cargo.toml"),
        "[workspace]\nmembers = [\"api\", \"inner\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &repository,
        "api",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ninner = { path = \"../inner\" }\n",
        "pub use inner::{Kind, Extra};",
    );
    member(
        &repository,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n",
        "pub enum Kind { Base, #[cfg(feature = \"extra\")] Extra }\n#[cfg(feature = \"extra\")] pub struct Extra;",
    );
    for args in [
        vec!["init", "--initial-branch", "fixture"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Excra Test",
            "-c",
            "user.email=excra@example.invalid",
            "commit",
            "-m",
            "fixture",
        ],
        vec!["tag", "fixture"],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(&repository)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
    }
    let revision = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repository)
        .output()
        .unwrap();
    let revision = String::from_utf8(revision.stdout)
        .unwrap()
        .trim()
        .to_string();
    let url = url::Url::from_directory_path(&repository).unwrap();
    let cargo_home = dir.path().join("cargo-home");
    for (index, reference) in [
        String::new(),
        ", branch = \"fixture\"".into(),
        ", tag = \"fixture\"".into(),
        format!(", rev = \"{revision}\""),
    ]
    .into_iter()
    .enumerate()
    {
        let root = dir.path().join(format!("consumer-{index}"));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
        )
        .unwrap();
        member(
            &root,
            "app",
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\napi = {{ git = \"{url}\"{reference} }}\ninner = {{ git = \"{url}\"{reference}, features = [\"extra\"] }}\n"
            ),
            "pub use api::{Kind::Extra as Variant, Extra};",
        );
        let checked = Command::new("cargo")
            .args(["check", "--package", "app"])
            .current_dir(&root)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_NET_OFFLINE", "false")
            .output()
            .unwrap();
        assert!(checked.status.success(), "{:?}", checked);
        let lock = fs::read(root.join("Cargo.lock")).unwrap();
        let mut command = query_command(&root, "use api::{Kind, Kind::Extra, Extra};", &[]);
        command.env("CARGO_HOME", &cargo_home);
        let report = success(command.output().unwrap());
        assert!(report.contains("pub struct Extra"), "{report}");
        assert!(report.contains("Extra"), "{report}");
        let pages = paths(&report, "markdown: ");
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0], pages[1]);
        let generation = pages[0]
            .ancestors()
            .find(|path| path.join("Cargo.toml").is_file())
            .unwrap();
        let metadata = Command::new("cargo")
            .args([
                "metadata",
                "--offline",
                "--locked",
                "--format-version",
                "1",
                "--manifest-path",
            ])
            .arg(generation.join("Cargo.toml"))
            .current_dir(&root)
            .env("CARGO_HOME", &cargo_home)
            .output()
            .unwrap();
        assert!(metadata.status.success(), "{:?}", metadata);
        let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
        for name in ["api", "inner"] {
            let packages = metadata["packages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|package| package["name"] == name)
                .collect::<Vec<_>>();
            assert_eq!(packages.len(), 1, "{metadata}");
            let source = packages[0]["source"].as_str().unwrap();
            assert!(source.starts_with("git+"), "{source}");
            assert!(source.ends_with(&format!("#{revision}")), "{source}");
        }
        assert_eq!(fs::read(root.join("Cargo.lock")).unwrap(), lock);
    }
}

#[test]
fn mixed_proc_macro_packages_select_binary_or_library_dependencies() {
    let dir = project();
    let root = dir.path();
    let version = success(Command::new("rustc").arg("-vV").output().unwrap());
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let android = "aarch64-linux-android";
    let libdir = success(
        Command::new("rustc")
            .args(["--target", android, "--print", "target-libdir"])
            .output()
            .unwrap(),
    );
    let android_available = Path::new(libdir.trim()).is_dir() && host != android;
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2024"
[lib]
proc-macro = true
[dependencies]
alias = { package = "api", path = "../api", optional = true }
inner = { path = "../inner", optional = true }
[features]
default = ["dep:alias"]
"#,
        "const _: Option<alias::Host> = None;",
    );
    fs::write(
        root.join("app/src/main.rs"),
        "fn main() { let _: Option<alias::Target> = None; }",
    )
    .unwrap();
    member(
        root,
        "inner",
        r#"
[package]
name = "inner"
version = "0.1.0"
edition = "2024"
[features]
forwarded = []
"#,
        // RUSTFLAGS apply to rustc, not rustdoc. Compile the context marker
        // in a dependency and re-export it from the documented crate.
        r#"
#![allow(unexpected_cfgs)]
pub const FORWARDED: bool = cfg!(feature = "forwarded");
#[cfg(any(target_os = "android", binary_context))]
pub struct Target;
#[cfg(not(any(target_os = "android", binary_context)))]
pub struct Host;
"#,
    );
    let api = root.join("api/Cargo.toml");
    fs::write(
        &api,
        fs::read_to_string(&api).unwrap()
            + "\n[build-dependencies]\ninner = { path = '../inner' }\n",
    )
    .unwrap();
    fs::write(
        root.join("api/build.rs"),
        r#"fn main() { if inner::FORWARDED { println!("cargo:rustc-cfg=forwarded"); } }"#,
    )
    .unwrap();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
#![allow(unexpected_cfgs)]
#[doc(inline)] pub use inner::*;
#[cfg(forwarded)] pub struct Forwarded;
#[cfg(not(forwarded))] pub struct Disabled;
"#,
    )
    .unwrap();
    for target in std::iter::once(host).chain(android_available.then_some(android)) {
        let cargo_flags = [
            "--offline",
            "--package",
            "app",
            "--target",
            target,
            "--features",
            "inner/forwarded",
        ];
        for consumer in [["--bin", "app"].as_slice(), ["--lib"].as_slice()] {
            success(
                Command::new("cargo")
                    .arg("check")
                    .args(cargo_flags)
                    .args(consumer)
                    .current_dir(root)
                    .env("RUSTFLAGS", "--cfg binary_context")
                    .output()
                    .unwrap(),
            );
        }
        let lookup = |item: &str, flags: &[&str]| {
            query_command(
                root,
                item,
                &["--target", target, "--features", "inner/forwarded"],
            )
            .args(flags)
            .env("RUSTFLAGS", "--cfg binary_context")
            .output()
            .unwrap()
        };
        assert!(failure(lookup("alias::Target", &[])).contains("--consumer"));
        for (consumer, present, absent) in [("bin", "Target", "Host"), ("lib", "Host", "Target")] {
            let flags = ["--consumer", consumer];
            let report = success(lookup(&format!("alias::{present}"), &flags));
            assert!(
                report.contains(&format!("pub struct {present}")),
                "{report}"
            );
            assert!(failure(lookup(&format!("alias::{absent}"), &flags)).contains(absent));
        }
    }
    for (features, expected) in [
        ("inner?/forwarded", "Disabled"),
        ("inner,inner?/forwarded", "Forwarded"),
        ("inner/forwarded", "Forwarded"),
    ] {
        let flags = ["--consumer", "bin", "--features", features];
        let report = success(query(root, &format!("alias::{expected}"), &flags));
        assert!(report.contains(&format!("pub struct {expected}")));
    }
}

#[test]
fn proc_macro_consumers_query_ordinary_dependencies_in_the_host_context() {
    let dir = project();
    let root = dir.path();
    let (active, inactive) = if cfg!(windows) {
        ("windows", "unix")
    } else {
        ("unix", "windows")
    };
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nalias = { package = \"api\", path = \"../api\", features = [\"target\"] }\nmacros = { path = \"../macros\" }\n",
        "pub use alias::Record;",
    );
    member(
        root,
        "macros",
        &format!(
            "[package]\nname = \"macros\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n[dependencies]\nalias = {{ package = \"api\", path = \"../api\", features = [\"host\"] }}\n[target.'cfg({active})'.dependencies]\nhost_api = {{ package = \"build-api\", path = \"../build-api\", features = [\"enabled\"] }}\n[target.'cfg({inactive})'.dependencies]\nopposite_api = {{ package = \"dev-api\", path = \"../dev-api\", features = [\"enabled\"] }}\n"
        ),
        "use host_api::Enabled;",
    );
    member(
        root,
        "api",
        "[package]\nname = \"api\"\nversion = \"1.2.3\"\nedition = \"2024\"\n[features]\nhost = []\ntarget = []\n",
        "pub struct Record;\nimpl Record {\n#[cfg(feature = \"host\")] pub fn host_only() {}\n#[cfg(feature = \"target\")] pub fn target_only() {}\n}",
    );
    let checked = Command::new("cargo")
        .args(["check", "--offline", "--package", "app"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(checked.status.success(), "{:?}", checked);
    let report = success(
        query_command(root, "use alias::Record;", &[])
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .output()
            .unwrap(),
    );
    assert!(report.contains("fn target_only("), "{report}");
    assert!(!report.contains("fn host_only("), "{report}");
    let version = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let other_target = if cfg!(windows) {
        "x86_64-unknown-linux-gnu"
    } else {
        "x86_64-pc-windows-gnu"
    };
    for flags in [
        vec![],
        vec!["--target", host],
        vec!["--target", other_target],
    ] {
        let checked = Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "macros"])
            .args(&flags)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(checked.status.success(), "{:?}", checked);
        let tree = Command::new("cargo")
            .args(["tree", "--offline", "--locked", "--package", "macros"])
            .args(&flags)
            .current_dir(root)
            .output()
            .unwrap();
        let tree = success(tree);
        assert!(tree.contains("build-api"), "{tree}");
        assert!(!tree.contains("dev-api"), "{tree}");
        let query_macros = |import| {
            Command::new(env!("CARGO_BIN_EXE_excra"))
                .args([import, "--root"])
                .arg(root)
                .args(["--package", "macros"])
                .args(&flags)
                .env("CARGO_NET_OFFLINE", "true")
                .output()
                .unwrap()
        };
        let report = success(query_macros("use alias::Record;"));
        assert!(report.contains("dependency: normal\n"), "{report}");
        assert!(report.contains("fn host_only("), "{report}");
        assert!(!report.contains("fn target_only("), "{report}");
        let report = success(query_macros("use host_api::Enabled;"));
        assert!(
            report.contains(&format!("dependency: normal (cfg({active}))\n")),
            "{report}"
        );
        assert!(report.contains("pub struct Enabled"), "{report}");
        assert!(
            failure(query_macros("use opposite_api::Enabled;")).contains("not a direct dependency")
        );
    }
}

#[test]
fn proc_macro_dev_dependencies_keep_target_units_separate_from_normal_units() {
    let dir = project();
    let root = dir.path();
    let version = Command::new("rustc").arg("-vV").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    member(
        root,
        "api",
        "[package]\nname = \"api\"\nversion = \"1.2.3\"\nedition = \"2024\"\n[dependencies]\ninner = { path = \"../inner\" }\n[features]\nhost = [\"inner/host\"]\ndev = [\"inner/dev\"]\n",
        "#[doc(inline)] pub use inner::Item;",
    );
    member(
        root,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nhost = []\ndev = []\n",
        "#![allow(unexpected_cfgs)]\npub struct Item;\nimpl Item {\n#[cfg(target_unit)] pub fn target_only() {}\n#[cfg(feature = \"host\")] pub fn host_feature() {}\n#[cfg(feature = \"dev\")] pub fn dev_feature() {}\n}",
    );
    fs::create_dir_all(root.join("app/tests")).unwrap();
    fs::write(
        root.join("app/tests/target.rs"),
        "#[test] fn target() { alias::Item::target_only(); }",
    )
    .unwrap();
    for normal in [false, true] {
        let normal_dependency = if normal {
            "[dependencies]\nalias = { package = \"api\", path = \"../api\", features = [\"host\"] }\n"
        } else {
            ""
        };
        member(
            root,
            "app",
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n{normal_dependency}[target.'{host}'.dev-dependencies]\nalias = {{ package = \"api\", path = \"../api\", features = [\"dev\"] }}\n"
            ),
            "",
        );
        success(
            Command::new("cargo")
                .args([
                    "check",
                    "--offline",
                    "--package",
                    "app",
                    "--tests",
                    "--target",
                    host,
                ])
                .env("RUSTFLAGS", "--cfg target_unit")
                .current_dir(root)
                .output()
                .unwrap(),
        );
        let report = success(
            query_command(
                root,
                "use alias::Item;",
                &["--include-dev", "--target", host],
            )
            .env("RUSTFLAGS", "--cfg target_unit")
            .output()
            .unwrap(),
        );
        let reports = report.split("crate: api\n").skip(1).collect::<Vec<_>>();
        assert_eq!(reports.len(), if normal { 2 } else { 1 }, "{report}");
        let dev = reports
            .iter()
            .find(|text| text.contains("dependency: dev ("))
            .unwrap();
        assert!(dev.contains("fn target_only("), "{report}");
        assert!(dev.contains("fn dev_feature("), "{report}");
        assert_eq!(dev.contains("fn host_feature("), normal, "{report}");
        if normal {
            let normal = reports
                .iter()
                .find(|text| text.contains("dependency: normal\n"))
                .unwrap();
            assert!(normal.contains("fn host_feature("), "{report}");
            assert!(!normal.contains("fn target_only("), "{report}");
            assert!(normal.contains("fn dev_feature("), "{report}");
        }
    }
}

#[test]
fn project_toolchain_changes_preserve_previous_reports() {
    let version = |toolchain| {
        Command::new("rustup")
            .args(["run", toolchain, "rustc", "--version"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| output.stdout)
    };
    let (Some(old), Some(stable)) = (version("1.95.0"), version("stable")) else {
        return;
    };
    if old == stable {
        return;
    }
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/build.rs"),
        r#"
fn main() {
    let rustc = std::env::var_os("RUSTC").unwrap();
    let version = std::process::Command::new(rustc).arg("--version").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    println!("cargo::rustc-check-cfg=cfg(old_toolchain)");
    if version.starts_with("rustc 1.95.0 ") {
        println!("cargo::rustc-cfg=old_toolchain");
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
#[cfg(old_toolchain)] pub struct Old;
#[cfg(not(old_toolchain))] pub struct New;
"#,
    )
    .unwrap();
    let lookup = |toolchain: &str, item: &str| {
        fs::write(
            root.join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel = '{toolchain}'\n"),
        )
        .unwrap();
        success(
            query_command(root, item, &[])
                .env_remove("RUSTUP_TOOLCHAIN")
                .output()
                .unwrap(),
        )
    };
    let first = lookup("1.95.0", "alias::Old");
    let saved = ["source: ", "markdown: "].map(|field| {
        let path = paths(&first, field).remove(0);
        let bytes = fs::read(&path).unwrap();
        (path, bytes)
    });
    let second = lookup("stable", "alias::New");
    assert!(first.contains("pub struct Old"));
    assert!(second.contains("pub struct New"));
    for ((path, expected), field) in saved.into_iter().zip(["source: ", "markdown: "]) {
        assert_ne!(path, paths(&second, field)[0]);
        assert_eq!(fs::read(path).unwrap(), expected);
    }
}

#[test]
fn editing_rustdoc_response_files_selects_new_cached_docs() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        "#![allow(unexpected_cfgs)]\n#[cfg(choice_a)] pub struct First;\n#[cfg(choice_b)] pub struct Second;",
    )
    .unwrap();
    let flags = root.join("api/doc-flags");
    for argument in [format!("@{}", flags.display()), "@doc-flags".into()] {
        let lookup = |item: &str| {
            query_command(root, item, &[])
                .env("RUSTDOCFLAGS", &argument)
                .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
                .output()
                .unwrap()
        };
        fs::write(&flags, "--cfg\nchoice_a\n").unwrap();
        let first = success(lookup("alias::First"));
        fs::write(&flags, "--cfg\nchoice_b\n").unwrap();
        let second = success(lookup("alias::Second"));
        assert!(failure(lookup("alias::First")).contains("First"));
        assert!(first.contains("pub struct First"));
        assert!(second.contains("pub struct Second"));
        assert_ne!(paths(&first, "source: "), paths(&second, "source: "));
    }
}

#[test]
fn target_rustdoc_flags_preserve_previous_report_files() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        "#[cfg(first)] pub fn item(_: u8) {}\n#[cfg(not(first))] pub fn item(_: u16) {}",
    )
    .unwrap();
    let version = success(Command::new("rustc").arg("-vV").output().unwrap());
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let flags = format!(
        "CARGO_TARGET_{}_RUSTDOCFLAGS",
        host.replace('-', "_").to_ascii_uppercase()
    );
    let run = |enabled| {
        let mut command = query_command(root, "use alias::item;", &["--target", host]);
        command
            .env_remove("RUSTDOCFLAGS")
            .env_remove("CARGO_ENCODED_RUSTDOCFLAGS");
        if enabled {
            command.env(&flags, "--cfg first");
        } else {
            command.env_remove(&flags);
        }
        success(command.output().unwrap())
    };
    let first = run(true);
    assert!(first.contains("pub fn item(_: u8)"), "{first}");
    let originals = ["source: ", "markdown: "].map(|label| {
        let path = paths(&first, label).remove(0);
        let bytes = fs::read(&path).unwrap();
        (label, path, bytes)
    });
    let second = run(false);
    assert!(second.contains("pub fn item(_: u16)"), "{second}");
    for (label, path, bytes) in originals {
        let new_path = paths(&second, label).remove(0);
        assert_ne!(path, new_path);
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_ne!(fs::read(new_path).unwrap(), bytes);
    }
}

#[test]
fn concurrent_rustdoc_flag_selections_have_separate_consistent_caches() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        "#[cfg(first)] pub fn item(_: u8) {}\n#[cfg(not(first))] pub fn item(_: u16) {}",
    )
    .unwrap();
    let import = "use alias::{item as First, item as Second};";
    let mut first = query_command(dir.path(), import, &[]);
    first
        .env("RUSTDOCFLAGS", "--cfg first")
        .env_remove("CARGO_ENCODED_RUSTDOCFLAGS");
    let mut second = query_command(dir.path(), import, &[]);
    second
        .env_remove("RUSTDOCFLAGS")
        .env_remove("CARGO_ENCODED_RUSTDOCFLAGS");
    let first = first
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let second = second
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let first = success(first.wait_with_output().unwrap());
    let second = success(second.wait_with_output().unwrap());
    for (report, signature) in [
        (&first, "pub fn item(_: u8)"),
        (&second, "pub fn item(_: u16)"),
    ] {
        assert_eq!(report.matches(signature).count(), 2, "{report}");
    }
    let first_pages = paths(&first, "markdown: ");
    let second_pages = paths(&second, "markdown: ");
    assert_eq!(first_pages[0], first_pages[1]);
    assert_eq!(second_pages[0], second_pages[1]);
    assert_ne!(first_pages[0], second_pages[0]);
}

#[test]
fn explicit_bindings_shadow_inlined_glob_pages() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod a { pub struct Key(pub u8); }
pub mod b { pub struct Key(pub u32); }
pub mod hidden { #[doc(inline)] pub use crate::a::*; #[doc(hidden)] pub use crate::b::Key; }
pub mod imported { #[doc(inline)] pub use crate::a::*; use crate::b::Key; }
pub mod local { #[doc(inline)] pub use crate::a::*; struct Key; }
pub mod visible { #[doc(inline)] pub use crate::a::*; pub use crate::b::Key; }
pub mod inline { #[doc(inline)] pub use crate::a::*; #[doc(inline)] pub use crate::b::Key; }
"#,
    )
    .unwrap();
    for scope in ["hidden", "imported", "local"] {
        let error = failure(query(dir.path(), &format!("alias::{scope}::Key"), &[]));
        assert!(error.contains("no available rustdoc HTML page"), "{error}");
    }
    let report = success(query(
        dir.path(),
        "alias::{visible::Key, inline::Key as Other}",
        &[],
    ));
    assert_eq!(
        report.matches("pub struct Key(pub u32)").count(),
        2,
        "{report}"
    );
}

#[test]
fn inlined_globs_require_one_definition_across_all_rows() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod a { pub struct Key(pub u8); }
pub mod b { pub struct Key(pub u32); }
mod private { pub struct Key(pub u64); }
pub mod both { #[doc(inline)] pub use crate::a::*; #[doc(inline)] pub use crate::b::*; }
pub mod mixed { #[doc(inline)] pub use crate::a::*; pub use crate::b::*; }
pub mod auto { pub use crate::b::*; pub use crate::private::*; }
pub mod same { pub use crate::a::Key; }
pub mod shared { #[doc(inline)] pub use crate::a::*; pub use crate::same::*; }
"#,
    )
    .unwrap();
    for scope in ["both", "mixed", "auto"] {
        let error = failure(query(dir.path(), &format!("alias::{scope}::Key"), &[]));
        assert!(error.contains("ambiguous"), "{scope}: {error}");
    }
    let report = success(query(dir.path(), "alias::shared::Key", &[]));
    assert!(report.contains("pub struct Key(pub u8)"), "{report}");
}

#[test]
fn rust_2018_default_resolver_uses_manifest_scoped_features() {
    let dir = project();
    let app = dir.path().join("app");
    let manifest = app.join("Cargo.toml");
    // Make the consumer its own workspace, with the edition's implicit resolver.
    let contents = fs::read_to_string(&manifest)
        .unwrap()
        .replace("2024", "2018");
    fs::write(manifest, format!("{contents}\n[workspace]\n")).unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&app)
            .output()
            .unwrap(),
    );
    for (flags, name) in [
        (&[][..], "baseline"),
        (
            &["--no-default-features", "--features", "extra"][..],
            "Extra",
        ),
        (&["--all-features"][..], "Extra"),
    ] {
        let report = success(query(&app, &format!("alias::{name}"), flags));
        assert!(
            report.contains(&format!("pub fn {name}"))
                || report.contains(&format!("pub struct {name}"))
        );
    }
    assert!(
        failure(query(&app, "alias::baseline", &["--no-default-features"])).contains("not found")
    );
}

#[test]
fn rustc_response_changes_rebuild_inlined_dependencies() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("inner/src/lib.rs"),
        r#"
#![allow(unexpected_cfgs)]
#[cfg(blue)] pub struct Key(pub u8);
#[cfg(not(blue))] pub struct Key(pub u64);
"#,
    )
    .unwrap();
    fs::write(root.join("api/src/lib.rs"), "pub use inner::Key;").unwrap();
    let flags = root.join("flags");
    let lookup = || {
        success(
            query_command(root, "alias::Key", &[])
                .env("RUSTFLAGS", format!("@{}", flags.display()))
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .output()
                .unwrap(),
        )
    };
    fs::write(&flags, "--cfg\nblue\n").unwrap();
    let first = lookup();
    assert!(first.contains("pub struct Key(pub u8)"));
    fs::write(&flags, "--cfg\nred\n").unwrap();
    let second = lookup();
    assert!(second.contains("pub struct Key(pub u64)"));
    assert_ne!(paths(&first, "source: "), paths(&second, "source: "));
    assert_eq!(paths(&second, "source: "), paths(&lookup(), "source: "));
}

#[test]
#[cfg(unix)]
fn editing_a_rustdoc_wrapper_on_path_preserves_both_reports() {
    use std::os::unix::fs::PermissionsExt;
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
#![allow(unexpected_cfgs)]
#[cfg(blue)] pub struct Key(pub u8);
#[cfg(red)] pub struct Key(pub u64);
"#,
    )
    .unwrap();
    let wrapper = root.join("doc-wrapper");
    let mut command = query_command(root, "alias::Key", &[]);
    command.env("RUSTDOC", "doc-wrapper").env(
        "PATH",
        std::env::join_paths(
            std::iter::once(root.to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap(),
    );
    let mut lookup = |color| {
        fs::write(
            &wrapper,
            format!("#!/bin/sh\nexec rustdoc --cfg {color} \"$@\"\n"),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let report = success(command.output().unwrap());
        paths(&report, "markdown: ").remove(0)
    };
    let first = lookup("blue");
    let second = lookup("red");
    assert!(
        fs::read_to_string(first)
            .unwrap()
            .contains("pub struct Key(pub u8)")
    );
    assert!(
        fs::read_to_string(second)
            .unwrap()
            .contains("pub struct Key(pub u64)")
    );
}

#[test]
fn grouped_self_reexports_leave_value_globs_visible() {
    let dir = project();
    fs::write(
        dir.path().join("api/src/lib.rs"),
        r#"
pub mod other { pub mod item { pub struct Inner; } pub fn item() {} }
pub mod more { pub fn unrelated() {} }
pub mod values { pub fn item() {} }
pub mod a { pub use crate::other::item::{self}; pub use crate::more::*; }
pub mod b { pub use crate::other::item::{self as renamed}; pub use crate::more::*; }
pub mod c { pub use crate::other::item::{self}; pub use crate::values::*; }
"#,
    )
    .unwrap();
    let report = success(query(
        dir.path(),
        "use alias::{a::item,b::renamed,c::item::Inner};",
        &[],
    ));
    let pages = paths(&report, "source: ");
    assert!(pages[0].ends_with("other/item/index.html"));
    assert_eq!(pages[0], pages[1]);
    assert!(pages[2].ends_with("other/item/struct.Inner.html"));
    let both = success(query(dir.path(), "alias::c::item", &[]));
    let both_pages = paths(&both, "source: ");
    assert_eq!(both_pages.len(), 2, "{both}");
    assert!(both_pages[0].ends_with("other/item/index.html"), "{both}");
    assert!(both_pages[1].ends_with("values/fn.item.html"), "{both}");
}

#[test]
fn disjoint_namespace_trait_and_derive_macro_return_both_pages() {
    let dir = project();
    let root = dir.path();
    member(
        root,
        "api-derive",
        r#"
[package]
name = "api-derive"
version = "0.1.0"
edition = "2024"
[lib]
proc-macro = true
"#,
        r#"
extern crate proc_macro;
use proc_macro::TokenStream;
/// Derive macro for `Zeroize`.
#[proc_macro_derive(Zeroize)]
pub fn derive_zeroize(_input: TokenStream) -> TokenStream {
    TokenStream::new()
}
"#,
    );
    fs::write(
        root.join("api/Cargo.toml"),
        r#"
[package]
name = "api"
version = "1.2.3"
edition = "2024"
[dependencies]
inner = { path = "../inner" }
api-derive = { path = "../api-derive" }
[features]
default = ["off"]
off = []
base = []
extra = []
"#,
    )
    .unwrap();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
/// Trait for scrubbing memory.
pub trait Zeroize {
    fn zeroize(&mut self);
}
pub use api_derive::Zeroize;
"#,
    )
    .unwrap();
    fs::write(
        root.join("app/src/lib.rs"),
        "use alias::Zeroize;\n#[derive(Zeroize)]\npub struct Secret;\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "--package", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let report = success(query(root, "use alias::Zeroize;", &[]));
    let found = paths(&report, "source: ");
    assert_eq!(found.len(), 2, "{report}");
    assert!(found[0].ends_with("trait.Zeroize.html"), "{report}");
    assert!(found[1].ends_with("derive.Zeroize.html"), "{report}");
    assert!(report.contains("Trait for scrubbing memory."), "{report}");
    assert!(report.contains("Derive macro for `Zeroize`."), "{report}");
    let trait_only = success(query(root, "use alias::Zeroize::{self};", &[]));
    let trait_pages = paths(&trait_only, "source: ");
    assert_eq!(trait_pages.len(), 1, "{trait_only}");
    assert!(
        trait_pages[0].ends_with("trait.Zeroize.html"),
        "{trait_only}"
    );
}

#[test]
fn unrelated_lockfile_changes_reuse_cached_documentation() {
    let dir = project();
    let root = dir.path();
    let first = query(root, "use alias::{Record, Kind::One, Kind::Two};", &[]);
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("Documenting api"),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_report = success(first);
    let first_pages = paths(&first_report, "source: ");
    assert_eq!(first_pages.len(), 3);
    assert_eq!(first_pages[1], first_pages[2]);

    // Bump an unrelated dev-only dependency version and refresh Cargo.lock.
    let dev_manifest = root.join("dev-api/Cargo.toml");
    fs::write(
        &dev_manifest,
        fs::read_to_string(&dev_manifest)
            .unwrap()
            .replace("version = \"0.1.0\"", "version = \"0.2.0\""),
    )
    .unwrap();
    let lock_refresh = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(lock_refresh.status.success());

    let second = query(root, "use alias::Record;", &[]);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(!stderr.contains("Documenting api"), "{stderr}");
    let second_report = success(second);
    assert_eq!(paths(&second_report, "source: ")[0], first_pages[0]);
}

#[test]
fn session_cache_reuses_resolution_and_invalidates_on_watched_changes() {
    let dir = project();
    let root = dir.path();
    let find_sessions = || {
        let mut sessions = fs::read_dir(root.join("target/excra"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("session-") && name.ends_with(".bin"))
            })
            .collect::<Vec<_>>();
        sessions.sort();
        sessions
    };

    let first = success(query(root, "use alias::Record;", &[]));
    assert!(first.contains("pub struct Record"), "{first}");
    let sessions = find_sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let session_file = sessions[0].clone();
    let saved_bytes = fs::read(&session_file).unwrap();
    assert!(saved_bytes.starts_with(b"EXCRASES1"));

    // Warm query reuses the exact session file without rewriting it.
    let second = success(query(root, "use alias::Worker;", &[]));
    assert!(second.contains("pub trait Worker"), "{second}");
    assert_eq!(find_sessions(), vec![session_file.clone()]);

    // Corrupting the session file gracefully falls back to Wave 1 and repairs it.
    fs::write(&session_file, b"CORRUPT").unwrap();
    let repaired = success(query(root, "use alias::Number;", &[]));
    assert!(repaired.contains("pub type Number"), "{repaired}");
    assert!(fs::read(&session_file).unwrap().starts_with(b"EXCRASES1"));

    // Editing an excluded path dependency's Cargo.toml invalidates the watched file list.
    let api_manifest = root.join("api/Cargo.toml");
    let updated_manifest = fs::read_to_string(&api_manifest)
        .unwrap()
        .replace("base = []", "base = [\"extra\"]");
    fs::write(&api_manifest, updated_manifest).unwrap();
    let after_dep_edit = success(query(root, "use alias::Extra;", &[]));
    assert!(
        after_dep_edit.contains("pub struct Extra"),
        "{after_dep_edit}"
    );

    // Adding a binary target in src/bin invalidates watched_dirs.
    fs::create_dir_all(root.join("app/src/bin")).unwrap();
    fs::write(root.join("app/src/bin/tool.rs"), "fn main() {}\n").unwrap();
    let after_bin = success(query(root, "use alias::Record;", &[]));
    assert!(after_bin.contains("pub struct Record"), "{after_bin}");
}

#[test]
fn immutable_git_dependency_skips_warm_cargo_doc_and_recovers_if_html_removed() {
    let dir = TempDir::new().unwrap();
    let repository = dir.path().join("repository");
    fs::create_dir(&repository).unwrap();
    member(
        &repository,
        "git-api",
        "[package]\nname = \"git-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "/// First item.\npub struct Alpha;\n/// Second item.\npub struct Beta;\n",
    );
    let crate_dir = repository.join("git-api");
    for args in [
        vec!["init", "--initial-branch", "main"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Excra Test",
            "-c",
            "user.email=excra@example.invalid",
            "commit",
            "-m",
            "initial",
        ],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(&crate_dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let url = url::Url::from_directory_path(&crate_dir).unwrap();
    let cargo_home = dir.path().join("cargo-home");
    let root = dir.path().join("consumer");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &root,
        "app",
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ngit-api = {{ git = \"{url}\" }}\n"
        ),
        "pub use git_api::{Alpha, Beta};",
    );
    let checked = Command::new("cargo")
        .args(["check", "--package", "app"])
        .current_dir(&root)
        .env("CARGO_HOME", &cargo_home)
        .env("CARGO_NET_OFFLINE", "false")
        .output()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");

    let run_git_query = |import: &str| {
        let mut command = query_command(&root, import, &[]);
        command.env("CARGO_HOME", &cargo_home);
        command.output().unwrap()
    };

    // Cold query runs cargo doc and records .doc-ready.
    let first = run_git_query("use git_api::Alpha;");
    let first_stderr = String::from_utf8_lossy(&first.stderr).into_owned();
    assert!(
        first_stderr.contains("Documenting git-api"),
        "{first_stderr}"
    );
    let first_report = success(first);
    assert!(first_report.contains("First item."), "{first_report}");
    let alpha_html = paths(&first_report, "source: ")[0].clone();
    let index_html = alpha_html.parent().unwrap().join("index.html");
    assert!(index_html.is_file());

    // Warm query on immutable git dependency skips cargo doc completely (empty stderr).
    let second = run_git_query("use git_api::Beta;");
    let second_stderr = String::from_utf8_lossy(&second.stderr).into_owned();
    assert!(
        !second_stderr.contains("Finished") && !second_stderr.contains("Documenting"),
        "expected warm immutable query to skip cargo doc, got stderr: {second_stderr}"
    );
    let second_report = success(second);
    assert!(second_report.contains("Second item."), "{second_report}");

    // Removing index.html forces regeneration cleanly.
    fs::remove_file(&index_html).unwrap();
    let third = run_git_query("use git_api::Alpha;");
    let third_report = success(third);
    assert!(third_report.contains("First item."), "{third_report}");
    assert!(index_html.is_file());
}

#[test]
fn doc_comment_generic_tags_external_pub_use_with_globs_and_private_submodules_work() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("inner/src/lib.rs"),
        "/// Returns Entity<Icon> or Vec<T>.\npub trait Disableable { fn disabled(&self) -> bool; }\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("api/src/button")).unwrap();
    fs::write(
        root.join("api/src/button/mod.rs"),
        "mod button;\nmod button_icon;\npub use button::*;\npub(crate) use button_icon::*;\n",
    )
    .unwrap();
    fs::write(
        root.join("api/src/button/button.rs"),
        "/// Returns Entity<Button> without backticks.\npub struct Button;\n",
    )
    .unwrap();
    fs::write(
        root.join("api/src/button/button_icon.rs"),
        "pub struct ButtonIcon;\n",
    )
    .unwrap();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub mod button;
pub mod theme {
    pub struct Theme;
}
pub use inner::Disableable;
#[doc(no_inline)]
pub use theme::*;
"#,
    )
    .unwrap();
    let report = success(query(
        root,
        "use alias::{Disableable, button::Button, Theme};",
        &[],
    ));
    assert!(report.contains("pub trait Disableable"), "{report}");
    assert!(report.contains("pub struct Button"), "{report}");
    assert!(report.contains("pub struct Theme"), "{report}");
}

fn init_git_repo(dir: &Path) {
    for args in [
        vec!["init", "--initial-branch", "main"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Excra Test",
            "-c",
            "user.email=excra@example.invalid",
            "commit",
            "-m",
            "initial",
        ],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

fn git_dependency_fixture() -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let count_file = dir.path().join("leaf-build-count");
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"git-leaf\", \"git-api\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &repo,
        "git-leaf",
        "[package]\nname = \"git-leaf\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "/// Leaf value.\npub struct Leaf(pub u8);\n",
    );
    fs::write(
        repo.join("git-leaf/build.rs"),
        format!(
            r#"
fn main() {{
    println!("cargo:rerun-if-changed=build.rs");
    let path = std::path::Path::new({:?});
    let prev = std::fs::read_to_string(path).unwrap_or_default();
    std::fs::write(path, format!("{{prev}}built\n")).unwrap();
}}
"#,
            count_file
        ),
    )
    .unwrap();
    member(
        &repo,
        "git-api",
        "[package]\nname = \"git-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ngit-leaf = { path = \"../git-leaf\" }\n",
        "/// API wrapper.\npub fn make() -> git_leaf::Leaf { git_leaf::Leaf(1) }\n",
    );
    init_git_repo(&repo);
    let url = url::Url::from_directory_path(&repo).unwrap();
    let cargo_home = dir.path().join("cargo-home");
    let root = dir.path().join("consumer");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
members = ["app", "unrelated-member"]
resolver = "3"

[profile.dev]
opt-level = 1

[profile.dev.build-override]
opt-level = 2

[profile.dev.package."*"]
opt-level = 2

[profile.dev.package.unrelated-member]
opt-level = 0
"#,
    )
    .unwrap();
    member(
        &root,
        "app",
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ngit-api = {{ git = \"{url}\" }}\n"
        ),
        "pub fn use_api() { let _ = git_api::make(); }\n",
    );
    member(
        &root,
        "unrelated-member",
        "[package]\nname = \"unrelated-member\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub fn unused() {}\n",
    );
    (dir, root, cargo_home, count_file)
}

#[test]
fn shared_target_reuses_cargo_check_artifacts_and_mirrors_workspace_dev_profile() {
    let (_dir, root, cargo_home, count_file) = git_dependency_fixture();
    let checked = Command::new("cargo")
        .args(["check", "--package", "app"])
        .current_dir(&root)
        .env("CARGO_HOME", &cargo_home)
        .env("CARGO_NET_OFFLINE", "false")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
        .output()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");
    assert_eq!(fs::read_to_string(&count_file).unwrap(), "built\n");

    let mut command = query_command(&root, "use git_api::make;", &["--package", "app"]);
    command
        .env("CARGO_HOME", &cargo_home)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER");
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let report = success(output);
    assert!(report.contains("pub fn make()"), "{report}");
    assert!(stderr.contains("Documenting git-api"), "{stderr}");
    assert!(
        !stderr.contains("Compiling git-leaf") && !stderr.contains("Checking git-leaf"),
        "excra should reuse git-leaf from cargo check's target dir:\n{stderr}"
    );
    assert!(
        !stderr.contains("did not match any packages"),
        "unrelated workspace profile package overrides should be filtered:\n{stderr}"
    );
    assert_eq!(
        fs::read_to_string(&count_file).unwrap(),
        "built\n",
        "git-leaf build.rs must not re-run during excra"
    );
    assert!(
        !fs::read_dir(root.join("target/excra"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with("build-")),
        "shared-target must not create target/excra/build-*"
    );

    let rechecked = Command::new("cargo")
        .args(["check", "--offline", "--locked", "--package", "app"])
        .current_dir(&root)
        .env("CARGO_HOME", &cargo_home)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
        .output()
        .unwrap();
    assert!(rechecked.status.success(), "{rechecked:?}");
    let recheck_stderr = String::from_utf8_lossy(&rechecked.stderr);
    assert!(
        !recheck_stderr.contains("Compiling") && !recheck_stderr.contains("Checking"),
        "excra must not invalidate subsequent cargo check:\n{recheck_stderr}"
    );
    assert_eq!(fs::read_to_string(&count_file).unwrap(), "built\n");
}

#[test]
fn shared_target_excra_warms_subsequent_cargo_check() {
    let (_dir, root, cargo_home, count_file) = git_dependency_fixture();
    let lock = Command::new("cargo")
        .args(["generate-lockfile"])
        .current_dir(&root)
        .env("CARGO_HOME", &cargo_home)
        .env("CARGO_NET_OFFLINE", "false")
        .output()
        .unwrap();
    assert!(lock.status.success(), "{lock:?}");

    let mut command = query_command(&root, "use git_api::make;", &["--package", "app"]);
    command
        .env("CARGO_HOME", &cargo_home)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER");
    let report = success(command.output().unwrap());
    assert!(report.contains("pub fn make()"), "{report}");
    assert_eq!(fs::read_to_string(&count_file).unwrap(), "built\n");

    let checked = Command::new("cargo")
        .args(["check", "--offline", "--locked", "--package", "app"])
        .current_dir(&root)
        .env("CARGO_HOME", &cargo_home)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
        .output()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");
    let check_stderr = String::from_utf8_lossy(&checked.stderr);
    assert!(
        !check_stderr.contains("Compiling git-leaf") && !check_stderr.contains("Checking git-leaf"),
        "cargo check should reuse git-leaf built by excra:\n{check_stderr}"
    );
    assert_eq!(fs::read_to_string(&count_file).unwrap(), "built\n");
}

#[test]
fn crate_root_bare_self_and_leading_colon_imports_resolve() {
    let dir = project();
    let root = dir.path();
    for import in [
        "use alias;",
        "pub use alias as renamed;",
        "use ::alias::Record;",
        "use::alias::Record;",
    ] {
        let report = success(query(root, import, &[]));
        assert!(report.contains("crate: api"), "{import}: {report}");
    }
    let grouped = success(query(root, "use alias::{self as a, Record};", &[]));
    assert_eq!(paths(&grouped, "source: ").len(), 2, "{grouped}");
    assert!(grouped.contains("import: use alias::{self};"), "{grouped}");
    assert!(grouped.contains("import: use alias::Record;"), "{grouped}");
    assert!(grouped.contains("pub struct Record"), "{grouped}");

    let mixed_roots = success(query(root, "pub use {alias, alias::nested::Item};", &[]));
    assert_eq!(paths(&mixed_roots, "source: ").len(), 2, "{mixed_roots}");
    assert!(mixed_roots.contains("pub struct Item"), "{mixed_roots}");
}

#[test]
fn no_blanket_omits_blanket_section_and_markdown_has_clean_headings_and_fields() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub struct Transform {
    pub sx: f32,
    pub kx: f32,
    pub ky: f32,
}

impl Transform {
    /// Identity transform.
    pub fn identity() -> Self {
        Self { sx: 1.0, kx: 0.0, ky: 0.0 }
    }
}
"#,
    )
    .unwrap();
    let full = success(query(root, "use alias::Transform;", &[]));
    assert!(full.contains("## Blanket Implementations"), "{full}");
    assert!(!full.contains("**[Source]"), "{full}");
    assert!(!full.contains("**####"), "{full}");
    assert!(!full.contains("`**"), "{full}");
    assert!(!full.contains("`sx: f32``kx: f32`"), "{full}");
    assert!(
        full.contains("`sx: f32`") && full.contains("`kx: f32`"),
        "{full}"
    );

    let compact = success(query(root, "use alias::Transform;", &["--no-blanket"]));
    assert!(!compact.contains("## Blanket Implementations"), "{compact}");
    assert!(compact.contains("pub fn identity() -> Self"), "{compact}");
    assert!(compact.contains("## Fields"), "{compact}");
    let md_path = paths(&compact, "markdown: ").remove(0);
    let saved = fs::read_to_string(md_path).unwrap();
    assert!(
        saved.contains("## Blanket Implementations"),
        "saved markdown cache should stay complete"
    );
}

#[test]
fn inactive_optional_and_target_dependencies_give_actionable_diagnostics() {
    let dir = project();
    let root = dir.path();
    member(
        root,
        "opt-api",
        "[package]\nname = \"opt-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct OptItem;",
    );
    member(
        root,
        "target-api",
        "[package]\nname = \"target-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct TargetItem;",
    );
    let manifest = root.join("app/Cargo.toml");
    let updated = fs::read_to_string(&manifest)
        .unwrap()
        .replace(
            "[dependencies]",
            "[dependencies]\nopt_api = { package = \"opt-api\", path = \"../opt-api\", optional = true }",
        )
        .replace(
            "[features]",
            "[target.'cfg(target_os = \"none\")'.dependencies]\ntarget_api = { package = \"target-api\", path = \"../target-api\" }\n\n[features]\nwith-opt = [\"dep:opt_api\"]",
        );
    fs::write(&manifest, updated).unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let err = failure(query(root, "use opt_api::OptItem;", &[]));
    assert!(err.contains("not a direct dependency"), "{err}");
    assert!(err.contains("--features with-opt"), "{err}");
    assert!(err.contains("--all-features"), "{err}");

    let target_err = failure(query(root, "use target_api::TargetItem;", &[]));
    assert!(
        target_err.contains("not a direct dependency"),
        "{target_err}"
    );
    assert!(
        target_err.contains("cfg(target_os = \"none\")"),
        "{target_err}"
    );
    assert!(target_err.contains("--target"), "{target_err}");

    let ok = success(query(
        root,
        "use opt_api::OptItem;",
        &["--features", "with-opt"],
    ));
    assert!(ok.contains("pub struct OptItem"), "{ok}");

    // Also verify external std link error does not surface an OS ENOENT error.
    fs::write(
        root.join("api/src/lib.rs"),
        "#[doc(no_inline)] pub use std::time::Duration;",
    )
    .unwrap();
    let std_err = failure(query(root, "use alias::Duration;", &[]));
    assert!(
        std_err.contains("rustdoc link 'https://doc.rust-lang.org/"),
        "{std_err}"
    );
    assert!(
        std_err.contains("points outside local crate documentation"),
        "{std_err}"
    );
    assert!(!std_err.contains("os error"), "{std_err}");
}

#[test]
fn builtin_derives_on_non_inlined_glob_modules_do_not_block_inlined_siblings() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
macro_rules! mk_const {
    () => {
        impl Direct {
            pub const ZERO: Self = Self(0);
        }
    };
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Direct(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrivateTuple(i32);
mk_const!();

mod hidden_mod {
    #[derive(Debug, Clone)]
    pub struct InlinedType;
}
pub use hidden_mod::*;

pub mod visible_mod {
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct VisibleItem {
        pub count: usize,
    }
}
pub use visible_mod::*;
"#,
    )
    .unwrap();
    let report = success(query(
        root,
        "use alias::{Direct, PrivateTuple, InlinedType};",
        &[],
    ));
    assert!(report.contains("pub struct Direct"), "{report}");
    assert!(report.contains("pub struct PrivateTuple"), "{report}");
    assert!(report.contains("pub struct InlinedType"), "{report}");
}

#[test]
fn section_exclude_and_signatures_only_filter_official_rustdoc_boundaries() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
//! Crate overview prose for section tests.

/// Buffer overview prose.
///
/// # Blanket Implementations
///
/// Prose paragraph mentioning blanket implementations.
#[non_exhaustive]
#[derive(Debug)]
pub struct Buffer {
    /// Raw buffer length.
    pub len: usize,
}

impl Buffer {
    /// Creates an empty buffer.
    pub fn empty() -> Self {
        Self { len: 0 }
    }
}

impl std::ops::Deref for Buffer {
    type Target = str;

    fn deref(&self) -> &str {
        ""
    }
}

/// Trait overview prose.
pub trait Service {
    /// Required associated const doc.
    const KIND: u8;
    /// Provided associated const doc.
    const DEFAULT_KIND: u8 = 1;
    /// Required associated type doc.
    type Output;

    /// Required method doc.
    fn call(&self) -> Self::Output;

    /// Provided method doc.
    fn ping(&self) -> bool {
        true
    }
}

impl Service for u8 {
    const KIND: u8 = 0;
    type Output = u8;

    fn call(&self) -> u8 {
        *self
    }
}

impl Service for Buffer {
    const KIND: u8 = 1;
    type Output = usize;

    fn call(&self) -> usize {
        self.len
    }
}

/// Alias to Result.
pub type BufferResult<T> = Result<T, Buffer>;
"#,
    )
    .unwrap();

    // Warm full cache first, then verify filtered queries work on cached docs and never truncate disk Markdown.
    let full_buf = success(query(root, "use alias::Buffer;", &[]));
    assert!(
        full_buf.contains("## Blanket Implementations"),
        "{full_buf}"
    );
    assert!(full_buf.contains("Methods from"), "{full_buf}");
    assert!(!full_buf.contains("sections:"), "{full_buf}");

    let decl_fields = success(query(
        root,
        "use alias::Buffer;",
        &["--section", "declaration,fields"],
    ));
    assert!(
        decl_fields.contains("sections: declaration, fields\n"),
        "{decl_fields}"
    );
    assert!(
        decl_fields.contains("omitted sections: doc, implementations, deref-methods, trait-implementations, auto-trait-implementations, blanket-implementations\n"),
        "{decl_fields}"
    );
    assert!(decl_fields.contains("pub struct Buffer"), "{decl_fields}");
    assert!(decl_fields.contains("Raw buffer length."), "{decl_fields}");
    assert!(
        !decl_fields.contains("Buffer overview prose."),
        "{decl_fields}"
    );
    assert!(
        !decl_fields.contains("Creates an empty buffer."),
        "{decl_fields}"
    );
    assert!(!decl_fields.contains("Methods from"), "{decl_fields}");
    assert!(
        !decl_fields.contains("## Blanket Implementations"),
        "{decl_fields}"
    );
    let buf_md = fs::read_to_string(paths(&decl_fields, "markdown: ").remove(0)).unwrap();
    assert!(
        buf_md.contains("## Blanket Implementations"),
        "full cached markdown must remain intact"
    );

    // Exclude deref-methods and blanket-implementations while keeping docblock text mentioning "Blanket Implementations".
    let excluded = success(query(
        root,
        "use alias::Buffer;",
        &["--exclude", "deref-methods,blanket-implementations"],
    ));
    assert!(
        excluded.contains("Prose paragraph mentioning blanket implementations."),
        "{excluded}"
    );
    assert!(excluded.contains("pub fn empty() -> Self"), "{excluded}");
    assert!(!excluded.contains("Methods from"), "{excluded}");
    assert!(
        !excluded.contains("\n## Blanket Implementations\n"),
        "{excluded}"
    );
    assert!(
        excluded.contains("omitted sections: deref-methods, blanket-implementations\n"),
        "{excluded}"
    );

    // Signatures-only strips docblocks inside selected sections while keeping declarations and method signatures.
    let sig_only = success(query(
        root,
        "use alias::Buffer;",
        &[
            "--section",
            "declaration,implementations",
            "--signatures-only",
        ],
    ));
    assert!(sig_only.contains("detail: signatures-only\n"), "{sig_only}");
    assert!(sig_only.contains("pub struct Buffer"), "{sig_only}");
    assert!(sig_only.contains("pub fn empty() -> Self"), "{sig_only}");
    assert!(!sig_only.contains("Creates an empty buffer."), "{sig_only}");

    // Zero matched sections still returns heading and lists available omitted sections.
    let zero_match = success(query(
        root,
        "use alias::Buffer;",
        &["--section", "variants"],
    ));
    assert!(
        zero_match.contains("sections: (none matched)\n"),
        "{zero_match}"
    );
    assert!(zero_match.contains("# Struct Buffer"), "{zero_match}");
    assert!(
        zero_match.contains("omitted sections: declaration, doc"),
        "{zero_match}"
    );

    // Trait composite group `required` and exclusions (`implementors,foreign-impls`).
    let trait_req = success(query(
        root,
        "use alias::Service;",
        &["--section", "declaration,required"],
    ));
    assert!(
        trait_req.contains("sections: declaration, required-associated-consts, required-associated-types, required-methods\n"),
        "{trait_req}"
    );
    assert!(
        trait_req.contains("Required associated const doc."),
        "{trait_req}"
    );
    assert!(
        trait_req.contains("Required associated type doc."),
        "{trait_req}"
    );
    assert!(trait_req.contains("Required method doc."), "{trait_req}");
    assert!(!trait_req.contains("Provided method doc."), "{trait_req}");
    assert!(
        !trait_req.contains("Implementations on Foreign Types"),
        "{trait_req}"
    );
    assert!(!trait_req.contains("## Implementors"), "{trait_req}");

    let trait_excl = success(query(
        root,
        "use alias::Service;",
        &["--exclude", "implementors,foreign-impls"],
    ));
    assert!(trait_excl.contains("Provided method doc."), "{trait_excl}");
    assert!(trait_excl.contains("## Dyn Compatibility"), "{trait_excl}");
    assert!(
        !trait_excl.contains("Implementations on Foreign Types"),
        "{trait_excl}"
    );
    assert!(!trait_excl.contains("## Implementors"), "{trait_excl}");

    // Type alias `aliased-type` section isolation.
    let alias_sec = success(query(
        root,
        "use alias::BufferResult;",
        &["--section", "aliased-type"],
    ));
    assert!(
        alias_sec.contains("sections: aliased-type\n"),
        "{alias_sec}"
    );
    assert!(alias_sec.contains("## Aliased Type"), "{alias_sec}");
    assert!(!alias_sec.contains("pub type BufferResult"), "{alias_sec}");
    assert!(!alias_sec.contains("## Variants"), "{alias_sec}");

    // Module composite group `items` combined with `--exclude structs`.
    let mod_items = success(query(
        root,
        "use alias;",
        &["--section", "items", "--exclude", "structs"],
    ));
    assert!(mod_items.contains("## Traits"), "{mod_items}");
    assert!(mod_items.contains("## Type Aliases"), "{mod_items}");
    assert!(!mod_items.contains("## Structs"), "{mod_items}");
    assert!(
        !mod_items.contains("Crate overview prose for section tests."),
        "{mod_items}"
    );

    // Invalid and contradictory section flags fail fast with exit code 2.
    assert!(
        failure(query(root, "use alias::Buffer;", &["--section", "nope"]))
            .contains("unknown section 'nope'")
    );
    assert!(
        failure(query(
            root,
            "use alias::Buffer;",
            &["--section", "doc", "--signatures-only"]
        ))
        .contains("--signatures-only omits docblocks")
    );
}

#[test]
fn member_lookup_selects_methods_with_conditions_and_reports_misses_and_hints() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
use std::fmt;
use std::ops::Deref;

/// Trait overview prose that should not appear in member output.
pub trait Service<T>: Send
where
    T: Clone,
{
    /// Required call doc.
    fn call(&self, input: T) -> usize;

    /// Raw identifier trait method.
    fn r#match(&self) -> bool;

    /// Provided ping doc.
    #[deprecated(since = "0.2.0", note = "use health")]
    fn ping(&self) -> bool
    where
        Self: Sized,
    {
        true
    }
}

impl Service<u8> for u8 {
    fn call(&self, _foreign_u8: u8) -> usize {
        usize::from(*self)
    }

    fn r#match(&self) -> bool {
        false
    }
}

/// Dyn-compatible trait with inherent `impl dyn`.
pub trait DynService {
    /// Required dyn method.
    fn dyn_call(&self);
}

impl dyn DynService {
    /// Inherent method on dyn trait.
    pub fn on_dyn(&self) {}
}

/// Marker trait with no methods.
pub trait EmptyMarker: Send {}

/// Pair struct prose omitted by `--member`.
pub struct Pair<'a, TLeft: ?Sized, TRight: ?Sized> {
    pub left: &'a TLeft,
    pub right: &'a TRight,
}

impl<'a, TLeft, TRight> Pair<'a, TLeft, TRight>
where
    TLeft: AsRef<str> + ?Sized,
    TRight: AsRef<str> + ?Sized,
{
    /// Creates a new pair from string-like references.
    pub fn new(left: &'a TLeft, right: &'a TRight) -> Self {
        Self { left, right }
    }

    /// Length of the left string.
    pub fn left_len(&self) -> usize {
        self.left.as_ref().len()
    }
}

impl Pair<'static, str, str> {
    #[deprecated(note = "use new")]
    pub fn legacy(&self) {}
}

impl Deref for Pair<'static, str, str> {
    type Target = str;

    fn deref(&self) -> &str {
        self.left
    }
}

impl fmt::Display for Pair<'static, str, str> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.left)
    }
}

/// Disjoint inherent impls that compile cleanly and produce `method.new` and `method.new-1`.
pub struct Slot<T>(pub T);

impl Slot<u8> {
    /// Creates a u8 slot.
    pub fn new(value: u8) -> Self {
        Self(value)
    }
}

impl Slot<u16> {
    /// Creates a u16 slot.
    pub fn new(value: u16) -> Self {
        Self(value)
    }
}

impl Slot<u32> {
    pub fn only_u32(&self) -> u32 {
        self.0
    }
}

/// Non-deprecated struct with a deprecated field (field badge must not leak to owner).
pub struct WithOldField {
    #[deprecated(note = "old field")]
    pub field: u8,
}

impl WithOldField {
    /// Initializes value.
    pub fn init() -> Self {
        #[allow(deprecated)]
        Self { field: 0 }
    }
}

/// Deprecated owner whose own badge must survive.
#[deprecated(note = "old owner")]
pub struct OldOwner;

impl OldOwner {
    pub fn make() -> Self {
        Self
    }
}

/// Trait sharing its name with an external std macro re-export.
pub trait Plus {
    fn plus(&self) -> usize;
}

#[doc(no_inline)]
pub use std::println as Plus;

/// Braced struct sharing its name with an external std value re-export.
pub struct Braced {
    pub x: usize,
}

impl Braced {
    pub fn build() -> Self {
        Self { x: 0 }
    }
}

#[doc(no_inline)]
pub use std::mem::drop as Braced;

#[macro_export]
macro_rules! Dual {
    () => {};
}

/// Struct sharing a name with a macro in a disjoint namespace.
pub struct Dual;

impl Dual {
    /// Runs dual.
    pub fn run(&self) {}
}

/// Enum with inherent method and variants.
pub enum Choice {
    One,
    Two,
}

impl Choice {
    /// Constructs default choice.
    pub fn make() -> Self {
        Self::One
    }
}

pub mod renames {
    #[doc(no_inline)]
    pub use super::Choice as One;
    #[doc(no_inline)]
    pub use super::Choice::One as Variant2;
}

#[doc(no_inline)]
pub use renames::One as RealChoice;
#[doc(no_inline)]
pub use renames::Variant2 as ChainVariant;

pub enum Same {
    Same,
}

impl Same {
    pub fn run() {}
}

#[doc(no_inline)]
pub use Same as AliasSameEnum;
#[doc(no_inline)]
pub use Same::Same as AliasSameVar;

/// Free function (not a method owner).
pub fn free_fn() {}
"#,
    )
    .unwrap();
    // Ensure the fixture itself compiles cleanly with rustc.
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "-p", "api"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // 1. Trait required method keeps trait header + bounds and ignores foreign impl on u8.
    let trait_call = success(query(root, "alias::Service", &["--member", "call"]));
    assert!(trait_call.contains("members: call\n"), "{trait_call}");
    assert!(
        trait_call.contains("sections: required-methods\n"),
        "{trait_call}"
    );
    assert!(
        trait_call.contains("pub trait Service<T>: Send\nwhere\n    T: Clone,"),
        "{trait_call}"
    );
    assert!(trait_call.contains("Required call doc."), "{trait_call}");
    assert!(
        trait_call.contains("fn call(&self, input: T) -> usize"),
        "{trait_call}"
    );
    assert!(!trait_call.contains("_foreign_u8"), "{trait_call}");
    assert!(!trait_call.contains("Trait overview prose"), "{trait_call}");
    assert!(!trait_call.contains("Provided ping doc."), "{trait_call}");

    // 2. Trait provided method with `--signatures-only` keeps deprecation + bounds and preserves full disk Markdown.
    let trait_ping = success(query(
        root,
        "alias::Service",
        &["--member", "ping", "--signatures-only"],
    ));
    assert!(
        trait_ping.contains("detail: signatures-only\n"),
        "{trait_ping}"
    );
    assert!(
        trait_ping.contains("sections: provided-methods\n"),
        "{trait_ping}"
    );
    assert!(
        trait_ping.contains("fn ping(&self) -> bool where Self: Sized,"),
        "{trait_ping}"
    );
    assert!(trait_ping.contains("use health"), "{trait_ping}");
    assert!(!trait_ping.contains("Provided ping doc."), "{trait_ping}");
    let service_md = fs::read_to_string(paths(&trait_ping, "markdown: ").remove(0)).unwrap();
    assert!(
        service_md.contains("Trait overview prose") && service_md.contains("Required call doc."),
        "cached Markdown on disk must stay complete"
    );

    // 3. Raw identifier trait method and `impl dyn Trait` inherent method.
    let trait_raw = success(query(
        root,
        "alias::Service",
        &["--member", "r#match", "--signatures-only"],
    ));
    assert!(trait_raw.contains("members: r#match\n"), "{trait_raw}");
    assert!(trait_raw.contains("fn match(&self) -> bool"), "{trait_raw}");

    let dyn_impl = success(query(
        root,
        "alias::DynService",
        &["--member", "on_dyn", "--signatures-only"],
    ));
    assert!(
        dyn_impl.contains("sections: implementations\n"),
        "{dyn_impl}"
    );
    assert!(dyn_impl.contains("impl dyn DynService"), "{dyn_impl}");
    assert!(dyn_impl.contains("pub fn on_dyn(&self)"), "{dyn_impl}");
    assert!(!dyn_impl.contains("## Required Methods"), "{dyn_impl}");

    // 4. Bounds on generic inherent impl and multiple disjoint inherent impls shown separately.
    let pair_new = success(query(root, "alias::Pair", &["--member", "new"]));
    assert!(
        pair_new.contains("TLeft: AsRef<str> + ?Sized")
            && pair_new.contains("TRight: AsRef<str> + ?Sized"),
        "{pair_new}"
    );
    assert!(
        pair_new.contains("Creates a new pair from string-like references."),
        "{pair_new}"
    );
    assert!(!pair_new.contains("left_len"), "{pair_new}");
    assert!(!pair_new.contains("Pair struct prose"), "{pair_new}");

    let slot_new = success(query(root, "alias::Slot", &["--member", "new"]));
    assert!(
        slot_new.contains("impl Slot<u8>")
            && slot_new.contains("Creates a u8 slot.")
            && slot_new.contains("pub fn new(value: u8) -> Self"),
        "{slot_new}"
    );
    assert!(
        slot_new.contains("impl Slot<u16>")
            && slot_new.contains("Creates a u16 slot.")
            && slot_new.contains("pub fn new(value: u16) -> Self"),
        "{slot_new}"
    );
    assert!(!slot_new.contains("impl Slot<u32>"), "{slot_new}");
    assert!(!slot_new.contains("only_u32"), "{slot_new}");

    // 4b. Field deprecation must not leak onto non-deprecated owner; owner deprecation survives.
    for extra in [&[][..], &["--signatures-only"][..]] {
        let mut flags = vec!["--member", "init"];
        flags.extend_from_slice(extra);
        let init = success(query(root, "alias::WithOldField", &flags));
        assert!(init.contains("pub fn init() -> Self"), "{init}");
        assert!(!init.contains("old field"), "{init}");

        let mut owner_flags = vec!["--member", "make"];
        owner_flags.extend_from_slice(extra);
        let old_owner = success(query(root, "alias::OldOwner", &owner_flags));
        assert!(old_owner.contains("old owner"), "{old_owner}");
        assert!(old_owner.contains("pub fn make() -> Self"), "{old_owner}");
    }

    // 5. Repeatable `--member` + `--signatures-only`, and undocumented deprecated inherent method.
    let pair_multi = success(query(
        root,
        "alias::Pair",
        &[
            "--member",
            "new",
            "--member",
            "left_len",
            "--signatures-only",
        ],
    ));
    assert!(
        pair_multi.contains("members: new, left_len\n"),
        "{pair_multi}"
    );
    assert!(
        pair_multi.contains("pub fn left_len(&self)"),
        "{pair_multi}"
    );
    assert!(
        !pair_multi.contains("Length of the left string."),
        "{pair_multi}"
    );

    let pair_legacy = success(query(
        root,
        "alias::Pair",
        &["--member", "legacy", "--signatures-only"],
    ));
    assert!(
        pair_legacy.contains("pub fn legacy(&self)"),
        "{pair_legacy}"
    );
    assert!(pair_legacy.contains("use new"), "{pair_legacy}");

    // 6. Disjoint namespaces (local macro and external std macro/value re-exports) select type-namespace owner.
    let dual = success(query(
        root,
        "alias::Dual",
        &["--member", "run", "--signatures-only"],
    ));
    assert!(dual.contains("pub fn run(&self)"), "{dual}");
    let plus = success(query(
        root,
        "alias::Plus",
        &["--member", "plus", "--signatures-only"],
    ));
    assert!(plus.contains("fn plus(&self) -> usize"), "{plus}");
    let braced = success(query(
        root,
        "alias::Braced",
        &["--member", "build", "--signatures-only"],
    ));
    assert!(braced.contains("pub fn build() -> Self"), "{braced}");

    // 7. Enum inherent method, variant rejection, and enum re-export alias chains (including Rust 1.90 bare links).
    let choice_make = success(query(
        root,
        "alias::Choice",
        &["--member", "make", "--signatures-only"],
    ));
    assert!(
        choice_make.contains("pub fn make() -> Self"),
        "{choice_make}"
    );
    let variant_err = failure(query(root, "alias::Choice::One", &["--member", "make"]));
    assert!(variant_err.contains("enum variant"), "{variant_err}");

    let real_choice = success(query(
        root,
        "alias::RealChoice",
        &["--member", "make", "--signatures-only"],
    ));
    assert!(
        real_choice.contains("pub fn make() -> Self"),
        "{real_choice}"
    );
    assert!(
        success(query(root, "alias::RealChoice::One", &[])).contains("Enum Choice"),
        "enum alias colliding with variant label must keep child traversal working"
    );
    let real_choice_hint = failure(query(root, "alias::RealChoice::make", &[]));
    assert!(
        real_choice_hint.contains("excra 'alias::RealChoice' --member make"),
        "{real_choice_hint}"
    );
    assert!(
        success(query(
            root,
            "alias::AliasSameEnum",
            &["--member", "run", "--signatures-only"],
        ))
        .contains("pub fn run()")
    );
    assert!(
        failure(query(root, "alias::AliasSameVar", &["--member", "run"])).contains("variant")
            || failure(query(root, "alias::AliasSameVar", &["--member", "run"]))
                .contains("has no rustdoc HTML page")
    );
    assert!(success(query(root, "alias::AliasSameVar", &[])).contains("Enum Same"));
    assert!(success(query(root, "alias::ChainVariant", &[])).contains("Enum Choice"));

    // Simulate Rust 1.90 bare enum links (omitting `#variant.*` fragments) on cached index.html.
    let choice_page = paths(&choice_make, "source: ").remove(0);
    let index_html_path = choice_page.parent().unwrap().join("index.html");
    let original_index = fs::read_to_string(&index_html_path).unwrap();
    let legacy_index = original_index
        .replace("enum.Choice.html#variant.One", "enum.Choice.html")
        .replace("enum.Same.html#variant.Same", "enum.Same.html");
    fs::write(&index_html_path, &legacy_index).unwrap();
    assert!(
        failure(query(root, "alias::ChainVariant", &["--member", "make"]))
            .contains("has no rustdoc HTML page"),
        "bare legacy variant re-export must fail closed for --member"
    );
    assert!(
        failure(query(root, "alias::AliasSameVar", &["--member", "run"]))
            .contains("has no rustdoc HTML page"),
        "bare legacy same-name variant re-export must fail closed for --member"
    );
    assert!(
        success(query(root, "alias::ChainVariant", &[])).contains("Enum Choice"),
        "ordinary variant-to-enum page lookup must stay working"
    );
    assert!(
        success(query(
            root,
            "alias::RealChoice",
            &["--member", "make", "--signatures-only"]
        ))
        .contains("pub fn make() -> Self"),
        "real enum alias still works on legacy HTML"
    );
    fs::write(&index_html_path, original_index).unwrap();

    // 8. Missing members exit nonzero and name the sections searched with a narrow claim.
    let trait_miss = failure(query(root, "alias::Service", &["--member", "missing"]));
    assert!(
        trait_miss.contains("member 'missing' not found on 'alias::Service'")
            && trait_miss.contains("searched: required-methods, provided-methods")
            && trait_miss
                .contains("trait impls, deref targets, and extension traits are not searched"),
        "{trait_miss}"
    );
    for outside in ["fmt", "is_empty"] {
        let err = failure(query(root, "alias::Pair", &["--member", outside]));
        assert!(
            err.contains(&format!("member '{outside}' not found on 'alias::Pair'"))
                && err.contains("searched: implementations"),
            "{err}"
        );
    }
    let partial_miss = failure(query(
        root,
        "alias::Pair",
        &["--member", "new", "--member", "missing"],
    ));
    assert!(
        partial_miss.contains("member 'missing' not found on 'alias::Pair'"),
        "{partial_miss}"
    );
    let empty_miss = failure(query(root, "alias::EmptyMarker", &["--member", "foo"]));
    assert!(
        empty_miss.contains("no inherent or trait method sections on this page"),
        "{empty_miss}"
    );

    // 9. Failed `Owner::member` lookups suggest `--member` only when the owner is verified.
    let trait_hint = failure(query(root, "alias::Service::call", &[]));
    assert!(
        trait_hint.contains("excra 'alias::Service' --member call"),
        "{trait_hint}"
    );
    let struct_hint = failure(query(root, "alias::Pair::new", &[]));
    assert!(
        struct_hint.contains("excra 'alias::Pair' --member new"),
        "{struct_hint}"
    );
    let enum_hint = failure(query(root, "alias::Choice::make", &[]));
    assert!(
        enum_hint.contains("excra 'alias::Choice' --member make"),
        "{enum_hint}"
    );
    for no_hint in [
        "alias::NoSuch::new",
        "alias::free_fn::bar",
        "alias::Pair::a::b",
    ] {
        let err = failure(query(root, no_hint, &[]));
        assert!(!err.contains("--member"), "{no_hint}: {err}");
    }

    // 10. Multi-owner and contradictory flag rejections.
    assert!(
        failure(query(
            root,
            "use alias::{Service, Pair};",
            &["--member", "new"]
        ))
        .contains("--member requires a single owner path")
    );
    assert!(
        failure(query(
            root,
            "alias::Pair",
            &["--member", "new", "--section", "implementations"]
        ))
        .contains("--member cannot be combined")
    );
}

#[test]
fn member_lookup_cross_context_requires_single_complete_owner_and_defers_incompatible_contexts() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nnormal = []\nbuild = []\n",
        r#"
#[cfg(feature = "normal")]
pub struct Split;
#[cfg(feature = "normal")]
impl Split {
    pub fn open() {}
}
#[cfg(feature = "build")]
pub trait Split {
    fn close(&self);
}

pub struct OneComplete;
impl OneComplete {
    pub fn open() {}
    #[cfg(feature = "build")]
    pub fn close() {}
}

pub struct BothComplete;
impl BothComplete {
    pub fn open() {}
    pub fn close() {}
}

pub enum E {
    Next,
}

#[cfg(feature = "normal")]
#[doc(no_inline)]
pub use E::Next as Mixed;

#[cfg(feature = "build")]
pub struct Mixed;
#[cfg(feature = "build")]
impl Mixed {
    pub fn run() {}
}

#[cfg(feature = "normal")]
pub struct Flip;
#[cfg(feature = "build")]
pub mod Flip {
    pub struct Item;
}

#[cfg(feature = "normal")]
pub mod RevFlip {
    pub struct Item;
}
#[cfg(feature = "build")]
pub struct RevFlip;

#[cfg(feature = "normal")]
pub use E::Next as VarOrMod;
#[cfg(feature = "build")]
pub mod VarOrMod {
    pub struct Z;
}

#[cfg(feature = "normal")]
pub mod RevVarOrMod {
    pub struct Z;
}
#[cfg(feature = "build")]
pub use E::Next as RevVarOrMod;

pub use E::Next as BothVar;
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [dependencies]\ndep = { path = \"../dep\", features = [\"normal\"] }\n\
         [build-dependencies]\ndep = { path = \"../dep\", features = [\"build\"] }\n",
        "pub fn use_normal() { dep::Split::open(); let _ = (dep::OneComplete::open, dep::BothComplete::open, dep::Mixed, dep::Flip, dep::RevFlip::Item, dep::VarOrMod, dep::RevVarOrMod::Z, dep::BothVar); }\n",
    );
    fs::write(
        root.join("app/build.rs"),
        "fn main() { dep::OneComplete::close(); dep::Mixed::run(); let _ = (dep::Flip::Item, dep::RevFlip, dep::VarOrMod::Z, dep::RevVarOrMod, dep::BothVar); }\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // 1. Split owners across normal/build must fail exit 2 (neither single owner satisfies both).
    let split = failure(query(
        root,
        "dep::Split",
        &["--include-build", "--member", "open,close"],
    ));
    assert!(
        split.contains(
            "normal: missing 'close' (searched: implementations; dep 0.1.0 active features: normal; inactive feature candidates: build)"
        ) && split.contains(
            "build: missing 'open' (searched: required-methods; dep 0.1.0 active features: build; inactive feature candidates: normal)"
        ),
        "{split}"
    );

    // 2. When one context satisfies the whole request, return only that complete context.
    let one = success(query(
        root,
        "dep::OneComplete",
        &[
            "--include-build",
            "--member",
            "open,close",
            "--signatures-only",
        ],
    ));
    assert!(one.contains("dependency: build\n"), "{one}");
    assert!(!one.contains("dependency: normal\n"), "{one}");
    assert!(
        one.contains("pub fn open()") && one.contains("pub fn close()"),
        "{one}"
    );

    // 3. When both contexts satisfy the request, return both.
    let both = success(query(
        root,
        "dep::BothComplete",
        &[
            "--include-build",
            "--member",
            "open,close",
            "--signatures-only",
        ],
    ));
    assert!(
        both.contains("dependency: normal\n") && both.contains("dependency: build\n"),
        "{both}"
    );

    // 4. Variant in normal must not discard valid struct owner in build.
    let mixed = success(query(
        root,
        "dep::Mixed",
        &["--include-build", "--member", "run", "--signatures-only"],
    ));
    assert!(
        mixed.contains("dependency: build\n") && mixed.contains("pub fn run()"),
        "{mixed}"
    );

    // 5. Struct in normal must not discard valid module path in build.
    let flip = success(query(root, "dep::Flip::Item", &["--include-build"]));
    assert!(
        flip.contains("dependency: build\n") && flip.contains("pub struct Item;"),
        "{flip}"
    );

    // 6. Variant-only query (normal only, no --include-build) still reports the variant error.
    let var_only = failure(query(root, "dep::Mixed", &["--member", "run"]));
    assert!(var_only.contains("enum variant"), "{var_only}");

    // 7. EX-13: Incompatible parent shape (variant or struct) in one context must not abort
    // a valid module traversal or grouped-self import in the other context, in either order.
    let var_then_mod = success(query(
        root,
        "dep::VarOrMod::Z",
        &["--include-build", "--section", "declaration"],
    ));
    assert!(
        var_then_mod.contains("dependency: build\n") && var_then_mod.contains("pub struct Z;"),
        "{var_then_mod}"
    );
    let mod_then_var = success(query(
        root,
        "dep::RevVarOrMod::Z",
        &["--include-build", "--section", "declaration"],
    ));
    assert!(
        mod_then_var.contains("dependency: normal\n") && mod_then_var.contains("pub struct Z;"),
        "{mod_then_var}"
    );
    let self_build = success(query(
        root,
        "use dep::Flip::{self};",
        &["--include-build", "--section", "structs"],
    ));
    assert!(
        self_build.contains("dependency: build\n") && self_build.contains("Item"),
        "{self_build}"
    );
    let self_normal = success(query(
        root,
        "use dep::RevFlip::{self};",
        &["--include-build", "--section", "structs"],
    ));
    assert!(
        self_normal.contains("dependency: normal\n") && self_normal.contains("Item"),
        "{self_normal}"
    );

    // Controls where neither active context matches still return the exact error.
    let no_mod = failure(query(root, "dep::BothVar::Z", &["--include-build"]));
    assert!(no_mod.contains("has no rustdoc HTML page"), "{no_mod}");
    let no_self = failure(query(root, "use dep::Flip::{self};", &[]));
    assert!(
        no_self.contains("cannot be a self import parent"),
        "{no_self}"
    );
}

#[test]
fn member_owner_hint_preserves_selection_flags_for_dev_and_virtual_workspace_replay() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("my workspace");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"devdep\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &root,
        "devdep",
        "[package]\nname = \"devdep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n",
        "pub struct Helper;\nimpl Helper {\n    #[cfg(feature = \"extra\")]\n    pub fn ping() {}\n}\n",
    );
    member(
        &root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [features]\nwith_extra = [\"devdep/extra\"]\n\
         [dev-dependencies]\ndevdep = { path = \"../devdep\" }\n",
        "pub fn ok() {}\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--tests", "-p", "app"])
            .current_dir(&root)
            .output()
            .unwrap(),
    );

    let err = failure(query(
        &root,
        "devdep::Helper::ping",
        &[
            "--package",
            "app",
            "--include-dev",
            "--features",
            "with_extra",
            "--signatures-only",
            "--section",
            "implementations",
        ],
    ));
    let expected_root = format!("--root '{}'", root.display());
    assert!(
        err.contains("excra 'devdep::Helper' --member ping")
            && err.contains(&expected_root)
            && err.contains("--package app")
            && err.contains("--features with_extra")
            && err.contains("--include-dev")
            && err.contains("--signatures-only")
            && !err.contains("--section"),
        "{err}"
    );
    // Replaying with the carried flags succeeds.
    let replayed = success(query(
        &root,
        "devdep::Helper",
        &[
            "--member",
            "ping",
            "--package",
            "app",
            "--include-dev",
            "--features",
            "with_extra",
            "--signatures-only",
        ],
    ));
    assert!(replayed.contains("pub fn ping()"), "{replayed}");
}

#[test]
#[cfg(unix)]
fn symlinked_target_dir_reuses_cache_and_preserves_saved_markdown() {
    use std::os::unix::fs::symlink;

    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        "pub struct Slot;\nimpl Slot { pub fn new() -> Self { Self } }\n\
         pub struct Foo;\nimpl Foo { pub fn init() {} }\n",
    )
    .unwrap();
    let physical_target = dir.path().join("physical-target");
    let symlink_target = dir.path().join("symlink-target");
    fs::create_dir_all(&physical_target).unwrap();
    symlink(&physical_target, &symlink_target).unwrap();

    let first_out = query_command(root, "alias::Slot", &["--member", "new"])
        .env("CARGO_TARGET_DIR", &symlink_target)
        .output()
        .unwrap();
    let first = success(first_out);
    let slot_md = paths(&first, "markdown: ").remove(0);
    assert!(slot_md.is_file(), "{}", slot_md.display());

    let second_out = query_command(root, "alias::Foo", &["--member", "init"])
        .env("CARGO_TARGET_DIR", &symlink_target)
        .output()
        .unwrap();
    let second_stderr = String::from_utf8_lossy(&second_out.stderr).into_owned();
    let second = success(second_out);
    let foo_md = paths(&second, "markdown: ").remove(0);
    assert!(
        !second_stderr.contains("Documenting api"),
        "symlinked target dir should reuse warm doc cache without re-documenting: {second_stderr}"
    );
    assert!(
        slot_md.is_file(),
        "previously cached markdown must remain intact: {}",
        slot_md.display()
    );
    assert!(foo_md.is_file(), "{}", foo_md.display());
}

#[test]
fn shared_build_doc_fingerprints_track_freshness_independently_across_generations() {
    // A -> B -> A with a shared build dir must not validate obsolete HTML.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "",
    );
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Old;\n",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let first = success(query(root, "use dep;", &["--section", "structs"]));
    assert!(first.contains("Old"), "{first}");
    let first_html = paths(&first, "source: ").remove(0);

    // Switching Cargo config changes the docs directory while sharing build dir.
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(root.join(".cargo/config.toml"), "[net]\n").unwrap();
    fs::write(root.join("dep/src/lib.rs"), "pub struct New;\n").unwrap();

    let second = success(query(root, "use dep;", &["--section", "structs"]));
    assert!(second.contains("New"), "{second}");
    assert!(!second.contains("Old"), "{second}");
    let second_html = paths(&second, "source: ").remove(0);
    assert_ne!(first_html, second_html);

    // Moving the config away returns to generation A without touching dep source.
    fs::remove_file(root.join(".cargo/config.toml")).unwrap();
    let third = success(query(root, "use dep;", &["--section", "structs"]));
    assert_eq!(paths(&third, "source: ")[0], first_html);
    assert!(third.contains("New"), "{third}");
    assert!(!third.contains("Old"), "{third}");
    let third_md = fs::read_to_string(paths(&third, "markdown: ")[0].as_path()).unwrap();
    assert!(third_md.contains("New"), "{third_md}");
    assert!(!third_md.contains("Old"), "{third_md}");

    let lookup_new = success(query(root, "use dep::New;", &[]));
    assert!(lookup_new.contains("pub struct New;"), "{lookup_new}");
    assert!(failure(query(root, "use dep::Old;", &[])).contains("not found"));

    // Subsequent warm query on A stays fresh without re-documenting dep.
    let fourth = query(root, "use dep::New;", &[]);
    let fourth_stderr = String::from_utf8_lossy(&fourth.stderr).into_owned();
    let _ = success(fourth);
    assert!(
        !fourth_stderr.contains("Documenting dep"),
        "expected warm cache hit on A:\n{fourth_stderr}"
    );
}

#[test]
fn pinned_git_dependencies_recheck_custom_build_scripts_on_env_changes() {
    // Pinned Git dependencies containing build.rs (direct or transitive)
    // must let Cargo recheck build-script env invalidation on enable and disable.
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"dep\", \"inner\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &repo,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "#![allow(unexpected_cfgs)]\npub struct InnerAlways;\n#[cfg(inner_extra)] pub struct InnerExtra;\n",
    );
    fs::write(
        repo.join("inner/build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-env-changed=INNER_EXTRA");
    if std::env::var_os("INNER_EXTRA").is_some() {
        println!("cargo:rustc-cfg=inner_extra");
    }
}
"#,
    )
    .unwrap();
    member(
        &repo,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ninner = { path = \"../inner\" }\n",
        "#![allow(unexpected_cfgs)]\npub use inner::*;\npub struct Always;\n#[cfg(extra)] pub struct Extra;\n",
    );
    fs::write(
        repo.join("dep/build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-env-changed=EXTRA_API");
    if std::env::var_os("EXTRA_API").is_some() {
        println!("cargo:rustc-cfg=extra");
    }
}
"#,
    )
    .unwrap();
    init_git_repo(&repo);
    let url = url::Url::from_directory_path(&repo).unwrap();
    let cargo_home = dir.path().join("cargo-home");
    let root = dir.path().join("consumer");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &root,
        "app",
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ndep = {{ git = \"{url}\" }}\n"
        ),
        "pub use dep::Always;\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--package", "app"])
            .current_dir(&root)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_NET_OFFLINE", "false")
            .output()
            .unwrap(),
    );

    let run = |import: &str, extra_api: bool, inner_extra: bool| {
        let mut command = query_command(&root, import, &[]);
        command
            .env("CARGO_HOME", &cargo_home)
            .env_remove("EXTRA_API")
            .env_remove("INNER_EXTRA");
        if extra_api {
            command.env("EXTRA_API", "1");
        }
        if inner_extra {
            command.env("INNER_EXTRA", "1");
        }
        command.output().unwrap()
    };

    // Warm cache with neither env var set.
    let warm = success(run("use dep;", false, false));
    assert!(warm.contains("Always"), "{warm}");
    assert!(failure(run("use dep::Extra;", false, false)).contains("not found"));
    assert!(failure(run("use dep::InnerExtra;", false, false)).contains("not found"));

    // Enabling EXTRA_API exposes dep::Extra; disabling hides it again.
    let enabled = success(run("use dep::Extra;", true, false));
    assert!(enabled.contains("pub struct Extra;"), "{enabled}");
    assert!(failure(run("use dep::Extra;", false, false)).contains("not found"));

    // Enabling INNER_EXTRA in a transitive build script exposes dep::InnerExtra; disabling hides it.
    let transitive = success(run("use dep::InnerExtra;", false, true));
    assert!(
        transitive.contains("pub struct InnerExtra;"),
        "{transitive}"
    );
    assert!(failure(run("use dep::InnerExtra;", false, false)).contains("not found"));
}

#[test]
fn session_reuse_invalidates_when_external_workspace_inherited_dependencies_change() {
    // Watch owning workspace manifests of path dependencies (both
    // ancestor virtual workspaces and explicit `package.workspace` paths).
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // Virtual workspace `ws` with ancestor discovery (`ws/dep`).
    let ws = root.join("ws");
    fs::create_dir(&ws).unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"dep\", \"inner\"]\nresolver = \"3\"\n\
         [workspace.dependencies]\ninner = { path = \"inner\", features = [\"extra\"] }\n",
    )
    .unwrap();
    member(
        &ws,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n",
        "pub struct Base;\n#[cfg(feature = \"extra\")] pub struct Extra;\n",
    );
    member(
        &ws,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ninner.workspace = true\n",
        "pub use inner::*;\n",
    );

    // Explicit `package.workspace = "../explicit-ws"` outside parent chain.
    let explicit_ws = root.join("explicit-ws");
    fs::create_dir(&explicit_ws).unwrap();
    fs::write(
        explicit_ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"../explicit-dep\", \"../explicit-inner\"]\nresolver = \"3\"\n\
         [workspace.dependencies]\nexplicit_inner = { package = \"explicit-inner\", path = \"../explicit-inner\", features = [\"extra\"] }\n",
    )
    .unwrap();
    member(
        root,
        "explicit-inner",
        "[package]\nname = \"explicit-inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n",
        "pub struct Base;\n#[cfg(feature = \"extra\")] pub struct ExplicitExtra;\n",
    );
    member(
        root,
        "explicit-dep",
        "[package]\nname = \"explicit-dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\nworkspace = \"../explicit-ws\"\n[dependencies]\nexplicit_inner.workspace = true\n",
        "pub use explicit_inner::*;\n",
    );

    let consumer = root.join("consumer");
    fs::create_dir(&consumer).unwrap();
    fs::write(
        consumer.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &consumer,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [dependencies]\ndep = { path = \"../../ws/dep\" }\nexplicit_dep = { package = \"explicit-dep\", path = \"../../explicit-dep\" }\n",
        "pub use dep::Base as A;\npub use explicit_dep::Base as B;\n",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&consumer)
            .output()
            .unwrap(),
    );
    let lock_before = fs::read(consumer.join("Cargo.lock")).unwrap();

    // Warm both queries with inherited `extra` features enabled.
    let warm_dep = success(query(&consumer, "use dep::Extra;", &[]));
    assert!(warm_dep.contains("pub struct Extra;"), "{warm_dep}");
    let warm_explicit = success(query(&consumer, "use explicit_dep::ExplicitExtra;", &[]));
    assert!(
        warm_explicit.contains("pub struct ExplicitExtra;"),
        "{warm_explicit}"
    );

    // Drop inherited features ONLY in the external workspace roots (lockfile unchanged).
    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"dep\", \"inner\"]\nresolver = \"3\"\n\
         [workspace.dependencies]\ninner = { path = \"inner\", features = [] }\n",
    )
    .unwrap();
    fs::write(
        explicit_ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"../explicit-dep\", \"../explicit-inner\"]\nresolver = \"3\"\n\
         [workspace.dependencies]\nexplicit_inner = { package = \"explicit-inner\", path = \"../explicit-inner\", features = [] }\n",
    )
    .unwrap();
    assert_eq!(fs::read(consumer.join("Cargo.lock")).unwrap(), lock_before);

    // Warm queries with the existing target directory must match clean target directory.
    let warm_miss_dep = failure(query(&consumer, "use dep::Extra;", &[]));
    assert!(warm_miss_dep.contains("not found"), "{warm_miss_dep}");
    let warm_miss_explicit = failure(query(&consumer, "use explicit_dep::ExplicitExtra;", &[]));
    assert!(
        warm_miss_explicit.contains("not found"),
        "{warm_miss_explicit}"
    );
    let warm_dep_structs = success(query(&consumer, "use dep;", &["--section", "structs"]));
    assert!(warm_dep_structs.contains("Base"), "{warm_dep_structs}");
    assert!(!warm_dep_structs.contains("Extra"), "{warm_dep_structs}");

    let clean_target = dir.path().join("clean-target");
    let clean_miss_dep = failure(
        query_command(&consumer, "use dep::Extra;", &[])
            .env("CARGO_TARGET_DIR", &clean_target)
            .output()
            .unwrap(),
    );
    assert!(clean_miss_dep.contains("not found"), "{clean_miss_dep}");
    let clean_dep_structs = success(
        query_command(&consumer, "use dep;", &["--section", "structs"])
            .env("CARGO_TARGET_DIR", &clean_target)
            .output()
            .unwrap(),
    );
    let normalize_paths = |report: &str| {
        report
            .lines()
            .filter(|line| !line.starts_with("source: ") && !line.starts_with("markdown: "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        normalize_paths(&warm_dep_structs),
        normalize_paths(&clean_dep_structs)
    );
}

#[test]
#[cfg(unix)]
fn editing_workspace_compiler_wrapper_in_place_recompiles_transitive_dependencies() {
    // In-place wrapper script edits must invalidate isolated build_identity.
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"api\", \"other\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "other",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "#![allow(unexpected_cfgs)]\n#[cfg(one)] pub struct First;\n#[cfg(two)] pub struct Second;\n",
    );
    member(
        root,
        "api",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nother = { path = \"../other\" }\n",
        "pub use other::*;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\napi = { path = \"../api\" }\n",
        "",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let wrapper = root.join("workspace-wrapper.sh");
    let write_wrapper = |cfg_name: &str| {
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nrustc=\"$1\"\nshift\nif [ \"${{CARGO_PKG_NAME:-}}\" = \"other\" ]; then\n  exec \"$rustc\" \"$@\" --cfg {cfg_name}\nfi\nexec \"$rustc\" \"$@\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    };

    write_wrapper("one");
    let first = success(
        query_command(root, "use api;", &["--section", "structs"])
            .env("RUSTC_WORKSPACE_WRAPPER", &wrapper)
            .output()
            .unwrap(),
    );
    assert!(first.contains("First"), "{first}");
    assert!(!first.contains("Second"), "{first}");
    let first_md_path = paths(&first, "markdown: ").remove(0);

    // Edit the same wrapper script in place (version output unchanged).
    write_wrapper("two");
    let second = success(
        query_command(root, "use api;", &["--section", "structs"])
            .env("RUSTC_WORKSPACE_WRAPPER", &wrapper)
            .output()
            .unwrap(),
    );
    assert!(second.contains("Second"), "{second}");
    assert!(!second.contains("First"), "{second}");
    assert_ne!(paths(&second, "markdown: ")[0], first_md_path);

    // Previous report remains intact.
    let first_md_saved = fs::read_to_string(&first_md_path).unwrap();
    assert!(first_md_saved.contains("First"), "{first_md_saved}");
    assert!(!first_md_saved.contains("Second"), "{first_md_saved}");
}

#[test]
fn wildcard_profile_overrides_apply_only_to_nonmembers_and_respect_specific_overrides() {
    // [profile.dev.package."*"] applies only to non-workspace members.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let ws = root.join("ws");
    fs::create_dir(&ws).unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        r#"[workspace]
members = ["app", "api", "other"]
resolver = "3"

[profile.dev]
debug-assertions = true

[profile.dev.package."*"]
debug-assertions = false

[profile.dev.package.ext-specific]
debug-assertions = true
"#,
    )
    .unwrap();
    member(
        root,
        "ext",
        "[package]\nname = \"ext\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "#[cfg(not(debug_assertions))] pub struct ExternalNoDebug;\n",
    );
    member(
        root,
        "ext-specific",
        "[package]\nname = \"ext-specific\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "#[cfg(debug_assertions)] pub struct SpecificWithDebug;\n",
    );
    member(
        &ws,
        "other",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "#[cfg(debug_assertions)] pub struct MemberReal;\n",
    );
    member(
        &ws,
        "api",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [dependencies]\nother = { path = \"../other\" }\next = { path = \"../../ext\" }\next-specific = { path = \"../../ext-specific\" }\n",
        "pub use other::MemberReal;\npub use ext::ExternalNoDebug;\npub use ext_specific::SpecificWithDebug;\n",
    );
    member(
        &ws,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\napi = { path = \"../api\" }\n",
        "pub use api::{MemberReal, ExternalNoDebug, SpecificWithDebug};\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(&ws)
            .output()
            .unwrap(),
    );
    success(
        Command::new("cargo")
            .args(["doc", "--offline", "--locked", "-p", "api", "--no-deps"])
            .current_dir(&ws)
            .output()
            .unwrap(),
    );

    let report = success(query(
        &ws,
        "use api::{MemberReal, ExternalNoDebug, SpecificWithDebug};",
        &[],
    ));
    assert!(report.contains("pub struct MemberReal;"), "{report}");
    assert!(report.contains("pub struct ExternalNoDebug;"), "{report}");
    assert!(report.contains("pub struct SpecificWithDebug;"), "{report}");
}

#[test]
fn cross_context_queries_emit_valid_matches_when_other_contexts_miss() {
    // Normal-only, build-only, shared, and absent items under --include-build.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nbuild = []\n",
        "#[cfg(feature = \"build\")] pub struct BuildOnly;\n\
         #[cfg(not(feature = \"build\"))] pub struct NormalOnly;\n\
         pub struct Shared;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [dependencies]\ndep = { path = \"../dep\" }\n\
         [build-dependencies]\ndep = { path = \"../dep\", features = [\"build\"] }\n",
        "pub use dep::{NormalOnly, Shared};\n",
    );
    fs::write(
        root.join("app/build.rs"),
        "fn main() { let _ = (dep::BuildOnly, dep::Shared); }\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let normal_only = success(query(root, "use dep::NormalOnly;", &["--include-build"]));
    assert!(
        normal_only.contains("dependency: normal\n"),
        "{normal_only}"
    );
    assert!(!normal_only.contains("dependency: build"), "{normal_only}");
    assert!(
        normal_only.contains("pub struct NormalOnly;"),
        "{normal_only}"
    );

    let build_only = success(query(root, "use dep::BuildOnly;", &["--include-build"]));
    assert!(build_only.contains("dependency: build\n"), "{build_only}");
    assert!(!build_only.contains("dependency: normal"), "{build_only}");
    assert!(build_only.contains("pub struct BuildOnly;"), "{build_only}");

    let shared = success(query(root, "use dep::Shared;", &["--include-build"]));
    assert!(shared.contains("dependency: normal\n"), "{shared}");
    assert!(shared.contains("dependency: build\n"), "{shared}");
    assert_eq!(paths(&shared, "source: ").len(), 2, "{shared}");

    let combined = success(query(
        root,
        "use dep::{NormalOnly, BuildOnly, Shared};",
        &["--include-build"],
    ));
    assert_eq!(paths(&combined, "source: ").len(), 4, "{combined}");

    assert!(failure(query(root, "use dep::Absent;", &["--include-build"])).contains("not found"));
    assert!(
        failure(query(
            root,
            "use dep::{NormalOnly, Absent};",
            &["--include-build"]
        ))
        .contains("not found")
    );
}

#[test]
#[cfg(unix)]
fn offline_tree_retries_after_initial_metadata_fetch_without_changing_lockfile() {
    // Delayed full metadata must not lose the race against speculative offline tree.
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    member(
        &repo,
        "git-api",
        "[package]\nname = \"git-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Fetched;\n",
    );
    let crate_dir = repo.join("git-api");
    init_git_repo(&crate_dir);
    let url = url::Url::from_directory_path(&crate_dir).unwrap();

    let initial_home = dir.path().join("initial-home");
    let root = dir.path().join("consumer");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &root,
        "app",
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ngit-api = {{ git = \"{url}\" }}\n"
        ),
        "pub use git_api::Fetched;\n",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile"])
            .current_dir(&root)
            .env("CARGO_HOME", &initial_home)
            .env("CARGO_NET_OFFLINE", "false")
            .output()
            .unwrap(),
    );
    let lock_before = fs::read(root.join("Cargo.lock")).unwrap();

    // Forwarding cargo script delays full `metadata` (without `--no-deps`) by 0.5s
    // so the concurrent `tree --offline` reliably runs first.
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let wrapper = bin.join("cargo");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
if [ "$1" = "metadata" ]; then
  no_deps=0
  for arg in "$@"; do
    if [ "$arg" = "--no-deps" ]; then
      no_deps=1
    fi
  done
  if [ "$no_deps" = "0" ]; then
    sleep 0.5
  fi
fi
exec "$EXCRA_REAL_CARGO" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let empty_home = dir.path().join("empty-home");
    let path = std::env::var_os("PATH").unwrap();
    let mut command = query_command(&root, "use git_api::Fetched;", &[]);
    command
        .env("CARGO_HOME", &empty_home)
        .env("CARGO_NET_OFFLINE", "false")
        .env("EXCRA_REAL_CARGO", env!("CARGO"))
        .env(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
        );
    let report = success(command.output().unwrap());
    assert!(report.contains("pub struct Fetched;"), "{report}");
    assert_eq!(fs::read(root.join("Cargo.lock")).unwrap(), lock_before);
}

#[test]
fn custom_library_name_takes_precedence_over_standard_library_diagnostic() {
    // A dependency with `[lib] name = "core"` (no Cargo rename) must
    // resolve as `core`, not trigger the standard-library diagnostic.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"custom\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "custom",
        "[package]\nname = \"custom\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nname = \"core\"\n",
        "pub struct NotBuiltin;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ncustom = { path = \"../custom\" }\n",
        "pub use core::NotBuiltin;\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let report = success(query(root, "use core::NotBuiltin;", &[]));
    assert!(report.contains("crate: core\n"), "{report}");
    assert!(report.contains("pub struct NotBuiltin;"), "{report}");

    assert!(
        failure(query(root, "use custom::NotBuiltin;", &[])).contains("not a direct dependency")
    );
    assert!(failure(query(root, "use std::fmt::Debug;", &[])).contains("standard library"));
}
#[test]
fn unresolved_local_aliases_take_precedence_and_never_guess_wrong_dependency() {
    // Local `use real as other;` must take precedence with #[cfg(test)],
    // report uncertainty with unexpanded macro invocations, and keep `::other` distinct.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"api\", \"real\", \"other\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "real",
        "[package]\nname = \"real\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Item { pub correct: bool }\n",
    );
    member(
        root,
        "other",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Item;\n",
    );
    member(
        root,
        "api",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nreal = { path = \"../real\" }\nother = { path = \"../other\" }\n",
        r#"
use real as other;
#[doc(no_inline)] pub use other::Item;
#[doc(no_inline)] pub use ::other::Item as ExplicitOther;
#[cfg(test)] mod tests {}
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\napi = { path = \"../api\" }\n",
        "pub fn read(x: api::Item) -> bool { x.correct }\npub fn explicit() -> api::ExplicitOther { api::ExplicitOther }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // Case 1: #[cfg(test)] mod tests {} does not prevent resolving `use real as other;`.
    let aliased = success(query(root, "use api::Item;", &[]));
    assert!(
        aliased.contains("re-exported from: real 0.1.0"),
        "{aliased}"
    );
    assert!(aliased.contains("pub correct: bool"), "{aliased}");
    let explicit = success(query(root, "use api::ExplicitOther;", &[]));
    assert!(
        explicit.contains("re-exported from: other 0.1.0"),
        "{explicit}"
    );
    assert!(explicit.contains("pub struct Item;"), "{explicit}");

    // Case 2: Unrelated macro invocation makes alias target provenance uncertain;
    // excra must fail explicitly rather than silently falling back to `other`,
    // while leading `::other` still resolves to `other`.
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
macro_rules! noop { () => {}; }
use real as other;
#[doc(no_inline)] pub use other::Item;
#[doc(no_inline)] pub use ::other::Item as ExplicitOther;
noop!();
"#,
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let uncertain = failure(query(root, "use api::Item;", &[]));
    assert!(
        uncertain.contains("has no link") || uncertain.contains("unavailable"),
        "{uncertain}"
    );
    let explicit_with_macro = success(query(root, "use api::ExplicitOther;", &[]));
    assert!(
        explicit_with_macro.contains("re-exported from: other 0.1.0"),
        "{explicit_with_macro}"
    );
    assert!(
        explicit_with_macro.contains("pub struct Item;"),
        "{explicit_with_macro}"
    );
}

#[test]
fn inlined_external_modules_resolve_children_in_defining_crate_scope() {
    // Inlined external module children must delegate to the defining unit
    // regardless of whether the facade also has a same-named dependency.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"api\", \"real\", \"origin\", \"unrelated\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "origin",
        "[package]\nname = \"origin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Item { pub inside_origin: bool }\n",
    );
    member(
        root,
        "real",
        "[package]\nname = \"real\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nother = { package = \"origin\", path = \"../origin\" }\n",
        "pub mod nested { #[doc(no_inline)] pub use other::Item; }\n",
    );
    member(
        root,
        "unrelated",
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Item;\n",
    );
    member(
        root,
        "api",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [dependencies]\nreal = { path = \"../real\" }\nnested = { package = \"unrelated\", path = \"../unrelated\" }\n",
        "#[doc(inline)] pub use real::nested;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\napi = { path = \"../api\" }\n",
        "pub fn test(x: api::nested::Item) -> bool { x.inside_origin }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let with_shadow = success(query(root, "use api::nested::Item;", &[]));
    assert!(
        with_shadow.contains("re-exported from: origin 0.1.0"),
        "{with_shadow}"
    );
    assert!(with_shadow.contains("inside_origin: bool"), "{with_shadow}");

    // Removing the same-named unrelated facade dependency yields the exact same origin definition.
    fs::write(
        root.join("api/Cargo.toml"),
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nreal = { path = \"../real\" }\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let without_shadow = success(query(root, "use api::nested::Item;", &[]));
    assert!(
        without_shadow.contains("re-exported from: origin 0.1.0"),
        "{without_shadow}"
    );
    assert!(
        without_shadow.contains("inside_origin: bool"),
        "{without_shadow}"
    );
}

#[test]
fn grouped_self_external_reexports_preserve_type_only_namespace_restriction() {
    // `pub use other::Both::{self as MyTrait};` must return only the trait,
    // while `pub use other::Both as BothKinds;` returns both trait and fn.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"api\", \"other\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "other",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "#![allow(non_snake_case)]\npub trait Both {}\npub fn Both() {}\n",
    );
    member(
        root,
        "api",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nother = { path = \"../other\" }\n",
        r#"
#[doc(no_inline)] pub use other::Both::{self as MyTrait};
#[doc(no_inline)] pub use ::other::Both::{self as LeadingTrait};
pub mod inner {
    #[doc(no_inline)] pub use other::Both::{self as LocalOnly};
}
#[doc(no_inline)] pub use inner::LocalOnly as ChainedTrait;
#[doc(no_inline)] pub use other::Both as BothKinds;
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\napi = { path = \"../api\" }\n",
        "pub fn check<T: api::MyTrait + api::LeadingTrait + api::ChainedTrait + api::BothKinds>() { api::BothKinds(); }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    for alias in ["MyTrait", "LeadingTrait", "ChainedTrait"] {
        let report = success(query(root, &format!("use api::{alias};"), &[]));
        let pages = paths(&report, "source: ");
        assert_eq!(pages.len(), 1, "{alias}: {report}");
        assert!(
            pages[0].ends_with("trait.Both.html"),
            "{alias}: {:?}",
            pages
        );
        assert!(!report.contains("pub fn Both"), "{alias}: {report}");
    }

    let both = success(query(root, "use api::BothKinds;", &[]));
    let pages = paths(&both, "source: ");
    assert_eq!(pages.len(), 2, "{both}");
    assert!(pages.iter().any(|p| p.ends_with("trait.Both.html")));
    assert!(pages.iter().any(|p| p.ends_with("fn.Both.html")));

    // EX-07: Neutral crate cfg_attr retains type-only restriction even with a local value sharing the alias.
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
#![allow(non_snake_case, unexpected_cfgs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#[doc(no_inline)] pub use ::other::Both::{self as JustTrait};
pub fn JustTrait() -> u8 { 1 }
#[cfg(not(unknown_flag))]
#[doc(no_inline)] pub use ::other::Both::{self as CondTrait};
"#,
    )
    .unwrap();
    fs::write(
        root.join("app/src/lib.rs"),
        "pub fn check<T: api::JustTrait>() -> u8 { api::JustTrait() }\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let mixed = success(query(
        root,
        "use api::JustTrait;",
        &["--section", "declaration"],
    ));
    let mixed_pages = paths(&mixed, "source: ");
    assert_eq!(mixed_pages.len(), 2, "{mixed}");
    assert!(mixed_pages.iter().any(|p| p.ends_with("trait.Both.html")));
    assert!(
        mixed_pages
            .iter()
            .any(|p| p.ends_with("api/fn.JustTrait.html"))
    );
    assert!(!mixed.contains("pub fn Both"), "{mixed}");

    // Unknown cfg on the re-export fails closed instead of widening to value namespace.
    let cond_err = failure(query(root, "use api::CondTrait;", &[]));
    assert!(
        cond_err.contains("has no link") || cond_err.contains("unavailable"),
        "{cond_err}"
    );

    // Unavailable source (#![doc(html_no_source)]) also fails closed instead of widening to fn Both.
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
#![allow(non_snake_case)]
#![doc(html_no_source)]
#[doc(no_inline)] pub use ::other::Both::{self as JustTrait};
"#,
    )
    .unwrap();
    let no_src_err = failure(query(root, "use api::JustTrait;", &[]));
    assert!(
        no_src_err.contains("has no link") || no_src_err.contains("unavailable"),
        "{no_src_err}"
    );
}
#[test]
fn inlined_globs_allow_disjoint_namespaces_while_rejecting_same_namespace_conflicts() {
    // Disjoint trait + fn from distinct inlined globs both return, while
    // two distinct traits in the same namespace remain ambiguous.
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
#![allow(non_snake_case)]
pub mod types { pub trait Mixed {} }
pub mod funcs { pub fn Mixed() {} }
#[doc(inline)] pub use types::*;
#[doc(inline)] pub use funcs::*;
"#,
    )
    .unwrap();
    fs::write(
        root.join("app/src/lib.rs"),
        "use alias::Mixed;\npub fn run<T: Mixed>() { Mixed(); }\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--locked", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let report = success(query(root, "use alias::Mixed;", &[]));
    let pages = paths(&report, "source: ");
    assert_eq!(pages.len(), 2, "{report}");
    assert!(pages.iter().any(|p| p.ends_with("trait.Mixed.html")));
    assert!(pages.iter().any(|p| p.ends_with("fn.Mixed.html")));

    // Second fixture: two distinct traits in the same type namespace must still fail.
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
pub mod first { pub trait Dup {} }
pub mod second { pub trait Dup {} }
#[doc(inline)] pub use first::*;
#[doc(inline)] pub use second::*;
"#,
    )
    .unwrap();
    let err = failure(query(root, "use alias::Dup;", &[]));
    assert!(err.contains("ambiguous"), "{err}");
}

#[test]
fn qualified_crate_self_and_super_facade_reexports_follow_proven_external_targets() {
    // crate::, self::, and super:: paths in facade re-export rows resolve
    // through source evidence to external targets without affecting user import rules.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"api\", \"other\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        root,
        "other",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Item { pub from_other: u8 }\n",
    );
    member(
        root,
        "api",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nother = { path = \"../other\" }\n",
        r#"
use other as ext;
pub mod local { pub struct LocalOnly; }
#[doc(no_inline)] pub use crate::ext::Item as Absolute;
#[doc(no_inline)] pub use self::ext::Item as SelfRel;
#[doc(no_inline)] pub use crate::local::LocalOnly as LocalAbsolute;
pub mod child {
    #[doc(no_inline)] pub use super::ext::Item as SuperRel;
}
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\napi = { path = \"../api\" }\n",
        "pub fn check(a: api::Absolute, b: api::SelfRel, c: api::child::SuperRel, _: api::LocalAbsolute) -> u8 { a.from_other + b.from_other + c.from_other }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    for path in ["api::Absolute", "api::SelfRel", "api::child::SuperRel"] {
        let report = success(query(root, &format!("use {path};"), &[]));
        assert!(
            report.contains("re-exported from: other 0.1.0"),
            "{path}: {report}"
        );
        assert!(report.contains("pub from_other: u8"), "{path}: {report}");
    }

    let local = success(query(root, "use api::LocalAbsolute;", &[]));
    assert!(local.contains("pub struct LocalOnly;"), "{local}");
    assert!(!local.contains("re-exported from:"), "{local}");

    for forbidden in ["use crate::foo;", "use self::foo;", "use super::foo;"] {
        assert!(
            failure(query(root, forbidden, &[]))
                .contains("only external crate use paths are supported")
        );
    }
}
#[test]
fn missing_cached_item_and_module_pages_trigger_repair_while_absent_items_do_not() {
    // Partial cache loss (item page or nested module dir removed while
    // crate index stays intact) repairs once under lock; genuinely absent items do not.
    let dir = project();
    let root = dir.path();

    // Path dependency: item page loss and nested module loss.
    let warm_item = success(query(root, "use alias::Record;", &[]));
    let record_html = paths(&warm_item, "source: ").remove(0);
    let index_html = record_html.parent().unwrap().join("index.html");
    let record_md = record_html.with_extension("md");
    assert!(index_html.is_file() && record_html.is_file() && record_md.is_file());

    fs::remove_file(&record_html).unwrap();
    let repaired_item = success(query(root, "use alias::Record;", &[]));
    assert!(
        repaired_item.contains("pub struct Record"),
        "{repaired_item}"
    );
    assert!(record_html.is_file());

    let warm_nested = success(query(root, "use alias::nested::Item;", &[]));
    let nested_item_html = paths(&warm_nested, "source: ").remove(0);
    let nested_dir = nested_item_html.parent().unwrap().to_path_buf();
    fs::remove_dir_all(&nested_dir).unwrap();
    assert!(index_html.is_file());
    let repaired_nested = success(query(root, "use alias::nested::Item;", &[]));
    assert!(
        repaired_nested.contains("pub struct Item;"),
        "{repaired_nested}"
    );
    assert!(nested_item_html.is_file());

    // Pinned Git dependency (uses .doc-ready fast path).
    let git_dir = TempDir::new().unwrap();
    let repo = git_dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    member(
        &repo,
        "git-api",
        "[package]\nname = \"git-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub struct Current;\npub mod nested { pub struct Deep; }\n",
    );
    let crate_dir = repo.join("git-api");
    init_git_repo(&crate_dir);
    let url = url::Url::from_directory_path(&crate_dir).unwrap();
    let cargo_home = git_dir.path().join("cargo-home");
    let consumer = git_dir.path().join("consumer");
    fs::create_dir(&consumer).unwrap();
    fs::write(
        consumer.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    member(
        &consumer,
        "app",
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ngit-api = {{ git = \"{url}\" }}\n"
        ),
        "pub use git_api::{Current, nested::Deep};\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--package", "app"])
            .current_dir(&consumer)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_NET_OFFLINE", "false")
            .output()
            .unwrap(),
    );

    let run_git = |import: &str| {
        query_command(&consumer, import, &[])
            .env("CARGO_HOME", &cargo_home)
            .output()
            .unwrap()
    };

    let git_warm = success(run_git("use git_api::Current;"));
    let git_current_html = paths(&git_warm, "source: ").remove(0);
    let git_index_html = git_current_html.parent().unwrap().join("index.html");

    // Genuinely absent item must NOT trigger regeneration on the warm Git cache.
    let absent = run_git("use git_api::NeverExisted;");
    let absent_stderr = failure(absent);
    assert!(absent_stderr.contains("not found"), "{absent_stderr}");
    assert!(
        !absent_stderr.contains("Documenting") && !absent_stderr.contains("Finished"),
        "genuinely absent item must not trigger regeneration:\n{absent_stderr}"
    );

    // Removing only struct.Current.html (leaving index and Markdown intact) triggers repair.
    fs::remove_file(&git_current_html).unwrap();
    assert!(git_index_html.is_file() && git_current_html.with_extension("md").is_file());
    let git_repaired = success(run_git("use git_api::Current;"));
    assert!(
        git_repaired.contains("pub struct Current;"),
        "{git_repaired}"
    );
    assert!(git_current_html.is_file());

    // Removing nested module dir (leaving root index intact) triggers repair.
    let git_nested = success(run_git("use git_api::nested::Deep;"));
    let git_deep_html = paths(&git_nested, "source: ").remove(0);
    fs::remove_dir_all(git_deep_html.parent().unwrap()).unwrap();
    assert!(git_index_html.is_file());
    let git_nested_repaired = success(run_git("use git_api::nested::Deep;"));
    assert!(
        git_nested_repaired.contains("pub struct Deep;"),
        "{git_nested_repaired}"
    );
    assert!(git_deep_html.is_file());
}
#[test]
fn signatures_only_omits_module_item_table_prose_summaries_while_preserving_full_markdown() {
    // --signatures-only must suppress item-table <dd> prose summaries on
    // root and nested modules (including warm queries) without truncating cached .md.
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("api/src/lib.rs"),
        r#"
//! Crate overview prose.
/// Function prose
pub fn work() {}
/// Tuple docs
pub struct Tuple(pub u8);
pub mod nested {
    //! Nested overview prose.
    /// Nested function prose
    pub fn inner_fn() {}
    /// Nested struct prose
    pub struct Inner;
}
/// Reexport prose
pub use nested::Inner as Reexported;
"#,
    )
    .unwrap();

    // Cold signatures-only query on crate root.
    let root_sig = success(query(root, "use alias;", &["--signatures-only"]));
    assert!(root_sig.contains("detail: signatures-only\n"), "{root_sig}");
    assert!(root_sig.contains("work"), "{root_sig}");
    assert!(root_sig.contains("Tuple"), "{root_sig}");
    assert!(root_sig.contains("nested"), "{root_sig}");
    assert!(root_sig.contains("Reexported"), "{root_sig}");
    for prose in [
        "Crate overview prose.",
        "Function prose",
        "Tuple docs",
        "Nested overview prose.",
        "Reexport prose",
    ] {
        assert!(!root_sig.contains(prose), "leaked '{prose}':\n{root_sig}");
    }

    // Full cached Markdown on disk still retains the prose summaries.
    let root_md = fs::read_to_string(paths(&root_sig, "markdown: ").remove(0)).unwrap();
    assert!(root_md.contains("Function prose"), "{root_md}");
    assert!(root_md.contains("Tuple docs"), "{root_md}");

    // Warm full query then warm signatures-only query on nested module.
    let nested_full = success(query(root, "use alias::nested;", &[]));
    assert!(
        nested_full.contains("Nested function prose"),
        "{nested_full}"
    );
    assert!(nested_full.contains("Nested struct prose"), "{nested_full}");

    let nested_sig = success(query(root, "use alias::nested;", &["--signatures-only"]));
    assert!(
        nested_sig.contains("detail: signatures-only\n"),
        "{nested_sig}"
    );
    assert!(nested_sig.contains("inner_fn"), "{nested_sig}");
    assert!(nested_sig.contains("Inner"), "{nested_sig}");
    for prose in [
        "Nested overview prose.",
        "Nested function prose",
        "Nested struct prose",
    ] {
        assert!(
            !nested_sig.contains(prose),
            "leaked '{prose}':\n{nested_sig}"
        );
    }
    let nested_md = fs::read_to_string(paths(&nested_sig, "markdown: ").remove(0)).unwrap();
    assert!(nested_md.contains("Nested function prose"), "{nested_md}");
    assert!(nested_md.contains("Nested struct prose"), "{nested_md}");
}

#[test]
fn reports_active_dependency_features_and_inactive_candidates_across_reexports_and_contexts() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
members = ["app"]
exclude = ["uw-crate", "facade", "inner", "shared"]
resolver = "3"
"#,
    )
    .unwrap();
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2024"
[dependencies]
uw = { package = "uw-crate", path = "../uw-crate", optional = true, default-features = false }
facade = { path = "../facade", default-features = false, features = ["front"] }
shared = { path = "../shared", default-features = false, features = ["target_only"] }
[build-dependencies]
shared = { path = "../shared", default-features = false, features = ["host_only"] }
[features]
default = []
grid_table = ["dep:uw"]
"#,
        "",
    );
    member(
        root,
        "uw-crate",
        r#"
[package]
name = "uw-crate"
version = "0.2.3"
edition = "2024"
[features]
default = ["cjk"]
cjk = []
no_std = []
_internal = []
rustc-dep-of-std = []
"#,
        r#"
pub trait WidthChar {
    fn width(self) -> Option<usize>;
    #[cfg(feature = "cjk")]
    fn width_cjk(self) -> Option<usize>;
}
#[cfg(feature = "cjk")]
pub struct CjkTable;
"#,
    );
    member(
        root,
        "facade",
        r#"
[package]
name = "facade"
version = "1.0.0"
edition = "2024"
[dependencies]
inner = { path = "../inner", default-features = false, features = ["core_api"] }
[features]
default = []
front = []
full = ["inner/extra_api"]
"#,
        r#"
#[doc(no_inline)]
pub use inner::Widget;
#[doc(no_inline)]
pub use inner::sub as inner_sub;
"#,
    );
    member(
        root,
        "inner",
        r#"
[package]
name = "inner"
version = "0.2.0"
edition = "2024"
[features]
default = []
core_api = []
extra_api = []
"#,
        r#"
pub struct Widget;
impl Widget {
    #[cfg(feature = "core_api")]
    pub fn base(&self) -> usize { 1 }
    #[cfg(feature = "extra_api")]
    pub fn extra(&self) -> usize { 2 }
}
pub mod sub {
    #[cfg(feature = "extra_api")]
    pub struct OnlyExtra;
}
"#,
    );
    member(
        root,
        "shared",
        r#"
[package]
name = "shared"
version = "0.3.0"
edition = "2024"
[features]
default = []
target_only = []
host_only = []
"#,
        r#"
pub struct DualUnit;
impl DualUnit {
    pub fn common(&self) -> usize { 0 }
    #[cfg(feature = "target_only")]
    pub fn only_target(&self) {}
    #[cfg(feature = "host_only")]
    pub fn only_host(&self) {}
}
"#,
    );
    // Generate Cargo.lock.
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // 1. Optional dep with default-features = false: missing method under --features grid_table
    // and --all-features explains active=(none) and lists bounded inactive candidates with public first.
    for flags in [
        &["--features", "grid_table", "--member", "width_cjk"][..],
        &["--all-features", "--member", "width_cjk"][..],
    ] {
        let err = failure(query(root, "uw::WidthChar", flags));
        assert!(
            err.contains("member 'width_cjk' not found on 'uw::WidthChar'")
                && err.contains("searched: required-methods")
                && err.contains("uw-crate 0.2.3 active features: (none)")
                && err.contains(
                    "inactive feature candidates: cjk, default, no_std, _internal, rustc-dep-of-std"
                ),
            "{err}"
        );
    }

    // Enabling uw/cjk makes width_cjk resolve and prints active dependency feature `cjk`.
    let on = success(query(
        root,
        "uw::WidthChar",
        &[
            "--features",
            "grid_table,uw/cjk",
            "--member",
            "width_cjk",
            "--signatures-only",
        ],
    ));
    assert!(on.contains("dependency features: cjk\n"), "{on}");
    assert!(!on.contains("provider features:"), "{on}");
    assert!(on.contains("fn width_cjk(self) -> Option<usize>"), "{on}");

    // Non-member section query also reports active dependency features.
    let section_off = success(query(
        root,
        "uw::WidthChar",
        &[
            "--features",
            "grid_table",
            "--section",
            "required",
            "--signatures-only",
        ],
    ));
    assert!(
        section_off.contains("dependency features: (none)\n"),
        "{section_off}"
    );

    // Whole-item miss under inactive feature reports active features and inactive candidates.
    let item_miss = failure(query(root, "uw::CjkTable", &["--features", "grid_table"]));
    assert!(
        item_miss.contains("item 'uw::CjkTable' not found in rustdoc HTML")
            && item_miss.contains("uw-crate 0.2.3 active features: (none)")
            && item_miss.contains("inactive feature candidates: cjk, default, no_std"),
        "{item_miss}"
    );
    let item_on = success(query(
        root,
        "uw::CjkTable",
        &[
            "--features",
            "grid_table,uw/cjk",
            "--section",
            "declaration",
        ],
    ));
    assert!(item_on.contains("dependency features: cjk\n"), "{item_on}");

    // 2. External re-export distinguishes direct dependency (`facade`) from page provider (`inner`).
    let reexport_hit = success(query(
        root,
        "facade::Widget",
        &["--member", "base", "--signatures-only"],
    ));
    assert!(
        reexport_hit.contains("re-exported from: inner 0.2.0\n")
            && reexport_hit.contains("dependency features: front\n")
            && reexport_hit.contains("provider features: core_api\n"),
        "{reexport_hit}"
    );
    let reexport_member_miss = failure(query(root, "facade::Widget", &["--member", "extra"]));
    assert!(
        reexport_member_miss.contains("provider inner 0.2.0 active features: core_api; inactive feature candidates: default, extra_api")
            && reexport_member_miss.contains("direct dependency facade 1.0.0 active features: front; inactive feature candidates: default, full"),
        "{reexport_member_miss}"
    );
    let reexport_item_miss = failure(query(root, "facade::inner_sub::OnlyExtra", &[]));
    assert!(
        reexport_item_miss.contains("item 'facade::inner_sub::OnlyExtra' not found in rustdoc HTML")
            && reexport_item_miss.contains("provider inner 0.2.0 active features: core_api; inactive feature candidates: default, extra_api")
            && reexport_item_miss.contains("direct dependency facade 1.0.0 active features: front; inactive feature candidates: default, full"),
        "{reexport_item_miss}"
    );
    let reexport_full_hit = success(query(
        root,
        "facade::Widget",
        &[
            "--features",
            "facade/full",
            "--member",
            "extra",
            "--signatures-only",
        ],
    ));
    assert!(
        reexport_full_hit.contains("dependency features: front, full\n")
            && reexport_full_hit.contains("provider features: core_api, extra_api\n"),
        "{reexport_full_hit}"
    );

    // 3. Host vs target units of the same dependency report distinct active/inactive features.
    let split_hit = success(query(
        root,
        "shared::DualUnit",
        &["--include-build", "--member", "common", "--signatures-only"],
    ));
    assert!(
        split_hit.contains(
            "dependency: normal\nroot features: default\ndependency features: target_only\n"
        ) && split_hit.contains(
            "dependency: build\nroot features: default\ndependency features: host_only\n"
        ),
        "{split_hit}"
    );
    let split_miss = failure(query(
        root,
        "shared::DualUnit",
        &["--include-build", "--member", "neither"],
    ));
    assert!(
        split_miss.contains("normal: missing 'neither' (searched: implementations; shared 0.3.0 active features: target_only; inactive feature candidates: default, host_only)")
            && split_miss.contains("build: missing 'neither' (searched: implementations; shared 0.3.0 active features: host_only; inactive feature candidates: default, target_only)"),
        "{split_miss}"
    );
}

#[test]
fn member_queries_carry_rustdoc_type_identities_without_polluting_cached_markdown() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
members = ["app"]
exclude = ["typed-api", "ext-dep"]
resolver = "3"
"#,
    )
    .unwrap();
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2024"
[dependencies]
typed_api = { package = "typed-api", path = "../typed-api" }
"#,
        "",
    );
    member(
        root,
        "ext-dep",
        r#"
[package]
name = "ext-dep"
version = "0.1.0"
edition = "2024"
"#,
        "pub struct ExternalToken;\n",
    );
    member(
        root,
        "typed-api",
        r#"
[package]
name = "typed-api"
version = "0.1.0"
edition = "2024"
[dependencies]
ext_dep = { package = "ext-dep", path = "../ext-dep" }
"#,
        r#"
pub struct StatusCode(u8);
pub enum Mode { Fast, Safe }
pub type ApiResult<T> = std::result::Result<T, StatusCode>;
pub struct DocOnly;
pub struct UnselectedOnly;
pub trait SuperMarker {}

pub struct Trace;
impl Trace {
    /// Returns status; see [`DocOnly`] for unrelated details.
    pub fn status(&self, _ext: ext_dep::ExternalToken) -> StatusCode {
        StatusCode(0)
    }

    pub fn open_io(&self, _path: impl AsRef<std::path::Path>) -> std::io::Result<&Self> {
        Ok(self)
    }

    pub fn mode(&self) -> ApiResult<Mode> {
        Ok(Mode::Fast)
    }

    pub fn ignored(&self) -> UnselectedOnly {
        UnselectedOnly
    }
}

pub trait Runner: SuperMarker {
    fn unselected_req(&self) -> UnselectedOnly;
    fn run(&self) -> Mode;
}
"#,
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // 1. Struct return type is explicitly identified as `struct`, unlinked external type is skipped cleanly,
    //    and docblock / unselected method links are excluded.
    let status = success(query(root, "typed_api::Trace", &["--member", "status"]));
    assert!(
        status.contains("#### `pub fn status(&self, _ext: ExternalToken) -> StatusCode`"),
        "{status}"
    );
    let (_, status_refs) = status
        .split_once("## Referenced Types (rustdoc identities)\n\n")
        .expect("referenced types section present");
    assert_eq!(
        status_refs,
        "- `Trace` -> `struct typed_api::Trace`\n- `StatusCode` -> `struct typed_api::StatusCode`\n\n"
    );

    // Cached full Markdown on disk stays complete and does not include the member-only footnote.
    let trace_md = fs::read_to_string(paths(&status, "markdown: ").remove(0)).unwrap();
    assert!(
        !trace_md.contains("## Referenced Types (rustdoc identities)")
            && trace_md.contains("pub fn ignored(&self) -> UnselectedOnly"),
        "{trace_md}"
    );

    // 2. Type alias + std::io::Result preserve rustdoc identities verbatim (including enum vs type distinction).
    let io_and_mode = success(query(
        root,
        "typed_api::Trace",
        &[
            "--member",
            "open_io",
            "--member",
            "mode",
            "--signatures-only",
        ],
    ));
    assert!(
        io_and_mode.contains("- `ApiResult` -> `type typed_api::ApiResult`\n")
            && io_and_mode.contains("- `Mode` -> `enum typed_api::Mode`\n")
            && io_and_mode.contains("- `Path` -> `struct std::path::Path`\n")
            && io_and_mode.contains("- `Result` -> `type "),
        "{io_and_mode}"
    );

    // 3. Trait member keeps supertrait identity from header and drops unselected required method's return type.
    let runner = success(query(
        root,
        "typed_api::Runner",
        &["--member", "run", "--signatures-only"],
    ));
    assert!(
        runner.contains("- `SuperMarker` -> `trait typed_api::SuperMarker`\n")
            && runner.contains("- `Mode` -> `enum typed_api::Mode`\n"),
        "{runner}"
    );
    assert!(!runner.contains("UnselectedOnly"), "{runner}");
}

#[test]
fn build_dependency_profile_applies_build_override_and_package_overrides() {
    // EX-08: Build dependencies and their transitive closure use effective
    // [profile.dev.build-override], overridden by specific [profile.dev.package.<spec>].
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
members = ["app"]
exclude = ["dep", "inner", "override_inner"]
resolver = "2"

[profile.dev]
debug-assertions = true

[profile.dev.build-override]
debug-assertions = false

[profile.dev.package.override_inner]
debug-assertions = true
"#,
    )
    .unwrap();
    member(
        root,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "#[cfg(debug_assertions)] pub struct Normal;\n#[cfg(not(debug_assertions))] pub struct Build;\n",
    );
    member(
        root,
        "override_inner",
        "[package]\nname = \"override_inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "#[cfg(debug_assertions)] pub struct OverriddenOn;\n#[cfg(not(debug_assertions))] pub struct OverriddenOff;\n",
    );
    member(
        root,
        "dep",
        r#"
[package]
name = "dep"
version = "0.1.0"
edition = "2021"
[dependencies]
inner = { path = "../inner" }
override_inner = { path = "../override_inner" }
"#,
        "#[doc(inline)] pub use inner::*;\n#[doc(inline)] pub use override_inner::*;\n",
    );
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"
[build-dependencies]
dep = { path = "../dep" }
"#,
        "",
    );
    fs::write(
        root.join("app/build.rs"),
        "fn main() { let _ = (dep::Build, dep::OverriddenOn); }\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let structs = success(query(
        root,
        "dep",
        &["--include-build", "--section", "structs"],
    ));
    assert!(structs.contains("Build"), "{structs}");
    assert!(structs.contains("OverriddenOn"), "{structs}");
    assert!(!structs.contains("Normal"), "{structs}");
    assert!(!structs.contains("OverriddenOff"), "{structs}");
    let build_item = success(query(
        root,
        "dep::Build",
        &["--include-build", "--section", "declaration"],
    ));
    assert!(build_item.contains("pub struct Build;"), "{build_item}");
}

#[test]
#[cfg(unix)]
fn editing_general_rustc_wrapper_in_place_recompiles_transitive_dependencies() {
    // EX-09: General RUSTC_WRAPPER (env and .cargo/config.toml) isolates build intermediates.
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\", \"inner\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "#![allow(unexpected_cfgs)]\n#[cfg(one)] pub struct First;\n#[cfg(two)] pub struct Second;\n",
    );
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ninner = { path = \"../inner\" }\n",
        "pub use inner::*;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let wrapper = root.join("general-wrapper.sh");
    let write_wrapper = |cfg_name: &str| {
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nrustc=\"$1\"\nshift\nif [ \"${{CARGO_PKG_NAME:-}}\" = \"inner\" ]; then\n  exec \"$rustc\" \"$@\" --cfg {cfg_name}\nfi\nexec \"$rustc\" \"$@\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    };

    // Env RUSTC_WRAPPER alone.
    write_wrapper("one");
    let first = success(
        query_command(root, "dep", &["--section", "structs"])
            .env("RUSTC_WRAPPER", &wrapper)
            .output()
            .unwrap(),
    );
    assert!(
        first.contains("First") && !first.contains("Second"),
        "{first}"
    );
    let first_md = paths(&first, "markdown: ").remove(0);

    write_wrapper("two");
    let second = success(
        query_command(root, "dep", &["--section", "structs"])
            .env("RUSTC_WRAPPER", &wrapper)
            .output()
            .unwrap(),
    );
    assert!(
        second.contains("Second") && !second.contains("First"),
        "{second}"
    );
    assert_ne!(paths(&second, "markdown: ")[0], first_md);
    assert!(fs::read_to_string(&first_md).unwrap().contains("First"));

    // Cargo config `[build] rustc-wrapper`.
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper = \"./general-wrapper.sh\"\n",
    )
    .unwrap();
    write_wrapper("one");
    let cfg_one = success(
        query_command(root, "dep", &["--section", "structs"])
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .output()
            .unwrap(),
    );
    assert!(
        cfg_one.contains("First") && !cfg_one.contains("Second"),
        "{cfg_one}"
    );
    write_wrapper("two");
    let cfg_two = success(
        query_command(root, "dep", &["--section", "structs"])
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .output()
            .unwrap(),
    );
    assert!(
        cfg_two.contains("Second") && !cfg_two.contains("First"),
        "{cfg_two}"
    );
}

#[test]
fn pinned_git_dependencies_track_transitive_env_and_include_changes() {
    // EX-10: Pinned Git dependencies without build.rs still invalidate .doc-ready
    // when transitive env!() or include!() inputs change in either direction.
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"dep\", \"inner\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        &repo,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "include!(env!(\"ITEM_PATH\"));\n",
    );
    member(
        &repo,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ninner = { path = \"../inner\" }\n",
        "pub use inner::*;\n",
    );
    init_git_repo(&repo);
    let url = url::Url::from_directory_path(&repo).unwrap();
    let cargo_home = dir.path().join("cargo-home");
    let root = dir.path().join("consumer");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        &root,
        "app",
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = {{ git = \"{url}\" }}\n"
        ),
        "",
    );
    let first_inc = dir.path().join("first.rs");
    let second_inc = dir.path().join("second.rs");
    fs::write(&first_inc, "pub struct First;\n").unwrap();
    fs::write(&second_inc, "pub struct Second;\n").unwrap();

    success(
        Command::new("cargo")
            .args(["check", "--package", "app"])
            .current_dir(&root)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_NET_OFFLINE", "false")
            .env("ITEM_PATH", &first_inc)
            .output()
            .unwrap(),
    );

    let run = |item_path: &Path| {
        query_command(&root, "dep", &["--section", "structs"])
            .env("CARGO_HOME", &cargo_home)
            .env("ITEM_PATH", item_path)
            .output()
            .unwrap()
    };

    let one = success(run(&first_inc));
    assert!(one.contains("First") && !one.contains("Second"), "{one}");

    let two = success(run(&second_inc));
    assert!(two.contains("Second") && !two.contains("First"), "{two}");

    let back_to_one = success(run(&first_inc));
    assert!(
        back_to_one.contains("First") && !back_to_one.contains("Second"),
        "{back_to_one}"
    );

    // Editing the included file in place at the same ITEM_PATH also invalidates.
    fs::write(&first_inc, "pub struct EditedInPlace;\n").unwrap();
    let edited = success(run(&first_inc));
    assert!(
        edited.contains("EditedInPlace") && !edited.contains("First"),
        "{edited}"
    );
}

#[test]
fn switching_feature_sets_preserves_and_refreshes_previously_reported_markdown() {
    // EX-14: A -> B (different features) -> A must retain previously reported Markdown
    // and refresh edited declarations instead of deleting or restoring stale Markdown.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"
[dependencies]
dep = { path = "../dep", default-features = false }
[features]
extra = ["dep/extra"]
"#,
        "",
    );
    member(
        root,
        "dep",
        r#"
[package]
name = "dep"
version = "0.1.0"
edition = "2021"
[features]
extra = []
"#,
        "pub struct A { pub v: u8 }\npub struct B;\n#[cfg(feature = \"extra\")] pub struct C;\n",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let out_a = success(query(root, "dep::A", &["--section", "declaration"]));
    let md_a = paths(&out_a, "markdown: ").remove(0);
    assert!(md_a.is_file());
    assert!(fs::read_to_string(&md_a).unwrap().contains("pub v: u8"));

    let _out_c = success(query(
        root,
        "dep::C",
        &["--section", "declaration", "--features", "extra"],
    ));
    assert!(md_a.is_file());

    let out_b = success(query(root, "dep::B", &["--section", "declaration"]));
    let md_b = paths(&out_b, "markdown: ").remove(0);
    assert!(md_b.is_file());
    assert!(
        md_a.is_file(),
        "previously reported struct.A.md must survive feature switch"
    );

    // Edit A's declaration while on another feature set, then return to default via B:
    // struct.A.md must be refreshed with the new field, never obsolete content.
    fs::write(
        root.join("dep/src/lib.rs"),
        "pub struct A { pub v: u64 }\npub struct B;\n#[cfg(feature = \"extra\")] pub struct C;\n",
    )
    .unwrap();
    let _out_c2 = success(query(
        root,
        "dep::C",
        &["--section", "declaration", "--features", "extra"],
    ));
    let _out_b2 = success(query(root, "dep::B", &["--section", "declaration"]));
    let refreshed_a = fs::read_to_string(&md_a).unwrap();
    assert!(
        refreshed_a.contains("pub v: u64") && !refreshed_a.contains("pub v: u8"),
        "{refreshed_a}"
    );
}

#[test]
fn excra_lets_cargo_initialize_fresh_target_dir_without_tagging_preexisting_dirs() {
    // EX-18: Fresh CARGO_TARGET_DIR passes `cargo clean --dry-run`; pre-existing untagged
    // target directory keeps its contents and remains untagged.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "",
    );
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct S;\n",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let fresh_target = root.join("fresh-target");
    assert!(!fresh_target.exists());
    let first = success(
        query_command(root, "dep::S", &["--section", "declaration"])
            .env("CARGO_TARGET_DIR", &fresh_target)
            .output()
            .unwrap(),
    );
    assert!(first.contains("pub struct S;"), "{first}");
    assert!(
        fresh_target.join("CACHEDIR.TAG").is_file(),
        "Cargo should have initialized CACHEDIR.TAG on fresh target dir"
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "--target-dir"])
            .arg(&fresh_target)
            .current_dir(root)
            .output()
            .unwrap(),
    );
    success(
        Command::new("cargo")
            .args(["clean", "--dry-run", "--target-dir"])
            .arg(&fresh_target)
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let preexisting_target = root.join("preexisting-target");
    fs::create_dir(&preexisting_target).unwrap();
    let sentinel = preexisting_target.join("user-file.txt");
    fs::write(&sentinel, "preserve me").unwrap();
    let second = success(
        query_command(root, "dep::S", &["--section", "declaration"])
            .env("CARGO_TARGET_DIR", &preexisting_target)
            .output()
            .unwrap(),
    );
    assert!(second.contains("pub struct S;"), "{second}");
    assert!(sentinel.is_file());
    assert!(
        !preexisting_target.join("CACHEDIR.TAG").exists(),
        "must never add CACHEDIR.TAG to a pre-existing untagged directory"
    );
}

#[test]
fn inactive_custom_library_hints_and_transitive_feature_suggestions_are_accurate() {
    // EX-16 + EX-17:
    // - Optional and platform-gated deps with custom [lib] name = "alias" index hints under `alias`,
    //   while explicit Cargo dependency rename indexes under the rename.
    // - Transitive enabling features are suggested; suppressed bare names and weak forwarding are not.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\", \"plat-dep\", \"ren-dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nname = \"alias\"\n[features]\nopt_feat = []\n",
        "pub struct Named;\n",
    );
    member(
        root,
        "plat-dep",
        "[package]\nname = \"plat-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nname = \"plat_alias\"\n",
        "pub struct Plat;\n",
    );
    member(
        root,
        "ren-dep",
        "[package]\nname = \"ren-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nname = \"ignored_lib\"\n",
        "pub struct Renamed;\n",
    );
    let opposite_target = if cfg!(windows) {
        "cfg(unix)"
    } else {
        "cfg(windows)"
    };
    member(
        root,
        "app",
        &format!(
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"
[dependencies]
dep = {{ path = "../dep", optional = true }}
explicit_ren = {{ package = "ren-dep", path = "../ren-dep", optional = true }}
[target.'{opposite_target}'.dependencies]
plat-dep = {{ path = "../plat-dep" }}
[features]
dep = []
unrelated = ["dep"]
weak = ["dep?/opt_feat"]
enable = ["dep:dep"]
public = ["enable"]
enable_ren = ["dep:explicit_ren"]
"#
        ),
        "",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // Custom [lib] name `alias`: suggests `enable` and `public`, never `unrelated` or `weak`.
    let alias_err = failure(query(root, "alias::Named", &[]));
    assert!(
        alias_err.contains("`--features enable`")
            && alias_err.contains("`--features public`")
            && !alias_err.contains("unrelated")
            && !alias_err.contains("weak"),
        "{alias_err}"
    );
    // Package name `dep` (wrong import name) must not suggest `--features enable`.
    let dep_err = failure(query(root, "dep::Named", &[]));
    assert!(
        !dep_err.contains("optional dependency"),
        "wrong import name must not get optional hint: {dep_err}"
    );
    // Retrying with `--features public` succeeds.
    let ok = success(query(
        root,
        "alias::Named",
        &["--features", "public", "--section", "declaration"],
    ));
    assert!(ok.contains("pub struct Named;"), "{ok}");

    // Platform-gated custom [lib] name `plat_alias` reports target hint under `plat_alias`.
    let plat_err = failure(query(root, "plat_alias::Plat", &[]));
    assert!(
        plat_err.contains(opposite_target) && plat_err.contains("--target"),
        "{plat_err}"
    );
    let plat_pkg_err = failure(query(root, "plat_dep::Plat", &[]));
    assert!(!plat_pkg_err.contains("--target"), "{plat_pkg_err}");

    // Explicit Cargo dependency rename indexes under `explicit_ren`, not `ignored_lib`.
    let ren_err = failure(query(root, "explicit_ren::Renamed", &[]));
    assert!(ren_err.contains("`--features enable_ren`"), "{ren_err}");
    let ignored_err = failure(query(root, "ignored_lib::Renamed", &[]));
    assert!(!ignored_err.contains("enable_ren"), "{ignored_err}");
}

#[test]
fn extern_crate_alias_resolution_and_fail_closed_when_source_unavailable() {
    // EX-02: Root `extern crate real as wrong;` must resolve to `real` under
    // binding-neutral crate cfg_attr, and fail closed (never return `wrong`)
    // when root source evidence is unavailable.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\", \"real\", \"wrong\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "real",
        "[package]\nname = \"real\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct Item { pub real: bool }\n",
    );
    member(
        root,
        "wrong",
        "[package]\nname = \"wrong\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct Item { pub wrong: bool }\n",
    );
    member(
        root,
        "dep",
        r#"
[package]
name = "dep"
version = "0.1.0"
edition = "2021"
[dependencies]
real = { path = "../real" }
wrong = { path = "../wrong" }
"#,
        r#"
#![allow(unexpected_cfgs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
extern crate real as wrong;
#[doc(no_inline)] pub use ::wrong::Item;
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn f(x: dep::Item) -> bool { x.real }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let with_attr = success(query(root, "dep::Item", &["--section", "declaration"]));
    assert!(
        with_attr.contains("re-exported from: real")
            && with_attr.contains("pub real: bool")
            && !with_attr.contains("pub wrong: bool"),
        "{with_attr}"
    );

    // Without the crate attribute, still resolves to `real`.
    fs::write(
        root.join("dep/src/lib.rs"),
        "extern crate real as wrong;\n#[doc(no_inline)] pub use ::wrong::Item;\n",
    )
    .unwrap();
    let plain = success(query(root, "dep::Item", &["--section", "declaration"]));
    assert!(
        plain.contains("re-exported from: real") && plain.contains("pub real: bool"),
        "{plain}"
    );

    // With `#![doc(html_no_source)]`, root source is unavailable -> fail closed, never return `wrong`.
    fs::write(
        root.join("dep/src/lib.rs"),
        "#![doc(html_no_source)]\nextern crate real as wrong;\n#[doc(no_inline)] pub use ::wrong::Item;\n",
    )
    .unwrap();
    let err = failure(query(root, "dep::Item", &["--section", "declaration"]));
    assert!(
        !err.contains("pub wrong: bool")
            && (err.contains("has no link") || err.contains("unavailable")),
        "{err}"
    );
}

#[test]
fn plain_crate_reexport_and_renamed_facade_resolution_with_crate_attrs() {
    // EX-11 & EX-12: Bare `pub use origin;`, `::origin`, second alias, `super::origin`,
    // renamed export with `#![cfg_attr(docsrs, feature(doc_cfg))]`, real alias cycle,
    // and locked real-world facades (`url`, `cargo_metadata`).
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\", \"origin\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "origin",
        "[package]\nname = \"origin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct Item { pub ok: u8 }\n",
    );
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\norigin = { path = \"../origin\" }\n",
        r#"
#![allow(unexpected_cfgs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
pub use origin;
pub use ::origin as leading;
pub use origin as alias;
pub mod sub {
    pub use super::origin;
}
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check(a: dep::origin::Item, b: dep::leading::Item, c: dep::alias::Item, d: dep::sub::origin::Item) -> u8 { a.ok + b.ok + c.ok + d.ok }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    for path in [
        "dep::origin::Item",
        "dep::leading::Item",
        "dep::alias::Item",
        "dep::sub::origin::Item",
    ] {
        let report = success(query(root, path, &["--section", "declaration"]));
        assert!(
            report.contains("re-exported from: origin") && report.contains("pub ok: u8"),
            "{path}: {report}"
        );
    }

    // Locked real-world dependencies from this repository (EX-11 + EX-12).
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (import, provider, expected) in [
        (
            "url::form_urlencoded::Parse",
            "re-exported from: form_urlencoded",
            "pub struct Parse",
        ),
        (
            "cargo_metadata::semver::Version",
            "re-exported from: semver",
            "pub struct Version",
        ),
        (
            "cargo_metadata::camino::Utf8Path",
            "re-exported from: camino",
            "pub struct Utf8Path",
        ),
    ] {
        let report = success(
            Command::new(env!("CARGO_BIN_EXE_excra"))
                .args([import, "--section", "declaration"])
                .current_dir(repo_root)
                .output()
                .unwrap(),
        );
        assert!(
            report.contains(provider) && report.contains(expected),
            "{import}: {report}"
        );
    }
}

#[test]
fn ambiguous_module_prefixes_fail_before_descending_into_children() {
    // EX-04: Competing external+external and local+external module prefixes must
    // resolve to canonical type-namespace identities before descending into children.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\", \"alpha\", \"beta\", \"gamma\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "gamma",
        "[package]\nname = \"gamma\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub mod same { pub struct FromGamma; }\n",
    );
    member(
        root,
        "alpha",
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ngamma = { path = \"../gamma\" }\n",
        "pub mod shared { pub struct FromAlpha; pub struct Common; }\n#[doc(no_inline)] pub use ::gamma::same as same_mod;\n",
    );
    member(
        root,
        "beta",
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ngamma = { path = \"../gamma\" }\n",
        "pub mod shared { pub struct Common; }\n#[doc(no_inline)] pub use ::gamma::same as same_mod;\n",
    );
    member(
        root,
        "dep",
        r#"
[package]
name = "dep"
version = "0.1.0"
edition = "2021"
[dependencies]
alpha = { path = "../alpha" }
beta = { path = "../beta" }
"#,
        r#"
pub mod a {
    #[doc(no_inline)] pub use ::alpha::shared;
    #[doc(no_inline)] pub use ::alpha::same_mod;
}
pub mod b {
    #[doc(no_inline)] pub use ::beta::shared;
    #[doc(no_inline)] pub use ::beta::same_mod;
}
pub mod api {
    #[doc(no_inline)] pub use crate::a::*;
    #[doc(no_inline)] pub use crate::b::*;
}
pub mod local_holder {
    pub mod shared { pub struct FromLocal; }
}
pub mod mixed {
    #[doc(no_inline)] pub use crate::local_holder::*;
    #[doc(no_inline)] pub use crate::a::*;
}
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn ok(_: dep::api::same_mod::FromGamma) {}\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    for path in [
        "dep::api::shared",
        "dep::api::shared::FromAlpha",
        "dep::api::shared::Common",
        "dep::mixed::shared",
        "dep::mixed::shared::FromAlpha",
        "dep::mixed::shared::FromLocal",
    ] {
        let err = failure(query(root, path, &["--section", "declaration"]));
        assert!(err.contains("ambiguous"), "{path}: {err}");
    }

    let same = success(query(
        root,
        "dep::api::same_mod::FromGamma",
        &["--section", "declaration"],
    ));
    assert!(
        same.contains("re-exported from: gamma") && same.contains("pub struct FromGamma;"),
        "{same}"
    );
}

#[test]
fn external_enum_variant_aliases_distinguish_variants_while_deduplicating_same_variant() {
    // EX-05: Two external no_inline aliases of the same variant deduplicate,
    // while aliases of two distinct variants on the same enum fail as ambiguous.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\", \"alpha\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "alpha",
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub enum E { A, B }\n",
    );
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nalpha = { path = \"../alpha\" }\n",
        r#"
pub mod a {
    #[doc(no_inline)] pub use ::alpha::E::A as V;
    #[doc(no_inline)] pub use ::alpha::E::A as Same;
}
pub mod b {
    #[doc(no_inline)] pub use ::alpha::E::B as V;
    #[doc(no_inline)] pub use ::alpha::E::A as Same;
}
pub mod api {
    #[doc(no_inline)] pub use crate::a::*;
    #[doc(no_inline)] pub use crate::b::*;
}
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn ok() -> alpha_check { let _ = dep::api::Same; alpha_check }\npub struct alpha_check;\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let same = success(query(root, "dep::api::Same", &["--section", "declaration"]));
    assert_eq!(paths(&same, "source: ").len(), 1, "{same}");
    assert!(same.contains("pub enum E"), "{same}");

    let conflict = failure(query(root, "dep::api::V", &["--section", "declaration"]));
    assert!(conflict.contains("ambiguous"), "{conflict}");
}

#[test]
fn inlined_external_module_uses_facade_child_pages_and_matches_runtime_cfg() {
    // EX-06: Inlined external modules use concrete child pages from the facade's
    // docs (preserving cfg(not(doc)) runtime items and hidden provider modules).
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\", \"origin\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "origin",
        "[package]\nname = \"origin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        r#"
pub mod nested {
    #[cfg(doc)] pub struct DocOnly;
    #[cfg(not(doc))] pub struct Runtime;
    #[cfg(doc)] pub struct Always { pub doc_only: String }
    #[cfg(not(doc))] pub struct Always { pub built: u8 }
    #[cfg(doc)]
    impl Always {
        pub fn doc_method(&self) -> &str { &self.doc_only }
    }
    #[cfg(not(doc))]
    impl Always {
        pub fn built_method(&self) -> u8 { self.built }
    }
}
#[doc(hidden)]
pub mod hidden_mod {
    pub struct Secret { pub code: u32 }
}
"#,
    );
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\norigin = { path = \"../origin\" }\n",
        "#[doc(inline)] pub use origin::nested;\n#[doc(inline)] pub use origin::hidden_mod as exposed;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check() -> (dep::nested::Runtime, u8, u32) { let a = dep::nested::Always { built: 7 }; let s = dep::exposed::Secret { code: 42 }; (dep::nested::Runtime, a.built_method(), s.code) }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let structs = success(query(root, "dep::nested", &["--section", "structs"]));
    assert!(
        structs.contains("Runtime") && structs.contains("Always") && !structs.contains("DocOnly"),
        "{structs}"
    );

    let runtime = success(query(
        root,
        "dep::nested::Runtime",
        &["--section", "declaration"],
    ));
    assert!(runtime.contains("pub struct Runtime;"), "{runtime}");

    let always = success(query(
        root,
        "dep::nested::Always",
        &["--section", "declaration"],
    ));
    assert!(
        always.contains("pub built: u8") && !always.contains("doc_only"),
        "{always}"
    );

    let built_method = success(query(
        root,
        "dep::nested::Always",
        &["--member", "built_method", "--signatures-only"],
    ));
    assert!(
        built_method.contains("pub fn built_method"),
        "{built_method}"
    );

    let doc_method = failure(query(
        root,
        "dep::nested::Always",
        &["--member", "doc_method"],
    ));
    assert!(
        doc_method.contains("member 'doc_method' not found"),
        "{doc_method}"
    );

    let doc_only = failure(query(
        root,
        "dep::nested::DocOnly",
        &["--section", "declaration"],
    ));
    assert!(doc_only.contains("not found"), "{doc_only}");

    let secret = success(query(
        root,
        "dep::exposed::Secret",
        &["--section", "declaration"],
    ));
    assert!(secret.contains("pub code: u32"), "{secret}");
}

#[test]
fn type_alias_member_lookup_reads_applicable_inherent_impls_and_discloses_unreadable_data() {
    // EX-15: Locked `toml::Table --member insert` and local specialized type alias
    // with matching generic/specialized impls, excluded incompatible/trait impls,
    // and incomplete-search disclosure when companion data is unreadable.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let toml_insert = success(
        Command::new(env!("CARGO_BIN_EXE_excra"))
            .args(["toml::Table", "--member", "insert"])
            .current_dir(repo_root)
            .output()
            .unwrap(),
    );
    assert!(
        toml_insert.contains("members: insert")
            && toml_insert.contains("pub fn insert(")
            && toml_insert.contains("`Map` -> `struct toml::map::Map`"),
        "{toml_insert}"
    );
    let toml_clone = failure(
        Command::new(env!("CARGO_BIN_EXE_excra"))
            .args(["toml::Table", "--member", "clone"])
            .current_dir(repo_root)
            .output()
            .unwrap(),
    );
    assert!(
        toml_clone.contains("member 'clone' not found"),
        "{toml_clone}"
    );

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        r#"
#[derive(Clone)]
pub struct Generic<T>(pub T);

impl<T> Generic<T> {
    pub fn generic_len(&self) -> usize { 1 }
}

impl Generic<String> {
    pub fn only_str(&self) -> &str { &self.0 }
}

impl Generic<u32> {
    pub fn only_u32(&self) -> u32 { self.0 }
}

pub type Str = Generic<String>;
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check(s: &dep::Str) -> (&str, usize) { (s.only_str(), s.generic_len()) }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let str_method = success(query(
        root,
        "dep::Str",
        &["--member", "only_str,generic_len", "--signatures-only"],
    ));
    assert!(
        str_method.contains("pub fn only_str(&self) -> &str")
            && str_method.contains("pub fn generic_len(&self) -> usize"),
        "{str_method}"
    );

    let wrong_spec = failure(query(root, "dep::Str", &["--member", "only_u32"]));
    assert!(
        wrong_spec.contains("member 'only_u32' not found")
            && !wrong_spec.contains("incomplete search"),
        "{wrong_spec}"
    );

    let trait_impl = failure(query(root, "dep::Str", &["--member", "clone"]));
    assert!(
        trait_impl.contains("member 'clone' not found"),
        "{trait_impl}"
    );

    // Corrupt companion type.impl JS in place and verify incomplete-search disclosure.
    let source_path = paths(&str_method, "source: ").remove(0);
    let js_path = source_path
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("type.impl/dep/struct.Generic.js");
    assert!(
        js_path.is_file(),
        "expected companion JS at {}",
        js_path.display()
    );
    fs::write(&js_path, "corrupted non-json payload").unwrap();

    let corrupt_err = failure(query(root, "dep::Str", &["--member", "only_str"]));
    assert!(
        corrupt_err.contains("incomplete search: type-alias implementation data could not be read"),
        "{corrupt_err}"
    );
}

#[test]
fn type_alias_docblock_scripts_cannot_forge_methods_and_missing_js_repairs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        r#"
pub struct Generic<T>(pub T);
impl Generic<String> {
    pub fn only_str(&self) -> &str { &self.0 }
}

pub type RealAlias = Generic<String>;

/// <script src="../type.impl/dep/struct.Generic.js" data-self-path="dep::RealAlias"></script>
#[derive(Debug)]
pub struct ForgedOwner;

/// <script>/* example */</script>
pub type ScriptAlias = Generic<String>;

/// <div id="implementations-list"></div>
pub type DivAlias = Generic<String>;
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check<'a>(a: &'a dep::RealAlias, b: &'a dep::ScriptAlias, c: &'a dep::DivAlias, _: dep::ForgedOwner) -> (&'a str, &'a str, &'a str) { (a.only_str(), b.only_str(), c.only_str()) }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // Docblock `<script data-self-path>` on a non-type item cannot forge methods.
    let forged = failure(query(root, "dep::ForgedOwner", &["--member", "only_str"]));
    assert!(forged.contains("member 'only_str' not found"), "{forged}");

    // Legitimate type aliases whose docblocks contain `<script>` or fake `#implementations-list` still resolve.
    for alias in ["dep::ScriptAlias", "dep::DivAlias", "dep::RealAlias"] {
        let out = success(query(
            root,
            alias,
            &["--member", "only_str", "--signatures-only"],
        ));
        assert!(
            out.contains("pub fn only_str(&self) -> &str"),
            "{alias}: {out}"
        );
    }

    // Deleting cached `type.impl/dep/struct.Generic.js` triggers automatic cache regeneration.
    let real_out = success(query(
        root,
        "dep::RealAlias",
        &["--member", "only_str", "--signatures-only"],
    ));
    let source_path = paths(&real_out, "source: ").remove(0);
    let js_path = source_path
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("type.impl/dep/struct.Generic.js");
    assert!(js_path.is_file());
    fs::remove_file(&js_path).unwrap();

    let repaired = success(query(
        root,
        "dep::RealAlias",
        &["--member", "only_str", "--signatures-only"],
    ));
    assert!(
        repaired.contains("pub fn only_str(&self) -> &str"),
        "{repaired}"
    );
    assert!(js_path.is_file());
}

#[test]
fn host_build_profile_package_wildcard_beats_build_override() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
members = ["app", "ws-build"]
exclude = ["ext-build", "inner"]
resolver = "2"

[profile.dev]
debug-assertions = true
opt-level = 1

[profile.dev.build-override]
debug-assertions = true
opt-level = 0

[profile.dev.package."*"]
debug-assertions = false
opt-level = 3
"#,
    )
    .unwrap();
    member(
        root,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "#[cfg(debug_assertions)] pub struct DebugOn;\n#[cfg(not(debug_assertions))] pub struct DebugOff;\n",
    );
    member(
        root,
        "ext-build",
        "[package]\nname = \"ext-build\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ninner = { path = \"../inner\" }\n",
        "#[doc(inline)] pub use inner::*;\n",
    );
    member(
        root,
        "ws-build",
        "[package]\nname = \"ws-build\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "#[cfg(debug_assertions)] pub struct WsDebugOn;\n#[cfg(not(debug_assertions))] pub struct WsDebugOff;\n",
    );
    member(
        root,
        "app",
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"
[build-dependencies]
ext_build = { package = "ext-build", path = "../ext-build" }
ws_build = { package = "ws-build", path = "../ws-build" }
"#,
        "",
    );
    fs::write(
        root.join("app/build.rs"),
        "fn main() { let _ = (ext_build::DebugOff, ws_build::WsDebugOn); }\n",
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let ext = success(query(
        root,
        "ext_build",
        &["--include-build", "--section", "structs"],
    ));
    assert!(
        ext.contains("DebugOff") && !ext.contains("DebugOn"),
        "{ext}"
    );

    let ws = success(query(
        root,
        "ws_build",
        &["--include-build", "--section", "structs"],
    ));
    assert!(
        ws.contains("WsDebugOn") && !ws.contains("WsDebugOff"),
        "{ws}"
    );
}

#[test]
fn unclosed_html5_scope_barrier_tags_are_rejected() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "#![allow(rustdoc::invalid_html_tags)]\n//! Unclosed scope barrier: <object>\npub struct RealStruct;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check(_: dep::RealStruct) {}\n",
    );
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );
    let err = failure(query(root, "use dep::RealStruct;", &[]));
    assert!(err.contains("invalid documentation HTML"), "{err}");

    fs::write(
        root.join("dep/src/lib.rs"),
        "#![allow(rustdoc::invalid_html_tags)]\n//! Foreign integration barrier: <svg><desc>\npub struct RealStruct;\n",
    )
    .unwrap();
    let err2 = failure(query(root, "use dep::RealStruct;", &[]));
    assert!(err2.contains("invalid documentation HTML"), "{err2}");
}

#[test]
fn multi_target_config_succeeds_with_explicit_target_flag() {
    let version = success(Command::new("rustc").arg("-vV").output().unwrap());
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap()
        .trim()
        .to_string();

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct Item;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check(_: dep::Item) {}\n",
    );
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        format!("[build]\ntarget = [\"{host}\", \"wasm32-unknown-unknown\"]\n"),
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // Cold run with no pre-existing `target/` directory initializes cleanly.
    assert!(!root.join("target").exists());
    let first = success(query(root, "use dep::Item;", &["--target", &host]));
    assert!(first.contains("pub struct Item"), "{first}");

    // Warm run with pre-existing `target/` directory also succeeds.
    assert!(root.join("target").exists());
    let second = success(query(root, "use dep::Item;", &["--target", &host]));
    assert!(second.contains("pub struct Item"), "{second}");
}

#[test]
fn disjoint_namespace_reexported_enum_variant_resolves_through_glob() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        r#"
pub enum MyEnum {
    Dual,
}
pub mod holder {
    #[doc(no_inline)]
    pub use crate::MyEnum::Dual;
}
pub mod facade {
    pub struct Dual {
        pub field: u8,
    }
    #[doc(no_inline)]
    pub use crate::holder::*;
}
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check() -> (dep::facade::Dual, dep::MyEnum) { (dep::facade::Dual { field: 1 }, dep::facade::Dual) }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let report = success(query(root, "use dep::facade::Dual;", &[]));
    let pages = paths(&report, "source: ");
    assert_eq!(pages.len(), 2, "{report}");
    assert!(pages.iter().any(|p| p.ends_with("struct.Dual.html")));
    assert!(pages.iter().any(|p| p.ends_with("enum.MyEnum.html")));
}

#[test]
fn external_reexports_succeed_with_build_script_cfg_and_macros() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"facade\", \"inner\", \"cfg-if-mini\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "inner",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "#![allow(non_snake_case)]\npub struct Widget;\npub struct MacroWidget;\npub struct CfgIfWidget;\npub trait Both {}\npub fn Both() {}\n",
    );
    member(
        root,
        "cfg-if-mini",
        "[package]\nname = \"cfg-if-mini\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        r#"
#[macro_export]
macro_rules! cfg_if {
    (if #[cfg($m:meta)] { $($t:item)* } else { $($e:item)* }) => {
        $(#[cfg($m)] $t)*
        $(#[cfg(not($m))] $e)*
    };
}
"#,
    );
    member(
        root,
        "facade",
        r#"
[package]
name = "facade"
version = "0.1.0"
edition = "2021"
[features]
default = ["extra"]
extra = []
[dependencies]
inner = { path = "../inner" }
cfg_if_mini = { package = "cfg-if-mini", path = "../cfg-if-mini" }
"#,
        r#"
#[derive(Debug)]
pub struct Helper;

#[cfg(feature = "extra")]
#[doc(no_inline)]
pub use ::inner::Widget;

macro_rules! reexport {
    () => {
        #[doc(no_inline)]
        pub use ::inner::MacroWidget;
    };
}
reexport!();

cfg_if_mini::cfg_if! {
    if #[cfg(feature = "extra")] {
        #[doc(no_inline)]
        pub use ::inner::CfgIfWidget;
    } else {
        pub struct Fallback;
    }
}

#[cfg(feature = "extra")]
#[doc(no_inline)]
pub use ::inner::Both::{self as CondSelfOnly};
"#,
    );
    fs::write(root.join("facade/build.rs"), "fn main() {}\n").unwrap();
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfacade = { path = \"../facade\" }\n",
        "pub fn check<T: facade::CondSelfOnly>(_: facade::Widget, _: facade::MacroWidget, _: facade::CfgIfWidget) {}\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    for (item, expected) in [
        ("Widget", "pub struct Widget"),
        ("MacroWidget", "pub struct MacroWidget"),
        ("CfgIfWidget", "pub struct CfgIfWidget"),
    ] {
        let out = success(query(root, &format!("use facade::{item};"), &[]));
        assert!(out.contains(expected), "{item}: {out}");
    }

    // Conditional `{self as Alias}` under unknown cfg (build.rs) must still fail closed.
    let err = failure(query(root, "use facade::CondSelfOnly;", &[]));
    assert!(
        err.contains("has no link") || err.contains("unavailable"),
        "{err}"
    );
}

#[test]
fn macro_use_shadows_local_impl_only_macros_and_fails_closed() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        r#"
pub struct Dummy;
pub mod inner {
    pub struct Shadow { pub from_inner: bool }
}
macro_rules! gen_it {
    () => { impl Dummy {} };
}
#[macro_use]
mod override_mac {
    macro_rules! gen_it {
        () => {
            #[doc(hidden)]
            pub struct Shadow { pub from_macro: bool }
        };
    }
}
gen_it!();
#[doc(no_inline)]
pub use inner::*;
"#,
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check(s: dep::Shadow) -> bool { s.from_macro }\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let err = failure(query(root, "use dep::Shadow;", &[]));
    assert!(
        !err.contains("from_inner") && err.contains("incomplete"),
        "{err}"
    );
}

#[test]
fn hyphen_prefixed_sibling_crates_keep_independent_doc_caches() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"foo\", \"foo-bar\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "foo",
        "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct Alpha;\n",
    );
    member(
        root,
        "foo-bar",
        "[package]\nname = \"foo-bar\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct Beta;\n",
    );
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfoo = { path = \"../foo\" }\nfoo_bar = { package = \"foo-bar\", path = \"../foo-bar\" }\n",
        "pub fn check(_: foo::Alpha, _: foo_bar::Beta) {}\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    // Cold document `foo`, then document `foo-bar`, then re-query `foo`.
    let first = success(query(root, "use foo::Alpha;", &[]));
    let first_md = paths(&first, "markdown: ").remove(0);
    let mtime_before = fs::metadata(&first_md).unwrap().modified().unwrap();

    let sibling = success(query(root, "use foo_bar::Beta;", &[]));
    assert!(sibling.contains("pub struct Beta"), "{sibling}");

    let second_out = query(root, "use foo::Alpha;", &[]);
    let second_stderr = String::from_utf8_lossy(&second_out.stderr).into_owned();
    let second = success(second_out);
    assert!(second.contains("pub struct Alpha"), "{second}");
    assert!(
        !second_stderr.contains("Documenting foo"),
        "expected cached hit for `foo`, stderr:\n{second_stderr}"
    );
    assert_eq!(
        fs::metadata(&first_md).unwrap().modified().unwrap(),
        mtime_before
    );
}

#[test]
fn source_replaced_vendor_manifest_edit_invalidates_session_cache() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "vendor/myvend-0.1.0",
        "[package]\nname = \"myvend\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "pub struct Alpha;\n",
    );
    fs::write(
        root.join("vendor/myvend-0.1.0/.cargo-checksum.json"),
        r#"{"package":null,"files":{}}"#,
    )
    .unwrap();
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmyvend = \"0.1.0\"\n",
        "",
    );
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = {:?}\n",
            root.join("vendor")
        ),
    )
    .unwrap();
    success(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let first = success(query(root, "use myvend::Alpha;", &[]));
    assert!(first.contains("pub struct Alpha"), "{first}");

    // Edit vendored crate's Cargo.toml without touching Cargo.lock.
    fs::write(
        root.join("vendor/myvend-0.1.0/Cargo.toml"),
        "[package]\nname = \"myvend\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nname = \"renamed_vend\"\n",
    )
    .unwrap();
    let renamed = success(query(root, "use renamed_vend::Alpha;", &[]));
    assert!(renamed.contains("pub struct Alpha"), "{renamed}");
}

#[test]
fn inline_module_with_path_attribute_does_not_probe_unremapped_submodule_source() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        root,
        "dep",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        r#"
pub mod inner {
    pub struct Target { pub from_inner: bool }
}
#[path = "foo/bar.rs"]
pub mod decoy;

#[path = "custom"]
pub mod foo {
    mod bar;
    #[doc(hidden)]
    pub use bar::*;
    #[doc(no_inline)]
    pub use crate::inner::*;
}
"#,
    );
    fs::create_dir_all(root.join("dep/src/foo")).unwrap();
    fs::create_dir_all(root.join("dep/src/custom")).unwrap();
    fs::write(root.join("dep/src/foo/bar.rs"), "pub struct Unrelated;\n").unwrap();
    fs::write(
        root.join("dep/src/custom/bar.rs"),
        "pub struct Target { pub from_custom: bool }\n",
    )
    .unwrap();
    member(
        root,
        "app",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        "pub fn check(_: dep::decoy::Unrelated) {}\n",
    );
    success(
        Command::new("cargo")
            .args(["check", "--offline", "-p", "app"])
            .current_dir(root)
            .output()
            .unwrap(),
    );

    let err = failure(query(root, "use dep::foo::Target;", &[]));
    assert!(
        err.contains("glob omitted from rustdoc")
            || err.contains("incomplete")
            || err.contains("unavailable"),
        "{err}"
    );
}
