/// Directory that holds `path`, for syncing its entries.
///
/// Both `/` and `\` count as separators, on every platform, so the result does not depend on
/// the host OS. A root or drive root keeps its separator: `/x` gives `/`, `C:\x.db` gives `C:\`.
/// A path with no separator gives `.`. Only the separator bytes are sliced on, and those are
/// ASCII, so the function never splits a character and never panics.
pub(crate) fn parent_dir(path: &str) -> &str {
    let Some(i) = path.rfind(['/', '\\']) else {
        return ".";
    };
    let prefix = &path[..i];
    let bytes = prefix.as_bytes();
    let drive_root = bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if prefix.is_empty() || drive_root {
        &path[..=i]
    } else {
        prefix
    }
}

#[cfg(test)]
#[path = "parent_dir_tests.rs"]
mod tests;
