use super::*;

fn is_corrupt(error: &CatalogError) -> bool {
    matches!(
        error,
        CatalogError::Storage(roomdb_common::Error::Corrupt(_))
    )
}

#[test]
fn reads_fields_in_order_and_finishes_at_the_end() {
    let mut bytes = vec![7];
    bytes.extend_from_slice(&3u32.to_be_bytes());
    bytes.extend_from_slice(b"abc");
    let mut reader = CatalogReader::new(&bytes);
    assert_eq!(reader.u8().unwrap(), 7);
    assert_eq!(reader.string().unwrap(), "abc");
    reader.finish().unwrap();
}

#[test]
fn trailing_bytes_are_refused() {
    let mut reader = CatalogReader::new(&[1, 2]);
    assert_eq!(reader.u8().unwrap(), 1);
    assert!(is_corrupt(&reader.finish().unwrap_err()));
}

#[test]
fn a_read_past_the_end_is_corrupt_not_a_panic() {
    let mut reader = CatalogReader::new(&[0, 0]);
    assert!(is_corrupt(&reader.u32().unwrap_err()));
}

#[test]
fn a_string_length_larger_than_the_row_is_corrupt() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&u32::MAX.to_be_bytes());
    bytes.extend_from_slice(b"short");
    let mut reader = CatalogReader::new(&bytes);
    assert!(is_corrupt(&reader.string().unwrap_err()));
}

#[test]
fn a_name_that_is_not_utf8_is_corrupt() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&2u32.to_be_bytes());
    bytes.extend_from_slice(&[0xff, 0xfe]);
    let mut reader = CatalogReader::new(&bytes);
    assert!(is_corrupt(&reader.string().unwrap_err()));
}
