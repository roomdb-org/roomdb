# Multi-process access

Any number of processes can open one database; all read concurrently, and one process at a time holds the write lease. Inside the lease holder, many write transactions run concurrently under MVCC and SSI. Coordination uses OS file locks, which the kernel releases when a process dies, plus a memory-mapped coordination file that uses only atomics.

**Files per database**

| File | Contents | Durable? |
|---|---|---|
| `<``path>` | Data pages, undo pages, catalog | Yes |
| `<``path>-wal and <path>-wal-b` | Two log files; the control file names the active one | Yes |
| `<``path>``-shm` | Coordination state (below), memory-mapped by every process | No: rebuilt from the WAL if missing or corrupt |
| `<``path>``-lock` | Write lease in the -lock file, and one liveness lock per open process in <path>-slot-N, for N from 0 to 63 | No |

**Mechanisms**

- **Write lease**: whole-file `f``lock` on the `-lock` file, on both platforms. The control file <path>-ctl holds the last checkpoint and which log file is active. Locks follow the open file description, so closing another descriptor to the file does not drop the lease. OFD locks would add nothing here and exist only on Linux. Plain POSIX `fcntl` locks are avoided because closing any descriptor to the file drops them.
- **Coordination file** holds the stable LSN, the safe LSN, the purge and read horizons, and each process's snapshot words, all as atomics, so purge never removes undo another process still needs.
- **No cross-process mutexes**: a process can die holding one, and macOS has no robust mutexes. Shared state is updated with atomics; anything needing exclusion is done by the lease holder alone.
- **Writer crash**: the kernel frees the lease. The next process to take it runs ARIES recovery from the WAL before its first write. Readers keep running on their snapshots meanwhile.
- **Dead readers**: each process holds a liveness lock on its slot. A slot whose lock is free belongs to a dead process and is reclaimed, so its snapshot stops pinning undo.
- **Background work** (checkpointer, undo purge) runs only in the lease holder.
- **Caching**: each process has its own buffer pool. Readers keep no page cache across snapshots. A reader rebuilds each page as of its snapshot LSN: the data-file image from the last checkpoint, plus the logged page changes up to that LSN. Each reader keeps a private index of the log's page changes, built from the start of the log as its snapshot advances, so the index is not in the coordination file. The data file is written only at a checkpoint (no steal), and a checkpoint is skipped while any reader in another process is older than it. Each indexed frame is checksummed, so a read that races the writer is retried.
- **Not supported**: network filesystems (NFS, SMB), where locks and shared memory mapping are unreliable. Opening a database there fails with a clear error.

The simulator models several processes on one simulated disk, including killing the lease holder mid-commit.
