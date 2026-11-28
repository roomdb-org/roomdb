//! The statement-end checks of FOREIGN KEY and CHECK constraints, and the foreign key actions.
//!
//! The executor passes in the rows that a statement wrote, as [`RowChange`]s. The checks run after
//! the statement's own writes, and they judge the state that the statement leaves. Three things
//! happen, in this order:
//!
//! 1. **Cascades.** Each changed referenced key (a deleted row, or a row whose referenced columns
//!    changed) and each foreign key that references it give one [`KeyEvent`]. An ON DELETE or ON
//!    UPDATE CASCADE, SET NULL or SET DEFAULT acts on the referencing rows. The rows that
//!    each event acts on are found before any of the round's writes, so a row that moves to a key
//!    another row just vacated is not moved twice. The writes may change other rows, and those
//!    changes feed the next round, until no change is left.
//! 2. **Refusals.** A changed key that is absent at the end of the statement, and that a row still
//!    references, fails the statement. This is NO ACTION and RESTRICT. A key that a statement
//!    changes and gives back is present at the end, so it is allowed.
//! 3. **Row checks.** Every row that the statement wrote and still has at the end must satisfy its
//!    CHECK constraints (NULL passes) and have each non-NULL foreign key present in its parent.
//!
//! The lookups are point reads and index range reads on the referencing columns. Nothing reads a
//! whole table. A foreign key's referencing columns need an index, and a table's foreign keys name
//! it. A missing index is corruption, not a reason to scan.

use std::collections::BTreeMap;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::ast::ReferentialAction;
use crate::bound_constraint::BoundConstraint;
use crate::bound_foreign_key::BoundForeignKey;
use crate::eval::eval;
use crate::exec_error::ExecResult;
use crate::exec_scan::primary_key_of;
use crate::fk_effect::FkEffect;
use crate::foreign_key_lookup::{key_present, referencing_foreign_keys, referencing_rows};
use crate::key_event::KeyEvent;
use crate::row_change::RowChange;
use crate::row_error::{RowError, RowResult};
use crate::row_ops::{delete_row, get_row, update_row};
use crate::row_schema::RowSchema;
use crate::value::Value;

/// The most rounds of cascades one statement may run. A round handles every cascade that the
/// previous round's writes made. A chain of rows that cascades through itself takes one round per
/// link, so the limit is large. It exists only to stop a cycle of key changes that never settles.
const MAX_ROUNDS: usize = 10_000;

/// The state that one statement's constraint checks need. It lives for the statement only.
pub(crate) struct StatementCheck {
    /// Table schemas read so far, by name.
    schemas: BTreeMap<String, RowSchema>,
    /// The foreign keys that reference each table, read so far, by the referenced table's name.
    referencing: BTreeMap<String, Vec<(String, BoundForeignKey)>>,
    /// Cascading key events not yet acted on.
    cascades: Vec<KeyEvent>,
    /// NO ACTION and RESTRICT events, checked when the cascades have settled.
    refusals: Vec<KeyEvent>,
    /// Rows the statement wrote, by table and primary key, that a check must read again.
    touched: Vec<(String, Vec<Value>)>,
}

impl StatementCheck {
    /// Runs the checks for the rows of one statement. Returns the first violation, or the first
    /// error from a write or a read. The caller rolls the statement back on an error.
    ///
    /// # Errors
    ///
    /// - [`RowError::ForeignKeyMissingParent`] when a written row references a missing parent.
    /// - [`RowError::ForeignKeyStillReferenced`] when a parent row is removed or re-keyed and a row
    ///   still references the old key.
    /// - [`RowError::CheckViolation`] when a CHECK is FALSE for a written row.
    /// - [`RowError::NotNull`] when a SET NULL action, or a SET DEFAULT on a column with no
    ///   default, reaches a NOT NULL column.
    /// - [`RowError::CascadeTooDeep`] when the cascades do not settle.
    /// - Storage and evaluation errors.
    pub(crate) fn run<V: Vfs>(
        tree: &mut BTree<V>,
        txn: TxnId,
        changes: Vec<RowChange>,
    ) -> ExecResult<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut check = Self {
            schemas: BTreeMap::new(),
            referencing: BTreeMap::new(),
            cascades: Vec::new(),
            refusals: Vec::new(),
            touched: Vec::new(),
        };
        check.settle(tree, txn, changes)?;
        check.check_refusals(tree, txn)?;
        check.check_touched(tree, txn)
    }

    /// Records every change, then runs cascade rounds until none is left.
    fn settle<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        txn: TxnId,
        changes: Vec<RowChange>,
    ) -> ExecResult<()> {
        let mut queue = changes;
        let mut next = 0;
        let mut rounds = 0;
        loop {
            while next < queue.len() {
                let change = queue[next].clone();
                next += 1;
                self.record(tree, txn, change)?;
            }
            if self.cascades.is_empty() {
                return Ok(());
            }
            rounds += 1;
            if rounds > MAX_ROUNDS {
                return Err(RowError::CascadeTooDeep { rounds: MAX_ROUNDS }.into());
            }
            let events = std::mem::take(&mut self.cascades);
            let work = self.matching_children(tree, txn, &events)?;
            for (index, pk) in work {
                if let Some(change) = self.apply(tree, txn, &events[index], &pk)? {
                    queue.push(change);
                }
            }
        }
    }

    /// Notes what one change needs: the written row is touched, and each foreign key that
    /// references a key the change removed or altered gets an event.
    fn record<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        txn: TxnId,
        change: RowChange,
    ) -> ExecResult<()> {
        let touched_pk = {
            let schema = self.schema(tree, txn, &change.table)?;
            let constrained = schema
                .constraints
                .iter()
                .any(|constraint| !matches!(constraint, BoundConstraint::Unique { .. }));
            match &change.new {
                Some(new) if constrained => Some(primary_key_of(&schema.table, new)),
                _ => None,
            }
        };
        if let Some(pk) = touched_pk {
            self.touched.push((change.table.clone(), pk));
        }

        let Some(old) = &change.old else {
            return Ok(());
        };
        let referencing = self.referencing(tree, txn, &change.table)?.clone();
        for (child, foreign_key) in referencing {
            let key = key_of(&foreign_key.ref_columns, old);
            // A NULL in a referenced key matches no referencing row, so such a key is never removed
            // from a reference.
            if key.iter().any(Value::is_null) {
                continue;
            }
            let new_key = change
                .new
                .as_ref()
                .map(|row| key_of(&foreign_key.ref_columns, row));
            if new_key.as_ref() == Some(&key) {
                continue;
            }
            let action = if change.new.is_none() {
                foreign_key.on_delete
            } else {
                foreign_key.on_update
            };
            let effect = match action {
                ReferentialAction::NoAction | ReferentialAction::Restrict => FkEffect::Refuse,
                ReferentialAction::SetNull => FkEffect::SetNull,
                ReferentialAction::Cascade => match new_key {
                    None => FkEffect::Delete,
                    Some(new_key) => FkEffect::Follow(new_key),
                },
                ReferentialAction::SetDefault => FkEffect::SetDefault,
            };
            let event = KeyEvent {
                child,
                foreign_key,
                key,
                effect,
            };
            if event.effect == FkEffect::Refuse {
                self.refusals.push(event);
            } else {
                self.cascades.push(event);
            }
        }
        Ok(())
    }

    /// The rows that each cascade event acts on, as the primary keys of the referencing rows. All
    /// of them are found before any of the round's writes.
    fn matching_children<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        txn: TxnId,
        events: &[KeyEvent],
    ) -> ExecResult<Vec<(usize, Vec<Value>)>> {
        let mut work = Vec::new();
        for (index, event) in events.iter().enumerate() {
            let child = self.schema(tree, txn, &event.child)?;
            let rows = referencing_rows(tree, txn, child, &event.foreign_key.index, &event.key)?;
            for row in &rows {
                work.push((index, primary_key_of(&child.table, row)));
            }
        }
        Ok(work)
    }

    /// Applies one cascade event to one referencing row. The row is read again first, so a change
    /// made earlier in the round is seen. The event applies only while the row still holds the key.
    /// Returns the change, or `None` when nothing was written.
    fn apply<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        txn: TxnId,
        event: &KeyEvent,
        pk: &[Value],
    ) -> ExecResult<Option<RowChange>> {
        let Some(current) = get_row(tree, txn, &event.child, pk)? else {
            return Ok(None);
        };
        let columns = &event.foreign_key.columns;
        let still_references = columns
            .iter()
            .zip(&event.key)
            .all(|(&column, key)| current[column] == *key);
        if !still_references {
            return Ok(None);
        }
        let mut new = current.clone();
        match &event.effect {
            FkEffect::Delete => {
                if !delete_row(tree, txn, &event.child, pk)? {
                    return Err(RowError::corrupt(format!(
                        "a row of `{}` found by a cascade is missing when deleted",
                        event.child
                    ))
                    .into());
                }
                return Ok(Some(RowChange {
                    table: event.child.clone(),
                    old: Some(current),
                    new: None,
                }));
            }
            FkEffect::SetNull => {
                for &column in columns {
                    new[column] = Value::Null;
                }
            }
            FkEffect::SetDefault => {
                // The row written is checked like any other: NOT NULL and UNIQUE by the update
                // here, and its CHECKs and foreign keys when the cascades settle. A default that
                // names a missing parent, or the parent key just removed, fails there.
                let child = self.schema(tree, txn, &event.child)?;
                for &column in columns {
                    new[column] = child.table.columns[column]
                        .default
                        .clone()
                        .unwrap_or(Value::Null);
                }
            }
            FkEffect::Follow(key) => {
                for (&column, value) in columns.iter().zip(key) {
                    new[column] = value.clone();
                }
            }
            FkEffect::Refuse => return Ok(None),
        }
        if !update_row(tree, txn, &event.child, pk, &new)? {
            return Err(RowError::corrupt(format!(
                "a row of `{}` found by a cascade is missing when updated",
                event.child
            ))
            .into());
        }
        Ok(Some(RowChange {
            table: event.child.clone(),
            old: Some(current),
            new: Some(new),
        }))
    }

    /// NO ACTION and RESTRICT: each changed key that is absent now must have no referencing row.
    fn check_refusals<V: Vfs>(&mut self, tree: &mut BTree<V>, txn: TxnId) -> ExecResult<()> {
        let refusals = std::mem::take(&mut self.refusals);
        for event in &refusals {
            let parent = self.schema(tree, txn, &event.foreign_key.ref_table)?;
            if key_present(
                tree,
                txn,
                parent,
                &event.foreign_key.ref_columns,
                &event.key,
            )? {
                continue;
            }
            let child = self.schema(tree, txn, &event.child)?;
            let label = event.foreign_key.label(&child.table);
            let referencing =
                referencing_rows(tree, txn, child, &event.foreign_key.index, &event.key)?;
            if !referencing.is_empty() {
                return Err(RowError::ForeignKeyStillReferenced {
                    parent: event.foreign_key.ref_table.clone(),
                    child: event.child.clone(),
                    constraint: label,
                }
                .into());
            }
        }
        Ok(())
    }

    /// The CHECK and FOREIGN KEY constraints of each row the statement wrote and still has.
    fn check_touched<V: Vfs>(&mut self, tree: &mut BTree<V>, txn: TxnId) -> ExecResult<()> {
        let touched = std::mem::take(&mut self.touched);
        for (table, pk) in touched {
            let Some(row) = get_row(tree, txn, &table, &pk)? else {
                continue;
            };
            let owner = self.schema(tree, txn, &table)?;
            let definition = owner.table.clone();
            let constraints = owner.constraints.clone();
            for constraint in &constraints {
                match constraint {
                    BoundConstraint::Unique { .. } => {}
                    BoundConstraint::ForeignKey(foreign_key) => {
                        let key = key_of(&foreign_key.columns, &row);
                        if key.iter().any(Value::is_null) {
                            continue;
                        }
                        let parent = self.schema(tree, txn, &foreign_key.ref_table)?;
                        if !key_present(tree, txn, parent, &foreign_key.ref_columns, &key)? {
                            return Err(RowError::ForeignKeyMissingParent {
                                table: table.clone(),
                                constraint: constraint.label(&definition),
                                parent: foreign_key.ref_table.clone(),
                            }
                            .into());
                        }
                    }
                    BoundConstraint::Check { expr, .. } => {
                        // NULL passes a CHECK. Only FALSE fails it.
                        if eval(expr, &row)? == Value::Boolean(false) {
                            return Err(RowError::CheckViolation {
                                table: table.clone(),
                                constraint: constraint.label(&definition),
                            }
                            .into());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The schema of `table`, read once per statement.
    fn schema<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        txn: TxnId,
        table: &str,
    ) -> RowResult<&RowSchema> {
        if !self.schemas.contains_key(table) {
            let schema = RowSchema::load(tree, txn, table)?;
            self.schemas.insert(table.to_owned(), schema);
        }
        Ok(&self.schemas[table])
    }

    /// The foreign keys that reference `parent`, read once per statement.
    fn referencing<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        txn: TxnId,
        parent: &str,
    ) -> ExecResult<&Vec<(String, BoundForeignKey)>> {
        if !self.referencing.contains_key(parent) {
            let referenced_by = self.schema(tree, txn, parent)?.referenced_by.clone();
            let found = referencing_foreign_keys(tree, txn, parent, &referenced_by)?;
            self.referencing.insert(parent.to_owned(), found);
        }
        Ok(&self.referencing[parent])
    }
}

/// The values of `row` at `positions`, in that order.
fn key_of(positions: &[usize], row: &[Value]) -> Vec<Value> {
    positions
        .iter()
        .map(|&position| row[position].clone())
        .collect()
}
