//! The log list: `HEAD`'s commits, or an open commit's files, or why they could not be read.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, ListItem},
};

use super::sanitise;
use crate::{
    app::{App, Focus},
    git::log::Commit,
};

impl App {
    #[tracing::instrument(skip_all)]
    pub(super) fn render_log(&mut self, frame: &mut Frame, area: Rect) {
        self.log.height = usize::from(Block::bordered().inner(area).height);
        if self.log.files.is_some() {
            return self.render_commit_files(frame, area);
        }
        let items = match &self.log.history {
            Err(message) => error_items(message),
            Ok(history) if history.commits().is_empty() => {
                vec![ListItem::new(Line::styled(
                    "no commits yet",
                    Style::new().dark_gray(),
                ))]
            }
            Ok(history) => history.commits().iter().map(Commit::item).collect(),
        };
        let list = self.left_list(Focus::Log, " Log ".to_owned(), items);
        frame.render_stateful_widget(list, area, &mut self.log.state);
    }

    /// The open commit's files, titled with its abbreviated hash and subject.
    fn render_commit_files(&mut self, frame: &mut Frame, area: Rect) {
        let Some(files) = &self.log.files else {
            return;
        };
        let title = format!(
            " {} {} ",
            files.commit.short,
            sanitise(files.commit.subject.as_bytes())
        );
        let items = match &files.changes {
            Err(message) => error_items(message),
            Ok(changes) => changes
                .files
                .iter()
                .map(|entry| entry.item(Color::Yellow))
                .collect(),
        };
        let list = self.left_list(Focus::Log, title, items);
        if let Some(files) = &mut self.log.files {
            frame.render_stateful_widget(list, area, &mut files.state);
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
    fn item(&self) -> ListItem<'static> {
        let short = Span::styled(format!("{} ", self.short), Color::Yellow);
        ListItem::new(Line::from(vec![
            short,
            Span::raw(sanitise(self.subject.as_bytes())),
        ]))
    }
}
