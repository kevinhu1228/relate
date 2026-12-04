//! Graph-level fulltext corpus cache (ADR-0781): cross-statement reuse,
//! two-size flat scan work (`PROFILE` `db_hits` + build/serve counters) across
//! `SEARCH` and `db.index.fulltext.query*`, selective write-dirt invalidation
//! (differential against the uncommitted-overlay oracle), multi-label and
//! relationship indexes, pinned snapshot / behind-head first-build exactness,
//! and DDL drop/recreate + reopen eviction.

use std::collections::BTreeMap;

use relate::{Connection, Database, Value};
use relate_executor::{take_fulltext_corpus_builds, take_fulltext_corpus_serves};
use relate_model::EntityKind;

use crate::common;
use crate::common::plan::{find_node_where, plan, tree_metric};

#[derive(Clone, Copy)]
struct CorpusCounter<'a> {
    entity: EntityKind,
    labels: &'a [&'a str],
    properties: &'a [&'a str],
    analyzer: &'a str,
}

impl<'a> CorpusCounter<'a> {
    const fn node(labels: &'a [&'a str], properties: &'a [&'a str]) -> Self {
        Self {
            entity: EntityKind::Node,
            labels,
            properties,
            analyzer: "standard",
        }
    }

    const fn rel(types: &'a [&'a str], properties: &'a [&'a str]) -> Self {
        Self {
            entity: EntityKind::Relationship,
            labels: types,
            properties,
            analyzer: "standard",
        }
    }

    fn builds(self) -> u64 {
        take_fulltext_corpus_builds(self.entity, self.labels, self.properties, self.analyzer)
    }

    fn serves(self) -> u64 {
        take_fulltext_corpus_serves(self.entity, self.labels, self.properties, self.analyzer)
    }

    fn drain(self) {
        let _ = self.builds();
        let _ = self.serves();
    }
}

fn assert_search_plan(result: &relate::QueryResult, context: &str) {
    assert!(
        find_node_where(plan(result), |n| n.details.contains(", SEARCH")).is_some(),
        "expected SEARCH operator in PROFILE plan ({context})"
    );
}

/// `(id, score bits)` rows in answer order for bit-identical differential checks.
fn answer(c: &mut Connection, statement: &str, p: &BTreeMap<String, Value>) -> Vec<(i64, u64)> {
    c.query_with_params(statement, p.clone())
        .unwrap()
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (Value::Int(id), Value::Float(s)) => (*id, s.to_bits()),
            other => panic!("expected (int id, float score), got {other:?}"),
        })
        .collect()
}

/// Uncommitted-overlay oracle: an unrelated uncommitted write inside a rolled-back
/// transaction forces `has_no_pending_writes() == false`, declining the graph
/// cache and building a fresh corpus through the per-statement `CorpusMemo`.
fn oracle(c: &mut Connection, statement: &str, p: &BTreeMap<String, Value>) -> Vec<(i64, u64)> {
    c.begin().unwrap();
    c.query("CREATE (:FtOracleScratch)").unwrap();
    let rows = answer(c, statement, p);
    c.rollback().unwrap();
    rows
}

/// ADR-0781 two-size work pin + PROFILE plan-shape assertions:
/// second and later fulltext statements over an unchanged store pay only the
/// posting-list scan (`builds == 0`, `serves == 1`, identical `db_hits` across
/// a 10x index size jump) for both absent terms and `df = 1` terms, across
/// `SEARCH` (literal, `$param`, inner `WHERE`, `WITH ANALYZER`) and
/// `CALL db.index.fulltext.queryNodes`.
#[test]
fn second_statement_work_and_profile_are_flat_across_index_sizes() {
    fn measure(label: &str, count: i64) -> (u64, u64, u64, u64) {
        let labels = [label];
        let counter = CorpusCounter::node(&labels, &["body"]);
        let db = Database::open(":memory:").unwrap();
        let mut c = db.connect().unwrap();
        c.query(&format!(
            "CREATE FULLTEXT INDEX ft_{label} FOR (n:{label}) ON EACH [n.body]"
        ))
        .unwrap();
        c.query(&format!(
            "CREATE (:{label} {{id: 0, tag: 'hit', body: 'uniquetoken common'}})"
        ))
        .unwrap();
        c.query(&format!(
            "UNWIND range(1, {}) AS i \
             CREATE (:{label} {{id: i, tag: 'fill', body: 'common filler ' + toString(i)}})",
            count - 1
        ))
        .unwrap();

        let search_stmt = format!(
            "PROFILE MATCH (n:{label}) SEARCH n IN (FULLTEXT INDEX ft_{label} FOR $q LIMIT 10) \
             SCORE AS s RETURN n.id AS id, s"
        );
        let proc_stmt = format!(
            "PROFILE CALL db.index.fulltext.queryNodes('ft_{label}', $q) \
             YIELD node, score RETURN node.id AS id, score"
        );

        counter.drain();

        // First statement warms the graph slot once.
        let warm = c
            .query_with_params(
                &search_stmt,
                common::params(&[("q", Value::String("uniquetoken".into()))]),
            )
            .unwrap();
        assert_eq!(warm.rows.len(), 1);
        assert_eq!(counter.builds(), 1);
        assert_eq!(counter.serves(), 1);
        assert_search_plan(&warm, "warm");

        // Second statement: absent term via SEARCH.
        let absent_search = c
            .query_with_params(
                &search_stmt,
                common::params(&[("q", Value::String("zzqxv_absent".into()))]),
            )
            .unwrap();
        assert_eq!(absent_search.rows.len(), 0);
        assert_eq!(counter.builds(), 0);
        assert_eq!(counter.serves(), 1);
        assert_search_plan(&absent_search, "absent search");
        let absent_search_hits = tree_metric(plan(&absent_search), |m| m.db_hits);

        // Third statement: df=1 term via SEARCH.
        let rare_search = c
            .query_with_params(
                &search_stmt,
                common::params(&[("q", Value::String("uniquetoken".into()))]),
            )
            .unwrap();
        assert_eq!(rare_search.rows.len(), 1);
        assert_eq!(counter.builds(), 0);
        assert_eq!(counter.serves(), 1);
        assert_search_plan(&rare_search, "rare search");
        let rare_search_hits = tree_metric(plan(&rare_search), |m| m.db_hits);

        // Syntactic perturbations stay on the same Search operator and cached corpus.
        let perturbations = [
            format!(
                "PROFILE MATCH (n:{label}) \
                 SEARCH n IN (FULLTEXT INDEX ft_{label} FOR 'uniquetoken' LIMIT 10) \
                 SCORE AS s RETURN n.id AS id, s"
            ),
            format!(
                "PROFILE MATCH (n:{label}) \
                 SEARCH n IN (FULLTEXT INDEX ft_{label} FOR 'uniquetoken' LIMIT 10) \
                 SCORE AS s WHERE n.tag = 'hit' RETURN n.id AS id, s"
            ),
            format!(
                "PROFILE MATCH (n:{label}) \
                 SEARCH n IN (FULLTEXT INDEX ft_{label} FOR 'uniquetoken' WITH ANALYZER 'standard' LIMIT 10) \
                 SCORE AS s RETURN n.id AS id, s"
            ),
            format!(
                "PROFILE MATCH (n:{label}) \
                 SEARCH n IN (FULLTEXT INDEX ft_{label} FOR 'uniquetoken' WITH ANALYZER 'english' LIMIT 10) \
                 SCORE AS s RETURN n.id AS id, s"
            ),
        ];
        for stmt in &perturbations {
            let res = c.query(stmt).unwrap();
            assert_eq!(res.rows.len(), 1, "perturbation failed: {stmt}");
            assert_eq!(counter.builds(), 0, "rebuilt on: {stmt}");
            assert_eq!(counter.serves(), 1, "missed on: {stmt}");
            assert_search_plan(&res, stmt);
        }

        // Procedure surface shares the same graph-level slot.
        let absent_proc = c
            .query_with_params(
                &proc_stmt,
                common::params(&[("q", Value::String("zzqxv_absent".into()))]),
            )
            .unwrap();
        assert_eq!(absent_proc.rows.len(), 0);
        assert_eq!(counter.builds(), 0);
        assert_eq!(counter.serves(), 1);
        let absent_proc_hits = tree_metric(plan(&absent_proc), |m| m.db_hits);

        let rare_proc = c
            .query_with_params(
                &proc_stmt,
                common::params(&[("q", Value::String("uniquetoken".into()))]),
            )
            .unwrap();
        assert_eq!(rare_proc.rows.len(), 1);
        assert_eq!(counter.builds(), 0);
        assert_eq!(counter.serves(), 1);
        let rare_proc_hits = tree_metric(plan(&rare_proc), |m| m.db_hits);

        (
            absent_search_hits,
            rare_search_hits,
            absent_proc_hits,
            rare_proc_hits,
        )
    }

    let small = measure("FtProfSmall", 100);
    let large = measure("FtProfLarge", 1_000);
    assert_eq!(
        small, large,
        "warm scan db_hits must stay flat across 10x index size: small={small:?} large={large:?}"
    );
    // Absent term does zero store reads at both sizes.
    assert_eq!(small.0, 0);
    assert_eq!(small.2, 0);
}

/// Differential pin for node fulltext indexes: writes that cannot affect the
/// index (other labels, other properties, no-op removals, unrelated labels on
/// indexed nodes, relationship writes) NEVER invalidate the cached corpus;
/// writes that touch the population or an indexed property invalidate once and
/// agree bit-identically with the uncommitted-overlay oracle.
#[test]
fn node_mutations_invalidate_selectively_and_match_oracle() {
    const L: &str = "FtNodeSel";
    const MULTI_A: &str = "FtMultiA";
    const MULTI_B: &str = "FtMultiB";
    const SINGLE_COUNTER: CorpusCounter<'static> = CorpusCounter::node(&[L], &["title"]);
    const MULTI_COUNTER: CorpusCounter<'static> =
        CorpusCounter::node(&[MULTI_A, MULTI_B], &["title"]);

    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&format!(
        "CREATE FULLTEXT INDEX ft_node FOR (n:{L}) ON EACH [n.title]"
    ))
    .unwrap();
    c.query(&format!(
        "CREATE FULLTEXT INDEX ft_multi FOR (n:{MULTI_A}|{MULTI_B}) ON EACH [n.title]"
    ))
    .unwrap();
    c.query(&format!(
        "CREATE (:{L} {{id: 0, title: 'rust graph engine', views: 1}}), \
         (:{L} {{id: 1, title: 'fulltext search index', views: 2}}), \
         (:{MULTI_A} {{id: 10, title: 'alpha multi'}}), \
         (:{MULTI_B} {{id: 11, title: 'beta multi'}})"
    ))
    .unwrap();

    let search_q = format!(
        "MATCH (n:{L}) SEARCH n IN (FULLTEXT INDEX ft_node FOR $q LIMIT 10) \
         SCORE AS s RETURN n.id AS id, s"
    );
    let proc_q =
        "CALL db.index.fulltext.queryNodes('ft_node', $q) YIELD node, score RETURN node.id AS id, score";
    let multi_q =
        "CALL db.index.fulltext.queryNodes('ft_multi', $q) YIELD node, score RETURN node.id AS id, score";
    let p_rust = common::params(&[("q", Value::String("rust".into()))]);
    let p_search = common::params(&[("q", Value::String("search".into()))]);
    let p_multi = common::params(&[("q", Value::String("multi".into()))]);

    let check_agree = |c: &mut Connection, stmt: &str, p: &BTreeMap<String, Value>, msg: &str| {
        let got = answer(c, stmt, p);
        let want = oracle(c, stmt, p);
        assert_eq!(got, want, "{msg}");
    };

    // Warm both slots.
    SINGLE_COUNTER.drain();
    MULTI_COUNTER.drain();
    check_agree(&mut c, &search_q, &p_rust, "warm single");
    assert_eq!(SINGLE_COUNTER.builds(), 1);
    assert_eq!(SINGLE_COUNTER.serves(), 1);
    check_agree(&mut c, multi_q, &p_multi, "warm multi");
    assert_eq!(MULTI_COUNTER.builds(), 1);
    assert_eq!(MULTI_COUNTER.serves(), 1);

    // Non-invalidating writes: NONE of these may trigger a rebuild of `ft_node`.
    let non_invalidating = [
        ("other-label create", "CREATE (:FtUnrelated {id: 99, title: 'rust'})"),
        ("other-label prop set", "MATCH (n:FtUnrelated) SET n.title = 'rusty'"),
        ("other-label delete", "MATCH (n:FtUnrelated) DELETE n"),
        ("unindexed prop set", &format!("MATCH (n:{L} {{id: 0}}) SET n.views = 42")),
        ("unindexed map merge", &format!("MATCH (n:{L} {{id: 0}}) SET n += {{views: 43}}")),
        ("noop prop remove", &format!("MATCH (n:{L} {{id: 0}}) REMOVE n.never_existed")),
        ("unrelated label add", &format!("MATCH (n:{L} {{id: 0}}) SET n:FtExtraTag")),
        ("unrelated label remove", &format!("MATCH (n:{L} {{id: 0}}) REMOVE n:FtExtraTag")),
        ("noop label remove", &format!("MATCH (n:{L} {{id: 0}}) REMOVE n:FtNeverHad")),
        (
            "rel create on indexed nodes",
            &format!("MATCH (a:{L} {{id: 0}}), (b:{L} {{id: 1}}) CREATE (a)-[:LINKS {{title: 'rust'}}]->(b)"),
        ),
        (
            "other multi label write",
            &format!("CREATE (:{MULTI_A} {{id: 12, title: 'rust'}})")
        ),
    ];
    for (name, write_stmt) in non_invalidating {
        c.query(write_stmt).unwrap();
        SINGLE_COUNTER.drain();
        check_agree(&mut c, &search_q, &p_rust, name);
        check_agree(&mut c, proc_q, &p_search, name);
        assert_eq!(
            SINGLE_COUNTER.builds(),
            0,
            "non-invalidating write `{name}` must not rebuild ft_node"
        );
        assert_eq!(
            SINGLE_COUNTER.serves(),
            2,
            "both scans after `{name}` must hit cached ft_node"
        );
    }

    // Invalidating writes: EACH must rebuild `ft_node` once and match the oracle.
    let invalidating = [
        (
            "indexed-label create",
            format!("CREATE (:{L} {{id: 2, title: 'rust cache'}})"),
        ),
        (
            "indexed prop edit",
            format!("MATCH (n:{L} {{id: 1}}) SET n.title = 'rust search updated'"),
        ),
        (
            "indexed map merge",
            format!("MATCH (n:{L} {{id: 1}}) SET n += {{title: 'rust search merged'}}"),
        ),
        (
            "indexed map replace drops title",
            format!("MATCH (n:{L} {{id: 2}}) SET n = {{id: 2, views: 7}}"),
        ),
        (
            "indexed prop restore then remove",
            format!("MATCH (n:{L} {{id: 2}}) SET n.title = 'rust temp'"),
        ),
        (
            "indexed prop remove",
            format!("MATCH (n:{L} {{id: 2}}) REMOVE n.title"),
        ),
        (
            "covered label added to existing node",
            format!("CREATE (s:FtSeed {{id: 3, title: 'rust seeded'}}) SET s:{L}"),
        ),
        (
            "covered label removed from node",
            format!("MATCH (n:{L} {{id: 3}}) REMOVE n:{L}"),
        ),
        (
            "indexed-label delete",
            format!("MATCH (n:{L} {{id: 2}}) DETACH DELETE n"),
        ),
    ];
    for (name, write_stmt) in invalidating {
        c.query(&write_stmt).unwrap();
        SINGLE_COUNTER.drain();
        check_agree(&mut c, &search_q, &p_rust, name);
        // Second statement after the rebuild hits the refreshed cache.
        check_agree(&mut c, proc_q, &p_rust, name);
        assert_eq!(
            SINGLE_COUNTER.builds(),
            1,
            "invalidating write `{name}` must trigger exactly one rebuild"
        );
        assert_eq!(SINGLE_COUNTER.serves(), 2);
    }

    // Multi-label selective invalidation: writing `:FtMultiB` invalidates
    // `ft_multi`, while writing `:FtMultiC` does not.
    MULTI_COUNTER.drain();
    check_agree(&mut c, multi_q, &p_multi, "re-warm multi");
    MULTI_COUNTER.drain();

    c.query("CREATE (:FtMultiC {id: 99, title: 'gamma multi'})")
        .unwrap();
    check_agree(&mut c, multi_q, &p_multi, "unrelated multi label");
    assert_eq!(MULTI_COUNTER.builds(), 0);
    assert_eq!(MULTI_COUNTER.serves(), 1);

    c.query(&format!(
        "MATCH (n:{MULTI_B} {{id: 11}}) SET n.title = 'delta multi'"
    ))
    .unwrap();
    check_agree(&mut c, multi_q, &p_multi, "covered multi label prop edit");
    assert_eq!(MULTI_COUNTER.builds(), 1);
    assert_eq!(MULTI_COUNTER.serves(), 1);
}

/// Differential pin for relationship fulltext indexes: writes to other
/// relationship types, unindexed properties, no-op removals, and node writes
/// leave the slot clean; creating, editing, removing the indexed property, or
/// deleting a covered relationship invalidates once and agrees with the oracle.
#[test]
fn relationship_mutations_invalidate_selectively_and_match_oracle() {
    const REL: &str = "FT_REL_SEL";
    const REL_COUNTER: CorpusCounter<'static> = CorpusCounter::rel(&[REL], &["note"]);
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&format!(
        "CREATE FULLTEXT INDEX ft_rel FOR ()-[r:{REL}]-() ON EACH [r.note]"
    ))
    .unwrap();
    c.query(&format!(
        "CREATE (a:FtEnd {{id: 0}}), (b:FtEnd {{id: 1}}), \
         (a)-[:{REL} {{id: 100, note: 'rust edge', weight: 1}}]->(b), \
         (a)-[:{REL} {{id: 101, note: 'graph link', weight: 2}}]->(b)"
    ))
    .unwrap();

    let proc_q = "CALL db.index.fulltext.queryRelationships('ft_rel', $q) \
                  YIELD relationship, score RETURN relationship.id AS id, score";
    let p_rust = common::params(&[("q", Value::String("rust".into()))]);

    let check_agree = |c: &mut Connection, msg: &str| {
        assert_eq!(
            answer(c, proc_q, &p_rust),
            oracle(c, proc_q, &p_rust),
            "{msg}"
        );
    };

    REL_COUNTER.drain();
    check_agree(&mut c, "warm rel");
    assert_eq!(REL_COUNTER.builds(), 1);
    assert_eq!(REL_COUNTER.serves(), 1);

    // Non-invalidating writes.
    let non_invalidating = [
        (
            "other rel type create",
            "MATCH (a:FtEnd {id: 0}), (b:FtEnd {id: 1}) \
             CREATE (a)-[:FT_REL_OTHER {id: 200, note: 'rust'}]->(b)",
        ),
        (
            "other rel type prop edit",
            "MATCH ()-[r:FT_REL_OTHER {id: 200}]-() SET r.note = 'rusty'",
        ),
        (
            "other rel type delete",
            "MATCH ()-[r:FT_REL_OTHER {id: 200}]-() DELETE r",
        ),
        (
            "unindexed rel prop set",
            &format!("MATCH ()-[r:{REL} {{id: 100}}]-() SET r.weight = 99"),
        ),
        (
            "noop rel prop remove",
            &format!("MATCH ()-[r:{REL} {{id: 100}}]-() REMOVE r.never_existed"),
        ),
        (
            "node prop write with same key",
            "MATCH (a:FtEnd {id: 0}) SET a.note = 'rust'",
        ),
    ];
    for (name, stmt) in non_invalidating {
        c.query(stmt).unwrap();
        REL_COUNTER.drain();
        check_agree(&mut c, name);
        assert_eq!(
            REL_COUNTER.builds(),
            0,
            "non-invalidating write `{name}` must not rebuild ft_rel"
        );
        assert_eq!(REL_COUNTER.serves(), 1);
    }

    // Invalidating writes.
    let invalidating = [
        (
            "covered rel create",
            format!(
                "MATCH (a:FtEnd {{id: 0}}), (b:FtEnd {{id: 1}}) \
                 CREATE (a)-[:{REL} {{id: 102, note: 'rust new'}}]->(b)"
            ),
        ),
        (
            "covered rel indexed prop edit",
            format!("MATCH ()-[r:{REL} {{id: 101}}]-() SET r.note = 'rust updated'"),
        ),
        (
            "covered rel indexed prop remove",
            format!("MATCH ()-[r:{REL} {{id: 102}}]-() REMOVE r.note"),
        ),
        (
            "covered rel delete",
            format!("MATCH ()-[r:{REL} {{id: 102}}]-() DELETE r"),
        ),
    ];
    for (name, stmt) in invalidating {
        c.query(&stmt).unwrap();
        REL_COUNTER.drain();
        check_agree(&mut c, name);
        check_agree(&mut c, name);
        assert_eq!(
            REL_COUNTER.builds(),
            1,
            "invalidating write `{name}` must trigger exactly one rebuild"
        );
        assert_eq!(REL_COUNTER.serves(), 2);
    }
}

/// Pinned snapshots and behind-head first builds never observe stale or future
/// rows: a warm cache never rewinds for an older pin, and a cold first build
/// behind head declines so a later head reader builds exact rows.
#[test]
fn pinned_snapshots_and_behind_head_first_build_stay_exact() {
    // Part 1: warm slot never rewinds for an older pinned reader.
    {
        const PIN: &str = "FtPinWarm";
        const PIN_COUNTER: CorpusCounter<'static> = CorpusCounter::node(&[PIN], &["body"]);
        let db = Database::open(":memory:").unwrap();
        let mut writer = db.connect().unwrap();
        let mut fresh = db.connect().unwrap();
        let mut pinned = db.connect().unwrap();
        writer
            .query(&format!(
                "CREATE FULLTEXT INDEX ft_pin FOR (n:{PIN}) ON EACH [n.body]"
            ))
            .unwrap();
        writer
            .query(&format!("CREATE (:{PIN} {{id: 1, body: 'beacon alpha'}})"))
            .unwrap();

        let q_stmt = format!(
            "MATCH (n:{PIN}) SEARCH n IN (FULLTEXT INDEX ft_pin FOR 'beacon' LIMIT 10) \
             SCORE AS s RETURN n.id AS id, s"
        );
        let empty = BTreeMap::new();

        PIN_COUNTER.drain();
        let before = answer(&mut fresh, &q_stmt, &empty);
        assert_eq!(before.len(), 1);
        pinned.begin().unwrap();
        assert_eq!(answer(&mut pinned, &q_stmt, &empty), before);
        assert_eq!(PIN_COUNTER.builds(), 1);
        assert_eq!(PIN_COUNTER.serves(), 2);

        // Writer commits a second matching document; fresh reader refreshes past pin.
        writer
            .query(&format!("CREATE (:{PIN} {{id: 2, body: 'beacon beta'}})"))
            .unwrap();
        let after = answer(&mut fresh, &q_stmt, &empty);
        assert_eq!(after.len(), 2);
        assert_eq!(after, oracle(&mut fresh, &q_stmt, &empty));
        assert_eq!(PIN_COUNTER.builds(), 1);
        assert_eq!(PIN_COUNTER.serves(), 1);

        // Pinned reader still sees its snapshot via fallback memo (0 graph serves).
        PIN_COUNTER.drain();
        assert_eq!(answer(&mut pinned, &q_stmt, &empty), before);
        assert_eq!(PIN_COUNTER.builds(), 0);
        assert_eq!(PIN_COUNTER.serves(), 0);

        pinned.commit().unwrap();
        assert_eq!(answer(&mut pinned, &q_stmt, &empty), after);
        assert_eq!(PIN_COUNTER.builds(), 0);
        assert_eq!(PIN_COUNTER.serves(), 1);
    }

    // Part 2: behind-head cold first build declines instead of publishing stale rows.
    {
        const BEHIND: &str = "FtPinBehind";
        const BEHIND_COUNTER: CorpusCounter<'static> = CorpusCounter::node(&[BEHIND], &["body"]);
        let db = Database::open(":memory:").unwrap();
        let mut writer = db.connect().unwrap();
        let mut pinned = db.connect().unwrap();
        writer
            .query(&format!(
                "CREATE FULLTEXT INDEX ft_behind FOR (n:{BEHIND}) ON EACH [n.body]"
            ))
            .unwrap();
        writer
            .query(&format!("CREATE (:{BEHIND} {{id: 1, body: 'signal one'}})"))
            .unwrap();

        let q_stmt = format!(
            "MATCH (n:{BEHIND}) SEARCH n IN (FULLTEXT INDEX ft_behind FOR 'signal' LIMIT 10) \
             SCORE AS s RETURN n.id AS id, s"
        );
        let empty = BTreeMap::new();

        // Pin before a new matching doc commits while the slot registry is empty.
        pinned.begin().unwrap();
        writer
            .query(&format!("CREATE (:{BEHIND} {{id: 2, body: 'signal two'}})"))
            .unwrap();

        BEHIND_COUNTER.drain();
        let pinned_rows = answer(&mut pinned, &q_stmt, &empty);
        assert_eq!(pinned_rows.len(), 1);
        assert_eq!(BEHIND_COUNTER.builds(), 0);
        assert_eq!(BEHIND_COUNTER.serves(), 0);

        // Fresh head reader builds and sees both documents.
        let head_rows = answer(&mut writer, &q_stmt, &empty);
        assert_eq!(head_rows.len(), 2);
        assert_eq!(head_rows, oracle(&mut writer, &q_stmt, &empty));
        assert_eq!(BEHIND_COUNTER.builds(), 1);
        assert_eq!(BEHIND_COUNTER.serves(), 1);
        pinned.rollback().unwrap();
    }
}

/// Dropping a fulltext index evicts its cached slot, and reopening a persistent
/// store serves fresh queries cleanly with cross-statement reuse.
#[test]
fn drop_recreate_and_reopen_store_refresh_the_cache() {
    const L: &str = "FtLifecycle";
    const COUNTER: CorpusCounter<'static> = CorpusCounter::node(&[L], &["body"]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let path_str = path.to_str().unwrap();

    let q_stmt = format!(
        "MATCH (n:{L}) SEARCH n IN (FULLTEXT INDEX ft_life FOR 'lantern' LIMIT 10) \
         SCORE AS s RETURN n.id AS id, s"
    );
    let empty = BTreeMap::new();

    {
        let db = Database::open(path_str).unwrap();
        let mut c = db.connect().unwrap();
        c.query(&format!(
            "CREATE FULLTEXT INDEX ft_life FOR (n:{L}) ON EACH [n.body]"
        ))
        .unwrap();
        c.query(&format!("CREATE (:{L} {{id: 1, body: 'bright lantern'}})"))
            .unwrap();

        COUNTER.drain();
        assert_eq!(answer(&mut c, &q_stmt, &empty).len(), 1);
        assert_eq!(COUNTER.builds(), 1);
        assert_eq!(COUNTER.serves(), 1);

        // Drop index -> evicts cached slot; recreate -> rebuilds once on first query.
        c.query("DROP INDEX ft_life").unwrap();
        c.query(&format!(
            "CREATE FULLTEXT INDEX ft_life FOR (n:{L}) ON EACH [n.body]"
        ))
        .unwrap();
        COUNTER.drain();
        assert_eq!(answer(&mut c, &q_stmt, &empty).len(), 1);
        assert_eq!(COUNTER.builds(), 1);
        assert_eq!(COUNTER.serves(), 1);
    }

    // Reopen persistent store: first query builds once, second hits cache.
    {
        let db = Database::open(path_str).unwrap();
        let mut c = db.connect().unwrap();
        COUNTER.drain();
        let first = answer(&mut c, &q_stmt, &empty);
        let second = answer(&mut c, &q_stmt, &empty);
        assert_eq!(first.len(), 1);
        assert_eq!(first, second);
        assert_eq!(COUNTER.builds(), 1);
        assert_eq!(COUNTER.serves(), 2);
    }
}
