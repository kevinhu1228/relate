### Changed

- The C ABI's error shape gains a machine-readable `kind` field — the engine's binding kind (`"StorageError"`, `"SyntaxError"`, `"WriteConflict"`, …) — and every embedded client (JS, Java, Go, Swift, .NET) exposes it beside the classification, so a caller branches on the failure class without parsing the message.
- The embedded clients show the engine's own storage, locked and IO message text — naming the store their own process supplied — where they previously reported the fixed `internal error`; caught panic payloads keep the fixed text, and the remote surfaces (Bolt, HTTP) keep the genericized text (ADR-0745).
