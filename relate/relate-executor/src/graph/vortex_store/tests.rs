//! ADR-0734's one store tier: a restore attaches the row-group column
//! source and nothing else, and the batched point read serves from it.
//! ADR-0665's graph-built store is retired, so the graph-held
//! attached-store cell stays empty.

use relate_core::Value;
use relate_names::{NamedToken, SmallName, Token};

use super::row_group::{Cells, InputColumn, RowGroupTable};
use super::Graph;
use crate::exec::test_support::exec_autocommit;
use crate::overlay::ExecGraph;

fn named(key: &str) -> NamedToken {
    (SmallName::from_name(key), Token::Unresolved)
}

/// A store-on restore's shape: the loader stages one node part and
/// `finish_restore` seals it into the column source. The source is the
/// store — the graph-built store is neither built nor attached — and the
/// batched point read answers from it, not the compact records
/// (the rows carry no `k` there, as a store-on promoted key does not).
#[test]
fn a_restore_attaches_only_the_column_source_which_serves_point_reads() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:N), (:N), (:N), (:N)").unwrap();
    let ids = g.all_node_ids_at(g.commit_ts());
    assert_eq!(ids.len(), 4);

    let table = RowGroupTable::write(
        &ids,
        &[InputColumn {
            name: "k".into(),
            cells: Cells::Int(vec![Some(1), Some(2), Some(3), Some(4)]),
        }],
        2,
    )
    .expect("one part");
    g.column_parts.push(table);
    g.attach_pending_column_source();

    assert!(g.has_column_source(), "the restore attached the source");
    assert_eq!(g.column_source_parts(), 1);
    assert!(
        !g.has_attached_prop_store(),
        "the retired graph-built store is never built or attached"
    );

    let ts = g.commit_ts();
    let mut out = vec![None; ids.len()];
    ExecGraph::read_at(&g, ts).node_prop_batch(&ids, &named("k"), &mut out);
    assert_eq!(
        out,
        [1, 2, 3, 4].map(|value| Some(Value::Int(value))),
        "the batched point read answers from the source"
    );
}
