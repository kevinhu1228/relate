//! The shared fulltext inverted-corpus data model (ADR-0778, ADR-0781): the
//! analyzer vocabulary enum, the graph-slot cache key, and the immutable
//! per-field posting structures (`Posting`, `FieldStats`, `CorpusField`,
//! `Corpus`). Placed at the crate root — the `vector_similarity` / `row`
//! precedent — so `graph` (which owns the cross-statement cache slots) and
//! `exec::fulltext` (which builds, scans, and scores corpora) both import
//! downward without `graph` ever depending on `exec`.

use std::collections::HashMap;
use std::sync::Arc;

use relate_model::EntityKind;

use crate::redo::IndexDetailSpec;

/// The search-side analyzers this engine differentiates.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Analyzer {
    Standard,
    /// `standard-folding`: the standard tokenizer plus ASCII folding.
    StandardFolding,
    English,
    /// `cjk`: overlapping bigrams over Han, Hiragana and Katakana runs.
    Cjk,
}

impl Analyzer {
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::StandardFolding => "standard-folding",
            Self::English => "english",
            Self::Cjk => "cjk",
        }
    }
}

/// The graph-level cache key for one fulltext corpus (ADR-0781): every fact
/// that determines a corpus's population, field order, and tokenization.
/// `properties` keeps definition order because BM25 field score sums add in
/// that order (ADR-0778).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FulltextCorpusKey {
    pub(crate) entity: EntityKind,
    pub(crate) labels: Vec<String>,
    pub(crate) properties: Vec<String>,
    pub(crate) analyzer: Analyzer,
}

impl FulltextCorpusKey {
    pub(crate) fn from_detail(detail: &IndexDetailSpec, analyzer: Analyzer) -> Self {
        Self {
            entity: detail.entity_kind(),
            labels: detail.labels.clone(),
            properties: detail.properties.clone(),
            analyzer,
        }
    }
}

/// One posting: the document — its index into `Corpus::docs` — carries
/// the term `tf` times in the field. Entries sit per `(field, term)`,
/// ascending by document.
#[derive(Debug)]
pub(crate) struct Posting {
    pub(crate) doc: u32,
    pub(crate) tf: u32,
}

/// Per-field corpus statistics beside the field's postings: how many
/// indexed entities carry the field, the field's total token count (for
/// `avgdl`), the term → documents postings, and each document's field
/// length (BM25 `dl`), parallel to `Corpus::docs` and set exactly where
/// the document carries tokens in the field. A term's document
/// frequency is its posting list's length — one entry per carrying
/// document — so the `df` table the forward corpus kept is subsumed
/// here, not duplicated.
#[derive(Debug, Default)]
pub(crate) struct FieldStats {
    pub(crate) docs: usize,
    pub(crate) total_len: usize,
    pub(crate) postings: HashMap<String, Vec<Posting>>,
    pub(crate) lengths: Vec<u32>,
}

impl FieldStats {
    /// The statistics' retained allocation: the postings map's slot
    /// array beside each term's text and each list's entries, and the
    /// length column's slots.
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = self.lengths.capacity() * std::mem::size_of::<u32>();
        bytes += self.postings.capacity()
            * (std::mem::size_of::<String>() + std::mem::size_of::<Vec<Posting>>());
        for (term, postings) in &self.postings {
            bytes += term.len() + postings.capacity() * std::mem::size_of::<Posting>();
        }
        bytes
    }
}

/// One indexed field: its property name with its postings and
/// statistics — one row per index definition entry, the scan's field
/// order and its facts in a single table.
#[derive(Debug)]
pub(crate) struct CorpusField {
    pub(crate) property: Arc<str>,
    pub(crate) stats: FieldStats,
}

/// One index's documents — the population's entity ids, indexed by the
/// posting document index — and its fields: each field its property name
/// with its inverted postings and BM25 statistics, one table in
/// definition order. Immutable once built so graph-level cache slots share
/// it lock-free across statements via `Arc` (ADR-0781). No per-document
/// state is retained: the inner-WHERE gate reads a surviving document's
/// record lazily at the gate.
#[derive(Debug)]
pub(crate) struct Corpus {
    pub(crate) docs: Vec<i64>,
    /// The index's fields in definition order — the field order every
    /// scan and its score sums read, so the posting-driven scores add
    /// their fields in the same order the per-document walk did.
    pub(crate) fields: Vec<CorpusField>,
}

impl Corpus {
    /// The corpus's retained allocation — each level of the layout
    /// estimates its own beside its declaration, and this sum adds only
    /// the facts the corpus alone owns: the documents' slot array, the
    /// fields' slot array, each field's property-name payload once, and
    /// each field's statistics. Used by the per-statement `CorpusMemo`
    /// fallback's byte meter (ADR-0463, ADR-0657).
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = self.docs.capacity() * std::mem::size_of::<i64>();
        bytes += self.fields.capacity() * std::mem::size_of::<CorpusField>();
        for field in &self.fields {
            bytes += field.property.len() + field.stats.heap_bytes();
        }
        bytes
    }
}
