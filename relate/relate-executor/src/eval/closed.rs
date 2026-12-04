//! Closed expressions: evaluated once per run, shared across rows (ADR-0768).
//!
//! A projection item that reads no row variable, calls nothing
//! nondeterministic and contains no scope-bearing form answers the same
//! value for every row. [`ClosedSlot`] holds that value for one run of one
//! operator: the first row that reaches the item evaluates it, every later
//! row clones the answer — a list or map clone is an `Arc` clone, so the
//! rows share one allocation. The retaining containers charge an allocation
//! only when every hold of it is the row's own, so a shared one is charged
//! to none of them: the slot charges the value once itself, held for as
//! long as the slot lives (the run).
//!
//! The gate is [`bound_is_row_invariant`], the one stability fact the
//! evaluate-early policies already read (identifiers a comprehension,
//! quantifier or `reduce` binds are local, not row reads). A row-independent
//! leaf — [`row_independent_leaf`], the one mapping of literals, parameters
//! and folded values — is already answered without work, so a slot over one
//! never caches.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{Result, Value};
use relate_ir::Expr;

use super::{bound_is_row_invariant, eval, row_independent_leaf};
use crate::overlay::ExecGraph;
use crate::row::Row;

/// Whether `expr` is closed in ADR-0768's sense: row-invariant and not a
/// leaf the evaluator already answers without work.
pub(crate) fn is_closed(expr: &Expr) -> bool {
    row_independent_leaf(expr, &BTreeMap::new()).is_none() && bound_is_row_invariant(expr)
}

/// One expression's run-owned cache. Classified once at construction;
/// evaluated lazily, at the point the row evaluator would have reached the
/// expression, so an unreached expression never evaluates and never errors.
/// An error is never cached: it propagates from the evaluation that raised
/// it, exactly as an uncached evaluation does.
pub(crate) struct ClosedSlot {
    closed: bool,
    value: OnceLock<Cached>,
}

/// The cached answer and its workspace reservation, released with the slot.
struct Cached {
    value: Value,
    _charge: WorkspaceCharge,
}

impl ClosedSlot {
    pub(crate) fn new(expr: &Expr) -> Self {
        Self {
            closed: is_closed(expr),
            value: OnceLock::new(),
        }
    }

    /// The slots of a clause's items, in item order.
    pub(crate) fn for_items<'a>(exprs: impl Iterator<Item = &'a Expr>) -> Vec<Self> {
        exprs.map(Self::new).collect()
    }

    /// `eval(graph, row, expr, params)`, answered from the slot once the
    /// expression is closed and has evaluated.
    pub(crate) fn eval(
        &self,
        graph: &ExecGraph<'_>,
        row: &Row,
        expr: &Expr,
        params: &BTreeMap<String, Value>,
    ) -> Result<Value> {
        if !self.closed {
            return eval(graph, row, expr, params);
        }
        if let Some(cached) = self.value.get() {
            return Ok(cached.value.clone());
        }
        let value = eval(graph, row, expr, params)?;
        // The value is still unshared here, so its owned heap is the whole
        // allocation: reserved once, where every row's later clone is
        // borrowed and charges nothing.
        let charge = WorkspaceCharge::retain(crate::workspace::owned_heap(&value))?;
        let cached = self.value.get_or_init(|| Cached {
            value,
            _charge: charge,
        });
        Ok(cached.value.clone())
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }
}

/// The slots paired with their items, in item order. The two sequences are
/// built from the same items, so a length mismatch is a construction bug:
/// it is asserted, never silently truncated by `zip`.
pub(crate) fn paired<'a, T>(
    items: &'a [T],
    slots: &'a [ClosedSlot],
) -> impl Iterator<Item = (&'a T, &'a ClosedSlot)> {
    assert_eq!(items.len(), slots.len(), "one closed slot per item");
    items.iter().zip(slots)
}
