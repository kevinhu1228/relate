//! The calibrated scoring kernel: the BM25 field scoring (live Neo4j's
//! fitted `K1`/`B` parameters), the fuzzy-clause expansion with its
//! ordering, and the clause resolution a scan's query text goes through
//! — the math [`super`]'s scan orchestration drives over the corpus
//! subsystem's per-field postings ([`super::corpus`]).
//!
//! A clause scores through its posting lists, never through a per-document
//! token walk: each resolved alternative looks its term up in the
//! addressed field's postings and contributes its weighted BM25 to every
//! carrying document. The addends a document receives — fields in the
//! index's property order, alternatives in their resolution order, each
//! field's alternatives folded into a field sum before the field sums
//! add — are the same addends in the same order and grouping the
//! per-document walk produced, so every score is bit-identical to it.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use relate_core::Result;

use super::distance::bounded_distance;
use super::query::{Clause, Occur, Target};
use super::wildcard::Pattern;
use crate::fulltext_corpus::{Corpus, FieldStats, Posting};
use crate::overlay::ExecGraph;

/// Live Neo4j's fulltext similarity parameters (fitted on 2026.10.1
/// enterprise, see the module docs).
pub(super) const K1: f64 = 1.2;
pub(super) const B: f64 = 0.75;

/// Lucene's `FuzzyQuery` default cap on the terms one fuzzy clause expands
/// to (`maxExpansions`); its `prefixLength` default of 0 means no leading
/// characters are pinned.
const MAX_FUZZY_EXPANSIONS: usize = 50;

/// One index term a clause may match in a field, with the weight its
/// closeness to the query term earns (`1.0` for an exact term).
pub(super) struct Alternative {
    pub(super) term: String,
    pub(super) weight: f64,
}

/// The any-of group of terms a clause matches in one field, and how the
/// match scores.
pub(super) enum FieldMatch {
    /// An exact term is the group of one, a fuzzy term its bounded
    /// expansion; each alternative scores its own weighted BM25.
    Weighted(Vec<Alternative>),
    /// A wildcard (uncapped): the field scores a constant 1.0 when any of
    /// its terms matches the pattern, however many or how often. The
    /// pattern is carried, not its expansion: a vocabulary-sized set per
    /// clause and field would multiply memory by the clause count.
    Constant(Pattern),
}

/// A parsed clause resolved against the index vocabulary: the addressed
/// fields (the corpus's property order) with the any-of group of terms
/// each matches there. The `property:` filter is applied here, so a
/// field outside it — or a name the index does not carry — leaves the
/// clause no fields, and it matches nothing.
pub(super) struct ResolvedClause {
    pub(super) occur: Occur,
    pub(super) boost: f64,
    pub(super) fields: Vec<(usize, FieldMatch)>,
}

/// The weight of a fuzzy candidate at edit distance `edits` from a query
/// term, Lucene's `FuzzyTermsEnum` similarity: `1 - edits / min(|query|,
/// |candidate|)` in characters, so a closer match outscores a farther one
/// and an exact match keeps weight 1. A candidate whose distance reaches its
/// shorter side's length weighs nothing and is not a match: `None`, the one
/// place the match rule is decided.
///
/// Calibrated against Neo4j 2026.09-enterprise: scores are exactly this
/// weight times the term's BM25 (0.875 at one edit, 0.75 at two on an
/// eight-character term). Lucene's document-frequency blending across the
/// expanded terms is not modelled — each expanded term scores with its own
/// idf.
fn fuzzy_weight(edits: u8, query_chars: usize, candidate_chars: usize) -> Option<f64> {
    let shorter = query_chars.min(candidate_chars);
    (usize::from(edits) < shorter).then(|| 1.0 - f64::from(edits) / shorter as f64)
}

/// One in-range fuzzy candidate's heap key in the expansion's result order
/// (edits, then frequency, then term). Terms are unique within a vocabulary,
/// so the key is already total; the weight is derived from it once, for the
/// kept candidates only.
type FuzzyKey<'a> = (u8, Reverse<usize>, &'a str);

/// The bounded expansion of a fuzzy term over one field's vocabulary: every
/// term within `max_edits`, closest first, then most frequent, then
/// lexicographic (determinism over the hash-ordered vocabulary), capped at
/// [`MAX_FUZZY_EXPANSIONS`]. A candidate's frequency is its posting list's
/// length — the document frequency the list subsumes.
fn expand_fuzzy(term: &str, max_edits: u8, stat: &FieldStats) -> Vec<Alternative> {
    let term_chars: Vec<char> = term.chars().collect();
    let query_chars = term_chars.len();
    // A max-heap on the result order keeps the best `MAX_FUZZY_EXPANSIONS`
    // candidates: the worst kept one sits on top and is evicted first, so
    // memory is bounded by the cap, not by how many terms are in range.
    let mut best: BinaryHeap<FuzzyKey<'_>> = BinaryHeap::new();
    for (candidate, postings) in &stat.postings {
        let Some(edits) = bounded_distance(&term_chars, candidate, max_edits) else {
            continue;
        };
        if fuzzy_weight(edits, query_chars, candidate.chars().count()).is_none() {
            continue;
        }
        best.push((edits, Reverse(postings.len()), candidate.as_str()));
        if best.len() > MAX_FUZZY_EXPANSIONS {
            best.pop();
        }
    }
    best.into_sorted_vec()
        .into_iter()
        .map(|(edits, _, term)| Alternative {
            term: term.to_string(),
            weight: fuzzy_weight(edits, query_chars, term.chars().count())
                .expect("a kept candidate passed the match rule when it was pushed"),
        })
        .collect()
}

pub(super) fn resolve_clause(clause: &Clause, corpus: &Corpus) -> ResolvedClause {
    let fields = corpus
        .fields
        .iter()
        .enumerate()
        // The `property:` prefix: `None` (or `*:`) addresses every field;
        // a name outside the index addresses none, and the clause matches
        // nothing.
        .filter(|(_, field)| {
            clause
                .property
                .as_deref()
                .is_none_or(|wanted| wanted == field.property.as_ref())
        })
        .map(|(field, corpus_field)| {
            let matched = match &clause.target {
                Target::Term(term) => FieldMatch::Weighted(vec![Alternative {
                    term: term.clone(),
                    weight: 1.0,
                }]),
                Target::Fuzzy { term, edits } => {
                    FieldMatch::Weighted(expand_fuzzy(term, *edits, &corpus_field.stats))
                }
                Target::Wildcard(pattern) => FieldMatch::Constant(pattern.clone()),
            };
            (field, matched)
        })
        .collect();
    ResolvedClause {
        occur: clause.occur,
        boost: clause.boost,
        fields,
    }
}

/// One clause's resolved match set: the documents it matched, ascending,
/// each with its unboosted contribution. The contributions are the walk's
/// two-level fold bit-for-bit — each field's alternatives folded into a
/// field sum, the field sums added to the document in field order — the
/// merge's `(document, field, alternative)` order preserving the addend
/// sequence exactly.
pub(super) struct ClauseMatches {
    entries: Vec<(u32, f64)>,
}

impl ClauseMatches {
    /// The clause's unboosted contribution to `doc`, `None` when the
    /// clause did not match it.
    pub(super) fn score_of(&self, doc: u32) -> Option<f64> {
        self.entries
            .binary_search_by_key(&doc, |(entry, _)| *entry)
            .ok()
            .map(|at| self.entries[at].1)
    }

    /// The matched documents, ascending.
    pub(super) fn docs(&self) -> impl Iterator<Item = u32> + '_ {
        self.entries.iter().map(|(doc, _)| *doc)
    }

    /// How many documents the clause matched — the combine's own
    /// allocation budget reads it.
    pub(super) fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

/// One posting-list add on its way to the fold: the document, the field
/// and alternative it came from — the walk's addend order — and the
/// contribution itself. The field and alternative ride as `usize`
/// wideness itself: no narrowing, no guard to get wrong.
struct Add {
    doc: u32,
    field: usize,
    alt: usize,
    score: f64,
}

/// Fold the sorted adds into one entry per document: each `(document,
/// field)` run folds into that field's sum — the walk's alternative fold
/// — and each field sum adds to the document's running contribution, in
/// field order — the walk's field fold. The two levels are the walk's
/// own grouping, bit-for-bit; the nested run grouping is the slice
/// run-fold idiom the corpus build shares.
fn fold_adds(adds: Vec<Add>) -> ClauseMatches {
    let mut entries: Vec<(u32, f64)> = Vec::new();
    for doc_run in adds.chunk_by(|a, b| a.doc == b.doc) {
        let mut contribution = 0.0;
        for field_run in doc_run.chunk_by(|a, b| a.field == b.field) {
            // One field's sum: its alternatives in resolution order.
            contribution += field_run.iter().fold(0.0, |sum, add| sum + add.score);
        }
        entries.push((doc_run[0].doc, contribution));
    }
    ClauseMatches { entries }
}

/// One posting list the push pass will read, resolved once at collection
/// — the schedule the count counts, the cap check gates, and the pushes
/// read, so no pass repeats a term lookup or a pattern match.
enum Scheduled<'a> {
    /// A weighted alternative's list, with its weight, its idf (the
    /// document frequency is the list's length) and its alternative
    /// ordinal — the walk's addend order.
    Weighted {
        alt: usize,
        weight: f64,
        idf: f64,
        postings: &'a [Posting],
    },
    /// A wildcard's matching list — one source of its field's deduped
    /// document union.
    Constant(&'a [Posting]),
}

impl Scheduled<'_> {
    fn postings(&self) -> &[Posting] {
        match self {
            Scheduled::Weighted { postings, .. } | Scheduled::Constant(postings) => postings,
        }
    }
}

/// One clause's match set over the posting lists: each addressed field's
/// alternatives contribute their weighted BM25 to every carrying
/// document; a wildcard contributes a constant 1.0 per field to every
/// document any matching term carries. The walk's addend order —
/// document, field, alternative — is one sort; the fold groups it into
/// the two-level sums the walk computed. A term the field's vocabulary
/// does not carry contributes nothing: an absent term costs its lookup.
///
/// The adds are one input-proportional transient per clause (ADR-0555's
/// breaker class), so the allocation is checked before it exists —
/// ADR-0463's exact, stateless per-allocation form, on the schedule's
/// total entry count. A wildcard's count is the conservative upper
/// bound of its deduped union (the sum of the matching lists' lengths).
pub(super) fn clause_matches(
    graph: &ExecGraph<'_>,
    clause: &ResolvedClause,
    corpus: &Corpus,
) -> Result<ClauseMatches> {
    // The one traversal: each addressed field's alternatives and matching
    // terms resolve to their posting lists here — the lookups and the
    // pattern matches run once.
    let mut scheduled: Vec<(usize, Vec<Scheduled<'_>>)> = Vec::new();
    for (field, field_match) in &clause.fields {
        let stat = &corpus.fields[*field].stats;
        let n = stat.docs as f64;
        let lists = match field_match {
            FieldMatch::Weighted(alternatives) => alternatives
                .iter()
                .enumerate()
                .filter_map(|(alt, alternative)| {
                    let postings = stat.postings.get(&alternative.term)?;
                    let df = postings.len() as f64;
                    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                    Some(Scheduled::Weighted {
                        alt,
                        weight: alternative.weight,
                        idf,
                        postings,
                    })
                })
                .collect(),
            FieldMatch::Constant(pattern) => stat
                .postings
                .iter()
                .filter(|(term, _)| pattern.matches(term))
                .map(|(_, postings)| Scheduled::Constant(postings))
                .collect(),
        };
        scheduled.push((*field, lists));
    }
    let adds_scheduled: usize = scheduled
        .iter()
        .flat_map(|(_, lists)| lists.iter())
        .map(Scheduled::postings)
        .map(<[Posting]>::len)
        .sum();
    graph.check_expression_allocation(
        (adds_scheduled as u64) * (std::mem::size_of::<Add>() as u64),
    )?;
    let mut adds: Vec<Add> = Vec::with_capacity(adds_scheduled);
    for (field, lists) in &scheduled {
        let stat = &corpus.fields[*field].stats;
        let avgdl = stat.total_len as f64 / stat.docs as f64;
        let mut constant_docs: Vec<u32> = Vec::new();
        for entry in lists {
            match entry {
                Scheduled::Weighted {
                    alt,
                    weight,
                    idf,
                    postings,
                } => {
                    for posting in *postings {
                        let tf = f64::from(posting.tf);
                        let dl = f64::from(stat.lengths[posting.doc as usize]);
                        let score = weight * idf * tf / (tf + K1 * (1.0 - B + B * dl / avgdl));
                        adds.push(Add {
                            doc: posting.doc,
                            field: *field,
                            alt: *alt,
                            score,
                        });
                    }
                }
                Scheduled::Constant(postings) => {
                    constant_docs.extend(postings.iter().map(|posting| posting.doc));
                }
            }
        }
        // The field's matching documents, once each: the wildcard lists'
        // union, sorted and deduped (the walk's `any` over the tokens).
        if !constant_docs.is_empty() {
            constant_docs.sort_unstable();
            constant_docs.dedup();
            for doc in constant_docs {
                adds.push(Add {
                    doc,
                    field: *field,
                    alt: 0,
                    score: 1.0,
                });
            }
        }
    }
    adds.sort_unstable_by_key(|add| (add.doc, add.field, add.alt));
    Ok(fold_adds(adds))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::fulltext_corpus::{CorpusField, Posting};

    /// One field's statistics, the tests' own shape.
    fn stat_of(terms: &[(&str, usize)]) -> FieldStats {
        FieldStats {
            docs: 10,
            total_len: 100,
            postings: terms
                .iter()
                .map(|(term, df)| {
                    (
                        term.to_string(),
                        (0..*df as u32)
                            .map(|doc| Posting { doc, tf: 1 })
                            .collect::<Vec<_>>(),
                    )
                })
                .collect(),
            lengths: vec![1; 10],
        }
    }

    fn terms(alternatives: &[Alternative]) -> Vec<&str> {
        alternatives.iter().map(|a| a.term.as_str()).collect()
    }

    #[test]
    fn a_wildcard_group_scores_a_constant_per_field() {
        // Two fields, both wildcard-addressed: a document matching in both
        // scores 1.0 per field, times the boost; a document matching
        // nowhere gets no entry.
        let g = crate::graph::Graph::default();
        let graph = ExecGraph::read(&g);
        let corpus = Corpus {
            docs: Vec::new(),
            fields: vec![
                CorpusField {
                    property: Arc::from("name"),
                    stats: stat_of(&[("lampa", 2), ("lampb", 0)]),
                },
                CorpusField {
                    property: Arc::from("plot"),
                    stats: stat_of(&[("lampc", 1)]),
                },
            ],
        };
        let clause = ResolvedClause {
            occur: Occur::Should,
            boost: 2.0,
            fields: vec![
                (0, FieldMatch::Constant(Pattern::must_parse("lamp?"))),
                (1, FieldMatch::Constant(Pattern::must_parse("lamp*"))),
            ],
        };
        let matched = clause_matches(&graph, &clause, &corpus).unwrap();
        // Document 0 carries `lampa` in `name` and `lampc` in `plot`.
        assert_eq!(matched.score_of(0), Some(2.0));
        // Document 1 carries `lampa` in `name` only.
        assert_eq!(matched.score_of(1), Some(1.0));
        assert_eq!(matched.score_of(2), None);
    }

    #[test]
    fn expansion_orders_closest_then_frequent_then_lexicographic() {
        let stat = stat_of(&[
            ("kollegger", 1),
            ("kolleger", 3),
            ("kollegers", 5),
            ("kolleges", 5),
            ("unrelated", 9),
        ]);
        let expanded = expand_fuzzy("kolleger", 1, &stat);
        // Exact first; then distance 1 by df desc, ties lexicographic.
        assert_eq!(
            terms(&expanded),
            ["kolleger", "kollegers", "kolleges", "kollegger"]
        );
        assert_eq!(expanded[0].weight, 1.0);
        assert!(expanded[1].weight < 1.0 && expanded[1].weight > 0.0);
        // Distance 0 is the exact term only.
        assert_eq!(terms(&expand_fuzzy("kolleger", 0, &stat)), ["kolleger"]);
    }

    #[test]
    fn expansion_is_capped_and_deterministic() {
        let owned: Vec<(String, usize)> = (0..80).map(|i| (format!("lam{i:02}"), 1)).collect();
        let vocabulary: Vec<(&str, usize)> =
            owned.iter().map(|(t, df)| (t.as_str(), *df)).collect();
        let first = expand_fuzzy("lamp", 2, &stat_of(&vocabulary));
        assert_eq!(first.len(), MAX_FUZZY_EXPANSIONS);
        // Same vocabulary, different hash seeds / insertion order.
        let mut reversed = vocabulary.clone();
        reversed.reverse();
        let second = expand_fuzzy("lamp", 2, &stat_of(&reversed));
        assert_eq!(terms(&first), terms(&second));
        let mut sorted = terms(&first);
        sorted.sort();
        assert_eq!(terms(&first), sorted, "ties break lexicographically");
    }

    #[test]
    fn weight_falls_with_distance_and_never_reaches_zero_in_a_match() {
        assert_eq!(fuzzy_weight(0, 8, 8), Some(1.0));
        let (one_edit, two_edits) = (
            fuzzy_weight(1, 8, 9).expect("one edit on a nine-character candidate matches"),
            fuzzy_weight(2, 8, 9).expect("two edits on a nine-character candidate match"),
        );
        assert!(one_edit > two_edits);
        assert_eq!(fuzzy_weight(2, 2, 9), None);
        assert_eq!(fuzzy_weight(0, 0, 3), None);
        // A 2-char candidate 2 edits away weighs nothing: not a match.
        let stat = stat_of(&[("ab", 1)]);
        assert!(expand_fuzzy("xy", 2, &stat).is_empty());
    }
}
