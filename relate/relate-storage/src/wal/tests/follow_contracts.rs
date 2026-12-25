//! The read-only follower's walk as callers see it: when a missing cursor is
//! a gap, when a cursor that points past its segment is one, when a short
//! segment is tolerated, and which segment is the active one. Each test
//! builds the segments with a real writer, edits the segment files, and
//! compares the verdict with the records and offsets that construction
//! implies (the written lsns, the file lengths), not with the code's own
//! arithmetic.

use super::*;

const SEG1: &str = "wal/00000001.log";
const SEG2: &str = "wal/00000002.log";

/// Segment 1 (closed) holds lsn 1 and 2; segment 2 (active) holds lsn 3.
fn two_segments() -> Arc<MemoryVfs> {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    wal.append_record(1, &[]).unwrap();
    wal.append_record(2, &[]).unwrap();
    wal.sync().unwrap();
    wal.rotate_relaxed().unwrap();
    wal.append_record(3, &[]).unwrap();
    wal.sync().unwrap();
    drop(wal);
    vfs
}

fn len_of(vfs: &MemoryVfs, path: &str) -> u64 {
    vfs.metadata(path).unwrap().len
}

fn overwrite(vfs: &MemoryVfs, path: &str, bytes: &[u8]) {
    let mut f = vfs.open(path, VfsOpen::create_truncate()).unwrap();
    f.write_all(bytes).unwrap();
}

fn walk(
    vfs: &MemoryVfs,
    cursor: Option<WalCursor>,
    lsn: u64,
    checkpoint_lsn: u64,
) -> Result<FollowOutcome> {
    walk_ids(vfs, &[1, 2], cursor, lsn, checkpoint_lsn)
}

fn walk_ids(
    vfs: &MemoryVfs,
    ids: &[u32],
    cursor: Option<WalCursor>,
    lsn: u64,
    checkpoint_lsn: u64,
) -> Result<FollowOutcome> {
    follow_walk(&FollowContext {
        vfs,
        prefix: "wal",
        ids,
        cursor,
        lsn,
        last_commit_ts: lsn,
        checkpoint_lsn,
        batch_limit: FOLLOW_BATCH_RECORDS,
    })
}

fn delivered(outcome: Result<FollowOutcome>) -> Vec<u64> {
    match outcome.unwrap() {
        FollowOutcome::Records { records, .. } => records.iter().map(|r| r.lsn).collect(),
        FollowOutcome::Idle { .. } => panic!("expected records, got idle"),
        FollowOutcome::Gap => panic!("expected records, got a gap"),
    }
}

fn is_gap(outcome: Result<FollowOutcome>) -> bool {
    matches!(outcome.unwrap(), FollowOutcome::Gap)
}

fn cursor_at(seg_id: u32, offset: u64, lsn: u64) -> WalCursor {
    WalCursor {
        lsn,
        seg_id,
        offset,
        commit_ts: lsn,
    }
}

#[test]
fn a_follower_without_a_cursor_is_behind_only_when_its_lsn_is_below_the_checkpoint() {
    let vfs = two_segments();
    assert_eq!(
        delivered(walk(&vfs, None, 0, 0)),
        [1, 2, 3],
        "at the checkpoint the whole log is the catch-up"
    );
    // Segment 1 pruned by a checkpoint at lsn 2: the log now starts at lsn 3.
    let pruned = [2u32];
    assert_eq!(
        delivered(walk_ids(&vfs, &pruned, None, 2, 2)),
        [3],
        "a follower at the checkpoint resumes after it"
    );
    assert_eq!(
        delivered(walk_ids(&vfs, &pruned, None, 2, 0)),
        [3],
        "a follower past the checkpoint resumes after its own lsn"
    );
    assert!(
        is_gap(walk_ids(&vfs, &pruned, None, 2, 3)),
        "below the checkpoint the records the follower needs are gone"
    );
    assert!(
        is_gap(walk_ids(&vfs, &pruned, None, 1, 2)),
        "one below the checkpoint is still a gap"
    );
}

#[test]
fn a_cursor_inside_the_log_is_not_a_gap_whatever_the_checkpoint() {
    let vfs = two_segments();
    let end = len_of(&vfs, SEG2);
    match walk(&vfs, Some(cursor_at(2, end, 3)), 0, 2).unwrap() {
        FollowOutcome::Idle { next } => {
            let next = next.expect("an idle poll keeps its cursor");
            assert_eq!((next.seg_id, next.offset, next.lsn), (2, end, 3));
        }
        FollowOutcome::Records { .. } => panic!("nothing is past the cursor"),
        FollowOutcome::Gap => panic!("a live cursor is never a gap by lsn alone"),
    }
}

#[test]
fn a_cursor_at_the_end_of_its_segment_is_caught_up_and_one_byte_past_it_is_a_gap() {
    let vfs = two_segments();
    let end = len_of(&vfs, SEG2);
    assert!(matches!(
        walk(&vfs, Some(cursor_at(2, end, 3)), 3, 0).unwrap(),
        FollowOutcome::Idle { .. }
    ));
    assert!(
        is_gap(walk(&vfs, Some(cursor_at(2, end + 1, 3)), 3, 0)),
        "the segment is shorter than the cursor's offset: the log was replaced"
    );
    assert!(
        is_gap(walk(
            &vfs,
            Some(cursor_at(1, len_of(&vfs, SEG1) + 1, 2)),
            2,
            0
        )),
        "the same holds for a closed segment"
    );
}

#[test]
fn a_cursor_before_the_end_delivers_the_frames_after_it() {
    let vfs = two_segments();
    assert_eq!(
        delivered(walk(&vfs, Some(cursor_at(2, MAGIC.len() as u64, 2)), 2, 0)),
        [3]
    );
    assert_eq!(
        delivered(walk(&vfs, Some(cursor_at(1, MAGIC.len() as u64, 0)), 0, 0)),
        [1, 2, 3]
    );
}

#[test]
fn a_short_active_segment_is_tolerated_only_for_a_cursor_resting_at_the_magic() {
    let vfs = two_segments();
    overwrite(&vfs, SEG2, &MAGIC[..3]);
    assert!(
        matches!(
            walk(&vfs, Some(cursor_at(2, MAGIC.len() as u64, 2)), 2, 0).unwrap(),
            FollowOutcome::Idle { .. }
        ),
        "a rotate in progress leaves the active segment shorter than its magic"
    );
    assert!(
        is_gap(walk(
            &vfs,
            Some(cursor_at(2, MAGIC.len() as u64 + 1, 2)),
            2,
            0
        )),
        "a cursor past the magic of a segment that lost its contents is a gap"
    );
}

#[test]
fn a_truncated_closed_segment_is_a_gap_even_for_a_cursor_at_the_magic() {
    let vfs = two_segments();
    overwrite(&vfs, SEG1, &MAGIC[..3]);
    // The cursor is caught up to lsn 2, so were segment 1 tolerated as a
    // frameless short one, the walk would go on to deliver lsn 3 from the
    // active segment. A closed segment may not be short: it lost its frames.
    assert!(
        is_gap(walk(&vfs, Some(cursor_at(1, MAGIC.len() as u64, 2)), 2, 0)),
        "only the active segment may be short; a closed one lost its frames"
    );
}

#[test]
fn only_the_highest_segment_may_hold_an_unwritten_zeroed_header() {
    let active_zeroed = two_segments();
    overwrite(&active_zeroed, SEG2, &[0u8; 8]);
    assert_eq!(
        delivered(walk(&active_zeroed, None, 0, 0)),
        [1, 2],
        "an unwritten active segment holds no frames and is skipped"
    );

    let closed_zeroed = two_segments();
    overwrite(&closed_zeroed, SEG1, &[0u8; 8]);
    assert!(
        walk(&closed_zeroed, None, 0, 0).is_err(),
        "a closed segment with an unwritten header is corruption, never skipped"
    );
}
