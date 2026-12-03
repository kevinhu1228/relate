//! Uniqueness at the write (ADR-0765): the one equality probe a `unique` /
//! `key` constraint's tuple is checked with — candidates from the smallest
//! committed-plus-scratch equality bucket (ADR-0184, ADR-0185), each
//! verified on this view — shared by the write-time check below and the
//! write boundary's constraint validation (ADR-0172 §3).
//!
//! The write-time check runs after every write that can give an entity a
//! constrained tuple (a create, a property set to a non-null value, a label
//! add), against the view as it stands right after that write: earlier
//! writes of the statement are visible, later ones are not. The first
//! violation is recorded in the statement state and raised at the write
//! boundary, so a later clause cannot repair it.

use std::sync::Arc;

use relate_catalog::ConstraintDef;
use relate_core::{Error, NodeId, Result, Value};
use relate_model::EntityKind;

use crate::graph::constraint_keys::kind_enforces_uniqueness;
use crate::graph::EntityId;
use crate::redo::RedoOp;

use super::{ExecGraph, WriteScratch};

/// One uniqueness-enforcing constraint as a probe reads it: the entity kind,
/// the label (node) or type (relationship), and the constrained properties
/// in declaration order.
#[derive(Clone, Copy)]
pub(crate) struct UniqueKey<'d> {
    pub(crate) entity: EntityKind,
    pub(crate) label: &'d str,
    pub(crate) properties: &'d [String],
}

impl<'d> UniqueKey<'d> {
    /// The probe's view of one catalog constraint.
    pub(crate) fn of(def: &'d ConstraintDef) -> Self {
        Self {
            entity: EntityKind::from_relationship_flag(def.relationship),
            label: &def.label,
            properties: &def.properties,
        }
    }
}

/// A scratch's uniqueness constraints, read once and reused while the
/// scratch's catalog epoch is the one they were read at.
#[derive(Clone)]
pub(super) struct UniqueSpecs {
    epoch: u64,
    specs: Arc<[ConstraintDef]>,
}

/// One entity's grouped property change (ADR-0765): its writes are judged
/// together when the group closes, and `pending` records whether any of
/// them called for the check.
#[derive(Clone, Copy)]
pub(super) struct GroupedWrites {
    entity: EntityId,
    pub(super) pending: bool,
}

/// A write that can give an entity a constrained tuple.
pub(super) enum UniqueWrite<'o> {
    /// A created node or relationship, or one entity's grouped property
    /// change: every constraint of its kind.
    Whole(EntityId),
    /// A property set to a non-null value: the constraints naming the key.
    Property(EntityId, &'o str),
    /// Labels a node gained: the node constraints on those labels.
    Labels(NodeId, &'o [String]),
}

impl<'o> UniqueWrite<'o> {
    /// The write-time check `op` calls for, `None` for an op that cannot
    /// introduce a constrained tuple: a removal or a delete only frees one,
    /// and the catalog and store ops touch no entity.
    pub(super) fn of(op: &'o RedoOp) -> Option<Self> {
        match op {
            RedoOp::CreateNode { id, .. } => Some(Self::Whole(EntityId::Node(*id))),
            RedoOp::CreateRel { id, .. } => Some(Self::Whole(EntityId::Rel(*id))),
            RedoOp::SetNodeProp { id, key, .. } => Some(Self::Property(EntityId::Node(*id), key)),
            RedoOp::SetRelProp { id, key, .. } => Some(Self::Property(EntityId::Rel(*id), key)),
            RedoOp::AddLabels { id, labels } => Some(Self::Labels(*id, labels)),
            RedoOp::DeleteNode { .. }
            | RedoOp::DeleteRel { .. }
            | RedoOp::RemoveNodeProp { .. }
            | RedoOp::RemoveRelProp { .. }
            | RedoOp::RemoveLabels { .. }
            | RedoOp::CreateIndex { .. }
            | RedoOp::DropIndex { .. }
            | RedoOp::CreateConstraint { .. }
            | RedoOp::DropConstraint { .. }
            | RedoOp::CatalogIndexDetail { .. }
            | RedoOp::CatalogDerivedConstraint { .. }
            | RedoOp::PutDatabase { .. }
            | RedoOp::DropDatabase { .. }
            | RedoOp::PutGraphType { .. }
            | RedoOp::SetCurrentGraphType { .. }
            | RedoOp::PullIdentityPut { .. }
            | RedoOp::OntologySet { .. }
            | RedoOp::OntologyDrop { .. } => None,
        }
    }

    /// The written entity.
    pub(super) fn entity(&self) -> EntityId {
        match self {
            UniqueWrite::Whole(entity) | UniqueWrite::Property(entity, _) => *entity,
            UniqueWrite::Labels(id, _) => EntityId::Node(*id),
        }
    }

    /// Whether this write can change `key`'s tuple for its entity.
    fn reaches(&self, key: UniqueKey<'_>) -> bool {
        entity_kind(self.entity()) == key.entity
            && match self {
                UniqueWrite::Whole(_) => true,
                UniqueWrite::Property(_, property) => key.properties.iter().any(|p| p == property),
                UniqueWrite::Labels(_, added) => added.iter().any(|label| label == key.label),
            }
    }
}

/// The kind of an entity id.
fn entity_kind(entity: EntityId) -> EntityKind {
    match entity {
        EntityId::Node(_) => EntityKind::Node,
        EntityId::Rel(_) => EntityKind::Relationship,
    }
}

/// The raw id of an entity id.
fn raw_id(entity: EntityId) -> i64 {
    match entity {
        EntityId::Node(id) | EntityId::Rel(id) => id,
    }
}

impl WriteScratch {
    /// The open grouped change of `entity`, if a write on it falls inside
    /// one ([`ExecGraph::with_grouped_writes`]).
    pub(super) fn open_group_of(&mut self, entity: EntityId) -> Option<&mut GroupedWrites> {
        self.statement
            .grouped_writes
            .as_mut()
            .filter(|group| group.entity == entity)
    }

    /// The cached uniqueness constraints, when they were read at the
    /// current catalog epoch.
    fn current_unique_specs(&self) -> Option<&Arc<[ConstraintDef]>> {
        self.unique_specs
            .as_ref()
            .filter(|cached| cached.epoch == self.catalog_epoch)
            .map(|cached| &cached.specs)
    }

    /// Whether the current catalog may hold a uniqueness constraint: not
    /// yet read at this epoch, or read and non-empty. Read before a write
    /// is classified, so a store without uniqueness constraints pays one
    /// cached read per write.
    pub(super) fn may_hold_unique_constraints(&self) -> bool {
        self.current_unique_specs()
            .is_none_or(|specs| !specs.is_empty())
    }
}

impl ExecGraph<'_> {
    /// Apply `writes` as one change of `entity` (ADR-0765): the property
    /// writes one SET applies to one entity — a map replace or merge, or
    /// consecutive property items on the same entity — land together, so
    /// the write-time uniqueness check judges the entity once, after the
    /// last of them, never an intermediate tuple between two of them. A
    /// group nested in an open group of the same entity joins it.
    pub(crate) fn with_grouped_writes(&self, entity: EntityId, writes: impl FnOnce()) {
        if self.scratch_mut().open_group_of(entity).is_some() {
            writes();
            return;
        }
        let outer = self
            .scratch_mut()
            .statement
            .grouped_writes
            .replace(GroupedWrites {
                entity,
                pending: false,
            });
        writes();
        let group = std::mem::replace(&mut self.scratch_mut().statement.grouped_writes, outer)
            .expect("the group this call opened is still open");
        if group.pending {
            self.check_unique_at_write(UniqueWrite::Whole(entity));
        }
    }

    /// The write-time uniqueness check (ADR-0765): after `write` landed, the
    /// written entity's complete tuple under each constraint the write
    /// reaches must be held by no other live entity on this view. The first
    /// violation of the statement is recorded and raised by
    /// [`Self::check_unique_writes`]; the record is never cleared by a later
    /// write, so a later clause cannot repair it.
    pub(super) fn check_unique_at_write(&self, write: UniqueWrite<'_>) {
        if self.scratch_mut().statement.unique_violation.is_some() {
            return;
        }
        let specs = self.unique_specs();
        let id = raw_id(write.entity());
        let violated = specs.iter().find(|def| {
            let key = UniqueKey::of(def);
            write.reaches(key)
                && self.unique_values(key, id).is_some_and(|values| {
                    self.unique_candidates(key, id, &values)
                        .into_iter()
                        .any(|y| self.holds_unique_tuple(key, y, &values))
                })
        });
        if let Some(def) = violated {
            self.scratch_mut().statement.unique_violation = Some(def.name.clone());
        }
    }

    /// The write boundary's uniqueness step (ADR-0765): a write of this
    /// statement that violated a uniqueness constraint when it landed fails
    /// the statement with the constraint's `UniquenessViolation`, whatever a
    /// later write did. The record is kept on failure, so a failed boundary
    /// fails again; a read view has no scratch and nothing to raise.
    pub(crate) fn check_unique_writes(&self) -> Result<()> {
        let Some(cell) = self.scratch else {
            return Ok(());
        };
        match &cell.borrow().statement.unique_violation {
            Some(name) => Err(Error::uniqueness_violation(name)),
            None => Ok(()),
        }
    }

    /// This view's uniqueness constraints, cached in the scratch and re-read
    /// whenever its catalog epoch moved since the last read. A kind tag
    /// that does not parse is not a uniqueness constraint here
    /// ([`kind_enforces_uniqueness`]); the boundary's constraint validation
    /// fails closed on it.
    fn unique_specs(&self) -> Arc<[ConstraintDef]> {
        if let Some(specs) = self.scratch_mut().current_unique_specs() {
            return Arc::clone(specs);
        }
        let specs: Arc<[ConstraintDef]> = self
            .named_constraints()
            .into_iter()
            .filter(|def| kind_enforces_uniqueness(&def.kind))
            .collect();
        let mut s = self.scratch_mut();
        s.unique_specs = Some(UniqueSpecs {
            epoch: s.catalog_epoch,
            specs: Arc::clone(&specs),
        });
        specs
    }

    /// The complete constrained tuple of live entity `id` under `key`:
    /// `None` when it does not carry the label or type, is not live, or
    /// lacks a constrained property.
    fn unique_values(&self, key: UniqueKey<'_>, id: i64) -> Option<Vec<Value>> {
        type Prop<'g> = fn(&ExecGraph<'g>, i64, &str) -> Option<Value>;
        let (carries, prop): (bool, Prop<'_>) = match key.entity {
            EntityKind::Node => (
                self.node_has_label(id, key.label) == Some(true),
                Self::node_prop,
            ),
            EntityKind::Relationship => (
                self.rel_type(id).is_some_and(|t| t == key.label),
                Self::rel_prop,
            ),
        };
        if !carries {
            return None;
        }
        key.properties.iter().map(|p| prop(self, id, p)).collect()
    }

    /// Whether entity `y` holds `values` under `key`: it carries the label
    /// or type and its complete tuple equals `values` ([`tuples_equal`]).
    pub(crate) fn holds_unique_tuple(&self, key: UniqueKey<'_>, y: i64, values: &[Value]) -> bool {
        self.unique_values(key, y)
            .is_some_and(|candidate| tuples_equal(values, &candidate))
    }

    /// The candidate partners of `x`'s tuple `values` under `key`, `x`
    /// excluded: the committed plus scratch equality postings of the
    /// constrained property with the smallest bucket (ADR-0184), the same
    /// property on both sides. A superset — every candidate is verified
    /// with [`Self::holds_unique_tuple`].
    pub(crate) fn unique_candidates(
        &self,
        key: UniqueKey<'_>,
        x: i64,
        values: &[Value],
    ) -> Vec<i64> {
        let properties = key.properties;
        debug_assert_eq!(
            values.len(),
            properties.len(),
            "a probed tuple holds one value per constrained property"
        );
        type Bucket<'g, T> = fn(&ExecGraph<'g>, &str, &str, &Value) -> T;
        let (bucket_len, bucket): (Bucket<'_, usize>, Bucket<'_, Vec<i64>>) = match key.entity {
            EntityKind::Node => (Self::equality_bucket_len, Self::equality_candidates),
            EntityKind::Relationship => {
                (Self::rel_equality_bucket_len, Self::rel_equality_candidates)
            }
        };
        let Some(i) = select_probe_property(properties.len(), |i| {
            bucket_len(self, key.label, &properties[i], &values[i])
        }) else {
            return Vec::new();
        };
        let mut candidates = bucket(self, key.label, &properties[i], &values[i]);
        candidates.retain(|&y| y != x);
        candidates
    }
}

/// The constrained property whose committed-plus-scratch equality bucket is
/// smallest, ties to the lowest index: the composite-probe choice of
/// ADR-0184. `len_of` maps a property index to its bucket size. A
/// single-property constraint selects 0 without consulting the lookup; a
/// constraint without properties has nothing to probe.
pub(crate) fn select_probe_property(
    count: usize,
    len_of: impl Fn(usize) -> usize,
) -> Option<usize> {
    match count {
        0 => None,
        1 => Some(0),
        // `min_by_key` returns the first of equal minima — the
        // ties-to-the-lowest-index contract.
        _ => (0..count).min_by_key(|&i| len_of(i)),
    }
}

/// Uniqueness equality: every component `eq_non_null`, so `1` and `1.0`
/// conflict and a NaN never does.
pub(crate) fn tuples_equal(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(l, r)| l.eq_non_null(r))
}
