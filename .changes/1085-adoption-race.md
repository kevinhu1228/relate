### Fixed

- Concurrent writable first opens of a store that still carries the legacy `.cypherlite.*` ownership markers serialize instead of failing spuriously: the loser of the adoption race now proceeds once the winner finishes (or fails with the typed `storage locked:` refusal), and no open reports the both-spellings hand repair for a shape a racing rename only appeared to leave behind.
