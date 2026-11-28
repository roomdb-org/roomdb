use std::cmp::Ordering;
use std::ops::Bound;

/// One key interval that a serializable transaction scanned. Both ends are owned, so the record
/// outlives the scan that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RangeRead {
    lo: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
}

impl RangeRead {
    /// Records the interval between `lo` and `hi`, with each end included, excluded or unbounded.
    pub(crate) fn new(lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Self {
        Self {
            lo: lo.map(<[u8]>::to_vec),
            hi: hi.map(<[u8]>::to_vec),
        }
    }

    /// Whether `key` lies inside the interval, respecting each end's inclusion.
    pub(crate) fn contains(&self, key: &[u8]) -> bool {
        let above_lo = match &self.lo {
            Bound::Included(lo) => key >= lo.as_slice(),
            Bound::Excluded(lo) => key > lo.as_slice(),
            Bound::Unbounded => true,
        };
        let below_hi = match &self.hi {
            Bound::Included(hi) => key <= hi.as_slice(),
            Bound::Excluded(hi) => key < hi.as_slice(),
            Bound::Unbounded => true,
        };
        above_lo && below_hi
    }
}

impl PartialOrd for RangeRead {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RangeRead {
    fn cmp(&self, other: &Self) -> Ordering {
        // `Bound` has no `Ord` in std, so each end is compared as (kind, key).
        end_key(&self.lo)
            .cmp(&end_key(&other.lo))
            .then_with(|| end_key(&self.hi).cmp(&end_key(&other.hi)))
    }
}

/// An end as its kind (unbounded, included, excluded) and key. Equal ends compare equal.
fn end_key(end: &Bound<Vec<u8>>) -> (u8, &[u8]) {
    match end {
        Bound::Unbounded => (0, &[]),
        Bound::Included(key) => (1, key.as_slice()),
        Bound::Excluded(key) => (2, key.as_slice()),
    }
}

#[cfg(test)]
#[path = "range_read_tests.rs"]
mod tests;
