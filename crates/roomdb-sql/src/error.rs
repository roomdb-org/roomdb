//! Errors from parsing and lowering RoomDB SQL.

use std::fmt;

/// A 1-based source position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// Line, starting at 1.
    pub line: u64,
    /// Column, starting at 1.
    pub column: u64,
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}, column {}", self.line, self.column)
    }
}

/// Why a script could not be parsed or lowered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The text is not valid SQL. `position` is set when the parser reports one.
    #[error("{}", syntax_message(.message, .position))]
    Syntax {
        /// What the parser expected or found.
        message: String,
        /// Where the error is, if the parser gave a position.
        position: Option<Position>,
    },
    /// The text is valid SQL, but it uses a construct outside the v1 subset.
    #[error("not supported in RoomDB SQL v1: {construct}")]
    Unsupported {
        /// The construct, named so the caller can tell the user what to remove.
        construct: String,
    },
    /// A literal in the text cannot be represented, such as an integer out of range.
    #[error("invalid literal: {0}")]
    InvalidLiteral(String),
}

/// Result type for this crate.
pub type Result<T> = std::result::Result<T, Error>;

fn syntax_message(message: &str, position: &Option<Position>) -> String {
    match position {
        Some(p) => format!("syntax error at {p}: {message}"),
        None => format!("syntax error: {message}"),
    }
}
