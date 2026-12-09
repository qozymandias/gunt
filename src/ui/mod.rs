//! Rendering. Widgets read `App` and record the sizes key handling needs; they never run git.

mod commit_prompt;
mod diff_view;
mod log_view;
mod lsp_view;
mod quit_prompt;
mod status_view;
mod terminal_view;

use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::Style,
    text::Line,
    widgets::{Block, BorderType},
};

use crate::app::{App, Focus, Keys, Pane, Select};

const FORCE_PROMPT: &str = "push rejected as not a fast-forward - force it with lease? y/n";

/// A pane's border: thick and bright while the pane has the keys, dim otherwise, so focus reads at a glance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outline {
    Focused,
    Unfocused,
}

impl Outline {
    fn block<'a>(self, title: impl Into<Line<'a>>) -> Block<'a> {
        let block = Block::bordered().title(title);
        match self {
            Self::Focused => block
                .border_type(BorderType::Thick)
                .border_style(Style::new().cyan().bold()),
            Self::Unfocused => block.border_style(Style::new().dark_gray()),
        }
    }
}

impl App {
    /// `outline` for a pane, which is `Unfocused` whatever its focus while a prompt has the keys.
    fn outline(&self, outline: Outline) -> Outline {
        match self.quit_prompt.is_some() || self.commit_prompt.open {
            true => Outline::Unfocused,
            false => outline,
        }
    }
}

impl App {
    fn hints(&self) -> &'static str {
        match (self.pane, self.focus) {
            (Pane::Files, Focus::Files) => {
                "j/k move  enter hunks/fold  e edit  space stage  c commit  P push  ` tree  tab pane  \
                 t terminal  r refresh  q quit"
            }
            (Pane::Files, Focus::Log) if self.log.files.is_some() => {
                "j/k move  enter hunks/fold  e edit  ` tree  esc log  c commit  P push  tab pane  \
                 t terminal  r refresh  q quit"
            }
            (Pane::Files, Focus::Log) => {
                "j/k move  ^j/^k page  enter files  c commit  P push  tab pane  t terminal  r refresh  q quit"
            }
            (Pane::Diff(Select::Hunks), _) => {
                "j/k hunk  v lines  space stage  c commit  P push  e edit  esc files  t terminal  ^d/^u scroll  \
                 r refresh  q quit"
            }
            (Pane::Diff(Select::Lines { .. }), _) => {
                "j/k line  v anchor  space stage  c commit  P push  esc hunks  e edit  t terminal  \
                 ^d/^u scroll  r refresh  q quit"
            }
            (Pane::Terminal(Keys::Gunt), _) => {
                "enter type  t hide  ^d/^u scroll  e edit  c commit  P push  tab pane  r refresh  q quit"
            }
            (Pane::Terminal(Keys::Shell | Keys::ShellHoldingEsc(_)), _) => {
                "TERMINAL - Esc Esc to leave"
            }
        }
    }
}

impl App {
    /// Builds the frame; the rest of `draw` is writing what changed to the terminal.
    #[tracing::instrument(skip_all)]
    pub(crate) fn render(&mut self, frame: &mut Frame) {
        // A third of the height for a shown terminal, but never fewer rows than its borders and one line.
        let terminal_rows = match self.terminal_shown {
            true => (frame.area().height / 3).max(3),
            false => 0,
        };
        let [main, terminal, status_line] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(terminal_rows),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let [lists, diff] =
            Layout::horizontal([Constraint::Percentage(20), Constraint::Fill(1)]).areas(main);
        let [top, log] = Layout::vertical([Constraint::Fill(2), Constraint::Fill(1)]).areas(lists);
        // An open commit's files take the Files list's place, over the log they were opened from.
        match self.log.files {
            Some(_) => self.render_commit_files(frame, top),
            None => self.render_files(frame, top),
        }
        self.render_log(frame, log);
        self.render_diff(frame, diff);
        if self.terminal_shown {
            self.render_terminal(frame, terminal);
        }
        let status = match &self.message {
            _ if self.is_asking_force() => Line::styled(FORCE_PROMPT, Style::new().yellow()),
            // git's stderr can run to several lines; the status line has one.
            Some(message) => {
                let message = message.lines().collect::<Vec<_>>().join(" ");
                Line::styled(sanitise(message.as_bytes()), Style::new().red())
            }
            None if self.commit_prompt.is_pending() => {
                Line::styled("committing...", Style::new().dark_gray())
            }
            None if self.push.is_pending() => Line::styled("pushing...", Style::new().dark_gray()),
            None if self.refresh_load.is_noticed() => {
                Line::styled("refreshing...", Style::new().dark_gray())
            }
            None => Line::styled(self.hints(), Style::new().dark_gray()),
        };
        let lsp = self.lsp_line();
        let width = |line: &Line| u16::try_from(line.width()).unwrap_or(u16::MAX);
        // A message or question keeps its width and the LSP clients get the rest; key hints give way to them instead.
        let (fixed, constraints) = match self.message.is_some() || self.is_asking_force() {
            true => (
                width(&status),
                [Constraint::Length(width(&status)), Constraint::Fill(1)],
            ),
            false => (
                width(&lsp),
                [Constraint::Fill(1), Constraint::Length(width(&lsp))],
            ),
        };
        // The gap only when both sides keep a column: ratatui takes spacing before `Length`.
        let gap = if lsp.width() == 0 || fixed.saturating_add(2) >= status_line.width {
            0
        } else {
            2
        };
        let [status_area, lsp_area] = Layout::horizontal(constraints)
            .spacing(gap)
            .areas(status_line);
        // Left-aligned when cut, so the first client's name is what stays.
        let lsp = if lsp.width() <= usize::from(lsp_area.width) {
            lsp.right_aligned()
        } else {
            lsp
        };
        frame.render_widget(status, status_area);
        frame.render_widget(lsp, lsp_area);
        self.render_quit_prompt(frame, main);
        self.render_commit_prompt(frame, main);
    }
}

/// Text that is safe to put in a cell: lossy UTF-8, tabs expanded to 8-column stops, and control characters
/// (which a terminal would act on) replaced.
pub fn sanitise(bytes: &[u8]) -> String {
    Sanitiser::default().push(bytes)
}

/// `sanitise` for a line in pieces, each piece's tabs expanded from the column the pieces before it reached.
#[derive(Default)]
pub struct Sanitiser {
    column: usize,
}

impl Sanitiser {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        let mut text = String::with_capacity(bytes.len());
        String::from_utf8_lossy(bytes).chars().for_each(|ch| {
            let ch = match ch {
                '\t' => {
                    let spaces = 8 - self.column % 8;
                    text.extend(std::iter::repeat_n(' ', spaces));
                    self.column += spaces;
                    return;
                }
                ch if ch.is_control() => char::REPLACEMENT_CHARACTER,
                ch => ch,
            };
            text.push(ch);
            self.column += 1;
        });
        text
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, ops::Range, path::PathBuf};

    use ratatui::{
        Terminal,
        backend::TestBackend,
        buffer::Cell,
        crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
        layout::Rect,
        style::{Color, Modifier},
        symbols::border::{PLAIN, THICK},
    };

    use super::*;
    use crate::{
        app::{Action, QuitPrompt, Refusal},
        nvim::{self, ClientState, LspClient, Rgb, Task, Theme},
        paint::{Paint, SectionPaint},
        test_support::TempRepo,
    };

    fn draw(app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        terminal
    }

    #[test]
    fn the_lists_say_they_are_loading_until_the_first_read_is_shown() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        repo.write("f.txt", "y\n");
        let mut app = repo.app_before_first_read();
        let shown = |screen: String| {
            [
                "Files (loading)",
                "Log (loading)",
                "Files (1)",
                "no commits yet",
            ]
            .map(|text| screen.contains(text))
        };

        let before = shown(draw(&mut app, 120, 17).backend().to_string());
        app.settle_refresh();
        let after = shown(draw(&mut app, 120, 17).backend().to_string());

        assert_eq!(
            [before, after],
            [[true, true, false, false], [false, false, true, false]]
        );
    }

    #[test]
    fn an_opened_commits_files_say_they_are_loading_until_read() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;
        let shown = |screen: String| ["test (loading)", "f.txt"].map(|text| screen.contains(text));

        app.handle(KeyEvent::from(KeyCode::Enter));
        let before = shown(draw(&mut app, 200, 17).backend().to_string());
        app.settle_diff();
        let after = shown(draw(&mut app, 200, 17).backend().to_string());

        assert_eq!([before, after], [[true, false], [false, true]]);
    }

    #[test]
    fn a_hunk_header_shows_the_function_context_git_found() {
        let repo = TempRepo::new();
        let body = (1..=9).map(|n| format!("    {n}\n")).collect::<String>();
        let before = format!("fn outer() {{\n{body}}}\n");
        repo.write("f.txt", &before);
        repo.commit_all();
        repo.write("f.txt", before.replace("    7\n", "    seven\n"));
        let mut app = repo.app();
        app.settle_diff();

        let terminal = draw(&mut app, 120, 30);

        cell_of(&terminal, "@@ -5,7 +5,7 @@ fn outer() {", 0);
    }

    #[test]
    fn a_hunk_header_shows_the_scopes_treesitter_found_in_place_of_gits() {
        let repo = TempRepo::new();
        let body = (1..=9).map(|n| format!("    {n}\n")).collect::<String>();
        let before = format!("fn outer() {{\n{body}}}\n");
        repo.write("f.txt", &before);
        repo.commit_all();
        repo.write("f.txt", before.replace("    7\n", "    seven\n"));
        let mut app = repo.app();
        app.settle_diff();
        let scopes = vec![b"impl A".to_vec(), b"fn outer()".to_vec()];
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint {
                enclosing: HashMap::from([(
                    0,
                    nvim::Enclosing {
                        scopes,
                        code: nvim::Code::Other,
                    },
                )]),
                ..SectionPaint::default()
            }],
        });

        let terminal = draw(&mut app, 120, 30);

        cell_of(&terminal, "@@ -5,7 +5,7 @@ impl A > fn outer()", 0);
    }

    #[test]
    fn a_hunk_in_a_test_file_is_tagged_and_tinted_as_test_code() {
        let repo = TempRepo::new();
        let body = (1..=9).map(|n| format!("    {n}\n")).collect::<String>();
        let before = format!("fn outer() {{\n{body}}}\n");
        repo.write("tests/f.txt", &before);
        repo.commit_all();
        repo.write("tests/f.txt", before.replace("    7\n", "    seven\n"));
        let mut app = repo.app();
        app.settle_diff();

        let terminal = draw(&mut app, 120, 30);

        let header = cell_of(&terminal, "@@ -5,7 +5,7 @@ [test] fn outer() {", 0);
        assert_eq!(header.fg, Color::Yellow);
    }

    #[test]
    fn a_hunk_treesitter_finds_in_a_test_is_tagged_and_tinted_as_test_code() {
        let repo = TempRepo::new();
        let body = (1..=9).map(|n| format!("    {n}\n")).collect::<String>();
        let before = format!("fn outer() {{\n{body}}}\n");
        repo.write("f.txt", &before);
        repo.commit_all();
        repo.write("f.txt", before.replace("    7\n", "    seven\n"));
        let mut app = repo.app();
        app.settle_diff();
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint {
                enclosing: HashMap::from([(
                    0,
                    nvim::Enclosing {
                        scopes: Vec::new(),
                        code: nvim::Code::Test,
                    },
                )]),
                ..SectionPaint::default()
            }],
        });

        let terminal = draw(&mut app, 120, 30);

        let header = cell_of(&terminal, "@@ -5,7 +5,7 @@ [test] fn outer() {", 0);
        assert_eq!(header.fg, Color::Yellow);
    }

    #[test]
    fn lists_and_unstaged_diff() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\ntwo\nthree\n");
        repo.write("gone.txt", "x\n");
        repo.commit_all();
        repo.write("f.txt", "one\nTWO\nthree\n");
        std::fs::remove_file(repo.path().join("gone.txt")).unwrap();
        repo.write("new.txt", "n\n");
        repo.write("added.txt", "a\n");
        repo.git(["add", "added.txt"]);
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Char('j')));
        app.settle_diff();

        insta::assert_snapshot!(draw(&mut app, 72, 17).backend());
    }

    #[test]
    fn a_partly_staged_file_stacks_its_unstaged_then_staged_diff() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\ntwo\n");
        repo.commit_all();
        repo.write("f.txt", "one\nTWO\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "ONE\nTWO\n");
        let mut app = repo.app();

        insta::assert_snapshot!(draw(&mut app, 72, 17).backend());
    }

    /// The foreground of the sign column on the rows `[unstaged header, -, +, staged header, -, +]` of a file
    /// changed on both sides, whose unstaged change is `ONE` and staged change `TWO`.
    fn stacked_colours(terminal: &Terminal<TestBackend>) -> [Color; 6] {
        [
            ("\u{2502}unstaged", 1),
            ("-one", 0),
            ("+ONE", 0),
            ("\u{2502}staged", 1),
            ("-two", 0),
            ("+TWO", 0),
        ]
        .map(|(needle, offset)| cell_of(terminal, needle, offset).fg)
    }

    #[test]
    fn a_partly_staged_files_staged_section_has_yellow_signs_and_header() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\ntwo\n");
        repo.commit_all();
        repo.write("f.txt", "one\nTWO\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "ONE\nTWO\n");
        let mut app = repo.app();

        let colours = stacked_colours(&draw(&mut app, 72, 17));

        use Color::{Green, Magenta, Red, Yellow};
        assert_eq!(colours, [Magenta, Red, Green, Yellow, Yellow, Yellow]);
    }

    #[test]
    fn a_directorys_partly_staged_file_has_yellow_signs_and_header_in_its_staged_section() {
        let repo = TempRepo::new();
        repo.write("d/f.txt", "one\ntwo\n");
        repo.commit_all();
        repo.write("d/f.txt", "one\nTWO\n");
        repo.git(["add", "d/f.txt"]);
        repo.write("d/f.txt", "ONE\nTWO\n");
        let mut app = repo.app();

        let colours = stacked_colours(&draw(&mut app, 72, 20));

        use Color::{Green, Magenta, Red, Yellow};
        assert_eq!(colours, [Magenta, Red, Green, Yellow, Yellow, Yellow]);
    }

    #[test]
    fn a_partly_staged_files_staged_lines_have_yellow_text() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\ntwo\n");
        repo.commit_all();
        repo.write("f.txt", "one\nTWO\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "ONE\nTWO\n");
        let mut app = repo.app();

        let terminal = draw(&mut app, 72, 17);

        let colours =
            ["-one", "+ONE", "-two", "+TWO"].map(|needle| cell_of(&terminal, needle, 1).fg);
        use Color::{Green, Red, Yellow};
        assert_eq!(colours, [Red, Green, Yellow, Yellow]);
    }

    #[test]
    fn a_partly_staged_files_highlighted_staged_lines_have_yellowed_backgrounds() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\ntwo\n");
        repo.commit_all();
        repo.write("f.txt", "one\nTWO\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "ONE\nTWO\n");
        let mut app = repo.app();
        app.settle_diff();
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint::default(), SectionPaint::default()],
        });

        let terminal = draw(&mut app, 72, 17);

        let backgrounds =
            ["-one", "+ONE", "-two", "+TWO"].map(|needle| cell_of(&terminal, needle, 1).bg);
        let rgb = Color::from_u32;
        assert_eq!(
            backgrounds,
            [rgb(REMOVED), rgb(ADDED), rgb(0x63_3f_00), rgb(0x3f_63_00)]
        );
    }

    #[test]
    fn each_file_is_one_row_with_its_staged_letter_green_and_unstaged_red() {
        let repo = TempRepo::new();
        ["both.txt", "gone.txt", "del.txt"]
            .into_iter()
            .for_each(|path| repo.write(path, "1\n"));
        repo.commit_all();
        repo.write("both.txt", "2\n");
        repo.git(["add", "both.txt"]);
        repo.write("both.txt", "3\n");
        repo.git(["rm", "-q", "--cached", "gone.txt"]);
        std::fs::remove_file(repo.path().join("del.txt")).unwrap();
        repo.write("added.txt", "a\n");
        repo.write("done/s.txt", "s\n");
        repo.write("mix/x.txt", "x\n");
        repo.git(["add", "added.txt", "done", "mix"]);
        repo.write("mix/y.txt", "y\n");
        repo.write("new.txt", "n\n");
        let mut app = repo.app();

        let terminal = draw(&mut app, 80, 30);

        insta::assert_snapshot!(coloured(&terminal, Rect::new(0, 0, 28, 13)));
    }

    #[test]
    fn a_directory_is_green_beside_an_unstaged_file_of_its_name() {
        let repo = TempRepo::new();
        repo.write("p/x", "x\n");
        repo.git(["add", "p/x"]);
        // Its worktree copy hidden from status, so a file can take the directory's name.
        repo.git(["update-index", "--skip-worktree", "p/x"]);
        std::fs::remove_dir_all(repo.path().join("p")).unwrap();
        repo.write("p", "f\n");
        let mut app = repo.app();

        let terminal = draw(&mut app, 80, 20);

        insta::assert_snapshot!(coloured(&terminal, Rect::new(0, 0, 28, 5)));
    }

    /// Each row of `area` as drawn, then a row marking its cells' colours: `g` green, `r` red, `.` neither.
    fn coloured(terminal: &Terminal<TestBackend>, area: Rect) -> String {
        let buffer = terminal.backend().buffer();
        area.rows()
            .flat_map(|row| {
                let cells = row
                    .columns()
                    .map(|at| &buffer[(at.x, at.y)])
                    .collect::<Vec<_>>();
                let text = cells.iter().map(|cell| cell.symbol()).collect::<String>();
                let mask = cells
                    .iter()
                    .map(|cell| match cell.fg {
                        Color::Green => 'g',
                        Color::Red => 'r',
                        _ => '.',
                    })
                    .collect::<String>();
                [text, mask]
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The cell `offset` columns after the first cell of `needle` on screen.
    fn cell_of(terminal: &Terminal<TestBackend>, needle: &str, offset: u16) -> Cell {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let (x, y) = area
            .rows()
            .find_map(|row| {
                let text = row
                    .columns()
                    .map(|at| buffer[(at.x, at.y)].symbol())
                    .collect::<String>();
                let column = text[..text.find(needle)?].chars().count();
                Some((row.x + u16::try_from(column).unwrap(), row.y))
            })
            .unwrap_or_else(|| panic!("{needle} is not on screen"));
        buffer[(x + offset, y)].clone()
    }

    /// The mark of the first cell of `needle` on screen: `>` reversed, `s` on dark grey, `.` neither.
    fn mark_of(terminal: &Terminal<TestBackend>, needle: &str) -> char {
        let cell = cell_of(terminal, needle, 0);
        match (cell.modifier.contains(Modifier::REVERSED), cell.bg) {
            (true, _) => '>',
            (false, Color::DarkGray) => 's',
            _ => '.',
        }
    }

    const NORMAL_FG: u32 = 0x10_10_10;
    const NORMAL_BG: u32 = 0x20_20_20;
    const ADDED: u32 = 0x00_30_00;
    const REMOVED: u32 = 0x30_00_00;
    const VISUAL: u32 = 0x40_40_40;

    fn theme() -> Theme {
        Theme {
            fg: Some(Rgb(NORMAL_FG)),
            bg: Some(Rgb(NORMAL_BG)),
            added: Some(Rgb(ADDED)),
            removed: Some(Rgb(REMOVED)),
            visual: Some(Rgb(VISUAL)),
        }
    }

    /// Byte columns `columns` of 1-based `line`, keyed for a `SectionPaint` side.
    fn spans(line: u32, spans: &[(Range<usize>, nvim::Style)]) -> (u32, Vec<nvim::Span>) {
        let spans = spans
            .iter()
            .map(|(columns, style)| nvim::Span {
                line: usize::try_from(line - 1).unwrap(),
                start: columns.start,
                end: columns.end,
                style: *style,
            })
            .collect();
        (line, spans)
    }

    fn fg(colour: u32) -> nvim::Style {
        nvim::Style {
            fg: Some(Rgb(colour)),
            ..nvim::Style::default()
        }
    }

    #[test]
    fn a_highlighted_line_keeps_its_syntax_colours_over_the_diff_background() {
        let repo = TempRepo::new();
        repo.write("f.lua", "keep\nlocal a = 1\n");
        repo.commit_all();
        repo.write("f.lua", "keep\nlocal b = 2\n");
        let mut app = repo.app();
        let bold = nvim::Style {
            bold: true,
            ..fg(0xbb_00_00)
        };
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint {
                old: HashMap::from([spans(2, &[(0..5, fg(0xaa_00_00))])]),
                new: HashMap::from([
                    spans(1, &[(0..4, fg(0xcc_00_00))]),
                    spans(2, &[(0..5, bold)]),
                ]),
                plain: false,
                ..SectionPaint::default()
            }],
        });

        let terminal = draw(&mut app, 72, 17);

        let looks = |needle, offset| {
            let cell = cell_of(&terminal, needle, offset);
            (cell.fg, cell.bg, cell.modifier)
        };
        let rgb = Color::from_u32;
        assert_eq!(
            [
                looks(" keep", 1),
                looks("-local a", 1),
                looks("-local a", 7),
                looks("+local b", 0),
                looks("+local b", 1),
                looks("+local b", 7),
                looks("+local b", 20),
            ],
            [
                (rgb(0xcc_00_00), rgb(NORMAL_BG), Modifier::empty()),
                (rgb(0xaa_00_00), rgb(REMOVED), Modifier::empty()),
                (rgb(NORMAL_FG), rgb(REMOVED), Modifier::empty()),
                (Color::Green, rgb(ADDED), Modifier::empty()),
                (rgb(0xbb_00_00), rgb(ADDED), Modifier::BOLD),
                (rgb(NORMAL_FG), rgb(ADDED), Modifier::empty()),
                (rgb(NORMAL_FG), rgb(ADDED), Modifier::empty()),
            ]
        );
    }

    /// The row on screen holding `needle`.
    fn row_of(terminal: &Terminal<TestBackend>, needle: &str) -> String {
        let buffer = terminal.backend().buffer();
        buffer
            .area
            .rows()
            .map(|row| {
                row.columns()
                    .map(|at| buffer[(at.x, at.y)].symbol())
                    .collect::<String>()
            })
            .find(|text| text.contains(needle))
            .unwrap_or_else(|| panic!("{needle} is not on screen"))
    }

    #[test]
    fn a_file_whose_filetype_has_no_highlighter_says_so_in_the_title() {
        let repo = TempRepo::new();
        repo.write("f.xyz", "a\n");
        repo.commit_all();
        repo.write("f.xyz", "b\n");
        let mut app = repo.app();
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint {
                plain: true,
                ..SectionPaint::default()
            }],
        });

        let terminal = draw(&mut app, 72, 17);

        assert!(row_of(&terminal, "Unstaged: f.xyz").contains("no highlighter"));
    }

    #[test]
    fn a_directorys_file_with_no_highlighter_says_so_in_its_header() {
        let repo = TempRepo::new();
        repo.write("d/a.xyz", "a\n");
        repo.write("d/b.xyz", "b\n");
        repo.commit_all();
        repo.write("d/a.xyz", "A\n");
        repo.write("d/b.xyz", "B\n");
        let mut app = repo.app();
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![
                SectionPaint::default(),
                SectionPaint {
                    plain: true,
                    ..SectionPaint::default()
                },
            ],
        });

        let terminal = draw(&mut app, 72, 17);

        assert_eq!(
            [
                row_of(&terminal, "d/ (2 files)").contains("no highlighter"),
                row_of(&terminal, "d/a.xyz").contains("no highlighter"),
                row_of(&terminal, "d/b.xyz").contains("no highlighter"),
            ],
            [false, false, true]
        );
    }

    #[test]
    fn a_reversed_span_on_a_changed_line_shows_the_diff_background_once_the_terminal_swaps_it() {
        let repo = TempRepo::new();
        repo.write("f.lua", "x\n");
        repo.commit_all();
        repo.write("f.lua", "x\ny\n");
        let mut app = repo.app();
        let reversed = nvim::Style {
            reverse: true,
            ..nvim::Style::default()
        };
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint {
                new: HashMap::from([spans(2, &[(0..1, reversed)])]),
                ..SectionPaint::default()
            }],
        });

        let terminal = draw(&mut app, 72, 17);

        let cell = cell_of(&terminal, "+y", 1);
        assert_eq!(
            (cell.fg, cell.bg, cell.modifier),
            (
                Color::from_u32(ADDED),
                Color::from_u32(NORMAL_BG),
                Modifier::REVERSED
            )
        );
    }

    #[test]
    fn spans_land_on_their_bytes_past_tabs_wide_bytes_and_a_carriage_return() {
        let repo = TempRepo::new();
        repo.write("f.lua", "x\n");
        repo.commit_all();
        repo.write("f.lua", "x\na\tb\n\u{e9} = z\r\n");
        let mut app = repo.app();
        let red = fg(0xaa_00_00);
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint {
                new: HashMap::from([spans(2, &[(0..1, red)]), spans(3, &[(5..7, red)])]),
                ..SectionPaint::default()
            }],
        });

        let terminal = draw(&mut app, 72, 17);

        let fg = |needle, offset| cell_of(&terminal, needle, offset).fg;
        assert_eq!(cell_of(&terminal, "+a", 9).symbol(), "b");
        assert_eq!(
            [fg("+a", 1), fg("+a", 9), fg("= z", 0), fg("= z", 2)],
            [
                Color::from_u32(0xaa_00_00),
                Color::from_u32(NORMAL_FG),
                Color::from_u32(NORMAL_FG),
                Color::from_u32(0xaa_00_00),
            ]
        );
    }

    #[test]
    fn a_line_selection_over_highlighting_takes_visuals_background_and_reverses_the_cursors_sign() {
        let repo = TempRepo::new();
        repo.write("f.lua", "keep\na\nb\nc\n");
        repo.commit_all();
        repo.write("f.lua", "keep\nA\nB\nC\n");
        let mut app = repo.app();
        [KeyCode::Enter, KeyCode::Char('v'), KeyCode::Char('j')]
            .into_iter()
            .for_each(|code| {
                app.handle(KeyEvent::from(code));
            });
        app.paint = Some(Paint {
            theme: theme(),
            sections: vec![SectionPaint {
                old: HashMap::from([spans(2, &[(0..1, fg(0xaa_00_00))])]),
                ..SectionPaint::default()
            }],
        });

        let terminal = draw(&mut app, 72, 17);

        let looks = |needle, offset| {
            let cell = cell_of(&terminal, needle, offset);
            (cell.fg, cell.bg, cell.modifier)
        };
        let rgb = Color::from_u32;
        assert_eq!(
            [
                looks("-a", 0),
                looks("-a", 1),
                looks("-b", 0),
                looks("-b", 1),
                looks("-c", 1)
            ],
            [
                (Color::Red, rgb(VISUAL), Modifier::empty()),
                (rgb(0xaa_00_00), rgb(VISUAL), Modifier::empty()),
                (Color::Red, rgb(VISUAL), Modifier::REVERSED),
                (rgb(NORMAL_FG), rgb(VISUAL), Modifier::empty()),
                (rgb(NORMAL_FG), rgb(REMOVED), Modifier::empty()),
            ]
        );
    }

    #[test]
    fn a_line_selection_shades_its_range_and_reverses_the_cursor_line() {
        let repo = TempRepo::new();
        repo.write("f.txt", "keep\na\nb\nc\n");
        repo.commit_all();
        repo.write("f.txt", "keep\nA\nB\nC\n");
        let mut app = repo.app();
        [KeyCode::Enter, KeyCode::Char('v'), KeyCode::Char('j')]
            .into_iter()
            .for_each(|code| {
                app.handle(KeyEvent::from(code));
            });

        let terminal = draw(&mut app, 72, 17);

        let marks = [" keep", "-a", "-b", "-c", "+A"].map(|needle| mark_of(&terminal, needle));
        assert_eq!(marks, ['.', 's', '>', '.', '.']);
    }

    #[test]
    fn a_shorter_diff_pane_scrolls_to_keep_the_line_cursor_in_view() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        let added = (1..=30).map(|n| format!("l{n}\n")).collect::<String>();
        repo.write("f.txt", format!("x\n{added}"));
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Enter));
        app.handle(KeyEvent::from(KeyCode::Char('v')));
        (0..11).for_each(|_| {
            app.handle(KeyEvent::from(KeyCode::Char('j')));
        });
        draw(&mut app, 72, 60);

        let terminal = draw(&mut app, 72, 12);

        assert_eq!(mark_of(&terminal, "+l12"), '>');
    }

    #[test]
    fn status_lists_as_trees_with_folded_chains_a_collapsed_directory_and_a_rename() {
        let repo = TempRepo::new();
        repo.write("src/ui/old.rs", "o\n");
        repo.write("src/uix/a.rs", "a\n");
        repo.commit_all();
        repo.git(["mv", "src/ui/old.rs", "src/ui/new.rs"]);
        repo.write("src/uix/a.rs", "A\n");
        repo.write("docs/guide/intro.md", "i\n");
        repo.write("lib/x.rs", "x\n");
        repo.write("lib/y/z.rs", "z\n");
        repo.write("notes.txt", "n\n");
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Char('j')));
        app.handle(KeyEvent::from(KeyCode::Char('j')));
        app.handle(KeyEvent::from(KeyCode::Enter));
        app.settle_diff();

        insta::assert_snapshot!(draw(&mut app, 100, 36).backend());
    }

    #[test]
    fn staged_pane_with_mode_change_and_missing_newline() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo a\n");
        repo.commit_all();
        repo.write("run.sh", "echo b");
        repo.git(["add", "--chmod=+x", "run.sh"]);
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("run.sh"), executable).unwrap();
        let mut app = repo.app();

        insta::assert_snapshot!(draw(&mut app, 72, 17).backend());
    }

    #[test]
    fn diff_error_and_status_line_message() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        let mut app = repo.app();
        std::fs::remove_dir_all(repo.path().join(".git")).unwrap();
        app.handle(KeyEvent::from(KeyCode::Char('r')));
        app.settle_refresh();

        insta::assert_snapshot!(draw(&mut app, 72, 17).backend());
    }

    #[test]
    fn log_hashes_are_coloured_by_reach_and_refs_labelled_after_them() {
        let repo = TempRepo::new();
        repo.git(["config", "remote.origin.url", "/nonexistent"]);
        repo.git([
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "merged"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["tag", "v1"]);
        repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git(["checkout", "-q", "-b", "feat"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "pushed"]);
        repo.git(["update-ref", "refs/remotes/origin/feat", "HEAD"]);
        repo.git(["config", "branch.feat.remote", "origin"]);
        repo.git(["config", "branch.feat.merge", "refs/heads/feat"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "local"]);
        let short = |rev: &str| {
            let short = repo.git(["rev-parse", "--short", rev]);
            String::from_utf8(short).unwrap().trim_end().to_owned()
        };
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Tab));

        let terminal = draw(&mut app, 240, 40);

        let colours = [
            (short("HEAD"), 0),
            (short("HEAD~1"), 0),
            (short("HEAD~2"), 0),
            ("HEAD -> feat".to_owned(), 0),
            ("HEAD -> feat".to_owned(), 8),
            ("origin/feat".to_owned(), 0),
            ("origin/main".to_owned(), 0),
            (" main)".to_owned(), 1),
            ("tag: v1".to_owned(), 0),
        ]
        .map(|(needle, offset)| cell_of(&terminal, &needle, offset).fg);
        assert_eq!(
            colours,
            [
                Color::Red,
                Color::Yellow,
                Color::Green,
                Color::Cyan,
                Color::Green,
                Color::Red,
                Color::Red,
                Color::Green,
                Color::Yellow,
            ]
        );
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn log_subjects_are_coloured_by_the_branch_owning_them_but_not_head_s_and_main_s_dimmed() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "on main"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["checkout", "-q", "-b", "feat"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "on wip"]);
        repo.git(["branch", "wip"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "on feat"]);
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Tab));

        let terminal = draw(&mut app, 240, 40);

        let colours =
            ["on feat", "on wip", "on main"].map(|needle| cell_of(&terminal, needle, 0).fg);
        assert_eq!(colours, [Color::Reset, Color::Blue, Color::DarkGray]);
    }

    #[test]
    fn the_log_marks_each_fork_down_head_s_first_parents_and_selects_past_the_marks() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "subject-trunk"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["checkout", "-q", "-b", "feat1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "subject-stacked"]);
        repo.git(["checkout", "-q", "-b", "feat2"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "subject-own"]);
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Tab));
        app.handle(KeyEvent::from(KeyCode::Char('j')));
        app.handle(KeyEvent::from(KeyCode::Char('j')));

        let terminal = draw(&mut app, 240, 40);

        let buffer = terminal.backend().buffer();
        // The log's column only, as the diff can repeat a subject.
        let rows = buffer
            .area
            .rows()
            .map(|row| {
                row.columns()
                    .take(48)
                    .map(|at| buffer[(at.x, at.y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let found = [
            "subject-own",
            "-- feat1 --",
            "subject-stacked",
            "-- main --",
            "subject-trunk",
        ]
        .map(|needle| rows.iter().position(|row| row.contains(needle)));
        let first = found[0].expect("subject-own is in the log");
        assert_eq!(found, std::array::from_fn(|index| Some(first + index)));
        let selected = rows[first..first + 5]
            .iter()
            .map(|row| row.chars().nth(1) == Some('>'))
            .collect::<Vec<_>>();
        assert_eq!(selected, [false, false, false, false, true]);
        assert_eq!(cell_of(&terminal, "-- main --", 0).fg, Color::DarkGray);
    }

    #[test]
    fn the_focused_log_shows_hash_and_subject_under_the_files_list() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        // Named, as git's default branch name differs between versions.
        repo.git(["branch", "-m", "main"]);
        repo.git([
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "second\tsubject\n\nbody",
        ]);
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Tab));
        app.handle(KeyEvent::from(KeyCode::Char('j')));

        // Wide enough for the top row's label and subject in the narrow left column.
        insta::assert_snapshot!(draw(&mut app, 200, 20).backend());
    }

    #[test]
    fn an_open_commit_lists_its_files_as_a_tree_over_the_log_with_the_selected_ones_diff() {
        let repo = TempRepo::new();
        repo.write("a", "1\n2\n");
        repo.write("gone", "x\n");
        repo.git(["add", "-A"]);
        repo.git(["commit", "-q", "-m", "first"]);
        repo.git(["mv", "a", "b"]);
        repo.git(["rm", "-q", "gone"]);
        repo.write("d/new", "n\n");
        repo.git(["add", "-A"]);
        repo.git(["commit", "-q", "-m", "second"]);
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Tab));
        app.handle(KeyEvent::from(KeyCode::Enter));
        app.handle(KeyEvent::from(KeyCode::Char('j')));
        app.settle_diff();

        insta::assert_snapshot!(draw(&mut app, 72, 20).backend());
    }

    #[test]
    fn a_renamed_file_in_an_open_commit_shows_its_origin_not_the_files_lists() {
        let repo = TempRepo::new();
        repo.write("a", "1\n2\n3\n4\n");
        repo.write("x", "x\n");
        repo.git(["add", "-A"]);
        repo.git(["commit", "-q", "-m", "first"]);
        repo.git(["mv", "a", "b"]);
        repo.write("b", "1\n2\n3\nfour\n");
        repo.git(["add", "-A"]);
        repo.git(["commit", "-q", "-m", "second"]);
        repo.git(["mv", "x", "y"]);
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Tab));
        app.handle(KeyEvent::from(KeyCode::Enter));
        app.settle_diff();

        insta::assert_snapshot!(draw(&mut app, 72, 16).backend());
    }

    #[test]
    fn a_branch_with_no_commits_says_so_in_the_log() {
        let repo = TempRepo::new();
        let mut app = repo.app();

        insta::assert_snapshot!(draw(&mut app, 72, 14).backend());
    }

    fn lsp_clients() -> Vec<LspClient> {
        vec![
            LspClient {
                name: "rust-analyzer".to_owned(),
                state: ClientState::Working(Task {
                    title: "Indexing".to_owned(),
                    message: Some("210/468 (core)".to_owned()),
                    percentage: Some(45),
                    others: 1,
                }),
            },
            LspClient {
                name: "lua_ls".to_owned(),
                state: ClientState::Ready,
            },
        ]
    }

    #[test]
    fn lsp_clients_take_the_right_of_the_status_line_from_the_hints() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.lsp = Ok(lsp_clients());

        insta::assert_snapshot!(draw(&mut app, 100, 8).backend());
    }

    #[test]
    fn a_message_keeps_its_width_and_the_lsp_clients_are_cut() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.lsp = Ok(lsp_clients());
        app.message = Some("nvim restarted - LSP cold".to_owned());

        insta::assert_snapshot!(draw(&mut app, 72, 8).backend());
    }

    #[test]
    fn a_message_as_wide_as_the_line_loses_no_column_to_the_lsp_gap() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.lsp = Ok(lsp_clients());
        let message = "x".repeat(40);
        app.message = Some(message.clone());

        let terminal = draw(&mut app, 40, 8);

        let buffer = terminal.backend().buffer();
        let status = (0..40).map(|x| buffer[(x, 7)].symbol()).collect::<String>();
        assert_eq!(status, message);
    }

    #[test]
    fn an_unreadable_lsp_report_is_shown_in_its_place() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.lsp = Err("percentage is 49.6, not a count".to_owned());

        insta::assert_snapshot!(draw(&mut app, 100, 8).backend());
    }

    #[test]
    fn a_diff_with_rows_below_the_view_marks_its_bottom_border() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        let mut app = repo.app();
        let bottom = |terminal: &Terminal<TestBackend>| {
            (8..40)
                .map(|x| terminal.backend().buffer()[(x, 5)].symbol().to_owned())
                .collect::<String>()
        };

        let top = bottom(&draw(&mut app, 40, 7));
        app.diff_scroll = 100;
        let end = bottom(&draw(&mut app, 40, 7));

        assert_eq!(
            (top.contains('\u{25bc}'), end.contains('\u{25bc}')),
            (true, false),
            "{top}\n{end}"
        );
    }

    #[test]
    fn diff_scroll_is_clamped_to_the_last_page() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        let mut app = repo.app();
        app.diff_scroll = 100;

        let terminal = draw(&mut app, 40, 7);

        // 11 rows (header and 10 lines) in a 4-row pane.
        assert_eq!(app.diff_scroll, 7);
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn selecting_a_hunk_scrolls_its_header_to_the_top() {
        let repo = TempRepo::new();
        let lines = (1..=20).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("f.txt", &lines);
        repo.commit_all();
        repo.write(
            "f.txt",
            lines
                .replace("\n2\n", "\ntwo\n")
                .replace("17\n", "seventeen\n"),
        );
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Enter));
        app.handle(KeyEvent::from(KeyCode::Char('j')));

        insta::assert_snapshot!(draw(&mut app, 72, 11).backend());
    }

    #[test]
    fn a_diff_longer_than_u16_rows_scrolls_to_its_end() {
        let repo = TempRepo::new();
        let lines = (1..=70_000).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("long.txt", lines);
        let mut app = repo.app();
        app.diff_scroll = 65_535;
        draw(&mut app, 40, 10);
        (0..4000).for_each(|_| {
            app.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        });

        let screen = draw(&mut app, 40, 10).backend().to_string();

        assert!(screen.contains("+70000 "), "{screen}");
    }

    #[test]
    fn a_staged_rename_shows_its_origin_and_only_the_edit() {
        let repo = TempRepo::new();
        repo.write("old.txt", "one\ntwo\nthree\nfour\nfive\nsix\n");
        repo.commit_all();
        repo.git(["mv", "old.txt", "new.txt"]);
        repo.write("new.txt", "one\ntwo\nthree\nFOUR\nfive\nsix\n");
        repo.git(["add", "new.txt"]);
        let mut app = repo.app();

        let terminal = draw(&mut app, 72, 17);

        let screen = terminal.backend().to_string();
        assert!(
            screen.contains("renamed from old.txt") && !screen.contains("+one"),
            "{screen}"
        );
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn a_directory_shows_each_files_code_and_path_above_its_diff() {
        let repo = TempRepo::new();
        repo.write("d/f.txt", "one\ntwo\n");
        repo.write("old.txt", "x\n");
        repo.commit_all();
        repo.write("d/f.txt", "one\nTWO\n");
        repo.git(["add", "d/f.txt"]);
        repo.write("d/f.txt", "ONE\nTWO\n");
        repo.git(["mv", "old.txt", "d/new.txt"]);
        repo.write("d/u.txt", "u\n");
        let mut app = repo.app();

        insta::assert_snapshot!(draw(&mut app, 72, 32).backend());
    }

    #[test]
    fn quit_prompt_names_unsaved_buffers_and_the_last_error() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.quit_prompt = Some(QuitPrompt {
            buffers: vec![
                repo.path().join("src/main.rs"),
                PathBuf::new(),
                PathBuf::from("/elsewhere/notes.md"),
            ],
            error: Some("E212: Can't open file for writing".into()),
        });

        insta::assert_snapshot!(draw(&mut app, 72, 17).backend());
    }

    #[test]
    fn quit_prompt_keeps_the_error_and_keys_when_buffers_overflow() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.quit_prompt = Some(QuitPrompt {
            buffers: (0..10)
                .map(|n| repo.path().join(format!("file{n}.rs")))
                .collect(),
            error: Some("E212: Can't open file for writing".into()),
        });

        insta::assert_snapshot!(draw(&mut app, 72, 17).backend());
    }

    #[test]
    fn the_commit_prompt_shows_the_message_over_unfocused_panes_with_the_cursor_after_it() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Char('c')));
        "Add f".chars().for_each(|ch| {
            app.handle(KeyEvent::from(KeyCode::Char(ch)));
        });

        let mut terminal = draw(&mut app, 72, 12);

        terminal.backend_mut().assert_cursor_position((9, 4));
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn a_long_commit_message_shows_its_end_where_the_cursor_is() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.commit_prompt.open = true;
        app.commit_prompt.draft = "word ".repeat(20) + "end";

        let mut terminal = draw(&mut app, 40, 12);

        let row = (0..40)
            .map(|x| terminal.backend().buffer()[(x, 4)].symbol().to_owned())
            .collect::<String>();
        assert!(row.contains("word word end"), "{row}");
        terminal.backend_mut().assert_cursor_position((36, 4));
    }

    #[test]
    fn a_refused_commit_shows_what_git_printed_in_the_diff_pane() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.refusal = Some(Refusal {
            of: Action::Commit,
            output: "lint failed:\n\tsrc/main.rs: unused import\n".to_owned(),
        });

        insta::assert_snapshot!(draw(&mut app, 72, 12).backend());
    }

    #[test]
    fn a_rejected_push_shows_what_git_printed_and_asks_to_force_in_the_status_line() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.refusal = Some(Refusal {
            of: Action::Push,
            output: "!\trefs/heads/master:refs/heads/master\t[rejected] (non-fast-forward)\n"
                .to_owned(),
        });
        app.push.asking_force = Some("master".to_owned());

        let terminal = draw(&mut app, 100, 12);

        let status = (0..100)
            .map(|x| terminal.backend().buffer()[(x, 11)].symbol().to_owned())
            .collect::<String>();
        assert!(status.starts_with(FORCE_PROMPT), "{status}");
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn the_force_question_is_shown_over_an_older_message() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.message = Some("a push is already running".to_owned());
        app.push.asking_force = Some("master".to_owned());

        let terminal = draw(&mut app, 100, 12);

        let status = (0..100)
            .map(|x| terminal.backend().buffer()[(x, 11)].symbol().to_owned())
            .collect::<String>();
        assert!(status.starts_with(FORCE_PROMPT), "{status}");
    }

    #[test]
    fn the_force_question_waits_while_keys_go_to_the_commit_message_or_the_shell() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.push.asking_force = Some("master".to_owned());
        let status = |app: &mut App| {
            let terminal = draw(app, 100, 12);
            (0..100)
                .map(|x| terminal.backend().buffer()[(x, 11)].symbol().to_owned())
                .collect::<String>()
        };

        app.commit_prompt.open = true;
        let committing = status(&mut app);
        app.commit_prompt.open = false;
        app.terminal_shown = true;
        app.pane = Pane::Terminal(Keys::Shell);
        let typing = status(&mut app);

        assert_eq!(
            (
                committing.starts_with(FORCE_PROMPT),
                typing.starts_with(FORCE_PROMPT)
            ),
            (false, false)
        );
    }

    #[test]
    fn a_refused_line_wider_than_the_diff_pane_wraps_onto_the_next_row() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.refusal = Some(Refusal {
            of: Action::Commit,
            output: format!("lint: {}END\n", "x".repeat(80)),
        });

        let terminal = draw(&mut app, 72, 12);

        let screen = (0..12)
            .flat_map(|y| (0..72).map(move |x| (x, y)))
            .map(|(x, y)| terminal.backend().buffer()[(x, y)].symbol().to_owned())
            .collect::<String>();
        assert!(screen.contains("xEND"), "{screen}");
        assert_eq!(app.diff_rows, 2);
    }

    #[test]
    fn terminal_pane_runs_along_the_bottom() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.terminal_shown = true;
        app.handle(KeyEvent::from(KeyCode::BackTab));
        draw(&mut app, 72, 15);
        let shell = app.shell.as_mut().unwrap();
        shell.write(b"hello\n").unwrap();
        // The tty echoes the line and `cat` writes it back.
        shell.wait_for_screen("hello\nhello");

        insta::assert_snapshot!(draw(&mut app, 72, 15).backend());
    }

    #[test]
    fn the_focused_terminal_scrolls_its_history_and_input_mode_returns_to_the_bottom() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.terminal_shown = true;
        app.handle(KeyEvent::from(KeyCode::BackTab));
        draw(&mut app, 72, 15);
        let shell = app.shell.as_mut().unwrap();
        (1..=5).for_each(|line| {
            shell.write(format!("{line}\n").as_bytes()).unwrap();
            shell.wait_for_screen(&format!("{line}\n{line}"));
        });
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let title = |app: &mut App| {
            draw(app, 72, 15)
                .backend()
                .to_string()
                .lines()
                .find(|line| line.contains("terminal"))
                .map(|line| line.trim_matches(|c| c == '"' || c == ' ').to_owned())
        };

        app.handle(ctrl('u'));
        app.handle(ctrl('u'));
        let up = (app.shell.as_ref().unwrap().scrolled(), title(&mut app));
        app.handle(ctrl('d'));
        let down = app.shell.as_ref().unwrap().scrolled();
        app.handle(KeyEvent::from(KeyCode::Enter));

        assert_eq!(up.0, 2);
        assert!(
            up.1.as_deref()
                .is_some_and(|line| line.contains(" terminal [2 up] ")),
            "{up:?}"
        );
        assert_eq!(down, 1);
        assert_eq!(app.shell.as_ref().unwrap().scrolled(), 0);
    }

    #[test]
    fn only_the_focused_pane_has_a_thick_bright_outline_and_the_rest_are_dim() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.terminal_shown = true;
        let outlines = |app: &mut App| {
            let terminal = draw(app, 72, 15);
            let buffer = terminal.backend().buffer();
            let corners = buffer
                .content()
                .iter()
                .enumerate()
                .filter(|(_, cell)| [THICK.top_left, PLAIN.top_left].contains(&cell.symbol()))
                .map(|(index, cell)| {
                    let (x, y) = buffer.pos_of(index);
                    let title = (x + 1..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .take_while(|symbol| ![THICK.top_right, PLAIN.top_right].contains(symbol))
                        .filter(|symbol| {
                            ![THICK.horizontal_top, PLAIN.horizontal_top].contains(symbol)
                        })
                        .collect::<String>()
                        .trim()
                        .to_owned();
                    (
                        title,
                        cell.symbol() == THICK.top_left,
                        cell.fg,
                        cell.modifier.contains(Modifier::BOLD),
                    )
                })
                .collect::<Vec<_>>();
            let focused = corners
                .iter()
                .filter(|corner| corner.1)
                .map(|corner| corner.0.clone())
                .collect::<Vec<_>>();
            let styled = corners.iter().all(|corner| match corner.1 {
                true => corner.2 == Color::Cyan && corner.3,
                false => corner.2 == Color::DarkGray && !corner.3,
            });
            (focused, styled, corners.len())
        };

        let mut visit = |code: Option<KeyCode>| {
            if let Some(code) = code {
                app.handle(KeyEvent::from(code));
            }
            outlines(&mut app)
        };
        let visits = [
            None,
            Some(KeyCode::Tab),
            Some(KeyCode::Tab),
            Some(KeyCode::Tab),
            Some(KeyCode::Enter),
        ]
        .map(&mut visit);
        app.quit_prompt = Some(QuitPrompt {
            buffers: vec![PathBuf::new()],
            error: None,
        });
        let prompted = outlines(&mut app);

        let one = |title: &str, corners| (vec![title.to_owned()], true, corners);
        assert_eq!(
            (visits, prompted),
            (
                [
                    one("Files (1)", 4),
                    one("Log", 4),
                    one("terminal", 4),
                    one("Files (1)", 4),
                    one("Unstaged: f.txt", 4),
                ],
                one("Unsaved changes in nvim", 5),
            )
        );
    }

    #[test]
    fn terminal_input_mode_shows_the_cursor_and_how_to_leave() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Char('t')));

        insta::assert_snapshot!(draw(&mut app, 72, 15).backend());
    }

    #[test]
    fn sanitise_expands_tabs_and_defuses_control_characters() {
        let text = sanitise(b"a\tbc\td\x1b[2Je\xff");

        assert_eq!(text, "a       bc      d\u{fffd}[2Je\u{fffd}");
    }
}
