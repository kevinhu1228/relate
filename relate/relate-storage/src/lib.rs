mod checkpoint;
mod codec;
#[cfg(not(target_arch = "wasm32"))]
mod info;
mod manifest;
#[cfg(not(target_arch = "wasm32"))]
mod native_ownership;
mod open;
mod schema_files;
mod snapshot;
mod version;
mod vfs;
mod wal;

use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use native_ownership::reset_native_with;
#[cfg(not(target_arch = "wasm32"))]
pub use native_ownership::{take_writer_lease, WriterLease};
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use native_ownership::{LOCK_MARKER, ROOT_ROLE, WAL_ROLE, WRITER_LEASE};
use relate_core::{Error, Result};

pub use checkpoint::{
    checkpoint, checkpoint_at, checkpoint_at_image, checkpoint_with_lsn, has_published_snapshot,
    init_empty_wal, published_checkpoint_lsn, snapshot_data_bytes,
};
pub use codec::cut::{CheckpointCut, Rewrite};
pub use codec::markdown::recorded_body_properties;
pub use codec::markdown::MarkdownBodyProperties;
pub use codec::open_config::CodecOpenConfig;
pub use codec::vortex::shard_object_name;
/// The Vortex shard codec's install hook (ADR-0665), compiled only behind
/// the `vortex-store` feature (ADR-0703).
#[cfg(feature = "vortex-store")]
#[doc(hidden)]
pub use codec::vortex_shard::install as install_vortex_shard_codec;
pub use codec::SnapshotCodecKind;
/// The shard-codec install hook the experiment crate calls (ADR-0665),
/// with the encode/decode types its signature names.
#[doc(hidden)]
pub use codec::{install_shard_codec, ShardDecode, ShardEncode};
#[cfg(not(target_arch = "wasm32"))]
pub use info::{store_info, store_info_uri, StoreInfo, StoreLayout, StoreSnapshot};
pub use manifest::Manifest;
pub use open::{
    load, load_with_wal, open_follower_wal, open_store, open_store_readonly, open_writer_wal,
};
#[doc(hidden)]
pub use open::{
    open_store_notifying, open_store_readonly_with_ontology, open_store_with_report,
    open_writer_wal_notifying, OpenReport, OpenedStore, ReadonlyStore,
};
pub use relate_core::{
    cypher_to_value, plan_value_to_cypher, value_to_cypher, MAX_PLAN_WIRE_DEPTH,
};
#[cfg(parquet_codec)]
pub use snapshot::native::{window_width, DEFAULT_SHARD_TARGET_BYTES};
pub use snapshot::{CommittedIndex, CommittedSchema, ShardPart};
pub use vfs::{
    atomic_write, is_bundle_path, read_to_vec, MemoryVfs, Vfs, VfsEntryKind, VfsFile, VfsMeta,
    VfsOpen, BUNDLE_EXTENSION, LEGACY_BUNDLE_EXTENSION,
};
#[cfg(not(target_arch = "wasm32"))]
pub use vfs::{BundleVfs, NativeVfs};
#[doc(hidden)]
pub use wal::{check_payload_cap, MAGIC, MAX_RECORD_PAYLOAD};
pub use wal::{
    AppendCommitStats, EncodedOps, PayloadTally, TrimmedTail, Wal, WalCatchUp, WalPreflight,
    WalRecord,
};

/// Parquet snapshot + WAL on a [`Vfs`] (ADR-0072). `:memory:` is `MemoryVfs`.
#[derive(Clone)]
pub struct StoreTarget {
    pub(crate) vfs: Arc<dyn Vfs>,
    wal_vfs: Arc<dyn Vfs>,
    wal_prefix: String,
    native_root: Option<PathBuf>,
    wal_native: Option<PathBuf>,
    pub(crate) codec: SnapshotCodecKind,
    /// The resolved codec-specific open-time configuration
    /// ([`CodecOpenConfig`]), spent by the matching codec only.
    pub(crate) codec_config: Option<CodecOpenConfig>,
    /// ADR-0734 point 2's loader opt-in: when set, the parquet-wide node
    /// loader hands each part's decoded Arrow batches to the engine's
    /// column-batch hook beside filling the compact records (the double
    /// write). Set from the open's resolved vortex-store opt-in, read by
    /// the Parquet loader only, so a build without the feature leaves it
    /// inert.
    #[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
    pub(crate) column_import: bool,
    /// ADR-0734 point 8's first slice: the one promoted key a store-on
    /// restore stops installing into the compact records — the column
    /// source holds it instead. Set from the open's resolved premise key,
    /// read by the Parquet loader only (a key the part does not promote
    /// stays in the compact records: the source cannot carry it). Inert
    /// without the feature.
    #[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
    pub(crate) premise_key: Option<String>,
}

/// Message prefix of the [`Error::Storage`] an exclusive destination create
/// raises when the destination already exists (ADR-0161).
///
/// The publish path (clone/snapshot/restore) recognizes this prefix to leave
/// a pre-existing destination untouched: the exclusive create made nothing,
/// so there is nothing to remove. One shared constant keeps the producer and
/// the recognizer from drifting apart.
pub const DESTINATION_EXISTS: &str = "destination already exists";

/// The destination-already-exists storage error (ADR-0161), prefixed by
/// [`DESTINATION_EXISTS`].
pub(crate) fn destination_exists(path: &Path) -> Error {
    Error::storage(format!("{DESTINATION_EXISTS}: {}", path.display()))
}

/// `error` with its message rewritten by `f`, keeping its variant and so
/// its display prefix: the free-text messages of a failed storage read,
/// `Storage` and `Io`, are rewritten; every other variant keeps its payload
/// verbatim (ADR-0127 Decision 4). The one primitive under
/// [`storage_context`] and the version module's `with_version_context`:
/// where the context goes is the caller's choice, which variants take it is
/// decided here.
pub(crate) fn map_message(error: Error, f: impl FnOnce(String) -> String) -> Error {
    match error {
        Error::Storage(message) => Error::Storage(f(message)),
        Error::Io(message) => Error::Io(f(message)),
        other => other,
    }
}

/// `error` with `context`, naming what was being read, put before its
/// message ([`map_message`]).
pub(crate) fn storage_context(error: Error, context: impl std::fmt::Display) -> Error {
    map_message(error, |message| format!("{context}: {message}"))
}

/// How a filesystem URI opens its destination (ADR-0136 read-only,
/// ADR-0161 exclusive create). One enum, not two booleans: the meaningless
/// read-only-plus-exclusive-create combination is unrepresentable.
/// Public as the mode [`StoreTarget::from_vfs_with_codec_opening`]
/// threads — the typed twin of the writability bool it replaces, so no
/// call site negates a read-only predicate into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Adopt an existing store or create a missing one.
    OpenOrCreate,
    /// Shared locks on an existing store; never creates (ADR-0136).
    ReadOnly,
    /// The destination must not exist; this call creates it (ADR-0161).
    CreateExclusive,
}

/// Whether `uri` names the in-memory store: `:memory:` or the empty string
/// — the same classification `parse_uri_inner` applies (ADR-0163 §5). Pure
/// string math, so it is available on every target like [`is_bundle_path`].
///
/// ```
/// use relate_storage::is_memory_uri;
/// assert!(is_memory_uri(":memory:"));
/// assert!(is_memory_uri(""));
/// assert!(!is_memory_uri("./db"));
/// ```
pub fn is_memory_uri(uri: &str) -> bool {
    uri == ":memory:" || uri.is_empty()
}

pub fn parse_uri(uri: &str) -> Result<StoreTarget> {
    parse_uri_with_options(uri, None, None)
}

pub fn parse_uri_with_wal(uri: &str, wal_dir: Option<PathBuf>) -> Result<StoreTarget> {
    parse_uri_with_options(uri, wal_dir, None)
}

pub fn parse_uri_with_options(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
) -> Result<StoreTarget> {
    parse_uri_opening(uri, wal_dir, requested, false)
}

/// [`parse_uri_opening`] plus a codec-specific open-time configuration
/// ([`CodecOpenConfig`], ADR-0460). The configuration installs — or is
/// refused — **before the native lease materializes any state**, so a
/// failed open on a fresh path leaves nothing behind; the markdown
/// vault's body-property configuration is the one cargo today.
pub fn parse_uri_opening_with_config(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    read_only: bool,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    let mode = if read_only {
        OpenMode::ReadOnly
    } else {
        OpenMode::OpenOrCreate
    };
    parse_uri_inner(uri, wal_dir, requested, mode, config)
}

/// [`parse_uri_with_options`] plus a read-only open (ADR-0136).
///
/// `read_only` does not create a missing store and takes shared locks on an
/// existing native directory or `.rl` host file.
pub fn parse_uri_opening(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    read_only: bool,
) -> Result<StoreTarget> {
    parse_uri_opening_with_config(uri, wal_dir, requested, read_only, None)
}

/// [`parse_uri_with_options`] whose destination is created exclusively
/// (ADR-0161).
///
/// The destination must not exist: a `.rl` host file or native directory
/// already there — including one that races into the create window, or a
/// symlinked final component, which is never followed — fails with an
/// [`Error::Storage`] prefixed [`DESTINATION_EXISTS`] instead of being
/// adopted. Ordinary opens keep adopting existing stores.
pub fn parse_uri_creating(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
) -> Result<StoreTarget> {
    parse_uri_creating_with_config(uri, wal_dir, requested, None)
}

/// [`parse_uri_creating`] plus a codec-specific open-time configuration
/// ([`CodecOpenConfig`]): installed — or refused — before the
/// destination's lease or bundle create, so a refused configuration
/// never created the destination it would have been ignored on.
pub fn parse_uri_creating_with_config(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    parse_uri_inner(uri, wal_dir, requested, OpenMode::CreateExclusive, config)
}

/// Rebase a caller-supplied WAL path that lies under the store's
/// legacy engine spelling onto the adopted one (ADR-0623): the
/// pre-rename `<root>/.cypherlite/wal` layout this entry point
/// supported meant "the engine's WAL directory", so the path follows
/// the adopted spelling — a fresh vault is born carrying one spelling
/// instead of both, and a legacy vault's caller WAL is leased where
/// the adoption moved it. The match is component-typed
/// (`Path::strip_prefix` over the root-joined legacy directory), never
/// a string prefix; a path outside the engine directory — a genuinely
/// external WAL location — is returned verbatim.
fn rebase_legacy_wal_dir(root: &Path, wal_dir: PathBuf) -> PathBuf {
    let legacy = root.join(codec::markdown::LEGACY_ENGINE_DIR);
    match wal_dir.strip_prefix(&legacy) {
        Ok(under) => root.join(codec::markdown::ENGINE_DIR).join(under),
        Err(_) => wal_dir,
    }
}

fn parse_uri_inner(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    if is_memory_uri(uri) {
        // No lease to protect; the installer's own refusal covers a
        // mismatched configuration.
        let store = memory_store_with_codec(requested.unwrap_or_default())?;
        return install_config(store, config);
    }
    if let Some(codec) = requested {
        codec::check_available(codec)?;
    }
    reject_remote_scheme(uri)?;
    parse_filesystem_uri(uri, wal_dir, requested, mode, config)
}

/// The post-construction install half of the config threading: the
/// [`StoreTarget::with_codec_config`] validator (a mismatch is already
/// impossible where the pre-lease refusal ran).
fn install_config(store: StoreTarget, config: Option<CodecOpenConfig>) -> Result<StoreTarget> {
    match config {
        Some(config) => store.with_codec_config(config),
        None => Ok(store),
    }
}

// wasm32 has no filesystem access; only `:memory:` opens.
#[cfg(target_arch = "wasm32")]
const WASM_FS_UNAVAILABLE: &str = "filesystem URIs are not available in wasm; use :memory:";

#[cfg(target_arch = "wasm32")]
fn parse_filesystem_uri(
    _uri: &str,
    _wal_dir: Option<PathBuf>,
    _requested: Option<SnapshotCodecKind>,
    _mode: OpenMode,
    _config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    Err(Error::storage(WASM_FS_UNAVAILABLE))
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_filesystem_uri(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    let path = PathBuf::from(filesystem_uri_path(uri));
    if is_bundle_path(&path) {
        if wal_dir.is_some() {
            return Err(Error::storage(
                "wal_dir is not supported for .rl single-file databases",
            ));
        }
        // A bundle this open will create resolves the requested codec or
        // the build default, so a markdown-only codec configuration is
        // decidable — and refused — before the create materializes the
        // bundle, the same pre-create contract the native arm's
        // pre-lease refusal below upholds. An existing bundle keeps the
        // post-resolution install: its store, not this decision, names
        // the codec.
        let creates_bundle = match mode {
            OpenMode::CreateExclusive => true,
            // The same emptiness fact `open_or_create` initializes on: a
            // missing or zero-length host file is a create.
            OpenMode::OpenOrCreate => BundleVfs::open_would_initialize(&path)?,
            OpenMode::ReadOnly => false,
        };
        if creates_bundle {
            if let Some(config) = &config {
                // A bundle always resolves Parquet (its snapshot is the
                // bundle's Parquet objects), so the pre-lease gate judges
                // against that — the WAL-layout hint cannot name Parquet.
                config.ensure_pre_lease(Some(SnapshotCodecKind::Parquet))?;
            }
        }
        let bundle = match mode {
            OpenMode::OpenOrCreate => BundleVfs::open_or_create(&path)?,
            OpenMode::ReadOnly => BundleVfs::open_read_only(&path)?,
            OpenMode::CreateExclusive => BundleVfs::open_create_exclusive(&path)?,
        };
        let vfs: Arc<dyn Vfs> = Arc::new(bundle);
        let mut target = on_vfs(vfs, SnapshotCodecKind::Parquet);
        target.codec = codec::resolve_codec(&target, requested)?;
        // No native lease behind a bundle; the installer's own refusal
        // covers a mismatched configuration (a created-exclusive bundle
        // is removed by the publish path's cleanup).
        return install_config(target, config);
    }
    // ADR-0623's mode split, read-only first: a read-only open refuses
    // an un-adopted legacy markdown sidecar before any other check —
    // the order the pins assert. A create-exclusive open leaves the
    // store untouched (its lease refuses a populated directory, so
    // adoption must not mutate one first). The writable adoption runs
    // LAST, immediately before the lease — after every check below
    // that can still refuse this open — so a refused open never
    // renames the user's directory.
    if mode == OpenMode::ReadOnly {
        native_ownership::refuse_unadopted_legacy(&path)?;
    }
    // One hint decision, derived once: the codec whose evidence this open
    // proves before the lease — `Some(Markdown)` when the open is markdown
    // (requested, or an engine-written sidecar at either spelling says
    // so), otherwise `None`: no evidence, the classic family's shared
    // `wal/` layout. The either-spelling probe is what lets the
    // adoption run last: no check below needs the rename to have
    // happened. The bundle create-check above does not read the hint
    // at all: a created bundle always resolves Parquet, so it hands
    // the codec-config gate that proof directly. `resolve_codec` after
    // the lease stays authoritative for every other conflict shape.
    let hint = codec::markdown::prepare_lease(&path, requested)?;
    // The codec-specific open-time configuration installs — or is
    // refused — before the lease below materializes a WAL directory and
    // its role marker, so a refused open on a fresh path leaves nothing
    // behind (the fail-before-lease contract the CSV and memory-limit
    // knobs established).
    if let Some(config) = &config {
        config.ensure_pre_lease(hint.or(requested))?;
    }
    // The last step before the lease (ADR-0623): every check that can
    // still refuse this open has spoken — now the writable pass adopts
    // the legacy engine directory, under the writer lease, and the
    // lease below locks the adopted layout.
    if mode == OpenMode::OpenOrCreate {
        native_ownership::adopt_legacy_engine_dir(&path)?;
    }
    // Computed after the adoption, so a caller-supplied WAL path under
    // the legacy engine spelling rebases onto the spelling the store
    // now carries: the pre-rename `<root>/.cypherlite/wal` layout this
    // entry point supported meant "the engine's WAL directory", and
    // that directory follows the adoption — taken verbatim before the
    // rename, it stranded the caller's WAL both ways (a fresh vault was
    // born carrying both spellings; a legacy vault's WAL was renamed
    // away from under the lease pointing at it).
    let wal_path = match wal_dir {
        Some(dir) => rebase_legacy_wal_dir(&path, dir),
        // The hint codec's `wal_dir` owns the directory layout for both
        // arms (ADR-0406 §3); no evidence takes the build default's, the
        // classic codecs' shared `wal/`.
        None => path.join(hint.unwrap_or(SnapshotCodecKind::Json).wal_dir()),
    };
    let (dir, wal, lease) = match mode {
        OpenMode::OpenOrCreate => native_ownership::lease(&path, &wal_path)?,
        OpenMode::ReadOnly => native_ownership::lease_readonly(&path, &wal_path)?,
        OpenMode::CreateExclusive => native_ownership::lease_creating(&path, &wal_path)?,
    };
    let vfs: Arc<dyn Vfs> = Arc::new(NativeVfs::with_lease(dir.clone(), Arc::clone(&lease)));
    // The default root/wal can be an alias. Never resolve that alias again
    // after leasing its canonical target, including on WAL open and rotation.
    let wal_vfs: Arc<dyn Vfs> = Arc::new(NativeVfs::with_lease(wal.clone(), lease));
    let mut target = StoreTarget {
        vfs,
        wal_vfs,
        wal_prefix: String::new(),
        native_root: Some(dir),
        wal_native: Some(wal),
        codec: SnapshotCodecKind::Parquet,
        codec_config: None,
        column_import: false,
        premise_key: None,
    };
    target.codec = codec::resolve_codec(&target, requested)?;
    install_config(target, config)
}

pub fn memory_store() -> StoreTarget {
    memory_target(SnapshotCodecKind::default())
}

/// `:memory:` store with an explicit codec. Fails closed with a `Storage`
/// error when `codec` is not compiled into this build (ADR-0105).
///
/// ```
/// use relate_storage::{memory_store_with_codec, SnapshotCodecKind};
///
/// assert!(memory_store_with_codec(SnapshotCodecKind::Json).is_ok());
/// assert_eq!(
///     memory_store_with_codec(SnapshotCodecKind::Parquet).is_ok(),
///     SnapshotCodecKind::Parquet.is_compiled()
/// );
/// ```
pub fn memory_store_with_codec(codec: SnapshotCodecKind) -> Result<StoreTarget> {
    codec::check_available(codec)?;
    Ok(memory_target(codec))
}

fn memory_target(codec: SnapshotCodecKind) -> StoreTarget {
    on_vfs(Arc::new(MemoryVfs::new()), codec)
}

fn on_vfs(vfs: Arc<dyn Vfs>, codec: SnapshotCodecKind) -> StoreTarget {
    StoreTarget {
        wal_vfs: Arc::clone(&vfs),
        vfs,
        wal_prefix: "wal".into(),
        native_root: None,
        wal_native: None,
        codec,
        codec_config: None,
        column_import: false,
        premise_key: None,
    }
}

pub fn wal_dir(target: &StoreTarget) -> Option<&Path> {
    target.wal_native.as_deref()
}

#[cfg(target_arch = "wasm32")]
pub fn adopt_native_default_wal(_root: &Path) -> Result<()> {
    Err(Error::storage(WASM_FS_UNAVAILABLE))
}

/// Explicit offline adoption of a legacy Native directory's direct `wal/`.
///
/// Call only after verifying that `root/wal` belongs to `root` and closing
/// both owners. Segment magic cannot distinguish a WAL from an independent
/// legacy root that used root == WAL. Requires a root marker or root snapshot
/// evidence and a physical direct WAL with segment magic; holds both exclusive
/// leases while syncing their stable role markers. No data bytes are moved or
/// replayed. Ordinary open and reset never make this ownership assertion.
/// See ADR-0090 and `docs/api/rust/spec.md`.
#[cfg(not(target_arch = "wasm32"))]
pub fn adopt_native_default_wal(root: &Path) -> Result<()> {
    native_ownership::adopt_default_wal(root)
}

/// Manual because the trait-object fields cannot derive it: the
/// identifying facts only — the codec, and whether a native root
/// stands behind the store.
impl std::fmt::Debug for StoreTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreTarget")
            .field("codec", &self.codec)
            .field("native_root", &self.native_root)
            .finish()
    }
}

impl StoreTarget {
    /// Snapshot and WAL on one caller-supplied [`Vfs`] (ADR-0145).
    ///
    /// The WAL prefix is `wal`. There is no native directory, so follow and
    /// `wal_dir` do not apply. The codec is [`SnapshotCodecKind::default`]
    /// (JSON on wasm32), which every build can write.
    pub fn from_vfs(vfs: Arc<dyn Vfs>) -> Self {
        on_vfs(vfs, SnapshotCodecKind::default())
    }

    /// [`from_vfs`](Self::from_vfs) with an explicit codec. A codec this build
    /// cannot write fails before the store is returned.
    ///
    /// The constructor is ADR-0623's writable pass on a caller-supplied
    /// VFS ([`from_vfs_with_codec_opening`](Self::from_vfs_with_codec_opening)
    /// at [`OpenMode::OpenOrCreate`]): a legacy `.cypherlite/` engine
    /// directory is adopted through one [`Vfs::rename`] before the
    /// sidecar is first read, with the same shape classification and
    /// refusals as the native adoption. [`from_vfs`] never adopts — it
    /// cannot fail — so the cold reads keep theirs.
    pub fn from_vfs_with_codec(vfs: Arc<dyn Vfs>, codec: SnapshotCodecKind) -> Result<Self> {
        Self::from_vfs_with_codec_opening(vfs, codec, OpenMode::OpenOrCreate, None)
    }

    /// [`from_vfs_with_codec`](Self::from_vfs_with_codec) carrying the
    /// open's mode and codec-specific open-time configuration — the
    /// `parse_uri_opening_with_config` shape for a caller-supplied VFS:
    /// the configuration is gated **before** ADR-0623's pre-read step,
    /// so a config-refused construction never reaches the writable
    /// leg's adoption rename — the native leg's fail-before-mutation
    /// order (every refusing check first, the rename last), shared by
    /// both legs. The pre-read step then runs mode-aware inside the
    /// construction (`codec::markdown::prepare_legacy_engine_dir_vfs`,
    /// the twin of the native open's pre-lease legs), so the mode
    /// threads past the refusal into the adoption itself — no bare
    /// writability bool at this boundary, the same way `open_store`
    /// threads `read_only` and `follow`. A writable construction adopts
    /// a legacy `.cypherlite/` engine directory; a read-only one refuses
    /// an un-adopted legacy markdown sidecar and leaves the mirror-only
    /// legacy shape (a classic store's schema mirror alone) inert —
    /// never renaming, exactly as the native read-only open behaves;
    /// a create-exclusive construction is left untouched. `None`
    /// configures nothing and gates nothing.
    pub fn from_vfs_with_codec_opening(
        vfs: Arc<dyn Vfs>,
        codec: SnapshotCodecKind,
        mode: OpenMode,
        config: Option<CodecOpenConfig>,
    ) -> Result<Self> {
        codec::check_available(codec)?;
        // The codec-configuration gate runs before the pre-read step:
        // the writable leg's adoption rename is a mutation, and a
        // config-refused construction must leave the caller's tree
        // untouched. The requested codec is the gate's proof — it is
        // the codec this construction resolves, mirroring the native
        // leg's `ensure_pre_lease(hint.or(requested))`.
        if let Some(config) = &config {
            config.ensure_pre_lease(Some(codec))?;
        }
        codec::markdown::prepare_legacy_engine_dir_vfs(&*vfs, mode)?;
        install_config(on_vfs(vfs, codec), config)
    }

    /// Set the Parquet loader's column-import opt-in (ADR-0734 point 2),
    /// resolved from the open's vortex-store opt-in. Off by default; the
    /// Parquet loader reads it to decide whether each node part's Arrow
    /// batches ride the engine's column-batch hook beside the compact
    /// records. A no-op knob in a build without the feature.
    #[doc(hidden)]
    pub fn set_column_import(&mut self, on: bool) {
        self.column_import = on;
    }

    /// Set the one promoted key a store-on restore stops installing into
    /// the compact records (ADR-0734 point 8's first slice). Off by
    /// default; the Parquet loader reads it to skip that key for a part
    /// that promotes it, because the column source carries it. A no-op
    /// knob in a build without the feature.
    #[doc(hidden)]
    pub fn set_premise_key(&mut self, key: Option<String>) {
        self.premise_key = key;
    }

    /// In-process WAL (`:memory:`). No timed checkpoint (ADR-0041).
    pub fn wal_is_memory(&self) -> bool {
        !self.wal_vfs.durable()
    }

    /// Both the snapshot VFS and the WAL are durable, so migrate-on-open
    /// may rewrite the store (ADR-0127 Decision 7: `:memory:` never
    /// migrates).
    pub(crate) fn is_fully_durable(&self) -> bool {
        self.vfs.durable() && !self.wal_is_memory()
    }

    /// Filesystem database directory, when this store is a native directory.
    pub fn filesystem_dir(&self) -> Option<&Path> {
        self.native_root.as_deref()
    }

    pub fn vfs(&self) -> Arc<dyn Vfs> {
        Arc::clone(&self.vfs)
    }

    pub(crate) fn wal_vfs(&self) -> (Arc<dyn Vfs>, &str) {
        (Arc::clone(&self.wal_vfs), self.wal_prefix.as_str())
    }

    /// The directory holding engine state — the codec's
    /// one typed layout fact ([`SnapshotCodecKind::engine_dir`]).
    pub fn engine_dir(&self) -> Option<&'static str> {
        self.codec.engine_dir()
    }

    pub fn snapshot_codec(&self) -> SnapshotCodecKind {
        self.codec
    }
}

/// The one place a `file://` prefix is stripped: every filesystem-URI caller
/// (open, reset, cold info) shares it. Call only after the remote-scheme
/// check; a bare path passes through unchanged.
#[cfg(not(target_arch = "wasm32"))]
fn filesystem_uri_path(uri: &str) -> &str {
    uri.strip_prefix("file://").unwrap_or(uri)
}

/// The local filesystem path for a store URI, with the classification
/// folded in (so no caller re-reads the string): `Ok(None)` for a memory
/// URI, `Ok(Some(path))` for a filesystem path or `file://` URI, `Err` for
/// a remote scheme — the same classification `parse_uri_inner` applies at
/// open. Surface-side sibling files (the auth token, ADR-0232) resolve
/// through here.
#[cfg(not(target_arch = "wasm32"))]
pub fn local_uri_path(uri: &str) -> Result<Option<&str>> {
    if is_memory_uri(uri) {
        return Ok(None);
    }
    if let Some(scheme) = remote_scheme(uri) {
        return Err(Error::storage(unsupported_remote_uri(scheme)));
    }
    Ok(Some(filesystem_uri_path(uri)))
}

fn remote_scheme(uri: &str) -> Option<&str> {
    if let Some((scheme, _)) = uri.split_once("://") {
        return valid_scheme(scheme).filter(|s| !s.eq_ignore_ascii_case("file"));
    }
    // A `scheme:/path` typo (single slash) must never fall through to the
    // filesystem branch, where it would create a literal `s3:` directory
    // relative to the process cwd.
    let (head, rest) = uri.split_once(':')?;
    if head.is_empty() || head.contains('/') || head.contains('\\') {
        return None;
    }
    // Windows absolute paths start with a drive letter: a single ASCII alpha
    // character, `:`, then a path separator (`C:\db`, `C:/db`). That is a
    // filesystem path, never a URI scheme — the lib tests open tempdir paths
    // of this shape on the windows-latest CI leg.
    if head.len() == 1 && (rest.starts_with('\\') || rest.starts_with('/')) {
        return None;
    }
    valid_scheme(head).filter(|s| !s.eq_ignore_ascii_case("file"))
}

fn valid_scheme(scheme: &str) -> Option<&str> {
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        .then_some(scheme)
}

fn unsupported_remote_uri(scheme: &str) -> String {
    if scheme.eq_ignore_ascii_case("s3") {
        "s3:// is not an engine URI; object storage belongs to clients implementing embedded Relate"
            .into()
    } else {
        format!(
            "unsupported URI scheme {scheme}:// (engine URIs are :memory:, a filesystem path, or file://)"
        )
    }
}

/// The one remote-scheme rejection: every filesystem-URI entry point — open
/// ([`parse_uri_inner`]), reset ([`reset_uri`]) and the cold store-info read
/// ([`crate::store_info_uri`]) — refuses `s3://`-style URIs with the same
/// typed error before touching the filesystem.
fn reject_remote_scheme(uri: &str) -> Result<()> {
    if let Some(scheme) = remote_scheme(uri) {
        return Err(Error::storage(unsupported_remote_uri(scheme)));
    }
    Ok(())
}

/// Delete snapshot files and the WAL for `uri`. No-op for `:memory:`.
///
/// Directory URIs stage the WAL before a separate root in private same-parent
/// tombstones; failed staging either restores both or leaves a fail-closed
/// recovery marker and reports retained data paths. A WAL tree overlapping the
/// root is refused unless it is the direct, physically contained `<root>/wal`.
/// `.rl` URIs unlink the bundle file (ADR-0074).
/// A final-component symlink or Windows reparse-point database URI is refused
/// with `Storage`; reset the physical path explicitly instead.
/// Remote schemes (`s3://`, …) error (ADR-0044).
pub fn reset_uri(uri: &str, wal_override: Option<&Path>) -> Result<()> {
    if is_memory_uri(uri) {
        return Ok(());
    }
    reject_remote_scheme(uri)?;
    reset_filesystem_uri(uri, wal_override)
}

#[cfg(target_arch = "wasm32")]
fn reset_filesystem_uri(_uri: &str, _wal_override: Option<&Path>) -> Result<()> {
    Err(Error::storage(WASM_FS_UNAVAILABLE))
}

#[cfg(not(target_arch = "wasm32"))]
fn reset_filesystem_uri(uri: &str, wal_override: Option<&Path>) -> Result<()> {
    let path = Path::new(filesystem_uri_path(uri));
    // A markdown store's root is a hand-authorable vault; the codec
    // refuses to reset it rather than deleting it (ADR-0406 §6).
    codec::markdown::refuse_reset(path)?;
    if is_bundle_path(path) {
        native_ownership::reject_reset_alias(path)?;
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(_) => (),
        }
        let (locked_path, lease) = BundleVfs::lock_host(path, vfs::HostAdmit::Exclusive)?;
        native_ownership::verify_reset_identity(
            path,
            &locked_path,
            relate_core::file_identity::of_file(&lease)?,
        )?;
        NativeVfs::check_identity(&lease, &locked_path)?;
        match std::fs::remove_file(locked_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        return Ok(());
    }
    reset_native_with(path, wal_override, |_| Ok(()))
}

#[cfg(test)]
mod tests;
