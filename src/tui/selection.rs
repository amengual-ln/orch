use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::Line,
};
use unicode_width::UnicodeWidthChar;

#[derive(Default)]
pub(super) struct Selection {
    area: Rect,
    offset: usize,
    range: Option<(Position, Position)>,
    dragging: bool,
}

impl Selection {
    pub fn viewport(&mut self, area: Rect, offset: usize) {
        if self.area != area || self.offset != offset {
            self.clear();
            self.area = area;
            self.offset = offset;
        }
    }

    pub fn clear(&mut self) {
        self.range = None;
        self.dragging = false;
    }

    pub fn mouse(&mut self, event: MouseEvent, transcript: &[Line<'_>]) -> (bool, Option<String>) {
        let point = Position::new(event.column, event.row);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let was_selected = self.range.is_some();
                self.clear();
                if self.area.contains(point) {
                    self.range = Some((point, point));
                    self.dragging = true;
                }
                (was_selected, None)
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if self.dragging =>
            {
                let Some((start, end)) = &mut self.range else {
                    return (false, None);
                };
                *end = Position::new(
                    point.x.clamp(self.area.left(), self.area.right() - 1),
                    point.y.clamp(self.area.top(), self.area.bottom() - 1),
                );
                if matches!(event.kind, MouseEventKind::Up(_)) {
                    self.dragging = false;
                    if start == end {
                        self.clear();
                        return (true, None);
                    }
                    let text = self.copy(transcript);
                    return (true, (!text.is_empty()).then_some(text));
                }
                (true, None)
            }
            _ => (false, None),
        }
    }

    pub fn draw(&self, frame: &mut Frame) {
        for area in self.rows() {
            frame.buffer_mut().set_style(
                area,
                Style::default().add_modifier(Modifier::REVERSED | Modifier::UNDERLINED),
            );
        }
    }

    fn copy(&self, transcript: &[Line<'_>]) -> String {
        let mut selected = String::new();
        for (row, area) in self.rows().enumerate() {
            let index = self.offset + usize::from(area.y - self.area.y);
            let Some(line) = transcript.get(index) else {
                break;
            };
            let start = usize::from(area.x - self.area.x);
            let end = start + usize::from(area.width);
            let mut column = 0;
            let mut text = String::new();
            let mut included = false;
            for ch in line.spans.iter().flat_map(|span| span.content.chars()) {
                let width = ch.width().unwrap_or(0);
                if width > 0 {
                    included = column < end && column + width > start;
                }
                if included {
                    text.push(ch);
                }
                column += width;
            }
            if row > 0 {
                selected.push('\n');
            }
            selected.push_str(text.trim_end());
            if selected.len() > 64 * 1024 {
                selected.truncate(selected.floor_char_boundary(64 * 1024));
                break;
            }
        }
        selected
    }

    fn rows(&self) -> impl Iterator<Item = Rect> {
        self.range
            .filter(|(start, end)| start != end)
            .into_iter()
            .flat_map(move |(mut start, mut end)| {
                if (start.y, start.x) > (end.y, end.x) {
                    std::mem::swap(&mut start, &mut end);
                }
                (start.y..=end.y).map(move |row| {
                    let left = if row == start.y {
                        start.x
                    } else {
                        self.area.left()
                    };
                    let right = if row == end.y {
                        end.x + 1
                    } else {
                        self.area.right()
                    };
                    Rect::new(left, row, right - left, 1)
                })
            })
    }
}
