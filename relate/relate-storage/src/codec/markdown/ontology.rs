//! The vault-committed ontology file (ADR-0649): a reserved, non-`.md`
//! document at the vault root — `ontology.yaml` or `ontology.json` —
//! that is the vault's committed schema. It is user-owned content the
//! engine reads and never writes: the walk takes `.md` files only, so
//! it is invisible to the node load, the view regeneration and the
//! checkpoint's deletion phase alike. Its declarations travel with
//! the vault through version control the way the per-machine sidecar
//! cannot.
//!
//! Two halves, by where they may land: the **learned-schema seed**
//! (the relationship-type vocabulary, the per-label key properties)
//! applies inside the load — learned facts are not in the schema text
//! mirror, so the seed cannot read as drift. The **committed
//! schema** (the document, its graph type, its extension-envelope
//! indexes) rides the [`CommittedSchema`] carrier to the facade's
//! open tail and is applied there through the replay path — the
//! mirror's open-time verification compares the checkpointed state
//! (ADR-0481 §4), so a committed change must land after it.
//!
//! The document engine is the published spec library (ADR-0744 §4):
//! the extraction below reads its typed model — `NodeIndex` and
//! `IndexOption` included — through the `relate-ontology` re-exports.

use std::collections::{BTreeMap, BTreeSet};

use relate_core::{Error, Result, Value as CypherValue};
use relate_engine_api::redo::IndexKindSpec;
use relate_markdown as md;
use relate_ontology::{canonical_json, ConstraintType, GraphModel, IndexOption, IndexType};

use super::manifest::LearnedSchema;
use crate::snapshot::{CommittedIndex, CommittedSchema};
use crate::vfs::Vfs;

/// The vault-committed ontology file's one naming policy: every refusal
/// of the file wraps its reason with the file's name through this
/// helper — never a re-spelled inline closure or bespoke `format!` at a
/// refusal site, so the wrapping text has one home whatever the
/// underlying failure class.
fn file_error(file: &str, e: impl std::fmt::Display) -> Error {
    md::vault_error(format!("ontology file {file}: {e}"))
}

/// The ontology file's YAML spelling, at the vault root.
pub(super) const VAULT_ONTOLOGY_YAML: &str = "ontology.yaml";
/// The ontology file's JSON spelling, at the vault root.
pub(super) const VAULT_ONTOLOGY_JSON: &str = "ontology.json";

/// One candidate source of the vault's committed ontology (ADR-0649
/// decision 1, widened by ADR-0719 decision 2): a fixed root spelling
/// found on disk, or the file the store config's locator declares —
/// each carrying how it came to be a candidate, so a refusal names it
/// without re-deriving that.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OntologySource<'a> {
    Fixed(&'a str),
    Declared(&'a str),
}

impl<'a> OntologySource<'a> {
    /// The root-relative path the VFS opens.
    fn path(self) -> &'a str {
        match self {
            Self::Fixed(path) | Self::Declared(path) => path,
        }
    }

    /// How the ambiguous-source refusal names this candidate.
    fn label(self) -> String {
        match self {
            Self::Fixed(path) => path.to_string(),
            Self::Declared(path) => format!(
                "{path} (declared by {}'s markdown.ontology)",
                relate_core::STORE_CONFIG_FILE
            ),
        }
    }
}

/// The ambiguous-source refusal (ADR-0649 decision 1, widened to the
/// locator by ADR-0719 decision 2): more than one source for the one
/// committed document — both fixed spellings, or a declared locator
/// beside a fixed spelling naming a different file — refused naming
/// every source before any is read.
fn ambiguous_source_refusal(sources: &[OntologySource<'_>]) -> Error {
    let named: Vec<String> = sources.iter().map(|source| source.label()).collect();
    md::vault_error(format!(
        "the vault's committed ontology has more than one source ({}); \
         a vault's committed ontology is one document — keep one",
        named.join(", ")
    ))
}

/// The vault-committed ontology, extracted for the load: the
/// learned-schema seed plus the committed schema the open tail
/// applies.
pub(super) struct VaultOntology {
    /// Relationship types the document declares — map-form frontmatter
    /// entries under any of them are declared (ADR-0406 §2's bootstrap
    /// ambiguity, answered by the committed schema instead of a
    /// scattered bare-link declaration).
    rel_types: BTreeSet<String>,
    /// The identifying label's identity fold (ADR-0647) → its key
    /// property (`key: true`): the filename-mirroring property for
    /// that label's files, the OKF Concept ID declared rather than
    /// inferred. Keyed by the fold — the same identity relation the
    /// walked labels fold under — so [`Self::bind_keys`] meets the
    /// declarations and the walked labels at one direct lookup.
    keys: BTreeMap<String, String>,
    /// The committed half, riding the reusable carrier (ADR-0649):
    /// the document itself, its graph type, and its extension-envelope
    /// indexes — embedded, never re-declared field-by-field, so a
    /// carrier change reaches this module through the type.
    committed: CommittedSchema,
}

/// The vault's committed ontology source — the one selection policy,
/// shared by the load and the clone carry: the fixed spellings found on
/// disk, then the declared locator, and one choice over them. None is no
/// committed document, one is that file's root-relative path, more than
/// one is the ambiguous source, refused before any is read. A declared
/// locator's target must exist: the declaration replaced the fixed
/// spellings, so nothing falls back to them — the refusal is the config
/// file's own, through its one wrap.
fn resolve_ontology_source(vfs: &dyn Vfs, locator: Option<&str>) -> Result<Option<String>> {
    let mut sources: Vec<OntologySource<'_>> = Vec::new();
    for spelling in [VAULT_ONTOLOGY_YAML, VAULT_ONTOLOGY_JSON] {
        if vfs.exists(spelling)? {
            sources.push(OntologySource::Fixed(spelling));
        }
    }
    if let Some(declared) = locator {
        if !vfs.exists(declared)? {
            return Err(crate::store_config::file_error(format!(
                "the markdown.ontology locator names '{declared}', which does not exist"
            )));
        }
        // The locator arrives canonical, so a locator naming a fixed
        // spelling is that one file — its declaration, not a second
        // source.
        sources.retain(|source| source.path() != declared);
        sources.push(OntologySource::Declared(declared));
    }
    match sources.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(only.path().to_string())),
        _ => Err(ambiguous_source_refusal(&sources)),
    }
}

/// The committed ontology file's bytes, through the ontology document
/// class's own bounded read (ADR-0120 §3): the metadata proof (a
/// past-bound file refused before any byte is fetched), the
/// opened-handle proof, the exact read and the after-read re-proof all
/// come from the one home. Every failure names the file.
fn read_committed_bytes(vfs: &dyn Vfs, name: &str) -> Result<Vec<u8>> {
    crate::snapshot::read_bounded_vfs_path(vfs, name, &crate::snapshot::ONTOLOGY_DOC)
        .map_err(|e| file_error(name, e))
}

/// The markdown codec's carry row (ADR-0719): the committed ontology
/// file the source root resolves — a fixed spelling or the file the
/// carried `markdown.ontology` locator names — copied verbatim to the
/// same path in the destination, so a carried locator names a file the
/// clone holds. A locator naming a missing file refuses with the open's
/// own refusal.
pub(crate) fn carry_committed_ontology(
    source: &dyn Vfs,
    dest: &crate::StoreTarget,
    config: &crate::store_config::StoreConfig,
) -> Result<()> {
    if let Some(path) = resolve_ontology_source(source, config.markdown_ontology())? {
        let bytes = read_committed_bytes(source, &path)?;
        crate::vfs::atomic_write(&*dest.vfs(), &path, &bytes)?;
    }
    Ok(())
}

/// Read the vault's committed ontology, `None` when the vault carries
/// no such file. `locator` is the store config's `markdown.ontology`
/// key
/// (ADR-0719 decision 2): present, it replaces the fixed root
/// spellings for this store. Fails closed on every shape that would
/// make the file a schema the engine cannot hold: both spellings
/// present (an ambiguous source), a locator beside an undeclared
/// fixed spelling (the widened pair refusal), a declared locator
/// whose target does not exist, a document past the ontology document
/// class's 16 MiB bound (ADR-0120 §3 — the file is untrusted input),
/// a document that does not parse or validate against the pinned
/// Ontology Graph Spec (ADR-0487), or one whose graph type
/// [ADR-0226](relate_ontology)'s converter cannot express — each
/// refusal names the file.
pub(super) fn read_vault_ontology(
    vfs: &dyn Vfs,
    locator: Option<&str>,
) -> Result<Option<VaultOntology>> {
    let Some(name) = resolve_ontology_source(vfs, locator)? else {
        return Ok(None);
    };
    let bytes = read_committed_bytes(vfs, &name)?;
    let document =
        relate_ontology::parse_ontology_document(&bytes).map_err(|e| file_error(&name, e))?;

    // The expressibility gate: the file claims to be the store's
    // schema, so the engine must be able to hold its graph type — the
    // same conversion `db.ontology.apply` runs (ADR-0226), proven at
    // open rather than at first apply. A relationship entry without a
    // `type` cannot reach here (the published schema requires the
    // member); the empty-string spelling and every other
    // inexpressible construct fail here naming the file.
    let body = relate_ontology::to_graph_type_body(&document)
        .map_err(|e| file_error(&name, e))?
        .body;
    let graph_type = relate_engine_api::graph_type::GraphTypeSpec::from_body(&body)
        .map_err(|e| file_error(&name, e))?;

    // The vocabulary: every declared relationship type, by its Neo4j
    // type token. The expressibility gate above refused the
    // empty-string type naming the file, so a surviving entry's type
    // is that gate's proven invariant — expected here, never
    // re-refused with a second text.
    let mut rel_types = BTreeSet::new();
    for relationship in document.relationships.values() {
        rel_types.insert(relationship.r#type.clone());
    }

    // The key declarations (ADR-0649 §2), keyed by the identity fold:
    // [`keys_of`] refuses both ambiguity shapes closed — a two-key node
    // type, and two node types whose identifying labels collide under
    // the fold.
    let keys = keys_of(&document).map_err(|what| file_error(&name, what))?;

    let indexes = indexes_of(&document).map_err(|what| file_error(&name, what))?;
    let canonical = canonical_json(&document).map_err(|e| file_error(&name, e))?;

    Ok(Some(VaultOntology {
        rel_types,
        keys,
        committed: CommittedSchema {
            document: canonical,
            graph_type,
            indexes,
        },
    }))
}

/// One key declaration as the fold-keyed table holds it (see
/// [`keys_of`]): the declaring node type's identifying label — kept for
/// the collision refusal, which names both declarers — and the declared
/// key property, the fact the returned map answers.
struct KeyDeclaration {
    /// The declaring node type's identifying label.
    label: String,
    /// The declared key property.
    key: String,
}

/// Extract the key declarations (ADR-0649 §2): each node type's
/// identifying label and its key property — the property's addressable
/// id is its name (the map key, never the display name,
/// ADR-0364 §5.1). A key declaration is a `KEY` constraint entry
/// covering exactly one property: the decode turns the `key: true`
/// shorthand into exactly that, so both spellings of the declaration
/// bind. The returned map is keyed by the vault's one identity
/// relation (the composed fold, ADR-0647) so the declarations and the
/// walked labels meet at one direct lookup in
/// [`VaultOntology::bind_keys`]. Every ambiguity shape refuses closed:
/// an explicitly empty identifying label (the module's present-but-
/// empty policy, as the index-name extraction refuses its own), a node
/// type declaring two key properties, and two node types whose
/// identifying labels collide under the fold — never a silent
/// first-wins by map order. The refusal reasons are bare —
/// [`read_vault_ontology`] wraps each with the file's name once.
fn keys_of(document: &GraphModel) -> std::result::Result<BTreeMap<String, String>, String> {
    // One table: the fold → the key declaration ([`KeyDeclaration`]).
    // The fold keys it — the identity relation the declarations bind
    // through — and the declared label rides the value for the
    // collision refusal's message, naming both node types.
    let mut declared: BTreeMap<String, KeyDeclaration> = BTreeMap::new();
    for (node_id, node) in &document.nodes {
        // The module's present-but-empty policy, one spelling: an
        // explicitly empty identifying label is a hand edit, not an
        // absent member — refused naming the entry, exactly as the
        // index-name extraction refuses its own empty name.
        let label = match node.labels.identifier.as_deref() {
            Some("") => {
                return Err(format!(
                    "node type '{node_id}' declares an empty identifying label; a label \
                     is non-empty"
                ))
            }
            Some(label) => label,
            None => continue,
        };
        // A node type's key declarations: the property lists its `KEY`
        // constraint entries cover, retained per entry — the decode
        // turns the `key: true` shorthand into exactly that shape, so
        // both spellings of the declaration bind, and the arms below
        // read the real declaration structure.
        let keys: Vec<&[String]> = node
            .constraints
            .values()
            .filter(|constraint| constraint.r#type == ConstraintType::Key)
            .map(|constraint| constraint.properties.as_slice())
            .collect();
        match keys.as_slice() {
            [] => continue,
            [[only]] => {
                // The insert answers the previous declaration under the
                // same fold — one lookup, the collision check and the
                // insert one operation, never a check-then-insert pair
                // that could drift apart.
                if let Some(first) = declared.insert(
                    md::fold_case(label),
                    KeyDeclaration {
                        label: label.to_string(),
                        key: only.to_string(),
                    },
                ) {
                    return Err(format!(
                        "node types '{}' and '{label}' declare the same identifying \
                         label under the vault's identity fold; one label, one key \
                         declaration",
                        first.label
                    ));
                }
            }
            // The many arm reads the retained structure: which many
            // shape happened — one property asserted by several
            // entries, or several distinct properties — is the
            // extracted verdict's ([`many_declarations_refusal`]).
            _ => return Err(many_declarations_refusal(label, &keys)),
        }
    }
    Ok(declared
        .into_iter()
        .map(|(fold, declaration)| (fold, declaration.key))
        .collect())
}

/// The many-shape verdict for a node type whose `KEY` entries cover
/// anything but exactly one property (see [`keys_of`]'s many arm):
/// the distinct properties the entries cover decide which many shape
/// happened — one property asserted by several entries (the
/// decode-expanded `key` flag beside an explicit entry naming the same
/// property), or several distinct properties — so the verdict reads
/// the retained structure, not the entry count.
fn many_declarations_refusal(label: &str, keys: &[&[String]]) -> String {
    let mut distinct: Vec<&str> = keys
        .iter()
        .flat_map(|props| props.iter())
        .map(String::as_str)
        .collect();
    distinct.sort_unstable();
    distinct.dedup();
    // The declared clause is selected once and the model fact composed
    // once — the two arms cannot drift apart.
    let declared = match distinct.as_slice() {
        [one] => format!("the key property '{one}' more than once"),
        _ => "more than one key property".to_owned(),
    };
    format!("node type '{label}' declares {declared}; a node type has one Concept ID")
}

/// The two list fields an index entry declares — the typed field name
/// the exactly-one refusals render. Each variant carries its own
/// singular and plural spellings (an appended `s` would read
/// "propertys"), so both refusals read correctly and the vocabulary
/// lives in one place.
#[derive(Clone, Copy)]
enum IndexListField {
    /// The index's `labels` list.
    Label,
    /// The index's `properties` list.
    Property,
}

impl IndexListField {
    /// The field's plural spelling.
    fn plural(self) -> &'static str {
        match self {
            Self::Label => "labels",
            Self::Property => "properties",
        }
    }
}

impl std::fmt::Display for IndexListField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Label => f.write_str("label"),
            Self::Property => f.write_str("property"),
        }
    }
}

/// Extract the extension-envelope indexes (ADR-0649 §5): node entries
/// install under their labels; relationship entries are refused — the
/// engine's catalog row does not yet round-trip a relationship index,
/// and a committed file declares only what every open can hold. The
/// catalog row holds one label and one property; entries declaring
/// more of either are refused the same way. The typed model
/// (ADR-0744 §4) carries the indexes as `NodeIndex` values: the kind,
/// the labels, the properties and the typed option payload read off
/// the entry directly. The refusal reasons are bare —
/// [`read_vault_ontology`] wraps each with the file's name once.
fn indexes_of(document: &GraphModel) -> std::result::Result<Vec<CommittedIndex>, String> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    // An absent section is an empty iteration, never an early return:
    // the relationship refusal below runs unconditionally, so a
    // committed file that declares indexes on relationships refuses
    // the same way whether or not it also declares nodes.
    for (_, node) in &document.nodes {
        for (index_id, index) in &node.extensions.indexes {
            // Absent names default to the entry's id; an explicitly
            // empty name is a hand edit, not an absent member —
            // refused naming the entry, never silently rewritten to
            // the id.
            let name = match index.name.as_deref() {
                Some("") => {
                    return Err(format!(
                        "index '{index_id}' declares an empty name; an index name is non-empty"
                    ))
                }
                absent => absent.unwrap_or(index_id).to_string(),
            };
            if !seen.insert(name.clone()) {
                return Err(format!(
                    "index '{name}' is declared more than once in the document"
                ));
            }
            let kind = index_kind(&index.r#type)?;
            // The surviving entry of each exactly-one check is the
            // fact the row below is built from — never a clone of the
            // whole list the check just proved held one.
            let label = exactly_one(&index.labels, IndexListField::Label, &name)?;
            let property = exactly_one(&index.properties, IndexListField::Property, &name)?;
            let options = options_of(index.options.as_ref())
                .map_err(|what| format!("index '{name}': {what}"))?;
            out.push(CommittedIndex {
                name,
                detail: relate_engine_api::redo::IndexDetailSpec {
                    kind,
                    relationship: false,
                    labels: vec![label.to_string()],
                    properties: vec![property.to_string()],
                    with_properties: Vec::new(),
                },
                options,
            });
        }
    }
    // A relationship entry's index envelopes are refused as a class:
    // the catalog row the engine holds does not round-trip them.
    for (id, relationship) in &document.relationships {
        if !relationship.extensions.indexes.is_empty() {
            return Err(format!(
                "relationship '{id}' declares indexes; relationship indexes are \
                 not held from the vault file"
            ));
        }
    }
    Ok(out)
}

/// One list field's "exactly one entry" check — the catalog row holds
/// one label and one property, and the two fields' refusals share one
/// shape, naming the field and the index. The answer is the surviving
/// entry, so the row is built from the fact the check proved.
fn exactly_one<'a>(
    list: &'a [String],
    field: IndexListField,
    name: &str,
) -> std::result::Result<&'a str, String> {
    match list {
        [only] => Ok(only.as_str()),
        [] => Err(format!("index '{name}' declares no {}", field.plural())),
        _ => Err(format!(
            "index '{name}' must declare exactly one {field} (multi-{} indexes are not \
             held from the vault file)",
            field.plural()
        )),
    }
}

/// The index-kind classifier, one match owning both the mapping and
/// the refusal: the token vocabulary the published model carries
/// (`FULLTEXT | POINT | RANGE | TEXT | VECTOR | LOOKUP`) against the
/// kinds the engine's catalog row holds. `LOOKUP` is spec-valid but
/// not held from the vault file.
fn index_kind(kind: &IndexType) -> std::result::Result<IndexKindSpec, String> {
    // The token→kind mapping lives once, in the engine's own
    // display-name table — this arm holds only the vault file's policy
    // over the parsed kinds.
    match IndexKindSpec::from_display_name(kind.as_str()) {
        Some(kind) if kind.is_lookup() => {
            Err("the LOOKUP index kind is not held from the vault file".to_string())
        }
        Some(kind) => Ok(kind),
        None => Err(format!(
            "index type '{}' is not one the engine holds",
            kind.as_str()
        )),
    }
}

/// The typed option payload → the engine's value model, carrying only
/// what differs from the option's default (the same normalization the
/// canonical form writes, ADR-0744 §4: an explicitly written default
/// is indistinguishable from an absent member in the published model).
/// The members decode through the scalar-only canonical helper
/// ([`CypherValue::from_json_scalars`] — no `_type` shape-sniffing),
/// and the spec's flat-scalar-or-list rule fails closed over the
/// member's shape: a mapping member (nothing the spec's index options
/// define) is refused naming the key, exactly as the typed conversion
/// the engine swap removed did.
fn options_of(
    options: Option<&IndexOption>,
) -> std::result::Result<BTreeMap<String, CypherValue>, String> {
    let Some(options) = options else {
        return Ok(BTreeMap::new());
    };
    // The published model's own serde view is the one home for the
    // option spellings: every key below is the crate's `#[serde(rename)]`
    // string and every omission its `skip_serializing_if` default — a
    // crate release that adds an option field surfaces here (visible,
    // never silently dropped), and no dotted key or default is spelled
    // twice. The `type` tag names the kind the vault's index row
    // already carries; the config members are the answer. The crate's
    // own serializers fail on a non-finite coordinate rather than
    // write null — the failure carries its reason, never dropped.
    let mut members = match serde_json::to_value(options) {
        Ok(serde_json::Value::Object(members)) => members,
        Err(e) => return Err(format!("the index's options are not representable: {e}")),
        // An internally tagged enum's serde view is always a map; any
        // other `Ok` shape is a crate release changing the encode —
        // the unshaped value is named, never folded into the error
        // above.
        Ok(unshaped) => {
            return Err(format!(
                "the index's options are not representable: {unshaped}"
            ))
        }
    };
    members.remove("type");
    members
        .into_iter()
        .map(|(key, value)| {
            if holds_a_mapping(&value) {
                return Err(format!("option '{key}' holds a mapping"));
            }
            Ok((key, CypherValue::from_json_scalars(&value)))
        })
        .collect()
}

/// Whether one option member's JSON shape is a mapping, or a list
/// holding one — the spec's index options are flat scalars and lists,
/// so a mapping is either a foreign extension or a hand edit, and
/// both fail closed naming the key that carried it.
fn holds_a_mapping(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(_) => true,
        serde_json::Value::Array(items) => items.iter().any(holds_a_mapping),
        _ => false,
    }
}

impl VaultOntology {
    /// Seed the load's vocabulary: the file's relationship types join
    /// the set the map-form classification consults, before the parse
    /// runs. The key declarations deliberately do NOT seed here —
    /// they bind after the parse, against the walked labels, through
    /// [`Self::bind_keys`].
    pub(super) fn seed_vocabulary(&self, learned: &mut LearnedSchema) {
        learned.rel_types.extend(self.rel_types.iter().cloned());
    }

    /// Bind the file's key declarations to the walked labels, through
    /// the vault's one identity relation (the case fold, composed —
    /// ADR-0647): a declaration whose label differs only in case or
    /// normalization from a label directory (`label: person` for
    /// `Person/`) binds to the walked canonical spelling, never
    /// silently missing it. Binding overrides both the sidecar's
    /// stale record and the value-matching inference — a declared key
    /// that disagrees with a filename refuses the load, exactly as
    /// ADR-0649 decision 2 records. A declaration matching no walked
    /// label under the fold is a forward declaration — the schema
    /// describes a label the vault does not carry yet — and stays
    /// inert: the keys map is keyed by walked labels only, and the
    /// vocabulary of an absent label has nothing to bind.
    ///
    /// The walked labels arrive as the canonicalization pass's own
    /// fold→canonical-label table — the declarations are keyed by the
    /// same fold ([`keys_of`]), so each declaration meets the walked
    /// spelling at one direct lookup, never a re-folded walked set.
    pub(super) fn bind_keys(
        &self,
        label_folds: &BTreeMap<String, String>,
        keys: &mut BTreeMap<String, String>,
        learned: &mut LearnedSchema,
    ) {
        // The walked table is fold-unique (canonicalize_by_fold dropped
        // the losers) and the declarations are keyed by the same fold,
        // so each declaration matches at most one walked label at a
        // direct lookup — no re-fold, and no remove: the fold-collision
        // case was refused where the declarations were built.
        for (fold, key) in &self.keys {
            let Some(walked_label) = label_folds.get(fold) else {
                continue;
            };
            keys.insert(walked_label.clone(), key.clone());
            learned.keys.insert(walked_label.clone(), key.clone());
        }
    }

    /// The committed half: carried to the facade's open tail, applied
    /// through the replay path — never inside the load, where the
    /// schema text mirror's verification would read it as drift.
    pub(super) fn into_committed(self) -> CommittedSchema {
        self.committed
    }
}
