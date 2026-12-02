//! Pinned OpenAssistant oasst2 text corpus loader (matches `crates/storage/tests/common/corpus.rs`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::error::BenchError;

pub(crate) const CORPUS_SHA256: &str =
    "a9f240c4c77aa1378364f70d37e753c07ba284e247b019d700e1947a0e5da751";
pub(crate) const MAX_TEXT: usize = 4 * 1024;

#[derive(Debug)]
pub(crate) struct Corpus {
    texts: Vec<String>,
    turns: Vec<(u32, u32)>,
}

#[derive(serde::Deserialize)]
struct Line {
    message_id: String,
    parent_id: Option<String>,
    text: String,
    role: String,
    lang: String,
}

struct Kept {
    id: String,
    parent: Option<String>,
    role: String,
    text: String,
}

impl Corpus {
    pub(crate) fn load(path: &Path) -> Result<Self, BenchError> {
        let bytes = std::fs::read(path)
            .map_err(|err| BenchError::Corpus(format!("cannot read {}: {err}", path.display())))?;
        if hex::encode(Sha256::digest(&bytes)) != CORPUS_SHA256 {
            return Err(BenchError::Corpus("corpus SHA-256 mismatch".to_owned()));
        }
        let reader = BufReader::new(GzDecoder::new(bytes.as_slice()));
        let mut kept = Vec::new();
        for (number, line) in reader.lines().enumerate() {
            let line = line
                .map_err(|err| BenchError::Corpus(format!("corpus line {}: {err}", number + 1)))?;
            let parsed: Line = serde_json::from_str(&line).map_err(|_| {
                BenchError::Corpus(format!("corpus line {}: invalid json", number + 1))
            })?;
            if parsed.lang == "en" && !parsed.text.is_empty() {
                kept.push(Kept {
                    id: parsed.message_id,
                    parent: parsed.parent_id,
                    role: parsed.role,
                    text: cut(&parsed.text, MAX_TEXT).to_owned(),
                });
            }
        }
        Self::from_kept(&kept)
    }

    fn from_kept(kept: &[Kept]) -> Result<Self, BenchError> {
        let mut index: HashMap<&str, (u32, &str)> = HashMap::with_capacity(kept.len());
        let mut texts = Vec::with_capacity(kept.len());
        for message in kept {
            let at = u32::try_from(texts.len())
                .map_err(|_| BenchError::Corpus("corpus too large".to_owned()))?;
            index.insert(message.id.as_str(), (at, message.role.as_str()));
            texts.push(message.text.clone());
        }
        let mut turns = Vec::new();
        for (answer, message) in (0_u32..).zip(kept) {
            if message.role != "assistant" {
                continue;
            }
            let Some(parent) = message.parent.as_deref() else {
                continue;
            };
            if let Some(&(prompt, "prompter")) = index.get(parent) {
                turns.push((prompt, answer));
            }
        }
        if texts.len() < 50_000 || turns.len() < 30_000 {
            return Err(BenchError::Corpus(format!(
                "corpus has {} texts and {} turns: not the pinned file",
                texts.len(),
                turns.len()
            )));
        }
        Ok(Self { texts, turns })
    }

    pub(crate) fn text(&self, index: usize) -> &str {
        &self.texts[index % self.texts.len()]
    }

    pub(crate) fn texts(&self) -> usize {
        self.texts.len()
    }

    pub(crate) fn turn(&self, index: usize) -> (&str, &str) {
        let (prompt, answer) = self.turns[index % self.turns.len()];
        (&self.texts[prompt as usize], &self.texts[answer as usize])
    }

    pub(crate) fn turns(&self) -> usize {
        self.turns.len()
    }

    #[cfg(test)]
    pub(crate) fn synthetic() -> Self {
        let texts = vec![
            "Explain how photosynthesis converts sunlight into chemical energy in plants.".to_owned(),
            "Photosynthesis uses chlorophyll to turn carbon dioxide and water into glucose and oxygen.".to_owned(),
            "Write a short Python function to compute Fibonacci numbers iteratively.".to_owned(),
            "Here is an iterative Python function that returns the nth Fibonacci number in O(n) time.".to_owned(),
            "Summarize the trade-offs between columnar and row-oriented storage engines.".to_owned(),
            "Columnar stores accelerate analytical scans and compression, while row stores optimize point writes.".to_owned(),
        ];
        let turns = vec![(0, 1), (2, 3), (4, 5)];
        Self { texts, turns }
    }
}

pub(crate) fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
