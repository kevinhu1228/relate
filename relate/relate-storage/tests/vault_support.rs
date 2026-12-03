//! The one toolkit the markdown-vault integration tests share (the
//! Odyssey e2e, the public-vault corpus, and the ADR corpus): the
//! fixture locator, the vault's node-file class, the guarded-file
//! vault signature (over the shared test-support VFS walk), the
//! fixture-copy helpers (the copy's own walk returning what it
//! copied), and the idempotent-re-checkpoint policy. Each including
//! test crate is its own crate and uses a subset, so unused items
//! would warn — allow it module-wide.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use relate_markdown::is_reserved_view_file_name;
use relate_storage::{StoreTarget, Vfs};
use relate_test_support::vfs_walk::{virt_join, walk_vfs};

/// The vendored Odyssey vault fixture (ADR-0406 §7).
pub fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/odyssey-vault")
}

/// The vault's node-file class, one spelling for every consumer: the
/// walk's own admission rule — `.md` and no reserved view name in the
/// final segment — through the grammar crate's one predicate (whole
/// file names at any depth, through the case fold — a suffix check
/// would also drop ordinary notes like `Blog.md`). The signature's
/// filter and the corpus oracle's count both consult it.
pub fn is_node_file(rel: &str) -> bool {
    let name = rel.rsplit_once('/').map(|(_, name)| name).unwrap_or(rel);
    rel.ends_with(".md") && !is_reserved_view_file_name(name)
}

/// Every guarded node file of the vault mapped to its byte length —
/// the idempotent-re-checkpoint signature.
pub fn vault_signature(store: &StoreTarget) -> BTreeMap<String, u64> {
    let vfs = store.vfs();
    walk_vfs(&*vfs, "")
        .into_iter()
        .filter(|path| is_node_file(path))
        .map(|path| {
            let bytes = relate_storage::read_to_vec(&*vfs, &path).unwrap();
            (path, bytes.len() as u64)
        })
        .collect()
}

/// The one recursive fixture traversal with one entry policy, for both
/// destinations: dot entries are skipped — `.git` and friends, and any
/// `.relate/` sidecar an earlier run left in a source vault — so a
/// copied fixture is the vault's own files only, wherever it lands.
/// `sink` receives each file's store-relative path (joined through the
/// one store-relative join, `relate_test_support::vfs_walk::virt_join`)
/// and bytes.
fn copy_tree(from: &Path, rel: &str, sink: &mut dyn FnMut(&str, &[u8])) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let rel = virt_join(rel, &name);
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &rel, &mut *sink);
        } else {
            let bytes = std::fs::read(entry.path()).unwrap();
            sink(&rel, &bytes);
        }
    }
}

/// Copy a host directory tree to another host directory, returning the
/// store-relative paths of the files the copy's own walk wrote — one
/// traversal, the fact it already has. Callers that need a count
/// filter the list through the node-file class; callers that don't
/// ignore it.
pub fn copy_dir(from: &Path, to: &Path) -> Vec<String> {
    let mut copied = Vec::new();
    std::fs::create_dir_all(to).unwrap();
    copy_tree(from, "", &mut |rel, bytes| {
        let target = to.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&target, bytes).unwrap();
        copied.push(rel.to_string());
    });
    copied
}

/// The idempotent-re-checkpoint policy, one spelling for the vault
/// e2e suites (the Odyssey fixture, the public-vault corpus, the ADR
/// corpus): the guarded-file signature is unchanged by a second
/// checkpoint of the reloaded graph — the canonical render is a fixed
/// point. `context` names the vault in the failure message.
pub fn assert_idempotent_recheckpoint(
    store: &relate_storage::StoreTarget,
    graph: &relate_executor::Graph,
    context: &str,
) {
    let before = vault_signature(store);
    relate_storage::checkpoint(store, graph, None).unwrap();
    let after = vault_signature(store);
    assert_eq!(before, after, "{context}: idempotent re-checkpoint");
}

/// Copy a host directory tree into a VFS at its root.
pub fn copy_dir_into_vfs(from: &Path, vfs: &dyn Vfs) {
    copy_tree(from, "", &mut |rel, bytes| {
        relate_storage::atomic_write(vfs, rel, bytes).unwrap();
    });
}
