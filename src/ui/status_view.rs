//! The unstaged and staged file lists, and the styling every left-column list shares.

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
    app::{App, Focus, Pane},
    git::{
        diff::Side,
        status::{Change, Entry},
    },
};

impl App {
    pub(super) fn render_list(&mut self, frame: &mut Frame, area: Rect, side: Side) {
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
        let list = self.left_list(Focus::Status(side), title, items);
        frame.render_stateful_widget(list, area, self.list_mut(side));
    }

    /// A list in the left column, highlighted while it is `focus` and has the keys.
    pub(super) fn left_list<'a>(
        &self,
        focus: Focus,
        title: String,
        items: Vec<ListItem<'a>>,
    ) -> List<'a> {
        let (border, highlight, symbol) = match self.focus == focus && self.pane == Pane::Files {
            true => (Style::new().cyan(), Style::new().reversed(), "> "),
            false => (Style::new(), Style::new().bold(), "  "),
        };
        List::new(items)
            .block(Block::bordered().title(title).border_style(border))
            .highlight_style(highlight)
            .highlight_symbol(symbol)
            .highlight_spacing(HighlightSpacing::Always)
    }
}

impl Entry {
    pub(super) fn item(&self, colour: Color) -> ListItem<'static> {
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
