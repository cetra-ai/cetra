//! The generated set replays against its hashes. `CETRA_SQL_ORACLE_GENERATED` sets how many cases
//! are replayed (default 2,000); `CETRA_SQL_ORACLE_BLESS=1` rewrites the file, and needs all of them.

use cetra_sql_oracle::corpus::golden_dir;
use cetra_sql_oracle::fnv::fnv1a64;
use cetra_sql_oracle::generate::{GENERATED_TOTAL, generated_case};
use cetra_sql_oracle::replay::case_outcome;

const DEFAULT_COUNT: usize = 2_000;

/// How many cases to replay: the environment's number, capped at the set's size.
fn requested_count() -> usize {
    match std::env::var("CETRA_SQL_ORACLE_GENERATED") {
        Err(_) => DEFAULT_COUNT,
        Ok(value) => match value.parse::<usize>() {
            Ok(count) => count.min(GENERATED_TOTAL),
            Err(_) => panic!("CETRA_SQL_ORACLE_GENERATED must be a number"),
        },
    }
}

/// The hash line of case `index`: its outcome's FNV-1a hash, as 16 hex digits.
fn hash_line(index: usize) -> String {
    let outcome = case_outcome(&generated_case(index));
    format!("{:016x}", fnv1a64(outcome.as_bytes()))
}

/// The hash lines of cases `0..count`, computed on `threads` threads (0 counts as 1).
fn hash_lines(count: usize, threads: usize) -> Vec<String> {
    let threads = threads.max(1);
    let chunk = count.div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..count)
            .step_by(chunk)
            .map(|start| {
                let end = (start + chunk).min(count);
                scope.spawn(move || (start..end).map(hash_line).collect::<Vec<String>>())
            })
            .collect();
        let mut lines = Vec::with_capacity(count);
        for handle in handles {
            match handle.join() {
                Ok(part) => lines.extend(part),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        lines
    })
}

/// The number of threads the machine has.
fn available_threads() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

#[test]
fn the_hashes_do_not_depend_on_the_thread_count() {
    assert_eq!(hash_lines(200, 1), hash_lines(200, 7));
}

#[test]
fn the_generated_set_matches_its_hashes() {
    let count = requested_count();
    let path = golden_dir().join("generated.hashes");
    let bless = std::env::var("CETRA_SQL_ORACLE_BLESS").is_ok_and(|value| value == "1");

    if bless {
        assert!(
            count == GENERATED_TOTAL,
            "bless the generated set with CETRA_SQL_ORACLE_GENERATED=20000"
        );
        let mut text = hash_lines(count, available_threads()).join("\n");
        text.push('\n');
        if let Err(error) = std::fs::write(&path, text) {
            panic!("cannot write {}: {error}", path.display());
        }
        return;
    }

    let golden_text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => panic!("cannot read {}: {error}", path.display()),
    };
    let golden: Vec<&str> = golden_text.lines().collect();
    assert_eq!(
        golden.len(),
        GENERATED_TOTAL,
        "{} must have {GENERATED_TOTAL} lines",
        path.display()
    );
    let actual = hash_lines(count, available_threads());
    let failures: Vec<usize> = (0..count)
        .filter(|&index| golden[index] != actual[index])
        .collect();
    if failures.is_empty() {
        return;
    }
    let mut message = format!("{} of {count} generated cases differ:", failures.len());
    for &index in failures.iter().take(5) {
        let case = generated_case(index);
        message.push_str(&format!(
            "\n\ncase {index} (expected {}, got {}):\n  text: {}\n  outcome:\n{}",
            golden[index],
            actual[index],
            case.text,
            case_outcome(&case),
        ));
    }
    panic!("{message}");
}
