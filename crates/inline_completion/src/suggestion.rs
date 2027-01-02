//! What of a suggestion to show at the cursor, and what accepting it changes.

use std::ops::Range;

#[derive(Debug, PartialEq, Eq)]
pub struct Suggestion {
    /// The bytes of the buffer that accepting replaces.
    pub replace: Range<usize>,
    /// What replaces them.
    pub insert: String,
    /// What is shown after the cursor: the part not typed yet.
    pub ghost: String,
}

impl Suggestion {
    /// `range` is what the server wants replaced; it must contain the cursor. Nothing is
    /// returned for a suggestion that doesn't continue what is there.
    pub fn new(text: &str, cursor: usize, range: Range<usize>, insert: &str) -> Option<Self> {
        if range.start > cursor || range.end < cursor {
            return None;
        }
        let insert = insert.replace("\r\n", "\n");
        let typed = text.get(range.start..cursor)?;
        let after = text.get(cursor..range.end)?;
        let mut ghost = insert.strip_prefix(typed)?;
        // What is already after the cursor, such as a closing bracket, isn't shown twice.
        if !after.is_empty() {
            ghost = ghost.strip_suffix(after).unwrap_or(ghost);
        }
        if ghost.is_empty() {
            return None;
        }
        Some(Self {
            replace: range,
            ghost: ghost.to_string(),
            insert,
        })
    }

    /// The next word of what is shown, with the space before it.
    pub fn next_word(&self) -> &str {
        let is_word = |character: char| character.is_alphanumeric() || character == '_';
        let mut characters = self.ghost.char_indices().peekable();
        while characters.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        if let Some((_, first)) = characters.next()
            && is_word(first)
        {
            while characters.next_if(|(_, c)| is_word(*c)).is_some() {}
        }
        let end = characters
            .peek()
            .map_or(self.ghost.len(), |(index, _)| *index);
        self.ghost.get(..end).unwrap_or(&self.ghost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_what_is_shown() {
        let shown = |text, cursor, range, insert| {
            Suggestion::new(text, cursor, range, insert).map(|suggestion| suggestion.ghost)
        };
        assert_eq!(
            shown("let a", 5, 0..5, "let abc = 1;"),
            Some("bc = 1;".into())
        );
        assert_eq!(shown("f()", 2, 0..3, "f(x, y)"), Some("x, y".into()));
        assert_eq!(shown("let a", 5, 0..5, "fn main"), None);
        assert_eq!(shown("let a", 5, 0..5, "let a"), None);
        assert_eq!(shown("let a", 5, 0..2, "le"), None);
    }

    #[test]
    fn test_next_word() {
        let word = |ghost: &str| {
            Suggestion {
                replace: 0..0,
                insert: String::new(),
                ghost: ghost.into(),
            }
            .next_word()
            .to_string()
        };
        assert_eq!(word("bc = 1;"), "bc");
        assert_eq!(word(" = 1;"), " =");
        assert_eq!(word(" value_2)"), " value_2");
        assert_eq!(word("\n    next()"), "\n    next");
        assert_eq!(word("x"), "x");
    }
}
