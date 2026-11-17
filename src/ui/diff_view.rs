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
    app::{App, Focus, Pane},
    git::{
        diff::{Content, DiffLine, FileDiff, Hunk, LineKind, Newline},
        status::Change,
    },
};

impl App {
    pub(super) fn render_diff(&mut self, frame: &mut Frame, area: Rect) {
        let selected = match self.focus {
            Focus::Status(side) => self.selected().map(|entry| (side.name(), entry)),
            Focus::Log => self
                .log
                .files
                .as_ref()
                .and_then(|files| Some((files.commit.short.as_str(), files.selected()?))),
        };
        let title = selected.map_or_else(
            || " Diff ".to_owned(),
            |(label, entry)| format!(" {label}: {} ", sanitise(entry.path.as_os_str().as_bytes())),
        );
        let (border, selected) = match self.pane {
            Pane::Diff => (Style::new().cyan(), Style::new().cyan().reversed()),
            Pane::Files | Pane::Terminal(_) => (Style::new(), Style::new().cyan().bold()),
        };
        let rows = match &self.diff {
            None => vec![],
            Some(Err(message)) => message
                .lines()
                .map(|line| Line::styled(sanitise(line.as_bytes()), Style::new().red()))
                .collect(),
            Some(Ok(diff)) => self
                .origin()
                .into_iter()
                .chain(diff.rows(self.hunk, selected))
                .collect(),
        };
        let block = Block::bordered().title(title).border_style(border);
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

    /// Scrolls the diff so the selected hunk's header is the top row; drawing clamps it to the last page.
    pub(crate) fn scroll_to_hunk(&mut self) {
        if let Some(Ok(diff)) = &self.diff {
            self.diff_scroll = usize::from(self.origin().is_some()) + diff.hunk_row(self.hunk);
        }
    }

    /// The row above a rename's diff naming the path it came from.
    fn origin(&self) -> Option<Line<'static>> {
        match &self.selected()?.change {
            Change::Renamed { from } => Some(Line::styled(
                format!("renamed from {}", sanitise(from.as_os_str().as_bytes())),
                Style::new().cyan(),
            )),
            _ => None,
        }
    }
}

impl FileDiff {
    /// The diff as rows, with hunk `selected`'s header drawn in `highlight`.
    fn rows(&self, selected: usize, highlight: Style) -> Vec<Line<'static>> {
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
                .enumerate()
                .flat_map(|(index, hunk)| {
                    let style = match index == selected {
                        true => highlight,
                        false => Style::new().cyan(),
                    };
                    let header = Line::styled(hunk.header(), style);
                    iter::once(header).chain(hunk.lines().iter().flat_map(DiffLine::rows))
                })
                .collect(),
        };
        mode.chain(body).collect()
    }

    /// The row of hunk `index`'s header in `rows`.
    fn hunk_row(&self, index: usize) -> usize {
        let above = self.hunks().iter().take(index).map(Hunk::row_count);
        usize::from(self.mode.is_some()) + above.sum::<usize>()
    }
}

impl Hunk {
    /// Rows `FileDiff::rows` draws for this hunk: its header, its lines and their missing-newline markers.
    fn row_count(&self) -> usize {
        let lines = self.lines().iter();
        1 + lines
            .map(|line| 1 + usize::from(line.newline == Newline::Missing))
            .sum::<usize>()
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
