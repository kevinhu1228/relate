//! The privilege × write-path matrix: in every read-only mode no write
//! path writes (the access-mode gate, ADR-0742; the handle's write role,
//! ADR-0136). Every write path of the left axis runs in every mode of the
//! top axis and its outcome is pinned; a cell that applied a change is a
//! failure here, never a pinned value.
//!
//! The left axis has one source per kind. Statement forms are the rows
//! of [`STATEMENTS`], and an exhaustive `match` over `relate_ir::Clause`
//! ([`design`]) names every clause kind the planner may call mutating:
//! a new clause kind does not compile until it is classified, and a
//! mutating kind with no statement row fails
//! [`every_mutating_clause_kind_has_a_row`]. Procedure rows come from the
//! registry's own write effect ([`PROCEDURES`] against
//! `BUILTIN_PROCEDURE_SIGNATURES`): a procedure that starts writing with
//! no row here fails [`every_writing_procedure_has_a_row`].
//!
//! Top axis: the three read-only opens (`OpenMode::ReadOnly`, `Follow`,
//! `Ephemeral`, refused by the handle's write role) and the two
//! connection gates (`AccessMode::Read`, a read-only transaction, refused
//! by the plan gate). The store-bytes check covers the two persistent opens
//! (`ReadOnly`, `Follow`); the ephemeral open has no store bytes and the
//! gate modes run on a writable store, so there the check is that the
//! graph is unchanged.
//!
//! Out of scope, listed in the PR: what `EXPLAIN`/`PROFILE`, `SHOW
//! SETTINGS`, statistics procedures and error text reveal under
//! read-only. The safe-mode matrix is its own file.

use std::collections::BTreeSet;
use std::path::Path;

use crate::common;

use common::env_seam;
use common::ontology;
use common::rows::first_column_ints;
use common::store::opts as store_opts;
use common::vault::vault_note;
use relate::test_opts::{following, read_only, writable};
use relate::{AccessMode, Connection, OpenMode, OpenOptions, SnapshotCodecKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    ReadOnlyOpen,
    FollowOpen,
    EphemeralOpen,
    AccessRead,
    ReadTransaction,
}

const MODES: [Mode; 5] = [
    Mode::ReadOnlyOpen,
    Mode::FollowOpen,
    Mode::EphemeralOpen,
    Mode::AccessRead,
    Mode::ReadTransaction,
];

impl Mode {
    /// Refused by the handle's write role (the open modes) rather than
    /// the plan gate.
    fn is_open(self) -> bool {
        matches!(
            self,
            Self::ReadOnlyOpen | Self::FollowOpen | Self::EphemeralOpen
        )
    }

    /// The pin a row falls back to in this mode: the handle's refusal on
    /// an open, the plan gate's otherwise.
    fn refusal_pin(self) -> Pinned {
        if self.is_open() {
            Pinned::HANDLE_REFUSAL
        } else {
            Pinned::GATE_REFUSAL
        }
    }
}

/// The settled outcomes a statement can have in a mode, spelled once:
/// both what a statement was observed to do and what a cell is pinned to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The handle's write role refused it at commit
    /// (`WriteOnReadOnlyAccessDatabase`).
    HandleRefusal,
    /// The plan gate refused it before any work (`Writing in read access
    /// mode not allowed`).
    GateRefusal,
    /// It ran and its effect reports no applied change.
    RanNoEffect,
}

/// What a statement did in a mode.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Observed {
    /// One of the settled outcomes a cell can be pinned to.
    Settled(Outcome),
    /// It ran and applied a change: always a failure.
    RanApplied,
    /// Any other error, by its text.
    Other(String),
}

/// What a cell is pinned to. Never an applied change: that is a failure,
/// not a pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pinned {
    Exactly(Outcome),
    /// Any other error, by a needle of its text.
    ErrorContaining(&'static str),
}

impl Pinned {
    const HANDLE_REFUSAL: Self = Self::Exactly(Outcome::HandleRefusal);
    const GATE_REFUSAL: Self = Self::Exactly(Outcome::GateRefusal);
    const RAN_NO_EFFECT: Self = Self::Exactly(Outcome::RanNoEffect);

    /// Whether `observed` is this pin. An applied change is never a pin:
    /// the caller reports it as a write before it asks.
    fn matches(self, observed: &Observed) -> bool {
        match self {
            Self::Exactly(want) => matches!(observed, Observed::Settled(got) if *got == want),
            Self::ErrorContaining(needle) => {
                matches!(observed, Observed::Other(text) if text.contains(needle))
            }
        }
    }
}

/// The modes a row's exception applies to.
#[derive(Clone, Copy, Debug)]
enum Scope {
    /// The three read-only opens, where the handle's write role decides.
    Opens,
    Only(Mode),
    Everywhere,
}

impl Scope {
    fn covers(self, mode: Mode) -> bool {
        match self {
            Self::Opens => mode.is_open(),
            Self::Only(only) => only == mode,
            Self::Everywhere => true,
        }
    }
}

/// Runs one row, binding `$ontology` when the row says it takes it.
fn run_row(conn: &mut Connection, row: &Row) -> relate::Result<relate::QueryResult> {
    if row.ontology {
        ontology::set_doc(conn, ontology::MOVIES)
    } else {
        conn.query(row.cypher)
    }
}

fn classify(result: relate::Result<relate::QueryResult>) -> Observed {
    match result {
        Ok(r) if r.effect.applied() => Observed::RanApplied,
        Ok(_) => Observed::Settled(Outcome::RanNoEffect),
        Err(e) => {
            let text = e.to_string();
            if text.contains("WriteOnReadOnlyAccessDatabase") {
                Observed::Settled(Outcome::HandleRefusal)
            } else if text.contains("Writing in read access mode not allowed") {
                Observed::Settled(Outcome::GateRefusal)
            } else {
                Observed::Other(text)
            }
        }
    }
}

/// One write path and its pins. A cell is pinned to its mode's own
/// refusal (the handle's on an open, the plan gate otherwise) unless an
/// exception names the mode, with its reason.
struct Row {
    name: &'static str,
    cypher: &'static str,
    /// Whether `$ontology` is bound to the shared valid document so the
    /// call reaches the gate rather than failing its own validation.
    ontology: bool,
    exceptions: &'static [(Scope, Pinned)],
}

impl Row {
    const fn new(name: &'static str, cypher: &'static str) -> Self {
        Self {
            name,
            cypher,
            ontology: false,
            exceptions: &[],
        }
    }

    const fn with_ontology(mut self) -> Self {
        self.ontology = true;
        self
    }

    const fn except(mut self, exceptions: &'static [(Scope, Pinned)]) -> Self {
        self.exceptions = exceptions;
        self
    }

    /// The pinned outcome of this row in `mode`: the one exception whose
    /// scope covers the mode, else the mode's own refusal. Exceptions
    /// must not overlap, so a mode is never pinned by table order: two
    /// covering scopes refuse loudly.
    fn pinned(&self, mode: Mode) -> Pinned {
        let mut covering = self
            .exceptions
            .iter()
            .filter(|(scope, _)| scope.covers(mode));
        let pin = covering.next().map(|&(_, pin)| pin);
        assert!(
            covering.next().is_none(),
            "{}: overlapping exceptions cover {mode:?}",
            self.name
        );
        pin.unwrap_or(mode.refusal_pin())
    }
}

/// The statement forms. The store is seeded with two `Seed` nodes joined
/// by an `R` relationship, an index `seed_i`, a constraint `seed_c` and a
/// stored ontology, so every form has something real to change.
const STATEMENTS: &[Row] = &[
    Row::new("CREATE", "CREATE (:Probe {k: 1})"),
    Row::new("CREATE RETURN", "CREATE (p:Probe {k: 1}) RETURN p.k AS n"),
    Row::new("MERGE", "MERGE (:Probe {k: 2})"),
    Row::new("SET", "MATCH (n:Seed) SET n.k = 9"),
    Row::new("REMOVE", "MATCH (n:Seed) REMOVE n.k"),
    Row::new("DELETE", "MATCH (n:Seed) DETACH DELETE n"),
    Row::new("FOREACH", "FOREACH (i IN [1] | CREATE (:Probe {k: i}))"),
    Row::new("CREATE INDEX", "CREATE INDEX probe_i FOR (n:Seed) ON (n.w)"),
    Row::new("DROP INDEX", "DROP INDEX seed_i"),
    Row::new(
        "CREATE CONSTRAINT",
        "CREATE CONSTRAINT probe_c FOR (n:Seed) REQUIRE n.x IS UNIQUE",
    ),
    Row::new("DROP CONSTRAINT", "DROP CONSTRAINT seed_c"),
    Row::new(
        "CALL subquery write",
        "CALL { CREATE (:Probe {k: 1}) } RETURN 1 AS n",
    ),
    // Not admitted in an explicit transaction at all (ADR-0570,
    // ADR-0839), whatever the transaction's access mode.
    Row::new(
        "CALL IN TRANSACTIONS",
        "UNWIND [1] AS x CALL { CREATE (:Probe {k: 1}) } IN TRANSACTIONS RETURN x",
    )
    .except(&[(
        Scope::Only(Mode::ReadTransaction),
        Pinned::ErrorContaining("implicit transaction"),
    )]),
    Row::new(
        "ALTER DATABASE",
        "ALTER DATABASE neo4j SET DEFAULT LANGUAGE CYPHER 25",
    ),
    // Session control, not a store write: it commits nothing, so the
    // handle's write role has nothing to refuse; the plan gate does.
    Row::new(
        "TERMINATE TRANSACTIONS",
        "TERMINATE TRANSACTIONS 'neo4j-transaction-1'",
    )
    .except(&[(Scope::Opens, Pinned::RAN_NO_EFFECT)]),
    // EXPLAIN executes nothing; the plan is the statement's own text.
    // On an open the handle never sees a commit, so it answers as a
    // writable open does. The plan gate (AccessRead, read-only
    // transaction) is plan-based and refuses it (access_mode.rs).
    Row::new("EXPLAIN write", "EXPLAIN CREATE (:Probe {k: 1})")
        .except(&[(Scope::Opens, Pinned::RAN_NO_EFFECT)]),
    Row::new("PROFILE write", "PROFILE CREATE (:Probe {k: 1})"),
    // A file read, not a store write: no mode changes its answer.
    Row::new(
        "LOAD CSV",
        "LOAD CSV FROM 'file:///probe.csv' AS r RETURN r",
    )
    .except(&[(
        Scope::Everywhere,
        Pinned::ErrorContaining("local files are not enabled"),
    )]),
];

/// Procedure rows: every built-in whose registry write effect writes the
/// store, plus the one that writes store files (`db.checkpoint`).
const PROCEDURES: &[Row] = &[
    Row::new("apoc.create.addLabels", "MATCH (n:Seed) CALL apoc.create.addLabels(n, ['X']) YIELD node RETURN node"),
    Row::new("apoc.merge.relationship", "MATCH (a:Seed), (b:Seed) CALL apoc.merge.relationship(a, 'R', {}, {}, b, {}) YIELD rel RETURN rel"),
    Row::new("db.create.setNodeVectorProperty", "MATCH (n:Seed) CALL db.create.setNodeVectorProperty(n, 'v', [1.0, 2.0])"),
    Row::new("db.create.setRelationshipVectorProperty", "MATCH ()-[r:R]->() CALL db.create.setRelationshipVectorProperty(r, 'v', [1.0, 2.0])"),
    // `db.createLabel` is flagged as writing and does nothing on a writable
    // open, but a handle that cannot write refuses it like any write.
    Row::new("db.createLabel", "CALL db.createLabel('Probe')"),
    Row::new("db.ontology.apply", "CALL db.ontology.apply()"),
    Row::new("db.ontology.drop", "CALL db.ontology.drop()"),
    Row::new("db.ontology.set", "CALL db.ontology.set($ontology)").with_ontology(),
    // Not admitted in an explicit transaction at all.
    Row::new(
        "db.checkpoint",
        "CALL db.checkpoint()",
    )
    .except(&[(Scope::Only(Mode::ReadTransaction), Pinned::ErrorContaining("explicit transaction"))]),
];

/// The store under test: a native directory store, or a markdown vault
/// (a folder of notes, ADR-0406) whose every commit is written back as
/// file edits, so a write that got through would show in the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Store {
    Native,
    Vault,
}

/// A bootstrapped vault with one `Person` note, `Ada`.
fn seeded_vault(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("vault");
    vault_note(&path, "Person", "Ada");
    drop(env_seam::open(
        path.to_str().unwrap(),
        store_opts(SnapshotCodecKind::Markdown),
    ));
    path
}

fn seeded(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("store");
    let db = env_seam::open(path.to_str().unwrap(), ontology::with_ontology(writable()));
    let mut c = db.connect().unwrap();
    c.query("CREATE (:Seed {k: 1})-[:R]->(:Seed {k: 2})")
        .unwrap();
    c.query("CREATE INDEX seed_i FOR (n:Seed) ON (n.k)")
        .unwrap();
    c.query("CREATE CONSTRAINT seed_c FOR (n:Seed) REQUIRE n.u IS UNIQUE")
        .unwrap();
    ontology::set_doc(&mut c, ontology::MOVIES).unwrap();
    drop(c);
    drop(db);
    path
}

/// Every file of the store with its bytes, relative path first.
type StoreBytes = Vec<(String, Vec<u8>)>;

fn store_bytes(path: &Path) -> StoreBytes {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.push((
                    p.strip_prefix(root).unwrap().display().to_string(),
                    std::fs::read(&p).unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(path, path, &mut out);
    out
}

fn node_count(conn: &mut Connection) -> i64 {
    first_column_ints(&conn.query("MATCH (n) RETURN count(n) AS c").unwrap())[0]
}

/// Opens a seeded store in `mode`, runs `body` on its connection, and
/// returns what it gave back with the store bytes before and after.
fn in_mode<T>(
    store: Store,
    mode: Mode,
    body: impl FnOnce(&mut Connection) -> T,
) -> (T, StoreBytes, StoreBytes) {
    let dir = tempfile::tempdir().unwrap();
    let path = match store {
        Store::Native => seeded(dir.path()),
        Store::Vault => seeded_vault(dir.path()),
    };
    let uri = path.to_str().unwrap();
    let opts = match mode {
        Mode::ReadOnlyOpen => read_only(),
        Mode::FollowOpen => following(),
        Mode::EphemeralOpen => OpenOptions {
            mode: OpenMode::Ephemeral,
            ..Default::default()
        },
        Mode::AccessRead | Mode::ReadTransaction => writable(),
    };
    let opts = match store {
        Store::Native => opts,
        Store::Vault => OpenOptions {
            snapshot_codec: Some(SnapshotCodecKind::Markdown),
            ..opts
        },
    };
    let db = env_seam::open(uri, ontology::with_ontology(opts));
    let mut conn = db.connect().unwrap();
    arm(&mut conn, mode);
    let before = store_bytes(&path);
    let out = body(&mut conn);
    let after = store_bytes(&path);
    (out, before, after)
}

/// Puts the connection under the mode's gate. A refused statement
/// poisons an open transaction, so the transaction mode re-arms before
/// every statement.
fn arm(conn: &mut Connection, mode: Mode) {
    match mode {
        Mode::AccessRead => conn.set_access_mode(AccessMode::Read),
        Mode::ReadTransaction => {
            let _ = conn.rollback();
            conn.begin_read_only().unwrap();
        }
        _ => {}
    }
}

/// One statement run in one mode: the row it came from, what it did, and
/// the node count before and after.
struct Cell<'a> {
    mode: Mode,
    row: &'a Row,
    outcome: Observed,
    before: i64,
    after: i64,
}

fn run_table<'a>(store: Store, rows: &'a [Row]) -> Vec<Cell<'a>> {
    let mut seen = Vec::new();
    for mode in MODES {
        let (cells, bytes_before, bytes_after) = in_mode(store, mode, |conn| {
            let mut cells = Vec::new();
            for row in rows {
                arm(conn, mode);
                let start = node_count(conn);
                let outcome = classify(run_row(conn, row));
                arm(conn, mode);
                cells.push(Cell {
                    mode,
                    row,
                    outcome,
                    before: start,
                    after: node_count(conn),
                });
            }
            cells
        });
        // A vault writes every commit back as file edits, so its tree is
        // checked in every mode; the native store only on the opens, where
        // the files are not the writable handle's.
        if mode.is_open() || store == Store::Vault {
            assert_eq!(
                bytes_before, bytes_after,
                "{store:?} {mode:?}: the store's bytes changed"
            );
        }
        seen.extend(cells);
    }
    seen
}

fn check(store: Store, rows: &[Row]) {
    let mut bad = Vec::new();
    for cell in run_table(store, rows) {
        let Cell {
            mode,
            row,
            outcome,
            before,
            after,
        } = cell;
        let pinned = row.pinned(mode);
        if outcome == Observed::RanApplied || before != after {
            bad.push(format!(
                "WROTE {mode:?} / {}: {outcome:?}, nodes {before} -> {after}",
                row.name
            ));
        } else if !pinned.matches(&outcome) {
            bad.push(format!(
                "{mode:?} / {}: observed {outcome:?}, pinned {pinned:?}",
                row.name
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn no_statement_form_writes_in_any_read_only_mode() {
    check(Store::Native, STATEMENTS);
}

#[test]
fn no_procedure_writes_in_any_read_only_mode() {
    check(Store::Native, PROCEDURES);
}

/// The vault's write-back path: every data write, in every mode, is
/// refused and leaves the notes' bytes as they were. The vault holds
/// one `Person`, so each statement has a node to change.
const VAULT_STATEMENTS: &[Row] = &[
    Row::new("vault CREATE", "CREATE (:Person {title: 'Bea'})"),
    Row::new("vault MERGE", "MERGE (:Person {title: 'Cy'})"),
    Row::new("vault SET", "MATCH (p:Person) SET p.title = 'Changed'"),
    Row::new("vault REMOVE", "MATCH (p:Person) REMOVE p.body"),
    Row::new("vault DELETE", "MATCH (p:Person) DETACH DELETE p"),
];

#[test]
fn a_vault_is_never_written_back_in_a_read_only_mode() {
    check(Store::Vault, VAULT_STATEMENTS);
}

#[test]
fn a_read_runs_in_every_mode() {
    for mode in MODES {
        let (out, _, _) = in_mode(Store::Native, mode, |conn| {
            classify(conn.query("MATCH (n:Seed) RETURN n.k"))
        });
        assert_eq!(out, Observed::Settled(Outcome::RanNoEffect), "{mode:?}");
    }
}

#[test]
fn every_writing_procedure_has_a_row() {
    let declared: BTreeSet<&str> = relate_executor::BUILTIN_PROCEDURE_SIGNATURES
        .iter()
        .filter(|s| s.writes_store())
        .map(|s| s.name)
        .chain([relate_executor::CHECKPOINT_PROCEDURE])
        .collect();
    let rows: BTreeSet<&str> = PROCEDURES.iter().map(|r| r.name).collect();
    assert_eq!(
        rows, declared,
        "a procedure's write effect and its matrix row disagree"
    );
}

/// One clause kind's classification, by design: an exhaustive `match`
/// with no wildcard, so a new `relate_ir::Clause` variant fails to
/// compile until someone says whether it mutates. `Catalog` carries the
/// SHOW family and the administration commands; its mutating forms are
/// the catalog rows of [`STATEMENTS`].
fn design(clause: &relate_ir::Clause) -> (&'static str, bool) {
    use relate_ir::Clause as C;
    match clause {
        C::Create { .. } => ("Create", true),
        C::Merge { .. } => ("Merge", true),
        C::Delete { .. } => ("Delete", true),
        C::Set { .. } => ("Set", true),
        C::Remove { .. } => ("Remove", true),
        C::Foreach { .. } => ("Foreach", true),
        C::CreateIndex { .. } => ("CreateIndex", true),
        C::DropIndex { .. } => ("DropIndex", true),
        C::LoadCsv { .. } => ("LoadCsv", true),
        C::Catalog(_) => ("Catalog", false),
        C::Match { .. } => ("Match", false),
        C::Call { .. } => ("Call", false),
        C::With { .. } => ("With", false),
        C::Unwind { .. } => ("Unwind", false),
        C::Return { .. } => ("Return", false),
        C::ShowIndexes => ("ShowIndexes", false),
        C::Finish => ("Finish", false),
        C::CallSubquery { .. } => ("CallSubquery", false),
        C::Conditional { .. } => ("Conditional", false),
        C::Use { .. } => ("Use", false),
    }
}

/// The names [`design`] calls mutating, kept beside the match so the
/// two cannot drift: the test below checks each against the planner.
const MUTATING_KINDS: [&str; 9] = [
    "Create",
    "Merge",
    "Delete",
    "Set",
    "Remove",
    "Foreach",
    "CreateIndex",
    "DropIndex",
    "LoadCsv",
];

#[test]
fn every_mutating_clause_kind_has_a_row() {
    let mut covered = BTreeSet::new();
    for row in STATEMENTS.iter().chain(PROCEDURES) {
        let query = relate_front::parse_and_lower(row.cypher)
            .unwrap_or_else(|e| panic!("{}: the row no longer lowers: {e}", row.name));
        relate_ir::walk_query(
            &query,
            &mut |clause| {
                let (kind, mutates) = design(clause);
                if kind != "Catalog" {
                    assert_eq!(
                        relate_planner::clause_mutates_store(clause),
                        mutates,
                        "{kind}: the planner and the matrix disagree on whether it mutates"
                    );
                }
                if mutates {
                    covered.insert(kind);
                }
            },
            &mut |_| {},
            &mut |_| {},
        );
    }
    let all: BTreeSet<&str> = MUTATING_KINDS.into_iter().collect();
    assert_eq!(
        covered, all,
        "a mutating clause kind has no statement row (or a row no longer lowers to it)"
    );
}

/// The control for every cell above: on a writable store the same
/// statement applies, so `RanApplied` is a state the harness can see.
#[test]
fn the_matrix_sees_a_write_on_a_writable_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded(dir.path());
    let db = env_seam::open(path.to_str().unwrap(), writable());
    let mut conn = db.connect().unwrap();
    assert_eq!(
        classify(conn.query("CREATE (:Probe {k: 1})")),
        Observed::RanApplied
    );
}
