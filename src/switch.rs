//! The handover between gunt and nvim: `e` picks the file nvim should open, the terminal goes to `nvim --remote-ui`
//! until its UI detaches, and gunt then selects the hunk under nvim's cursor. Quitting waits on nvim here too.

use std::{
    io::stdout,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use ratatui::{
    DefaultTerminal,
    crossterm::{
        event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
        execute,
        terminal::{EnterAlternateScreen, enable_raw_mode},
    },
    layout::Rect,
};
use rootcause::prelude::*;

use crate::{
    app::{App, Flow, Focus},
    git::diff::{FileDiff, Side},
    nvim::{Attach, Buffer, Cursor, Edit, Revival, Server},
    tree::{Key, Node},
    ui::sanitise,
};

/// How long a wait on nvim or a refresh goes on before gunt says so on screen; either usually ends well within it.
pub(crate) const QUIET_WAIT: Duration = Duration::from_millis(250);
/// How often a switch waiting on nvim checks for Esc.
const WAIT_SLICE: Duration = Duration::from_millis(50);

/// Where a return from nvim puts the selection once what it waits on has been read.
#[derive(Debug)]
pub(crate) enum Landing {
    /// The file at this repository-relative path, once the refresh has been read; then `Hunk`.
    File { path: PathBuf, line: u32 },
    /// The hunk for this worktree line of the file at this path, once its diff has been read.
    Hunk { path: PathBuf, line: u32 },
}

/// What a switch waits on nvim for.
#[derive(Clone, Copy, Debug)]
enum NvimWait {
    Start,
    /// To answer, which it does only once its main loop is free.
    Answer,
    /// To list its unsaved buffers before gunt quits.
    Quit,
}

impl NvimWait {
    fn waiting(self) -> &'static str {
        match self {
            Self::Start => "waiting for nvim to start - Esc cancels",
            Self::Answer => "nvim is busy - waiting, Esc cancels",
            Self::Quit => "nvim is busy - waiting to quit, Esc cancels",
        }
    }

    fn cancelled(self) -> &'static str {
        match self {
            Self::Start => "nvim is still starting - e tries again",
            Self::Answer => "nvim is still busy - e tries again",
            Self::Quit => "nvim is still busy - its unsaved buffers are unknown",
        }
    }

    /// Whether `key` gives up waiting.
    fn cancels(key: KeyEvent) -> bool {
        key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
    }
}

impl App {
    /// `e`: nvim with the selected file open, as `nvim <file>` opens it. A commit's file opens at the selected
    /// hunk, at its line in that commit.
    pub(crate) fn edit(&mut self) -> Flow {
        let row = match self.focus {
            Focus::Files => self.selected_row(),
            Focus::Log => self.commit_row(),
        };
        if let Some(Node::Dir { path, .. }) = row.map(|row| row.node) {
            let name = sanitise(path.as_os_str().as_bytes());
            self.message = Some(format!("{name}/ is a directory - select a file"));
            return Flow::Continue;
        }
        let (path, line) = match (self.focus, &self.log.files) {
            (Focus::Files, _) => (self.selected().map(|file| &file.path), None),
            (Focus::Log, Some(_)) => {
                self.settle_diff();
                (
                    self.commit_file().map(|entry| &entry.path),
                    self.hunks()
                        .nth(self.hunk)
                        .map(|hunk| *hunk.target().start()),
                )
            }
            (Focus::Log, None) => {
                self.message = Some("Enter to list the commit's files".to_owned());
                return Flow::Continue;
            }
        };
        let Some(relative) = path else {
            return Flow::Continue;
        };
        let path = self.repo.root().join(relative);
        // The worktree decides, not the status code: a conflict can be deleted on either side or both.
        if path.symlink_metadata().is_err() {
            let name = sanitise(relative.as_os_str().as_bytes());
            self.message = Some(format!("{name} is deleted - nothing to edit"));
            return Flow::Continue;
        }
        Flow::Switch(Some(Edit { path, line }))
    }

    /// Hands the terminal to nvim until its UI detaches, then resumes at nvim's cursor. nvim failing is shown
    /// in the status line; only failing to restore or re-enter the terminal is an error.
    #[tracing::instrument(skip_all)]
    pub(crate) fn switch(
        &mut self,
        terminal: &mut DefaultTerminal,
        edit: Option<Edit>,
    ) -> rootcause::Result<()> {
        let attach = match self.prepare_switch(terminal, edit.as_ref()) {
            Ok(attach) => attach,
            Err(report) => {
                self.message = Some(report.format_current_context().to_string());
                return Ok(());
            }
        };
        ratatui::try_restore()?;
        // Includes the time spent editing, so it is not the switch latency.
        let client = tracing::info_span!("nvim_remote_ui").in_scope(|| {
            Command::new("nvim")
                .arg("--remote-ui")
                .arg("--server")
                .arg(&attach.server_name)
                .status()
        });
        tracing::info_span!("reenter_terminal").in_scope(|| -> rootcause::Result<()> {
            enable_raw_mode()?;
            execute!(stdout(), EnterAlternateScreen)?;
            // The viewport is fixed, and the terminal may have been resized in nvim. Resizing clears it too.
            let (width, height) = ratatui::crossterm::terminal::size()?;
            terminal.resize(Rect::new(0, 0, width, height))?;
            Ok(())
        })?;
        // Note: the colourscheme or parsers may have changed in nvim.
        self.paint_load.forget();
        // The frame from before the switch, shown while the refresh below reads git.
        self.draw(terminal)?;
        let place = match client {
            Err(err) => Err(report!("running nvim --remote-ui: {err}")),
            Ok(_) if !self.server.alive() => Err(report!("nvim exited; e starts it again")),
            // Its own message went to the screen gunt has just redrawn over.
            Ok(status) if !status.success() => Err(report!("nvim --remote-ui failed ({status})")),
            Ok(_) => self.server.place(),
        };
        match place {
            Ok(place) => self.resume(place),
            Err(report) => {
                self.refresh();
                self.message = Some(report.format_current_context().to_string());
                return Ok(());
            }
        }
        attach
            .notices
            .into_iter()
            .for_each(|notice| self.notify(notice));
        Ok(())
    }

    /// Restarts nvim if it has exited, waits for its startup, and readies it for a UI, saying so on screen while
    /// nvim is slow to answer.
    #[tracing::instrument(skip_all)]
    fn prepare_switch(
        &mut self,
        terminal: &mut DefaultTerminal,
        edit: Option<&Edit>,
    ) -> rootcause::Result<Attach> {
        let revival = self.server.revive()?;
        self.wait_on_nvim(terminal, NvimWait::Start, |server| {
            server.poll_started(WAIT_SLICE)
        })?;
        let mut preparing = self.server.prepare_attach(edit)?;
        let mut attach = self.wait_on_nvim(terminal, NvimWait::Answer, |server| {
            server.poll_attach(&mut preparing, WAIT_SLICE)
        })?;
        if revival == Revival::Restarted {
            attach
                .notices
                .insert(0, "nvim restarted - LSP cold".to_owned());
        }
        Ok(attach)
    }

    /// Quits once nvim holds no unsaved buffers, else asks first, saying so on screen while nvim is slow to answer.
    /// Giving up the wait asks too, as the buffers are then unknown.
    #[tracing::instrument(skip_all)]
    pub(crate) fn try_quit(
        &mut self,
        terminal: &mut DefaultTerminal,
        error: Option<String>,
    ) -> Flow {
        let mut asking = self.server.ask_modified_buffers();
        let buffers = self.wait_on_nvim(terminal, NvimWait::Quit, |server| {
            server.poll_modified_buffers(&mut asking, WAIT_SLICE)
        });
        // Left showing by a wait given up, which the quit prompt now says in its place.
        self.message = None;
        self.quit(buffers, error)
    }

    /// Polls `poll` until it has an answer, which has no deadline as a busy nvim answers late rather than never.
    /// Once the wait is noticeable it says so on screen; Esc or Ctrl-C gives up. Other keys are dropped: they were
    /// typed for nvim, which gunt cannot hand them to.
    #[tracing::instrument(name = "nvim_wait", skip_all, fields(wait = ?wait))]
    fn wait_on_nvim<T>(
        &mut self,
        terminal: &mut DefaultTerminal,
        wait: NvimWait,
        mut poll: impl FnMut(&mut Server) -> Option<rootcause::Result<T>>,
    ) -> rootcause::Result<T> {
        let start = Instant::now();
        loop {
            if let Some(answer) = poll(&mut self.server) {
                self.message = None;
                return answer;
            }
            if !self.server.alive() {
                bail!("nvim exited; e starts it again");
            }
            let mut redraw = self.message.is_none() && start.elapsed() >= QUIET_WAIT;
            while event::poll(Duration::ZERO)? {
                match event::read()? {
                    Event::Resize(width, height) => {
                        terminal.resize(Rect::new(0, 0, width, height))?;
                        redraw = true;
                    }
                    event => {
                        if event.as_key_press_event().is_some_and(NvimWait::cancels) {
                            bail!("{}", wait.cancelled());
                        }
                    }
                }
            }
            if redraw {
                self.message = Some(wait.waiting().to_owned());
                self.draw(terminal)?;
            }
        }
    }

    /// Back from nvim: asks for a refresh, after which the file at nvim's cursor is selected, and once its diff is
    /// read, the hunk containing the line, else the nearest one. A key pressed before then keeps its selection.
    #[tracing::instrument(skip_all)]
    pub(crate) fn resume(&mut self, cursor: Option<Cursor>) {
        self.refresh();
        let Some(cursor) = cursor else {
            return;
        };
        let place = cursor.place;
        let relative = place.path.strip_prefix(self.repo.root()).ok();
        if cursor.buffer == Buffer::Unsaved {
            let name = sanitise(relative.unwrap_or(&place.path).as_os_str().as_bytes());
            self.notify(format!("{name}: unsaved changes in nvim"));
        }
        if let Some(path) = relative {
            self.landing = Some(Landing::File {
                path: path.to_owned(),
                line: place.line,
            });
        }
    }

    /// Selects the file a return from nvim is waiting to land on, now the refresh has been shown.
    pub(crate) fn land_file(&mut self) {
        let Some(Landing::File { path, line }) = self
            .landing
            .take_if(|landing| matches!(landing, Landing::File { .. }))
        else {
            return;
        };
        // Only the Files list holds worktree files to find the cursor in.
        if self.focus != Focus::Files || !self.status.files.iter().any(|file| file.path == path) {
            return;
        }
        let before = self.selected_key();
        let Some(row) = self.reveal(&path) else {
            return;
        };
        // Selected even when its diff fails, so the diff pane says why.
        self.files.state.select(Some(row));
        if !matches!(&before, Some(Key::File(selected)) if *selected == path) {
            self.diff_scroll = 0;
            self.hunk = 0;
            self.load_diff();
        }
        match self.diff_load.is_pending() {
            true => self.landing = Some(Landing::Hunk { path, line }),
            false => self.land_hunk_at(line),
        }
    }

    /// Selects the hunk a return from nvim is waiting to land on, now the selected file's diff has been shown,
    /// unless a refresh has since selected another row.
    pub(crate) fn land_hunk(&mut self) {
        if let Some(Landing::Hunk { path, line }) = self
            .landing
            .take_if(|landing| matches!(landing, Landing::Hunk { .. }))
            && self.selected_key() == Some(Key::File(path))
        {
            self.land_hunk_at(line);
        }
    }

    fn land_hunk_at(&mut self, line: u32) {
        if let Some(hunk) = self.hunk_for(line) {
            self.hunk = hunk;
            self.scroll_to_hunk();
        }
    }

    /// The selected file's hunk for worktree `line`, across its sections: one containing it unstaged, else
    /// staged, else the nearest unstaged, else the nearest staged.
    fn hunk_for(&self, line: u32) -> Option<usize> {
        let unstaged = self
            .sections()
            .iter()
            .find(|section| section.side == Some(Side::Unstaged));
        // A line only in the worktree has no index line; nor has any line of an untracked file's all-added diff.
        let index_line = match unstaged {
            Some(section) => section
                .diff
                .as_ref()
                .ok()
                .and_then(|diff| diff.to_old(line)),
            None => Some(line),
        };
        let sections = self
            .sections()
            .iter()
            .scan(0, |first, section| {
                let offset = *first;
                *first += section.hunks().len();
                Some((offset, section))
            })
            .collect::<Vec<_>>();
        let find = |pick: fn(&FileDiff, u32) -> Option<usize>| {
            sections.iter().find_map(|(offset, section)| {
                let line = match section.side? {
                    Side::Unstaged => line,
                    Side::Staged => index_line?,
                };
                pick(section.diff.as_ref().ok()?, line).map(|hunk| offset + hunk)
            })
        };
        find(FileDiff::hunk_containing).or_else(|| find(FileDiff::hunk_at))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::crossterm::event::{KeyCode, KeyEvent};

    use super::*;
    use crate::{
        app::{Pane, Section, Select},
        nvim::Place,
        test_support::TempRepo,
    };

    fn press(app: &mut App, code: KeyCode) -> Flow {
        app.handle(KeyEvent::from(code))
    }

    /// `resume`, then the refresh and diff it lands on, as the event loop shows them.
    fn resume(app: &mut App, cursor: Option<Cursor>) {
        app.resume(cursor);
        app.settle_refresh();
        app.settle_diff();
    }

    fn saved(path: PathBuf, line: u32) -> Option<Cursor> {
        Some(Cursor {
            place: Place { path, line },
            buffer: Buffer::Saved,
        })
    }

    fn edit_of(repo: &TempRepo, path: &str, line: Option<u32>) -> Edit {
        Edit {
            path: repo.path().join(path),
            line,
        }
    }

    /// 20 numbered lines in f.txt, committed; then a commit changing lines 2 and 17 and adding g.txt, opened in the
    /// focused log.
    fn open_commit(repo: &TempRepo) -> App {
        let lines = (1..=20).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("f.txt", &lines);
        repo.commit_all();
        repo.write(
            "f.txt",
            lines
                .replace("\n2\n", "\ntwo\n")
                .replace("17\n", "seventeen\n"),
        );
        repo.write("g.txt", "g\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);
        app
    }

    #[test]
    fn e_on_a_commit_file_opens_it_at_the_selected_hunks_first_target_line() {
        let repo = TempRepo::new();
        let mut app = open_commit(&repo);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(flow, Flow::Switch(Some(edit_of(&repo, "f.txt", Some(17)))));
    }

    #[test]
    fn e_straight_after_moving_to_a_commit_file_opens_it_at_its_own_hunk() {
        let repo = TempRepo::new();
        let mut app = open_commit(&repo);
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(flow, Flow::Switch(Some(edit_of(&repo, "g.txt", Some(1)))));
    }

    #[test]
    fn e_on_a_commit_file_without_hunks_opens_it_as_nvim_left_it() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo\n");
        repo.commit_all();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("run.sh"), executable).unwrap();
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(flow, Flow::Switch(Some(edit_of(&repo, "run.sh", None))));
    }

    #[test]
    fn e_on_a_commit_file_gone_from_the_worktree_is_refused() {
        let repo = TempRepo::new();
        let mut app = open_commit(&repo);
        std::fs::remove_file(repo.path().join("g.txt")).unwrap();
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(
            (flow, app.message.as_deref()),
            (Flow::Continue, Some("g.txt is deleted - nothing to edit"))
        );
    }

    #[test]
    fn e_on_a_commit_says_to_list_its_files_first() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(
            (flow, app.message.as_deref()),
            (Flow::Continue, Some("Enter to list the commit's files"))
        );
    }

    #[test]
    fn returning_from_a_commit_file_keeps_it_and_its_hunk_wherever_nvims_cursor_is() {
        let repo = TempRepo::new();
        let mut app = open_commit(&repo);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        resume(&mut app, saved(repo.path().join("f.txt"), 2));

        assert_eq!(
            (
                app.focus,
                app.commit_file().map(|entry| entry.path.clone()),
                app.hunk
            ),
            (Focus::Log, Some("f.txt".into()), 1)
        );
    }

    /// 20 numbered lines, committed, then lines 2 and 17 changed in the worktree: two hunks, targets 2 and 17.
    fn two_hunks(repo: &TempRepo) {
        let lines = (1..=20).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("f.txt", &lines);
        repo.write("g.txt", "g\n");
        repo.commit_all();
        repo.write(
            "f.txt",
            lines
                .replace("\n2\n", "\ntwo\n")
                .replace("17\n", "seventeen\n"),
        );
        repo.write("g.txt", "G\n");
    }

    #[test]
    fn returning_from_nvim_keeps_the_lists_until_git_answers_then_goes_to_its_cursor() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        app.resume(saved(repo.path().join("g.txt"), 1));
        let before = app.selected().map(|file| file.path.clone());
        app.settle_refresh();
        app.settle_diff();

        assert_eq!(
            (before, app.selected().map(|file| file.path.clone())),
            (Some("f.txt".into()), Some("g.txt".into()))
        );
    }

    #[test]
    fn a_key_pressed_before_the_return_from_nvim_lands_keeps_its_selection_over_nvims_cursor() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        repo.write("h.txt", "h\n");
        let mut app = repo.app();

        app.resume(saved(repo.path().join("h.txt"), 1));
        press(&mut app, KeyCode::Char('j'));
        app.settle_refresh();
        app.settle_diff();

        assert_eq!(
            app.selected().map(|file| file.path.clone()),
            Some("g.txt".into())
        );
    }

    #[test]
    fn a_return_from_nvim_waiting_on_a_files_diff_lands_no_hunk_in_another_file_a_refresh_selected()
    {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        app.resume(saved(repo.path().join("g.txt"), 17));
        app.settle_refresh();
        repo.write("g.txt", "g\n");
        app.refresh();
        app.settle_refresh();
        app.settle_diff();

        assert_eq!(
            (app.selected().map(|file| file.path.clone()), app.hunk),
            (Some("f.txt".into()), 0)
        );
    }

    #[test]
    fn e_opens_the_selected_file() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(flow, Flow::Switch(Some(edit_of(&repo, "g.txt", None))));
    }

    #[test]
    fn e_on_a_directory_is_refused_from_the_list_and_the_terminal() {
        let repo = TempRepo::new();
        repo.write("d/f.txt", "f\n");
        let mut app = repo.app();
        app.terminal_shown = true;

        let from_list = (press(&mut app, KeyCode::Char('e')), app.message.clone());
        press(&mut app, KeyCode::BackTab);
        let from_terminal = (press(&mut app, KeyCode::Char('e')), app.message.clone());

        let refused = || {
            (
                Flow::Continue,
                Some("d/ is a directory - select a file".to_owned()),
            )
        };
        assert_eq!((from_list, from_terminal), (refused(), refused()));
    }

    #[test]
    fn e_on_an_open_commits_directory_is_refused() {
        let repo = TempRepo::new();
        repo.write("d/f.txt", "f\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(
            (flow, app.message),
            (
                Flow::Continue,
                Some("d/ is a directory - select a file".to_owned())
            )
        );
    }

    #[test]
    fn returning_to_a_file_revealed_at_the_selected_index_loads_its_diff() {
        let repo = TempRepo::new();
        repo.write("d/f.txt", "f\n");
        repo.write("z.txt", "z\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        resume(&mut app, saved(repo.path().join("d/f.txt"), 1));

        let content = app
            .hunks()
            .next()
            .map(|hunk| hunk.lines()[0].content.clone());
        assert_eq!(content, Some(b"f".to_vec()));
    }

    #[test]
    fn returning_into_a_collapsed_directory_expands_it() {
        let repo = TempRepo::new();
        repo.write("d/f.txt", "f\n");
        repo.write("z.txt", "z\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        resume(&mut app, saved(repo.path().join("d/f.txt"), 1));

        assert_eq!(
            app.selected().map(|entry| entry.path.clone()),
            Some("d/f.txt".into())
        );
    }

    #[test]
    fn e_on_a_deleted_file_is_refused() {
        let repo = TempRepo::new();
        repo.write("gone.txt", "x\n");
        repo.commit_all();
        std::fs::remove_file(repo.path().join("gone.txt")).unwrap();
        let mut app = repo.app();

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(
            (flow, app.message.as_deref()),
            (
                Flow::Continue,
                Some("gone.txt is deleted - nothing to edit")
            )
        );
    }

    #[test]
    fn j_and_k_in_the_diff_move_between_hunks_within_bounds() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        press(&mut app, KeyCode::Enter);
        let first = (app.pane, app.hunk);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        let last = app.hunk;
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('k'));
        let back = app.hunk;
        press(&mut app, KeyCode::Esc);

        assert_eq!((first, last, back), ((Pane::Diff(Select::Hunks), 0), 1, 0));
        assert_eq!(
            (app.pane, app.selected().map(|entry| entry.path.clone())),
            (Pane::Files, Some("f.txt".into()))
        );
    }

    #[test]
    fn enter_on_a_file_without_hunks_keeps_keys_on_the_list() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo\n");
        repo.commit_all();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("run.sh"), executable).unwrap();
        let mut app = repo.app();

        press(&mut app, KeyCode::Enter);

        assert_eq!(app.pane, Pane::Files);
    }

    #[test]
    fn returning_selects_the_hunk_containing_nvims_cursor() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        resume(&mut app, saved(repo.path().join("f.txt"), 17));

        assert_eq!(app.hunk, 1);
    }

    #[test]
    fn returning_outside_every_hunk_selects_the_nearest() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        resume(&mut app, saved(repo.path().join("f.txt"), 5));

        assert_eq!(app.hunk, 0);
    }

    #[test]
    fn returning_in_another_listed_file_selects_it() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        resume(&mut app, saved(repo.path().join("g.txt"), 1));

        assert_eq!(
            app.selected().map(|entry| entry.path.clone()),
            Some("g.txt".into())
        );
    }

    #[test]
    fn returning_from_an_unsaved_buffer_says_so() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        resume(
            &mut app,
            Some(Cursor {
                place: Place {
                    path: repo.path().join("f.txt"),
                    line: 17,
                },
                buffer: Buffer::Unsaved,
            }),
        );

        assert_eq!(
            (app.hunk, app.message.as_deref()),
            (1, Some("f.txt: unsaved changes in nvim"))
        );
    }

    #[test]
    fn returning_picks_up_changes_made_in_nvim() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        repo.write(
            "f.txt",
            (1..=20).map(|n| format!("{n}\n")).collect::<String>(),
        );

        resume(&mut app, saved(repo.path().join("f.txt"), 2));

        assert_eq!(
            app.selected().map(|entry| entry.path.clone()),
            Some("g.txt".into())
        );
    }

    /// 40 numbered lines, committed; lines 20 and 35 changed and staged; then 10 lines inserted at the top of the
    /// worktree. Staged targets 20 and 35 are worktree lines 30 and 45.
    fn staged_under_unstaged(repo: &TempRepo) {
        let lines = (1..=40).map(|n| format!("{n}\n")).collect::<Vec<_>>();
        repo.write("f.txt", lines.concat());
        repo.commit_all();
        let mut staged = lines;
        staged[19] = "twenty\n".to_owned();
        staged[34] = "thirty-five\n".to_owned();
        repo.write("f.txt", staged.concat());
        repo.git(["add", "f.txt"]);
        let inserted = (1..=10).map(|n| format!("new {n}\n")).collect::<String>();
        repo.write("f.txt", inserted + &staged.concat());
    }

    #[test]
    fn returning_inside_a_staged_hunk_reselects_it() {
        let repo = TempRepo::new();
        staged_under_unstaged(&repo);
        let mut app = repo.app();

        // Index line 20, the staged section's first hunk after the unstaged one; unmapped, line 30 is nearer the
        // second staged hunk.
        resume(&mut app, saved(repo.path().join("f.txt"), 30));

        assert_eq!((app.focus, app.hunk), (Focus::Files, 1));
    }

    #[test]
    fn returning_inside_an_unstaged_hunk_of_a_partly_staged_file_selects_it() {
        let repo = TempRepo::new();
        staged_under_unstaged(&repo);
        let mut app = repo.app();

        resume(&mut app, saved(repo.path().join("f.txt"), 3));

        assert_eq!(
            (
                app.focus,
                app.hunk,
                app.selected().map(|file| file.path.clone())
            ),
            (Focus::Files, 0, Some("f.txt".into()))
        );
    }

    #[test]
    fn returning_to_a_file_whose_diff_fails_selects_it() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        repo.write("a.txt", "a\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));

        resume(&mut app, saved(repo.path().join("f.txt"), 1));

        assert_eq!(
            (
                app.selected().map(|entry| entry.path.clone()),
                matches!(app.sections(), [Section { diff: Err(_), .. }])
            ),
            (Some("f.txt".into()), true)
        );
    }

    #[test]
    fn returning_to_a_file_untracked_since_its_staged_deletion_selects_its_untracked_hunk() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n2\n3\n");
        repo.commit_all();
        repo.git(["rm", "-q", "--cached", "f.txt"]);
        let mut app = repo.app();

        resume(&mut app, saved(repo.path().join("f.txt"), 1));

        assert_eq!((app.focus, app.hunk), (Focus::Files, 0));
    }

    #[test]
    fn return_from_the_quit_prompt_switches_to_nvim() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.quit_prompt = Some(crate::app::QuitPrompt {
            buffers: vec![repo.path().join("f.txt")],
            error: None,
        });

        let flow = press(&mut app, KeyCode::Char('r'));

        assert_eq!(
            (flow, app.quit_prompt.is_none()),
            (Flow::Switch(None), true)
        );
    }
}
