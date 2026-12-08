//! Soft-wrapped view of the editor. TextArea owns the draft, undo and selection
//! in logical (line, character) coordinates. Only display rows wrap.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, text::Span, widgets::Paragraph};
use tui_textarea::{CursorMove, TextArea};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default, Clone, Copy)]
pub(super) struct Viewport {
    pub area: Rect,
    top: usize,
}

struct Row<'a> {
    text: &'a str,
    line: usize,
    start: usize, // scalar character offset within the logical line
}

pub(super) struct Wrapped<'a> {
    rows: Vec<Row<'a>>,
    cursor: (usize, usize), // visual row, display column
    tab: usize,
    width: usize,
}

fn cell_width(g: &str, x: usize, tab: usize, width: usize) -> usize {
    if g == "\t" {
        (tab - x % tab).min(width)
    } else if g.contains(char::is_control) {
        0
    } else {
        Span::raw(g).width().min(width)
    }
}

impl<'a> Wrapped<'a> {
    pub fn new(input: &'a TextArea<'_>, width: u16) -> Self {
        let width = usize::from(width.max(1));
        let tab = usize::from(input.tab_length().max(1));
        let mut rows = Vec::new();
        let mut cursor = (0, 0);
        let (caret_line, caret_col) = input.cursor();
        for (line, text) in input.lines().iter().enumerate() {
            let (mut byte_start, mut start, mut col, mut x) = (0, 0, 0, 0);
            for (byte, g) in text.grapheme_indices(true) {
                let mut size = cell_width(g, x, tab, width);
                if x + size > width {
                    rows.push(Row {
                        text: &text[byte_start..byte],
                        line,
                        start,
                    });
                    (byte_start, start, x) = (byte, col, 0);
                    size = cell_width(g, x, tab, width);
                }
                let next = col + g.chars().count();
                if line == caret_line && (col..next).contains(&caret_col) {
                    cursor = (rows.len(), x.min(width - 1));
                }
                col = next;
                x += size;
            }
            // At an exactly full line end the insertion point needs a cell of its own.
            if (caret_line, caret_col) == (line, col) {
                if x == width {
                    rows.push(Row {
                        text: &text[byte_start..],
                        line,
                        start,
                    });
                    (byte_start, start, x) = (text.len(), col, 0);
                }
                cursor = (rows.len(), x);
            }
            rows.push(Row {
                text: &text[byte_start..],
                line,
                start,
            });
        }
        Self {
            rows,
            cursor,
            tab,
            width,
        }
    }

    pub fn height(&self) -> u16 {
        self.rows.len().min(5) as u16
    }

    // (grapheme, logical character offset, display column, display width)
    fn cells<'b>(
        &'b self,
        row: &'b Row<'a>,
    ) -> impl Iterator<Item = (&'a str, usize, usize, usize)> + 'b {
        row.text.graphemes(true).scan((row.start, 0), |state, g| {
            let (col, x) = *state;
            let width = cell_width(g, x, self.tab, self.width);
            *state = (col + g.chars().count(), x + width);
            Some((g, col, x, width))
        })
    }

    fn position(&self, index: usize, target: usize, allow_row_end: bool) -> (usize, usize) {
        let row = &self.rows[index];
        let continues = self
            .rows
            .get(index + 1)
            .is_some_and(|next| next.line == row.line);
        let mut col = row.start;
        for (g, start, x, width) in self.cells(row) {
            if target < x + width {
                return (row.line, start);
            }
            // A vertical move onto a short wrapped row must stay on that row.
            col = if continues && !allow_row_end {
                start
            } else {
                start + g.chars().count()
            };
        }
        (row.line, col)
    }

    pub fn draw(
        &self,
        f: &mut Frame,
        input: &TextArea<'_>,
        viewport: &mut Viewport,
        focused: bool,
    ) {
        let area = viewport.area;
        if area.is_empty() {
            return;
        }
        let height = usize::from(area.height);
        let (row, x) = self.cursor;
        viewport.top = viewport
            .top
            .min(self.rows.len().saturating_sub(height))
            .clamp((row + 1).saturating_sub(height), row);
        if input.is_empty() {
            f.render_widget(
                Paragraph::new(format!(" {}", input.placeholder_text()))
                    .style(input.placeholder_style().unwrap_or_default()),
                area,
            );
        } else {
            let selection = input.selection_range();
            for (y, row) in self.rows.iter().skip(viewport.top).take(height).enumerate() {
                for (g, col, x, width) in self.cells(row) {
                    if width == 0 {
                        continue;
                    }
                    let pos = (row.line, col);
                    let style = if selection
                        .is_some_and(|(a, b)| a < (row.line, col + g.chars().count()) && pos < b)
                    {
                        super::theme::selection()
                    } else {
                        input.style()
                    };
                    let area = Rect::new(area.x + x as u16, area.y + y as u16, width as u16, 1);
                    if g == "\t" {
                        f.buffer_mut().set_style(area, style);
                    } else {
                        let symbol = if Span::raw(g).width() > width {
                            "�"
                        } else {
                            g
                        };
                        f.buffer_mut().set_string(area.x, area.y, symbol, style);
                    }
                }
            }
        }
        if focused {
            f.set_cursor_position((area.x + x as u16, area.y + (row - viewport.top) as u16));
        }
    }
}

// TextArea's absolute jump takes u16 coordinates, even for longer drafts.
pub(super) fn jump(input: &mut TextArea<'_>, (row, col): (usize, usize)) {
    if let (Ok(y), Ok(x)) = (u16::try_from(row), u16::try_from(col)) {
        input.move_cursor(CursorMove::Jump(y, x));
    } else {
        if input.cursor().0 != row {
            input.move_cursor(CursorMove::Jump(row.min(u16::MAX as usize) as u16, 0));
            while input.cursor().0 < row {
                input.move_cursor(CursorMove::Down);
            }
        }
        if input.cursor().1 < col {
            input.move_cursor(CursorMove::End);
        }
        while input.cursor().1 > col {
            input.move_cursor(CursorMove::Back);
        }
    }
}

impl Viewport {
    pub fn point(
        &self,
        input: &mut TextArea<'_>,
        pastes: &super::pastes::Pastes,
        (x, y): (u16, u16),
    ) {
        if self.area.is_empty() {
            return;
        }
        let projection = pastes.project(input);
        let display = projection.as_ref().map_or(&*input, |p| &p.display);
        let wrapped = Wrapped::new(display, self.area.width);
        let row = if y < self.area.y {
            self.top.saturating_sub(1)
        } else {
            self.top + usize::from(y.min(self.area.bottom()) - self.area.y)
        }
        .min(wrapped.rows.len() - 1);
        let pos = wrapped.position(row, x.saturating_sub(self.area.x) as usize, true);
        jump(input, projection.as_ref().map_or(pos, |p| p.original(pos)));
    }

    pub fn navigate(
        &self,
        input: &mut TextArea<'_>,
        pastes: &super::pastes::Pastes,
        key: KeyEvent,
    ) -> bool {
        if self.area.is_empty() {
            return false;
        }
        let delta: isize = match (key.code, key.modifiers - KeyModifiers::SHIFT) {
            (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => -1,
            (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => 1,
            // TextArea's Alt+V pages up within the draft.
            (KeyCode::Char('v'), KeyModifiers::ALT) => -(self.area.height as isize),
            _ => return false,
        };
        let projection = pastes.project(input);
        let display = projection.as_ref().map_or(&*input, |p| &p.display);
        let wrapped = Wrapped::new(display, self.area.width);
        let (row, x) = wrapped.cursor;
        let target = row.saturating_add_signed(delta).min(wrapped.rows.len() - 1);
        if target == row {
            return key.modifiers.contains(KeyModifiers::ALT);
        }
        let pos = wrapped.position(target, x, false);
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            if !input.is_selecting() {
                input.start_selection();
            }
        } else {
            input.cancel_selection();
        }
        jump(input, projection.as_ref().map_or(pos, |p| p.original(pos)));
        true
    }
}
