//! Types and accumulators for the composable morsel aggregate sink (ADR-0730).

use std::collections::HashSet;

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{classify_aggregate, var_prop_named, AggregateKind, Expr};
use relate_names::{NamedToken, SmallName};

use crate::distinct_set::DistinctSet;
use crate::eval::{expr_vars, extreme_offer, Extreme, SumAcc};
use crate::overlay::{ExecGraph, RetainedTotal};

use super::kernels::matcher::Chain;

#[derive(Clone, Copy, Debug)]
pub(super) enum VarSlot {
    Node(usize),
    Rel(usize),
}

pub(super) fn resolve_var(chain: &Chain<'_>, name: &SmallName) -> Option<VarSlot> {
    if chain.start.pattern.variable.as_ref() == Some(name) {
        return Some(VarSlot::Node(0));
    }
    for (j, hop) in chain.hops.iter().enumerate() {
        if hop.target.pattern.variable.as_ref() == Some(name) {
            return Some(VarSlot::Node(j + 1));
        }
        if hop.rel.variable.as_ref() == Some(name) {
            return Some(VarSlot::Rel(j));
        }
    }
    None
}

pub(super) fn chain_var_names(chain: &Chain<'_>) -> HashSet<String> {
    let mut names = HashSet::new();
    if let Some(v) = chain.start.pattern.variable.as_ref() {
        names.insert(v.to_string());
    }
    for hop in &chain.hops {
        if let Some(v) = hop.target.pattern.variable.as_ref() {
            names.insert(v.to_string());
        }
        if let Some(v) = hop.rel.variable.as_ref() {
            names.insert(v.to_string());
        }
    }
    names
}

#[derive(Clone, Debug)]
pub(super) enum KeySpec {
    Node(usize),
    NodeProp(usize, NamedToken),
    Rel(usize),
}

pub(super) fn classify_key(chain: &Chain<'_>, expr: &Expr) -> Option<KeySpec> {
    if let Expr::Variable(v) = expr {
        match resolve_var(chain, v)? {
            VarSlot::Node(slot) => Some(KeySpec::Node(slot)),
            VarSlot::Rel(slot) => Some(KeySpec::Rel(slot)),
        }
    } else if let Some((var, prop)) = var_prop_named(expr) {
        match resolve_var(chain, var)? {
            VarSlot::Node(slot) => Some(KeySpec::NodeProp(slot, prop)),
            VarSlot::Rel(_) => None,
        }
    } else {
        None
    }
}

#[derive(Clone, Debug)]
pub(super) enum AggSpec {
    CountStar,
    CountNode {
        slot: usize,
        distinct: bool,
    },
    CountNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
    CountRel {
        slot: usize,
        distinct: bool,
    },
    CountExpr {
        expr: Box<Expr>,
        distinct: bool,
    },
    SumNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
    AvgNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
    MinNodeProp {
        slot: usize,
        prop: NamedToken,
    },
    MaxNodeProp {
        slot: usize,
        prop: NamedToken,
    },
    CollectNode {
        slot: usize,
        distinct: bool,
    },
    CollectNodeProp {
        slot: usize,
        prop: NamedToken,
        distinct: bool,
    },
}

impl AggSpec {
    pub(super) fn is_distinct(&self) -> bool {
        match self {
            Self::CountStar | Self::MinNodeProp { .. } | Self::MaxNodeProp { .. } => false,
            Self::CountNode { distinct, .. }
            | Self::CountNodeProp { distinct, .. }
            | Self::CountRel { distinct, .. }
            | Self::CountExpr { distinct, .. }
            | Self::SumNodeProp { distinct, .. }
            | Self::AvgNodeProp { distinct, .. }
            | Self::CollectNode { distinct, .. }
            | Self::CollectNodeProp { distinct, .. } => *distinct,
        }
    }

    /// Whether this aggregate only counts matched rows without inspecting
    /// properties or distinct values (so `O(1)` degree counts can feed it
    /// directly, ADR-0739).
    pub(super) fn is_pure_count(&self) -> bool {
        matches!(
            self,
            Self::CountStar
                | Self::CountNode {
                    distinct: false,
                    ..
                }
                | Self::CountRel {
                    distinct: false,
                    ..
                }
        )
    }
}

pub(super) fn classify_agg(chain: &Chain<'_>, expr: &Expr) -> Option<AggSpec> {
    match expr {
        Expr::CountStar => Some(AggSpec::CountStar),
        Expr::Function {
            name,
            distinct,
            args,
        } => {
            let kind = name.with_str(classify_aggregate)?;
            let distinct = *distinct;
            match (kind, args.as_slice()) {
                (AggregateKind::Count, [arg]) => {
                    if let Expr::Variable(v) = arg {
                        match resolve_var(chain, v)? {
                            VarSlot::Node(slot) => Some(AggSpec::CountNode { slot, distinct }),
                            VarSlot::Rel(slot) => Some(AggSpec::CountRel { slot, distinct }),
                        }
                    } else if let Some((var, prop)) = var_prop_named(arg) {
                        let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                            return None;
                        };
                        Some(AggSpec::CountNodeProp {
                            slot,
                            prop,
                            distinct,
                        })
                    } else {
                        let chain_names = chain_var_names(chain);
                        let mut used = HashSet::new();
                        expr_vars(arg, &mut used);
                        if used.iter().all(|var| chain_names.contains(var)) {
                            Some(AggSpec::CountExpr {
                                expr: Box::new(arg.clone()),
                                distinct,
                            })
                        } else {
                            None
                        }
                    }
                }
                (AggregateKind::Sum, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::SumNodeProp {
                        slot,
                        prop,
                        distinct,
                    })
                }
                (AggregateKind::Avg, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::AvgNodeProp {
                        slot,
                        prop,
                        distinct,
                    })
                }
                (AggregateKind::Min, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::MinNodeProp { slot, prop })
                }
                (AggregateKind::Max, [arg]) => {
                    let (var, prop) = var_prop_named(arg)?;
                    let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                        return None;
                    };
                    Some(AggSpec::MaxNodeProp { slot, prop })
                }
                (AggregateKind::Collect, [arg]) => {
                    if let Expr::Variable(v) = arg {
                        let VarSlot::Node(slot) = resolve_var(chain, v)? else {
                            return None;
                        };
                        Some(AggSpec::CollectNode { slot, distinct })
                    } else if let Some((var, prop)) = var_prop_named(arg) {
                        let VarSlot::Node(slot) = resolve_var(chain, var)? else {
                            return None;
                        };
                        Some(AggSpec::CollectNodeProp {
                            slot,
                            prop,
                            distinct,
                        })
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct DistinctAcc {
    pub(super) set: DistinctSet,
}

pub(super) enum AggAccum {
    CountStar(i64),
    Count(i64),
    CountDistinctNode(HashSet<NodeId>),
    CountDistinctRel(HashSet<RelId>),
    CountDistinctVal(DistinctAcc),
    Sum {
        acc: SumAcc,
        distinct: Option<DistinctAcc>,
    },
    Avg {
        acc: SumAcc,
        distinct: Option<DistinctAcc>,
    },
    Extreme {
        kind: Extreme,
        best: Option<Value>,
    },
    Collect {
        vals: Vec<Value>,
        distinct: Option<DistinctAcc>,
    },
}

impl AggAccum {
    /// Add `delta` matched bindings directly to a non-distinct count
    /// accumulator (ADR-0739).
    pub(super) fn add_count(&mut self, delta: i64) -> Result<()> {
        match self {
            Self::CountStar(n) | Self::Count(n) => {
                *n = n
                    .checked_add(delta)
                    .ok_or_else(|| relate_core::Error::semantic("count overflow"))?;
                Ok(())
            }
            _ => unreachable!("add_count called on non-count AggAccum"),
        }
    }

    pub(super) fn new(spec: &AggSpec) -> Self {
        match spec {
            AggSpec::CountStar => Self::CountStar(0),
            AggSpec::CountNode {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountNode { distinct: true, .. } => Self::CountDistinctNode(HashSet::new()),
            AggSpec::CountRel {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountRel { distinct: true, .. } => Self::CountDistinctRel(HashSet::new()),
            AggSpec::CountNodeProp {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::CountNodeProp { distinct: true, .. }
            | AggSpec::CountExpr { distinct: true, .. } => {
                Self::CountDistinctVal(DistinctAcc::default())
            }
            AggSpec::CountExpr {
                distinct: false, ..
            } => Self::Count(0),
            AggSpec::SumNodeProp { distinct, .. } => Self::Sum {
                acc: SumAcc::new(),
                distinct: if *distinct {
                    Some(DistinctAcc::default())
                } else {
                    None
                },
            },
            AggSpec::AvgNodeProp { distinct, .. } => Self::Avg {
                acc: SumAcc::new(),
                distinct: if *distinct {
                    Some(DistinctAcc::default())
                } else {
                    None
                },
            },
            AggSpec::MinNodeProp { .. } => Self::Extreme {
                kind: Extreme::Min,
                best: None,
            },
            AggSpec::MaxNodeProp { .. } => Self::Extreme {
                kind: Extreme::Max,
                best: None,
            },
            AggSpec::CollectNode { distinct, .. } | AggSpec::CollectNodeProp { distinct, .. } => {
                Self::Collect {
                    vals: Vec::new(),
                    distinct: if *distinct {
                        Some(DistinctAcc::default())
                    } else {
                        None
                    },
                }
            }
        }
    }

    pub(super) fn offer_node(
        &mut self,
        graph: &ExecGraph<'_>,
        id: NodeId,
        group_retained: &mut RetainedTotal,
    ) -> Result<()> {
        match self {
            Self::Count(n) => *n += 1,
            Self::CountDistinctNode(set) => {
                if set.insert(id) {
                    group_retained.add_bytes(graph, 16)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn offer_rel(
        &mut self,
        graph: &ExecGraph<'_>,
        id: RelId,
        group_retained: &mut RetainedTotal,
    ) -> Result<()> {
        match self {
            Self::Count(n) => *n += 1,
            Self::CountDistinctRel(set) => {
                if set.insert(id) {
                    group_retained.add_bytes(graph, 16)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn offer_val(
        &mut self,
        graph: &ExecGraph<'_>,
        val: &Value,
        group_retained: &mut RetainedTotal,
    ) -> Result<()> {
        if val.is_null() {
            return Ok(());
        }
        match self {
            Self::Count(n) => *n += 1,
            Self::CountDistinctVal(acc) => {
                let payload = crate::workspace::owned_heap(val);
                if acc.set.insert_value(val)? {
                    group_retained.add_bytes(graph, payload)?;
                }
            }
            Self::Sum { acc, distinct } => {
                if let Some(d) = distinct {
                    let payload = crate::workspace::owned_heap(val);
                    if !d.set.insert_value(val)? {
                        return Ok(());
                    }
                    group_retained.add_bytes(graph, payload)?;
                }
                acc.offer(val, "sum")?;
            }
            Self::Avg { acc, distinct } => {
                if let Some(d) = distinct {
                    let payload = crate::workspace::owned_heap(val);
                    if !d.set.insert_value(val)? {
                        return Ok(());
                    }
                    group_retained.add_bytes(graph, payload)?;
                }
                acc.offer(val, "avg")?;
            }
            Self::Extreme { kind, best } => {
                offer_extreme(best, *kind, val.clone(), group_retained, graph)?;
            }
            Self::Collect { vals, distinct } => {
                if let Some(d) = distinct {
                    if !d.set.insert_value(val)? {
                        return Ok(());
                    }
                }
                group_retained.add_owned(graph, val)?;
                let growth = crate::workspace::buffer_growth(
                    vals.len(),
                    vals.len() + 1,
                    std::mem::size_of::<Value>() as u64,
                );
                group_retained.add_bytes(graph, growth)?;
                vals.push(val.clone());
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Value> {
        match self {
            Self::CountStar(n) | Self::Count(n) => Ok(Value::Int(n)),
            Self::CountDistinctNode(set) => Ok(Value::Int(set.len() as i64)),
            Self::CountDistinctRel(set) => Ok(Value::Int(set.len() as i64)),
            Self::CountDistinctVal(acc) => Ok(Value::Int(acc.set.len() as i64)),
            Self::Sum { acc, .. } => Ok(acc.finish_sum()),
            Self::Avg { acc, .. } => acc.finish_avg(),
            Self::Extreme { best, .. } => Ok(best.unwrap_or(Value::Null)),
            Self::Collect { vals, .. } => Value::checked_list(vals),
        }
    }

    pub(super) fn merge_from(
        &mut self,
        other: Self,
        retained: &mut RetainedTotal,
        graph: &ExecGraph<'_>,
    ) -> Result<()> {
        match (self, other) {
            (Self::CountStar(a), Self::CountStar(b)) => {
                *a += b;
            }
            (Self::Count(a), Self::Count(b)) => {
                *a += b;
            }
            (Self::Sum { acc: a, .. }, Self::Sum { acc: b, .. }) => {
                a.merge(b, "sum")?;
            }
            (Self::Avg { acc: a, .. }, Self::Avg { acc: b, .. }) => {
                a.merge(b, "avg")?;
            }
            (
                Self::Extreme { kind: k1, best: a },
                Self::Extreme {
                    kind: k2,
                    best: Some(b_val),
                },
            ) => {
                debug_assert_eq!(k1, &k2);
                offer_extreme(a, *k1, b_val, retained, graph)?;
            }
            (Self::Extreme { .. }, Self::Extreme { best: None, .. }) => {}
            (
                Self::Collect {
                    vals: a,
                    distinct: None,
                },
                Self::Collect {
                    vals: b,
                    distinct: None,
                },
            ) => {
                let growth = crate::workspace::buffer_growth(
                    a.len(),
                    a.len() + b.len(),
                    std::mem::size_of::<Value>() as u64,
                );
                retained.add_bytes(graph, growth)?;
                a.extend(b);
            }
            _ => unreachable!("merge_from called on mismatched or distinct AggAccum variants"),
        }
        Ok(())
    }
}

fn offer_extreme(
    best: &mut Option<Value>,
    extreme: Extreme,
    val: Value,
    retained: &mut RetainedTotal,
    graph: &ExecGraph<'_>,
) -> Result<()> {
    let was_empty = best.is_none();
    extreme_offer(best, extreme, val, Value::order_by_cmp);
    if was_empty {
        if let Some(v) = best.as_ref() {
            retained.add_owned(graph, v)?;
        }
    }
    Ok(())
}
