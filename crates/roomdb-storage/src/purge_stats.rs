/// What a purge reclaimed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PurgeStats {
    /// Superseded versions that no snapshot can reach any more.
    pub versions_cut: usize,
    /// Keys whose newest version was a tombstone visible to everyone.
    pub keys_removed: usize,
    /// Undo pages that held no reachable record.
    pub undo_pages_freed: usize,
    /// Commit-status entries that no reachable version refers to any more.
    pub commits_forgotten: usize,
}
