use super::*;

#[test]
fn every_stored_key_starts_with_the_prefix_and_keeps_the_user_bytes() {
    assert_eq!(stored_key(b""), vec![0x01]);
    assert_eq!(
        stored_key(&[0x00, 0x00, 0x00, 0x01]),
        vec![0x01, 0x00, 0x00, 0x00, 0x01]
    );
    assert_eq!(stored_key(&[0xff]), vec![0x01, 0xff]);
    assert_eq!(stored_key(&[0x01]), vec![0x01, 0x01]);
}

#[test]
fn the_user_limit_is_one_byte_below_the_stored_limit() {
    assert_eq!(max_user_key_len(1024), 1023);
    assert_eq!(max_user_key_len(0), 0);
}

#[test]
fn a_user_key_at_the_limit_is_accepted_and_one_byte_more_is_refused() {
    assert!(check_user_key_len(&[0; 1023], 1023).is_ok());
    let err = check_user_key_len(&[0; 1024], 1023).unwrap_err();
    assert!(
        matches!(
            err,
            Error::KeyTooLarge {
                len: 1024,
                max: 1023
            }
        ),
        "got {err:?}"
    );
}
