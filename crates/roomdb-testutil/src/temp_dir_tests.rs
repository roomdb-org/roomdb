use super::TempDir;

#[test]
fn creates_an_empty_directory() {
    let dir = TempDir::new().unwrap();
    assert!(dir.path().is_dir());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn each_directory_gets_its_own_path() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    assert_ne!(a.path(), b.path());
}

#[test]
fn drop_removes_the_directory_and_its_contents() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("data");
    std::fs::write(&file, b"x").unwrap();
    let root = dir.path().to_path_buf();
    drop(dir);
    assert!(!root.exists());
    assert!(!file.exists());
}
