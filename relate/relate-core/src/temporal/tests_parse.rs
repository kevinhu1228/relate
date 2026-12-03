//! The temporal literal-grammar tests: the ISO spellings each constructor
//! accepts and rejects — year-month and compact forms, offsets and zones
//! on the local kinds, the comma separator, the padded date fast path,
//! the space separator, and the leap second (the pattern grammar's tests
//! live in `tests_pattern.rs`, the accessors' in the sibling files).

use super::*;

#[test]
fn parse_iso_year_month_and_compact_time_offset() {
    assert_eq!(
        parse_iso("date", "2015-07").unwrap().iso_string(),
        "2015-07-01"
    );
    assert_eq!(
        parse_iso("time", "2140-00:00").unwrap().iso_string(),
        "21:40Z"
    );
    // A year outside 0000..=9999 needs its sign, and a zoned datetime must
    // keep it through the local-part parse (a five-digit year is still
    // inside chrono's range).
    assert_eq!(
        parse_iso("datetime", "+10000-01-01T00:00Z")
            .unwrap()
            .iso_string(),
        "+10000-01-01T00:00Z"
    );
}

/// REL8-2571: a year-month-only datetime body is year and month, not a
/// year with the month read as its offset — `datetime('2024-02')` was
/// `2024-01-01T00:00-02:00` (the `-02` consumed as a zone offset, the
/// month defaulted to January); live Neo4j 2026.11.0 reads
/// `2024-02-01T00:00Z` (and `localdatetime('2024-02')` →
/// `2024-02-01T00:00`). The agreeing shapes the card records keep
/// agreeing, and an offset after a time component — either sign, and the
/// hour-only spelling — still splits for the zoned kind and reads as its
/// zone; for the local kind the split's answer is a rejection, never a
/// silent drop of the zone (REL8-2577, pinned by the dedicated test
/// below). The compact-time offset split is the `time` kind's own and
/// stays.
#[test]
fn a_year_month_datetime_body_is_year_and_month_not_an_offset() {
    assert_eq!(
        parse_iso("datetime", "2024-02").unwrap().iso_string(),
        "2024-02-01T00:00Z"
    );
    assert_eq!(
        parse_iso("localdatetime", "2024-02").unwrap().iso_string(),
        "2024-02-01T00:00"
    );
    // The agreeing contrasts the card records.
    assert_eq!(
        parse_iso("date", "2024-02").unwrap().iso_string(),
        "2024-02-01"
    );
    assert_eq!(
        parse_iso("datetime", "2024-02-01").unwrap().iso_string(),
        "2024-02-01T00:00Z"
    );
    // A real offset follows a time component: positive and negative
    // colon forms, and the hour-only spelling.
    assert_eq!(
        parse_iso("datetime", "2024-02-01T00:00+02:00")
            .unwrap()
            .iso_string(),
        "2024-02-01T00:00+02:00"
    );
    assert_eq!(
        parse_iso("datetime", "2024-02-01T00:00:30-05:30")
            .unwrap()
            .iso_string(),
        "2024-02-01T00:00:30-05:30"
    );
    assert_eq!(
        parse_iso("datetime", "2024-02-01T00:00-02")
            .unwrap()
            .iso_string(),
        "2024-02-01T00:00-02:00"
    );
    // The compact-time offset is the `time` kind's rule and stays: a
    // digits-only body before the dash is a time, its tail the offset —
    // the dash spelling keeps its negative offset.
    assert_eq!(
        parse_iso("time", "2140-02").unwrap().iso_string(),
        "21:40-02:00"
    );
}

/// REL8-2577: a `localdatetime` literal that carries an offset or a zone
/// is a parse error, never the wall clock with the zone silently dropped
/// (the reference engine refuses the text). The offset-free forms keep
/// parsing, and the zoned kinds keep the offsets the local kind refuses.
#[test]
fn a_localdatetime_literal_with_an_offset_or_zone_is_a_parse_error() {
    for text in [
        "2024-02-29T10:15+02:00",
        "2024-02-29T10:15-02:00",
        "2024-02-29T10:15-02",
        "2024-02-29T10:15Z",
        "2024-02-29T10:15+01:00[Europe/Stockholm]",
        "2024-02-29T10:15[Europe/Stockholm]",
    ] {
        assert!(
            parse_iso("localdatetime", text).is_err(),
            "localdatetime('{text}') must not parse"
        );
    }
    // The offset-free controls.
    assert!(parse_iso("localdatetime", "2024-02-29T10:15").is_ok());
    assert!(parse_iso("localdatetime", "2024-02-29").is_ok());
    // The zoned kinds keep the offset the local kind refuses.
    assert!(parse_iso("datetime", "2024-02-29T10:15+02:00").is_ok());
    assert!(parse_iso("datetime", "2024-02-29T10:15+01:00[Europe/Stockholm]").is_ok());
}

/// REL8-2577: a compact time's fraction tail is a pure digit run — a tail
/// carrying an offset marker is a parse error for the local kind, never
/// the offset folded into the nanoseconds (`101530.5-02` read as
/// `10:15:30.502`). The digit run under a fraction owes the same
/// fixed-width forms: a shorter run is a near-miss, not a form
/// (`12345.5` is not `12:34:05.5`, `10.5` is not `10:00:00.5`).
#[test]
fn a_compact_time_fraction_tail_cannot_carry_an_offset_marker() {
    assert!(parse_iso("localtime", "101530.5-02").is_err());
    // The comma spelling folds the same way before the grammar sees it
    // (the separator normalizes first).
    assert!(parse_iso("localtime", "120101,5-05:00").is_err());
    // A non-digit tail is junk, not a fraction.
    assert!(parse_iso("localtime", "101530.5x").is_err());
    // A dot with no digits after it is malformed — the same answer the
    // colon spelling already gives.
    assert!(parse_iso("localtime", "101530.").is_err());
    assert!(parse_iso("localtime", "10:15:30.").is_err());
    // A short digit run under a fraction is not a form.
    assert!(parse_iso("localtime", "12345.5").is_err());
    assert!(parse_iso("localtime", "10.5").is_err());
    // The pure fraction still parses, and the zoned kind keeps its
    // compact offset spelling — both separators.
    assert!(parse_iso("localtime", "101530.5").is_ok());
    assert!(parse_iso("time", "101530.5-02").is_ok());
    assert!(parse_iso("time", "120101,5-05:00").is_ok());
}

/// The compact digit-run spellings of a local time are the reference
/// engine's fixed-width forms — `H`/`HH` (hour), `HHMM` (hour and
/// minute), `HHMMSS` — and nothing else. An odd-length digit run names no
/// such form: `101` is not `10:01`, `123` and `12345` are not near-miss
/// reads, and the text is a parse error.
#[test]
fn an_odd_length_digit_run_is_not_a_compact_time_form() {
    assert!(parse_iso("localtime", "101").is_err());
    assert!(parse_iso("localtime", "123").is_err());
    assert!(parse_iso("localtime", "12345").is_err());
    // The fixed-width forms keep parsing.
    assert!(parse_iso("localtime", "1").is_ok());
    assert!(parse_iso("localtime", "10").is_ok());
    assert!(parse_iso("localtime", "1015").is_ok());
    assert!(parse_iso("localtime", "101530").is_ok());
}

/// The padded-ISO fast value is the general construction's value, and
/// only ever answers for the exact padded form of a real calendar date:
/// the padded calendar dates must mirror what `construct_named` builds, a
/// padded form that is not a calendar date must decline where the general
/// policy errors, and every other spelling must get `None`. The scan fast
/// path's correctness is this mirror.
#[test]
fn padded_iso_date_value_mirrors_the_general_construction() {
    // The exact ten-byte padded form of real calendar dates.
    let padded = [
        "1990-01-01",
        "1985-06-15",
        "0000-01-01",
        "9999-12-31",
        "2000-02-29",
    ];
    let general = |case: &str| construct_named("date", &[Value::String(case.into())]);
    for case in padded {
        assert_eq!(
            padded_iso_date_value(case),
            Some(general(case).expect("calendar date constructs")),
            "{case:?}"
        );
    }
    // A padded form that is not a calendar date: neither the fast path
    // nor the general policy builds a value (the year is inside chrono's
    // range, so the calendar is checked).
    let impossible_padded = ["1990-02-30", "2000-13-01", "1990-00-10"];
    for case in impossible_padded {
        assert!(padded_iso_date_value(case).is_none(), "{case:?}");
        assert!(general(case).is_err(), "{case:?} constructed");
    }
    // Every other spelling — compact, month-only, week and ordinal
    // dates, signed and trimmed variants, garbage — declines.
    let other_spellings = [
        "19900101",
        "1990-01",
        "1990",
        "1816-W01-1",
        "2016-366",
        "+1990-01-01",
        " 1990-01-01",
        "1990-01-01 ",
        "990-01-01",
        "19900-01-01",
        "1990-1-01",
        "1990-01-1",
        "not a date",
        "",
    ];
    for case in other_spellings {
        assert!(padded_iso_date_value(case).is_none(), "{case:?}");
    }
}

/// REL8-772: only `T` separates date from time. A space-separated text is
/// rejected for both datetime kinds (Neo4j rejects it); the `T` spelling
/// keeps parsing.
#[test]
fn a_space_separator_is_rejected_for_datetime_kinds() {
    for kind in ["datetime", "localdatetime"] {
        assert!(
            parse_iso(kind, "2024-01-02 03:04:05").is_err(),
            "{kind} accepted a space separator"
        );
        assert!(
            parse_iso(kind, "2024-01-02T03:04:05").is_ok(),
            "{kind} rejected the T separator"
        );
    }
}

/// REL8-2575: a leap second — second-of-minute 60 — is rejected in every
/// temporal literal spelling, never decoded into the invalid `:60` value
/// the engine kept and printed (`localtime('00:00:60')` answered
/// `00:00:60`). The reference engine's second-of-minute range is 0 - 59
/// and its message names it; chrono's decode models a leap second, which
/// the text funnels now refuse — the time-of-day funnel by rejecting, the
/// wall-clock decodes by classifying into one rejection arm. The `:59`
/// controls keep parsing, and 61 stays the funnel's own
/// unparseable-text rejection.
#[test]
fn second_of_minute_60_is_rejected_in_every_literal_spelling() {
    for (kind, text) in [
        ("localtime", "00:00:60"),
        ("time", "00:00:60"),
        ("localtime", "235960"),
        ("time", "235960.000000000"),
        ("localdatetime", "2024-02-29T23:59:60"),
        ("datetime", "2024-02-29T23:59:60"),
        ("datetime", "2024-02-29T23:59:60.5Z"),
        ("datetime", "2024-02-29T23:59:60+01:00[Europe/Stockholm]"),
        // A far-year civil body classifies the same way, so the component
        // message survives the local kind's whole-literal re-wording.
        ("localdatetime", "+999999999-12-31T23:59:60"),
        ("datetime", "+999999999-12-31T23:59:60+01:00"),
        // A week-date body reaches the fallback arm of the body parse,
        // not the chrono format ladder — the one leap-second channel
        // classifies it too.
        ("localdatetime", "2024-W09-7T23:59:60"),
        ("datetime", "2024-W09-7T23:59:60"),
    ] {
        let err = parse_iso(kind, text).unwrap_err();
        assert!(
            err.to_string()
                .contains("Invalid value for SecondOfMinute (valid values 0 - 59): 60"),
            "{kind}('{text}'): {err}"
        );
    }
    // 61 is not a modeled leap second: the funnel's own rejection.
    let err = parse_iso("localtime", "00:00:61").unwrap_err();
    assert!(err.to_string().contains("cannot parse time"), "{err}");
    // The in-range second-of-minute controls keep parsing on every kind.
    for (kind, text) in [
        ("localtime", "00:00:59"),
        ("time", "00:00:59"),
        ("localdatetime", "2024-02-29T23:59:59"),
        ("datetime", "2024-02-29T23:59:59.5Z"),
        ("localdatetime", "+999999999-12-31T23:59:59"),
    ] {
        assert!(parse_iso(kind, text).is_ok(), "{kind}('{text}') rejected");
    }
}
