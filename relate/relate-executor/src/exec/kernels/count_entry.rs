//! The count folds' shared entry (REL8-2214): the `MATCH … RETURN count(…)`
//! gates, the chain compile and the residual-plus-scan setup that the
//! chain-count fold and the two-hop tally fold both run before their own
//! tally. Each fold keeps only its contract-specific gates and its tally
//! step, so a change to the MATCH-shape gate or the residual wiring is made
//! once.

use std::borrow::Cow;
use std::collections::BTreeMap;

use relate_core::{NodeId, Result, Value};
use relate_ir::{Clause, Expr, MatchMode, PathPattern, Projection};

use crate::ctx::ExecCtx;
use crate::metrics::WalkStart;
use crate::overlay::ExecGraph;
use crate::pattern_walk::CandidateStream;
use crate::row::Row;

use super::super::match_folds::FoldCtx;
use super::super::pushdown::{flatten_and_owned, match_scope, Residual};
use super::matcher::{self, Chain, Contract};
use super::program::NodeTarget;
use super::{counted_return, kernels_stood_down, record_walk_start, scan_segment, scan_stream};

/// A clause the count folds may take: a plain default-mode `MATCH` of one
/// pattern entered with exactly one row, followed by a counted `RETURN`.
pub(crate) struct CountEntry<'a> {
    graph: &'a ExecGraph<'a>,
    params: &'a BTreeMap<String, Value>,
    entering: &'a Row,
    /// The `RETURN`'s one count item.
    pub(crate) item: &'a Projection,
    conjuncts: Vec<Expr>,
    /// The patterns with an exact `*k` spelling unrolled onto fixed hops;
    /// the unrolled pattern lives as long as the compile.
    compiled: Cow<'a, [PathPattern]>,
}

impl<'a> CountEntry<'a> {
    /// The entry gates: `clauses` starts at the `MATCH`, its `RETURN`
    /// follows. `None` is a decline — the caller keeps the unchanged plan.
    pub(crate) fn open(ctx: &FoldCtx<'a>) -> Option<Self> {
        let Some(Clause::Match {
            optional: false,
            match_mode: MatchMode::DifferentRelationships,
            patterns,
            where_clause,
            search: None,
            using_index: _,
            using_join: _,
        }) = ctx.clauses.first()
        else {
            return None;
        };
        let [entering] = ctx.rows else {
            return None;
        };
        let [pattern] = patterns.as_slice() else {
            return None;
        };
        if kernels_stood_down(ctx.graph.base()) {
            return None;
        }
        let item = counted_return(ctx.clauses.get(1), pattern)?;
        let conjuncts = where_clause
            .as_ref()
            .map(flatten_and_owned)
            .unwrap_or_default();
        Some(Self {
            graph: ctx.graph,
            params: ctx.params,
            entering,
            item,
            conjuncts,
            // The spelling gate lives in the matcher, beside the
            // plain-pattern proof it shares facts with.
            compiled: matcher::chain_spelling(patterns),
        })
    }

    /// The hops of the (unrolled) pattern: the cheap structural fact a fold
    /// checks before it pays for the contract compile.
    pub(crate) fn hop_count(&self) -> usize {
        // `open` proved exactly one pattern, and the chain spelling keeps it
        // exactly one.
        let [path] = &*self.compiled else {
            unreachable!("CountEntry::open admits exactly one pattern")
        };
        path.rels.len()
    }

    /// The compiled chain contract. `None` is a decline by design: any other
    /// contract family (the hub-star) or a pattern that does not compile has
    /// its own entry, and the count folds take chains only.
    pub(crate) fn chain(&self) -> Option<Box<Chain<'_>>> {
        match matcher::compile(
            &self.compiled,
            MatchMode::DifferentRelationships,
            self.entering,
            &self.conjuncts,
        ) {
            Some(Contract::Chain(chain)) => Some(chain),
            _ => None,
        }
    }

    /// The execution context for this entry.
    pub(crate) fn exec_ctx(&self) -> ExecCtx<'a> {
        ExecCtx::new(self.graph, self.params)
    }

    /// Build the clause's [`Residual`] once and pass it with [`ExecCtx`] to `f`.
    fn with_residual<R>(&self, f: impl FnOnce(ExecCtx<'a>, &Residual<'_>) -> R) -> R {
        let ctx = self.exec_ctx();
        let scope = match_scope(self.graph, self.entering, &self.compiled);
        let residual = Residual {
            conjuncts: &self.conjuncts,
            scope: &scope,
        };
        f(ctx, &residual)
    }

    /// Scan `target` through the clause's residual without marking engagement yet
    /// (used by both-end folding, which scans slot 1 and falls back if a
    /// concurrent write invalidates the consistency proof).
    pub(crate) fn scan_target(&self, target: &NodeTarget<'_>) -> Result<Vec<NodeId>> {
        self.with_residual(|ctx, residual| scan_segment(ctx, target, residual))
    }

    /// Streaming counterpart of [`Self::scan_target`]: returns
    /// [`CandidateStream::AllNodes`] instead of materializing `all_node_ids()`.
    pub(crate) fn scan_target_stream(&self, target: &NodeTarget<'_>) -> Result<CandidateStream> {
        self.with_residual(|ctx, residual| scan_stream(ctx, target, residual))
    }

    /// Record test engagement and walk-start once a fold commits to its answer.
    pub(crate) fn mark_engaged(&self) {
        #[cfg(test)]
        super::kernel_engaged();
        record_walk_start(WalkStart::seed_side_forward());
    }

    /// Engage: count the engagement (tests), record the walk start and scan
    /// the admitted start candidates. Called once every gate has passed.
    pub(crate) fn scan(&self, chain: &Chain<'_>) -> Result<(ExecCtx<'a>, Vec<NodeId>)> {
        self.mark_engaged();
        let ctx = self.exec_ctx();
        let starts = self.scan_target(&chain.start)?;
        Ok((ctx, starts))
    }

    /// Streaming counterpart of [`Self::scan`] for the morsel count fold.
    pub(crate) fn scan_stream(&self, chain: &Chain<'_>) -> Result<(ExecCtx<'a>, CandidateStream)> {
        self.mark_engaged();
        let ctx = self.exec_ctx();
        let starts = self.scan_target_stream(&chain.start)?;
        Ok((ctx, starts))
    }

    /// Attempt an `O(V)` 2-hop degree-product count around the middle node
    /// when both outer endpoints are unfiltered and label-homogeneous
    /// (ADR-0739).
    pub(crate) fn try_two_hop_degree_count(&self, chain: &Chain<'_>) -> Result<Option<u128>> {
        let Some(total) = self.with_residual(|ctx, residual| {
            crate::exec::degree_count::try_two_hop_ungrouped_count(ctx, chain, residual)
        })?
        else {
            return Ok(None);
        };
        self.mark_engaged();
        Ok(Some(total))
    }
}
