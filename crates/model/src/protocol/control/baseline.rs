//! Telling text matches that input caused from matches already on screen before it.

use super::{CompiledScreenPredicate, InputSequenceAtom};
use crate::{
    execution::event::InputKind,
    terminal::{
        screen::{row_graphemes, row_text, screen_match_graphemes, ScreenGrapheme},
        state::{NamedKey, SemanticState},
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// The presented screen at an actor ordering point, before some input.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenBaseline {
    /// Viewport rows, holding the grapheme each column starts; a wide grapheme's spacer column
    /// and an unused column hold an empty string, a blank cell a space.
    pub rows: Vec<Vec<String>>,
    /// Cursor row when the cursor lies in the viewport.
    pub cursor_row: Option<u16>,
    /// Cursor column when the cursor lies in the viewport.
    pub cursor_column: Option<u16>,
    /// Whether the alternate screen was active.
    pub alternate_screen: bool,
    /// Whether typed input can appear on screen: the terminal echoes it, or the program reads
    /// it unbuffered and may echo it itself.
    pub echoes_input: bool,
}

impl ScreenBaseline {
    /// Capture `state` as the screen before input.
    pub fn capture(state: &SemanticState, echoes_input: bool) -> Self {
        let rows = state
            .grid
            .iter()
            .map(|row| {
                let mut cells = vec![String::new(); row.cells.len()];

                for grapheme in row_graphemes(&row.cells) {
                    if let Some(cell) = cells.get_mut(usize::from(grapheme.start_column)) {
                        grapheme.text.clone_into(cell);
                    }
                }

                return cells;
            })
            .collect();

        return Self {
            rows,
            cursor_row: state.cursor.row,
            cursor_column: state.cursor.column,
            alternate_screen: state.modes.alternate_screen,
            echoes_input,
        };
    }

    /// Join each baseline row into a right-trimmed string.
    pub fn row_texts(&self) -> Vec<String> {
        return self
            .rows
            .iter()
            .map(|cells| return cells.concat().trim_end_matches(' ').to_owned())
            .collect();
    }

    /// How many rows the screen has scrolled up since the baseline.
    ///
    /// The alternate screen redraws in place. On the primary screen, output appends below the
    /// cursor and scrolls, so rows above the baseline cursor keep their text as they move up,
    /// while a program may also redraw some of them in place. The shift under which the most
    /// such rows still show their text wins, and no shift at all wins a tie: a scroll needs a
    /// row that moved with it. When no row agrees under any shift, the screen scrolled just far
    /// enough to move every such row away.
    ///
    /// Only the two snapshots are compared, so text cleared and printed again at the same
    /// place, or a scroll whose new rows repeat the old ones exactly, reads as unchanged.
    fn scroll_shift(
        &self,
        after: &SemanticState,
        before_rows: &[String],
        after_rows: &[String],
    ) -> usize {
        if self.alternate_screen || after.modes.alternate_screen {
            return 0;
        }

        let history = self
            .cursor_row
            .map_or(self.rows.len(), usize::from)
            .min(before_rows.len());

        let before = (0..history)
            .filter_map(|row| {
                return before_rows.get(row).map(|text| return (row, text.as_str()));
            })
            .filter(|(_, text)| return !text.is_empty())
            .collect::<Vec<_>>();

        let agreeing = |shift: usize| {
            return before
                .iter()
                .filter(|(row, text)| {
                    return row.checked_sub(shift).is_some_and(|after_row| {
                        return after_rows.get(after_row).map(String::as_str) == Some(*text);
                    });
                })
                .count();
        };

        return (0..self.rows.len())
            .map(|shift| return (agreeing(shift), shift))
            .filter(|(agreeing, _)| return *agreeing > 0)
            .max_by(|(left, left_shift), (right, right_shift)| {
                return left.cmp(right).then(right_shift.cmp(left_shift));
            })
            .map_or_else(
                || return before.last().map_or(0, |(row, _)| return row + 1),
                |(_, shift)| return shift,
            );
    }

    fn shows(&self, grapheme: &ScreenGrapheme, text: &str, shift: usize) -> bool {
        return self
            .rows
            .get(usize::from(grapheme.row) + shift)
            .and_then(|cells| return cells.get(usize::from(grapheme.column)))
            .zip(text.get(grapheme.bytes.clone()))
            .is_some_and(|(before, after)| return before == after);
    }
}

/// One text match of a screen predicate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMatch {
    /// Viewport row the match starts on.
    pub row: u16,
    /// Matched screen text.
    pub text: String,
}

/// The screen before input together with the text that input types, for telling text matches
/// that output produced after the input from matches already shown or echoing the input.
///
/// A match is already shown when every grapheme of it sits where the baseline showed it,
/// after following how far the screen scrolled. A match is echo when it lies within the typed
/// text as it appears from the baseline cursor and on the lines each typed newline starts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextMatchBaseline {
    /// Screen before the input.
    pub screen: ScreenBaseline,
    /// Text the input types, with `\n` for each Enter.
    pub typed: String,
}

impl TextMatchBaseline {
    /// Last match of a literal or regex `predicate` in the screen match text of `after` that
    /// is neither already shown nor echo; `None` for other predicates.
    pub fn new_match(
        &self,
        after: &SemanticState,
        predicate: &CompiledScreenPredicate,
    ) -> Option<TextMatch> {
        return self.new_match_with_rows(after, predicate, None);
    }

    /// Last match of `predicate` in `after` using precomputed trimmed baseline row strings when
    /// available.
    pub fn new_match_with_rows(
        &self,
        after: &SemanticState,
        predicate: &CompiledScreenPredicate,
        cached_before_rows: Option<&[String]>,
    ) -> Option<TextMatch> {
        let (text, graphemes) = screen_match_graphemes(after);
        let matches = predicate.text_matches(&text)?;
        if matches.is_empty() {
            return None;
        }

        let buffer_changed = self.screen.alternate_screen != after.modes.alternate_screen;
        let (shift, echo) = if buffer_changed {
            (0, vec![false; graphemes.len()])
        } else {
            let owned_before_rows;
            let before_rows = if let Some(rows) = cached_before_rows {
                rows
            } else {
                owned_before_rows = self.screen.row_texts();

                &owned_before_rows
            };

            let after_rows = after
                .grid
                .iter()
                .map(|row| return row_text(&row.cells).trim_end_matches(' ').to_owned())
                .collect::<Vec<_>>();
            let shift = self.screen.scroll_shift(after, before_rows, &after_rows);
            let echo = self.echo(after, &text, &graphemes, before_rows, &after_rows, shift);
            (shift, echo)
        };

        return matches.into_iter().rev().find_map(|range| {
            let first =
                graphemes.partition_point(|grapheme| return grapheme.bytes.end <= range.start);
            let covered = graphemes
                .iter()
                .enumerate()
                .skip(first)
                .take_while(|(_, grapheme)| return grapheme.bytes.start < range.end);

            let mut row = None;
            let mut new = false;
            for (index, grapheme) in covered {
                row.get_or_insert(grapheme.row);
                new |= buffer_changed
                    || (!echo.get(index).copied().unwrap_or_default()
                        && !self.screen.shows(grapheme, &text, shift));
            }

            return row.filter(|_| return new).map(|row| {
                return TextMatch {
                    row,
                    text: text.get(range).unwrap_or_default().to_owned(),
                };
            });
        });
    }

    fn echo(
        &self,
        after: &SemanticState,
        text: &str,
        graphemes: &[ScreenGrapheme],
        before_rows: &[String],
        after_rows: &[String],
        shift: usize,
    ) -> Vec<bool> {
        let mut echo = vec![false; graphemes.len()];
        if !self.screen.echoes_input {
            return echo;
        }

        let mut lines = self
            .typed
            .split('\n')
            .map(|line| return line.trim_end_matches(' '))
            .collect::<Vec<_>>();

        if lines.len() > 1 && lines.last().is_some_and(|line| return line.is_empty()) {
            lines.pop();
        }

        let Some((first, rest)) = lines.split_first() else {
            return echo;
        };

        let input_row = self
            .screen
            .cursor_row
            .and_then(|row| return usize::from(row).checked_sub(shift));
        let mut next_row = input_row.map_or(0, |row| return row + 1);

        if let (Some(row), Some(column)) = (input_row, self.screen.cursor_column)
            && !first.is_empty()
        {
            let start = graphemes.partition_point(|grapheme| {
                return (usize::from(grapheme.row), grapheme.column) < (row, column);
            });
            let found = (start..graphemes.len())
                .take_while(|index| {
                    return graphemes
                        .get(*index)
                        .is_some_and(|grapheme| return usize::from(grapheme.row) == row);
                })
                .find_map(|index| {
                    return spelled(text, graphemes, index, first).map(|end| return index..end);
                });
            if let Some(found) = found {
                mark(&mut echo, graphemes, found, &mut next_row);
            }
        }

        for (offset, line) in rest.iter().enumerate() {
            let last = offset + 1 == rest.len();
            let found = (next_row..after_rows.len()).find_map(|row| {
                let continues = after
                    .grid
                    .get(row)
                    .is_some_and(|state| return state.wrap_continuation);

                let shown = before_rows.get(row + shift).map(String::as_str)
                    == after_rows.get(row).map(String::as_str);

                let fits = after_rows.get(row).is_some_and(|after| {
                    return if last { after.starts_with(line) } else { after == line };
                });

                if continues || shown || !fits {
                    return None;
                }

                let start =
                    graphemes.partition_point(|grapheme| return usize::from(grapheme.row) < row);

                let end =
                    if line.is_empty() { start } else { spelled(text, graphemes, start, line)? };

                return Some((row, start..end));
            });
            let Some((row, found)) = found else {
                break;
            };
            next_row = row + 1;
            mark(&mut echo, graphemes, found, &mut next_row);
        }

        return echo;
    }
}

/// End of the graphemes from `start` that spell exactly `word`.
fn spelled(text: &str, graphemes: &[ScreenGrapheme], start: usize, word: &str) -> Option<usize> {
    let mut spelled = 0;
    for (index, grapheme) in graphemes.iter().enumerate().skip(start) {
        let part = text.get(grapheme.bytes.clone())?;

        if !word.get(spelled..)?.starts_with(part) {
            return None;
        }

        spelled += part.len();
        if spelled == word.len() {
            return Some(index + 1);
        }
    }

    return None;
}

fn mark(
    echo: &mut [bool],
    graphemes: &[ScreenGrapheme],
    found: Range<usize>,
    next_row: &mut usize,
) {
    for index in found {
        if let Some(flag) = echo.get_mut(index) {
            *flag = true;
        }

        if let Some(grapheme) = graphemes.get(index) {
            *next_row = (*next_row).max(usize::from(grapheme.row) + 1);
        }
    }
}

/// Text that `atoms` type, with `\n` for each Enter.
pub fn typed_text(atoms: &[InputSequenceAtom]) -> String {
    let mut typed = String::new();
    for atom in atoms {
        match atom {
            InputSequenceAtom::Bytes {
                data,
                input_kind: InputKind::Text,
                ..
            }
            | InputSequenceAtom::Paste { data, .. } => {
                typed.push_str(&String::from_utf8_lossy(data.as_bytes()));
            }
            InputSequenceAtom::Key {
                key: NamedKey::Enter,
                ..
            } => typed.push('\n'),
            _ => {}
        }
    }

    return typed;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_baseline_row_texts_reflect_post_capture_mutation() {
        let mut baseline = ScreenBaseline {
            rows: vec![vec!["a".to_owned(), "b".to_owned(), " ".to_owned()]],
            cursor_row: Some(0),
            cursor_column: Some(2),
            alternate_screen: false,
            echoes_input: true,
        };
        assert_eq!(baseline.row_texts(), vec!["ab".to_owned()]);

        if let Some(row) = baseline.rows.get_mut(0)
            && let Some(cell) = row.get_mut(1)
        {
            "z".clone_into(cell);
        }

        assert_eq!(baseline.row_texts(), vec!["az".to_owned()]);
    }
}
