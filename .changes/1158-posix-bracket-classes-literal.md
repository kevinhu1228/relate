### Fixed

- A POSIX-looking bracket class in an `=~` pattern is now the literal set
  the Java dialect reads, which changes the results of existing queries
  that use the syntax: Java has no POSIX bracket classes, so
  `[[:alpha:]]` is a nested set of the characters `:`, `a`, `l`, `p`, `h`
  — `'A' =~ '[[:alpha:]]'` now answers `false` where it answered `true`,
  `':' =~ '[[:alpha:]]'` answers `true`, and a name with no POSIX meaning
  (`'b' =~ '[[:bogus:]]'`) is an ordinary literal set rather than a
  compile error. A pattern meant to match letters spells it as a range
  (`[a-zA-Z]`) or a property class (`\p{L}`). `string.regexReplace`
  compiles through the same seam and follows.
