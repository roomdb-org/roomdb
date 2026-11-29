# Storage engine

All data lives in one database file of equal-size pages (a power of two from 4 to 64 KiB, set at creation and stored in the header; default 8 KiB), cached by a buffer pool and organized as B+trees. Each table is a clustered B+tree keyed by primary key (or a hidden row id); each secondary index is a separate B+tree mapping index key to primary key. As built, the SQL layer keeps every table, index and the catalog in one B+tree, each under its own key prefix (see query-layer.md, Catalog).

| Component | Responsibility | Key decisions |
|---|---|---|
| Disk manager | Read/write pages by page id | page size from the file header, `pread`/`pwrite`, page 0 = header + catalog root |
| Page layout | Slotted pages for variable-length tuples | Header holds page LSN, checksum (CRC32C), free-space pointer |
| Buffer pool | Cache pages, pin/unpin, evict | Clock-sweep eviction; dirty pages flushed only after their WAL LSN is durable (WAL rule) |
| B+tree | Ordered access and range scans | Range iteration is built (M4 slice 4): `BTree::range` returns a cursor over a key range as one transaction sees it. Not built yet: latch crabbing (the facade uses one mutex for now) and leaf sibling links. |
| Free space map | Track reusable pages | Freelist page chain. Vacuum rebuilds it, so the free list is empty after a vacuum. |
| Overflow pages | Values larger than ~2 KiB | Chained overflow pages (built: values above page/4 go to a chain, up to 16 MiB) |

Tuple encoding is a compact row format: a null bitmap, fixed-width columns, then variable-width columns with offsets. MVCC version headers (see Transactions) sit in front of each tuple.

The key-value API stores each user key k as the byte 0x01 followed by k. SQL keys never begin with 0x01. Table and index keys begin with a big-endian u32 id in 1..=0x00FF_FFFF, so their first byte is 0x00, and catalog keys begin with 0xff. The mapping lives in the roomdb crate (user_key.rs). The storage layer and roomdb-sql see only stored keys. Table and index ids stop at 0x00FF_FFFF, so one database can hand out at most 16,777,215 of them.

Page numbers appear in the header (root, undo tail), internal child pointers, leaf and undo-record tuple headers (undo pointer and overflow chain), undo page prev links, overflow next links, and free-list links. A vacuum rewrites each of these for every moved page, in one transaction. Log records keep the old numbers, which is safe because recovery redoes from the last checkpoint and a committed vacuum is never undone.

An overflow page has type 5. Bytes 16..24 hold the next page of the chain, zero at the end. Bytes 24..28 hold the number of data bytes in the page. Bytes 28..32 hold the total length of the value. Only the first page of a chain holds it; the other pages hold zero. Data starts at byte 32. A reader checks the whole chain: every page holds at least one data byte, the data never passes the total, and the chain ends exactly when the total is reached. Any other chain is corrupt, and the read fails rather than returning a shorter value. Freeing and the file check follow the next links only.
