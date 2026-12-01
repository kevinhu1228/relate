//! Columnar aggregate fold tests (ADR-0734 point 3, "Aggregate"): the
//! decoded typed column fold over the scan-shaped single node — the
//! store-off differentials, the zone fold, the label-subset decode, the
//! mixed-part decline and the streaming retained-state check.

use std::sync::Arc;

use crate::exec::columnar_agg::take_peak_retained;
use crate::exec::test_support::{exec_autocommit, same_rows, try_exec_cypher};
use crate::graph::Graph;
use crate::overlay::take_prop_reads;

use super::super::row_group::RowGroupTable;
use super::tests::{graph_column, source_from_graph, source_from_graph_keys};
use super::ColumnSource;

/// A label-less population `{k: i}` — the no-label shape the zone fold
/// answers from statistics.
fn labeless_population(n: usize) -> Graph {
    let g = Graph::default();
    let mut create = String::from("CREATE ");
    for i in 0..n {
        if i > 0 {
            create.push_str(", ");
        }
        create.push_str(&format!("({{k: {i}}})"));
    }
    exec_autocommit(&g, &create).unwrap();
    g
}

/// `count`, `min`, `max` and `sum` over a decoded typed column answer the
/// compact records' result, with the source's cache proving groups decoded.
#[test]
fn columnar_agg_count_min_max_sum_match_store_off() {
    let create = {
        let mut create = String::from("CREATE ");
        for i in 0..40 {
            if i > 0 {
                create.push_str(", ");
            }
            create.push_str(&format!("(:T {{k: {}}})", i % 7));
        }
        create
    };
    let g = Graph::default();
    exec_autocommit(&g, &create).unwrap();
    let source = source_from_graph(&g, "k", 2, 4);
    assert!(g.attach_column_source(Arc::clone(&source)));
    let query = "MATCH (n:T) RETURN count(*) AS c, count(n.k) AS ck, \
                 sum(n.k) AS s, min(n.k) AS mi, max(n.k) AS ma";

    let with_source = try_exec_cypher(&g, query).unwrap();
    let off = Graph::default();
    exec_autocommit(&off, &create).unwrap();
    let plain = try_exec_cypher(&off, query).unwrap();
    assert!(
        same_rows(&with_source, &plain),
        "the columnar fold answers the store-off result"
    );
    assert!(
        source.cache_bytes() > 0,
        "the fold decoded the property column through the source"
    );
}

/// Single-node late materialization keeps reading the grouping key only for
/// the nodes that survive: the property-read tally equals the store-off
/// tally for a grouped chain aggregate.
#[test]
fn columnar_agg_late_materialization_reads_match_store_off() {
    let create = {
        let mut create = String::from("CREATE ");
        for i in 0..8 {
            if i > 0 {
                create.push_str(", ");
            }
            create.push_str(&format!("(:A {{i: {i}}})-[:R]->(:B {{grp: 'g{}'}})", i % 3));
        }
        create
    };
    let query = "MATCH (a:A)-[:R]->(b:B) RETURN b.grp AS grp, count(*) AS c";

    let with_source = Graph::default();
    exec_autocommit(&with_source, &create).unwrap();
    let source = source_from_graph(&with_source, "grp", 2, 4);
    assert!(with_source.attach_column_source(source));

    let _ = take_prop_reads();
    let on = try_exec_cypher(&with_source, query).unwrap();
    let on_reads = take_prop_reads();

    let off = Graph::default();
    exec_autocommit(&off, &create).unwrap();
    let _ = take_prop_reads();
    let plain = try_exec_cypher(&off, query).unwrap();
    let off_reads = take_prop_reads();

    assert!(same_rows(&on, &plain), "the grouped answer matches");
    assert_eq!(
        on_reads, off_reads,
        "late materialization reads only the surviving groups' key"
    );
}

/// A group whose zone answers the predicate on the same column folds from its
/// statistics: no column is decoded, and the answer is the store-off one.
#[test]
fn columnar_agg_zone_fold_decodes_no_group() {
    let g = labeless_population(16);
    let source = source_from_graph(&g, "k", 2, 4);
    assert!(g.attach_column_source(Arc::clone(&source)));
    let query = "MATCH (n) WHERE n.k < 100 RETURN count(*) AS c, min(n.k) AS mi, max(n.k) AS ma";

    let rows = try_exec_cypher(&g, query).unwrap();
    let plain = try_exec_cypher(&labeless_population(16), query).unwrap();
    assert!(same_rows(&rows, &plain), "the zone fold answers store-off");
    assert_eq!(
        source.cache_bytes(),
        0,
        "an entailed group folds from its zone without decoding a column"
    );
}

/// A string zone's bounds are the writer's `bounded_min`/`bounded_max`
/// truncation (64 bytes), so a min/max fold must not answer from them: the
/// entailed group is decoded, and min and max over values longer than 64
/// bytes are the store-off values.
#[test]
fn string_zone_fold_truncated_bounds_match_store_off() {
    let create = {
        let mut create = String::from("CREATE ");
        for i in 0..16 {
            if i > 0 {
                create.push_str(", ");
            }
            create.push_str(&format!("({{s: 's{i:02}-{}'}})", "x".repeat(96)));
        }
        create
    };
    let g = Graph::default();
    exec_autocommit(&g, &create).unwrap();
    let source = source_from_graph(&g, "s", 2, 4);
    assert!(g.attach_column_source(Arc::clone(&source)));
    // Every group's truncated max bound is below `zzzz`, so the predicate
    // entails and only a bound-exactness check keeps the fold off the zone.
    let query = "MATCH (n) WHERE n.s < 'zzzz' RETURN min(n.s) AS mi, max(n.s) AS ma";

    let rows = try_exec_cypher(&g, query).unwrap();
    let off = Graph::default();
    exec_autocommit(&off, &create).unwrap();
    let plain = try_exec_cypher(&off, query).unwrap();
    assert!(
        same_rows(&rows, &plain),
        "string min and max answer the store-off values, never a truncated bound"
    );
    assert!(
        source.cache_bytes() > 0,
        "a string zone declines the min/max fold and the group is decoded"
    );
}

/// Group-wise min and max over the same long strings: the grouping key needs
/// the per-row values, so the fold decodes every group and answers the
/// store-off values.
#[test]
fn string_zone_fold_groupwise_min_max_match_store_off() {
    let create = {
        let mut create = String::from("CREATE ");
        for i in 0..16 {
            if i > 0 {
                create.push_str(", ");
            }
            create.push_str(&format!(
                "({{grp: {}, s: 's{i:02}-{}'}})",
                i % 4,
                "y".repeat(96)
            ));
        }
        create
    };
    let g = Graph::default();
    exec_autocommit(&g, &create).unwrap();
    let source = source_from_graph_keys(&g, &["grp", "s"], 2, 4);
    assert!(g.attach_column_source(source));
    let query = "MATCH (n) RETURN n.grp AS grp, min(n.s) AS mi, max(n.s) AS ma";

    let rows = try_exec_cypher(&g, query).unwrap();
    let off = Graph::default();
    exec_autocommit(&off, &create).unwrap();
    let plain = try_exec_cypher(&off, query).unwrap();
    assert!(
        same_rows(&rows, &plain),
        "group-wise string min and max answer the store-off values"
    );
}

/// A group holding a label subset is decoded and streamed: the label-filtered
/// count equals the store-off count.
#[test]
fn columnar_agg_label_subset_group_matches_store_off() {
    let create = {
        let mut create = String::from("CREATE ");
        for i in 0..24 {
            if i > 0 {
                create.push_str(", ");
            }
            let label = if i % 2 == 0 { "S" } else { "T" };
            create.push_str(&format!("(:{label} {{k: {i}}})"));
        }
        create
    };
    let g = Graph::default();
    exec_autocommit(&g, &create).unwrap();
    let source = source_from_graph(&g, "k", 1, 4);
    assert!(g.attach_column_source(Arc::clone(&source)));
    let query = "MATCH (n:S) RETURN count(n.k) AS c";

    let with_source = try_exec_cypher(&g, query).unwrap();
    let off = Graph::default();
    exec_autocommit(&off, &create).unwrap();
    let plain = try_exec_cypher(&off, query).unwrap();
    assert!(same_rows(&with_source, &plain), "the label filter matches");
    assert!(
        source.cache_bytes() > 0,
        "a label-subset group is decoded to apply the label"
    );
}

/// A key residual in one part declines the decoded path: the answer is the
/// compact records' (store-off) result, not a partial column.
#[test]
fn columnar_agg_mixed_part_residual_matches_store_off() {
    let g = labeless_population(24);
    let ts = g.commit_ts();
    let ids = g.all_node_ids_at(ts);
    let mid = ids.len() / 2;
    let first = RowGroupTable::write(
        &ids[..mid],
        &[graph_column(
            "k",
            ids[..mid]
                .iter()
                .map(|&id| g.node_prop_at(id, ts, "k"))
                .collect(),
        )],
        4,
    )
    .expect("first part");
    let residual = RowGroupTable::write(&ids[mid..], &[], 4).expect("residual part");
    let source = Arc::new(ColumnSource::new(vec![first, residual], 1 << 20, ts));
    assert!(g.attach_column_source(Arc::clone(&source)));
    let query = "MATCH (n) RETURN sum(n.k) AS s, count(n.k) AS c";

    let with_source = try_exec_cypher(&g, query).unwrap();
    let plain = try_exec_cypher(&labeless_population(24), query).unwrap();
    assert!(
        same_rows(&with_source, &plain),
        "a key residual in one part returns the store-off answer"
    );
}

/// The fold streams: its charged group state is independent of how many row
/// groups the source splits the same rows into.
#[test]
fn columnar_agg_stream_peak_retained_independent_of_group_count() {
    let create = {
        let mut create = String::from("CREATE ");
        for i in 0..32 {
            if i > 0 {
                create.push_str(", ");
            }
            create.push_str(&format!("({{grp: 'g{}'}})", i % 4));
        }
        create
    };
    let query = "MATCH (n) RETURN n.grp AS grp, count(*) AS c";
    let off = Graph::default();
    exec_autocommit(&off, &create).unwrap();
    let plain = try_exec_cypher(&off, query).unwrap();

    let mut peaks = Vec::new();
    for group_rows in [1usize, 8] {
        let g = Graph::default();
        exec_autocommit(&g, &create).unwrap();
        let source = source_from_graph(&g, "grp", 1, group_rows);
        assert!(g.attach_column_source(source));
        let _ = take_peak_retained();
        let rows = try_exec_cypher(&g, query).unwrap();
        assert!(
            same_rows(&rows, &plain),
            "the grouped answer matches store-off"
        );
        assert_eq!(rows.rows.len(), 4, "four distinct groups");
        peaks.push(take_peak_retained());
    }
    assert!(peaks[0] > 0, "the fold charged its group table");
    assert_eq!(
        peaks[0], peaks[1],
        "the charged group state is independent of the row-group count"
    );
}
