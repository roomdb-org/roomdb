//! The sqllogictest gate for the single-table SQL executor (M4 phase 3).
//!
//! Every script in `tests/slt/` must pass. Each runs in its own database. The scripts in
//! `tests/slt_negative/` are wrong on purpose. They check that the runner itself reports a bad
//! record at its file and line, so the gate cannot pass by accident.

#[path = "slt/render.rs"]
mod render;
#[path = "slt/room_db_slt.rs"]
mod room_db_slt;
#[path = "slt/runner.rs"]
mod runner;
#[path = "slt/slt_error.rs"]
mod slt_error;

use std::fs;
use std::path::{Path, PathBuf};

use runner::run_script;

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The scripts in a directory under the crate, sorted by name.
fn scripts_in(dir: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(crate_dir().join(dir))
        .unwrap_or_else(|error| panic!("cannot read {dir}: {error}"))
        .map(|entry| entry.expect("readable directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "slt"))
        .collect();
    files.sort();
    files
}

/// Runs one script file. The name in any report is the path from the crate root.
fn run_file(path: &Path) -> Result<(), String> {
    let name = path
        .strip_prefix(crate_dir())
        .unwrap_or(path)
        .display()
        .to_string();
    let script = fs::read_to_string(path).unwrap_or_else(|error| panic!("{name}: {error}"));
    run_script(&script, &name)
}

/// Runs a negative script, which must fail. Returns the report and the script's text.
fn run_negative(file: &str) -> (String, String) {
    let path = crate_dir().join("tests/slt_negative").join(file);
    let script = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{file}: {error}"));
    match run_file(&path) {
        Ok(()) => panic!("{file} should fail, but the runner passed it"),
        Err(report) => (report, script),
    }
}

/// The 1-based line of the first line that starts with `prefix`.
fn line_of(script: &str, prefix: &str) -> usize {
    script
        .lines()
        .position(|line| line.starts_with(prefix))
        .map(|index| index + 1)
        .unwrap_or_else(|| panic!("no line starts with `{prefix}`"))
}

/// The report's name for a negative script at `line`. It uses this platform's separator, as
/// `run_file` does, so the check passes on Windows too.
fn reported_at(file: &str, line: usize) -> String {
    format!(
        "{}:{line}",
        Path::new("tests/slt_negative").join(file).display()
    )
}

#[test]
fn shipped_scripts_pass() {
    let files = scripts_in("tests/slt");
    assert!(!files.is_empty(), "no scripts found in tests/slt");

    let failures: Vec<String> = files
        .iter()
        .filter_map(|file| run_file(file).err())
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} scripts failed. Each report names the first failing record:\n\n{}",
        failures.len(),
        files.len(),
        failures.join("\n\n")
    );
}

#[test]
fn a_wrong_expected_value_is_reported_at_its_record_line() {
    let (report, script) = run_negative("wrong_value.slt");
    let line = line_of(&script, "query");

    assert!(
        report.contains("query result mismatch"),
        "wrong report kind:\n{report}"
    );
    assert!(
        report.contains(&reported_at("wrong_value.slt", line)),
        "report should name line {line}:\n{report}"
    );
}

#[test]
fn a_statement_expected_to_fail_that_succeeds_is_reported_at_its_record_line() {
    let (report, script) = run_negative("error_that_succeeds.slt");
    let line = line_of(&script, "statement error");

    assert!(
        report.contains("is expected to fail, but actually succeed"),
        "wrong report kind:\n{report}"
    );
    assert!(
        report.contains(&reported_at("error_that_succeeds.slt", line)),
        "report should name line {line}:\n{report}"
    );
}

#[test]
fn an_error_of_the_wrong_class_is_reported_at_its_record_line() {
    let (report, script) = run_negative("wrong_error_class.slt");
    let line = line_of(&script, "statement error");

    assert!(
        report.contains("is expected to fail with error"),
        "wrong report kind:\n{report}"
    );
    assert!(
        report.contains(&reported_at("wrong_error_class.slt", line)),
        "report should name line {line}:\n{report}"
    );
}
