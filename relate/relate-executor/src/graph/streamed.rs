//! One streamed row group of the column source (ADR-0734 point 8): the
//! group's ascending ids beside the promoted columns decoded for that
//! group, the unit the index, statistics, census and constraint builders
//! walk. The source decodes and hands one group at a time, so a
//! whole-population reader holds one group's columns whatever the
//! checkpoint's row-group count.

use std::collections::HashSet;

use relate_core::{NodeId, Value};

use crate::exec::chunk::Column;

use super::Graph;

/// One decoded row group: the group's ascending node ids and the part's
/// promoted columns, in the part's own column order.
pub(crate) struct StreamedGroup<'a> {
    ids: &'a [i64],
    columns: &'a [(String, Column)],
}

impl Graph {
    /// Stream the source's row groups and visit every row a streamed builder
    /// reads (ADR-0734 point 8): the row's id is in `candidates` (`None` =
    /// every id the source holds), the source still covers it at the
    /// commit's snapshot, its live version is the restore's base row
    /// (`RESTORED_XMIN`), and it carries `label` when one is given (`None` =
    /// the `*` pair's any-label bucket). The one covered-row gate the
    /// index, statistics, census and constraint builders share. `visit` gets
    /// the row's group, its number in the group and its id; a written or
    /// deleted row, an id the source does not hold, and another label's row
    /// are skipped, so the builder's compact walk answers them.
    ///
    /// Returns the ids the source answered — the builder walks every other
    /// candidate from the compact records — or `None` when no source is
    /// attached, `candidates` is empty, or a group fails to decode: the
    /// compact records answer alone.
    pub(crate) fn stream_covered_rows(
        &self,
        candidates: Option<&HashSet<NodeId>>,
        label: Option<u32>,
        mut visit: impl FnMut(&StreamedGroup<'_>, usize, NodeId),
    ) -> Option<HashSet<NodeId>> {
        if candidates.is_some_and(HashSet::is_empty) {
            return None;
        }
        let ts = self.commit_ts();
        let mut covered = HashSet::new();
        let streamed = self.stream_source_rows(&mut |group| {
            for (row, &id) in group.ids().iter().enumerate() {
                if candidates.is_some_and(|ids| !ids.contains(&id))
                    || !self.source_covers_node(ts, id)
                {
                    continue;
                }
                let Some(vers) = self.nodes.get(&id) else {
                    continue;
                };
                let Some(ver) = vers.live() else {
                    continue;
                };
                // A written row's live version is in the compact records;
                // the restore's base row is the source's.
                if ver.xmin != super::restore::RESTORED_XMIN {
                    continue;
                }
                if label.is_some_and(|label| !ver.live.has_label(label)) {
                    continue;
                }
                covered.insert(id);
                visit(group, row, id);
            }
        });
        streamed.then_some(covered)
    }
}

// Without the `vortex-store` feature no source attaches, so the view's
// accessors have no caller; the type itself is named by the no-op stub.
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
impl<'a> StreamedGroup<'a> {
    pub(crate) fn new(ids: &'a [i64], columns: &'a [(String, Column)]) -> Self {
        Self { ids, columns }
    }

    /// The group's ascending node ids.
    pub(crate) fn ids(&self) -> &'a [i64] {
        self.ids
    }

    /// The row's value for `key`, `None` when the cell is null (an absent
    /// property) or the part does not carry the key — the same absent-or-
    /// present reading the source's batched read answers with.
    pub(crate) fn value(&self, row: usize, key: &str) -> Option<Value> {
        let (_, column) = self.columns.iter().find(|(name, _)| name == key)?;
        present(column.value_at(row))
    }

    /// Visit every promoted value the row carries, by the column's bare key.
    pub(crate) fn for_each(&self, row: usize, mut visit: impl FnMut(&str, &Value)) {
        for (name, column) in self.columns {
            let value = column.value_at(row);
            if !value.is_null() {
                visit(name, &value);
            }
        }
    }
}

/// A decoded cell as an absent-or-present property value: the column's null
/// slot is an absent property, never a read-through to a default.
fn present(value: Value) -> Option<Value> {
    if value.is_null() {
        None
    } else {
        Some(value)
    }
}
