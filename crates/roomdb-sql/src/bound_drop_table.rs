/// A bound `DROP TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundDropTable {
    /// The table name.
    pub name: String,
    /// The table is in the catalog. When it is not, the statement does nothing (only allowed with
    /// `IF EXISTS`).
    pub exists: bool,
}
