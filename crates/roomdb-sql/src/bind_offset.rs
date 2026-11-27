//! Binding of OFFSET. Like LIMIT, the count is a constant expression, folded to its value here.

use crate::ast::Expr;
use crate::bind_limit::bind_count;
use crate::bound_offset::BoundOffset;
use crate::error::{Error, Result};
use crate::scope::Scope;

/// Binds an optional `OFFSET` count, with the same rules as `LIMIT`: an INTEGER constant that is
/// not negative and has no column reference.
pub(crate) fn bind_offset(scope: &Scope, offset: Option<&Expr>) -> Result<Option<BoundOffset>> {
    let count = bind_count(scope, "OFFSET", invalid_offset, offset)?;
    Ok(count.map(|count| BoundOffset { count }))
}

fn invalid_offset(message: String) -> Error {
    Error::InvalidOffset { message }
}
