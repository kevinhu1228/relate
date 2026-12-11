//! The encode pipeline (ADR-0406 §5, ADR-0877): render the graph back
//! into the vault's files — the learned-schema regeneration, the
//! node-file plan, the link plan, the render and the views, each one
//! named pass below in pipeline order; [`encode`] is the wiring. The
//! host guards, journals and applies the patch it answers with.
//!
//! Extracted from `mod.rs` (the no-1k-line rule, LABS-311); the
//! label-key rule (ADR-0806) lives in [`super::label_keys`] — this
//! file's plan loop drives its write-side wrapper.

use std::collections::{BTreeMap, BTreeSet};

use relate_core::{Error, Result};
use relate_markdown as md;
use relate_model::folder_codec::{
    EncodeInput, EncodeNode, EncodeRel, FolderFile, FolderPatch, NodeKey, MAX_FOLDER_PATH_BYTES,
};
use relate_model::{CypherValue, IndexMap};
use serde_json::Value as Json;

use super::label_keys::{
    derive_key_name, extract_key_value, labelless_node_refusal, path_budget_refusal,
    refuse_body_property_key, view_name_refusal, Carrier, LabelKeyPlan,
};
use super::record::{LearnedSchema, MarkdownRecord};
use super::vault::path_is_view;
use super::views;
use super::{
    infer_key_for_checkpoint, refusal_text, vault_key, MarkdownBodyProperties, NodePlan, Placement,
    NODE_FILE_SUFFIX, VAULT_LABEL,
};

/// The checkpoint's wall clock, read once by the orchestrator — the
/// derived views stay pure over plan + changes (the changelog's date
/// heading is this time; the graph's commit counter is not a clock). A
/// clock before the epoch is reported, never silently dated as
/// 1970-01-01.
fn checkpoint_millis() -> Result<u64> {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .map_err(|e| Error::storage(format!("the system clock is before the epoch: {e}")))
}

/// The node's primary label: the alphabetically first label — the one
/// spelling consulted by the learned-key retention, the key inference,
/// and the plan loop (never insertion order, which a rewrite can
/// change between the three). `None` for a label-less node: both the
/// commit gate (`MarkdownCodec::check`) and the plan loop (`key_choice`)
/// fail it closed through [`labelless_node_refusal`].
pub(super) fn primary_label(node: &EncodeNode) -> Option<&str> {
    node.labels.iter().min().map(String::as_str)
}

/// An exchanged property map in the vault's JSON spelling — the
/// render, link and inference passes' one conversion, straight from the
/// exchange's persisted form (ADR-0834 §4) with no detour through
/// engine values; `what` names the carrier in the refusal.
fn json_props(
    props: &IndexMap<String, CypherValue>,
    what: impl std::fmt::Display,
) -> Result<serde_json::Map<String, Json>> {
    relate_model::serde_value::props_to_json(props)
        .map_err(|e| md::vault_unsupported(format!("{what}: invalid graph property {e}")))
}

/// The learned schema, regenerated from the census (ADR-0406 §2,
/// ADR-0875): known keys stay (dropped for labels the graph no longer
/// holds), the rel-type vocabulary is the union of what was learned and
/// what the graph now holds, and labels the schema does not know
/// (bootstrap, drift) get the same deterministic key inference load
/// uses — skipping each label's body properties.
fn regenerate_learned(
    previous: &LearnedSchema,
    nodes: &[EncodeNode],
    rels: &[EncodeRel],
    bodies: &MarkdownBodyProperties,
) -> Result<LearnedSchema> {
    let mut learned = previous.clone();
    for rel in rels {
        learned.rel_types.insert(rel.rel_type.clone());
    }
    // One census: the by-label map of the live labeled nodes is both
    // the retention verdict and the inference's input — the converted
    // property maps are built only for labels the schema does not know,
    // never for the whole graph on the checkpoint hot path.
    let mut by_label: BTreeMap<&str, Vec<&EncodeNode>> = BTreeMap::new();
    for node in nodes {
        if let Some(primary) = primary_label(node) {
            by_label.entry(primary).or_default().push(node);
        }
    }
    learned
        .keys
        .retain(|label, _| by_label.contains_key(label.as_str()));
    for (label, nodes) in &by_label {
        if learned.keys.contains_key(*label) {
            continue;
        }
        // The exchanged property map, converted to the vault's Json
        // shape once for the inference (the render pass's conversion).
        let entries: Vec<BTreeMap<String, Json>> = nodes
            .iter()
            .map(|node| {
                Ok(json_props(&node.props, format_args!("node {}", node.id))?
                    .into_iter()
                    .collect())
            })
            .collect::<Result<Vec<_>>>()?;
        let entries: Vec<&BTreeMap<String, Json>> = entries.iter().collect();
        learned.keys.insert(
            label.to_string(),
            infer_key_for_checkpoint(&entries, bodies, label),
        );
    }
    Ok(learned)
}

/// The plan phase's two path views, one carrier naming the policy each
/// carries — both under the vault's one identity fold: the walked
/// vault's existing paths and the in-progress plan's decided paths
/// (whose [`Self::claim`] owns the test-and-insert in one call).
struct PlanPaths<'a> {
    existing_folded: &'a BTreeSet<String>,
    planned_folded: &'a mut BTreeSet<String>,
}

impl PlanPaths<'_> {
    fn claim(&mut self, folded: &str, collision: impl FnOnce() -> String) -> Result<()> {
        if self.planned_folded.contains(folded) {
            return Err(md::vault_unsupported(collision()));
        }
        self.planned_folded.insert(folded.to_owned());
        Ok(())
    }
}

/// Plan every node's file: the learned key property → filename, the
/// reserved-view refusal, the :Vault root round-trip, and the collision
/// check.
fn plan_node_files(
    nodes: &[EncodeNode],
    learned: &LearnedSchema,
    existing_folded: &BTreeSet<String>,
    bodies: &MarkdownBodyProperties,
) -> Result<BTreeMap<i64, NodePlan>> {
    let mut plans: BTreeMap<i64, NodePlan> = BTreeMap::new();
    let mut planned_folded: BTreeSet<String> = BTreeSet::new();
    let mut label_keys = LabelKeyPlan::of(learned);
    for node in nodes {
        let mut paths = PlanPaths {
            existing_folded,
            planned_folded: &mut planned_folded,
        };
        let plan = plan_node(node, &mut label_keys, &mut paths, bodies)?;
        plans.insert(node.id, plan);
    }
    Ok(plans)
}

/// One node's key choice: the primary label, the learned key property's
/// name and string value, the sanitized vault name derived from it, and
/// the sorted extra labels beyond the primary.
struct KeyChoice<'a> {
    primary: &'a str,
    key_name: String,
    key_value: &'a str,
    name: String,
    extra_labels: Vec<String>,
}

fn key_choice<'a>(
    node: &'a EncodeNode,
    label_keys: &LabelKeyPlan,
    bodies: &MarkdownBodyProperties,
) -> Result<KeyChoice<'a>> {
    let primary = primary_label(node).ok_or_else(|| labelless_node_refusal(node.id))?;
    let key_name = label_keys
        .key_for(primary)
        .expect("the by-label inference pass keyed every labeled node")
        .to_string();
    if bodies.is_body_property(primary, &key_name) {
        return Err(refuse_body_property_key(
            Carrier::Node(node.id),
            primary,
            &key_name,
        ));
    }
    let key_value = extract_key_value(node, primary, &key_name)?;
    let name = derive_key_name(Carrier::Node(node.id), primary, key_value)?;
    let mut extra_labels = node.labels.clone();
    extra_labels.retain(|label| label.as_str() != primary);
    extra_labels.sort();
    Ok(KeyChoice {
        primary,
        key_name,
        key_value,
        name,
        extra_labels,
    })
}

fn planned_path(dir: Option<&str>, name: &str) -> String {
    match dir {
        Some(dir) => format!("{dir}/{name}{NODE_FILE_SUFFIX}"),
        None => format!("{name}{NODE_FILE_SUFFIX}"),
    }
}

fn placement(
    carrier: Carrier<'_>,
    primary: &str,
    name: &str,
    paths: &PlanPaths<'_>,
) -> Result<(Placement, String)> {
    if super::is_root_label(primary) {
        let path = planned_path(None, name);
        if !paths.existing_folded.contains(&md::fold_case(&path)) {
            return Err(md::vault_unsupported(format!(
                "{carrier} has the reserved root label :{VAULT_LABEL} but no existing root \
                 file; the engine never writes to the vault root — give it a real label \
                 directory"
            )));
        }
        Ok((Placement::Root, path))
    } else {
        let dir = md::sanitize_label(primary)
            .map_err(|e| md::vault_unsupported(format!("{carrier}: {}", refusal_text(&e))))?;
        if super::is_root_label(&dir) {
            return Err(md::vault_unsupported(format!(
                "{carrier} of label {primary} sanitizes to the reserved root directory \
                 '{VAULT_LABEL}'; rename the label"
            )));
        }
        let path = planned_path(Some(&dir), name);
        Ok((Placement::Label { dir }, path))
    }
}

fn plan_node(
    node: &EncodeNode,
    label_keys: &mut LabelKeyPlan,
    paths: &mut PlanPaths<'_>,
    bodies: &MarkdownBodyProperties,
) -> Result<NodePlan> {
    let KeyChoice {
        primary,
        key_name,
        key_value,
        name,
        extra_labels,
    } = key_choice(node, label_keys, bodies)?;
    let carrier = Carrier::Node(node.id);
    let (placement, path) = placement(carrier, primary, &name, paths)?;
    if path.len() > MAX_FOLDER_PATH_BYTES {
        return Err(path_budget_refusal(carrier, primary, &key_name, path.len()));
    }
    if path_is_view(&path) {
        return Err(view_name_refusal(carrier, primary, &key_name, &path));
    }
    paths.claim(&md::fold_case(&path), || {
        format!(
            "two nodes of label {primary} share the key value '{key_value}'; the vault \
             filename would collide"
        )
    })?;
    let vault_key = vault_key(placement.link_label(), &name);
    label_keys.enforce(node, primary, &name, &extra_labels)?;
    Ok(NodePlan {
        primary: primary.to_string(),
        placement,
        name,
        vault_key,
        extra_labels,
        path,
    })
}

/// Outgoing link lists by source node id, then relationship type.
type LinksByStart = BTreeMap<i64, BTreeMap<String, Vec<md::LinkEntry>>>;

/// The relationship plan, built in one pass over the relationships: each
/// source node's outgoing link lists, sorted. A link list is a set
/// (ADR-0406 §2), so two relationships of one source, type, target and
/// properties would write one link: refused, never merged (ADR-0877).
fn build_links(
    relationships: &[EncodeRel],
    plans: &BTreeMap<i64, NodePlan>,
) -> Result<LinksByStart> {
    let mut links_by_start: LinksByStart = BTreeMap::new();
    for rel in relationships {
        let end = plans
            .get(&rel.end)
            .expect("the plan loop keyed every node before its relationships");
        // An empty property map converts to the empty map (the codec's
        // converter iterates nothing) — no special case on either side
        // of the codec.
        let entry = md::LinkEntry {
            target: md::LinkTarget::Full {
                label: end.placement.link_label().to_string(),
                key: end.name.clone(),
            },
            properties: json_props(&rel.props, format_args!("relationship {}", rel.id))?
                .into_iter()
                .collect(),
        };
        links_by_start
            .entry(rel.start)
            .or_default()
            .entry(rel.rel_type.clone())
            .or_default()
            .push(entry);
    }
    for (start, by_type) in links_by_start.iter_mut() {
        for (rel_type, entries) in by_type.iter_mut() {
            let count = entries.len();
            *entries = md::LinkEntry::sorted_dedup(std::mem::take(entries));
            if entries.len() != count {
                let source = &plans
                    .get(start)
                    .expect("the plan loop keyed every node before its relationships")
                    .vault_key;
                return Err(md::vault_unsupported(format!(
                    "{source} has two {rel_type} relationships to one target with the same \
                     properties; a link list holds each link once — give them different \
                     properties or delete one"
                )));
            }
        }
    }
    Ok(links_by_start)
}

/// What rendering a label's node files produced: the planned files'
/// bytes and the vector-indexed properties keyed for the sidecar's
/// embeddings map.
type RenderedNodes = (BTreeMap<String, Vec<u8>>, BTreeMap<String, Json>);

/// Render every node file into the planned map, lifting the
/// vector-indexed properties into the sidecar's embeddings map — the
/// render pass reads the plan; it never re-derives labels, keys, or
/// paths.
fn render_node_files(
    nodes: &[EncodeNode],
    plans: &BTreeMap<i64, NodePlan>,
    mut links_by_start: LinksByStart,
    vector_props: &BTreeSet<(String, String)>,
    rel_types: &BTreeSet<String>,
    bodies: &MarkdownBodyProperties,
) -> Result<RenderedNodes> {
    let mut planned: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut embeddings: BTreeMap<String, Json> = BTreeMap::new();
    for node in nodes {
        let plan = plans
            .get(&node.id)
            .expect("the plan loop planned every node");
        let mut properties = json_props(&node.props, format_args!("node {}", node.id))?;
        // The label's vector properties in the set's ascending order —
        // the BTreeSet's ordering is the documented determinism (no
        // second sort).
        for property in vector_props
            .iter()
            .filter(|(label, _)| label.as_str() == plan.primary)
            .map(|(_, property)| property)
        {
            if let Some(value) = properties.remove(property) {
                if !value.is_null() {
                    embeddings.insert(format!("{}#{property}", plan.vault_key), value);
                }
            }
        }
        let doc = md::NodeDoc {
            primary_label: plan.primary.clone(),
            extra_labels: plan.extra_labels.clone(),
            properties: properties.into_iter().collect(),
            links: links_by_start.remove(&node.id).unwrap_or_default(),
        };
        // The label's resolved body-property list (ADR-0460) — the
        // same resolution the load side consulted, from the same
        // configuration the open resolved.
        let rendered = md::render_node_doc(&doc, rel_types, bodies.resolve(&plan.primary))
            .map_err(|e| md::vault_unsupported(format!("{}: {}", plan.path, refusal_text(&e))))?;
        planned.insert(plan.path.clone(), rendered.into_bytes());
    }
    Ok((planned, embeddings))
}

/// Encode the graph into the vault's files (ADR-0406 §5, ADR-0877): the
/// learned schema regenerated, every node planned and rendered with its
/// outgoing links, the vector-indexed properties lifted into the
/// record's embeddings, the views regenerated over the plan and the
/// changes since the files the host read. The patch writes every node
/// file whose bytes change and every view, deletes every node file no
/// node renders to, and keys every node whose vault key changed; the
/// record carries the learned schema, the body configuration in the form
/// the sidecar records and the embeddings.
pub(super) fn encode(
    input: &EncodeInput<'_>,
    record: MarkdownRecord,
    explicit_bodies: Option<&MarkdownBodyProperties>,
) -> Result<(FolderPatch, MarkdownRecord)> {
    let (nodes, rels) = (&input.graph.nodes, &input.graph.rels);
    let existing: BTreeMap<&str, &[u8]> = input
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.bytes.as_slice()))
        .collect();
    let existing_folded: BTreeSet<String> =
        existing.keys().map(|path| md::fold_case(path)).collect();
    let super::ResolvedBodies {
        materialized: bodies,
        recorded,
    } = super::resolve_bodies(explicit_bodies, &record.bodies)?;
    let learned = regenerate_learned(&record.learned, nodes, rels, &bodies)?;

    let plans = plan_node_files(nodes, &learned, &existing_folded, &bodies)?;
    let links_by_start = build_links(rels, &plans)?;
    let (mut planned, embeddings) = render_node_files(
        nodes,
        &plans,
        links_by_start,
        input.vector_properties,
        &learned.rel_types,
        &bodies,
    )?;
    let changes = changes_since(&existing, &planned);
    let views = views::render(&plans, &changes, checkpoint_millis()?);

    // The one diff feeds the patch too: an added or changed node file
    // is written, a removed one deleted, an unchanged one left alone.
    let mut writes: Vec<FolderFile> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    for change in changes {
        match change {
            views::Change::Added(path) | views::Change::Changed(path) => {
                let bytes = planned
                    .remove(&path)
                    .expect("an added or changed file is a planned one");
                writes.push(FolderFile { path, bytes });
            }
            views::Change::Removed(path) => deletes.push(path),
        }
    }
    writes.extend(views.into_iter().map(|(path, text)| FolderFile {
        path,
        bytes: text.into_bytes(),
    }));
    let keys = nodes
        .iter()
        .filter_map(|node| {
            let key = &plans
                .get(&node.id)
                .expect("the plan loop planned every node")
                .vault_key;
            (node.key.as_deref() != Some(key.as_str())).then(|| NodeKey {
                id: node.id,
                key: key.clone(),
            })
        })
        .collect();
    let record = MarkdownRecord {
        learned,
        bodies: recorded,
        embeddings,
    };
    Ok((
        FolderPatch {
            writes,
            deletes,
            keys,
        },
        record,
    ))
}

/// The changelog input: which node files are new, gone, or changed
/// relative to the files as the host read them.
fn changes_since(
    existing: &BTreeMap<&str, &[u8]>,
    planned: &BTreeMap<String, Vec<u8>>,
) -> Vec<views::Change> {
    let mut changes: Vec<views::Change> = Vec::new();
    for (path, bytes) in planned {
        match existing.get(path.as_str()) {
            None => changes.push(views::Change::Added(path.clone())),
            Some(current) if *current != bytes.as_slice() => {
                changes.push(views::Change::Changed(path.clone()))
            }
            Some(_) => {}
        }
    }
    for path in existing.keys() {
        if !planned.contains_key(*path) {
            changes.push(views::Change::Removed(path.to_string()));
        }
    }
    changes
}
