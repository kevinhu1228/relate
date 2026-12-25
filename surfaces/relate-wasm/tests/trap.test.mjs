// Pure-JS pins for js/trap.js (no bundle needed): node --test surfaces/relate-wasm/tests/trap.test.mjs
import assert from "node:assert/strict";
import { test } from "node:test";
import { isWasmTrap } from "../js/trap.js";

test("every error a dead instance throws after a trap classifies as a trap", () => {
  for (const message of [
    "unreachable",
    "recursive use of an object detected which would lead to unsafe aliasing in rust",
    // free() on the instance whose borrow the trap left behind (REL8-3851).
    "attempted to take ownership of Rust value while it was borrowed",
    "engine poisoned: this module stopped after a call that never returned",
  ]) {
    assert.equal(isWasmTrap(new Error(message)), true, message);
  }
});

test("an ordinary engine error and a non-Error leave the instance usable", () => {
  assert.equal(isWasmTrap(new Error("UnknownFunction: unknown function")), false);
  assert.equal(isWasmTrap("attempted to take ownership of Rust value while it was borrowed"), false);
});
