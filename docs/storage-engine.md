# Storage engine

All data lives in one database file of equal-size pages (a power of two from 4 to 64 KiB, set at creation and stored in the header; default 8 KiB), cached by a buffer pool and organized as B+trees. Each table is a clustered B+tree keyed by primary key (or a hidden row id); each secondary index is a separate B+tree mapping index key to primary key. As built, the SQL layer keeps every table, index and the catalog in one B+tree, each under its own key prefix (see query-layer.md, Catalog).

| Component | Responsibility | Key decisions |
|---|---|---|
| Disk manager | Read/write pages by page id | page size from the file header, `pread`/`pwrite`, page 0 = header + catalog root |
| Page layout | Slotted pages for variable-length tuples | Header holds page LSN, checksum (CRC32C), free-space pointer |
| Buffer pool | Cache pages, pin/unpin, evict | Clock-sweep eviction; dirty pages flushed only after their WAL LSN is durable (WAL rule) |
| B+tree | Ordered access and range scans | Range iteration is built (M4 slice 4): `BTree::range` returns a cursor over a key range as one transaction sees it. Not built yet: latch crabbing (the facade uses one mutex for now) and leaf sibling links. |
| Free space map | Track reusable pages | Freelist page chain in v1 |
| Overflow pages | Values larger than ~2 KiB | Chained overflow pages (built: values above page/4 go to a chain, up to 16 MiB) |

Tuple encoding is a compact row format: a null bitmap, fixed-width columns, then variable-width columns with offsets. MVCC version headers (see Transactions) sit in front of each tuple.
