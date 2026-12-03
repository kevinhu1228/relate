//! `db.labels` and `db.relationshipTypes` answer from the maintained
//! per-label and per-type counts when the view is exact, and from a graph
//! walk otherwise. Both routes must answer the same names: after deletes,
//! label removal, and from inside a transaction that holds uncommitted
//! writes (the walk route).

use crate::common;

const LABELS: &str = "CALL db.labels() YIELD label RETURN label";
const TYPES: &str = "CALL db.relationshipTypes() YIELD relationshipType RETURN relationshipType";

#[test]
fn names_track_deletes_and_label_removal() {
    let mut c = common::connection();
    common::run(&mut c, "CREATE (:A)-[:R]->(:B:C), (:A)-[:S]->(:A)");
    assert_eq!(common::column_strings(&mut c, LABELS), ["A", "B", "C"]);
    assert_eq!(common::column_strings(&mut c, TYPES), ["R", "S"]);

    common::run(&mut c, "MATCH (n:B) REMOVE n:C");
    common::run(&mut c, "MATCH (n:B) DETACH DELETE n");
    assert_eq!(common::column_strings(&mut c, LABELS), ["A"]);
    assert_eq!(common::column_strings(&mut c, TYPES), ["S"]);

    common::run(&mut c, "MATCH (n) DETACH DELETE n");
    assert!(common::column_strings(&mut c, LABELS).is_empty());
    assert!(common::column_strings(&mut c, TYPES).is_empty());
}

#[test]
fn an_open_transaction_sees_its_own_uncommitted_names() {
    let mut c = common::connection();
    common::run(&mut c, "CREATE (:A)");
    c.begin().unwrap();
    common::run(&mut c, "CREATE (:Z)-[:T]->(:A)");
    assert_eq!(common::column_strings(&mut c, LABELS), ["A", "Z"]);
    assert_eq!(common::column_strings(&mut c, TYPES), ["T"]);
    c.rollback().unwrap();
    assert_eq!(common::column_strings(&mut c, LABELS), ["A"]);
    assert!(common::column_strings(&mut c, TYPES).is_empty());
}
