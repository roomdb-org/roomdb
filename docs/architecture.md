# Architecture

RoomDB is five layers, each a crate, with calls flowing strictly downward. The transaction manager is the only layer that writes both pages and log records, which is what lets the WAL rule hold.

The buffer pool never flushes a dirty page until the WAL is durable up to that page's LSN, so a crash always leaves enough log to redo or undo it.
