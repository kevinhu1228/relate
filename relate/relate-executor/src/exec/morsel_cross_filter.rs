//! Morsel-batch cross-slot predicate evaluation (`a <> b`, `a = b`,
//! `[NOT] (a)-[:T]-(b)`, `[NOT] EXISTS { (a)-[:T]-(b) }`) inside
//! `MorselPipeline`.
//!
//! Each compiled [`CrossSlotFilter`] attaches to the earliest pipeline stage
//! where both referenced node slots are bound (`max_slot == 0` at the start
//! stage; `max_slot == j + 1` at hop `j`), with integer node comparisons sorted
//! ahead of CSR edge-existence probes so cheap comparisons clear
//! [`SelectionMask`] bits before any adjacency lookup.

use relate_core::Result;
use relate_ir::Direction;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::SelectionMask;
use crate::exec::join::csr_intersect::{peer_run, CsrCache};
use crate::exec::kernels::matcher::{CrossSlotFilter, NodeSlotCmpOp};
use crate::exec::kernels::program::InternedLabels;
use crate::exec::morsel_pipeline::{smaller_degree_side, MorselChunk};
use crate::store::RelTypes;

/// One cross-slot filter prepared with resolved labels, relationship types,
/// and a deduplicated [`CsrCache`] type slot.
pub(crate) enum PreparedCrossFilter<'a> {
    NodeSlotCmp {
        slot_a: usize,
        slot_b: usize,
        op: NodeSlotCmpOp,
    },
    EdgeExists {
        slot_a: usize,
        slot_b: usize,
        dir: Direction,
        type_slot: u16,
        types: RelTypes,
        labels_a: InternedLabels<'a>,
        labels_b: InternedLabels<'a>,
        negated: bool,
    },
}

impl PreparedCrossFilter<'_> {
    #[inline]
    fn is_node_cmp(&self) -> bool {
        matches!(self, Self::NodeSlotCmp { .. })
    }
}

/// Cross-slot filters partitioned by pipeline stage, plus a [`CsrCache`]
/// for `EdgeExists` probes (empty when unused).
pub(crate) struct StageCrossFilters<'a> {
    start: Vec<PreparedCrossFilter<'a>>,
    hops: Vec<Vec<PreparedCrossFilter<'a>>>,
    csr_cache: CsrCache,
}

impl<'a> StageCrossFilters<'a> {
    /// Prepare all `filters` for a `k`-hop pipeline window whose node slots are
    /// shifted down by `slot_offset` relative to the original chain.
    pub(crate) fn prepare(
        ctx: ExecCtx<'_>,
        filters: &[CrossSlotFilter<'a>],
        k: usize,
        slot_offset: usize,
    ) -> Result<Self> {
        let mut start = Vec::new();
        let mut hops: Vec<Vec<PreparedCrossFilter<'a>>> = (0..k).map(|_| Vec::new()).collect();
        let mut unique_types: Vec<RelTypes> = Vec::new();

        let shift = |slot: usize| {
            slot.checked_sub(slot_offset).ok_or_else(|| {
                relate_core::Error::semantic("cross-slot filter slot precedes pipeline window")
            })
        };
        for &raw in filters {
            let [raw_a, raw_b] = raw.slots();
            let slot_a = shift(raw_a)?;
            let slot_b = shift(raw_b)?;
            let max_slot = slot_a.max(slot_b);
            debug_assert!(
                max_slot <= k,
                "cross-slot filter max_slot {max_slot} exceeds pipeline hop count {k}"
            );

            let prepared = match raw {
                CrossSlotFilter::NodeSlotCmp { op, .. } => {
                    PreparedCrossFilter::NodeSlotCmp { slot_a, slot_b, op }
                }
                CrossSlotFilter::EdgeExists {
                    rel,
                    dir,
                    node_a,
                    node_b,
                    negated,
                    ..
                } => {
                    let types = ctx.graph.rel_types_of(rel);
                    let pos = unique_types
                        .iter()
                        .position(|t| t == &types)
                        .unwrap_or_else(|| {
                            let pos = unique_types.len();
                            unique_types.push(types.clone());
                            pos
                        });
                    let type_slot = u16::try_from(pos).map_err(|_| {
                        relate_core::Error::semantic("cross-slot filter type slots exceed u16")
                    })?;
                    PreparedCrossFilter::EdgeExists {
                        slot_a,
                        slot_b,
                        dir,
                        type_slot,
                        types,
                        labels_a: InternedLabels::resolve(ctx, node_a),
                        labels_b: InternedLabels::resolve(ctx, node_b),
                        negated,
                    }
                }
            };

            if max_slot == 0 {
                start.push(prepared);
            } else {
                hops[max_slot - 1].push(prepared);
            }
        }

        // Run cheap NodeSlotCmp filters before CSR EdgeExists probes at every stage.
        start.sort_by_key(|f| !f.is_node_cmp());
        for stage in &mut hops {
            stage.sort_by_key(|f| !f.is_node_cmp());
        }

        Ok(Self {
            start,
            hops,
            csr_cache: CsrCache::new(ctx.graph)?,
        })
    }

    #[inline]
    pub(crate) fn has_start_filters(&self) -> bool {
        !self.start.is_empty()
    }

    /// Evaluate start-stage (`max_slot == 0`) cross-slot filters on `chunk`.
    pub(crate) fn eval_start(
        &mut self,
        ctx: ExecCtx<'_>,
        chunk: &MorselChunk,
        mask: &mut SelectionMask,
    ) -> Result<()> {
        eval_filters(ctx, &self.start, &mut self.csr_cache, chunk, mask)
    }

    /// Evaluate hop `j` (`max_slot == j + 1`) cross-slot filters on `chunk`.
    pub(crate) fn eval_hop(
        &mut self,
        ctx: ExecCtx<'_>,
        j: usize,
        chunk: &MorselChunk,
        mask: &mut SelectionMask,
    ) -> Result<()> {
        eval_filters(ctx, &self.hops[j], &mut self.csr_cache, chunk, mask)
    }
}

fn eval_filters(
    ctx: ExecCtx<'_>,
    filters: &[PreparedCrossFilter<'_>],
    csr_cache: &mut CsrCache,
    chunk: &MorselChunk,
    mask: &mut SelectionMask,
) -> Result<()> {
    if filters.is_empty() {
        return Ok(());
    }
    let count = chunk.len();
    for filter in filters {
        if mask.count_ones(count) == 0 {
            break;
        }
        match filter {
            PreparedCrossFilter::NodeSlotCmp { slot_a, slot_b, op } => {
                let col_a = &chunk.nodes[*slot_a];
                let col_b = &chunk.nodes[*slot_b];
                for i in 0..count {
                    if mask.is_set(i) && !op.matches(col_a[i], col_b[i]) {
                        mask.clear(i);
                    }
                }
            }
            PreparedCrossFilter::EdgeExists {
                slot_a,
                slot_b,
                dir,
                type_slot,
                types,
                labels_a,
                labels_b,
                negated,
            } => {
                let graph = ctx.graph;
                let has_overlay = graph.has_write_overlay();
                let col_a = &chunk.nodes[*slot_a];
                let col_b = &chunk.nodes[*slot_b];
                for i in 0..count {
                    if !mask.is_set(i) {
                        continue;
                    }
                    graph.cancel_tick()?;
                    let a = col_a[i];
                    let b = col_b[i];
                    let found = if !labels_a.admits(graph, a) || !labels_b.admits(graph, b) {
                        false
                    } else {
                        let (anchor, scan_dir, target, min_deg, _) =
                            smaller_degree_side(graph, a, *dir, b, types);
                        if !has_overlay && min_deg == 0 {
                            false
                        } else {
                            let slice =
                                csr_cache.load(graph, anchor, scan_dir, *type_slot, types)?;
                            !peer_run(slice.as_slice(), target).is_empty()
                        }
                    };
                    if found == *negated {
                        mask.clear(i);
                    }
                }
            }
        }
    }
    Ok(())
}
