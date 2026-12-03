package ai.relatedb;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

import org.junit.jupiter.api.Test;
import static org.junit.jupiter.api.Assertions.*;

public class DatabaseTest {
    @Test
    void returnOne() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        Database.Result r = conn.query("RETURN 1 AS n");
        assertEquals("n", r.columns().get(0));
        assertEquals(1, ((Number) r.rows().get(0).get(0)).intValue());
    }

    @Test
    void explicitTransaction() {
        Database db = Database.open(":memory:");
        Database.Connection w = db.connect();
        Database.Connection r = db.connect();
        w.begin();
        w.query("CREATE (n:Person {name: 'Ada'})");
        assertEquals(0, ((Number) r.query("MATCH (n:Person) RETURN count(n) AS n").rows().get(0).get(0)).intValue());
        w.commit();
        assertEquals("Ada", r.query("MATCH (n:Person) RETURN n.name AS name").rows().get(0).get(0));
    }

    @Test
    void connectWithNamespace() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect("system");
        conn.setNamespace("neo4j");
        Database.Result r = conn.query("RETURN 1 AS n");
        assertEquals(1, ((Number) r.rows().get(0).get(0)).intValue());
    }

    @Test
    void connectWithUnknownNamespace() {
        Database db = Database.open(":memory:");
        RelateException e = assertThrows(RelateException.class, () -> db.connect("nope"));
        assertTrue(e.getMessage().endsWith("Graph not found: nope"),
                "unexpected message: " + e.getMessage());
    }

    @Test
    void statementTimeoutCancelsAndClears() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        conn.setStatementTimeout(java.time.Duration.ofMillis(200));
        RelateException e = assertThrows(RelateException.class,
                () -> conn.query("UNWIND range(1, 2000000000) AS x RETURN count(x) AS n"));
        assertTrue(e.getMessage().contains("query timed out after 200ms"),
                "unexpected message: " + e.getMessage());
        conn.setStatementTimeout(java.time.Duration.ZERO);
        assertEquals(1, ((Number) conn.query("RETURN 1 AS n").rows().get(0).get(0)).intValue());
        assertThrows(IllegalArgumentException.class,
                () -> conn.setStatementTimeout(java.time.Duration.ofSeconds(-1)));
    }

    @Test
    void setNamespaceCaseInsensitive() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        conn.setNamespace("SYSTEM");
        conn.setNamespace("neo4j");
        assertEquals(1, ((Number) conn.query("RETURN 1 AS n").rows().get(0).get(0)).intValue());
        // ADR-0593: system_ontologies is invisible without the `ontology`
        // opt-in (this test process runs ungated), so the switch fails like
        // an unknown name — and the rejection names the canonical
        // lowercase spelling whatever case the input carried.
        RelateException e =
                assertThrows(RelateException.class, () -> conn.setNamespace("System_Ontologies"));
        assertTrue(e.getMessage().endsWith("Graph not found: system_ontologies"),
                "unexpected message: " + e.getMessage());
    }

    @Test
    void setNamespaceUnknownName() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        RelateException e = assertThrows(RelateException.class, () -> conn.setNamespace("nope"));
        assertTrue(e.getMessage().endsWith("Graph not found: nope"),
                "unexpected message: " + e.getMessage());
    }

    @Test
    void explainCreateReportsWriteTypeWithoutExecuting() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        Database.Result r = conn.query("EXPLAIN CREATE (n)");
        assertEquals(QueryType.WRITE, r.getQueryType());
        // EXPLAIN must not have executed the CREATE.
        assertEquals(0, conn.query("MATCH (n) RETURN n").rows().size());
    }

    @Test
    void useRoutedStatementReportsResolvedNamespace() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        Database.Result routed = conn.query("USE system SHOW DATABASES YIELD name RETURN name");
        assertEquals(Namespace.SYSTEM, routed.getNamespace());
        // The session namespace is unchanged: an unrouted statement still
        // resolves to neo4j.
        Database.Result unrouted = conn.query("RETURN 1 AS n");
        assertEquals(Namespace.NEO4J, unrouted.getNamespace());
    }

    @Test
    void setNamespaceRefusedInTransaction() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        conn.begin();
        try {
            RelateException e = assertThrows(RelateException.class, () -> conn.setNamespace("system"));
            assertTrue(e.getMessage().endsWith("Cannot change the namespace while a transaction is open."),
                    "unexpected message: " + e.getMessage());
        } finally {
            conn.rollback();
        }
        conn.setNamespace("system");
    }

    @Test
    void readOnlyRejectsWrites() {
        Database db = Database.openReadOnly(":memory:");
        Database.Connection conn = db.connect();
        assertEquals(1, ((Number) conn.query("RETURN 1 AS n").rows().get(0).get(0)).intValue());
        RelateException e = assertThrows(RelateException.class, () -> conn.query("CREATE ()"));
        assertTrue(e.getMessage().contains("read-only"), e.getMessage());
        Database.open(":memory:").connect().query("CREATE ()");
    }

    @Test
    void explainReportsCartesianProductNotification() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        conn.query("CREATE (:Person)");
        conn.query("CREATE (:City)");

        Database.Result explained = conn.query("EXPLAIN MATCH (a:Person), (b:City) RETURN a, b");
        Notification cartesian = explained.getNotifications().stream()
                .filter(n -> "Neo.ClientNotification.Statement.CartesianProduct".equals(n.getCode()))
                .findFirst()
                .orElseThrow(() -> new AssertionError(
                        "expected a CartesianProduct notification, saw " + explained.getNotifications()));
        assertEquals("03N90", cartesian.getGqlStatus());
        assertEquals(Severity.INFORMATION, cartesian.getSeverity());
        assertEquals(Category.PERFORMANCE, cartesian.getCategory());
        assertEquals("Cartesian product", cartesian.getTitle());
        assertFalse(cartesian.getDescription().isEmpty());
        assertFalse(cartesian.getRemedy().isEmpty());
        assertNotNull(cartesian.getOperatorId());

        // A plain run derives no notifications: the list is present and empty.
        assertTrue(conn.query("RETURN 1 AS n").getNotifications().isEmpty());
    }

    @Test
    void explainReportsThePlanDocument() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        conn.query("CREATE (:Person)");
        conn.query("CREATE (:City)");

        PlanDocument plan = conn.query("EXPLAIN MATCH (p:Person) RETURN p").getPlan();
        assertNotNull(plan, "EXPLAIN carries a plan document");
        assertEquals("relate.plan/v1", plan.schema);
        assertFalse(plan.profiled);
        assertEquals("ProduceResults", plan.root.operator);
        assertNull(plan.root.actual, "EXPLAIN carries no metrics");
        assertTrue(plan.statement.startsWith("MATCH (p:Person)"));

        // The cartesian MATCH's warning carries its remedy, joined per operator.
        PlanDocument warned =
                conn.query("EXPLAIN MATCH (a:Person), (b:City) RETURN a, b").getPlan();
        List<Notification> warnings = planWarnings(warned.root);
        assertEquals(1, warnings.size(), "one cartesian warning");
        assertEquals("Neo.ClientNotification.Statement.CartesianProduct", warnings.get(0).getCode());
        assertFalse(warnings.get(0).getRemedy().isEmpty(), "the warning carries its remedy");

        // A plain run carries null, never an empty document.
        assertNull(conn.query("RETURN 1 AS n").getPlan());
    }

    @Test
    void anOutOfRangeOperatorIdRefusesInsteadOfTruncating() throws Exception {
        // An integral operator_id outside the long range is a refusal, not
        // longValue()'s silent truncation to the low 64 bits
        com.fasterxml.jackson.databind.JsonNode node = Json.STRICT.readTree(
                "{\"operator_id\": 9223372036854775808}");
        RelateException e = assertThrows(RelateException.class,
                () -> Json.optionalLong(node, "operator_id", "notification entry",
                        node.toString()));
        assertTrue(e.getMessage().contains("operator_id"), "names the key: " + e.getMessage());
    }

    @Test
    void profileReportsTheFullActualObject() {
        Database db = Database.open(":memory:");
        Database.Connection conn = db.connect();
        conn.query("CREATE (:Person)-[:KNOWS]->(:Person)");
        PlanDocument plan = conn.query("PROFILE MATCH (a:Person)-[:KNOWS]->(b) RETURN b").getPlan();
        assertNotNull(plan);
        assertTrue(plan.profiled);
        PlanActual actual = plan.root.actual;
        assertNotNull(actual, "PROFILE carries metrics");
        assertTrue(actual.totalTimeMs >= actual.timeMs);
        assertNotNull(actual.frontier, "the frontier counters are always present");
        assertTrue(actual.seekMs >= 0 && actual.walkMs >= 0);
    }

    @Test
    void planActualDecodesEveryWireKey() throws Exception {
        PlanActual a = Json.PLAN.readValue("{\"rows\":1,\"time_ms\":1.5,\"total_time_ms\":2.5,"
                + "\"db_hits\":3,\"seek_ms\":0.5,\"walk_ms\":0.25,\"loops\":null,"
                + "\"memory_bytes\":4,\"expression_built_bytes\":5,\"hops\":6,"
                + "\"neighbor_walks\":7,\"node_reads\":8,\"batched\":true,\"zone_skips\":9,"
                + "\"frontier\":{\"edge_visits\":10,\"levels\":11,\"endpoints\":12,\"cells\":13,"
                + "\"memo_hits\":14,\"memo_misses\":15,\"representative_proofs\":16,"
                + "\"search_proven\":17,\"search_disproven\":18,\"declined_exhausted\":19,"
                + "\"budget_fraction\":0.5},\"frontier_decline\":\"table-budget\",\"start\":null,"
                + "\"memo\":{\"probes\":20,\"hits\":18,\"inserts\":2,\"refused\":1,"
                + "\"bytes\":4096,\"disabled_count\":1,\"kinds\":[\"datetime\"]},"
                + "\"vector_scan\":{\"matrix\":21,\"value_scan\":22},"
                + "\"expand_into\":{\"probes\":23,\"reversed\":24},"
                + "\"hash_join\":{\"build_rows\":25,\"probe_rows\":26,"
                + "\"semi_mask_rejected\":27},"
                + "\"kernel\":{\"rung\":\"nfa\",\"hops\":2}}", PlanActual.class);
        assertEquals(2.5, a.totalTimeMs);
        assertEquals(0.25, a.walkMs);
        assertNull(a.loops);
        assertEquals(5, a.expressionBuiltBytes);
        assertTrue(a.batched);
        assertEquals(9, a.zoneSkips);
        assertEquals(10, a.frontier.edgeVisits);
        assertEquals(19, a.frontier.declinedExhausted);
        assertEquals(0.5, a.frontier.budgetFraction);
        assertEquals("table-budget", a.frontierDecline);
        assertEquals("nfa", a.kernel.rung);
        assertNull(a.start);
        assertEquals(18, a.memo.hits);
        assertEquals(4096, a.memo.bytes);
        assertEquals(1, a.memo.disabledCount);
        assertEquals(java.util.List.of("datetime"), a.memo.kinds);
        assertEquals(21, a.vectorScan.matrix);
        assertEquals(22, a.vectorScan.valueScan);
        assertEquals(23, a.expandInto.probes);
        assertEquals(24, a.expandInto.reversed);
        assertEquals(25, a.hashJoin.buildRows);
        assertEquals(26, a.hashJoin.probeRows);
        assertEquals(27, a.hashJoin.semiMaskRejected);
    }

    @Test
    void planActualMemoIsAbsentWhenNoMemoWasUsed() throws Exception {
        PlanActual a = Json.PLAN.readValue("{\"rows\":1}", PlanActual.class);
        assertNull(a.memo);
        assertNull(a.vectorScan, "the operator counter groups are presence-only too");
        assertNull(a.expandInto);
        assertNull(a.hashJoin);
    }

    @Test
    void planKernelHopsAbsentOnNonChainRung() throws Exception {
        PlanKernel k = Json.PLAN.readValue("{\"rung\":\"nfa\"}", PlanKernel.class);
        assertEquals("nfa", k.rung);
        assertNull(k.hops);
        assertEquals(2L, Json.PLAN.readValue("{\"rung\":\"chain\",\"hops\":2}",
                PlanKernel.class).hops);
    }

    @Test
    void notificationRefusesUnknownSeverityAndCategory() throws Exception {
        String base = "{\"code\":\"c\",\"gql_status\":\"g\",\"severity\":\"%s\","
                + "\"category\":\"%s\",\"title\":\"t\",\"description\":\"d\",\"remedy\":\"r\"}";
        Notification ok = Json.STRICT.readValue(String.format(base, "WARNING", "HINT"), Notification.class);
        assertEquals(Severity.WARNING, ok.getSeverity());
        assertEquals(Category.HINT, ok.getCategory());
        for (String bad : new String[] {String.format(base, "FATAL", "HINT"),
                String.format(base, "WARNING", "other")}) {
            Exception e = assertThrows(Exception.class, () -> Json.STRICT.readValue(bad, Notification.class));
            assertTrue(e.toString().contains("unknown"), e.toString());
        }
    }

    @Test
    void notificationRefusalSanitizesTheUnknownSeverity() throws Exception {
        // Oplane OPLANE_REQ-00351534 (CWE-117): the untrusted severity value
        // is echoed into the refusal — CR, LF and ESC must arrive escaped,
        // never verbatim.
        String base = "{\"code\":\"c\",\"gql_status\":\"g\",\"severity\":\"%s\","
                + "\"category\":\"HINT\",\"title\":\"t\",\"description\":\"d\",\"remedy\":\"r\"}";
        String json = String.format(base, "FATAL\\u000d\\u000a\\u001b");
        Exception e = assertThrows(Exception.class,
                () -> Json.STRICT.readValue(json, Notification.class));
        RelateException refusal = refusalOf(e);
        WireSanitizeAssertions.assertSanitizedAndBounded(refusal.getMessage(), "unknown severity", 1000);
        assertTrue(refusal.getMessage().contains("\\u000d"), refusal.getMessage());
    }

    /** The {@link RelateException} in the throwable chain; fails the test when there is none. */
    private static RelateException refusalOf(Throwable t) {
        for (Throwable c = t; c != null; c = c.getCause()) {
            if (c instanceof RelateException re) {
                return re;
            }
        }
        throw new AssertionError("no RelateException in the cause chain", t);
    }

    private static List<Notification> planWarnings(PlanNode node) {
        List<Notification> out = new ArrayList<>(node.warnings);
        for (PlanNode child : node.children) {
            out.addAll(planWarnings(child));
        }
        return out;
    }
}
