# Transaction age limit

Status: implemented for readers, per database. The limit is stored in the file header
(format version 2) and defaults to ten minutes. It applies to writer transactions too:
the writer rolls back any transaction or in-process snapshot older than the limit, and
its owner gets `TransactionTooOld` on the next call.

Built as designed: `VfsFile::monotonic_nanos`, the 32-byte slots with a start time, the
writer's compare-and-swap expiry sweep before each checkpoint and purge, the reader's
pin check before and after each read, `SnapshotTooOld`, and `Options::max_transaction_age`.

Not covered by tests: a writer expiring a reader between a read's first check and its
last check. A single-threaded simulator cannot interleave that. The check is in place
but unexercised.

It follows the approved rule: a checkpoint waits for readers older than it, and the
wait is capped by the age limit.

## Problem

A checkpoint may overwrite the data file only when every reader in another process is
at or past the checkpoint (see `coord.rs`, `read_horizon`). A reader that stays open
forever therefore blocks checkpoints forever, and the dirty pages and the log grow
without bound. The limit must end that wait without a reader cooperating.

## Decisions

1. **Clock.** Add `monotonic_nanos(&self) -> u64` to `VfsFile`.
   - OS backend: `clock_gettime(CLOCK_MONOTONIC)`. On Linux and macOS this clock is
     shared by all processes on the machine, so a writer can compare a reader's start
     time with its own clock. It is read through libc in `os.rs`, the only module
     allowed to call the OS.
   - Simulator: a counter in `DiskState`, advanced by a test (`SimVfs::advance_clock`).
     Every handle reads the same value, so tests control time exactly.
   - It goes on the file handle rather than the `Vfs` because `Coord` already holds
     handles and does not keep the `Vfs`.
2. **Limit, per database.** The limit is stored in the database file header as
   `max_transaction_age_nanos`. It is set at creation, through a new facade option
   `Options::max_transaction_age`, with a default of 10 minutes. Every process reads the
   same value when it opens, and the writer enforces it. A header field needs a format
   change, so the format version is bumped. Changing the limit on an existing database
   is out of scope here; it would be a writer-only update to the header.
3. **Who expires.** The writer. A reader cannot be trusted to check its own age while
   it sits idle, so the writer clears an expired reader's pin. The reader finds out on
   its next read.

## Slot layout

Each slot grows from two words to four, so the stride is 32 bytes:

| offset in slot | word | meaning |
|---|---|---|
| 0 | purge | snapshot LSN for purge, or `NONE` / `EXPIRED` |
| 8 | read | snapshot LSN for checkpoints, or `NONE` / `EXPIRED` |
| 16 | started | monotonic nanos when the pin was taken |
| 24 | reserved | |

`NONE = u64::MAX`. `EXPIRED = u64::MAX - 1`. Both are above any real LSN, so the
existing minimum computation can skip them with one comparison. The region is 4096
bytes, which holds 64 slots at 32 bytes plus the header.

## Pin and expiry protocol

**Pin (reader).** Store `started` first, then the purge and read words, then check both
horizons as now. Readers never write `EXPIRED`. A reader takes its pin only at the safe LSN,
and once it holds one, later snapshots share it (see "Safe snapshots" below).

**Expire (writer).** For each slot whose read word is a snapshot older than the limit:

1. `compare_exchange(read, S, EXPIRED)`. If it fails, the reader re-pinned or left,
   so skip it.
2. `compare_exchange(purge, S', NONE)` for the purge word, with `S'` as observed.
   If it fails, the purge word has changed, so leave it. The next sweep handles it.

Compare-and-swap means the writer never clears a pin that a reader has just replaced.
Whatever the interleaving, a reader's word is either its live snapshot or `EXPIRED`.

**Check (reader), at the start and end of every read.** Load the read word. If it is
not the snapshot the reader pinned, return `Error::SnapshotTooOld` and mark the snapshot
ended. Checking at the end of the read covers a writer that expires the reader partway
through: the checkpoint that could overwrite a page runs only after the expiry, so a
page read after the checkpoint is followed by a check that sees `EXPIRED`.

## Sweeps

The writer runs the sweep before it computes either horizon, at checkpoints and at
purge. Writers do not sweep on each operation; the sweep takes a short pass over 64
slots, which is cheap at those points.

After a sweep, `read_horizon` no longer waits on a reader older than the limit. So a
checkpoint is delayed by at most the limit, plus the time since the last sweep.

## Errors and handles

- `Error::SnapshotTooOld`: a new variant. Its message says the snapshot passed its
  age limit and must be begun again.
- After it fires, the reader's handle is still open. Every snapshot the handle holds fails
  with `SnapshotTooOld` until each one is ended. A new snapshot is refused with the same error
  while an expired holder still has its LSN open, and succeeds otherwise.
- Undo and purge: the expired reader's pin goes, so purge can reclaim versions only it
  needed. Its reads fail, so nothing reads a reclaimed version.

## Safe snapshots

Status: implemented. Tests are in the `safe_snapshots` module of `roomdb-storage` and in the
facade's `ReadOnly` tests.

**Safe LSN.** The writer publishes a safe LSN at header offset 32 of the coordination
region. It is the stable LSN while no read-write transaction is open, and zero while one is.
Attach zeroes it, so a writer that exits with a transaction open leaves zero until the next
open publishes a value. A read-write transaction is one begun with `BTree::begin`. Snapshots
taken on the writer's own handle do not count.

**Durability of the stable LSN.** Before the writer publishes a stable LSN, it makes the log
durable (`Engine::sync_log`). Rollbacks append records without a sync, so without this step a
reader could take a snapshot past the durable log after a power loss, when the coordination
region survives the crash. Tests: `power_loss_*` in `btree_tests.rs` with the shared memory kept.

**Why.** The dependency tracker in `ssi` sees only transactions in the writer's process. Take
Fekete's schedule: T2 reads x and writes y and stays open, T3 writes x and commits, and a reader
then snapshots. The reader sees T3's x and the old y. No serial order of T2 and T3 gives that.
So a reader in another process takes a snapshot only at a safe LSN, where every transaction
before it has ended.

**First pin.** `pin_safe` reads the safe LSN S. Zero means refuse. Otherwise it stores S into
the started, purge and read words, then loads both horizons and the data-written word, in
that order. If any of them is above S, it clears the words and refuses. The refusal is
`Error::Conflict`, and the caller retries.

**Data-written word.** Header offset 40 of the coordination region holds the highest log
position the writer has let the data file receive. A checkpoint raises it to its log end after
its reader gate passes, and before it flushes any page. Each flushed page is below that log end,
because the flush runs before the checkpoint record is appended. The word never goes down. It is
zeroed only when the region is first initialized, so a writer restart keeps it. Without this word
a pin can pass when a second checkpoint lowers the read horizon to S after a first checkpoint has
already written pages above S. The ordering argument is in the module doc of `coord.rs`.
Tests: `data_written_*` in `coord_tests.rs`, and the `pin_race` module in `btree_tests.rs`.
Not tested: `BTree::create` over a coordination file that survived an earlier database, where the
word is reset to zero. No test covers that path.

**Several snapshots.** A read-only handle keeps a table of its open snapshots, keyed by LSN.
Each LSN has a holder count and the header as of that LSN. Two snapshots at one LSN share an
id, and the entry goes when the last holder ends. The published pin is the oldest open LSN,
with that LSN's start time. Ending the oldest raises the pin by compare-and-swap. A later
snapshot needs only S at or above the held pin, and publishes nothing. Before each read, the
engine is pointed at the read's snapshot, which selects that snapshot's LSN and header. A
checkpoint is held back by the oldest snapshot, so newer ones need no pin of their own.

**Expiry.** The writer expires the shared pin, so all snapshots on the handle expire together.
The age is measured from the oldest snapshot's start. A snapshot younger than the limit can
therefore expire with an older one on the same handle. That is the cost of one pin per handle.

**Limits.**

- While any read-write transaction is open in any process, every new snapshot in another
  process is refused. A long writer transaction starves readers by design.
- A writer that exits with a read-write transaction open leaves the safe LSN at zero until
  the next open.

## Not covered by this design

- **Writer transactions.** The approved rule also aborts writer transactions older than
  10 minutes. That needs the same clock, but it belongs to undo retention and key
  locks, which this step does not touch. It is the next step after this one.
- **Suspended machines.** On macOS and Linux the monotonic clock may or may not advance
  during sleep. Either way the limit is measured in the same clock, so the worst case is
  a reader being expired early or late by the sleep length. Neither breaks correctness.
- **Reboot.** Monotonic time restarts at a reboot, but the coordination file is not
  durable and is rebuilt, and no reader survives a reboot. Nothing to do.
- **A reader that never returns to the process.** Its slot stays claimed until its
  handle is dropped, but its pin is gone, so it no longer blocks checkpoints.

## Tests to write with the implementation

Simulator, with `advance_clock` controlling time:

1. Pinned reader, advance past the limit, writer checkpoints: the checkpoint writes the
   data file, and the reader's next get returns `SnapshotTooOld`.
2. Pinned reader, advance less than the limit: the checkpoint is still deferred.
3. Expired reader re-pins: its next snapshot works and reads the current state.
4. Race: the reader's pin is replaced between the writer's two compare-and-swaps. Its
   pin must still be valid afterwards. Single-threaded tests can only simulate the
   interleaving by calling the steps in order, so this is checked by reasoning.
5. Mutation: never expire. Test 1 must fail.
6. Mutation: no end-of-read check. A test must show the writer expiring a reader during
   its read is detected. The interleaving has to be scripted, so this one may need a
   hook in the simulator.

OS backend: one test that reads `monotonic_nanos` twice across a sleep, to check the
clock is non-decreasing.

## Decided

- **Per database.** The limit is stored in the file header and defaults to 10 minutes
  (see Decisions, item 2).

## Open questions

1. Should writer transactions get their 10-minute limit in the same step? The clock and
   the sweep would be shared, but writer transactions hold key locks, so the abort would
   touch more code. I would keep that as the next step.
