//! The generated SQL and filter texts (track SP, D-SP-9). A text is a function of its index: the
//! draw rules D1–D7 of `docs/plans/sp-sql-parser/01-m1-oracle.md` § O3 fix every draw, in order.
//! The lists below are that section's lists, in its order; a change to one changes the hashes.

use std::sync::Arc;

use cetra_column::types::{DataType, Schema};
use cetra_query::sql::{
    scores_view_schema, sessions_view_schema, spans_view_schema, traces_view_schema,
};
use serde_json::{Map, Value};

use crate::catalog::{FILTER_VIEWS, dataset_items_schema, experiment_items_schema, filter_schema};
use crate::corpus::{Case, Kind};
use crate::rng::Rng;

/// How many generated texts the record holds.
pub const GENERATED_TOTAL: usize = 20_000;

/// The seed of every generated text; the index is mixed into it (`generated_case`).
pub const GENERATOR_SEED: u64 = 0x5350_5f4d_315f_3031; // "SP_M1_01"

/// The `index`-th generated case (0-based). Even indexes are SQL, odd indexes are filters.
pub fn generated_case(index: usize) -> Case {
    build(index).0
}

/// The statement shape (1 to 16) the `index`-th case ended with, after the "requires" rule; `None` for a filter.
pub fn generated_shape(index: usize) -> Option<u8> {
    build(index).1
}

/// A column class (D3): what a column's type allows an expression to do with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Boolean.
    B,
    /// Integer.
    I,
    /// Float or decimal.
    F,
    /// String.
    S,
    /// Timestamp.
    T,
    /// List of strings.
    L,
    /// String map.
    M,
    /// Anything else; never drawn.
    X,
}

/// Which columns a `<… col>` slot may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// A column of one class.
    Of(Class),
    /// A column of every class but `X` (`c1` and `c2`).
    NotX,
}

use Class::{B, F, I, L, M, S, T, X};
use Pick::{NotX, Of};

/// One piece of a template, processed in order (D1).
enum Part {
    /// Written as it is.
    Text(&'static str),
    /// `<t>`: the table of the statement.
    Table,
    /// `<C col>`: one column of class `C` (D3).
    Col(Class),
    /// A named column: the first occurrence draws it, the later ones repeat it (D4).
    Var(usize, Pick),
    /// `<lit C>`: one literal of class `C`.
    Lit(Class),
    /// `<expr C>`: an expression of class `C`, one level deeper than the enclosing one.
    Expr(Class),
    /// `<sql_expr C>`: an expression of class `C` that may use SQL-only syntax (D7).
    SqlExpr(Class),
    /// A pick of one of these texts.
    Choice(&'static [&'static str]),
    /// `<agg>`: one of these templates, picked with one draw.
    Agg(&'static [&'static [Part]]),
}

/// One alternative of a list of expressions.
struct Alt {
    /// Marked *leaf* in the list: taken at depth 3 (D6).
    leaf: bool,
    /// The alternative's template.
    parts: &'static [Part],
    /// Used instead of `parts` when the table has no `L` column (SQL-only alternatives).
    without_l: Option<&'static [Part]>,
}

const fn alt(parts: &'static [Part]) -> Alt {
    Alt {
        leaf: false,
        parts,
        without_l: None,
    }
}

const fn leaf(parts: &'static [Part]) -> Alt {
    Alt {
        leaf: true,
        parts,
        without_l: None,
    }
}

/// One statement shape: the classes it requires, and its template.
struct Shape {
    requires: &'static [Class],
    parts: &'static [Part],
}

// The literals (`lit(class)`): one pick each.
const LIT_B: &[&str] = &["true", "false"];
const LIT_I: &[&str] = &["0", "1", "7", "100", "1000000", "9223372036854775807"];
const LIT_F: &[&str] = &["0.5", "1.0", "5e9", ".25", "1e-3"];
const LIT_S: &[&str] = &[
    "'a'",
    "'gpt-5%'",
    "''",
    "'it''s'",
    "'é'",
    "'error'",
    "'%refund%'",
];
const LIT_T: &[&str] = &[
    "now()",
    "now() - INTERVAL '1 hour'",
    "now() - INTERVAL '7 days'",
];
const LIT_L: &[&str] = &["['a']", "['a', 'b']"];

// The scalar expressions (`expr(class, depth)`).
const EXPR_B: &[Alt] = &[
    leaf(&[Part::Col(S), Part::Text(" = "), Part::Lit(S)]),
    leaf(&[Part::Col(I), Part::Text(" > "), Part::Lit(I)]),
    alt(&[Part::Expr(B), Part::Text(" AND "), Part::Expr(B)]),
    alt(&[Part::Expr(B), Part::Text(" OR "), Part::Expr(B)]),
    alt(&[Part::Text("NOT "), Part::Expr(B)]),
    alt(&[Part::Text("("), Part::Expr(B), Part::Text(")")]),
    alt(&[Part::Col(S), Part::Text(" IS NULL")]),
    alt(&[Part::Col(S), Part::Text(" IS NOT NULL")]),
    alt(&[Part::Col(S), Part::Text(" LIKE "), Part::Lit(S)]),
    alt(&[Part::Col(S), Part::Text(" ILIKE "), Part::Lit(S)]),
    alt(&[Part::Col(S), Part::Text(" NOT LIKE "), Part::Lit(S)]),
    alt(&[
        Part::Col(S),
        Part::Text(" IN ("),
        Part::Lit(S),
        Part::Text(", "),
        Part::Lit(S),
        Part::Text(")"),
    ]),
    alt(&[
        Part::Col(I),
        Part::Text(" NOT IN ("),
        Part::Lit(I),
        Part::Text(", "),
        Part::Lit(I),
        Part::Text(")"),
    ]),
    alt(&[
        Part::Expr(I),
        Part::Text(" BETWEEN "),
        Part::Lit(I),
        Part::Text(" AND "),
        Part::Lit(I),
    ]),
    alt(&[Part::Expr(F), Part::Text(" >= "), Part::Lit(F)]),
    alt(&[Part::Expr(I), Part::Text(" <> "), Part::Lit(I)]),
    alt(&[Part::Expr(I), Part::Text(" != "), Part::Lit(I)]),
    alt(&[Part::Expr(T), Part::Text(" > "), Part::Lit(T)]),
    alt(&[Part::Col(L), Part::Text(" @> "), Part::Lit(L)]),
    alt(&[Part::Col(M), Part::Text("['k'] = "), Part::Lit(S)]),
    alt(&[Part::Col(S), Part::Text(" IS DISTINCT FROM "), Part::Lit(S)]),
    alt(&[
        Part::Col(S),
        Part::Text(" IS NOT DISTINCT FROM "),
        Part::Lit(S),
    ]),
    alt(&[Part::Col(B)]),
    alt(&[
        Part::Text("array_has("),
        Part::Col(L),
        Part::Text(", "),
        Part::Lit(S),
        Part::Text(")"),
    ]),
];

const EXPR_I: &[Alt] = &[
    leaf(&[Part::Col(I)]),
    leaf(&[Part::Lit(I)]),
    alt(&[Part::Expr(I), Part::Text(" + "), Part::Expr(I)]),
    alt(&[Part::Expr(I), Part::Text(" - "), Part::Expr(I)]),
    alt(&[Part::Expr(I), Part::Text(" * "), Part::Lit(I)]),
    alt(&[Part::Expr(I), Part::Text(" % "), Part::Lit(I)]),
    alt(&[Part::Text("-("), Part::Expr(I), Part::Text(")")]),
    alt(&[Part::Text("("), Part::Expr(I), Part::Text(")")]),
    alt(&[Part::Text("length("), Part::Expr(S), Part::Text(")")]),
    alt(&[Part::Text("abs("), Part::Expr(I), Part::Text(")")]),
    alt(&[Part::Text("array_length("), Part::Col(L), Part::Text(")")]),
    alt(&[
        Part::Text("CAST("),
        Part::Expr(S),
        Part::Text(" AS BIGINT)"),
    ]),
    alt(&[Part::Expr(S), Part::Text("::BIGINT")]),
    alt(&[
        Part::Text("coalesce("),
        Part::Col(I),
        Part::Text(", "),
        Part::Lit(I),
        Part::Text(")"),
    ]),
];

const EXPR_F: &[Alt] = &[
    leaf(&[Part::Col(F)]),
    leaf(&[Part::Lit(F)]),
    alt(&[Part::Expr(F), Part::Text(" / "), Part::Lit(F)]),
    alt(&[Part::Expr(I), Part::Text(" / "), Part::Lit(F)]),
    alt(&[
        Part::Text("CAST("),
        Part::Expr(I),
        Part::Text(" AS DOUBLE)"),
    ]),
    alt(&[Part::Expr(I), Part::Text("::DOUBLE")]),
    alt(&[Part::Text("abs("), Part::Expr(F), Part::Text(")")]),
];

const EXPR_S: &[Alt] = &[
    leaf(&[Part::Col(S)]),
    leaf(&[Part::Lit(S)]),
    alt(&[Part::Text("lower("), Part::Expr(S), Part::Text(")")]),
    alt(&[Part::Text("upper("), Part::Expr(S), Part::Text(")")]),
    alt(&[
        Part::Text("coalesce("),
        Part::Col(S),
        Part::Text(", "),
        Part::Lit(S),
        Part::Text(")"),
    ]),
    alt(&[Part::Col(M), Part::Text("['k']")]),
    alt(&[
        Part::Text("CAST("),
        Part::Expr(I),
        Part::Text(" AS VARCHAR)"),
    ]),
    alt(&[Part::Expr(I), Part::Text("::VARCHAR")]),
];

const EXPR_T: &[Alt] = &[
    leaf(&[Part::Col(T)]),
    leaf(&[Part::Lit(T)]),
    alt(&[
        Part::Text("date_trunc('day', "),
        Part::Col(T),
        Part::Text(")"),
    ]),
    alt(&[Part::Col(T), Part::Text(" - INTERVAL '1 hour'")]),
];

// The SQL-only alternatives of `sql_expr(class, depth)`.
const SQL_B: &[Alt] = &[
    alt(&[
        Part::Expr(S),
        Part::Text(" || "),
        Part::Lit(S),
        Part::Text(" = "),
        Part::Lit(S),
    ]),
    alt(&[
        Part::Text("starts_with("),
        Part::Expr(S),
        Part::Text(", "),
        Part::Lit(S),
        Part::Text(")"),
    ]),
    alt(&[Part::Expr(I), Part::Text(" IS NOT NULL")]),
    alt(&[
        Part::Text("CASE WHEN "),
        Part::Expr(B),
        Part::Text(" THEN "),
        Part::Lit(B),
        Part::Text(" ELSE "),
        Part::Lit(B),
        Part::Text(" END"),
    ]),
    alt(&[
        Part::Expr(T),
        Part::Text(" > TIMESTAMP '2026-01-01T00:00:00Z'"),
    ]),
    Alt {
        leaf: false,
        parts: &[Part::Col(L), Part::Text(" @> ARRAY['beta']")],
        without_l: Some(&[
            Part::Expr(S),
            Part::Text(" IN ("),
            Part::Lit(S),
            Part::Text(")"),
        ]),
    },
];

const SQL_I: &[Alt] = &[
    alt(&[
        Part::Text("CASE WHEN "),
        Part::Expr(B),
        Part::Text(" THEN "),
        Part::Expr(I),
        Part::Text(" ELSE "),
        Part::Lit(I),
        Part::Text(" END"),
    ]),
    alt(&[
        Part::Text("TRY_CAST("),
        Part::Expr(S),
        Part::Text(" AS BIGINT)"),
    ]),
    alt(&[
        Part::Text("EXTRACT(hour FROM "),
        Part::Col(T),
        Part::Text(")"),
    ]),
    alt(&[
        Part::Text("strpos("),
        Part::Expr(S),
        Part::Text(", "),
        Part::Lit(S),
        Part::Text(")"),
    ]),
];

const SQL_F: &[Alt] = &[
    alt(&[Part::Text("round("), Part::Expr(F), Part::Text(", 2)")]),
    alt(&[Part::Text("power("), Part::Expr(F), Part::Text(", 2)")]),
    alt(&[
        Part::Text("TRY_CAST("),
        Part::Expr(S),
        Part::Text(" AS DOUBLE)"),
    ]),
];

const SQL_S: &[Alt] = &[
    alt(&[Part::Expr(S), Part::Text(" || "), Part::Lit(S)]),
    alt(&[Part::Text("substr("), Part::Expr(S), Part::Text(", 1, 3)")]),
    alt(&[
        Part::Text("SUBSTRING("),
        Part::Expr(S),
        Part::Text(" FROM 1 FOR 3)"),
    ]),
    alt(&[Part::Text("trim("), Part::Expr(S), Part::Text(")")]),
    alt(&[
        Part::Text("CASE "),
        Part::Col(S),
        Part::Text(" WHEN "),
        Part::Lit(S),
        Part::Text(" THEN "),
        Part::Lit(S),
        Part::Text(" ELSE "),
        Part::Lit(S),
        Part::Text(" END"),
    ]),
    alt(&[
        Part::Text("concat("),
        Part::Expr(S),
        Part::Text(", "),
        Part::Lit(S),
        Part::Text(")"),
    ]),
    alt(&[Part::Text("{p0:String}")]),
];

const SQL_T: &[Alt] = &[
    alt(&[
        Part::Text("date_trunc('hour', "),
        Part::Col(T),
        Part::Text(")"),
    ]),
    alt(&[Part::Text("{p1:Timestamp}")]),
    alt(&[Part::Text("TIMESTAMP '2026-01-01T00:00:00Z'")]),
];

/// The `<agg>` alternatives of shape 4.
const AGG: &[&[Part]] = &[
    &[Part::Text("sum("), Part::Col(I), Part::Text(")")],
    &[Part::Text("avg("), Part::Col(I), Part::Text(")")],
    &[Part::Text("min("), Part::Col(I), Part::Text(")")],
    &[Part::Text("max("), Part::Col(I), Part::Text(")")],
    &[Part::Text("count(DISTINCT "), Part::Col(S), Part::Text(")")],
    &[
        Part::Text("count(*) FILTER (WHERE "),
        Part::Expr(B),
        Part::Text(")"),
    ],
    &[
        Part::Text("approx_percentile_cont("),
        Part::Col(I),
        Part::Text(", 0.95)"),
    ],
    &[Part::Text("bool_or("), Part::Expr(B), Part::Text(")")],
];

/// The sixteen statement shapes, in the order of § O3 (shape `n` is `SHAPES[n - 1]`).
const SHAPES: [Shape; 16] = [
    Shape {
        requires: &[],
        parts: &[
            Part::Text("SELECT "),
            Part::Var(0, NotX),
            Part::Text(", "),
            Part::Var(1, NotX),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
            Part::Text(" ORDER BY "),
            Part::Var(0, NotX),
            Part::Text(" LIMIT "),
            Part::Choice(&["1", "10", "100"]),
        ],
    },
    Shape {
        requires: &[],
        parts: &[
            Part::Text("SELECT * FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
            Part::Text(" LIMIT 10"),
        ],
    },
    Shape {
        requires: &[S],
        parts: &[
            Part::Text("SELECT "),
            Part::Var(0, Of(S)),
            Part::Text(", count(*) AS n FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
            Part::Text(" GROUP BY "),
            Part::Var(0, Of(S)),
            Part::Text(" ORDER BY n DESC LIMIT 5"),
        ],
    },
    Shape {
        requires: &[S],
        parts: &[
            Part::Text("SELECT "),
            Part::Col(S),
            Part::Text(", "),
            Part::Agg(AGG),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" GROUP BY 1 HAVING count(*) > "),
            Part::Lit(I),
            Part::Text(" ORDER BY 2 DESC"),
        ],
    },
    Shape {
        requires: &[],
        parts: &[
            Part::Text("SELECT "),
            Part::SqlExpr(S),
            Part::Text(" AS a, "),
            Part::SqlExpr(I),
            Part::Text(" AS b, "),
            Part::SqlExpr(T),
            Part::Text(" AS c FROM "),
            Part::Table,
            Part::Text(" ORDER BY b DESC NULLS LAST, a LIMIT 20 OFFSET 5"),
        ],
    },
    Shape {
        requires: &[],
        parts: &[
            Part::Text("SELECT "),
            Part::SqlExpr(I),
            Part::Text(" FROM "),
            Part::Table,
        ],
    },
    Shape {
        requires: &[],
        parts: &[
            Part::Text("SELECT "),
            Part::SqlExpr(S),
            Part::Text(", "),
            Part::SqlExpr(F),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
        ],
    },
    Shape {
        requires: &[S],
        parts: &[
            Part::Text("WITH x AS (SELECT "),
            Part::Col(S),
            Part::Text(" AS k, count(*) AS n FROM "),
            Part::Table,
            Part::Text(" GROUP BY 1) SELECT k, n FROM x WHERE n > "),
            Part::Lit(I),
            Part::Text(" ORDER BY n DESC LIMIT 10"),
        ],
    },
    Shape {
        requires: &[],
        parts: &[
            Part::Text("SELECT "),
            Part::Var(0, NotX),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
            Part::Text(" UNION ALL SELECT "),
            Part::Var(0, NotX),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
        ],
    },
    Shape {
        requires: &[S],
        parts: &[
            Part::Text("SELECT DISTINCT "),
            Part::Col(S),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" ORDER BY 1"),
        ],
    },
    Shape {
        requires: &[S, I],
        parts: &[
            Part::Text("SELECT "),
            Part::Var(0, Of(S)),
            Part::Text(", row_number() OVER (PARTITION BY "),
            Part::Var(0, Of(S)),
            Part::Text(" ORDER BY "),
            Part::Col(I),
            Part::Text(" DESC) AS rn FROM "),
            Part::Table,
        ],
    },
    Shape {
        requires: &[S, I, T],
        parts: &[
            Part::Text("SELECT "),
            Part::Var(0, Of(S)),
            Part::Text(", sum("),
            Part::Col(I),
            Part::Text(") OVER (PARTITION BY "),
            Part::Var(0, Of(S)),
            Part::Text(" ORDER BY "),
            Part::Col(T),
            Part::Text(" ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS s FROM "),
            Part::Table,
        ],
    },
    Shape {
        requires: &[S, I],
        parts: &[
            Part::Text("SELECT a."),
            Part::Var(0, Of(S)),
            Part::Text(", b."),
            Part::Var(0, Of(S)),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" AS a JOIN "),
            Part::Table,
            Part::Text(" AS b ON a."),
            Part::Var(0, Of(S)),
            Part::Text(" = b."),
            Part::Var(0, Of(S)),
            Part::Text(" WHERE a."),
            Part::Col(I),
            Part::Text(" > "),
            Part::Lit(I),
            Part::Text(" LIMIT 10"),
        ],
    },
    Shape {
        requires: &[S],
        parts: &[
            Part::Text("SELECT "),
            Part::Var(0, Of(S)),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::Var(0, Of(S)),
            Part::Text(" IN (SELECT "),
            Part::Var(0, Of(S)),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
            Part::Text(") LIMIT 10"),
        ],
    },
    Shape {
        requires: &[],
        parts: &[
            Part::Text("EXPLAIN SELECT "),
            Part::Var(0, NotX),
            Part::Text(" FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
        ],
    },
    Shape {
        requires: &[],
        parts: &[
            Part::Text("SELECT * FROM (SELECT "),
            Part::Var(0, NotX),
            Part::Text(" AS v FROM "),
            Part::Table,
            Part::Text(" WHERE "),
            Part::SqlExpr(B),
            Part::Text(") AS d LIMIT 3"),
        ],
    },
];

/// The generator state of one case: its stream, the table it draws columns from, and the
/// table's columns in schema order.
struct Gen {
    rng: Rng,
    /// The table's name, for `<t>` (empty for a filter).
    table: &'static str,
    cols: Vec<(String, Class)>,
}

/// Builds the `index`-th case and its shape.
fn build(index: usize) -> (Case, Option<u8>) {
    let seed = GENERATOR_SEED ^ (index as u64).wrapping_mul(0x2545_f491_4f6c_dd1d);
    let mut state = Gen {
        rng: Rng::new(seed),
        table: "",
        cols: Vec::new(),
    };
    if index.is_multiple_of(2) {
        let (table, schema) = sql_table(state.rng.below(14));
        state.table = table;
        state.cols = columns(&schema);
        let mut shape = state.rng.below(16) + 1;
        while !state.fits_shape(shape) {
            shape = shape % 16 + 1;
        }
        let mut vars: Vec<Option<String>> = vec![None; 2];
        let mut text = String::new();
        state.run(SHAPES[(shape - 1) as usize].parts, 0, &mut vars, &mut text);
        let text = state.faults(text, true);
        let params = params_of(&text);
        let case = Case {
            id: format!("gen-{index}"),
            kind: Kind::Sql,
            text,
            params,
            note: None,
        };
        (case, Some(shape as u8))
    } else {
        let view = FILTER_VIEWS[(index / 2) % 4];
        state.cols = columns(&filter_schema(view));
        let text = state.expr(B, 0);
        let text = state.faults(text, false);
        let case = Case {
            id: format!("gen-{index}"),
            kind: Kind::Filter,
            text,
            params: Map::new(),
            note: None,
        };
        (case, None)
    }
}

/// The table of an SQL statement, by its draw (`below(14)`).
fn sql_table(draw: u64) -> (&'static str, Arc<Schema>) {
    match draw {
        0..=2 => ("spans", spans_view_schema()),
        3..=5 => ("traces", traces_view_schema()),
        6..=8 => ("scores", scores_view_schema()),
        9..=11 => ("sessions", sessions_view_schema()),
        12 => ("dataset_items", dataset_items_schema()),
        _ => ("experiment_items", experiment_items_schema()),
    }
}

/// The columns of a schema, each with its class, in schema order.
fn columns(schema: &Schema) -> Vec<(String, Class)> {
    schema
        .fields()
        .iter()
        .map(|field| (field.name.clone(), class_of(&field.data_type)))
        .collect()
}

/// The class of a column type.
fn class_of(data_type: &DataType) -> Class {
    match data_type {
        DataType::Bool => B,
        DataType::I64 => I,
        DataType::F64 | DataType::Decimal128 { .. } => F,
        DataType::Utf8 => S,
        DataType::TimestampNs { .. } => T,
        DataType::List(inner) if **inner == DataType::Utf8 => L,
        DataType::MapUtf8 => M,
        DataType::List(_)
        | DataType::Null
        | DataType::Date
        | DataType::Interval
        | DataType::Binary
        | DataType::FixedBytes8
        | DataType::FixedBytes16
        | DataType::Events
        | DataType::Links => X,
    }
}

/// The parameters a text names, in the order `p0`, `p1`.
fn params_of(text: &str) -> Map<String, Value> {
    let mut params = Map::new();
    if text.contains("{p0:String}") {
        params.insert("p0".to_owned(), Value::from("llm"));
    }
    if text.contains("{p1:Timestamp}") {
        params.insert("p1".to_owned(), Value::from("2026-01-01T00:00:00Z"));
    }
    params
}

/// The alternatives of `expr(class, …)`.
fn expr_alts(class: Class) -> &'static [Alt] {
    match class {
        B => EXPR_B,
        I => EXPR_I,
        F => EXPR_F,
        S => EXPR_S,
        T => EXPR_T,
        L | M | X => unreachable!("no expression of this class is drawn (D6, D7)"),
    }
}

/// The SQL-only alternatives of `sql_expr(class, …)`.
fn sql_only_alts(class: Class) -> &'static [Alt] {
    match class {
        B => SQL_B,
        I => SQL_I,
        F => SQL_F,
        S => SQL_S,
        T => SQL_T,
        L | M | X => unreachable!("no SQL-only expression of this class exists (D7)"),
    }
}

/// The literals of `lit(class)`.
fn literals(class: Class) -> &'static [&'static str] {
    match class {
        B => LIT_B,
        I => LIT_I,
        F => LIT_F,
        S => LIT_S,
        T => LIT_T,
        L => LIT_L,
        M | X => unreachable!("no literal of this class is drawn (D3)"),
    }
}

impl Gen {
    /// True when the table has a column of `class`.
    fn has(&self, class: Class) -> bool {
        self.cols.iter().any(|(_, column)| *column == class)
    }

    /// True when a statement shape's required classes are all present.
    fn fits_shape(&self, shape: u64) -> bool {
        SHAPES[(shape - 1) as usize]
            .requires
            .iter()
            .all(|class| self.has(*class))
    }

    /// D5: an alternative that holds `<L col>` or `<M col>` fits only a table that has one.
    fn fits(&self, parts: &[Part]) -> bool {
        let holds = |class: Class| {
            parts
                .iter()
                .any(|part| matches!(part, Part::Col(column) if *column == class))
        };
        (!holds(L) || self.has(L)) && (!holds(M) || self.has(M))
    }

    /// D3: one column of the pick, in schema order; without one, a literal of the class.
    fn col(&mut self, pick: Pick) -> String {
        let names: Vec<String> = self
            .cols
            .iter()
            .filter(|(_, column)| match pick {
                Of(class) => *column == class,
                NotX => *column != X,
            })
            .map(|(name, _)| name.clone())
            .collect();
        if names.is_empty() {
            return match pick {
                Of(class @ (B | I | F | S | T)) => self.lit(class),
                _ => unreachable!(
                    "L and M have no fallback (D5); every view has a column not of class X"
                ),
            };
        }
        self.rng.pick(&names).clone()
    }

    /// `lit(class)`: one pick of the class's literals.
    fn lit(&mut self, class: Class) -> String {
        (*self.rng.pick(literals(class))).to_owned()
    }

    /// Processes a template in order (D1), appending to `out`.
    fn run(&mut self, parts: &[Part], depth: u32, vars: &mut [Option<String>], out: &mut String) {
        for part in parts {
            match part {
                Part::Text(text) => out.push_str(text),
                Part::Table => out.push_str(self.table),
                Part::Col(class) => {
                    let text = self.col(Of(*class));
                    out.push_str(&text);
                }
                Part::Var(id, pick) => {
                    if vars[*id].is_none() {
                        vars[*id] = Some(self.col(*pick));
                    }
                    out.push_str(&vars[*id].clone().unwrap_or_default());
                }
                Part::Lit(class) => {
                    let text = self.lit(*class);
                    out.push_str(&text);
                }
                Part::Expr(class) => {
                    let text = self.expr(*class, depth + 1);
                    out.push_str(&text);
                }
                Part::SqlExpr(class) => {
                    let text = self.sql_expr(*class, depth);
                    out.push_str(&text);
                }
                Part::Choice(items) => out.push_str(self.rng.pick(items)),
                Part::Agg(alternatives) => {
                    let index = self.rng.below(alternatives.len() as u64) as usize;
                    self.run(alternatives[index], depth, vars, out);
                }
            }
        }
    }

    /// `expr(class, depth)` (D2, D5, D6).
    fn expr(&mut self, class: Class, depth: u32) -> String {
        let alts = expr_alts(class);
        let index = if depth >= 3 {
            alts.iter().position(|alt| alt.leaf).unwrap_or(0)
        } else {
            let mut index = self.rng.below(alts.len() as u64) as usize;
            while !self.fits(alts[index].parts) {
                index = (index + 1) % alts.len();
            }
            index
        };
        let mut out = String::new();
        self.run(alts[index].parts, depth, &mut [], &mut out);
        out
    }

    /// `sql_expr(class, depth)` (D7).
    fn sql_expr(&mut self, class: Class, depth: u32) -> String {
        if self.rng.chance(1, 2) {
            return self.expr(class, depth);
        }
        let alts = sql_only_alts(class);
        let alt = &alts[self.rng.below(alts.len() as u64) as usize];
        let parts = match alt.without_l {
            Some(fallback) if !self.has(L) => fallback,
            _ => alt.parts,
        };
        let mut out = String::new();
        self.run(parts, depth, &mut [], &mut out);
        out
    }

    /// The faults (§ O3): one draw of 1 in 10, then one or, with 1 in 4, two faults.
    fn faults(&mut self, text: String, sql: bool) -> String {
        if !self.rng.chance(1, 10) {
            return text;
        }
        let first = self.rng.below(8);
        let text = apply_fault(first, text, sql);
        if self.rng.chance(1, 4) {
            let second = self.rng.below(8);
            return apply_fault(second, text, sql);
        }
        text
    }
}

/// Applies fault `fault` (0 is F1 … 7 is F8) to a text. A filter takes F1, F2, F5 and F6; the
/// other faults leave a filter as it is.
fn apply_fault(fault: u64, text: String, sql: bool) -> String {
    match (fault, sql) {
        (0, true) => {
            if text.contains(" WHERE ") {
                text.replacen(" WHERE ", " WHERE nope_col = 1 AND ", 1)
            } else if [" GROUP BY", " ORDER BY", " LIMIT", " UNION", " HAVING"]
                .iter()
                .all(|keyword| !text.contains(*keyword))
            {
                format!("{text} WHERE nope_col = 1")
            } else {
                text
            }
        }
        (0, false) => format!("nope_col = 1 AND {text}"),
        (1, true) => text.replacen("SELECT ", "SELECT repeat('x', 3), ", 1),
        (1, false) => format!("repeat('x', 3) = 'x' AND {text}"),
        (2, true) => format!("WITH RECURSIVE r AS (SELECT 1) {text}"),
        (3, true) => text.replacen("SELECT ", "SELECT DISTINCT ON (repeat('x', 2)) ", 1),
        (4, true) => format!("{text}; SELECT 2"),
        (4, false) => format!("{text} extra"),
        (5, _) => format!("{text} )"),
        (6, true) => text.replacen(" JOIN ", " NATURAL JOIN ", 1),
        (7, true) => text.replacen(" FROM ", " INTO z FROM ", 1),
        _ => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Every case of the set, with its shape, from one build each.
    fn all() -> Vec<(Case, Option<u8>)> {
        (0..GENERATED_TOTAL).map(build).collect()
    }

    #[test]
    fn a_case_is_a_function_of_its_index() {
        let first = generated_case(7);
        let again = generated_case(7);
        assert_eq!(first.text, again.text);
        assert_eq!(first.params, again.params);
        assert_ne!(first.text, generated_case(9).text);
    }

    #[test]
    fn even_is_sql_and_odd_is_filter() {
        for index in 0_usize..200 {
            let expected = if index.is_multiple_of(2) {
                Kind::Sql
            } else {
                Kind::Filter
            };
            assert_eq!(generated_case(index).kind, expected, "index {index}");
        }
    }

    #[test]
    fn every_statement_shape_and_fault_appears() {
        let cases = all();
        let shapes: HashSet<u8> = cases
            .iter()
            .enumerate()
            .filter(|(index, _)| index % 2 == 0)
            .filter_map(|(_, (_, shape))| *shape)
            .collect();
        assert_eq!(shapes, (1..=16).collect::<HashSet<u8>>());
        assert_eq!(generated_shape(1), None);
        for (index, (case, shape)) in cases.iter().enumerate() {
            if index % 2 == 1 {
                assert_eq!(*shape, None, "index {index}");
                assert_eq!(case.kind, Kind::Filter);
            }
        }
        for marker in [
            "nope_col",
            "repeat('x', 3)",
            "WITH RECURSIVE",
            "DISTINCT ON",
            "; SELECT 2",
            " )",
            "NATURAL JOIN",
            "INTO z",
        ] {
            assert!(
                cases.iter().any(|(case, _)| case.text.contains(marker)),
                "no generated text has {marker:?}"
            );
        }
    }

    #[test]
    fn a_parameter_case_carries_its_value() {
        let mut saw_p0 = false;
        let mut saw_p1 = false;
        for (case, _) in all() {
            if case.text.contains("{p0:String}") {
                saw_p0 = true;
                assert_eq!(case.params.get("p0"), Some(&Value::from("llm")));
            }
            if case.text.contains("{p1:Timestamp}") {
                saw_p1 = true;
                assert_eq!(
                    case.params.get("p1"),
                    Some(&Value::from("2026-01-01T00:00:00Z"))
                );
            }
            if !case.text.contains("{p0:String}") && !case.text.contains("{p1:Timestamp}") {
                assert!(case.params.is_empty(), "{:?}", case.id);
            }
        }
        assert!(saw_p0 && saw_p1);
    }

    #[test]
    fn some_cases_are_pinned() {
        let pinned: [(usize, &str); 10] = [
            (
                0,
                "SELECT a.input, b.input FROM experiment_items AS a JOIN experiment_items AS b ON a.input = b.input WHERE a.dataset_version > 1 LIMIT 10",
            ),
            (1, "release IN ('é', 'a')"),
            (
                2,
                "SELECT scope_version, sum(duration_ns) OVER (PARTITION BY scope_version ORDER BY ingest_time ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS s FROM spans",
            ),
            (3, "coalesce(duration_ns, 7) % 0 BETWEEN 1 AND 7"),
            (
                4,
                "SELECT data_type FROM scores WHERE data_type IN (SELECT data_type FROM scores WHERE '%refund%' IN ('gpt-5%')) LIMIT 10",
            ),
            (
                10,
                "SELECT expected_output FROM experiment_items WHERE expected_output IN (SELECT expected_output FROM experiment_items WHERE CAST((dataset_version) AS VARCHAR) IN ('it''s')) LIMIT 10",
            ),
            (15, "nope_col = 1 AND 1000000 > 100"),
            (39, "metadata['k'] = '%refund%'"),
            (
                68,
                "SELECT substr(coalesce(input_format, 'it''s'), 1, 3) AS a, EXTRACT(hour FROM ingest_time) AS b, {p1:Timestamp} AS c FROM spans ORDER BY b DESC NULLS LAST, a LIMIT 20 OFFSET 5",
            ),
            (
                316,
                "SELECT expected_output, bool_or(dataset_version / 0.5 >= 0.5) FROM dataset_items GROUP BY 1 HAVING count(*) > 1000000 ORDER BY 2 DESC",
            ),
        ];
        for (index, text) in pinned {
            assert_eq!(generated_case(index).text, text, "index {index}");
        }
        assert_eq!(
            generated_case(68).params.get("p1"),
            Some(&Value::from("2026-01-01T00:00:00Z"))
        );
    }
}
