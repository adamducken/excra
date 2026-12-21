use crate::sections::{self, Section, SectionFilter};
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct FeatureSelection {
    pub(crate) features: Vec<String>,
    pub(crate) all_features: bool,
    pub(crate) no_default_features: bool,
}

impl FeatureSelection {
    pub(crate) fn cargo_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.features.is_empty() {
            args.push("--features".to_string());
            args.push(self.features.join(","));
        }
        if self.all_features {
            args.push("--all-features".to_string());
        }
        if self.no_default_features {
            args.push("--no-default-features".to_string());
        }
        args
    }

    pub(crate) fn is_default(&self) -> bool {
        self.features.is_empty() && !self.all_features && !self.no_default_features
    }

    pub(crate) fn label(&self) -> String {
        if self.is_default() {
            "default".to_string()
        } else {
            self.cargo_args().join(" ")
        }
    }
}

#[derive(Debug)]
pub(crate) struct Args {
    pub(crate) root: PathBuf,
    pub(crate) use_line: String,
    pub(crate) package: Option<String>,
    pub(crate) target: Option<String>,
    pub(crate) consumer: Option<Consumer>,
    pub(crate) include_dev: bool,
    pub(crate) include_build: bool,
    pub(crate) all_markdown: bool,
    pub(crate) section_filter: SectionFilter,
    pub(crate) feature_selection: FeatureSelection,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Consumer {
    Library,
    Binary,
}

#[derive(Debug)]
pub(crate) enum ParsedCommand {
    Run(Box<Args>),
    Help,
    Skill,
}

pub(crate) fn parse_command() -> Result<ParsedCommand, String> {
    parse_command_from(env::args_os().skip(1))
}

fn parse_command_from(args: impl IntoIterator<Item = OsString>) -> Result<ParsedCommand, String> {
    let mut root = PathBuf::from(".");
    let mut package = None;
    let mut target = None;
    let mut consumer = None;
    let mut include_dev = false;
    let mut include_build = false;
    let mut all_markdown = false;
    let mut section_filter = SectionFilter::default();
    let mut feature_selection = FeatureSelection::default();
    let mut use_line = None;
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--root") => {
                let Some(value) = args.next() else {
                    return Err("--root requires PATH".to_string());
                };
                root = PathBuf::from(value);
            }
            Some("--target") => {
                let Some(value) = args.next() else {
                    return Err("--target requires TRIPLE".to_string());
                };
                target = Some(unicode_value(value, "--target value")?);
            }
            Some("--consumer") => {
                consumer = Some(match args.next().as_deref().and_then(OsStr::to_str) {
                    Some("lib") => Consumer::Library,
                    Some("bin") => Consumer::Binary,
                    _ => return Err("--consumer requires lib or bin".into()),
                });
            }
            Some("--package" | "-p") => {
                let Some(value) = args.next() else {
                    return Err("--package requires NAME_OR_ID".to_string());
                };
                package = Some(unicode_value(value, "--package value")?);
            }
            Some("--features") => {
                let Some(value) = args.next() else {
                    return Err("--features requires FEATURES".to_string());
                };
                let value = unicode_value(value, "--features value")?;
                let features = value
                    .split([',', ' '])
                    .filter(|feature| !feature.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>();
                if features.is_empty() {
                    return Err("--features requires at least one feature".to_string());
                }
                feature_selection.features.extend(features);
            }
            Some("--all-features") => feature_selection.all_features = true,
            Some("--no-default-features") => feature_selection.no_default_features = true,
            Some("--include-dev") => include_dev = true,
            Some("--include-build") => include_build = true,
            Some("--all-markdown") => all_markdown = true,
            Some("--section") => {
                let Some(value) = args.next() else {
                    return Err("--section requires SECTIONS".to_string());
                };
                let value = unicode_value(value, "--section value")?;
                let parsed = parse_section_list(&value, "--section")?;
                section_filter.add_include(&parsed);
            }
            Some("--exclude") => {
                let Some(value) = args.next() else {
                    return Err("--exclude requires SECTIONS".to_string());
                };
                let value = unicode_value(value, "--exclude value")?;
                let parsed = parse_section_list(&value, "--exclude")?;
                section_filter.add_exclude(&parsed);
            }
            Some("--member") => {
                let Some(value) = args.next() else {
                    return Err("--member requires MEMBER".to_string());
                };
                let value = unicode_value(value, "--member value")?;
                let parsed = parse_member_list(&value)?;
                section_filter.add_members(&parsed);
            }
            Some("--signatures-only") => section_filter.signatures_only = true,
            Some("--no-blanket") => {
                section_filter.add_exclude(&[Section::BlanketImplementations]);
            }
            Some("--skill") => return Ok(ParsedCommand::Skill),
            Some("-h" | "--help") => return Ok(ParsedCommand::Help),
            Some(option) if option.starts_with('-') => {
                return Err(format!("unknown argument: {option}\n{}", usage()));
            }
            Some(value) if use_line.is_none() => use_line = Some(value.to_string()),
            Some(other) => return Err(format!("unknown argument: {other}\n{}", usage())),
            None if starts_with_dash(&arg) => {
                return Err(format!(
                    "unknown non-Unicode argument: {}\n{}",
                    arg.to_string_lossy(),
                    usage()
                ));
            }
            None if use_line.is_none() => {
                return Err("use expression must be valid Unicode".to_string());
            }
            None => return Err("unexpected non-Unicode argument".to_string()),
        }
    }

    feature_selection.features.sort();
    feature_selection.features.dedup();
    section_filter.validate()?;
    let use_line = use_line.ok_or_else(usage)?;
    Ok(ParsedCommand::Run(Box::new(Args {
        root,
        use_line,
        package,
        target,
        consumer,
        include_dev,
        include_build,
        all_markdown,
        section_filter,
        feature_selection,
    })))
}

fn parse_section_list(value: &str, flag: &str) -> Result<Vec<Section>, String> {
    let mut parsed = Vec::new();
    for token in value.split([',', ' ']).filter(|token| !token.is_empty()) {
        parsed.extend_from_slice(sections::parse_selector(token)?);
    }
    if parsed.is_empty() {
        return Err(format!("{flag} requires at least one section"));
    }
    Ok(parsed)
}

fn parse_member_list(value: &str) -> Result<Vec<String>, String> {
    let mut parsed = Vec::new();
    for token in value
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|token| !token.is_empty())
    {
        if !is_valid_member_ident(token) {
            return Err(format!(
                "invalid member name '{token}': expected an exact Rust identifier"
            ));
        }
        parsed.push(token.to_string());
    }
    if parsed.is_empty() {
        return Err("--member requires at least one member name".to_string());
    }
    Ok(parsed)
}

fn is_valid_member_ident(token: &str) -> bool {
    if token.contains('/') || token.chars().any(char::is_whitespace) {
        return false;
    }
    if let Ok(ident) = syn::parse_str::<syn::Ident>(token) {
        let parsed = ident.to_string();
        return parsed == token
            || crate::imports::identifier_key(&parsed) == crate::imports::identifier_key(token);
    }
    !token.starts_with("r#")
        && syn::parse_str::<syn::Ident>(&format!("r#{token}")).is_ok_and(|ident| {
            let parsed = ident.to_string();
            parsed == format!("r#{token}")
                || crate::imports::identifier_key(&parsed) == crate::imports::identifier_key(token)
        })
}

fn unicode_value(value: OsString, label: &str) -> Result<String, String> {
    value
        .into_string()
        .map_err(|_| format!("{label} must be valid Unicode"))
}

fn starts_with_dash(value: &OsStr) -> bool {
    value.to_string_lossy().starts_with('-')
}

pub(crate) fn usage() -> String {
    format!(
        "usage: excra '<use crate_name::module::item;>' [--root PATH] [--package NAME_OR_ID] [--target TRIPLE] [--consumer lib|bin] [--features FEATURES] [--all-features] [--no-default-features] [--include-dev] [--include-build] [--all-markdown] [--member MEMBERS] [--section SECTIONS] [--exclude SECTIONS] [--signatures-only] [--no-blanket]\n\
         \x20 --skill            print agent instructions as Markdown\n\
         \x20 --consumer         select the library or binary of a package containing both a proc-macro and a binary\n\
         \x20 --include-dev      include direct dev-dependencies (excluded by default)\n\
         \x20 --include-build    include direct build-dependencies (excluded by default)\n\
         \x20 --all-markdown     convert every HTML API page of the requested crate to Markdown\n\
         \x20 --member           select exact inherent or trait method(s) on one owner with enclosing bounds (comma/space-separated, repeatable)\n\
         \x20 --section          include only the listed official rustdoc sections (comma/space-separated, repeatable)\n\
         \x20 --exclude          omit the listed official rustdoc sections from stdout (comma/space-separated, repeatable)\n\
         \x20 --signatures-only  omit docblocks and module item summaries, keeping declarations, signatures, and item links\n\
         \x20 --no-blanket       shorthand for --exclude blanket-implementations\n\
         \n\
         official rustdoc sections:\n{}",
        sections::valid_sections_help()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    fn args(values: &[&str]) -> Result<Args, String> {
        match parse_command_from(values.iter().map(OsString::from))? {
            ParsedCommand::Run(args) => Ok(*args),
            ParsedCommand::Help | ParsedCommand::Skill => Err("expected run command".to_string()),
        }
    }

    #[test]
    fn parses_target_and_dependency_context_flags() {
        let parsed = args(&[
            "use serde::Serialize;",
            "--root",
            "/tmp/project",
            "--package",
            "member_a",
            "--target",
            "wasm32-unknown-unknown",
            "--include-dev",
            "--include-build",
            "--all-markdown",
            "--no-blanket",
        ])
        .unwrap();

        assert_eq!(parsed.root, PathBuf::from("/tmp/project"));
        assert_eq!(parsed.use_line, "use serde::Serialize;");
        assert_eq!(parsed.package.as_deref(), Some("member_a"));
        assert_eq!(parsed.target.as_deref(), Some("wasm32-unknown-unknown"));
        assert!(parsed.include_dev);
        assert!(parsed.include_build);
        assert!(parsed.all_markdown);
        assert!(parsed.section_filter.is_filtered());
        assert!(
            !parsed
                .section_filter
                .includes(Section::BlanketImplementations)
        );
        assert!(parsed.section_filter.includes(Section::Implementations));
    }

    #[test]
    fn parses_section_exclude_and_signatures_only_flags() {
        let parsed = args(&[
            "use tokio::sync::Mutex;",
            "--section",
            "declaration,implementations",
            "--section",
            "required",
            "--exclude",
            "required-associated-consts",
            "--signatures-only",
        ])
        .unwrap();

        assert!(parsed.section_filter.signatures_only);
        assert!(parsed.section_filter.includes(Section::Declaration));
        assert!(parsed.section_filter.includes(Section::Implementations));
        assert!(parsed.section_filter.includes(Section::RequiredMethods));
        assert!(
            parsed
                .section_filter
                .includes(Section::RequiredAssociatedTypes)
        );
        assert!(
            !parsed
                .section_filter
                .includes(Section::RequiredAssociatedConsts)
        );
        assert!(!parsed.section_filter.includes(Section::Doc));
        assert!(
            !parsed
                .section_filter
                .includes(Section::TraitImplementations)
        );
    }

    #[test]
    fn rejects_invalid_or_contradictory_section_flags() {
        assert!(
            args(&["use serde::Serialize;", "--section"])
                .unwrap_err()
                .contains("--section requires SECTIONS")
        );
        assert!(
            args(&["use serde::Serialize;", "--exclude"])
                .unwrap_err()
                .contains("--exclude requires SECTIONS")
        );
        assert!(
            args(&["use serde::Serialize;", "--section", " , "])
                .unwrap_err()
                .contains("--section requires at least one section")
        );
        assert!(
            args(&["use serde::Serialize;", "--exclude", ","])
                .unwrap_err()
                .contains("--exclude requires at least one section")
        );
        assert!(
            args(&["use serde::Serialize;", "--section", "bogus"])
                .unwrap_err()
                .contains("unknown section 'bogus'")
        );
        assert!(
            args(&[
                "use serde::Serialize;",
                "--section",
                "blanket-implementations",
                "--no-blanket",
            ])
            .unwrap_err()
            .contains("--exclude removes all sections")
        );
        assert!(
            args(&[
                "use serde::Serialize;",
                "--section",
                "doc",
                "--signatures-only",
            ])
            .unwrap_err()
            .contains("--signatures-only omits docblocks")
        );
    }

    #[test]
    fn parses_and_validates_member_flags() {
        let parsed = args(&[
            "jiff::Timestamp",
            "--member",
            "from_second",
            "--member",
            "as_second,r#match type cafe\u{0301}",
            "--member",
            "match,café",
            "--signatures-only",
        ])
        .unwrap();
        assert_eq!(
            parsed.section_filter.members,
            vec![
                "from_second",
                "as_second",
                "r#match",
                "type",
                "cafe\u{0301}"
            ]
        );
        assert!(parsed.section_filter.has_members());
        assert!(parsed.section_filter.signatures_only);

        assert!(
            args(&["jiff::Timestamp", "--member"])
                .unwrap_err()
                .contains("--member requires MEMBER")
        );
        assert!(
            args(&["jiff::Timestamp", "--member", " , "])
                .unwrap_err()
                .contains("--member requires at least one member name")
        );
        for invalid in [
            "Foo::bar",
            "bar()",
            "123",
            "a-b",
            "foo*",
            "self",
            "Self",
            "regular/*x*/",
            "/*x*/regular",
            "regular//()",
            "regular//x",
            "\u{feff}regular",
        ] {
            assert!(
                args(&["jiff::Timestamp", "--member", invalid])
                    .unwrap_err()
                    .contains("invalid member name"),
                "{invalid}"
            );
        }
        assert!(
            args(&[
                "jiff::Timestamp",
                "--member",
                "from_second",
                "--section",
                "implementations",
            ])
            .unwrap_err()
            .contains("--member cannot be combined")
        );
        assert!(
            args(&["jiff::Timestamp", "--member", "from_second", "--no-blanket"])
                .unwrap_err()
                .contains("--member cannot be combined")
        );
    }

    #[test]
    fn parses_package_short_flag() {
        let parsed = args(&["use serde::Serialize;", "-p", "member_a"]).unwrap();

        assert_eq!(parsed.package.as_deref(), Some("member_a"));
    }

    #[test]
    fn parses_help_without_exiting() {
        assert!(matches!(
            parse_command_from([OsString::from("--help")]).unwrap(),
            ParsedCommand::Help
        ));
        assert!(matches!(
            parse_command_from([OsString::from("-h")]).unwrap(),
            ParsedCommand::Help
        ));
    }

    #[test]
    fn reports_missing_target_value() {
        assert!(
            args(&["use serde::Serialize;", "--target"])
                .unwrap_err()
                .contains("--target requires TRIPLE")
        );
    }

    #[test]
    fn reports_missing_package_value() {
        assert!(
            args(&["use serde::Serialize;", "--package"])
                .unwrap_err()
                .contains("--package requires NAME_OR_ID")
        );
        assert!(
            args(&["use serde::Serialize;", "-p"])
                .unwrap_err()
                .contains("--package requires NAME_OR_ID")
        );
    }

    #[test]
    fn reports_unknown_option_before_use_line() {
        let error = args(&["--bad"]).unwrap_err();

        assert_eq!(error, format!("unknown argument: --bad\n{}", usage()));
    }

    #[test]
    fn normalizes_cargo_feature_selection() {
        let parsed = args(&[
            "use serde::Serialize;",
            "--features",
            "z,a b",
            "--features",
            "a",
            "--all-features",
            "--no-default-features",
        ])
        .unwrap();

        assert_eq!(parsed.feature_selection.features, ["a", "b", "z"]);
        assert_eq!(
            parsed.feature_selection.cargo_args(),
            [
                "--features",
                "a,b,z",
                "--all-features",
                "--no-default-features"
            ]
        );
        assert_eq!(
            parsed.feature_selection.label(),
            "--features a,b,z --all-features --no-default-features"
        );
    }

    #[cfg(unix)]
    #[test]
    fn accepts_non_unicode_root_but_rejects_non_unicode_semantic_values() {
        let root = OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xff]);
        let parsed = parse_command_from([
            OsString::from("use serde::Serialize;"),
            OsString::from("--root"),
            root.clone(),
        ])
        .unwrap();
        let ParsedCommand::Run(parsed) = parsed else {
            panic!("expected run command");
        };
        assert_eq!(parsed.root, PathBuf::from(root));

        let error = parse_command_from([
            OsString::from("--target"),
            OsString::from_vec(vec![0xff]),
            OsString::from("use serde::Serialize;"),
        ])
        .unwrap_err();
        assert_eq!(error, "--target value must be valid Unicode");
    }
}
