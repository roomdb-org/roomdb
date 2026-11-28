# Isolation levels (built for in-process transactions)

## Isolation levels

Each read-write transaction picks its level when it begins: `begin_with(level)`. `begin()` is
serializable. Reads take no locks. A write takes an exclusive lock on its key at every level,
and fails with `Conflict` if another open transaction holds the key.

| Level | A read sees | Dependencies tracked, pivots refused | Write to a key changed since begin | Allowed anomalies |
|---|---|---|---|---|
| Serializable (default) | the snapshot taken when the transaction began | yes | `Conflict` | none among serializable transactions |
| Snapshot | the snapshot taken when the transaction began | no | `Conflict` (first committer wins) | write skew |
| Read committed | the newest committed version at that read, plus its own writes | no | allowed | non-repeatable reads, lost updates, write skew |

Snapshots from `begin_snapshot` and read-only handles are serializable.

Mixing levels: a serializable transaction is serializable against other serializable
transactions. Snapshot and read-committed transactions record no reads and no writes. A
serializable transaction can still depend on one (it skipped a version that one wrote). That
edge can make the serializable reader a pivot, which refuses it. A snapshot or read-committed
transaction never gains an outgoing edge, so it is never a pivot and is never doomed by a
pivot check. A cycle that runs through a snapshot or read-committed transaction is not seen.
So write skew between a serializable and a snapshot transaction, or a serializable and a
read-committed transaction, is allowed (both are tested).

Purge keeps every version that any open transaction, at any level, could need. A
read-committed transaction needs only the newest committed version, which purge always keeps,
so the extra versions it holds are a conservative cost, not a correctness issue.

## What serializable does

Serializable transactions read the snapshot taken when they began. A write takes an
exclusive lock on its key, and fails with `Conflict` if another transaction holds the key or
if the key changed after the transaction began (first committer wins).

Serializability comes from read-write dependencies between concurrent transactions. Each read
records the keys it read. A read that skips a version written by another transaction, or a
write to a key another transaction read, adds an edge that orders the two. A transaction with
an incoming and an outgoing edge is a pivot. A pivot cannot commit.

## Which transaction is refused

- A pivot that is still running is doomed. Its next call, or its commit, fails with `Conflict`.
- A transaction doomed by a first-committer refusal fails the same way. Its error says the key
  changed after the transaction began, and never names a dependency cycle.
- If the pivot is committed, or is the transaction doing the operation, that transaction fails.

Refusing only the current transaction when it is the pivot breaks every cycle through the new
edge. Dooming a running pivot elsewhere keeps the current transaction going.

## Limits

- Only transactions in this process are tracked. Readers in other processes add no edges, so
  they take snapshots only at a safe point, when no read-write transaction is open in any
  process (see `reader-age-limit.md`, "Safe snapshots"). A read-only transaction in another
  process cannot produce the read-only anomaly, but it is refused while a writer's transaction
  is open.
- Tracking is per key. The tree has key reads only, so phantoms are not tracked. Range or
  predicate reads need predicate locks, which arrive with the SQL layer.
- Refusal is conservative: a pivot is refused even when the cycle it sits in might have been
  broken another way.

## Tests

- Write skew: the second writer is refused, and the first commits.
- Disjoint transactions both commit.
- First committer wins.
- A read that skips an overwritten version is a dependency.
- Tracking is pruned after commits.
- The interleaved and snapshot model tests check that reads match the snapshot, that locks
  are exact, and that any conflict the locks do not predict rolls the transaction back.
- `weak_levels_oracle` models snapshot and read-committed transactions, with crashes, reopens,
  checkpoints and purges. It predicts reads from its own committed map and a commit sequence
  per key, locks exactly, the first-committer refusal and the doom it causes, and expects no
  serializability refusal at these levels.

- `isolation_levels` (storage) and the facade tests cover the three levels: write skew at
  serializable (refused) and snapshot (allowed), lost updates at snapshot (refused) and read
  committed (allowed), non-repeatable reads, own and uncommitted writes, key locks at every
  level, the mixed serializable and read-committed case, purge, and a read-committed rollback
  across a torn crash.

Mutation checks: refusing no pivots fails the write-skew test; removing the first-committer
check fails its test; recording no read dependencies fails the overwritten-read test. Reading
the newest committed version at read committed (taking the snapshot instead) fails the
non-repeatable-read test. Treating snapshot as serializable fails the snapshot write-skew
test. Skipping the first-committer check at snapshot fails the snapshot lost-update test.
