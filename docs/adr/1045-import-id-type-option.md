---
type: adr
area: cli
claim: 6c399338abd30309eaaa70b0268ee33b071a758b
date: 2026-12-25
deciders: Relate maintainers
name: 1045-import-id-type-option
status: accepted
tags:
  - bulk-load
  - import
  - values
title: relate import declares an id column's type in the header, and endpoints follow their id group
REFERENCES:
  - "[[adr/0724-bulk-import-command]]"
  - "[[adr/0821-bulk-import-vector-header-optional-coordinate-type]]"
  - "[[adr/0940-import-id-uniqueness-constraint]]"
  - "[[adr/0972-import-point-column-type]]"
---

# ADR-1045: relate import declares an id column's type in the header, and endpoints follow their id group

## Context

[ADR-0724](./0724-bulk-import-command.md) gives `relate import` the
neo4j-admin header grammar. An `:ID` column has no type spelling: its type
is detected from the first 1,000 rows of the file, so a column of digits is
read as `int`. A zip code or part number written `007` is stored as `7`, the
run reports success, and `007` and `7` in one file fail as a duplicate id.
Every other column can declare its type (`zip:string`); the id column
cannot. neo4j-admin spells the declaration as an option after the role,
`name:ID(Group){id-type:string}`, which today is refused as an id group with
no closing parenthesis.

Relationship endpoints have the opposite fault. `:START_ID` and `:END_ID`
take their type from the relationship file's own column, never from the id
group they refer to. When the node file's ids are strings (`007`, `x1`) and
the relationship file holds only digits, the endpoints are read as `int` and
miss the node. One bad endpoint value (`oops` among integers) turns the whole
column into strings, so every row of the file is rejected; and an endpoint
column that detects as `float` against an int group stops the whole run even
under `--on-error skip`.

[ADR-0724](./0724-bulk-import-command.md) lists `--id-type` among the
neo4j-admin flags that could return as an additive override. neo4j-admin has
both: a global `--id-type=string|integer|actual` (default `string`) and the
per-group header option, which overrides the flag for its group. This ADR
adopts both, plus a `:T` suffix as a Relate extension (neo4j-admin refuses
`code:ID(P):string`).

## Decision

1. **Header spelling: `name:ID(Group){id-type:T}`**, the group part
   optional (`:ID{id-type:string}`). The option key is `id-type`, the value
   `string` or `int` (any spelling the int column type takes, `long`
   included); key and value are case-insensitive and whitespace around them
   is ignored (`{ id-type : string }`). The brace block holds the one
   option: neo4j-admin's block can also carry `label:`, which this importer
   does not read, so a comma-separated block or any other key is refused.
   Any other value (neo4j-admin's `actual` included, which names internal
   ids this importer does not have) and an empty or malformed option are a
   typed header error naming the accepted spelling (exit 6; exit 2 in an
   inline mapping), as other header errors are.

   **Suffix spelling (a Relate extension): `name:ID(Group):T`**, `name:ID:int`,
   `name:ID(Group){id-type:string}:string`. The suffix is the text after the
   last `:` that follows the group and the braces, so a group name or the
   option may hold colons. `T` takes the same values as the option. Writing
   both an option and a suffix is allowed when they name the same type and a
   header error when they differ. neo4j-admin rejects the suffix; a header
   written with it is Relate-only.
2. **Only `:ID` takes options or a suffix.** `{...}` or `:T` after
   `:START_ID`, `:END_ID`, `:LABEL`, `:TYPE` or `:IGNORE` is a header
   error. An endpoint has the
   type of its group (point 4), so it has nothing to declare.
3. **Flag: `relate import --id-type string|int`** sets the id type of every
   id group whose header names none; `integer` and `long` also read as `int`,
   `actual` is a typed usage error. The precedence is header (option or
   suffix) over flag over detection. **Unset, the flag changes nothing**: the
   type is detected from the sample, so an undeclared `0123` is still stored
   as `123` (neo4j-admin defaults to `string`; Relate keeps today's
   behaviour, which makes the flag non-breaking). A flag-typed id counts as
   an undeclared one, so a group declared on one file and left to the flag on
   another with a different type is the conflict of point 5.
4. **Endpoints take the id group's type.** A `:START_ID(G)` or `:END_ID(G)`
   column is read as the type the node files of `G` settled, so it compares
   equal to the ids it names, whatever its own cells look like. A cell that
   cannot be read as that type rejects that row under `--on-error`, rather
   than retyping the column or stopping the run. When the node files of a
   group hold ids of both types and none declares one, there is no single
   group type and the endpoint column is detected from its own cells, as
   before.
5. **A declared type holds for the whole group.** If any node file of a
   group declares a type, a node file of that group whose ids settle to the
   other type is an error (exit 6) naming the group, in either file order. A
   group split over several files writes the option on each file whose ids
   would be detected as the other type.
6. **A data row is not a header.** A first row is read as a header when a
   cell's tail names a role or a type. A cell such as `type {name}` also
   opens with a role word and ends in braces; a role cell whose braces do not
   hold the `id-type` option and that has no `(Group)` is data, so a file
   whose only such cell is a misspelled option is read as headerless. A role
   cell with a `(Group)` stays a header and reports the bad option.
7. **Both a flag and a header.** The flag is the run-wide default and the
   header the per-group override, as in neo4j-admin; the header travels with
   the files and the inline mapping. In an inline Parquet mapping the cell is
   quoted, as it holds a `}`.
8. **Documentation moves with the code.** The header grammar table in
   `docs/api/cli/spec.md`, `relate import --help`, the dump-import guide and
   the skill reference describe the option and the endpoint rule.

## Behaviour that changes for existing invocations

Points 1 and 2 only turn refusals into accepted or differently-worded errors
for headers that carry braces after a role. Point 4 changes what existing
data does, in these cases only, and none turns a run that succeeded into a
failure:

- A relationship file whose endpoints are digits against a node group with
  string ids now matches; before, it failed with "no node with id".
- One malformed endpoint value rejects its own row instead of every row of
  the file.
- An endpoint column that detected as `float` (or another non-id type)
  against a typed group rejects the offending rows under `--on-error skip`
  instead of ending the run with "the id must be an int or a string". Under
  `--on-error fail` the run still ends, now with a row-located error.

The last bullet changes the exit code and report of a run that was already
failing or already rejecting rows, so it is called out for explicit
approval.

## Alternatives considered

- **Detect leading zeros as `string` by default.** Rejected here: it would
  change the stored type of existing imports, and `007` alone in a file is a
  guess. It can be decided separately as an additive default change, with
  its own migration note.
- **A flag alone.** Rejected: one value for the run cannot serve two groups.
  The flag is valid here only because the header overrides it per group.
- **A header option alone.** Rejected: a dataset of many id groups would
  repeat the option on every file; the flag states the common case once.
- **A property-style header (`code:string:ID`).** Rejected: not
  neo4j-admin's grammar.
- **Let an endpoint declare its own type.** Rejected: a mismatch with the
  group can only be wrong, and the group already fixes the type.

## Consequences

- Zero-padded and other digit-only string ids import without a post-pass,
  and relationship files that refer to them match.
- The header parser gains an `id-type` option and a `:T` suffix on the id
  role, and the options carry the flag's value; the layout
  step tracks, per id group, the settled type and whether a header declared
  it, and hands it to the resolution of every later file.
- Tests accompany the implementation: header parsing (every spelling and
  rejection above, a data row ending in braces, a suffix and option that
  disagree), a CSV import with `007` and `7` as distinct ids with
  relationships, a conflict in either file order, a mixed undeclared group,
  per-row rejection of a bad endpoint, and the flag alone, over a header and
  beside undeclared groups of a multi-group import.
