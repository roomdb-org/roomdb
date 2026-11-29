use std::sync::Arc;

use roomdb_common::{SharedRegion, Word};

use crate::loom_word::LoomWord;

/// A region of loom words. Clones share the same words, as the mapping of one file does.
#[derive(Debug)]
pub(crate) struct LoomRegion {
    words: Arc<Vec<LoomWord>>,
}

impl LoomRegion {
    pub(crate) fn new(words: Arc<Vec<LoomWord>>) -> Self {
        Self { words }
    }
}

impl SharedRegion for LoomRegion {
    fn len(&self) -> usize {
        self.words.len() * 8
    }

    fn word(&self, offset: usize) -> &dyn Word {
        assert!(
            offset.is_multiple_of(8) && offset < self.len(),
            "offset {offset} is misaligned or out of range"
        );
        &self.words[offset / 8]
    }
}
