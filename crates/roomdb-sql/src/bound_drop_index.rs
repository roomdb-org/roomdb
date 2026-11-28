/// A bound `DROP INDEX`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundDropIndex {
    /// The index name.
    pub name: String,
    /// The index is in the catalog. When it is not, the statement does nothing (only allowed with
    /// `IF EXISTS`).
    pub exists: bool,
}
