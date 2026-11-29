//! Replays a corpus against the golden record, or writes the record.

use std::path::Path;

use cetra_query::SQL_LIMITS;
use cetra_query::text::{self, TextKind};

use crate::catalog::oracle_catalog;
use crate::corpus::{Case, Kind, read_corpus};
use crate::outcome::{filter_outcome, invalid_line, on_replay_stack, sql_outcome};

/// The outcome of one case, computed on a worker thread with the console's stack size.
pub fn case_outcome(case: &Case) -> String {
    let text = case.text.clone();
    match case.kind {
        Kind::Sql => {
            let params = case.params.clone();
            on_replay_stack(move || sql_outcome(&oracle_catalog(), &text, &params))
        }
        Kind::Filter => on_replay_stack(move || filter_outcome(&text)),
        Kind::Shape => on_replay_stack(move || shape_outcome(&text)),
    }
}

/// The tree sqlparser builds for one expression, or the error of its tokenizer or parser.
pub fn shape_outcome(text: &str) -> String {
    let tokens = match text::tokenize(text, &SQL_LIMITS, TextKind::Sql) {
        Ok(tokens) => tokens,
        Err(error) => return invalid_line(&error),
    };
    let mut parser = text::parser(tokens);
    match parser.parse_expr() {
        Err(error) => invalid_line(&text::parse_failure(error, &parser, text)),
        Ok(expr) => match text::expect_end(&mut parser, text) {
            Err(error) => invalid_line(&error),
            Ok(()) => format!("OK\ntree {expr:?}\n"),
        },
    }
}

/// The golden file's full text: one `== <id>` line and one outcome per case, in order.
pub fn render_golden(cases: &[Case]) -> String {
    render_golden_with(
        cases,
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
    )
}

/// The golden file's full text, with the outcomes computed on `threads` threads (0 counts as 1).
pub fn render_golden_with(cases: &[Case], threads: usize) -> String {
    let threads = threads.max(1);
    let chunk = cases.len().div_ceil(threads).max(1);
    let outcomes: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .chunks(chunk)
            .map(|part| scope.spawn(move || part.iter().map(case_outcome).collect::<Vec<String>>()))
            .collect();
        let mut all = Vec::with_capacity(cases.len());
        for handle in handles {
            match handle.join() {
                Ok(part) => all.extend(part),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        all
    });
    let mut out = String::new();
    for (case, outcome) in cases.iter().zip(outcomes) {
        out.push_str("== ");
        out.push_str(&case.id);
        out.push('\n');
        out.push_str(&outcome);
    }
    out
}

/// The blocks of a golden text: each starts at a `== ` line; lines before the first one, if any,
/// form a block of their own.
fn blocks(text: &str) -> Vec<Vec<&str>> {
    let mut out: Vec<Vec<&str>> = Vec::new();
    for line in text.lines() {
        if line.starts_with("== ") || out.is_empty() {
            out.push(Vec::new());
        }
        if let Some(block) = out.last_mut() {
            block.push(line);
        }
    }
    out
}

fn block_id<'a>(block: &[&'a str]) -> &'a str {
    block
        .first()
        .and_then(|line| line.strip_prefix("== "))
        .unwrap_or("")
}

/// The first difference between two golden texts, or `None` when they are equal.
pub fn first_difference(expected: &str, actual: &str) -> Option<String> {
    if expected == actual {
        return None;
    }
    let expected_blocks = blocks(expected);
    let actual_blocks = blocks(actual);
    for index in 0..expected_blocks.len().max(actual_blocks.len()) {
        match (expected_blocks.get(index), actual_blocks.get(index)) {
            (Some(e), Some(a)) if e == a => {}
            (Some(e), None) => {
                return Some(format!("case {} is missing from the corpus", block_id(e)));
            }
            (None, Some(a)) => {
                return Some(format!("case {} is missing from the record", block_id(a)));
            }
            (Some(e), Some(a)) => return Some(describe_block(e, a)),
            (None, None) => {}
        }
    }
    Some("the texts differ only in line endings or in the final newline".to_owned())
}

/// The message for two blocks of the same position that differ.
fn describe_block(expected: &[&str], actual: &[&str]) -> String {
    let length = expected.len().max(actual.len());
    let differing = (0..length)
        .find(|&index| line_at(expected, index) != line_at(actual, index))
        .unwrap_or(0);
    let mut out = format!(
        "case {}, line {}\n--- expected\n",
        block_id(expected),
        differing + 1
    );
    let first_char =
        first_difference_column(line_at(expected, differing), line_at(actual, differing));
    let context = differing.saturating_sub(2)..(differing + 3).min(length);
    for index in context.clone() {
        let window_start = if index == differing { first_char } else { 0 };
        out.push_str(&shown(line_at(expected, index), window_start));
        out.push('\n');
    }
    out.push_str("--- actual\n");
    for index in context {
        let window_start = if index == differing { first_char } else { 0 };
        out.push_str(&shown(line_at(actual, index), window_start));
        out.push('\n');
    }
    out
}

fn line_at<'a>(block: &[&'a str], index: usize) -> Option<&'a str> {
    block.get(index).copied()
}

/// The character index where two lines first differ, with a missing line counting as 0.
fn first_difference_column(expected: Option<&str>, actual: Option<&str>) -> usize {
    match (expected, actual) {
        (Some(e), Some(a)) => e
            .chars()
            .zip(a.chars())
            .position(|(x, y)| x != y)
            .unwrap_or_else(|| e.chars().count().min(a.chars().count()))
            .saturating_sub(100),
        _ => 0,
    }
}

/// One line as shown: `<no line>` when missing, else at most 400 characters from `start`.
fn shown(line: Option<&str>, start: usize) -> String {
    match line {
        None => "<no line>".to_owned(),
        Some(line) => line.chars().skip(start).take(400).collect(),
    }
}

/// Replays every corpus file of `corpus` against the golden files in `golden`, or rewrites the
/// golden files when `bless`. Returns the failures, one message each; empty means success.
pub fn compare_dir(corpus: &Path, golden: &Path, bless: bool) -> Vec<String> {
    let mut failures = Vec::new();
    let mut corpus_stems: Vec<String> = Vec::new();
    let mut files = match list_files(corpus, "jsonl") {
        Ok(files) => files,
        Err(failure) => {
            failures.push(failure);
            Vec::new()
        }
    };
    files.sort();
    if files.is_empty() && failures.is_empty() {
        failures.push("no corpus file".to_owned());
    }
    for file in &files {
        let stem = stem_of(file);
        corpus_stems.push(stem.clone());
        let cases = match read_corpus(file) {
            Ok(cases) => cases,
            Err(error) => {
                failures.push(error.to_string());
                continue;
            }
        };
        let rendered = render_golden(&cases);
        let golden_file = golden.join(format!("{stem}.golden"));
        if bless {
            let panicked = panicking_ids(&rendered);
            if !panicked.is_empty() {
                for id in panicked {
                    failures.push(format!(
                        "{stem}: case {id} panicked; a panic in today's pipeline is a bug to report, not to record"
                    ));
                }
                continue;
            }
            let written = std::fs::create_dir_all(golden)
                .and_then(|()| std::fs::write(&golden_file, &rendered));
            if let Err(error) = written {
                failures.push(format!("{}: {error}", golden_file.display()));
            }
            continue;
        }
        match std::fs::read_to_string(&golden_file) {
            Ok(recorded) => {
                if let Some(message) = first_difference(&recorded, &rendered) {
                    failures.push(format!("{stem}: {message}"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => failures.push(format!(
                "no golden file for {stem}; run just sql-oracle-bless"
            )),
            Err(error) => failures.push(format!("{}: {error}", golden_file.display())),
        }
    }
    // A golden file whose corpus file is gone is a failure in both modes.
    match list_files(golden, "golden") {
        Ok(golden_files) => {
            for file in golden_files {
                let stem = stem_of(&file);
                if !corpus_stems.contains(&stem) {
                    failures.push(format!("{stem}.golden has no corpus file"));
                }
            }
        }
        Err(failure) => failures.push(failure),
    }
    failures
}

/// The regular files of `dir` with extension `extension`, sorted by name. A missing directory
/// has no files; any other error is a failure message.
fn list_files(dir: &Path, extension: &str) -> Result<Vec<std::path::PathBuf>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("{}: {error}", dir.display()))?
            .path();
        if path.extension().is_some_and(|ext| ext == extension) && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// The ids of the cases whose outcome is `PANIC`, in the order of a golden text.
fn panicking_ids(golden_text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut current = String::new();
    for line in golden_text.lines() {
        if let Some(id) = line.strip_prefix("== ") {
            current = id.to_owned();
        } else if line == "PANIC" {
            ids.push(current.clone());
        }
    }
    ids
}

fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::{corpus_dir, write_corpus};
    use crate::tool::tests::Scratch;

    fn seed() -> Vec<Case> {
        read_corpus(&corpus_dir().join("seed.jsonl")).expect("the seed corpus reads")
    }

    fn one_case(id: &str, text: &str) -> Case {
        Case {
            id: id.to_owned(),
            kind: Kind::Filter,
            text: text.to_owned(),
            params: serde_json::Map::new(),
            note: None,
        }
    }

    #[test]
    fn a_difference_names_the_case() {
        let message = first_difference("== a\nOK\n== b\nOK\n", "== a\nOK\n== b\nERR x\n")
            .expect("the texts differ");
        assert!(message.contains('b'), "{message}");
        assert!(message.contains("OK"), "{message}");
        assert!(message.contains("ERR x"), "{message}");
        assert_eq!(first_difference("== a\nOK\n", "== a\nOK\n"), None);
    }

    #[test]
    fn a_case_missing_on_one_side_is_reported() {
        let record_lacks = first_difference("== a\nOK\n", "== a\nOK\n== b\nOK\n")
            .expect("b is missing from the record");
        assert_eq!(record_lacks, "case b is missing from the record");
        let corpus_lacks = first_difference("== a\nOK\n== b\nOK\n", "== a\nOK\n")
            .expect("b is missing from the corpus");
        assert_eq!(corpus_lacks, "case b is missing from the corpus");
    }

    #[test]
    fn a_difference_shows_the_line() {
        let mut expected = String::from("== big\n");
        let mut actual = String::from("== big\n");
        for row in 1..=29 {
            expected.push_str(&format!("row {row}\n"));
            if row == 19 {
                actual.push_str("row 19 changed\n");
            } else {
                actual.push_str(&format!("row {row}\n"));
            }
        }
        let message = first_difference(&expected, &actual).expect("the texts differ");
        assert!(message.contains("line 20"), "{message}");
        assert!(message.contains("row 19\n"), "{message}");
        assert!(message.contains("row 19 changed"), "{message}");
    }

    #[test]
    fn the_golden_text_has_one_block_per_case() {
        let cases = [
            one_case("a", "status = 'error'"),
            one_case("b", "nme = 'a'"),
        ];
        let golden = render_golden(&cases);
        assert_eq!(golden.lines().filter(|l| l.starts_with("== ")).count(), 2);
    }

    #[test]
    fn a_shape_shows_the_grouping() {
        let outcome = shape_outcome("1 + 2 * 3");
        assert!(outcome.starts_with("OK\ntree "), "{outcome}");
        let plus = outcome.find("Plus").expect("a Plus node");
        let multiply = outcome.find("Multiply").expect("a Multiply node");
        assert!(plus < multiply, "{outcome}");
        assert!(shape_outcome("1 +").starts_with("ERR invalid"));
    }

    #[test]
    fn the_golden_text_does_not_depend_on_the_thread_count() {
        let cases = seed();
        assert_eq!(cases.len(), 7);
        let one_by_one: String = cases
            .iter()
            .map(|case| format!("== {}\n{}", case.id, case_outcome(case)))
            .collect();
        assert_eq!(render_golden_with(&cases, 1), one_by_one);
        assert_eq!(render_golden_with(&cases, 3), one_by_one);
        assert_eq!(render_golden_with(&cases, 8), one_by_one);
    }

    #[test]
    fn a_final_newline_difference_is_reported() {
        let missing = first_difference("== a\nOK\n", "== a\nOK").expect("the texts differ");
        assert!(missing.contains("line endings"), "{missing}");
        let crlf = first_difference("== a\nOK\n", "== a\r\nOK\r\n").expect("the texts differ");
        assert!(crlf.contains("line endings"), "{crlf}");
    }

    #[test]
    fn bless_refuses_a_panic() {
        assert_eq!(panicking_ids("== a\nOK\n== b\nPANIC\n"), ["b"]);
    }

    #[test]
    fn a_long_line_is_cut_around_the_difference() {
        let long = "a".repeat(1000);
        let mut changed: Vec<char> = long.chars().collect();
        changed[600] = 'b';
        let changed: String = changed.into_iter().collect();
        let expected = format!("== long\n{long}\n");
        let actual = format!("== long\n{changed}\n");
        let message = first_difference(&expected, &actual).expect("the texts differ");
        assert!(
            message.lines().any(|line| line == "--- expected"),
            "{message}"
        );
        assert!(
            message.lines().any(|line| line == "--- actual"),
            "{message}"
        );
        assert!(
            message.lines().all(|line| line.chars().count() <= 400),
            "{message}"
        );
        let shown_actual = message
            .split("--- actual\n")
            .nth(1)
            .expect("the actual side is shown");
        assert!(shown_actual.contains('b'), "{message}");
    }

    #[test]
    fn a_missing_golden_file_is_a_failure() {
        let scratch = Scratch::new("missing-golden");
        let corpus = scratch.0.join("corpus");
        std::fs::create_dir_all(&corpus).expect("create the corpus directory");
        write_corpus(&corpus.join("x.jsonl"), &[one_case("a", "name = 'a'")]).expect("write");
        let failures = compare_dir(&corpus, &scratch.0.join("golden"), false);
        assert_eq!(
            failures,
            ["no golden file for x; run just sql-oracle-bless".to_owned()]
        );
    }

    #[test]
    fn a_golden_file_without_a_corpus_is_a_failure() {
        let scratch = Scratch::new("orphan-golden");
        let corpus = scratch.0.join("corpus");
        let golden = scratch.0.join("golden");
        std::fs::create_dir_all(&corpus).expect("create the corpus directory");
        std::fs::create_dir_all(&golden).expect("create the golden directory");
        write_corpus(&corpus.join("x.jsonl"), &[one_case("a", "name = 'a'")]).expect("write");
        std::fs::write(golden.join("y.golden"), "").expect("write");
        let failures = compare_dir(&corpus, &golden, false);
        assert!(
            failures.contains(&"y.golden has no corpus file".to_owned()),
            "{failures:?}"
        );
    }

    #[test]
    fn a_changed_outcome_is_a_failure_that_names_the_case() {
        let scratch = Scratch::new("changed-outcome");
        let corpus = scratch.0.join("corpus");
        let golden = scratch.0.join("golden");
        std::fs::create_dir_all(&corpus).expect("create the corpus directory");
        std::fs::create_dir_all(&golden).expect("create the golden directory");
        write_corpus(&corpus.join("x.jsonl"), &[one_case("c", "name = 'a'")]).expect("write");
        std::fs::write(golden.join("x.golden"), "== c\nGARBAGE\n").expect("write");
        let failures = compare_dir(&corpus, &golden, false);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].starts_with("x: case c, line 2"), "{failures:?}");
        assert!(failures[0].contains("GARBAGE"), "{failures:?}");
    }

    #[test]
    fn bless_writes_the_file() {
        let scratch = Scratch::new("bless");
        let corpus = scratch.0.join("corpus");
        let golden = scratch.0.join("golden");
        std::fs::create_dir_all(&corpus).expect("create the corpus directory");
        let cases = [one_case("a", "name = 'a'")];
        write_corpus(&corpus.join("x.jsonl"), &cases).expect("write");
        assert!(compare_dir(&corpus, &golden, true).is_empty());
        let written = std::fs::read_to_string(golden.join("x.golden")).expect("the golden file");
        assert_eq!(written, render_golden(&cases));
        assert!(compare_dir(&corpus, &golden, false).is_empty());
    }
}
