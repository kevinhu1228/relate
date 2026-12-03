//! Publish the spilled graph as a new store: exclusive create, checkpoint
//! through the codec, empty WAL positioned at the checkpoint (ADR-0724). A
//! failure removes whatever the run created.

use std::path::Path;

use relate_catalog::IndexDef;
use relate_engine_api::GraphExport;
use relate_storage::{checkpoint_at, init_empty_wal, parse_uri_creating, DESTINATION_EXISTS};

use crate::error::{ImportError, Result};
use crate::graph::GraphBuilder;

pub fn publish(
    database: &str,
    builder: GraphBuilder,
    indexes: Vec<IndexDef>,
    graph_type: Option<&str>,
) -> Result<()> {
    let graph = builder
        .finish(indexes, graph_type)
        .map_err(ImportError::fatal)?;
    let target = match parse_uri_creating(database, None, None) {
        Ok(t) => t,
        Err(relate_core::Error::Storage(m)) if m.starts_with(DESTINATION_EXISTS) => {
            return Err(ImportError::Conflict(format!(
                "'{database}' already exists; choose a new --database path or remove it"
            )))
        }
        Err(e) => return Err(ImportError::fatal(e)),
    };
    // The dump's reported marker has no consumer here (the
    // migrate-on-open report owns it, ADR-0747).
    let written = checkpoint_at(&target, &graph, 0, graph.commit_ts(), None)
        .and_then(|_| init_empty_wal(&target, 0));
    drop(target);
    written.map_err(|e| remove_created(database, ImportError::fatal(e)))?;
    // The checkpoint read the spill through `Option` accessors: a failure it
    // could only skip over is latched, and fails the run here.
    match graph.fault() {
        None => Ok(()),
        Some(fault) => Err(remove_created(
            database,
            ImportError::Fatal(format!("the spill files could not be read back: {fault}")),
        )),
    }
}

fn remove_created(path: &str, err: ImportError) -> ImportError {
    let p = Path::new(path);
    let removal = if p.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    };
    match removal {
        Ok(()) => err,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => err,
        Err(e) => ImportError::Fatal(format!("{err} (removing {path} failed: {e})")),
    }
}
