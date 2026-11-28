/// What a vacuum did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VacuumStats {
    /// Pages in the file before the vacuum, as the header counted them.
    pub pages_before: u64,
    /// Pages the header counts after the vacuum. Every page below this is in use, so the
    /// file can be cut to this length. The cut itself waits for a checkpoint that a
    /// reader in another process does not hold back (see `Database::vacuum`).
    pub pages_after: u64,
    /// In-use pages moved from the end of the file into holes below it.
    pub pages_moved: u64,
}
