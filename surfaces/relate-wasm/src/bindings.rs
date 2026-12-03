//! The exported JavaScript surface: `wasm-bindgen` wrappers around
//! `relate::Database` — compiled for wasm32 only, re-exported from the
//! crate root. The OPFS core it opens through lives in `super::opfs`,
//! which compiles on every target for its native unit tests.

use std::sync::Arc;

use relate::{
    execute_wire, run_script_wire, Connection, Database, OpenMode, OpenOptions, PreviewFeatures,
};
use relate_formatter::recording;
use relate_storage::Vfs;
use wasm_bindgen::prelude::*;

use crate::open_options::JsOpenOptions;
use crate::opfs::OpfsVfs;

#[wasm_bindgen(start)]
pub fn __start() {
    console_error_panic_hook::set_once();
}

/// Opaque handle to a Relate database with one connection.
///
/// `new` is in-memory. [`RelateDb::open`] is an OPFS database (ADR-0145).
#[wasm_bindgen]
pub struct RelateDb {
    // Drop the connection, then the database (so its checkpoint still sees the
    // VFS), then the backing VFS (so sync access handles close last).
    conn: Connection,
    db: Database,
    backing: Backing,
    // The open request this handle was constructed with — the mode and
    // the typed preview opt-in (ADR-0719), the only preview source a
    // wasm host has, since there is no process environment. A reset
    // reuses it: the fresh store keeps the dialect the page asked for,
    // never silently narrows it.
    options: OpenOptions,
}

/// The handle's backing store — the typed fact [`RelateDb::reset`]
/// branches on, so "no OPFS" never means two things: an in-memory
/// database by construction, a live OPFS store, or a FAILED OPFS
/// reset parked read-only, where every later write fails closed with
/// the read-only refusal instead of silently landing in a memory
/// store the caller cannot see.
#[derive(Clone)]
enum Backing {
    /// `new`: the handle was built in-memory.
    Memory,
    /// `open`: the handle serves an OPFS store through this VFS.
    Opfs(Arc<OpfsVfs>),
    /// An OPFS reset failed: the handle is parked on a read-only memory
    /// database, and the failure was reported.
    FailedReset,
}

#[wasm_bindgen]
impl RelateDb {
    /// `readOnly` loads once and refuses writes (ADR-0136). Omit it, or pass
    /// false, to keep the writable open. `new RelateDb()` stays writable.
    /// `preview` is the typed preview opt-in (ADR-0719) — a comma-separated
    /// feature-name list, the same grammar as the CLI's `--preview`; the
    /// only opt-in source a wasm host has, unioned at the open with the
    /// store's own `relate.yaml`. A bad name fails the construction.
    /// `options` is a plain object of the engine knobs that are environment
    /// variables elsewhere (`maxTraversalDepth`, `expressionMemoryLimit`,
    /// `expressionMemoBudget`, `logicalGraphSizeLimit`,
    /// `concurrentLogicalWorkspaceLimit`, `safeMode`); an unknown key or a
    /// value the engine refuses fails the construction.
    #[wasm_bindgen(constructor)]
    pub fn new(
        read_only: Option<bool>,
        preview: Option<String>,
        options: Option<JsValue>,
    ) -> Result<RelateDb, JsError> {
        let options = open_options(read_only, preview, options)?;
        let (conn, db) = memory_db(options.clone())?;
        Ok(RelateDb {
            conn,
            db,
            backing: Backing::Memory,
            options,
        })
    }

    /// Open `opfs://<name>` in a dedicated worker (ADR-0145).
    ///
    /// `<name>` is one segment of 1–64 characters from `[A-Za-z0-9_-]`.
    /// On the page thread this rejects before touching OPFS. `readOnly`
    /// loads once and refuses writes (ADR-0136); omit it to stay writable.
    /// `preview` is the typed preview opt-in (ADR-0719) — the same grammar
    /// as the constructor's, the only opt-in source a wasm host has,
    /// unioned at the open with the store's own `relate.yaml`. `options` is
    /// the constructor's engine-knob object.
    pub async fn open(
        uri: &str,
        read_only: Option<bool>,
        preview: Option<String>,
        options: Option<JsValue>,
    ) -> Result<RelateDb, JsError> {
        let options = open_options(read_only, preview, options)?;
        let name = opfs_name(uri)?;
        let vfs = OpfsVfs::prepare(&name).await.map_err(to_js_err)?;
        let (conn, db) = opfs_db(&vfs, options.clone()).map_err(to_js_err)?;
        Ok(RelateDb {
            conn,
            db,
            backing: Backing::Opfs(vfs),
            options,
        })
    }

    /// Run one statement (`relate::execute_wire`): its wire envelope.
    pub fn execute(&mut self, query: &str, params_json: Option<String>) -> String {
        execute_wire(&mut self.conn, query, params_json.as_deref()).to_string()
    }

    /// Run a script of one or more statements (`relate::run_script_wire`,
    /// ADR-0131): one envelope per statement run, stopping after the first
    /// error; none for a blank or comment-only script.
    #[wasm_bindgen(js_name = executeScript)]
    pub fn execute_script(&mut self, script: &str, params_json: Option<String>) -> Vec<String> {
        run_script_wire(&mut self.conn, script, params_json.as_deref())
            .iter()
            .map(|envelope| envelope.to_string())
            .collect()
    }

    /// Reset to a fresh, empty store of the same backing, keeping the
    /// handle's own open request (ADR-0719: a reset never silently
    /// narrows the dialect). One dispatch on the typed backing: a parked
    /// failed reset and a handle opened read-only both refuse.
    pub fn reset(&mut self) -> Result<(), JsError> {
        match self.backing.clone() {
            Backing::FailedReset => Err(read_only_refusal()),
            _ if self.db.is_read_only() => Err(read_only_refusal()),
            Backing::Memory => self.reset_memory(),
            Backing::Opfs(vfs) => self.reset_opfs(vfs),
        }
    }
}

impl RelateDb {
    /// Swap fresh handles in, dropping the old connection before the old
    /// database — the struct's drop order, stated once for every swap.
    fn install_handles(&mut self, conn: Connection, db: Database) {
        let old_conn = std::mem::replace(&mut self.conn, conn);
        let old_db = std::mem::replace(&mut self.db, db);
        drop(old_conn);
        drop(old_db);
    }

    /// The memory reset: the fresh writable store opens BEFORE the live
    /// handle drops, so a failed open leaves the handle as it was.
    fn reset_memory(&mut self) -> Result<(), JsError> {
        let (conn, db) = memory_db(self.options.clone())?;
        self.install_handles(conn, db);
        Ok(())
    }

    /// The OPFS reset: the wipe needs the old handle closed first, so the
    /// handle parks on a fresh READ-ONLY in-memory database, marked
    /// [`Backing::FailedReset`], before the wipe and reopen. If either
    /// fails it stays parked, where every later write fails closed —
    /// never silently landing in a memory store the caller cannot see.
    fn reset_opfs(&mut self, vfs: Arc<OpfsVfs>) -> Result<(), JsError> {
        // The park is a throwaway sink whose one relevant fact is its
        // read-only mode.
        let (conn, db) = memory_db(OpenOptions::with_mode(OpenMode::ReadOnly))?;
        self.install_handles(conn, db);
        self.backing = Backing::FailedReset;
        self.reopen_wiped(&vfs).map_err(to_js_err)?;
        self.backing = Backing::Opfs(vfs);
        Ok(())
    }

    /// Wipe the OPFS store behind `vfs` and reopen it with the handle's
    /// own open request, swapping the fresh handles in.
    fn reopen_wiped(&mut self, vfs: &Arc<OpfsVfs>) -> relate::Result<()> {
        vfs.wipe()?;
        let (conn, db) = opfs_db(vfs, self.options.clone())?;
        self.install_handles(conn, db);
        Ok(())
    }
}

/// The one refusal a reset gives a read-only handle — opened read-only,
/// or parked by a failed reset.
fn read_only_refusal() -> JsError {
    JsError::new("database is read-only")
}

fn open_mode(read_only: bool) -> OpenMode {
    if read_only {
        OpenMode::ReadOnly
    } else {
        OpenMode::Writable
    }
}

/// The page's open request, built once at the JS boundary: `readOnly`
/// absent or false stays writable, and the preview parameter resolves
/// with the one grammar (ADR-0719) — a bad name throws here, naming the
/// known features; absent opts into nothing.
fn open_options(
    read_only: Option<bool>,
    preview: Option<String>,
    knobs: Option<JsValue>,
) -> Result<OpenOptions, JsError> {
    let preview =
        PreviewFeatures::parse_optional("preview", preview.as_deref()).map_err(to_js_err)?;
    // `undefined` and `null` both mean no options, decided here once.
    let knobs = match knobs.filter(|v| !v.is_undefined() && !v.is_null()) {
        None => None,
        Some(object) => {
            let text = js_sys::JSON::stringify(&object).map_err(|e| {
                JsError::new(&format!(
                    "RelateDb options must be JSON-serializable: {}",
                    js_sys::Error::from(e).message()
                ))
            })?;
            Some(serde_json::from_str(&String::from(text)).map_err(to_js_err)?)
        }
    };
    Ok(JsOpenOptions::parse(knobs)
        .map_err(to_js_err)?
        .into_options(open_mode(read_only.unwrap_or(false)), preview))
}

/// Open a store and connect its one session — the pair every handle
/// holds, assembled in one place.
fn connected(db: relate::Result<Database>) -> relate::Result<(Connection, Database)> {
    let db = db?;
    let conn = db.connect()?;
    Ok((conn, db))
}

fn memory_db(options: OpenOptions) -> Result<(Connection, Database), JsError> {
    connected(Database::open_with(":memory:", options)).map_err(to_js_err)
}

fn opfs_db(vfs: &Arc<OpfsVfs>, options: OpenOptions) -> relate::Result<(Connection, Database)> {
    connected(Database::open_vfs(Arc::clone(vfs) as Arc<dyn Vfs>, options))
}

fn opfs_name(uri: &str) -> Result<String, JsError> {
    let Some(name) = uri.strip_prefix("opfs://") else {
        return Err(JsError::new(
            "OPFS open requires an opfs://name URI; use new RelateDb() for :memory:",
        ));
    };
    if !(1..=64).contains(&name.len())
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(JsError::new(
            "OPFS name must be 1-64 characters from [A-Za-z0-9_-]",
        ));
    }
    Ok(name.to_string())
}

/// Render a script's envelopes (JSON strings, as `executeScript` returns
/// them) as a recording (ADR-0131, ADR-0132): JSON `{kind, text, table,
/// graph, stats}` from `relate_formatter::recording`. Throws on an envelope
/// that is not wire JSON.
#[wasm_bindgen(js_name = renderResult)]
pub fn render_result(envelopes: Vec<String>) -> Result<String, JsError> {
    let values = envelopes
        .iter()
        .map(|text| serde_json::from_str(text))
        .collect::<Result<Vec<serde_json::Value>, _>>()
        .map_err(to_js_err)?;
    recording::render(&values)
        .map(|r| r.to_json().to_string())
        .map_err(to_js_err)
}

fn to_js_err(err: impl std::fmt::Display) -> JsError {
    JsError::new(&err.to_string())
}

#[cfg(test)]
mod tests {
    //! The exported surface's own pins (Node runner): the failed-reset
    //! parking contract. The handle is assembled on a fake-slot OPFS
    //! pool — the real JS prepare is stubbed out of unit tests.

    use std::sync::Arc;

    use relate::{Connection, Database, OpenOptions};
    use relate_storage::Vfs;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::{Backing, RelateDb};
    use crate::opfs::tests::Pool;
    use crate::opfs::OpfsVfs;

    #[wasm_bindgen_test]
    fn a_failed_reset_parks_the_handle_where_writes_fail_closed() {
        // A failed OPFS reset must not leave the handle on a writable
        // memory database: every later write would land in a store the
        // caller cannot see. The handle parks READ-ONLY instead, so the
        // write fails closed with the engine's authored read-only
        // refusal, and the backing state names what happened.
        let pool = Pool::new(8);
        let vfs: Arc<OpfsVfs> = Arc::new(pool.open());
        let db =
            Database::open_vfs(Arc::clone(&vfs) as Arc<dyn Vfs>, OpenOptions::default()).unwrap();
        let conn = db.connect().unwrap();
        let mut handle = RelateDb {
            conn,
            db,
            backing: Backing::Opfs(Arc::clone(&vfs)),
            options: OpenOptions::default(),
        };
        // The wipe fails: an untouched slot's flush refuses.
        pool.fail_wipe();
        assert!(handle.reset().is_err(), "the refused flush fails the reset");

        // A subsequent write fails closed with the typed refusal — it
        // never silently lands in the invisible parked memory store.
        let envelope = handle.execute("CREATE (:NeverLanded)", None);
        assert!(
            envelope.contains("database is read-only"),
            "the write fails closed, envelope: {envelope}"
        );
    }

    #[wasm_bindgen_test]
    fn a_memory_database_reset_returns_a_fresh_writable_memory_database() {
        // The Memory arm of the same branch: a reset on an in-memory
        // handle replaces it with a fresh writable one, opened before
        // the old one drops.
        let (conn, db) = super::memory_db(OpenOptions::default()).unwrap();
        let mut handle = RelateDb {
            conn,
            db,
            backing: Backing::Memory,
            options: OpenOptions::default(),
        };
        handle.reset().unwrap();
        let envelope = handle.execute("CREATE (:Landed)", None);
        assert!(
            !envelope.contains("database is read-only"),
            "the fresh memory database is writable, envelope: {envelope}"
        );
        let found = handle.execute("MATCH (n:Landed) RETURN count(n) AS c", None);
        assert!(found.contains("\"c\""), "the write landed: {found}");
    }
}
