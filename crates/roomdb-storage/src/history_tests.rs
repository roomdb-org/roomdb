//! Hand-built histories, each with a known verdict.

use super::*;

/// Write skew: each transaction reads both keys and writes one of them.
fn write_skew(level: Isolation) -> History {
    let mut h = History::default();
    let t1 = h.begin(level);
    let t2 = h.begin(level);
    h.read(t1, b"x", None);
    h.read(t1, b"y", None);
    h.read(t2, b"x", None);
    h.read(t2, b"y", None);
    h.write(t1, b"x");
    h.write(t2, b"y");
    h.commit(t1);
    h.commit(t2);
    h
}

#[test]
fn write_skew_among_serializable_transactions_is_a_cycle() {
    assert!(matches!(
        write_skew(Isolation::Serializable).check(),
        Err(Anomaly::Cycle {
            level: Isolation::Serializable,
            ..
        })
    ));
}

#[test]
fn write_skew_under_snapshot_isolation_is_allowed() {
    assert_eq!(write_skew(Isolation::Snapshot).check(), Ok(()));
}

#[test]
fn lost_update_under_snapshot_isolation_is_a_single_anti_dependency() {
    let mut h = History::default();
    let t1 = h.begin(Isolation::Snapshot);
    let t2 = h.begin(Isolation::Snapshot);
    h.read(t1, b"x", None);
    h.read(t2, b"x", None);
    h.write(t1, b"x");
    h.write(t2, b"x");
    h.commit(t1);
    h.commit(t2);
    assert!(matches!(
        h.check(),
        Err(Anomaly::SingleAntiDependency {
            level: Isolation::Snapshot,
            ..
        })
    ));
}

#[test]
fn reading_another_transactions_uncommitted_write_is_a_view_mismatch() {
    let mut h = History::default();
    let writer = h.begin(Isolation::ReadCommitted);
    let reader = h.begin(Isolation::ReadCommitted);
    h.write(writer, b"x");
    h.read(reader, b"x", Some(writer));
    h.commit(reader);
    h.commit(writer);
    assert_eq!(
        h.check(),
        Err(Anomaly::ViewMismatch {
            reader,
            key: b"x".to_vec(),
            expected: None,
            observed: Some(writer),
        })
    );
}

#[test]
fn a_snapshot_read_of_a_later_commit_is_a_view_mismatch() {
    let mut h = History::default();
    let writer = h.begin(Isolation::Snapshot);
    let reader = h.begin(Isolation::Snapshot);
    h.write(writer, b"x");
    h.commit(writer);
    h.read(reader, b"x", Some(writer));
    h.commit(reader);
    assert!(matches!(h.check(), Err(Anomaly::ViewMismatch { .. })));
}

#[test]
fn read_committed_write_skew_has_no_write_dependency_cycle() {
    assert_eq!(write_skew(Isolation::ReadCommitted).check(), Ok(()));
}

#[test]
fn a_transaction_reading_its_own_write_adds_no_dependency() {
    let mut h = History::default();
    let t = h.begin(Isolation::Serializable);
    h.write(t, b"x");
    h.read(t, b"x", Some(t));
    h.commit(t);
    assert_eq!(h.check(), Ok(()));
}

#[test]
fn aborted_transactions_are_not_a_source_of_values() {
    let mut h = History::default();
    let writer = h.begin(Isolation::Serializable);
    let reader = h.begin(Isolation::Serializable);
    h.write(writer, b"x");
    h.abort(writer);
    h.read(reader, b"x", Some(writer));
    h.commit(reader);
    assert!(matches!(h.check(), Err(Anomaly::ViewMismatch { .. })));
}
