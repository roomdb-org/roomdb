/// `DROP TABLE [IF EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTable {
    /// `IF EXISTS` was given.
    pub if_exists: bool,
    /// Table name.
    pub name: String,
}
