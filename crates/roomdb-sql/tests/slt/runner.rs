//! Runs one sqllogictest script against a fresh RoomDB database.

use sqllogictest::Runner;

use crate::room_db_slt::RoomDbSlt;

/// Runs `script`, which is named `name` in any report. Each call makes a new database, so each
/// script starts empty. On failure, the error text is the first failing record, with its file and
/// line, as the sqllogictest crate reports it.
pub fn run_script(script: &str, name: &str) -> Result<(), String> {
    let mut runner = Runner::new(|| async { RoomDbSlt::open_fresh() });
    runner
        .run_script_with_name(script, name)
        .map_err(|error| error.to_string())
}
