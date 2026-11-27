pub(crate) struct DropFlags {
    pub(crate) cascade: bool,
    pub(crate) restrict: bool,
    pub(crate) purge: bool,
    pub(crate) temporary: bool,
    pub(crate) on_table: bool,
}
