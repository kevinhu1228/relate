//! The spill-backed graph the checkpoint codec dumps (ADR-0724). Nodes get
//! dense ids in input order; a fixed-width index record per row points at
//! its property bytes in an append-only file, so a row read is one window
//! hit. Catalog state (theater, indexes) is delegated to an empty engine
//! graph, so the checkpoint image is exactly what the engine writes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use relate_catalog::{ConstraintDef, IndexDef};
use relate_core::temporal::{datetime_from_epoch, Temporal};
use relate_core::{Error, Node, NodeId, PropertyMap, RelId, Relationship, Result, Value};
use relate_engine_api::{CheckpointDirty, CheckpointDirtyMarks, CheckpointTheater, GraphExport};
use relate_executor::Graph;

use crate::spill::{SpillReader, SpillWriter};

const NO_PROPS: u64 = u64::MAX;
const NODE_REC: usize = 16;
const REL_REC: usize = 32;

#[derive(Default)]
struct Interner {
    ids: HashMap<String, u32>,
    names: Vec<String>,
}

impl Interner {
    fn id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let id = to_u32(self.names.len());
        self.ids.insert(name.to_string(), id);
        self.names.push(name.to_string());
        id
    }
}

pub struct GraphBuilder {
    keys: Interner,
    label_sets: HashMap<Vec<String>, u32>,
    label_list: Vec<Arc<Vec<String>>>,
    types: Interner,
    node_idx: SpillWriter,
    node_props: SpillWriter,
    rel_idx: SpillWriter,
    rel_props: SpillWriter,
    nodes: i64,
    rels: i64,
    scratch: Vec<u8>,
}

fn io(e: std::io::Error) -> Error {
    Error::storage(format!("import spill failed: {e}"))
}

impl GraphBuilder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            keys: Interner::default(),
            label_sets: HashMap::new(),
            label_list: Vec::new(),
            types: Interner::default(),
            node_idx: SpillWriter::new().map_err(io)?,
            node_props: SpillWriter::new().map_err(io)?,
            rel_idx: SpillWriter::new().map_err(io)?,
            rel_props: SpillWriter::new().map_err(io)?,
            nodes: 0,
            rels: 0,
            scratch: Vec::new(),
        })
    }

    fn props(&mut self, props: &[(String, Value)], to_rels: bool) -> Result<u64> {
        if props.is_empty() {
            return Ok(NO_PROPS);
        }
        let mut buf = std::mem::take(&mut self.scratch);
        buf.clear();
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(to_u32(props.len())).to_le_bytes());
        for (key, value) in props {
            buf.extend_from_slice(&self.keys.id(key).to_le_bytes());
            encode(value, &mut buf);
        }
        let len = to_u32(buf.len() - 4);
        buf[..4].copy_from_slice(&len.to_le_bytes());
        let writer = if to_rels {
            &mut self.rel_props
        } else {
            &mut self.node_props
        };
        let at = writer.append(&buf).map_err(io)?;
        self.scratch = buf;
        Ok(at)
    }

    /// Add a node, returning its dense id.
    pub fn add_node(&mut self, labels: &[String], props: &[(String, Value)]) -> Result<NodeId> {
        let set = match self.label_sets.get(labels) {
            Some(id) => *id,
            None => {
                let id = to_u32(self.label_list.len());
                self.label_list.push(Arc::new(labels.to_vec()));
                self.label_sets.insert(labels.to_vec(), id);
                id
            }
        };
        let off = self.props(props, false)?;
        let mut rec = [0u8; NODE_REC];
        rec[..4].copy_from_slice(&set.to_le_bytes());
        rec[8..].copy_from_slice(&off.to_le_bytes());
        self.node_idx.append(&rec).map_err(io)?;
        self.nodes += 1;
        Ok(self.nodes - 1)
    }

    pub fn add_rel(
        &mut self,
        start: NodeId,
        end: NodeId,
        rel_type: &str,
        props: &[(String, Value)],
    ) -> Result<RelId> {
        let ty = self.types.id(rel_type);
        let off = self.props(props, true)?;
        let mut rec = [0u8; REL_REC];
        rec[..8].copy_from_slice(&start.to_le_bytes());
        rec[8..16].copy_from_slice(&end.to_le_bytes());
        rec[16..20].copy_from_slice(&ty.to_le_bytes());
        rec[24..].copy_from_slice(&off.to_le_bytes());
        self.rel_idx.append(&rec).map_err(io)?;
        self.rels += 1;
        Ok(self.rels - 1)
    }

    /// Seal the spill files and attach the schema entries (ADR-0724).
    pub fn finish(self, indexes: Vec<IndexDef>) -> Result<ImportGraph> {
        let catalog = Graph::default();
        for def in indexes {
            catalog.install_named_index(def)?;
        }
        Ok(ImportGraph {
            keys: self.keys.names,
            label_list: self.label_list,
            types: self.types.names,
            node_idx: self.node_idx.finish().map_err(io)?,
            node_props: self.node_props.finish().map_err(io)?,
            rel_idx: self.rel_idx.finish().map_err(io)?,
            rel_props: self.rel_props.finish().map_err(io)?,
            nodes: self.nodes,
            rels: self.rels,
            catalog,
            fault: Mutex::new(None),
        })
    }
}

pub struct ImportGraph {
    keys: Vec<String>,
    label_list: Vec<Arc<Vec<String>>>,
    types: Vec<String>,
    node_idx: SpillReader,
    node_props: SpillReader,
    rel_idx: SpillReader,
    rel_props: SpillReader,
    nodes: i64,
    rels: i64,
    catalog: Graph,
    /// The first spill read or decode failure: the export trait answers
    /// `Option`, so a failure is latched here and the publish step fails the
    /// run on it instead of the checkpoint silently skipping the record.
    fault: Mutex<Option<String>>,
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}
fn i64_at(b: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

impl ImportGraph {
    /// Latch the first failure and answer `None`.
    fn fail<T>(&self, what: String) -> Option<T> {
        self.fault
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert(what);
        None
    }

    /// The first spill failure seen while the checkpoint read the graph.
    pub fn fault(&self) -> Option<String> {
        self.fault.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn read(&self, reader: &SpillReader, off: u64, buf: &mut [u8], what: &str) -> Option<()> {
        reader
            .read(off, buf)
            .map_err(|e| self.fail::<()>(format!("{what}: {e}")))
            .ok()
    }

    fn decode_props(&self, reader: &SpillReader, off: u64) -> Option<Arc<PropertyMap>> {
        let mut map = PropertyMap::new();
        if off != NO_PROPS {
            let mut len = [0u8; 4];
            self.read(reader, off, &mut len, "property record length")?;
            let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
            self.read(reader, off + 4, &mut body, "property record")?;
            let mut cur = Cursor { b: &body, at: 0 };
            let Some(entries) = cur.u32() else {
                return self.fail("a truncated property record".into());
            };
            for _ in 0..entries {
                let Some(key) = cur.u32().and_then(|k| self.keys.get(k as usize)).cloned() else {
                    return self.fail("a property record names an unknown key".into());
                };
                let Some(value) = decode(&mut cur) else {
                    return self.fail(format!("a truncated or unknown value for '{key}'"));
                };
                map.insert(key, value);
            }
        }
        Some(Arc::new(map))
    }

    /// The spill's own node read, `None` for a miss or a logged spill
    /// fault — the [`GraphExport::node_at`] arm wraps it (a local spill
    /// read cannot carry a storage tier's decode error).
    fn spill_node(&self, id: NodeId) -> Option<Node> {
        if !(0..self.nodes).contains(&id) {
            return None;
        }
        let mut rec = [0u8; NODE_REC];
        self.read(
            &self.node_idx,
            id as u64 * NODE_REC as u64,
            &mut rec,
            "node record",
        )?;
        let Some(labels) = self.label_list.get(u32_at(&rec, 0) as usize) else {
            return self.fail(format!("node {id} names an unknown label set"));
        };
        let labels = Arc::clone(labels);
        let properties = self.decode_props(&self.node_props, u64_at(&rec, 8))?;
        Some(Node {
            id,
            labels,
            properties,
        })
    }
}

/// Spilled temporal tags (after the five scalar tags 0-4).
const TAG_DATE: u8 = 5;
const TAG_LOCAL_DATETIME: u8 = 6;
const TAG_DATETIME: u8 = 7;

fn encode(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Int(i) => {
            out.push(0);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Float(f) => {
            out.push(1);
            out.extend_from_slice(&f.to_le_bytes());
        }
        Value::Bool(b) => {
            out.push(2);
            out.push(u8::from(*b));
        }
        Value::String(s) => {
            out.push(3);
            out.extend_from_slice(&(to_u32(s.len())).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        Value::List(items) => {
            out.push(4);
            out.extend_from_slice(&(to_u32(items.len())).to_le_bytes());
            for item in items.iter() {
                encode(item, out);
            }
        }
        Value::Temporal(t) => {
            // tag, epoch seconds, nanos, and for an instant its offset
            // (header.rs `storable` admits only these three forms)
            let (tag, at, offset) = match t {
                Temporal::Date(d) => (
                    TAG_DATE,
                    d.and_hms_opt(0, 0, 0).expect("midnight exists"),
                    0,
                ),
                Temporal::LocalDateTime(n) => (TAG_LOCAL_DATETIME, *n, 0),
                Temporal::DateTime { utc, offset, .. } => (TAG_DATETIME, *utc, *offset),
                other => unreachable!("header.rs storable refuses {other:?}"),
            };
            let at = at.and_utc();
            out.push(tag);
            out.extend_from_slice(&at.timestamp().to_le_bytes());
            out.extend_from_slice(&at.timestamp_subsec_nanos().to_le_bytes());
            if tag == TAG_DATETIME {
                out.extend_from_slice(&offset.to_le_bytes());
            }
        }
        // The importer produces only the kinds above (header.rs).
        other => unreachable!("the importer never builds {other:?}"),
    }
}

/// A bounds-checked reader over one spilled property record: a truncated
/// record is `None` in every arm, never a panic.
struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let out = self.b.get(self.at..end)?;
        self.at = end;
        Some(out)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

fn decode(c: &mut Cursor<'_>) -> Option<Value> {
    Some(match c.u8()? {
        0 => Value::Int(c.i64()?),
        1 => Value::Float(f64::from_bits(c.i64()? as u64)),
        2 => Value::Bool(c.u8()? != 0),
        3 => {
            let n = c.u32()? as usize;
            Value::String(Arc::from(std::str::from_utf8(c.take(n)?).ok()?))
        }
        4 => {
            let n = c.u32()? as usize;
            let mut items = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                items.push(decode(c)?);
            }
            Value::List(Arc::new(items))
        }
        tag @ (TAG_DATE | TAG_LOCAL_DATETIME | TAG_DATETIME) => {
            let (secs, nanos) = (c.i64()?, c.u32()?);
            let Ok(Temporal::DateTime { utc, .. }) = datetime_from_epoch(secs, nanos.into()) else {
                return None;
            };
            Value::Temporal(match tag {
                TAG_DATE => Temporal::Date(utc.date()),
                TAG_LOCAL_DATETIME => Temporal::LocalDateTime(utc),
                _ => Temporal::DateTime {
                    utc,
                    offset: i32::from_le_bytes(c.take(4)?.try_into().ok()?),
                    zone: None,
                },
            })
        }
        _ => return None,
    })
}

impl GraphExport for ImportGraph {
    fn commit_ts(&self) -> u64 {
        1
    }
    fn next_node_id(&self) -> i64 {
        self.nodes
    }
    fn next_rel_id(&self) -> i64 {
        self.rels
    }
    fn live_node_count(&self) -> usize {
        self.nodes as usize
    }
    fn checkpoint_dirty(&self) -> CheckpointDirty {
        CheckpointDirty::default()
    }
    fn all_node_ids_at(&self, _ts: u64) -> Vec<NodeId> {
        (0..self.nodes).collect()
    }
    fn all_rel_ids_at(&self, _ts: u64) -> Vec<RelId> {
        (0..self.rels).collect()
    }
    fn node_at(&self, id: NodeId, _ts: u64) -> Result<Option<Node>> {
        Ok(self.spill_node(id))
    }
    fn rel_at(&self, id: RelId, _ts: u64) -> Option<Relationship> {
        if !(0..self.rels).contains(&id) {
            return None;
        }
        let mut rec = [0u8; REL_REC];
        self.read(
            &self.rel_idx,
            id as u64 * REL_REC as u64,
            &mut rec,
            "relationship record",
        )?;
        let Some(rel_type) = self.types.get(u32_at(&rec, 16) as usize).cloned() else {
            return self.fail(format!("relationship {id} names an unknown type"));
        };
        let properties = self.decode_props(&self.rel_props, u64_at(&rec, 24))?;
        Some(Relationship {
            id,
            start: i64_at(&rec, 0),
            end: i64_at(&rec, 8),
            rel_type,
            properties,
        })
    }
    fn node_checkpoint_bytes(&self, _id: NodeId, _ts: u64) -> Result<Option<u64>> {
        Ok(None)
    }
    fn rel_checkpoint_bytes(&self, _id: RelId, _ts: u64) -> Result<Option<u64>> {
        Ok(None)
    }
    fn named_indexes(&self) -> Vec<IndexDef> {
        self.catalog.named_indexes()
    }
    fn named_constraints(&self) -> Vec<ConstraintDef> {
        self.catalog.named_constraints()
    }
    fn checkpoint_theater_for_write(&self) -> Result<CheckpointTheater> {
        self.catalog.checkpoint_theater_for_write()
    }
    fn graph_type_spec(&self) -> Result<Option<String>> {
        GraphExport::graph_type_spec(&self.catalog)
    }
    fn catalog_ddl(&self) -> Vec<String> {
        GraphExport::catalog_ddl(&self.catalog)
    }
}

impl CheckpointDirtyMarks for ImportGraph {
    fn take_checkpoint_dirty(&self) -> CheckpointDirty {
        CheckpointDirty::default()
    }
    fn merge_checkpoint_dirty(&self, _dirty: &CheckpointDirty) {}
}

/// An id, count or record length that the spill format stores in 32 bits.
/// Exceeding it means a single value or table past 4 GiB entries: refuse
/// loudly instead of wrapping.
pub(crate) fn to_u32(n: usize) -> u32 {
    u32::try_from(n).expect("spill format stores ids and lengths in 32 bits")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spill_read_failure_is_latched_not_skipped() {
        let mut b = GraphBuilder::new().unwrap();
        b.add_node(&["P".to_string()], &[("n".to_string(), Value::Int(1))])
            .unwrap();
        let g = b.finish(Vec::new()).unwrap();
        assert!(g.node_at(0, 0).unwrap().is_some() && g.fault().is_none());
        // a property offset past the end of the spill: unreadable
        assert!(g.decode_props(&g.node_props, 1 << 40).is_none());
        assert!(g.fault().is_some_and(|f| f.contains("property record")));
    }
}
