# Serializable isolation (built for in-process transactions)

## What it does

Reads take no locks. Each transaction reads the snapshot taken when it began. A write takes an
exclusive lock on its key, and fails with `Conflict` if another transaction holds the key or
if the key changed after the transaction began (first committer wins).

Serializability comes from read-write dependencies between concurrent transactions. Each read
records the keys it read. A read that skips a version written by another transaction, or a
write to a key another transaction read, adds an edge that orders the two. A transaction with
an incoming and an outgoing edge is a pivot. A pivot cannot commit.

## Which transaction is refused

- A pivot that is still running is doomed. Its next call, or its commit, fails with `Conflict`.
- If the pivot is committed, or is the transaction doing the operation, that transaction fails.

Refusing only the current transaction when it is the pivot breaks every cycle through the new
edge. Dooming a running pivot elsewhere keeps the current transaction going.

## Limits

- Only transactions in this process are tracked. Readers in other processes add no edges, so
  a read-only transaction there can still produce the read-only anomaly.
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

Mutation checks: refusing no pivots fails the write-skew test; removing the first-committer
check fails its test; recording no read dependencies fails the overwritten-read test.
