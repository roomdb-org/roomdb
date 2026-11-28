use super::*;
use roomdb_sim::SimVfs;

fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, "db", 4096, 8).unwrap()
}

#[test]
fn a_key_starting_with_the_catalog_byte_is_refused_before_any_write() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let mut writes = RowWrites::new();
    writes.put(vec![0x00, 0x01], b"ok".to_vec());
    writes.put(vec![0xFF, b't', b'x'], b"bad".to_vec());
    let error = writes.apply(&mut tree, txn).unwrap_err();
    assert!(matches!(error, RowError::ReservedKey));
    assert!(
        tree.get(txn, &[0x00, 0x01]).unwrap().is_none(),
        "nothing written"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn a_reserved_key_in_a_delete_is_refused_too() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let mut writes = RowWrites::new();
    writes.delete(vec![0xFF]);
    assert!(matches!(
        writes.apply(&mut tree, txn),
        Err(RowError::ReservedKey)
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn an_oversized_key_is_named_and_nothing_is_written() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let max = tree.max_key_len();
    let txn = tree.begin().unwrap();
    let mut writes = RowWrites::new();
    writes.put(vec![0x00; 4], b"ok".to_vec());
    writes.put(vec![0x00; max + 1], b"big".to_vec());
    match writes.apply(&mut tree, txn) {
        Err(RowError::KeyTooLarge { len, max: m }) => {
            assert_eq!(len, max + 1);
            assert_eq!(m, max);
        }
        other => panic!("expected KeyTooLarge, got {other:?}"),
    }
    assert!(tree.get(txn, &[0x00; 4]).unwrap().is_none());
    tree.rollback(txn).unwrap();
}

#[test]
fn applied_deletes_run_before_puts_and_both_land() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    tree.put(txn, b"k", b"old").unwrap();
    let mut writes = RowWrites::new();
    writes.delete(b"k".to_vec());
    writes.put(b"j".to_vec(), b"new".to_vec());
    writes.apply(&mut tree, txn).unwrap();
    assert!(tree.get(txn, b"k").unwrap().is_none());
    assert_eq!(tree.get(txn, b"j").unwrap().unwrap(), b"new".to_vec());
    tree.commit(txn).unwrap();
}
