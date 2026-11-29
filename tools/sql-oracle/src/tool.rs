//! The functions behind the `sql-oracle-tool` binary: they prepare corpus files.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use cetra_query::SQL_LIMITS;
use cetra_query::sql::{ParamKind, bind_placeholders};
use cetra_query::text::{self, TextKind};
use serde_json::{Map, Value};

use crate::corpus::{Case, CorpusError, Kind, read_corpus, write_corpus};

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error(transparent)]
    Corpus(#[from] CorpusError),
    #[error("{}: {message}", path.display())]
    Io { path: PathBuf, message: String },
    #[error("{0}")]
    Input(String),
}

fn io_error(path: &Path, error: &std::io::Error) -> ToolError {
    ToolError::Io {
        path: path.to_owned(),
        message: error.to_string(),
    }
}

/// Refuses an id prefix that is empty or holds anything but `a-z`, `0-9` and `-`.
fn check_id_prefix(id_prefix: &str) -> Result<(), ToolError> {
    if id_prefix.is_empty()
        || !id_prefix
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(ToolError::Input(format!(
            "the id prefix {id_prefix:?} must match [a-z0-9-]+"
        )));
    }
    Ok(())
}

/// Imports every regular file of `dir` as one case of `kind`, in file-name order. With
/// `strip_first_byte`, the first byte of each file is dropped (the `filter_dsl` fuzz target's
/// view selector), and a file that is then empty is skipped.
pub fn import_dir(
    dir: &Path,
    kind: Kind,
    strip_first_byte: bool,
    id_prefix: &str,
    out: &Path,
) -> Result<(), ToolError> {
    check_id_prefix(id_prefix)?;
    let entries = std::fs::read_dir(dir).map_err(|error| io_error(dir, &error))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| io_error(dir, &error))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| io_error(&path, &error))?;
        if file_type.is_file() {
            files.push(path);
        }
    }
    files.sort();
    let mut cases = Vec::new();
    for path in files {
        let bytes = std::fs::read(&path).map_err(|error| io_error(&path, &error))?;
        let bytes: &[u8] = if strip_first_byte {
            bytes.get(1..).unwrap_or_default()
        } else {
            &bytes
        };
        if strip_first_byte && bytes.is_empty() {
            continue;
        }
        cases.push(Case {
            id: format!("{id_prefix}-{}", cases.len() + 1),
            kind,
            text: String::from_utf8_lossy(bytes).into_owned(),
            params: Map::new(),
            note: None,
        });
    }
    write_corpus(out, &cases)?;
    Ok(())
}

/// Imports `{"kind": "sql"|"filter", "text": …}` lines, keeping the first case of each
/// `(kind, text)` pair in input order.
pub fn import_lines(input: &Path, id_prefix: &str, out: &Path) -> Result<(), ToolError> {
    check_id_prefix(id_prefix)?;
    let text = std::fs::read_to_string(input).map_err(|error| io_error(input, &error))?;
    let mut seen: HashSet<(Kind, String)> = HashSet::new();
    let mut cases = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let (kind, body) = parse_input_line(raw).ok_or_else(|| {
            ToolError::Input(format!(
                "{}:{}: expected {{\"kind\": \"sql\"|\"filter\", \"text\": …}}",
                input.display(),
                index + 1
            ))
        })?;
        if !seen.insert((kind, body.clone())) {
            continue;
        }
        cases.push(Case {
            id: format!("{id_prefix}-{}", cases.len() + 1),
            kind,
            text: body,
            params: Map::new(),
            note: None,
        });
    }
    write_corpus(out, &cases)?;
    Ok(())
}

/// One input line: an object with exactly the keys `kind` (`sql` or `filter`) and `text`.
fn parse_input_line(raw: &str) -> Option<(Kind, String)> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return None;
    };
    if map.len() != 2 {
        return None;
    }
    let kind = match map.get("kind")?.as_str()? {
        "sql" => Kind::Sql,
        "filter" => Kind::Filter,
        _ => return None,
    };
    let text = map.get("text")?.as_str()?.to_owned();
    Some((kind, text))
}

/// Gives every `sql` case with no params one value per placeholder. A case whose text does not
/// tokenize or does not bind is left as it is.
pub fn fill_params(file: &Path) -> Result<(), ToolError> {
    let mut cases = read_corpus(file)?;
    for case in cases
        .iter_mut()
        .filter(|case| case.kind == Kind::Sql && case.params.is_empty())
    {
        let Ok(tokens) = text::tokenize(&case.text, &SQL_LIMITS, TextKind::Sql) else {
            continue;
        };
        let Ok((_, placeholders)) = bind_placeholders(tokens) else {
            continue;
        };
        for placeholder in placeholders {
            let value = match placeholder.kind {
                ParamKind::String => Value::from("llm"),
                ParamKind::Int => Value::from(1),
                ParamKind::Float => Value::from(0.5),
                ParamKind::Bool => Value::from(true),
                ParamKind::Timestamp => Value::from("2026-01-01T00:00:00Z"),
            };
            case.params.insert(placeholder.name, value);
        }
    }
    write_corpus(file, &cases)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    /// A directory under the system temp directory, named by the process and the test, removed
    /// when dropped.
    pub(crate) struct Scratch(pub(crate) PathBuf);

    impl Scratch {
        pub(crate) fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("sql-oracle-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create the scratch directory");
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    use super::*;

    #[test]
    fn import_dir_strips_the_first_byte_when_asked() {
        let scratch = Scratch::new("import-dir-strip");
        let dir = scratch.0.join("in");
        std::fs::create_dir_all(&dir).expect("create the input directory");
        std::fs::write(dir.join("a"), b"\x00status = 'error'").expect("write");
        std::fs::write(dir.join("b"), b"\x01").expect("write");
        std::fs::write(dir.join("c"), b"\x02name = 'a'").expect("write");
        let out = scratch.0.join("stripped.jsonl");
        import_dir(&dir, Kind::Filter, true, "fz", &out).expect("import");
        let cases = read_corpus(&out).expect("read");
        let texts: Vec<(&str, &str)> = cases
            .iter()
            .map(|case| (case.id.as_str(), case.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            [("fz-1", "status = 'error'"), ("fz-2", "name = 'a'")]
        );
    }

    #[test]
    fn a_bad_id_prefix_is_refused() {
        let scratch = Scratch::new("bad-prefix");
        let dir = scratch.0.join("in");
        std::fs::create_dir_all(&dir).expect("create the input directory");
        std::fs::write(dir.join("a"), b"x").expect("write");
        let input = scratch.0.join("in.jsonl");
        std::fs::write(&input, "{\"kind\":\"sql\",\"text\":\"ok\"}\n").expect("write");
        let out = scratch.0.join("out.jsonl");
        let refused = |result: Result<(), ToolError>| match result {
            Err(ToolError::Input(message)) => message,
            other => panic!("expected an input error, got {other:?}"),
        };
        let from_dir = refused(import_dir(&dir, Kind::Filter, false, "Bad_Prefix", &out));
        let from_lines = refused(import_lines(&input, "Bad_Prefix", &out));
        assert_eq!(from_dir, from_lines);
        assert!(
            from_dir.contains("the id prefix \"Bad_Prefix\" must match [a-z0-9-]+"),
            "{from_dir}"
        );
    }

    #[test]
    fn import_dir_keeps_the_first_byte_with_keep() {
        let scratch = Scratch::new("import-dir-keep");
        let dir = scratch.0.join("in");
        std::fs::create_dir_all(&dir).expect("create the input directory");
        std::fs::write(dir.join("a"), b"\x00x").expect("write");
        std::fs::write(dir.join("b"), b"").expect("write");
        let out = scratch.0.join("kept.jsonl");
        import_dir(&dir, Kind::Sql, false, "k", &out).expect("import");
        let cases = read_corpus(&out).expect("read");
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].text, "\u{0}x");
        assert_eq!(cases[1].text, "");
        assert_eq!(cases[1].id, "k-2");
        assert!(cases.iter().all(|case| case.params.is_empty()));
    }

    #[test]
    fn import_lines_removes_duplicates_and_keeps_order() {
        let scratch = Scratch::new("import-lines");
        let input = scratch.0.join("in.jsonl");
        std::fs::write(
            &input,
            "{\"kind\":\"sql\",\"text\":\"SELECT 1\"}\n\n{\"kind\":\"filter\",\"text\":\"SELECT 1\"}\n{\"kind\":\"sql\",\"text\":\"SELECT 1\"}\n{\"kind\":\"sql\",\"text\":\"SELECT 2\"}\n",
        )
        .expect("write");
        let out = scratch.0.join("out.jsonl");
        import_lines(&input, "imp", &out).expect("import");
        let cases = read_corpus(&out).expect("read");
        let shown: Vec<(&str, Kind, &str)> = cases
            .iter()
            .map(|case| (case.id.as_str(), case.kind, case.text.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("imp-1", Kind::Sql, "SELECT 1"),
                ("imp-2", Kind::Filter, "SELECT 1"),
                ("imp-3", Kind::Sql, "SELECT 2"),
            ]
        );
    }

    #[test]
    fn import_lines_names_a_malformed_line() {
        let scratch = Scratch::new("import-lines-bad");
        let input = scratch.0.join("in.jsonl");
        std::fs::write(
            &input,
            "{\"kind\":\"sql\",\"text\":\"ok\"}\n{\"kind\":\"shape\",\"text\":\"x\"}\n",
        )
        .expect("write");
        match import_lines(&input, "imp", &scratch.0.join("out.jsonl")) {
            Err(ToolError::Input(message)) => {
                assert!(
                    message.ends_with(":2: expected {\"kind\": \"sql\"|\"filter\", \"text\": …}"),
                    "{message}"
                );
            }
            other => panic!("expected an input error, got {other:?}"),
        }
    }

    #[test]
    fn fill_params_gives_each_kind_its_default() {
        let scratch = Scratch::new("fill-params");
        let file = scratch.0.join("cases.jsonl");
        let cases = [
            Case {
                id: "all-kinds".to_owned(),
                kind: Kind::Sql,
                text: "SELECT {a:Int}, {b:String}, {c:Float}, {d:Bool}, {e:Timestamp}".to_owned(),
                params: Map::new(),
                note: None,
            },
            Case {
                id: "bad-text".to_owned(),
                kind: Kind::Sql,
                text: "SELECT '".to_owned(),
                params: Map::new(),
                note: None,
            },
            Case {
                id: "with-note".to_owned(),
                kind: Kind::Sql,
                text: "SELECT {s:String}".to_owned(),
                params: Map::new(),
                note: Some("kept".to_owned()),
            },
            Case {
                id: "already-set".to_owned(),
                kind: Kind::Sql,
                text: "SELECT {s:String}".to_owned(),
                params: Map::from_iter([("s".to_owned(), Value::from("given"))]),
                note: None,
            },
        ];
        write_corpus(&file, &cases).expect("write");
        fill_params(&file).expect("fill");
        let filled = read_corpus(&file).expect("read");
        assert_eq!(
            filled[0].params,
            Map::from_iter([
                ("a".to_owned(), Value::from(1)),
                ("b".to_owned(), Value::from("llm")),
                ("c".to_owned(), Value::from(0.5)),
                ("d".to_owned(), Value::from(true)),
                ("e".to_owned(), Value::from("2026-01-01T00:00:00Z")),
            ])
        );
        assert!(filled[1].params.is_empty());
        assert_eq!(filled[2].params.get("s"), Some(&Value::from("llm")));
        assert_eq!(filled[2].note.as_deref(), Some("kept"));
        assert_eq!(filled[3].params.get("s"), Some(&Value::from("given")));
    }
}
