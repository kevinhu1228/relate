//! The store-committed config file (ADR-0719): `relate.yaml` at the
//! root of any directory store, or in-band inside a `.rl` bundle — the
//! store's client contract, user-owned and committed, which the engine
//! reads and never edits (a `.rl` bundle's in-band copy changes only by
//! a carry or by [`BundleSidecar`]). Read once at the top of
//! every fresh load
//! ([`crate::open::load_with_checkpoint_lsn`]), beside the codec's
//! snapshot rather than inside it, so both halves reach their owners:
//! the preview declaration travels out to the facade's resolution
//! union, and the markdown namespace's ontology locator threads into
//! the markdown codec's committed-ontology discovery.
//!
//! The file deserializes into one typed raw model ([`RawConfig`]) —
//! the model's fields are the format's key vocabulary, and serde's
//! `deny_unknown_fields` refuses any other key at either level, naming
//! the known ones. Every refusal names the file through [`file_error`]:
//! an unknown format version, an unknown key, a wrong value type, a
//! preview name outside the one registry, a locator that escapes the
//! root.
//!
//! Semantics are codec-scoped where the concept is: the `markdown:`
//! namespace is consulted only by the markdown codec's load, and is
//! inert on every other codec — a committed schema file is a markdown
//! vault's concept (the vault's durable form is the files themselves;
//! every other codec stores its ontology in its own WAL and snapshot,
//! ADR-0120). Inert is scoped to known keys: the section's shape
//! validates on every store, so a typo refuses on any codec, never
//! silently no-ops.

use relate_core::{PreviewFeatures, STORE_CONFIG_FILE};
use serde::Deserialize;

use crate::vfs::Vfs;
use crate::{Error, Result, StoreTarget};

/// The config format version this engine reads (ADR-0719 decision 2):
/// the file format's own forward compatibility, never an engine pin.
const FORMAT_VERSION: u64 = 1;

/// The store's client contract as the file declared it (ADR-0719):
/// the preview features the store asks its clients to admit, and the
/// markdown vault's ontology-file locator. Every preview name was
/// validated against the one registry, and the locator canonicalized,
/// before this value exists — the fields are private so no value can
/// skip either step, and consumers union and probe, never re-validate.
/// A root carrying no `relate.yaml` reads as [`Default`]: no preview
/// features, no locator — absent and empty declare the same contract.
#[derive(Debug, Default)]
pub struct StoreConfig {
    preview: PreviewFeatures,
    markdown_ontology: Option<String>,
}

impl StoreConfig {
    /// The store's declared preview features — the facade unions them
    /// into the open's resolved set (ADR-0719 decision 3). Empty when
    /// the key is absent or the list empty.
    pub fn preview(&self) -> PreviewFeatures {
        self.preview
    }

    /// The markdown vault's committed-ontology locator (ADR-0719
    /// decision 2: the `markdown.ontology` key), canonical root-relative
    /// form — the spelling the VFS opens, so it compares equal to a
    /// fixed spelling naming the same file. `None` when the key is
    /// absent; consulted by no codec besides markdown.
    pub(crate) fn markdown_ontology(&self) -> Option<&str> {
        self.markdown_ontology.as_deref()
    }
}

/// The file's typed raw model — the one statement of the format's key
/// vocabulary. `deny_unknown_fields` at both levels makes an unknown
/// key a refusal that names the known keys from these fields; a value
/// of the wrong type is serde's typed refusal.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    version: u64,
    #[serde(default)]
    preview: Vec<String>,
    #[serde(default)]
    markdown: RawMarkdown,
}

/// The `markdown:` namespace — the markdown codec's own section.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawMarkdown {
    ontology: Option<String>,
}

/// Every refusal of the file names it through this one wrap — the
/// config reader's and the markdown discovery's own locator refusals
/// alike, so one file's refusals share one prefix and one error class.
pub(crate) fn file_error(reason: impl std::fmt::Display) -> Error {
    named_file_error(STORE_CONFIG_FILE, reason)
}

/// [`file_error`] for a file at another spelling — the `.rl` sidecar,
/// named by its host path so the refusal points at the file to fix.
fn named_file_error(file: &str, reason: impl std::fmt::Display) -> Error {
    Error::storage(format!("store config file {file}: {reason}"))
}

/// Read and validate the store's committed config, [`Default`] when the
/// root carries no such file. The reader is codec-blind by design:
/// shape validation is global (every present file validates whole,
/// naming the file), while the markdown namespace's semantics are
/// scoped where the locator is consumed — the markdown codec's load,
/// the only arm the storage dispatch threads it into.
pub(crate) fn read(target: &StoreTarget) -> Result<StoreConfig> {
    peek_vfs_config(&*target.vfs())
}

/// The root's config file — its exact bytes and the validated contract
/// they declare — `None` when the root carries no such file: the one
/// read-and-validate step [`read`] and [`carry`] share.
fn read_root(vfs: &dyn Vfs) -> Result<Option<(Vec<u8>, StoreConfig)>> {
    let Some(bytes) = read_bytes(vfs, STORE_CONFIG_FILE)? else {
        return Ok(None);
    };
    let config = parse(&bytes, STORE_CONFIG_FILE)?;
    Ok(Some((bytes, config)))
}

/// The publish/clone carry (ADR-0719): `dest` — a store the engine is
/// creating — receives `source`'s committed files as their exact bytes,
/// and the destination's own open re-resolves them. Two files ride it:
///
/// - the config file, re-validated at the cut; a file that no longer
///   parses refuses the carry (and the clone) rather than planting a
///   broken contract in a fresh artifact;
/// - the destination codec's committed-schema carry
///   ([`crate::codec::CodecOps::carry_committed_schema`]): into a
///   markdown destination, the committed ontology file the source
///   resolves, at the same root-relative path; every other codec stores
///   its schema in its snapshot, where the checkpoint already carried it.
///
/// A source carrying neither file carries nothing.
pub fn carry(source: &StoreTarget, dest: &StoreTarget) -> Result<()> {
    let config = match read_root(&*source.vfs())? {
        Some((bytes, config)) => {
            crate::vfs::atomic_write(&*dest.vfs(), STORE_CONFIG_FILE, &bytes)?;
            config
        }
        None => StoreConfig::default(),
    };
    (crate::codec::codec_ops(dest.codec).carry_committed_schema)(&*source.vfs(), dest, &config)
}

/// The committed config of the directory store at `uri`, read BEFORE the
/// open resolves the store's codec (ADR-0719) — so a preview row that
/// gates a storage representation (the Vortex shard codec, ADR-0703) can
/// be declared by the store itself. A memory URI, a `.rl` bundle (always
/// Parquet), a remote scheme or a missing path reads as the default; the
/// open re-reads the file under its lease, and a refusal here is the same
/// refusal, earlier.
#[doc(hidden)]
pub fn peek_directory_config(uri: &str) -> Result<StoreConfig> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Ok(Some(path)) = crate::local_uri_path(uri) else {
            return Ok(StoreConfig::default());
        };
        let path = std::path::Path::new(path);
        if crate::is_bundle_path(path) || !path.is_dir() {
            return Ok(StoreConfig::default());
        }
        peek_vfs_config(&crate::vfs::NativeVfs::new(path))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = uri;
        Ok(StoreConfig::default())
    }
}

/// [`peek_directory_config`] for a caller-supplied VFS root.
#[doc(hidden)]
pub fn peek_vfs_config(vfs: &dyn Vfs) -> Result<StoreConfig> {
    Ok(read_root(vfs)?.map_or_else(StoreConfig::default, |(_, config)| config))
}

/// The spelling a consumed `.rl` sidecar is renamed to (ADR-0719
/// decision 8), so the next open does not import it again.
pub const LOADED_STORE_CONFIG_FILE: &str = "relate.loaded.yaml";

/// The `.rl` sidecar import (ADR-0719 decision 8): a bundle's config
/// lives in-band, where no editor reaches it, so a `relate.yaml` beside
/// the bundle's host file is the edit. A writable open reads and
/// validates it whole BEFORE the bundle opens ([`Self::read`] — a refusal
/// names the file and changes nothing, not even creating a missing
/// bundle), then applies it under the bundle's exclusive lock, before
/// the config read, so the open resolves the imported contract
/// ([`Self::apply`]): the in-band copy becomes durable first — a file
/// with no YAML content clears it — and only then is the host file
/// renamed to [`LOADED_STORE_CONFIG_FILE`]. A crash between the two
/// steps leaves the sidecar in place, and the next open imports the
/// same bytes again. (A bundle inside a directory store's root never
/// gets here: the open refuses it as nested under that store's
/// identity, so a store's own `relate.yaml` is never consumed as a
/// sidecar.)
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct BundleSidecar {
    host: crate::vfs::NativeVfs,
    /// The validated file's exact bytes, as read.
    bytes: Vec<u8>,
    /// Whether the file holds no YAML content — the clear spelling.
    clears: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl BundleSidecar {
    /// Read and validate the sidecar beside `bundle_path`, `None` when
    /// there is none.
    pub(crate) fn read(bundle_path: &std::path::Path) -> Result<Option<Self>> {
        let host_dir = bundle_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let host = crate::vfs::NativeVfs::new(host_dir);
        let label = host_dir.join(STORE_CONFIG_FILE).display().to_string();
        let Some(bytes) = read_bytes(&host, &label)? else {
            return Ok(None);
        };
        let clears = declared_config(&bytes, &label)?.is_none();
        Ok(Some(Self {
            host,
            bytes,
            clears,
        }))
    }

    /// Make the sidecar the bundle's own copy, then mark it consumed. A
    /// host file edited since [`Self::read`] is left in place for the
    /// next writable open to import, never renamed as if it had landed.
    pub(crate) fn apply(self, bundle: &dyn Vfs) -> Result<()> {
        if self.clears {
            if bundle.exists(STORE_CONFIG_FILE)? {
                bundle.remove_file(STORE_CONFIG_FILE)?;
            }
        } else {
            crate::vfs::atomic_write(bundle, STORE_CONFIG_FILE, &self.bytes)?;
        }
        if !self.host.exists(STORE_CONFIG_FILE)? {
            return Ok(());
        }
        // Consume in one step, then confirm: the rename moves whatever the
        // host file holds now, so the renamed copy is compared with the
        // bytes that landed — an edit that raced in since `read` is
        // renamed back, for the next writable open to import. A renamed
        // copy that cannot be read back (an edit past the bound raced in)
        // is restored the same way: nothing is ever left marked consumed
        // unless it is the bytes that landed.
        self.host
            .rename(STORE_CONFIG_FILE, LOADED_STORE_CONFIG_FILE)?;
        let consumed = crate::snapshot::read_bounded_vfs_path(
            &self.host,
            LOADED_STORE_CONFIG_FILE,
            &crate::snapshot::STORE_CONFIG,
        );
        if consumed.as_deref().ok() != Some(self.bytes.as_slice()) {
            self.host
                .rename(LOADED_STORE_CONFIG_FILE, STORE_CONFIG_FILE)?;
        }
        self.host.sync_dir("")
    }
}

/// The file's exact bytes — the bounded read of [`STORE_CONFIG_FILE`]
/// on `vfs`, `None` when it carries no such file. `label` is only how a
/// refusal names the file (the sidecar's host path); the path read is
/// always [`STORE_CONFIG_FILE`] at `vfs`'s root.
fn read_bytes(vfs: &dyn Vfs, label: &str) -> Result<Option<Vec<u8>>> {
    if !vfs.exists(STORE_CONFIG_FILE)? {
        return Ok(None);
    }
    crate::snapshot::read_bounded_vfs_path(vfs, STORE_CONFIG_FILE, &crate::snapshot::STORE_CONFIG)
        .map(Some)
        .map_err(|e| named_file_error(label, e))
}

/// The one parse: deserialize the raw model, then resolve its two
/// typed values; `file` names the file in a refusal.
fn parse(bytes: &[u8], file: &str) -> Result<StoreConfig> {
    Ok(declared_config(bytes, file)?.unwrap_or_default())
}

/// The contract the bytes declare, validated — `None` when the file holds
/// no YAML content at all: the one typed answer every reader of the file
/// branches on (the default contract at a root, the clear as a sidecar).
fn declared_config(bytes: &[u8], file: &str) -> Result<Option<StoreConfig>> {
    declared(bytes, file)?
        .map(|document| config_of(document, file))
        .transpose()
}

/// The document the bytes declare — the frontmatter grammar's
/// restricted YAML 1.2 (JSON is a subset) — or `None` when the file holds
/// no YAML content at all (empty, blank, or comments only). The grammar
/// answers that, and every reader of the file branches on its one
/// answer: a content-free file declares the default contract at a store
/// root and clears a bundle's copy as a sidecar.
fn declared(bytes: &[u8], file: &str) -> Result<Option<serde_json::Value>> {
    let text = std::str::from_utf8(bytes).map_err(|e| named_file_error(file, e))?;
    match relate_markdown::parse_yaml_document(text).map_err(|e| named_file_error(file, e))? {
        relate_markdown::YamlDocument::Value(document) => Ok(Some(document)),
        relate_markdown::YamlDocument::Blank | relate_markdown::YamlDocument::CommentsOnly => {
            Ok(None)
        }
    }
}

/// The declared document as the store's contract: the raw model, then
/// its two typed values.
fn config_of(document: serde_json::Value, file: &str) -> Result<StoreConfig> {
    let raw = raw_config(document, file)?;
    Ok(StoreConfig {
        // An unknown name is the registry's semantic refusal: its reason
        // takes the one file wrap, the locator's refusal's twin. Any other
        // failure class propagates as itself.
        preview: preview_of(&raw.preview).map_err(|error| match error {
            Error::Semantic(reason) => named_file_error(file, reason),
            other => other,
        })?,
        markdown_ontology: raw
            .markdown
            .ontology
            .as_deref()
            .map(canonical_locator)
            .transpose()
            .map_err(|reason| named_file_error(file, reason))?,
    })
}

/// The document as the raw model: deserialized with unknown keys
/// refused, and the format version checked.
fn raw_config(value: serde_json::Value, file: &str) -> Result<RawConfig> {
    let raw: RawConfig = serde_json::from_value(value).map_err(|e| named_file_error(file, e))?;
    if raw.version != FORMAT_VERSION {
        return Err(named_file_error(
            file,
            format!(
                "format version {} is not one this engine reads \
                 (this engine reads version {FORMAT_VERSION})",
                raw.version
            ),
        ));
    }
    Ok(raw)
}

/// The declared preview list, each item one name resolved against the
/// registry — a typed list never round-trips through the comma grammar,
/// so an item carrying a comma is one unknown name, not two features.
/// The registry's refusal stays typed; [`config_of`] wraps its reason
/// through the one file wrap, the same as [`canonical_locator`]'s.
fn preview_of(names: &[String]) -> Result<PreviewFeatures> {
    PreviewFeatures::from_names(
        &format!("{STORE_CONFIG_FILE} preview"),
        names.iter().map(String::as_str),
    )
}

/// The locator in canonical root-relative form, through the VFS's own
/// root-relative policy (`.` and empty segments skipped; `..`,
/// backslashes, absolute paths and drive prefixes refused) — the
/// spelling the VFS opens, so `./ontology.yaml` and `ontology.yaml` are
/// one file.
fn canonical_locator(path: &str) -> std::result::Result<String, String> {
    match crate::vfs::root_relative_segments(path) {
        Ok(segments) if !segments.is_empty() => Ok(segments.join("/")),
        _ => Err(format!(
            "the markdown.ontology locator {path:?} must be a non-empty path relative \
             to the store root, without .. segments, backslashes or a drive prefix"
        )),
    }
}

#[cfg(test)]
mod tests;
