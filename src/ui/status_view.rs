//! The unstaged and staged file lists.

use std::os::unix::ffi::OsStrExt;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, HighlightSpacing, List, ListItem},
};

use super::sanitise;
use crate::{
    app::{App, Pane},
    git::{
        diff::Side,
        status::{Change, Entry},
    },
};

impl App {
    pub(super) fn render_list(&mut self, frame: &mut Frame, area: Rect, side: Side) {
        let focused = self.focus == side && self.pane == Pane::Files;
        let entries = self.entries(side);
        let title = format!(" {} ({}) ", side.name(), entries.len());
        let colour = match side {
            Side::Unstaged => Color::Red,
            Side::Staged => Color::Green,
        };
        let items = entries
            .iter()
            .map(|entry| entry.item(colour))
            .collect::<Vec<_>>();
        let (border, highlight, symbol) = match focused {
            true => (Style::new().cyan(), Style::new().reversed(), "> "),
            false => (Style::new(), Style::new().bold(), "  "),
        };
        let list = List::new(items)
            .block(Block::bordered().title(title).border_style(border))
            .highlight_style(highlight)
            .highlight_symbol(symbol)
            .highlight_spacing(HighlightSpacing::Always);
        frame.render_stateful_widget(list, area, self.list_mut(side));
    }
}

impl Entry {
    fn item(&self, colour: Color) -> ListItem<'static> {
        let path = sanitise(self.path.as_os_str().as_bytes());
        let label = match &self.change {
            Change::Renamed { from } | Change::Copied { from } => {
                format!("{} -> {path}", sanitise(from.as_os_str().as_bytes()))
            }
            _ => path,
        };
        let code = Span::styled(format!("{:<2} ", self.change.code()), colour);
        ListItem::new(Line::from(vec![code, Span::raw(label)]))
    }
}
