//! Prepares corpus files for the SQL oracle: `import-dir`, `import-lines` and `fill-params`.

use std::path::Path;

use cetra_sql_oracle::corpus::Kind;
use cetra_sql_oracle::tool;

const USAGE: &str = "usage: sql-oracle-tool import-dir <dir> <sql|filter|shape> <strip|keep> <id-prefix> <out.jsonl>\n       sql-oracle-tool import-lines <in.jsonl> <id-prefix> <out.jsonl>\n       sql-oracle-tool fill-params <file.jsonl>";

#[allow(clippy::print_stderr)] // a command-line tool
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(message) = run(&args) {
        eprintln!("{message}");
        std::process::exit(2);
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let usage = || USAGE.to_owned();
    let Some((command, rest)) = args.split_first() else {
        return Err(usage());
    };
    let result = match (command.as_str(), rest) {
        ("import-dir", [dir, kind, strip, prefix, out]) => {
            let kind = match kind.as_str() {
                "sql" => Kind::Sql,
                "filter" => Kind::Filter,
                "shape" => Kind::Shape,
                _ => return Err(usage()),
            };
            let strip = match strip.as_str() {
                "strip" => true,
                "keep" => false,
                _ => return Err(usage()),
            };
            tool::import_dir(Path::new(dir), kind, strip, prefix, Path::new(out))
        }
        ("import-lines", [input, prefix, out]) => {
            tool::import_lines(Path::new(input), prefix, Path::new(out))
        }
        ("fill-params", [file]) => tool::fill_params(Path::new(file)),
        _ => return Err(usage()),
    };
    result.map_err(|error| error.to_string())
}
