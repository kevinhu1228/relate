//! The fulltext corpus subsystem: one index's documents and per-field
//! inverted postings — each indexed term mapping to the documents that
//! carry it, with their term frequencies — beside the per-field BM25
//! statistics, the retained-byte estimate, and the bounded-recency memo
//! that caches it all — the scan substrate [`super`]'s orchestration
//! reads, re-exported through `exec::fulltext` like the analyzer and
//! query modules.

use std::cell::RefCell;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;

use relate_core::{PropertyMap, Value};

use super::Analyzer;
use crate::exec::candidates::{enumerated_node_prop, index_population, node_population_ids};
use crate::exec::kernels::memo::MemoLedger;
use crate::metrics::MemoCounters;
use crate::overlay::ExecGraph;
use crate::recency::RecencySlots;
use crate::redo::IndexDetailSpec;

/// One posting: the document — its index into `Corpus::docs` — carries
/// the term `tf` times in the field. Entries sit per `(field, term)`,
/// ascending by document.
pub(super) struct Posting {
    pub(super) doc: u32,
    pub(super) tf: u32,
}

/// Per-field corpus statistics beside the field's postings: how many
/// indexed entities carry the field, the field's total token count (for
/// `avgdl`), the term → documents postings, and each document's field
/// length (BM25 `dl`), parallel to `Corpus::docs` and set exactly where
/// the document carries tokens in the field. A term's document
/// frequency is its posting list's length — one entry per carrying
/// document — so the `df` table the forward corpus kept is subsumed
/// here, not duplicated.
#[derive(Default)]
pub(super) struct FieldStats {
    pub(super) docs: usize,
    pub(super) total_len: usize,
    pub(super) postings: HashMap<String, Vec<Posting>>,
    pub(super) lengths: Vec<u32>,
}

/// One indexed field: its property name with its postings and
/// statistics — one row per index definition entry, the scan's field
/// order and its facts in a single table.
pub(super) struct CorpusField {
    pub(super) property: Arc<str>,
    pub(super) stats: FieldStats,
}

impl FieldStats {
    /// The statistics' retained allocation: the postings map's slot
    /// array beside each term's text and each list's entries, and the
    /// length column's slots.
    fn heap_bytes(&self) -> usize {
        let mut bytes = self.lengths.capacity() * std::mem::size_of::<u32>();
        bytes += self.postings.capacity()
            * (std::mem::size_of::<String>() + std::mem::size_of::<Vec<Posting>>());
        for (term, postings) in &self.postings {
            bytes += term.len() + postings.capacity() * std::mem::size_of::<Posting>();
        }
        bytes
    }
}

/// The tokens a value contributes to a fulltext field: a string through
/// the index's analyzer, a list element-wise, recursively (Neo4j fulltext
/// indexes string arrays), anything else nothing. The recursion is
/// unreachable for stored data — a nested list cannot be a property value
/// at all (live 2026.10.1 rejects it with 22N39, "cannot be stored in
/// properties") — but it keeps the walker total over the value model
/// instead of silently dropping an inner list.
pub(super) fn value_tokens(value: &Value, index: Analyzer) -> Vec<String> {
    match value {
        Value::String(text) => index.analyze(text),
        Value::List(values) => values
            .iter()
            .flat_map(|value| value_tokens(value, index))
            .collect(),
        _ => Vec::new(),
    }
}

/// One index's documents — the population's entity ids, indexed by the
/// posting document index — and its fields: each field its property name
/// with its inverted postings and BM25 statistics, one table in
/// definition order. A pure function of the graph and the index's
/// detail and analyzer, so it is built once and read by every scan over
/// the same index. No per-document state is retained: the inner-WHERE
/// gate reads a surviving document's record lazily at the gate
/// ([`super::rank`], the vector scan's own policy).
pub(super) struct Corpus {
    pub(super) docs: Vec<i64>,
    /// The index's fields in definition order — the field order every
    /// scan and its score sums read, so the posting-driven scores add
    /// their fields in the same order the per-document walk did.
    pub(super) fields: Vec<CorpusField>,
}

/// Where a document's field value comes from, typed by arm — never a
/// nullable record standing in for the node arm's graph read.
enum DocumentSource {
    /// The node arm: each value read from the graph by single key
    /// (ADR-0706 decision 3 — no per-candidate full-map rebuild).
    Keyed,
    /// The relationship arm: the value from the population sweep's
    /// already-read record, tokenized and not retained.
    Record(Arc<PropertyMap>),
}

impl DocumentSource {
    /// The document's value for one indexed property: borrowed from the
    /// record the sweep already read (tokenized in place, no copy), or
    /// owned from the node arm's single-key graph read.
    fn value<'a>(
        &'a self,
        graph: &ExecGraph<'_>,
        id: i64,
        property: &Arc<str>,
    ) -> Option<std::borrow::Cow<'a, Value>> {
        match self {
            DocumentSource::Keyed => {
                enumerated_node_prop(graph, id, property).map(std::borrow::Cow::Owned)
            }
            DocumentSource::Record(properties) => {
                properties.get(property).map(std::borrow::Cow::Borrowed)
            }
        }
    }
}

impl Corpus {
    /// The corpus's retained allocation — each level of the layout
    /// estimates its own beside its declaration, and this sum adds only
    /// the facts the corpus alone owns: the documents' slot array, the
    /// fields' slot array, each field's property-name payload once, and
    /// each field's statistics. Every retained text (the postings' term
    /// keys) is in the estimate and every container charges its
    /// capacity, so the memo's charge and refund bound the set the memo
    /// actually keeps alive.
    fn heap_bytes(&self) -> usize {
        let mut bytes = self.docs.capacity() * std::mem::size_of::<i64>();
        bytes += self.fields.capacity() * std::mem::size_of::<CorpusField>();
        for field in &self.fields {
            bytes += field.property.len() + field.stats.heap_bytes();
        }
        bytes
    }

    fn build(graph: &ExecGraph<'_>, detail: &IndexDetailSpec, index: Analyzer) -> Self {
        // The index's fields in definition order, one row per entry; the
        // length columns allocate once, sized to the population.
        let mut fields: Vec<CorpusField> = detail
            .properties
            .iter()
            .map(|property| CorpusField {
                property: Arc::from(&**property),
                stats: FieldStats::default(),
            })
            .collect();
        // The population's documents in one enumeration — each with its
        // entity id and its typed value source: the node arm enumerates
        // ids and reads each indexed property by single key (ADR-0706
        // decision 3, the vector scan's own population read: no
        // per-candidate full-map rebuild), while the relationship arm
        // keeps the shared sweep as its value source, because the base
        // has no per-type postings — its records are read once here,
        // tokenized, and not retained. One list carries both arms;
        // nothing is re-indexed by position, and the arm a document
        // reads through is a typed variant, never a nullable record.
        let documents: Vec<(i64, DocumentSource)> = if detail.relationship {
            index_population(graph, detail)
                .into_iter()
                .map(|(id, values)| (id, DocumentSource::Record(values)))
                .collect()
        } else {
            node_population_ids(graph, detail)
                .into_iter()
                .map(|id| (id, DocumentSource::Keyed))
                .collect()
        };
        let docs: Vec<i64> = documents.iter().map(|(id, _)| *id).collect();
        for field in &mut fields {
            field.stats.lengths = vec![0; docs.len()];
        }
        for (doc, (id, source)) in documents.iter().enumerate() {
            // The corpus's document index is a `u32` into `docs`: a
            // population past `u32::MAX` would hold more than four
            // billion token-carrying documents, far past the memo's
            // byte ceiling — an invariant, not a handled failure.
            let doc = u32::try_from(doc).expect("a corpus holds at most u32::MAX documents");
            for field in &mut fields {
                // A field counts only when it carries tokens: the
                // property's value is present AND tokenizes to at least
                // one term. An absent property, a non-string value, or a
                // string the analyzer strips bare all yield no tokens to
                // match — a tokenized field for them would only be
                // filtered back out by every reader downstream, and the
                // BM25 statistics count documents per carried field, so a
                // zero-term field must not reach them either (Lucene's
                // own document count counts only documents with terms in
                // the field).
                let mut tokens = source
                    .value(graph, *id, &field.property)
                    .map(|value| value_tokens(value.as_ref(), index))
                    .unwrap_or_default();
                if tokens.is_empty() {
                    continue;
                }
                let stat = &mut field.stats;
                stat.docs += 1;
                stat.total_len += tokens.len();
                // The sibling policy of the document index's own narrow:
                // a guarded `try_from`, never a silent cast — a field
                // past `u32::MAX` tokens is far past the memo's byte
                // ceiling, an invariant, not a handled failure.
                let length = u32::try_from(tokens.len())
                    .expect("a fulltext field holds at most u32::MAX tokens");
                stat.lengths[doc as usize] = length;
                // One posting per distinct term the document carries in
                // the field, holding its term frequency — the tokens
                // sorted and the runs folded, no per-document hash table,
                // the term looked up before it is cloned so a repeated
                // term never allocates its key again.
                tokens.sort_unstable();
                for run in tokens.chunk_by(|a, b| a == b) {
                    let posting = Posting {
                        doc,
                        tf: u32::try_from(run.len())
                            .expect("a term's frequency is at most its field's token count"),
                    };
                    match stat.postings.get_mut(run[0].as_str()) {
                        Some(postings) => postings.push(posting),
                        None => {
                            stat.postings.insert(run[0].clone(), vec![posting]);
                        }
                    }
                }
            }
        }
        Self { docs, fields }
    }
}

/// How many distinct `(index, analyzer)` corpora one memo keeps alive —
/// the constant bound on retained *slot count* regardless of who owns the
/// memo. A SEARCH clause's source list is statement text (a COMBINE
/// alternating its sources hits every slot); the `db.index.fulltext.query*`
/// path evaluates `indexName` per input row, so an `UNWIND` over many
/// index names would otherwise retain one fully-tokenized corpus per name
/// touched — memory scaling with runtime data, never with the statement.
/// The slot count and the charged byte total bound the memo together
/// ([`CorpusMemo`]): whichever the next insert would cross first stops
/// the growth.
const MEMO_CAPACITY: usize = 16;

/// One retained corpus beside the bytes its insert charged — the refund
/// on eviction is exactly what the charge added, so the running total
/// cannot drift from the retained set.
struct CorpusSlot {
    detail: IndexDetailSpec,
    analyzer: Analyzer,
    corpus: Rc<Corpus>,
    charged: u64,
}

/// The corpora a SEARCH clause or `db.index.fulltext.query*` call scans,
/// keyed by `(index detail, index analyzer)`. Those scans run once per
/// input row (and per growth round), yet each index's corpus is the same
/// every time: the memo builds each on its first scan and hands every
/// following scan of that index the shared copy.
///
/// Retained memory is bounded twice over, for both callers (a clause's
/// sources are statement text; a procedure call's index names are
/// runtime data): at most [`MEMO_CAPACITY`] slots, and — the bound that
/// holds in *bytes* — the charged total of every retained corpus stays
/// under the kernel memos' own ceiling (`MemoLive::table_ceiling`). Every
/// charge is the kernel memo's own settle protocol
/// (`MemoLedger::settle`): through the statement's retained-container meter
/// (ADR-0463), into the query's shared live-bytes counter (ADR-0657, so
/// the joint per-statement bound sees the corpora — an evicted slot
/// releases its share at once, and the memo's drop returns the rest)
/// and into PROFILE's memo group, the retained bytes folded at the
/// memo's drop (`MemoState::drop`'s own fold, ADR-0654). A refusal on
/// either meter is not an error to the query: the memo is an
/// optimisation, so it freezes — the entry stays, the overshoot is at
/// most this one corpus, and no further insert is attempted. The memo
/// lives as long as the one clause or call that owns it, over a graph
/// view that cannot change beneath it, so nothing invalidates it.
pub(crate) struct CorpusMemo {
    state: RefCell<CorpusMemoState>,
}

/// The memo's live state: the recency-ordered slots and the shared
/// two-meter books ([`MemoLedger`]), whose charged total is the retained
/// set's sum and whose live counter is the graph's own `memo_live` — the
/// same counter every kernel memo of the statement charges, so the corpora
/// join the joint per-statement bound from the first insert.
struct CorpusMemoState {
    slots: RecencySlots<CorpusSlot>,
    ledger: MemoLedger,
}

impl Drop for CorpusMemoState {
    /// The memo dies with its clause or call: the retained bytes fold
    /// into PROFILE's memo group when an arm is armed (the kernel
    /// memo's own drop fold, `MemoState::drop`, ADR-0654 — otherwise
    /// nothing is read); the ledger then returns every corpus still
    /// retained to the query's shared counter as it drops.
    fn drop(&mut self) {
        crate::exec::record_memos(|| MemoCounters {
            bytes: self.ledger.charged(),
            ..MemoCounters::default()
        });
    }
}

impl CorpusMemo {
    /// An empty memo — the shared recency table at the slot-count cap,
    /// charging the graph's live counter from the first insert.
    pub(crate) fn new(graph: &ExecGraph<'_>) -> Self {
        Self {
            state: RefCell::new(CorpusMemoState {
                slots: RecencySlots::new(
                    NonZeroUsize::new(MEMO_CAPACITY).expect("a non-zero memo cap"),
                ),
                ledger: MemoLedger::new(graph.memo_live()),
            }),
        }
    }

    pub(super) fn corpus(
        &self,
        graph: &ExecGraph<'_>,
        detail: &IndexDetailSpec,
        index: Analyzer,
    ) -> Rc<Corpus> {
        let mut state = self.state.borrow_mut();
        // The one recency policy (the shared `RecencySlots`): a hit
        // refreshes its slot to the back.
        if let Some(slot) = state
            .slots
            .hit(|slot| slot.detail == *detail && slot.analyzer == index)
        {
            return Rc::clone(&slot.corpus);
        }
        // The kernel memo's own freeze gate
        // (`exec::kernels::memo::Memo::remember`): the scan's corpus is
        // built either way (the query needs it), but only a kept slot
        // pays the estimate and the settle — a frozen or at-ceiling
        // memo's misses cost a build and nothing more, so the corpus
        // rides back uncached and unmeasured; a kept slot settles both
        // meters by the one comparison — the new corpus against the
        // evicted refund.
        let corpus = Rc::new(Corpus::build(graph, detail, index));
        if !state
            .ledger
            .admits(state.ledger.charged(), state.ledger.table_ceiling())
        {
            return corpus;
        }
        let bytes = corpus.heap_bytes() as u64;
        let refund = state
            .slots
            .insert(CorpusSlot {
                detail: detail.clone(),
                analyzer: index,
                corpus: Rc::clone(&corpus),
                charged: bytes,
            })
            .map_or(0, |evicted| evicted.charged);
        // The one settle (`MemoLedger::settle`): both meters move by the
        // net of the new corpus over the evicted refund.
        state.ledger.settle(graph, bytes, refund);
        corpus
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One named source's index detail, the tests' own shape.
    fn detail(property: &str) -> IndexDetailSpec {
        IndexDetailSpec {
            kind: crate::redo::IndexKindSpec::Fulltext,
            relationship: false,
            labels: vec!["Doc".to_string()],
            properties: vec![property.to_string()],
            with_properties: Vec::new(),
        }
    }

    /// A memo over an empty graph, for the tests that only read the slot
    /// table and the books.
    fn with_memo(check: impl FnOnce(&ExecGraph<'_>, &CorpusMemo)) {
        let g = crate::graph::Graph::default();
        let graph = ExecGraph::read(&g);
        let memo = CorpusMemo::new(&graph);
        check(&graph, &memo);
    }

    /// The charged sum over exactly the retained slots' own charges.
    fn retained_sum(memo: &CorpusMemo) -> u64 {
        memo.state
            .borrow()
            .slots
            .iter()
            .map(|slot| slot.charged)
            .sum()
    }

    #[test]
    fn the_same_index_and_analyzer_share_one_corpus() {
        with_memo(|graph, memo| {
            let first = memo.corpus(graph, &detail("a"), Analyzer::Standard);
            assert!(Rc::ptr_eq(
                &first,
                &memo.corpus(graph, &detail("a"), Analyzer::Standard)
            ));
        });
    }

    #[test]
    fn a_different_analyzer_or_index_is_its_own_corpus() {
        with_memo(|graph, memo| {
            let first = memo.corpus(graph, &detail("a"), Analyzer::Standard);
            // A different analyzer tokenizes differently and a different
            // index holds different documents: each is kept alive for the
            // statement's lifetime — a COMBINE alternating sources hits
            // both slots instead of thrashing one.
            let folding = memo.corpus(graph, &detail("a"), Analyzer::StandardFolding);
            assert!(!Rc::ptr_eq(&first, &folding));
            let other = memo.corpus(graph, &detail("b"), Analyzer::Standard);
            assert!(!Rc::ptr_eq(&folding, &other));
            assert!(Rc::ptr_eq(
                &other,
                &memo.corpus(graph, &detail("b"), Analyzer::Standard)
            ));
            // Re-scanning the first index after the others hits its slot
            // (the old one-slot memo would have rebuilt it).
            assert!(Rc::ptr_eq(
                &first,
                &memo.corpus(graph, &detail("a"), Analyzer::Standard)
            ));
        });
    }

    /// The capacity bound and the recency policy: fill the table to the
    /// cap, re-use the first-built corpus (its slot refreshes to the back),
    /// then overflow — the eviction victim is the least-recently-USED slot
    /// (a-folding, untouched since built), not the oldest-built, so
    /// retained memory is the cap AND the still-in-use corpora stay
    /// resident.
    #[test]
    fn the_overflow_evicts_the_least_recently_used_slot() {
        with_memo(|graph, memo| {
            let first = memo.corpus(graph, &detail("a"), Analyzer::Standard);
            let folding = memo.corpus(graph, &detail("a"), Analyzer::StandardFolding);
            memo.corpus(graph, &detail("b"), Analyzer::Standard);
            for slot in 0..MEMO_CAPACITY - live_slots(memo) {
                memo.corpus(graph, &detail(&format!("n{slot}")), Analyzer::Standard);
            }
            assert_eq!(live_slots(memo), MEMO_CAPACITY);
            // a-std was touched last of the original three, so its slot is
            // the freshest — the overflow evicts a-folding.
            let refreshed = memo.corpus(graph, &detail("a"), Analyzer::Standard);
            assert!(Rc::ptr_eq(&first, &refreshed));
            memo.corpus(graph, &detail("one-too-many"), Analyzer::Standard);
            assert_eq!(live_slots(memo), MEMO_CAPACITY);
            assert!(Rc::ptr_eq(
                &first,
                &memo.corpus(graph, &detail("a"), Analyzer::Standard)
            ));
            // The untouched a-folding is gone — its next scan rebuilds.
            assert!(!Rc::ptr_eq(
                &folding,
                &memo.corpus(graph, &detail("a"), Analyzer::StandardFolding)
            ));
        });
    }

    /// The one overflow fixture: build `MEMO_CAPACITY + 2` distinct corpora
    /// so the table fills to the cap and evicts twice. The byte-counter pins
    /// share this fill and state only the meter each one reads.
    fn overflowed(graph: &ExecGraph<'_>, memo: &CorpusMemo) {
        for slot in 0..MEMO_CAPACITY + 2 {
            memo.corpus(graph, &detail(&format!("n{slot}")), Analyzer::Standard);
        }
    }

    /// The byte bound: the charged total equals the sum over exactly the
    /// retained slots' own estimates — each overflow's eviction refunds the
    /// evicted slot's charge, so the total never sums everything ever
    /// built.
    #[test]
    fn the_charged_total_is_the_retained_slots_sum() {
        with_memo(|graph, memo| {
            overflowed(graph, memo);
            assert_eq!(charged_bytes(memo), retained_sum(memo));
            assert!(retained_sum(memo) > 0);
            assert_eq!(live_slots(memo), MEMO_CAPACITY);
        });
    }

    /// The shared live counter (ADR-0657): every retained corpus charges
    /// there too and an eviction releases at once, so the query-wide figure
    /// is the same retained sum — never everything ever built, and visible
    /// to the joint bound the kernel memos charge against.
    #[test]
    fn the_shared_live_counter_tracks_the_retained_sum() {
        with_memo(|graph, memo| {
            overflowed(graph, memo);
            assert_eq!(graph.memo_live().live_bytes(), retained_sum(memo));
        });
    }

    /// The retained estimate covers every retained text — the postings'
    /// term keys and the property name's payload — not just the
    /// containers' slots: the same corpus with empty strings estimates
    /// exactly the texts' bytes less.
    #[test]
    fn the_retained_estimate_counts_every_retained_text() {
        let corpus = |property: &str, token: &str| Corpus {
            docs: vec![1],
            fields: vec![CorpusField {
                property: Arc::from(property),
                stats: FieldStats {
                    docs: 1,
                    total_len: 1,
                    lengths: vec![1],
                    postings: HashMap::from([(token.to_string(), vec![Posting { doc: 0, tf: 1 }])]),
                },
            }],
        };
        let texts = "lampa".len() + "name".len();
        assert_eq!(
            corpus("name", "lampa").heap_bytes() - corpus("", "").heap_bytes(),
            texts
        );
    }

    /// The inverted invariants of one build: a term's document frequency
    /// is its posting list's length, the entries sit ascending with
    /// non-zero term frequencies, and a length is recorded exactly where
    /// the field counted a document.
    #[test]
    fn the_postings_carry_the_document_frequencies() {
        use crate::exec::test_support::exec_autocommit;
        let g = crate::graph::Graph::default();
        exec_autocommit(
            &g,
            "CREATE FULLTEXT INDEX t_name FOR (t:Doc) ON EACH [t.text]",
        )
        .unwrap();
        exec_autocommit(
            &g,
            "CREATE (:Doc {text: 'alpha beta'}), (:Doc {text: 'beta beta'}), \
             (:Doc {text: 'gamma'}), (:Doc {other: 'alpha'}), (:Other {text: 'alpha'})",
        )
        .unwrap();
        let graph = ExecGraph::read(&g);
        let corpus = Corpus::build(&graph, &detail("text"), Analyzer::Standard);
        let stat = &corpus.fields[0].stats;
        assert_eq!(stat.docs, 3);
        let postings = |term: &str| -> Vec<(u32, u32)> {
            stat.postings[term]
                .iter()
                .map(|Posting { doc, tf }| (*doc, *tf))
                .collect()
        };
        // `beta`: two documents, twice in the second.
        assert_eq!(postings("beta"), [(0, 1), (1, 2)]);
        // `alpha`: the first document only — the `:Other` node is outside
        // the index population.
        assert_eq!(postings("alpha"), [(0, 1)]);
        // The vocabulary is the field's distinct tokens, every list is
        // ascending with a positive term frequency, and a carrying
        // document has its field length recorded.
        assert_eq!(stat.postings.len(), 3);
        assert!(stat.postings.contains_key("gamma"));
        for (term, list) in &stat.postings {
            assert!(
                list.windows(2).all(|pair| pair[0].doc < pair[1].doc),
                "{term}"
            );
            assert!(list.iter().all(|entry| entry.tf > 0), "{term}");
            for entry in list {
                assert!(stat.lengths[entry.doc as usize] > 0);
            }
        }
        // The fourth document carries no tokens in the field: no length.
        assert_eq!(stat.lengths[3], 0);
    }

    /// The live slot count, read through the private state for the
    /// capacity pins.
    fn live_slots(memo: &CorpusMemo) -> usize {
        memo.state.borrow().slots.len()
    }

    /// The running charged-bytes total, read through the private state
    /// for the byte-bound pins.
    fn charged_bytes(memo: &CorpusMemo) -> u64 {
        memo.state.borrow().ledger.charged()
    }

    /// The memo's retained bytes fold into PROFILE's memo group at the
    /// memo's drop (the kernel memo's own drop fold, ADR-0654): the
    /// thread's group is a never-reset accumulator, so the pin reads it
    /// as a delta — the snapshot pattern every canonical reader uses —
    /// and the arm restores what it was (a pre-armed test thread stays
    /// armed, LABS-805).
    #[test]
    fn the_retained_bytes_fold_into_the_profile_memo_group() {
        let g = crate::graph::Graph::default();
        let graph = ExecGraph::read(&g);
        let prior = crate::exec::arm_store_profiling();
        let before = crate::exec::memo_counters();
        let memo = CorpusMemo::new(&graph);
        memo.corpus(&graph, &detail("a"), Analyzer::Standard);
        memo.corpus(&graph, &detail("b"), Analyzer::Standard);
        let expected = charged_bytes(&memo);
        drop(memo);
        let after = crate::exec::memo_counters();
        crate::exec::restore_store_profiling(prior);
        assert!(expected > 0);
        assert_eq!(after.since(before).bytes, expected);
    }
}
