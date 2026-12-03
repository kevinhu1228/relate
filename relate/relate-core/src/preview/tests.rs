use super::*;

#[test]
fn registry_names_are_unique_and_round_trip() {
    // The macro single-sources the variant list and the rows, so
    // exhaustiveness is a compile guarantee; these pin the rest: no
    // name spelled twice, every listed row's name parses back to its
    // variant, and every hidden row's name resolves through nothing
    // (ADR-0756: the scope answers exactly like an unknown name).
    let mut seen = std::collections::HashSet::new();
    for feature in PREVIEW_FEATURES.iter().copied() {
        let name = feature.kebab_name();
        assert!(seen.insert(name), "duplicate name {name}");
        let resolved = PreviewFeature::from_kebab_name(name);
        assert_eq!(
            resolved,
            (!feature.is_hidden()).then_some(feature),
            "{name}: hidden state and name resolution disagree"
        );
    }
    assert_eq!(PreviewFeature::from_kebab_name("nope"), None);
}

#[test]
fn gate_sites_never_repeat_within_a_row() {
    for feature in PREVIEW_FEATURES {
        let mut seen = std::collections::HashSet::new();
        for site in feature.gate_sites() {
            assert!(
                seen.insert(*site),
                "{} repeats {site:?}",
                feature.kebab_name()
            );
        }
    }
}

#[test]
fn every_declared_payload_less_site_is_enumerated() {
    // `GateSite::ALL` is the hand-maintained enumeration the audits
    // iterate; a declared payload-less site missing from it would
    // silently escape them. The payload-carrying sites are excluded —
    // their owner is `Parse` or `Detect` and they enumerate through
    // their own payload vocabularies.
    for feature in PREVIEW_FEATURES {
        for site in feature.gate_sites() {
            if matches!(site.owner(), GateOwner::Parse(_) | GateOwner::Detect(_)) {
                continue;
            }
            assert!(
                GateSite::ALL.contains(site),
                "{} declares {site:?}, which GateSite::ALL does not enumerate",
                feature.kebab_name()
            );
        }
    }
}

#[test]
fn parse_empty_and_unset_value_enable_nothing() {
    assert_eq!(PreviewFeatures::parse("").unwrap(), PreviewFeatures::none());
    assert_eq!(
        PreviewFeatures::parse("   ").unwrap(),
        PreviewFeatures::none()
    );
    for feature in PREVIEW_FEATURES {
        assert!(!PreviewFeatures::none().enabled(*feature));
    }
}

#[test]
fn parse_comma_lists_and_whitespace() {
    let features =
        PreviewFeatures::parse(" ontology,local-callables , mixed-label-syntax ").unwrap();
    assert!(features.enabled(PreviewFeature::Ontology));
    assert!(features.enabled(PreviewFeature::LocalCallables));
    assert!(features.enabled(PreviewFeature::MixedLabelSyntax));
    assert!(!features.enabled(PreviewFeature::PathConstruction));
    assert!(!features.enabled(PreviewFeature::ChronologicalComparisons));
    // A repeated name stays a plain enable, not an error.
    assert_eq!(
        PreviewFeatures::parse("ontology, ontology").unwrap(),
        PreviewFeatures::parse("ontology").unwrap(),
    );
}

#[test]
fn parse_unknown_name_fails_closed_naming_known_names() {
    let error = PreviewFeatures::parse("ontology,bogus").unwrap_err();
    assert!(matches!(error, Error::Semantic(_)), "{error}");
    let display = error.to_string();
    assert!(
        display.contains("unknown preview feature 'bogus'"),
        "{display}"
    );
    for feature in PREVIEW_FEATURES {
        let name = feature.kebab_name();
        // The one listing a user may read teaches listed names only
        // (ADR-0756): a hidden scope's name must not appear in it.
        if feature.is_hidden() {
            assert!(
                !display.contains(name),
                "{display} teaches the hidden name {name}"
            );
        } else {
            assert!(display.contains(name), "{display} misses {name}");
        }
    }
    // An empty segment is an unknown name, not a silent skip.
    let error = PreviewFeatures::parse("ontology,,local-callables").unwrap_err();
    assert!(
        error.to_string().contains("unknown preview feature ''"),
        "{}",
        error
    );
}

#[test]
fn hidden_names_resolve_through_no_source() {
    // ADR-0756: every hidden row's kebab name is unknown to the one
    // grammar all three carriers resolve through — the environment
    // variable, the store-committed list and the typed-surface
    // spellings alike — so no opt-in can enable the row. The refusal
    // echoes the name the caller wrote, as any unknown-name refusal
    // does, and never lists it among the known features.
    for feature in PreviewFeature::iter_hidden() {
        let name = feature.kebab_name();
        let error = PreviewFeatures::parse(name).unwrap_err();
        let display = error.to_string();
        assert!(
            display.contains(&format!("unknown preview feature '{name}'")),
            "{name}: {display}"
        );
        // The known-names list itself stays the sibling test's subject:
        // parse_unknown_name_fails_closed_naming_known_names pins every
        // listed name present and every hidden name absent over the whole
        // display — no weaker re-split here.
        let error = PreviewFeatures::from_names(STORE_CONFIG_FILE, [name]).unwrap_err();
        assert!(
            error.to_string().contains("unknown preview feature"),
            "{name}: {error}"
        );
    }
}

#[test]
fn parse_each_listed_name_enables_exactly_that_feature() {
    // Table-driven over the one registry: every listed row's name
    // parses to a set with exactly that row enabled, so a new row is
    // covered without a new test. (The `ontology` row is ADR-0378's
    // procedure-family exception to ADR-0371's syntax-only scope
    // policy; it needs no special case. Hidden rows are the
    // complement — their names parse to nothing, the test above.)
    for feature in PreviewFeature::iter_listed() {
        let enabled = PreviewFeatures::parse(feature.kebab_name()).unwrap();
        // Exactly that row, as set equality over the whole registry: the
        // enabled set's names are this row's name and nothing else's.
        let enabled_names: Vec<&str> = PREVIEW_FEATURES
            .iter()
            .filter(|other| enabled.enabled(**other))
            .map(|other| other.kebab_name())
            .collect();
        assert_eq!(enabled_names, [feature.kebab_name()]);
    }
}

#[test]
fn require_gates_with_the_authored_disabled_error() {
    let features = PreviewFeatures::parse("local-callables").unwrap();
    assert!(features.require(PreviewFeature::LocalCallables).is_ok());
    // A hidden row's gated construct fails closed with the row's own
    // sentence — naming the construct, never the scope or the opt-in
    // spelling (ADR-0756). The full rendered error is pinned for every
    // hidden row, exactly as a client reads it: one row, one oracle.
    for feature in PreviewFeature::iter_hidden() {
        let rendered = features.require(feature).unwrap_err().to_string();
        assert_eq!(
            rendered,
            format!("semantic error: {}", preview_feature_disabled_text(feature)),
            "{}",
            feature.kebab_name()
        );
        assert!(!rendered.contains("RELATE_PREVIEW"), "{rendered}");
        assert!(!rendered.contains(feature.kebab_name()), "{rendered}");
    }
    // The listed rows' disabled text is stable and teaches the opt-in.
    for feature in PreviewFeature::iter_listed() {
        let name = feature.kebab_name();
        let error = preview_feature_disabled(feature);
        assert!(
            error.to_string().ends_with(&format!(
                "preview feature '{name}' is not enabled: set RELATE_PREVIEW={name}"
            )),
            "{}",
            error
        );
    }
}

#[test]
fn the_sources_union_derives_additively_from_its_parts() {
    // ADR-0719: the parts are the stored fact and the union
    // derives — one feature per source stacks, and a part's
    // removal narrows the derived union the same open would
    // otherwise resolve. Each part is built in its own carrier's
    // shape: the variable parses its comma grammar, the
    // store-committed list arrives as names, the typed option as
    // an already-resolved set.
    let sources = PreviewSources {
        env: PreviewFeatures::parse("mixed-label-syntax").unwrap(),
        config: PreviewFeatures::from_names(STORE_CONFIG_FILE, ["ontology"]).unwrap(),
        option: PreviewFeatures::none().with_feature(PreviewFeature::LocalCallables),
    };
    let union = sources.union();
    // The union is exactly the parts' additive join, asserted over the
    // whole registry — never a hand-written subset of the features the
    // parts happen to carry.
    for feature in PREVIEW_FEATURES {
        assert_eq!(
            union.enabled(*feature),
            sources.env.enabled(*feature)
                || sources.config.enabled(*feature)
                || sources.option.enabled(*feature),
            "{}: the union must be exactly the parts' additive join",
            feature.kebab_name()
        );
    }
    // A feature no source carries is off, and an empty set of
    // sources derives nothing.
    assert!(!union.enabled(PreviewFeature::Float16CoordinateTypes));
    assert_eq!(PreviewSources::default().union(), PreviewFeatures::none());
    // The parts stay separable: each source reports only its own.
    assert!(sources.env.enabled(PreviewFeature::MixedLabelSyntax));
    assert!(!sources.env.enabled(PreviewFeature::Ontology));
    assert!(sources.config.enabled(PreviewFeature::Ontology));
}

#[test]
fn the_carriers_report_every_enabling_source_in_order() {
    // ADR-0719 decision 6: the provenance names exactly the enabling
    // carriers, in order — and none for a feature no source carries.
    let stacked = PreviewSources {
        env: PreviewFeatures::parse("ontology").unwrap(),
        option: PreviewFeatures::none().with_feature(PreviewFeature::Ontology),
        ..PreviewSources::default()
    };
    assert_eq!(
        stacked
            .carriers(PreviewFeature::Ontology)
            .collect::<Vec<_>>(),
        [PreviewSource::Env, PreviewSource::Option]
    );
    assert_eq!(
        stacked.carriers(PreviewFeature::PathConstruction).count(),
        0
    );
}

#[test]
fn from_names_resolves_each_name_without_the_comma_grammar() {
    // A list item is one name: a comma inside it is an unknown name,
    // never two features (ADR-0719 — the config's typed list).
    let error = PreviewFeatures::from_names("src", ["ontology,mixed-label-syntax"]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unknown preview feature 'ontology,mixed-label-syntax'"),
        "{error}"
    );
    // An empty name is unknown, not skipped; no names enable nothing.
    assert!(PreviewFeatures::from_names("src", [""]).is_err());
    assert_eq!(
        PreviewFeatures::from_names("src", []).unwrap(),
        PreviewFeatures::none()
    );
    assert!(
        PreviewFeatures::from_names("src", ["ontology", "mixed-label-syntax"])
            .unwrap()
            .enabled(PreviewFeature::MixedLabelSyntax)
    );
}
