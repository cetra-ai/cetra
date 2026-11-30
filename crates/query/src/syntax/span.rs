//! 1-based source position spans for tokens and AST nodes.

use crate::error::Position;

/// 1-based start position of a token or AST node (`line == 0` marks synthetic nodes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    /// 1-based line number (`0` when synthetic).
    pub line: u32,
    /// 1-based Unicode scalar column (`0` when synthetic).
    pub column: u32,
}

impl Span {
    /// Synthetic span for compiler-generated AST nodes (yields `None` from [`Self::position`]).
    pub const SYNTHETIC: Self = Self { line: 0, column: 0 };

    /// Creates a span from 1-based `line` and `column`.
    pub const fn new(line: u32, column: u32) -> Self {
        Self { line, column }
    }

    /// Converts to `Some(Position)` when real, or `None` when synthetic.
    pub const fn position(self) -> Option<Position> {
        if self.line == 0 {
            None
        } else {
            Some(Position {
                line: self.line,
                column: self.column,
            })
        }
    }
}

/// Computes the 1-based position immediately past the end of `text` (`(1, 1)` for empty).
///
/// Tracks `(last_line, last_column)` of the final char and returns `(last_line, last_column + 1)`
/// (so `"a\n"` returns `(1, 3)`), matching `crate::text::end_of`.
pub fn end_of(text: &str) -> Position {
    if text.is_empty() {
        return Position { line: 1, column: 1 };
    }
    let mut line = 1u32;
    let mut column = 1u32;
    let mut last_line = 1u32;
    let mut last_column = 1u32;
    for ch in text.chars() {
        last_line = line;
        last_column = column;
        if ch == '\n' {
            line = line.saturating_add(1);
            column = 1;
        } else {
            column = column.saturating_add(1);
        }
    }
    Position {
        line: last_line,
        column: last_column.saturating_add(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_and_end_of_positions() {
        assert_eq!(Span::SYNTHETIC.position(), None);
        assert_eq!(
            Span::new(2, 5).position(),
            Some(Position { line: 2, column: 5 })
        );
        assert_eq!(end_of(""), Position { line: 1, column: 1 });
        assert_eq!(end_of("a\n"), Position { line: 1, column: 3 });
        assert_eq!(end_of("é\nx"), Position { line: 2, column: 2 });
    }
}
