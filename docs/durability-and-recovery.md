# Durability and recovery

A write-ahead log (WAL) with ARIES-style recovery makes commits durable and crashes recoverable. The rule: no dirty page reaches disk before the WAL records describing it, and no commit is acknowledged before its commit record is fsynced.

- **WAL format**` as built: two log files, the active one named by the control file. Each frame is len u32, crc32c u32, then the payload. An LSN is the byte position in the log. The 64 MiB segments and the record layout above are not built`.
- **Logging style** as built: physical byte-range records with before and after images (M2 decision). Key operations are also logged logically, and undo runs the inverse key operation. Compensation log records (CLRs) mark finished undos.
- **Group commit**: not built. Each commit pays its own fsync.
- **Checkpoints** as built: no steal, so the data file changes only at checkpoints. A checkpoint copies the live log tail into the inactive one of two log files, then the control file names it. The copy costs no more than the span it cuts away.
- **Torn pages**: page checksums detect them; full-page images are logged on the first write after each checkpoint.

**Platforms**: Linux is the tier-1 durability target (`fdatasync`). macOS uses `fcntl(F_FULLFSYNC)`, because plain `fsync` there does not flush the drive cache. Windows comes later behind the `Vfs` trait.

**Recovery on startup**

1. Analysis: scan from the last checkpoint to rebuild the dirty page table and the set of losing transactions.
2. Redo: replay every record whose LSN is newer than the page LSN, restoring the state at crash time.
3. Undo: roll back losers in reverse LSN order, writing CLRs so a crash during recovery is safe.

**Reading a frame.** Every frame read, including `Wal::read_range`, checks the length field against the bytes left in the log after the eight-byte frame header, before the payload is allocated. A length that does not fit is reported as corruption, as a bad checksum is. The format sets no record size limit beyond the file size.

The file header format version is 5. Version 4 files stored user keys without the 0x01 prefix. They are refused on open, for writers and read-only handles, with "unsupported format version 4, expected 5". There is no migration in v1.

**Group commit.** A commit appends its Commit record, then waits for a log sync. Commits that wait together share one sync. While the wait is pending the transaction stays open. Other transactions do not see its changes, and its keys stay locked. The commit is published only after the wait returns successfully, so a commit is hidden until its record is durable. If the wait fails, the transaction is aborted in this process, and the database refuses further commits and log syncs. After a crash, a commit whose record reached the disk is committed by recovery, and a commit whose record did not is undone. The one ambiguous case is a caller that got an error from a failed sync while its record reached the disk: recovery commits it, which is the usual fsync-failure ambiguity.

Format version 6 records the total length of each overflow value in its first page. A chain cut short by damage is refused as corrupt, never read back short. Files of format 5 or 4 are refused on open, and on read-only open, with "unsupported format version N, expected 6". No migration exists, since nothing has been released.

SQL COMMIT uses the same group commit as Transaction::commit. A connection releases the database lock while it waits for the log sync of its commit, so commits from several connections on one database share a sync. A COMMIT, or an autocommit statement, returns once its commit is durable and published. If the sync fails, the commit returns an error, its changes are not visible, and the database refuses further commits. Whether the commit record reached the disk then depends on the crash point, as for Transaction::commit. A connection's COMMIT that fails with a conflict ends its transaction; other failures leave it open. Known gap: after a failed sync, ROLLBACK reports no open transaction (tracked as a v1-gate ticket).
