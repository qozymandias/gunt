//! App state, the event loop and key dispatch. Rendering lives in `ui`.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use portable_pty::CommandBuilder;
use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, KeyCode, KeyEvent, KeyModifiers},
    layout::Size,
    widgets::ListState,
};

use crate::{
    git::{
        Repo,
        diff::{FileDiff, Hunk, Side},
        log::{Changes, Commit, History},
        status::{Change, Entry, Status},
    },
    nvim::{Edit, LspClient, Server},
    terminal::Shell,
};

/// How often the event loop checks for shell output while no event arrives: one frame at 60Hz.
const FRAME: Duration = Duration::from_millis(16);

/// How soon a second Esc must follow the first to leave input mode, and so how long a single Esc is held back.
const ESC_PAIR: Duration = Duration::from_millis(300);

pub struct App {
    pub(crate) repo: Repo,
    pub(crate) server: Server,
    pub(crate) status: Status,
    /// The list the diff pane follows, and that `j`/`k` move in while it has the keys.
    pub(crate) focus: Focus,
    /// Whether keys go to the file list or to the diff's hunks.
    pub(crate) pane: Pane,
    /// The selected hunk in `diff`, which `e` jumps to.
    pub(crate) hunk: usize,
    pub(crate) unstaged: ListState,
    pub(crate) staged: ListState,
    pub(crate) log: LogList,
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
    /// The terminal pane's shell, or why it is not running.
    pub(crate) shell: Result<Shell, String>,
    /// What Enter runs to restart the shell.
    pub(crate) shell_command: CommandBuilder,
    /// The terminal pane's inner size at the last draw, for a restarted shell.
    pub(crate) shell_size: Size,
    /// The nvim server's LSP clients, or why nvim's report of them could not be read.
    pub(crate) lsp: Result<Vec<LspClient>, String>,
}

pub(crate) struct QuitPrompt {
    /// nvim's names for the buffers with unsaved changes: absolute, or empty when unnamed.
    pub(crate) buffers: Vec<PathBuf>,
    /// Why the last write, or the check for unsaved buffers, failed.
    pub(crate) error: Option<String>,
}

/// One of the lists in the left column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    Status(Side),
    Log,
}

/// The log list: `HEAD`'s commits as far as read, or why they could not be.
pub(crate) struct LogList {
    pub(crate) history: Result<History, String>,
    pub(crate) state: ListState,
    /// Rows the list showed at the last draw: the next page is read once the selection is that close to the end.
    pub(crate) height: usize,
    /// The commit Enter opened, whose files are listed in place of the log until Esc.
    pub(crate) files: Option<CommitFiles>,
}

/// A commit's files, against its first parent.
pub(crate) struct CommitFiles {
    pub(crate) commit: Commit,
    /// The files, or why they could not be read.
    pub(crate) changes: Result<Changes, String>,
    pub(crate) state: ListState,
}

impl CommitFiles {
    pub(crate) fn selected(&self) -> Option<&Entry> {
        let changes = self.changes.as_ref().ok()?;
        changes.files.get(self.state.selected()?)
    }

    /// The selected file's diff; `None` when no file is selected.
    fn diff(&self, repo: &Repo) -> Option<rootcause::Result<FileDiff>> {
        let changes = self.changes.as_ref().ok()?;
        let entry = self.selected()?;
        Some(repo.commit_diff(&changes.base, &self.commit.id, entry))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pane {
    Files,
    Diff,
    Terminal(Keys),
}

/// Who gets the keys while the terminal pane is focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keys {
    /// gzy, as in the other panes; Enter hands them to the shell.
    Gzy,
    /// The shell, until Esc Esc.
    Shell,
    /// The shell, with an Esc pressed at this instant held back until it is clear whether a second one follows.
    ShellHoldingEsc(Instant),
}

impl Pane {
    /// Whether keys go to the shell rather than to gzy.
    pub(crate) fn is_typing(self) -> bool {
        matches!(self, Self::Terminal(Keys::Shell | Keys::ShellHoldingEsc(_)))
    }
}

enum Cycle {
    Next,
    Previous,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Quit,
    /// Hand the terminal to nvim, opening the file given, or as nvim was left.
    Switch(Option<Edit>),
}

impl App {
    /// Starts `shell_command` in the terminal pane. A shell that fails to start leaves the pane showing why;
    /// the rest of gzy works without it.
    pub fn new(
        repo: Repo,
        server: Server,
        shell_command: CommandBuilder,
    ) -> rootcause::Result<Self> {
        let status = repo.status()?;
        let focus = if status.unstaged.is_empty() && !status.staged.is_empty() {
            Focus::Status(Side::Staged)
        } else {
            Focus::Status(Side::Unstaged)
        };
        // The first draw resizes the shell to the pane.
        let shell_size = Size::new(80, 24);
        let mut app = Self {
            repo,
            server,
            status: Status::default(),
            focus,
            pane: Pane::Files,
            hunk: 0,
            unstaged: ListState::default(),
            staged: ListState::default(),
            log: LogList {
                history: Ok(History::default()),
                state: ListState::default(),
                height: 0,
                files: None,
            },
            diff: None,
            diff_scroll: 0,
            diff_height: 0,
            diff_rows: 0,
            message: None,
            quit_prompt: None,
            shell: Self::spawn_shell(&shell_command, shell_size),
            shell_command,
            shell_size,
            lsp: Ok(Vec::new()),
        };
        app.apply_status(status);
        app.refresh_log();
        app.load_diff();
        Ok(app)
    }

    /// Draws and handles keys until the user quits, redrawing after any event, whenever the shell writes and
    /// whenever nvim's LSP clients change.
    /// Events are polled on this thread: a background stdin reader would steal keys from the nvim client that
    /// takes the terminal on `e`.
    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> rootcause::Result<()> {
        terminal.draw(|frame| self.render(frame))?;
        loop {
            let flow = if event::poll(FRAME)? {
                match event::read()?.as_key_press_event() {
                    Some(key) => self.handle(key),
                    None => Flow::Continue,
                }
            } else {
                let exited = self.tick(Instant::now());
                let warm = self.warm_lsp();
                let lsp = self.update_lsp();
                if exited || warm || lsp || self.shell.as_ref().is_ok_and(Shell::take_output) {
                    Flow::Continue
                } else {
                    continue;
                }
            };
            match flow {
                Flow::Continue => {}
                Flow::Quit => return Ok(()),
                Flow::Switch(edit) => self.switch(terminal, edit)?,
            }
            terminal.draw(|frame| self.render(frame))?;
        }
    }

    pub fn handle(&mut self, key: KeyEvent) -> Flow {
        self.handle_at(key, Instant::now())
    }

    /// Handles `key`, pressed at `now`.
    pub(crate) fn handle_at(&mut self, key: KeyEvent, now: Instant) -> Flow {
        self.message = None;
        if self.quit_prompt.is_some() {
            return self.answer_quit_prompt(key);
        }
        if self.pane.is_typing() {
            self.type_key(key, now);
            return Flow::Continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (self.pane, key.code) {
            (_, KeyCode::Char('c')) if ctrl => return self.quit(None),
            (_, KeyCode::Char('d')) if ctrl => self.scroll_diff(Scroll::Down),
            (_, KeyCode::Char('u')) if ctrl => self.scroll_diff(Scroll::Up),
            (_, KeyCode::Char('q')) => return self.quit(None),
            (_, KeyCode::Char('e')) => return self.edit(),
            (_, KeyCode::Tab) => self.cycle_pane(Cycle::Next),
            (_, KeyCode::BackTab) => self.cycle_pane(Cycle::Previous),
            (_, KeyCode::Char('r')) => self.refresh(),
            (Pane::Files, KeyCode::Char('j') | KeyCode::Down) => self.move_selection(1),
            (Pane::Files, KeyCode::Char('k') | KeyCode::Up) => self.move_selection(-1),
            (Pane::Files, KeyCode::Enter) => self.enter(),
            (Pane::Files, KeyCode::Esc) if self.focus == Focus::Log => self.close_commit(),
            (Pane::Files, KeyCode::Char(' ')) => self.toggle_stage(),
            (Pane::Diff, KeyCode::Char('j') | KeyCode::Down) => self.move_hunk(1),
            (Pane::Diff, KeyCode::Char('k') | KeyCode::Up) => self.move_hunk(-1),
            (Pane::Diff, KeyCode::Esc) => self.pane = Pane::Files,
            (Pane::Terminal(_), KeyCode::Enter) => self.type_in_shell(),
            _ => {}
        }
        Flow::Continue
    }

    fn spawn_shell(command: &CommandBuilder, size: Size) -> Result<Shell, String> {
        Shell::spawn(command.clone(), size).map_err(|report| {
            format!(
                "no shell: {} - Enter to retry",
                report.format_current_context()
            )
        })
    }

    /// Hands the keys to the shell, first starting a new one if it exited or never started.
    fn type_in_shell(&mut self) {
        // The shell may have exited since the last idle tick, for instance while gzy was suspended in nvim.
        self.reap_shell();
        if self.shell.is_err() {
            self.shell = Self::spawn_shell(&self.shell_command, self.shell_size);
        }
        if self.shell.is_ok() {
            self.pane = Pane::Terminal(Keys::Shell);
        }
    }

    /// Work that waits on time rather than keys: sends a held Esc once a second one can no longer follow, and
    /// notices the shell exiting. Returns whether the shell exited, which needs a redraw.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        if let Pane::Terminal(Keys::ShellHoldingEsc(pressed)) = self.pane
            && now.saturating_duration_since(pressed) >= ESC_PAIR
        {
            self.pane = Pane::Terminal(Keys::Shell);
            self.send_keys(&[KeyEvent::from(KeyCode::Esc)]);
        }
        self.reap_shell()
    }

    /// Takes the nvim server's LSP clients if they changed since the last call; returns whether they did.
    pub(crate) fn update_lsp(&mut self) -> bool {
        let Some(lsp) = self.server.lsp_update() else {
            return false;
        };
        self.lsp = lsp;
        true
    }

    /// Once nvim has started, asks it to load the changed files that start their LSP clients, unstaged first.
    /// Returns whether that failed, which shows in the message line.
    pub(crate) fn warm_lsp(&mut self) -> bool {
        if !self.server.wants_warming() {
            return false;
        }
        let paths = self
            .status
            .unstaged
            .iter()
            .chain(&self.status.staged)
            .map(|entry| self.repo.root().join(&entry.path))
            .collect::<Vec<_>>();
        let Err(report) = self.server.warm(&paths) else {
            return false;
        };
        self.message = Some(format!(
            "LSP warm-up failed: {}",
            report.format_current_context()
        ));
        true
    }

    /// Replaces a shell that exited, or whose pty stopped taking input, with why, giving the keys back to gzy.
    /// Returns whether it was replaced.
    fn reap_shell(&mut self) -> bool {
        let Ok(shell) = &mut self.shell else {
            return false;
        };
        let status = match shell.exited() {
            Ok(None) => match shell.write_error() {
                None => return false,
                // Replacing the shell below kills it, so it has exited by the time anyone reads this.
                Some(error) => format!("pty closed: {error}"),
            },
            Ok(Some(status)) => match status.signal() {
                Some(signal) => signal.to_owned(),
                None => format!("code {}", status.exit_code()),
            },
            // The shell can no longer be waited for; treat it as gone rather than retry a failing call every frame.
            Err(report) => report.format_current_context().to_string(),
        };
        self.shell = Err(format!("shell exited ({status}) - Enter to restart"));
        if self.pane.is_typing() {
            self.pane = Pane::Terminal(Keys::Gzy);
        }
        true
    }

    /// In input mode: Esc Esc gives the keys back to gzy and refreshes, a single Esc waits for the key after it,
    /// and everything else goes to the shell. A key that finds the shell gone is dropped.
    fn type_key(&mut self, key: KeyEvent, now: Instant) {
        self.tick(now);
        if !self.pane.is_typing() {
            return;
        }
        let esc = key.code == KeyCode::Esc && key.modifiers.is_empty();
        match (self.pane, esc) {
            (Pane::Terminal(Keys::ShellHoldingEsc(_)), true) => {
                self.pane = Pane::Terminal(Keys::Gzy);
                self.refresh();
            }
            (Pane::Terminal(Keys::ShellHoldingEsc(_)), false) => {
                self.pane = Pane::Terminal(Keys::Shell);
                self.send_keys(&[KeyEvent::from(KeyCode::Esc), key]);
            }
            (_, true) => self.pane = Pane::Terminal(Keys::ShellHoldingEsc(now)),
            (_, false) => self.send_keys(&[key]),
        }
    }

    /// Types `keys` into the shell, showing why in the status line if it cannot take them.
    fn send_keys(&mut self, keys: &[KeyEvent]) {
        let Ok(shell) = &mut self.shell else {
            return;
        };
        if let Err(report) = keys.iter().try_for_each(|key| shell.send_key(*key)) {
            self.message = Some(report.format_current_context().to_string());
        }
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

    /// The selected entry in the focused list; `None` in the log.
    pub(crate) fn selected(&self) -> Option<&Entry> {
        let Focus::Status(side) = self.focus else {
            return None;
        };
        self.entries(side).get(self.list(side).selected()?)
    }

    /// The selected commit in the log.
    pub(crate) fn selected_commit(&self) -> Option<&Commit> {
        let history = self.log.history.as_ref().ok()?;
        history.commits().get(self.log.state.selected()?)
    }

    /// The selected file of the open commit.
    pub(crate) fn commit_file(&self) -> Option<&Entry> {
        self.log.files.as_ref()?.selected()
    }

    /// Lists the selected commit's files in place of the log; in any other list, selects the diff's hunks.
    fn enter(&mut self) {
        let commit = match (self.focus, &self.log.files) {
            (Focus::Log, None) => self.selected_commit().cloned(),
            _ => return self.focus_diff(),
        };
        let Some(commit) = commit else {
            return;
        };
        let changes = self
            .repo
            .changes(&commit.id)
            .map_err(|report| report.format_current_context().to_string());
        let empty = changes
            .as_ref()
            .map_or(true, |changes| changes.files.is_empty());
        self.log.files = Some(CommitFiles {
            commit,
            changes,
            state: ListState::default().with_selected((!empty).then_some(0)),
        });
        self.reload_diff();
    }

    /// Closes the open commit back to the log.
    fn close_commit(&mut self) {
        if self.log.files.take().is_some() && self.focus == Focus::Log {
            self.reload_diff();
        }
    }

    fn move_selection(&mut self, delta: isize) {
        match (self.focus, &mut self.log.files) {
            (Focus::Status(side), _) => {
                let len = self.entries(side).len();
                if Self::step(self.list_mut(side), len, delta) {
                    self.reload_diff();
                }
            }
            (Focus::Log, Some(files)) => {
                let len = files
                    .changes
                    .as_ref()
                    .map_or(0, |changes| changes.files.len());
                if Self::step(&mut files.state, len, delta) {
                    self.reload_diff();
                }
            }
            (Focus::Log, None) => self.move_commit(delta),
        }
    }

    /// Moves `state`'s selection `delta` rows within a list of `len`; whether it moved.
    fn step(state: &mut ListState, len: usize, delta: isize) -> bool {
        let Some(current) = state.selected() else {
            return false;
        };
        let next = current
            .saturating_add_signed(delta)
            .min(len.saturating_sub(1));
        state.select(Some(next));
        next != current
    }

    /// Loads the newly selected file's diff from its top.
    fn reload_diff(&mut self) {
        self.diff_scroll = 0;
        self.hunk = 0;
        self.load_diff();
    }

    fn move_commit(&mut self, delta: isize) {
        let (Ok(history), Some(current)) = (&mut self.log.history, self.log.state.selected())
        else {
            return;
        };
        let last = history.commits().len().saturating_sub(1);
        let next = current.saturating_add_signed(delta).min(last);
        self.log.state.select(Some(next));
        if history.is_complete() || last - next > self.log.height {
            return;
        }
        if let Err(report) = history.load_page(&self.repo) {
            self.log.history = Err(report.format_current_context().to_string());
            self.log.state.select(None);
        }
    }

    /// Tab order: unstaged list, staged list, log, terminal. In the diff pane, Tab swaps the diff's side.
    fn cycle_pane(&mut self, cycle: Cycle) {
        use Side::{Staged, Unstaged};
        let (pane, focus) = match (cycle, self.pane, self.focus) {
            (Cycle::Next, Pane::Terminal(_), _) => (Pane::Files, Focus::Status(Unstaged)),
            (Cycle::Next, pane, Focus::Status(Unstaged)) => (pane, Focus::Status(Staged)),
            (Cycle::Next, _, Focus::Status(Staged)) => (Pane::Files, Focus::Log),
            (Cycle::Next, _, Focus::Log) => (Pane::Terminal(Keys::Gzy), Focus::Log),
            (Cycle::Previous, Pane::Terminal(_), _) => (Pane::Files, Focus::Log),
            (Cycle::Previous, _, Focus::Log) => (Pane::Files, Focus::Status(Staged)),
            (Cycle::Previous, pane, Focus::Status(Staged)) => (pane, Focus::Status(Unstaged)),
            (Cycle::Previous, _, Focus::Status(Unstaged)) => {
                (Pane::Terminal(Keys::Gzy), Focus::Status(Unstaged))
            }
        };
        self.pane = pane;
        if focus != self.focus {
            self.focus = focus;
            self.reload_diff();
        }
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
        let (Focus::Status(side), Some(entry)) = (self.focus, self.selected()) else {
            return;
        };
        let result = match side {
            Side::Unstaged => self.repo.stage(entry),
            Side::Staged => self.repo.unstage(entry),
        };
        match result {
            Ok(()) => self.refresh(),
            Err(report) => self.message = Some(report.format_current_context().to_string()),
        }
    }

    /// Re-reads status and the log, keeping each list on the same file or commit where it still exists. On a
    /// status failure the last status stays on screen and the status line says why.
    pub(crate) fn refresh(&mut self) {
        self.refresh_log();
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

    /// Re-reads the log from the current `HEAD`, as many pages as were read, and one more if the selected
    /// commit is not among them. The selected commit stays selected, else the top one is.
    fn refresh_log(&mut self) {
        let selected = self.selected_commit().map(|commit| commit.id.clone());
        let pages = self.log.history.as_ref().map_or(1, History::pages);
        let history = History::read(&self.repo, pages).and_then(|mut history| {
            if selected
                .as_ref()
                .is_some_and(|id| history.position(id).is_none())
            {
                history.load_page(&self.repo)?;
            }
            Ok(history)
        });
        match history {
            Ok(history) => {
                let index = selected.and_then(|id| history.position(&id)).unwrap_or(0);
                self.log
                    .state
                    .select((!history.commits().is_empty()).then_some(index));
                let open = self
                    .log
                    .files
                    .as_ref()
                    .map(|files| files.commit.id.as_str());
                if open.is_some_and(|id| history.position(id).is_none()) {
                    self.close_commit();
                }
                self.log.history = Ok(history);
            }
            Err(report) => {
                self.log.history = Err(report.format_current_context().to_string());
                self.log.state.select(None);
                self.close_commit();
            }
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

    /// Loads the selected file's diff, keeping the hunk selection within it. Keys in the diff pane go back to
    /// the file list when it has no hunks to select.
    pub(crate) fn load_diff(&mut self) {
        let diff = match (self.focus, &self.log.files) {
            (Focus::Status(side), _) => self.selected().map(|entry| self.diff_of(side, entry)),
            (Focus::Log, Some(files)) => files.diff(&self.repo),
            (Focus::Log, None) => None,
        };
        self.diff =
            diff.map(|diff| diff.map_err(|report| report.format_current_context().to_string()));
        self.hunk = self.hunk.min(self.hunks().len().saturating_sub(1));
        if self.pane == Pane::Diff && self.hunks().is_empty() {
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
    use crate::{
        git::{diff::LineKind, log::PAGE},
        test_support::TempRepo,
    };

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
    fn tab_cycles_unstaged_staged_log_terminal_and_backtab_reverses() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        let mut visit = |code| {
            press(&mut app, code);
            (app.pane, app.focus)
        };

        let forward = [KeyCode::Tab; 4].map(&mut visit);
        let back = [KeyCode::BackTab; 4].map(&mut visit);

        use {Focus::*, Pane::*, Side::*};
        let terminal = Terminal(Keys::Gzy);
        assert_eq!(
            (forward, back),
            (
                [
                    (Files, Status(Staged)),
                    (Files, Log),
                    (terminal, Log),
                    (Files, Status(Unstaged))
                ],
                [
                    (terminal, Status(Unstaged)),
                    (Files, Log),
                    (Files, Status(Staged)),
                    (Files, Status(Unstaged))
                ],
            )
        );
    }

    fn selected_subject(app: &App) -> Option<&str> {
        app.selected_commit().map(|commit| commit.subject.as_str())
    }

    fn commits_read(app: &App) -> usize {
        app.log
            .history
            .as_ref()
            .map_or(0, |history| history.commits().len())
    }

    #[test]
    fn moving_within_a_screen_of_the_last_commit_read_reads_the_next_page() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 50);
        let mut app = repo.app();
        app.focus = Focus::Log;
        app.log.height = 10;
        let mut down = |count| {
            (0..count).for_each(|_| {
                press(&mut app, KeyCode::Char('j'));
            });
            (
                commits_read(&app),
                selected_subject(&app).map(str::to_owned),
            )
        };

        // Row 188 is 11 rows from the last one read, row 189 is 10.
        let short_of_a_screen = down(188);
        let within_a_screen = down(1);

        assert_eq!(
            (short_of_a_screen, within_a_screen),
            (
                (PAGE, Some("c62".to_owned())),
                (PAGE + 50, Some("c61".to_owned()))
            )
        );
    }

    #[test]
    fn refresh_keeps_the_selected_commit_when_new_commits_push_it_past_the_pages_read() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE);
        let mut app = repo.app();
        app.focus = Focus::Log;
        (0..PAGE - 2).for_each(|_| {
            press(&mut app, KeyCode::Char('j'));
        });
        let before = selected_subject(&app).map(str::to_owned);
        repo.git(["commit", "-q", "--allow-empty", "-m", "new 1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "new 2"]);

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(
            (
                before.as_deref(),
                selected_subject(&app),
                app.log.state.selected()
            ),
            (Some("c2"), Some("c2"), Some(PAGE))
        );
    }

    #[test]
    fn refresh_selects_the_top_commit_once_the_selected_one_leaves_the_history() {
        let repo = TempRepo::new();
        ["a", "b", "c"].into_iter().for_each(|subject| {
            repo.git(["commit", "-q", "--allow-empty", "-m", subject]);
        });
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Char('j'));
        repo.git(["checkout", "-q", "-b", "other", "HEAD~2"]);
        ["d", "e"].into_iter().for_each(|subject| {
            repo.git(["commit", "-q", "--allow-empty", "-m", subject]);
        });

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(selected_subject(&app), Some("e"));
    }

    fn commit_file_path(app: &App) -> Option<PathBuf> {
        app.commit_file().map(|entry| entry.path.clone())
    }

    #[test]
    fn enter_lists_a_commits_files_with_each_ones_diff_and_esc_returns_to_the_commit() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        repo.git(["add", "a"]);
        repo.git(["commit", "-q", "-m", "first"]);
        repo.write("a", "2\n");
        repo.write("b", "b\n");
        repo.git(["add", "-A"]);
        repo.git(["commit", "-q", "-m", "second"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "third"]);
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Char('j'));

        press(&mut app, KeyCode::Enter);
        let first = (commit_file_path(&app), diff_lines(&app));
        press(&mut app, KeyCode::Char('j'));
        let second = (commit_file_path(&app), diff_lines(&app));
        press(&mut app, KeyCode::Enter);
        let hunks = app.pane;
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);

        use LineKind::*;
        assert_eq!(
            (first, second, hunks),
            (
                (
                    Some(PathBuf::from("a")),
                    vec![(Removed, "1".to_owned()), (Added, "2".to_owned())]
                ),
                (Some(PathBuf::from("b")), vec![(Added, "b".to_owned())]),
                Pane::Diff,
            )
        );
        assert_eq!(
            (
                app.pane,
                app.log.files.is_some(),
                selected_subject(&app),
                app.diff.is_none()
            ),
            (Pane::Files, false, Some("second"), true)
        );
    }

    #[test]
    fn a_refresh_keeps_an_open_commit_until_it_leaves_the_history() {
        let repo = TempRepo::new();
        ["a", "b"].into_iter().for_each(|subject| {
            repo.write("f", subject);
            repo.git(["add", "f"]);
            repo.git(["commit", "-q", "-m", subject]);
        });
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);
        let open_subject = |app: &App| {
            let files = app.log.files.as_ref();
            files.map(|files| files.commit.subject.clone())
        };
        repo.git(["commit", "-q", "--allow-empty", "-m", "c"]);

        press(&mut app, KeyCode::Char('r'));
        let kept = (open_subject(&app), commit_file_path(&app));
        repo.git(["reset", "-q", "--hard", "HEAD~2"]);
        press(&mut app, KeyCode::Char('r'));

        assert_eq!(
            (
                kept,
                open_subject(&app),
                selected_subject(&app),
                app.diff.is_none()
            ),
            (
                (Some("b".to_owned()), Some(PathBuf::from("f"))),
                None,
                Some("a"),
                true
            )
        );
    }

    #[test]
    fn e_on_the_terminal_edits_the_file_last_selected_in_a_list() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("g.txt", "g\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::BackTab);

        let flow = press(&mut app, KeyCode::Char('e'));

        let edit = Edit {
            path: repo.path().join("g.txt"),
            line: None,
        };
        assert_eq!(flow, Flow::Switch(Some(edit)));
    }

    #[test]
    fn list_keys_do_nothing_on_the_terminal() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("g.txt", "g\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::BackTab);

        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            (selected_path(&app), app.entries(Side::Staged).len()),
            (Some(Path::new("a.txt")), 0)
        );
    }

    /// Focuses the terminal and hands it the keys, returning when.
    fn type_in_terminal(app: &mut App) -> Instant {
        press(app, KeyCode::BackTab);
        press(app, KeyCode::Enter);
        assert_eq!(app.pane, Pane::Terminal(Keys::Shell));
        Instant::now()
    }

    fn shell(app: &mut App) -> &mut Shell {
        app.shell.as_mut().unwrap()
    }

    const ESC: KeyEvent = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

    #[test]
    fn in_input_mode_gzy_keys_go_to_the_shell() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        type_in_terminal(&mut app);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        let flows = [KeyCode::Tab, KeyCode::Char('q'), KeyCode::Char('e')]
            .map(|code| press(&mut app, code));
        shell(&mut app).wait_for_screen("qe");
        // The tty answers ^C by killing `cat`, and by flushing its echo, so this is checked separately.
        let interrupted = app.handle(ctrl_c);

        assert_eq!(
            (flows, interrupted, app.pane),
            (
                [Flow::Continue, Flow::Continue, Flow::Continue],
                Flow::Continue,
                Pane::Terminal(Keys::Shell)
            )
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while shell(&mut app).exited().unwrap().is_none() {
            assert!(Instant::now() < deadline, "Ctrl-c never reached the shell");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn esc_esc_leaves_input_mode_sending_neither_and_refreshes() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        let start = type_in_terminal(&mut app);
        repo.write("new.txt", "n\n");

        app.handle_at(ESC, start);
        app.handle_at(ESC, start + Duration::from_millis(299));

        assert_eq!(
            (app.pane, app.entries(Side::Unstaged).len()),
            (Pane::Terminal(Keys::Gzy), 1)
        );
        shell(&mut app).write(b"after").unwrap();
        shell(&mut app).wait_for_screen("after");
        assert_eq!(
            shell(&mut app).parser().screen().contents(),
            "after",
            "an Esc reached the shell"
        );
    }

    #[test]
    fn a_single_esc_reaches_the_shell_before_the_next_key() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        let start = type_in_terminal(&mut app);

        app.handle_at(ESC, start);
        app.handle_at(
            KeyEvent::from(KeyCode::Char('x')),
            start + Duration::from_millis(100),
        );

        assert_eq!(app.pane, Pane::Terminal(Keys::Shell));
        shell(&mut app).wait_for_screen("^[x");
    }

    #[test]
    fn a_held_esc_reaches_the_shell_at_its_deadline() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        let start = type_in_terminal(&mut app);
        app.handle_at(ESC, start);

        app.tick(start + Duration::from_millis(299));
        shell(&mut app).write(b"|").unwrap();
        shell(&mut app).wait_for_screen("|");
        app.tick(start + Duration::from_millis(300));

        shell(&mut app).wait_for_screen("|^[");
        assert_eq!(app.pane, Pane::Terminal(Keys::Shell));
    }

    #[test]
    fn escs_300ms_apart_are_two_escs_not_a_leave() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        let start = type_in_terminal(&mut app);
        let second = start + Duration::from_millis(300);

        app.handle_at(ESC, start);
        app.handle_at(ESC, second);

        assert_eq!(app.pane, Pane::Terminal(Keys::ShellHoldingEsc(second)));
        shell(&mut app).wait_for_screen("^[");
    }

    #[test]
    fn a_shell_that_exits_ends_input_mode_and_enter_restarts_it() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        type_in_terminal(&mut app);
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.handle(ctrl_d);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.tick(Instant::now()) {
            assert!(
                Instant::now() < deadline,
                "the shell's exit was never noticed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            (app.pane, app.shell.as_ref().err().map(String::as_str)),
            (
                Pane::Terminal(Keys::Gzy),
                Some("shell exited (code 0) - Enter to restart")
            )
        );

        press(&mut app, KeyCode::Enter);

        assert_eq!(app.pane, Pane::Terminal(Keys::Shell));
        press(&mut app, KeyCode::Char('z'));
        shell(&mut app).wait_for_screen("z");
    }

    #[test]
    fn enter_restarts_a_shell_that_exited_while_gzy_was_not_looking() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.shell = Ok(Shell::spawn(CommandBuilder::new("true"), Size::new(80, 24)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while shell(&mut app).exited().unwrap().is_none() {
            assert!(Instant::now() < deadline, "`true` never exited");
            std::thread::sleep(Duration::from_millis(10));
        }

        type_in_terminal(&mut app);

        press(&mut app, KeyCode::Char('z'));
        shell(&mut app).wait_for_screen("z");
    }

    #[test]
    fn enter_retries_a_shell_that_cannot_start_and_keeps_the_keys() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.shell_command = CommandBuilder::new("/nonexistent/gzy-shell");
        app.shell = Err("earlier failure".into());
        press(&mut app, KeyCode::BackTab);

        press(&mut app, KeyCode::Enter);

        let message = app.shell.as_ref().err().map(String::as_str);
        assert_eq!(app.pane, Pane::Terminal(Keys::Gzy));
        assert!(
            message.is_some_and(|message| message.starts_with("no shell: ")),
            "{message:?}"
        );
    }

    #[test]
    fn refreshing_with_nothing_changed_keeps_the_terminal_focused() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        press(&mut app, KeyCode::BackTab);

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(app.pane, Pane::Terminal(Keys::Gzy));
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
            (Focus::Status(Side::Staged), Some(Path::new("f.txt")))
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

    #[test]
    fn an_lsp_change_is_taken_once_and_asks_for_one_redraw() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.server.wait_started(Duration::from_secs(10)).unwrap();
        app.server.start_fake_lsp(repo.path()).unwrap();
        let ready = vec![LspClient {
            name: "fake".to_owned(),
            state: crate::nvim::ClientState::Ready,
        }];

        let deadline = Instant::now() + Duration::from_secs(5);
        while !(app.update_lsp() && app.lsp.as_ref() == Ok(&ready)) {
            assert!(
                Instant::now() < deadline,
                "the fake LSP client never showed, last {:?}",
                app.lsp
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(!app.update_lsp());
    }

    #[test]
    fn once_nvim_has_started_an_idle_step_warms_the_changed_files_lsp_once() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.server.wait_started(Duration::from_secs(10)).unwrap();
        app.server.enable_fake_lsp("text", repo.path()).unwrap();
        let ready = vec![LspClient {
            name: "fake".to_owned(),
            state: crate::nvim::ClientState::Ready,
        }];

        let deadline = Instant::now() + Duration::from_secs(5);
        while !(app.warm_lsp() | app.update_lsp() && app.lsp.as_ref() == Ok(&ready)) {
            assert!(
                Instant::now() < deadline,
                "the fake LSP client never started, last {:?}",
                app.lsp
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(!app.server.wants_warming());
    }
}
