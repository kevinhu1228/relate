//! The length ladder of one (s, e) pair: the lengths a partition walk visits,
//! in ascending order, and where it may skip or stop.

use relate_core::{Error, NodeId, Result};

use crate::shortest::dag::CountOutcome;
use crate::shortest::Search;

use super::route::Route;

/// A self-pair's shortest closed trail, resolved on first use.
#[derive(Clone, Copy)]
enum ClosedFloor {
    Unresolved,
    /// No closed trail runs through the node: no positive length holds one.
    None,
    /// The shortest closed trail has this length.
    At(u32),
}

/// The length cursor of one (s, e) pair's ladder, and the gate each length
/// passes: the consumer's halt first, then the QPP endpoint admission — the
/// pair's own fact, asked once at the first positive length (the zero-length
/// path has no hop for the QPP to take) — and, when asked, for a self-pair
/// the shortest closed trail through it: no positive length below it holds a
/// trail, and none does when there is no closed trail. The ladder ends when
/// [`LadderGate::next`] answers `None`.
pub(super) struct LadderGate {
    pair: (NodeId, NodeId),
    /// The first length not yet yielded.
    cursor: u32,
    /// The longest length the ladder may reach.
    max: u32,
    endpoints_passed: bool,
    closed: ClosedFloor,
    /// Whether a self-pair's ladder starts at its shortest closed trail. The
    /// counted selectors ask (their class walk costs a search per length).
    /// The filtered ladder does not yet: resolving the floor reads one back
    /// search per first hop, which its bounded self-loop cost test forbids
    /// until the lookup stops at the first self-loop.
    skip_to_closed: bool,
}

impl LadderGate {
    /// A ladder over `pair` from length `min` to `max`.
    pub(super) fn new(pair: (NodeId, NodeId), min: u32, max: u32) -> Self {
        Self {
            pair,
            cursor: min,
            max,
            endpoints_passed: false,
            closed: ClosedFloor::Unresolved,
            skip_to_closed: false,
        }
    }

    /// A ladder that starts a self-pair at its shortest closed trail, ending
    /// it when there is none.
    pub(super) fn skipping_to_closed(pair: (NodeId, NodeId), min: u32, max: u32) -> Self {
        Self {
            skip_to_closed: true,
            ..Self::new(pair, min, max)
        }
    }

    /// The next length that can hold a trail; `None` ends the ladder.
    pub(super) fn next(&mut self, route: &Route<'_>) -> Result<Option<u32>> {
        if route.halted() {
            return Ok(None);
        }
        let Some(length) = self.runnable_from(route, self.cursor)? else {
            return Ok(None);
        };
        if length > self.max {
            return Ok(None);
        }
        self.cursor = length + 1;
        Ok(Some(length))
    }

    /// The first length at or after `from` that can hold a trail.
    fn runnable_from(&mut self, route: &Route<'_>, from: u32) -> Result<Option<u32>> {
        if from == 0 {
            return Ok(Some(0));
        }
        let (s, e) = self.pair;
        if !self.endpoints_passed {
            self.endpoints_passed = route.qpp_endpoints_admitted(s, e)?;
            if !self.endpoints_passed {
                return Ok(None);
            }
        }
        if s != e || !self.skip_to_closed {
            return Ok(Some(from));
        }
        let floor = match self.closed {
            ClosedFloor::At(floor) => floor,
            ClosedFloor::None => return Ok(None),
            ClosedFloor::Unresolved => {
                let Some(length) = shortest_closed(route, s)? else {
                    self.closed = ClosedFloor::None;
                    return Ok(None);
                };
                self.closed = ClosedFloor::At(length);
                length
            }
        };
        Ok(Some(from.max(floor)))
    }
}

/// Outcome of one length-class step inside [`sweep_classes`]: either the class
/// produced `Tally(n)` trails/members (advancing `keep` by `keep.advance(n)`)
/// or the caller requested an immediate `Stop` (e.g. `u128` count overflow).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClassStep {
    Tally(u128),
    Stop,
}

/// Drive a `(s, e)` length-class walk through [`LadderGate::skipping_to_closed`]
/// under `keep`, passing each class its remaining `keep.class_budget(taken)`
/// and stopping once `taken >= keep.target()`, `route.halted()`, the step
/// returns [`ClassStep::Stop`], or no more classes exist.
pub(super) fn sweep_classes(
    route: &Route<'_>,
    (s, e): (NodeId, NodeId),
    keep: super::guard::Keep,
    mut step: impl FnMut(
        u32,
        Option<usize>,
        &mut crate::shortest::class_walk::ClassWalk<'_, '_>,
    ) -> Result<ClassStep>,
) -> Result<()> {
    let max = route.walk_max();
    let Some(mut walk) = crate::shortest::class_walk::ClassWalk::try_new(&route.search, s, e)
    else {
        return Err(Error::internal(
            "shortest-path route: class walk requires bidirectional growth",
        ));
    };
    let mut gate = LadderGate::skipping_to_closed((s, e), route.shape.min, max);
    let mut taken = 0usize;
    let target = keep.target();
    while let Some(length) = gate.next(route)? {
        let ClassStep::Tally(tally) = step(length, keep.class_budget(taken), &mut walk)? else {
            break;
        };
        taken += keep.advance(tally);
        if taken >= target || route.halted() || walk.no_more_classes() {
            break;
        }
    }
    Ok(())
}

/// The length of the shortest closed trail through `s`, read without building
/// any trail; `None` when no trail leaves `s` and returns to it within the
/// search's bounds.
fn shortest_closed(route: &Route<'_>, s: NodeId) -> Result<Option<u32>> {
    let search = Search {
        all: false,
        ..route.search.clone()
    };
    match search.closed_count(s)? {
        CountOutcome::None => Ok(None),
        CountOutcome::Some(shortest) => Ok(Some(shortest.depth)),
        // One way per first hop is counted (`all` is off), which cannot
        // exceed `u128`.
        CountOutcome::Overflow => Err(Error::internal(
            "a single-way closed trail count cannot overflow",
        )),
    }
}
