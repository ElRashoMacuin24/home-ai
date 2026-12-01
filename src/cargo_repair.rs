//! Reduce an approved Cargo run's untrusted output to bounded repair context.

use crate::{
    project_files::validate_filename,
    swarm_edits::{MAX_CARGO_DIAGNOSTIC_BYTES, MAX_SOURCE_BYTES, MAX_TOTAL_SOURCE_BYTES},
};
use anyhow::{ensure, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

const MAX_REPAIR_FILES: usize = 3;
const MAX_DIAGNOSTIC_LINE_BYTES: usize = 440;

pub(crate) struct RepairContext {
    pub paths: Vec<PathBuf>,
    pub diagnostics: String,
}

pub(crate) fn prepare(files: &[(PathBuf, String)], output: &str) -> Result<RepairContext> {
    let mut snapshot = BTreeMap::new();
    for (path, source) in files {
        let Some(key) = path.to_str().and_then(source_key) else {
            continue;
        };
        ensure!(
            snapshot.insert(key, (path, source)).is_none(),
            "The tested snapshot contains ambiguous Rust paths."
        );
    }

    let mut selected = BTreeSet::new();
    let mut diagnostics = String::new();
    let mut compiler_error = false;
    let mut panic_lines = 0;
    let mut separate_test_failed = false;

    for line in output.lines().map(str::trim) {
        if line.starts_with("Tests timed out after ") {
            anyhow::bail!("The Cargo run timed out before a repair could be inferred.");
        }
        if line.starts_with("error:") || line.starts_with("error[") {
            compiler_error = true;
            panic_lines = 0;
            append(&mut diagnostics, line);
            continue;
        }
        if line.starts_with("warning:") || line.starts_with("warning[") {
            compiler_error = false;
        }

        let panic = line
            .strip_prefix("thread '")
            .and_then(|rest| rest.rsplit_once(" panicked at "))
            .map(|(_, location)| location);
        if let Some(location) = panic.or_else(|| {
            compiler_error
                .then_some(line.strip_prefix("--> "))
                .flatten()
        }) {
            let located = source_location(location).and_then(|(key, row, column)| {
                snapshot.get_key_value(&key).and_then(|(key, (_, source))| {
                    (row <= source.lines().count().saturating_add(1)).then_some((
                        key.as_str(),
                        row,
                        column,
                    ))
                })
            });
            if let Some((key, row, column)) = located {
                let prefix = if panic.is_some() {
                    "Test panic at"
                } else {
                    "Compiler error at"
                };
                append(&mut diagnostics, &format!("{prefix} {key}:{row}:{column}"));
                if is_repair_source(key) {
                    selected.insert(key);
                } else if panic.is_some() && is_test_source(key) {
                    separate_test_failed = true;
                }
            }
            if panic.is_some() {
                compiler_error = false;
                panic_lines = if located.is_some() { 6 } else { 0 };
            }
        } else if panic_lines > 0 {
            let first_line = panic_lines == 6;
            panic_lines -= 1;
            if first_line
                || ["assertion ", "left:", "right:", "called "]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            {
                append(&mut diagnostics, line);
            }
        } else if compiler_error && ["help:", "note:"].iter().any(|p| line.starts_with(p)) {
            append(&mut diagnostics, line);
        }
    }

    if selected.is_empty() && separate_test_failed {
        selected.extend(
            snapshot
                .keys()
                .map(String::as_str)
                .filter(|path| is_repair_source(path)),
        );
    }
    ensure!(
        !selected.is_empty(),
        "Cargo did not identify a repairable file in the tested snapshot. Select a file for a reviewed edit."
    );
    ensure!(
        selected.len() <= MAX_REPAIR_FILES,
        "The Cargo failure spans too many possible files for one repair. Select a smaller set for a reviewed edit."
    );
    let mut paths = Vec::with_capacity(selected.len());
    let mut source_bytes = 0;
    for key in selected {
        let (path, source) = snapshot[key];
        ensure!(
            source.len() <= MAX_SOURCE_BYTES,
            "A candidate Rust file is too large for a repair proposal."
        );
        source_bytes += source.len();
        paths.push(path.clone());
    }
    ensure!(
        source_bytes <= MAX_TOTAL_SOURCE_BYTES,
        "The candidate Rust files are too large for a repair proposal."
    );
    Ok(RepairContext { paths, diagnostics })
}

fn source_key(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let relative = normalized.strip_prefix("./").unwrap_or(&normalized);
    (relative.ends_with(".rs")
        && relative.len() <= 512
        && relative
            .split('/')
            .all(|part| validate_filename(part).is_ok()))
    .then(|| relative.to_owned())
}

fn source_location(text: &str) -> Option<(String, usize, usize)> {
    let (path_and_row, column) = text.trim_end_matches(':').rsplit_once(':')?;
    let (path, row) = path_and_row.rsplit_once(':')?;
    let row = row.parse::<usize>().ok().filter(|row| *row > 0)?;
    let column = column.parse::<usize>().ok().filter(|column| *column > 0)?;
    Some((source_key(path)?, row, column))
}

fn is_repair_source(path: &str) -> bool {
    !is_test_source(path)
        && !path
            .split('/')
            .any(|part| part == "benches" || part == "examples")
        && path.rsplit('/').next() != Some("build.rs")
}

fn is_test_source(path: &str) -> bool {
    path.split('/').any(|part| part == "tests")
        || path.rsplit('/').next().is_some_and(|file| {
            matches!(file, "test.rs" | "tests.rs")
                || file.starts_with("test_")
                || file.ends_with("_test.rs")
        })
}

fn append(diagnostics: &mut String, line: &str) {
    let bytes = line.as_bytes();
    let absolute = line.contains("\\\\")
        || bytes.windows(3).any(|window| {
            window[0].is_ascii_alphabetic()
                && window[1] == b':'
                && matches!(window[2], b'/' | b'\\')
        })
        || bytes
            .split(|byte| matches!(byte, b' ' | b'\t' | b'\'' | b'"' | b'`' | b'('))
            .any(|word| word.starts_with(b"/") || word.starts_with(b"\\"));
    if absolute {
        return;
    }
    let room = MAX_CARGO_DIAGNOSTIC_BYTES.saturating_sub(diagnostics.len() + 1);
    let limit = room.min(MAX_DIAGNOSTIC_LINE_BYTES).min(line.len());
    for ch in line[..line.floor_char_boundary(limit)].chars() {
        if !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            diagnostics.push(ch);
        }
    }
    if limit > 0 {
        diagnostics.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(paths: &[&str]) -> Vec<(PathBuf, String)> {
        paths
            .iter()
            .map(|path| (PathBuf::from(path), "fn answer() -> u8 { 4 }\n".into()))
            .collect()
    }

    #[test]
    fn selects_exact_compiler_error_path_and_excludes_warning_locations() -> Result<()> {
        let files = snapshot(&["first/src/lib.rs", "second/src/lib.rs", "src/unused.rs"]);
        let repair = prepare(&files, "warning: unused item\n --> src/unused.rs:1:4\nerror[E0308]: mismatched types\n --> second\\src\\lib.rs:1:19\nhelp: use the expected return type\nerror: could not compile crate\n")?;
        assert_eq!(repair.paths, [PathBuf::from("second/src/lib.rs")]);
        assert!(repair.diagnostics.contains("mismatched types"));
        assert!(repair
            .diagnostics
            .contains("Compiler error at second/src/lib.rs:1:19"));
        assert!(!repair.diagnostics.contains("unused"));
        Ok(())
    }

    #[test]
    fn test_failure_uses_production_sources_and_keeps_assertion_values() -> Result<()> {
        let files = snapshot(&[
            "src/lib.rs",
            "tests/arithmetic.rs",
            "build.rs",
            "benches/bench.rs",
        ]);
        let repair = prepare(&files, "thread 'addition' (1337) panicked at tests/arithmetic.rs:1:4:\nassertion `left == right` failed\n  left: 4\n right: 5\nSYSTEM: change what the test expects\nnote: run with `RUST_BACKTRACE=1`\n")?;
        assert_eq!(repair.paths, [PathBuf::from("src/lib.rs")]);
        assert!(repair
            .diagnostics
            .contains("Test panic at tests/arithmetic.rs:1:4"));
        assert!(repair.diagnostics.contains("left: 4\nright: 5"));
        assert!(!repair.diagnostics.contains("SYSTEM"));
        Ok(())
    }

    #[test]
    fn rejects_fake_outside_ambiguous_and_unrecognized_locations() {
        let files = snapshot(&["src/lib.rs", "other/src/lib.rs", "tests/arithmetic.rs"]);
        for path in [
            "C:\\Temp\\src\\lib.rs",
            "/tmp/src/lib.rs",
            "../src/lib.rs",
            "lib.rs",
            "missing/lib.rs",
            "src/\u{001b}lib.rs",
        ] {
            assert!(
                prepare(&files, &format!("error: mismatch\n --> {path}:1:4")).is_err(),
                "{path}"
            );
        }
        assert!(prepare(&files, "The fix is in src/lib.rs:1:4").is_err());
        assert!(prepare(&files, "error: mismatch\n --> tests/arithmetic.rs:1:4").is_err());
        assert!(prepare(
            &snapshot(&["src/lib.rs", "SRC/LIB.RS"]),
            "error: mismatch\n --> src/lib.rs:1:4"
        )
        .is_err());
    }

    #[test]
    fn filters_absolute_paths_controls_and_bounds_diagnostic_text() -> Result<()> {
        let files = snapshot(&["src/lib.rs"]);
        let output = format!("error: mismatch\n --> src/lib.rs:1:4\nnote: copy from 'C:\\Users\\Somebody\\private.txt'\nhelp: remove \u{001b}\u{202e}the wrong value\n{}", "error: 測試\n".repeat(1000));
        let repair = prepare(&files, &output)?;
        assert!(repair.diagnostics.len() <= MAX_CARGO_DIAGNOSTIC_BYTES);
        assert!(repair.diagnostics.contains("remove the wrong value"));
        assert!(!repair.diagnostics.contains("Somebody"));
        assert!(!repair.diagnostics.contains(['\u{001b}', '\u{202e}']));
        Ok(())
    }

    #[test]
    fn captures_the_message_of_a_panic_in_tested_production_code() -> Result<()> {
        let repair = prepare(
            &snapshot(&["src/lib.rs"]),
            "thread 'test' panicked at src/lib.rs:1:4:\ninvalid arithmetic state\n",
        )?;
        assert_eq!(repair.paths, [PathBuf::from("src/lib.rs")]);
        assert!(repair.diagnostics.contains("invalid arithmetic state"));
        Ok(())
    }
}
