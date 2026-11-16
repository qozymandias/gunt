//! The selected file's diff, as plain coloured text.

use std::{iter, os::unix::ffi::OsStrExt};

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Block, Paragraph},
};

use super::sanitise;
use crate::{
    app::App,
    git::{
        diff::{Content, DiffLine, FileDiff, LineKind, Newline},
        status::Change,
    },
};

impl App {
    pub(super) fn render_diff(&mut self, frame: &mut Frame, area: Rect) {
        let title = self.selected().map_or_else(
            || " Diff ".to_owned(),
            |entry| {
                format!(
                    " {}: {} ",
                    self.focus.name(),
                    sanitise(entry.path.as_os_str().as_bytes())
                )
            },
        );
        let rows = match &self.diff {
            None => vec![],
            Some(Err(message)) => message
                .lines()
                .map(|line| Line::styled(sanitise(line.as_bytes()), Style::new().red()))
                .collect(),
            Some(Ok(diff)) => {
                let origin = match self.selected().map(|entry| &entry.change) {
                    Some(Change::Renamed { from }) => Some(Line::styled(
                        format!("renamed from {}", sanitise(from.as_os_str().as_bytes())),
                        Style::new().cyan(),
                    )),
                    _ => None,
                };
                origin.into_iter().chain(diff.rows()).collect()
            }
        };
        let block = Block::bordered().title(title);
        self.diff_height = usize::from(block.inner(area).height);
        self.diff_rows = rows.len();
        // The diff may have shrunk since the last scroll, on refresh or resize.
        self.diff_scroll = self
            .diff_scroll
            .min(self.diff_rows.saturating_sub(self.diff_height));
        // Sliced here rather than with Paragraph::scroll, whose u16 offset cannot reach past row 65535.
        let visible = rows
            .into_iter()
            .skip(self.diff_scroll)
            .take(self.diff_height)
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(visible).block(block), area);
    }
}

impl FileDiff {
    fn rows(&self) -> Vec<Line<'static>> {
        let dim = Style::new().dark_gray();
        let mode = self.mode.iter().map(|mode| {
            Line::styled(
                format!("mode {} -> {}", mode.old, mode.new),
                Style::new().cyan(),
            )
        });
        let body = match &self.content {
            Content::Binary => vec![Line::styled("binary file", dim)],
            Content::Text(hunks) if hunks.is_empty() && self.mode.is_none() => {
                vec![Line::styled("no content changes", dim)]
            }
            Content::Text(hunks) => hunks
                .iter()
                .flat_map(|hunk| {
                    let header = Line::styled(hunk.header(), Style::new().cyan());
                    iter::once(header).chain(hunk.lines().iter().flat_map(DiffLine::rows))
                })
                .collect(),
        };
        mode.chain(body).collect()
    }
}

impl DiffLine {
    fn rows(&self) -> impl Iterator<Item = Line<'static>> {
        let (prefix, style) = match self.kind {
            LineKind::Context => (' ', Style::new()),
            LineKind::Added => ('+', Style::new().green()),
            LineKind::Removed => ('-', Style::new().red()),
        };
        // A CRLF file would otherwise show a replacement character at the end of every line.
        let content = self.content.strip_suffix(b"\r").unwrap_or(&self.content);
        let text = Line::styled(format!("{prefix}{}", sanitise(content)), style);
        let marker = (self.newline == Newline::Missing)
            .then(|| Line::styled("\\ No newline at end of file", Style::new().dark_gray()));
        iter::once(text).chain(marker)
    }
}
