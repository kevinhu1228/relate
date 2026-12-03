//! The `vector{coordinateType:T,dimensions:N}` header type and its cell
//! coercion (ADR-0724): the declared type, the recognizer of its spelling,
//! and the CSV-text and Parquet-list cells that become `VECTOR` values.

use relate_core::{Value, VectorCoordKind};
use relate_model::{dimension_range_text, Coord, CoordError, VectorCoords, VECTOR_DIMENSION_RANGE};

use super::{Cell, ARRAY_DELIMITER};

/// A declared vector type: the coordinate kind and the dimension every
/// value must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorSpec {
    pub coord: VectorCoordKind,
    pub dimensions: u16,
}

impl VectorSpec {
    /// Neo4j's coordinate-type names (`float` is 32-bit); the reduced-float
    /// kinds are not admitted. The one table both directions read.
    const KINDS: [(&'static str, VectorCoordKind); 6] = [
        ("byte", VectorCoordKind::Int8),
        ("short", VectorCoordKind::Int16),
        ("int", VectorCoordKind::Int32),
        ("long", VectorCoordKind::Int64),
        ("float", VectorCoordKind::Float32),
        ("double", VectorCoordKind::Float64),
    ];

    /// The header grammar, as every message spells it.
    pub(super) const SYNTAX: &'static str = "vector{coordinateType:TYPE,dimensions:N}";

    fn kind(token: &str) -> Option<VectorCoordKind> {
        Self::KINDS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(token))
            .map(|(_, kind)| *kind)
    }

    fn kind_name(coord: VectorCoordKind) -> &'static str {
        Self::KINDS
            .iter()
            .find(|(_, kind)| *kind == coord)
            .map_or_else(|| coord.canonical_name(), |(name, _)| name)
    }

    /// Parse `vector{coordinateType:float,dimensions:3}` (keys in either
    /// order, spaces allowed). Both keys are required.
    pub(super) fn parse(token: &str) -> Result<Self, String> {
        let names: Vec<&str> = Self::KINDS.iter().map(|(name, _)| *name).collect();
        let usage = &format!(
            "write {} with TYPE one of {}",
            Self::SYNTAX,
            names.join(", ")
        );
        let body = vector_body(token)
            .and_then(|r| r.strip_suffix('}'))
            .ok_or_else(|| format!("a vector type needs its braces: {usage}"))?;
        let (mut coord, mut dimensions) = (None, None);
        for entry in body.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (key, value) = entry
                .split_once(':')
                .ok_or_else(|| format!("'{entry}' is not key:value; {usage}"))?;
            match key.trim().to_ascii_lowercase().as_str() {
                "coordinatetype" => {
                    if coord.is_some() {
                        return Err("coordinateType is given twice".to_string());
                    }
                    coord = Some(Self::kind(value.trim()).ok_or_else(|| {
                        format!(
                            "'{}' is not a vector coordinate type; {usage}",
                            value.trim()
                        )
                    })?);
                }
                "dimensions" => {
                    if dimensions.is_some() {
                        return Err("dimensions is given twice".to_string());
                    }
                    let n: i64 = value
                        .trim()
                        .parse()
                        .map_err(|_| format!("'{}' is not a dimension count", value.trim()))?;
                    dimensions = Some(
                        u16::try_from(n)
                            .ok()
                            .filter(|_| VECTOR_DIMENSION_RANGE.contains(&n))
                            .ok_or_else(|| {
                                format!("dimensions must be {}, not {n}", dimension_range_text())
                            })?,
                    );
                }
                other => return Err(format!("unknown vector key '{other}'; {usage}")),
            }
        }
        match (coord, dimensions) {
            (Some(coord), Some(dimensions)) => Ok(Self { coord, dimensions }),
            _ => Err(format!("a vector type needs both keys; {usage}")),
        }
    }

    /// The header spelling, for reports and messages.
    pub(super) fn label(self) -> String {
        format!(
            "vector{{coordinateType:{},dimensions:{}}}",
            Self::kind_name(self.coord),
            self.dimensions
        )
    }
}

/// What follows the `vector{` head of a type token (the rest of the braces),
/// or `None` when the token is not a vector spelling. The one recognizer:
/// the case-insensitive head is matched on a char boundary, so any cell text
/// is safe to ask.
pub(super) fn vector_body(token: &str) -> Option<&str> {
    let t = token.trim();
    t.get(..6)?.eq_ignore_ascii_case("vector").then_some(())?;
    t[6..].trim_start().strip_prefix('{')
}

/// Whether a type token spells a vector.
pub(super) fn is_vector_token(token: &str) -> bool {
    vector_body(token).is_some()
}

/// One parsed coordinate, before it meets its kind's rules.
#[derive(Clone, Copy)]
enum Num {
    I(i64),
    F(f64),
}

/// A CSV cell's `;`-separated coordinates as a `VECTOR` value.
pub(super) fn from_text(spec: VectorSpec, text: &str) -> Result<Value, String> {
    let nums = text
        .split(ARRAY_DELIMITER)
        .map(|part| {
            let part = part.trim();
            part.parse::<i64>()
                .map(Num::I)
                .or_else(|_| part.parse::<f64>().map(Num::F))
                .map_err(|_| format!("'{part}' is not a number"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    vector_value(spec, &nums)
}

/// A Parquet list cell's numeric elements as a `VECTOR` value.
pub(super) fn from_list(spec: VectorSpec, items: &[Cell]) -> Result<Value, String> {
    let nums = items
        .iter()
        .map(|c| match c {
            Cell::Int(i) => Ok(Num::I(*i)),
            Cell::Float(f) => Ok(Num::F(*f)),
            other => Err(format!(
                "a {} element cannot be a vector coordinate",
                other.kind()
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    vector_value(spec, &nums)
}

/// Build a `VECTOR` value: the length must be the declared dimension, and
/// every coordinate follows the kind's rules (`VectorCoordKind::coerce`:
/// integers within the width, floats rounded to the kind's precision, a
/// non-finite or overflowing value refused).
fn vector_value(spec: VectorSpec, nums: &[Num]) -> Result<Value, String> {
    if nums.len() != usize::from(spec.dimensions) {
        return Err(format!(
            "has {} coordinates, the column declares {}",
            nums.len(),
            spec.dimensions
        ));
    }
    let kind = spec.coord;
    let mut coords: Vec<Coord> = Vec::with_capacity(nums.len());
    for (at, num) in nums.iter().enumerate() {
        let coord = match (*num, kind.is_integer()) {
            (Num::I(i), true) if kind.holds_int(i) => Coord::I(i),
            (Num::I(_), true) => {
                return Err(format!("coordinate {at} is outside {}", spec.label()))
            }
            (Num::I(i), false) => kind.coerce(i as f64).map_err(|e| coord_error(at, e))?,
            (Num::F(f), _) => kind.coerce(f).map_err(|e| coord_error(at, e))?,
        };
        coords.push(coord);
    }
    let packed = VectorCoords::from_coords(kind, coords.into_iter())
        .ok_or_else(|| format!("the coordinates do not fit {}", spec.label()))?;
    Ok(Value::vector(kind, packed))
}

fn coord_error(at: usize, e: CoordError) -> String {
    match e {
        CoordError::NonFinite => format!("coordinate {at} is not finite"),
        CoordError::Overflow => format!("coordinate {at} is outside the coordinate type's range"),
        CoordError::Inexact => format!("coordinate {at} is not exactly representable"),
    }
}
