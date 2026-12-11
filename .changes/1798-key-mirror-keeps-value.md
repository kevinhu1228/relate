### Fixed

- Markdown vault key values (the property a label's filenames mirror —
  `name`, then `title`) round-trip as written: a value carrying
  characters the filename cannot (`:` in a title) no longer reads back
  — and checkpoints — as its sanitized filename spelling, and an
  unrelated write no longer rewrites untouched files whose key values
  carry such characters. The filename still derives from the value
  through the sanitizer (`Zenon: Girl of the 21st Century` →
  `Zenon_ Girl of the 21st Century.md`); only the property value
  keeps its original spelling. Values a normalization-insensitive copy
  tool left decomposed still heal to the engine's canonical NFC form.
