//! Temporal arithmetic tests: date and zoned-datetime plus/minus duration,
//! scaling and the civil-day pair, beside the functions they cover (the
//! cross-module temporal behavior stays in `tests.rs`, the
//! `duration.between` family in `tests_between.rs`, and the out-of-range
//! sweep in `tests_ranges.rs`). Split from the inline `mod tests` in
//! `arith.rs`.

use std::collections::BTreeMap;

use super::*;
use crate::temporal::{construct_date, construct_duration, parse_iso};
use crate::Value;

/// A `construct_duration` argument map from `(field, value)` pairs — the one
/// spelling of the integer-field fixtures these tests share.
fn dur_map(fields: &[(&str, i64)]) -> Value {
    Value::Map(
        fields
            .iter()
            .map(|(key, value)| ((*key).into(), Value::Int(*value)))
            .collect::<BTreeMap<_, _>>()
            .into(),
    )
}

#[test]
fn date_plus_fractional_duration() {
    let date = construct_date(Some(&Value::Map(
        [
            ("year".into(), Value::Int(1984)),
            ("month".into(), Value::Int(10)),
            ("day".into(), Value::Int(11)),
        ]
        .into_iter()
        .collect::<BTreeMap<_, _>>()
        .into(),
    )))
    .unwrap();
    let dur = construct_duration(Some(&Value::Map(
        [
            ("years".into(), Value::Float(12.5)),
            ("months".into(), Value::Float(5.5)),
            ("days".into(), Value::Float(14.5)),
            ("hours".into(), Value::Float(16.5)),
            ("minutes".into(), Value::Float(12.5)),
            ("seconds".into(), Value::Float(70.5)),
            ("nanoseconds".into(), Value::Int(3)),
        ]
        .into_iter()
        .collect::<BTreeMap<_, _>>()
        .into(),
    )))
    .unwrap();
    assert_eq!(
        add_duration(&date, &dur).unwrap().iso_string(),
        "1997-10-11"
    );
    assert_eq!(
        sub_duration(&date, &dur).unwrap().iso_string(),
        "1971-10-12"
    );
}

#[test]
fn date_plus_duration_months_and_neg_days() {
    let d = construct_duration(Some(&dur_map(&[
        ("months", 1),
        ("days", -14),
        ("hours", 16),
        ("minutes", -12),
        ("seconds", 70),
    ])))
    .unwrap();
    let date = construct_date(Some(&Value::Map(
        [
            ("year".into(), Value::Int(1984)),
            ("month".into(), Value::Int(10)),
            ("day".into(), Value::Int(11)),
        ]
        .into_iter()
        .collect::<BTreeMap<_, _>>()
        .into(),
    )))
    .unwrap();
    let sum = add_duration(&date, &d).unwrap();
    let diff = sub_duration(&date, &d).unwrap();
    assert_eq!(sum.iso_string(), "1984-10-28", "sum {sum:?}");
    assert_eq!(diff.iso_string(), "1984-09-25", "diff {diff:?}");
}

#[test]
fn scale_duration_half() {
    let d = construct_duration(Some(&dur_map(&[
        ("years", 12),
        ("months", 5),
        ("days", 14),
        ("hours", 16),
        ("minutes", 12),
        ("seconds", 70),
        ("nanoseconds", 1),
    ])))
    .unwrap();
    let half = scale_duration(&d, 0.5).unwrap();
    assert_eq!(half.iso_string(), "P6Y2M22DT13H21M8S");
}

/// A scaled duration whose seconds field leaves the `i64` range is
/// Neo4j's interval-field overflow (22N28), not a silently larger
/// duration: `duration({seconds: i64::MAX}) * 2.0` stays inside the
/// `i128` nanosecond field but doubles an unrepresentable seconds field.
#[test]
fn scaling_past_the_i64_seconds_field_is_an_error() {
    let max = construct_duration(Some(&dur_map(&[("seconds", i64::MAX)]))).unwrap();
    // The unscaled and identity-scaled forms are representable.
    assert!(scale_duration(&max, 1.0).is_ok());
    assert_eq!(
        scale_duration(&max, 2.0),
        Err(Error::ty("temporal value out of range"))
    );
    // The same bound applies to duration + duration.
    assert_eq!(
        add_duration(&max, &max),
        Err(Error::ty("temporal value out of range"))
    );
}

/// A duration whose month field fits `i64` but whose average length in
/// seconds does not is an overflow (Neo4j's second bound) at every producer:
/// the map constructor, the ISO parser and scaling all reject the same
/// value. Verified against Neo4j 5 (`duration({months: 4000000000000})` →
/// "Invalid value for duration, will cause overflow"; `duration('P4000000000000M')`
/// and `duration({months: 4000000000000}) * 1.0` fail identically).
#[test]
fn the_average_length_bound_applies_to_every_producer() {
    // 4e12 months fits `i64` but is ~1.05e19 average seconds.
    let months = 4_000_000_000_000i64;
    assert_eq!(
        construct_duration(Some(&dur_map(&[("months", months)]))),
        Err(Error::ty("temporal value out of range"))
    );
    assert_eq!(
        parse_iso("duration", "P4000000000000M"),
        Err(Error::ty("temporal value out of range"))
    );
    let value = Temporal::Duration {
        months,
        days: 0,
        nanos: 0,
    };
    assert_eq!(
        scale_duration(&value, 1.0),
        Err(Error::ty("temporal value out of range"))
    );
    assert_eq!(
        add_duration(&value, &value),
        Err(Error::ty("temporal value out of range"))
    );
}

/// ADR-0325: the one civil-day count, from the proleptic Gregorian epoch
/// origin — civil-date arithmetic and the Bolt Date struct both read it.
#[test]
fn civil_epoch_days_counts_from_the_epoch() {
    assert_eq!(civil_epoch_days(1970, 1, 1), 0);
    assert_eq!(civil_epoch_days(2024, 1, 2), 19724);
    assert_eq!(civil_epoch_days(1969, 12, 31), -1);
}

/// The inverse holds over leap-day edges and both eras: every round trip
/// returns the input triple, including the Julian-era dates the proleptic
/// calendar spans.
#[test]
fn civil_from_days_inverts_civil_epoch_days() {
    for &(y, m, d) in &[
        (1970i64, 1u32, 1u32),
        (2024, 1, 2),
        (1969, 12, 31),
        (2000, 2, 29),
        (1900, 2, 28),
        (2100, 3, 1),
        (1, 1, 1),
        (-1, 12, 31),
    ] {
        let days = civil_epoch_days(y, m, d);
        assert_eq!(civil_from_days(days), (y, m, d));
    }
    assert_eq!(civil_from_days(0), (1970, 1, 1));
}

/// Negating a duration at the inclusive bound can step one second past it
/// (`duration_checked` floors a negative nanosecond remainder), so the
/// negation goes through the same assembly seam and reports the
/// interval-field overflow instead of building an out-of-bound value.
#[test]
fn negating_a_bound_edge_duration_is_the_interval_field_overflow() {
    let edge_nanos = field::MAX_DURATION_SECONDS * 1_000_000_000 + 1;
    // The positive value is inside the inclusive bound ...
    assert!(Temporal::duration_checked(0, 0, edge_nanos).is_ok());
    let edge = Temporal::Duration {
        months: 0,
        days: 0,
        nanos: edge_nanos,
    };
    // ... while its negation is one second past it.
    assert!(negate_duration(&edge).is_err());
    // A representable negation stays accepted.
    let small = Temporal::Duration {
        months: 0,
        days: 0,
        nanos: 1_000_000_000,
    };
    assert!(negate_duration(&small).is_ok());
}

/// A time has no date, so a duration's calendar components are dropped on
/// the clock-only kinds — the mirror of [`add_to_date`]'s sub-day
/// truncation: only the sub-day tail shifts the time of day, wrapping
/// within the day (the reference engine's `time`/`localtime` arithmetic
/// answers the same).
#[test]
fn clock_only_duration_addition_drops_the_calendar_components() {
    let dur = construct_duration(Some(&dur_map(&[
        ("years", 12),
        ("months", 5),
        ("days", 14),
        ("hours", 16),
        ("minutes", 12),
        ("seconds", 70),
        ("nanoseconds", 2),
    ])))
    .unwrap();
    let lt = parse_iso("localtime", "12:31:14.000000001").unwrap();
    assert_eq!(
        add_duration(&lt, &dur).unwrap().iso_string(),
        "04:44:24.000000003"
    );
    let t = parse_iso("time", "12:31:14.000000001+01:00").unwrap();
    assert_eq!(
        add_duration(&t, &dur).unwrap().iso_string(),
        "04:44:24.000000003+01:00"
    );
}

/// The `datetime + duration` answer these zoned tests pin, spelled once,
/// at the full-precision rendering every string surface carries.
fn zoned_sum(dt: &str, dur: &str) -> crate::Result<String> {
    let dt = parse_iso("datetime", dt)?;
    let dur = parse_iso("duration", dur)?;
    add_duration(&dt, &dur).map(|t| t.full_seconds_string())
}

/// The `datetime - duration` answer — [`zoned_sum`]'s subtract twin.
fn zoned_diff(dt: &str, dur: &str) -> crate::Result<String> {
    let dt = parse_iso("datetime", dt)?;
    let dur = parse_iso("duration", dur)?;
    sub_duration(&dt, &dur).map(|t| t.full_seconds_string())
}

/// A duration's calendar components move a zoned datetime's wall clock
/// civilly, and the offset re-resolves in the value's zone: one day across
/// the 2024-03-31 Stockholm spring-forward keeps the 12:00 wall time and
/// takes the +02:00 offset the zone has on the new day — not the +01:00
/// the value carried in with.
#[test]
fn zoned_datetime_plus_a_day_across_dst_re_resolves_the_offset() {
    assert_eq!(
        zoned_sum("2024-03-30T12:00[Europe/Stockholm]", "P1D").unwrap(),
        "2024-03-31T12:00:00+02:00[Europe/Stockholm]"
    );
    // A day nowhere near a transition moves nothing: same wall time, same
    // offset — the engines agree there.
    assert_eq!(
        zoned_sum("2024-03-10T12:00[Europe/Stockholm]", "P1D").unwrap(),
        "2024-03-11T12:00:00+01:00[Europe/Stockholm]"
    );
}

/// A duration's sub-day component moves the UTC instant, so the wall time
/// follows the offset change: `PT24H` across the spring-forward keeps the
/// instant (13:00 at the new offset) and across the fall-back keeps it
/// (11:00 at the new offset) — never the same wall time at the old offset.
#[test]
fn zoned_datetime_plus_sub_day_duration_moves_the_instant() {
    assert_eq!(
        zoned_sum("2024-03-30T12:00[Europe/Stockholm]", "PT24H").unwrap(),
        "2024-03-31T13:00:00+02:00[Europe/Stockholm]"
    );
    assert_eq!(
        zoned_sum("2024-10-26T12:00[Europe/Stockholm]", "PT24H").unwrap(),
        "2024-10-27T11:00:00+01:00[Europe/Stockholm]"
    );
}

/// A sub-day shift that lands the instant just past a spring-forward
/// transition resolves at the offset the zone has there: 01:30+01:00 plus
/// thirty minutes is the 01:00Z instant, which Stockholm reads as
/// 03:00+02:00 — the wall clock never passes through the nonexistent
/// 02:00.
#[test]
fn zoned_datetime_plus_sub_day_duration_into_a_gap_resolves_at_the_instant() {
    assert_eq!(
        zoned_sum("2024-03-31T01:30[Europe/Stockholm]", "PT30M").unwrap(),
        "2024-03-31T03:00:00+02:00[Europe/Stockholm]"
    );
}

/// Subtraction takes the same path with negated components: a day back
/// across the spring-forward keeps the wall time and re-resolves to the
/// offset the zone has on the earlier day.
#[test]
fn zoned_datetime_minus_a_day_across_dst_re_resolves_the_offset() {
    assert_eq!(
        zoned_diff("2024-03-31T12:00[Europe/Stockholm]", "P1D").unwrap(),
        "2024-03-30T12:00:00+01:00[Europe/Stockholm]"
    );
}

/// An offset-only spelling carries no zone calendar, so every duration
/// component moves the wall clock at the constant offset — the engines
/// agree on a fixed-offset value crossing a DST change.
#[test]
fn offset_only_datetime_plus_duration_keeps_the_offset() {
    assert_eq!(
        zoned_sum("2024-03-30T12:00+01:00", "P1D").unwrap(),
        "2024-03-31T12:00:00+01:00"
    );
}

/// A sub-day shift inside a DST fall-back overlap moves the instant, so
/// each occurrence of the ambiguous wall clock advances to its own next
/// wall clock — the two spellings of 02:30 on 2024-10-27 land one hour
/// apart, exactly as their instants are.
#[test]
fn zoned_datetime_plus_sub_day_duration_in_an_overlap_keeps_the_instant() {
    assert_eq!(
        zoned_sum("2024-10-27T02:30+02:00[Europe/Stockholm]", "PT1H").unwrap(),
        "2024-10-27T02:30:00+01:00[Europe/Stockholm]"
    );
    assert_eq!(
        zoned_sum("2024-10-27T02:30+01:00[Europe/Stockholm]", "PT1H").unwrap(),
        "2024-10-27T03:30:00+01:00[Europe/Stockholm]"
    );
}

/// The calendar components apply as two steps — months, then days — and
/// each step re-resolves the offset at the zone's reading of its own wall
/// clock, the order the reference engine applies them in: a two-month
/// shift that lands in the 2024-03-31 gap shifts the clock forward to
/// 03:30 before the day shift runs, so `P2M1D` from 2024-01-31T02:30
/// reaches 04-01T03:30 — not the 02:30 a combined month-and-day shift
/// would land on.
#[test]
fn zoned_datetime_months_and_days_are_separate_civil_steps() {
    assert_eq!(
        zoned_sum("2024-01-31T02:30[Europe/Stockholm]", "P2M1D").unwrap(),
        "2024-04-01T03:30:00+02:00[Europe/Stockholm]"
    );
}

/// A calendar step that lands in a DST fall-back overlap keeps the value's
/// own offset while it stays valid — the reference engine's preferred
/// offset — so a month back from the +01:00 winter side into the
/// 2024-10-27 overlap stays at +01:00 (the overlap's later occurrence),
/// not the earliest +02:00 one.
#[test]
fn zoned_datetime_calendar_step_into_an_overlap_prefers_the_current_offset() {
    assert_eq!(
        zoned_diff("2024-11-27T02:30+01:00[Europe/Stockholm]", "P1M").unwrap(),
        "2024-10-27T02:30:00+01:00[Europe/Stockholm]"
    );
}
