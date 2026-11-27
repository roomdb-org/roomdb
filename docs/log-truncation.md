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

Each checkpoint copies the tail. The tail is short unless a transaction has been open for
a long time, because that transaction holds the cut back. The transaction age limit
bounds that. The checkpoint record also grows with the number of commits still referenced.

## Tests

- A checkpoint moves the log base, and recovery after a crash works.
- A transaction open across a truncation is rolled back after a crash.
- A reader opened before a truncation sees data committed on both sides of the cut.
- Mutations: dropping commit seeding for readers fails the reader test; ignoring open
  transactions in the cut fails the open-transaction test.

Not tested directly: a crash between the copy and the control-file write. The model
tests crash at random points, which covers the case in practice, but not that exact one.
