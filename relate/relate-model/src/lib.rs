//! Relate data model types.
//!
//! Defines the core value type system used throughout Relate,
//! including the `CypherValue` enum that replaces Go's `interface{}`.

pub mod canonical_key;
pub mod identifier;
pub mod name_list;
mod offset;
pub mod point;
pub mod schema;
pub mod serde_value;
pub mod uuid;
pub mod value;
mod vector;
pub mod wire;

pub use indexmap::IndexMap;
pub use schema::{
    Constraint, ConstraintClassification, ConstraintType, EnforcedLabelSite, EntityKind,
};
pub use value::{CoordError, CypherValue, GeometryValue, VectorCoordKind};
pub use vector::coordinates::{dimension_range_text, VectorCoordToken, VECTOR_DIMENSION_RANGE};
pub use vector::coords::{Coord, PackError, VectorCoords, DEFAULT_STORED_VECTOR_KIND};
pub use vector::durable::{decode_durable, decode_durable_bytes, DurableError};
