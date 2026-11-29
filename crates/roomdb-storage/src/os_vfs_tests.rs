use roomdb_common::Error;

use crate::BTree;
use crate::btree::tests::*;

mod os_backend {
    use super::*;
    use crate::os_vfs::OsVfs;

    #[test]
    fn round_trips_through_the_real_file_system() {
        let dir = roomdb_testutil::TempDir::new().unwrap();
        let path = dir.path().join("db.roomdb");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, 8192, 16).unwrap();
            let t = tree.begin().unwrap();
            for i in 0..2000u32 {
                tree.put(t, &i.to_be_bytes(), &[i as u8; 64]).unwrap();
            }
            tree.commit(t).unwrap();
            tree.checkpoint().unwrap();
        }
        let mut tree = BTree::open(&vfs, p, 16).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.entries().unwrap().len(), 2000);
        let t = tree.begin().unwrap();
        assert_eq!(
            tree.get(t, &7u32.to_be_bytes()).unwrap(),
            Some(vec![7u8; 64])
        );
        tree.commit(t).unwrap();
    }

    #[test]
    fn committed_work_survives_reopen_without_a_checkpoint() {
        let dir = roomdb_testutil::TempDir::new().unwrap();
        let path = dir.path().join("db.roomdb");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, PAGE, 8).unwrap();
            let t = tree.begin().unwrap();
            tree.put(t, b"k", b"v").unwrap();
            tree.commit(t).unwrap();
        }
        let mut tree = BTree::open(&vfs, p, 8).unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"v".to_vec())]
        );
    }

    #[test]
    fn corrupted_page_is_reported_not_returned() {
        let dir = roomdb_testutil::TempDir::new().unwrap();
        let path = dir.path().join("db.roomdb");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, PAGE, 8).unwrap();
            let t = tree.begin().unwrap();
            tree.put(t, b"k", b"v").unwrap();
            tree.commit(t).unwrap();
            tree.checkpoint().unwrap();
        }
        // Page 1 is the root leaf and starts at offset `PAGE`. Flip one bit in its body.
        // The checkpoint is recent, so recovery does not rewrite page 1 from the log.
        let mut bytes = std::fs::read(p).unwrap();
        bytes[PAGE as usize + 40] ^= 0x01;
        std::fs::write(p, bytes).unwrap();

        let mut tree = BTree::open(&vfs, p, 8).unwrap();
        let t = tree.begin().unwrap();
        assert!(matches!(tree.get(t, b"k"), Err(Error::Corrupt(_))));
    }
}
