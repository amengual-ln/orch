use std::ops::Range;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

use super::control;

#[derive(Default)]
pub(super) struct Draft {
    pub text: String,
    cursor: usize,
    column: Option<usize>,
    width: usize,
    first_row: usize,
    deferred: Vec<(String, usize)>,
}

impl Draft {
    pub fn take(&mut self) -> (String, usize) {
        self.column = None;
        let (next, cursor) = self.deferred.pop().unwrap_or_default();
        (
            std::mem::replace(&mut self.text, next),
            std::mem::replace(&mut self.cursor, cursor),
        )
    }

    pub fn has_more(&self) -> bool {
        !self.deferred.is_empty()
    }

    pub fn restore(&mut self, mut prompt: String, cursor: usize) {
        if !self.text.is_empty()
            && prompt.len() + 1 + self.text.len() > orch::session::MAX_PROMPT_BYTES
        {
            self.deferred
                .push((std::mem::take(&mut self.text), self.cursor));
        }
        self.cursor = if self.text.is_empty() {
            cursor
        } else {
            let prefix = prompt.len() + 1;
            prompt.push('\n');
            prompt.push_str(&self.text);
            prefix + self.cursor
        };
        self.text = prompt;
        self.column = None;
    }

    pub fn handle(&mut self, event: Event) {
        if let Event::Key(key) = &event
            && key.modifiers.is_empty()
            && matches!(key.code, KeyCode::Up | KeyCode::Down)
        {
            let rows = rows(&self.text, self.width.max(1));
            let row = self.row_at(&rows);
            let next = if key.code == KeyCode::Up {
                row.checked_sub(1)
            } else {
                (row + 1 < rows.len()).then_some(row + 1)
            };
            if let Some(next) = next {
                let column = *self
                    .column
                    .get_or_insert_with(|| cells(&self.text[rows[row].start..self.cursor]));
                let line = &rows[next];
                // A soft wrap shares its byte boundary with the start of the next row.
                let limit = if rows.get(next + 1).is_some_and(|row| row.start == line.end) {
                    previous(&self.text, line.end)
                } else {
                    line.end
                };
                let mut used = 0;
                self.cursor = line.start;
                for ch in self.text[line.start..limit].chars() {
                    used += ch.width().unwrap_or(0);
                    if used > column {
                        break;
                    }
                    self.cursor += ch.len_utf8();
                }
            }
            return;
        }
        if self.has_more() && matches!(&event, Event::Key(key) if control(*key, 'u')) {
            self.take();
            return;
        }
        self.column = None;
        edit(&mut self.text, &mut self.cursor, event, true);
    }

    pub fn visible(&mut self, width: usize, height: usize) -> (Vec<&str>, usize, usize) {
        if width != self.width {
            self.column = None;
            self.width = width;
        }
        let rows = rows(&self.text, width);
        let row = self.row_at(&rows);
        let column = cells(&self.text[rows[row].start..self.cursor]);
        self.first_row = self
            .first_row
            .clamp((row + 1).saturating_sub(height), row)
            .min(rows.len().saturating_sub(height));
        (
            rows.iter()
                .skip(self.first_row)
                .take(height)
                .map(|range| &self.text[range.clone()])
                .collect(),
            column,
            row - self.first_row,
        )
    }

    fn row_at(&self, rows: &[Range<usize>]) -> usize {
        rows.partition_point(|row| row.start <= self.cursor) - 1
    }
}

fn rows(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            rows.push(start..index);
            start = index + 1;
            used = 0;
            continue;
        }
        let size = ch.width().unwrap_or(0);
        if used > 0 && used + size > width {
            rows.push(start..index);
            start = index;
            used = 0;
        }
        used += size;
    }
    rows.push(start..text.len());
    rows
}

fn cells(text: &str) -> usize {
    text.chars().filter_map(UnicodeWidthChar::width).sum()
}

fn previous(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .char_indices()
        .next_back()
        .map_or(0, |(index, _)| index)
}

pub(super) fn edit(value: &mut String, cursor: &mut usize, event: Event, multiline: bool) {
    let inserted = match event {
        Event::Key(key) if control(key, 'u') => {
            value.clear();
            *cursor = 0;
            return;
        }
        Event::Key(key)
            if multiline
                && (control(key, 'j')
                    || (key.code == KeyCode::Enter && key.modifiers == KeyModifiers::SHIFT)) =>
        {
            "\n".into()
        }
        Event::Key(key) if key.code == KeyCode::Backspace => {
            let start = previous(value, *cursor);
            value.drain(start..*cursor);
            *cursor = start;
            return;
        }
        Event::Key(key) if multiline && key.modifiers.is_empty() && key.code == KeyCode::Left => {
            *cursor = previous(value, *cursor);
            return;
        }
        Event::Key(key)
            if multiline
                && key.modifiers.is_empty()
                && matches!(key.code, KeyCode::Right | KeyCode::Delete) =>
        {
            let next = *cursor + value[*cursor..].chars().next().map_or(0, char::len_utf8);
            if key.code == KeyCode::Delete {
                value.drain(*cursor..next);
            } else {
                *cursor = next;
            }
            return;
        }
        Event::Key(KeyEvent {
            code: KeyCode::Char(ch),
            modifiers,
            ..
        }) if !ch.is_control()
            && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ch.to_string()
        }
        Event::Paste(text) => text
            .chars()
            .filter(|ch| !ch.is_control() || (multiline && *ch == '\n'))
            .collect(),
        _ => return,
    };
    if value.len() + inserted.len() <= orch::session::MAX_PROMPT_BYTES {
        value.insert_str(*cursor, &inserted);
        *cursor += inserted.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_restore_preserves_both_prompts_in_order() {
        let mut draft = Draft::default();
        draft.restore("x".into(), 1);
        let full = "é".repeat(orch::session::MAX_PROMPT_BYTES / 2);
        draft.restore(full.clone(), full.len());
        assert_eq!(draft.text.len(), full.len());
        assert_eq!(draft.take(), (full, orch::session::MAX_PROMPT_BYTES));
        assert_eq!(draft.take(), ("x".into(), 1));
    }
}
