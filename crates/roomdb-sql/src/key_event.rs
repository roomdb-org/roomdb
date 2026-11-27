use crate::bound_foreign_key::BoundForeignKey;
use crate::fk_effect::FkEffect;
use crate::value::Value;

/// A referenced key that a statement changed, with the foreign key that references it and what the
/// change does to the referencing rows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeyEvent {
    /// The referencing table.
    pub(crate) child: String,
    /// The foreign key, which references the table that changed.
    pub(crate) foreign_key: BoundForeignKey,
    /// The key before the change, in the order of the foreign key's referenced columns.
    pub(crate) key: Vec<Value>,
    /// What the change does to the referencing rows.
    pub(crate) effect: FkEffect,
}
