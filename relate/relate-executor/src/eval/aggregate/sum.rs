//! The one sum()/avg() accumulator (ADR-0205) — the numeric and
//! duration state behind both aggregates, the reference engine's
//! incremental average that answers avg(), and the pairwise combine the
//! morsel merge reduces it with. Nulls are skipped, numbers accumulate
//! through the one [`NumSum`] encoding, durations accumulate
//! component-wise, and mixing numbers with durations is a type error;
//! the strict `offer`/`mix` contract is the one thing every caller
//! (the grouped path, the horizontal rewrite, the one-hop fold, the
//! morsel sink) shares, so their behaviors cannot drift.

use std::num::NonZeroUsize;

use super::needs_numbers;
use relate_core::temporal::{self, Temporal};
use relate_core::{Error, Result, Value};

#[derive(Clone)]
enum SumState {
    Empty,
    Num {
        /// The numeric sum's one encoding ([`NumSum`]): `Exact` while
        /// only integers have been offered and their sum fits `i64`,
        /// `Folded` once a float has entered or the integer sum has
        /// left the `i64` range.
        sum: NumSum,
        /// The reference engine's incremental average
        /// ([`incremental_average`]), maintained on every offer so avg()
        /// can answer it directly: ordinary float lists then match the
        /// reference engine bit for bit, where a divided sum differs by
        /// an ulp (`[0.1, 0.2, 0.3]` is 0.2 against the sum's
        /// 0.20000000000000004). [`mean_answer`] owns the answer ladder
        /// — the one recorded divergence included — and
        /// [`combine_means`] the merged form.
        mean: f64,
        /// Non-null numeric values seen (avg needs the divisor);
        /// non-zero by construction — `Num` seeds at one and only
        /// counts up.
        n: NonZeroUsize,
    },
    Dur {
        acc: Temporal,
        /// Non-null duration values seen (avg needs the divisor);
        /// non-zero by construction, like the numeric arm's.
        n: NonZeroUsize,
    },
}

/// The one numeric sum behind `sum()` and `avg()`: the exact integer
/// track while only integers were offered and their sum fits `i64`
/// (integer averages then divide the exact sum), and once a float has
/// entered — or the integer sum has left the `i64` range — the float
/// track beside a still-exact integer tail, which converts only when
/// the whole sum is read. The variant is the flag the flattened
/// `int`/`float`/`used_float` triple used to carry.
#[derive(Clone)]
enum NumSum {
    Exact(i64),
    Folded { int: i64, float: f64 },
}

impl NumSum {
    /// The one integer-overflow ladder, shared by the offer and the
    /// merge: the exact integer track takes the value while it fits,
    /// and on overflow both sides fold into the float track at once —
    /// sum() then answers a float, never a wrapped negative (Neo4j's
    /// `SumAggregator`: `sum([max, 1])` is 9.223372036854776E18).
    fn add_int(&mut self, i: i64) {
        let (exact, int, float) = match self {
            Self::Exact(int) => (true, *int, 0.0),
            Self::Folded { int, float } => (false, *int, *float),
        };
        match int.checked_add(i) {
            Some(sum) if exact => *self = Self::Exact(sum),
            Some(sum) => *self = Self::Folded { int: sum, float },
            // The overflow folds both sides at once (the `Exact` side's
            // zero float track makes this its first sum).
            None => {
                *self = Self::Folded {
                    int: 0,
                    float: float + (int as f64 + i as f64),
                }
            }
        }
    }

    /// A float enters: the float track starts here — `Folded`, from
    /// this offer on.
    fn add_float(&mut self, f: f64) {
        match self {
            Self::Exact(int) => {
                let int = *int;
                *self = Self::Folded { int, float: f };
            }
            Self::Folded { float, .. } => *float += f,
        }
    }

    /// Merge another numeric sum in — the same two ladders, one pass:
    /// the other's integer tail first, then its float track.
    fn merge(&mut self, other: Self) {
        match other {
            Self::Exact(int) => self.add_int(int),
            Self::Folded { int, float } => {
                self.add_int(int);
                self.add_float(float);
            }
        }
    }

    /// The whole sum as one float: the float track plus the exact
    /// integer tail, the tail converting once, here.
    fn as_float(&self) -> f64 {
        match self {
            Self::Exact(int) => *int as f64,
            Self::Folded { int, float } => *float + *int as f64,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SumAcc {
    state: SumState,
}

impl SumAcc {
    pub(crate) fn new() -> Self {
        Self {
            state: SumState::Empty,
        }
    }

    /// Offer one value with the strict sum()/avg() contract: nulls skipped,
    /// anything that is neither number nor duration is a type error.
    /// `name` ("sum"/"avg") labels the error. One offer for both aggregates,
    /// so the grouped, horizontal and fold paths cannot drift apart.
    pub(crate) fn offer(&mut self, v: &Value, name: &str) -> Result<()> {
        match v {
            Value::Int(i) => self.offer_int(*i, name),
            Value::Float(f) => self.offer_float(*f, name),
            Value::Temporal(t @ Temporal::Duration { .. }) => self.offer_duration(t, name),
            Value::Null => Ok(()),
            _ => Err(needs_numbers(name)),
        }
    }

    fn offer_int(&mut self, i: i64, name: &str) -> Result<()> {
        self.offer_number(NumSum::Exact(i), name)
    }

    fn offer_float(&mut self, f: f64, name: &str) -> Result<()> {
        self.offer_number(NumSum::Folded { int: 0, float: f }, name)
    }

    /// The one numeric offer transition, shared by the integer and float
    /// spellings: `seed` is the offered value as a one-value sum (and
    /// how it accumulates — `NumSum::merge` runs both ladders), its
    /// float image driving the running mean.
    fn offer_number(&mut self, seed: NumSum, name: &str) -> Result<()> {
        let value = seed.as_float();
        match &mut self.state {
            state @ SumState::Empty => {
                *state = SumState::Num {
                    sum: seed,
                    mean: incremental_average(0.0, value, NonZeroUsize::MIN),
                    n: NonZeroUsize::MIN,
                };
            }
            SumState::Num { sum, mean, n } => {
                sum.merge(seed);
                *n = n.saturating_add(1);
                *mean = incremental_average(*mean, value, *n);
            }
            SumState::Dur { .. } => return Err(Self::mix(name)),
        }
        Ok(())
    }

    /// A duration value: one accumulation arm for both offers (F-1-11/12/16:
    /// the strict and lenient offers shared one copy of this arm each; the
    /// take-add-replace dance would drift the way the three
    /// pre-consolidation copies did).
    fn offer_duration(&mut self, t: &Temporal, name: &str) -> Result<()> {
        match &mut self.state {
            state @ SumState::Empty => {
                *state = SumState::Dur {
                    acc: t.clone(),
                    n: NonZeroUsize::MIN,
                };
            }
            SumState::Dur { acc, n } => {
                *acc = temporal::add_duration(acc, t)?;
                *n = n.saturating_add(1);
            }
            SumState::Num { .. } => return Err(Self::mix(name)),
        }
        Ok(())
    }

    fn mix(name: &str) -> Error {
        Error::invalid_argument_type(format!("{name}() cannot mix numbers and durations"))
    }

    /// sum(): durations accumulate component-wise; over zero non-null
    /// values the result is 0, matching the reference engine.
    pub(crate) fn finish_sum(self) -> Value {
        match self.state {
            SumState::Dur { acc, .. } => Value::Temporal(acc),
            SumState::Empty => Value::Int(0),
            SumState::Num {
                sum: NumSum::Exact(int),
                ..
            } => Value::Int(int),
            SumState::Num {
                sum: folded @ NumSum::Folded { .. },
                ..
            } => Value::Float(folded.as_float()),
        }
    }

    /// avg(): durations average via the accumulated duration scaled by
    /// 1/n; numbers average as a float; over zero non-null values the
    /// result is null. An all-`INTEGER` sample keeps the exact divided
    /// integer sum — integer averages stay exact-when-exact. Once a
    /// float has entered the sample (or the integer sum has left the
    /// `i64` range) the running [`SumState::Num`]'s mean — the reference
    /// engine's own incremental average — is the answer. The one
    /// divergence: a non-finite mean defers to the divided sum while
    /// that is finite (the pinned `[±max, ∓max] → 0.0` form, see the
    /// mean's field docs) and otherwise stands, ±Infinity and NaN
    /// included — `[1e308, 1e308, -1e308]` is -Infinity, as in the
    /// reference engine.
    pub(crate) fn finish_avg(self) -> Result<Value> {
        match self.state {
            SumState::Dur { acc, n } => Ok(Value::Temporal(temporal::scale_duration(
                &acc,
                1.0 / n.get() as f64,
            )?)),
            SumState::Empty => Ok(Value::Null),
            // The exact integer arm: no float ever entered and the
            // integer sum never left the i64 range, so the division is
            // the exact average.
            SumState::Num {
                sum: sum @ NumSum::Exact(_),
                n,
                ..
            } => Ok(Value::Float(sum.as_float() / n.get() as f64)),
            SumState::Num {
                sum: folded @ NumSum::Folded { .. },
                mean,
                n,
            } => Ok(Value::Float(mean_answer(
                mean,
                folded.as_float() / n.get() as f64,
            ))),
        }
    }

    /// Merge another `SumAcc` accumulator into `self`.
    pub(crate) fn merge(&mut self, other: Self, name: &str) -> Result<()> {
        match (&mut self.state, other.state) {
            (_, SumState::Empty) => Ok(()),
            (state @ SumState::Empty, other_state) => {
                *state = other_state;
                Ok(())
            }
            (
                SumState::Num {
                    sum: self_sum,
                    mean: self_mean,
                    n: self_n,
                },
                SumState::Num {
                    sum: other_sum,
                    mean: other_mean,
                    n: other_n,
                },
            ) => {
                self_sum.merge(other_sum);
                let total = self_n.saturating_add(other_n.get());
                *self_mean = combine_means(*self_mean, other_mean, other_n, total);
                *self_n = total;
                Ok(())
            }
            (
                SumState::Dur {
                    acc: self_acc,
                    n: self_n,
                },
                SumState::Dur {
                    acc: other_acc,
                    n: other_n,
                },
            ) => {
                *self_acc = temporal::add_duration(self_acc, &other_acc)?;
                *self_n = self_n.saturating_add(other_n.get());
                Ok(())
            }
            (SumState::Num { .. }, SumState::Dur { .. })
            | (SumState::Dur { .. }, SumState::Num { .. }) => Err(Self::mix(name)),
        }
    }
}

/// The one keep-or-slow rule the fold and the merge share: the eagerly
/// computed candidate stands when it is finite, or when both operands
/// are finite — a finite pair's overflow is the answer, the overflow
/// the reference engine's slow route also keeps — and anything else
/// answers through [`incremental_average_slow_route`].
fn keep_or_slow(computed: f64, lhs: f64, rhs: f64) -> f64 {
    if computed.is_finite() || (lhs.is_finite() && rhs.is_finite()) {
        computed
    } else {
        incremental_average_slow_route(lhs, rhs)
    }
}

/// avg()'s answer among its two candidates: the running mean, unless
/// it is non-finite while the divided average is finite — the one
/// recorded divergence (the pinned `[±1.7976931348623157E308, ∓…] →
/// 0.0` form; the reference engine's own unguarded difference answers
/// ±Infinity there); with both non-finite the mean stands, ±Infinity
/// and NaN included.
fn mean_answer(mean: f64, sum_avg: f64) -> f64 {
    if mean.is_finite() || !sum_avg.is_finite() {
        mean
    } else {
        sum_avg
    }
}

/// The reference engine's incremental average
/// (`org.neo4j.values.utils.ValueMath.incrementalAverage`) — the
/// cumulative moving average `mean + (value - mean) / count` behind its
/// `avg()`, with the reference engine's own slow route for a NaN or
/// ±Infinity result. A finite result returns as computed, and so does a
/// finite pair's non-finite one: the overflow is exactly what the
/// reference engine's slow route keeps (its recompute is this same
/// expression), so `[1e308, 1e308, -1e308]` averages to -Infinity
/// there, not to the finite value the algebra suggests.
fn incremental_average(mean: f64, value: f64, count: NonZeroUsize) -> f64 {
    keep_or_slow(mean + (value - mean) / count.get() as f64, mean, value)
}

/// The NaN/±Infinity arm of [`incremental_average`], reached only when
/// an operand is NaN or ±Infinity (a finite pair answered above).
/// Spelled as the reference engine spells its slow route
/// (`ValueMath.incrementalAverageSlowRoute`): a NaN operand makes NaN;
/// an infinite value entering a finite mean becomes the mean; a finite
/// value joining an infinite mean leaves it; opposite infinities make
/// NaN and same-sign ones stay.
fn incremental_average_slow_route(mean: f64, value: f64) -> f64 {
    if mean.is_nan() || value.is_nan() {
        return f64::NAN;
    }
    if (value == f64::INFINITY && mean == f64::NEG_INFINITY)
        || (value == f64::NEG_INFINITY && mean == f64::INFINITY)
    {
        return f64::NAN;
    }
    if value.is_infinite() && !mean.is_infinite() {
        return value;
    }
    mean
}

/// The pairwise combine of two partial running means — the morsel
/// merge's one mean policy, the merged form of [`incremental_average`]:
/// one shift of the whole difference (a pre-rounded `other_n / total`
/// weight would put a common merge one ulp off the sequential
/// recurrence — `[2.5, 2.5] + [7.5]` merging to 4.166666666666666
/// against its 4.166666666666667), the shared [`keep_or_slow`] rule
/// for an overflowed difference, and [`incremental_average_slow_route`]
/// for a non-finite partial mean (see [`incremental_average`] for the
/// policy those share). The merged mean can still differ from the
/// sequential recurrence — in the last ulp of the finite range, and
/// where partial means saturated in opposite directions, an order no
/// pairwise combine reproduces — the same order sensitivity a merged
/// float sum already carries.
fn combine_means(mean: f64, other_mean: f64, other_n: NonZeroUsize, total: NonZeroUsize) -> f64 {
    let diff = other_mean - mean;
    keep_or_slow(
        mean + diff / total.get() as f64 * other_n.get() as f64,
        mean,
        other_mean,
    )
}
