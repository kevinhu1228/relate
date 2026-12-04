//! REL8-2699: `reduce(s = [], x IN xs | s + [x])` extends the accumulator in
//! place; the fold used to copy the whole list on every element.

use crate::common::connection;

use relate::Value;
use std::time::Instant;

fn timed_append(n: usize) -> (std::time::Duration, usize) {
    let mut c = connection();
    let q = format!("RETURN reduce(s = [], i IN range(1, {n}) | s + ['x']) AS r");
    let t = Instant::now();
    let r = c.query(&q).unwrap();
    let elapsed = t.elapsed();
    let Value::List(items) = &r.rows[0][0] else {
        panic!("expected a list, got {:?}", r.rows[0][0]);
    };
    (elapsed, items.len())
}

#[test]
fn list_append_in_reduce_is_linear_in_the_element_count() {
    // Warm up, then compare 4x the work: linear is ~4x, the copying fold ~16x.
    timed_append(2_000);
    let (small, small_len) = timed_append(20_000);
    let (large, large_len) = timed_append(80_000);
    assert_eq!((small_len, large_len), (20_000, 80_000));
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(
        ratio < 9.0,
        "4x the elements took {ratio:.1}x the time ({small:?} -> {large:?}): quadratic copy"
    );
}

#[test]
fn list_append_keeps_the_accumulator_value_semantics() {
    let mut c = connection();
    let r = c
        .query(
            "WITH [1] AS base \
             RETURN reduce(s = base, i IN [2, 3] | s + [i]) AS r, base AS b",
        )
        .unwrap();
    let ints = |v: &Value| match v {
        Value::List(xs) => xs
            .iter()
            .map(|x| match x {
                Value::Int(i) => *i,
                o => panic!("{o:?}"),
            })
            .collect::<Vec<_>>(),
        o => panic!("{o:?}"),
    };
    assert_eq!(ints(&r.rows[0][0]), vec![1, 2, 3]);
    assert_eq!(
        ints(&r.rows[0][1]),
        vec![1],
        "the shared source is untouched"
    );
}
