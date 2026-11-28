//! A script that stopped at its first error.

use crate::session_error::SessionError;
use crate::session_output::SessionOutput;

/// A script that stopped at its first error. It holds the outputs of the statements that ran before
/// the failing one, in order, and the error of the statement that stopped the script. The statements
/// after the failing one did not run.
#[derive(Debug)]
pub struct ScriptFailure {
    /// The outputs of the statements before the failing one.
    pub outputs: Vec<SessionOutput>,
    /// The error of the statement that stopped the script.
    pub error: SessionError,
}
