### Security

- Safe mode counted a pattern comprehension as a whole-graph read only in some places, so an aggregate closing the statement could exempt it from the bounded-read rule when the comprehension sat in a `GROUP BY` key, a `MATCH`/`CREATE`/`MERGE` pattern or `WHERE`, a `FOREACH` body, a `SHOW … WHERE`, or the body of an `EXISTS`/`COUNT`/`COLLECT` subquery. The scan now covers every expression a clause carries and enters nested statements, so those statements are refused with the usual unbounded-read error and a `LIMIT` bounds them as before (ADR-0477).

### Notes

- Twenty-three of the safe-mode validator's 24 known-missed mutants leave the mutation lane's list: behaviour tests drive real statements through the safe-mode rules (no graph read means nothing to bound; a pattern comprehension in any expression slot needs a `LIMIT`; a body ending in `WITH` is still bounded, including one whose final projection is its first clause; the unique-key lookup exemption's exact conditions) (ADR-1014). One stays, with its reason: `replace + with * in validate_bounded_reads` is equivalent, since the slice only gains the non-updating projection itself.
