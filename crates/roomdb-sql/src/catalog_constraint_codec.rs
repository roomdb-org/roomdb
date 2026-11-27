//! Byte layout of a table constraint inside a catalog table row.
//!
//! A constraint is a tag (1 UNIQUE, 2 FOREIGN KEY, 3 CHECK), its optional name, then its fields.
//! Columns are stored as positions in the table, which never change, because RoomDB has no ALTER
//! TABLE. A foreign key stores its referenced table by name and its referenced columns as positions
//! in that table.

use crate::ast::ReferentialAction;
use crate::bound_constraint::BoundConstraint;
use crate::bound_foreign_key::BoundForeignKey;
use crate::catalog_codec::{put_count, put_string};
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_expr_codec::{decode_expr, encode_expr};
use crate::catalog_reader::CatalogReader;

const TAG_UNIQUE: u8 = 1;
const TAG_FOREIGN_KEY: u8 = 2;
const TAG_CHECK: u8 = 3;

const ACTION_NO_ACTION: u8 = 0;
const ACTION_RESTRICT: u8 = 1;
const ACTION_CASCADE: u8 = 2;
const ACTION_SET_NULL: u8 = 3;
const ACTION_SET_DEFAULT: u8 = 4;

/// Appends the encoding of `constraint`.
pub(crate) fn encode_constraint(out: &mut Vec<u8>, constraint: &BoundConstraint) {
    match constraint {
        BoundConstraint::Unique {
            name,
            index,
            columns,
        } => {
            out.push(TAG_UNIQUE);
            put_optional_name(out, name.as_deref());
            put_string(out, index);
            put_positions(out, columns);
        }
        BoundConstraint::ForeignKey(foreign_key) => {
            out.push(TAG_FOREIGN_KEY);
            put_optional_name(out, foreign_key.name.as_deref());
            put_string(out, &foreign_key.index);
            put_positions(out, &foreign_key.columns);
            put_string(out, &foreign_key.ref_table);
            put_positions(out, &foreign_key.ref_columns);
            out.push(action_code(foreign_key.on_delete));
            out.push(action_code(foreign_key.on_update));
        }
        BoundConstraint::Check { name, expr } => {
            out.push(TAG_CHECK);
            put_optional_name(out, name.as_deref());
            encode_expr(out, expr);
        }
    }
}

/// Reads one constraint.
///
/// # Errors
///
/// `Corrupt` for an unknown tag or action code, a bad flag, a damaged expression, or a short row.
/// `SET DEFAULT` is never stored, so its code is also corrupt.
pub(crate) fn decode_constraint(reader: &mut CatalogReader<'_>) -> CatalogResult<BoundConstraint> {
    match reader.u8()? {
        TAG_UNIQUE => Ok(BoundConstraint::Unique {
            name: get_optional_name(reader)?,
            index: reader.string()?,
            columns: get_positions(reader)?,
        }),
        TAG_FOREIGN_KEY => Ok(BoundConstraint::ForeignKey(BoundForeignKey {
            name: get_optional_name(reader)?,
            index: reader.string()?,
            columns: get_positions(reader)?,
            ref_table: reader.string()?,
            ref_columns: get_positions(reader)?,
            on_delete: action_from_code(reader.u8()?)?,
            on_update: action_from_code(reader.u8()?)?,
        })),
        TAG_CHECK => Ok(BoundConstraint::Check {
            name: get_optional_name(reader)?,
            expr: decode_expr(reader)?,
        }),
        tag => Err(CatalogError::corrupt(format!(
            "table row has unknown constraint tag {tag}"
        ))),
    }
}

fn put_optional_name(out: &mut Vec<u8>, name: Option<&str>) {
    match name {
        None => out.push(0),
        Some(name) => {
            out.push(1);
            put_string(out, name);
        }
    }
}

fn get_optional_name(reader: &mut CatalogReader<'_>) -> CatalogResult<Option<String>> {
    match reader.u8()? {
        0 => Ok(None),
        1 => Ok(Some(reader.string()?)),
        _ => Err(CatalogError::corrupt("constraint name flag is not 0 or 1")),
    }
}

fn put_positions(out: &mut Vec<u8>, positions: &[usize]) {
    put_count(out, positions.len());
    for &position in positions {
        put_count(out, position);
    }
}

fn get_positions(reader: &mut CatalogReader<'_>) -> CatalogResult<Vec<usize>> {
    let count = reader.count()?;
    let mut positions = Vec::new();
    for _ in 0..count {
        positions.push(reader.count()?);
    }
    Ok(positions)
}

fn action_code(action: ReferentialAction) -> u8 {
    match action {
        ReferentialAction::NoAction => ACTION_NO_ACTION,
        ReferentialAction::Restrict => ACTION_RESTRICT,
        ReferentialAction::Cascade => ACTION_CASCADE,
        ReferentialAction::SetNull => ACTION_SET_NULL,
        ReferentialAction::SetDefault => ACTION_SET_DEFAULT,
    }
}

fn action_from_code(code: u8) -> CatalogResult<ReferentialAction> {
    Ok(match code {
        ACTION_NO_ACTION => ReferentialAction::NoAction,
        ACTION_RESTRICT => ReferentialAction::Restrict,
        ACTION_CASCADE => ReferentialAction::Cascade,
        ACTION_SET_NULL => ReferentialAction::SetNull,
        _ => {
            return Err(CatalogError::corrupt(format!(
                "foreign key has unknown referential action code {code}"
            )));
        }
    })
}
