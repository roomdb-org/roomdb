use roomdb_sim::SimVfs;

use crate::BTree;
use crate::btree::tests::*;

mod tuple_headers {
    use super::*;

    #[test]
    fn each_write_records_its_transaction_and_reads_return_payloads() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let a = tree.begin().unwrap();
        tree.put(a, b"k", b"first").unwrap();
        tree.commit(a).unwrap();
        assert_eq!(tree.writer_of(b"k").unwrap(), Some(a));

        let b = tree.begin().unwrap();
        tree.put(b, b"k", b"second").unwrap();
        assert_eq!(tree.writer_of(b"k").unwrap(), Some(b));
        tree.commit(b).unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"second".to_vec())]
        );
        assert_eq!(tree.writer_of(b"absent").unwrap(), None);
    }

    #[test]
    fn largest_entries_still_split_into_pages() {
        // Header adds 17 bytes per entry. Two largest entries (key 512, value 1024,
        // header 17) must still fit one page after a split, so inserts keep working.
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 4).unwrap();
        let t = tree.begin().unwrap();
        for i in 0..60u32 {
            let mut k = vec![0u8; 512];
            k[..4].copy_from_slice(&i.to_be_bytes());
            tree.put(t, &k, &[i as u8; 1024]).unwrap();
        }
        tree.commit(t).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.entries().unwrap().len(), 60);
    }
}
