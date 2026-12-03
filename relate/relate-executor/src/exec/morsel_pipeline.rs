//! Composable multi-hop morsel pipeline (ADR-0727).
//!
//! Replaces bespoke `chain.rs` and `chain_count.rs` with a composable,
//! columnar morsel execution pipeline:
//!
//! `Scan → Filter(NodeBytecode::eval_batch) → (Expand / ExpandInto → Filter)* → Sink(Count / Rows / Exists)`
//!
//! # Invariants
//! - **Bounded morsels (ADR-0555)**: Every stage processes morsels of at most
//!   [`BATCH_ROWS`] (= 1024) rows. Intermediate buffers never accumulate unbounded
//!   path vectors; peak execution memory stays `O(k * BATCH_ROWS)` regardless of total
//!   paths.
//! - **Memory accounting (ADR-0463)**: Reusable stage column buffers are charged via
//!   [`WorkspaceCharge`] before allocation.
//! - **Predicate reuse (ADR-0720, ADR-0726)**: Node predicates compile to flat
//!   [`NodeBytecode`], evaluated over morsel chunks via [`PreparedBytecode::eval_batch`]
//!   with fixed-capacity [`SelectionMask`].
//! - **Bound-both-ends expansion (ADR-0722)**: Cycles and repeated pattern variables
//!   expand via adaptive-degree [`ExpandInto`], probing the smaller-degree endpoint in
//!   `O(1)` before lineage or property validation, and running the target node filter.
//! - **Unconstrained hop count**: Arbitrary fixed hop count `k >= 1`, lifting legacy
//!   `MAX_CHAIN_HOPS = 4` limitations.

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{Error, NodeId, RelId, Result, Value};
use relate_ir::{var_prop_named, Direction};
use relate_names::NamedToken;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{PreparedBytecode, SelectionMask, BATCH_ROWS};
use crate::exec::agg_fold::FoldedReturn;
use crate::exec::chunk::{Chunk, Column};
use crate::exec::degree_count::{BothEndDegreePlan, ProvenHop, TerminalHopCount};
use crate::exec::kernels::count_entry::CountEntry;
use crate::exec::kernels::matcher::Chain;
use crate::exec::kernels::memo::MemoState;
use crate::exec::kernels::program::{InternedLabels, NodeTarget};
use crate::exec::kernels::{count_fold_tail, KernelMode, KernelOutput};
use crate::exec::match_folds::FoldCtx;
use crate::exec::morsel_cross_filter::StageCrossFilters;
use crate::exec::WalkTallies;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{bind_node_stub, bind_rel_stub, CandidateStream};
use crate::row::Row;
use crate::store::RelTypes;

/// One columnar morsel chunk with fixed primitive ID vectors.
#[derive(Clone, Debug)]
pub(crate) struct MorselChunk {
    /// Primitive NodeId columns for node slots `0..=k`.
    pub(crate) nodes: Vec<Vec<NodeId>>,
    /// Primitive RelId columns for rel slots `0..k`.
    pub(crate) rels: Vec<Vec<RelId>>,
    /// Optional per-row multiplicity weight propagated when head-hop folding
    /// is active (empty when unweighted).
    pub(crate) weights: Vec<u64>,
}

impl MorselChunk {
    /// Allocate a morsel chunk with capacity for `k` hops (k + 1 node slots, k rel slots).
    fn with_hops_mode(k: usize, weighted: bool) -> Self {
        let mut nodes = Vec::with_capacity(k + 1);
        for _ in 0..=k {
            nodes.push(Vec::with_capacity(BATCH_ROWS));
        }
        let mut rels = Vec::with_capacity(k);
        for _ in 0..k {
            rels.push(Vec::with_capacity(BATCH_ROWS));
        }
        let weights = if weighted {
            Vec::with_capacity(BATCH_ROWS)
        } else {
            Vec::new()
        };
        Self {
            nodes,
            rels,
            weights,
        }
    }

    /// Number of active rows in this chunk (derived from the first node column).
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.nodes[0].len()
    }

    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        self.len() >= BATCH_ROWS
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clear all columns without reallocating underlying capacity.
    pub(crate) fn clear(&mut self) {
        for col in &mut self.nodes {
            col.clear();
        }
        for col in &mut self.rels {
            col.clear();
        }
        self.weights.clear();
    }

    /// Push a tuple derived from `input` row `r`, extending it with rel `rid` and `arrival`.
    #[inline]
    pub(crate) fn push_step(
        &mut self,
        input: &MorselChunk,
        r: usize,
        j: usize,
        rid: RelId,
        arrival: NodeId,
    ) {
        for slot in 0..=j {
            self.nodes[slot].push(input.nodes[slot][r]);
        }
        self.nodes[j + 1].push(arrival);
        for slot in 0..j {
            self.rels[slot].push(input.rels[slot][r]);
        }
        self.rels[j].push(rid);
        if !input.weights.is_empty() {
            self.weights.push(input.weights[r]);
        }
    }

    /// Compact this chunk in place according to `mask`, retaining rows where bit is set.
    pub(crate) fn compact_with_mask(
        &mut self,
        mask: &SelectionMask,
        active_nodes: usize,
        active_rels: usize,
    ) {
        let weighted = !self.weights.is_empty();
        let mut write_idx = 0;
        let count = self.len();
        for read_idx in 0..count {
            if mask.is_set(read_idx) {
                if write_idx != read_idx {
                    for slot in 0..active_nodes {
                        self.nodes[slot][write_idx] = self.nodes[slot][read_idx];
                    }
                    for slot in 0..active_rels {
                        self.rels[slot][write_idx] = self.rels[slot][read_idx];
                    }
                    if weighted {
                        self.weights[write_idx] = self.weights[read_idx];
                    }
                }
                write_idx += 1;
            }
        }
        for slot in 0..active_nodes {
            self.nodes[slot].truncate(write_idx);
        }
        for slot in 0..active_rels {
            self.rels[slot].truncate(write_idx);
        }
        if weighted {
            self.weights.truncate(write_idx);
        }
    }
}

/// Whether relationship `rid` was already traversed in row `r`'s lineage up to hop `j`.
#[inline]
fn lineage_contains(chunk: &MorselChunk, r: usize, j: usize, rid: RelId) -> bool {
    (0..j).any(|slot| chunk.rels[slot][r] == rid)
}

/// Pick the smaller-degree endpoint of `(a)-[dir:types]-(b)`, returning
/// `(anchor, scan_dir, target, min_deg, reversed)`.
#[inline]
pub(crate) fn smaller_degree_side(
    graph: &ExecGraph<'_>,
    a: NodeId,
    dir: Direction,
    b: NodeId,
    types: &RelTypes,
) -> (NodeId, Direction, NodeId, usize, bool) {
    let deg_a = graph.typed_adj_len_resolved(a, dir, types);
    let deg_b = graph.typed_adj_len_resolved(b, dir.flip(), types);
    if deg_b < deg_a {
        (b, dir.flip(), a, deg_b, true)
    } else {
        (a, dir, b, deg_a, false)
    }
}

/// Prepared node filter checking static labels and compiled [`PreparedBytecode`].
pub(crate) struct PreparedNodeFilter<'a> {
    pub(crate) labels: InternedLabels<'a>,
    pub(crate) bytecode: Option<PreparedBytecode<'a>>,
    pub(crate) memo: Option<MemoState<()>>,
}

impl<'a> PreparedNodeFilter<'a> {
    pub(crate) fn prepare(ctx: ExecCtx<'_>, target: &'a NodeTarget<'a>) -> Result<Self> {
        let labels = InternedLabels::resolve(ctx, target.pattern);
        let bytecode = target
            .bytecode
            .as_ref()
            .map(|code| code.prepare(ctx))
            .transpose()?;
        // Enable memo only when there is no bytecode so eval_batch executes directly:
        let memo = if target.bytecode.is_none() && !target.unfiltered() {
            Some(MemoState::new((), ctx.graph))
        } else {
            None
        };
        Ok(Self {
            labels,
            bytecode,
            memo,
        })
    }

    #[inline]
    pub(crate) fn filter_batch(
        &mut self,
        ctx: ExecCtx<'_>,
        nodes: &[NodeId],
        mask: &mut SelectionMask,
    ) -> Result<()> {
        let graph = ctx.graph;
        if let Some(memo) = &mut self.memo {
            for (i, &node) in nodes.iter().enumerate() {
                if mask.is_set(i) {
                    let admits = memo.answer(graph, node, || {
                        if !self.labels.admits(graph, node) {
                            return Ok(false);
                        }
                        Ok(true)
                    })?;
                    if !admits {
                        mask.clear(i);
                    }
                }
            }
        } else {
            for (i, &node) in nodes.iter().enumerate() {
                if mask.is_set(i) && !self.labels.admits(graph, node) {
                    mask.clear(i);
                }
            }
            if let Some(bc) = &mut self.bytecode {
                if mask.count_ones(nodes.len()) > 0 {
                    bc.eval_batch(ctx, nodes, mask)?;
                }
            }
        }
        Ok(())
    }
}

/// Which chunk element a named binding reads.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Binding {
    Start,
    Rel(usize),
    Node(usize),
}

fn binding_value(ctx: ExecCtx<'_>, chunk: &MorselChunk, r: usize, binding: Binding) -> Value {
    let graph = ctx.graph;
    match binding {
        Binding::Start => bind_node_stub(graph, chunk.nodes[0][r]),
        Binding::Rel(j) => bind_rel_stub(graph, chunk.rels[j][r]),
        Binding::Node(j) => bind_node_stub(graph, chunk.nodes[j + 1][r]),
    }
}

/// Extract unique named variable bindings in pattern order.
fn named_bindings(chain: &Chain<'_>) -> Vec<(String, Binding)> {
    let mut named = Vec::new();
    let mut seen = HashSet::new();
    if let Some(var) = chain.start.pattern.variable.as_ref() {
        let name = var.to_string();
        if seen.insert(name.clone()) {
            named.push((name, Binding::Start));
        }
    }
    for (j, hop) in chain.hops.iter().enumerate() {
        if let Some(var) = hop.rel.variable.as_ref() {
            let name = var.to_string();
            if seen.insert(name.clone()) {
                named.push((name, Binding::Rel(j)));
            }
        }
        if let Some(var) = hop.target.pattern.variable.as_ref() {
            let name = var.to_string();
            if seen.insert(name.clone()) {
                named.push((name, Binding::Node(j)));
            }
        }
    }
    named
}

/// Pipeline terminal sink trait for consuming chunks.
pub(crate) trait MorselSink {
    fn halted(&self) -> bool {
        false
    }

    fn remaining_want(&self) -> Option<usize> {
        None
    }

    fn consume(&mut self, ctx: ExecCtx<'_>, chunk: &MorselChunk) -> Result<()>;
}

/// Pipeline terminal sink mode.
pub(crate) enum SinkMode {
    Count {
        tally: u128,
    },
    Rows {
        halt: Option<usize>,
        names: Vec<String>,
        bindings: Vec<Binding>,
        rows: Vec<Row>,
    },
    Exists {
        counted: Option<(usize, NamedToken)>,
        hit: bool,
    },
}

impl MorselSink for SinkMode {
    #[inline]
    fn halted(&self) -> bool {
        match self {
            Self::Count { .. } => false,
            Self::Rows { halt, rows, .. } => halt.is_some_and(|want| rows.len() >= want),
            Self::Exists { hit, .. } => *hit,
        }
    }

    #[inline]
    fn remaining_want(&self) -> Option<usize> {
        match self {
            Self::Rows {
                halt: Some(want),
                rows,
                ..
            } => Some(want.saturating_sub(rows.len())),
            Self::Exists { hit: false, .. } => Some(1),
            _ => None,
        }
    }

    fn consume(&mut self, ctx: ExecCtx<'_>, chunk: &MorselChunk) -> Result<()> {
        let chunk_len = chunk.len();
        match self {
            Self::Count { tally } => {
                *tally += chunk_len as u128;
            }
            Self::Rows {
                halt,
                names,
                bindings,
                rows,
            } => {
                if names.is_empty() {
                    let to_add = if let Some(want) = *halt {
                        (want - rows.len()).min(chunk_len)
                    } else {
                        chunk_len
                    };
                    for _ in 0..to_add {
                        ctx.graph.cancel_tick()?;
                        rows.push(Row::new());
                    }
                } else {
                    let mut chunk_cols: Vec<Vec<Value>> =
                        vec![Vec::with_capacity(chunk_len); names.len()];
                    for r in 0..chunk_len {
                        ctx.graph.cancel_tick()?;
                        if halt.is_some_and(|want| rows.len() + chunk_cols[0].len() >= want) {
                            break;
                        }
                        for (col_idx, binding) in bindings.iter().enumerate() {
                            chunk_cols[col_idx].push(binding_value(ctx, chunk, r, *binding));
                        }
                    }
                    if !chunk_cols[0].is_empty() {
                        let cols: Vec<Column> =
                            chunk_cols.iter().map(|c| Column::from_values(c)).collect();
                        let decoded = Chunk::from_columns(names, cols).to_rows();
                        rows.extend(decoded);
                    }
                }
            }
            Self::Exists { counted, hit } => {
                if let Some((slot, key)) = counted {
                    for r in 0..chunk_len {
                        ctx.graph.cancel_tick()?;
                        let node = chunk.nodes[*slot][r];
                        if matches!(
                            ctx.graph.node_prop_resolved(node, key),
                            Some(v) if !v.is_null()
                        ) {
                            *hit = true;
                            break;
                        }
                    }
                } else if chunk_len > 0 {
                    *hit = true;
                }
            }
        }
        Ok(())
    }
}

/// One hop stage prepared for morsel traversal.
struct PreparedHop<'a> {
    types: RelTypes,
    traverse: Direction,
    expand_into: Option<usize>,
    filter: PreparedNodeFilter<'a>,
}

/// Pipeline core state without chunks.
struct PipelineCore<'a> {
    k: usize,
    hops: Vec<PreparedHop<'a>>,
    cross_filters: StageCrossFilters<'a>,
    tallies: WalkTallies,
}

impl<'a> PipelineCore<'a> {
    fn expand_stage(
        &mut self,
        ctx: ExecCtx<'a>,
        chunks: &mut [MorselChunk],
        j: usize,
        sink: &mut dyn MorselSink,
    ) -> Result<()> {
        if j == self.k {
            sink.consume(ctx, &chunks[0])?;
            return Ok(());
        }

        let hop_types = self.hops[j].types.clone();
        let hop_dir = self.hops[j].traverse;
        let expand_into = self.hops[j].expand_into;

        let (curr, rest) = chunks.split_at_mut(1);
        let input = &curr[0];
        let input_len = input.len();

        for r in 0..input_len {
            ctx.graph.cancel_tick()?;
            if sink.halted() {
                break;
            }
            let from = input.nodes[j][r];

            if let Some(target_slot) = expand_into {
                let target = input.nodes[target_slot][r];
                let (anchor, scan_dir, _, _, reversed) =
                    smaller_degree_side(ctx.graph, from, hop_dir, target, &hop_types);

                self.tallies.expand_into(reversed);
                ctx.graph.try_for_each_neighbor_resolved::<Error>(
                    anchor,
                    scan_dir,
                    &hop_types,
                    |rid| {
                        ctx.graph.cancel_tick()?;
                        if sink.halted() {
                            return Ok(());
                        }
                        if ctx.graph.hop(from, rid, hop_dir) != Some(target) {
                            return Ok(());
                        }
                        if lineage_contains(input, r, j, rid) {
                            return Ok(());
                        }
                        self.tallies.walk();
                        self.tallies.expansion_hop(j);
                        rest[0].push_step(input, r, j, rid, target);
                        if rest[0].is_full()
                            || sink.remaining_want().is_some_and(|w| rest[0].len() >= w)
                        {
                            self.flush_and_filter_hop(ctx, rest, j, sink)?;
                        }
                        Ok(())
                    },
                )?;
            } else {
                ctx.graph.try_for_each_hop_resolved::<Error>(
                    from,
                    hop_dir,
                    &hop_types,
                    |rid, arrival| {
                        ctx.graph.cancel_tick()?;
                        if sink.halted() {
                            return Ok(());
                        }
                        if lineage_contains(input, r, j, rid) {
                            return Ok(());
                        }
                        self.tallies.walk();
                        self.tallies.expansion_hop(j);
                        rest[0].push_step(input, r, j, rid, arrival);
                        if rest[0].is_full()
                            || sink.remaining_want().is_some_and(|w| rest[0].len() >= w)
                        {
                            self.flush_and_filter_hop(ctx, rest, j, sink)?;
                        }
                        Ok(())
                    },
                )?;
            }

            if sink.halted() {
                break;
            }
        }

        if !rest[0].is_empty() && !sink.halted() {
            self.flush_and_filter_hop(ctx, rest, j, sink)?;
        }
        Ok(())
    }

    fn flush_and_filter_hop(
        &mut self,
        ctx: ExecCtx<'a>,
        rest: &mut [MorselChunk],
        j: usize,
        sink: &mut dyn MorselSink,
    ) -> Result<()> {
        let count = rest[0].len();
        if count == 0 {
            return Ok(());
        }

        let mut mask = SelectionMask::all_set(count);
        let arrivals = rest[0].nodes[j + 1].as_slice();
        self.hops[j].filter.filter_batch(ctx, arrivals, &mut mask)?;
        if mask.count_ones(count) > 0 {
            self.cross_filters.eval_hop(ctx, j, &rest[0], &mut mask)?;
        }

        let surviving = mask.count_ones(count);
        if surviving == 0 {
            rest[0].clear();
            return Ok(());
        }

        if surviving < count {
            let active_nodes = j + 2;
            let active_rels = j + 1;
            rest[0].compact_with_mask(&mask, active_nodes, active_rels);
        }

        self.expand_stage(ctx, rest, j + 1, sink)?;
        rest[0].clear();
        Ok(())
    }
}

/// Internal pipeline runner state holding pre-allocated stage buffers.
pub(crate) struct PipelineRunner<'a> {
    ctx: ExecCtx<'a>,
    core: PipelineCore<'a>,
    stage_chunks: Vec<MorselChunk>,
    _charge: WorkspaceCharge,
}

impl<'a> PipelineRunner<'a> {
    fn total_stage_bytes(k: usize, weighted: bool) -> usize {
        let mut total = 0;
        for stage in 0..=k {
            let node_bytes = (stage + 1) * BATCH_ROWS * std::mem::size_of::<NodeId>();
            let rel_bytes = stage * BATCH_ROWS * std::mem::size_of::<RelId>();
            let weight_bytes = if weighted {
                BATCH_ROWS * std::mem::size_of::<u64>()
            } else {
                0
            };
            let vec_overhead =
                (2 * stage + 1 + usize::from(weighted)) * std::mem::size_of::<Vec<u64>>();
            total += node_bytes + rel_bytes + weight_bytes + vec_overhead;
        }
        total
    }

    pub(crate) fn new(ctx: ExecCtx<'a>, chain: &'a Chain<'a>) -> Result<Self> {
        Self::new_window(ctx, chain, 0, chain.hops.len(), false)
    }

    /// Construct a pipeline runner over the first `prefix_hops` hops of
    /// `chain` (used when the terminal hop is answered in `O(1)` by degree
    /// count, ADR-0739).
    pub(crate) fn new_prefix(
        ctx: ExecCtx<'a>,
        chain: &'a Chain<'a>,
        prefix_hops: usize,
    ) -> Result<Self> {
        Self::new_window(ctx, chain, 0, prefix_hops, false)
    }

    /// Construct a pipeline runner over `chain.hops[start_hop..start_hop + hop_count]`,
    /// shifting `expand_into` and `cross_filters` slot indices by `start_hop`.
    pub(crate) fn new_window(
        ctx: ExecCtx<'a>,
        chain: &'a Chain<'a>,
        start_hop: usize,
        hop_count: usize,
        weighted: bool,
    ) -> Result<Self> {
        let k = hop_count;
        if k == 0
            || start_hop + k > chain.hops.len()
            || k > crate::exec::kernels::matcher::MAX_UNROLL_HOPS
        {
            return Err(relate_core::Error::semantic(
                "morsel pipeline requires 1..=32 hops",
            ));
        }

        // Security: Charge workspace budget BEFORE allocating any heap buffer:
        let total_buffer_bytes = Self::total_stage_bytes(k, weighted);
        let charge = WorkspaceCharge::retain(total_buffer_bytes as u64)?;

        let mut hops = Vec::with_capacity(k);
        for hop in &chain.hops[start_hop..start_hop + k] {
            let expand_into = hop
                .expand_into
                .map(|slot| {
                    slot.checked_sub(start_hop).ok_or_else(|| {
                        relate_core::Error::semantic("expand_into slot precedes pipeline window")
                    })
                })
                .transpose()?;
            hops.push(PreparedHop {
                types: ctx.graph.rel_types_of(hop.rel),
                traverse: hop.traverse,
                expand_into,
                filter: PreparedNodeFilter::prepare(ctx, &hop.target)?,
            });
        }
        let cross_filters = StageCrossFilters::prepare(ctx, &chain.cross_filters, k, start_hop)?;

        // Allocate reusable stage buffers (stages 0..=k), each sized to its exact stage width:
        let mut stage_chunks = Vec::with_capacity(k + 1);
        for stage in 0..=k {
            stage_chunks.push(MorselChunk::with_hops_mode(stage, weighted));
        }

        Ok(Self {
            ctx,
            core: PipelineCore {
                k,
                hops,
                cross_filters,
                tallies: WalkTallies::default(),
            },
            stage_chunks,
            _charge: charge,
        })
    }

    fn apply_start_cross_filters(&mut self) -> Result<bool> {
        if !self.core.cross_filters.has_start_filters() {
            return Ok(true);
        }
        let n = self.stage_chunks[0].len();
        let mut mask = SelectionMask::all_set(n);
        self.core
            .cross_filters
            .eval_start(self.ctx, &self.stage_chunks[0], &mut mask)?;
        let surviving = mask.count_ones(n);
        if surviving == 0 {
            return Ok(false);
        }
        if surviving < n {
            self.stage_chunks[0].compact_with_mask(&mask, 1, 0);
        }
        Ok(true)
    }

    pub(crate) fn execute(
        &mut self,
        starts: &[NodeId],
        start_target: &'a NodeTarget<'a>,
        sink: &mut dyn MorselSink,
    ) -> Result<()> {
        if sink.halted() {
            return Ok(());
        }
        let mut start_filter = PreparedNodeFilter::prepare(self.ctx, start_target)?;
        for batch in starts.chunks(BATCH_ROWS) {
            self.ctx.graph.cancel_tick()?;
            if sink.halted() {
                break;
            }
            self.execute_batch(batch, &mut start_filter, None, sink)?;
        }
        Ok(())
    }

    /// Filter one bounded chunk of start nodes, optionally attach `head_proven`
    /// multiplicity weights, and drive the chunk through the hop stages.
    fn execute_batch(
        &mut self,
        batch: &[NodeId],
        start_filter: &mut PreparedNodeFilter<'a>,
        head_proven: Option<&ProvenHop>,
        sink: &mut dyn MorselSink,
    ) -> Result<()> {
        let mut mask = SelectionMask::all_set(batch.len());
        start_filter.filter_batch(self.ctx, batch, &mut mask)?;
        if mask.count_ones(batch.len()) == 0 {
            return Ok(());
        }

        self.stage_chunks[0].clear();
        for idx in mask.iter_set(batch.len()) {
            let node = batch[idx];
            if let Some(head) = head_proven {
                let weight = head.degree(self.ctx.graph, node, &self.core.tallies);
                if weight == 0 {
                    continue;
                }
                self.stage_chunks[0].weights.push(weight);
            }
            self.stage_chunks[0].nodes[0].push(node);
        }
        if self.stage_chunks[0].is_empty() || !self.apply_start_cross_filters()? {
            return Ok(());
        }

        self.core
            .expand_stage(self.ctx, &mut self.stage_chunks, 0, sink)
    }

    /// Stream `starts` (either chunked `IdVec` `AllNodes` or pre-selected `Ids`),
    /// optionally attaching `head_proven.degree` as each row's multiplicity
    /// weight before entering the pipeline hops.
    pub(crate) fn execute_stream(
        &mut self,
        starts: &CandidateStream,
        start_target: &'a NodeTarget<'a>,
        head_proven: Option<&ProvenHop>,
        sink: &mut dyn MorselSink,
    ) -> Result<()> {
        if sink.halted() {
            return Ok(());
        }
        let mut start_filter = PreparedNodeFilter::prepare(self.ctx, start_target)?;
        starts.for_each_batch(self.ctx.graph, BATCH_ROWS, |batch| {
            self.ctx.graph.cancel_tick()?;
            if sink.halted() {
                return Ok(ControlFlow::Break(()));
            }
            self.execute_batch(batch, &mut start_filter, head_proven, sink)?;
            if sink.halted() {
                Ok(ControlFlow::Break(()))
            } else {
                Ok(ControlFlow::Continue(()))
            }
        })
    }
}

/// Execute a chain contract via the morsel pipeline in rows or exists mode (subsuming `chain.rs`).
pub(crate) fn try_morsel_match(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    starts: CandidateStream,
    mode: KernelMode<'_>,
) -> Result<KernelOutput> {
    let mut runner = PipelineRunner::new(ctx, chain)?;

    match mode {
        KernelMode::Rows { want } => {
            let (names, bindings) = named_bindings(chain).into_iter().unzip();
            let mut sink = SinkMode::Rows {
                halt: want,
                names,
                bindings,
                rows: Vec::new(),
            };
            runner.execute_stream(&starts, &chain.start, None, &mut sink)?;
            if let SinkMode::Rows { rows, .. } = sink {
                Ok(KernelOutput::Rows(rows))
            } else {
                unreachable!()
            }
        }
        KernelMode::Exists { counted } => {
            let counted_slot = match counted {
                Some(expr) => {
                    let (var, key) = var_prop_named(expr)
                        .ok_or_else(|| Error::semantic("counted expression must be var.prop"))?;
                    let slot = if chain.start.pattern.variable.as_ref() == Some(var) {
                        0
                    } else {
                        let mut found = None;
                        for (j, hop) in chain.hops.iter().enumerate() {
                            if hop.target.pattern.variable.as_ref() == Some(var) {
                                found = Some(j + 1);
                                break;
                            }
                        }
                        found
                            .ok_or_else(|| Error::semantic("counted variable not bound in chain"))?
                    };
                    Some((slot, key))
                }
                None => None,
            };
            let mut sink = SinkMode::Exists {
                counted: counted_slot,
                hit: false,
            };
            runner.execute_stream(&starts, &chain.start, None, &mut sink)?;
            if let SinkMode::Exists { hit, .. } = sink {
                Ok(KernelOutput::Exists(hit))
            } else {
                unreachable!()
            }
        }
    }
}

/// Sink tallying `O(1)` terminal-hop completions (optionally scaled by per-row
/// head-hop multiplicity weights when `chunk.weights` is populated).
struct TerminalTallySink<'a> {
    terminal: &'a TerminalHopCount,
    prefix_hops: &'a [crate::exec::kernels::matcher::Hop<'a>],
    overlap_offset: usize,
    tallies: WalkTallies,
    tally: u128,
}

impl MorselSink for TerminalTallySink<'_> {
    fn consume(&mut self, ctx: ExecCtx<'_>, chunk: &MorselChunk) -> Result<()> {
        for r in 0..chunk.len() {
            ctx.graph.cancel_tick()?;
            let completions = self.terminal.completions_with_offset(
                ctx,
                chunk,
                r,
                self.prefix_hops,
                self.overlap_offset,
                &self.tallies,
            );
            let weight = chunk.weights.get(r).copied().unwrap_or(1);
            self.tally += u128::from(weight) * u128::from(completions);
        }
        Ok(())
    }
}

/// Execute a `k >= 3` chain count fold with both-end degree folding (head-hop
/// weight on slot 1 + terminal-hop degree on slot `k - 1`), traversing only the
/// `k - 2` middle hops. Returns `Ok(None)` if a concurrent write invalidated
/// the consistency proof mid-pass.
fn morsel_both_end_count(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    plan: &BothEndDegreePlan,
    slot1_starts: &CandidateStream,
) -> Result<Option<u128>> {
    if slot1_starts.is_empty() {
        return Ok(plan.is_still_valid(ctx.graph).then_some(0));
    }
    let middle_len = chain.hops.len() - 2;
    let mut runner = PipelineRunner::new_window(ctx, chain, 1, middle_len, true)?;
    let mut sink = TerminalTallySink {
        terminal: &plan.terminal,
        prefix_hops: &chain.hops[1..1 + middle_len],
        overlap_offset: 1,
        tallies: WalkTallies::default(),
        tally: 0,
    };
    runner.execute_stream(
        slot1_starts,
        &chain.hops[0].target,
        Some(&plan.head),
        &mut sink,
    )?;
    Ok(plan.is_still_valid(ctx.graph).then_some(sink.tally))
}

/// Execute a chain count fold via the morsel pipeline without materializing rows (subsuming `chain_count.rs`).
pub(crate) fn morsel_count(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    starts: CandidateStream,
) -> Result<u128> {
    // ADR-0739: short-circuit an unfiltered, label-homogeneous terminal hop in O(1).
    if let Some(terminal) = TerminalHopCount::prove(ctx, chain) {
        let prefix_len = chain.hops.len() - 1;
        let mut runner = PipelineRunner::new_prefix(ctx, chain, prefix_len)?;
        let mut sink = TerminalTallySink {
            terminal: &terminal,
            prefix_hops: &chain.hops[..prefix_len],
            overlap_offset: 0,
            tallies: WalkTallies::default(),
            tally: 0,
        };
        runner.execute_stream(&starts, &chain.start, None, &mut sink)?;
        if terminal.is_still_valid(ctx.graph) {
            return Ok(sink.tally);
        }
    }
    let mut runner = PipelineRunner::new(ctx, chain)?;
    let mut sink = SinkMode::Count { tally: 0 };
    runner.execute_stream(&starts, &chain.start, None, &mut sink)?;
    if let SinkMode::Count { tally } = sink {
        Ok(tally)
    } else {
        unreachable!()
    }
}

/// The fold entry: `clauses` starts at the `MATCH`, its `RETURN count(...)` follows.
pub(crate) fn try_fold_morsel_count(ctx: &FoldCtx<'_>) -> Result<Option<FoldedReturn>> {
    if let Some(folded) = crate::exec::degree_count::try_fold_star_degree_count(ctx)? {
        return Ok(Some(folded));
    }
    let Some(entry) = CountEntry::open(ctx) else {
        return Ok(None);
    };
    let Some(contract) = entry.chain() else {
        return Ok(None);
    };
    let exec = entry.exec_ctx();
    if let Some(plan) = BothEndDegreePlan::prove(exec, &contract) {
        let slot1_starts = entry.scan_target_stream(&contract.hops[0].target)?;
        if let Some(count) = morsel_both_end_count(exec, &contract, &plan, &slot1_starts)? {
            entry.mark_engaged();
            return Ok(count_fold_tail(exec.graph, count, entry.item));
        }
    }
    let (exec, starts) = entry.scan_stream(&contract)?;
    let count = morsel_count(exec, &contract, starts)?;
    Ok(count_fold_tail(exec.graph, count, entry.item))
}
