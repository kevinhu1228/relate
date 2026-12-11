//! The folder store's encode half (ADR-0834 §7, ADR-0877): the
//! checkpoint's plan — the codec's patch over the guarded files, checked
//! and keyed, its views beside them — applied under the journal.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use relate_core::{CancellableGuard, CancellableLock, Node, Relationship, Result};
use relate_engine_api::{CheckpointTheater, GraphExport, IndexDetailSpec, IndexKindSpec};
use relate_model::folder_codec::{
    CodecOntology, CodecState, EncodeInput, Encoded, FolderFile, FolderPatch, NodeKey,
};

use super::{
    check_codec_path, check_codec_write_path, check_identity, codec_failure, encode_graph,
    folder_error, rel_identities, require_open, FolderCheckpoint, FolderFiles, FolderOpen,
    LoadedFolder, RelKey,
};
use crate::codec::catalog::{self, CatalogWire};
use crate::codec::model::SnapshotContents;
use crate::codec::paths::fold_path;
use crate::codec::sidecar::{
    apply_journaled, guarded_census, ApplyFiles, FileStat, GuardedFiles, IdAssigner, IdKind,
    SidecarManifest, VaultWalk,
};
use crate::vfs::read_to_vec;
use crate::StoreTarget;

/// What one encode decides: the guarded files once the patch lands, the
/// views it writes, the files as they are (views among them), every
/// live node's key once the patch lands, and the codec's state.
struct Plan {
    planned: GuardedFiles,
    views: GuardedFiles,
    existing: GuardedFiles,
    keys: BTreeMap<i64, String>,
    state: CodecState,
}

/// What the codec encodes over: the census's guarded files and views,
/// the sidecar it read, and the graph's vector-indexed properties.
struct EncodeOver<'a> {
    previous: Option<&'a SidecarManifest>,
    existing: GuardedFiles,
    views: GuardedFiles,
    vector_properties: &'a BTreeSet<(String, String)>,
}

/// Encode the graph of `nodes` and `rels` over the guarded files — the
/// codec sees only its own files, never the store's, and the committed
/// ontology parsed from the census when it asks for it — and check the
/// patch: every patch path one of the codec's selected files or views,
/// every key naming a live node, every node keyed once.
fn plan(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
    over: EncodeOver<'_>,
    nodes: &[Node],
    rels: &[Relationship],
) -> Result<Plan> {
    let name = class.name();
    let recorded: BTreeMap<i64, String> = over
        .previous
        .iter()
        .flat_map(|manifest| &manifest.node_ids)
        .map(|(key, id)| (*id, key.clone()))
        .collect();
    let empty = CodecState::default();
    let state = over.previous.map_or(&empty, |manifest| &manifest.state);
    let graph = encode_graph(nodes, rels, &recorded)?;
    let (mut existing, files) = class.split(over.existing);
    let ontology = class.for_codec(|| class.committed(target, &existing))?;
    let Encoded { patch, state } = class
        .codec()
        .encode(EncodeInput {
            files: &files,
            graph: &graph,
            ontology: ontology.as_ref(),
            state,
            vector_properties: over.vector_properties,
        })
        .map_err(|e| codec_failure(name, "encode", e))?;
    SidecarManifest::admit_state(class, &state)?;
    let FolderPatch {
        writes,
        deletes,
        keys,
    } = patch;
    existing.extend(files.into_iter().map(|file| (file.path, file.bytes)));
    let (view_writes, writes): (Vec<FolderFile>, Vec<FolderFile>) = writes
        .into_iter()
        .partition(|file| class.is_view(&file.path));
    let planned = plan_files(target, class, &existing, writes, deletes, ontology.as_ref())?;
    let views = plan_views(class, view_writes)?;
    let keys = check_keys(class, nodes, recorded, keys)?;
    existing.extend(over.views);
    Ok(Plan {
        planned,
        views,
        existing,
        keys,
        state,
    })
}

/// One checkpoint's census, holding the folder's I/O for its whole life —
/// the journaled apply never interleaves with a commit check's reads —
/// over the store's guarded class: the sidecar it read, the guarded
/// files and the codec's views on disk.
struct Census<'a> {
    open: &'a FolderOpen,
    class: FolderFiles<'a>,
    previous: Option<SidecarManifest>,
    existing: GuardedFiles,
    views: GuardedFiles,
    /// Declared last: released after everything the census read.
    _io: CancellableGuard<&'a CancellableLock>,
}

impl<'a> Census<'a> {
    /// The census under the folder's I/O, over the class the store's last
    /// load or checkpoint resolved — or, on a store no load ran for (a
    /// fresh destination), the files the codec selects under
    /// `exclusions`: the journal's recovery, the guarded census with its
    /// external-write guard, and the views on disk.
    fn take(target: &'a StoreTarget, exclusions: &[String]) -> Result<Self> {
        let open = require_open(target)?;
        let io = open.hold_io(None)?;
        let class = FolderFiles::current(target, open, || Ok(exclusions.to_vec()))?;
        class.recover(target)?;
        let (previous, existing) = guarded_census(target, &class)?;
        check_identity(&class, previous.as_ref().map(|manifest| &manifest.codec))?;
        let vfs = target.vfs();
        let views = VaultWalk::new(&*vfs, &class)
            .view_paths()?
            .into_iter()
            .map(|path| Ok((path.clone(), read_to_vec(&*vfs, &path)?)))
            .collect::<Result<GuardedFiles>>()?;
        Ok(Self {
            open,
            class,
            previous,
            existing,
            views,
            _io: io,
        })
    }
}

/// The `(label, property)` pairs a vector index of the cut covers — the
/// codec may keep them out of its files (ADR-0406 §3).
fn vector_indexed_properties(
    contents: &SnapshotContents,
    theater: &CheckpointTheater,
) -> BTreeSet<(String, String)> {
    contents
        .indexes
        .iter()
        .filter_map(|index| theater.index_detail(&index.name))
        .flat_map(IndexDetailSpec::covered_pairs)
        .filter(|(_, _, kind)| *kind == IndexKindSpec::Vector)
        .map(|(label, property, _)| (label.to_owned(), property.to_owned()))
        .collect()
}

pub(crate) fn checkpoint_at(
    target: &StoreTarget,
    cut: &crate::codec::cut::CheckpointCut<'_>,
) -> Result<crate::version::PublishedMarker> {
    let Census {
        open,
        class,
        previous,
        existing,
        views,
        _io: io,
    } = Census::take(target, cut.markdown_exclude())?;
    let snapshot_ts = cut.snapshot_ts();
    let contents = SnapshotContents::from_graph(cut, snapshot_ts)?;
    let theater = cut.checkpoint_theater_for_write()?;
    let vector_properties = vector_indexed_properties(&contents, &theater);
    let Plan {
        mut planned,
        views,
        existing,
        keys,
        state,
    } = plan(
        target,
        &class,
        EncodeOver {
            previous: previous.as_ref(),
            existing,
            views,
            vector_properties: &vector_properties,
        },
        &contents.nodes,
        &contents.relationships,
    )?;
    let ids = stable_ids(&contents, &keys)?;

    let ontology = cut.ontology_document();
    let value_encoding = contents.write_version(ontology.is_some());
    let envelope = Envelope {
        checkpoint_lsn: cut.lsn(),
        commit_ts: snapshot_ts,
        value_encoding: Some(value_encoding),
        catalog: catalog::to_json(&contents, &theater),
        theater: Some(theater),
        ontology: ontology.map(str::to_owned),
        state,
    };
    let stats: BTreeMap<String, FileStat> = planned
        .iter()
        .map(|(path, bytes)| (path.clone(), FileStat::of(bytes)))
        .collect();
    let selection: BTreeSet<String> = planned
        .keys()
        .filter(|path| !class.is_store_file(path))
        .cloned()
        .collect();
    let manifest = folder_manifest(&class, envelope, stats.clone(), ids);
    planned.extend(views);
    let files = ApplyFiles {
        existing: &existing,
        planned: &planned,
    };
    {
        let _applying = open.applying(&io)?;
        apply_journaled(target, &class, cut, files, manifest)?;
    }
    open.record_checkpoint(LoadedFolder::new(
        &class,
        FolderCheckpoint {
            lsn: cut.lsn(),
            ts: snapshot_ts,
        },
        Arc::new(selection),
        stats,
        keys,
    ));
    Ok(crate::version::PublishedMarker::ValueEncoding(
        value_encoding,
    ))
}

/// The checkpoint envelope a folder sidecar records beside its files
/// and ids — the checkpoint's from-scratch fields (the load's
/// re-baseline carries its sidecar's forward instead).
struct Envelope {
    checkpoint_lsn: u64,
    commit_ts: u64,
    value_encoding: Option<u64>,
    catalog: CatalogWire,
    theater: Option<CheckpointTheater>,
    ontology: Option<String>,
    state: CodecState,
}

/// The stable ids a folder sidecar records: every node key's id, every
/// relationship identity's id, and both allocator heads.
struct StableIds {
    nodes: IdAssigner,
    rels: IdAssigner,
}

/// The sidecar a checkpoint publishes, built from scratch: the codec's
/// identity, the envelope, the guarded files' stats, the exclusion list
/// its walk admitted under and the stable ids. A folder store is never
/// read-only.
fn folder_manifest(
    class: &FolderFiles<'_>,
    envelope: Envelope,
    files: BTreeMap<String, FileStat>,
    ids: StableIds,
) -> SidecarManifest {
    let Envelope {
        checkpoint_lsn,
        commit_ts,
        value_encoding,
        catalog,
        theater,
        ontology,
        state,
    } = envelope;
    SidecarManifest {
        codec: class.identity(),
        checkpoint_lsn,
        commit_ts,
        value_encoding,
        next_node_id: ids.nodes.next_id(),
        next_rel_id: ids.rels.next_id(),
        catalog,
        theater,
        read_only: false,
        ontology,
        state,
        guards_store_files: true,
        exclude: class.exclusions.declared(),
        files,
        node_ids: ids.nodes.into_ids(),
        rel_ids: ids.rels.into_ids(),
    }
}

/// Every live node's key once the patch lands: the recorded keys of the
/// live nodes, overridden by the patch's keys — a key naming no live
/// node, or two keys for one node, refuses — and every live node keyed,
/// no two sharing a key.
fn check_keys(
    class: &FolderFiles<'_>,
    nodes: &[Node],
    mut keys: BTreeMap<i64, String>,
    patch_keys: Vec<NodeKey>,
) -> Result<BTreeMap<i64, String>> {
    let name = class.name();
    let live: BTreeSet<i64> = nodes.iter().map(|node| node.id).collect();
    keys.retain(|id, _| live.contains(id));
    let mut rekeyed = BTreeSet::new();
    for NodeKey { id, key } in patch_keys {
        if !live.contains(&id) {
            return Err(folder_error(
                name,
                format!("encode: a key names node {id}, which the graph does not hold"),
            ));
        }
        if !rekeyed.insert(id) {
            return Err(folder_error(
                name,
                format!("encode: the patch keys node {id} twice"),
            ));
        }
        keys.insert(id, key);
    }
    let mut taken = BTreeSet::new();
    for node in nodes {
        let key = keys.get(&node.id).ok_or_else(|| {
            folder_error(
                name,
                format!("encode: node {} was left without a key", node.id),
            )
        })?;
        if !taken.insert(key.as_str()) {
            return Err(folder_error(
                name,
                format!("encode: two nodes share the key '{key}'"),
            ));
        }
    }
    Ok(keys)
}

/// The stable ids the checkpoint's sidecar records over `keys` — the
/// cut's live nodes, each keyed ([`check_keys`]): every node's key and
/// every relationship's identity over its endpoints' keys, each on the
/// cut's own id, the allocator heads the cut's next free ids.
fn stable_ids(contents: &SnapshotContents, keys: &BTreeMap<i64, String>) -> Result<StableIds> {
    let key_of = |id: i64| {
        keys.get(&id)
            .map(String::as_str)
            .expect("check_keys keyed every live node, and an endpoint is one")
    };
    let mut nodes = IdAssigner::new(IdKind::Node, contents.next_node_id)?;
    for (id, key) in keys {
        nodes.assign(Some(*id), key)?;
    }
    let rel_keys = contents
        .relationships
        .iter()
        .map(|rel| {
            RelKey::new(
                key_of(rel.start),
                &rel.rel_type,
                key_of(rel.end),
                &rel.properties,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let mut rels = IdAssigner::new(IdKind::Relationship, contents.next_rel_id)?;
    for (identity, rel) in rel_identities(&rel_keys.iter().collect::<Vec<_>>())
        .iter()
        .zip(&contents.relationships)
    {
        rels.assign(Some(rel.id), identity)?;
    }
    Ok(StableIds { nodes, rels })
}

/// How a refusal names a patch's path.
const PATCH_PATH: &str = "encode: the patch path";

/// The folder's file set once the patch lands: the current files minus
/// the deletes, with the writes' bytes. Every patch path must be one the
/// walk guards — a canonical path inside the folder, outside every
/// hidden directory, that no host aliases to another file, outside the
/// store-reserved files, and selected by the codec (ADR-0863: a written
/// path the folder does not hold yet is offered to its `select` first)
/// — a delete must name a current file, a written path the census does
/// not hold must not exist on disk (a file the load did not read is the
/// user's, never overwritten unjournaled), and a written path may
/// not fold onto another file of the set (one file on a case-insensitive
/// or normalizing filesystem).
fn plan_files(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
    existing: &GuardedFiles,
    writes: Vec<FolderFile>,
    deletes: Vec<String>,
    ontology: Option<&CodecOntology>,
) -> Result<GuardedFiles> {
    let name = class.name();
    let mut planned = existing.clone();
    let mut deleted = BTreeSet::new();
    for path in deletes {
        check_codec_path(class, PATCH_PATH, &path)?;
        if planned.remove(&path).is_none() {
            return Err(folder_error(
                name,
                format!("encode: deletes '{path}', which the folder does not hold"),
            ));
        }
        deleted.insert(path);
    }
    let mut written = BTreeSet::new();
    for FolderFile { path, bytes } in writes {
        check_codec_write_path(class, PATCH_PATH, &path)?;
        refuse_excluded(class, &path)?;
        if deleted.contains(&path) || !written.insert(path.clone()) {
            return Err(folder_error(
                name,
                format!("encode: the patch names '{path}' twice"),
            ));
        }
        planned.insert(path, bytes);
    }
    let fresh: Vec<String> = written
        .iter()
        .filter(|path| !existing.contains_key(*path))
        .cloned()
        .collect();
    refuse_unselected(class, &fresh, ontology)?;
    refuse_unread(target, class, &fresh, &deleted)?;
    refuse_folded_collisions(class, &planned, &written)?;
    Ok(planned)
}

/// A fresh path — written, but not one the census holds — that the disk
/// holds refuses: the load never read the file, so writing it would
/// overwrite the user's bytes without a journal. A fresh path folding
/// onto a file the patch deletes is that file's rename (a case or
/// normalization heal), which the disk may report under either
/// spelling.
fn refuse_unread(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
    fresh: &[String],
    deleted: &BTreeSet<String>,
) -> Result<()> {
    let vfs = target.vfs();
    let renamed: BTreeSet<String> = deleted.iter().map(|path| fold_path(path)).collect();
    for path in fresh {
        if !renamed.contains(&fold_path(path)) && vfs.exists(path)? {
            return Err(folder_error(
                class.name(),
                format!(
                    "encode: the patch writes '{path}', which the folder holds but the load did \
                     not read; the folder changed on disk while the database was open; close the \
                     database, let your edits in, and reopen"
                ),
            ));
        }
    }
    Ok(())
}

/// A fresh path — written, but not one of the selected files the
/// census holds — is offered to the codec's `select`; one it does not
/// select refuses.
fn refuse_unselected(
    class: &FolderFiles<'_>,
    fresh: &[String],
    ontology: Option<&CodecOntology>,
) -> Result<()> {
    if fresh.is_empty() {
        return Ok(());
    }
    let chosen = class.select(fresh, ontology)?;
    match fresh.iter().find(|path| !chosen.contains(*path)) {
        Some(path) => Err(folder_error(
            class.name(),
            format!("encode: the patch path '{path}' is not one of the codec's selected files"),
        )),
        None => Ok(()),
    }
}

/// A written path folding onto another planned file refuses: on a
/// case-insensitive or normalizing filesystem the two are one file.
fn refuse_folded_collisions(
    class: &FolderFiles<'_>,
    planned: &GuardedFiles,
    written: &BTreeSet<String>,
) -> Result<()> {
    if written.is_empty() {
        return Ok(());
    }
    let mut by_fold: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in planned.keys() {
        by_fold.entry(fold_path(path)).or_default().push(path);
    }
    for path in written {
        let twins = &by_fold[&fold_path(path)];
        if let Some(other) = twins.iter().find(|other| **other != path) {
            return Err(folder_error(
                class.name(),
                format!(
                    "encode: the patch writes '{path}', which is the same file as '{other}' on \
                     a case-insensitive or normalizing filesystem"
                ),
            ));
        }
    }
    Ok(())
}

/// The views a patch writes: each a plain path, outside the store's
/// exclusion list, written once.
fn plan_views(class: &FolderFiles<'_>, writes: Vec<FolderFile>) -> Result<GuardedFiles> {
    let mut views = GuardedFiles::new();
    for FolderFile { path, bytes } in writes {
        check_codec_write_path(class, PATCH_PATH, &path)?;
        refuse_excluded(class, &path)?;
        if views.insert(path.clone(), bytes).is_some() {
            return Err(folder_error(
                class.name(),
                format!("encode: the patch names '{path}' twice"),
            ));
        }
    }
    Ok(views)
}

/// A written path the store's exclusion list names refuses (ADR-0804
/// decision 5): the next open's walk would never read it back. The
/// case-folded match refuses too — a case-insensitive or normalizing
/// filesystem lands a variant spelling inside the excluded subtree.
fn refuse_excluded(class: &FolderFiles<'_>, path: &str) -> Result<()> {
    let exclusions = class.exclusions();
    if exclusions.excludes(path) || exclusions.excludes_case_folded(path) {
        return Err(folder_error(
            class.name(),
            format!(
                "encode: the patch writes '{path}', which the store's exclude list keeps out of \
                 the walk; move what the codec writes there, or change the list in {}",
                relate_core::STORE_CONFIG_FILE
            ),
        ));
    }
    Ok(())
}
