//! Temporal truncation: the truncation-unit vocabulary, the date/time
//! truncation cascade, and the extras map's field overrides. Extracted from
//! `construct.rs` (ADR-0340).

use chrono::{
    Datelike, Duration as ChronoDur, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday,
};

use crate::{Error, Result, Value};

use super::construct::{
    date_from_parts, date_from_week, date_of, local_dt_of, map_int, map_int_alias,
    time_from_map_with_base, time_of, SubsecondGroups,
};
use super::field_rules::DAY_OF_WEEK_KEYS;
use super::zone::{offset_from_map, sub_offset, IanaAt, ResolvedZone};
use super::{
    nanos_to_time, now_utc_dt, range_err, time_to_nanos, ClockKind, Temporal, NANOS_PER_DAY,
    NANOS_PER_HOUR, NANOS_PER_MICRO, NANOS_PER_MILLI, NANOS_PER_MINUTE, NANOS_PER_SECOND,
};

/// The zone a truncation result keeps: an explicit `timezone` in the extras
/// map wins (resolved at `at`), otherwise the input value's own.
fn inherit_offset(value: &Temporal) -> ResolvedZone {
    match value {
        Temporal::DateTime { offset, zone, .. } => ResolvedZone {
            offset: *offset,
            zone: zone.clone(),
        },
        Temporal::Time { offset, .. } => ResolvedZone {
            offset: *offset,
            zone: None,
        },
        _ => ResolvedZone::utc(),
    }
}

/// Apply the extras map's date fields to a truncated date.
fn apply_date_extras(d: NaiveDate, m: &crate::value::ValueMap) -> Result<NaiveDate> {
    let mut out = d;
    if let Some(day) = map_int(m, "day")? {
        let day = u32::try_from(day).map_err(|_| Error::ty("invalid date"))?;
        out = date_from_parts(out.year(), out.month(), day)?;
    }
    if let Some(dow) = map_int_alias(m, DAY_OF_WEEK_KEYS)? {
        let current = i64::from(out.weekday().number_from_monday());
        let delta = dow.checked_sub(current).ok_or_else(range_err)?;
        let dur = ChronoDur::try_days(delta).ok_or_else(range_err)?;
        out = out.checked_add_signed(dur).ok_or_else(range_err)?;
    }
    Ok(out)
}

/// Which side of the date/time split a unit truncates on; `day` is on
/// both — the one granularity model, a column of the [`trunc_units!`]
/// declaration, so the vocabulary, the split and the per-unit facts (the
/// reference too-small message's display name, the rounding quantum)
/// are one table the per-kind check and the truncation cascade read.
#[derive(Debug, Clone, Copy)]
enum Granularity {
    /// Rounds a date field (a year or coarser).
    Date,
    /// Rounds the whole time-of-day to midnight — both sides take it.
    Day,
    /// Rounds a time-of-day field, carrying the display name the
    /// reference engine's too-small rejection spells for the unit
    /// (live's `Unit too small for truncation: <Unit>`: `Hours`,
    /// `Minutes`, `Seconds`, `Millis`, `Micros`) and the nanoseconds it
    /// rounds a time-of-day to.
    Time {
        display: &'static str,
        quantum: i128,
    },
}

/// Generates [`TruncUnit`], its [`TruncUnit::TABLE`] — every unit with
/// its one spelling — and [`TruncUnit::granularity`] from the one
/// variant list, so the vocabulary, the spelling table and the
/// granularity column cannot drift apart.
macro_rules! trunc_units {
    ($($variant:ident => $name:literal => $granularity:expr,)+) => {
        /// Truncation unit vocabulary, parsed once at the `truncate` entry so
        /// the date/time helpers match on a typed unit instead of
        /// re-classifying names.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum TruncUnit {
            $($variant,)+
        }

        impl TruncUnit {
            /// The canonical unit table: every unit with its spelling, in
            /// vocabulary order — generated from the variant list.
            const TABLE: &'static [(&'static str, TruncUnit)] =
                &[$(($name, TruncUnit::$variant),)+];

            /// The side of the date/time split this unit rounds — the
            /// declaration's granularity column, one statement per unit.
            fn granularity(self) -> Granularity {
                match self {
                    $(TruncUnit::$variant => $granularity,)+
                }
            }
        }
    };
}

// The reference engine's truncation vocabulary, spelled exactly: the names
// match case-sensitively (`weekYear`, never `weekyear` or `Year`), and there
// is no `nanosecond` unit — a nanosecond-precise value has nothing finer to
// drop. Each unit's granularity names the field it rounds, the
// time-granularity ones carrying their display name in the reference
// too-small rejection and the nanoseconds they round a time-of-day to.
trunc_units! {
    Millennium => "millennium" => Granularity::Date,
    Century => "century" => Granularity::Date,
    Decade => "decade" => Granularity::Date,
    Year => "year" => Granularity::Date,
    WeekYear => "weekYear" => Granularity::Date,
    Quarter => "quarter" => Granularity::Date,
    Month => "month" => Granularity::Date,
    Week => "week" => Granularity::Date,
    Day => "day" => Granularity::Day,
    Hour => "hour" => Granularity::Time {
        display: "Hours",
        quantum: NANOS_PER_HOUR,
    },
    Minute => "minute" => Granularity::Time {
        display: "Minutes",
        quantum: NANOS_PER_MINUTE,
    },
    Second => "second" => Granularity::Time {
        display: "Seconds",
        quantum: NANOS_PER_SECOND,
    },
    Millisecond => "millisecond" => Granularity::Time {
        display: "Millis",
        quantum: NANOS_PER_MILLI,
    },
    Microsecond => "microsecond" => Granularity::Time {
        display: "Micros",
        quantum: NANOS_PER_MICRO,
    },
}

impl TruncUnit {
    /// The unit [`TruncUnit::TABLE`] spells as `unit`, through the
    /// canonical keyed lookup. Any other name is the reference engine's
    /// execution failure (`50N00`, `Unsupported unit: <name>`), raised
    /// before the unit is checked against the temporal kind.
    fn parse(unit: &str) -> Result<TruncUnit> {
        super::lookup(TruncUnit::TABLE, unit).ok_or_else(|| {
            Error::execution(format!("UnsupportedTemporalUnit: Unsupported unit: {unit}"))
        })
    }

    /// The nanosecond length the unit rounds a time-of-day to — the
    /// time-granularity units' declared quantum, with the date side
    /// (`day` and every date-granularity unit) rounding to a whole day.
    fn time_quantum(self) -> i64 {
        let nanos = match self.granularity() {
            Granularity::Time { quantum, .. } => quantum,
            Granularity::Date | Granularity::Day => NANOS_PER_DAY,
        };
        // The nanosecond constants fit i64 by construction.
        i64::try_from(nanos).expect("the nanosecond quanta fit i64")
    }

    /// The conflicting-subsecond pre-merge this unit applies to a
    /// truncated base and the extras' groups: the merged groups — the
    /// base's digit group at this unit's granularity spliced in as the
    /// present coarser one, the extras' finer groups below it — together
    /// with the map keys the merge consumed, both facts from the one
    /// match. `None` when the extras name nothing finer than the unit,
    /// so the merge does not run: a coarser unit has already zeroed the
    /// whole subsecond part — a group at or above the unit replaces the
    /// whole part through the one construction policy instead. (A leap-second-encoded base — chrono's second-60
    /// fraction, which the reference engine never represents — has no
    /// in-range group at the unit, so the merge is the typed range
    /// rejection of the one bounds table, never a silently re-derived
    /// fraction.)
    fn merge_subsecond(
        self,
        tm: NaiveTime,
        extras: SubsecondGroups,
    ) -> Option<(SubsecondGroups, &'static [&'static str])> {
        // The base's digit group at the unit's granularity, derived from
        // the unit's own nanosecond quantum (the one unit→nanos mapping,
        // [`TruncUnit::time_quantum`]).
        let base_group = || i64::from(tm.nanosecond()) / self.time_quantum();
        match self {
            Self::Millisecond if extras.microsecond.is_some() || extras.nanosecond.is_some() => {
                Some((
                    SubsecondGroups {
                        millisecond: Some(base_group()),
                        microsecond: extras.microsecond,
                        nanosecond: extras.nanosecond,
                    },
                    &["microsecond", "nanosecond"],
                ))
            }
            Self::Microsecond if extras.nanosecond.is_some() => Some((
                SubsecondGroups {
                    // The reference engine passes the base's
                    // microsecond-of-second as the microsecond group and
                    // null for the millisecond one.
                    millisecond: None,
                    microsecond: Some(base_group()),
                    nanosecond: extras.nanosecond,
                },
                &["nanosecond"],
            )),
            _ => None,
        }
    }
}

/// `truncate(unit)` — the one-argument form truncates the current value of
/// `kind` (the transaction clock's reading, like an explicit `<kind>()`).
/// The form takes no fields map, so there is none to forward.
pub fn truncate_now(kind: ClockKind, unit: &str) -> Result<Temporal> {
    truncate(kind, unit, &super::clock::now_value(kind), None)
}

pub fn truncate(
    kind: ClockKind,
    unit: &str,
    value: &Temporal,
    map: Option<&Value>,
) -> Result<Temporal> {
    let extra = match map {
        Some(Value::Map(m)) => Some(m),
        Some(Value::Null) | None => None,
        _ => return Err(Error::ty("truncate map")),
    };
    // `Value::Map` shares its map behind an `Arc`; the helpers take the map.
    let extra = extra.map(|m| &**m);
    let unit = TruncUnit::parse(unit)?;
    check_unit(kind, unit, value)?;
    match kind {
        ClockKind::Date => {
            let d = date_of(value)?;
            let mut out = truncate_date(d, unit)?;
            if let Some(m) = extra {
                out = apply_date_extras(out, m)?;
            }
            Ok(Temporal::Date(out))
        }
        ClockKind::LocalDateTime => Ok(Temporal::LocalDateTime(truncate_to_local(
            value, unit, extra,
        )?)),
        ClockKind::DateTime => {
            let out = truncate_to_local(value, unit, extra)?;
            let resolved = resolve_offset(extra, value, IanaAt::Local(out))?;
            let utc = sub_offset(out, resolved.offset)?;
            Ok(Temporal::DateTime {
                utc,
                offset: resolved.offset,
                zone: resolved.zone,
            })
        }
        ClockKind::LocalTime => Ok(Temporal::LocalTime(truncated_time(value, unit, extra)?)),
        ClockKind::Time => {
            let tm = truncated_time(value, unit, extra)?;
            // A `time` truncate carries no instant of its own, so a
            // `timezone` in the extras map is resolved at the statement's
            // pinned UTC instant (`now_utc_dt`, the `now_*` family's
            // member) — and that instant is read as a UTC instant
            // (`IanaAt::Utc`), not as a UTC wall clock re-read in the zone.
            let resolved = resolve_offset(extra, value, IanaAt::Utc(now_utc_dt()))?;
            Ok(Temporal::Time {
                time: tm,
                offset: resolved.offset,
            })
        }
    }
}

/// Reject a unit the kind cannot truncate to, with the reference
/// engine's per-condition rejections (live Neo4j Enterprise, probed
/// 2026-12-04): a time-granularity unit on the date kind — and on a
/// date-only value under a datetime kind — is live's too-small
/// rejection (`22G05`, `Unit too small for truncation: <Unit>` and
/// `Cannot truncate <value> to date time with a time based unit.`); a
/// date-granularity unit other than `day` on a kind without a date
/// field is the too-large one (`22000`, `Unit is too large to be used
/// for truncation`). One exhaustive `match` over the kind and the
/// unit's declared [`Granularity`] decides both sides; the engine used
/// to apply the quantum anyway, and to raise one own-message type
/// error for all three shapes.
fn check_unit(kind: ClockKind, unit: TruncUnit, value: &Temporal) -> Result<()> {
    // The capability partition stated once on the value type: a date-only
    // value carries a date and no time of day.
    let date_only = value.has_date() && !value.has_time();
    match (kind, unit.granularity()) {
        // The too-small family: the unit rounds a time-of-day field,
        // which a date kind has none of — its display name in live's
        // message — and a date-only value has none of under a datetime
        // kind (live names the value and the kind it cannot be
        // truncated to).
        (ClockKind::Date, Granularity::Time { display, .. }) => Err(
            Error::truncation_unit_too_small(format!("Unit too small for truncation: {display}")),
        ),
        (ClockKind::DateTime, Granularity::Time { .. }) if date_only => {
            Err(cannot_truncate_date_only("date time", value))
        }
        (ClockKind::LocalDateTime, Granularity::Time { .. }) if date_only => {
            Err(cannot_truncate_date_only("local date time", value))
        }
        // The too-large family: the unit rounds a date field, which a
        // kind without one (`ClockKind::has_date`, the one capability
        // table) cannot take — `day` is on both sides and never lands
        // here.
        (kind, Granularity::Date) if !kind.has_date() => Err(Error::truncation_unit_too_large(
            "Unit is too large to be used for truncation",
        )),
        // Admitted: every unit on a datetime kind over a value that
        // carries a time of day, `day` and the date side on a
        // date-bearing kind, the time side on a time-of-day kind.
        _ => Ok(()),
    }
}

/// The reference engine's too-small rejection for a time-granularity unit
/// on a date-only value under a datetime kind (live's `Cannot truncate
/// 2024-05-06 to date time with a time based unit.`, the `localdatetime`
/// spelling `to local date time`): the value's ISO rendering beside the
/// kind the call cannot truncate it to, on the typed too-small condition
/// (GQLSTATUS `22G05`).
fn cannot_truncate_date_only(to: &'static str, value: &Temporal) -> Error {
    Error::truncation_unit_too_small(format!(
        "Cannot truncate {} to {to} with a time based unit.",
        value.iso_string()
    ))
}

/// Truncate a time-of-day value to `unit`, then apply the extras map's time
/// fields — the shared head of the `time` and `localtime` arms.
fn truncated_time(
    value: &Temporal,
    unit: TruncUnit,
    extra: Option<&crate::value::ValueMap>,
) -> Result<NaiveTime> {
    let tm = time_of(value).ok_or_else(|| Error::ty("truncate time"))?;
    let mut tm = truncate_time(tm, unit);
    if let Some(m) = extra {
        tm = apply_time_extras(tm, unit, m)?;
    }
    Ok(tm)
}

/// Truncate `value`'s local wall clock to `unit`, then apply the extras
/// map's date and time fields to the truncated result.
fn truncate_to_local(
    value: &Temporal,
    unit: TruncUnit,
    extra: Option<&crate::value::ValueMap>,
) -> Result<NaiveDateTime> {
    let dt = local_dt_of(value)?;
    let mut out = truncate_date(dt.date(), unit)?.and_time(truncate_time(dt.time(), unit));
    if let Some(m) = extra {
        // The date extras read only the map's date fields, which the
        // subsecond pre-merge never touches, so both halves read the one
        // incoming map.
        out = apply_date_extras(out.date(), m)?.and_time(apply_time_extras(out.time(), unit, m)?);
    }
    Ok(out)
}

/// The extras map's time fields over a truncated time: the below-unit
/// subsecond groups pre-merge into the truncated base first
/// ([`subsecond_merged`]), then the one field-application pass
/// ([`time_from_map_with_base`]) runs over the merged pair.
fn apply_time_extras(
    tm: NaiveTime,
    unit: TruncUnit,
    m: &crate::value::ValueMap,
) -> Result<NaiveTime> {
    let (tm, m) = subsecond_merged(tm, unit, m)?;
    time_from_map_with_base(tm, &m)
}

/// The truncated time with the extras' below-unit subsecond groups
/// pre-merged into it, and the map with those groups removed — a copy of
/// the incoming map (a truncation extras map is a handful of entries)
/// when the pair merges nothing. This is the reference engine's
/// conflicting-subsecond step: a truncation unit keeps the digit groups
/// at its own granularity, and the extras' finer groups refine below
/// them ([`TruncUnit::merge_subsecond`] states the two cases); a group
/// at or above the unit stays in the map, where the one-step subsecond
/// assignment replaces the whole part with it.
fn subsecond_merged(
    tm: NaiveTime,
    unit: TruncUnit,
    m: &crate::value::ValueMap,
) -> Result<(NaiveTime, crate::value::ValueMap)> {
    let Some((groups, merged_keys)) = unit.merge_subsecond(tm, SubsecondGroups::from_map(m)?)
    else {
        return Ok((tm, m.clone()));
    };
    let nanos = groups.sum_nanos()?;
    let merged = NaiveTime::from_hms_nano_opt(tm.hour(), tm.minute(), tm.second(), nanos)
        .expect("the merged subsecond groups stay inside a second");
    let mut filtered = m.clone();
    for key in merged_keys {
        filtered.remove(key);
    }
    Ok((merged, filtered))
}

/// The zone a truncation result keeps: an explicit `timezone` in the extras
/// map wins (resolved at `at`), otherwise the input value's own.
fn resolve_offset(
    extra: Option<&crate::value::ValueMap>,
    value: &Temporal,
    at: IanaAt,
) -> Result<ResolvedZone> {
    match extra.filter(|m| m.contains_key("timezone")) {
        Some(m) => offset_from_map(m, at),
        None => Ok(inherit_offset(value)),
    }
}

fn truncate_date(d: NaiveDate, unit: TruncUnit) -> Result<NaiveDate> {
    Ok(match unit {
        TruncUnit::Millennium => date_from_parts(d.year() / 1000 * 1000, 1, 1)?,
        TruncUnit::Century => date_from_parts(d.year() / 100 * 100, 1, 1)?,
        TruncUnit::Decade => date_from_parts(d.year() / 10 * 10, 1, 1)?,
        TruncUnit::Year => date_from_parts(d.year(), 1, 1)?,
        TruncUnit::WeekYear => {
            let iso = d.iso_week();
            date_from_week(iso.year(), 1, Weekday::Mon)?
        }
        TruncUnit::Quarter => {
            let q = (d.month() - 1) / 3 * 3 + 1;
            date_from_parts(d.year(), q, 1)?
        }
        TruncUnit::Month => date_from_parts(d.year(), d.month(), 1)?,
        TruncUnit::Week => {
            // `NaiveDate - TimeDelta` panics when the Monday of this week
            // falls before `NaiveDate::MIN`; use the checked operator.
            let back = i64::from(d.weekday().num_days_from_monday());
            d.checked_sub_signed(ChronoDur::days(back))
                .ok_or_else(range_err)?
        }
        // Day and every time-granularity unit leave the date untouched.
        _ => d,
    })
}

fn truncate_time(t: NaiveTime, unit: TruncUnit) -> NaiveTime {
    // A date-granularity unit zeroes the whole time part, i.e. rounds to a
    // day — the quantum the total table answers for those units.
    let q = unit.time_quantum();
    let frac = t.nanosecond();
    // chrono encodes a leap second as second 59 with a fraction >= 1e9, i.e.
    // past the end of the day on the nanosecond timeline, where the quantum
    // formula below would wrap it to midnight. Truncate the represented
    // second instead, dropping the leap marker for second-or-coarser units.
    if frac >= 1_000_000_000 {
        let secs = t.num_seconds_from_midnight();
        let (secs, frac) = if q >= 1_000_000_000 {
            let q_secs = (q / 1_000_000_000) as u32;
            (secs - secs % q_secs, 0)
        } else {
            let sub = frac - 1_000_000_000;
            (secs, 1_000_000_000 + (sub - sub.rem_euclid(q as u32)))
        };
        return NaiveTime::from_num_seconds_from_midnight_opt(secs, frac).unwrap_or(NaiveTime::MIN);
    }
    let n = time_to_nanos(t);
    nanos_to_time(n - n.rem_euclid(q))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{ref_date, ref_time};
    use super::*;
    use chrono::{NaiveDate, NaiveTime};

    /// A unit's granularity is per kind: a date cannot round a time field,
    /// a time cannot round a date field, and a datetime refuses a
    /// time-based unit when the input carries no time — each refusal is
    /// the reference engine's per-condition rejection (live Neo4j
    /// Enterprise 2026.10.1, probed 2026-12-04): the too-small shapes
    /// carry `22G05` with live's messages, the too-large one `22000`,
    /// never the engine's former one-message refusal.
    #[test]
    fn truncation_unit_granularity_is_per_kind() {
        let date = Temporal::Date(NaiveDate::from_ymd_opt(1984, 2, 11).unwrap());
        // A date kind takes a time-granularity unit as the too-small
        // rejection, one display name per unit.
        for (unit, display) in [
            ("hour", "Hours"),
            ("minute", "Minutes"),
            ("second", "Seconds"),
            ("millisecond", "Millis"),
            ("microsecond", "Micros"),
        ] {
            assert_eq!(
                truncate(ClockKind::Date, unit, &date, None),
                Err(Error::truncation_unit_too_small(format!(
                    "Unit too small for truncation: {display}"
                ))),
                "{unit} on a date"
            );
        }
        assert!(truncate(ClockKind::Date, "day", &date, None).is_ok());

        let time = Temporal::LocalTime(NaiveTime::from_hms_opt(12, 30, 0).unwrap());
        // A time-of-day kind takes a date-granularity unit other than
        // `day` as the too-large rejection — one message, no per-unit
        // suffix.
        for unit in [
            "millennium",
            "century",
            "decade",
            "year",
            "weekYear",
            "quarter",
            "month",
            "week",
        ] {
            assert_eq!(
                truncate(ClockKind::LocalTime, unit, &time, None),
                Err(Error::truncation_unit_too_large(
                    "Unit is too large to be used for truncation"
                )),
                "{unit} on a time"
            );
        }
        assert!(truncate(ClockKind::LocalTime, "day", &time, None).is_ok());
        assert!(truncate(ClockKind::LocalTime, "hour", &time, None).is_ok());

        // A datetime kind over a date-only value takes a time-granularity
        // unit as the value-and-kind rejection, live's rendering of the
        // value and the kind it cannot be truncated to.
        for (kind, to) in [
            (ClockKind::DateTime, "date time"),
            (ClockKind::LocalDateTime, "local date time"),
        ] {
            for unit in ["minute", "microsecond"] {
                assert_eq!(
                    truncate(kind, unit, &date, None),
                    Err(Error::truncation_unit_too_small(format!(
                        "Cannot truncate 1984-02-11 \
                         to {to} with a time based unit."
                    ))),
                    "{unit} on a date-only value under {kind:?}"
                );
            }
            assert!(truncate(kind, "day", &date, None).is_ok());
        }
    }

    /// The unit vocabulary is the reference engine's, spelled exactly: the
    /// table is the fourteen names live Neo4j accepts, every name parses to
    /// its unit, and no other spelling parses — `nanosecond`, case variants
    /// and unknown names are the `Unsupported unit` execution failure on
    /// every kind, ahead of the per-kind granularity check (a date input to
    /// `datetime` included).
    #[test]
    fn truncation_unit_vocabulary_is_exact() {
        let names: Vec<&str> = TruncUnit::TABLE.iter().map(|(name, _)| *name).collect();
        let admitted: Vec<&str> = ADMITTED.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, admitted);
        for &(name, unit) in TruncUnit::TABLE {
            assert_eq!(TruncUnit::parse(name), Ok(unit));
        }

        let (date, time) = (ref_date(), ref_time());
        let kinds = [
            (ClockKind::Date, &date),
            (ClockKind::DateTime, &date),
            (ClockKind::LocalDateTime, &date),
            (ClockKind::Time, &time),
            (ClockKind::LocalTime, &time),
        ];
        for unit in ["nanosecond", "NANOSECOND", "weekyear", "Year", "years", ""] {
            for (kind, value) in kinds {
                assert_eq!(
                    truncate(kind, unit, value, None),
                    Err(Error::execution(format!(
                        "UnsupportedTemporalUnit: Unsupported unit: {unit}"
                    ))),
                    "{unit:?} on {kind:?}"
                );
            }
        }
    }

    /// Which side of the date/time split a unit truncates on; `day` is on
    /// both.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Side {
        Date,
        Day,
        Time,
    }

    /// The reference engine's units (live Neo4j 2026.10.2) with the side
    /// each truncates on — the stated partition the per-kind sweep checks
    /// against, never re-derived from the code under test.
    const ADMITTED: [(&str, Side); 14] = [
        ("millennium", Side::Date),
        ("century", Side::Date),
        ("decade", Side::Date),
        ("year", Side::Date),
        ("weekYear", Side::Date),
        ("quarter", Side::Date),
        ("month", Side::Date),
        ("week", Side::Date),
        ("day", Side::Day),
        ("hour", Side::Time),
        ("minute", Side::Time),
        ("second", Side::Time),
        ("millisecond", Side::Time),
        ("microsecond", Side::Time),
    ];

    /// A date takes the date-side units and `day`; a time-of-day takes the
    /// time-side units and `day`; every other pairing is refused.
    #[test]
    fn each_kind_admits_its_stated_units() {
        let (date, time) = (ref_date(), ref_time());
        for (name, side) in ADMITTED {
            assert_eq!(
                truncate(ClockKind::Date, name, &date, None).is_ok(),
                matches!(side, Side::Date | Side::Day),
                "{name} on a date"
            );
            assert_eq!(
                truncate(ClockKind::LocalTime, name, &time, None).is_ok(),
                matches!(side, Side::Time | Side::Day),
                "{name} on a time"
            );
        }
    }
}
