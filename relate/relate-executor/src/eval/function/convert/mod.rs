//! Conversion builtins: `toString`/`toInteger`/`toFloat`/`toBoolean` and
//! their `OrNull` variants, the `toStringList`/`toFloatList`/
//! `toIntegerList` list conversions, plus the shared coercion helpers.
//! `toString()` renders every `LIST` value here, whatever spelling
//! produced it (ADR-0688) — the front end carries no list rejection for
//! it. String → number parsing lives in the [`string`]
//! submodule (ADR-0175).

use std::borrow::Cow;

use relate_core::{point_to_string_text, Error, Result, Value};
use relate_model::value::java_double_text;

use crate::eval::numeric::float_to_i64;
use crate::overlay::ExecGraph;

use string::{float_from_string, integer_from_string, DecimalInteger};

mod java_digits;
mod string;

pub(super) fn bi_tostring(_graph: &ExecGraph<'_>, _n: &str, vals: Vec<Value>) -> Result<Value> {
    // The row's `ARITY_EXACTLY_ONE` contract rejects a second argument
    // before any argument is evaluated (LABS-785).
    to_string_value(vals.first())
}

pub(super) fn bi_tostringornull(
    _graph: &ExecGraph<'_>,
    _n: &str,
    vals: Vec<Value>,
) -> Result<Value> {
    Ok(to_string_value(vals.first()).unwrap_or(Value::Null))
}
pub(super) fn bi_toint(_graph: &ExecGraph<'_>, _n: &str, vals: Vec<Value>) -> Result<Value> {
    to_integer_value(vals.first())
}

pub(super) fn bi_tointegerornull(
    _graph: &ExecGraph<'_>,
    _n: &str,
    vals: Vec<Value>,
) -> Result<Value> {
    Ok(to_integer_value(vals.first()).unwrap_or(Value::Null))
}

pub(super) fn bi_tointegerlist(
    _graph: &ExecGraph<'_>,
    _n: &str,
    vals: Vec<Value>,
) -> Result<Value> {
    convert_list(&vals, ListProjection::Integer)
}

pub(super) fn bi_tofloat(_graph: &ExecGraph<'_>, _n: &str, vals: Vec<Value>) -> Result<Value> {
    to_float_value(vals.first())
}

pub(super) fn bi_tofloatornull(
    _graph: &ExecGraph<'_>,
    _n: &str,
    vals: Vec<Value>,
) -> Result<Value> {
    Ok(to_float_value(vals.first()).unwrap_or(Value::Null))
}

pub(super) fn bi_tofloatlist(_graph: &ExecGraph<'_>, _n: &str, vals: Vec<Value>) -> Result<Value> {
    convert_list(&vals, ListProjection::Float)
}

pub(super) fn bi_tostringlist(_graph: &ExecGraph<'_>, _n: &str, vals: Vec<Value>) -> Result<Value> {
    convert_list(&vals, ListProjection::String)
}

pub(super) fn bi_tobool(_graph: &ExecGraph<'_>, _n: &str, vals: Vec<Value>) -> Result<Value> {
    to_boolean_value(vals.first())
}

pub(super) fn bi_tobooleanornull(
    _graph: &ExecGraph<'_>,
    _n: &str,
    vals: Vec<Value>,
) -> Result<Value> {
    Ok(to_boolean_value(vals.first()).unwrap_or(Value::Null))
}

/// ADR-0497's `toBooleanList` add: the element-wise form of `toBoolean()`
/// (unconvertible elements become null, never an error).
pub(super) fn bi_tobooleanlist(
    _graph: &ExecGraph<'_>,
    _n: &str,
    vals: Vec<Value>,
) -> Result<Value> {
    convert_list(&vals, ListProjection::Boolean)
}

/// One `toStringList()` element, delegated to the scalar policy
/// ([`to_string_value`]) with one element exception the policy does not
/// carry: null renders in display form (`"null"`) instead of staying null.
/// Every value without a string form becomes a null element — the `OrNull`
/// element rule ADR-0175 records.
fn to_string_element(v: &Value) -> Value {
    match v {
        Value::Null => Value::String("null".into()),
        other => to_string_value(Some(other)).unwrap_or(Value::Null),
    }
}

/// The element projection a list conversion applies: `toIntegerList()`
/// truncates to integers, `toFloatList()` widens to floats,
/// `toBooleanList()` maps each element with the `toBoolean` rules, and
/// `toStringList()` renders each element with the scalar `toString()`
/// policy.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum ListProjection {
    Integer,
    Float,
    Boolean,
    String,
}

/// Shared body of `toIntegerList()`/`toFloatList()`/`toBooleanList()`/
/// `toStringList()`: convert a list or vector's elements per `projection`. A
/// VECTOR's coordinates are first normalised to FLOAT elements, so they
/// always convert through FLOAT, as in Neo4j (ADR-0168); a list's elements
/// are projected as they are by [`convert_element`].
fn convert_list(vals: &[Value], projection: ListProjection) -> Result<Value> {
    let Some(value) = vals.first() else {
        return Ok(Value::Null);
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let items: Cow<'_, [Value]> = match value {
        Value::List(xs) => Cow::Borrowed(xs.as_slice()),
        // The packed coordinates widen straight to the FLOAT values the
        // per-`Value` coercion produced (ADR-0706) — one synthesized
        // element per coordinate, no intermediate `Value` list beyond
        // the projection's own input.
        Value::Vector { coords, .. } => Cow::Owned(
            (0..coords.len())
                .map(|i| Value::Float(coords.coord_f64(i)))
                .collect(),
        ),
        _ => return Err(Error::ty("list conversion requires a list or vector")),
    };
    let converted = items
        .iter()
        .map(|v| convert_element(v, projection))
        .collect::<Vec<_>>();
    Ok(Value::List(converted.into()))
}

/// One list element of `toIntegerList()`/`toFloatList()`/`toBooleanList()`/
/// `toStringList()`, converted with the scalar `OrNull` bodies
/// ([`to_integer_value`]/[`to_float_value`]/[`to_boolean_value`]/
/// [`to_string_element`]): Neo4j routes every element through the `OrNull`
/// paths (ADR-0175), so the scalar bodies' type errors become null
/// elements instead of raising — null stays null; a FLOAT converts per
/// ADR-0168 ([`float_to_i64`]: NaN → 0, saturate, truncate toward zero); a
/// BOOLEAN converts to 1/0 in `toIntegerList()` and to null in
/// `toFloatList()`; a string that fails to parse, including an
/// out-of-range numeric string, becomes a NULL element and never raises.
fn convert_element(v: &Value, projection: ListProjection) -> Value {
    match projection {
        ListProjection::String => to_string_element(v),
        ListProjection::Boolean => to_boolean_value(Some(v)).unwrap_or(Value::Null),
        ListProjection::Integer => to_integer_value(Some(v)).unwrap_or(Value::Null),
        ListProjection::Float => to_float_value(Some(v)).unwrap_or(Value::Null),
    }
}

/// The one `toString()` value-level type error — raised when a value's type
/// is not stringifiable in the statement's dialect (a byte array, the one
/// such kind). The authored detail is the one core constant.
fn tostring_type_error() -> Error {
    Error::invalid_argument_value(relate_core::TOSTRING_TYPE_ERROR_DETAIL)
}

/// Shared body of `toString()`/`toStringOrNull()`: convert an optional
/// value to its string form. Null and absent input yield `Value::Null`;
/// only a non-convertible *type* errors (a byte array, ADR-0327), which the
/// `OrNull` variant maps to null. Every `LIST` renders in display form,
/// whatever spelling produced it — the value layer owns the policy
/// (ADR-0688, on ADR-0448's principle).
fn to_string_value(v: Option<&Value>) -> Result<Value> {
    let Some(v) = v else {
        return Ok(Value::Null);
    };
    // The routing match is exhaustive over `Value`: a new variant fails
    // compilation here instead of being deferred to a renderer's `Option`.
    match v {
        Value::Null => Ok(Value::Null),
        Value::Bytes(_) => Err(tostring_type_error()),
        // One arm for the container and graph-value vocabulary — a VECTOR
        // included, whose literal and display forms are the same text
        // (both render through the one `vector_text`): every one renders
        // in display form — a temporal nested in any container renders at
        // full precision (ADR-0448) — so the vocabulary has one spelling.
        Value::List(_)
        | Value::Map(_)
        | Value::Node(_)
        | Value::Relationship(_)
        | Value::Path(_)
        | Value::Vector { .. } => Ok(Value::String(v.to_display_string().into())),
        // A FLOAT, and a POINT's coordinates, take Java's
        // `Double.toString` form — Neo4j's `toString()` text — not the
        // display form (ADR-0759).
        Value::Float(f) => Ok(Value::String(java_double_text(*f).into())),
        Value::Point(p) => Ok(Value::String(point_to_string_text(p).into())),
        // Every other accepted scalar — a STRING included, shared payload
        // and all — renders through the one policy (temporals at full
        // precision, ADR-0448).
        Value::Bool(_) | Value::Int(_) | Value::String(_) | Value::Temporal(_) | Value::Uuid(_) => {
            Ok(Value::String(super::render_accepted_scalar(v)))
        }
    }
}

fn to_boolean_value(v: Option<&Value>) -> Result<Value> {
    match v {
        Some(Value::Bool(b)) => Ok(Value::Bool(*b)),
        // Neo4j's integer arm: zero is false, every other integer true
        // (`WITH toBoolean(sum(0)) …` never raises).
        Some(Value::Int(i)) => Ok(Value::Bool(*i != 0)),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => Ok(Value::Bool(true)),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => Ok(Value::Bool(false)),
        Some(Value::String(_)) | Some(Value::Null) | None => Ok(Value::Null),
        _ => Err(Error::ty("InvalidArgumentValue: toBoolean()")),
    }
}

/// Shared body of `toInteger()`/`toIntegerOrNull()` (ADR-0168, string rules
/// ADR-0175): floats go through [`float_to_i64`] and never fail; a
/// string goes through [`integer_from_string`] — Neo4j's `parseLong` →
/// exact-decimal → Cypher25-literal-fallback pipeline. An out-of-range
/// exact decimal is an `InvalidArgumentValue` error (ADR-0565), which the
/// `OrNull` variant maps to null; a non-numeric string (every NaN and
/// Infinity spelling included) is null.
fn to_integer_value(v: Option<&Value>) -> Result<Value> {
    Ok(match v {
        Some(Value::Int(i)) => Value::Int(*i),
        Some(Value::Float(f)) => Value::Int(float_to_i64(*f)),
        // Neo4j converts booleans to 1/0 (live 2026.10.1: toInteger(true)
        // is 1); the list projection already does the same for elements.
        Some(Value::Bool(b)) => Value::Int(i64::from(*b)),
        Some(Value::String(s)) => match integer_from_string(s) {
            Some(DecimalInteger::InRange(i)) => Value::Int(i),
            Some(DecimalInteger::OutOfRange) => {
                // Live Neo4j 2026.10.1 raises CypherTypeException here —
                // 22003 under the TypeError class (ADR-0565) — unlike the
                // integer-argument range sites, whose 22N03 is the
                // ArgumentError class.
                return Err(Error::invalid_argument_value(format!(
                    "toInteger() expected 'input' to be of type INTEGER \
                     and in the range {} to {} but found {}",
                    i64::MIN,
                    i64::MAX,
                    string::trim_java(s)
                )));
            }
            None => Value::Null,
        },
        Some(Value::Null) | None => Value::Null,
        _ => return Err(Error::invalid_argument_value("toInteger()")),
    })
}

/// Shared body of `toFloat()`/`toFloatOrNull()` (string rules ADR-0175):
/// convert an optional value to a float. A string goes through
/// [`float_from_string`] — Neo4j's `Double.parseDouble` + Cypher25-literal
/// pipeline. Parse failures and null return `Value::Null`; only a
/// non-convertible *type* errors, which the `OrNull` variant maps to null.
fn to_float_value(v: Option<&Value>) -> Result<Value> {
    Ok(match v {
        Some(Value::Float(f)) => Value::Float(*f),
        Some(Value::Int(i)) => Value::Float(*i as f64),
        Some(Value::String(s)) => float_from_string(s).map_or(Value::Null, Value::Float),
        Some(Value::Null) | None => Value::Null,
        _ => return Err(Error::ty("InvalidArgumentValue: toFloat()")),
    })
}

#[cfg(test)]
mod tests;
