use crate::imports::identifier_key;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Section {
    Declaration,
    Doc,
    AliasedType,
    Fields,
    Variants,
    RequiredAssociatedConsts,
    ProvidedAssociatedConsts,
    RequiredAssociatedTypes,
    ProvidedAssociatedTypes,
    RequiredMethods,
    ProvidedMethods,
    Implementations,
    DerefMethods,
    TraitImplementations,
    AutoTraitImplementations,
    BlanketImplementations,
    DynCompatibility,
    ForeignImpls,
    Implementors,
    AutoImplementors,
    Reexports,
    Modules,
    Macros,
    Structs,
    Enums,
    Unions,
    Traits,
    TraitAliases,
    Functions,
    Types,
    Constants,
    Statics,
    Derives,
    Attributes,
    ForeignTypes,
    ExternCrates,
    Primitives,
    Keywords,
    AttributeDocs,
}

const REQUIRED_SECTIONS: &[Section] = &[
    Section::RequiredAssociatedConsts,
    Section::RequiredAssociatedTypes,
    Section::RequiredMethods,
];

const PROVIDED_SECTIONS: &[Section] = &[
    Section::ProvidedAssociatedConsts,
    Section::ProvidedAssociatedTypes,
    Section::ProvidedMethods,
];

const MODULE_ITEM_SECTIONS: &[Section] = &[
    Section::Reexports,
    Section::Modules,
    Section::Macros,
    Section::Structs,
    Section::Enums,
    Section::Unions,
    Section::Traits,
    Section::TraitAliases,
    Section::Functions,
    Section::Types,
    Section::Constants,
    Section::Statics,
    Section::Derives,
    Section::Attributes,
    Section::ForeignTypes,
    Section::ExternCrates,
    Section::Primitives,
    Section::Keywords,
    Section::AttributeDocs,
];

impl Section {
    pub(crate) const fn canonical_name(self) -> &'static str {
        match self {
            Self::Declaration => "declaration",
            Self::Doc => "doc",
            Self::AliasedType => "aliased-type",
            Self::Fields => "fields",
            Self::Variants => "variants",
            Self::RequiredAssociatedConsts => "required-associated-consts",
            Self::ProvidedAssociatedConsts => "provided-associated-consts",
            Self::RequiredAssociatedTypes => "required-associated-types",
            Self::ProvidedAssociatedTypes => "provided-associated-types",
            Self::RequiredMethods => "required-methods",
            Self::ProvidedMethods => "provided-methods",
            Self::Implementations => "implementations",
            Self::DerefMethods => "deref-methods",
            Self::TraitImplementations => "trait-implementations",
            Self::AutoTraitImplementations => "auto-trait-implementations",
            Self::BlanketImplementations => "blanket-implementations",
            Self::DynCompatibility => "dyn-compatibility",
            Self::ForeignImpls => "foreign-impls",
            Self::Implementors => "implementors",
            Self::AutoImplementors => "auto-implementors",
            Self::Reexports => "reexports",
            Self::Modules => "modules",
            Self::Macros => "macros",
            Self::Structs => "structs",
            Self::Enums => "enums",
            Self::Unions => "unions",
            Self::Traits => "traits",
            Self::TraitAliases => "trait-aliases",
            Self::Functions => "functions",
            Self::Types => "types",
            Self::Constants => "constants",
            Self::Statics => "statics",
            Self::Derives => "derives",
            Self::Attributes => "attributes",
            Self::ForeignTypes => "foreign-types",
            Self::ExternCrates => "extern-crates",
            Self::Primitives => "primitives",
            Self::Keywords => "keywords",
            Self::AttributeDocs => "attribute-docs",
        }
    }

    pub(crate) fn from_rustdoc_id(id: &str) -> Option<Self> {
        if id == "deref-methods" || id.starts_with("deref-methods-") {
            return Some(Self::DerefMethods);
        }
        match strip_numeric_id_suffix(id) {
            "aliased-type" => Some(Self::AliasedType),
            "fields" => Some(Self::Fields),
            "variants" => Some(Self::Variants),
            "required-associated-consts" => Some(Self::RequiredAssociatedConsts),
            "provided-associated-consts" => Some(Self::ProvidedAssociatedConsts),
            "required-associated-types" => Some(Self::RequiredAssociatedTypes),
            "provided-associated-types" => Some(Self::ProvidedAssociatedTypes),
            "required-methods" => Some(Self::RequiredMethods),
            "provided-methods" => Some(Self::ProvidedMethods),
            "implementations" => Some(Self::Implementations),
            "trait-implementations" => Some(Self::TraitImplementations),
            "synthetic-implementations" => Some(Self::AutoTraitImplementations),
            "blanket-implementations" => Some(Self::BlanketImplementations),
            "dyn-compatibility" | "object-safety" => Some(Self::DynCompatibility),
            "foreign-impls" => Some(Self::ForeignImpls),
            "implementors" => Some(Self::Implementors),
            "synthetic-implementors" => Some(Self::AutoImplementors),
            "reexports" => Some(Self::Reexports),
            "modules" => Some(Self::Modules),
            "macros" => Some(Self::Macros),
            "structs" => Some(Self::Structs),
            "enums" => Some(Self::Enums),
            "unions" => Some(Self::Unions),
            "traits" => Some(Self::Traits),
            "trait-aliases" => Some(Self::TraitAliases),
            "functions" => Some(Self::Functions),
            "types" => Some(Self::Types),
            "constants" => Some(Self::Constants),
            "statics" => Some(Self::Statics),
            "derives" => Some(Self::Derives),
            "attributes" => Some(Self::Attributes),
            "foreign-types" => Some(Self::ForeignTypes),
            "extern-crates" => Some(Self::ExternCrates),
            "primitives" => Some(Self::Primitives),
            "keywords" => Some(Self::Keywords),
            "attribute-docs" => Some(Self::AttributeDocs),
            _ => None,
        }
    }
}

pub(crate) fn parse_selector(token: &str) -> Result<&'static [Section], String> {
    match token {
        "declaration" => Ok(&[Section::Declaration]),
        "doc" => Ok(&[Section::Doc]),
        "aliased-type" => Ok(&[Section::AliasedType]),
        "fields" => Ok(&[Section::Fields]),
        "variants" => Ok(&[Section::Variants]),
        "required" => Ok(REQUIRED_SECTIONS),
        "provided" => Ok(PROVIDED_SECTIONS),
        "required-associated-consts" => Ok(&[Section::RequiredAssociatedConsts]),
        "provided-associated-consts" => Ok(&[Section::ProvidedAssociatedConsts]),
        "required-associated-types" => Ok(&[Section::RequiredAssociatedTypes]),
        "provided-associated-types" => Ok(&[Section::ProvidedAssociatedTypes]),
        "required-methods" => Ok(&[Section::RequiredMethods]),
        "provided-methods" => Ok(&[Section::ProvidedMethods]),
        "implementations" => Ok(&[Section::Implementations]),
        "deref-methods" => Ok(&[Section::DerefMethods]),
        "trait-implementations" => Ok(&[Section::TraitImplementations]),
        "auto-trait-implementations" => Ok(&[Section::AutoTraitImplementations]),
        "blanket-implementations" => Ok(&[Section::BlanketImplementations]),
        "dyn-compatibility" => Ok(&[Section::DynCompatibility]),
        "foreign-impls" => Ok(&[Section::ForeignImpls]),
        "implementors" => Ok(&[Section::Implementors]),
        "auto-implementors" => Ok(&[Section::AutoImplementors]),
        "items" => Ok(MODULE_ITEM_SECTIONS),
        "reexports" => Ok(&[Section::Reexports]),
        "modules" => Ok(&[Section::Modules]),
        "macros" => Ok(&[Section::Macros]),
        "structs" => Ok(&[Section::Structs]),
        "enums" => Ok(&[Section::Enums]),
        "unions" => Ok(&[Section::Unions]),
        "traits" => Ok(&[Section::Traits]),
        "trait-aliases" => Ok(&[Section::TraitAliases]),
        "functions" => Ok(&[Section::Functions]),
        "types" => Ok(&[Section::Types]),
        "constants" => Ok(&[Section::Constants]),
        "statics" => Ok(&[Section::Statics]),
        "derives" => Ok(&[Section::Derives]),
        "attributes" => Ok(&[Section::Attributes]),
        "foreign-types" => Ok(&[Section::ForeignTypes]),
        "extern-crates" => Ok(&[Section::ExternCrates]),
        "primitives" => Ok(&[Section::Primitives]),
        "keywords" => Ok(&[Section::Keywords]),
        "attribute-docs" => Ok(&[Section::AttributeDocs]),
        _ => Err(format!(
            "unknown section '{token}'; valid sections:\n{}",
            valid_sections_help()
        )),
    }
}

pub(crate) fn valid_sections_help() -> &'static str {
    "  core:            declaration, doc\n\
     \x20 type structure:  fields, variants, aliased-type\n\
     \x20 implementations: implementations, deref-methods, trait-implementations,\n\
     \x20                  auto-trait-implementations, blanket-implementations\n\
     \x20 traits:          required (required-associated-consts, required-associated-types,\n\
     \x20                  required-methods), provided (provided-associated-consts,\n\
     \x20                  provided-associated-types, provided-methods), dyn-compatibility,\n\
     \x20                  foreign-impls, implementors, auto-implementors\n\
     \x20 modules:         items (reexports, modules, macros, structs, enums, unions, traits,\n\
     \x20                  trait-aliases, functions, types, constants, statics, derives,\n\
     \x20                  attributes, foreign-types, extern-crates, primitives, keywords,\n\
     \x20                  attribute-docs)"
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SectionFilter {
    pub(crate) include: Option<BTreeSet<Section>>,
    pub(crate) exclude: BTreeSet<Section>,
    pub(crate) members: Vec<String>,
    pub(crate) signatures_only: bool,
}

impl SectionFilter {
    pub(crate) fn add_include(&mut self, sections: &[Section]) {
        self.include
            .get_or_insert_with(BTreeSet::new)
            .extend(sections.iter().copied());
    }

    pub(crate) fn add_exclude(&mut self, sections: &[Section]) {
        self.exclude.extend(sections.iter().copied());
    }

    pub(crate) fn add_members(&mut self, members: &[String]) {
        for member in members {
            let key = identifier_key(member);
            if !self
                .members
                .iter()
                .any(|existing| identifier_key(existing) == key)
            {
                self.members.push(member.clone());
            }
        }
    }

    pub(crate) fn has_members(&self) -> bool {
        !self.members.is_empty()
    }

    pub(crate) fn is_filtered(&self) -> bool {
        self.include.is_some()
            || !self.exclude.is_empty()
            || !self.members.is_empty()
            || self.signatures_only
    }

    pub(crate) fn includes(&self, section: Section) -> bool {
        if self.signatures_only && section == Section::Doc {
            return false;
        }
        if self.exclude.contains(&section) {
            return false;
        }
        self.include
            .as_ref()
            .is_none_or(|include| include.contains(&section))
    }

    pub(crate) fn includes_unknown(&self) -> bool {
        self.include.is_none()
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if !self.members.is_empty() && (self.include.is_some() || !self.exclude.is_empty()) {
            return Err(
                "--member cannot be combined with --section, --exclude, or --no-blanket"
                    .to_string(),
            );
        }
        if self.signatures_only
            && self
                .include
                .as_ref()
                .is_some_and(|include| include.contains(&Section::Doc))
        {
            return Err(
                "--signatures-only omits docblocks and cannot be combined with --section doc"
                    .to_string(),
            );
        }
        if let Some(include) = &self.include
            && include.iter().all(|section| !self.includes(*section))
        {
            return Err("--exclude removes all sections selected by --section".to_string());
        }
        Ok(())
    }
}

pub(crate) fn strip_numeric_id_suffix(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((prefix, suffix))
            if !prefix.is_empty()
                && !suffix.is_empty()
                && suffix.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            prefix
        }
        _ => id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_names_round_trip_through_parse_selector() {
        let all = [
            Section::Declaration,
            Section::Doc,
            Section::AliasedType,
            Section::Fields,
            Section::Variants,
            Section::RequiredAssociatedConsts,
            Section::ProvidedAssociatedConsts,
            Section::RequiredAssociatedTypes,
            Section::ProvidedAssociatedTypes,
            Section::RequiredMethods,
            Section::ProvidedMethods,
            Section::Implementations,
            Section::DerefMethods,
            Section::TraitImplementations,
            Section::AutoTraitImplementations,
            Section::BlanketImplementations,
            Section::DynCompatibility,
            Section::ForeignImpls,
            Section::Implementors,
            Section::AutoImplementors,
            Section::Reexports,
            Section::Modules,
            Section::Macros,
            Section::Structs,
            Section::Enums,
            Section::Unions,
            Section::Traits,
            Section::TraitAliases,
            Section::Functions,
            Section::Types,
            Section::Constants,
            Section::Statics,
            Section::Derives,
            Section::Attributes,
            Section::ForeignTypes,
            Section::ExternCrates,
            Section::Primitives,
            Section::Keywords,
            Section::AttributeDocs,
        ];
        for section in all {
            assert_eq!(
                parse_selector(section.canonical_name()).unwrap(),
                &[section]
            );
        }
    }

    #[test]
    fn composite_groups_expand_to_expected_leaves() {
        assert_eq!(parse_selector("required").unwrap(), REQUIRED_SECTIONS);
        assert_eq!(parse_selector("provided").unwrap(), PROVIDED_SECTIONS);
        assert_eq!(parse_selector("items").unwrap(), MODULE_ITEM_SECTIONS);
        let error = parse_selector("unknown-section").unwrap_err();
        assert!(error.contains("unknown section 'unknown-section'"));
        assert!(error.contains("declaration"));
    }

    #[test]
    fn maps_rustdoc_ids_including_deduplicated_and_dynamic_ids() {
        assert_eq!(
            Section::from_rustdoc_id("deref-methods-%5BT%5D"),
            Some(Section::DerefMethods)
        );
        assert_eq!(
            Section::from_rustdoc_id("deref-methods"),
            Some(Section::DerefMethods)
        );
        assert_eq!(
            Section::from_rustdoc_id("functions-1"),
            Some(Section::Functions)
        );
        assert_eq!(
            Section::from_rustdoc_id("reexports-2"),
            Some(Section::Reexports)
        );
        assert_eq!(
            Section::from_rustdoc_id("synthetic-implementations"),
            Some(Section::AutoTraitImplementations)
        );
        assert_eq!(
            Section::from_rustdoc_id("synthetic-implementors"),
            Some(Section::AutoImplementors)
        );
        assert_eq!(
            Section::from_rustdoc_id("object-safety"),
            Some(Section::DynCompatibility)
        );
        assert_eq!(
            Section::from_rustdoc_id("dyn-compatibility"),
            Some(Section::DynCompatibility)
        );
        assert_eq!(
            Section::from_rustdoc_id("aliased-type"),
            Some(Section::AliasedType)
        );
        assert_eq!(Section::from_rustdoc_id("fields"), Some(Section::Fields));
        assert_eq!(
            Section::from_rustdoc_id("variants"),
            Some(Section::Variants)
        );
        assert_eq!(
            Section::from_rustdoc_id("required-associated-consts"),
            Some(Section::RequiredAssociatedConsts)
        );
        assert_eq!(
            Section::from_rustdoc_id("provided-associated-consts"),
            Some(Section::ProvidedAssociatedConsts)
        );
        assert_eq!(
            Section::from_rustdoc_id("required-associated-types"),
            Some(Section::RequiredAssociatedTypes)
        );
        assert_eq!(
            Section::from_rustdoc_id("provided-associated-types"),
            Some(Section::ProvidedAssociatedTypes)
        );
        assert_eq!(
            Section::from_rustdoc_id("required-methods"),
            Some(Section::RequiredMethods)
        );
        assert_eq!(
            Section::from_rustdoc_id("provided-methods"),
            Some(Section::ProvidedMethods)
        );
        assert_eq!(
            Section::from_rustdoc_id("implementations"),
            Some(Section::Implementations)
        );
        assert_eq!(
            Section::from_rustdoc_id("trait-implementations"),
            Some(Section::TraitImplementations)
        );
        assert_eq!(
            Section::from_rustdoc_id("blanket-implementations"),
            Some(Section::BlanketImplementations)
        );
        assert_eq!(
            Section::from_rustdoc_id("foreign-impls"),
            Some(Section::ForeignImpls)
        );
        assert_eq!(
            Section::from_rustdoc_id("implementors"),
            Some(Section::Implementors)
        );
        for (id, expected) in [
            ("modules", Section::Modules),
            ("macros", Section::Macros),
            ("structs", Section::Structs),
            ("enums", Section::Enums),
            ("unions", Section::Unions),
            ("traits", Section::Traits),
            ("trait-aliases", Section::TraitAliases),
            ("types", Section::Types),
            ("constants", Section::Constants),
            ("statics", Section::Statics),
            ("derives", Section::Derives),
            ("attributes", Section::Attributes),
            ("foreign-types", Section::ForeignTypes),
            ("extern-crates", Section::ExternCrates),
            ("primitives", Section::Primitives),
            ("keywords", Section::Keywords),
            ("attribute-docs", Section::AttributeDocs),
        ] {
            assert_eq!(Section::from_rustdoc_id(id), Some(expected));
        }
        assert_eq!(Section::from_rustdoc_id("future-section"), None);
        assert_eq!(strip_numeric_id_suffix("-1"), "-1");
        assert_eq!(strip_numeric_id_suffix("foo-"), "foo-");
    }

    #[test]
    fn filter_algebra_and_validation_work_as_expected() {
        let empty = SectionFilter::default();
        assert!(!empty.is_filtered());
        assert!(empty.includes(Section::Declaration));
        assert!(empty.includes(Section::Doc));
        assert!(empty.includes_unknown());
        assert!(empty.validate().is_ok());

        let mut composed = SectionFilter::default();
        composed.add_include(parse_selector("items").unwrap());
        composed.add_exclude(&[Section::Constants]);
        assert!(composed.is_filtered());
        assert!(composed.includes(Section::Structs));
        assert!(!composed.includes(Section::Constants));
        assert!(!composed.includes(Section::Doc));
        assert!(!composed.includes_unknown());
        assert!(composed.validate().is_ok());

        let mut emptied = SectionFilter::default();
        emptied.add_include(&[Section::BlanketImplementations]);
        emptied.add_exclude(&[Section::BlanketImplementations]);
        assert!(
            emptied
                .validate()
                .unwrap_err()
                .contains("--exclude removes all sections")
        );

        let mut sig_only_doc = SectionFilter {
            signatures_only: true,
            ..Default::default()
        };
        assert!(sig_only_doc.is_filtered());
        assert!(!sig_only_doc.includes(Section::Doc));
        assert!(sig_only_doc.includes(Section::Implementations));
        assert!(sig_only_doc.includes_unknown());
        assert!(sig_only_doc.validate().is_ok());

        sig_only_doc.add_include(&[Section::Declaration, Section::Doc]);
        assert!(
            sig_only_doc
                .validate()
                .unwrap_err()
                .contains("--signatures-only omits docblocks")
        );

        let mut member_filter = SectionFilter::default();
        member_filter.add_members(&["r#match".into(), "match".into(), "new".into()]);
        assert!(member_filter.has_members());
        assert!(member_filter.is_filtered());
        assert_eq!(member_filter.members, vec!["r#match", "new"]);
        assert!(member_filter.validate().is_ok());
        member_filter.signatures_only = true;
        assert!(member_filter.validate().is_ok());

        let mut with_section = member_filter.clone();
        with_section.add_include(&[Section::Implementations]);
        assert!(
            with_section
                .validate()
                .unwrap_err()
                .contains("--member cannot be combined")
        );

        let mut with_exclude = member_filter;
        with_exclude.add_exclude(&[Section::BlanketImplementations]);
        assert!(
            with_exclude
                .validate()
                .unwrap_err()
                .contains("--member cannot be combined")
        );
    }
}
