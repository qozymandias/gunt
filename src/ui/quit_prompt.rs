//! The question asked before quitting while nvim holds unsaved buffers.

use std::{os::unix::ffi::OsStrExt, path::Path};

use ratatui::{
    Frame,
    layout::{Constraint, Rect},
    style::Style,
    text::Line,
    widgets::{Clear, Paragraph},
};

use super::{Outline, sanitise};
use crate::app::{App, QuitPrompt};

const KEYS: &str = "w write all  d discard and quit  r return";

impl App {
    pub(super) fn render_quit_prompt(&self, frame: &mut Frame, area: Rect) {
        let Some(prompt) = &self.quit_prompt else {
            return;
        };
        let lines = prompt.lines(self.repo.root(), usize::from(area.height.saturating_sub(2)));
        let width = lines.iter().map(Line::width).max().unwrap_or_default() + 4;
        let height = lines.len() + 2;
        let popup = area.centered(
            Constraint::Length(u16::try_from(width).unwrap_or(u16::MAX)),
            Constraint::Length(u16::try_from(height).unwrap_or(u16::MAX)),
        );
        let block = Outline::Focused.block(" Unsaved changes in nvim ");
        frame.render_widget(Clear, popup);
        frame.render_widget(Paragraph::new(lines).block(block), popup);
    }
}

impl QuitPrompt {
    /// At most `rows` lines: buffers relative to `root` when inside it, then any error, then the keys. Buffers
    /// that do not fit are counted on one line instead, so the error and keys stay visible.
    fn lines(&self, root: &Path, rows: usize) -> Vec<Line<'static>> {
        // An error from nvim can run to several lines; one is enough here.
        let error = self
            .error
            .iter()
            .map(|error| {
                let error = error.lines().collect::<Vec<_>>().join(" ");
                Line::styled(
                    format!(" {}", sanitise(error.as_bytes())),
                    Style::new().red(),
                )
            })
            .collect::<Vec<_>>();
        let room = rows.saturating_sub(error.len() + 2);
        let shown = if self.buffers.len() > room {
            room.saturating_sub(1)
        } else {
            self.buffers.len()
        };
        let buffers = self.buffers.iter().take(shown).map(|path| {
            let name = if path.as_os_str().is_empty() {
                "[No Name]".to_owned()
            } else {
                sanitise(
                    path.strip_prefix(root)
                        .unwrap_or(path)
                        .as_os_str()
                        .as_bytes(),
                )
            };
            Line::raw(format!(" {name}"))
        });
        let more = (shown < self.buffers.len() && room > 0)
            .then(|| Line::raw(format!(" ... and {} more", self.buffers.len() - shown)));
        let keys = Line::styled(format!(" {KEYS}"), Style::new().dark_gray());
        buffers
            .chain(more)
            .chain(error)
            .chain([Line::raw(""), keys])
            .collect()
    }
}
