//! The terminal pane: the shell's screen as its pty left it.

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Block, Paragraph},
};
use tui_term::widget::{Cursor, PseudoTerminal};

use super::sanitise;
use crate::app::{App, Pane};

impl App {
    /// Also resizes the shell to the pane, so it lays out for the space it is shown in.
    #[tracing::instrument(skip_all)]
    pub(super) fn render_terminal(&mut self, frame: &mut Frame, area: Rect) {
        let border = match self.pane {
            Pane::Terminal(_) => Style::new().cyan(),
            Pane::Files | Pane::Diff(_) => Style::new(),
        };
        let title = match &self.shell {
            Ok(shell) if shell.scrolled() > 0 => format!(" terminal [{} up] ", shell.scrolled()),
            _ => " terminal ".to_owned(),
        };
        let block = Block::bordered().title(title).border_style(border);
        self.shell_size = block.inner(area).as_size();
        match &mut self.shell {
            Ok(shell) => {
                if let Err(report) = shell.resize(self.shell_size) {
                    self.message = Some(report.format_current_context().to_string());
                }
                let parser = shell.parser();
                let screen = PseudoTerminal::new(parser.screen())
                    .block(block)
                    .cursor(Cursor::default().visibility(self.pane.is_typing()));
                frame.render_widget(screen, area);
            }
            Err(message) => {
                let text = Line::styled(sanitise(message.as_bytes()), Style::new().red());
                frame.render_widget(Paragraph::new(text).block(block), area);
            }
        }
    }
}
