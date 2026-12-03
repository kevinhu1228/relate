### Changed

- `substring()`, `left()`, `right()` and string slicing are about 26×
  faster at long ASCII offsets: they no longer decode every character
  before the start index. Results are unchanged.
