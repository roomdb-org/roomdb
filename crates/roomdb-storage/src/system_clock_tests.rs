use roomdb_common::{Vfs, VfsFile};

mod os_backend {
    use super::*;
    use crate::os_vfs::OsVfs;

    #[test]
    fn monotonic_clock_is_shared_and_never_goes_back() {
        let dir = roomdb_testutil::TempDir::new().unwrap();
        let path = dir.path().join("clock.roomdb");
        std::fs::write(&path, b"x").unwrap();
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        let a = vfs.open(p).unwrap();
        let b = vfs.open(p).unwrap();
        let first = a.monotonic_nanos();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let second = b.monotonic_nanos();
        assert!(
            second >= first + 4_000_000,
            "clock did not advance: {first} -> {second}"
        );
    }
}
