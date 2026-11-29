use super::parent_dir;

#[test]
fn forward_slash_gives_the_directory() {
    assert_eq!(parent_dir("data/x.db"), "data");
    assert_eq!(parent_dir("a/b/x.db"), "a/b");
}

#[test]
fn bare_name_gives_dot() {
    assert_eq!(parent_dir("x.db"), ".");
    assert_eq!(parent_dir(""), ".");
}

#[test]
fn root_gives_slash() {
    assert_eq!(parent_dir("/x"), "/");
    assert_eq!(parent_dir("//x"), "/");
}

#[test]
fn backslash_gives_the_directory() {
    assert_eq!(parent_dir(r"C:\data\x.db"), r"C:\data");
}

#[test]
fn drive_root_keeps_its_separator() {
    assert_eq!(parent_dir(r"C:\x.db"), r"C:\");
    assert_eq!(parent_dir("C:/x.db"), "C:/");
}

#[test]
fn mixed_separators_split_on_the_last_one() {
    assert_eq!(parent_dir(r"C:\data/x.db"), r"C:\data");
    assert_eq!(parent_dir(r"C:/data\x.db"), "C:/data");
    assert_eq!(parent_dir(r"a/b\c.db"), "a/b");
}

#[test]
fn odd_inputs_do_not_panic() {
    for path in ["/", "\\", "C:", "é/x", "日本語\\x", "\\\\server\\share\\x"] {
        let _ = parent_dir(path);
    }
    assert_eq!(parent_dir("é/x"), "é");
    assert_eq!(parent_dir("日本語\\x"), "日本語");
}
