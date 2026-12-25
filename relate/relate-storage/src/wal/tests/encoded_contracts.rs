//! The encoded commit record's accessors as callers see them: how many ops a
//! tally has measured, which buffers are trimmed to their length, and what
//! encode time a stamped record reports. Each test compares with an
//! independent reference (the ops that were added, the serialized length,
//! the clock around the call).

use super::*;
use relate_core::Value;
use std::time::Instant;

fn node(id: i64) -> RedoOp {
    RedoOp::CreateNode {
        id,
        labels: vec!["L".into()].into(),
        properties: Default::default(),
    }
}

fn prop_op(len: usize) -> RedoOp {
    RedoOp::SetNodeProp {
        id: 1,
        key: "k".into(),
        value: Value::String("x".repeat(len).into()),
    }
}

#[test]
fn a_tally_counts_the_ops_it_measured() {
    let mut tally = PayloadTally::default();
    assert_eq!(tally.ops_count(), 0);
    tally.add(&[node(1), node(2)]).unwrap();
    assert_eq!(tally.ops_count(), 2);
    tally.add(&[node(3), node(4), node(5)]).unwrap();
    assert_eq!(tally.ops_count(), 5, "the count is the sum of the batches");
    tally.add(&[]).unwrap();
    assert_eq!(tally.ops_count(), 5, "an empty batch measures nothing");
}

#[test]
fn a_record_between_a_kilobyte_and_the_trim_bound_is_trimmed_to_its_length() {
    for body in [2_000usize, 20_000, 60_000] {
        let ops = [prop_op(body)];
        let encoded = EncodedOps::encode_unmetered(&ops, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
        let record_len = serde_json::to_vec(&WalRecord {
            lsn: u64::MAX,
            commit_ts: u64::MAX,
            ops: ops.to_vec(),
        })
        .unwrap()
        .len() as u64;
        assert_eq!(
            encoded.reservation_bytes(),
            record_len,
            "a {body}-byte value: the reservation is the maximum-width record, no spare capacity"
        );
    }
}

#[test]
fn a_stamped_record_reports_the_time_its_encoding_took() {
    let ops: Vec<RedoOp> = (0..2_000).map(node).collect();
    let before = Instant::now();
    let encoded = EncodedOps::encode_unmetered(&ops, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    let outside_ns = before.elapsed().as_nanos() as u64;
    let reported = encoded.stamp(1, 1).encode_ns();
    assert!(
        reported > 1_000,
        "serializing 2000 ops takes microseconds, got {reported} ns"
    );
    assert!(
        reported <= outside_ns,
        "the encoder's own clock sits inside the caller's: {reported} > {outside_ns}"
    );
}
