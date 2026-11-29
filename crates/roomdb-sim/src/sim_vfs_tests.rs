use crate::*;
use roomdb_common::{Vfs, VfsFile};

fn read_all(f: &SimFile) -> Vec<u8> {
    let mut buf = vec![0u8; f.size().unwrap() as usize];
    f.read_at(&mut buf, 0).unwrap();
    buf
}

#[test]
fn unsynced_write_is_lost_on_crash() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("a").unwrap();
    vfs.sync_dir(".").unwrap();
    f.write_at(b"hello", 0).unwrap();
    vfs.crash(CrashMode::DropUnsynced);
    let f = vfs.open("a").unwrap();
    assert_eq!(read_all(&f), b"");
}

#[test]
fn synced_write_survives_crash() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("a").unwrap();
    vfs.sync_dir(".").unwrap();
    f.write_at(b"hello", 0).unwrap();
    f.sync().unwrap();
    f.write_at(b"XX", 0).unwrap();
    vfs.crash(CrashMode::DropUnsynced);
    assert_eq!(read_all(&vfs.open("a").unwrap()), b"hello");
}

#[test]
fn created_file_needs_sync_dir_to_survive() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("kept").unwrap();
    f.write_at(b"x", 0).unwrap();
    f.sync().unwrap();
    vfs.crash(CrashMode::DropUnsynced);
    assert!(!vfs.exists("kept").unwrap());

    let mut f = vfs.create("kept").unwrap();
    f.write_at(b"x", 0).unwrap();
    f.sync().unwrap();
    vfs.sync_dir(".").unwrap();
    vfs.crash(CrashMode::DropUnsynced);
    assert_eq!(read_all(&vfs.open("kept").unwrap()), b"x");
}

#[test]
fn removed_file_reappears_until_sync_dir() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("gone").unwrap();
    f.write_at(b"data", 0).unwrap();
    f.sync().unwrap();
    vfs.sync_dir(".").unwrap();
    vfs.remove("gone").unwrap();
    vfs.crash(CrashMode::DropUnsynced);
    assert_eq!(read_all(&vfs.open("gone").unwrap()), b"data");

    vfs.remove("gone").unwrap();
    vfs.sync_dir(".").unwrap();
    vfs.crash(CrashMode::DropUnsynced);
    assert!(!vfs.exists("gone").unwrap());
}

#[test]
fn random_crash_keeps_a_subset_and_replays_from_seed() {
    let run = |seed| {
        let vfs = SimVfs::new();
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir(".").unwrap();
        f.write_at(&[0u8; 64], 0).unwrap();
        f.sync().unwrap();
        for i in 0..64u64 {
            f.write_at(&[1u8], i).unwrap();
        }
        vfs.crash(CrashMode::KeepRandom(seed));
        read_all(&vfs.open("a").unwrap())
    };
    let first = run(7);
    assert_eq!(first, run(7), "same seed must replay identically");
    assert!(first.iter().all(|&b| b <= 1));
    assert!(
        first.contains(&1) && first.contains(&0),
        "a subset should survive"
    );
    assert_ne!(first, run(8), "different seeds should differ");
}

#[test]
fn torn_crash_leaves_some_prefix_of_each_unsynced_write() {
    let old = b"XXXX";
    let new = b"abcdef";
    for seed in 0..200 {
        let vfs = SimVfs::new();
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir(".").unwrap();
        f.write_at(old, 0).unwrap();
        f.sync().unwrap();
        f.write_at(new, 0).unwrap();
        vfs.crash(CrashMode::Torn(seed));
        let result = read_all(&vfs.open("a").unwrap());
        // The result must equal the old bytes with some prefix of `new` applied.
        let explained = (0..=new.len()).any(|n| {
            let mut expected = old.to_vec();
            if n > 0 {
                if expected.len() < n {
                    expected.resize(n, 0);
                }
                expected[..n].copy_from_slice(&new[..n]);
            }
            expected == result
        });
        assert!(explained, "seed {seed} produced {result:?}");
    }
}

#[test]
fn armed_fault_fails_every_mutation_after_n_and_crash_disarms_it() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("a").unwrap();
    vfs.sync_dir(".").unwrap();
    let before = vfs.mutating_ops();
    vfs.fail_after(2);
    f.write_at(b"ok", 0).unwrap();
    f.sync().unwrap();
    assert_eq!(vfs.mutating_ops() - before, 2);
    assert!(
        f.write_at(b"no", 2).is_err(),
        "the third mutation must fail"
    );
    assert!(f.sync().is_err(), "a failure is sticky");
    assert_eq!(read_all(&f), b"ok", "a failed write changes nothing");
    assert_eq!(
        vfs.mutating_ops() - before,
        2,
        "failed operations are not counted"
    );
    vfs.crash(CrashMode::DropUnsynced);
    let mut f = vfs.open("a").unwrap();
    f.write_at(b"fine", 0).unwrap();
    assert_eq!(vfs.mutating_ops() - before, 3);
}

#[test]
fn read_past_end_is_unexpected_eof() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("a").unwrap();
    f.write_at(b"ab", 0).unwrap();
    let mut buf = [0u8; 4];
    let err = f.read_at(&mut buf, 0).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn failed_sync_makes_nothing_durable() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("a").unwrap();
    vfs.sync_dir(".").unwrap();
    f.write_at(b"hello", 0).unwrap();
    vfs.fail_next_sync();
    let error = f.sync().unwrap_err();
    assert!(error.to_string().contains("injected fault"), "{error}");
    vfs.crash(CrashMode::DropUnsynced);
    let f = vfs.open("a").unwrap();
    assert_eq!(read_all(&f), b"");
}

#[test]
fn sync_fault_fails_one_sync_then_disarms_and_leaves_writes_pending() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("a").unwrap();
    vfs.sync_dir(".").unwrap();
    f.write_at(b"hello", 0).unwrap();
    vfs.fail_next_sync();
    assert!(f.sync().is_err());
    // Writes still succeed, because the fault covers only syncs. The next sync makes all of them
    // durable, which shows the failed sync left them pending.
    f.write_at(b"!", 5).unwrap();
    f.sync().unwrap();
    vfs.crash(CrashMode::DropUnsynced);
    let f = vfs.open("a").unwrap();
    assert_eq!(read_all(&f), b"hello!");
}

#[test]
fn crash_disarms_an_armed_sync_fault() {
    let vfs = SimVfs::new();
    drop(vfs.create("a").unwrap());
    vfs.sync_dir(".").unwrap();
    vfs.fail_next_sync();
    vfs.crash(CrashMode::DropUnsynced);
    let mut f = vfs.open("a").unwrap();
    f.write_at(b"x", 0).unwrap();
    f.sync().unwrap();
}
