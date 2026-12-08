//! Display folds over the original draft. All editing, copying and submission
//! still use TextArea's original text and logical cursor coordinates.
use super::composer::jump;
use std::ops::Range;
use tui_textarea::TextArea;
use unicode_segmentation::UnicodeSegmentation;

type Position = (usize, usize);
const MIN_CHARS: usize = 1000;
const MAX_INLINE_LINES: usize = 5;

#[derive(Default)]
pub(super) struct Pastes {
    source: String,
    folds: Vec<Fold>,
    cursor: usize,
}

struct Fold {
    bytes: Range<usize>,
    label: String,
}

fn byte_at(lines: &[String], (row, col): Position) -> usize {
    let start: usize = lines[..row].iter().map(|s| s.len() + 1).sum();
    start
        + lines[row]
            .char_indices()
            .nth(col)
            .map_or(lines[row].len(), |(byte, _)| byte)
}

fn position(text: &str, byte: usize) -> Position {
    let prefix = &text[..byte];
    (
        prefix.bytes().filter(|b| *b == b'\n').count(),
        prefix.rsplit('\n').next().unwrap_or("").chars().count(),
    )
}

fn label(text: &str) -> Option<String> {
    let count = text.graphemes(true).count();
    (count >= MIN_CHARS || text.split('\n').nth(MAX_INLINE_LINES).is_some())
        .then(|| format!("[text {count} chars]"))
}

impl Pastes {
    pub fn insert(&mut self, input: &mut TextArea<'_>, text: String) {
        let label = label(&text);
        if self.is_empty() && label.is_none() {
            input.insert_str(text);
            return;
        }
        let (start, end) = input
            .selection_range()
            .unwrap_or((input.cursor(), input.cursor()));
        let start = byte_at(input.lines(), start);
        let end = byte_at(input.lines(), end);
        let len = text.len();
        self.sync(input);
        input.insert_str(text);
        let next = input.lines().join("\n");
        self.splice(start, end, len, label.is_none().then_some(&next));
        if let Some(label) = label {
            let index = self.folds.partition_point(|f| f.bytes.start < start);
            self.folds.insert(
                index,
                Fold {
                    bytes: start..start + len,
                    label,
                },
            );
        }
        self.source = if self.folds.is_empty() {
            String::new()
        } else {
            next
        };
        self.cursor = byte_at(input.lines(), input.cursor());
    }

    fn splice(&mut self, start: usize, end: usize, inserted: usize, edited: Option<&str>) {
        self.folds.retain_mut(|fold| {
            if fold.bytes.end <= start {
                return true;
            }
            if fold.bytes.start >= end {
                let shift = |byte| byte - (end - start) + inserted;
                fold.bytes = shift(fold.bytes.start)..shift(fold.bytes.end);
                return true;
            }
            if start >= fold.bytes.start
                && end <= fold.bytes.end
                && let Some(text) = edited
            {
                fold.bytes.end = fold.bytes.end - (end - start) + inserted;
                if let Some(label) = label(&text[fold.bytes.clone()]) {
                    fold.label = label;
                    return true;
                }
            }
            false
        });
    }

    pub fn is_empty(&self) -> bool {
        self.folds.is_empty()
    }

    pub fn contains(&self, byte: usize) -> bool {
        let i = self.folds.partition_point(|f| f.bytes.end <= byte);
        self.folds.get(i).is_some_and(|f| f.bytes.contains(&byte))
    }

    // Remove a typed /btw prefix while retaining any following pasted whitespace.
    pub fn strip_prefix(&mut self, source: &str, prefix: usize) -> String {
        let body = &source[prefix..];
        let first = self.folds.first().map_or(source.len(), |f| f.bytes.start);
        let offset = (source.len() - body.trim_start().len())
            .min(first)
            .max(prefix);
        self.splice(0, offset, 0, None);
        let question = source[offset..].to_owned();
        if !self.is_empty() {
            self.source = question.clone();
        }
        self.cursor = self.cursor.saturating_sub(offset);
        question
    }

    pub fn preview<'a>(&self, source: &'a str) -> std::borrow::Cow<'a, str> {
        if self.folds.is_empty() {
            return source.into();
        }
        let mut text = String::new();
        let mut from = 0;
        for fold in &self.folds {
            text.push_str(&source[from..fold.bytes.start]);
            text.push_str(&fold.label);
            from = fold.bytes.end;
        }
        text.push_str(&source[from..]);
        text.into()
    }

    // TextArea exposes its cursor and text after each edit. Use the unchanged
    // prefix and suffix to shift folds, including through editor undo.
    pub fn sync(&mut self, input: &TextArea<'_>) {
        if self.folds.is_empty() {
            return;
        }
        let caret = byte_at(input.lines(), input.cursor());
        if !self
            .source
            .split('\n')
            .eq(input.lines().iter().map(String::as_str))
        {
            let next = input.lines().join("\n");
            let old = self.source.as_bytes();
            let new = next.as_bytes();
            let prefix = old
                .iter()
                .zip(new)
                .take(self.cursor.min(caret))
                .take_while(|(a, b)| a == b)
                .count();
            let suffix = old[prefix..]
                .iter()
                .rev()
                .zip(new[prefix..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let old_end = old.len() - suffix;
            self.splice(prefix, old_end, new.len() - suffix - prefix, Some(&next));
            self.source = if self.folds.is_empty() {
                String::new()
            } else {
                next
            };
        }
        self.cursor = caret;
    }

    pub fn select_for_delete(&self, input: &mut TextArea<'_>, backwards: bool) {
        if input.is_selecting() || self.folds.is_empty() {
            return;
        }
        let caret = byte_at(input.lines(), input.cursor());
        if let Some(fold) = self.folds.iter().find(|f| {
            if backwards {
                f.bytes.end == caret
            } else {
                f.bytes.start == caret
            }
        }) {
            input.start_selection();
            jump(
                input,
                position(
                    &self.source,
                    if backwards {
                        fold.bytes.start
                    } else {
                        fold.bytes.end
                    },
                ),
            );
        }
    }

    pub fn project(&self, input: &TextArea<'_>) -> Option<Projection<'_>> {
        if self.folds.is_empty() {
            return None;
        }
        let caret = byte_at(input.lines(), input.cursor());
        let anchor = input
            .selection_range()
            .map(|(a, b)| byte_at(input.lines(), if a == input.cursor() { b } else { a }));
        let mut shown = String::new();
        let mut ranges = Vec::new();
        let mut from = 0;
        for fold in &self.folds {
            let inside = |p| fold.bytes.start < p && p < fold.bytes.end;
            if inside(caret) || anchor.is_some_and(inside) {
                continue;
            }
            shown.push_str(&self.source[from..fold.bytes.start]);
            let at = shown.len();
            shown.push_str(&fold.label);
            ranges.push((fold.bytes.clone(), at..shown.len()));
            from = fold.bytes.end;
        }
        if ranges.is_empty() {
            return None;
        }
        shown.push_str(&self.source[from..]);
        let mut display = TextArea::from(shown.split('\n'));
        let map = |byte| {
            position(
                &shown,
                translate(byte, ranges.iter().map(|(raw, label)| (raw, label))),
            )
        };
        if let Some(anchor) = anchor {
            jump(&mut display, map(anchor));
            display.start_selection();
        }
        jump(&mut display, map(caret));
        Some(Projection {
            display,
            ranges,
            source: &self.source,
        })
    }
}

// Map byte offsets between raw text and its display projection. A click in
// the label resolves to the nearest end of the folded paste.
fn translate<'a>(
    byte: usize,
    ranges: impl Iterator<Item = (&'a Range<usize>, &'a Range<usize>)>,
) -> usize {
    let (mut old, mut new) = (0, 0);
    for (from, to) in ranges {
        if byte < from.start {
            break;
        }
        if byte < from.end {
            return if byte - from.start < from.end - byte {
                to.start
            } else {
                to.end
            };
        }
        (old, new) = (from.end, to.end);
    }
    new + (byte - old)
}

pub(super) struct Projection<'a> {
    pub display: TextArea<'static>,
    ranges: Vec<(Range<usize>, Range<usize>)>,
    source: &'a str,
}

impl Projection<'_> {
    pub fn original(&self, pos: Position) -> Position {
        let byte = byte_at(self.display.lines(), pos);
        position(
            self.source,
            translate(byte, self.ranges.iter().map(|(raw, label)| (label, raw))),
        )
    }
}
