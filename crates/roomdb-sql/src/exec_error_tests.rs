//! Unit tests for the statement error type: which classes count as a conflict.

use roomdb_common::Error as StorageError;

use super::*;
use crate::catalog_error::CatalogError;
use crate::row_error::RowError;

fn conflict() -> StorageError {
    StorageError::Conflict("key held by another transaction".to_owned())
}

#[test]
fn a_row_layer_conflict_is_a_conflict() {
    assert!(ExecError::Row(RowError::Storage(conflict())).is_conflict());
}

#[test]
fn a_catalog_conflict_is_a_conflict() {
    assert!(ExecError::Catalog(CatalogError::Storage(conflict())).is_conflict());
}

#[test]
fn other_storage_errors_are_not_conflicts() {
    let corrupt = StorageError::Corrupt("bad page".to_owned());
    assert!(!ExecError::Row(RowError::Storage(corrupt)).is_conflict());
}

#[test]
fn bind_eval_and_control_errors_are_not_conflicts() {
    assert!(!ExecError::Eval(EvalError::DivisionByZero).is_conflict());
    assert!(!ExecError::TransactionControl.is_conflict());
    assert!(
        !ExecError::Bind(Error::UnknownTable {
            name: "t".to_owned()
        })
        .is_conflict()
    );
}

#[test]
fn eval_errors_convert_into_exec_errors() {
    let err: ExecError = EvalError::IntegerOverflow { operator: "+" }.into();
    assert!(matches!(
        err,
        ExecError::Eval(EvalError::IntegerOverflow { operator: "+" })
    ));
}
