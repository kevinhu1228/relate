//! The column vocabulary of an import file: neo4j-admin-style headers
//! (`name:type`, `:ID(group)`, `:START_ID(group)`, `:END_ID(group)`,
//! `:LABEL`, `:TYPE`, `:IGNORE`) and the typed cell coercion behind them.

use std::borrow::Cow;
use std::sync::Arc;

use relate_core::temporal::{parse_iso, Temporal};
use relate_core::Value;

mod vector;

use vector::is_vector_token;
pub use vector::VectorSpec;

/// The separator inside an array cell (`tags:string[]`): fixed, so no flag.
pub const ARRAY_DELIMITER: char = ';';

/// The labels a group's `TAG` names (`A:B`), in order: the one place the tag
/// is split.
pub(crate) fn group_labels(tag: &str) -> impl Iterator<Item = &str> {
    tag.split(':').filter(|l| !l.is_empty())
}

/// An id group's text: the unnamed group prints as empty — the one place
/// that rule lives.
pub(crate) fn group_text(g: &Option<String>) -> &str {
    g.as_deref().unwrap_or("")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    /// A Parquet timestamp or date, already a typed temporal value.
    Temporal(Temporal),
    /// A Parquet list or fixed-size list of numbers (an embedding).
    List(Vec<Cell>),
}

impl Cell {
    /// The property type a scalar cell has (`None`: a null, a list, or a
    /// temporal the import does not store): the one Cell-to-type mapping.
    pub fn prop_type(&self) -> Option<PropType> {
        match self {
            Self::Str(_) => Some(PropType::String),
            Self::Int(_) => Some(PropType::Int),
            Self::Float(_) => Some(PropType::Float),
            Self::Bool(_) => Some(PropType::Bool),
            Self::Temporal(t) => PropType::of_temporal(t),
            Self::Null | Self::List(_) => None,
        }
    }

    /// The cell's text, for a property read as a string (`None`: a null or
    /// a list).
    pub fn text(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Str(s) => Some(Cow::Borrowed(s)),
            Self::Int(i) => Some(Cow::Owned(i.to_string())),
            Self::Float(f) => Some(Cow::Owned(f.to_string())),
            Self::Bool(b) => Some(Cow::Owned(b.to_string())),
            Self::Temporal(t) => Some(Cow::Owned(t.iso_string())),
            Self::Null | Self::List(_) => None,
        }
    }

    /// The value's kind, for messages.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::List(_) => "list",
            Self::Str(_) => "string",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Bool(_) => "boolean",
            Self::Temporal(t) => PropType::of_temporal(t).map_or("temporal", PropType::name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropType {
    String,
    Int,
    Float,
    Bool,
    Date,
    LocalDateTime,
    DateTime,
    /// A fixed-size numeric vector (`name:vector{coordinateType:T,dimensions:N}`).
    Vector(VectorSpec),
}

impl PropType {
    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "boolean",
            Self::Date => "date",
            Self::LocalDateTime => "localdatetime",
            Self::DateTime => "datetime",
            Self::Vector(_) => "vector",
        }
    }

    /// The type's full spelling: [`Self::name`], and for a vector its
    /// declared coordinate type and dimensions.
    pub fn label(self) -> String {
        match self {
            Self::Vector(spec) => spec.label(),
            other => other.name().to_string(),
        }
    }

    /// The type a temporal value is stored as: the three forms an import
    /// stores (see `storable`); `None` for every other temporal.
    pub fn of_temporal(t: &Temporal) -> Option<Self> {
        match t {
            Temporal::Date(_) => Some(Self::Date),
            Temporal::LocalDateTime(_) => Some(Self::LocalDateTime),
            Temporal::DateTime { .. } => Some(Self::DateTime),
            Temporal::CivilDate { .. }
            | Temporal::CivilDateTime { .. }
            | Temporal::CivilZoned(_)
            | Temporal::LocalTime(_)
            | Temporal::Time { .. }
            | Temporal::Duration { .. } => None,
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "string" => Some(Self::String),
            "int" | "long" | "short" | "byte" | "integer" => Some(Self::Int),
            "float" | "double" => Some(Self::Float),
            "boolean" | "bool" => Some(Self::Bool),
            "date" => Some(Self::Date),
            "localdatetime" => Some(Self::LocalDateTime),
            "datetime" => Some(Self::DateTime),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    Id(Option<String>),
    StartId(Option<String>),
    EndId(Option<String>),
    Label,
    Type,
    Prop,
    Ignore,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub role: Role,
    /// The property name (empty for a role column with no property).
    pub name: String,
    /// `None` = infer from the sampled values.
    pub ty: Option<PropType>,
    pub array: bool,
}

impl Column {
    /// The column's property type: its declared or resolved type, string
    /// when it has none — the one place that default lives.
    pub fn prop_type(&self) -> PropType {
        self.ty.unwrap_or(PropType::String)
    }
}

/// The role a type token names (`ID`, `START_ID`, `END_ID`, `LABEL`, `TYPE`,
/// `IGNORE`, any case), carrying the id group: the one place the role
/// vocabulary is spelled.
fn role_of(token: &str, group: Option<String>) -> Option<Role> {
    Some(match token.to_ascii_uppercase().as_str() {
        "ID" => Role::Id(group),
        "START_ID" => Role::StartId(group),
        "END_ID" => Role::EndId(group),
        "LABEL" => Role::Label,
        "TYPE" => Role::Type,
        "IGNORE" => Role::Ignore,
        _ => return None,
    })
}

/// Parse one header field. The error names the fix.
pub fn parse_column(field: &str) -> Result<Column, String> {
    let field = field.trim();
    let Some((name, spec)) = field.split_once(':') else {
        return Ok(Column {
            role: Role::Prop,
            name: field.to_string(),
            ty: None,
            array: false,
        });
    };
    let (token, group) = match spec.trim().split_once('(') {
        Some((t, rest)) => (
            t,
            Some(
                rest.strip_suffix(')')
                    .ok_or_else(|| {
                        format!("'{field}' is missing a closing ')' after the id group")
                    })?
                    .to_string(),
            ),
        ),
        None => (spec.trim(), None),
    };
    if let Some(role) = role_of(token, group.clone()) {
        let is_id = matches!(role, Role::Id(_) | Role::StartId(_) | Role::EndId(_));
        if group.is_some() && !is_id {
            return Err(format!(
                "'{field}': only ID, START_ID and END_ID take a group"
            ));
        }
        return Ok(Column {
            role,
            name: name.to_string(),
            ty: None,
            array: false,
        });
    }
    let (base, array) = match token.strip_suffix("[]") {
        Some(base) => (base, true),
        None => (token, false),
    };
    let ty = if is_vector_token(base) {
        if array {
            return Err(format!("'{field}': a vector is not an array type"));
        }
        PropType::Vector(VectorSpec::parse(base).map_err(|e| format!("'{field}': {e}"))?)
    } else {
        PropType::parse(base).ok_or_else(|| {
            format!(
                "'{field}': unsupported type '{token}'; use string, int, float, boolean \
                 (append [] for an array) or a :ID/:START_ID/:END_ID/:LABEL/:TYPE role"
            )
        })?
    };
    if name.is_empty() {
        return Err(format!(
            "'{field}': a typed property needs a name before ':'"
        ));
    }
    Ok(Column {
        role: Role::Prop,
        name: name.to_string(),
        ty: Some(ty),
        array,
    })
}

/// A first row is a header iff some field carries a role or a known type.
pub fn looks_like_header(fields: &[String]) -> bool {
    fields.iter().any(|f| {
        f.split_once(':').is_some_and(|(_, spec)| {
            let token = spec.trim().split_once('(').map_or(spec.trim(), |(t, _)| t);
            let token = token.strip_suffix("[]").unwrap_or(token);
            is_vector_token(token)
                || role_of(token, None).is_some()
                || PropType::parse(token).is_some()
        })
    })
}

/// The type the sampled non-empty values agree on; strings otherwise.
pub fn infer<'a>(samples: impl Iterator<Item = &'a str>) -> PropType {
    let (mut int, mut float, mut boolean, mut any) = (true, true, true, false);
    for s in samples.filter(|s| !s.is_empty()) {
        any = true;
        int &= s.trim().parse::<i64>().is_ok();
        float &= s.trim().parse::<f64>().is_ok();
        boolean &= parse_bool(s).is_some();
    }
    match (any, int, float, boolean) {
        (true, true, _, _) => PropType::Int,
        (true, _, true, _) => PropType::Float,
        (true, _, _, true) => PropType::Bool,
        _ => PropType::String,
    }
}

/// Coerce one cell to a property value. `Ok(None)` = absent (empty cell).
pub fn coerce(cell: &Cell, ty: PropType, array: bool) -> Result<Option<Value>, String> {
    match cell {
        Cell::Null => Ok(None),
        Cell::Str(s) if s.is_empty() => Ok(None),
        Cell::Str(s) if array => {
            let items = s
                .split(ARRAY_DELIMITER)
                .map(|part| scalar(&Cell::Str(part.to_string()), ty))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(Value::List(Arc::new(items))))
        }
        other => scalar(other, ty).map(Some),
    }
}

/// The one boolean vocabulary, shared by inference and coercion.
fn parse_bool(s: &str) -> Option<bool> {
    match s.trim() {
        "true" | "TRUE" | "True" => Some(true),
        "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// The temporal forms an import stores: a calendar date, a local datetime,
/// or an instant with a fixed offset (a `Z` zone is the zero offset). A
/// far-year form or a named time zone is refused rather than narrowed.
fn storable(t: Temporal) -> Result<Temporal, String> {
    match t {
        Temporal::Date(_) | Temporal::LocalDateTime(_) => Ok(t),
        Temporal::DateTime {
            utc,
            offset,
            zone: None,
        } => Ok(Temporal::DateTime {
            utc,
            offset,
            zone: None,
        }),
        Temporal::DateTime {
            utc,
            offset: 0,
            zone: Some(z),
        } if z == "Z" => Ok(Temporal::DateTime {
            utc,
            offset: 0,
            zone: None,
        }),
        other => Err(format!(
            "{} is not importable: use a date, a local datetime or a datetime with a fixed offset (no named zone, years within ±262142)",
            other.iso_string()
        )),
    }
}

fn scalar(cell: &Cell, ty: PropType) -> Result<Value, String> {
    let bad = |what: &str, s: &str| format!("'{s}' is not a valid {what}");
    match (cell, ty) {
        (Cell::Str(s), PropType::Int) => {
            s.trim().parse().map(Value::Int).map_err(|_| bad("int", s))
        }
        (Cell::Str(s), PropType::Float) => s
            .trim()
            .parse()
            .map(Value::Float)
            .map_err(|_| bad("float", s)),
        (Cell::Str(s), PropType::Bool) => parse_bool(s)
            .map(Value::Bool)
            .ok_or_else(|| bad("boolean", s)),
        (Cell::Int(i), PropType::Int) => Ok(Value::Int(*i)),
        (Cell::Int(i), PropType::Float) => {
            let f = *i as f64;
            // exact when the float converts back to the same integer (i128:
            // `f as i64` saturates at the top of the range)
            if f as i128 == i128::from(*i) {
                Ok(Value::Float(f))
            } else {
                Err(format!("{i} is not exactly representable as a float"))
            }
        }
        (Cell::Float(f), PropType::Float) => Ok(Value::Float(*f)),
        (Cell::Bool(b), PropType::Bool) => Ok(Value::Bool(*b)),
        (Cell::Str(s), PropType::Date) => temporal_text(s, "date", ty),
        (Cell::Str(s), PropType::LocalDateTime) => temporal_text(s, "localdatetime", ty),
        (Cell::Str(s), PropType::DateTime) => temporal_text(s, "datetime", ty),
        (Cell::Str(s), PropType::Vector(spec)) => vector::from_text(spec, s),
        (Cell::List(items), PropType::Vector(spec)) => vector::from_list(spec, items),
        (Cell::List(_), _) => Err(format!(
            "a list column must be declared as {}, not {}",
            VectorSpec::SYNTAX,
            ty.name()
        )),
        (cell, PropType::String) => cell
            .text()
            .map(|text| Value::String(Arc::from(&*text)))
            .ok_or_else(|| cannot_read(cell, ty)),
        (Cell::Temporal(t), want) if PropType::of_temporal(t) == Some(want) => {
            Ok(Value::Temporal(t.clone()))
        }
        (cell, ty) => Err(cannot_read(cell, ty)),
    }
}

fn cannot_read(cell: &Cell, ty: PropType) -> String {
    format!("a {} value cannot be read as {}", cell.kind(), ty.name())
}

/// ISO-8601 text as one of the stored temporal forms. `kind` is the word
/// the engine's parser takes for `ty`.
fn temporal_text(text: &str, kind: &str, ty: PropType) -> Result<Value, String> {
    let parsed =
        parse_iso(kind, text).map_err(|e| format!("'{text}' is not a valid {}: {e}", ty.name()))?;
    storable(parsed).map(Value::Temporal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_roles_groups_types_and_arrays() {
        let c = parse_column("id:ID(City)").unwrap();
        assert_eq!(
            (c.role, c.name.as_str()),
            (Role::Id(Some("City".into())), "id")
        );
        assert_eq!(
            parse_column(":START_ID(Person)").unwrap().role,
            Role::StartId(Some("Person".into()))
        );
        let tags = parse_column("tags:string[]").unwrap();
        assert!(tags.array && tags.ty == Some(PropType::String));
        assert_eq!(parse_column("age:long").unwrap().ty, Some(PropType::Int));
        assert!(parse_column("when:duration")
            .unwrap_err()
            .contains("unsupported type"));
    }

    #[test]
    fn vector_headers_parse_in_either_key_order_and_refuse_the_rest() {
        let c = parse_column("emb:vector{dimensions: 3, coordinateType: Double}").unwrap();
        let PropType::Vector(spec) = c.ty.unwrap() else {
            panic!("not a vector")
        };
        assert_eq!((c.name.as_str(), spec.dimensions), ("emb", 3));
        assert_eq!(spec.label(), "vector{coordinateType:double,dimensions:3}");
        for bad in [
            "emb:vector",
            "emb:vector{dimensions:0,coordinateType:int}",
            "emb:vector{coordinateType:int}",
            "emb:vector{coordinateType:float16,dimensions:4}",
            "emb:vector{coordinateType:int,coordinateType:long,dimensions:4}",
            "emb:vector{coordinateType:int,dimensions:4,dimensions:5}",
            "emb:vector{coordinateType:int,dimensions:4}[]",
            ":vector{coordinateType:int,dimensions:4}",
        ] {
            assert!(parse_column(bad).is_err(), "{bad}");
        }
        assert!(looks_like_header(&[
            "x:vector{coordinateType:int,dimensions:2}".to_string()
        ]));
        // case-insensitive head, parsed the same way it is recognized
        assert!(parse_column("e:Vector{coordinateType:int,dimensions:2}").is_ok());
        // any cell text is safe to ask: a multi-byte char straddling the head
        assert!(!looks_like_header(&["a:日本語日本語".to_string()]));
    }

    #[test]
    fn header_detection_needs_a_role_or_type() {
        let row = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(looks_like_header(&row(&[":START_ID(A)", ":END_ID(B)"])));
        assert!(looks_like_header(&row(&["name:string"])));
        assert!(!looks_like_header(&row(&["0", "1"])));
    }

    #[test]
    fn inference_and_coercion() {
        assert_eq!(infer(["1", "2", ""].into_iter()), PropType::Int);
        assert_eq!(infer(["1", "2.5"].into_iter()), PropType::Float);
        assert_eq!(infer(["true", "false"].into_iter()), PropType::Bool);
        assert_eq!(infer(["1", "x"].into_iter()), PropType::String);
        assert_eq!(
            coerce(&Cell::Str("a;b".into()), PropType::String, true)
                .unwrap()
                .unwrap(),
            Value::List(Arc::new(vec![
                Value::String("a".into()),
                Value::String("b".into())
            ]))
        );
        assert!(coerce(&Cell::Str("x".into()), PropType::Int, false).is_err());
        // integer cells read as float must be exact, including at the top of the range
        assert!(coerce(&Cell::Int(i64::MAX), PropType::Float, false).is_err());
        assert!(coerce(&Cell::Int(1 << 53), PropType::Float, false).is_ok());
        assert_eq!(
            coerce(&Cell::Float(1.5), PropType::String, false)
                .unwrap()
                .unwrap(),
            Value::String("1.5".into())
        );
        assert_eq!(
            coerce(&Cell::Str(String::new()), PropType::Int, false).unwrap(),
            None
        );
    }
}
