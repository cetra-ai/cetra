//! Corpus files: one case per line, read and written with the keys in a fixed order.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// What a case is asked: a SQL statement, a filter, or one expression's tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Sql,
    Filter,
    Shape,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Sql => "sql",
            Self::Filter => "filter",
            Self::Shape => "shape",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "sql" => Some(Self::Sql),
            "filter" => Some(Self::Filter),
            "shape" => Some(Self::Shape),
            _ => None,
        }
    }
}

/// One corpus case.
#[derive(Clone, PartialEq)]
pub struct Case {
    pub id: String,
    pub kind: Kind,
    pub text: String,
    /// Empty unless `kind` is `Sql`.
    pub params: Map<String, Value>,
    /// Kept by every tool; not part of the outcome.
    pub note: Option<String>,
}

// The text is corpus data, but the debug output stays short, as the golden record's does.
impl fmt::Debug for Case {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Case")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("text_len", &self.text.len())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CorpusError {
    #[error("{}: {message}", path.display())]
    Io { path: PathBuf, message: String },
    #[error("{}:{line}: {message}", path.display())]
    Line {
        path: PathBuf,
        line: usize,
        message: String,
    },
}

const KEYS: [&str; 5] = ["id", "kind", "text", "params", "note"];

fn io_error(path: &Path, error: &std::io::Error) -> CorpusError {
    CorpusError::Io {
        path: path.to_owned(),
        message: error.to_string(),
    }
}

/// Reads a corpus file. The first failing check of each line gives the error.
pub fn read_corpus(path: &Path) -> Result<Vec<Case>, CorpusError> {
    let text = std::fs::read_to_string(path).map_err(|error| io_error(path, &error))?;
    if text.starts_with('\u{feff}') {
        return Err(CorpusError::Line {
            path: path.to_owned(),
            line: 1,
            message: "the file starts with a byte order mark".to_owned(),
        });
    }
    let mut cases: Vec<Case> = Vec::new();
    let mut ids = HashSet::new();
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let case = parse_line(raw, &ids).map_err(|message| CorpusError::Line {
            path: path.to_owned(),
            line,
            message,
        })?;
        ids.insert(case.id.clone());
        cases.push(case);
    }
    Ok(cases)
}

fn parse_line(raw: &str, ids: &HashSet<String>) -> Result<Case, String> {
    if raw.trim().is_empty() {
        return Err("blank line".to_owned());
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return Err("not a JSON object".to_owned());
    };
    if let Some(key) = map.keys().find(|key| !KEYS.contains(&key.as_str())) {
        return Err(format!("unknown key \"{key}\""));
    }
    for key in ["id", "kind", "text"] {
        if !map.contains_key(key) {
            return Err(format!("missing \"{key}\""));
        }
    }
    for key in ["id", "kind", "text"] {
        if !matches!(map.get(key), Some(Value::String(_))) {
            return Err(format!("\"{key}\" must be a string"));
        }
    }
    let id = string_field(&map, "id");
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err("\"id\" must match [a-z0-9-]+".to_owned());
    }
    if ids.contains(&id) {
        return Err(format!("duplicate id \"{id}\""));
    }
    let kind = Kind::parse(&string_field(&map, "kind"))
        .ok_or_else(|| "\"kind\" must be \"sql\", \"filter\" or \"shape\"".to_owned())?;
    let params = match (kind, map.get("params")) {
        (Kind::Sql, None) => return Err("a sql case needs \"params\"".to_owned()),
        (Kind::Sql, Some(Value::Object(params))) => params.clone(),
        (Kind::Sql, Some(_)) => return Err("\"params\" must be an object".to_owned()),
        (_, Some(_)) => return Err("only a sql case may have \"params\"".to_owned()),
        (_, None) => Map::new(),
    };
    let note = match map.get("note") {
        None => None,
        Some(Value::String(note)) => Some(note.clone()),
        Some(_) => return Err("\"note\" must be a string".to_owned()),
    };
    Ok(Case {
        id,
        kind,
        text: string_field(&map, "text"),
        params,
        note,
    })
}

/// The string under `key`; the caller has checked it is present and a string.
fn string_field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Writes one line per case, keys in the order `id`, `kind`, `text`, `params`, `note`.
pub fn write_corpus(path: &Path, cases: &[Case]) -> Result<(), CorpusError> {
    let mut out = String::new();
    for case in cases {
        let mut map = Map::new();
        map.insert("id".to_owned(), Value::String(case.id.clone()));
        map.insert(
            "kind".to_owned(),
            Value::String(case.kind.name().to_owned()),
        );
        map.insert("text".to_owned(), Value::String(case.text.clone()));
        if case.kind == Kind::Sql {
            map.insert("params".to_owned(), Value::Object(case.params.clone()));
        }
        if let Some(note) = &case.note {
            map.insert("note".to_owned(), Value::String(note.clone()));
        }
        out.push_str(&Value::Object(map).to_string());
        out.push('\n');
    }
    std::fs::write(path, out).map_err(|error| io_error(path, &error))
}

/// The directory of the corpus files.
pub fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus")
}

/// The directory of the golden files.
pub fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("golden")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::tests::Scratch;

    fn case(id: &str, kind: Kind, text: &str) -> Case {
        Case {
            id: id.to_owned(),
            kind,
            text: text.to_owned(),
            params: Map::new(),
            note: None,
        }
    }

    fn malformed(raw: &str) -> String {
        let scratch = Scratch::new(&format!("malformed-{}", raw.len()));
        let path = scratch.0.join("bad.jsonl");
        std::fs::write(&path, format!("{raw}\n")).expect("write the corpus");
        match read_corpus(&path) {
            Err(CorpusError::Line { line, message, .. }) => {
                assert_eq!(line, 1, "for {raw:?}");
                message
            }
            other => panic!("expected a line error for {raw:?}, got {other:?}"),
        }
    }

    #[test]
    fn a_file_round_trips() {
        let scratch = Scratch::new("round-trip");
        let path = scratch.0.join("cases.jsonl");
        let mut sql = case("quoted", Kind::Sql, "SELECT '\"\n\0é' AS x");
        sql.params.insert("m".to_owned(), Value::from("llm"));
        sql.note = Some("a note".to_owned());
        let cases = vec![
            sql,
            case("filter-one", Kind::Filter, "status = 'error'"),
            case("shape-one", Kind::Shape, "1 + 2"),
        ];
        write_corpus(&path, &cases).expect("write");
        assert_eq!(read_corpus(&path).expect("read"), cases);
    }

    #[test]
    fn each_malformed_line_has_its_message() {
        let cases = [
            ("", "blank line"),
            ("   ", "blank line"),
            ("[1]", "not a JSON object"),
            ("{nope", "not a JSON object"),
            (
                r#"{"id":"a","kind":"sql","text":"","params":{},"extra":1}"#,
                "unknown key \"extra\"",
            ),
            (r#"{"kind":"sql","text":"","params":{}}"#, "missing \"id\""),
            (r#"{"id":"a","text":"","params":{}}"#, "missing \"kind\""),
            (r#"{"id":"a","kind":"sql","params":{}}"#, "missing \"text\""),
            (
                r#"{"id":1,"kind":"sql","text":"","params":{}}"#,
                "\"id\" must be a string",
            ),
            (
                r#"{"id":"a","kind":2,"text":"","params":{}}"#,
                "\"kind\" must be a string",
            ),
            (
                r#"{"id":"a","kind":"sql","text":null,"params":{}}"#,
                "\"text\" must be a string",
            ),
            (
                r#"{"id":"A_b","kind":"filter","text":""}"#,
                "\"id\" must match [a-z0-9-]+",
            ),
            (
                r#"{"id":"","kind":"filter","text":""}"#,
                "\"id\" must match [a-z0-9-]+",
            ),
            (
                r#"{"id":"b","kind":"other","text":""}"#,
                "\"kind\" must be \"sql\", \"filter\" or \"shape\"",
            ),
            (
                r#"{"id":"b","kind":"sql","text":""}"#,
                "a sql case needs \"params\"",
            ),
            (
                r#"{"id":"b","kind":"filter","text":"","params":{}}"#,
                "only a sql case may have \"params\"",
            ),
            (
                r#"{"id":"b","kind":"sql","text":"","params":[]}"#,
                "\"params\" must be an object",
            ),
            (
                r#"{"id":"b","kind":"filter","text":"","note":3}"#,
                "\"note\" must be a string",
            ),
        ];
        for (line, message) in cases {
            assert_eq!(malformed(line), message, "for {line:?}");
        }
    }

    #[test]
    fn a_byte_order_mark_is_named() {
        let scratch = Scratch::new("bom");
        let path = scratch.0.join("bom.jsonl");
        std::fs::write(
            &path,
            "\u{feff}{\"id\":\"a\",\"kind\":\"filter\",\"text\":\"\"}\n",
        )
        .expect("write the corpus");
        match read_corpus(&path) {
            Err(CorpusError::Line { line, message, .. }) => {
                assert_eq!(line, 1);
                assert_eq!(message, "the file starts with a byte order mark");
            }
            other => panic!("expected a line error, got {other:?}"),
        }
    }

    #[test]
    fn a_repeated_id_is_named_on_its_own_line() {
        let scratch = Scratch::new("duplicate-id");
        let path = scratch.0.join("dup.jsonl");
        let line = r#"{"id":"x","kind":"filter","text":""}"#;
        std::fs::write(&path, format!("{line}\n{line}\n")).expect("write the corpus");
        match read_corpus(&path) {
            Err(CorpusError::Line { line, message, .. }) => {
                assert_eq!(line, 2);
                assert_eq!(message, "duplicate id \"x\"");
            }
            other => panic!("expected a duplicate error, got {other:?}"),
        }
    }
}
