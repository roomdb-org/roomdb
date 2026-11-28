/// When a tracked transaction began and, once it commits, when it did. Log positions order
/// both, because a transaction's id is the LSN of its begin record.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Span {
    pub(crate) begin: u64,
    pub(crate) commit: Option<u64>,
}
