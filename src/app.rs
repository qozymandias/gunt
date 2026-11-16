//! App state, the event loop and key dispatch. Rendering lives in `ui`.

use std::path::PathBuf;

use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, KeyCode, KeyEvent, KeyModifiers},
    widgets::ListState,
};

use crate::{
    git::{
        Repo,
        diff::{FileDiff, Hunk, Side},
        status::{Change, Entry, Status},
    },
    nvim::Server,
};

pub struct App {
    pub(crate) repo: Repo,
    pub(crate) server: Server,
    pub(crate) status: Status,
    /// The file list whose selection the diff pane shows, and that `j`/`k` move in while it has the keys.
    pub(crate) focus: Side,
    /// Whether keys go to the file list or to the diff's hunks.
    pub(crate) pane: Pane,
    /// The selected hunk in `diff`, which `e` jumps to.
    pub(crate) hunk: usize,
    pub(crate) unstaged: ListState,
    pub(crate) staged: ListState,
    /// The selected file's diff, or why it could not be shown; `None` when the focused list is empty.
    pub(crate) diff: Option<Result<FileDiff, String>>,
    pub(crate) diff_scroll: usize,
    /// Rows the diff pane had, and rows the diff renders to, at the last draw; bounds half-page scrolling.
    pub(crate) diff_height: usize,
    pub(crate) diff_rows: usize,
    /// Shown in the status line until the next key press.
    pub(crate) message: Option<String>,
    /// Open while asking what to do with nvim's unsaved buffers before quitting.
    pub(crate) quit_prompt: Option<QuitPrompt>,
}

pub(crate) struct QuitPrompt {
    /// nvim's names for the buffers with unsaved changes: absolute, or empty when unnamed.
    pub(crate) buffers: Vec<PathBuf>,
    /// Why the last write, or the check for unsaved buffers, failed.
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pane {
    Files,
    Diff,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Quit,
    /// Hand the terminal to nvim, opening the file given, or as nvim was left.
    Switch(Option<PathBuf>),
}

impl App {
    pub fn new(repo: Repo, server: Server) -> rootcause::Result<Self> {
        let status = repo.status()?;
        let focus = if status.unstaged.is_empty() && !status.staged.is_empty() {
            Side::Staged
        } else {
            Side::Unstaged
        };
        let mut app = Self {
            repo,
            server,
            status: Status::default(),
            focus,
            pane: Pane::Files,
            hunk: 0,
            unstaged: ListState::default(),
            staged: ListState::default(),
            diff: None,
            diff_scroll: 0,
            diff_height: 0,
            diff_rows: 0,
            message: None,
            quit_prompt: None,
        };
        app.apply_status(status);
        app.load_diff();
        Ok(app)
    }

    /// Draws and handles keys until the user quits.
    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> rootcause::Result<()> {
        loop {
            terminal.draw(|frame| self.render(frame))?;
            let Some(key) = event::read()?.as_key_press_event() else {
                continue;
            };
            match self.handle(key) {
                Flow::Continue => {}
                Flow::Quit => return Ok(()),
                Flow::Switch(place) => self.switch(terminal, place)?,
            }
        }
    }

    pub fn handle(&mut self, key: KeyEvent) -> Flow {
        self.message = None;
        if self.quit_prompt.is_some() {
            return self.answer_quit_prompt(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (self.pane, key.code) {
            (_, KeyCode::Char('c')) if ctrl => return self.quit(None),
            (_, KeyCode::Char('d')) if ctrl => self.scroll_diff(Scroll::Down),
            (_, KeyCode::Char('u')) if ctrl => self.scroll_diff(Scroll::Up),
            (_, KeyCode::Char('q')) => return self.quit(None),
            (_, KeyCode::Char('e')) => return self.edit(),
            (_, KeyCode::Tab | KeyCode::BackTab) => self.switch_pane(),
            (_, KeyCode::Char('r')) => self.refresh(),
            (Pane::Files, KeyCode::Char('j') | KeyCode::Down) => self.move_selection(1),
            (Pane::Files, KeyCode::Char('k') | KeyCode::Up) => self.move_selection(-1),
            (Pane::Files, KeyCode::Enter) => self.focus_diff(),
            (Pane::Files, KeyCode::Char(' ')) => self.toggle_stage(),
            (Pane::Diff, KeyCode::Char('j') | KeyCode::Down) => self.move_hunk(1),
            (Pane::Diff, KeyCode::Char('k') | KeyCode::Up) => self.move_hunk(-1),
            (Pane::Diff, KeyCode::Esc) => self.pane = Pane::Files,
            _ => {}
        }
        Flow::Continue
    }

    /// Stops nvim and quits when it holds no unsaved buffers. Otherwise opens (or refreshes) the quit prompt,
    /// showing `error` from the step that led here.
    fn quit(&mut self, error: Option<String>) -> Flow {
        let (buffers, error) = match self.server.modified_buffers() {
            Ok(buffers) if buffers.is_empty() && error.is_none() => {
                self.server.quit();
                return Flow::Quit;
            }
            Ok(buffers) => (buffers, error),
            Err(report) => (
                Vec::new(),
                Some(report.format_current_context().to_string()),
            ),
        };
        self.quit_prompt = Some(QuitPrompt { buffers, error });
        Flow::Continue
    }

    fn answer_quit_prompt(&mut self, key: KeyEvent) -> Flow {
        match key.code {
            KeyCode::Char('w') => {
                let error = self.server.write_all().err();
                self.quit(error.map(|report| report.format_current_context().to_string()))
            }
            KeyCode::Char('d') => {
                self.server.quit();
                Flow::Quit
            }
            KeyCode::Char('r') => {
                self.quit_prompt = None;
                Flow::Switch(None)
            }
            KeyCode::Esc => {
                self.quit_prompt = None;
                Flow::Continue
            }
            _ => Flow::Continue,
        }
    }

    pub(crate) fn entries(&self, side: Side) -> &[Entry] {
        match side {
            Side::Unstaged => &self.status.unstaged,
            Side::Staged => &self.status.staged,
        }
    }

    pub(crate) fn list(&self, side: Side) -> &ListState {
        match side {
            Side::Unstaged => &self.unstaged,
            Side::Staged => &self.staged,
        }
    }

    pub(crate) fn list_mut(&mut self, side: Side) -> &mut ListState {
        match side {
            Side::Unstaged => &mut self.unstaged,
            Side::Staged => &mut self.staged,
        }
    }

    /// The selected entry in the focused list.
    pub(crate) fn selected(&self) -> Option<&Entry> {
        self.entries(self.focus)
            .get(self.list(self.focus).selected()?)
    }

    fn move_selection(&mut self, delta: isize) {
        let last = self.entries(self.focus).len().saturating_sub(1);
        let state = self.list_mut(self.focus);
        let Some(current) = state.selected() else {
            return;
        };
        let next = current.saturating_add_signed(delta).min(last);
        if next != current {
            state.select(Some(next));
            self.diff_scroll = 0;
            self.hunk = 0;
            self.load_diff();
        }
    }

    fn switch_pane(&mut self) {
        self.focus = self.focus.other();
        self.diff_scroll = 0;
        self.hunk = 0;
        self.load_diff();
    }

    /// The selected file's hunks; none while its diff is missing or failed.
    pub(crate) fn hunks(&self) -> &[Hunk] {
        match &self.diff {
            Some(Ok(diff)) => diff.hunks(),
            _ => &[],
        }
    }

    fn focus_diff(&mut self) {
        if !self.hunks().is_empty() {
            self.pane = Pane::Diff;
            self.scroll_to_hunk();
        }
    }

    fn move_hunk(&mut self, delta: isize) {
        let last = self.hunks().len().saturating_sub(1);
        self.hunk = self.hunk.saturating_add_signed(delta).min(last);
        self.scroll_to_hunk();
    }

    fn scroll_diff(&mut self, scroll: Scroll) {
        let half = (self.diff_height / 2).max(1);
        self.diff_scroll = match scroll {
            Scroll::Down => {
                (self.diff_scroll + half).min(self.diff_rows.saturating_sub(self.diff_height))
            }
            Scroll::Up => self.diff_scroll.saturating_sub(half),
        };
    }

    /// Stages the selected unstaged file, or unstages the selected staged one, then refreshes. A failure is
    /// shown in the status line and leaves the lists as they were.
    fn toggle_stage(&mut self) {
        let Some(entry) = self.selected() else {
            return;
        };
        let result = match self.focus {
            Side::Unstaged => self.repo.stage(entry),
            Side::Staged => self.repo.unstage(entry),
        };
        match result {
            Ok(()) => self.refresh(),
            Err(report) => self.message = Some(report.format_current_context().to_string()),
        }
    }

    /// Re-reads status, keeping each list on the same file where it still exists. On failure the last status
    /// stays on screen and the status line says why.
    pub(crate) fn refresh(&mut self) {
        let before = self.selected().map(|entry| entry.path.clone());
        match self.repo.status() {
            Ok(status) => {
                self.apply_status(status);
                if self.selected().map(|entry| &entry.path) != before.as_ref() {
                    self.diff_scroll = 0;
                    self.hunk = 0;
                }
                self.load_diff();
            }
            Err(report) => self.message = Some(report.format_current_context().to_string()),
        }
    }

    /// Adds `notice` to the status line after whatever it already shows.
    pub(crate) fn notify(&mut self, notice: String) {
        self.message = Some(match self.message.take() {
            Some(message) => format!("{message}; {notice}"),
            None => notice,
        });
    }

    /// Replaces the status. Each list keeps its selected path if it is still listed, else the same index,
    /// clamped to the new length.
    fn apply_status(&mut self, status: Status) {
        let reselect = |state: &mut ListState, old: &[Entry], new: &[Entry]| {
            let index = state.selected().unwrap_or(0);
            let path = old.get(index).map(|entry| &entry.path);
            let kept = path.and_then(|path| new.iter().position(|entry| &entry.path == path));
            state.select((!new.is_empty()).then(|| kept.unwrap_or(index.min(new.len() - 1))));
        };
        reselect(&mut self.unstaged, &self.status.unstaged, &status.unstaged);
        reselect(&mut self.staged, &self.status.staged, &status.staged);
        self.status = status;
    }

    /// Loads the selected file's diff, keeping the hunk selection within it. Keys go back to the file list
    /// when it has no hunks to select.
    pub(crate) fn load_diff(&mut self) {
        let diff = self.selected().map(|entry| {
            self.diff_of(self.focus, entry)
                .map_err(|report| report.format_current_context().to_string())
        });
        self.diff = diff;
        self.hunk = self.hunk.min(self.hunks().len().saturating_sub(1));
        if self.hunks().is_empty() {
            self.pane = Pane::Files;
        }
    }

    /// `entry`'s diff as listed on `side`.
    pub(crate) fn diff_of(&self, side: Side, entry: &Entry) -> rootcause::Result<FileDiff> {
        match (side, &entry.change) {
            (Side::Unstaged, Change::Untracked) => self.repo.diff_untracked(&entry.path),
            (side, Change::Renamed { from }) => self.repo.diff_rename(from, &entry.path, side),
            (side, _) => self.repo.diff(&entry.path, side),
        }
    }
}

enum Scroll {
    Up,
    Down,
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use super::*;
    use crate::{git::diff::LineKind, test_support::TempRepo};

    fn press(app: &mut App, code: KeyCode) -> Flow {
        app.handle(KeyEvent::from(code))
    }

    fn selected_path(app: &App) -> Option<&Path> {
        app.selected().map(|entry| entry.path.as_path())
    }

    fn diff_lines(app: &App) -> Vec<(LineKind, String)> {
        let Some(Ok(diff)) = &app.diff else {
            panic!("no diff: {:?}", app.diff)
        };
        let lines = diff.hunks().iter().flat_map(|hunk| hunk.lines());
        lines
            .map(|line| {
                (
                    line.kind,
                    String::from_utf8_lossy(&line.content).into_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn each_pane_shows_the_diff_for_its_side() {
        let repo = TempRepo::new();
        repo.write("f.txt", "committed\n");
        repo.commit_all();
        repo.write("f.txt", "staged\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "worktree\n");
        let mut app = repo.app();

        let unstaged = diff_lines(&app);
        press(&mut app, KeyCode::Tab);
        let staged = diff_lines(&app);

        let change = |old: &str, new: &str| {
            vec![
                (LineKind::Removed, old.into()),
                (LineKind::Added, new.into()),
            ]
        };
        assert_eq!(unstaged, change("staged", "worktree"));
        assert_eq!(staged, change("committed", "staged"));
    }

    #[test]
    fn untracked_file_shows_as_all_added() {
        let repo = TempRepo::new();
        repo.write("new.txt", "a\nb\n");

        let app = repo.app();

        assert_eq!(
            diff_lines(&app),
            vec![(LineKind::Added, "a".into()), (LineKind::Added, "b".into())]
        );
    }

    #[test]
    fn starts_on_the_staged_list_when_nothing_is_unstaged() {
        let repo = TempRepo::new();
        repo.write("f.txt", "a\n");
        repo.git(["add", "f.txt"]);

        let app = repo.app();

        assert_eq!(
            (app.focus, selected_path(&app)),
            (Side::Staged, Some(Path::new("f.txt")))
        );
    }

    #[test]
    fn moving_stops_at_either_end() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        repo.write("b", "1\n");
        let mut app = repo.app();

        press(&mut app, KeyCode::Char('k'));
        let top = selected_path(&app).map(Path::to_path_buf);
        [KeyCode::Char('j'), KeyCode::Down, KeyCode::Char('j')]
            .into_iter()
            .for_each(|code| _ = press(&mut app, code));

        assert_eq!(top.as_deref(), Some(Path::new("a")));
        assert_eq!(selected_path(&app), Some(Path::new("b")));
        assert_eq!(diff_lines(&app), vec![(LineKind::Added, "1".into())]);
    }

    #[test]
    fn refresh_keeps_the_selected_file_when_entries_above_it_go() {
        let repo = TempRepo::new();
        ["a", "b", "c"]
            .into_iter()
            .for_each(|name| repo.write(name, "1\n"));
        repo.commit_all();
        ["a", "b", "c"]
            .into_iter()
            .for_each(|name| repo.write(name, "2\n"));
        let mut app = repo.app();
        [KeyCode::Char('j'), KeyCode::Char('j')]
            .into_iter()
            .for_each(|code| _ = press(&mut app, code));
        repo.write("a", "1\n");

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(selected_path(&app), Some(Path::new("c")));
        assert_eq!(app.unstaged.selected(), Some(1));
    }

    #[test]
    fn refresh_moves_up_when_the_last_selected_file_goes() {
        let repo = TempRepo::new();
        ["a", "b"]
            .into_iter()
            .for_each(|name| repo.write(name, "1\n"));
        repo.commit_all();
        ["a", "b"]
            .into_iter()
            .for_each(|name| repo.write(name, "2\n"));
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));
        repo.write("b", "1\n");

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(selected_path(&app), Some(Path::new("a")));
        assert_eq!(
            diff_lines(&app),
            vec![
                (LineKind::Removed, "1".into()),
                (LineKind::Added, "2".into())
            ]
        );
    }

    #[test]
    fn refresh_empties_the_diff_when_the_list_empties() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        let mut app = repo.app();
        std::fs::remove_file(repo.path().join("a")).unwrap();

        press(&mut app, KeyCode::Char('r'));

        assert_eq!((selected_path(&app), app.diff.is_none()), (None, true));
    }

    #[test]
    fn a_diff_git_cannot_give_is_shown_in_the_diff_pane() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");

        let app = repo.app();

        assert!(
            matches!(&app.diff, Some(Err(message)) if !message.is_empty()),
            "{:?}",
            app.diff
        );
    }

    #[test]
    fn failed_refresh_keeps_the_last_status_and_says_why() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        let mut app = repo.app();
        std::fs::remove_dir_all(repo.path().join(".git")).unwrap();

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(selected_path(&app), Some(Path::new("a")));
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.contains("git")),
            "{:?}",
            app.message
        );
    }

    #[test]
    fn q_and_ctrl_c_quit() {
        let repo = TempRepo::new();
        let mut app = repo.app();

        let ctrl_c = app.handle(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert_eq!(
            (press(&mut app, KeyCode::Char('q')), ctrl_c),
            (Flow::Quit, Flow::Quit)
        );
    }

    /// An app whose nvim has started and holds `path` with the unsaved contents `line`.
    fn editing(repo: &TempRepo, path: &str, line: &str) -> App {
        let mut app = repo.app();
        app.server.wait_started(Duration::from_secs(10)).unwrap();
        let edit = "local path, line = ...
            vim.cmd.edit(vim.fn.fnameescape(path))
            vim.api.nvim_buf_set_lines(0, 0, -1, false, { line })";
        app.server
            .lua(edit, vec![path.into(), line.into()])
            .unwrap();
        app
    }

    #[test]
    fn quitting_with_unsaved_nvim_buffers_asks_first() {
        let repo = TempRepo::new();
        let mut app = editing(&repo, "f.txt", "edited");

        let flow = press(&mut app, KeyCode::Char('q'));

        let buffers = app
            .quit_prompt
            .as_ref()
            .map(|prompt| prompt.buffers.clone());
        assert_eq!(
            (flow, buffers),
            (Flow::Continue, Some(vec![repo.path().join("f.txt")]))
        );
        assert_eq!(app.server.modified_buffers().unwrap().len(), 1);
    }

    #[test]
    fn writing_all_from_the_quit_prompt_saves_then_quits() {
        let repo = TempRepo::new();
        let mut app = editing(&repo, "f.txt", "edited");
        press(&mut app, KeyCode::Char('q'));

        let flow = press(&mut app, KeyCode::Char('w'));

        let saved = std::fs::read_to_string(repo.path().join("f.txt")).unwrap();
        assert_eq!((flow, saved.as_str()), (Flow::Quit, "edited\n"));
        assert_eq!(app.server.pid(), None);
    }

    #[test]
    fn discarding_from_the_quit_prompt_quits_without_saving() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\n");
        let mut app = editing(&repo, "f.txt", "edited");
        press(&mut app, KeyCode::Char('q'));

        let flow = press(&mut app, KeyCode::Char('d'));

        let kept = std::fs::read_to_string(repo.path().join("f.txt")).unwrap();
        assert_eq!((flow, kept.as_str()), (Flow::Quit, "one\n"));
        assert_eq!(app.server.pid(), None);
    }

    #[test]
    fn a_failed_write_keeps_the_quit_prompt_open_and_says_why() {
        let repo = TempRepo::new();
        let mut app = editing(&repo, "missing/new.txt", "edited");
        press(&mut app, KeyCode::Char('q'));

        let flow = press(&mut app, KeyCode::Char('w'));

        let Some(prompt) = &app.quit_prompt else {
            panic!("the prompt closed")
        };
        assert_eq!(flow, Flow::Continue);
        assert_eq!(prompt.buffers, vec![repo.path().join("missing/new.txt")]);
        assert!(
            prompt
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("E212: ")),
            "{:?}",
            prompt.error
        );
    }

    #[test]
    fn a_write_error_with_nothing_left_unsaved_is_still_shown() {
        let repo = TempRepo::new();
        let mut app = editing(&repo, "f.txt", "edited");
        let hook = "vim.api.nvim_create_autocmd('BufWritePost', { callback = function() error('hook failed') end })";
        app.server.lua(hook, Vec::new()).unwrap();
        press(&mut app, KeyCode::Char('q'));

        let flow = press(&mut app, KeyCode::Char('w'));

        let error = app
            .quit_prompt
            .as_ref()
            .and_then(|prompt| prompt.error.clone());
        assert_eq!(flow, Flow::Continue);
        assert!(error.is_some_and(|error| error.contains("hook failed")));
    }

    #[test]
    fn escape_closes_the_quit_prompt_and_keeps_nvim() {
        let repo = TempRepo::new();
        let mut app = editing(&repo, "f.txt", "edited");
        press(&mut app, KeyCode::Char('q'));

        let flow = press(&mut app, KeyCode::Esc);

        assert_eq!((flow, app.quit_prompt.is_none()), (Flow::Continue, true));
        assert_eq!(app.server.modified_buffers().unwrap().len(), 1);
    }

    #[test]
    fn half_page_scroll_stays_within_the_diff() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n2\n3\n4\n5\n");
        let mut app = repo.app();
        (app.diff_rows, app.diff_height) = (6, 2);

        let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
        app.handle(ctrl('d'));
        let after_one = app.diff_scroll;
        (0..5).for_each(|_| _ = app.handle(ctrl('d')));
        let at_end = app.diff_scroll;
        (0..5).for_each(|_| _ = app.handle(ctrl('u')));

        assert_eq!((after_one, at_end, app.diff_scroll), (1, 4, 0));
    }

    #[test]
    fn selecting_another_file_scrolls_its_diff_to_the_top() {
        let repo = TempRepo::new();
        ["a", "b"]
            .into_iter()
            .for_each(|name| repo.write(name, "1\n2\n3\n"));
        let mut app = repo.app();
        (app.diff_rows, app.diff_height) = (4, 2);
        app.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));

        press(&mut app, KeyCode::Char('j'));

        assert_eq!(app.diff_scroll, 0);
    }

    #[test]
    fn space_stages_then_unstages_the_selected_file() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\n");
        repo.commit_all();
        repo.write("f.txt", "two\n");
        repo.write("n.txt", "new\n");
        let mut app = repo.app();
        let listed = |app: &App| {
            [Side::Unstaged, Side::Staged].map(|side| {
                app.entries(side)
                    .iter()
                    .map(|entry| entry.path.to_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
        };

        press(&mut app, KeyCode::Char(' '));
        let staged = (listed(&app), selected_path(&app).map(Path::to_owned));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            staged,
            (
                [vec!["n.txt".to_owned()], vec!["f.txt".to_owned()]],
                Some("n.txt".into())
            )
        );
        assert_eq!(listed(&app), [vec!["f.txt", "n.txt"], vec![]]);
        assert_eq!(app.diff, None);
    }

    #[test]
    fn failed_stage_shows_git_stderr_in_the_status_line() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        std::fs::write(repo.path().join(".git/index.lock"), "").unwrap();

        press(&mut app, KeyCode::Char(' '));

        let message = app.message.as_deref().unwrap_or_default();
        assert!(
            message.starts_with("git add failed") && message.contains("index.lock"),
            "{message:?}"
        );
        assert_eq!(selected_path(&app), Some(Path::new("f.txt")));
    }
}
