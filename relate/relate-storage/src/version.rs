//! Store-version registry (ADR-0127): the single source of truth for the
//! version marker of every durable subsystem — the Parquet manifest's
//! `format_version`, the JSON snapshot's `value_encoding`, the WAL segment
//! magic and the `.rl` bundle superblock magic + `VERSION`. Writers take
//! their current marker from here and readers gate on the readable sets
//! declared here; a future format ADR changes this module and nothing else
//! to declare a new version (ADR-0120 is the first consumer).
//!
//! Every gate — the ADR-0114 unknown-version rejections, the WAL ownership
//! admission, and migrate-on-open — consults the one per-marker
//! [`Classification`]. Detection is the marker the codec loader already
//! decoded: snapshot loaders construct the post-gate [`SnapshotMarker`] at
//! their own readable gate and return it with the decoded state, so
//! detection costs no extra I/O (Decision 2). [`MigrationReport`] records
//! what migrate-on-open rewrote (Decision 8).

mod report;

pub(crate) use report::{annotate_legacy_failure, MigrationReport, Subsystem};

/// How a persisted version marker compares to what this binary writes and
/// can read (ADR-0127 Decision 2). Every version gate and the
/// migrate-on-open decision consult this one classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Classification<T> {
    /// What this binary writes.
    Current,
    /// Readable but older than current: migrate-on-open rewrites it.
    Legacy(T),
    /// Not in the readable set: open fails at the ADR-0114 gate.
    Unreadable(T),
}

/// Snapshot manifest `format_version` facts — codec-neutral (every codec
/// that writes a `manifest.json` gates on them). Compiled unconditionally:
/// the Vortex codec's storage half always writes and reads a manifest
/// (ADR-0665), with or without the Parquet codec (ADR-0105).
pub(crate) mod manifest {
    use super::Classification;

    /// Oldest manifest this binary can load.
    pub(crate) const MIN_READABLE_VERSION: u32 = 1;
    /// What this binary writes while the manifest selects no ontology
    /// object and the codec writes the legacy part encoding — the
    /// experimental codecs only (ADR-0537); the Parquet codec writes the
    /// wide pair (ADR-0553).
    pub(crate) const CURRENT_VERSION: u32 = 3;
    /// What this binary writes when the manifest selects an ontology object
    /// and the codec writes the legacy part encoding (ADR-0120 §5). A v4
    /// manifest is a v3 manifest plus the ontology selection.
    pub(crate) const ONTOLOGY_VERSION: u32 = 4;
    /// What the Parquet codec writes for a store without an ontology
    /// object (ADR-0553): one typed column per promoted property key plus
    /// a residual tagged-JSON tail (ADR-0534), a vector stored as its
    /// packed buffer (ADR-0735). Version 5 is the same layout with the
    /// element-wise vector spelling.
    pub(crate) const WIDE_VERSION: u32 = 7;
    /// What the Parquet codec writes when the manifest selects an ontology
    /// object (ADR-0120 §5): a v8 manifest is a v7 manifest plus
    /// `ontology_path`.
    pub(crate) const WIDE_ONTOLOGY_VERSION: u32 = 8;
    /// The wide pair before ADR-0735: readable, rewritten at the next
    /// checkpoint.
    const PRE_PACKED_WIDE_VERSION: u32 = 5;
    const PRE_PACKED_WIDE_ONTOLOGY_VERSION: u32 = 6;
    /// Every readable version; v1/v2 use the monolithic
    /// `nodes.parquet`/`relationships.parquet` fallback reader (ADR-0005,
    /// pre-ADR-0022 shards), v3/v4 carry the legacy tagged-JSON property
    /// column, v5/v6 wide-column parts (ADR-0534).
    pub(crate) const READABLE: &[u32] = &[
        MIN_READABLE_VERSION,
        2,
        CURRENT_VERSION,
        ONTOLOGY_VERSION,
        PRE_PACKED_WIDE_VERSION,
        PRE_PACKED_WIDE_ONTOLOGY_VERSION,
        WIDE_VERSION,
        WIDE_ONTOLOGY_VERSION,
    ];

    /// The version a manifest is written with (ADR-0120 §8: the format
    /// follows the content; ADR-0534: the part encoding follows the
    /// codec — the wide pair for a codec that writes wide parts, the
    /// legacy pair for one that does not): the ontology half of each pair
    /// when the manifest selects an ontology object. The width derives
    /// from the codec the writer already knows; the ontology half is the
    /// one content fact, named.
    pub(crate) fn version_for_write(has_ontology: bool, wide: bool) -> u32 {
        match (has_ontology, wide) {
            (true, true) => WIDE_ONTOLOGY_VERSION,
            (false, true) => WIDE_VERSION,
            (true, false) => ONTOLOGY_VERSION,
            (false, false) => CURRENT_VERSION,
        }
    }

    /// Whether a manifest version is the wide pair this binary writes
    /// (ADR-0534, ADR-0735) — the one predicate over it, so the
    /// version-to-encoding mapping lives only in this registry. A previous
    /// manifest that is not (a legacy part encoding, or the wide pair
    /// before packed vectors) makes the next checkpoint rewrite every part,
    /// so the one upgrade leaves no element-wise vector behind.
    /// Parquet-gated: the wide pair is the Parquet codec's, so an
    /// experimental-manifest build without Parquet never reads it.
    #[cfg(parquet_codec)]
    pub(crate) fn writes_wide(version: u32) -> bool {
        matches!(version, WIDE_VERSION | WIDE_ONTOLOGY_VERSION)
    }

    /// Classify a decoded manifest `format_version` against the content it
    /// carries (ADR-0127 Decision 2, ADR-0120 §8). Both pairs this binary
    /// writes are current — the legacy `(3, no ontology)` / `(4, ontology)`
    /// of the experimental codecs (ADR-0537) and the wide pair
    /// [`WIDE_VERSION`] / [`WIDE_ONTOLOGY_VERSION`] the Parquet codec writes
    /// (ADR-0553, ADR-0735; the `(5, 6)` pair before packed vectors is
    /// readable legacy); a
    /// legacy-encoded Parquet store upgrades to the wide pair at its next
    /// checkpoint, never the reverse. Every other readable pair is legacy
    /// and migrate-on-open normalizes it to the content's version.
    pub(crate) fn classify(version: u32, has_ontology: bool) -> Classification<u32> {
        let writes = [
            version_for_write(has_ontology, false),
            version_for_write(has_ontology, true),
        ];
        if writes.contains(&version) {
            Classification::Current
        } else if READABLE.contains(&version) {
            Classification::Legacy(version)
        } else {
            Classification::Unreadable(version)
        }
    }

    /// The ADR-0114 gate for a decoded manifest `format_version`:
    /// classify it and reject an unreadable store with this subsystem's
    /// one unsupported-version error; a readable version comes back as
    /// the [`super::SnapshotMarker`] the loader hands to its caller.
    pub(crate) fn gate(
        version: u32,
        has_ontology: bool,
    ) -> relate_core::Result<super::SnapshotMarker> {
        match classify(version, has_ontology) {
            Classification::Current => Ok(super::SnapshotMarker::Current),
            Classification::Legacy(version) => {
                Ok(super::SnapshotMarker::Legacy(super::LegacyMarker {
                    subsystem: super::Subsystem::Manifest,
                    from: u64::from(version),
                }))
            }
            Classification::Unreadable(version) => Err(relate_core::Error::storage(format!(
                "unsupported snapshot version {version}"
            ))),
        }
    }
}

/// JSON snapshot: `graph.json` `value_encoding`. The envelope has no
/// separate `format_version`; this marker *is* the JSON codec's version
/// dimension (ADR-0127 Decision 1). The persisted shape (`Option<u64>`,
/// absent means encoding 1) is normalized by each load entry, which owns
/// its own absent policy (the JSON codec's is `unwrap_or(ABSENT)`); the
/// registry itself classifies the concrete marker.
pub(crate) mod value_encoding {
    use super::Classification;

    /// The version an absent marker means, and the oldest this binary loads.
    pub(crate) const ABSENT: u64 = 1;
    /// What this binary writes while `graph.json` carries no ontology
    /// document: a vector stored as its packed buffer (ADR-0735).
    pub(crate) const CURRENT_VERSION: u64 = 4;
    /// What this binary writes when `graph.json` carries the inline
    /// `ontology` document (ADR-0120 §6): [`CURRENT_VERSION`] plus that
    /// field.
    pub(crate) const ONTOLOGY_VERSION: u64 = 5;
    /// What this binary writes when the checkpoint's property content
    /// crossed a UUID (ADR-0747): the v2 property codec plus the `uuid`
    /// tag. An older binary meeting that tag would silently decode a user
    /// MAP (the unknown-`__type` fallback), so the marker refuses it
    /// closed at the gate instead — the same tripwire ADR-0120 gave the
    /// ontology field. It outranks the ontology dimension: a UUID-bearing
    /// checkpoint stamps it whether or not it carries an ontology, and
    /// the ontology's presence still rides content probing. The marker
    /// lands as 6: ADR-0735 claimed 4 and 5 for the packed-vector pair
    /// between this decision's acceptance and its implementation.
    pub(crate) const UUID_VERSION: u64 = 6;
    /// Encodings 2 and 3 before ADR-0735: the element-wise vector
    /// spelling; readable, rewritten at the next checkpoint.
    const PRE_PACKED_VERSION: u64 = 2;
    const PRE_PACKED_ONTOLOGY_VERSION: u64 = 3;
    /// Every readable marker the Current checks did not claim: the absent
    /// marker, the pre-packed pair (ADR-0735), and the content pair
    /// stamped against other content — each rewritten at the next
    /// checkpoint. The uuid marker is a member of classify's `writes`
    /// set (claimed before this list is consulted), so it is deliberately
    /// not listed here — the list states exactly what it answers, so the
    /// vocabulary has no second spelling.
    pub(crate) const READABLE: &[u64] = &[
        ABSENT,
        PRE_PACKED_VERSION,
        PRE_PACKED_ONTOLOGY_VERSION,
        CURRENT_VERSION,
        ONTOLOGY_VERSION,
    ];

    /// The encoding `graph.json` is written with (ADR-0120 §8: the format
    /// follows the content): [`UUID_VERSION`] when the content crossed a
    /// UUID, else [`ONTOLOGY_VERSION`] when it carries the inline ontology
    /// document, else [`CURRENT_VERSION`].
    pub(crate) fn version_for_write(content: WriteContent) -> u64 {
        if content.has_uuid {
            UUID_VERSION
        } else if content.has_ontology {
            ONTOLOGY_VERSION
        } else {
            CURRENT_VERSION
        }
    }

    /// The two content facts that pick a write marker (ADR-0747) — named
    /// fields, never two adjacent booleans a swapped call could silently
    /// mis-stamp; a UUID outranks an ontology (see [`UUID_VERSION`]).
    #[derive(Clone, Copy)]
    pub(crate) struct WriteContent {
        pub(crate) has_ontology: bool,
        pub(crate) has_uuid: bool,
    }

    /// The current marker for uuid-free content — the one spelling of the
    /// "expected current version" fact, consulted by [`classify`] (the
    /// Current check for the content pair) and by the markdown loader's
    /// absent-marker default (a marker-less vault sidecar is a current
    /// engine's file and cannot carry the `uuid` tag, ADR-0747).
    pub(crate) fn current_for(has_ontology: bool) -> u64 {
        version_for_write(WriteContent {
            has_ontology,
            has_uuid: false,
        })
    }

    /// Which property codec decodes a marker (ADR-0747): the one table
    /// the JSON property loader consults — never a numeric range
    /// re-derived at a call site. `None` is the unsupported marker.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum PropertyCodec {
        Legacy,
        V2,
    }

    /// The marker vocabulary and its codec, declared once — the rows
    /// `property_codec` looks up, so a marker a new format decision adds
    /// is stamped, classified and given a codec from this one table.
    const MARKERS: &[(u64, PropertyCodec)] = &[
        (ABSENT, PropertyCodec::Legacy),
        (PRE_PACKED_VERSION, PropertyCodec::V2),
        (PRE_PACKED_ONTOLOGY_VERSION, PropertyCodec::V2),
        (CURRENT_VERSION, PropertyCodec::V2),
        (ONTOLOGY_VERSION, PropertyCodec::V2),
        (UUID_VERSION, PropertyCodec::V2),
    ];

    pub(crate) fn property_codec(marker: u64) -> Option<PropertyCodec> {
        MARKERS
            .iter()
            .find(|(m, _)| *m == marker)
            .map(|(_, codec)| *codec)
    }

    /// Classify a decoded `value_encoding` marker against the content it
    /// carries. Only the pair the writer emits is current — `(4, no
    /// ontology)` or `(5, ontology)` — and the uuid marker (6) is current
    /// unconditionally: it declares only that the file may carry `uuid`
    /// tags, which every binary that understands the marker decodes, and the
    /// uuid-bearing dimension cannot be probed before decode. Every other
    /// readable pair is legacy and migrate-on-open normalizes it to the
    /// content's version. The caller normalizes its own absent marker
    /// (each load entry states its absent policy once).
    pub(crate) fn classify(marker: u64, has_ontology: bool) -> Classification<u64> {
        // The writes array, exactly as the manifest registry's sibling
        // classify spells it: the content pair plus the uuid marker, one
        // Current set — no early return, no special-case paragraph.
        let writes = [current_for(has_ontology), UUID_VERSION];
        if writes.contains(&marker) {
            Classification::Current
        } else if READABLE.contains(&marker) {
            Classification::Legacy(marker)
        } else {
            Classification::Unreadable(marker)
        }
    }

    /// The load entries' one two-step resolve: normalize the persisted
    /// marker (the caller's absent policy supplies the default — the
    /// JSON entry's `ABSENT`, the markdown entry's `current_for`), gate
    /// it, and hand back the concrete decode encoding beside the open
    /// report's marker. One spelling of the pair every classic load
    /// performs (ADR-0747).
    pub(crate) fn resolve(
        marker: Option<u64>,
        absent: u64,
        has_ontology: bool,
    ) -> relate_core::Result<(u64, super::SnapshotMarker)> {
        let marker = marker.unwrap_or(absent);
        Ok((marker, gate(marker, has_ontology)?))
    }

    /// The ADR-0114 gate for a decoded `value_encoding` marker: classify
    /// it and reject an unreadable store with this subsystem's one
    /// unsupported-version error, handing back the
    /// [`super::SnapshotMarker`] for the caller's open report. The
    /// caller normalizes absence and keeps its own concrete marker for
    /// decode (its load entry owns that policy) — the gate never hands
    /// back an argument it was just given.
    pub(crate) fn gate(
        marker: u64,
        has_ontology: bool,
    ) -> relate_core::Result<super::SnapshotMarker> {
        match classify(marker, has_ontology) {
            Classification::Current => Ok(super::SnapshotMarker::Current),
            Classification::Legacy(version) => {
                Ok(super::SnapshotMarker::Legacy(super::LegacyMarker {
                    subsystem: super::Subsystem::ValueEncoding,
                    from: version,
                }))
            }
            Classification::Unreadable(other) => Err(relate_core::Error::storage(format!(
                "unsupported graph value encoding: {other}"
            ))),
        }
    }
}

/// What a checkpoint dump stamped (ADR-0747): the report
/// `CheckpointDump` hands back, one typed variant per marker subsystem —
/// so a caller that must name the published marker (the migrate-on-open
/// report) reads the fact, never an `Option` whose `None` encodes a
/// codec identity, never a prediction over a second walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishedMarker {
    /// The Parquet codec's manifest `format_version`.
    ManifestVersion(u32),
    /// The classic codecs' `graph.json` / sidecar `value_encoding`.
    ValueEncoding(u64),
}

impl PublishedMarker {
    /// The stamped marker value, either subsystem.
    pub(crate) fn version(self) -> u64 {
        match self {
            Self::ManifestVersion(v) => u64::from(v),
            Self::ValueEncoding(v) => v,
        }
    }
}

/// WAL: segment identity magic. `MDBWAL01` is de-facto WAL version 1;
/// ADR-0120's `MDBWAL02` is the second readable magic (ADR-0127
/// Decision 5), written on segments created while the store holds an
/// ontology so older binaries fail closed before they could trim an
/// `OntologySet`/`OntologyDrop` record. ADR-0735's packed vector records
/// advance both writers: `MDBWAL03` (no ontology) and `MDBWAL04`
/// (ontology) head every new segment, so an older binary refuses a new
/// segment by magic; `MDBWAL01`/`MDBWAL02` segments stay readable and
/// keep their records, which decode in either vector spelling.
pub(crate) mod wal {
    use super::Classification;

    /// Oldest segment magic this binary can replay.
    pub(crate) const MIN_READABLE_MAGIC: &[u8; 8] = b"MDBWAL01";
    /// Magic written at the head of a segment created while the store
    /// holds an ontology, committed or still pending in the WAL
    /// (ADR-0120 §4). The frame layout is unchanged; the magic alone
    /// fails older binaries closed. `pub` (not `pub(crate)`) for the
    /// same reason as `CURRENT_MAGIC`: the `wal` module re-exports it.
    pub const ONTOLOGY_MAGIC: &[u8; 8] = b"MDBWAL04";
    /// The ontology magic before ADR-0735: readable, never written.
    const PRE_PACKED_ONTOLOGY_MAGIC: &[u8; 8] = b"MDBWAL02";
    /// Magic this binary writes at the head of every new segment whose
    /// store holds no ontology. `pub` (not `pub(crate)`) because the
    /// doc-hidden public `wal::MAGIC` re-export is backed by this
    /// constant.
    pub const CURRENT_MAGIC: &[u8; 8] = b"MDBWAL03";
    /// Every readable segment magic.
    pub(crate) const READABLE_MAGICS: &[&[u8; 8]] = &[
        MIN_READABLE_MAGIC,
        PRE_PACKED_ONTOLOGY_MAGIC,
        CURRENT_MAGIC,
        ONTOLOGY_MAGIC,
    ];

    /// Classify a decoded segment magic (ADR-0127 Decision 2). `MDBWAL03`
    /// and `MDBWAL04` are this binary's write magics — the choice is
    /// per-segment ontology state, not format age — so the non-default
    /// `MDBWAL04` classifies `Legacy` only in the registry's "not the
    /// default write marker" sense. `MDBWAL01` and `MDBWAL02` are the same
    /// pair before ADR-0735: readable, never written; no WAL migration
    /// exists.
    pub(crate) fn classify(magic: &[u8; 8]) -> Classification<[u8; 8]> {
        match magic {
            m if m == CURRENT_MAGIC => Classification::Current,
            m if READABLE_MAGICS.contains(&m) => Classification::Legacy(*m),
            m => Classification::Unreadable(*m),
        }
    }

    /// Whether a segment magic marks a segment created while the store
    /// holds an ontology — the one predicate every ontology-magic rule
    /// (the scanner's corruption guard, the open-time held default, the
    /// rotate-before-append rule) consults, so the pre-ADR-0735 ontology
    /// magic keeps its meaning beside the current one.
    pub(crate) fn is_ontology_magic(magic: &[u8; 8]) -> bool {
        magic == ONTOLOGY_MAGIC || magic == PRE_PACKED_ONTOLOGY_MAGIC
    }

    /// Whether a segment magic is readable. The single predicate behind
    /// both the WAL scanner and the native-ownership admission, so they
    /// cannot disagree about what a WAL segment is (ADR-0127 Decision 5).
    pub(crate) fn is_readable(magic: &[u8; 8]) -> bool {
        !matches!(classify(magic), Classification::Unreadable(_))
    }
}

/// Bundle container: superblock magic + `VERSION` (ADR-0074). Frozen for
/// payload changes; bumped only for a true container layout change
/// (ADR-0127 Decision 6).
pub(crate) mod bundle {
    use super::Classification;

    /// Oldest readable superblock magic; also what this binary writes while
    /// the container layout is frozen.
    pub(crate) const MIN_READABLE_MAGIC: &[u8; 8] = b"MDBCLB01";
    /// Oldest readable superblock `VERSION`; also what this binary writes.
    pub(crate) const MIN_READABLE_VERSION: u32 = 1;
    pub(crate) const CURRENT_MAGIC: &[u8; 8] = MIN_READABLE_MAGIC;
    pub(crate) const CURRENT_VERSION: u32 = MIN_READABLE_VERSION;
    /// Every readable (magic, `VERSION`) pair.
    pub(crate) const READABLE: &[(&[u8; 8], u32)] = &[(MIN_READABLE_MAGIC, MIN_READABLE_VERSION)];

    /// Classify a decoded superblock marker as one (magic, `VERSION`) pair
    /// (ADR-0127 Decision 2).
    pub(crate) fn classify(magic: &[u8; 8], version: u32) -> Classification<([u8; 8], u32)> {
        let pair = (*magic, version);
        match pair {
            (m, v) if m == *CURRENT_MAGIC && v == CURRENT_VERSION => Classification::Current,
            (m, v) if READABLE.contains(&(&m, v)) => Classification::Legacy(pair),
            _ => Classification::Unreadable(pair),
        }
    }
}

/// The snapshot marker a codec loader decoded, after its readable gate
/// passed (ADR-0127 Decision 2): the store is at the current format, or at
/// a readable legacy version that migrate-on-open upgrades.
/// Constructed by the codec loader at its own readable gate, where the
/// legacy subsystem is known locally (ADR-0127 Decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotMarker {
    Current,
    Legacy(LegacyMarker),
}

/// The legacy half of [`SnapshotMarker`] as one named value: the
/// subsystem whose marker read legacy, and the version it read — the
/// pair never travels as independent scalars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LegacyMarker {
    pub(crate) subsystem: Subsystem,
    pub(crate) from: u64,
}

#[cfg(test)]
#[path = "version/tests.rs"]
mod tests;
