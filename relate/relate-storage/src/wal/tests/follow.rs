//! The read-only follower's tests: polling over a short or torn highest
//! segment, and the read-only open's refusal of a short sole segment. Split
//! from the open-path module, which owns the writable constructors.

use super::*;

/// Poll once and require the repaired segment's frames: one record at
/// `expected_lsn` from segment 2. The `Idle`/`Gap` panics are the
/// contract both short-highest-segment tests pin — the follower must
/// neither miss the repaired frames nor misread the short header as a
/// gap. Returns the cursor so a caller can commit it.
fn assert_repaired_segment_delivers(follower: &mut Wal, expected_lsn: u64) -> Option<WalCursor> {
    match follower.poll_follow(0).unwrap() {
        WalCatchUp::Records { records, cursor } => {
            assert_eq!(records.len(), 1, "one record from the repaired segment");
            assert_eq!(records[0].lsn, expected_lsn);
            assert_eq!(cursor.seg_id, 2);
            Some(cursor)
        }
        WalCatchUp::Idle => panic!("frames in the repaired segment were not delivered"),
        WalCatchUp::Gap => panic!("a repaired short segment is not a gap"),
    }
}

/// A rotate that crashed after create-truncate, or one still in progress,
/// leaves a highest segment shorter than its magic. The follower treats it
/// as frameless and picks up the writer's frames once the segment is whole.
#[test]
fn poll_follow_tolerates_a_short_highest_segment() {
    let (dir, mut writer) = file_wal();
    writer
        .append_commit(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    writer.sync().unwrap();
    drop(writer);
    let mut follower = Wal::open_readonly(
        Arc::new(NativeVfs::new(dir.path())),
        "",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    )
    .unwrap();
    assert!(matches!(follower.poll_follow(0).unwrap(), WalCatchUp::Idle));

    let short = dir.path().join("00000002.log");
    std::fs::write(&short, &MAGIC[..3]).unwrap();
    assert!(matches!(follower.poll_follow(0).unwrap(), WalCatchUp::Idle));
    assert_eq!(std::fs::metadata(&short).unwrap().len(), 3);

    let mut writer = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
    assert_eq!(writer.inner.seg_id, 2);
    writer
        .append_commit(2, &[RedoOp::DeleteNode { id: 8 }])
        .unwrap();
    writer.sync().unwrap();
    if let Some(cursor) = assert_repaired_segment_delivers(&mut follower, 2) {
        follower.commit_follow_cursor(cursor);
    }
    assert!(matches!(follower.poll_follow(0).unwrap(), WalCatchUp::Idle));
}

/// A read-only open over an empty WAL whose highest segment is short must
/// not leave a cursor under the magic, or every later poll fails the offset
/// check even after the writer repairs the segment.
#[test]
fn readonly_open_on_short_highest_segment_polls_after_repair() {
    let (dir, wal) = file_wal();
    drop(wal);
    let short = dir.path().join("00000002.log");
    std::fs::write(&short, &MAGIC[..3]).unwrap();

    let mut follower = Wal::open_readonly(
        Arc::new(NativeVfs::new(dir.path())),
        "",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    )
    .unwrap();
    let cursor = follower.inner.follow_cursor.unwrap();
    assert_eq!(cursor.seg_id, 2);
    assert_eq!(cursor.offset, MAGIC.len() as u64);
    assert!(matches!(follower.poll_follow(0).unwrap(), WalCatchUp::Idle));

    let mut writer = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
    assert_eq!(writer.inner.seg_id, 2);
    writer
        .append_commit(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    writer.sync().unwrap();
    let _ = assert_repaired_segment_delivers(&mut follower, 1);
}

/// A read-only open over a WAL whose *sole* segment is shorter than its
/// magic fails: with no verified predecessor the short header cannot be a
/// fresh rotate's, so it is reported as truncation, not tolerated as
/// frameless.
#[test]
fn readonly_open_rejects_a_short_sole_segment() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("00000001.log"), &MAGIC[..3]).unwrap();
    match Wal::open_readonly(
        Arc::new(NativeVfs::new(dir.path())),
        "",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    ) {
        Err(err) => assert!(
            err.to_string().contains("truncated WAL magic"),
            "unexpected error: {err}"
        ),
        Ok(_) => panic!("a short sole segment must fail a read-only open"),
    }
}

/// A highest segment appearing after a clean read-only open, whose short
/// header is not a torn magic prefix, fails the follower's poll exactly as
/// it would fail the open: one classification, and corruption is never
/// frameless.
#[test]
fn poll_follow_rejects_a_mismatching_short_highest_segment() {
    let (dir, writer) = file_wal();
    drop(writer);
    let mut follower = Wal::open_readonly(
        Arc::new(NativeVfs::new(dir.path())),
        "",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    )
    .unwrap();
    std::fs::write(dir.path().join("00000002.log"), b"MZ").unwrap();
    let err = follower.poll_follow(0).unwrap_err();
    assert!(
        err.to_string().contains("truncated WAL magic"),
        "unexpected error: {err}"
    );
}
