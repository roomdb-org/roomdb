/// `DROP INDEX [IF EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropIndex {
    /// `IF EXISTS` was given.
    pub if_exists: bool,
    /// Index name.
    pub name: String,
}
