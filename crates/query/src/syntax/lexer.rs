//! Single-pass zero-copy SQL & Filter DSL lexer and keyword table.

use crate::error::InvalidQuery;
use crate::text::{TextKind, TextLimits};

use super::span::{Span, end_of};

/// Single lexical token referencing the original input `&'a str`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    /// Token payload.
    pub kind: TokenKind<'a>,
    /// 1-based start position.
    pub span: Span,
}

/// Lean token kinds for Cetra Filter DSL and Shape B SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind<'a> {
    /// Unquoted identifier.
    Ident(&'a str),
    /// Raw interior slice of a double-quoted `"..."` identifier (before `""` unescaping).
    QuotedIdent(&'a str),
    /// SQL keyword.
    Keyword(Keyword),
    /// Numeric literal text.
    Number(&'a str),
    /// Raw interior slice of a single-quoted `'...'` string (before `''` unescaping).
    String(&'a str),
    /// Raw hex digits of `X'...'`.
    HexString(&'a str),
    /// Native `{name:Type}` parameter placeholder (`index` stamped by `sql::params::bind_placeholders`).
    Param {
        /// Parameter name.
        name: &'a str,
        /// Declared type name as written.
        ty: &'a str,
        /// 1-based start position of `ty`.
        ty_span: Span,
        /// 1-based positional index (`0` until `bind_placeholders` runs).
        index: usize,
    },
    /// Raw `$1` or `?` placeholder (rejected with dedicated message).
    RawPlaceholder,
    // Operators (all counted toward operator budget)
    /// `=`
    Eq,
    /// `!=` or `<>`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Star,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `||`
    Concat,
    /// `@>`
    AtArrow,
    /// `->`
    Arrow,
    /// `->>`
    LongArrow,
    /// `::`
    DoubleColon,
    // Delimiters & punctuation
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[` (counted toward operator budget)
    LBracket,
    /// `]`
    RBracket,
    /// `,`
    Comma,
    /// `.`
    Dot,
    /// `;`
    Semicolon,
    /// `=>` (for detecting named function arguments)
    FatArrow,
    /// End of token stream.
    Eof,
}

macro_rules! define_keywords {
    ($( $variant:ident => $str:literal ),* $(,)?) => {
        /// Complete lean keyword set for Shape B SQL + Filter DSL + friendly rejection diagnostics.
        ///
        /// Diagnostic-only words not listed here (e.g. `SYSTEM_TIME`, `JSON_TABLE`, `OPENJSON`,
        /// `XMLTABLE`, `SEMANTIC_VIEW`, `MATCH_RECOGNIZE`, `STRAIGHT_JOIN`, `ASOF`, `APPLY`,
        /// `INDEX`, `FORCE`, `IGNORE`, `BY NAME`'s `NAME`, interval unit words) are matched via
        /// ASCII-case-insensitive `Ident` checks in the parser so `Keyword` stays compact.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Keyword {
            $(
                #[doc = concat!("SQL keyword `", $str, "`.")]
                $variant,
            )*
        }

        impl Keyword {
            /// Looks up an ASCII word case-insensitively.
            pub fn from_word(word: &str) -> Option<Self> {
                if word.len() > 16 || !word.is_ascii() {
                    return None;
                }
                let mut buf = [0u8; 16];
                let len = word.len();
                buf[..len].copy_from_slice(word.as_bytes());
                buf[..len].make_ascii_uppercase();
                let upper = &buf[..len];
                $(
                    if upper == $str.as_bytes() {
                        return Some(Self::$variant);
                    }
                )*
                None
            }

            /// Uppercase canonical spelling (used for `Ident` conversion and errors).
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $str, )*
                }
            }
        }
    };
}

define_keywords! {
    // Clauses & query structure
    Select => "SELECT",
    From => "FROM",
    Where => "WHERE",
    Group => "GROUP",
    By => "BY",
    Having => "HAVING",
    Window => "WINDOW",
    Order => "ORDER",
    Limit => "LIMIT",
    Offset => "OFFSET",
    With => "WITH",
    As => "AS",
    Distinct => "DISTINCT",
    All => "ALL",
    Values => "VALUES",
    Union => "UNION",
    Intersect => "INTERSECT",
    Except => "EXCEPT",
    Explain => "EXPLAIN",
    // Joins & FROM
    Join => "JOIN",
    Inner => "INNER",
    Left => "LEFT",
    Right => "RIGHT",
    Full => "FULL",
    Outer => "OUTER",
    Cross => "CROSS",
    On => "ON",
    Using => "USING",
    Unnest => "UNNEST",
    // Ordering & window frames
    Asc => "ASC",
    Desc => "DESC",
    Nulls => "NULLS",
    First => "FIRST",
    Last => "LAST",
    Over => "OVER",
    Partition => "PARTITION",
    Rows => "ROWS",
    Range => "RANGE",
    Groups => "GROUPS",
    Unbounded => "UNBOUNDED",
    Preceding => "PRECEDING",
    Following => "FOLLOWING",
    Current => "CURRENT",
    Row => "ROW",
    Filter => "FILTER",
    Within => "WITHIN",
    // Expressions & predicates
    And => "AND",
    Or => "OR",
    Not => "NOT",
    Is => "IS",
    In => "IN",
    Between => "BETWEEN",
    Like => "LIKE",
    ILike => "ILIKE",
    Escape => "ESCAPE",
    Any => "ANY",
    Some => "SOME",
    Case => "CASE",
    When => "WHEN",
    Then => "THEN",
    Else => "ELSE",
    End => "END",
    Cast => "CAST",
    TryCast => "TRY_CAST",
    SafeCast => "SAFE_CAST",
    Exists => "EXISTS",
    True => "TRUE",
    False => "FALSE",
    Null => "NULL",
    Unknown => "UNKNOWN",
    Array => "ARRAY",
    Interval => "INTERVAL",
    // Special SQL expression keywords
    Extract => "EXTRACT",
    Substring => "SUBSTRING",
    Trim => "TRIM",
    Leading => "LEADING",
    Trailing => "TRAILING",
    Both => "BOTH",
    For => "FOR",
    Position => "POSITION",
    Ceil => "CEIL",
    Floor => "FLOOR",
    To => "TO",
    // SQL data type keywords
    Boolean => "BOOLEAN",
    Bool => "BOOL",
    BigInt => "BIGINT",
    Int => "INT",
    Integer => "INTEGER",
    SmallInt => "SMALLINT",
    TinyInt => "TINYINT",
    Int2 => "INT2",
    Int4 => "INT4",
    Int8 => "INT8",
    Int64 => "INT64",
    Double => "DOUBLE",
    Precision => "PRECISION",
    Float => "FLOAT",
    Float4 => "FLOAT4",
    Float8 => "FLOAT8",
    Float32 => "FLOAT32",
    Float64 => "FLOAT64",
    Real => "REAL",
    Decimal => "DECIMAL",
    Numeric => "NUMERIC",
    Dec => "DEC",
    Varchar => "VARCHAR",
    Char => "CHAR",
    Character => "CHARACTER",
    Varying => "VARYING",
    Text => "TEXT",
    String => "STRING",
    Bytea => "BYTEA",
    Binary => "BINARY",
    Varbinary => "VARBINARY",
    Blob => "BLOB",
    Date => "DATE",
    Timestamp => "TIMESTAMP",
    Timestamptz => "TIMESTAMPTZ",
    Time => "TIME",
    Zone => "ZONE",
    Without => "WITHOUT",
    // Rejected statement / clause diagnostics
    Insert => "INSERT",
    Update => "UPDATE",
    Delete => "DELETE",
    Create => "CREATE",
    Drop => "DROP",
    Alter => "ALTER",
    Truncate => "TRUNCATE",
    Merge => "MERGE",
    Grant => "GRANT",
    Revoke => "REVOKE",
    Set => "SET",
    Show => "SHOW",
    Use => "USE",
    Begin => "BEGIN",
    Commit => "COMMIT",
    Rollback => "ROLLBACK",
    Copy => "COPY",
    Table => "TABLE",
    Describe => "DESCRIBE",
    Recursive => "RECURSIVE",
    Lateral => "LATERAL",
    Natural => "NATURAL",
    Into => "INTO",
    Rollup => "ROLLUP",
    Cube => "CUBE",
    Grouping => "GROUPING",
    Sets => "SETS",
    Only => "ONLY",
    Tablesample => "TABLESAMPLE",
    Ordinality => "ORDINALITY",
    Pivot => "PIVOT",
    Unpivot => "UNPIVOT",
    Qualify => "QUALIFY",
    Prewhere => "PREWHERE",
    Fetch => "FETCH",
    Analyze => "ANALYZE",
    Verbose => "VERBOSE",
    Query => "QUERY",
    Plan => "PLAN",
    Estimate => "ESTIMATE",
    Format => "FORMAT",
    Global => "GLOBAL",
    Settings => "SETTINGS",
    Cluster => "CLUSTER",
    Distribute => "DISTRIBUTE",
    Sort => "SORT",
    Semi => "SEMI",
    Anti => "ANTI",
}

impl Keyword {
    /// True if this keyword is reserved and cannot be used as an unquoted identifier.
    ///
    /// Reserved set: `Select`, `From`, `Where`, `Group`, `By`, `Having`, `Order`,
    /// `Limit`, `Union`, `Intersect`, `Except`, `With`, `As`, `On`, `Using`, `Join`,
    /// `Inner`, `Cross`, `Full`, `Outer`, `And`, `Or`, `Not`, `Is`, `In`, `Between`,
    /// `Like`, `ILike`, `Case`, `When`, `Then`, `Else`, `End`, `Cast`, `TryCast`,
    /// `SafeCast`, `Exists`, `True`, `False`, `Null`, `Distinct`, `All`, `Into`,
    /// `Values`, `Explain`, `Create`, `Drop`, `Insert`, `Update`, `Delete`, `Alter`, `Table`.
    pub const fn is_reserved(self) -> bool {
        matches!(
            self,
            Self::Select
                | Self::From
                | Self::Where
                | Self::Group
                | Self::By
                | Self::Having
                | Self::Order
                | Self::Limit
                | Self::Union
                | Self::Intersect
                | Self::Except
                | Self::With
                | Self::As
                | Self::On
                | Self::Using
                | Self::Join
                | Self::Inner
                | Self::Cross
                | Self::Full
                | Self::Outer
                | Self::And
                | Self::Or
                | Self::Not
                | Self::Is
                | Self::In
                | Self::Between
                | Self::Like
                | Self::ILike
                | Self::Case
                | Self::When
                | Self::Then
                | Self::Else
                | Self::End
                | Self::Cast
                | Self::TryCast
                | Self::SafeCast
                | Self::Exists
                | Self::True
                | Self::False
                | Self::Null
                | Self::Distinct
                | Self::All
                | Self::Into
                | Self::Values
                | Self::Explain
                | Self::Create
                | Self::Drop
                | Self::Insert
                | Self::Update
                | Self::Delete
                | Self::Alter
                | Self::Table
        )
    }

    /// True if this unquoted keyword may start a bare alias (without `AS`) in `SELECT` or `FROM`.
    ///
    /// False for every [`Self::is_reserved`] keyword plus: `Offset`, `Window`, `Left`, `Right`,
    /// `Natural`, `Fetch`, `For`, `Set`, `Qualify`, `Prewhere`, `Settings`, `Format`,
    /// `Asc`, `Desc`, `Nulls`, `Lateral`, `Tablesample`, `Pivot`, `Unpivot`, `Semi`, `Anti`,
    /// `Cluster`, `Distribute`, `Sort`, `Partition`, `Use`, `Array`.
    pub const fn can_start_bare_alias(self) -> bool {
        !self.is_reserved()
            && !matches!(
                self,
                Self::Offset
                    | Self::Window
                    | Self::Left
                    | Self::Right
                    | Self::Natural
                    | Self::Fetch
                    | Self::For
                    | Self::Set
                    | Self::Qualify
                    | Self::Prewhere
                    | Self::Settings
                    | Self::Format
                    | Self::Asc
                    | Self::Desc
                    | Self::Nulls
                    | Self::Lateral
                    | Self::Tablesample
                    | Self::Pivot
                    | Self::Unpivot
                    | Self::Semi
                    | Self::Anti
                    | Self::Cluster
                    | Self::Distribute
                    | Self::Sort
                    | Self::Partition
                    | Self::Use
                    | Self::Array
            )
    }
}

/// Returns true if `kind` counts toward the tightened operator budget.
///
/// Counts the 17 symbol operators (`Eq`, `NotEq`, `Lt`, `LtEq`, `Gt`, `GtEq`, `Plus`,
/// `Minus`, `Star`, `Slash`, `Percent`, `Concat`, `AtArrow`, `Arrow`, `LongArrow`,
/// `DoubleColon`, `LBracket`) and 11 unquoted keywords (`And`, `Or`, `Not`, `Is`, `In`,
/// `Between`, `Like`, `ILike`, `Union`, `Intersect`, `Except`).
pub const fn is_budget_operator(kind: &TokenKind<'_>) -> bool {
    match kind {
        TokenKind::Eq
        | TokenKind::NotEq
        | TokenKind::Lt
        | TokenKind::LtEq
        | TokenKind::Gt
        | TokenKind::GtEq
        | TokenKind::Plus
        | TokenKind::Minus
        | TokenKind::Star
        | TokenKind::Slash
        | TokenKind::Percent
        | TokenKind::Concat
        | TokenKind::AtArrow
        | TokenKind::Arrow
        | TokenKind::LongArrow
        | TokenKind::DoubleColon
        | TokenKind::LBracket => true,
        TokenKind::Keyword(kw) => matches!(
            kw,
            Keyword::And
                | Keyword::Or
                | Keyword::Not
                | Keyword::Is
                | Keyword::In
                | Keyword::Between
                | Keyword::Like
                | Keyword::ILike
                | Keyword::Union
                | Keyword::Intersect
                | Keyword::Except
        ),
        _ => false,
    }
}

/// Unescapes the interior slice of a single-quoted SQL string (`''` -> `'`).
pub fn unescape_single_quoted(raw: &str) -> String {
    if raw.contains("''") {
        raw.replace("''", "'")
    } else {
        raw.to_owned()
    }
}

/// Unescapes the interior slice of a double-quoted SQL identifier (`""` -> `"`).
pub fn unescape_double_quoted(raw: &str) -> String {
    if raw.contains("\"\"") {
        raw.replace("\"\"", "\"")
    } else {
        raw.to_owned()
    }
}

struct Cursor<'a> {
    text: &'a str,
    bytes: &'a [u8],
    byte_pos: usize,
    line: u32,
    column: u32,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            byte_pos: 0,
            line: 1,
            column: 1,
        }
    }

    fn span(&self) -> Span {
        Span::new(self.line, self.column)
    }

    fn rest(&self) -> &'a str {
        &self.text[self.byte_pos..]
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.byte_pos).copied()
    }

    fn peek_byte_at(&self, offset: usize) -> Option<u8> {
        self.bytes
            .get(self.byte_pos.saturating_add(offset))
            .copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump_ascii(&mut self, count: usize) {
        for &b in &self.bytes[self.byte_pos..self.byte_pos + count] {
            if b == b'\n' {
                self.line = self.line.saturating_add(1);
                self.column = 1;
            } else {
                self.column = self.column.saturating_add(1);
            }
        }
        self.byte_pos += count;
    }

    fn bump_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.byte_pos += ch.len_utf8();
        if ch == '\n' {
            self.line = self.line.saturating_add(1);
            self.column = 1;
        } else {
            self.column = self.column.saturating_add(1);
        }
        Some(ch)
    }
}

fn is_ident_start_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn scan_ascii_ident(bytes: &[u8]) -> usize {
    let Some(&first) = bytes.first() else {
        return 0;
    };
    if !is_ident_start_byte(first) {
        return 0;
    }
    let mut len = 1;
    while len < bytes.len() && is_ident_continue_byte(bytes[len]) {
        len += 1;
    }
    len
}

fn text_kind_noun(kind: TextKind) -> &'static str {
    match kind {
        TextKind::Filter => "filter",
        TextKind::Sql => "query",
    }
}

/// Tokenizes `text`, enforcing `limits.max_bytes`, `limits.max_operators`,
/// empty/NUL-byte identifier checks, and `|>` pipe syntax rejection.
pub fn tokenize<'a>(
    text: &'a str,
    limits: &TextLimits,
    kind: TextKind,
) -> Result<Vec<Token<'a>>, InvalidQuery> {
    let noun = text_kind_noun(kind);
    if text.len() > limits.max_bytes {
        return Err(InvalidQuery::new(
            format!("the {noun} is longer than {} bytes", limits.max_bytes),
            None,
        ));
    }

    let mut cursor = Cursor::new(text);
    let mut tokens = Vec::new();
    let mut operators = 0usize;

    while let Some(b) = cursor.peek_byte() {
        // 1. Whitespace (ASCII fast path + Unicode whitespace)
        if b.is_ascii_whitespace() {
            cursor.bump_ascii(1);
            continue;
        }
        if !b.is_ascii()
            && let Some(ch) = cursor.peek_char()
            && ch.is_whitespace()
        {
            cursor.bump_char();
            continue;
        }

        // 2. Line comments: `-- ...`
        if b == b'-' && cursor.peek_byte_at(1) == Some(b'-') {
            cursor.bump_ascii(2);
            while let Some(ch) = cursor.bump_char() {
                if ch == '\n' {
                    break;
                }
            }
            continue;
        }

        // 3. Nested block comments: `/* ... */`
        if b == b'/' && cursor.peek_byte_at(1) == Some(b'*') {
            let start_span = cursor.span();
            cursor.bump_ascii(2);
            let mut depth = 1usize;
            while depth > 0 {
                if cursor.peek_byte().is_none() {
                    return Err(InvalidQuery::new(
                        "unterminated block comment",
                        start_span.position(),
                    ));
                }
                if cursor.peek_byte() == Some(b'/') && cursor.peek_byte_at(1) == Some(b'*') {
                    cursor.bump_ascii(2);
                    depth += 1;
                } else if cursor.peek_byte() == Some(b'*') && cursor.peek_byte_at(1) == Some(b'/') {
                    cursor.bump_ascii(2);
                    depth -= 1;
                } else {
                    cursor.bump_char();
                }
            }
            continue;
        }

        let start_span = cursor.span();
        let token_kind = match b {
            // 4. Single-quoted string literal `'...'`
            b'\'' => {
                cursor.bump_ascii(1);
                let content_start = cursor.byte_pos;
                loop {
                    match cursor.peek_byte() {
                        None => {
                            return Err(InvalidQuery::new(
                                "unterminated string literal",
                                start_span.position(),
                            ));
                        }
                        Some(b'\'') => {
                            if cursor.peek_byte_at(1) == Some(b'\'') {
                                cursor.bump_ascii(2);
                            } else {
                                let content_end = cursor.byte_pos;
                                cursor.bump_ascii(1);
                                break TokenKind::String(&text[content_start..content_end]);
                            }
                        }
                        Some(_) => {
                            cursor.bump_char();
                        }
                    }
                }
            }
            // 5. Hex string literal `X'...'` / `x'...'`
            b'x' | b'X' if cursor.peek_byte_at(1) == Some(b'\'') => {
                cursor.bump_ascii(2);
                let content_start = cursor.byte_pos;
                loop {
                    match cursor.peek_byte() {
                        None => {
                            return Err(InvalidQuery::new(
                                "unterminated hex string literal",
                                start_span.position(),
                            ));
                        }
                        Some(b'\'') => {
                            let content_end = cursor.byte_pos;
                            cursor.bump_ascii(1);
                            break TokenKind::HexString(&text[content_start..content_end]);
                        }
                        Some(_) => {
                            cursor.bump_char();
                        }
                    }
                }
            }
            // 6. Double-quoted identifier `"..."`
            b'"' => {
                cursor.bump_ascii(1);
                let content_start = cursor.byte_pos;
                let mut has_nul = false;
                loop {
                    match cursor.peek_byte() {
                        None => {
                            return Err(InvalidQuery::new(
                                "unterminated quoted identifier",
                                start_span.position(),
                            ));
                        }
                        Some(b'"') => {
                            if cursor.peek_byte_at(1) == Some(b'"') {
                                cursor.bump_ascii(2);
                            } else {
                                let content_end = cursor.byte_pos;
                                cursor.bump_ascii(1);
                                let raw = &text[content_start..content_end];
                                if raw.is_empty() {
                                    return Err(InvalidQuery::new(
                                        "empty identifier is not allowed",
                                        start_span.position(),
                                    ));
                                }
                                if has_nul {
                                    return Err(InvalidQuery::new(
                                        "identifier must not contain NUL byte",
                                        start_span.position(),
                                    ));
                                }
                                break TokenKind::QuotedIdent(raw);
                            }
                        }
                        Some(b'\0') => {
                            has_nul = true;
                            cursor.bump_ascii(1);
                        }
                        Some(_) => {
                            cursor.bump_char();
                        }
                    }
                }
            }
            // 7. Dollar-quoted strings `$$` and `$1` placeholders
            b'$' => {
                if cursor.peek_byte_at(1) == Some(b'$') {
                    let msg = match kind {
                        TextKind::Filter => "a dollar-quoted string is not allowed in a filter",
                        TextKind::Sql => "dollar-quoted strings are not allowed",
                    };
                    return Err(InvalidQuery::new(msg, start_span.position()));
                }
                if cursor.peek_byte_at(1).is_some_and(|d| d.is_ascii_digit()) {
                    cursor.bump_ascii(2);
                    while cursor.peek_byte().is_some_and(|d| d.is_ascii_digit()) {
                        cursor.bump_ascii(1);
                    }
                    TokenKind::RawPlaceholder
                } else {
                    return Err(InvalidQuery::new(
                        "unexpected character `$`",
                        start_span.position(),
                    ));
                }
            }
            b'?' => {
                cursor.bump_ascii(1);
                TokenKind::RawPlaceholder
            }
            // 8. Native `{name:Type}` parameter placeholders
            b'{' => {
                let after = &cursor.bytes[cursor.byte_pos + 1..];
                let name_len = scan_ascii_ident(after);
                if name_len > 0 && after.get(name_len) == Some(&b':') {
                    let ty_start = name_len + 1;
                    let ty_len = scan_ascii_ident(&after[ty_start..]);
                    if ty_len > 0 && after.get(ty_start + ty_len) == Some(&b'}') {
                        let name_begin = cursor.byte_pos + 1;
                        let name = &text[name_begin..name_begin + name_len];
                        let ty_begin = name_begin + name_len + 1;
                        let ty = &text[ty_begin..ty_begin + ty_len];
                        let ty_col = start_span
                            .column
                            .saturating_add(1)
                            .saturating_add(u32::try_from(name_len).unwrap_or(u32::MAX))
                            .saturating_add(1);
                        let ty_span = Span::new(start_span.line, ty_col);
                        cursor.bump_ascii(1 + name_len + 1 + ty_len + 1);
                        TokenKind::Param {
                            name,
                            ty,
                            ty_span,
                            index: 0,
                        }
                    } else {
                        return Err(InvalidQuery::new(
                            "unexpected character `{`",
                            start_span.position(),
                        ));
                    }
                } else {
                    return Err(InvalidQuery::new(
                        "unexpected character `{`",
                        start_span.position(),
                    ));
                }
            }
            // 9. Numbers starting with digit or `.digit`
            b'0'..=b'9' => lex_number(&mut cursor, text),
            b'.' if cursor.peek_byte_at(1).is_some_and(|d| d.is_ascii_digit()) => {
                lex_number(&mut cursor, text)
            }
            // 10. Unquoted words (keywords and identifiers)
            _ if is_ident_start_byte(b) => {
                let word_start = cursor.byte_pos;
                cursor.bump_ascii(1);
                while cursor.peek_byte().is_some_and(is_ident_continue_byte) {
                    cursor.bump_ascii(1);
                }
                if cursor.peek_byte() == Some(b'\0') {
                    return Err(InvalidQuery::new(
                        "identifier must not contain NUL byte",
                        start_span.position(),
                    ));
                }
                let word = &text[word_start..cursor.byte_pos];
                match Keyword::from_word(word) {
                    Some(kw) => TokenKind::Keyword(kw),
                    None => TokenKind::Ident(word),
                }
            }
            // 11. Multi-char operators (longest-match first) & single-char symbols
            b'-' if cursor.peek_byte_at(1) == Some(b'>')
                && cursor.peek_byte_at(2) == Some(b'>') =>
            {
                cursor.bump_ascii(3);
                TokenKind::LongArrow
            }
            b'-' if cursor.peek_byte_at(1) == Some(b'>') => {
                cursor.bump_ascii(2);
                TokenKind::Arrow
            }
            b'!' if cursor.peek_byte_at(1) == Some(b'=') => {
                cursor.bump_ascii(2);
                TokenKind::NotEq
            }
            b'<' if cursor.peek_byte_at(1) == Some(b'>') => {
                cursor.bump_ascii(2);
                TokenKind::NotEq
            }
            b'<' if cursor.peek_byte_at(1) == Some(b'=') => {
                cursor.bump_ascii(2);
                TokenKind::LtEq
            }
            b'>' if cursor.peek_byte_at(1) == Some(b'=') => {
                cursor.bump_ascii(2);
                TokenKind::GtEq
            }
            b'|' if cursor.peek_byte_at(1) == Some(b'|') => {
                cursor.bump_ascii(2);
                TokenKind::Concat
            }
            b'|' if cursor.peek_byte_at(1) == Some(b'>') => {
                return Err(InvalidQuery::new(
                    "pipe syntax (`|>`) is not allowed",
                    start_span.position(),
                ));
            }
            b'@' if cursor.peek_byte_at(1) == Some(b'>') => {
                cursor.bump_ascii(2);
                TokenKind::AtArrow
            }
            b':' if cursor.peek_byte_at(1) == Some(b':') => {
                cursor.bump_ascii(2);
                TokenKind::DoubleColon
            }
            b'=' if cursor.peek_byte_at(1) == Some(b'>') => {
                cursor.bump_ascii(2);
                TokenKind::FatArrow
            }
            b'=' => {
                cursor.bump_ascii(1);
                TokenKind::Eq
            }
            b'<' => {
                cursor.bump_ascii(1);
                TokenKind::Lt
            }
            b'>' => {
                cursor.bump_ascii(1);
                TokenKind::Gt
            }
            b'+' => {
                cursor.bump_ascii(1);
                TokenKind::Plus
            }
            b'-' => {
                cursor.bump_ascii(1);
                TokenKind::Minus
            }
            b'*' => {
                cursor.bump_ascii(1);
                TokenKind::Star
            }
            b'/' => {
                cursor.bump_ascii(1);
                TokenKind::Slash
            }
            b'%' => {
                cursor.bump_ascii(1);
                TokenKind::Percent
            }
            b'(' => {
                cursor.bump_ascii(1);
                TokenKind::LParen
            }
            b')' => {
                cursor.bump_ascii(1);
                TokenKind::RParen
            }
            b'[' => {
                cursor.bump_ascii(1);
                TokenKind::LBracket
            }
            b']' => {
                cursor.bump_ascii(1);
                TokenKind::RBracket
            }
            b',' => {
                cursor.bump_ascii(1);
                TokenKind::Comma
            }
            b'.' => {
                cursor.bump_ascii(1);
                TokenKind::Dot
            }
            b';' => {
                cursor.bump_ascii(1);
                TokenKind::Semicolon
            }
            _ => {
                let ch = cursor.peek_char().unwrap_or(char::REPLACEMENT_CHARACTER);
                return Err(InvalidQuery::new(
                    format!("unexpected character `{ch}`"),
                    start_span.position(),
                ));
            }
        };

        if is_budget_operator(&token_kind) {
            operators += 1;
            if operators > limits.max_operators {
                return Err(InvalidQuery::new(
                    format!(
                        "the {noun} has more than {} operators",
                        limits.max_operators
                    ),
                    start_span.position(),
                ));
            }
        }

        tokens.push(Token {
            kind: token_kind,
            span: start_span,
        });
    }

    let end = end_of(text);
    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(end.line, end.column),
    });
    Ok(tokens)
}

fn has_exponent(cursor: &Cursor<'_>, start_offset: usize) -> bool {
    if !matches!(cursor.peek_byte_at(start_offset), Some(b'e' | b'E')) {
        return false;
    }
    let mut digit_offset = start_offset + 1;
    if matches!(cursor.peek_byte_at(digit_offset), Some(b'+' | b'-')) {
        digit_offset += 1;
    }
    cursor
        .peek_byte_at(digit_offset)
        .is_some_and(|d| d.is_ascii_digit())
}

fn lex_number<'a>(cursor: &mut Cursor<'a>, text: &'a str) -> TokenKind<'a> {
    let start = cursor.byte_pos;
    if cursor.peek_byte() == Some(b'.') {
        cursor.bump_ascii(1);
        while cursor.peek_byte().is_some_and(|d| d.is_ascii_digit()) {
            cursor.bump_ascii(1);
        }
    } else {
        while cursor.peek_byte().is_some_and(|d| d.is_ascii_digit()) {
            cursor.bump_ascii(1);
        }
        if cursor.peek_byte() == Some(b'.') {
            let after_dot = cursor.peek_byte_at(1);
            if after_dot.is_some_and(|d| d.is_ascii_digit()) {
                cursor.bump_ascii(1);
                while cursor.peek_byte().is_some_and(|d| d.is_ascii_digit()) {
                    cursor.bump_ascii(1);
                }
            } else if !matches!(after_dot, Some(b) if b == b'.' || is_ident_start_byte(b))
                || has_exponent(cursor, 1)
            {
                cursor.bump_ascii(1);
            }
        }
    }

    // Optional exponent `[eE][+-]?[0-9]+`
    if has_exponent(cursor, 0) {
        cursor.bump_ascii(1);
        if matches!(cursor.peek_byte(), Some(b'+' | b'-')) {
            cursor.bump_ascii(1);
        }
        while cursor.peek_byte().is_some_and(|d| d.is_ascii_digit()) {
            cursor.bump_ascii(1);
        }
    }

    TokenKind::Number(&text[start..cursor.byte_pos])
}

#[cfg(test)]
mod tests {
    use crate::error::Position;
    use crate::text::{FILTER_LIMITS, SQL_LIMITS};

    use super::*;

    #[test]
    fn lexer_tracks_unicode_char_columns_and_multiline_positions() {
        let err = tokenize(
            "status = 'é' AND name = 'oops",
            &FILTER_LIMITS,
            TextKind::Filter,
        )
        .expect_err("unterminated");
        assert_eq!(err.message, "unterminated string literal");
        assert_eq!(
            err.position,
            Some(Position {
                line: 1,
                column: 25
            })
        );

        let tokens = tokenize(
            "/* line1\n line2 */'a\nb' /* nested /* c\n */ */ col",
            &SQL_LIMITS,
            TextKind::Sql,
        )
        .expect("multiline tokens");
        assert_eq!(tokens[0].kind, TokenKind::String("a\nb"));
        assert_eq!(tokens[0].span, Span::new(2, 10));
        assert_eq!(tokens[1].kind, TokenKind::Ident("col"));
        assert_eq!(tokens[1].span, Span::new(4, 8));
        assert_eq!(tokens[2].kind, TokenKind::Eof);
        assert_eq!(tokens[2].span, Span::new(4, 11));
    }

    #[test]
    fn lexer_handles_strings_escapes_backslashes_and_hex_literals() {
        let tokens = tokenize(
            "'''quarter''' '\\' X'deadbeef' x'0A'",
            &SQL_LIMITS,
            TextKind::Sql,
        )
        .expect("literals");
        assert_eq!(tokens[0].kind, TokenKind::String("''quarter''"));
        assert_eq!(unescape_single_quoted("''quarter''"), "'quarter'");
        assert_eq!(tokens[1].kind, TokenKind::String("\\"));
        assert_eq!(unescape_single_quoted("\\"), "\\");
        assert_eq!(tokens[2].kind, TokenKind::HexString("deadbeef"));
        assert_eq!(tokens[3].kind, TokenKind::HexString("0A"));

        let err = tokenize("  X'abc", &SQL_LIMITS, TextKind::Sql).expect_err("unterminated hex");
        assert_eq!(err.message, "unterminated hex string literal");
        assert_eq!(err.position, Some(Position { line: 1, column: 3 }));
    }

    #[test]
    fn lexer_handles_numbers_decimals_and_incomplete_exponents() {
        let tokens =
            tokenize("5e9 1.5e-3 .5 1. 1.foo 1e+", &SQL_LIMITS, TextKind::Sql).expect("numbers");
        assert_eq!(tokens[0].kind, TokenKind::Number("5e9"));
        assert_eq!(tokens[1].kind, TokenKind::Number("1.5e-3"));
        assert_eq!(tokens[2].kind, TokenKind::Number(".5"));
        assert_eq!(tokens[3].kind, TokenKind::Number("1."));
        assert_eq!(tokens[4].kind, TokenKind::Number("1"));
        assert_eq!(tokens[5].kind, TokenKind::Dot);
        assert_eq!(tokens[6].kind, TokenKind::Ident("foo"));
        assert_eq!(tokens[7].kind, TokenKind::Number("1"));
        assert_eq!(tokens[8].kind, TokenKind::Ident("e"));
        assert_eq!(tokens[9].kind, TokenKind::Plus);
    }

    #[test]
    fn lexer_handles_nested_block_comments_and_line_comments() {
        let tokens = tokenize(
            "-- header\n/* outer /* inner */ still comment */ select 1 -- tail",
            &SQL_LIMITS,
            TextKind::Sql,
        )
        .expect("comments");
        assert_eq!(tokens[0].kind, TokenKind::Keyword(Keyword::Select));
        assert_eq!(tokens[0].span, Span::new(2, 39));
        assert_eq!(tokens[1].kind, TokenKind::Number("1"));
        assert_eq!(tokens[2].kind, TokenKind::Eof);

        let err = tokenize("SELECT /* a /* b */", &SQL_LIMITS, TextKind::Sql)
            .expect_err("unterminated comment");
        assert_eq!(err.message, "unterminated block comment");
        assert_eq!(err.position, Some(Position { line: 1, column: 8 }));
    }

    #[test]
    fn lexer_scans_params_without_whitespace_and_rejects_raw_placeholders_and_dollar_quotes() {
        let tokens = tokenize("{user:String} {a:BadType} $1 ?", &SQL_LIMITS, TextKind::Sql)
            .expect("params and raw placeholders");
        assert_eq!(
            tokens[0],
            Token {
                kind: TokenKind::Param {
                    name: "user",
                    ty: "String",
                    ty_span: Span::new(1, 7),
                    index: 0,
                },
                span: Span::new(1, 1),
            }
        );
        assert_eq!(
            tokens[1],
            Token {
                kind: TokenKind::Param {
                    name: "a",
                    ty: "BadType",
                    ty_span: Span::new(1, 18),
                    index: 0,
                },
                span: Span::new(1, 15),
            }
        );
        assert_eq!(tokens[2].kind, TokenKind::RawPlaceholder);
        assert_eq!(tokens[2].span, Span::new(1, 27));
        assert_eq!(tokens[3].kind, TokenKind::RawPlaceholder);
        assert_eq!(tokens[3].span, Span::new(1, 30));

        let filter_dq =
            tokenize("$$hi$$", &FILTER_LIMITS, TextKind::Filter).expect_err("filter dollar quote");
        assert_eq!(
            filter_dq.message,
            "a dollar-quoted string is not allowed in a filter"
        );
        assert_eq!(filter_dq.position, Some(Position { line: 1, column: 1 }));

        let sql_dq =
            tokenize("SELECT $$hi$$", &SQL_LIMITS, TextKind::Sql).expect_err("sql dollar quote");
        assert_eq!(sql_dq.message, "dollar-quoted strings are not allowed");
        assert_eq!(sql_dq.position, Some(Position { line: 1, column: 8 }));

        let spaced_param = tokenize("{ a : Int }", &SQL_LIMITS, TextKind::Sql)
            .expect_err("whitespace inside param");
        assert_eq!(spaced_param.message, "unexpected character `{`");
        assert_eq!(spaced_param.position, Some(Position { line: 1, column: 1 }));
    }

    #[test]
    fn lexer_rejects_empty_quoted_ident_nul_byte_and_pipe_syntax() {
        let empty =
            tokenize("SELECT \"\"", &SQL_LIMITS, TextKind::Sql).expect_err("empty quoted ident");
        assert_eq!(empty.message, "empty identifier is not allowed");
        assert_eq!(empty.position, Some(Position { line: 1, column: 8 }));

        let quoted_nul =
            tokenize("SELECT \"a\0b\"", &SQL_LIMITS, TextKind::Sql).expect_err("quoted nul ident");
        assert_eq!(quoted_nul.message, "identifier must not contain NUL byte");
        assert_eq!(quoted_nul.position, Some(Position { line: 1, column: 8 }));

        let unquoted_nul =
            tokenize("SELECT a\0b", &SQL_LIMITS, TextKind::Sql).expect_err("unquoted nul ident");
        assert_eq!(unquoted_nul.message, "identifier must not contain NUL byte");
        assert_eq!(unquoted_nul.position, Some(Position { line: 1, column: 8 }));

        let pipe_sql =
            tokenize("FROM spans |> SELECT *", &SQL_LIMITS, TextKind::Sql).expect_err("pipe sql");
        assert_eq!(pipe_sql.message, "pipe syntax (`|>`) is not allowed");
        assert_eq!(
            pipe_sql.position,
            Some(Position {
                line: 1,
                column: 12
            })
        );

        let pipe_filter =
            tokenize("a |> b", &FILTER_LIMITS, TextKind::Filter).expect_err("pipe filter");
        assert_eq!(pipe_filter.message, "pipe syntax (`|>`) is not allowed");
        assert_eq!(pipe_filter.position, Some(Position { line: 1, column: 3 }));
    }

    #[test]
    fn lexer_enforces_byte_and_operator_budgets_for_filter_and_sql() {
        // 4 KiB filter limit
        assert!(tokenize(&"a".repeat(4096), &FILTER_LIMITS, TextKind::Filter).is_ok());
        let over_filter =
            tokenize(&"a".repeat(4097), &FILTER_LIMITS, TextKind::Filter).expect_err("over 4 KiB");
        assert_eq!(over_filter.message, "the filter is longer than 4096 bytes");
        assert_eq!(over_filter.position, None);

        // 128 operator filter limit
        let ok_ops = format!("{}a", "a OR ".repeat(128));
        assert!(tokenize(&ok_ops, &FILTER_LIMITS, TextKind::Filter).is_ok());
        let over_ops = format!("{}a", "a OR ".repeat(129));
        let err_ops =
            tokenize(&over_ops, &FILTER_LIMITS, TextKind::Filter).expect_err("over 128 ops");
        assert_eq!(err_ops.message, "the filter has more than 128 operators");
        assert_eq!(
            err_ops.position,
            Some(Position {
                line: 1,
                column: 643
            })
        );

        // 64 KiB / 512 ops SQL limit
        assert!(tokenize(&"a".repeat(65536), &SQL_LIMITS, TextKind::Sql).is_ok());
        let over_sql =
            tokenize(&"a".repeat(65537), &SQL_LIMITS, TextKind::Sql).expect_err("over 64 KiB");
        assert_eq!(over_sql.message, "the query is longer than 65536 bytes");
        assert_eq!(over_sql.position, None);

        let ok_sql_ops = format!("{}a", "a OR ".repeat(512));
        assert!(tokenize(&ok_sql_ops, &SQL_LIMITS, TextKind::Sql).is_ok());
        let over_sql_ops = format!("{}a", "a OR ".repeat(513));
        let err_sql_ops =
            tokenize(&over_sql_ops, &SQL_LIMITS, TextKind::Sql).expect_err("over 512 ops");
        assert_eq!(err_sql_ops.message, "the query has more than 512 operators");
        assert!(err_sql_ops.position.is_some());

        // Quoted "union" = 0 ops; budget operators match tightened grammar
        let cases = [
            ("SELECT 1 UNION SELECT 1", 1),
            ("SELECT 1 UNION ALL SELECT 1", 1),
            ("SELECT 1 INTERSECT SELECT 1", 1),
            ("SELECT 1 EXCEPT SELECT 1", 1),
            ("SELECT metadata['k'] FROM spans", 1),
            ("SELECT x::BIGINT FROM spans", 1),
            ("SELECT \"union\" FROM spans", 0),
        ];
        for (text, expected) in cases {
            let toks = tokenize(text, &SQL_LIMITS, TextKind::Sql).expect("tokens");
            let counted = toks.iter().filter(|t| is_budget_operator(&t.kind)).count();
            assert_eq!(counted, expected, "{text}");
        }
    }

    #[test]
    fn keyword_reserved_and_bare_alias_rules() {
        assert!(Keyword::Select.is_reserved());
        assert!(!Keyword::Select.can_start_bare_alias());

        assert!(!Keyword::Offset.is_reserved());
        assert!(!Keyword::Offset.can_start_bare_alias());

        assert!(!Keyword::Date.is_reserved());
        assert!(Keyword::Date.can_start_bare_alias());

        assert_eq!(Keyword::from_word("try_cast"), Some(Keyword::TryCast));
        assert_eq!(Keyword::TryCast.as_str(), "TRY_CAST");
        assert_eq!(Keyword::from_word("status"), None);
    }

    #[test]
    fn lexer_handles_trailing_dot_with_and_without_exponent() {
        let e5 = tokenize("1.e5", &SQL_LIMITS, TextKind::Sql).expect("1.e5");
        assert_eq!(e5[0].kind, TokenKind::Number("1.e5"));
        assert_eq!(e5[1].kind, TokenKind::Eof);

        let e_neg = tokenize("1.E-2", &SQL_LIMITS, TextKind::Sql).expect("1.E-2");
        assert_eq!(e_neg[0].kind, TokenKind::Number("1.E-2"));
        assert_eq!(e_neg[1].kind, TokenKind::Eof);

        let foo = tokenize("1.foo", &SQL_LIMITS, TextKind::Sql).expect("1.foo");
        assert_eq!(foo[0].kind, TokenKind::Number("1"));
        assert_eq!(foo[1].kind, TokenKind::Dot);
        assert_eq!(foo[2].kind, TokenKind::Ident("foo"));

        let bare_e = tokenize("1.e", &SQL_LIMITS, TextKind::Sql).expect("1.e");
        assert_eq!(bare_e[0].kind, TokenKind::Number("1"));
        assert_eq!(bare_e[1].kind, TokenKind::Dot);
        assert_eq!(bare_e[2].kind, TokenKind::Ident("e"));
    }
}
