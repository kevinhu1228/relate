//! The per-element compiler of the ontology → graph-type conversion
//! (ADR-0226 §2, re-based on the published model by ADR-0744 §4):
//! [`Element`] — the node or relationship entry that owns the
//! properties and constraints being compiled — plus the per-token
//! classification its declarations read ([`TokenMapping`],
//! [`token_mapping`]) and the constraint correspondence its definitions
//! compile through ([`constraint_form`], [`constraint_spec`]).
//!
//! An element carries its id, whether it compiles to an edge type spec
//! (the one encoding of node-vs-relationship), and its properties and
//! constraints in document order — the published model's id-keyed
//! maps, whose values the decode has already brought to longhand: a
//! property's `key`/`unique`/`must_exist` flags arrive as named
//! constraint entries, so one uniform constraint-entry compilation
//! covers the shorthand and the explicit object alike. The methods here
//! derive everything one entry contributes to the body — typed property
//! declarations, standalone constraint definitions and skip reports —
//! leaving the document-level orchestration (entry ordering, endpoint
//! resolution, the relationship-type declaration policy of ADR-0668) to
//! [`to_graph_type_body`](super::to_graph_type_body).
//!
//! A property's type classifies once, at the [`Element::declaration`]
//! boundary: [`token_mapping`] hands the declared token and the
//! property's vector dimension to one [`TokenMapping`] — the forms with
//! no graph-type equivalent carry their skip report's words, the
//! representable forms their CIP-176 value type — so the representable
//! arm re-asserts nothing.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use ontology_graph_spec::model::constraint::Constraint;
use ontology_graph_spec::model::node::Node;
use ontology_graph_spec::model::property::{Neo4jType, Property};
use ontology_graph_spec::model::relationship::Relationship;
use ontology_graph_spec::model::types::ConstraintType;
use relate_names::SmallName;
use relate_parser::{
    GraphTypeConstraintSpec, GraphTypeConstraintVerb, GraphTypeElementRef, GraphTypePropertyType,
    OptionsForm, PredefinedKind, TypeExpr, VectorCoordKind,
};

use crate::OntologyError;

/// The property's resolved name — the display `name` when the entry
/// carries one, the id otherwise. The one resolution rule, consulted by
/// the element compiler's declaration and constraint paths alike (the
/// library's generated constraint names are built from it, so the two
/// agree).
fn resolved_name<'a>(id: &'a str, property: &'a Property) -> &'a str {
    property.name.as_deref().unwrap_or(id)
}

/// The two element kinds a document carries — the one typed encoding of
/// node-vs-relationship the shared element compiler reads, so the
/// kind's word and its is-edge fact cannot drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElementKind {
    /// A node entry.
    Node,
    /// A relationship entry.
    Relationship,
}

impl ElementKind {
    /// Whether the kind compiles to an edge type spec — the fact a
    /// compiled constraint definition carries.
    pub(crate) fn is_edge(self) -> bool {
        matches!(self, Self::Relationship)
    }

    /// The kind's word in element-level failures.
    fn word(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Relationship => "relationship",
        }
    }

    /// The one [`OntologyError::Mapping`] envelope for a failure about
    /// the element `key` of this kind:
    /// `Ontology <kind> '<key>' <detail>`.
    pub(crate) fn mapping(self, key: &str, detail: impl std::fmt::Display) -> OntologyError {
        OntologyError::Mapping(format!("Ontology {} '{key}' {detail}", self.word()))
    }
}

/// What one `Neo4jType` token compiles to in a CIP-176 property type.
///
/// The classification ([`token_mapping`]) covers every token the
/// published enum names, plus a named unrepresentable arm for a token a
/// later crate release adds — the enum is `#[non_exhaustive]`, so the
/// wildcard is required and classifies rather than drops.
#[derive(Debug, Clone, PartialEq)]
enum TokenMapping {
    /// A predefined CIP-176 leaf of the same name.
    Predefined(PredefinedKind),
    /// `LIST<X>`: CIP-176 property types are closed, so the element is
    /// always `NOT NULL`.
    List(PredefinedKind),
    /// `VECTOR<X>`: the coordinate kind with the property's `dimension`
    /// resolved — the one boundary that decides a vector's
    /// representability classifies a dimensionless one unrepresentable,
    /// so a representable vector never re-checks for a dimension.
    Vector {
        coord: VectorCoordKind,
        dimension: i64,
    },
    /// `ANY`, `LIST<ANY>`, a `VECTOR<…>` without a dimension, and any
    /// token a later crate release adds: the document's claim is
    /// "unconstrained" (or not one the body knows), which no
    /// graph-type property type expresses. The carried words name the
    /// form in the skip report; the property is reported as skipped,
    /// and a required one keeps its requirement as `ANY NOT NULL`.
    Unrepresentable(Cow<'static, str>),
}

/// One `VECTOR<X>` token's classification with the property's
/// `dimension`: the coordinate kind plus the resolved dimension — a
/// dimensionless vector is the unrepresentable form (a graph-type
/// vector property type requires one).
fn vector_mapping(coord: VectorCoordKind, dimension: Option<i64>) -> TokenMapping {
    match dimension {
        Some(dimension) => TokenMapping::Vector { coord, dimension },
        None => TokenMapping::Unrepresentable(Cow::Borrowed("dimensionless vector property")),
    }
}

/// The ONE token classification, read everywhere the mapping decides
/// between a declaration and a skipped entry. The property's
/// `dimension` rides along so the vector forms resolve theirs here. The
/// enum's `#[non_exhaustive]` wildcard names the token it classifies:
/// a future variant is reported as skipped — `ANY NOT NULL` when
/// required — never silently dropped.
fn token_mapping(token: Neo4jType, dimension: Option<i64>) -> TokenMapping {
    use Neo4jType as T;
    match token {
        T::Any => TokenMapping::Unrepresentable(Cow::Borrowed("untyped property")),
        T::ListAny => TokenMapping::Unrepresentable(Cow::Borrowed("untyped list property")),
        T::Boolean => TokenMapping::Predefined(PredefinedKind::Boolean),
        T::ListBoolean => TokenMapping::List(PredefinedKind::Boolean),
        T::Date => TokenMapping::Predefined(PredefinedKind::Date),
        T::ListDate => TokenMapping::List(PredefinedKind::Date),
        T::Duration => TokenMapping::Predefined(PredefinedKind::Duration),
        T::ListDuration => TokenMapping::List(PredefinedKind::Duration),
        // The narrow numerics widen for scalars and lists (ADR-0667):
        // the property-type constraint still holds for narrower
        // values, so the widening never asserts less than the
        // document.
        T::Float32 => TokenMapping::Predefined(PredefinedKind::Float),
        T::ListFloat32 => TokenMapping::List(PredefinedKind::Float),
        T::Float => TokenMapping::Predefined(PredefinedKind::Float),
        T::ListFloat => TokenMapping::List(PredefinedKind::Float),
        T::Integer8 | T::Integer16 | T::Integer32 => {
            TokenMapping::Predefined(PredefinedKind::Integer)
        }
        T::ListInteger8 | T::ListInteger16 | T::ListInteger32 => {
            TokenMapping::List(PredefinedKind::Integer)
        }
        T::Integer => TokenMapping::Predefined(PredefinedKind::Integer),
        T::ListInteger => TokenMapping::List(PredefinedKind::Integer),
        T::LocalDatetime => TokenMapping::Predefined(PredefinedKind::LocalDateTime),
        T::ListLocalDatetime => TokenMapping::List(PredefinedKind::LocalDateTime),
        T::LocalTime => TokenMapping::Predefined(PredefinedKind::LocalTime),
        T::ListLocalTime => TokenMapping::List(PredefinedKind::LocalTime),
        T::Point => TokenMapping::Predefined(PredefinedKind::Point),
        T::ListPoint => TokenMapping::List(PredefinedKind::Point),
        T::String => TokenMapping::Predefined(PredefinedKind::String),
        T::ListString => TokenMapping::List(PredefinedKind::String),
        T::VectorFloat => vector_mapping(VectorCoordKind::Float64, dimension),
        T::VectorFloat32 => vector_mapping(VectorCoordKind::Float32, dimension),
        T::VectorInteger => vector_mapping(VectorCoordKind::Int64, dimension),
        T::VectorInteger32 => vector_mapping(VectorCoordKind::Int32, dimension),
        T::VectorInteger16 => vector_mapping(VectorCoordKind::Int16, dimension),
        T::VectorInteger8 => vector_mapping(VectorCoordKind::Int8, dimension),
        T::ZonedDatetime => TokenMapping::Predefined(PredefinedKind::ZonedDateTime),
        T::ListZonedDatetime => TokenMapping::List(PredefinedKind::ZonedDateTime),
        T::ZonedTime => TokenMapping::Predefined(PredefinedKind::ZonedTime),
        T::ListZonedTime => TokenMapping::List(PredefinedKind::ZonedTime),
        T::Uuid => TokenMapping::Predefined(PredefinedKind::Uuid),
        // A token a later crate release adds: visible, never silent.
        other => {
            TokenMapping::Unrepresentable(Cow::Owned(format!("property type '{}'", other.as_str())))
        }
    }
}

/// One property declaration's answer — the three real outcomes of a
/// declaration, replacing the positional `Option` pair the three
/// constructor spellings used to answer with (whose impossible
/// combinations — declaring without a form, skipping while
/// representing — could not exist yet had to be reasoned about):
///
/// - [`Declaration::Declared`] — the property's CIP-176 declaration;
/// - [`Declaration::DeclaredAndSkipped`] — a required property whose
///   type the body cannot express keeps its requirement as the
///   existence alias `ANY NOT NULL`, the type itself reported skipped;
/// - [`Declaration::Skipped`] — an optional property of such a type
///   declares nothing, and the skip entry is its whole contribution.
#[derive(Debug, Clone)]
enum Declaration {
    /// The property's CIP-176 declaration.
    Declared(GraphTypePropertyType),
    /// The declaration plus the skipped type's words.
    DeclaredAndSkipped(GraphTypePropertyType, Cow<'static, str>),
    /// The skip entry's words alone.
    Skipped(Cow<'static, str>),
}

/// The element-level decorations one entry carries — the descriptive
/// members the conversion never compiles and reports as skipped: the
/// element's own aliases, description and reference (a relationship
/// entry's too), plus a node entry's optional labels (a relationship
/// entry declares no labels object). One constructor per entry kind, so
/// a decoration added to one kind joins the report by construction.
pub(super) struct ElementDecorations<'a> {
    /// Alternative names for the entry (plural, the element-level
    /// spelling).
    aliases: &'a [String],
    /// Human-readable description.
    description: Option<&'a str>,
    /// Informational URI pointing at an external definition.
    reference: Option<&'a str>,
    /// A node entry's optional labels; a relationship entry declares
    /// none.
    optional_labels: &'a [String],
}

impl<'a> ElementDecorations<'a> {
    /// A node entry's decorations.
    pub(super) fn of_node(entry: &'a Node) -> Self {
        Self {
            aliases: &entry.aliases,
            description: carried(&entry.description),
            reference: carried(&entry.reference),
            optional_labels: &entry.labels.optional,
        }
    }

    /// A relationship entry's decorations.
    pub(super) fn of_relationship(entry: &'a Relationship) -> Self {
        Self {
            aliases: &entry.aliases,
            description: carried(&entry.description),
            reference: carried(&entry.reference),
            optional_labels: &[],
        }
    }

    /// The skip entries one element's decorations contribute, in the
    /// mapper's `"<what> on <element>"` shape: aliases (plural, the
    /// element-level spelling), a node's optional labels, description
    /// and reference — every element-level decoration reported by the
    /// one function.
    fn skips(&self, key: &str, skips: &mut Vec<String>) {
        if !self.aliases.is_empty() {
            skips.push(format!("aliases on {key}"));
        }
        if !self.optional_labels.is_empty() {
            skips.push(format!("optional labels on {key}"));
        }
        for (member, carried) in [
            ("description", self.description),
            ("reference", self.reference),
        ] {
            if carried.is_some() {
                skips.push(format!("{member} on {key}"));
            }
        }
    }
}

/// The published model's carried-string rule, stated once: an empty
/// string is the absent member (the schema cannot express a
/// present-but-empty description or reference meaningfully, and the
/// model spells both as plain strings). The endpoint references carry
/// one deliberately different rule — whitespace-only counts as absent
/// — under its own name in the parent module (`carried_trimmed`), so
/// the two policies never share a spelling.
fn carried(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// The entry that owns the properties and constraints being compiled, for
/// named [`OntologyError::Mapping`] diagnostics.
///
/// `kind` is the one encoding of node-vs-relationship — the word the
/// mapping errors name and the constraint definitions' is-edge fact
/// derive from it. The identifying label its
/// compiled artifacts target is not carried: the target reference
/// every definition aims at is built where the element's
/// body-membership was decided, at the call site.
pub(super) struct Element<'a> {
    /// The entry's id in the document's map.
    pub(super) key: &'a str,
    /// The element's kind — the one node-vs-relationship encoding: it
    /// names the mapping errors and gives the constraint definitions
    /// their is-edge fact.
    pub(super) kind: ElementKind,
    /// The entry's properties, in document order.
    pub(super) properties: &'a indexmap::IndexMap<String, Property>,
    /// The entry's constraint entries, in document order (the decode's
    /// expanded flag entries beside the document's explicit ones).
    pub(super) constraints: &'a indexmap::IndexMap<String, Constraint>,
}

impl<'a> Element<'a> {
    fn mapping(&self, detail: impl std::fmt::Display) -> OntologyError {
        self.kind.mapping(self.key, detail)
    }

    /// The element's property ids mapped to their resolved names — the
    /// display `name` when the entry carries one, the id otherwise (the
    /// one resolution rule, [`resolved_name`]). Two ids resolving to
    /// one name would declare one graph-type property twice under
    /// different addresses, so the first collision fails loudly.
    fn resolved_names(&self) -> Result<HashMap<&'a str, String>, OntologyError> {
        let mut names = HashMap::with_capacity(self.properties.len());
        let mut seen: HashMap<&str, &str> = HashMap::with_capacity(self.properties.len());
        for (id, property) in self.properties {
            let name = resolved_name(id, property);
            if seen.contains_key(name) {
                return Err(self.mapping(format!(
                    "has multiple properties resolving to name '{name}'."
                )));
            }
            seen.insert(name, id.as_str());
            names.insert(id.as_str(), name.to_owned());
        }
        Ok(names)
    }

    /// The resolved name of one property id, failing loudly when the
    /// element declares no such property — the one resolution every
    /// constraint property reference goes through.
    fn resolve<'n>(
        &self,
        names: &'n HashMap<&'a str, String>,
        id: &str,
    ) -> Result<&'n str, OntologyError> {
        names
            .get(id)
            .map(String::as_str)
            .ok_or_else(|| self.mapping(format!("references unknown property '{id}'.")))
    }

    /// The ids of the element's required properties — every property an
    /// `EXISTS` constraint entry lists. The decode turned the
    /// `must_exist` shorthand into exactly such an entry, so one rule
    /// covers both spellings. An `EXISTS` covering several properties
    /// has no graph-type form, and each of its listed ids must resolve.
    fn required_ids(
        &self,
        names: &HashMap<&'a str, String>,
    ) -> Result<HashSet<&'a str>, OntologyError> {
        let mut required: HashSet<&'a str> = HashSet::with_capacity(self.properties.len());
        for constraint in self.constraints.values() {
            if constraint.r#type != ConstraintType::Exists {
                continue;
            }
            if constraint.properties.len() > 1 {
                return Err(self.mapping(
                    "has an existence constraint covering multiple properties, which is not \
                     representable in a graph type.",
                ));
            }
            for id in &constraint.properties {
                self.resolve(names, id)?;
                required.insert(id.as_str());
            }
        }
        Ok(required)
    }

    /// Compile the element — the prelude every element conversion runs,
    /// stated once: the resolution tables, the typed declarations, and
    /// every skip entry the element's properties and decorations
    /// contribute (a relationship entry's endpoint cardinalities stay
    /// at the caller — they are the entry's, not the element's). The
    /// decisions that follow at the call sites — a node's dropped
    /// verdict, the target its constraint definitions aim at — read the
    /// answer.
    pub(super) fn compile(
        &self,
        decorations: ElementDecorations<'_>,
        skips: &mut Vec<String>,
    ) -> Result<CompiledElement<'a>, OntologyError> {
        let names = self.resolved_names()?;
        let required = self.required_ids(&names)?;
        let (declarations, mut property_skips) = self.properties_and_skips(&required)?;
        skips.append(&mut property_skips);
        decorations.skips(self.key, skips);
        Ok(CompiledElement {
            declarations,
            names,
        })
    }

    /// The element's typed property declarations plus the skips its
    /// properties contribute: the declarations in document order (an
    /// unrepresentable property contributes one only when required, as
    /// `ANY NOT NULL`), and one skip per unrepresentable property and
    /// per carried property decoration.
    fn properties_and_skips(
        &self,
        required: &HashSet<&str>,
    ) -> Result<(Vec<GraphTypePropertyType>, Vec<String>), OntologyError> {
        let mut declarations = Vec::with_capacity(self.properties.len());
        let mut skips = Vec::new();
        for (id, property) in self.properties {
            let name = resolved_name(id, property);
            // The one answer, matched once: what this property declares
            // and what it reports skipped arrive together, by variant.
            match self.declaration(id, property, name, required)? {
                Declaration::Skipped(what) => {
                    skips.push(self.unrepresentable_skip(name, &what));
                }
                Declaration::Declared(declaration) => declarations.push(declaration),
                Declaration::DeclaredAndSkipped(declaration, what) => {
                    skips.push(self.unrepresentable_skip(name, &what));
                    declarations.push(declaration);
                }
            }
            self.property_skips(property, name, &mut skips);
        }
        Ok((declarations, skips))
    }

    /// The skip entry an unrepresentable property contributes — the
    /// mapper's `"<what> <element>.<property> (not representable)"`
    /// shape, composed in one place for both skip-carrying variants.
    fn unrepresentable_skip(&self, name: &str, what: &str) -> String {
        format!("{what} {}.{name} (not representable)", self.key)
    }

    /// One property's declaration answer: the three real outcomes of a
    /// declaration, so the impossible combinations of a positional pair
    /// cannot exist. The declaration is absent exactly when the
    /// property's type has no graph-type form and the property is
    /// optional; the skip words are absent exactly when the type has a
    /// graph-type form. The published model defaults an absent `type`
    /// to `ANY`, so the untyped form and an explicit `ANY` classify
    /// alike. An empty resolved name never declares — a graph-type
    /// property name is non-empty — but an optional unrepresentable
    /// property still reports its skip.
    ///
    /// # Errors
    ///
    /// [`OntologyError::Mapping`] for an empty property name that
    /// declares, or a non-positive vector dimension (ADR-0364 §5.4).
    fn declaration(
        &self,
        id: &str,
        property: &Property,
        name: &str,
        required: &HashSet<&str>,
    ) -> Result<Declaration, OntologyError> {
        let not_null = required.contains(id);
        // The representable/unrepresentable split first (the ONE
        // classification — the token's CIP-176 form with a vector's
        // dimension resolved): the representable class resolves a
        // value type and falls through to the one construction below;
        // the unrepresentable class answers its three outcomes from
        // one table over the requirement and the name.
        let (value_type, skipped) = match token_mapping(property.r#type, property.dimension) {
            TokenMapping::Unrepresentable(what) => match (not_null, name.is_empty()) {
                // Optional: nothing to declare — the skip words alone.
                (false, _) => return Ok(Declaration::Skipped(what)),
                // A required property keeps its requirement as the
                // existence alias `ANY NOT NULL` — an empty resolved
                // name never declares, even required.
                (true, true) => return Err(self.empty_name("property ''", "is required")),
                (true, false) => (
                    TypeExpr::Predefined {
                        kind: PredefinedKind::Any,
                        not_null: true,
                    },
                    Some(what),
                ),
            },
            TokenMapping::Predefined(kind) => (TypeExpr::Predefined { kind, not_null }, None),
            TokenMapping::List(kind) => (
                TypeExpr::List {
                    // CIP-176 property types are closed: a list's inner
                    // type is mandatory NOT NULL, so the spec's
                    // `LIST<X>` maps to `LIST<X NOT NULL>` — a synonym
                    // mapping, not a strengthening.
                    element: Box::new(TypeExpr::Predefined {
                        kind,
                        not_null: true,
                    }),
                    not_null,
                },
                None,
            ),
            TokenMapping::Vector { coord, dimension } => {
                // The classification resolved the dimension; what is
                // left to fail is a non-positive one.
                if dimension <= 0 {
                    return Err(self.mapping(format!(
                        "property '{name}' has vector dimension {dimension}: a graph-type \
                         vector needs a positive dimension"
                    )));
                }
                (
                    TypeExpr::Vector {
                        coord: Some(coord),
                        dimension: Some(dimension),
                        not_null,
                    },
                    None,
                )
            }
        };
        // A representable classification declares — with the declared
        // token, read from the property at the classification boundary,
        // naming it in the empty-name refusal.
        if name.is_empty() {
            return Err(self.empty_name(
                "property ''",
                format_args!("declares type '{}'", property.r#type.as_str()),
            ));
        }
        // The declaration is constructed once, from the resolved value
        // type; the skip words ride the variant as their only payload.
        let declaration = GraphTypePropertyType {
            name: SmallName::from_name(name),
            value_type,
            default_value: None,
            inline_constraint: None,
        };
        Ok(match skipped {
            Some(what) => Declaration::DeclaredAndSkipped(declaration, what),
            None => Declaration::Declared(declaration),
        })
    }

    /// The empty-name guard's one composer: the naming subject, what it
    /// was about to do with the empty name, and the rule — the rule's
    /// sentence written once for every guard that refuses an empty
    /// property name.
    fn empty_name(&self, subject: &str, doing: impl std::fmt::Display) -> OntologyError {
        self.mapping(format!(
            "{subject} {doing}: a graph-type property name is non-empty"
        ))
    }

    /// The skip entries one property's decorations contribute, in the
    /// mapper's `"<what> on <element>.<property>"` shape (singular
    /// `alias`, the property-level spelling) — the carried-string rule
    /// read through [`carried`], the one the element decorations use.
    fn property_skips(&self, property: &Property, name: &str, skips: &mut Vec<String>) {
        let location = format!("{}.{name}", self.key);
        if !property.one_of.is_empty() {
            skips.push(format!("one_of on {location}"));
        }
        for (member, value) in [
            ("pattern", property.pattern.as_str()),
            ("description", property.description.as_str()),
            ("reference", property.reference.as_str()),
        ] {
            if carried(value).is_some() {
                skips.push(format!("{member} on {location}"));
            }
        }
        if !property.aliases.is_empty() {
            skips.push(format!("alias on {location}"));
        }
    }

    /// The element's standalone constraint definitions, in document
    /// order: every `KEY`/`UNIQUE` constraint entry — the document's
    /// explicit objects and the decode-expanded flag entries alike,
    /// which the published model holds in one map — keeping each
    /// entry's `name` (the library's generated name for a flag entry,
    /// the document's own for an explicit one). An `EXISTS` entry's
    /// requirement is already compiled into its properties'
    /// declarations; it contributes no definition. `target` is the
    /// reference every definition aims at, built where the element's
    /// own body-membership was decided — a dropped element's
    /// constraints stay, aimed at the label without implying a declared
    /// node type.
    pub(super) fn constraint_specs(
        &self,
        names: &HashMap<&'a str, String>,
        target: GraphTypeElementRef,
    ) -> Result<Vec<GraphTypeConstraintSpec>, OntologyError> {
        let mut out = Vec::new();
        for (id, object) in self.constraints {
            if object.properties.is_empty() {
                return Err(self.mapping(format!(
                    "constraint '{id}' lists no properties: a graph-type constraint needs at \
                     least one"
                )));
            }
            // The entry's kind, classified once ([`constraint_form`])
            // and matched once: what this entry contributes to the
            // body — a definition, nothing (its requirement lives in
            // the declarations), or a refusal — reads from the one
            // answer.
            match constraint_form(object.r#type) {
                ConstraintForm::FoldedIntoDeclarations => continue,
                ConstraintForm::Unrepresentable(reason) => {
                    // The kind self-names through `as_str()`; the
                    // explanation is the classification's own payload
                    // ([`ConstraintForm::Unrepresentable`]), so this
                    // arm never re-states the kind it refused.
                    return Err(self.mapping(format!(
                        "constraint '{id}' is of type {}: the graph-type body cannot \
                         express {reason}",
                        object.r#type.as_str()
                    )));
                }
                ConstraintForm::Definition(verb) => {
                    out.push(self.definition(id, object, names, target.clone(), verb)?);
                }
            }
        }
        Ok(out)
    }

    /// One `KEY`/`UNIQUE` entry's standalone definition — the
    /// [`ConstraintForm::Definition`] arm's whole sub-compilation: the
    /// resolve loop (each listed property id resolved, an empty id and
    /// an empty resolved name each refused), the canonical sort, and
    /// the [`constraint_spec`] build.
    fn definition(
        &self,
        id: &str,
        object: &Constraint,
        names: &HashMap<&'a str, String>,
        target: GraphTypeElementRef,
        verb: GraphTypeConstraintVerb,
    ) -> Result<GraphTypeConstraintSpec, OntologyError> {
        let mut resolved = Vec::with_capacity(object.properties.len());
        for property_id in &object.properties {
            if property_id.is_empty() {
                return Err(self.empty_name(
                    &format!("constraint '{id}'"),
                    "lists the empty property name",
                ));
            }
            let name = self.resolve(names, property_id)?;
            // A KEY/UNIQUE entry over a property whose resolved name
            // is empty — a blank display `name`, the one shape the
            // declaration guards miss (an optional unrepresentable
            // property declares nothing, so its empty name never
            // fails there) — is refused here, restoring the old
            // converter's shorthand-flag refusal (ADR-0744 §4): the
            // entry spellings arrive expanded into one map, so both
            // the decode-derived flag entry and the document's own
            // object meet the same guard, never a definition over
            // the empty name.
            if name.is_empty() {
                return Err(self.empty_name("property ''", "is asserted by a constraint entry"));
            }
            resolved.push(name.to_owned());
        }
        // A multi-property constraint body names its properties in
        // one canonical order: sorted by resolved name.
        resolved.sort();
        Ok(constraint_spec(
            object.name.clone(),
            self.kind.is_edge(),
            resolved,
            verb,
            target,
        ))
    }
}

/// One constraint entry's compiled form — the entry's kind classified
/// once ([`constraint_form`]), so the definition loop reads one answer
/// instead of re-deriving the same vocabulary through a guard and a
/// verb lookup: the kinds a standalone graph-type constraint
/// definition expresses, the one kind whose requirement is compiled
/// elsewhere, and everything the body cannot express.
enum ConstraintForm {
    /// A `KEY`/`UNIQUE` entry: the verb its standalone definition
    /// carries.
    Definition(GraphTypeConstraintVerb),
    /// An `EXISTS` entry: its requirement is already compiled into its
    /// properties' declarations — the type's `NOT NULL`, or `ANY NOT
    /// NULL` for a required property whose type the body cannot
    /// express — so it contributes no definition.
    FoldedIntoDeclarations,
    /// `PROPERTY_TYPE`, and any kind a later crate release adds: no
    /// graph-type body form — refused loudly, the refusal self-naming
    /// the kind through `as_str()`. The payload is the refusal's
    /// explanation, owned by the classification ([`constraint_form`])
    /// so the refusing arm never re-states the kind: the published
    /// kind's own reason, a kind-agnostic one for a kind a later
    /// release adds.
    Unrepresentable(&'static str),
}

/// The ONE constraint-kind classification (see [`ConstraintForm`]):
/// `KEY`/`UNIQUE` carry their definition's verb, `EXISTS` folds into
/// the property declarations, and `PROPERTY_TYPE` — plus any kind a
/// later crate release adds, the published enum being
/// `#[non_exhaustive]` — is unrepresentable as a standalone
/// constraint: visible in the refusal, never silently dropped.
fn constraint_form(kind: ConstraintType) -> ConstraintForm {
    match kind {
        ConstraintType::Key => ConstraintForm::Definition(GraphTypeConstraintVerb::Key),
        ConstraintType::Unique => ConstraintForm::Definition(GraphTypeConstraintVerb::Unique),
        ConstraintType::Exists => ConstraintForm::FoldedIntoDeclarations,
        ConstraintType::PropertyType => {
            ConstraintForm::Unrepresentable("a property-type constraint object")
        }
        // A kind a later crate release adds: refused just as loudly,
        // the kind self-naming through `as_str()` in the refusal — the
        // one wording this wildcard can truthfully give is
        // kind-agnostic.
        _ => ConstraintForm::Unrepresentable("this kind of constraint object"),
    }
}

/// One standalone graph-type constraint, in the target shape the
/// parser's own inline-constraint rewrite produces (`FOR (:Label =>)`):
/// the target reference the caller built where the element's
/// body-membership was decided, `is_edge` marking relationship-owned
/// constraints.
fn constraint_spec(
    name: Option<String>,
    is_edge: bool,
    properties: Vec<String>,
    kind: GraphTypeConstraintVerb,
    target: GraphTypeElementRef,
) -> GraphTypeConstraintSpec {
    GraphTypeConstraintSpec {
        name: name.as_ref().map(|n| SmallName::from_name(n.as_str())),
        target,
        is_edge,
        properties: properties
            .iter()
            .map(|p| SmallName::from_name(p.as_str()))
            .collect(),
        kind,
        property_type: None,
        options: OptionsForm::Absent,
    }
}

/// One element's compiled prelude — what [`Element::compile`] answers:
/// the typed property declarations plus the resolution tables the
/// constraint definitions read.
pub(super) struct CompiledElement<'a> {
    /// The element's typed property declarations, in document order.
    pub(super) declarations: Vec<GraphTypePropertyType>,
    /// The element's property ids mapped to their resolved names.
    pub(super) names: HashMap<&'a str, String>,
}
