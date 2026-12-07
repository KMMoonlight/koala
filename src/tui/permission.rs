use super::{text, theme, view};
use crate::i18n::{self, Key, Lang};
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Padding},
};
use serde_json::Value;
use tokio::sync::oneshot;

pub(super) struct PermissionPrompt {
    name: String,
    fields: Vec<(String, String)>,
    label_width: usize,
    preferred_width: u16,
    wrapped: Vec<Line<'static>>,
    width: u16,
    visible: usize,
    pub respond: oneshot::Sender<bool>,
    pub allow: bool,
    pub scroll: usize,
}

impl PermissionPrompt {
    pub fn new(name: String, arguments: Value, respond: oneshot::Sender<bool>) -> Self {
        let mut fields = Vec::new();
        if let Value::Object(mut args) = arguments {
            // Show the target before a potentially long edit or file body.
            for key in ["path", "command"] {
                if let Some(value) = args.remove(key) {
                    fields.push((key.to_owned(), argument_text(&value)));
                }
            }
            for (key, value) in args {
                let label = if !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
                {
                    key
                } else {
                    json_text(&Value::String(key))
                };
                fields.push((label, argument_text(&value)));
            }
        } else {
            fields.push((String::new(), argument_text(&arguments)));
        }
        let name = text::clean(&name);
        let label_width = fields
            .iter()
            .map(|(key, _)| Span::raw(key).width())
            .max()
            .unwrap_or(0);
        let value_width = fields
            .iter()
            .flat_map(|(_, value)| value.lines())
            .map(|s| Span::raw(s).width())
            .max()
            .unwrap_or(0);
        let content_width = Span::raw(&name).width().max(label_width + 2 + value_width);
        Self {
            name,
            fields,
            label_width,
            preferred_width: (content_width + 6).clamp(46, 68) as u16,
            wrapped: Vec::new(),
            width: 0,
            visible: 5,
            respond,
            allow: false,
            scroll: 0,
        }
    }

    pub fn page_step(&self) -> usize {
        self.visible.clamp(1, 5)
    }

    fn wrap(&mut self, width: u16) {
        if self.width == width {
            return;
        }
        self.width = width;
        let width = usize::from(width);
        self.wrapped = text::wrap(
            Line::from(Span::styled(self.name.clone(), theme::heading())),
            width,
        );
        let label_width = self.label_width;
        let columns = label_width > 0 && label_width + 2 <= width / 2;
        for (label, value) in &self.fields {
            let mut prefix = Span::styled(label.clone(), theme::muted());
            let indent = if columns {
                let spaces = label_width + 2 - prefix.width();
                prefix.content.to_mut().push_str(&" ".repeat(spaces));
                label_width + 2
            } else {
                if !label.is_empty() {
                    self.wrapped.extend(text::wrap(Line::from(prefix), width));
                }
                prefix = Span::raw("");
                0
            };
            let lines = value
                .split('\n')
                .flat_map(|s| {
                    text::wrap(
                        Line::from(Span::styled(s.to_owned(), theme::text())),
                        width - indent,
                    )
                })
                .collect();
            self.wrapped.extend(text::prefixed_styled(
                lines,
                prefix,
                Span::raw(" ".repeat(indent)),
            ));
        }
    }
}

fn argument_text(value: &Value) -> String {
    // Preserve line breaks in file bodies and multiline commands.
    if let Value::String(s) = value
        && s.contains('\n')
        && !s.chars().any(|c| c.is_control() && c != '\n')
    {
        return s.clone();
    }
    json_text(value)
}

fn json_text(value: &Value) -> String {
    let json = serde_json::to_string_pretty(value).expect("JSON value is serializable");
    // JSON leaves DEL and C1 controls unescaped. Show their literal codes.
    let terminal_control = |c| ('\u{7f}'..='\u{9f}').contains(&c);
    if !json.contains(terminal_control) {
        return json;
    }
    let mut output = String::new();
    for c in json.chars() {
        if terminal_control(c) {
            use std::fmt::Write;
            write!(output, "\\u{:04x}", c as u32).unwrap();
        } else {
            output.push(c);
        }
    }
    output
}

pub(super) fn draw(f: &mut Frame, prompt: &mut PermissionPrompt, lang: Lang, region: Rect) {
    if region.is_empty() {
        return;
    }
    let width = region.width.min(prompt.preferred_width);
    let padding = if width >= 40 {
        2
    } else {
        u16::from(width >= 24)
    };
    let body_width = width.saturating_sub(2 + 2 * padding);
    prompt.wrap(body_width.max(1));

    let button = |key, selected| {
        let label = i18n::text(lang, key);
        if selected {
            Span::styled(
                format!(" › {label} "),
                theme::selected().add_modifier(Modifier::REVERSED),
            )
        } else {
            Span::styled(format!("   {label} "), theme::muted())
        }
    };
    let allow = button(Key::AllowBadge, prompt.allow);
    let deny = button(Key::DenyBadge, !prompt.allow);
    let actions = if allow.width() + deny.width() < usize::from(body_width) {
        vec![Line::from(vec![allow, Span::raw(" "), deny])]
    } else {
        vec![Line::from(allow), Line::from(deny)]
    };

    let gap = u16::from(region.height >= 10);
    let action_rows = actions.len() as u16;
    let height = prompt.wrapped.len().min(12) as u16 + 2 + 2 * gap + action_rows;
    let dialog = view::centered(region, width, height);
    view::clear_modal_band(f, region, dialog);
    let title = format!(" {} ", i18n::text(lang, Key::PermissionTitle));
    let title_width = Span::raw(&title).width();
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .padding(Padding::horizontal(padding))
        .title(Span::styled(
            title,
            theme::warning().add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(dialog);
    let visible = inner.height.saturating_sub(2 * gap + action_rows);
    prompt.visible = usize::from(visible);
    let total = prompt.wrapped.len();
    prompt.scroll = prompt.scroll.min(total.saturating_sub(prompt.visible));
    if total > prompt.visible && visible > 0 {
        let position = format!(
            " PgUp/PgDn  {}–{}/{} ",
            prompt.scroll + 1,
            prompt.scroll + prompt.visible,
            total
        );
        let room = usize::from(width.saturating_sub(3)).saturating_sub(title_width);
        for hint in [position.as_str(), " PgUp/PgDn ", " Pg↕ "] {
            if Span::raw(hint).width() <= room {
                block = block.title(Line::styled(hint.to_owned(), theme::muted()).right_aligned());
                break;
            }
        }
    }

    let footer = i18n::text(lang, Key::PermissionFooter);
    for hint in [footer, "←→  Enter  Esc", "←→ Enter"] {
        if Span::raw(hint).width() + 4 <= usize::from(width) {
            block = block.title_bottom(Span::styled(format!(" {hint} "), theme::muted()));
            break;
        }
    }
    f.render_widget(block, dialog);
    let row = |y| Rect::new(inner.x, y, inner.width, 1);
    for (i, line) in prompt
        .wrapped
        .iter()
        .skip(prompt.scroll)
        .take(prompt.visible)
        .enumerate()
    {
        f.render_widget(line, row(inner.y + gap + i as u16));
    }
    let action_y = inner.bottom().saturating_sub(action_rows).max(inner.y);
    for (action, y) in actions.into_iter().zip(action_y..inner.bottom()) {
        f.render_widget(action, row(y));
    }
}
