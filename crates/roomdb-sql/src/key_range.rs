//! One interval of a key space, given by values of the leading key columns.

use std::ops::Bound;

use crate::value::Value;

/// An interval of a primary key or of an index, given by the values of its leading columns, in key
/// order. Each value already has its column's type.
///
/// A bound with fewer values than the key has columns covers every key with those leading values:
/// `lo = Included([5])` starts at the first key whose first column is 5, `lo = Excluded([5])` starts
/// after the last one, `hi = Included([5])` ends after the last one, and `hi = Excluded([5])` ends
/// before the first one. `Unbounded` is the start or end of the whole key space.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeyRange {
    /// The start of the interval.
    pub(crate) lo: Bound<Vec<Value>>,
    /// The end of the interval.
    pub(crate) hi: Bound<Vec<Value>>,
}

impl KeyRange {
    /// The keys whose leading columns equal `values`.
    pub(crate) fn equal(values: Vec<Value>) -> Self {
        Self {
            lo: Bound::Included(values.clone()),
            hi: Bound::Included(values),
        }
    }
}
