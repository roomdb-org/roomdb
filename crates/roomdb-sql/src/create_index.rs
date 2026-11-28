/// `CREATE INDEX name ON table (columns)`. The index name is required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateIndex {
    /// `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// `UNIQUE` was given.
    pub unique: bool,
    /// Index name.
    pub name: String,
    /// Indexed table.
    pub table: String,
    /// Indexed columns, in order. Each is a plain column name.
    pub columns: Vec<String>,
}
