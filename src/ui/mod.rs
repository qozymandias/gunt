//! Rendering. Widgets read `App` and record the sizes key handling needs; they never run git.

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
};

use crate::app::{App, Focus, Keys, Pane, Select};

impl App {
    fn hints(&self) -> &'static str {
        match (self.pane, self.focus) {
            (Pane::Files, Focus::Files) => {
                "j/k move  enter hunks/fold  e edit  space stage  ` tree  tab pane  ^d/^u scroll  r refresh  q quit"
            }
            (Pane::Files, Focus::Log) if self.log.files.is_some() => {
                "j/k move  enter hunks  e edit  esc log  tab pane  ^d/^u scroll  r refresh  q quit"
            }
            (Pane::Files, Focus::Log) => "j/k move  enter files  tab pane  r refresh  q quit",
            (Pane::Diff(Select::Hunks), _) => {
                "j/k hunk  v lines  space stage  e edit  esc files  ^d/^u scroll  r refresh  q quit"
            }
            (Pane::Diff(Select::Lines { .. }), _) => {
                "j/k line  v anchor  space stage  esc hunks  e edit  ^d/^u scroll  r refresh  q quit"
            }
            (Pane::Terminal(Keys::Gzy), _) => {
                "enter type  ^d/^u scroll  e edit  tab pane  r refresh  q quit"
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
        // A third of the height for the terminal, but never fewer rows than its borders and one line.
        let terminal_rows = (frame.area().height / 3).max(3);
        let [main, terminal, status_line] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(terminal_rows),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let [lists, diff] =
            Layout::horizontal([Constraint::Percentage(35), Constraint::Fill(1)]).areas(main);
        let [files, log] =
            Layout::vertical([Constraint::Fill(2), Constraint::Fill(1)]).areas(lists);
        self.render_files(frame, files);
        self.render_log(frame, log);
        self.render_diff(frame, diff);
        self.render_terminal(frame, terminal);
        let status = match &self.message {
            // git's stderr can run to several lines; the status line has one.
            Some(message) => {
                let message = message.lines().collect::<Vec<_>>().join(" ");
                Line::styled(sanitise(message.as_bytes()), Style::new().red())
            }
            None => Line::styled(self.hints(), Style::new().dark_gray()),
        };
        let lsp = self.lsp_line();
        let width = |line: &Line| u16::try_from(line.width()).unwrap_or(u16::MAX);
        // A message keeps its width and the LSP clients get the rest; key hints give way to them instead.
        let (fixed, constraints) = match self.message {
            Some(_) => (
                width(&status),
                [Constraint::Length(width(&status)), Constraint::Fill(1)],
            ),
            None => (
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
    }
}

/// Text that is safe to put in a cell: lossy UTF-8, tabs expanded to 8-column stops, and control characters
/// (which a terminal would act on) replaced.
pub fn sanitise(bytes: &[u8]) -> String {
    let mut column = 0;
    let mut text = String::with_capacity(bytes.len());
    String::from_utf8_lossy(bytes).chars().for_each(|ch| {
        let ch = match ch {
            '\t' => {
                let spaces = 8 - column % 8;
                text.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
                return;
            }
            ch if ch.is_control() => char::REPLACEMENT_CHARACTER,
            ch => ch,
        };
        text.push(ch);
        column += 1;
    });
    text
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
        layout::Rect,
        style::{Color, Modifier},
    };

    use super::*;
    use crate::{
        app::QuitPrompt,
        nvim::{ClientState, LspClient, Task},
        test_support::TempRepo,
    };

    fn draw(app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        terminal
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

    /// The mark of the first cell of `needle` on screen: `>` reversed, `s` on dark grey, `.` neither.
    fn mark_of(terminal: &Terminal<TestBackend>, needle: &str) -> char {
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
        let cell = &buffer[(x, y)];
        match (cell.modifier.contains(Modifier::REVERSED), cell.bg) {
            (true, _) => '>',
            (false, Color::DarkGray) => 's',
            _ => '.',
        }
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

        insta::assert_snapshot!(draw(&mut app, 72, 17).backend());
    }

    #[test]
    fn the_focused_log_shows_hash_and_subject_under_the_files_list() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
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

        insta::assert_snapshot!(draw(&mut app, 72, 20).backend());
    }

    #[test]
    fn an_open_commit_lists_its_files_in_place_of_the_log_with_the_selected_ones_diff() {
        let repo = TempRepo::new();
        repo.write("a", "1\n2\n");
        repo.write("gone", "x\n");
        repo.git(["add", "-A"]);
        repo.git(["commit", "-q", "-m", "first"]);
        repo.git(["mv", "a", "b"]);
        repo.git(["rm", "-q", "gone"]);
        repo.write("new", "n\n");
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
    fn diff_scroll_is_clamped_to_the_last_page() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        let mut app = repo.app();
        app.diff_scroll = 100;

        let terminal = draw(&mut app, 40, 10);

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
    fn terminal_pane_runs_along_the_bottom() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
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
    fn terminal_input_mode_shows_the_cursor_and_how_to_leave() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::BackTab));
        app.handle(KeyEvent::from(KeyCode::Enter));

        insta::assert_snapshot!(draw(&mut app, 72, 15).backend());
    }

    #[test]
    fn sanitise_expands_tabs_and_defuses_control_characters() {
        let text = sanitise(b"a\tbc\td\x1b[2Je\xff");

        assert_eq!(text, "a       bc      d\u{fffd}[2Je\u{fffd}");
    }
}
