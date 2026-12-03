//! Preview-feature gating for the Cypher dialect (ADR-0371).
//!
//! A preview feature is a Cypher language feature accepted into a CIP but
//! not yet part of the pinned dialect floor (the openCypher TCK pin).
//! `RELATE_PREVIEW` is the global opt-in: a comma-separated list of
//! kebab-case feature names, read once at `Database::open`. Unset or empty
//! means no preview features; an unknown name fails open with a loud usage
//! error naming the known names — never a silent ignore.
//!
//! Only syntax-extending features gate: a purely additive function name
//! never needs the opt-in, so it never lands in this registry. Four
//! gate classes are recorded exceptions. (a) ADR-0378, widened by
//! ADR-0593 and ADR-0741: a built-in surface whose contract tracks a
//! non-final external spec — the `ontology` row gates the
//! `db.ontology.*` procedure family, the `dbms.listCapabilities` row
//! `ontology.supported.version`, and, through the namespace registry's
//! one fixed-namespace → feature mapping, the `system_ontologies`
//! namespace's visibility. (b) ADR-0497: a
//! *name admission* gate — a function name an approved CIP adds that no
//! reference release ships, or one the corpus records as unreachable
//! (`coll-zip`, `coll-has`, `gql-stddev-aliases`). A name
//! gate hides a name; it never widens grammar, and its disabled form is the
//! registry's ordinary unknown-function rejection rather than the authored
//! error below: a name that must not exist cannot be named in an error
//! without advertising it. (c) ADR-0593: a fixed namespace's visibility —
//! the name-gate rule in namespace form, so a hidden database is
//! indistinguishable from an unknown one at every resolution site: listed
//! by no catalog, rejected by the site's own unknown-database path, never
//! the authored error. (d) ADR-0703: a *storage representation* — the
//! `vortex-store` row gates an experimental property store's attach at
//! `Database::open` itself, so its disabled form is not an error at all:
//! the default compact records answer unchanged, and no statement can ask
//! for the store by name. None of the exceptions is general — additive
//! function names and surfaces on our own pinned contract still never
//! gate. Each gated feature checks the gate where it would otherwise be
//! parsed or dispatched; while disabled a syntax or procedure-family check
//! fails with [`preview_feature_disabled`]'s authored error.
//!
//! The registry macro is the single source: variant, doc, and name are
//! declared once, and the macro emits every derivation — the enum, the
//! exhaustive `kebab_name`/`from_kebab_name` matches (coverage is a
//! compile guarantee), and [`PREVIEW_FEATURES`], the registry-order
//! enumeration every consumer iterates (with
//! [`PreviewFeature::iter_listed`] / [`PreviewFeature::iter_hidden`] as
//! its named partitions). A later feature PR adds its row here and gates
//! its syntax; nothing else names the feature.
//!
//! A row may declare itself hidden (ADR-0756): its name resolves through
//! no preview source — an opt-in naming it fails closed as an unknown
//! feature, and the known-names list renders listed rows only — while
//! its variant, name and gate sites stay, so the gate keeps failing
//! closed and un-hiding the row is the reopening. A hidden row's gated
//! construct fails with the row's own authored sentence, never the
//! opt-in error: a scope that must not be seen cannot be named in an
//! error without advertising it (ADR-0497's name-gate rule, in scope
//! form). The set of hidden rows is release state — it changes by row
//! edits, and no surface outside this registry enumerates it.

use crate::error_kinds::TckErrorClass;

use crate::Error;

/// One declaration list per closed payload vocabulary: the macro emits
/// the enum and its `ALL` enumeration from the same list, so a variant
/// cannot exist without its row in `ALL` and vice versa — the compile
/// guarantee the site audits rest on.
macro_rules! closed_vocabulary {
    ($name:ident, $doc:literal, [$($variant:ident),* $(,)?]) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($variant,)*
        }

        impl $name {
            /// Every variant, declaration order — derived from the same
            /// list as the enum, so a new variant joins it without a
            /// second edit.
            pub const ALL: &'static [$name] = &[$($name::$variant),*];
        }
    };
}

closed_vocabulary!(
    ParseOption,
    "The `ParseOptions` field a parse-site feature switches on, one \
     variant per option. The front applies each through one total `match`.",
    [
        ObfuscatedLiterals,
        MixedLabelSyntax,
        CypherAnnotations,
        PathConstruction
    ]
);

closed_vocabulary!(
    DetectorKind,
    "The front's AST detector a detected feature is checked by, one \
     variant per distinct detector. The front dispatches through one \
     total `match`.",
    [
        HybridSearch,
        LocalCallables,
        Float16,
        PathConstruction,
        Chronological,
    ]
);

/// Where in the pipeline a preview feature's gate is checked, for the
/// sites whose consumers a test can read. A feature gated where this
/// vocabulary cannot name the site (statement validation, run-time
/// evaluation, the executor's graph-type layer) declares
/// [`GateSite::GatedElsewhere`]; a row never declares no site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateSite {
    /// The lexer or parser decides it, through this parse option.
    ParseOption(ParseOption),
    /// The front's AST detector loop rejects the feature's syntax.
    AstDetector(DetectorKind),
    /// The graph-type family: the front's one graph-type walk reports the
    /// features a statement's graph-type bodies use, checked in the same
    /// admission loop.
    GraphTypeMembership,
    /// A function name is admitted or hidden by the function registry.
    NameAdmission,
    /// Procedure dispatch gates a built-in procedure family.
    ProcedureDispatch,
    /// The namespace registry hides a fixed namespace.
    Namespace,
    /// A `dbms.listCapabilities` row lists only while the opt-in is set —
    /// a row-content gate, not a call gate: the procedure stays callable
    /// and its always-on rows are unchanged.
    CapabilityListing,
    /// Gated at a site this vocabulary does not name; the row's own doc says
    /// where. Distinct from "ungated": an empty site list is rejected.
    GatedElsewhere,
}

/// Where a [`GateSite`]'s gate is checked — the closed owner vocabulary
/// each consumer matches once, so a new site names its consumer where
/// the site is declared and no consumer re-lists the sites it does not
/// own. The front owns the parse options, the AST detectors and the one
/// graph-type walk; everything else belongs to a consumer outside the
/// front (function admission, procedure dispatch, the namespace
/// mapping, the capability-row producer, the evaluator, the open-time
/// attach).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateOwner {
    /// [`GateSite::ParseOption`]'s owner.
    Parse(ParseOption),
    /// [`GateSite::AstDetector`]'s owner.
    Detect(DetectorKind),
    /// [`GateSite::GraphTypeMembership`]'s owner.
    GraphTypeWalk,
    /// An owner outside the front (the enum's doc names them).
    External,
}

impl GateSite {
    /// The site's owner: the one classification every consumer matches,
    /// so the front's totals and the facade's audits hold one stable
    /// match over this small vocabulary instead of re-listing the site
    /// subsets they do not act on.
    pub fn owner(self) -> GateOwner {
        match self {
            GateSite::ParseOption(option) => GateOwner::Parse(option),
            GateSite::AstDetector(kind) => GateOwner::Detect(kind),
            GateSite::GraphTypeMembership => GateOwner::GraphTypeWalk,
            GateSite::NameAdmission
            | GateSite::ProcedureDispatch
            | GateSite::Namespace
            | GateSite::CapabilityListing
            | GateSite::GatedElsewhere => GateOwner::External,
        }
    }

    /// Every payload-less site, one row per variant — the enumerable
    /// subset the audits iterate. The payload-carrying sites — those
    /// whose [`owner`](Self::owner) is `Parse` or `Detect` — enumerate
    /// through their own payload vocabularies
    /// ([`ParseOption::ALL`], [`DetectorKind::ALL`]); a new payload-less
    /// variant joins this list, and the registry's gate-site audit fails
    /// if a declared site is missing from it.
    pub const ALL: &'static [GateSite] = &[
        GateSite::GraphTypeMembership,
        GateSite::NameAdmission,
        GateSite::ProcedureDispatch,
        GateSite::Namespace,
        GateSite::CapabilityListing,
        GateSite::GatedElsewhere,
    ];
}

/// The one hidden-row projection, expanded from a registry row's
/// optional `hidden(<text>)` slot (ADR-0756): absent, the row is listed
/// (its name resolves through every preview source) and the projection
/// is `None`; present, the row is hidden and the literal is its
/// authored closed-gate sentence. The sentence's presence *is* the
/// hidden state — every derived fact (the row's `is_hidden`, its name
/// refusing to resolve) reads this one macro, so a row's visibility and
/// its closed form cannot drift.
macro_rules! row_closed_text {
    () => {
        None::<&'static str>
    };
    (hidden($text:literal)) => {
        Some($text)
    };
}

/// The one registry: each preview feature's variant, doc comment,
/// kebab-case `RELATE_PREVIEW` name, gate sites, and optional hidden
/// state are declared from this single list, so a variant cannot exist
/// without its name and vice versa — a forgotten row is a compile
/// error, not a runtime `expect`. Every other spelling of a feature
/// name derives from the enum's own accessors.
macro_rules! preview_feature_registry {
    ($(
        (
            $variant:ident,
            $doc:literal,
            $name:literal,
            [$($site:expr),* $(,)?]
            $(, hidden($hidden_text:literal))? $(,)?
        )
    ),* $(,)?) => {
        /// A gated preview Cypher feature. The table order is the
        /// registry order; rows are never renumbered, only appended.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum PreviewFeature {
            $(
                #[doc = $doc]
                $variant,
            )*
        }

        /// Every registered feature, registry order — the enumeration
        /// callers iterate instead of re-spelling the vocabulary.
        pub const PREVIEW_FEATURES: &[PreviewFeature] = &[$(PreviewFeature::$variant),*];

        /// The registry width bound: the bitset's `u32` holds every
        /// registered feature — a 33rd row is a compile error, not a
        /// runtime wrap.
        const _: () = assert!([$(stringify!($variant)),*].len() <= 32);

        // A row never declares no gate site: an empty list would conflate
        // "gated where the vocabulary cannot name it" (`GatedElsewhere`)
        // with "not gated".
        $(
            const _: () = assert!(
                ![$(stringify!($site)),*].is_empty(),
                concat!(stringify!($variant), " declares no gate site")
            );
        )*

        impl PreviewFeature {
            /// The feature's kebab-case `RELATE_PREVIEW` name. The
            /// exhaustive match is the compile guarantee the registry
            /// exists for — coverage cannot drift from the table.
            pub fn kebab_name(self) -> &'static str {
                match self {
                    $(PreviewFeature::$variant => $name,)*
                }
            }

            /// The pipeline sites that check this feature's gate.
            pub fn gate_sites(self) -> &'static [GateSite] {
                match self {
                    $(PreviewFeature::$variant => &[$($site),*],)*
                }
            }

            /// The feature for a kebab-case `RELATE_PREVIEW` name.
            /// `None` when `name` is not a registered feature, and for
            /// every hidden row's name (ADR-0756): a hidden scope
            /// resolves through no preview source, so its name answers
            /// exactly like an unknown one.
            pub fn from_kebab_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(PreviewFeature::$variant),)*
                    _ => None,
                }
                // ADR-0756: a hidden row's name resolves through nothing —
                // the one hidden-state read is the canonical projection,
                // consulted once here, not re-derived per arm.
                .filter(|feature| !feature.is_hidden())
            }

            /// Whether the row is hidden (ADR-0756): its name resolves
            /// through no preview source, and its gate stays closed with
            /// the row's own authored text. The variant, the name and
            /// the gate sites stay — un-hiding the row is the reopening.
            /// Derived from the row's closed-sentence projection: the
            /// sentence's presence is the hidden state, one projection of
            /// the row's `hidden(...)` slot.
            pub fn is_hidden(self) -> bool {
                self.hidden_closed_text().is_some()
            }

            /// The row's authored closed-gate sentence, carried only by
            /// a hidden row: its gated construct fails with this text,
            /// which names the construct — never the row's name and
            /// never the opt-in spelling, which would advertise a scope
            /// no source can name. `None` for a listed row, whose closed
            /// form is [`preview_feature_disabled_text`]'s opt-in error.
            /// Crate-internal: cross-crate readers render through
            /// [`preview_feature_disabled_text`], the one public
            /// spelling of the closed form.
            pub(crate) fn hidden_closed_text(self) -> Option<&'static str> {
                match self {
                    $(PreviewFeature::$variant => row_closed_text!($(hidden($hidden_text))?),)*
                }
            }
        }
    };
}

impl PreviewFeature {
    /// Every listed row, registry order (ADR-0756) — the enumeration the
    /// listing surfaces iterate (the fail-closed known-names list, the
    /// `SHOW SETTINGS` provenance rows): a hidden row resolves through no
    /// preview source, so its name is rendered by nothing that lists.
    /// Derived from the same `hidden(...)` declarations as
    /// [`PREVIEW_FEATURES`], never re-split at a consumer.
    pub fn iter_listed() -> impl Iterator<Item = PreviewFeature> {
        PREVIEW_FEATURES
            .iter()
            .copied()
            .filter(|feature| !feature.is_hidden())
    }

    /// Every hidden row, registry order (ADR-0756) — the complement of
    /// [`Self::iter_listed`], the enumeration this crate's hidden-side
    /// tests iterate. Same derivation, one partition. Test-only and
    /// crate-internal: no production consumer reads the hidden half
    /// (the listing surfaces iterate listed rows only), so it never
    /// compiles into the library build.
    #[cfg(test)]
    pub(crate) fn iter_hidden() -> impl Iterator<Item = PreviewFeature> {
        PREVIEW_FEATURES
            .iter()
            .copied()
            .filter(|feature| feature.is_hidden())
    }
}

preview_feature_registry! {
    (
        HybridSearch,
        "Hybrid search `COMBINE`: the SEARCH clause's nestable combined \
         source specification with weighted reciprocal rank fusion. \
         Hidden (ADR-0756): the scope name resolves through no preview \
         source, and a `COMBINE` statement fails closed with the row's \
         own sentence.",
        "hybrid-search",
        [GateSite::AstDetector(DetectorKind::HybridSearch)],
        hidden("the `COMBINE` search source is not supported"),
    ),
    (LocalCallables, "CIP-231 local callables: DEFINE PROCEDURE/FUNCTION, ADR-0382.", "local-callables", [GateSite::AstDetector(DetectorKind::LocalCallables)]),
    (
        GraphTypeOptProps,
        "Graph-type optional properties: a bare `ANY` value type in an \
         element type's property declarations. Hidden (ADR-0756): the \
         scope name resolves through no preview source, and the \
         construct fails closed with the row's own sentence.",
        "graph-type-opt-props",
        [GateSite::GraphTypeMembership],
        hidden("the optional element-type property (`:: ANY`) is not supported"),
    ),
    (
        GraphTypeDefaultValues,
        "Graph-type property default values: `DEFAULT ON COMMIT <value \
         expression>` on an element-type property. Hidden (ADR-0756): \
         the scope name resolves through no preview source, and the \
         construct fails closed with the row's own sentence.",
        "graph-type-default-values",
        [GateSite::GraphTypeMembership],
        hidden("the `DEFAULT ON COMMIT` element-type property default is not supported"),
    ),
    (
        GraphTypeImpliedLabels,
        "Graph-type implied labels that identify node element types \
         (inheritance). Hidden (ADR-0756): the scope name resolves \
         through no preview source, and the construct fails closed with \
         the row's own sentence.",
        "graph-type-implied-labels",
        [GateSite::GraphTypeMembership],
        hidden("an implied label naming a node element type (inheritance) is not supported"),
    ),
    (
        Ontology,
        "The ontology feature's whole dialect surface: the `db.ontology.*` procedures \
         (ADR-0378: the first non-syntax extension of ADR-0371's scope policy — the \
         family's contract tracks the non-final Ontology Graph Spec and CIP-287), the \
         `system_ontologies` namespace's visibility through the namespace registry's \
         mapping (ADR-0593 — the namespace exists to host this feature's stored \
         document, so its listing advertises the same non-final surface the procedures \
         do), and the `dbms.listCapabilities` row `ontology.supported.version` \
         (ADR-0741 — the supported-spec-version fact ontology tooling reads, absent \
         while the opt-in is off like every other surface of the feature). Row, \
         mapping and gates are removed once the spec and CIP-287 are final.",
        "ontology",
        [GateSite::ProcedureDispatch, GateSite::Namespace, GateSite::CapabilityListing]
    ),
    (
        ObfuscatedLiterals,
        "The Neo4j obfuscated literal `******`: parsed to a dummy `false` \
         for semantic analysis, never executed. Gates at the lexer, the one point the two \
         behaviors differ: enabled it lexes as a literal, disabled the stream is the ordinary \
         `*` tokens and the parser's own syntax error -- Neo4j's disabled form is a syntax \
         error, not ADR-0371's authored preview error, so the gate never reaches the front \
         detector loop (the registry names no detector site for it). Hidden (ADR-0756): \
         the scope name resolves through no preview source; the closed form is already \
         the syntax error, so the row's sentence below is never rendered.",
        "obfuscated-literals",
        [GateSite::ParseOption(ParseOption::ObfuscatedLiterals)],
        hidden("the `******` obfuscated literal is not supported"),
    ),
    (
        MixedLabelSyntax,
        "Neo4j's mixed-label-syntax extra semantic feature: legacy \
         colon-conjunction, GQL label-expression symbols and the `IS` introducer may mix \
         across the label expressions of one clause (gates at parse, threaded to the parser \
         as `ParseOptions`; mixing inside ONE label expression stays rejected).",
        "mixed-label-syntax",
        [GateSite::ParseOption(ParseOption::MixedLabelSyntax)]
    ),
    (
        Float16CoordinateTypes,
        "The FLOAT16/BFLOAT16 vector coordinate types (ADR-0464), mirroring \
         Neo4j's own configuration toggle: the types in a \
         `VECTOR<…>` type expression and the `vector(<list>, <dim>, <type>)` constructor. \
         Detected on the parsed AST. Hidden (ADR-0756): the scope name resolves \
         through no preview source, and the construct fails closed with the \
         row's own sentence.",
        "float16-coordinate-types",
        [GateSite::AstDetector(DetectorKind::Float16)],
        hidden("the FLOAT16/BFLOAT16 vector coordinate types are not supported"),
    ),
    (
        ChronologicalComparisons,
        "Cypher 25's four chronological comparison operators \
         (`a IS [NOT] BEFORE | AFTER | SAME INSTANT | SAME REPRESENTATION b`), mirroring \
         Neo4j's own toggle. Detected on the \
         parsed AST. Hidden (ADR-0756): the scope name resolves through no \
         preview source, and the construct fails closed with the row's own \
         sentence.",
        "chronological-comparisons",
        [GateSite::AstDetector(DetectorKind::Chronological)],
        hidden("the chronological comparison operators (`IS [NOT] BEFORE`, `AFTER`, `SAME INSTANT`, `SAME REPRESENTATION`) are not supported"),
    ),
    (
        CollectionZip,
        "The `coll.zip` collection function, admitted at name admission \
         (ADR-0497). Hidden (ADR-0756): the scope name resolves through \
         no preview source, so the function name is never callable or \
         listed — its disabled form is the ordinary unknown-function \
         rejection, which advertises nothing.",
        "coll-zip",
        [GateSite::NameAdmission],
        hidden("the `coll.zip` function is not available"),
    ),
    (
        CollectionHas,
        "The `coll.hasAnyOf`/`coll.hasAllOf`/\
         `coll.hasNoneOf` collection functions, admitted at name admission \
         (ADR-0497). Hidden (ADR-0756): the scope name resolves through no \
         preview source, so the names are never callable or listed — their \
         disabled form is the ordinary unknown-function rejection, which \
         advertises nothing.",
        "coll-has",
        [GateSite::NameAdmission],
        hidden("the `coll.hasAnyOf`/`coll.hasAllOf`/`coll.hasNoneOf` functions are not available"),
    ),
    (
        CypherAnnotations,
        "Cypher annotations: clause-level `@name(params)` markers before a \
          clause, parsed and semantically checked, then discarded (no runtime effect). \
          Gates at the lexer, the one point the two behaviors differ: enabled, `@` lexes \
          as the annotation introducer; disabled, it is the ordinary `unexpected \
          character: @` syntax error. Hidden (ADR-0756): the scope name resolves \
          through no preview source; the closed form is already the syntax error, so \
          the row's sentence below is never rendered.",
        "cypher-annotations",
        [GateSite::ParseOption(ParseOption::CypherAnnotations)],
        hidden("clause-level `@name(params)` annotations are not supported"),
    ),
    (
        GqlStddevAliases,
        "The `stddev_samp`/`stddev_pop` aggregate spellings, admitted at \
         name admission (ADR-0497; the canonical advertised pair is \
         `stdev_samp`/`stdev_pop`). Hidden (ADR-0756): the scope name \
         resolves through no preview source, so the spellings are never \
         callable or listed — their disabled form is the ordinary \
         unknown-function rejection, which advertises nothing.",
        "gql-stddev-aliases",
        [GateSite::NameAdmission],
        hidden("the `stddev_samp`/`stddev_pop` function spellings are not available"),
    ),
    (
        GraphTypeShowVariants,
        "Graph-type display variants of SHOW CURRENT GRAPH TYPE: \
         consolidated and flattened (ADR-0638). Hidden (ADR-0756): the scope \
         name resolves through no preview source, and the construct fails \
         closed with the row's own sentence.",
        "graph-type-show-variants",
        [GateSite::GraphTypeMembership],
        hidden("the `SHOW CURRENT GRAPH TYPE` display variants (`AS CONSOLIDATED` / `AS FLATTENED`) are not supported"),
    ),
    (
        PathConstruction,
        "The `PATH [n1, r1, n2, ...]` path constructor: builds a path value from an \
         alternating node, relationship, ... list. Detected at the parse point (the \
         `PATH` word before `[`). Hidden (ADR-0756): the scope name resolves \
         through no preview source, and the construct fails closed with the \
         row's own sentence.",
        "path-construction",
        [GateSite::ParseOption(ParseOption::PathConstruction), GateSite::AstDetector(DetectorKind::PathConstruction)],
        hidden("the `PATH [ ... ]` path constructor is not supported"),
    ),
    (
        PathConcatenation,
        "The `p1 || p2` path concatenation: joins two paths that share a boundary \
         node. Gates the `||` operator over path operands at evaluation; the disabled \
         form is the existing `||` operand type error, not an authored error. Hidden \
         (ADR-0756): the scope name resolves through no preview source; the closed \
         form is already the operand type error, so the row's sentence below is \
         never rendered.",
        "path-concatenation",
        [GateSite::GatedElsewhere],
        hidden("`||` on path operands is not supported"),
    ),
    (
        VortexStore,
        "The Vortex columnar property store (ADR-0665), experimental: an \
         alternative storage representation behind the executor's PropStore \
         seam. The registry's first storage-representation row (ADR-0703): \
         the gate is at `Database::open`, not at a parse or dispatch site — \
         the row attaches the store for every open in the process (the typed \
         `OpenOptions::vortex_store` field opts in one open), and a build \
         without the `vortex-store` cargo feature fails the open closed \
         naming the feature. While disabled nothing changes: the default \
         compact records answer, and no statement can ask for the store, so \
         there is no authored disabled-error.",
        "vortex-store",
        [GateSite::GatedElsewhere]
    ),
}

/// The registered feature names, comma-separated, for the fail-closed
/// unknown-name error. The table's order, the registry's order — listed
/// rows only (ADR-0756): the one listing a user may read teaches the
/// names a user may enable, never a hidden scope's.
fn known_feature_names() -> String {
    PreviewFeature::iter_listed()
        .map(|feature| feature.kebab_name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The set of preview features enabled by `RELATE_PREVIEW` for one
/// open store. Empty ([`PreviewFeatures::none`]) disables every gated
/// feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewFeatures(u32);

/// The fail-closed empty set: the value a store-level service bundle
/// carries until open installs the resolved `RELATE_PREVIEW` set
/// (ADR-0371, ADR-0378), so an executor-only `Graph::default()` gates every
/// preview feature closed.
impl Default for PreviewFeatures {
    fn default() -> Self {
        Self::none()
    }
}

impl PreviewFeatures {
    /// No preview features: every gate fails closed.
    pub fn none() -> Self {
        Self(0)
    }

    /// Parse one opt-in value — the single grammar every preview
    /// source shares (ADR-0719): the `RELATE_PREVIEW` environment
    /// variable, the store-committed `relate.yaml` `preview:` list,
    /// and the typed `OpenOptions.preview` field all resolve through
    /// here, each naming its own `source` in a failure. A
    /// comma-separated list of kebab-case feature names, whitespace
    /// tolerated around each name. An empty or blank value enables
    /// nothing. An unknown name (including an empty list segment) is a
    /// loud usage error naming the known names — fail-closed, never
    /// silently ignored.
    pub fn parse_named(source: &str, raw: &str) -> Result<Self, Error> {
        if raw.trim().is_empty() {
            return Ok(Self::none());
        }
        Self::from_names(source, raw.split(',').map(str::trim))
    }

    /// Resolve already-separated feature names — the per-name half of
    /// the one grammar, for a source whose names arrive as a typed list
    /// (the store-committed `relate.yaml` `preview:` sequence, ADR-0719)
    /// rather than one comma string. Every name resolves against the
    /// registry or the whole call fails naming `source` and the known
    /// names; an empty name is an unknown name, never a silent skip. No
    /// names enables nothing.
    pub fn from_names<'a>(
        source: &str,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, Error> {
        names.into_iter().try_fold(Self::none(), |enabled, name| {
            let feature = PreviewFeature::from_kebab_name(name).ok_or_else(|| {
                Error::semantic(format!(
                    "{}: invalid {source} value: unknown preview feature \
                     '{name}' (known features: {})",
                    TckErrorClass::SemanticError.as_str(),
                    known_feature_names(),
                ))
            })?;
            Ok(enabled.with_feature(feature))
        })
    }

    /// An optional surface parameter — absent opts into nothing, present
    /// parses with [`Self::parse_named`]. The one statement of the
    /// "optional opt-in" rule the binding surfaces (the wasm and Python
    /// parameters) share; each keeps only its own error mapping.
    pub fn parse_optional(source: &str, raw: Option<&str>) -> Result<Self, Error> {
        raw.map_or(Ok(Self::none()), |raw| Self::parse_named(source, raw))
    }

    /// Parse one `RELATE_PREVIEW` value: a comma-separated list of
    /// kebab-case feature names, whitespace tolerated around each name.
    /// An empty or blank value enables nothing. An unknown name (including
    /// an empty list segment) is a loud usage error naming the known
    /// names — fail-closed, never silently ignored.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        Self::parse_named(PREVIEW_ENV_VAR, raw)
    }

    /// Whether `feature` is enabled for this store — the typed gate
    /// predicate a gated feature checks where it would otherwise be parsed
    /// or dispatched.
    pub fn enabled(self, feature: PreviewFeature) -> bool {
        self.0 & (1 << (feature as u32)) != 0
    }

    /// The set enabling every feature one by one, over an existing value:
    /// the fixture constructor the gate tests build from the tables that own
    /// the rows, so a new gated name is added in one place.
    pub fn with_feature(self, feature: PreviewFeature) -> Self {
        Self(self.0 | (1 << (feature as u32)))
    }

    /// The union of two resolved sets (ADR-0719): every preview source
    /// is additive — the environment variable, the store-committed
    /// config and the typed open option stack through here, and none
    /// removes. Order is irrelevant.
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The gate check: `Ok(())` when `feature` is enabled, otherwise the
    /// authored fail-closed error of [`preview_feature_disabled`].
    pub fn require(self, feature: PreviewFeature) -> Result<(), Error> {
        if self.enabled(feature) {
            Ok(())
        } else {
            Err(preview_feature_disabled(feature))
        }
    }
}

/// The preview opt-in's environment variable (ADR-0371) — the one
/// spelling of its name: the open reads it, and its parse failure cites
/// it.
pub const PREVIEW_ENV_VAR: &str = "RELATE_PREVIEW";

/// The store-committed config file's one spelling (ADR-0719 decision 1:
/// no JSON twin, no second name) — the store-committed preview carrier's
/// name, here beside the variable's so every layer that names a carrier
/// (the storage reader, the `SHOW SETTINGS` provenance) reads one fact.
pub const STORE_CONFIG_FILE: &str = "relate.yaml";

/// One of the preview opt-in's three additive carriers (ADR-0719
/// decision 3) — the typed vocabulary of [`PreviewSources`]. It carries
/// no display text: each layer that names a carrier (a parse failure, the
/// `SHOW SETTINGS` provenance) spells it where that text belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewSource {
    /// The `RELATE_PREVIEW` environment variable — the machine's local
    /// extra, where an environment exists.
    Env,
    /// The store-committed `relate.yaml` `preview:` list — the store's
    /// declared contract.
    Config,
    /// The typed `OpenOptions.preview` field — the embedder's choice,
    /// each surface's own opt-in spelling (the CLI's `--preview`, the
    /// wasm parameter, the Python keyword).
    Option,
}

/// The preview opt-in's resolved sources (ADR-0719 decision 3): the
/// three additive carriers, kept per-set so the resolved surface can
/// report which source enabled each feature. The union is derived —
/// never stored beside its parts — so the parts and the whole cannot
/// drift: every gate reads [`Self::union`], and `SHOW SETTINGS`
/// (ADR-0719 decision 6) reads [`Self::carriers`] for the provenance it
/// reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewSources {
    /// [`PreviewSource::Env`]'s set.
    pub env: PreviewFeatures,
    /// [`PreviewSource::Config`]'s set.
    pub config: PreviewFeatures,
    /// [`PreviewSource::Option`]'s set.
    pub option: PreviewFeatures,
}

impl PreviewSources {
    /// Every carrier with its set, in the fixed order the provenance
    /// reports them — the one table [`Self::union`] and
    /// [`Self::carriers`] read. Built by an exhaustive destructure, so a
    /// new carrier field is a compile error here, never a source silently
    /// left out of the union.
    fn parts(&self) -> [(PreviewSource, PreviewFeatures); 3] {
        let Self {
            env,
            config,
            option,
        } = *self;
        [
            (PreviewSource::Env, env),
            (PreviewSource::Config, config),
            (PreviewSource::Option, option),
        ]
    }

    /// The three sources' additive union (ADR-0719 decision 3) — the
    /// resolved set every gate reads, derived here so it is never
    /// stored beside the parts it comes from.
    pub fn union(&self) -> PreviewFeatures {
        self.parts()
            .into_iter()
            .fold(PreviewFeatures::none(), |set, (_, part)| set.union(part))
    }

    /// The carriers that enabled `feature`, in [`Self::parts`]' order —
    /// the provenance `SHOW SETTINGS` reports. Empty exactly when the
    /// union has the feature off.
    pub fn carriers(&self, feature: PreviewFeature) -> impl Iterator<Item = PreviewSource> {
        self.parts()
            .into_iter()
            .filter(move |(_, part)| part.enabled(feature))
            .map(|(source, _)| source)
    }
}

/// The authored fail-closed gate text for a preview feature invoked while
/// disabled, already prefixed with its `SemanticError` class — the single
/// source of the gate message. A listed row renders the opt-in error that
/// teaches its name; a hidden row renders the row's own authored sentence
/// instead (ADR-0756), which names the construct and never the scope or
/// the opt-in spelling — a scope that must not be seen cannot be named in
/// an error without advertising it. [`PreviewFeatures::require`] wraps it
/// in an [`Error`]; layers outside this crate (the executor's graph-type
/// semantic layer, which fails closed on the same constructs its
/// statement-admission gate already checked when they only materialize
/// against stored graph-type state) render it through their own error
/// type without re-spelling it.
pub fn preview_feature_disabled_text(feature: PreviewFeature) -> String {
    if let Some(text) = feature.hidden_closed_text() {
        return format!("{}: {text}", TckErrorClass::SemanticError.as_str());
    }
    let name = feature.kebab_name();
    format!(
        "{}: preview feature '{name}' is not enabled: set RELATE_PREVIEW={name}",
        TckErrorClass::SemanticError.as_str(),
    )
}

/// The authored fail-closed gate error for a preview feature invoked while
/// disabled (the house style of the ADR-0229 §2 authored text): the
/// engine renders `semantic error: SemanticError: preview feature
/// '<name>' is not enabled: set RELATE_PREVIEW=<name>`.
pub(crate) fn preview_feature_disabled(feature: PreviewFeature) -> Error {
    Error::semantic(preview_feature_disabled_text(feature))
}

#[cfg(test)]
mod tests;
