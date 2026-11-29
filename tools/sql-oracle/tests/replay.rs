//! The curated corpus replays against the golden record. `CETRA_SQL_ORACLE_BLESS=1` rewrites it.

use cetra_sql_oracle::corpus::{corpus_dir, golden_dir};
use cetra_sql_oracle::replay::compare_dir;

#[test]
fn the_curated_corpus_matches_the_golden_record() {
    let bless = std::env::var("CETRA_SQL_ORACLE_BLESS").is_ok_and(|value| value == "1");
    let failures = compare_dir(&corpus_dir(), &golden_dir(), bless);
    if !failures.is_empty() {
        panic!("{}", failures.join("\n\n"));
    }
}
