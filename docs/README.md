# RoomDB: ACID Transactional Relational Database in Rust

2026-11-26

This design doc was split into one file per section. The sections are:

- [Overview and goals](overview.md)
- [Lessons from PostgreSQL, MySQL and Oracle](lessons-from-other-databases.md)
- [Architecture](architecture.md)
- [Storage engine](storage-engine.md)
- [Transactions and concurrency](transactions-and-concurrency.md)
- [Multi-process access](multi-process-access.md)
- [Durability and recovery](durability-and-recovery.md)
- [Query layer](query-layer.md)
- [Rust crate layout](crate-layout.md)
- [Testing strategy](testing-strategy.md)
- [Milestones](milestones.md)
- [Decisions and open questions](decisions-and-open-questions.md)

The design notes on specific topics are in the same directory: [reader-age-limit.md](reader-age-limit.md), [log-truncation.md](log-truncation.md) and [serializable-isolation.md](serializable-isolation.md).
