use super::*;
use roomdb_sim::SimVfs;

#[test]
fn successor_increments_the_last_byte_that_can_be_incremented() {
    assert_eq!(prefix_successor(&[0, 0, 0, 1]), Some(vec![0, 0, 0, 2]));
    assert_eq!(prefix_successor(&[0, 0, 0, 0xFF]), Some(vec![0, 0, 1]));
    assert_eq!(prefix_successor(&[0xFF, 0xFF]), None);
    assert_eq!(prefix_successor(&[]), None);
}

#[test]
fn a_prefix_range_holds_exactly_the_keys_that_start_with_it() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 8).unwrap();
    let txn = tree.begin().unwrap();
    for key in [
        vec![0, 0, 0, 1],
        vec![0, 0, 0, 1, 9],
        vec![0, 0, 0, 2],
        vec![0, 0, 0, 0xFF, 1],
        vec![0, 0, 1, 0],
    ] {
        tree.put(txn, &key, b"v").unwrap();
    }
    let found = entries_with_prefix(&mut tree, txn, &id_prefix(1)).unwrap();
    let keys: Vec<Vec<u8>> = found.into_iter().map(|(key, _)| key).collect();
    assert_eq!(keys, vec![vec![0, 0, 0, 1], vec![0, 0, 0, 1, 9]]);
    tree.commit(txn).unwrap();
}
