//! The statically-known argument-kind vocabulary and the declared-return
//! table the reference engine's semantic analysis reads: the
//! [`StaticArgKind`] lattice (a list decorated with its uniform element
//! kind, the three entity kinds a pattern binds, the fixed call-declared
//! kinds, the caller-parameter shapes); the declared returns read it from
//! [`crate::declared_return`]. The
//! per-builtin argument signature table — the rows judging these kinds
//! — lives in the private sibling [`crate::static_input_table`], whose
//! public surface ([`static_input_signature`], [`static_input_rejection`])
//! re-exports through this module: one public path for the whole
//! statically-typed-input surface.
//!
//! The reference engine's contract, and the deliberate holes: a
//! statically-known argument of a refused kind is the compile-time
//! `SyntaxError` `Type mismatch: expected <Expected> but was <Actual>`
//! (22G03) whether or not a row ever reaches the call, while an argument
//! only a row decides (a property read) keeps the runtime type error.
//! Live Neo4j 2026.10.1 answers every row in these tables that way.
//! The argument-decided returns are typed: a list's element through
//! [`crate::declared_return`] (`head([1])` is `Integer`) and the `collect`
//! aggregate's decorated list through [`StaticArgKind::collect_of`].
//! What the reference engine types but these tables deliberately do not
//! (each an honest under-approximation, answered per row instead): the
//! other argument-shape-dependent returns (`elementId(n)`, `reverse(n)`)
//! and union-reducing expressions (`coalesce(1, 2)`, `CASE`); and a
//! quantifier or comprehension's bound element (`any(x IN [1] WHERE
//! toUpper(x))` is refused live during semantic analysis).

use crate::literal::LiteralValueKind;
use crate::temporal::TemporalKind;
use crate::Value;

/// The statically-known kind of a builtin call's argument — the vocabulary
/// the input table judges and the mismatch sentences render: the seven
/// literal kinds (a list carrying its uniform element kind when the
/// statement text decides it), the three entity kinds a pattern binds, the
/// fixed call-declared kinds (the temporal six, a point, a vector), and
/// the one caller-parameter shape the reference types as a union (a map
/// value: Bolt cannot distinguish it from a node or a relationship, so
/// live's sentence names the union).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum StaticArgKind {
    Null,
    Boolean,
    Integer,
    Float,
    String,
    /// A list; the payload is the uniform element kind when it is
    /// statically known — `None` for heterogeneous or unknown elements,
    /// and for every caller-parameter list (live renders those
    /// `List<T>`).
    List(Option<Box<StaticArgKind>>),
    Map,
    Node,
    Relationship,
    Path,
    Point,
    Vector,
    Uuid,
    Temporal(TemporalKind),
    /// A caller parameter's map value — the reference engine types it as
    /// the `MAP | NODE | RELATIONSHIP` union, admitting wherever any
    /// member admits (live: `labels($p)` with a map value answers at
    /// runtime) and naming the union when refusing (`toUpper($p)`).
    MapLikeParam,
}

impl StaticArgKind {
    /// The kind of a value the statement text or a plan-cache placeholder
    /// spells: the literal kinds for the literals, the entity, temporal
    /// and point kinds a folded value carries, and a list decorated with
    /// its uniform element kind. `None` never arises — every `Value` maps.
    pub fn of_literal_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Boolean,
            Value::Int(_) => Self::Integer,
            Value::Float(_) => Self::Float,
            Value::String(_) => Self::String,
            Value::Map(_) => Self::Map,
            Value::Node(_) => Self::Node,
            Value::Relationship(_) => Self::Relationship,
            Value::Path(_) => Self::Path,
            Value::Point(_) => Self::Point,
            Value::Temporal(temporal) => Self::Temporal(temporal.kind()),
            Value::Uuid(_) => Self::Uuid,
            // A byte array is typed as a list of integers (ADR-0327); an
            // empty one is the empty list.
            Value::Bytes(bytes) if bytes.is_empty() => Self::List(None),
            Value::Bytes(_) => Self::List(Some(Box::new(Self::Integer))),
            Value::Vector { .. } => Self::Vector,
            Value::List(items) => Self::of_list_items(items),
        }
    }

    /// The kind a caller-supplied parameter value carries — the
    /// reference's parameter typing: the element kinds of a parameter
    /// list are not part of its static type (`List<T>`), a map value
    /// carries the [`Self::MapLikeParam`] union, and a byte array
    /// carries no static type at all — live 2026.10.1 answers
    /// `toUpper($p)` with a bytes parameter only at runtime (its message
    /// naming `ByteArray`), so `None` leaves the argument to the runtime.
    /// The parameter typing never carries element kinds; a byte array
    /// the *statement text* spells is the one place they appear (ADR-0327
    /// types it a list of integers — [`Self::of_literal_value`]).
    pub fn of_param_value(value: &Value) -> Option<Self> {
        match value {
            Value::List(_) => Some(Self::List(None)),
            Value::Map(_) => Some(Self::MapLikeParam),
            // Live answers a byte-array parameter per row (probe
            // 2026-12-04: `toUpper($p)` runtime 22N38 naming `ByteArray`,
            // `size($p)`/`head($p)` answering), so it pins no static kind.
            Value::Bytes(_) => None,
            other => Some(Self::of_literal_value(other)),
        }
    }

    /// A list's kind from its items: uniformly one kind (null included —
    /// `[null]` is a list of nulls) decorates the list; anything
    /// heterogeneous leaves the elements unknown. Public as the one
    /// items→kind derivation for consumers that already hold the
    /// resolved items — the planner's hit veto classifies an UNWIND
    /// source's elements from its resolved list.
    pub fn of_list_items(items: &[Value]) -> Self {
        Self::List(Self::uniform_element(
            items
                .iter()
                .map(|value| Some(Self::of_literal_value(value))),
        ))
    }

    /// The uniform-element fold — the one items→element-kind derivation,
    /// stated once over resolved kinds: a run whose items are all
    /// decided (`Some`) and all one kind decorates the list with that
    /// kind; an empty run, an undecided item, or a mixed run leaves the
    /// elements unknown (`None`). [`Self::of_list_items`] folds a
    /// resolved value slice through it; the front's list-literal
    /// resolution folds its per-item resolutions through the same one
    /// rule.
    pub fn uniform_element(mut kinds: impl Iterator<Item = Option<Self>>) -> Option<Box<Self>> {
        // An empty run, or a first item whose kind is undecided: the
        // elements stay unknown.
        let first = match kinds.next() {
            None | Some(None) => return None,
            Some(Some(kind)) => kind,
        };
        kinds
            .all(|kind| kind.is_some_and(|kind| kind == first))
            .then(|| Box::new(first))
    }

    /// The `collect` aggregate's return over its argument's decided kind:
    /// a list decorated with that kind, element-less for an undecided or
    /// null argument (the reference renders both `List<T>`).
    pub fn collect_of(element: Option<Self>) -> Self {
        Self::List(element.filter(|kind| *kind != Self::Null).map(Box::new))
    }

    /// A list kind's uniform element — `None` for every other kind and
    /// for an element-less list — the one element extractor the
    /// hit-veto folds' candidate reads spell, beside the one fold
    /// ([`Self::uniform_element`]) that builds the decoration.
    pub fn element(&self) -> Option<&Self> {
        match self {
            Self::List(Some(element)) => Some(element),
            _ => None,
        }
    }

    /// The element-decorated list this kind is — [`Self::element`]'s
    /// inverse, the one decoration the hit-veto folds spell.
    pub fn decorated(self) -> Self {
        Self::List(Some(Box::new(self)))
    }

    /// The literal-kind correspondence — the one statement of the
    /// six-way mapping both directions read: the literal kinds map
    /// exactly, a list maps as the plain kind (its elements are never the
    /// operator lattice's to decide), and every runtime-only kind — the
    /// entities, the temporals, the point, the vector, the UUID, the
    /// parameter-union shape — answers `None`. [`Self::camel_name`]'s
    /// literal half and the front's operator-lattice projection read this
    /// table; [`Self::from`] is its inverse.
    pub fn literal_kind(&self) -> Option<LiteralValueKind> {
        Some(match self {
            Self::Null => LiteralValueKind::Null,
            Self::Boolean => LiteralValueKind::Boolean,
            Self::Integer => LiteralValueKind::Integer,
            Self::Float => LiteralValueKind::Float,
            Self::String => LiteralValueKind::String,
            Self::List(_) => LiteralValueKind::List,
            Self::Map => LiteralValueKind::Map,
            Self::Node
            | Self::Relationship
            | Self::Path
            | Self::Point
            | Self::Vector
            | Self::Uuid
            | Self::Temporal(_)
            | Self::MapLikeParam => return None,
        })
    }

    /// The CamelCase sentence name live's `Type mismatch: … but was
    /// <Type>` sentences render for the kind — the literal kinds through
    /// the one correspondence ([`Self::literal_kind`]) and the
    /// literal-kind table it reads, the temporals through the kind's own
    /// table, and the element-decorated list and the parameter-union
    /// shapes stated once here.
    pub fn camel_name(&self) -> String {
        // A list renders its element decoration — the one literal kind
        // whose sentence name is not the plain literal name.
        if let Self::List(element) = self {
            return match element {
                // Live renders a statically-known element inside the
                // brackets (`List<Integer>`, `List<String>`, `List<Node>`)
                // and the unknown element as the type parameter
                // (`List<T>`).
                Some(element) => format!("List<{}>", element.camel_name()),
                None => "List<T>".into(),
            };
        }
        // Every other literal kind renders through the one correspondence.
        if let Some(literal) = self.literal_kind() {
            return literal.camel_name().into();
        }
        match self {
            Self::Node => crate::typename::NODE_CAMEL_NAME.into(),
            Self::Relationship => crate::typename::RELATIONSHIP_CAMEL_NAME.into(),
            Self::Path => crate::typename::PATH_CAMEL_NAME.into(),
            Self::Point => crate::typename::POINT_CAMEL_NAME.into(),
            Self::Vector => crate::typename::VECTOR_CAMEL_NAME.into(),
            Self::Uuid => crate::typename::UUID_CAMEL_NAME.into(),
            Self::Temporal(kind) => kind.camel_name().into(),
            Self::MapLikeParam => "Map, Node or Relationship".into(),
            // The literal kinds answered above — the list in the first
            // arm, the rest through the correspondence; this arm exists
            // only so a new kind variant fails this match at compile time
            // instead of silently missing a name. The invariant is those
            // returns, never this arm.
            Self::Null
            | Self::Boolean
            | Self::Integer
            | Self::Float
            | Self::String
            | Self::Map
            | Self::List(_) => unreachable!("the literal kinds answer through literal_kind"),
        }
    }

    /// The property-domain candidates enumeration — the 25 list kinds a
    /// `collect()` over a property read could answer, in the reference's
    /// probed order and spelling (live 2026.10.2): every scalar value
    /// kind a property can hold as `List<…>` — `Number` the reference's
    /// own union name among them — then each kind but `Vector` nested
    /// one more level; the reference lists no `List<Map>` and no
    /// `List<List<Vector>>`. The one canonical spelling of the
    /// enumeration, rendered only through
    /// [`Self::property_domain_candidates`].
    const PROPERTY_DOMAIN_CANDIDATES: [&str; 25] = [
        "List<Boolean>",
        "List<Float>",
        "List<Integer>",
        "List<Number>",
        "List<Point>",
        "List<String>",
        "List<Duration>",
        "List<Date>",
        "List<Time>",
        "List<LocalTime>",
        "List<LocalDateTime>",
        "List<DateTime>",
        "List<Vector>",
        "List<List<Boolean>>",
        "List<List<Float>>",
        "List<List<Integer>>",
        "List<List<Number>>",
        "List<List<Point>>",
        "List<List<String>>",
        "List<List<Duration>>",
        "List<List<Date>>",
        "List<List<Time>>",
        "List<List<LocalTime>>",
        "List<List<LocalDateTime>>",
        "List<List<DateTime>>",
    ];

    /// The candidates enumeration as the reference's mismatch sentence
    /// renders it: entries joined `, `, the last by ` or ` — the
    /// rendering a `collect()` whose argument is a property read
    /// carries, where an unbounded argument (a parameter, null —
    /// [`Self::collect_of`]) renders the element-less `List<T>`
    /// (probed live 2026.10.2: `collect(n.x) * 2` answers with this
    /// listing, `collect($p)` with `List<T>`).
    pub fn property_domain_candidates() -> String {
        match Self::PROPERTY_DOMAIN_CANDIDATES.split_last() {
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
            None => unreachable!("the candidates enumeration is never empty"),
        }
    }

    /// Whether `accepts` admits this kind — the one membership rule every
    /// plain slot reads: a list matches an accepted `List` row by class
    /// (the element decoration never gates a plain membership), the
    /// parameter-map union admits wherever any of its members does, and
    /// every other kind compares exactly. `pub(in crate)` for the
    /// signature table's decision reader
    /// (`crate::static_input_table::static_input_rejection`), the one
    /// caller outside this module.
    pub(crate) fn admitted_by(&self, accepts: &[Self]) -> bool {
        match self {
            Self::List(_) => accepts.iter().any(|a| matches!(a, Self::List(_))),
            Self::MapLikeParam => accepts
                .iter()
                .any(|a| matches!(a, Self::Map | Self::Node | Self::Relationship)),
            other => accepts.contains(other),
        }
    }
}

/// The inverse of [`StaticArgKind::literal_kind`] — the kind a
/// literal-kind answer carries; a list answer never knows its elements.
impl From<LiteralValueKind> for StaticArgKind {
    fn from(kind: LiteralValueKind) -> Self {
        match kind {
            LiteralValueKind::Null => Self::Null,
            LiteralValueKind::Boolean => Self::Boolean,
            LiteralValueKind::Integer => Self::Integer,
            LiteralValueKind::Float => Self::Float,
            LiteralValueKind::String => Self::String,
            LiteralValueKind::List => Self::List(None),
            LiteralValueKind::Map => Self::Map,
        }
    }
}

// The signature table (row model, slot constants, rows and the one
// decision reader) lives in the private sibling `static_input_table`;
// its public surface re-exports through this module — the table's one
// public path.
pub use crate::static_input_table::{
    static_input_rejection, static_input_signature, static_input_signatures,
    static_path_element_rejection, StaticInputSignature,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_of(value: &Value) -> StaticArgKind {
        StaticArgKind::of_literal_value(value)
    }

    fn list(values: Vec<Value>) -> Value {
        Value::List(values.into())
    }

    /// Every family the live probes verified resolves, with its arity
    /// bounds and one pinned expected phrase per family shape.
    #[test]
    fn the_live_verified_families_carry_their_signatures() {
        for (name, min, max) in [
            ("toupper", 1, 1),
            ("lower", 1, 1),
            ("char_length", 1, 1),
            ("trim", 1, 3),
            ("ltrim", 1, 2),
            ("btrim", 1, 2),
            ("normalize", 1, 2),
            ("split", 2, 2),
            ("left", 2, 2),
            ("right", 2, 2),
            ("substring", 2, 3),
            ("replace", 3, 4),
            ("size", 1, 1),
            ("abs", 1, 1),
            ("sign", 1, 1),
            ("sqrt", 1, 1),
            ("ceil", 1, 1),
            ("floor", 1, 1),
            ("round", 1, 3),
            ("head", 1, 1),
            ("tail", 1, 1),
            ("labels", 1, 1),
            ("startnode", 1, 1),
            ("endnode", 1, 1),
            ("nodes", 1, 1),
            ("relationships", 1, 1),
            ("tointeger", 1, 1),
            ("toboolean", 1, 1),
            ("isempty", 1, 1),
        ] {
            let signature = static_input_signature(name)
                .unwrap_or_else(|| panic!("{name} has no signature row"));
            assert_eq!(
                (signature.min_args, signature.max_args),
                (min, max),
                "{name}"
            );
            assert!(*name == name.to_ascii_lowercase(), "{name}");
        }
        // The lookup is exact over lower-case names.
        assert!(static_input_signature("toUpper").is_none());
        assert!(static_input_signature("reverse").is_none());
        assert!(static_input_signature("timestamp").is_none());
        // A count outside the bounds is the arity rule's, never the
        // table's (live: `bTrim(1, 2, 3)` is "Too many parameters").
        let btrim = static_input_signature("btrim").expect("btrim");
        assert!(!btrim.judges_count(3));
        assert!(btrim.judges_count(2));
    }

    /// The rejection decisions the live probes pin: the numeric
    /// subsumption, the list policies, the union admission, the
    /// element-decorated split rule (a uniform Null deferring — null
    /// propagates, live: `split('a', [null])` is null), and the
    /// toInteger/toBoolean list hole.
    #[test]
    fn rejection_decisions_match_the_live_answers() {
        let sqrt = static_input_signature("sqrt").expect("sqrt");
        // An integer admits (live: `sqrt(4)` = 2.0); the sentence still
        // names Float.
        assert_eq!(
            static_input_rejection(sqrt, 0, &kind_of(&Value::Int(4))),
            None
        );
        assert_eq!(
            static_input_rejection(sqrt, 0, &kind_of(&Value::String("a".into()))),
            Some("Float")
        );
        let abs = static_input_signature("abs").expect("abs");
        assert_eq!(
            static_input_rejection(abs, 0, &kind_of(&Value::String("a".into()))),
            Some("Float or Integer")
        );
        // toInteger/toBoolean: the list hole defers, every other refused
        // kind rejects, and both temporals and entities refuse.
        let to_integer = static_input_signature("tointeger").expect("tointeger");
        assert_eq!(
            static_input_rejection(to_integer, 0, &kind_of(&list(vec![Value::Int(1)]))),
            None
        );
        assert_eq!(
            static_input_rejection(to_integer, 0, &kind_of(&Value::Map(Default::default()))),
            Some("Boolean, Float, Integer or String")
        );
        let to_boolean = static_input_signature("toboolean").expect("toboolean");
        assert_eq!(
            static_input_rejection(to_boolean, 0, &kind_of(&Value::Bool(true))),
            None
        );
        // split's delimiter: the uniform string element admits, the
        // uniform integer element refuses, unknown elements defer — and
        // a uniform NULL defers too (null propagates, the runtime
        // answers: live `split('a', [null])` is null).
        let split = static_input_signature("split").expect("split");
        let strings = kind_of(&list(vec![Value::String("a".into())]));
        let integers = kind_of(&list(vec![Value::Int(1)]));
        let mixed = kind_of(&list(vec![Value::Int(1), Value::String("a".into())]));
        let nulls = kind_of(&list(vec![Value::Null, Value::Null]));
        assert_eq!(static_input_rejection(split, 1, &strings), None);
        assert_eq!(
            static_input_rejection(split, 1, &integers),
            Some("String or List<String>")
        );
        assert_eq!(static_input_rejection(split, 1, &mixed), None);
        assert_eq!(static_input_rejection(split, 1, &nulls), None);
        // The parameter shapes: the map union admits where a member does
        // (labels) and refuses naming the union (toUpper).
        let labels = static_input_signature("labels").expect("labels");
        assert_eq!(
            static_input_rejection(labels, 0, &StaticArgKind::MapLikeParam),
            None
        );
        let toupper = static_input_signature("toupper").expect("toupper");
        assert_eq!(
            static_input_rejection(toupper, 0, &StaticArgKind::MapLikeParam),
            Some("String")
        );
        // isEmpty: an entity admits statically (the runtime answers), a
        // temporal refuses.
        let is_empty = static_input_signature("isempty").expect("isempty");
        assert_eq!(
            static_input_rejection(is_empty, 0, &StaticArgKind::Node),
            None
        );
        assert_eq!(
            static_input_rejection(is_empty, 0, &StaticArgKind::Temporal(TemporalKind::Date)),
            Some("Map, Node, Relationship, String or List<T>")
        );
    }

    /// The sentence renderings the live probes pin: the element-decorated
    /// lists, the unknown-element list, the parameter union, and the
    /// agreement with [`crate::camel_value_name`] on every shared kind.
    #[test]
    fn sentence_names_render_lives_spellings() {
        assert_eq!(
            kind_of(&list(vec![Value::Int(1)])).camel_name(),
            "List<Integer>"
        );
        assert_eq!(
            kind_of(&list(vec![Value::String("a".into())])).camel_name(),
            "List<String>"
        );
        assert_eq!(StaticArgKind::List(None).camel_name(), "List<T>");
        assert_eq!(
            StaticArgKind::MapLikeParam.camel_name(),
            "Map, Node or Relationship"
        );
        assert_eq!(
            StaticArgKind::Temporal(TemporalKind::LocalDateTime).camel_name(),
            "LocalDateTime"
        );
        // The shared kinds render exactly what the value-level sentence
        // table renders, so the two layers cannot drift apart.
        for value in [
            Value::Null,
            Value::Bool(true),
            Value::Int(1),
            Value::Float(1.5),
            Value::String("s".into()),
            Value::Map(Default::default()),
        ] {
            assert_eq!(
                kind_of(&value).camel_name(),
                crate::camel_value_name(&value),
                "{value:?}"
            );
        }
        assert_eq!(
            StaticArgKind::Node.camel_name(),
            crate::camel_value_name(&Value::from_node(crate::Node {
                id: -1,
                labels: std::sync::Arc::new(vec![]),
                properties: crate::PropertyMap::share(std::collections::BTreeMap::new()),
            }))
        );
        // Pin the rendered spellings for the runtime-only kinds and path
        // slots; agreement with `camel_value_name` is structural via the
        // shared constants in `typename`.
        for (kind, expected) in [
            (StaticArgKind::Node, "Node"),
            (StaticArgKind::Relationship, "Relationship"),
            (StaticArgKind::Path, "Path"),
            (StaticArgKind::Point, "Point"),
            (StaticArgKind::Vector, "Vector"),
            (StaticArgKind::Uuid, "UUID"),
        ] {
            assert_eq!(kind.camel_name(), expected, "{kind:?}");
        }
        assert_eq!(crate::path_element_expected_name(0), "Node");
        assert_eq!(crate::path_element_expected_name(1), "Relationship");
    }

    /// The 25-entry property-domain candidates enumeration renders the
    /// probed sentence verbatim (live 2026.10.2: `collect(n.x) * 2`):
    /// every entry in the probed order, joined `, ` with the final
    /// ` or ` — no `List<Map>`, no `List<List<Vector>>`.
    #[test]
    fn the_property_domain_candidates_render_the_probed_sentence() {
        assert_eq!(
            StaticArgKind::property_domain_candidates(),
            "List<Boolean>, List<Float>, List<Integer>, List<Number>, \
             List<Point>, List<String>, List<Duration>, List<Date>, \
             List<Time>, List<LocalTime>, List<LocalDateTime>, \
             List<DateTime>, List<Vector>, List<List<Boolean>>, \
             List<List<Float>>, List<List<Integer>>, List<List<Number>>, \
             List<List<Point>>, List<List<String>>, List<List<Duration>>, \
             List<List<Date>>, List<List<Time>>, List<List<LocalTime>>, \
             List<List<LocalDateTime>> or List<List<DateTime>>"
        );
    }

    /// A parameter value's kind: the element decoration is dropped (live
    /// renders `List<T>`), a map carries the union, and a byte array
    /// carries no static kind at all (live answers it per row).
    #[test]
    fn param_values_carry_the_parameter_typing() {
        assert_eq!(
            StaticArgKind::of_param_value(&list(vec![Value::Int(1)])),
            Some(StaticArgKind::List(None))
        );
        assert_eq!(
            StaticArgKind::of_param_value(&Value::Map(Default::default())),
            Some(StaticArgKind::MapLikeParam)
        );
        assert_eq!(
            StaticArgKind::of_param_value(&Value::Int(1)),
            Some(StaticArgKind::Integer)
        );
        // A byte-array parameter pins no static kind: live answers
        // `toUpper($p)` with a bytes value only at runtime (probe
        // 2026-12-04, its message naming `ByteArray`), while `size($p)`
        // and `head($p)` answer — so the runtime owns it.
        assert_eq!(
            StaticArgKind::of_param_value(&Value::Bytes(vec![1u8].into())),
            None
        );
    }

    /// The literal-kind correspondence is one table both directions read:
    /// the six literal kinds map exactly, a list maps as the plain kind
    /// (the decoration never survives the round trip — a list answer
    /// never knows its elements), and every runtime-only kind answers
    /// `None`; `From` is its inverse.
    #[test]
    fn the_literal_kind_correspondence_is_one_table() {
        for (kind, plain) in [
            (StaticArgKind::Null, StaticArgKind::Null),
            (StaticArgKind::Boolean, StaticArgKind::Boolean),
            (StaticArgKind::Integer, StaticArgKind::Integer),
            (StaticArgKind::Float, StaticArgKind::Float),
            (StaticArgKind::String, StaticArgKind::String),
            (
                StaticArgKind::List(Some(Box::new(StaticArgKind::Integer))),
                StaticArgKind::List(None),
            ),
            (StaticArgKind::Map, StaticArgKind::Map),
        ] {
            assert_eq!(
                kind.literal_kind().map(StaticArgKind::from),
                Some(plain),
                "{kind:?}"
            );
        }
        for kind in [
            StaticArgKind::Node,
            StaticArgKind::Relationship,
            StaticArgKind::Path,
            StaticArgKind::Point,
            StaticArgKind::Vector,
            StaticArgKind::Uuid,
            StaticArgKind::Temporal(TemporalKind::Date),
            StaticArgKind::MapLikeParam,
        ] {
            assert_eq!(kind.literal_kind(), None, "{kind:?}");
        }
    }
}
