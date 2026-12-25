### Notes

- Ten more known-missed WAL mutants, in the follower's segment walk (`wal/follow.rs`) and the encoded commit record (`wal/encoded.rs`), are killed and leave the mutation lane's list: behaviour tests drive the gap verdict by lsn and by cursor offset, the short-active and truncated-closed segment cases, which segment may hold an unwritten header, a tally's op count, the trim bound of an encoded buffer and the reported encode time (ADR-1014).
