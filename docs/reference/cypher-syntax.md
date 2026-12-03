# Cypher Syntax Reference

Relate implements the [openCypher](https://opencypher.org/) query language (measured by the spec harness against the openCypher TCK — coverage reported per PR, regressions gated, ADR-0482, ADR-0520, ADR-0661) plus a large slice of Neo4j's post-standard Cypher (GQL alignment), verified against an evaluation suite derived from ~200 Neo4j CIP documents. This page documents the openCypher base first, then the Neo4j / GQL extensions.

For the full language semantics behind the extensions, consult the
[Neo4j Cypher Manual](https://neo4j.com/docs/cypher-manual/current/introduction/)
and the [Cypher refcard](https://neo4j.com/docs/cypher-manual/current/cheat-sheet/) --
Relate tracks that surface via the CIP evaluation suite rather than
re-documenting every detail here.

## Identifiers

Unquoted identifiers -- variables, labels, relationship types, property keys,
map keys, aliases and parameter names -- may contain Unicode letters. Under
CYPHER 25 the rule is a BMP-only Unicode 13.0.0 predicate with no exceptions
([ADR-0182](../adr/0182-unicode-identifiers.md)):

- an **identifier start** has `General_Category` in {`Lu`, `Ll`, `Lt`, `Lm`,
  `Lo`, `Nl`, `Pc`} and is not `Pattern_Syntax`;
- an **identifier part** has `General_Category` in the start set plus
  {`Mn`, `Mc`, `Nd`, `Sc`} and is not `Pattern_Syntax`.

ASCII `[A-Za-z_]` / `[A-Za-z0-9_]` is always valid; supplementary-plane
characters (beyond U+FFFF) are never identifier characters; and the tables
are Unicode 13.0.0, not a newer runtime's. Identifiers are compared
code-point-exact: there is no normalization, no case folding and no keyword
lookalike -- `ſKIP` (U+017F) is an ordinary identifier, not the `SKIP`
keyword.

```cypher
CREATE (a:Ärzte {Größe: 'Dr. Müller'})-[:BESCHÄFTIGT]->(b:Praxis {Größe: 'Praxis Ünver'});
MATCH (a:Ärzte)-[:BESCHÄFTIGT]->(b:Praxis)
WHERE a.Größe = $größe
RETURN labels(a) AS labels, b.Größe AS größe;
```

Anything else -- a supplementary-plane character or a name with punctuation --
still goes in backticks: `` `café` ``. A reserved word needs no backticks
where it is read as a symbolic name: aliases after `AS`/`YIELD`, variable
references, binding variables (node, relationship and path patterns,
`FOREACH`, comprehensions, quantifiers, `reduce`, `CALL` import) and map
keys accept any keyword spelling unquoted, kept as written
([ADR-0191](../adr/0191-keywords-as-symbolic-names.md)). It does need them
where an existing meaning wins: the literals `TRUE`, `FALSE`, `NULL`, `INF`,
`INFINITY` and `NAN`; a prefix `NOT`; `DISTINCT`/`ALL` directly after
`RETURN`/`WITH` or inside `fn(`; the `CASE`/`COUNT`/`EXISTS`/`COLLECT`
forms; the inline element predicate (`(WHERE 1 = 1)`); and `IS NOT`
negation (`n IS Not`, ADR-0169). Non-ASCII names are always re-emitted
backtick-quoted by the formatter.

## Reading clauses

### MATCH

Find patterns in the graph:

```cypher
MATCH (n:Label {prop: 'value'})
RETURN n;
```

#### Node patterns

```cypher
(n)                      -- any node
(n:Person)               -- node with label
(n:Person:Employee)      -- multiple labels
(n {name: 'Alice'})      -- with properties
(n:Person {name: 'Alice'}) -- label + properties
```

#### Relationship patterns

```cypher
(a)-[r]->(b)             -- directed right
(a)<-[r]-(b)             -- directed left
(a)-[r]-(b)              -- undirected
(a)-[:KNOWS]->(b)        -- with type
(a)-[:KNOWS|LIKES]->(b)  -- multiple types
(a)-[r:KNOWS {since: 2020}]->(b)  -- with properties
```

#### Variable-length paths

```cypher
(a)-[*1..3]->(b)         -- 1 to 3 hops
(a)-[:KNOWS*2]->(b)      -- exactly 2 hops
(a)-[*..5]->(b)          -- up to 5 hops
```

An explicit upper bound above the traversal-depth admission limit
(500 hops by default) is rejected at admission with
`TraversalDepthExceeded`, a safety limit protecting against a stack
overflow rather than a database limit. Raise it with
`--max-traversal-depth N` (1 through 2000) or
`RELATE_MAX_TRAVERSAL_DEPTH`; an unbounded upper bound (`*`, `*1..`)
is exempt because a classic walk already stops at 32 hops. See
[ADR-0466](https://github.com/relatedb/relate/blob/main/docs/adr/0466-traversal-depth-admission-limit.md)
and [Limitations](../limitations.md#traversal-depth).

#### Named paths

Bind a matched path to a variable:

```cypher
MATCH p = (a:Person)-[:KNOWS]->(b:Person)
RETURN p, nodes(p), relationships(p), length(p);
```

Named paths work with variable-length patterns and path functions like `nodes()`, `relationships()`, and `length()`.

### OPTIONAL MATCH

Like `MATCH`, but returns `null` for unmatched patterns instead of filtering the row:

```cypher
MATCH (p:Person)
OPTIONAL MATCH (p)-[:LIVES_IN]->(c:City)
RETURN p.name, c.name;
```

### WHERE

Filter results:

```cypher
MATCH (p:Person)
WHERE p.age > 25 AND p.city = 'NYC'
RETURN p.name;
```

#### Comparison operators

| Operator | Description |
|----------|-------------|
| `=` | Equal |
| `<>` | Not equal |
| `<` | Less than |
| `>` | Greater than |
| `<=` | Less than or equal |
| `>=` | Greater than or equal |

#### Chronological comparisons (not supported)

Cypher 25's four temporal comparison operators (mirroring Neo4j's own
toggle) are registered but not supported in this build: a statement
using one fails closed with a plain not-supported error before anything
of it plans, and there is no opt-in (ADR-0756). They are recorded here
for the day they return:

| Operator | Meaning |
|----------|---------|
| `IS [NOT] BEFORE` | left instant strictly precedes the right |
| `IS [NOT] AFTER` | left instant strictly follows the right |
| `IS [NOT] SAME INSTANT` | both denote the same UTC instant |
| `IS [NOT] SAME REPRESENTATION` | equal under `=` (local clock plus zone identity) |

```cypher
RETURN datetime('2020-01-01T12:00+01:00') IS SAME INSTANT datetime('2020-01-01T11:00Z');
```

The four words stay ordinary identifiers everywhere else.

#### Boolean operators

`AND`, `OR`, `NOT`, `XOR`

#### String predicates

```cypher
WHERE p.name STARTS WITH 'A'
WHERE p.name ENDS WITH 'son'
WHERE p.name CONTAINS 'lic'
```

#### Null checks

```cypher
WHERE p.age IS NULL
WHERE p.age IS NOT NULL
```

#### List membership

```cypher
WHERE p.age IN [25, 30, 35]
```

### SEARCH

Restrict a `MATCH` to the entities of a vector or full-text index (Neo4j's
`SEARCH` clause, CIP-224 / CIP-225). The query is `FOR <expr>`, the `LIMIT`
is mandatory, and an optional `SCORE AS <var>` exposes the relevance score:

```cypher
-- Vector search (exact top-k): nearest neighbours of a query vector
MATCH (n:Doc)
SEARCH n IN (VECTOR INDEX doc_embed FOR $queryVector LIMIT 10)
SCORE AS relevance
RETURN n.title, relevance;

-- Full-text search: term match over the indexed string properties
MATCH (n:Doc)
SEARCH n IN (FULLTEXT INDEX doc_text FOR 'graph database' LIMIT 10)
SCORE AS relevance
RETURN n.title, relevance;
```

Rules, matching Neo4j:

- the binding variable (the `n` after `SEARCH`) must be declared by the same
  `MATCH` pattern the SEARCH annotates, and the search query cannot reference it
- the index must exist and be of the matching kind (a full-text search over a
  vector index raises `WrongIndexType`); an index created inside the open
  transaction is still populating — searching it raises the transient
  `IndexStillPopulating` rejection until the transaction ends; a
  full-text index created eventually consistent (its
  `fulltext.eventually_consistent` config) raises
  `EventuallyConsistentIndexNotSupported` — the
  `db.index.fulltext.query*` procedures remain the supported surface for
  such an index, and `CALL
  db.index.fulltext.awaitEventuallyConsistentIndexRefresh()` is the
  void no-op that waits for nothing (committed updates apply
  synchronously)
- `WHERE` inside the search serves both index kinds; its predicates name the
  binding variable and may read the index's `WITH [...]`-declared properties
  (a vector source's declared set — a full-text source's inner WHERE reads
  the entity's own properties, whatever they are), test the entity itself
  (`n IN <expr>`, the match filter), or test its id (`id(n) IN <expr>`). A
  right-hand side may be any expression over the incoming row, a correlated
  `COLLECT` subquery included
- `SKIP`/`OFFSET` is **full-text only**; on a vector search it is rejected
- `WITH ANALYZER <expr>` is accepted on full-text searches: a STRING names
  one of the admitted analyzers (`db.index.fulltext.listAvailableAnalyzers`
  lists them) and overrides the query side only; null is no override, so
  the index's own analyzer runs
- the searched `MATCH` pattern may be any pattern the general `MATCH`
  machinery accepts: multi-component, multi-hop, variable-length,
  quantified, selected and multi-variable patterns all carry a SEARCH
  clause (the shape restriction and its preview gate were retired with
  the reference implementation's own graduation, ADR-0678)

The window — `SKIP` and `LIMIT` — pages over the entities the whole
`MATCH` statement keeps: the pattern's own labels and predicates, the
outer `WHERE` (written before or after the SEARCH), and a binding the
earlier clauses already bound all restrict the candidate set before the
window, so the `LIMIT` counts surviving entities rather than raw hits and
a WHERE-passing entity ranked below the raw top-k still enters. A
constraint the index definition already implies (its own labels or types)
restricts nothing, so such patterns keep the unrestricted window. Every
row of a kept entity rides along: the window counts entities, not rows.

#### Hybrid search (COMBINE, not supported)

Two or more index searches can be fused into a single ranking with weighted
reciprocal rank fusion (`COMBINE`). `COMBINE` is not supported in this
build: a statement whose `SEARCH` clause uses a combined source fails
closed with a plain not-supported error before anything of it plans —
the construct is registered but has no opt-in (ADR-0756). The grammar is
recorded here for the day it returns:

```cypher
MATCH (n:Movie)
SEARCH n IN (
  COMBINE (
    VECTOR INDEX plot_embed FOR $queryVector LIMIT 10 WEIGHT 0.7,
    FULLTEXT INDEX plot_text FOR $queryText LIMIT 10 WEIGHT 0.3
  ) USING WRRF WITH CONSTANT 60
  LIMIT 5
) SCORE AS score
RETURN n.title, score;
```

Rules:

- the combined body needs **two or more** weighted sources (fewer is a syntax
  error); a source may itself be a nested `COMBINE`, with its own `WEIGHT`
- each source is a full index specification: `FOR`, optional `WITH ANALYZER` /
  `WHERE` / `SKIP`-`OFFSET`, and a mandatory `LIMIT`, exactly as at the top
  level; every source must index the same entity kind (node/relationship) as
  the `SEARCH` binding variable
- `WEIGHT <expr>` (default 1) and `WITH CONSTANT <expr>` (default 60) must
  evaluate to INTEGER NOT NULL or FLOAT NOT NULL, at least 0 and at most Java's
  `Integer.MAX_VALUE` (2147483647); neither may reference the search binding
  variable
- the fused score is the sum over the sources of `weight / (constant + rank + 1)`
  (0-based rank within each source's own ranked, limited result list); an
  entity missing from a source gets nothing from that source. Results are
  ordered by fused score descending, ties on entity id ascending
  (implementation-dependent tie-break), then the combined `LIMIT`
  keeps the n highest

## Writing clauses

### CREATE

Create nodes and relationships:

```cypher
CREATE (n:Person {name: 'Alice'});
CREATE (a)-[:KNOWS {since: 2020}]->(b);
CREATE (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'});
```

### MERGE

Match or create. Ensures a pattern exists:

```cypher
MERGE (p:Person {name: 'Alice'})
ON CREATE SET p.created = timestamp()
ON MATCH SET p.lastSeen = timestamp();
```

### SET

Update properties and labels:

```cypher
SET n.name = 'Alice'          -- set a property
SET n.age = 31, n.city = 'LA' -- set multiple
SET n:Employee                 -- add a label
SET n = {name: 'Alice'}        -- replace all properties
SET n += {age: 31}             -- merge properties
```

### REMOVE

Remove properties and labels:

```cypher
REMOVE n.age          -- remove property
REMOVE n:Employee     -- remove label
```

### DELETE

Delete nodes and relationships:

```cypher
DELETE n               -- delete a node (must have no relationships)
DETACH DELETE n        -- delete node and all its relationships
```

## Composing clauses

### RETURN

Project results:

```cypher
RETURN n.name, n.age
RETURN n.name AS name
RETURN DISTINCT n.city
RETURN *                 -- all variables
```

#### ORDER BY

```cypher
RETURN n.name ORDER BY n.age DESC
```

#### SKIP and LIMIT

```cypher
RETURN n.name SKIP 5 LIMIT 10
```

`SKIP` and `LIMIT` take a non-negative integer
([ADR-0175](../adr/0175-list-and-string-form-conversions.md)). A float
literal fails at parse time (`SKIP 1.0` → error
`InvalidArgumentType: SKIP requires an integer value`), and any float
value at runtime — `1.0`, NaN and ±Infinity included — fails with
`InvalidArgumentType: SKIP/LIMIT must be an integer`; there is no
truncation:

```cypher
UNWIND [1,2,3] AS x RETURN x SKIP head([1.0, 'x'])
-- error: type error: InvalidArgumentType: SKIP/LIMIT must be an integer
```

#### GROUP BY

Explicit grouping keys (CIP-236): the keys replace the inference from the
non-aggregating items; `GROUP BY ()` aggregates globally and `GROUP BY ALL`
takes every non-aggregating item:

```cypher
RETURN n.city AS city, count(*) AS cnt GROUP BY city
RETURN count(*) AS cnt GROUP BY ()
```

### WITH

Pipe results between query parts:

```cypher
MATCH (p:Person)
WITH p.city AS city, count(*) AS cnt
WHERE cnt > 5
RETURN city, cnt;
```

Supports `DISTINCT`, `GROUP BY` (CIP-236, between the items and the
order/page clauses), `ORDER BY`, `SKIP`, `LIMIT`, `WHERE`.

### UNWIND

Expand a list into rows:

```cypher
UNWIND [1, 2, 3] AS x
RETURN x;
```

#### FOR

The GQL-compliant successor spelling of UNWIND, with the binding variable
*before* the expression (CIP-250):

```cypher
FOR x IN [1, 2, 3]
RETURN x;
```

Rules:

- valid wherever `UNWIND` is valid (after `MATCH`/`WITH`, inside `CALL`
  subqueries and `FOREACH` bodies, before `RETURN`); `UNWIND` is not
  deprecated — the two spellings coexist and produce identical results
- per input row: a list source produces one row per element, `null`
  produces no rows, and a non-list value is coerced to a singleton list
  (one row), exactly as `UNWIND` behaves
- the clause is normalized onto the existing `UNWIND` machinery: the
  query plan shows the same `Unwind` operator, and no new plan operator
  exists
- the binding variable follows the same scoping rules as the `UNWIND`
  alias (any keyword spelling works unquoted, ADR-0191)
- malformed shapes are parse errors: a missing `IN`, a missing binding
  variable, and the UNWIND-shaped `FOR <expr> AS <var>` (the variable must
  precede the expression)
- GQ11 (`WITH ORDINALITY`), GQ24 (`WITH OFFSET`) and GQ23 (binding table
  references) are out of scope, reserved for future CIPs

### UNION / UNION ALL

Combine results from multiple queries:

```cypher
MATCH (p:Person) RETURN p.name
UNION
MATCH (c:Company) RETURN c.name;
```

`UNION` removes duplicates. `UNION ALL` keeps all rows.

### FOREACH

Iterate over a list and apply update clauses:

```cypher
FOREACH (name IN ['Alice', 'Bob', 'Charlie'] |
  CREATE (:Person {name: name})
);
```

### LOAD CSV

Import CSV data:

```cypher
LOAD CSV WITH HEADERS FROM 'file.csv' AS row
CREATE (:Person {name: row.name});

LOAD CSV FROM 'file.csv' AS row
RETURN row;
```

Sources are local files under the directory `--load-csv-dir` allows. With the
CLI's `--load-csv-remote`, an `http://` or `https://` URL also works.

## Schema clauses

### CREATE INDEX

```cypher
CREATE INDEX idx_name FOR (n:Label) ON (n.property);
CREATE INDEX idx_name IF NOT EXISTS FOR (n:Label) ON (n.property);
CREATE VECTOR INDEX idx FOR (n:Label) ON (n.embedding)
  OPTIONS {indexConfig: {`vector.dimensions`: 384, `vector.similarity_function`: 'cosine'}};
CREATE VECTOR INDEX idx FOR (n:Label) ON (n.embedding) WITH [n.category];
CREATE FULLTEXT INDEX idx FOR (n:Label) ON EACH [n.title, n.body];
CREATE POINT INDEX idx FOR (n:Label) ON (n.location);
```

The `indexConfig` keys are dotted (`vector.dimensions`,
`vector.similarity_function`) and must be backticked — a map literal
takes name keys, so an unquoted dotted key (`{vector.dimensions: 384}`)
is a parse error. A relationship vector index targets the relationship
pattern form: `CREATE VECTOR INDEX idx FOR ()-[r:TYPE]-() ON
(r.embedding)`.

`WITH [...]` declares the additional properties a vector search may filter
on (see SEARCH). `CREATE FULLTEXT INDEX` indexes one or more string
properties for full-text search.

### DROP INDEX

```cypher
DROP INDEX idx_name;
DROP INDEX idx_name IF EXISTS;
```

### CREATE CONSTRAINT

```cypher
CREATE CONSTRAINT name FOR (n:Label) REQUIRE n.prop IS UNIQUE;
CREATE CONSTRAINT name FOR (n:Label) REQUIRE n.prop IS NOT NULL;
CREATE CONSTRAINT name FOR (n:Label) REQUIRE (n.a, n.b) IS NODE KEY;
```

### DROP CONSTRAINT

```cypher
DROP CONSTRAINT name;
DROP CONSTRAINT name IF EXISTS;
```

## Query prefixes

### EXPLAIN

Show the query execution plan without running the query. Nothing is
executed — writes, procedures, and `LOAD CSV` are only planned. The result
is a single `plan` column with one row per plan line (the clause pipeline;
`UNION` parts and `NEXT` stages are labelled):

```cypher
EXPLAIN MATCH (p:Person)-[:KNOWS]->(f) RETURN p.name, f.name;
```

```text
+---------------------------------------------------------------+
| plan                                                          |
+---------------------------------------------------------------+
| "Query: MATCH (p:Person)-[:KNOWS]->(f) RETURN p.name, f.name" |
| "Plan:"                                                       |
| "1. MATCH (1 patterns)"                                       |
| "2. RETURN (2 items)"                                         |
+---------------------------------------------------------------+
```

### PROFILE

Execute the query and show profiling statistics (execution time, rows returned, etc.).
The result is the query's own rows plus four profiling columns:
`_profile_plan` (the plan rendered on one line), `_profile_time`
(wall-clock execution time), `_profile_rows` (rows returned), and
`_profile_mutations` (a summary of graph changes, `none` for a read):

```cypher
PROFILE MATCH (p:Person) RETURN p.name;
```

With two `Person` nodes present (`Alice`, `Bob`):

```text
+---------+-----------------------------------------------------------------------------------------------+---------------+---------------+--------------------+
| p.name  | _profile_plan                                                                                 | _profile_time | _profile_rows | _profile_mutations |
+---------+-----------------------------------------------------------------------------------------------+---------------+---------------+--------------------+
| "Alice" | "Query: MATCH (p:Person) RETURN p.name | Plan: | 1. MATCH (1 patterns) | 2. RETURN (1 items)" | "0.146ms"     | 2             | "none"             |
| "Bob"   | "Query: MATCH (p:Person) RETURN p.name | Plan: | 1. MATCH (1 patterns) | 2. RETURN (1 items)" | "0.146ms"     | 2             | "none"             |
+---------+-----------------------------------------------------------------------------------------------+---------------+---------------+--------------------+
```

When the query returns no rows (for example a write-only statement such as
`PROFILE CREATE (:Person {name: 'Alice'})`), the result still carries one
row with the four profiling columns — `_profile_mutations` then reports
what the statement changed (e.g. `created 1 node(s), set 1 properties,
added 1 labels`).

## Expressions

### Literals

| Type | Examples |
|------|----------|
| Integer | `42`, `-7`, `0` |
| Float | `3.14`, `-0.5` |
| String | `'hello'`, `"world"` |
| Boolean | `true`, `false` |
| Null | `null` |
| List | `[1, 2, 3]` |
| Map | `{name: 'Alice', age: 30}` |

Interpolated string literals (CIP-261) embed `{expressions}` inline;
`\{`/`\}` escape literal braces, and a null embed makes the whole string
null:

```cypher
RETURN s'Hello {name}!';          -- with name = 'World': 'Hello World!'
```

### Arithmetic

`+`, `-`, `*`, `/`, `%`

The `+` operator also concatenates strings and lists.

Integer `+`, `-`, `*` and unary minus raise `integer out of range` on
overflow, as do `/ 0` and `% 0`. Two cases at the INTEGER limits follow
Neo4j's plain Java operators instead and do **not** raise
([ADR-0175](../adr/0175-list-and-string-form-conversions.md)):
`(-9223372036854775807 - 1) / -1` wraps to `-9223372036854775808` and
`(-9223372036854775807 - 1) % -1` is `0` — a deliberate replication of a
Neo4j quirk (a silent, mathematically wrong wrap) for cross-engine
portability. Float division and modulo keep IEEE semantics (`1.0 / 0` →
Infinity, `1.0 % 0.0` → NaN).

### CASE expressions

```cypher
-- Simple form
CASE n.type
  WHEN 'A' THEN 'Alpha'
  WHEN 'B' THEN 'Beta'
  ELSE 'Unknown'
END

-- Generic form
CASE
  WHEN n.age < 18 THEN 'minor'
  WHEN n.age >= 65 THEN 'senior'
  ELSE 'adult'
END
```

### CALL subqueries

Execute a subquery for each input row:

```cypher
MATCH (p:Person)
CALL {
  WITH p
  MATCH (p)-[:KNOWS]->(friend)
  RETURN count(friend) AS friendCount
}
RETURN p.name, friendCount;
```

### CALL procedures

Call built-in procedures:

```cypher
CALL db.index.vector.queryNodes('embedding_idx', 10, $queryVector)
YIELD node, score
RETURN node.title, score;
```

`db.index.fulltext.queryNodes(indexName, query [, options])` and
`db.index.fulltext.queryRelationships(indexName, query [, options])` query
a FULLTEXT index, yielding `(node, score)` or `(relationship, score)`
respectively.
`queryNodes` matches the labels of a node index, `queryRelationships` the
types of a relationship index; both take the index name and the query
string in the Lucene-style query syntax below. The optional third
argument is the options map: `{skip: N, limit: M}` pages the ranked hits
(the whole ranking without it), `{}` is the whole ranking, and
`analyzer` names the query-side analyzer exactly as
`SEARCH ... WITH ANALYZER` does (an unknown name is rejected with the
analyzer reader's own error; null is no override). Any other key is
rejected with an argument error. The `SEARCH` clause
(see SEARCH) is the current-search replacement and takes the same syntax.

Fulltext query syntax (shared by `SEARCH ... FULLTEXT INDEX` and the
procedures):

| Form | Meaning |
| --- | --- |
| `a b` / `a OR b` | either term (implicit OR) |
| `a AND b`, `NOT a` | both terms / exclusion (uppercase operators only) |
| `property:term` | restrict the term to one indexed property |
| `term~`, `term~N` | fuzzy: every indexed term within N edits (N = 0, 1 or 2; bare `~` is 2; larger integers clamp to 2; `~x` with 0 <= x < 1 is a minimum similarity, `floor((1-x) * length)` edits; `~1.5` is an error). Insert, delete, substitute and an adjacent transposition each cost one edit. Up to 50 terms per field, closest then most frequent; a closer match scores higher |
| `term*`, `te?m`, `*term` | wildcard: `*` is any run of characters (including none), `?` exactly one; a leading wildcard is allowed. The term is lowercased (and ASCII-folded under a folding analyzer), never stemmed, and matches whole indexed terms; `?` counts one character of the folded token (`stra?e` does not match `strasse`). A matching field scores a constant 1.0 (times any boost) however many terms match; there is no expansion cap. `*` (also `field:*`, `*:*`) matches every entity with a token in the field; a `~N` suffix on a wildcard is ignored. `\*` and `\?` are literal characters, and inside quotes `*` and `?` are plain text |
| `term^B` | multiply the clause's score by B (a non-negative number); matching is unchanged |
| `field:term~N^B` | the forms combine |

A FULLTEXT index's configured `fulltext.analyzer` analyzes its stored tokens
and — without `WITH ANALYZER` — its query terms: `standard-folding` folds Latin
diacritics and ligatures (`é` to `e`, `ß` to `ss`, `æ` to `ae`) in both, so
`eifrem` finds `Eifrém` (Greek and Cyrillic are not folded), and `english`
drops English stop words and Porter-stems both, so `refunds` finds `refund`
and `charge` finds `charged` while `the` matches nothing; `cjk` emits
overlapping bigrams over Han, Hiragana and Katakana runs, so `中文` finds
`中文搜索引擎` (a one-character run yields no bigram and is not searchable
under `cjk`); every other
admitted name keeps the plain tokenizer (no stemming, no stop-word filtering —
the default analyzer is `standard-no-stop-words`). The tokenizer itself
splits the scripts written without spaces between words the way UAX #29
has it — one term per Han ideograph and per Hiragana character, a whole
Katakana run as one term — so `搜索` finds `中文搜索引擎` under the default
analyzer too (ADR-0672). Wildcard terms are folded too on a folding index, so `Müll*`,
`mull*` and `MÜLL*` all find `Müller` (a deliberate deviation from Neo4j, which
leaves wildcards unfolded; ADR-0583); wildcard and fuzzy terms are never
stemmed. Fuzzy terms are lowercased only, as in
Neo4j: `eifrém~0` misses on a folding index. `WITH ANALYZER` changes the query
side only; `WITH ANALYZER null` is no override.

A malformed suffix (`term^x`, `term^`, `term^-1`, `term~1.5`, a suffix with no term) is a
syntax error rather than a stray term. So is every Lucene construct this
query syntax does not implement — grouping parentheses and field groups
(`(a OR b) AND c`, `body:(a OR b)`), ranges (`[a TO b]`, `{a TO b}`),
regular expressions (`/re/`, also after a field prefix), the
`+`/`-`/`!` clause modifiers (also after a field prefix), a literal term the
analyzer reads as more than one term (a quoted phrase, an escaped space, a
quoted `a.b`), an operator with no term
on both sides
(`a AND`, `AND a`, `a OR OR b`), and an empty query. Quotes make one term
literal (`"tok1*"` is the term `tok1`, also after a field prefix as in
`title:"alpha"`), so a quoted operator or modifier (`"AND"`, `"+alpha"`,
`"/re/"`) is that text and nothing more; quotes add no adjacency
constraint.
Fuzzy and boost
behaviour follows Lucene's classic query parser and is calibrated against
Neo4j 2026.09-enterprise (ADR-0578, ADR-0583, ADR-0672).

```cypher
CREATE FULLTEXT INDEX relNotes FOR ()-[r:RELATED_TO]-() ON EACH [r.note];
CALL db.index.fulltext.queryRelationships('relNotes', 'lamp')
YIELD relationship, score
RETURN relationship.note, score;
```

The `db.ontology.*` procedures (ADR-0121, ADR-0226, ADR-0227, ADR-0364)
manage the store's single ontology document, their contracts revised
(ADR-0667 — see the
[ontology procedures reference](ontology-procedures.md)). They
require `RELATE_PREVIEW=ontology` (ADR-0378; ADR-0371's opt-in): with it
off, every call fails with `SemanticError: preview feature 'ontology' is not
enabled: set RELATE_PREVIEW=ontology` and `SHOW PROCEDURES` omits them;
the stored document and the store's open/replay path are unaffected. The
same opt-in gates the `system_ontologies` namespace's visibility
(ADR-0593 — see below). The procedures
act on the session or `USE`-target database, which must be `neo4j`:

```cypher
CALL db.ontology.set($ontology);        -- validate + store a JSON or YAML document (a null or empty argument clears)
CALL db.ontology.get() YIELD ontology;  -- the stored document, 'yaml' by default, 'json' on request, null when unset
CALL db.ontology.apply() YIELD ontology, constraintsCreated, constraintsDropped, skipped;
                                        -- set the current graph type from the stored ontology and report the delta
CALL db.ontology.drop();                -- remove the stored ontology (succeeds when unset)
```

`set` accepts the published Ontology Graph Spec 1.1.0 document shape
(ADR-0364, raised by ADR-0487): `version` is a string, property existence
is `must_exist`, and `constraints` is an id-keyed map with `type: EXISTS |
KEY | UNIQUE | PROPERTY_TYPE`. A pre-bump document (including the 1.0.0
main dialect) fails at `set`; there is no dual gate or migration.
The `system_ontologies` namespace is visible only under the same
`RELATE_PREVIEW=ontology` opt-in (ADR-0593): without it the namespace is
invisible — `SHOW DATABASES` lists the two CE rows, and `USE
system_ontologies …` (the `rl-onto` element-id route included), session
connect and `ALTER DATABASE system_ontologies` all fail with the site's
ordinary unknown-database rejection (42N00 `Graph not found:
system_ontologies` for `USE` and connect), never the authored preview
error. With the opt-in the namespace is visible but not queryable
(ADR-0229): every statement routed to it — `USE
system_ontologies MATCH (n) RETURN n` included, `EXPLAIN`-wrapped included —
fails with 42N17 `This database is not queryable. Use the db.ontology.*
procedures on the user database 'neo4j' instead.`; only the ADR-0116 §2
database-administration commands still run from there, and the stored
document is reachable only through the procedures. See the
[ontology procedures reference](ontology-procedures.md) for the preview
and namespace gates, the accepted document shape, the storage behavior
and runnable examples.

`db.schema.nodeTypeProperties()` infers the property schema of the stored node
categories by scanning the data (ADR-0112). `nodeType` is the full sorted label
set (`:A:B`), `propertyTypes` are `valueType()` names, and `mandatory` is true
when the key is present on every node of the category. A category with no
properties yields one row with `propertyName: null` and `propertyTypes: []`.
Syntax: `CALL db.schema.nodeTypeProperties() YIELD ... RETURN ...`.

| Name | Type |
|------|------|
| `nodeType` | `STRING` |
| `nodeLabels` | `LIST<STRING>` |
| `propertyName` | `STRING` |
| `propertyTypes` | `LIST<STRING>` |
| `mandatory` | `BOOLEAN` |

```cypher
CREATE (:Person {name: 'Alice', age: 30});
CALL db.schema.nodeTypeProperties()
YIELD nodeType, nodeLabels, propertyName, propertyTypes, mandatory
RETURN nodeType, propertyName, propertyTypes, mandatory;
```

`db.schema.relTypeProperties()` is the same inference for stored relationship
categories. `relType` is the single type rendered as `[:TYPE]`, and the
property-less row rule is the same.

| Name | Type |
|------|------|
| `relType` | `STRING` |
| `propertyName` | `STRING` |
| `propertyTypes` | `LIST<STRING>` |
| `mandatory` | `BOOLEAN` |

```cypher
CREATE (:Person {name: 'Alice'})-[:KNOWS {since: 2020}]->(:Person {name: 'Bob'});
CALL db.schema.relTypeProperties()
YIELD relType, propertyName, propertyTypes, mandatory
RETURN relType, propertyName, propertyTypes, mandatory;
```

`db.schema.visualization()` renders the inferred schema as a graph (LABS-150):
one row whose `nodes` list holds one virtual node per stored label (Neo4j's
`{name, indexes, constraints}` property shape) and whose `relationships` list
holds one virtual relationship per distinct `(startLabel, relType, endLabel)`
triple, with multi-label endpoints expanded over every label combination.
Each virtual node's `indexes` is a sorted list of property names, one per
non-constraint-backing catalog index on that label (a uniqueness or key
constraint's backing index is excluded: Neo4j lists it only as `ownedIndex`
on the constraint string, a field relate omits), and its `constraints`
is a name-sorted list of
`Constraint( name='<name>', type='<TYPE>', schema=(:<Label> {<props>}) )`
strings, one per node constraint on that label, with `<TYPE>` in Neo4j's
space style (`'NODE PROPERTY UNIQUENESS'`, `'NODE KEY'`,
`'NODE PROPERTY EXISTENCE'`, `'NODE PROPERTY TYPE'`,
`'NODE LABEL EXISTENCE'`). Relate has no schema-rule ids, so the strings
carry no `id`/`ownedIndex` fields, and relationship constraints appear on no
virtual node. Virtual entities carry negative ids and resolve through
`startNode()`/`endNode()`; each virtual relationship carries one property,
`name`, a `STRING` equal to its relationship type (Neo4j's shape; ADR-0187),
and the empty graph yields zero rows.

| Name | Type |
|------|------|
| `nodes` | `LIST<NODE>` |
| `relationships` | `LIST<RELATIONSHIP>` |

The optional `options` argument is a `BOOLEAN` (Cypher 25): the omitted
argument and `true` (and the legacy options `MAP`, whose contents are
ignored) report the synthesized ("ghost") relationship combinations of a
type; `false` reports only the label combinations that exist in the data;
`null` selects nothing (zero rows); any other type is an
`InvalidArgumentType` error.

```cypher
CREATE (:Person {name: 'Alice'})-[:KNOWS {since: 2020}]->(:Person {name: 'Bob'});
CALL db.schema.visualization()
YIELD nodes, relationships
RETURN nodes, relationships;
```

```cypher
-- only relationships that exist in the data
CALL db.schema.visualization(false)
YIELD relationships
RETURN size(relationships) AS relationshipCount;
```

These procedures report no counts; use plain Cypher
(`MATCH (n:Label) RETURN count(n)`) for aggregates.

`db.stats.retrieve('GRAPH COUNTS')` (ADR-0497, ADR-0696) returns one row of
`section` (the argument echoed back) and `data`, a map with three lists:
`constraints` and `indexes` (one entry per named constraint or index, the
rows `SHOW CONSTRAINTS` and `SHOW INDEXES` render) and `keyStatistics`, the
per-key value statistics the engine has built. Any other section name is an
`InvalidArgumentValue` error, and a `null` section is rejected the same way.

`keyStatistics` lists one entry per `(label, property)` whose statistics are
**currently built**, ordered by label then property. The engine builds a
label's statistics lazily, on the first planning consult of one of its keys
(one scan of the label covers all of its keys), and serves the build after a
later statement completes; a write burst past a threshold ages them out. So
a label nothing has consulted is absent, and **reading the counts never
builds or requests a build**: the list is the built set as of the statement.
Only value types worth an estimate are measured: integers, booleans, floats
(not NaN), temporal values, points, node and relationship references and
strings up to 64 bytes; a key whose values are mostly long strings, lists or
vectors has no entry. Each entry is a map:

| Key | Type | Meaning |
|-----|------|---------|
| `label`, `property` | `STRING` | the decoded names |
| `provenance` | `STRING` | `sketched` (an estimate); `upperBound` and `exact` are reserved for answers read off an index or a built equality pair |
| `count` | `INTEGER` | values measured |
| `declined` | `INTEGER` | values of the key the type gate skipped |
| `distinct` | `INTEGER` | estimated number of distinct values (a sketch, about 3% error), never above `count` |
| `min`, `max` | value or `null` | smallest and largest value, for a key whose values are numbers, booleans or one temporal kind; `null` otherwise (strings, mixed kinds) |
| `sum`, `mean` | `INTEGER`/`FLOAT` or `null` | for numeric keys; `null` for other keys, and `mean` is `null` when the sum is not finite |
| `heavy` | `LIST<MAP>` | the values clearly frequent (roughly above a tenth of the rows), each `{value, count}`; the `count` is an upper bound, and a key with no dominant value lists none |

```cypher
CREATE (:City {country: 'DE', pop: 3600000}), (:City {country: 'DE', pop: 1800000});
-- statistics are built after a planning consult, so the first statements
-- over a label list nothing; then:
CALL db.stats.retrieve('GRAPH COUNTS')
YIELD data
RETURN data.keyStatistics AS keyStatistics;
```

The statistics are best effort (a bounded budget keeps the structured keys
first when a graph has very many) and are recomputed, not persisted: they
are empty after a restart until a consult asks again. The procedure is the
same row of `SHOW PROCEDURES`; only its payload grew. These behaviours are
pinned by the executor tests in `graph_counts/key_statistics_tests.rs` and the
`Connection` tests in `tests/key_statistics_counts.rs`.

### EXISTS subquery

Test if a pattern exists as a boolean expression:

```cypher
MATCH (p:Person)
WHERE EXISTS {
  MATCH (p)-[:KNOWS]->(:Person {name: 'Alice'})
}
RETURN p.name;
```

### List comprehensions

Filter and transform lists:

```cypher
RETURN [x IN range(1, 10) WHERE x % 2 = 0 | x * x] AS squares;
-- Returns [4, 16, 36, 64, 100]
```

### Map comprehensions and map addition

Map comprehensions (CIP-272) project a list or map into a map --
`{item IN list | keyExpr : valueExpr}` and `{k : v IN map | keyExpr : valueExpr}`:

```cypher
RETURN {i IN [1, 2] | 'k' + toString(i): i};   -- {k1: 1, k2: 2}
RETURN {k : v IN {a: 1, b: 2} | k: v * 10};    -- {a: 10, b: 20}
```

The `+` operator on maps (CIP-273) merges them with last-write-wins on
duplicate keys: `RETURN {a: 1} + {a: 2, b: 3}` → `{a: 2, b: 3}`.

### reduce

Reduce a list to a single value:

```cypher
RETURN reduce(total = 0, x IN [1, 2, 3, 4] | total + x) AS sum;
-- Returns 10
```

### shortestPath / allShortestPaths

Find shortest paths between nodes:

```cypher
MATCH (a:Person {name: 'Alice'}), (b:Person {name: 'Dave'})
RETURN shortestPath((a)-[*..10]->(b)) AS path;

MATCH (a:Person {name: 'Alice'}), (b:Person {name: 'Dave'})
RETURN allShortestPaths((a)-[*..10]->(b)) AS paths;
```

As a `MATCH` pattern, `shortestPath` returns one row for each connected
(start, end) pair and `allShortestPaths` one row per shortest path; a
pair with no path gives no row. In the expression form above, each
input row gets one value (`null` when unreachable). A classic (non-shortest)
`MATCH` walk caps an unbounded `[*]` at 32 hops; the
`MATCH p = shortestPath(...)` route explores without a hop cap (bounded by
the relationship count). The expression form stops at 32 hops.

```cypher
MATCH (a:Person {name: 'Alice'}), (b:Person {name: 'Dave'})
MATCH p = shortestPath((a)-[:KNOWS*]-(b))
RETURN p, length(p) AS hops;
```

`shortestPath()` and `allShortestPaths()` reject a start and end node that
resolve to the same node (`ShortestPathCommonEndNodes`, 51N23) unless the
lower bound is 0, where the zero-length path answers the pair. A `WHERE`
conjunct that reads only the two endpoints is applied to that pair first,
as Neo4j does, so an open end can exclude its own start: the one-pass
all-pairs form below runs one search per `Person` and skips the pairs
`n <> p` drops. A pair no endpoint conjunct drops (no `WHERE`, a predicate
that reads the path, an `OR` the pair satisfies) still raises.

```cypher
MATCH path = shortestPath((p:Person)-[*1..3]-(n))
WHERE n <> p
RETURN count(*) AS pairs, sum(length(path)) AS hops;
```

### Parameters

Use `$name` to reference query parameters:

```cypher
MATCH (p:Person {name: $name}) RETURN p.age;
```

## Neo4j / GQL extensions

The following are implemented beyond standard openCypher, matching Neo4j's Cypher 25 / GQL-aligned behavior. Where Relate is an embedded single-process engine, some server-oriented commands are adapted (see notes).

### Label expressions

Labels and relationship types accept GQL boolean expressions — `&` (and), `|` (or), `!` (not), `%` (wildcard), and parentheses. The `IS` keyword is an alternative to the leading colon.

```cypher
MATCH (n:Person&Employee)         RETURN n;   -- has both labels
MATCH (n:Admin|Moderator)         RETURN n;   -- either label
MATCH (n:Person&!Bot)             RETURN n;   -- Person but not Bot
MATCH (n IS Person)               RETURN n;   -- IS form
RETURN labelExpression;
MATCH ()-[r:FOLLOWS|BLOCKS]->()   RETURN r;   -- relationship type expression
```

The `LABELED` predicate tests labels in expression position:

```cypher
MATCH (n) WHERE n IS LABELED Person&Employee RETURN n;
```

Keywords also work unquoted as label and relationship-type names, as in Neo4j (ADR-0169): in patterns, label expressions, `IS`, `n:Label` predicates, and `SET`/`REMOVE`. `:Order` and `` :`Order` `` name the same label. A keyword directly after `:`, `IS`, `|`, `&` or `!` is always read as a label or type name, even when it starts the next line (`WHERE n:` followed by `OPTIONAL MATCH …` makes `OPTIONAL` the label), so when label text is spliced into a query, pass it through [dynamic labels](#dynamic-labels-types-and-properties) `$(...)` instead.

```cypher
CREATE (:Order {id: 1})-[:ORDER]->(:Product {name: 'Chai'});
MATCH (o:Order)-[:ORDER]->(x) RETURN o.id, x.name;
MATCH (n) WHERE n IS Order SET n:Where RETURN labels(n);
MATCH (n:Product|Order) RETURN count(n);
```

Beyond labels and types, keywords are accepted unquoted as symbolic names
in four position groups, as in Neo4j
([ADR-0191](../adr/0191-keywords-as-symbolic-names.md)): aliases after
`AS`/`YIELD`, variable references, binding variables (node, relationship and
path patterns, `FOREACH`, comprehensions, quantifiers, `reduce`, and the
`CALL` import list) and map keys (map literals, map projections and pattern
property maps), each kept exactly as written. Where an existing meaning wins
the keyword still needs backticks: the literals `TRUE`, `FALSE`, `NULL`,
`INF`, `INFINITY` and `NAN`; a prefix `NOT`; `DISTINCT`/`ALL` directly after
`RETURN`/`WITH` or inside `fn(`; the `CASE`/`COUNT`/`EXISTS`/`COLLECT`
forms; and the inline element predicate (`(WHERE 1 = 1)`). A label named
`Not` in a `WHERE n IS` predicate also needs backticks, because `IS NOT` is
a negation (ADR-0169):

```cypher
MATCH (order:Order) RETURN order.id;
RETURN {order: 1} AS m;
WITH 1 AS a RETURN a AS as;
MATCH (n) WHERE n IS `Not` RETURN n;
```

### Inline pattern predicates

A `WHERE` may appear inside a node or relationship pattern:

```cypher
MATCH (n:Person WHERE n.age > 30)-[r:KNOWS WHERE r.since < 2020]->(m)
RETURN n, m;
```

### Quantified path patterns (QPP)

Repeat a parenthesized path pattern with a quantifier (`{n,m}`, `{n,}`, `*`, `+`), binding group variables:

```cypher
MATCH (start:Stop)((a)-[:NEXT]->(b)){1,5}(end:Stop)
RETURN end.name;
```

### Path modes and selectors

```cypher
MATCH p = TRAIL (a)-[:R]->*(b) RETURN p;          -- path mode: TRAIL / ACYCLIC / WALK
MATCH p = ANY SHORTEST (a)-[:R]->+(b) RETURN p;   -- selector: ANY / ALL / SHORTEST k
MATCH p = SHORTEST 3 (a)-[:R]->+(b) RETURN p;
```

Where a `WHERE` that reads the path applies depends on the spelling, as in
Neo4j. For a keyword selector (`SHORTEST k`, `ANY SHORTEST`, `ALL SHORTEST`,
`SHORTEST k GROUPS`) a `MATCH`-clause `WHERE` over the path filters the
selected paths afterwards: `MATCH p = SHORTEST 1 (a)-[*]-(b) WHERE length(p) >= 2`
returns no row for a pair whose shortest path is one hop. The function
spellings (`shortestPath()`, `allShortestPaths()`) and an inline `WHERE`
inside the pattern restrict the search itself and return the shortest path
that satisfies the predicate.

### Dynamic labels, types, and properties

Use `$(expr)` (or `$all(expr)`) where a static label/type goes, and `n[keyExpr]` for a dynamic property key. The expression must evaluate to a string or list of strings.

```cypher
CREATE (n:$(['Person','Admin']))            -- dynamic labels from a list
MATCH (n:$($labelParam))          RETURN n; -- from a parameter
CREATE ()-[r:$('KNOWS')]->()                -- dynamic relationship type
SET n:$(labelVar), n[$keyVar] = 42          -- dynamic label + property key
MATCH (n) RETURN n[$key] AS value;
```

### Type predicates and value types

```cypher
RETURN 5 IS :: INTEGER AS a;             -- true
RETURN 'x' IS NOT :: INTEGER AS b;       -- true
RETURN valueType([1, 2.0]) AS t;         -- "LIST<INTEGER NOT NULL | FLOAT NOT NULL> NOT NULL"
```

Property **type** constraints:

```cypher
CREATE CONSTRAINT FOR (n:Person) REQUIRE n.age IS :: INTEGER;
```

### New clauses

```cypher
-- LET: bind variables without a full WITH
MATCH (n:Person) LET adult = n.age >= 18 RETURN n.name, adult;

-- FILTER: filter rows (WHERE as a standalone clause)
UNWIND [1,2,3,4] AS x FILTER x % 2 = 0 RETURN x;

-- NEXT: chain statements linearly
MATCH (n:Person) RETURN n.name AS name NEXT RETURN upper(name) AS shout;

-- Conditional clause
MATCH (n:Person) WHEN n.age >= 18 THEN RETURN 'adult' ELSE RETURN 'minor';

-- FINISH: run for side effects, return nothing
MATCH (n:Temp) DELETE n FINISH;

-- INSERT (GQL alias for CREATE)
INSERT (:Person {name: 'Alice'});

-- UNION DISTINCT (explicit), RETURN ALL, NODETACH DELETE
MATCH (n) RETURN n.name UNION DISTINCT MATCH (m) RETURN m.name;
MATCH (n) NODETACH DELETE n;
```

### Subquery expressions

```cypher
RETURN COUNT { (n:Person)-[:KNOWS]->() } AS knownCount;
RETURN COLLECT { MATCH (n:Person) RETURN n.name } AS names;
MATCH (n) WHERE EXISTS { (n)-[:OWNS]->(:Car) } RETURN n;
```

### CALL scope clause & CALL IN TRANSACTIONS

```cypher
-- Variable-scope CALL: import outer variables explicitly
MATCH (n:Person) CALL (n) { RETURN n.age * 2 AS doubled } RETURN doubled;

-- Batched transactions with status and error handling
UNWIND range(1, 1000) AS i
CALL (i) { CREATE (:Row {v: i}) } IN TRANSACTIONS OF 100 ROWS
  REPORT STATUS AS s
  ON ERROR CONTINUE
RETURN s.committed;

-- The legacy importing-WITH form (no scope-clause parens) batches too —
-- the standard bulk-delete idiom:
MATCH (n) CALL { WITH n DETACH DELETE n } IN TRANSACTIONS OF 100 ROWS;

-- A concluding CALL { } IN TRANSACTIONS whose body ends in RETURN
-- returns the body's rows:
CALL { MATCH (n:Row) RETURN n } IN TRANSACTIONS;
```

`ON ERROR RETRY`, `IN n CONCURRENT TRANSACTIONS` (adapted to sequential batching in the embedded engine), and per-batch rollback are supported. Each batch commits independently (ADR-0210): a committed batch stays committed and durable even when a later batch fails under `ON ERROR FAIL`, and live memory during the statement is bounded by the batch size rather than the total write volume. This independent-commit behavior applies to auto-commit statements; inside an explicit transaction the batches accumulate in the statement's overlay and commit with the enclosing transaction (ADR-0210 Consequences).

Within a batch, each execution of the body observes the writes of the earlier executions of the same batch — and nothing of the later ones — matching Neo4j's nested loop at every batch size (ADR-0748). A body whose graph reads and writes sit in different clauses — in either order — runs one execution per row; reads and writes inside one same clause are coincident when the read is the clause's own pattern matching (a lone `MERGE` upsert keeps the batch pass), while a graph-reading expression inside a write clause (a pattern comprehension, an `EXISTS`/`COUNT`/`COLLECT` subquery) is never coincident — the batch evaluates the clause's expressions for every row before its writes land — so it runs per row. A body carrying a procedure call runs per row. `EXPLAIN` names which path a body takes on the `CallSubquery` operator (`batch pass` / `per-row`).

### Clause annotations (`@name(params)`, not supported)

A clause may be preceded by one or more annotations (ADR-0454): parsed
and checked, then discarded — no runtime effect, the query answers
exactly as it does without it. Annotations are not supported in this
build: `@` is the ordinary `unexpected character: @` syntax error, and
there is no opt-in (ADR-0756). The form is recorded here for the day it
returns.

```cypher
@profile() MATCH (n) RETURN n
@owner(name: "search", tier: 2) MATCH (n:Person) RETURN n.name
```

Parameters are literals only: a boolean, string, integer or float (a numeric
literal may carry a sign), or a list of those, or a map of those and lists of
those — no nested maps, `null`, expressions, variables or query parameters.
One parameter may be positional or named; two or more must all be named, and
names are unique within one annotation. Annotations go before a clause, never
inside a clause or a pattern; one followed by `ORDER BY`, `SKIP`, `OFFSET`,
`LIMIT` or `UNION` is rejected rather than splitting a clause from its tail.

### Local callables (DEFINE, preview)

`DEFINE PROCEDURE` / `DEFINE FUNCTION` name a query-local callable and
call it from the same query (Neo4j's CIP-231, behind the
`RELATE_PREVIEW=local-callables` preview gate, ADR-0371 / ADR-0382).
A definition block heads any statement block — the top level, or a braced
body (`CALL { … }`, a conditional arm, a `COLLECT { … }` subquery, a NEXT
stage). A procedure that returns no columns may declare `:: VOID` (the same as
omitting the output list):

```cypher
DEFINE FUNCTION isEven(num, radix = 2) =
  CASE WHEN num % radix = 0 THEN true ELSE false END
DEFINE PROCEDURE createPersonNode(name :: STRING) :: (person :: NODE) {
  CREATE (p:Person {name: name})
  RETURN p AS person
}
UNWIND ['Alice', 'Barb'] AS memberName
CALL createPersonNode(memberName) YIELD person AS node
RETURN isEven(2), node.name;
```

Rules (CIP-231):

- definitions are visible from their own position onward, only inside the
  statement block that contains them (and blocks nested within it); a
  definition never escapes its braces. Procedure and function names are
  independent namespaces; each must be unique across the whole query
- no calls before the definition, no recursive calls, and no calls of a
  callable whose body contains the call site (a parent definition)
- arguments are call-by-value: each is evaluated exactly once per outer
  row, before the body runs; default values are evaluated once per
  invocation. A function with a query body is an implicit scalar subquery:
  the body must have a single return item and either `LIMIT 1` or a total
  aggregation; zero rows yield `null`
- parameter/output/return types are parsed and validated (no `NOT NULL`
  anywhere in a signature type; a literal default must match its parameter
  type) but not enforced at runtime (this engine has no static expression
  type checker)
- no `USE` inside a callable body; no `CALL { … } IN TRANSACTIONS`
  anywhere in a query that also has a `DEFINE`; no local function in
  `SKIP`/`LIMIT` (already constants-only); no `DISTINCT` with a local
  function; a local callable shadows a built-in of the same name for the
  whole query
- every return item of a procedure body's emitting `RETURN` must be aliased;
  `YIELD` maps the body's columns (a `FINISH` body needs none). `YIELD …
  WHERE` on a local procedure call is not supported yet (an authored error)

### Vector type

```cypher
RETURN vector([1.0, 2.0, 3.0], 3, FLOAT32) AS v;
RETURN valueType(vector([1.0, 2.0], 2, FLOAT32));   -- "VECTOR<FLOAT32 NOT NULL>(2) NOT NULL"
RETURN vector.similarity.cosine([1.0,0.0], [0.9,0.1]) AS sim;
CREATE VECTOR INDEX embIdx FOR (n:Doc) ON n.embedding OPTIONS { indexConfig: {} };
CALL db.index.vector.queryNodes('embIdx', 5, $query) YIELD node, score RETURN node, score;
```

### UUID type

A first-class 128-bit UUID value (CIP-246) with `uuid()` (random,
v7-shaped), `uuid('...')` (strict RFC-4122 parse), and
`uuid(mostSigBits, leastSigBits)` constructors plus the
`uuid.mostSignificantBits`/`uuid.leastSignificantBits` accessors; usable in
`IS :: UUID` predicates, `valueType()` (`UUID NOT NULL`), `toString`, and
string interpolation. See [UUID functions](./functions.md#uuid-functions).

### Graph types

Declare and inspect a schema (graph type):

```cypher
CREATE GRAPH TYPE socialGT {
  (p:Person => {name :: STRING NOT NULL, age :: INTEGER}),
  (p)-[:KNOWS => {since :: INTEGER}]->(p)
};

ALTER CURRENT GRAPH TYPE SET { (:City => {name :: STRING NOT NULL}) };
SHOW CURRENT GRAPH TYPE YIELD specification RETURN specification;
```

Property declarations also accept the GQL `IS [::]` spelling instead of
`::` (ADR-0211). The `=>` (or `IMPLIES`) marker after the label stays
mandatory before a property block — without it the label is not an
explicitly denoted identifying label and the statement is a compile-time
syntax error (Neo4j behaves the same way):

```cypher
CREATE GRAPH TYPE SOGraph AS {
  (t:Tag => {name IS STRING}),
  (q:Question => {title IS STRING}),
  (q)-[:TAGGED]->(t)
};
```

`CREATE GRAPH TYPE` only registers a named type; the database's *current*
graph type is separate and stays empty until set (Neo4j behaves the same
way, but offers no promotion statement). Promote a declared type with
`ALTER CURRENT GRAPH TYPE SET GRAPH TYPE <name>` (ADR-0211 — an unknown
name fails with `GraphTypeNotFound`), and render the current type as
synthetic graph elements with `SHOW CURRENT GRAPH TYPE AS GRAPH [SINGLE |
SEPARATE]` (CIP-257; one row with `nodes`/`relationships` columns, like
`db.schema.visualization`):

```cypher
ALTER CURRENT GRAPH TYPE SET GRAPH TYPE SOGraph;
SHOW CURRENT GRAPH TYPE AS GRAPH;
```

Three element-type constructs are registered but not supported in this
build: a statement using one fails closed with a plain not-supported
error, and none has an opt-in (ADR-0756). Their semantics, for the day
they return:

- the optional property — a bare `ANY`
  value type in an element type's property declarations
  (`(:Label => {prop :: ANY})`). It restricts nothing (any storable value
  fits, an absent property violates nothing) and works with the
  key/uniqueness shorthands. Independent property type constraints keep
  rejecting `ANY`.
- property default values — `DEFAULT ON COMMIT <value
  expression>` on an element-type property, restricted to literals and the
  allowed type constructors (`uuid()` without arguments, the date/time
  constructors, `duration()`, `point()`, `vector()`). The default applies at
  the transaction boundary — the statement is this engine's transaction —
  when an entity is created or gains the identifying label without the
  property (an explicit non-null value always wins; a same-statement removal
  is ignored; two unrelated element types both defaulting one property on a
  node fail instead of picking one).
- implied-label inheritance — an implied label may name another
  node element type's identifying label, making the child inherit the
  parent's implied labels and property definitions (a re-specification must
  repeat exactly or further restrict; a diamond intersects the parents'
  effective definitions, a parent not defining the property contributing
  `ANY`; inheritance must be acyclic; an inherited node element type cannot
  be dropped while a child implies it). Derived constraints enforce it: a
  child's nodes must carry the parent's labels and satisfy its rules.

`SHOW CURRENT GRAPH TYPE` also has two display variants (ADR-0638),
registered but not supported in this build: either one fails closed with
a plain not-supported error, and there is no opt-in (ADR-0756). Both only
change what is shown — nothing is altered or persisted — and they are
mutually exclusive, written before `AS GRAPH`. They are recorded here for
the day they return:

- `AS CONSOLIDATED` — independent property-existence and property-type
  constraints (on labels and relationship types that identify no element
  type) shown as the element types they would be: a type constraint is
  `p :: T`, an existence constraint `p :: ANY NOT NULL`, both `p :: T NOT
  NULL`. Key and unique constraints stay constraints. The result is what
  to `ALTER CURRENT GRAPH TYPE SET` to switch from constraints to element
  types (it may be rejected when the pieces conflict).
- `AS FLATTENED` — every node element type with everything it inherits
  through its implied labels, transitively: all implied labels, the
  effective properties (defaults included) and the undesignated
  constraints of every ancestor; independent constraints on implied labels
  count as if dependent. Not a graph type to `SET`: it is the overview of
  which rules actually apply to a node element type.

```cypher
ALTER CURRENT GRAPH TYPE SET {
  (:A => :B {p1 :: STRING}),
  (:C => :A&D {p2 :: FLOAT NOT NULL}),
  CONSTRAINT FOR (n:D) REQUIRE n.p IS :: INTEGER
};
SHOW CURRENT GRAPH TYPE AS CONSOLIDATED;   -- adds (:D => {p :: INTEGER})
SHOW CURRENT GRAPH TYPE AS FLATTENED AS GRAPH;
```

### Cypher version selection

One Cypher version is supported: 25. The `CYPHER 25` statement preamble is
an accepted no-op — it parses and changes nothing, since an unprefixed
statement already speaks Cypher 25
([ADR-0584](../adr/0584-one-cypher-version-cypher25-noop.md)):

```cypher
CYPHER 25 MATCH (n) RETURN n;   -- identical to the unprefixed statement
MATCH (n) RETURN n;
```

Every other `CYPHER <n>` integer — `CYPHER 5` included — fails at parse with
`UnsupportedCypherVersion: <n> is not a valid option for cypher version. Valid options are: 25`.
The one other surface admitting a Cypher version,
`ALTER DATABASE … SET DEFAULT LANGUAGE`, likewise accepts `CYPHER 25` only —
every other integer fails the command with the same error (ADR-0116 §2,
narrowed by ADR-0584).

### Extended functions

Beyond the openCypher function set, Relate adds GQL string functions (`trim(BOTH/LEADING/TRAILING x FROM s)`, `normalize(s, NFC)`, `char_length`), IEEE-conformant and hyperbolic math, the `||` string/list concatenation operator, `NULLIF`, `allReduce()`, `elementId()`, `valueType()`, aggregate set-quantifiers (`count(DISTINCT x)`), and many GQL function aliases. See the [Functions reference](./functions.md).

Three further function names the engine has implemented are not part of
the dialect in this build (ADR-0497 §4, hidden with their scopes,
ADR-0756): `coll.zip`, the `coll.hasAnyOf`/`coll.hasAllOf`/`coll.hasNoneOf`
family and the GQL `stddev_samp`/`stddev_pop` spellings. Each answers as
the ordinary unknown-function error (42N48), and the default dialect lists
none of them in `SHOW FUNCTIONS`.

### Path construction and concatenation (not supported)

Build a path from parts with `PATH [ ... ]`, and join two paths with `||`
(ADR-0637). Both constructs are registered but not supported in this
build, with no opt-in (ADR-0756): a statement using the constructor
fails closed with a plain not-supported error, and `||` on paths keeps
the existing `||` operand type error. `||` on strings and lists is
unaffected. The forms are recorded here for the day they return:

```cypher
MATCH (a:Person)-[r:KNOWS]->(b:Person)
RETURN PATH [a, r, b] AS p;

MATCH p1 = (a:Person)-[:KNOWS]->(b), p2 = (b)-[:LIKES]->(c)
RETURN p1 || p2 AS joined;
```

The list alternates node, relationship, node, ... and starts and ends with a
node; anything else, or a relationship that does not connect its neighbours,
is an error. A one-element `PATH [n]` builds a zero-length path, provided the
statement uses the word `path` (any case) nowhere else, not even as a label
or property name, and the constructor is not inside an interpolated-string
embed; otherwise it stays a subscript. A relationship matches in
either stored direction and keeps it. A null element or list gives `null`.
`p1 || p2` requires the last node of `p1` to be the first node of `p2` (same
node id), shared once in the result; otherwise it is an error. A null operand
gives `null`; a non-path operand is an invalid argument type error.

### Scope note

Server- and multi-user-oriented Cypher (RBAC & privileges, user auth, remote/composite/sharded databases, clustering) is intentionally **not** implemented — Relate is a single-process embedded engine. Multi-database surface follows Neo4j Community Edition over three fixed namespaces (`neo4j`, `system`, `system_ontologies`; ADR-0116): `USE` routes a statement to one of them (unknown names fail with 42N00), composite forms (`USE graph.byName`, composite databases) fail with 42N72/51N27, and `SHOW DATABASES` lists the fixed rows — two by default, since `system_ontologies` is visible only under `RELATE_PREVIEW=ontology` (ADR-0593: CE's own listing is exactly the two). `SHOW` commands are supported over local metadata with a stable column subset. The CIP-derived evaluation suite in the spec harness tracks this scope per CIP (`features/cip-eval`, ADR-0482, ADR-0520).
