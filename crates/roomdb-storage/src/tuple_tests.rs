use super::*;

#[test]
fn round_trips_header_and_payload() {
    let header = TupleHeader {
        writer: 42,
        tombstone: true,
        undo: 7,
        overflow: 0,
    };
    let stored = encode(header, b"payload");
    assert_eq!(stored.len(), HEADER_LEN + 7);
    let (decoded, payload) = decode(&stored).unwrap();
    assert_eq!(decoded, header);
    assert_eq!(payload, b"payload");
}

#[test]
fn rejects_short_or_malformed_input() {
    assert!(decode(&[0u8; 5]).is_err());
    let mut bad = encode(
        TupleHeader {
            writer: 1,
            tombstone: false,
            undo: 0,
            overflow: 0,
        },
        b"",
    );
    bad[8] = 9;
    assert!(decode(&bad).is_err());
}

#[test]
fn empty_payload_is_allowed() {
    let stored = encode(
        TupleHeader {
            writer: 3,
            tombstone: false,
            undo: 0,
            overflow: 0,
        },
        b"",
    );
    let (_, payload) = decode(&stored).unwrap();
    assert!(payload.is_empty());
}
