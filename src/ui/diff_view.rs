//! The selected file's or directory's diff, as plain coloured text.

use std::{iter, os::unix::ffi::OsStrExt};

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Paragraph},
};

use super::sanitise;
use crate::{
    app::{App, Diff, Focus, Pane, Section},
    git::{
        diff::{Content, DiffLine, FileDiff, Hunk, LineKind, Newline, Side},
        status::{Change, Entry},
    },
};

impl App {
    #[tracing::instrument(skip_all)]
    pub(super) fn render_diff(&mut self, frame: &mut Frame, area: Rect) {
        let title = self.diff_title();
        let (border, selected) = match self.pane {
            Pane::Diff => (Style::new().cyan(), Style::new().cyan().reversed()),
            Pane::Files | Pane::Terminal(_) => (Style::new(), Style::new().cyan().bold()),
        };
        let rows = match &self.diff {
            Diff::File(sections) => sections
                .iter()
                .scan(0, |first, section| {
                    let local = self.hunk.checked_sub(*first);
                    *first += section.hunks().len();
                    Some(
                        section
                            .lead(self.entry_of(section), sections.len())
                            .into_iter()
                            .chain(section.body(local, selected)),
                    )
                })
                .flatten()
                .collect::<Vec<_>>(),
            Diff::Dir { files, .. } => files
                .iter()
                .flat_map(|(file, sections)| {
                    let mut header = file.code();
                    header.push(Span::raw(" "));
                    header.push(Span::styled(
                        sanitise(file.path.as_os_str().as_bytes()),
                        Style::new().bold(),
                    ));
                    let diffs = sections.iter().flat_map(|section| {
                        let entry = section.side.and_then(|side| file.side(side));
                        section
                            .lead(entry, sections.len())
                            .into_iter()
                            .chain(section.body(None, selected))
                    });
                    iter::once(Line::from(header)).chain(diffs)
                })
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

    /// `<sides>: <path>` for a file, `<commit>: <path>` for an open commit's file, `<dir>/ (<n> files)` for a
    /// directory.
    fn diff_title(&self) -> String {
        if self.diff_load.is_pending() {
            return " Diff (loading) ".to_owned();
        }
        let sections = match &self.diff {
            Diff::Dir { path, files } => {
                let noun = match files.len() {
                    1 => "file",
                    _ => "files",
                };
                let path = sanitise(path.as_os_str().as_bytes());
                return format!(" {path}/ ({} {noun}) ", files.len());
            }
            Diff::File(sections) => sections,
        };
        let label = match self.focus {
            Focus::Files => Some(
                sections
                    .iter()
                    .filter_map(|section| section.side.map(Side::name))
                    .collect::<Vec<_>>()
                    .join(" + "),
            ),
            Focus::Log => self
                .log
                .files
                .as_ref()
                .map(|files| files.commit.short.clone()),
        };
        let path = sections.first().and_then(|section| self.entry_of(section));
        match label.zip(path) {
            Some((label, entry)) => {
                format!(" {label}: {} ", sanitise(entry.path.as_os_str().as_bytes()))
            }
            None => " Diff ".to_owned(),
        }
    }

    /// Scrolls the diff so the selected hunk's header is the top row; drawing clamps it to the last page.
    pub(crate) fn scroll_to_hunk(&mut self) {
        let sections = self.sections();
        let row = sections
            .iter()
            .scan((0, 0), |(first, above), section| {
                let count = section.hunks().len();
                let lead = section.lead(self.entry_of(section), sections.len()).len();
                let row = match (&section.diff, self.hunk.checked_sub(*first)) {
                    (Ok(diff), Some(local)) if local < count => {
                        Some(*above + lead + diff.hunk_row(local))
                    }
                    _ => None,
                };
                *first += count;
                *above += lead + section.body(None, Style::new()).len();
                Some(row)
            })
            .flatten()
            .next();
        if let Some(row) = row {
            self.diff_scroll = row;
        }
    }

    /// The entry a section diffs: the selected file's on its side, or the open commit's selected file.
    fn entry_of(&self, section: &Section) -> Option<&Entry> {
        // The diff shown is the last one read, which the current selection need not match until the pending one is.
        if self.diff_load.is_pending() {
            return None;
        }
        match section.side {
            Some(side) => self.selected()?.side(side),
            None => self.log.files.as_ref()?.selected(),
        }
    }
}

impl Section {
    /// The rows above its diff, for `entry`: its side when it is one of `count` stacked sections, and the path a
    /// rename came from.
    fn lead(&self, entry: Option<&Entry>, count: usize) -> Vec<Line<'static>> {
        let header = self
            .side
            .filter(|_| count > 1)
            .map(|side| Line::styled(side.name().to_lowercase(), Style::new().magenta().bold()));
        let origin = entry.and_then(|entry| match &entry.change {
            Change::Renamed { from } => Some(Line::styled(
                format!("renamed from {}", sanitise(from.as_os_str().as_bytes())),
                Style::new().cyan(),
            )),
            _ => None,
        });
        header.into_iter().chain(origin).collect()
    }

    /// The diff as rows with the header of its hunk `selected` drawn in `highlight`, or why it failed.
    fn body(&self, selected: Option<usize>, highlight: Style) -> Vec<Line<'static>> {
        match &self.diff {
            Err(message) => message
                .lines()
                .map(|line| Line::styled(sanitise(line.as_bytes()), Style::new().red()))
                .collect(),
            Ok(diff) => diff.rows(selected, highlight),
        }
    }
}

impl FileDiff {
    /// The diff as rows, with hunk `selected`'s header drawn in `highlight`.
    fn rows(&self, selected: Option<usize>, highlight: Style) -> Vec<Line<'static>> {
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
                    let style = match Some(index) == selected {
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
