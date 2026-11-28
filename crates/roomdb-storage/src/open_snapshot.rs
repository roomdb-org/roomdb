use crate::header::Header;

/// One LSN with snapshots open at it.
#[derive(Debug)]
pub(crate) struct OpenSnapshot {
    /// How many snapshots are open at this LSN. The entry goes when the count reaches zero.
    pub(crate) holders: usize,
    /// The file header as of this LSN, so the header is reloaded only once per snapshot.
    pub(crate) header: Header,
}
