use std::ops::{Bound, RangeBounds};

use super::RangeRead;

fn range(lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> RangeRead {
    RangeRead::new(lo, hi)
}

#[test]
fn included_lower_and_excluded_upper_bound() {
    let r = range(Bound::Included(b"b"), Bound::Excluded(b"d"));
    assert!(!r.contains(b"a"));
    assert!(r.contains(b"b"));
    assert!(r.contains(b"c"));
    assert!(!r.contains(b"d"));
    assert!(!r.contains(b"e"));
}

#[test]
fn excluded_lower_and_included_upper_bound() {
    let r = range(Bound::Excluded(b"b"), Bound::Included(b"d"));
    assert!(!r.contains(b"b"));
    assert!(r.contains(b"b\0"));
    assert!(r.contains(b"d"));
    assert!(!r.contains(b"d\0"));
}

#[test]
fn unbounded_ends_take_every_key_on_that_side() {
    let lower_open = range(Bound::Unbounded, Bound::Excluded(b"c"));
    assert!(lower_open.contains(b""));
    assert!(lower_open.contains(b"b"));
    assert!(!lower_open.contains(b"c"));

    let upper_open = range(Bound::Included(b"c"), Bound::Unbounded);
    assert!(!upper_open.contains(b"b"));
    assert!(upper_open.contains(b"c"));
    assert!(upper_open.contains(&[0xff; 8]));

    let all = range(Bound::Unbounded, Bound::Unbounded);
    assert!(all.contains(b""));
    assert!(all.contains(b"anything"));
}

#[test]
fn equal_included_bounds_hold_exactly_one_key() {
    let r = range(Bound::Included(b"k"), Bound::Included(b"k"));
    assert!(r.contains(b"k"));
    assert!(!r.contains(b"j"));
    assert!(!r.contains(b"k\0"));
}

/// The record matches the standard library's bound semantics on a grid of single-byte keys.
#[test]
fn matches_std_range_semantics_on_a_grid() {
    let ends = [
        Bound::Unbounded,
        Bound::Included(vec![1u8]),
        Bound::Excluded(vec![1u8]),
        Bound::Included(vec![3u8]),
        Bound::Excluded(vec![3u8]),
    ];
    for lo in &ends {
        for hi in &ends {
            let r = RangeRead::new(
                lo.as_ref().map(Vec::as_slice),
                hi.as_ref().map(Vec::as_slice),
            );
            for k in 0u8..6 {
                let key = vec![k];
                let expected = (lo.clone(), hi.clone()).contains(&key);
                assert_eq!(r.contains(&key), expected, "lo {lo:?} hi {hi:?} key {k}");
            }
        }
    }
}
