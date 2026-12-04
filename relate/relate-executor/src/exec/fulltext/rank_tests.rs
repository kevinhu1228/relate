//! The posting-list scan's differential suite and work pins. The oracle
//! is the per-document walk the posting scan replaced (ADR-0778): the
//! same corpus facts, re-derived forward — each document's tokens
//! re-tokenized from its properties, each field's document frequency
//! counted itself — and scored document by document, the exact algorithm
//! the walk ran. A seeded round of writes (creates, rewrites, list
//! values, empty strings, nulls, deletes, off-label documents) re-runs a
//! battery of queries through both paths after every round, over a
//! two-field standard-analyzer index and an english-analyzer index, and
//! pins identical ids, identical order and bit-identical scores. The
//! scored-documents counter pins the selectivity the walk never had: an
//! absent term scores 0 documents, a `df = k` term scores exactly `k`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::corpus::{value_tokens, CorpusMemo};
use super::query::{parse, Occur};
use super::scoring::{resolve_clause, FieldMatch, ResolvedClause, B, K1};
use super::{rank, resolve_analyzers, take_docs_scored, Analyzer, FulltextScan};
use crate::exec::candidates::{index_population, TopWindow};
use crate::exec::test_support::exec_autocommit;
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;
use relate_test_support::rng::Rng;

/// The shared vocabulary the fixtures draw from: overlapping terms (BM25
/// with a real document frequency spread), near terms (fuzzy), shared
/// prefixes (wildcards), and stemming pairs for the english analyzer.
const WORDS: &[&str] = &[
    "alpha",
    "bravo",
    "charlie",
    "delta",
    "echo",
    "lamp",
    "lampa",
    "lampb",
    "kolleger",
    "kollegers",
    "company",
    "companies",
    "holding",
    "holdings",
    "the",
];

/// The battery every round runs through both paths: exact terms, the
/// boolean operators, property filters (addressed and unaddressed),
/// fuzzy and wildcard terms, boosts, stop-word-only queries, and the
/// absent term.
const QUERIES: &[&str] = &[
    "alpha",
    "zzqxv",
    "alpha bravo",
    "alpha AND bravo",
    "alpha OR charlie",
    "alpha AND NOT bravo",
    "NOT alpha",
    "title:alpha",
    "body:alpha",
    "nosuchfield:alpha",
    "kolleger~1",
    "kolleger~",
    "lamp~0",
    "alpha~2",
    "lamp*",
    "?amp",
    "*a*",
    "alpha^2",
    "title:alpha^0.5 AND body:bravo^3",
    "the",
    "alpha the bravo",
    "holdings",
    "holding",
    "alpha AND bravo AND charlie",
    "lamp* AND NOT lampa",
    "title:kolleg*^2 OR body:holdings",
];

/// The windows the battery runs under: a small window, a page, and a
/// window past the population.
const WINDOWS: &[(usize, usize)] = &[(0, 3), (2, 4), (0, 100)];

/// One document of the walk's forward corpus: the entity's id beside its
/// per-field tokens — `None` where the field carries none, the walk's
/// own `doc.fields` shape.
struct WalkDoc {
    id: i64,
    tokens: Vec<Option<Vec<String>>>,
}

/// The walk's own per-field statistics: how many documents carry the
/// field, the field's total token count, and every carried term's
/// document frequency — counted by the walk itself, never read from the
/// postings.
#[derive(Default)]
struct WalkFieldStats {
    docs: usize,
    total_len: usize,
    df: HashMap<String, usize>,
}

/// The walk's forward corpus: every document with its tokenized fields,
/// and the statistics counted over them.
struct WalkCorpus {
    docs: Vec<WalkDoc>,
    stats: Vec<WalkFieldStats>,
}

impl WalkCorpus {
    /// Build the forward view of the same population the inverted corpus
    /// reads: the same population enumeration, the same analyzer — the
    /// derivation is the walk's own, tokens and document frequencies
    /// never shared with the posting build.
    fn build(graph: &ExecGraph<'_>, detail: &IndexDetailSpec, analyzer: Analyzer) -> Self {
        let properties: Vec<Arc<str>> = detail.properties.iter().map(|p| Arc::from(&**p)).collect();
        let population = index_population(graph, detail);
        let mut stats: Vec<WalkFieldStats> = properties
            .iter()
            .map(|_| WalkFieldStats::default())
            .collect();
        let mut docs = Vec::with_capacity(population.len());
        for (id, values) in &population {
            let mut tokens = Vec::with_capacity(properties.len());
            for (field, property) in properties.iter().enumerate() {
                let field_tokens = values
                    .get(property)
                    .map(|value| value_tokens(value, analyzer))
                    .unwrap_or_default();
                if field_tokens.is_empty() {
                    tokens.push(None);
                    continue;
                }
                let stat = &mut stats[field];
                stat.docs += 1;
                stat.total_len += field_tokens.len();
                let mut seen = HashSet::new();
                for token in &field_tokens {
                    if seen.insert(token.as_str()) {
                        *stat.df.entry(token.clone()).or_insert(0) += 1;
                    }
                }
                tokens.push(Some(field_tokens));
            }
            docs.push(WalkDoc { id: *id, tokens });
        }
        Self { docs, stats }
    }
}

/// One clause's contribution on one document — the walk's own scoring,
/// verbatim: fields fold in property order, alternatives in resolution
/// order, a field's alternatives folded into a field sum before the
/// field sums add.
fn walk_clause_score(
    clause: &ResolvedClause,
    doc: &WalkDoc,
    stats: &[WalkFieldStats],
) -> Option<f64> {
    let fields = clause.fields.iter().filter_map(|(field, field_match)| {
        let tokens = doc.tokens[*field].as_ref()?;
        walk_field_score(field_match, tokens, &stats[*field])
    });
    fields
        .fold(None, |sum, score| Some(sum.unwrap_or(0.0) + score))
        .map(|score| score * clause.boost)
}

/// One clause's score on one document field, the walk's own — `None`
/// when the field holds no term the clause matches there.
fn walk_field_score(
    field_match: &FieldMatch,
    tokens: &[String],
    stat: &WalkFieldStats,
) -> Option<f64> {
    match field_match {
        FieldMatch::Weighted(alternatives) => {
            let n = stat.docs as f64;
            let dl = tokens.len() as f64;
            let avgdl = stat.total_len as f64 / n;
            let scores = alternatives.iter().filter_map(|alternative| {
                let tf = tokens
                    .iter()
                    .filter(|token| **token == alternative.term)
                    .count();
                if tf == 0 {
                    return None;
                }
                let df = stat
                    .df
                    .get(&alternative.term)
                    .copied()
                    .expect("a carried token is in the field's document frequency table")
                    as f64;
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                let tf = tf as f64;
                Some(alternative.weight * idf * tf / (tf + K1 * (1.0 - B + B * dl / avgdl)))
            });
            scores.fold(None, |sum, score| Some(sum.unwrap_or(0.0) + score))
        }
        FieldMatch::Constant(pattern) => tokens
            .iter()
            .any(|token| pattern.matches(token))
            .then_some(1.0),
    }
}

/// The walk's rank: the per-document scan the posting scan replaced,
/// over the walk's own forward corpus, resolution shared with the
/// posting path (the parser and the clause resolution are not what the
/// differential pins — the scoring walk is).
fn walk_rank(
    graph: &ExecGraph<'_>,
    memo: &CorpusMemo,
    scan: &FulltextScan,
    walk: &WalkCorpus,
    query: &str,
    skip: usize,
    limit: usize,
) -> Vec<(i64, f64)> {
    let clauses = parse(query, scan.analyzers.query).expect("a battery query parses");
    if clauses.is_empty() {
        return Vec::new();
    }
    let corpus = memo.corpus(graph, &scan.detail, scan.analyzers.index);
    let resolved: Vec<ResolvedClause> = clauses
        .iter()
        .map(|clause| resolve_clause(clause, &corpus))
        .collect();
    let needs_should = !resolved.iter().any(|clause| clause.occur == Occur::Must);
    let mut window = TopWindow::new(skip, limit);
    for doc in &walk.docs {
        let mut musts_hold = true;
        let mut should_holds = false;
        let mut prohibited = false;
        let mut score = 0.0;
        for clause in &resolved {
            let contribution = walk_clause_score(clause, doc, &walk.stats);
            if let Some(contribution) = contribution {
                score += contribution;
            }
            match clause.occur {
                Occur::MustNot => prohibited |= contribution.is_some(),
                Occur::Must => musts_hold &= contribution.is_some(),
                Occur::Should => should_holds |= contribution.is_some(),
            }
        }
        if musts_hold && !prohibited && (should_holds || !needs_should) {
            window.push(score, doc.id);
        }
    }
    window.into_sorted_rows()
}

/// The posting scan's rank for the same query and window.
fn posting_rank(
    graph: &ExecGraph<'_>,
    memo: &CorpusMemo,
    scan: &FulltextScan,
    query: &str,
    skip: usize,
    limit: usize,
) -> Vec<(i64, f64)> {
    rank(memo, graph, scan, query, TopWindow::new(skip, limit), &[]).expect("a battery query scans")
}

/// The differential: every battery query, every window, both indexes,
/// after every seeded round of writes — identical ids, order, scores.
#[test]
fn the_posting_scan_answers_what_the_document_walk_did() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX diff_all FOR (d:Doc) ON EACH [d.title, d.body]",
    )
    .unwrap();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX diff_en FOR (d:Doc) ON EACH [d.title] \
         OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}}",
    )
    .unwrap();
    let mut rng = Rng(0x5EED_51DE);
    for round in 0..4 {
        // The round's writes: fresh documents from the vocabulary, a list
        // value, an empty string, a null, a rewrite, a delete, and an
        // off-label document the index population excludes.
        let title = |rng: &mut Rng| {
            (0..1 + rng.below(3))
                .map(|_| rng.pick(WORDS).to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let body = |rng: &mut Rng| {
            (0..2 + rng.below(4))
                .map(|_| rng.pick(WORDS).to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        for i in 0..3 {
            let unique = format!("tok{round}_{i}");
            exec_autocommit(
                &g,
                &format!(
                    "CREATE (:Doc {{title: '{}', body: '{} {}', other: '{}'}})",
                    title(&mut rng),
                    body(&mut rng),
                    unique,
                    unique
                ),
            )
            .unwrap();
        }
        exec_autocommit(
            &g,
            "CREATE (:Doc {title: ['alpha', 'gamma'], body: 'bravo'})",
        )
        .unwrap();
        exec_autocommit(&g, "CREATE (:Doc {title: '', body: 'alpha'})").unwrap();
        exec_autocommit(&g, "CREATE (:Doc {body: 'alpha bravo'})").unwrap();
        exec_autocommit(&g, "CREATE (:Other {title: 'alpha', body: 'alpha'})").unwrap();
        exec_autocommit(
            &g,
            "MATCH (d:Doc) WHERE d.title CONTAINS 'kolleger' SET d.title = 'lamp alpha'",
        )
        .unwrap();
        exec_autocommit(
            &g,
            &format!(
                "MATCH (d:Doc) WHERE d.title STARTS WITH 'tok{round}_' AND d.other ENDS WITH '_1' \
                 REMOVE d.body"
            ),
        )
        .unwrap();
        if round == 2 {
            exec_autocommit(
                &g,
                "MATCH (d:Doc) WHERE d.title IS NULL WITH d LIMIT 1 DELETE d",
            )
            .unwrap();
        }
        let graph = ExecGraph::read(&g);
        let memo = CorpusMemo::new(&graph);
        for index_name in ["diff_all", "diff_en"] {
            let scan = resolve_analyzers(&graph, index_name, None).unwrap();
            let walk = WalkCorpus::build(&graph, &scan.detail, scan.analyzers.index);
            for query in QUERIES {
                for (skip, limit) in WINDOWS {
                    let posting = posting_rank(&graph, &memo, &scan, query, *skip, *limit);
                    let walked = walk_rank(&graph, &memo, &scan, &walk, query, *skip, *limit);
                    assert_eq!(
                        posting, walked,
                        "round {round} {index_name} {query:?} skip {skip} limit {limit}"
                    );
                }
            }
        }
    }
}

/// The work pin: the scan scores exactly the documents its clauses
/// admit — an absent term none of them, a `df = k` term exactly `k` —
/// where the walk it replaced scored the whole population per query
/// whatever the term.
#[test]
fn the_scan_scores_only_the_admitted_documents() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX pin_ft FOR (d:Pin) ON EACH [d.text]",
    )
    .unwrap();
    exec_autocommit(
        &g,
        "CREATE (:Pin {text: 'needle needle haystack'}), (:Pin {text: 'haystack'}), \
         (:Pin {text: 'haystack straw'}), (:Pin {text: 'straw'})",
    )
    .unwrap();
    let graph = ExecGraph::read(&g);
    let memo = CorpusMemo::new(&graph);
    let run = |query: &str| -> (usize, u64) {
        let scan = resolve_analyzers(&graph, "pin_ft", None).unwrap();
        let rows = rank(&memo, &graph, &scan, query, TopWindow::new(0, 10), &[]).unwrap();
        (rows.len(), take_docs_scored())
    };
    // A term no document holds: no rows, and no document scored.
    let (rows, scored) = run("zzqxv");
    assert_eq!((rows, scored), (0, 0));
    // A term one document holds — twice, which changes the score, not
    // the count.
    let (rows, scored) = run("needle");
    assert_eq!((rows, scored), (1, 1));
    // A term three documents hold.
    let (rows, scored) = run("haystack");
    assert_eq!((rows, scored), (3, 3));
    // A boolean query admits the intersection only.
    let (rows, scored) = run("haystack AND straw");
    assert_eq!((rows, scored), (1, 1));
}

/// ADR-0781 two-size work pin: second and later statements over an unchanged
/// store pay only the posting-list scan — zero graph-cache builds, zero
/// store reads for an absent term and `df = 1` term, and identical scored
/// document counts at 10x population size.
#[test]
fn second_statement_work_is_flat_across_index_sizes() {
    use relate_model::EntityKind;

    use crate::graph::{take_fulltext_corpus_builds, take_fulltext_corpus_serves};

    let measure = |label: &str, count: usize| {
        let g = Graph::default();
        exec_autocommit(
            &g,
            &format!("CREATE FULLTEXT INDEX ft_{label} FOR (d:{label}) ON EACH [d.text]"),
        )
        .unwrap();
        exec_autocommit(
            &g,
            &format!("CREATE (:{label} {{text: 'uniquetoken common'}})"),
        )
        .unwrap();
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1, {}) AS i CREATE (:{label} {{text: 'common filler ' + toString(i)}})",
                count - 1
            ),
        )
        .unwrap();

        let _ = take_fulltext_corpus_builds(EntityKind::Node, &[label], &["text"], "standard");
        let _ = take_fulltext_corpus_serves(EntityKind::Node, &[label], &["text"], "standard");

        let run_stmt = |query: &str| {
            let graph = ExecGraph::read(&g);
            let memo = CorpusMemo::new(&graph);
            let scan = resolve_analyzers(&graph, &format!("ft_{label}"), None).unwrap();
            let _ = take_docs_scored();
            let rows = rank(&memo, &graph, &scan, query, TopWindow::new(0, 10), &[]).unwrap();
            (
                rows.len(),
                take_docs_scored(),
                take_fulltext_corpus_builds(EntityKind::Node, &[label], &["text"], "standard"),
                take_fulltext_corpus_serves(EntityKind::Node, &[label], &["text"], "standard"),
            )
        };

        // First statement warms the graph slot once.
        let warm = run_stmt("uniquetoken");
        assert_eq!(warm, (1, 1, 1, 1));

        // Second and third statements hit the graph cache: zero builds,
        // flat scored-document work across index sizes.
        let absent = run_stmt("zzqxv_absent");
        let rare = run_stmt("uniquetoken");
        (absent, rare)
    };

    let (small_absent, small_rare) = measure("FtFlatSmall", 100);
    let (large_absent, large_rare) = measure("FtFlatLarge", 1_000);

    assert_eq!(small_absent, (0, 0, 0, 1));
    assert_eq!(large_absent, (0, 0, 0, 1));
    assert_eq!(small_rare, (1, 1, 0, 1));
    assert_eq!(large_rare, (1, 1, 0, 1));
}
