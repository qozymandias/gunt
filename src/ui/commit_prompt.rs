//! The one-line commit message prompt.

use ratatui::{
    Frame,
    layout::{Constraint, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Clear, Paragraph},
};

use super::{Outline, sanitise};
use crate::app::App;

const KEYS: &str = "enter commit  esc cancel";

impl App {
    /// Draws the prompt centred over `area`, with the terminal's cursor after the message. A message wider than
    /// the prompt shows its end.
    pub(super) fn render_commit_prompt(&self, frame: &mut Frame, area: Rect) {
        if !self.commit_prompt.open {
            return;
        }
        let popup = area.centered(
            Constraint::Length(area.width.saturating_sub(4).min(72)),
            Constraint::Length(5),
        );
        let block = Outline::Focused.block(" Commit message ");
        let inner = block.inner(popup);
        // A column for the space before the message and one for the cursor after it.
        let room = usize::from(inner.width.saturating_sub(2));
        let message = sanitise(self.commit_prompt.draft.as_bytes());
        let (shown, width) = message
            .chars()
            .rev()
            .scan(0, |width, ch| {
                *width += Span::raw(ch.to_string()).width();
                (*width <= room).then_some((ch, *width))
            })
            .fold((Vec::new(), 0), |(mut shown, _), (ch, width)| {
                shown.push(ch);
                (shown, width)
            });
        let shown = shown.into_iter().rev().collect::<String>();
        let lines = vec![
            Line::raw(format!(" {shown}")),
            Line::raw(""),
            Line::styled(format!(" {KEYS}"), Style::new().dark_gray()),
        ];
        frame.render_widget(Clear, popup);
        frame.render_widget(Paragraph::new(lines).block(block), popup);
        frame.set_cursor_position((
            inner.x + 1 + u16::try_from(width).unwrap_or(u16::MAX),
            inner.y,
        ));
    }
}
