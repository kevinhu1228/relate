---
type: adr
area: infra
claim: 36f825031c1c1cf60b6da7058816b01e8320adb8
date: 2026-12-25
deciders: Relate maintainers
name: 1052-external-tools-of-local-gates-and-ci-lanes-are-declared-in-one-table-in-the-root-manifest
status: accepted
tags:
  - ci
  - tooling
  - supply-chain
title: External tools of local gates and CI lanes are declared in one table in the root manifest
REFERENCES:
  - "[[adr/0495-baseline-recipe-and-ceremony-flags]]"
  - "[[adr/0671-rust-toolchain-msrv-1-99]]"
  - "[[adr/0750-android-aar-artifact]]"
---

# ADR-1052: External tools of local gates and CI lanes are declared in one table in the root manifest

## Context

The tools a local gate or a CI lane needs are installed by many routes, and
the version each one pins lives wherever its installer happens to live:

- ten `scripts/install-*.sh` installers carry a `VERSION=` of their own
  (nextest, cargo-deny, cargo-semver-checks, cargo-auditable, gitleaks,
  lychee, osv-scanner, sccache, wasm-pack, binaryen);
- some workflows install inline, with the literal beside the command
  (cargo-mutants in the weekly lane) or twice in one file (cargo-fuzz, as an
  env value per job; zizmor as `pipx run zizmor==...` in two workflows and
  in `scripts/verify-local.sh`);
- Python packages are installed unpinned (maturin, twine, behave, pytest and
  others), or with three different pins of the same driver in three places;
- a few pins already have one home with a printer (the `cargo-ndk` pin in
  `scripts/build-android.sh`, the `wasm-bindgen` version read from
  `Cargo.lock`);
- some tools are simply expected on the runner or the laptop (PyYAML, bats,
  node, GNU `timeout`) with no declaration at all, so a local gate learns of
  the need only when it fails or prints a skip line.

A local gate therefore cannot say which tools it needs, at which version, and
a developer's machine drifts from CI without anything reporting it.
Cargo's `[dev-dependencies]` is the wrong home: it holds crates that resolve
into the build graph and `Cargo.lock`, not binaries, and it would put every
tool's dependency tree under the advisory scan and the dependency policy.

## Options

1. **`[dev-dependencies]` in a tooling crate.** Rejected: the binaries are
   not libraries, and resolving them adds their whole trees to `Cargo.lock`.
2. **A separate `tools.toml` or `.tool-versions` file.** Works, but it is a
   new place to look and is not read by `cargo metadata`.
3. **A `[workspace.metadata.dev-tools]` table in the root `Cargo.toml`.**
   Cargo ignores the table, `cargo metadata` and any TOML reader return it,
   and the root manifest is where a maintainer already looks for the
   workspace's declarations.
4. **Keep the literals and add a lint for them.** Removes none of the
   duplication; a lint can only report drift after it exists.

## Decision

Take option 3.

- **One table, one entry per tool.** `[workspace.metadata.dev-tools]` has a
  key per tool whose value is an inline table with an exact `version` and a
  `method` (one of `release-binary`, `cargo-install`, `pip`, `pipx`, `npm`,
  `runner`). `local = true` marks the tools a local gate requires. A tool
  needed by several lanes has one entry; two distinct pins of one package
  (the Python driver in two lanes) are two entries named by purpose, so the
  difference is declared instead of accidental.
- **One reader.** `scripts/dev_tools.py get NAME [--field version|method]`
  is the only code that parses the table. Installers, workflow steps and
  `scripts/verify-local.sh` call it; none keeps a second literal.
- **Three classes, one rule each.**
  - *Installed by us* (the installers, `cargo install`, `pip`, `pipx`,
    `npm`): an exact version in the table, read by the installer.
  - *Runner-provided* (PyYAML, bats, node, GNU `timeout`): declared with
    `method = "runner"` and no version. The runner image or the machine owns
    the version; the declaration exists so a gate names the need and the
    install line instead of printing a bare skip.
  - *Derived* (the `wasm-bindgen` CLI from `Cargo.lock`, the Rust toolchain
    from `rust-toolchain.toml`): stay where they are, because their source
    is already single. The `cargo-ndk` pin moves into the table and its
    printer in `scripts/build-android.sh` reads it.
- **A `tools` gate in `make verify-local`.** For every `local = true` entry
  it checks that the tool is present, and for a pinned one that the version
  matches; otherwise it fails loudly and names the install line. A gate that
  already skips with a stated reason keeps that skip.
- **A test pins the rule.** Every install script and every workflow step that
  installs a tool reads its version from the table; a literal version of a
  declared tool anywhere else fails the test, whose message names the rule
  and the fix (read the table through `scripts/dev_tools.py`).
- **Scope.** GitHub Actions stay pinned by commit and updated by Dependabot;
  the Rust toolchain keeps ADR-0671; the baseline environment files keep the
  pin mechanism of ADR-0495. This ADR does not change them.

## Consequences

- A version bump is a one-line edit of the table, reviewed with the other
  dependency manifests; Dependabot does not track it, so a scheduled drift
  check against upstream releases is a follow-up if one is wanted.
- `Cargo.lock` and the advisory scan are untouched: the table is metadata.
- The root `Cargo.toml` gains a table and its change counts as a manifest
  change for review.
- A new tool for a gate or lane is declared in the table first; the
  repository's agent instructions say so, and the test fails a literal that
  skips it.
- The implementation (the table, the reader, the installer and workflow
  changes, the `tools` gate and the test) follows this ADR's acceptance as its
  own change.
