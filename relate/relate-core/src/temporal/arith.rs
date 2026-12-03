//! Temporal arithmetic: duration add/subtract and scaling, plus the civil-day
//! count pair. The difference family (`duration.between`) lives in
//! [`super::between`].
//!
//! Every computation that touches a user-controlled magnitude (duration
//! components, civil-date years, offsets) goes through checked arithmetic or
//! chrono's `try_*` / `checked_*` constructors and returns
//! `Err(Error::ty(..))` on out-of-range results. Nothing in this module may
//! panic on query input.

use chrono::{Datelike, Duration as ChronoDur, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

use crate::{Error, Result};

use super::exact::{DurationFields, DurationTiers};
use super::zone::{
    add_offset, calendar_zone, iana_offset_at, resolve_wall_forward, sub_offset, IanaAt,
    OverlapPolicy,
};
use super::{nanos_to_time, range_err, time_to_nanos, Temporal, NANOS_PER_DAY};

/// Days from 1970-01-01 to `year-month-day` in the proleptic Gregorian
/// calendar (days-from-civil over i128, so civil years — i64, parsed
/// unbounded up to ±i64::MAX — cannot overflow). The one civil-day count:
/// civil-date arithmetic here and the Bolt Date struct (ADR-0325) use it.
pub fn civil_epoch_days(year: i64, month: u32, day: u32) -> i128 {
    let mut y = i128::from(year);
    let mut m = i128::from(month);
    if m <= 2 {
        y -= 1;
        m += 9;
    } else {
        m -= 3;
    }
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + i128::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The inverse of [`civil_epoch_days`]: the proleptic-Gregorian
/// `year-month-day` that is `days` days from 1970-01-01 (civil-from-days
/// over i128, matching the forward direction's unbounded civil years).
/// The one inverse: changelog date rendering and any other days→date
/// consumer consults it instead of re-deriving the algorithm.
pub fn civil_from_days(days: i128) -> (i64, u32, u32) {
    let ymd = ymd_from_days(days);
    (ymd.year, ymd.month, ymd.day)
}

/// [`civil_from_days`]'s [`Ymd`]-shaped core — the inverse the internal
/// calendar arithmetic reads, so it speaks the one date type.
pub(super) fn ymd_from_days(days: i128) -> Ymd {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = era * 400 + yoe;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    Ymd {
        year: if m <= 2 { y + 1 } else { y } as i64,
        month: m,
        day: d,
    }
}

/// The civil wall clock's epoch seconds — [`civil_epoch_days`]'s day
/// count plus the time of day — the one derivation the Bolt packers read
/// for both civil forms (ADR-0683).
pub fn civil_epoch_seconds(year: i64, month: u32, day: u32, time: NaiveTime) -> i128 {
    civil_epoch_days(year, month, day) * 86_400 + i128::from(time.num_seconds_from_midnight())
}

/// `dt + d`, erroring instead of panicking when the result is out of chrono
/// range or the duration itself is out of `TimeDelta` bounds.
pub(super) fn checked_add_dur(dt: NaiveDateTime, d: Option<ChronoDur>) -> Result<NaiveDateTime> {
    let d = d.ok_or_else(range_err)?;
    dt.checked_add_signed(d).ok_or_else(range_err)
}

/// The proleptic month index of `(year, month)` — months since January of
/// year zero, `year * 12 + month - 1` — the one derivation every month
/// arithmetic here reads: the month-step totals ([`add_months`],
/// [`civil_add_months`]) and between's month count.
pub(super) fn month_index(year: i64, month: u32) -> i128 {
    i128::from(year) * 12 + i128::from(month) - 1
}

/// The proleptic-Gregorian length of `month` in `year`, or `None` when
/// `month` is not a month: February follows the 4/100/400 leap rule.
/// Divisibility tests read the same for negative years, so the calendar
/// stays proleptic on both sides of year zero.
pub(super) fn days_in_month(year: i64, month: u32) -> Option<u32> {
    Some(match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    })
}

/// A local calendar date with an unbounded year: the shape both the chrono
/// kinds and the proleptic civil forms (±999999999) read through — the one
/// y/m/d type the temporal module reasons in (component accessors, the
/// month step, between's operand parts).
#[derive(Clone, Copy)]
pub(super) struct Ymd {
    pub(super) year: i64,
    pub(super) month: u32,
    pub(super) day: u32,
}

impl From<NaiveDate> for Ymd {
    fn from(d: NaiveDate) -> Self {
        Ymd {
            year: i64::from(d.year()),
            month: d.month(),
            day: d.day(),
        }
    }
}

impl Ymd {
    /// The proleptic epoch day count — the one derivation every day
    /// arithmetic here reads.
    pub(super) fn epoch_days(self) -> i128 {
        civil_epoch_days(self.year, self.month, self.day)
    }
}

/// The date moved by `months` calendar months over the unbounded civil
/// calendar, the day clamped to the target month's length — the one
/// month-step rule: [`add_months`] (chrono range) delegates here, and
/// between's decomposition steps through it. One home for the month-step
/// rule and the month-length fact ([`days_in_month`]).
///
/// The two invariants below hold by construction (`rem_euclid` lands the
/// month in 1..=12, and every month of every i64 year has a length), so
/// they are stated as expects — the same discipline as
/// [`shift_time_of_day`]'s bounded narrowing — never silent fallbacks.
pub(super) fn civil_add_months(date: Ymd, months: i64) -> Result<Ymd> {
    // The step total over the proleptic month index; unbounded i64 years
    // make it an i128, checked back to the i64 year range.
    let total = month_index(date.year, date.month) + i128::from(months);
    let year = i64::try_from(total.div_euclid(12)).map_err(|_| range_err())?;
    let month = u32::try_from(total.rem_euclid(12) + 1).expect("rem_euclid lands a valid month");
    let length = days_in_month(year, month).expect("every civil month has a length");
    Ok(Ymd {
        year,
        month,
        day: date.day.min(length),
    })
}

pub(super) fn add_months(dt: NaiveDateTime, months: i64) -> Result<NaiveDateTime> {
    // The one month-step rule is the civil one ([`civil_add_months`]);
    // the chrono-range check stays at this boundary, the year narrowed
    // into chrono's i32 before `NaiveDate` takes it.
    let stepped = civil_add_months(Ymd::from(dt.date()), months)?;
    let year = i32::try_from(stepped.year).map_err(|_| range_err())?;
    let date = NaiveDate::from_ymd_opt(year, stepped.month, stepped.day).ok_or_else(range_err)?;
    Ok(date.and_time(dt.time()))
}

/// Shift a time of day by `nanos`, wrapping within the day. `rem_euclid`
/// bounds the result to `[0, NANOS_PER_DAY)`, so it is a within-day nanosecond
/// count by construction and the `i64` conversion cannot fail.
///
/// A time has no date, so a duration's calendar components (months, days)
/// are dropped before its sub-day tail reaches here — the mirror of
/// [`add_to_date`]'s sub-day truncation, and the answer the reference
/// engine's `time + duration` gives.
fn shift_time_of_day(tm: NaiveTime, nanos: i128) -> NaiveTime {
    let within_day = (i128::from(time_to_nanos(tm)) + nanos).rem_euclid(NANOS_PER_DAY);
    nanos_to_time(i64::try_from(within_day).expect("rem_euclid bounds a within-day nanos count"))
}

/// The arithmetic combinators of the stored triple
/// ([`DurationFields`](super::exact::DurationFields), the model
/// [`duration_fields`] extracts and every add/subtract arm consumes).
impl DurationFields {
    /// The componentwise sum, each field checked — a sum past a field's
    /// bound is the range error, never a wrap.
    pub(super) fn added(self, other: Self) -> Result<Self> {
        Ok(Self {
            months: self
                .months
                .checked_add(other.months)
                .ok_or_else(range_err)?,
            days: self.days.checked_add(other.days).ok_or_else(range_err)?,
            nanos: self.nanos.checked_add(other.nanos).ok_or_else(range_err)?,
        })
    }

    /// The checked componentwise negation: the one spelling of
    /// `-months / -days / -nanos`, shared by subtraction's additive twin,
    /// the unary-minus entry point and the ISO parse's leading sign.
    pub(super) fn negated(self) -> Result<Self> {
        Ok(Self {
            months: self.months.checked_neg().ok_or_else(range_err)?,
            days: self.days.checked_neg().ok_or_else(range_err)?,
            nanos: self.nanos.checked_neg().ok_or_else(range_err)?,
        })
    }

    /// The close-back to a value through the one assembly seam, which
    /// applies the representability bound — the mirror of [`Self::added`]
    /// and [`Self::negated`], so no producer hand-unpacks the triple.
    pub(super) fn to_temporal_exact(self) -> Result<Temporal> {
        Temporal::duration_checked_exact(self.months, self.days, self.nanos)
    }
}

/// The one duration-extraction boundary: the components of a duration
/// operand, with the family's single type error ("expected duration") —
/// negate/add/sub/scale all route through here, so a fifth duration
/// operation cannot grow a second spelling.
fn duration_fields(t: &Temporal) -> Result<DurationFields> {
    let Temporal::Duration {
        months,
        days,
        nanos,
    } = t
    else {
        return Err(Error::ty("expected duration"));
    };
    Ok(DurationFields {
        months: *months,
        days: *days,
        nanos: *nanos,
    })
}

/// The checked negation of a duration, through the one assembly seam:
/// negating a value at the inclusive bound can step one past it
/// (`-duration({seconds: 9223372036854775807, nanoseconds: 1000000001})`
/// floors one second further in `duration_checked`'s `div_euclid`), so the
/// negation is Neo4j's interval-field overflow, not a duration past the
/// bound. The unary-minus arm routes through here.
pub fn negate_duration(t: &Temporal) -> Result<Temporal> {
    // Exact arithmetic: the strict stored-model bound applies (negating
    // `i64::MIN` seconds reaches the unrepresentable `2^63`).
    duration_fields(t)?.negated()?.to_temporal_exact()
}

/// The checked nanosecond tail of every duration application: a
/// user-controlled nanosecond count moves a datetime by whole nanoseconds,
/// erroring instead of panicking past chrono's range — the one spelling of
/// the nanos-fits-`ChronoDur` policy, shared by the civil and zoned arms.
fn checked_add_nanos(dt: NaiveDateTime, nanos: i128) -> Result<NaiveDateTime> {
    let nanos64 = i64::try_from(nanos).map_err(|_| range_err())?;
    checked_add_dur(dt, Some(ChronoDur::nanoseconds(nanos64)))
}

/// `duration + duration`: the componentwise sum through the one assembly
/// seam, which applies the representability bound — a sum past it is the
/// same overflow the constructors report, and the exact sum carries the
/// strict stored-model bound.
fn add_durations(a: DurationFields, b: DurationFields) -> Result<Temporal> {
    a.added(b)?.to_temporal_exact()
}

/// Apply a duration's three fields to a civil datetime — the
/// months→days→nanos tail the `LocalDateTime` and `Date` arms run, in that
/// order, with the same checking the zoned arm's steps apply.
fn add_months_days_nanos(dt: NaiveDateTime, f: DurationFields) -> Result<NaiveDateTime> {
    let dt = add_months(dt, f.months)?;
    let dt = checked_add_dur(dt, ChronoDur::try_days(f.days))?;
    checked_add_nanos(dt, f.nanos)
}

/// `date + duration`: a date has no time of day, so the sub-day
/// nanosecond tail is dropped, not added — truncating toward zero keeps a
/// negative component smaller than one day from stealing an extra
/// calendar day. The i128 day count may exceed i64 for extreme durations;
/// error honestly instead of wrapping through `as`.
fn add_to_date(date: NaiveDate, f: DurationFields) -> Result<NaiveDate> {
    let extra_days = i64::try_from(f.nanos / NANOS_PER_DAY).map_err(|_| range_err())?;
    let f = DurationFields {
        days: f.days.checked_add(extra_days).ok_or_else(range_err)?,
        nanos: 0,
        ..f
    };
    Ok(add_months_days_nanos(date.and_time(NaiveTime::MIN), f)?.date())
}

/// One calendar-unit shift of a zoned wall clock: [`CivilUnit::Months`]
/// with day-of-month clamping, [`CivilUnit::Days`] as a plain day count.
/// A calendar zone re-resolves the offset at the zone's own reading of
/// the shifted wall clock — the construction rule (ADR-0178): a DST
/// overlap keeps the current offset while it stays valid, a gap shifts
/// forward. An offset-only spelling carries no calendar, so the step
/// keeps the value's offset. Answers the shifted UTC instant and its
/// offset.
enum CivilUnit {
    Months(i64),
    Days(i64),
}

fn zoned_civil_step(
    utc: NaiveDateTime,
    offset: i32,
    zone: Option<&str>,
    unit: CivilUnit,
) -> Result<(NaiveDateTime, i32)> {
    let local = add_offset(utc, offset)?;
    let local = match unit {
        CivilUnit::Months(months) => add_months(local, months)?,
        CivilUnit::Days(days) => checked_add_dur(local, ChronoDur::try_days(days))?,
    };
    let (local, offset) = match calendar_zone(zone) {
        Some(zone) => resolve_wall_forward(zone, local, OverlapPolicy::Prefer(offset))?,
        None => (local, offset),
    };
    Ok((sub_offset(local, offset)?, offset))
}

/// The zoned `datetime` arm of [`add_duration`]: the calendar components
/// move the wall clock civilly (two steps, each re-resolving the offset —
/// the order the reference engine applies them in) and the sub-day tail
/// moves the UTC instant — the reference engine's split. `P1D` keeps the
/// wall time across a DST change and takes the offset the zone has on the
/// new day; `PT24H` keeps the instant and the wall time moves with the
/// offset change; a sub-day shift that crosses a transition resolves at
/// the instant, never through a wall clock the zone does not have. An
/// offset-only spelling (`Z`, `+01:00`, `GMT+03:00`) carries no calendar
/// to re-resolve against, so the offset never moves.
fn add_zoned_duration(
    utc: NaiveDateTime,
    offset: i32,
    zone: Option<&str>,
    f: DurationFields,
) -> Result<(NaiveDateTime, i32)> {
    let (utc, offset) = zoned_civil_step(utc, offset, zone, CivilUnit::Months(f.months))?;
    // The day step's re-resolved offset only fixes the instant the sub-day
    // tail runs from; a calendar zone's final offset comes from that
    // tail's result.
    let (utc, offset) = zoned_civil_step(utc, offset, zone, CivilUnit::Days(f.days))?;
    let utc = checked_add_nanos(utc, f.nanos)?;
    // The one remaining conditional: an instant names exactly one offset
    // in a calendar zone, so the sub-day tail re-resolves there — never by
    // shifting the wall clock. An offset-only zone has no reading.
    let offset = match calendar_zone(zone) {
        Some(zone) => iana_offset_at(zone, IanaAt::Utc(utc))?,
        None => offset,
    };
    Ok((utc, offset))
}

pub fn add_duration(t: &Temporal, d: &Temporal) -> Result<Temporal> {
    add_fields(t, duration_fields(d)?)
}

/// The one duration-operand core every add and subtract spell routes
/// through: `t` plus the duration components `f`, by `t`'s kind.
fn add_fields(t: &Temporal, f: DurationFields) -> Result<Temporal> {
    match t {
        Temporal::Duration {
            months,
            days,
            nanos,
        } => add_durations(
            DurationFields {
                months: *months,
                days: *days,
                nanos: *nanos,
            },
            f,
        ),
        Temporal::Date(date) => Ok(Temporal::Date(add_to_date(*date, f)?)),
        Temporal::LocalDateTime(dt) => Ok(Temporal::LocalDateTime(add_months_days_nanos(*dt, f)?)),
        Temporal::DateTime { utc, offset, zone } => {
            let (utc, offset) = add_zoned_duration(*utc, *offset, zone.as_deref(), f)?;
            Ok(Temporal::DateTime {
                utc,
                offset,
                zone: zone.clone(),
            })
        }
        Temporal::LocalTime(tm) => Ok(Temporal::LocalTime(shift_time_of_day(*tm, f.nanos))),
        Temporal::Time { time, offset } => Ok(Temporal::Time {
            time: shift_time_of_day(*time, f.nanos),
            offset: *offset,
        }),
        Temporal::CivilDate { .. } | Temporal::CivilDateTime { .. } | Temporal::CivilZoned(_) => {
            Err(Error::ty("civil date arithmetic out of range"))
        }
    }
}

pub fn sub_duration(t: &Temporal, d: &Temporal) -> Result<Temporal> {
    add_fields(t, duration_fields(d)?.negated()?)
}

/// Scale a duration by a number (openCypher `duration * n` / `duration / n`).
pub fn scale_duration(t: &Temporal, factor: f64) -> Result<Temporal> {
    let f = duration_fields(t)?;
    if !factor.is_finite() {
        return Err(Error::ty("duration scale factor"));
    }
    // The scaled tiers go through the one fold ([`DurationTiers::finish`]),
    // not a second hand-rolled months→days→nanos cascade — the same
    // approximate chain Neo4j's float `mul`/`div` uses.
    let mut tiers = DurationTiers::default();
    tiers.months.add_float(f.months as f64 * factor)?;
    tiers.days.add_float(f.days as f64 * factor)?;
    tiers.sub_second.add_float(f.nanos as f64 * factor)?;
    // Scaling is approximate (Neo4j's float `mul`/`div` chain), so the
    // loose-triple seam at the approximate bound stays.
    let f = tiers.finish()?;
    Temporal::duration_checked(f.months, f.days, f.nanos)
}
