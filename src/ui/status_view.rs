//! The Files list, and the styling every left-column list shares.

use std::{os::unix::ffi::OsStrExt, path::Path};

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, HighlightSpacing, List, ListItem},
};

use super::{Outline, sanitise};
use crate::{
    app::{App, Focus, Lists, Pane},
    git::status::{Change, Entry, File},
    tree::{Fold, Node, Row},
};

impl App {
    #[tracing::instrument(skip_all)]
    pub(super) fn render_files(&mut self, frame: &mut Frame, area: Rect) {
        let files = &self.status.files;
        let title = match self.lists {
            Lists::Unread => " Files (loading) ".to_owned(),
            Lists::Read => format!(" Files ({}) ", files.len()),
        };
        let items = self
            .rows()
            .iter()
            .filter_map(|row| row.item(files))
            .collect::<Vec<_>>();
        let list = self.left_list(LeftList::Files, title, items);
        self.files.height = usize::from(Block::bordered().inner(area).height);
        frame.render_stateful_widget(list, area, &mut self.files.state);
    }

    /// `list`, a list in the left column, highlighted while it has the keys.
    pub(super) fn left_list<'a>(
        &self,
        list: LeftList,
        title: String,
        items: Vec<ListItem<'a>>,
    ) -> List<'a> {
        let open = self.log.files.is_some();
        let keys = self.pane == Pane::Files
            && match list {
                LeftList::Files => self.focus == Focus::Files,
                LeftList::Log => self.focus == Focus::Log && !open,
                LeftList::CommitFiles => self.focus == Focus::Log && open,
            };
        let (outline, highlight, symbol) = match keys {
            true => (Outline::Focused, Style::new().reversed(), "> "),
            false => (Outline::Unfocused, Style::new().bold(), "  "),
        };
        List::new(items)
            .block(self.outline(outline).block(title))
            .highlight_style(highlight)
            .highlight_symbol(symbol)
            .highlight_spacing(HighlightSpacing::Always)
    }
}

/// A list in the left column.
#[derive(Clone, Copy)]
pub(super) enum LeftList {
    Files,
    /// `HEAD`'s commits.
    Log,
    /// The open commit's files.
    CommitFiles,
}

impl Row {
    /// `files` being the list the row was built from.
    fn item(&self, files: &[File]) -> Option<ListItem<'static>> {
        let spans = match &self.node {
            Node::Dir { path, fold } => {
                let colour = File::colour_of(files.iter().filter(|file| file.is_under(path)));
                vec![Span::styled(
                    format!("{} {}", fold.glyph(), self.label()),
                    colour,
                )]
            }
            Node::File(index) => files.get(*index)?.spans(self.label()),
        };
        Some(self.indented(spans))
    }

    /// `entries` being the open commit's files the row was built from; a file's status letter in yellow.
    pub(super) fn commit_item(&self, entries: &[Entry]) -> Option<ListItem<'static>> {
        let spans = match &self.node {
            Node::Dir { fold, .. } => vec![Span::raw(format!("{} {}", fold.glyph(), self.label()))],
            Node::File(index) => entries.get(*index)?.spans(self.label(), Color::Yellow),
        };
        Some(self.indented(spans))
    }

    fn label(&self) -> String {
        sanitise(self.name.as_os_str().as_bytes())
    }

    /// `spans` after the row's indent.
    fn indented(&self, spans: Vec<Span<'static>>) -> ListItem<'static> {
        let indent = Span::raw("  ".repeat(self.depth));
        ListItem::new(Line::from([vec![indent], spans].concat()))
    }
}

impl Fold {
    fn glyph(self) -> char {
        match self {
            Self::Expanded => '\u{25be}',
            Self::Collapsed => '\u{25b8}',
        }
    }
}

impl File {
    /// Its two-character code, then `name` (`<from> -> <name>` for a staged rename or copy), green when it has
    /// no unstaged change.
    fn spans(&self, name: String) -> Vec<Span<'static>> {
        let label = match self.staged.as_ref().map(|entry| &entry.change) {
            Some(Change::Renamed { from } | Change::Copied { from }) => {
                format!("{} -> {name}", sanitise(from.as_os_str().as_bytes()))
            }
            _ => name,
        };
        let mut spans = self.code();
        spans.push(Span::raw(" "));
        spans.push(Span::styled(label, Self::colour_of([self])));
        spans
    }

    /// The staged change's letter in green and the unstaged one's in red, a space for a side without one; `??`
    /// for an untracked file with nothing staged, and a conflict's code, in red.
    pub(super) fn code(&self) -> Vec<Span<'static>> {
        let letter = |entry: &Option<Entry>, colour: Color| match entry {
            Some(entry) => Span::styled(entry.change.code(), colour),
            None => Span::raw(" "),
        };
        match (
            &self.staged,
            self.unstaged.as_ref().map(|entry| &entry.change),
        ) {
            (None, Some(Change::Untracked)) => vec![Span::styled("??", Color::Red)],
            (_, Some(Change::Unmerged(conflict))) => {
                vec![Span::styled(conflict.code(), Color::Red)]
            }
            (staged, _) => vec![
                letter(staged, Color::Green),
                letter(&self.unstaged, Color::Red),
            ],
        }
    }

    /// Green when none of `files` has an unstaged change, else red.
    fn colour_of<'a>(files: impl IntoIterator<Item = &'a Self>) -> Color {
        match files.into_iter().any(|file| file.unstaged.is_some()) {
            true => Color::Red,
            false => Color::Green,
        }
    }

    /// Whether it is under the directory at `dir`. A file may share a directory's path, and is not under it.
    pub(crate) fn is_under(&self, dir: &Path) -> bool {
        self.path != dir && self.path.starts_with(dir)
    }
}

impl Entry {
    /// Its status code, then `name`, or `<from> -> <name>` for a rename or copy.
    fn spans(&self, name: String, colour: Color) -> Vec<Span<'static>> {
        let label = match &self.change {
            Change::Renamed { from } | Change::Copied { from } => {
                format!("{} -> {name}", sanitise(from.as_os_str().as_bytes()))
            }
            _ => name,
        };
        let code = Span::styled(format!("{:<2} ", self.change.code()), colour);
        vec![code, Span::raw(label)]
    }
}
