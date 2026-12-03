//! The avg() behaviours' tests: the reference engine's incremental
//! average and its non-finite slow route, the exact-when-exact integer
//! arm, and the morsel merge's mean policy — split from
//! `aggregate_tests` so the avg behaviours have one file (stellar
//! round 3).

use super::aggregate_tests::run;
use super::test_support::{agg_fn, group_with_vals};
use crate::eval::SumAcc;
use relate_core::Value;

/// The one avg() answer assertion: destructure the answer as a float
/// (panicking on anything else) and compare NaN-tolerantly — equal bits,
/// or NaN equal to NaN. (The row number, not the operands' debug form,
/// names the failing row — keep debug-formatted `Value`s out of
/// assertion messages.)
fn assert_value(row: usize, value: Value, expected: f64) {
    let Value::Float(actual) = value else {
        panic!("row {row}: avg did not answer a float");
    };
    assert!(
        actual == expected || (actual.is_nan() && expected.is_nan()),
        "row {row}: avg = {actual}, expected {expected}"
    );
}

/// The one group-fold assertion the tables share: fold table `row`'s
/// operand values as a group, assert through [`assert_value`].
fn assert_avg(row: usize, values: &[Value], expected: f64) {
    assert_value(row, run(&group_with_vals(values), &agg_fn("avg")), expected);
}

/// The floats of a table row as operand values.
fn float_values(values: &[f64]) -> Vec<Value> {
    values.iter().map(|v| Value::Float(*v)).collect()
}

/// The integers of a table row as operand values.
fn int_values(values: &[i64]) -> Vec<Value> {
    values.iter().map(|v| Value::Int(*v)).collect()
}

/// The mean's accumulator over a run of floats — each half of a split
/// sample builds one, through the canonical operand values.
fn running_mean(values: &[f64]) -> SumAcc {
    let mut acc = SumAcc::new();
    for value in float_values(values) {
        acc.offer(&value, "avg").unwrap();
    }
    acc
}

/// The avg() of `values` folded as two partial accumulators split at
/// `split` and merged — the morsel merge's path over the sample,
/// answering through [`assert_value`] like the group folds.
fn merged_avg(values: &[f64], split: usize) -> Value {
    let mut acc = running_mean(&values[..split]);
    acc.merge(running_mean(&values[split..]), "avg").unwrap();
    acc.finish_avg().unwrap()
}

/// avg() is a running mean, not a divided sum: an overflowing `f64` sum
/// would turn two max-double values into infinity, and a wrapped i64 sum
/// would turn the large-integer cases negative (the pinned large-float
/// and over-long-range integer averages). The mean is the reference
/// engine's own incremental average (`incremental_average`), its
/// non-finite slow route included — the last float row keeps the
/// overflow the slow route also keeps.
#[test]
fn avg_does_not_overflow_through_an_accumulated_sum() {
    const DBL_MAX: f64 = f64::MAX;
    const MAX: i64 = i64::MAX;
    const MIN: i64 = i64::MIN;
    // The last float row is a finite pair whose difference overflows:
    // the overflow is kept (`[1e308, 1e308, -1e308]` is -Infinity, not
    // the finite 3.33e307 the algebra suggests and not the divided
    // sum's +Infinity — the mean stands when both it and the sum are
    // non-finite).
    let cases: [(&[Value], f64); 10] = [
        (&[Value::Float(DBL_MAX), Value::Float(DBL_MAX)], DBL_MAX),
        (&[Value::Float(-DBL_MAX), Value::Float(-DBL_MAX)], -DBL_MAX),
        (&[Value::Float(DBL_MAX), Value::Float(-DBL_MAX)], 0.0),
        (
            &[Value::Float(DBL_MAX), Value::Float(1.0)],
            8.988465674311579e307,
        ),
        (
            &[
                Value::Float(1e308),
                Value::Float(1e308),
                Value::Float(-1e308),
            ],
            f64::NEG_INFINITY,
        ),
        (&[Value::Int(MAX), Value::Int(MAX)], 9.223372036854776e18),
        (
            &[Value::Int(MAX), Value::Int(MAX), Value::Int(MAX)],
            9.223372036854776e18,
        ),
        (&[Value::Int(MAX), Value::Int(1)], 4.611686018427388e18),
        (&[Value::Int(MIN), Value::Int(MIN)], -9.223372036854776e18),
        (&[Value::Int(MIN), Value::Int(-1)], -4.611686018427388e18),
    ];
    for (row, (values, expected)) in cases.iter().enumerate() {
        assert_avg(row, values, *expected);
    }
}

/// Inputs that are already infinite or NaN answer the slow route
/// directly: a finite value joining an infinite mean leaves it, and
/// opposite infinities make NaN — the values the pinned corpus carries
/// for these shapes (the divided sum agrees, so both ladders pin the
/// same values).
#[test]
fn avg_over_infinite_and_nan_inputs_follows_the_slow_route() {
    for (row, (values, expected)) in [
        (&[f64::NEG_INFINITY, 1.0][..], f64::NEG_INFINITY),
        (&[f64::INFINITY, 1.0][..], f64::INFINITY),
        (&[f64::INFINITY, f64::NEG_INFINITY][..], f64::NAN),
        (&[f64::NAN][..], f64::NAN),
    ]
    .iter()
    .enumerate()
    {
        assert_avg(row, &float_values(values), *expected);
    }
}

/// avg() of floats is the reference engine's incremental average, not a
/// divided sum: the two differ in the last ulp on ordinary lists, so the
/// parity pins are the recurrence's bit-exact answers (`[0.1, 0.2, 0.3]`
/// is 0.2; the divided sum answers 0.20000000000000004). A null operand
/// skips without entering the count.
#[test]
fn avg_of_floats_is_the_incremental_average_not_a_divided_sum() {
    let floats: [(&[f64], f64); 6] = [
        (&[0.1, 0.2, 0.3], 0.2),
        (&[0.1, 0.3], 0.2),
        (&[1.1, 2.2, 3.3], 2.2),
        (&[0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1], 0.1),
        (&[1e16, 1.0, 1.0], 3333333333333334.0),
        (&[1.0, 2.5], 1.75),
    ];
    for (row, (values, expected)) in floats.iter().enumerate() {
        assert_avg(row, &float_values(values), *expected);
    }
    // A null operand skips: the mean runs over the two floats only.
    assert_avg(
        floats.len(),
        &[Value::Float(0.1), Value::Null, Value::Float(0.3)],
        0.2,
    );
}

/// An all-integer sample stays on the exact divided integer sum —
/// integer averages are exact-when-exact, unchanged by the float
/// recurrence.
#[test]
fn avg_of_integers_stays_on_the_exact_divided_sum() {
    // The last row is a sample where the incremental recurrence would
    // answer 452748152820379.6: the exact arm's divided sum is the
    // answer, so this row detects which arm an all-integer sample
    // takes.
    for (row, (values, expected)) in [
        (&[1, 2, 4][..], 7.0 / 3.0),
        (&[2, 4][..], 3.0),
        (
            &[-338218467692688, 731165712624012, 965297213529815][..],
            452748152820379.7,
        ),
    ]
    .iter()
    .enumerate()
    {
        assert_avg(row, &int_values(values), *expected);
    }
}

/// A mixed INTEGER/FLOAT list follows the float recurrence, int-first
/// or float-first.
#[test]
fn avg_of_mixed_lists_follows_the_float_recurrence() {
    for (row, (values, expected)) in [
        (&[Value::Int(1), Value::Int(2), Value::Float(3.3)][..], 2.1),
        (&[Value::Float(3.3), Value::Int(2), Value::Int(1)][..], 2.1),
        (&[Value::Int(1), Value::Float(2.5)][..], 1.75),
        (&[Value::Float(2.5), Value::Int(1)][..], 1.75),
    ]
    .iter()
    .enumerate()
    {
        assert_avg(row, values, *expected);
    }
}

/// The zero-row group answers null (the all-null sample's null is
/// `avg_min_max_skip_nulls_and_all_null_is_null`'s pin, in
/// `aggregate_tests`).
#[test]
fn avg_of_the_zero_row_group_is_null() {
    assert_eq!(run(&[], &agg_fn("avg")), Value::Null);
}

/// The morsel merge's one mean policy: two partial accumulators over a
/// split sample answer what the same values in order answer — the
/// single-division shift on ordinary floats, and the overflow kept when
/// huge-opposite partial means' difference overflows, as the sequential
/// recurrence keeps it. The opposite-max-double pair answers through
/// the same divergence the sequential fold takes (a -Infinity mean
/// deferring to the divided sum's 0.0).
#[test]
fn merged_partial_means_answer_the_sequential_recurrence() {
    for (row, (values, split, expected)) in [
        (&[2.5, 2.5, 7.5][..], 2, 4.166666666666667),
        (&[2.5, 2.5, 7.5][..], 1, 4.166666666666667),
        (&[0.1, 0.2, 0.3][..], 1, 0.2),
        (&[0.1, 0.2, 0.3][..], 2, 0.2),
        (&[1e308, 1e308, -1e308][..], 2, f64::NEG_INFINITY),
        (&[f64::MAX, -f64::MAX][..], 1, 0.0),
        (&[f64::INFINITY, 1.0][..], 1, f64::INFINITY),
        (&[f64::INFINITY, f64::NEG_INFINITY][..], 1, f64::NAN),
    ]
    .iter()
    .enumerate()
    {
        assert_value(row, merged_avg(values, *split), *expected);
    }
}
