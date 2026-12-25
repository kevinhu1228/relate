//! The filtered nearest page's diagnostic switch (ADR-1033): every off
//! spelling serves the ordinary plan with the same rows, and the on/off
//! differential sweeps generated schemas (ADR-1010). This file is its own
//! test binary: the switch is read per admission on connections the env
//! seam cannot cover, so a sibling test in the shared binary could observe
//! the pinned window.

mod common;

use common::fixtures::connection;
use common::plan::plan;
use common::rows::run;

fn twin(query: &str) -> String {
    query.replace(":Place", ":Plain")
}

#[test]
fn filtered_nearest_page_off_matches_on_for_every_off_spelling() {
    // Hold the on state for the whole body: the sibling test's off pin must
    // never reach this thread's already-open connection (the switch is read
    // per admission), and the seam serializes the two outer windows.
    let _on = common::env_seam::EnvSeamWindow::clear("RELATE_POINT_FILTERED_NEAREST");
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,512) AS i CREATE (:Place:Plain \
        {i:i, ok:i%4=0, p:point({x:toFloat(i),y:0.0})})",
    );
    run(
        &mut conn,
        "CREATE POINT INDEX places FOR (p:Place) ON (p.p)",
    );
    let query = "MATCH (p:Place) WHERE p.ok = true RETURN p.i AS id, \
        point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d, id LIMIT 3";
    let expected = run(&mut conn, &twin(query)).rows;
    let on = run(&mut conn, &format!("PROFILE {query}"));
    assert_eq!(on.rows, expected);
    let reads = common::plan::tree_metric(plan(&on), |m| m.reads.node_reads);
    assert!(reads <= 48, "the serving page reads its prefix: {reads}");
    for spelling in ["off", " OFF ", "False", "no", "0"] {
        let off = {
            let _off = common::env_seam::EnvSeamWindow::pin(&[(
                "RELATE_POINT_FILTERED_NEAREST",
                spelling,
            )]);
            run(&mut conn, &format!("PROFILE {query}"))
        };
        assert_eq!(off.rows, expected, "{spelling}");
        let reads = common::plan::tree_metric(plan(&off), |m| m.reads.node_reads);
        assert!(reads > 48, "{spelling} serves the general plan: {reads}");
    }
}

/// The ADR-1010 differential: label, key name, boolean density and row count
/// vary, and the filtered page equals its unindexed twin on and off.
#[test]
fn filtered_nearest_page_matches_the_scan_across_generated_schemas() {
    // Hold the on state for the whole body: the sibling test's off pin must
    // never reach this thread's already-open connection (the switch is read
    // per admission), and the seam serializes the two outer windows.
    let _on = common::env_seam::EnvSeamWindow::clear("RELATE_POINT_FILTERED_NEAREST");
    for (label, key, every, rows) in [
        ("Place", "ok", 4u64, 64usize),
        ("Spot", "flag", 2, 300),
        ("Site", "yes", 1, 37),
        ("Zone", "on", 8, 1024),
    ] {
        let mut conn = connection();
        run(
            &mut conn,
            &format!(
                "UNWIND range(1,{rows}) AS i CREATE (:{label}:Plain \
                 {{i:i, {key}: i % {every} = 0, p:point({{x:toFloat(i),y:0.0}})}})"
            ),
        );
        run(
            &mut conn,
            &format!("CREATE POINT INDEX {label}_pts FOR (p:{label}) ON (p.p)"),
        );
        let query = format!(
            "MATCH (p:{label}) WHERE p.{key} = true RETURN p.i AS id, \
             point.distance(p.p,point({{x:0.0,y:0.0}})) AS d ORDER BY d, id LIMIT 3"
        );
        let expected = run(&mut conn, &query.replace(&format!(":{label}"), ":Plain")).rows;
        assert_eq!(run(&mut conn, &query).rows, expected, "{query}");
        let off = {
            let _off =
                common::env_seam::EnvSeamWindow::pin(&[("RELATE_POINT_FILTERED_NEAREST", "off")]);
            run(&mut conn, &query)
        };
        assert_eq!(off.rows, expected, "{query} off");
    }
}
