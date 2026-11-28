/// Outcome of a physical removal below some node.
pub(crate) struct Removal {
    pub(crate) found: bool,
    /// The node freed its own page because it became empty.
    pub(crate) empty: bool,
}
