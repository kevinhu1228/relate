### Fixed

- Opening a markdown vault no longer silently loads a file whose
  frontmatter does not parse as a body-only node (properties and links
  absent, invisible to every property-keyed query). The open now fails
  naming the vault file and the parse error with its line — the same
  fail-closed shape as the key-mismatch refusal (ADR-0746). A vault
  that opens is a vault whose every node is fully loaded; fix or remove
  a broken-frontmatter file to open a vault that carries one.
