//! The selected file's or directory's diff: plain coloured text, or highlighted as nvim draws it once nvim has.

use std::{
    iter, mem,
    ops::{Range, RangeInclusive},
    os::unix::ffi::OsStrExt,
};

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
};

use super::{Outline, Sanitiser, sanitise};
use crate::{
    app::{Action, App, Diff, DirFile, Focus, Pane, Section, Select},
    git::{
        diff::{Content, DiffLine, FileDiff, Hunk, LineKind, Newline, Side},
        status::{Change, Entry},
    },
    nvim::{self, Code, Rgb, Theme},
    paint::SectionPaint,
};

/// A section's highlighting and the theme to draw it in.
type Painted<'a> = Option<(&'a Theme, &'a SectionPaint)>;

impl App {
    #[tracing::instrument(skip_all)]
    pub(super) fn render_diff(&mut self, frame: &mut Frame, area: Rect) {
        let title = self.diff_title();
        let (outline, selected) = match self.pane {
            Pane::Diff(_) => (Outline::Focused, Style::new().reversed()),
            Pane::Files | Pane::Terminal(_) => (Outline::Unfocused, Style::new().bold()),
        };
        let lines = match self.pane {
            Pane::Diff(select @ Select::Lines { line, .. }) => {
                Some((select.range(self.hunk), (self.hunk, line)))
            }
            _ => None,
        };
        let painted = |index: usize| {
            let paint = self.paint.as_ref()?;
            Some((&paint.theme, paint.sections.get(index)?))
        };
        let base = self
            .paint
            .as_ref()
            .map_or(Style::new(), |paint| paint.theme.base());
        let block = self.outline(outline).block(title).style(base);
        let inner = block.inner(area);
        let rows = match (&self.refusal, &self.diff) {
            (Some(refusal), _) => refusal
                .output
                .lines()
                .flat_map(|line| wrap(&sanitise(line.as_bytes()), usize::from(inner.width)))
                .map(Line::raw)
                .collect(),
            (None, Diff::File { sections, .. }) => sections
                .iter()
                .enumerate()
                .scan(0, |first, (index, section)| {
                    let start = *first;
                    let local = self.hunk.checked_sub(start);
                    *first += section.hunks().len();
                    let marks = lines
                        .as_ref()
                        .filter(|_| (start..*first).contains(&self.hunk))
                        .map(|(range, cursor)| Marks::new(range, *cursor, start));
                    Some(
                        section
                            .lead(self.entry_of(section), sections.len())
                            .into_iter()
                            .chain(section.body(
                                local,
                                selected,
                                marks.as_ref(),
                                painted(index),
                                section.tint(sections.len()),
                            )),
                    )
                })
                .flatten()
                .collect::<Vec<_>>(),
            (None, Diff::Dir { files, .. }) => files
                .iter()
                .scan(0, |first, (file, sections)| {
                    let start = *first;
                    *first += sections.len();
                    Some((start, file, sections))
                })
                .flat_map(|(start, file, sections)| {
                    let mut header = file.code();
                    header.push(Span::raw(" "));
                    header.push(Span::styled(
                        sanitise(file.path().as_os_str().as_bytes()),
                        Style::new().bold(),
                    ));
                    if self.unhighlighted(start..start + sections.len()) {
                        header.push(Span::styled(" (no highlighter)", Style::new().dim()));
                    }
                    let diffs = sections
                        .iter()
                        .enumerate()
                        .flat_map(move |(index, section)| {
                            section
                                .lead(file.entry(section), sections.len())
                                .into_iter()
                                .chain(section.body(
                                    None,
                                    selected,
                                    None,
                                    painted(start + index),
                                    section.tint(sections.len()),
                                ))
                        });
                    iter::once(Line::from(header)).chain(diffs)
                })
                .collect(),
        };
        self.diff_height = usize::from(inner.height);
        self.diff_rows = rows.len();
        // A shorter pane, on resize, can leave the line cursor below the view.
        if self.refusal.is_none() {
            self.scroll_to_line();
        }
        // The diff may have shrunk since the last scroll, on refresh or resize.
        self.diff_scroll = self
            .diff_scroll
            .min(self.diff_rows.saturating_sub(self.diff_height));
        let visible = rows
            .into_iter()
            .skip(self.diff_scroll)
            .take(self.diff_height)
            .collect::<Vec<_>>();
        let block = match self.diff_scroll + self.diff_height < self.diff_rows {
            true => block.title_bottom(Line::from(" \u{25bc} ").centered()),
            false => block,
        };
        frame.render_widget(block, area);
        // Text rather than Paragraph, which styles only a line's text: a changed line's background fills its row.
        frame.render_widget(Text::from(visible), inner);
    }

    /// `<sides>: <path>` for a file, `<commit>: <path>` for an open commit's file, `<dir>/ (<n> files)` for a
    /// directory.
    fn diff_title(&self) -> String {
        if let Some(refusal) = &self.refusal {
            return match refusal.of {
                Action::Commit => " Commit refused ",
                Action::Push => " Push refused ",
            }
            .to_owned();
        }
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
            Diff::File { sections, .. } => sections,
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
        let plain = match self.unhighlighted(0..sections.len()) {
            true => " (no highlighter)",
            false => "",
        };
        match label.zip(path) {
            Some((label, entry)) => {
                let path = sanitise(entry.path.as_os_str().as_bytes());
                format!(" {label}: {path}{plain} ")
            }
            None => " Diff ".to_owned(),
        }
    }

    /// Whether the painted sections at `sections` include one whose filetype has no highlighter.
    fn unhighlighted(&self, sections: Range<usize>) -> bool {
        self.paint.as_ref().is_some_and(|paint| {
            paint
                .sections
                .get(sections)
                .is_some_and(|sections| sections.iter().any(|section| section.plain))
        })
    }

    /// Scrolls the diff so the selected hunk's header is the top row; drawing clamps it to the last page.
    pub(crate) fn scroll_to_hunk(&mut self) {
        if let Some(row) = self.hunk_top() {
            self.diff_scroll = row;
        }
    }

    /// Scrolls the diff the least that brings the line cursor's row into view.
    pub(crate) fn scroll_to_line(&mut self) {
        let Pane::Diff(Select::Lines { line, .. }) = self.pane else {
            return;
        };
        let row = self.hunks().nth(self.hunk).zip(self.hunk_top());
        let Some(row) = row.map(|(hunk, top)| top + hunk.line_row(line)) else {
            return;
        };
        let height = self.diff_height.max(1);
        self.diff_scroll = self
            .diff_scroll
            .clamp((row + 1).saturating_sub(height), row);
    }

    /// The row of the selected hunk's header among the diff's rows.
    fn hunk_top(&self) -> Option<usize> {
        let sections = self.sections();
        sections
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
                *above += lead
                    + section
                        .body(None, Style::new(), None, None, Tint::ByChange)
                        .len();
                Some(row)
            })
            .flatten()
            .next()
    }

    /// The entry a section diffs: the selected file's on its side, or the open commit's selected file.
    fn entry_of(&self, section: &Section) -> Option<&Entry> {
        // The diff shown is the last one read, which the current selection need not match until the pending one is.
        if self.diff_load.is_pending() {
            return None;
        }
        match section.side {
            Some(side) => self.selected()?.side(side),
            None => self.commit_file(),
        }
    }
}

impl DirFile {
    /// Its status code: a worktree file's two letters, or a commit file's in yellow.
    fn code(&self) -> Vec<Span<'static>> {
        match self {
            Self::Worktree(file) => file.code(),
            Self::Commit(entry) => vec![Span::styled(
                format!("{:<2}", entry.change.code()),
                Color::Yellow,
            )],
        }
    }
}

impl Section {
    /// The rows above its diff, for `entry`: its side when it is one of `count` stacked sections, and the path a
    /// rename came from.
    fn lead(&self, entry: Option<&Entry>, count: usize) -> Vec<Line<'static>> {
        let colour = match self.tint(count) {
            Tint::ByChange => Color::Magenta,
            Tint::Staged => Color::Yellow,
        };
        let header = self
            .side
            .filter(|_| count > 1)
            .map(|side| Line::styled(side.name().to_lowercase(), Style::new().fg(colour).bold()));
        let origin = entry.and_then(|entry| match &entry.change {
            Change::Renamed { from } => Some(Line::styled(
                format!("renamed from {}", sanitise(from.as_os_str().as_bytes())),
                Style::new().cyan(),
            )),
            _ => None,
        });
        header.into_iter().chain(origin).collect()
    }

    /// The diff as rows with the header of its hunk `selected` patched with `highlight`, a line selection's `marks`
    /// and its highlighting, or why it failed.
    fn body(
        &self,
        selected: Option<usize>,
        highlight: Style,
        marks: Option<&Marks>,
        painted: Painted,
        tint: Tint,
    ) -> Vec<Line<'static>> {
        match &self.diff {
            Err(message) => message
                .lines()
                .map(|line| Line::styled(sanitise(line.as_bytes()), Style::new().red()))
                .collect(),
            Ok(diff) => diff.rows(
                selected,
                highlight,
                marks,
                painted,
                self.snapshots.code(),
                tint,
            ),
        }
    }

    /// Yellow for the staged one of `count` stacked sections, telling it from the unstaged one.
    fn tint(&self, count: usize) -> Tint {
        match (self.side, count > 1) {
            (Some(Side::Staged), true) => Tint::Staged,
            _ => Tint::ByChange,
        }
    }
}

#[derive(Clone, Copy)]
enum Tint {
    ByChange,
    Staged,
}

impl Tint {
    fn background(self, rgb: Rgb) -> Color {
        match self {
            Self::ByChange => Color::from(rgb),
            Self::Staged => Color::from(rgb.yellowed()),
        }
    }
}

impl Rgb {
    fn yellowed(self) -> Self {
        let [_, red, green, blue] = self.0.to_be_bytes();
        let quarter_to = |from: u8, to: u8| {
            from.saturating_add(to.saturating_sub(from) / 4)
                .saturating_sub(from.saturating_sub(to) / 4)
        };
        Self(u32::from_be_bytes([
            0,
            quarter_to(red, 0xff),
            quarter_to(green, 0xff),
            quarter_to(blue, 0),
        ]))
    }
}

/// How a line selection marks a line.
#[derive(Clone, Copy)]
enum Mark {
    Outside,
    Range,
    Cursor,
}

/// A line selection as one section draws it, in hunk and line positions within the section.
struct Marks {
    range: RangeInclusive<(usize, usize)>,
    cursor: (usize, usize),
}

impl Marks {
    /// `range` and `cursor`, positioned across the file's sections, for the section whose first hunk is `start`.
    fn new(range: &RangeInclusive<(usize, usize)>, cursor: (usize, usize), start: usize) -> Self {
        let local = |(hunk, line): (usize, usize)| (hunk.saturating_sub(start), line);
        Self {
            range: local(*range.start())..=local(*range.end()),
            cursor: local(cursor),
        }
    }

    fn mark(&self, at: (usize, usize)) -> Mark {
        match (at == self.cursor, self.range.contains(&at)) {
            (true, _) => Mark::Cursor,
            (false, true) => Mark::Range,
            (false, false) => Mark::Outside,
        }
    }
}

impl FileDiff {
    /// The diff as rows, with hunk `selected`'s header patched with `highlight`, a line selection's `marks` and its
    /// highlighting. A hunk header is tagged and tinted as test code when `file` is, or the hunk is in a test.
    fn rows(
        &self,
        selected: Option<usize>,
        highlight: Style,
        marks: Option<&Marks>,
        painted: Painted,
        file: Code,
        tint: Tint,
    ) -> Vec<Line<'static>> {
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
                    let enclosing = painted.and_then(|(_, paint)| paint.enclosing.get(&index));
                    let code = match (file, enclosing.map(|enclosing| enclosing.code)) {
                        (Code::Test, _) | (_, Some(Code::Test)) => Code::Test,
                        _ => Code::Other,
                    };
                    let (colour, tag) = match code {
                        Code::Test => (Style::new().yellow(), " [test]"),
                        Code::Other => (Style::new().cyan(), ""),
                    };
                    let style = match Some(index) == selected {
                        true => colour.patch(highlight),
                        false => colour,
                    };
                    let context = match enclosing.filter(|enclosing| !enclosing.scopes.is_empty()) {
                        Some(enclosing) => enclosing.scopes.join(&b" > "[..]),
                        None => hunk.context().to_vec(),
                    };
                    let header = match context.as_slice() {
                        [] => format!("{}{tag}", hunk.header()),
                        context => format!("{}{tag} {}", hunk.header(), sanitise(context)),
                    };
                    let header = Line::styled(header, style);
                    let lines =
                        hunk.lines()
                            .iter()
                            .enumerate()
                            .flat_map(move |(line, diff_line)| {
                                let mark =
                                    marks.map_or(Mark::Outside, |marks| marks.mark((index, line)));
                                let painted =
                                    painted.map(|(theme, paint)| (theme, paint.spans(diff_line)));
                                diff_line.rows(mark, painted, tint)
                            });
                    iter::once(header).chain(lines)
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
        self.line_row(self.lines().len())
    }

    /// The row of line `index` among the rows `FileDiff::rows` draws for this hunk, counting from its header.
    fn line_row(&self, index: usize) -> usize {
        let above = self.lines().iter().take(index).map(DiffLine::row_count);
        1 + above.sum::<usize>()
    }
}

impl DiffLine {
    /// Rows `rows` draws for it: the line, and its missing-newline marker.
    fn row_count(&self) -> usize {
        1 + usize::from(self.newline == Newline::Missing)
    }

    /// The line, marked as `mark` says, then its missing-newline marker. Highlighted, it is drawn in the theme
    /// with its spans' styles, a changed line on the diff background; a selected one is on `Visual`'s instead.
    fn rows(
        &self,
        mark: Mark,
        painted: Option<(&Theme, &[nvim::Span])>,
        tint: Tint,
    ) -> impl Iterator<Item = Line<'static>> {
        let (sign, colour) = match (self.kind, tint) {
            (LineKind::Context, _) => (" ", None),
            (LineKind::Added, Tint::ByChange) => ("+", Some(Color::Green)),
            (LineKind::Removed, Tint::ByChange) => ("-", Some(Color::Red)),
            (LineKind::Added, Tint::Staged) => ("+", Some(Color::Yellow)),
            (LineKind::Removed, Tint::Staged) => ("-", Some(Color::Yellow)),
        };
        let sign_style = colour.map_or(Style::new(), |colour| Style::new().fg(colour));
        let sign_style = match mark {
            Mark::Cursor => sign_style.reversed(),
            Mark::Outside | Mark::Range => sign_style,
        };
        let selected = matches!(mark, Mark::Range | Mark::Cursor);
        // A CRLF file would otherwise show a replacement character at the end of every line.
        let content = self.content.strip_suffix(b"\r").unwrap_or(&self.content);
        let text = match painted {
            None => {
                let line_style = colour.map_or(Style::new(), |colour| Style::new().fg(colour));
                let line_style = match selected {
                    true => line_style.on_dark_gray(),
                    false => line_style,
                };
                Line::from(vec![
                    Span::styled(sign, sign_style),
                    Span::raw(sanitise(content)),
                ])
                .style(line_style)
            }
            Some((theme, spans)) => {
                let background = match (selected, self.kind) {
                    (true, _) => Some(theme.visual.map_or(Color::DarkGray, Color::from)),
                    (false, LineKind::Added) => theme.added.map(|rgb| tint.background(rgb)),
                    (false, LineKind::Removed) => theme.removed.map(|rgb| tint.background(rgb)),
                    (false, LineKind::Context) => None,
                };
                let line_style = background.map_or(theme.base(), |bg| theme.base().bg(bg));
                let mut sanitiser = Sanitiser::default();
                let pieces = Self::pieces(content, spans).map(|(bytes, style)| {
                    let style =
                        style.map_or(Style::new(), |style| theme.resolve(style, background));
                    Span::styled(sanitiser.push(&content[bytes]), style)
                });
                Line::from(
                    iter::once(Span::styled(sign, sign_style))
                        .chain(pieces)
                        .collect::<Vec<_>>(),
                )
                .style(line_style)
            }
        };
        let marker = (self.newline == Newline::Missing)
            .then(|| Line::styled("\\ No newline at end of file", Style::new().dark_gray()));
        iter::once(text).chain(marker)
    }

    /// `content` cut at `spans`' byte columns, which are clamped to it: each piece with its span's style, or none
    /// between spans.
    fn pieces<'a>(
        content: &[u8],
        spans: &'a [nvim::Span],
    ) -> impl Iterator<Item = (Range<usize>, Option<&'a nvim::Style>)> {
        let len = content.len();
        let tail = spans
            .iter()
            .map(|span| span.end.min(len))
            .max()
            .unwrap_or(0);
        spans
            .iter()
            .scan(0, move |at, span| {
                let start = span.start.min(len).max(*at);
                let end = span.end.min(len).max(start);
                let gap = (*at..start, None);
                *at = end;
                Some([gap, (start..end, Some(&span.style))])
            })
            .flatten()
            .chain(iter::once((tail..len, None)))
            .filter(|(bytes, _)| !bytes.is_empty())
    }
}

impl Theme {
    /// `Normal`.
    fn base(&self) -> Style {
        Style::new()
            .fg(self.fg.map_or(Color::Reset, Color::from))
            .bg(self.bg.map_or(Color::Reset, Color::from))
    }

    /// A span's `style` as drawn, unset colours `Normal`'s, with `background` in place of its own. Reversed, the
    /// terminal swaps the colours, so `background` goes in the foreground.
    fn resolve(&self, style: &nvim::Style, background: Option<Color>) -> Style {
        let fg = style.fg.or(self.fg).map_or(Color::Reset, Color::from);
        let bg = style.bg.or(self.bg).map_or(Color::Reset, Color::from);
        let (fg, bg) = match (background, style.reverse) {
            (None, _) => (fg, bg),
            (Some(background), false) => (fg, background),
            (Some(background), true) => (background, bg),
        };
        let modifiers = [
            (style.bold, Modifier::BOLD),
            (style.italic, Modifier::ITALIC),
            (style.underline, Modifier::UNDERLINED),
            (style.reverse, Modifier::REVERSED),
        ]
        .into_iter()
        .filter(|(set, _)| *set)
        .fold(Modifier::empty(), |all, (_, modifier)| all | modifier);
        Style::new().fg(fg).bg(bg).add_modifier(modifiers)
    }
}

impl From<Rgb> for Color {
    fn from(Rgb(rgb): Rgb) -> Self {
        Color::from_u32(rgb)
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let (mut rows, last, _) = Span::raw(text).styled_graphemes(Style::new()).fold(
        (Vec::new(), String::new(), 0),
        |(mut rows, mut row, used), grapheme| {
            let columns = Span::raw(grapheme.symbol).width();
            let used = if used > 0 && used + columns > width {
                rows.push(mem::take(&mut row));
                0
            } else {
                used
            };
            row.push_str(grapheme.symbol);
            (rows, row, used + columns)
        },
    );
    rows.push(last);
    rows
}

#[cfg(test)]
mod tests {
    use super::wrap;

    #[test]
    fn wrap_measures_an_emoji_with_its_variation_selector_as_one_wide_cell() {
        assert_eq!(wrap("ab\u{2764}\u{fe0f}X", 3), ["ab", "\u{2764}\u{fe0f}X"]);
    }
}
