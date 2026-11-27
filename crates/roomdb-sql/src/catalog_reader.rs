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

    pub(crate) fn string(&mut self) -> CatalogResult<String> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec())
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
