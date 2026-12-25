//! The dense replay strategy: the same graph-mutation alphabet as
//! [`super::redo_op`], drawn from tiny id and label pools, with a weighted
//! node-recycle splice (a sibling of the wide strategy; ADR-0268).
//!
//! The wide strategy draws node and relationship ids from `0..8` and labels
//! from a large pool, so a replay defect that needs several ops to coincide
//! on one id and one label (a node deleted and re-created under the same id
//! over a live relationship's retained hops, then a label of the re-created
//! node removed) is reached by chance only. This strategy raises the
//! coincidence rate instead of pinning a seed: four ids, two labels, and a
//! splice that emits delete-then-recreate of one id as one element.
//! [`recycles_over_retained_hops`] is the shape detector the census test in
//! `wal_proptest` counts, so the rate is a checked number, not a hope.
//!
//! The strategy draws redo streams a hand-built or foreign producer can write,
//! not only the ones the engine writes: it emits a `DeleteNode` while the
//! node's relationships are alive, which the engine never does (its WAL holds
//! every relationship delete before the node delete). Replay is hardened
//! against such streams all the same.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use relate_core::PropertyMap;
use relate_executor::RedoOp;

/// Node and relationship ids of the dense strategy.
const DENSE_IDS: i64 = 4;

fn dense_id() -> impl Strategy<Value = i64> {
    0..DENSE_IDS
}

fn dense_label() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["A", "B"]).prop_map(String::from)
}

fn dense_labels(min: usize) -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(dense_label(), min..3)
}

fn no_props() -> PropertyMap {
    PropertyMap::default()
}

/// One graph-shape op (nodes, relationships, labels) over the dense pools.
/// Property ops are left to the wide strategy: they add nothing to id and
/// label coincidence.
fn dense_op() -> impl Strategy<Value = RedoOp> {
    prop_oneof![
        (dense_id(), dense_labels(0)).prop_map(|(id, labels)| RedoOp::create_node(
            id,
            labels,
            no_props()
        )),
        (dense_id(), dense_id(), dense_id()).prop_map(|(id, start, end)| RedoOp::create_rel(
            id,
            start,
            end,
            "R".into(),
            no_props()
        )),
        dense_id().prop_map(RedoOp::delete_node),
        dense_id().prop_map(RedoOp::delete_rel),
        (dense_id(), dense_labels(1)).prop_map(|(id, labels)| RedoOp::add_labels(id, labels)),
        (dense_id(), dense_labels(1)).prop_map(|(id, labels)| RedoOp::remove_labels(id, labels)),
    ]
}

/// The splice: one id deleted and re-created, carrying labels, as one element,
/// optionally preceded by a relationship the id starts (so the delete leaves
/// retained hops) and followed by the removal of one of the new labels.
fn recycle() -> impl Strategy<Value = Vec<RedoOp>> {
    (
        dense_id(),
        dense_id(),
        dense_id(),
        dense_labels(1),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(id, other, rel, labels, with_rel, with_removal)| {
            let mut ops = Vec::new();
            if with_rel {
                ops.push(RedoOp::create_rel(rel, id, other, "R".into(), no_props()));
            }
            ops.push(RedoOp::delete_node(id));
            ops.push(RedoOp::create_node(id, labels.clone(), no_props()));
            if with_removal {
                ops.push(RedoOp::remove_labels(id, labels[..1].to_vec()));
            }
            ops
        })
}

fn dense_commit() -> impl Strategy<Value = Vec<RedoOp>> {
    let element = prop_oneof![
        5 => dense_op().prop_map(|op| vec![op]),
        3 => recycle(),
    ];
    prop::collection::vec(element, 0..=10).prop_map(|parts| parts.into_iter().flatten().collect())
}

/// Commit sequences over the dense pools: the replay properties' second input.
/// Half of the sequences are drawn with each delete-then-recreate pair split
/// across a commit boundary (the create moves to the start of the next
/// commit), because the engine recycles node ids: its own WAL holds the
/// recreate in a later commit than the delete.
pub fn dense_commit_sequence() -> impl Strategy<Value = Vec<Vec<RedoOp>>> {
    (prop::collection::vec(dense_commit(), 1..=6), any::<bool>()).prop_map(|(commits, split)| {
        if split {
            split_recycles(commits)
        } else {
            commits
        }
    })
}

/// Move the `CreateNode` of every adjacent `DeleteNode`/`CreateNode` pair on
/// one id, with the label removals that directly follow it, to the front of the
/// next commit (a new one after the last).
fn split_recycles(commits: Vec<Vec<RedoOp>>) -> Vec<Vec<RedoOp>> {
    let mut out: Vec<Vec<RedoOp>> = Vec::with_capacity(commits.len() + 1);
    let mut carried: Vec<RedoOp> = Vec::new();
    for commit in commits {
        let mut head = std::mem::take(&mut carried);
        let mut ops = Vec::with_capacity(commit.len());
        let mut iter = commit.into_iter().peekable();
        while let Some(op) = iter.next() {
            let pairs = matches!((&op, iter.peek()),
                (RedoOp::DeleteNode { id }, Some(RedoOp::CreateNode { id: created, .. })) if id == created);
            ops.push(op);
            if pairs {
                let recreated = iter.next().expect("peeked a create");
                let id = match &recreated {
                    RedoOp::CreateNode { id, .. } => *id,
                    _ => unreachable!("the peeked op matched a create"),
                };
                carried.push(recreated);
                // The label removal the splice appended to the create travels with it.
                while matches!(iter.peek(), Some(RedoOp::RemoveLabels { id: target, .. }) if *target == id)
                {
                    carried.push(iter.next().expect("peeked a removal"));
                }
            }
        }
        head.extend(ops);
        out.push(head);
    }
    if !carried.is_empty() {
        out.push(carried);
    }
    out
}

/// Where the re-create of a deleted id sits relative to its delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecreateAt {
    /// In the commit that deleted the id (the shape the same-commit test pins).
    SameCommit,
    /// In a later commit (the shape the later-commit test pins).
    LaterCommit,
}

impl RecreateAt {
    /// Whether a relationship `start -> end` hangs on `id` for this shape (an
    /// outgoing one for the same-commit shape, any incident one otherwise).
    fn hangs_on(self, id: i64, start: i64, end: i64) -> bool {
        match self {
            Self::SameCommit => start == id,
            Self::LaterCommit => start == id || end == id,
        }
    }

    /// Whether a re-create in commit `index` of an id deleted in commit
    /// `deleted` is this shape.
    fn matches(self, deleted: Option<usize>, index: usize) -> bool {
        match self {
            Self::SameCommit => deleted == Some(index),
            Self::LaterCommit => deleted.is_some_and(|d| d < index),
        }
    }
}

/// Whether the (already model-reduced) commits contain the shape a replayed
/// re-create makes: a node deleted while a relationship it starts is live,
/// re-created under the same id with labels in the same commit (its hops are
/// still in place for [`RecreateAt::SameCommit`]; any later commit for
/// [`RecreateAt::LaterCommit`]), and later one of those labels removed from it.
pub fn recycles_over_retained_hops(commits: &[Vec<RedoOp>], at: RecreateAt) -> bool {
    let mut rels: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
    // id -> index of the commit that deleted it while a relationship hung on it
    // (an outgoing one for the same-commit shape, any incident one otherwise).
    let mut retained: BTreeMap<i64, usize> = BTreeMap::new();
    let mut armed: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    for (index, commit) in commits.iter().enumerate() {
        for op in commit {
            match op {
                RedoOp::CreateRel { id, start, end, .. } => {
                    rels.insert(*id, (*start, *end));
                }
                RedoOp::DeleteRel { id } => {
                    rels.remove(id);
                }
                RedoOp::DeleteNode { id } => {
                    armed.remove(id);
                    let hung = rels
                        .values()
                        .any(|(start, end)| at.hangs_on(*id, *start, *end));
                    if hung {
                        retained.insert(*id, index);
                    } else {
                        retained.remove(id);
                    }
                    rels.retain(|_, (start, end)| start != id && end != id);
                }
                RedoOp::CreateNode { id, labels, .. } if !labels.is_empty() => {
                    let deleted = retained.get(id).copied();
                    if at.matches(deleted, index) {
                        armed.insert(*id, labels.iter().cloned().collect());
                    }
                }
                RedoOp::RemoveLabels { id, labels }
                    if armed
                        .get(id)
                        .is_some_and(|have| labels.iter().any(|l| have.contains(l))) =>
                {
                    return true;
                }
                _ => {}
            }
        }
    }
    false
}
