//! Tests for the group's leader and waiters, driven directly on a simulated log.

use roomdb_common::{Vfs, VfsFile};
use roomdb_sim::SimVfs;

use super::GroupCommit;

type Log = <SimVfs as Vfs>::File;

/// A group over two log files, with `bytes` written to the first and recorded as appended.
/// Returns the group and the simulator, which counts syncs.
fn group_with_appended(bytes: u64) -> (GroupCommit<Log>, SimVfs) {
    let vfs = SimVfs::new();
    let mut first = vfs.create("log-a").unwrap();
    vfs.create("log-b").unwrap();
    vfs.sync_dir(".").unwrap();
    first.write_at(&vec![7u8; bytes as usize], 0).unwrap();
    let syncs = [vfs.open("log-a").unwrap(), vfs.open("log-b").unwrap()];
    let group = GroupCommit::new(syncs, 0, 0);
    group.note_appended(bytes);
    (group, vfs)
}

#[test]
fn waiters_for_one_appended_log_share_one_sync() {
    let (group, vfs) = group_with_appended(30);
    let before = vfs.syncs();
    group.wait_durable(10).unwrap();
    group.wait_durable(20).unwrap();
    group.wait_durable(30).unwrap();
    assert_eq!(
        vfs.syncs() - before,
        1,
        "the first leader's sync covers every record"
    );
    assert_eq!(group.durable(), 30);
}

#[test]
fn a_wait_below_the_durable_point_does_not_sync() {
    let (group, vfs) = group_with_appended(30);
    group.wait_durable(30).unwrap();
    let before = vfs.syncs();
    group.wait_durable(5).unwrap();
    assert_eq!(vfs.syncs(), before);
}

#[test]
fn a_failed_sync_is_sticky() {
    let (group, vfs) = group_with_appended(30);
    vfs.fail_after(0);
    assert!(group.wait_durable(30).is_err());
    vfs.clear_fault();
    assert!(
        group.check().is_err(),
        "after a failed sync the group refuses commits"
    );
    assert!(
        group.wait_durable(1).is_err(),
        "a wait that was not yet satisfied fails even after the fault clears"
    );
    assert_eq!(
        group.durable(),
        0,
        "nothing is reported durable after a failed sync"
    );
}
