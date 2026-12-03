### Fixed

- The `=~` operator's regular-expression class escapes are now ASCII, as
  in the Java dialect it documents, which changes the results of existing
  queries whose patterns use them: `\w` is `[a-zA-Z_0-9]`, `\s` is
  `[ \t\n\x0B\f\r]`, `\d` is `[0-9]`, and `\W`, `\S`, `\D` are their exact
  complements — so `'é' =~ '\\w+'` and `'\u00A0' =~ '\\s'` now answer
  `false` where they answered `true`. A pattern meant to match Unicode
  letters spells it as a property class, `'é' =~ '\\p{L}+'`, which is
  unchanged; `.`, negated classes, `\p{…}`, inline flags, `\b` and
  non-ASCII literals keep their Unicode behavior, as they have in the
  reference dialect. `string.regexReplace` compiles through the same seam
  and follows.
