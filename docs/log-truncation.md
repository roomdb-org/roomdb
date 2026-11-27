# Log truncation (built)

The log is cut at each checkpoint, so it stays the size of the work since the last
checkpoint plus whatever long-open transactions still need.

## What is cut

At a checkpoint, the writer appends the checkpoint record and computes the cut:

    cut = min(checkpoint LSN, begin LSN of every transaction open at the checkpoint)

Recovery needs the checkpoint, and the open transactions need their undo chains back to
their first record. Nothing older is needed.

Commit status is not in the old log either. The checkpoint record carries the commit
table: the commit LSN of every transaction the database still refers to. So recovery and
readers that start after the cut take commit status from the checkpoint, and the cut
does not depend on purge having frozen old versions. Purge still prunes the table, which
keeps checkpoint records small.

## How it is cut

Log positions never change. The live tail (`cut..end`) is copied into the other of two
log files, `path-wal` and `path-wal-b`, which then starts at `cut`. The copy is made
durable, and only then does the control file name it as active. Until that write the
active file is unchanged, so a crash mid-copy loses nothing. The copy is cut to its exact
length, so stale bytes from an earlier copy cannot parse as records.

Readers follow the control file. When it names a different log, a reader starts over on
the new one and reseeds its commit table from the checkpoint it names.

## Cost

A checkpoint copies the tail only when the span it would cut away is at least as long as
the tail. Over a run, copies then never exceed the bytes written.

A transaction open from the start pins the cut at its first record. Checkpoints then have
nothing to cut and copy nothing, and the cost shows up as log growth instead. The
transaction age limit bounds how long that can last, and the log is cut when it ends.

The checkpoint record carries the commit table. When the table passes 4096 entries, the
checkpoint purges first, which freezes old versions and lets the table forget their
writers. Purge can be held back by readers in other processes, so the table can stay
large while one of them is pinned. The age limit bounds that as well.

## Tests

- A checkpoint moves the log base, and recovery after a crash works.
- A transaction open across a truncation is rolled back after a crash.
- A reader opened before a truncation sees data committed on both sides of the cut.
- Mutations: dropping commit seeding for readers fails the reader test; ignoring open
  transactions in the cut fails the open-transaction test.

Also tested:

- A crash between the copy and the control-file write, with torn writes, loses nothing.
- A failed checkpoint, without a crash, is retried by the next one.
- Copies stay within the bytes written, over 300 rounds with a transaction held open.
- A long-open transaction stops copies and the log grows; the cut moves when it ends.
- The commit table stays bounded: 6000 commits leave it under the limit.

Mutation checks: removing the copy's sync fails the crash test. Removing the commit-table
purge fails the bound test. The copy-cost rule is not distinguished by any test: the
workloads tried copy no more than the bytes written with or without it. It is kept as a
guard, not as a measured gain.
