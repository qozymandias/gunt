//! The log list: `HEAD`'s commits, or an open commit's files, or why they could not be read.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, ListItem, ListState},
};

use super::{sanitise, status_view::LeftList};
use crate::{
    app::{App, Listing, Lists},
    git::log::{Commit, Owner, Reach, Ref, RefKind},
};

impl App {
    /// `HEAD`'s commits, the open one selected, with a mark above each commit a branch down `HEAD`'s first parents
    /// starts at.
    #[tracing::instrument(skip_all)]
    pub(super) fn render_log(&mut self, frame: &mut Frame, area: Rect) {
        self.log.height = usize::from(Block::bordered().inner(area).height);
        let selected = self.log.state.selected();
        let (items, row) = match &self.log.history {
            _ if self.lists == Lists::Unread => (Vec::new(), None),
            Err(message) => (error_items(message), selected),
            Ok(history) if history.commits().is_empty() => (
                vec![ListItem::new(Line::styled(
                    "no commits yet",
                    Style::new().dark_gray(),
                ))],
                selected,
            ),
            Ok(history) => {
                let items = history.commits().iter().flat_map(|commit| {
                    let fork = history.fork(commit).map(|name| {
                        let mark = format!("-- {} --", sanitise(name.as_bytes()));
                        ListItem::new(Line::styled(mark, Style::new().dark_gray()))
                    });
                    fork.into_iter()
                        .chain([commit.item(history.reach(commit), history.owner(commit))])
                });
                let row = selected.map(|index| {
                    let commits = history.commits().iter().take(index + 1);
                    index
                        + commits
                            .filter(|commit| history.fork(commit).is_some())
                            .count()
                });
                (items.collect(), row)
            }
        };
        let title = match self.lists {
            Lists::Unread => " Log (loading) ",
            Lists::Read => " Log ",
        };
        let list = self.left_list(LeftList::Log, title.to_owned(), items);
        // `self.log.state` selects by commit, which the marks put on a later row, so it is drawn through a copy
        // selecting by row. Its offset is only ever set here, so it holds rows.
        let mut state = ListState::default()
            .with_offset(self.log.state.offset())
            .with_selected(row);
        frame.render_stateful_widget(list, area, &mut state);
        *self.log.state.offset_mut() = state.offset();
    }

    /// The open commit's files, titled with its abbreviated hash and subject.
    #[tracing::instrument(skip_all)]
    pub(super) fn render_commit_files(&mut self, frame: &mut Frame, area: Rect) {
        let Some(files) = &self.log.files else {
            return;
        };
        let loading = match files.changes {
            Listing::Reading(_) => " (loading)",
            Listing::Read(_) => "",
        };
        let title = format!(
            " {} {}{loading} ",
            files.commit.short,
            sanitise(files.commit.subject.as_bytes())
        );
        let items = match &files.changes {
            Listing::Reading(_) => Vec::new(),
            Listing::Read(Err(message)) => error_items(message),
            Listing::Read(Ok(changes)) => files
                .rows(self.view)
                .iter()
                .filter_map(|row| row.commit_item(&changes.files))
                .collect(),
        };
        let list = self.left_list(LeftList::CommitFiles, title, items);
        if let Some(files) = &mut self.log.files {
            files.list.height = usize::from(Block::bordered().inner(area).height);
            frame.render_stateful_widget(list, area, &mut files.list.state);
        }
    }
}

/// `message`, a line a row, in red.
fn error_items(message: &str) -> Vec<ListItem<'static>> {
    message
        .lines()
        .map(|line| ListItem::new(Line::styled(sanitise(line.as_bytes()), Style::new().red())))
        .collect()
}

impl Commit {
    /// Clear of the reach colours and of `HEAD`'s cyan, so a subject's colour never reads as a hash's or a label's.
    const BRANCH_COLOURS: [Color; 5] = [
        Color::Blue,
        Color::Magenta,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
    ];

    /// The hash coloured by `reach`, then the refs pointing at the commit as `git log --decorate` shows them, in
    /// its default colours, then the subject: plain on `HEAD`'s branch, dim on a main one, else in its branch's
    /// colour.
    fn item(&self, reach: Reach, owner: Owner) -> ListItem<'static> {
        let dim = Style::new().dark_gray();
        let hash = Span::styled(format!("{} ", self.short), reach.colour());
        let labels = self.refs.iter().enumerate().flat_map(|(index, label)| {
            let separator = (index > 0).then(|| Span::styled(", ", dim));
            separator.into_iter().chain(label.spans())
        });
        let decoration = (!self.refs.is_empty()).then(|| {
            std::iter::once(Span::styled("(", dim))
                .chain(labels)
                .chain([Span::styled(") ", dim)])
        });
        let subject = match owner {
            Owner::Head => Style::new(),
            Owner::Base => dim,
            Owner::Branch(slot) => {
                Style::new().fg(Self::BRANCH_COLOURS[slot % Self::BRANCH_COLOURS.len()])
            }
        };
        let spans = std::iter::once(hash)
            .chain(decoration.into_iter().flatten())
            .chain([Span::styled(sanitise(self.subject.as_bytes()), subject)]);
        ListItem::new(Line::from(spans.collect::<Vec<_>>()))
    }
}

impl Reach {
    /// As lazygit colours hashes.
    fn colour(self) -> Color {
        match self {
            Self::Merged => Color::Green,
            Self::Pushed => Color::Yellow,
            Self::Local => Color::Red,
        }
    }
}

impl Ref {
    /// Bold, in git's default `color.decorate.*` colours: the branch `HEAD` is on after a cyan `HEAD -> `.
    fn spans(&self) -> Vec<Span<'static>> {
        let name = sanitise(self.name.as_bytes());
        let bold = |colour: Color| Style::new().fg(colour).bold();
        match self.kind {
            RefKind::Head if self.name == "HEAD" => vec![Span::styled(name, bold(Color::Cyan))],
            RefKind::Head => vec![
                Span::styled("HEAD -> ", bold(Color::Cyan)),
                Span::styled(name, bold(Color::Green)),
            ],
            RefKind::Branch => vec![Span::styled(name, bold(Color::Green))],
            RefKind::Remote => vec![Span::styled(name, bold(Color::Red))],
            RefKind::Tag => vec![Span::styled(format!("tag: {name}"), bold(Color::Yellow))],
        }
    }
}
