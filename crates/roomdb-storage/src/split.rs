use crate::pager::PageId;

/// A child split that the parent must absorb.
pub(crate) struct Split {
    pub(crate) sep: Vec<u8>,
    pub(crate) right: PageId,
}
