# Preview opt-in example

Run with `cargo run -p relate --example preview_opt_in`.

The preview opt-in resolves once at `Database::open` as the union of
three additive sources (ADR-0371 as amended by ADR-0719): the
`RELATE_PREVIEW` environment variable, the typed
`OpenOptions.preview` field (an already-resolved set: the embedder
parses its own spelling once with `PreviewFeatures::parse_named`, so a
bad name refuses before any open — the embedder's source, and the only
one a wasm host has), and the
store-committed `relate.yaml` `preview:` list (a directory store's
declared client contract, or a `.rl` bundle's in-band copy: the engine
never edits the file, and an unknown key, name, or format version
fails the open naming the file). None removes; no runtime surface — procedure, API, or
command — reads or writes the set afterwards.

The example drives the typed field, then the same shape of store with
no source at all: `SHOW SETTINGS` reports the resolved rows
(`relate.preview.<name>`, enabled features only — an off feature is
named by nothing), the gated `db.ontology.*` family is callable under
the opt-in and refuses with the authored preview error without it, and
the second open's resolve-once contract means nothing mid-session can
flip either answer.
