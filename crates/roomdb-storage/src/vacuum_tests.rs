use super::*;

#[test]
fn the_highest_pages_fill_the_lowest_holes() {
    let moves = plan_moves(&[2, 3, 4], &[9, 8, 5]);
    assert_eq!(moves, BTreeMap::from([(9, 2), (8, 3), (5, 4)]));
}

#[test]
fn nothing_moves_when_every_page_is_below_the_lowest_hole() {
    assert!(plan_moves(&[7, 8], &[3, 2, 1]).is_empty());
}

#[test]
fn pairing_stops_at_the_first_hole_above_its_page() {
    // Page 7 takes hole 2. Hole 6 is above page 5, so no more moves.
    assert_eq!(plan_moves(&[2, 6], &[7, 5]), BTreeMap::from([(7, 2)]));
}

#[test]
fn a_tuple_keeps_its_length_and_only_its_two_pointers_change() {
    let mut bytes = vec![0u8; TUPLE_HEADER_LEN + 3];
    bytes[TUPLE_UNDO_AT..TUPLE_UNDO_AT + 8]
        .copy_from_slice(&(6 * UNDO_PTR_SCALE + 40).to_le_bytes());
    bytes[TUPLE_OVERFLOW_AT..TUPLE_OVERFLOW_AT + 8].copy_from_slice(&9u64.to_le_bytes());
    bytes[TUPLE_HEADER_LEN..].copy_from_slice(b"abc");
    relocate_tuple(&mut bytes, &BTreeMap::from([(6, 2), (9, 4)])).unwrap();
    assert_eq!(u64_at(&bytes, TUPLE_UNDO_AT), 2 * UNDO_PTR_SCALE + 40);
    assert_eq!(u64_at(&bytes, TUPLE_OVERFLOW_AT), 4);
    assert_eq!(bytes.len(), TUPLE_HEADER_LEN + 3);
    assert_eq!(&bytes[TUPLE_HEADER_LEN..], b"abc");
}

#[test]
fn a_zero_pointer_is_left_alone() {
    let mut bytes = vec![0u8; TUPLE_HEADER_LEN];
    relocate_tuple(&mut bytes, &BTreeMap::from([(0, 5)])).unwrap();
    assert_eq!(bytes, vec![0u8; TUPLE_HEADER_LEN]);
}

#[test]
fn a_stored_value_shorter_than_its_header_is_refused() {
    assert!(relocate_tuple(&mut [0u8; 10], &BTreeMap::new()).is_err());
}
