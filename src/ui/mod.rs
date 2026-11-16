//! Rendering. Widgets read `App` and record the sizes key handling needs; they never run git.

mod diff_view;
mod quit_prompt;
mod status_view;

use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::Style,
    text::Line,
};

use crate::{
    app::{App, Pane},
    git::diff::Side,
};

impl Pane {
    fn hints(self) -> &'static str {
        match self {
            Self::Files => {
                "j/k move  enter hunks  e edit  space stage  tab pane  ^d/^u scroll  r refresh  q quit"
            }
            Self::Diff => "j/k hunk  e edit  esc files  ^d/^u scroll  r refresh  q quit",
        }
    }
}

impl App {
    pub(crate) fn render(&mut self, frame: &mut Frame) {
        let [main, status_line] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(frame.area());
        let [lists, diff] =
            Layout::horizontal([Constraint::Percentage(35), Constraint::Fill(1)]).areas(main);
        let [unstaged, staged] = Layout::vertical([Constraint::Fill(1); 2]).areas(lists);
        self.render_list(frame, unstaged, Side::Unstaged);
        self.render_list(frame, staged, Side::Staged);
        self.render_diff(frame, diff);
        let status = match &self.message {
            // git's stderr can run to several lines; the status line has one.
            Some(message) => {
                let message = message.lines().collect::<Vec<_>>().join(" ");
                Line::styled(sanitise(message.as_bytes()), Style::new().red())
            }
            None => Line::styled(self.pane.hints(), Style::new().dark_gray()),
        };
        frame.render_widget(status, status_line);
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
    };

    use super::*;
    use crate::{app::QuitPrompt, test_support::TempRepo};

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

        insta::assert_snapshot!(draw(&mut app, 72, 12).backend());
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

        insta::assert_snapshot!(draw(&mut app, 72, 12).backend());
    }

    #[test]
    fn diff_error_and_status_line_message() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        let mut app = repo.app();
        std::fs::remove_dir_all(repo.path().join(".git")).unwrap();
        app.handle(KeyEvent::from(KeyCode::Char('r')));

        insta::assert_snapshot!(draw(&mut app, 72, 8).backend());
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

        insta::assert_snapshot!(draw(&mut app, 72, 8).backend());
    }

    #[test]
    fn a_diff_longer_than_u16_rows_scrolls_to_its_end() {
        let repo = TempRepo::new();
        let lines = (1..=70_000).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("long.txt", lines);
        let mut app = repo.app();
        app.diff_scroll = 65_535;
        draw(&mut app, 40, 7);
        (0..4000).for_each(|_| {
            app.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        });

        let screen = draw(&mut app, 40, 7).backend().to_string();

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

        let terminal = draw(&mut app, 72, 12);

        let screen = terminal.backend().to_string();
        assert!(
            screen.contains("renamed from old.txt") && !screen.contains("+one"),
            "{screen}"
        );
        insta::assert_snapshot!(terminal.backend());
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

        insta::assert_snapshot!(draw(&mut app, 72, 12).backend());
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

        insta::assert_snapshot!(draw(&mut app, 72, 12).backend());
    }

    #[test]
    fn sanitise_expands_tabs_and_defuses_control_characters() {
        let text = sanitise(b"a\tbc\td\x1b[2Je\xff");

        assert_eq!(text, "a       bc      d\u{fffd}[2Je\u{fffd}");
    }
}
