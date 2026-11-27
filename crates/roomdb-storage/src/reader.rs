use crate::pager::PageId;
use roomdb_common::{Error, Result};

pub(crate) struct Reader<'a> {
    pub(crate) image: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.image.len())
            .ok_or_else(|| Error::Corrupt("node entry runs past the end of its page".into()))?;
        let bytes = &self.image[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    pub(crate) fn bytes_u16(&mut self) -> Result<&'a [u8]> {
        let len = self.take(2)?;
        let len = u16::from_le_bytes([len[0], len[1]]) as usize;
        self.take(len)
    }

    pub(crate) fn u64(&mut self) -> Result<PageId> {
        let b = self.take(8)?;
        let mut arr = [0u8; 8];
        arr.copy_from_slice(b);
        Ok(u64::from_le_bytes(arr))
    }
}
