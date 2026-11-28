use super::*;
use crate::btree::BTree;
use roomdb_sim::SimVfs;

#[test]
fn a_page_keeps_its_header_and_the_rest_is_data() {
    assert_eq!(capacity(4096), 4096 - DATA_AT);
    assert_eq!(capacity(65536), 65536 - DATA_AT);
}

#[test]
fn a_value_spanning_several_pages_reads_back_exactly() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 8).unwrap();
    let value: Vec<u8> = (0..3 * capacity(4096) + 17)
        .map(|i| (i % 251) as u8)
        .collect();
    let t = tree.begin().unwrap();
    tree.put(t, b"big", &value).unwrap();
    tree.commit(t).unwrap();
    let r = tree.begin().unwrap();
    assert_eq!(tree.get(r, b"big").unwrap(), Some(value));
    tree.commit(r).unwrap();
    tree.check().unwrap();
}
