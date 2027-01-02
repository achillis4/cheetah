//! Text with a caret and a selection, for screen readers.

use accesskit::{Node, Role, TextDirection, TextPosition, TextSelection};

use super::A11ySubtreeBuilder;

/// AccessKit counts characters within a run in single bytes.
const RUN_LENGTH: usize = 255;

/// A line of [`AccessibleText`].
#[derive(Clone, Debug)]
pub struct AccessibleLine {
    /// Stays the same for a line across frames, so that it isn't read as a new one.
    pub key: u64,
    /// The line, without its newline.
    pub text: String,
}

/// A position in [`AccessibleText`]: a line, and a number of `char`s into it.
#[derive(Clone, Copy, Debug, Default)]
pub struct AccessiblePosition {
    /// Index into [`AccessibleText::lines`].
    pub line: usize,
    /// Characters before the position.
    pub character: usize,
}

/// The text an element shows, for screen readers to read and follow the caret through.
#[derive(Clone, Debug, Default)]
pub struct AccessibleText {
    /// The lines, top to bottom.
    pub lines: Vec<AccessibleLine>,
    /// Where the selection started.
    pub anchor: AccessiblePosition,
    /// Where the caret is.
    pub head: AccessiblePosition,
}

struct Run {
    line: usize,
    chunk: usize,
    /// The index in the line of the run's first character.
    start: usize,
    text: Vec<char>,
    newline: bool,
}

fn class(character: char) -> u8 {
    if character.is_whitespace() {
        0
    } else if character.is_alphanumeric() || character == '_' {
        1
    } else {
        2
    }
}

impl AccessibleText {
    fn runs(&self) -> Vec<Run> {
        let mut runs = Vec::new();
        for (line, accessible) in self.lines.iter().enumerate() {
            let characters = accessible.text.chars().collect::<Vec<_>>();
            let newline = line + 1 < self.lines.len();
            // The newline is a character of the last run, so it needs room there.
            let mut chunks = characters
                .chunks(RUN_LENGTH - 1)
                .map(<[char]>::to_vec)
                .collect::<Vec<_>>();
            if chunks.is_empty() {
                chunks.push(Vec::new());
            }
            let last = chunks.len() - 1;
            for (chunk, mut text) in chunks.into_iter().enumerate() {
                let newline = newline && chunk == last;
                if newline {
                    text.push('\n');
                }
                runs.push(Run {
                    line,
                    chunk,
                    start: chunk * (RUN_LENGTH - 1),
                    text,
                    newline,
                });
            }
        }
        runs
    }

    /// Adds the text below the element's node, which has to have a text role.
    pub fn push_into(&self, builder: &mut A11ySubtreeBuilder) {
        let runs = self.runs();
        let ids = runs
            .iter()
            .map(|run| {
                let key = self.lines.get(run.line).map_or(0, |line| line.key);
                builder.synthetic_node_id((key, run.chunk))
            })
            .collect::<Vec<_>>();
        for (index, run) in runs.iter().enumerate() {
            let Some(id) = ids.get(index).copied() else {
                continue;
            };
            let mut node = Node::new(Role::TextRun);
            node.set_value(run.text.iter().collect::<String>());
            node.set_text_direction(TextDirection::LeftToRight);
            node.set_character_lengths(
                run.text
                    .iter()
                    .map(|character| character.len_utf8() as u8)
                    .collect::<Vec<_>>(),
            );
            let mut previous = None;
            let word_starts = run
                .text
                .iter()
                .enumerate()
                .filter_map(|(position, &character)| {
                    let current = class(character);
                    // Whitespace belongs to the word before it.
                    let starts = position == 0 || (current != 0 && previous != Some(current));
                    previous = Some(current);
                    starts.then(|| u8::try_from(position).ok()).flatten()
                })
                .collect::<Vec<_>>();
            node.set_word_starts(word_starts);
            if run.chunk > 0
                && let Some(previous) = index.checked_sub(1).and_then(|index| ids.get(index))
            {
                node.set_previous_on_line(*previous);
            }
            if runs
                .get(index + 1)
                .is_some_and(|next| next.line == run.line)
                && let Some(next) = ids.get(index + 1)
            {
                node.set_next_on_line(*next);
            }
            builder.push_child(id, node);
        }

        let position = |position: AccessiblePosition| {
            runs.iter()
                .zip(&ids)
                .rfind(|(run, _)| run.line == position.line && run.start <= position.character)
                .map(|(run, &node)| TextPosition {
                    node,
                    character_index: (position.character - run.start)
                        .min(run.text.len() - usize::from(run.newline)),
                })
        };
        if let (Some(anchor), Some(focus)) = (position(self.anchor), position(self.head)) {
            builder
                .parent_node()
                .set_text_selection(TextSelection { anchor, focus });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_long_lines_are_split() {
        let text = AccessibleText {
            lines: vec![
                AccessibleLine {
                    key: 0,
                    text: "a".repeat(600),
                },
                AccessibleLine {
                    key: 1,
                    text: String::new(),
                },
            ],
            ..Default::default()
        };
        let runs = text.runs();
        assert_eq!(
            runs.iter()
                .map(|run| (run.line, run.start, run.text.len()))
                .collect::<Vec<_>>(),
            [(0, 0, 254), (0, 254, 254), (0, 508, 93), (1, 0, 0)]
        );
    }
}
