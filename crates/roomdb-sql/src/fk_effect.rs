use crate::value::Value;

/// What a change to a referenced key does to the rows that reference it.
///
/// `Refuse` is the outcome of NO ACTION and RESTRICT: the statement fails if the key is gone at its
/// end and a row still references it. `Delete`, `SetNull`, `SetDefault` and `Follow` are the
/// cascading actions.
/// `Follow` carries the new key of the parent row, which the referencing rows take over.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FkEffect {
    /// NO ACTION or RESTRICT.
    Refuse,
    /// ON DELETE CASCADE: the referencing rows are deleted.
    Delete,
    /// ON DELETE SET NULL, or ON UPDATE SET NULL: the referencing columns become NULL.
    SetNull,
    /// ON DELETE SET DEFAULT, or ON UPDATE SET DEFAULT: the referencing columns take their column
    /// defaults, and NULL where a column has none.
    SetDefault,
    /// ON UPDATE CASCADE: the referencing columns take this key, the parent row's new key.
    Follow(Vec<Value>),
}
