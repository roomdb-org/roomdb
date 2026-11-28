use crate::catalog_error::{CatalogError, CatalogResult};

/// Reads the fields of a stored catalog row in order. Every read is bounds checked, so a short or
/// damaged row is an error and never a panic.
#[derive(Debug)]
pub(crate) struct CatalogReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CatalogReader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub(crate) fn u8(&mut self) -> CatalogResult<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u32(&mut self) -> CatalogResult<u32> {
        let raw: [u8; 4] = self.take(4)?.try_into().expect("take(4) returns 4 bytes");
        Ok(u32::from_be_bytes(raw))
    }

    pub(crate) fn u64(&mut self) -> CatalogResult<u64> {
        let raw: [u8; 8] = self.take(8)?.try_into().expect("take(8) returns 8 bytes");
        Ok(u64::from_be_bytes(raw))
    }

    /// A count or length, as a `usize`. A count is never larger than the row itself, so the
    /// conversion always fits.
    pub(crate) fn count(&mut self) -> CatalogResult<usize> {
        let count = self.u32()? as usize;
        Ok(count)
    }

    pub(crate) fn bytes(&mut self) -> CatalogResult<Vec<u8>> {
        let len = self.count()?;
        Ok(self.take(len)?.to_vec())
    }

    pub(crate) fn string(&mut self) -> CatalogResult<String> {
        let raw = self.bytes()?;
        String::from_utf8(raw)
            .map_err(|_| CatalogError::corrupt("catalog row holds a name that is not UTF-8"))
    }

    /// Fails when bytes remain after the last field.
    pub(crate) fn finish(self) -> CatalogResult<()> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(CatalogError::corrupt("catalog row has trailing bytes"))
        }
    }

    fn take(&mut self, len: usize) -> CatalogResult<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| CatalogError::corrupt("catalog row is shorter than its fields"))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
}

#[cfg(test)]
#[path = "catalog_reader_tests.rs"]
mod tests;
