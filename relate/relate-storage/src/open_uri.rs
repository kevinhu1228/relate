//! The two arms of [`parse_filesystem_uri`](crate::parse_filesystem_uri)
//! — the `.rl` single-file bundle open and the native-directory open —
//! kept out of the crate root so the entry point stays the two-arm
//! dispatch it is. Both arms carry the open's mode and codec
//! configuration; the native arm owns the pre-lease phase sequence
//! (ADR-0623, ADR-0738) and the lease.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use relate_core::Result;

use crate::{
    codec, install_config, on_vfs, BundleVfs, NativeVfs, OpenMode, SnapshotCodecKind, StoreTarget,
    Vfs,
};

/// The `.rl` single-file arm: the pre-create codec-configuration gate,
/// the mode's bundle open, and the target install. No native lease
/// stands behind a bundle. The gate and the open share one `match` on
/// the mode — a mode's gate condition and its open belong together, not
/// bridged by a bool a new mode could desynchronize.
/// A bundle always resolves Parquet — its snapshot is the bundle's
/// Parquet objects, so the WAL-layout hint can never name its codec:
/// the one spelling of the created-bundle codec this arm judges
/// against and constructs with.
const BUNDLE_CODEC: SnapshotCodecKind = SnapshotCodecKind::Parquet;

/// The pre-create codec-configuration gate: a bundle this open will
/// create resolves the requested codec or the build default, so a
/// markdown-only codec configuration is decidable — and refused —
/// before the create materializes the bundle, the same pre-create
/// contract the native arm's pre-lease refusal upholds. An existing
/// bundle keeps the post-resolution install: its store, not this
/// decision, names the codec.
fn ensure_bundle_pre_lease(config: Option<&crate::CodecOpenConfig>) -> Result<()> {
    codec::open_config::ensure_pre_lease(config, Some(BUNDLE_CODEC))
}

pub(crate) fn open_bundle_uri(
    path: &Path,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<crate::CodecOpenConfig>,
) -> Result<StoreTarget> {
    // The bundle arm's own precondition, beside its every other rule: a
    // bundle open never carries a caller-supplied WAL directory.
    if wal_dir.is_some() {
        return Err(relate_core::Error::storage(
            "wal_dir is not supported for .rl single-file databases",
        ));
    }
    // The `.rl` sidecar import (ADR-0719 decision 8) is the writable
    // adopt-or-create open's alone: a read-only open leaves the sidecar
    // for the next writable one, and a create-exclusive open is a
    // publish whose own carry decides the destination's file. The
    // sidecar validates BEFORE the open, so a refused one leaves no
    // bundle the open would otherwise have created.
    let (bundle, sidecar) = match mode {
        OpenMode::CreateExclusive => {
            ensure_bundle_pre_lease(config.as_ref())?;
            (BundleVfs::open_create_exclusive(path)?, None)
        }
        // The same emptiness fact `open_or_create` initializes on: a
        // missing or zero-length host file is a create.
        OpenMode::OpenOrCreate => {
            if BundleVfs::open_would_initialize(path)? {
                ensure_bundle_pre_lease(config.as_ref())?;
            }
            let sidecar = crate::store_config::BundleSidecar::read(path)?;
            (BundleVfs::open_or_create(path)?, sidecar)
        }
        OpenMode::ReadOnly => (BundleVfs::open_read_only(path)?, None),
    };
    let vfs: Arc<dyn Vfs> = Arc::new(bundle);
    let mut target = on_vfs(vfs, BUNDLE_CODEC);
    target.codec = codec::resolve_codec(&target, requested)?;
    // No native lease behind a bundle; the installer's own refusal
    // covers a mismatched configuration (a created-exclusive bundle is
    // removed by the publish path's cleanup).
    let target = install_config(target, config)?;
    // Last, under the bundle's exclusive lock, before the load reads
    // the config: the validated sidecar becomes the in-band copy.
    if let Some(sidecar) = sidecar {
        sidecar.apply(&*target.vfs)?;
    }
    Ok(target)
}

/// Rebase a caller-supplied WAL directory that spells the legacy engine
/// directory onto the adopted spelling: a pre-rename
/// `<root>/.cypherlite/wal` layout meant "the engine's WAL directory",
/// and that directory follows the adoption. Taken verbatim before the
/// rename, the caller's WAL would strand both ways — a fresh vault born
/// carrying both spellings, a legacy vault's WAL renamed away from
/// under the lease pointing at it.
fn rebase_legacy_wal_dir(root: &Path, wal_dir: PathBuf) -> PathBuf {
    let legacy = root.join(codec::markdown::LEGACY_ENGINE_DIR);
    match wal_dir.strip_prefix(&legacy) {
        Ok(under) => root.join(codec::markdown::ENGINE_DIR).join(under),
        Err(_) => wal_dir,
    }
}

/// The native-directory arm: the sequenced phases before the lease —
/// the read-only sidecar refusal, the codec hint, the pre-lease
/// configuration gate, the legacy-layout adoption, and the WAL-path
/// resolution with its marker legs — then the mode's lease and the
/// store target.
pub(crate) fn open_native_uri(
    path: &Path,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<crate::CodecOpenConfig>,
) -> Result<StoreTarget> {
    // ADR-0623's mode split, read-only first: a read-only open refuses
    // an un-adopted legacy markdown sidecar before any other check —
    // the order the pins assert. A create-exclusive open leaves the
    // store untouched (its lease refuses a populated directory, so
    // adoption must not mutate one first). The writable adoption runs
    // LAST, immediately before the lease — after every check below
    // that can still refuse this open — so a refused open never
    // renames the user's directory.
    if mode == OpenMode::ReadOnly {
        crate::native_ownership::refuse_unadopted_legacy(path)?;
    }
    // One hint decision, derived once: the codec whose evidence this open
    // proves before the lease — `Some(Markdown)` when the open is markdown
    // (requested, or an engine-written sidecar at either spelling says
    // so), otherwise `None`: no evidence, the classic family's shared
    // `wal/` layout. The either-spelling probe is what lets the
    // adoption run last: no check below needs the rename to have
    // happened. The bundle arm does not read the hint at all: a
    // created bundle always resolves Parquet, so it hands the
    // codec-config gate that proof directly. `resolve_codec` after the
    // lease stays authoritative for every other conflict shape.
    let hint = codec::markdown::prepare_lease(path, requested)?;
    // The codec-specific open-time configuration installs — or is
    // refused — before the lease below materializes a WAL directory and
    // its role marker, so a refused open on a fresh path leaves nothing
    // behind (the fail-before-lease contract the CSV and memory-limit
    // knobs established).
    codec::open_config::ensure_pre_lease(config.as_ref(), hint.or(requested))?;
    // The last step before the lease (ADR-0623, ADR-0738): every check
    // that can still refuse this open has spoken — now the writable
    // pass adopts the root's legacy layout, markers first then the
    // engine directory (the one sequenced entry), and the lease below
    // locks the adopted layout.
    if mode == OpenMode::OpenOrCreate {
        crate::native_ownership::adopt_legacy_layout(path)?;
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
        Some(dir) => rebase_legacy_wal_dir(path, dir),
        // The hint codec's `wal_dir` owns the directory layout for both
        // arms (ADR-0406 §3); no evidence takes the build default's, the
        // classic codecs' shared `wal/`.
        None => path.join(hint.unwrap_or(SnapshotCodecKind::Json).wal_dir()),
    };
    // ADR-0738, per mode, after the WAL path is resolved (the
    // engine-directory rename above may have just moved the tree the
    // WAL markers live in): each mode's post-WAL phase — the writable
    // leg adopts the WAL directory's markers (a cheap no-op re-probe
    // when the WAL is the root the root leg already adopted), the
    // read-only leg never adopts and refuses closed naming the one
    // writable open that adopts it, the create-exclusive leg keeps its
    // populated-directory refusal — then the lease.
    let (dir, wal, lease) = match mode {
        OpenMode::OpenOrCreate => {
            crate::native_ownership::adopt_legacy_markers(&wal_path)?;
            crate::native_ownership::lease(path, &wal_path)?
        }
        OpenMode::ReadOnly => {
            crate::native_ownership::refuse_unadopted_legacy_markers(path, &wal_path)?;
            crate::native_ownership::lease_readonly(path, &wal_path)?
        }
        OpenMode::CreateExclusive => crate::native_ownership::lease_creating(path, &wal_path)?,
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
    };
    target.codec = codec::resolve_codec(&target, requested)?;
    install_config(target, config)
}
