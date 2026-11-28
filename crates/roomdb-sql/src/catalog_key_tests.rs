use super::*;
use proptest::prelude::*;
use roomdb_storage::keyenc::{encode_i64, encode_text};

#[test]
fn table_and_index_keys_live_under_the_reserved_byte() {
    assert_eq!(table_key("t")[0], CATALOG_PREFIX);
    assert_eq!(index_key("t")[0], CATALOG_PREFIX);
    assert_eq!(
        table_key("users"),
        [&[CATALOG_PREFIX, b't'][..], b"users"].concat()
    );
    assert_eq!(
        index_key("users"),
        [&[CATALOG_PREFIX, b'i'][..], b"users"].concat()
    );
}

#[test]
fn a_table_and_an_index_with_the_same_name_have_different_keys() {
    assert_ne!(table_key("same"), index_key("same"));
}

#[test]
fn user_keys_starting_with_the_reserved_byte_are_refused() {
    assert!(matches!(
        check_user_key(&[0xff]),
        Err(CatalogError::ReservedKey)
    ));
    assert!(matches!(
        check_user_key(&table_key("users")),
        Err(CatalogError::ReservedKey)
    ));
    assert!(matches!(
        check_user_key(&[0xff, 0x00, 0x01]),
        Err(CatalogError::ReservedKey)
    ));
}

#[test]
fn user_keys_that_do_not_start_with_the_reserved_byte_are_accepted() {
    assert!(check_user_key(&[]).is_ok());
    assert!(check_user_key(&[0x00]).is_ok());
    assert!(check_user_key(&[0xfe, 0xff]).is_ok());
    assert!(check_user_key(b"plain").is_ok());
}

#[test]
fn null_keyenc_encodings_start_with_zero() {
    assert_eq!(encode_i64(None)[0], 0x00);
    assert_eq!(encode_text(None)[0], 0x00);
}

proptest! {
    /// The encodings never start with the reserved byte, so keys built from them cannot collide
    /// with catalog keys, whatever the value.
    #[test]
    fn keyenc_keys_never_start_with_the_reserved_byte(
        int in proptest::option::of(any::<i64>()),
        text in proptest::option::of("\\PC{0,24}"),
    ) {
        let mut key = encode_i64(int);
        key.extend(encode_text(text.as_deref()));
        prop_assert!(key[0] != CATALOG_PREFIX);
        prop_assert!(check_user_key(&key).is_ok());
    }
}

proptest! {
    /// The rule is the first byte alone: `check_user_key` refuses exactly the keys that start with
    /// the reserved byte, whatever the rest of the key holds.
    #[test]
    fn check_user_key_refuses_exactly_the_keys_that_start_with_the_reserved_byte(
        key in proptest::collection::vec(any::<u8>(), 0..32),
    ) {
        let reserved = key.first() == Some(&CATALOG_PREFIX);
        prop_assert_eq!(check_user_key(&key).is_err(), reserved);
        if reserved {
            prop_assert!(matches!(check_user_key(&key), Err(CatalogError::ReservedKey)));
        }
    }
}
