//! ADR-0226 §2: the ontology → graph-type mapping behind
//! `db.ontology.apply`, re-based on main's document shapes by ADR-0364
//! §5, on the published 1.1.0 shapes by ADR-0487 §3, revised by
//! ADR-0667, with the declaration rules of ADR-0668 and the model swap
//! of ADR-0744 §4 (the typed model is the published spec library's;
//! the decode has already expanded the shorthands, so a property's
//! `key`/`unique`/`must_exist` flags arrive here as named constraint
//! entries).
//!
//! [`to_graph_type_body`] compiles a decoded [`GraphModel`] into a
//! CIP-176 [`GraphTypeBody`] — in the canonical form the parser's own
//! rewriters produce: element types carry no aliases, edge endpoints are
//! label references, and constraints are top-level definitions
//! referencing the element by identifying label — together with the
//! conversion's skip reports ([`GraphTypeMapping::skipped`]): the
//! descriptive constructs with no graph-type equivalent, each as
//! `"<what> on <where>"`. The body feeds `db.ontology.apply`'s
//! `apply_verb` / `derive_constraints_typed` pipeline and persists with
//! `GraphTypeSpec::from_body` (both in `relate-executor`, the only layer
//! that can see the data; ADR-0226 §3).
//!
//! The split follows the spec's enforcement table. **Enforceable** —
//! compiled into the body:
//!
//! - Node entries: one node type spec per entry with the identifying
//!   label (`labels.identifier`, the one form — the decode expanded the
//!   `label` shorthand into it, keeping a `label` that names a
//!   *different* label beside it) and the implied labels; the local id
//!   never rides the body (label references resolve without aliases).
//!   One label, one node type (ADR-0668): a node type's identity is its
//!   identifying label, so a second entry declaring a declared label is
//!   a duplicate the mapping refuses by name.
//! - Property `type` tokens map through
//!   [`Neo4jType`](element::token_mapping), the one classification of
//!   the closed 39-token enum: the predefined scalars and temporal
//!   kinds map to the CIP-176 kind of the same name; `UUID` maps to
//!   CIP-246 `UUID`; the narrow numerics `FLOAT32` and
//!   `INTEGER8`/`INTEGER16`/`INTEGER32` widen to `FLOAT`/`INTEGER` for
//!   scalars and lists — the property type constraint still holds for
//!   narrower values — and keep their exact coordinate kinds inside
//!   `VECTOR<…>`; `LIST<X>` becomes `LIST<X NOT NULL>` (stored
//!   collections cannot hold nulls, so the inner type is a synonym, not
//!   a strengthening); the six `VECTOR<…>` tokens map to their
//!   coordinate kind with the property's `dimension`. The enum is
//!   `#[non_exhaustive]`: a token a later crate release adds is
//!   classified unrepresentable by name — reported as skipped, `ANY NOT
//!   NULL` when required — never silently dropped.
//! - A required property — the decode-expanded `must_exist` flag or an
//!   explicit `EXISTS` constraint, both arriving as `EXISTS` entries —
//!   declares its type `NOT NULL`; a required property whose type the
//!   body cannot express (`ANY`, `LIST<ANY>`, a `VECTOR<…>` without a
//!   dimension) still declares **`ANY NOT NULL`**, the graph-type
//!   existence alias. An optional property of such a type declares
//!   nothing, and either way the conversion reports it as skipped in
//!   the mapper's exact formats.
//! - The `KEY`/`UNIQUE` constraint entries — the decode-expanded
//!   `key`/`unique` flags beside the document's explicit objects, one
//!   uniform compilation — become constraint definitions over the
//!   listed properties' resolved names, composite and sorted by name
//!   when the list has more than one entry, keeping the entry's `name`
//!   (the library's generated name for a flag entry, the document's
//!   own for an explicit one). `PROPERTY_TYPE` entries fail loudly: the
//!   body cannot express a property-type assertion and dropping it
//!   would under-enforce.
//! - Relationship entries → the edge type specs of the types the
//!   document declares once, both endpoints as label references: a
//!   target naming a node resolves to that node's identifying label (a
//!   label the target also carries must spell it out exactly), a
//!   label-only target is a plain label reference, and a target with
//!   neither names no node at all. A type declared across several
//!   distinct resolved endpoint pairs defines no graph type at all
//!   (ADR-0668): no spec, no endpoint/property/constraint rows, its
//!   relationships writable under any labels — the vocabulary alone
//!   seeds the load, and the conversion reports the type as skipped.
//!   An entry restating an earlier entry's resolved pair identically
//!   compiles once; one restating it with a different payload is an
//!   [`OntologyError::Mapping`] failure (ADR-0668). A relationship
//!   entry's `type` is required by the published schema; the
//!   empty-string spelling still reaches this converter and fails here
//!   by name.
//! - A node entry whose content is all unrepresentable — no property
//!   declarations, not even `ANY NOT NULL` ones, and no implied labels —
//!   has no node type spec to build: the element type is dropped with a
//!   skip report, and its constraints stay as definitions on the label.
//!
//! **Descriptive** fields are never compiled; each is reported as
//! skipped: element `aliases`, `description`, `reference`, a node's
//! optional labels, a relationship's endpoint cardinalities, and the
//! property-level `one_of`, `pattern`, `description`, `reference` and
//! `aliases`. The rest — the property, constraint and index `name`s,
//! every extension payload, the document metadata — is neither compiled
//! nor reported: the stored document is the sole source of truth, and
//! no graph is derived from it (ADR-0229 §3).
//!
//! Spec-valid constructs the graph-type body cannot express fail loudly
//! here rather than disappearing (ADR-0364 §5.4): a node with no
//! identifying label, two node entries sharing one identifying label
//! (one label, one node type, ADR-0668), a relationship entry with the
//! empty-string type, an endpoint naming no `nodes` entry or carrying a
//! label the referenced node does not have, a relationship entry
//! restating an earlier entry's resolved endpoint pair with a different
//! declaration (ADR-0668), an `EXISTS` constraint covering several
//! properties or naming an undeclared property, a `PROPERTY_TYPE`
//! constraint, an empty constraint property list, a constraint naming a
//! property its owner does not declare, an empty property name that
//! would be declared or asserted, and a non-positive vector dimension
//! are all [`OntologyError::Mapping`] errors naming the owner and
//! construct.

mod element;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use indexmap::IndexMap;
use ontology_graph_spec::model::node::Node;
use ontology_graph_spec::model::relationship::{Relationship, RelationshipTarget};
use ontology_graph_spec::model::GraphModel;
use relate_names::SmallName;
use relate_parser::{
    GraphTypeBody, GraphTypeConstraintSpec, GraphTypeEdgeTypeSpec, GraphTypeElementRef,
    GraphTypeNodeTypeSpec, GraphTypePropertyType,
};

use crate::OntologyError;
use element::{Element, ElementDecorations, ElementKind};

/// The conversion's result: the compiled CIP-176 body and the skip
/// reports — the descriptive constructs the conversion left out, each
/// as `"<what> on <where>"`, distinct and sorted.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphTypeMapping {
    /// The compiled graph-type body, in the parser's canonical form.
    pub body: GraphTypeBody,
    /// What the conversion skipped, distinct and sorted.
    pub skipped: Vec<String>,
}

/// Compile a decoded ontology document into the CIP-176 graph-type
/// body `db.ontology.apply` sets on the database, together with the
/// conversion's skip reports (ADR-0226 §2, ADR-0364 §5, ADR-0487 §3,
/// ADR-0667, ADR-0668, ADR-0744 §4).
///
/// Relationship entries are converted first — an endpoint that resolves
/// to no node is a relationship's own failure — then node entries; the
/// body's element order is each map's document order.
///
/// # Errors
///
/// [`OntologyError::Mapping`] when the document is spec-valid but the
/// graph-type body cannot express it: a node entry with no identifying
/// label, two node entries sharing one identifying label (ADR-0668), a
/// relationship entry with the empty-string type, an endpoint naming no
/// `nodes` entry or carrying a label the referenced node does not have,
/// a relationship entry restating an earlier entry's resolved endpoint
/// pair with a different declaration (ADR-0668), a `PROPERTY_TYPE`
/// constraint, an `EXISTS` constraint covering several properties, a
/// constraint property the owner does not declare, an empty property
/// name that would be declared or asserted, two properties resolving to
/// one name, or a non-positive vector dimension (ADR-0364 §5.4).
pub fn to_graph_type_body(doc: &GraphModel) -> Result<GraphTypeMapping, OntologyError> {
    let mut skipped: Vec<String> = Vec::new();
    let mut constraints: Vec<GraphTypeConstraintSpec> = Vec::new();
    // Relationship entries first — an endpoint that resolves to no node
    // is a relationship's own failure — then node entries; the body's
    // element order is each map's document order. Both halves push
    // into the two accumulators — the skip reports and the constraint
    // definitions — the same threading, so neither returns a second
    // vector for the caller to splice.
    let edge_types = compile_relationship_types(doc, &mut skipped, &mut constraints)?;
    let node_types = compile_node_types(doc, &mut skipped, &mut constraints)?;

    // The mapper's one reported shape: distinct, sorted.
    skipped.sort();
    skipped.dedup();

    Ok(GraphTypeMapping {
        body: GraphTypeBody {
            node_types,
            edge_types,
            constraints,
            drop_constraint_names: Vec::new(),
        },
        skipped,
    })
}

/// One relationship entry's record in its type's group (ADR-0668): the
/// declaring entry's id, the entry, and its resolved endpoint pair —
/// named, so the group's consumers read fields instead of counting
/// tuple positions.
struct TypeRecord<'a> {
    /// The entry's id in the document's map.
    key: &'a str,
    /// The declaring entry.
    entry: &'a Relationship,
    /// The entry's resolved endpoint pair.
    pair: ResolvedPair<'a>,
}

/// The relationship half of the conversion (ADR-0668): every entry's
/// endpoints resolved and grouped by the entry's type, then the
/// per-type declaration verdict — a type's resolved endpoint pairs
/// decide whether it defines a graph type, and the verdict is reached
/// before any payload compiles, so a skipped type's declarations never
/// refuse the document. The groups keep first-declaration order, so
/// the body's edge order is the entries' document order. The answer is
/// the compiled edge type specs; the constraint definitions accumulate
/// into `constraints`.
fn compile_relationship_types(
    doc: &GraphModel,
    skipped: &mut Vec<String>,
    constraints: &mut Vec<GraphTypeConstraintSpec>,
) -> Result<Vec<GraphTypeEdgeTypeSpec>, OntologyError> {
    let mut edge_types = Vec::with_capacity(doc.relationships.len());
    let mut by_type: IndexMap<&str, Vec<TypeRecord>> =
        IndexMap::with_capacity(doc.relationships.len());
    for (key, entry) in &doc.relationships {
        // The published schema requires the `type` member and the
        // library's decode enforces it; the empty-string spelling is
        // the one form that still reaches the converter, and it fails
        // here naming the entry.
        if entry.r#type.is_empty() {
            return Err(ElementKind::Relationship.mapping(key, "has no type."));
        }
        let pair = ResolvedPair {
            from: endpoint(key, "from", &entry.from, &doc.nodes)?,
            to: endpoint(key, "to", &entry.to, &doc.nodes)?,
        };
        by_type
            .entry(entry.r#type.as_str())
            .or_default()
            .push(TypeRecord {
                key: key.as_str(),
                entry,
                pair,
            });
    }
    for (rel_type, records) in &by_type {
        if let TypeVerdict::Compiled(compiled) = compile_declared_type(rel_type, records, skipped)?
        {
            edge_types.push(compiled.spec);
            constraints.extend(compiled.constraints);
        }
    }
    Ok(edge_types)
}

/// The node half of the conversion: one node type spec per entry with
/// the duplicate-label gate (ADR-0668) and the all-unrepresentable
/// drop verdict — a node entry whose content is all unrepresentable
/// (no property declarations, not even `ANY NOT NULL` ones, and no
/// implied labels) has no node type spec to build: the element type is
/// dropped with a skip report, and its constraints stay as definitions
/// on the label. The answer is the compiled node type specs; the
/// constraint definitions accumulate into `constraints`.
fn compile_node_types(
    doc: &GraphModel,
    skipped: &mut Vec<String>,
    constraints: &mut Vec<GraphTypeConstraintSpec>,
) -> Result<Vec<GraphTypeNodeTypeSpec>, OntologyError> {
    let mut node_types = Vec::with_capacity(doc.nodes.len());
    // The identifying label → first declaring entry key: the duplicate
    // gate and the refusal's named declarer in one table (ADR-0668).
    let mut declared_labels: HashMap<&str, &str> = HashMap::with_capacity(doc.nodes.len());
    for (key, entry) in &doc.nodes {
        let label = entry
            .labels
            .identifier
            .as_deref()
            .ok_or_else(|| no_identifying_label(key))?;
        // One label, one node type (ADR-0668): a node type's identity
        // is its identifying label, so a second entry declaring a
        // declared label is a duplicate the mapping refuses by name —
        // never a body the graph-type validation would refuse late and
        // generically.
        if let Some(first) = declared_labels.insert(label, key.as_str()) {
            return Err(ElementKind::Node.mapping(
                key,
                format_args!(
                    "restates the identifying label of node '{}' ({}); one label, one \
                     node type",
                    first, label
                ),
            ));
        }
        let element = Element {
            key: key.as_str(),
            kind: ElementKind::Node,
            properties: &entry.properties,
            constraints: &entry.constraints,
        };
        // The one element-compilation prelude: declarations, resolution
        // tables and every element-level skip report (the optional
        // labels included, ADR-0667).
        let compiled = element.compile(ElementDecorations::of_node(entry), skipped)?;
        // The compiled-or-dropped verdict as one value: the spec is
        // built here when the entry has representable content, and the
        // constraint target's `implies` is derived from it — never a
        // bool beside its own negation. A dropped element's
        // constraints stay as definitions on the label, aimed without
        // implying a declared node type.
        let spec = if compiled.declarations.is_empty() && entry.labels.implied.is_empty() {
            skipped.push(format!("element type {} has no representable content", key));
            None
        } else {
            Some(GraphTypeNodeTypeSpec {
                alias: None,
                identifying_label: SmallName::from_name(label),
                implied_labels: entry
                    .labels
                    .implied
                    .iter()
                    .map(|l| SmallName::from_name(l.as_str()))
                    .collect(),
                properties: compiled.declarations,
            })
        };
        let target = label_ref(label, spec.is_some());
        if let Some(spec) = spec {
            node_types.push(spec);
        }
        constraints.extend(element.constraint_specs(&compiled.names, target)?);
    }
    Ok(node_types)
}

/// One type's compiled declaration (ADR-0668): the edge type spec its
/// single declared pair builds and that pair's compiled constraints.
struct CompiledType {
    spec: GraphTypeEdgeTypeSpec,
    constraints: Vec<GraphTypeConstraintSpec>,
}

/// One type group's verdict (ADR-0668): compiled, or dropped for the
/// one known reason — the type is declared across more than one
/// distinct resolved endpoint pair, so it defines no graph type at
/// all. The skip report is composed inside
/// [`compile_declared_type`], where the reason is known, so the caller
/// reads the verdict and never re-encodes the decision as a sentinel
/// or re-derives the report.
enum TypeVerdict {
    /// The type's single declared pair, compiled — boxed to keep the
    /// verdict's two shapes from tripling the decision's footprint
    /// (the drop verdict carries nothing).
    Compiled(Box<CompiledType>),
    /// The type defines no graph type — no spec, no endpoint, property
    /// or constraint rows; the type-level skip report is already
    /// pushed, and the vocabulary alone seeds the load.
    Dropped,
}

/// One type group's decision (ADR-0668): the conflicting-restatement
/// refusal when a later entry restates the pair with a different
/// declaration; the compiled declaration when the type declares
/// exactly one pair (an identical restatement compiles once); the
/// [`TypeVerdict::Dropped`] verdict when the type is declared across
/// more than one endpoint pair. The group's records arrive in document
/// order, so the first is the pair's declaration and each later record
/// of the same pair restates it — the first entry's spelling is the
/// one the spec carries.
fn compile_declared_type<'a>(
    rel_type: &str,
    records: &[TypeRecord<'a>],
    skipped: &mut Vec<String>,
) -> Result<TypeVerdict, OntologyError> {
    // A group is created by a push, so it is never empty.
    let (first, rest) = records
        .split_first()
        .expect("a group is created by a push, so it is never empty");
    if rest
        .iter()
        .any(|record| record.pair.labels() != first.pair.labels())
    {
        // Several distinct resolved pairs (ADR-0668): the type defines
        // no graph type at all — no spec, no endpoint, property or
        // constraint rows — and the type-level report is the type's
        // one skip entry.
        skipped.push(format!(
            "relationship type {rel_type} is declared by multiple entries, none of which \
             is applied"
        ));
        return Ok(TypeVerdict::Dropped);
    }
    let declaration = compiled_payload(first.key, rel_type, first.entry, skipped)?;
    for record in rest {
        let restated = compiled_payload(record.key, rel_type, record.entry, skipped)?;
        if restated != declaration {
            return Err(ElementKind::Relationship.mapping(
                record.key,
                format_args!(
                    "restates the endpoint pair of relationship '{}' ({} from {} to {}) \
                     with a different declaration; one endpoint pair, one declaration",
                    first.key, rel_type, first.pair.from.label, first.pair.to.label
                ),
            ));
        }
    }
    Ok(TypeVerdict::Compiled(Box::new(CompiledType {
        spec: GraphTypeEdgeTypeSpec {
            alias: None,
            identifying_label: SmallName::from_name(rel_type),
            properties: declaration.properties,
            source: label_ref(first.pair.from.label, first.pair.from.implies),
            target: label_ref(first.pair.to.label, first.pair.to.implies),
        },
        constraints: declaration.constraints,
    })))
}

/// The compiled payload of one relationship declaration (ADR-0668):
/// the entry's property declarations and constraint specs — the one
/// structural comparison an identical restatement must match, so a
/// field added to the compiled declaration joins the identity by
/// construction. The entry's descriptive fields contribute their skip
/// entries on the way: neither a declaration's nor a restatement's are
/// applied, so each reports under its own id.
fn compiled_payload(
    key: &str,
    rel_type: &str,
    entry: &Relationship,
    skipped: &mut Vec<String>,
) -> Result<PairPayload, OntologyError> {
    let element = Element {
        key,
        kind: ElementKind::Relationship,
        properties: &entry.properties,
        constraints: &entry.constraints,
    };
    // The one element-compilation prelude (a relationship entry's
    // endpoint cardinalities report beside it — they are the entry's).
    let compiled = element.compile(ElementDecorations::of_relationship(entry), skipped)?;
    cardinality_skips(skipped, key, "from", &entry.from);
    cardinality_skips(skipped, key, "to", &entry.to);
    Ok(PairPayload {
        properties: compiled.declarations,
        constraints: element.constraint_specs(&compiled.names, label_ref(rel_type, true))?,
    })
}

/// The compiled payload of one declaration (ADR-0668): the entry's
/// property declarations and constraint specs, the unit the
/// restatement policy compares.
#[derive(PartialEq)]
struct PairPayload {
    properties: Vec<GraphTypePropertyType>,
    constraints: Vec<GraphTypeConstraintSpec>,
}

/// One resolved relationship endpoint (ADR-0668): the label the target
/// resolves to, and whether the reference names a declared element
/// type.
#[derive(Clone, Copy, PartialEq)]
struct ResolvedEndpoint<'a> {
    label: &'a str,
    implies: bool,
}

/// One relationship entry's resolved endpoint pair (ADR-0668): the two
/// resolved endpoints — the pair an entry declares, the restatement
/// policy's key and the per-type declaration count's unit.
#[derive(Clone, Copy, PartialEq)]
struct ResolvedPair<'a> {
    from: ResolvedEndpoint<'a>,
    to: ResolvedEndpoint<'a>,
}

impl ResolvedPair<'_> {
    /// The pair's identity (ADR-0668): the two endpoint labels — two
    /// spellings of one endpoint (a node reference and a label-only
    /// reference naming the same label) resolve to the same endpoint,
    /// and the reference's `implies` bit is an artifact of the
    /// spelling, not of the endpoint.
    fn labels(&self) -> (&str, &str) {
        (self.from.label, self.to.label)
    }
}

/// The skip entry one endpoint's cardinality contributes, in the
/// `cardinality on <relationship>.<end>` shape.
fn cardinality_skips(
    skips: &mut Vec<String>,
    rel_id: &str,
    end: &str,
    target: &RelationshipTarget,
) {
    let carried =
        target.count.is_some() || target.min_count.is_some() || target.max_count.is_some();
    if carried {
        skips.push(format!("cardinality on {rel_id}.{end}"));
    }
}

/// The mapping error for a node entry with no identifying label — the
/// one construction the endpoint resolution and the node loop share (a
/// spec-valid node can lack one; the converter fails it, ADR-0364
/// §5.4), composed through the one node Mapping envelope.
fn no_identifying_label(node_id: &str) -> OntologyError {
    ElementKind::Node.mapping(node_id, "has no identifying label.")
}

/// The endpoint references' carried-string rule — the one deliberate
/// divergence from the element decorations' empty-only `carried` (in
/// `element.rs`): whitespace-only `node` and `label` values count as
/// absent (the crate's model carries both as plain strings, empty
/// meaning absent), so a blank reference never resolves as a name. The
/// rules are named differently so the divergence is visible at every
/// call site.
fn carried_trimmed(value: &str) -> Option<&str> {
    (!value.trim().is_empty()).then_some(value)
}

/// One resolved relationship endpoint: a target naming a node resolves
/// to that node's identifying label (a label the target also carries
/// must spell it exactly), a label-only target is a plain label
/// reference with no declared-type implication, and a target with
/// neither names no node at all. Endpoint references resolve through
/// the document's own `nodes` map — it is keyed by the entry id
/// already, so no second index is built over it.
fn endpoint<'a>(
    rel_id: &str,
    end: &str,
    target: &'a RelationshipTarget,
    nodes: &'a IndexMap<String, Node>,
) -> Result<ResolvedEndpoint<'a>, OntologyError> {
    // The unknown-node refusal, composed through the one relationship
    // Mapping envelope.
    let unknown = |node_id: &str| {
        ElementKind::Relationship.mapping(
            rel_id,
            format_args!("references unknown '{end}' node '{node_id}'."),
        )
    };
    // The two-field decision in one match — the node reference and the
    // label, each carried or absent (whitespace-only counts as
    // absent): a named node with an optional exact label, a label-only
    // reference, or neither.
    match (
        carried_trimmed(&target.node),
        carried_trimmed(&target.label),
    ) {
        // The node reference resolves first, before the label check: a
        // target naming a node maps to that node's identifying label
        // (an explicit label must spell it exactly).
        (Some(node_id), label) => {
            let node = nodes.get(node_id).ok_or_else(|| unknown(node_id))?;
            let identifier = node
                .labels
                .identifier
                .as_deref()
                .ok_or_else(|| no_identifying_label(node_id))?;
            // A carried label has exactly one effect — it must spell
            // the resolved identifier — so it is one guard: the
            // refusal names the label it refused, and the
            // carried/absent split stays visible in the tuple match
            // above.
            if let Some(label) = label.filter(|label| *label != identifier) {
                return Err(ElementKind::Relationship.mapping(
                    rel_id,
                    format_args!(
                        "references '{end}' node '{node_id}' with label '{label}', \
                         which the node does not have."
                    ),
                ));
            }
            Ok(ResolvedEndpoint {
                label: identifier,
                implies: true,
            })
        }
        // A label-only target: a plain label reference with no
        // declared-type implication.
        (None, Some(label)) => Ok(ResolvedEndpoint {
            label,
            implies: false,
        }),
        // Neither: the target names no node and no label — the
        // published schema accepts the empty target, and the body
        // cannot express an endpoint that names nothing, so the
        // refusal is the target's own, naming the entry, the end and
        // the rule.
        (None, None) => Err(ElementKind::Relationship.mapping(
            rel_id,
            format_args!(
                "has a '{end}' target naming neither a node nor a label; a target names \
                 a node or a label"
            ),
        )),
    }
}

/// An endpoint or constraint label reference in the parser's canonical
/// `(:Label =>)` shape: no alias, and `implies` set when the reference
/// names a declared element type.
fn label_ref(label: &str, implies: bool) -> GraphTypeElementRef {
    GraphTypeElementRef::InSitu {
        alias: None,
        label: SmallName::from_name(label),
        implies,
    }
}
