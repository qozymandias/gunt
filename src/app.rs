//! App state, the event loop and key dispatch. Rendering lives in `ui`.

use std::{
    collections::HashSet,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use portable_pty::CommandBuilder;
use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    layout::{Rect, Size},
    widgets::ListState,
};
use rootcause::prelude::*;
use tracing::{Dispatch, dispatcher};

use crate::{
    diff_load::{DiffJob, DiffLoader},
    git::{
        IndexWrite, Repo,
        commit::CommitOutcome,
        diff::{DiffLine, FileDiff, Hunk, LineKind, Side},
        log::{Changes, Commit, History},
        patch::{LinePatch, Selection},
        push::{Force, PushOutcome},
        status::{Entry, File, Status},
    },
    nvim::{Edit, LspClient, Server},
    paint::{Paint, PaintLoader, Snapshots},
    refresh_load::{LogJob, LogRefresh, RefreshJob, RefreshLoader, Refreshed, StageJob},
    switch::Landing,
    terminal::Shell,
    tree::{Key, Node, Row, View},
};

/// How often the event loop checks for shell output while no event arrives: one frame at 60Hz.
const FRAME: Duration = Duration::from_millis(16);

/// How soon a second Esc must follow the first to leave input mode, and so how long a single Esc is held back.
const ESC_PAIR: Duration = Duration::from_millis(300);

const COMMIT_STOPPED: &str = "the commit thread stopped without saying how git commit went";
const COMMIT_RUNNING: &str = "a commit is running - quit once it finishes";
const PUSH_STOPPED: &str = "the push thread stopped without saying how git push went";
const PUSH_RUNNING: &str = "a push is running - quit once it finishes";
const CHANGES_STOPPED: &str = "the thread reading the commit's files stopped without listing them";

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
    pub(crate) files: FileList,
    /// Tree or flat, for the Files list.
    pub(crate) view: View,
    pub(crate) log: LogList,
    /// What the diff pane shows: the last diff read, which a pending one replaces once read.
    pub(crate) diff: Diff,
    pub(crate) diff_load: DiffLoader,
    pub(crate) refresh_load: RefreshLoader,
    /// The syntax highlighting of `diff`, once nvim has given it.
    pub(crate) paint: Option<Paint>,
    pub(crate) paint_load: PaintLoader,
    pub(crate) diff_scroll: usize,
    /// Rows the diff pane had, and rows the diff renders to, at the last draw; bounds half-page scrolling.
    pub(crate) diff_height: usize,
    pub(crate) diff_rows: usize,
    /// Shown in the status line until the next key press.
    pub(crate) message: Option<String>,
    /// Open while asking what to do with nvim's unsaved buffers before quitting.
    pub(crate) quit_prompt: Option<QuitPrompt>,
    pub(crate) commit_prompt: CommitPrompt,
    pub(crate) push: Push,
    /// What git printed when it last refused, shown in the diff pane until the next key that is not a scroll.
    pub(crate) refusal: Option<Refusal>,
    pub(crate) landing: Option<Landing>,
    /// The terminal pane's shell, or why it is not running.
    pub(crate) shell: Result<Shell, String>,
    /// What Enter runs to restart the shell.
    pub(crate) shell_command: CommandBuilder,
    /// The terminal pane's inner size at the last draw, for a restarted shell.
    pub(crate) shell_size: Size,
    /// The nvim server's LSP clients, or why nvim's report of them could not be read.
    pub(crate) lsp: Result<Vec<LspClient>, String>,
    /// Whether the terminal pane takes a share of the screen and a place in the Tab ring.
    pub(crate) terminal_shown: bool,
    pub(crate) lists: Lists,
}

/// Whether the Files and Log lists show a read yet: the first is made on the refresh worker after the first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lists {
    Unread,
    Read,
}

pub(crate) struct QuitPrompt {
    /// nvim's names for the buffers with unsaved changes: absolute, or empty when unnamed.
    pub(crate) buffers: Vec<PathBuf>,
    /// Why the last write, or the check for unsaved buffers, failed.
    pub(crate) error: Option<String>,
}

/// The commit message being written, and the commit it started.
#[derive(Default)]
pub(crate) struct CommitPrompt {
    /// Whether the prompt has the keys.
    pub(crate) open: bool,
    /// Kept when the prompt closes or git refuses the commit; cleared once committed.
    pub(crate) draft: String,
    pending: Option<Receiver<Result<CommitOutcome, String>>>,
}

impl CommitPrompt {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// The running push, and whether a rejected one waits on y/n to be forced.
#[derive(Default)]
pub(crate) struct Push {
    /// The rejected branch, while the next key answers whether to force it.
    pub(crate) asking_force: Option<String>,
    /// The branch being pushed comes back with git's outcome.
    pending: Option<Receiver<Result<(String, PushOutcome), String>>>,
}

impl Push {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// The branch a push is of.
enum PushTarget {
    /// The one `HEAD` is on when the push runs.
    Current,
    Branch(String),
}

pub(crate) struct Refusal {
    pub(crate) of: Action,
    /// Everything git, its hooks and the remote printed.
    pub(crate) output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Commit,
    Push,
}

/// One of the lists in the left column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    Files,
    Log,
}

/// A file list's selected row, and the directories collapsed in it: the Files list, or an open commit's files.
#[derive(Default)]
pub(crate) struct FileList {
    pub(crate) state: ListState,
    pub(crate) collapsed: HashSet<PathBuf>,
    /// Rows the list showed at the last draw; `^j`/`^k` move half of them.
    pub(crate) height: usize,
}

impl FileList {
    /// Expands every collapsed directory above the file at `path`.
    fn expand_to(&mut self, path: &std::path::Path) {
        path.ancestors().skip(1).for_each(|dir| {
            self.collapsed.remove(dir);
        });
    }

    /// Collapses the directory at `path`, or expands it if collapsed.
    fn toggle(&mut self, path: PathBuf) {
        if !self.collapsed.remove(&path) {
            self.collapsed.insert(path);
        }
    }

    /// The visible rows of `files`, the list's files, in `view`.
    pub(crate) fn rows(&self, view: View, files: &[impl AsRef<Path>]) -> Vec<Row> {
        view.rows(files, &self.collapsed)
    }

    fn selected_row(&self, view: View, files: &[impl AsRef<Path>]) -> Option<Row> {
        self.rows(view, files)
            .into_iter()
            .nth(self.state.selected()?)
    }

    /// The selected row, as a key that finds it again.
    fn selected_key(&self, view: View, files: &[impl AsRef<Path>]) -> Option<Key> {
        self.selected_row(view, files)?.key(files)
    }

    /// Selects `key`'s row where it is a row, else the row at `index` clamped to the list.
    fn reselect(&mut self, view: View, files: &[impl AsRef<Path>], key: Option<Key>, index: usize) {
        let rows = self.rows(view, files);
        let found = key.and_then(|key| {
            rows.iter()
                .position(|row| row.key(files).as_ref() == Some(&key))
        });
        let selected = (!rows.is_empty()).then(|| found.unwrap_or(index.min(rows.len() - 1)));
        self.state.select(selected);
    }

    /// Moves from `from` to the other view keeping the selected file. A selected directory gives way to its first
    /// file in tree order, and a file's collapsed directories expand.
    fn switch_view(&mut self, from: View, files: &[impl AsRef<Path>]) {
        let index = self.state.selected().unwrap_or(0);
        let key = match self.selected_key(from, files) {
            Some(Key::Dir(path)) => Self::first_file(files, &path),
            key => key,
        };
        let to = from.other();
        if let (View::Tree, Some(Key::File(path))) = (to, &key) {
            self.expand_to(path);
        }
        self.reselect(to, files, key, index);
    }

    /// The first file under the directory at `dir` in the fully expanded tree.
    fn first_file(files: &[impl AsRef<Path>], dir: &Path) -> Option<Key> {
        let rows = View::Tree.rows(files, &HashSet::new());
        rows.iter()
            .skip_while(|row| row.key(files) != Some(Key::Dir(dir.to_owned())))
            .find(|row| matches!(row.node, Node::File(_)))?
            .key(files)
    }

    /// `files`' files under the directory at `dir`, collapsed ones too, in tree order. A file may share a
    /// directory's path, and is not under it.
    fn files_under<'a, T: AsRef<Path>>(files: &'a [T], dir: &Path) -> Vec<&'a T> {
        View::Tree
            .rows(files, &HashSet::new())
            .into_iter()
            .filter_map(|row| match row.node {
                Node::File(index) => files.get(index),
                Node::Dir { .. } => None,
            })
            .filter(|file| file.as_ref() != dir && file.as_ref().starts_with(dir))
            .collect()
    }
}

/// The log list: `HEAD`'s commits as far as read, or why they could not be.
pub(crate) struct LogList {
    pub(crate) history: Result<History, String>,
    pub(crate) state: ListState,
    /// Rows the list, or an open commit's files in its place, showed at the last draw: the next page is read once
    /// the selection is that close to the end, and `^j`/`^k` move half of them.
    pub(crate) height: usize,
    /// The commit Enter opened, whose files are listed in place of the log until Esc.
    pub(crate) files: Option<CommitFiles>,
}

/// A commit's files, against its first parent.
pub(crate) struct CommitFiles {
    pub(crate) commit: Commit,
    pub(crate) changes: Listing,
    pub(crate) list: FileList,
}

/// An open commit's files: being read on a thread of their own, or read, or why they could not be.
pub(crate) enum Listing {
    Reading(Receiver<Result<Changes, String>>),
    Read(Result<Changes, String>),
}

impl CommitFiles {
    /// The files listed; none while being read or when they could not be.
    pub(crate) fn entries(&self) -> &[Entry] {
        match &self.changes {
            Listing::Read(Ok(changes)) => &changes.files,
            Listing::Reading(_) | Listing::Read(Err(_)) => &[],
        }
    }

    /// Takes the files once read, selecting the first; whether they were read just now.
    fn poll(&mut self) -> bool {
        let Listing::Reading(reading) = &self.changes else {
            return false;
        };
        let changes = match reading.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(changes) => changes,
            Err(TryRecvError::Disconnected) => Err(CHANGES_STOPPED.to_owned()),
        };
        self.show(changes);
        true
    }

    /// Takes the files, waiting for them to be read; whether they were being read.
    fn settle(&mut self) -> bool {
        let Listing::Reading(reading) = &self.changes else {
            return false;
        };
        let changes = reading
            .recv()
            .unwrap_or_else(|_| Err(CHANGES_STOPPED.to_owned()));
        self.show(changes);
        true
    }

    fn show(&mut self, changes: Result<Changes, String>) {
        self.changes = Listing::Read(changes);
        let first = (!self.entries().is_empty()).then_some(0);
        self.list.state.select(first);
    }

    pub(crate) fn rows(&self, view: View) -> Vec<Row> {
        self.list.rows(view, self.entries())
    }

    pub(crate) fn selected_row(&self, view: View) -> Option<Row> {
        self.list.selected_row(view, self.entries())
    }

    /// The selected file; `None` on a directory.
    pub(crate) fn selected(&self, view: View) -> Option<&Entry> {
        match self.selected_row(view)?.node {
            Node::File(index) => self.entries().get(index),
            Node::Dir { .. } => None,
        }
    }

    /// The selected row's diff to read; `None` when no row is selected.
    fn diff_job(&self, view: View) -> Option<DiffJob> {
        let Listing::Read(Ok(changes)) = &self.changes else {
            return None;
        };
        let (base, commit) = (changes.base.clone(), self.commit.id.clone());
        Some(match self.selected_row(view)?.node {
            Node::Dir { path, .. } => DiffJob::CommitDir {
                base,
                commit,
                entries: FileList::files_under(self.entries(), &path)
                    .into_iter()
                    .cloned()
                    .collect(),
                path,
            },
            Node::File(index) => DiffJob::Commit {
                base,
                commit,
                entry: self.entries().get(index)?.clone(),
            },
        })
    }
}

/// What the diff pane shows.
#[derive(Debug)]
pub(crate) enum Diff {
    /// The selected file's diff, a section per side it changed on, or the open commit's selected file's; empty
    /// when nothing is selected.
    File {
        /// The worktree file whose sections these are; `None` for a commit's file, or none.
        path: Option<PathBuf>,
        sections: Vec<Section>,
    },
    /// Each file under the selected directory, collapsed ones too, in tree order, with its sections.
    Dir {
        path: PathBuf,
        files: Vec<(DirFile, Vec<Section>)>,
    },
}

/// A file in a directory's diff: a worktree file, or an open commit's.
#[derive(Debug)]
pub(crate) enum DirFile {
    Worktree(File),
    Commit(Entry),
}

impl DirFile {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Worktree(file) => &file.path,
            Self::Commit(entry) => &entry.path,
        }
    }

    /// The entry `section`, one of its sections, diffs.
    pub(crate) fn entry(&self, section: &Section) -> Option<&Entry> {
        match self {
            Self::Worktree(file) => file.side(section.side?),
            Self::Commit(entry) => Some(entry),
        }
    }
}

impl Diff {
    pub(crate) fn empty() -> Self {
        Diff::File {
            path: None,
            sections: vec![],
        }
    }

    /// The selected file's sections; none for a directory, whose diff has no hunk keys.
    fn sections(&self) -> &[Section] {
        match self {
            Diff::File { sections, .. } => sections,
            Diff::Dir { .. } => &[],
        }
    }

    /// What `space` at hunk index `hunk` stages: the hunk, its section's side, and the worktree file's path.
    fn target(&self, hunk: usize) -> Option<(Option<&Path>, Option<Side>, &Hunk)> {
        let path = match self {
            Diff::File { path, .. } => path.as_deref(),
            Diff::Dir { .. } => None,
        };
        self.sections()
            .iter()
            .flat_map(|section| section.hunks().iter().map(|at| (path, section.side, at)))
            .nth(hunk)
    }
}

/// One side's diff of the selected file, or why it could not be shown.
#[derive(Debug)]
pub(crate) struct Section {
    /// `None` for a commit's file.
    pub(crate) side: Option<Side>,
    /// What its lines are highlighted from.
    pub(crate) snapshots: Snapshots,
    pub(crate) diff: Result<FileDiff, String>,
}

impl Section {
    pub(crate) fn new(
        side: Option<Side>,
        snapshots: Snapshots,
        diff: rootcause::Result<FileDiff>,
    ) -> Self {
        Self {
            side,
            snapshots,
            diff: diff.map_err(|report| report.format_current_context().to_string()),
        }
    }

    /// Its hunks; none when it failed.
    pub(crate) fn hunks(&self) -> &[Hunk] {
        match &self.diff {
            Ok(diff) => diff.hunks(),
            Err(_) => &[],
        }
    }

    /// Each of its lines with its position: its hunk's index across the file's sections, given that this section's
    /// first hunk is `start`, and its index within that hunk.
    fn positioned(&self, start: usize) -> impl Iterator<Item = ((usize, usize), &DiffLine)> {
        self.hunks()
            .iter()
            .enumerate()
            .flat_map(move |(local, hunk)| {
                let lines = hunk.lines().iter().enumerate();
                lines.map(move |(line, diff_line)| ((start + local, line), diff_line))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pane {
    Files,
    Diff(Select),
    Terminal(Keys),
}

/// What `j`/`k` move over in the diff pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Select {
    Hunks,
    /// A cursor on line `line` of the selected hunk, and once `v` anchors a range, its other end as a hunk index
    /// across the file's sections and a line index within that hunk. Both ends stay in one section.
    Lines {
        line: usize,
        anchor: Option<(usize, usize)>,
    },
}

impl Select {
    /// The lines it covers while hunk `hunk` is selected, as hunk and line positions: the whole hunk, or the line
    /// cursor alone, or the range from the cursor to the anchor.
    pub(crate) fn range(self, hunk: usize) -> RangeInclusive<(usize, usize)> {
        match self {
            Self::Hunks => (hunk, 0)..=(hunk, usize::MAX),
            Self::Lines { line, anchor } => {
                let cursor = (hunk, line);
                let anchor = anchor.unwrap_or(cursor);
                cursor.min(anchor)..=cursor.max(anchor)
            }
        }
    }
}

/// Who gets the keys while the terminal pane is focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keys {
    /// gunt, as in the other panes; Enter hands them to the shell.
    Gunt,
    /// The shell, until Esc Esc.
    Shell,
    /// The shell, with an Esc pressed at this instant held back until it is clear whether a second one follows.
    ShellHoldingEsc(Instant),
}

impl Pane {
    /// Whether keys go to the shell rather than to gunt.
    pub(crate) fn is_typing(self) -> bool {
        matches!(self, Self::Terminal(Keys::Shell | Keys::ShellHoldingEsc(_)))
    }
}

impl App {
    /// Whether the next key answers the force question. It waits while keys go to the commit message or the shell,
    /// so that a `y` typed there forces nothing.
    pub(crate) fn is_asking_force(&self) -> bool {
        self.push.asking_force.is_some() && !self.commit_prompt.open && !self.pane.is_typing()
    }
}

#[derive(Clone, Copy)]
enum Cycle {
    Next,
    Previous,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Quit,
    /// Quit once nvim's unsaved buffers are known: at once when there are none, else after asking. The error, from
    /// the step that led here, goes in the question.
    TryQuit(Option<String>),
    /// Hand the terminal to nvim, opening the file given, or as nvim was left.
    Switch(Option<Edit>),
}

impl App {
    /// Starts `shell_command` in the terminal pane. A shell that fails to start leaves the pane showing why;
    /// the rest of gunt works without it.
    #[tracing::instrument(skip_all)]
    pub fn new(
        repo: Repo,
        server: Server,
        shell_command: CommandBuilder,
    ) -> rootcause::Result<Self> {
        let diff_load = DiffLoader::spawn(repo.clone())?;
        let refresh_load = RefreshLoader::spawn(repo.clone())?;
        let paint_load = PaintLoader::spawn(repo.clone())?;
        // The first draw resizes the shell to the pane.
        let shell_size = Size::new(80, 24);
        let mut app = Self {
            repo,
            server,
            status: Status::default(),
            focus: Focus::Files,
            pane: Pane::Files,
            hunk: 0,
            files: FileList::default(),
            view: View::Tree,
            log: LogList {
                history: Ok(History::default()),
                state: ListState::default(),
                height: 0,
                files: None,
            },
            diff: Diff::empty(),
            diff_load,
            refresh_load,
            paint: None,
            paint_load,
            diff_scroll: 0,
            diff_height: 0,
            diff_rows: 0,
            message: None,
            quit_prompt: None,
            commit_prompt: CommitPrompt::default(),
            push: Push::default(),
            refusal: None,
            landing: None,
            shell: Self::spawn_shell(&shell_command, shell_size),
            shell_command,
            shell_size,
            lsp: Ok(Vec::new()),
            terminal_shown: false,
            lists: Lists::Unread,
        };
        let log = app.log_job();
        app.refresh_load.load(RefreshJob {
            log: Some(log),
            index: IndexWrite::Skip,
        });
        Ok(app)
    }

    /// Draws and handles keys until the user quits, redrawing after any event, whenever the shell writes and
    /// whenever nvim's LSP clients change. nvim is left running on a quit for `quit_nvim`, so the caller can restore
    /// the terminal before waiting on it.
    /// Events are polled on this thread: a background stdin reader would steal keys from the nvim client that
    /// takes the terminal on `e`.
    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> rootcause::Result<()> {
        self.server.catch_interrupts()?;
        self.draw(terminal)?;
        loop {
            let flow = if event::poll(FRAME)? {
                match event::read()? {
                    // The viewport is fixed, so the terminal never asks for its size on its own.
                    Event::Resize(width, height) => {
                        terminal.resize(Rect::new(0, 0, width, height))?;
                        Flow::Continue
                    }
                    event => event
                        .as_key_press_event()
                        .map_or(Flow::Continue, |key| self.handle(key)),
                }
            } else {
                let exited = self.tick(Instant::now());
                let diff = self.poll_diff();
                let paint = self.poll_paint();
                let changes = self.poll_changes();
                let commit = self.poll_commit();
                let push = self.poll_push();
                let refresh = self.poll_refresh();
                let warm = self.warm_lsp();
                let failed = self.report_nvim_failure();
                let lsp = self.update_lsp();
                if exited
                    || diff
                    || paint
                    || changes
                    || commit
                    || push
                    || refresh
                    || warm
                    || failed
                    || lsp
                    || self.shell.as_ref().is_ok_and(Shell::take_output)
                {
                    Flow::Continue
                } else {
                    continue;
                }
            };
            match flow {
                Flow::Continue => {}
                Flow::Quit => return Ok(()),
                Flow::TryQuit(error) => {
                    if self.try_quit(terminal, error) == Flow::Quit {
                        return Ok(());
                    }
                }
                Flow::Switch(edit) => self.switch(terminal, edit)?,
            }
            // Note: while keys arrive faster than a frame the idle branch never runs, so a diff read meanwhile is
            // taken here.
            self.poll_commit();
            self.poll_push();
            self.poll_refresh();
            self.poll_changes();
            self.poll_diff();
            self.poll_paint();
            self.draw(terminal)?;
        }
    }

    /// Stops nvim, discarding unsaved changes, once `run` has returned from a quit the user answered.
    pub fn quit_nvim(&mut self) {
        self.server.quit();
    }

    /// Renders a frame and writes what changed to the terminal.
    #[tracing::instrument(skip_all)]
    pub(crate) fn draw(&mut self, terminal: &mut DefaultTerminal) -> rootcause::Result<()> {
        terminal.draw(|frame| self.render(frame))?;
        Ok(())
    }

    pub fn handle(&mut self, key: KeyEvent) -> Flow {
        self.handle_at(key, Instant::now())
    }

    /// Handles `key`, pressed at `now`.
    #[tracing::instrument(skip_all, fields(key = tracing::field::Empty))]
    pub(crate) fn handle_at(&mut self, key: KeyEvent, now: Instant) -> Flow {
        self.message = None;
        self.landing = None;
        if self.quit_prompt.is_some() {
            return self.answer_quit_prompt(key);
        }
        if self.commit_prompt.open {
            self.type_commit_message(key);
            return Flow::Continue;
        }
        if self.pane.is_typing() {
            self.type_key(key, now);
            return Flow::Continue;
        }
        if self.is_asking_force() {
            self.answer_force(key);
            return Flow::Continue;
        }
        // A key typed ahead of an open commit's files acts on them, as it would had they been read at once.
        self.settle_changes();
        // Recorded only here, as a key bound for the shell may be part of a password.
        tracing::Span::current().record("key", tracing::field::display(key.code));
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !(ctrl && matches!(key.code, KeyCode::Char('d' | 'u'))) && self.refusal.take().is_some()
        {
            self.diff_scroll = 0;
        }
        match (self.pane, key.code) {
            (Pane::Terminal(_), KeyCode::Char('c')) if ctrl => {
                self.type_in_shell();
                self.type_key(key, now);
            }
            // Note: a stray Ctrl-c (meant for a shell) must not quit; this arm also keeps it off any `c` binding.
            (_, KeyCode::Char('c')) if ctrl => {}
            (_, KeyCode::Char('c')) => self.open_commit_prompt(),
            (Pane::Terminal(_), KeyCode::Char('d')) if ctrl && self.refusal.is_none() => {
                self.scroll_shell(Scroll::Down);
            }
            (Pane::Terminal(_), KeyCode::Char('u')) if ctrl && self.refusal.is_none() => {
                self.scroll_shell(Scroll::Up);
            }
            (_, KeyCode::Char('d')) if ctrl => self.scroll_diff(Scroll::Down),
            (_, KeyCode::Char('u')) if ctrl => self.scroll_diff(Scroll::Up),
            (Pane::Files, KeyCode::Char('j')) if ctrl => {
                self.move_selection(self.half_list().cast_signed());
            }
            (Pane::Files, KeyCode::Char('k')) if ctrl => {
                self.move_selection(-self.half_list().cast_signed());
            }
            // Note: quitting would close the pipe git and its hooks write to, so a hook that prints is killed by
            // SIGPIPE.
            (_, KeyCode::Char('q')) if self.commit_prompt.is_pending() => {
                self.message = Some(COMMIT_RUNNING.to_owned());
            }
            (_, KeyCode::Char('q')) if self.push.is_pending() => {
                self.message = Some(PUSH_RUNNING.to_owned());
            }
            (_, KeyCode::Char('q')) => return self.ask_quit(),
            (_, KeyCode::Char('P')) => self.start_push(PushTarget::Current, Force::No),
            (_, KeyCode::Char('e')) => return self.edit(),
            (_, KeyCode::Tab) => self.cycle_pane(Cycle::Next),
            (_, KeyCode::BackTab) => self.cycle_pane(Cycle::Previous),
            (_, KeyCode::Char('r')) => self.refresh(),
            (_, KeyCode::Char('t')) => self.toggle_terminal(),
            (Pane::Files, KeyCode::Char('j') | KeyCode::Down) => self.move_selection(1),
            (Pane::Files, KeyCode::Char('k') | KeyCode::Up) => self.move_selection(-1),
            (Pane::Files, KeyCode::Enter) => self.enter(),
            (Pane::Files, KeyCode::Esc) if self.focus == Focus::Log => self.close_commit(),
            (Pane::Files, KeyCode::Char(' ')) => self.toggle_stage(),
            (Pane::Files, KeyCode::Char('`'))
                if self.focus == Focus::Files || self.log.files.is_some() =>
            {
                self.toggle_view()
            }
            (Pane::Diff(Select::Hunks), KeyCode::Char('j') | KeyCode::Down) => self.move_hunk(1),
            (Pane::Diff(Select::Hunks), KeyCode::Char('k') | KeyCode::Up) => self.move_hunk(-1),
            (Pane::Diff(Select::Lines { .. }), KeyCode::Char('j') | KeyCode::Down) => {
                self.move_line(1);
            }
            (Pane::Diff(Select::Lines { .. }), KeyCode::Char('k') | KeyCode::Up) => {
                self.move_line(-1);
            }
            (Pane::Diff(Select::Hunks), KeyCode::Esc) => self.pane = Pane::Files,
            (Pane::Diff(Select::Lines { .. }), KeyCode::Esc) => {
                self.pane = Pane::Diff(Select::Hunks);
            }
            (Pane::Diff(_), KeyCode::Char('v')) => self.select_lines(),
            (Pane::Diff(_), KeyCode::Char(' ')) => self.stage_selection(),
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
        // The shell may have exited since the last idle tick, for instance while gunt was suspended in nvim.
        self.reap_shell();
        if self.shell.is_err() {
            self.shell = Self::spawn_shell(&self.shell_command, self.shell_size);
        }
        if let Ok(shell) = &self.shell {
            shell.scroll_to_bottom();
            self.pane = Pane::Terminal(Keys::Shell);
        }
    }

    fn scroll_shell(&self, scroll: Scroll) {
        if let Ok(shell) = &self.shell {
            shell.scroll(scroll);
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

    /// Once nvim has started, asks it to load the changed files that start their LSP clients, those with an
    /// unstaged change first. Returns whether that failed, which shows in the message line.
    pub(crate) fn warm_lsp(&mut self) -> bool {
        if self.lists == Lists::Unread || !self.server.wants_warming() {
            return false;
        }
        let (unstaged, staged) = self
            .status
            .files
            .iter()
            .partition::<Vec<_>, _>(|file| file.unstaged.is_some());
        let paths = unstaged
            .into_iter()
            .chain(staged)
            .map(|file| self.repo.root().join(&file.path))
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

    /// Shows why nvim failed to start in the message line, once per nvim, rather than only on the next `e`.
    /// Returns whether it did.
    fn report_nvim_failure(&mut self) -> bool {
        let Some(failure) = self.server.unreported_startup_failure() else {
            return false;
        };
        self.notify(failure);
        true
    }

    /// Replaces a shell that exited, or whose pty stopped taking input, with why, giving the keys back to gunt.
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
            self.pane = Pane::Terminal(Keys::Gunt);
        }
        true
    }

    /// In input mode: Esc Esc gives the keys back to gunt and refreshes, a single Esc waits for the key after it,
    /// and everything else goes to the shell. A key that finds the shell gone is dropped.
    fn type_key(&mut self, key: KeyEvent, now: Instant) {
        self.tick(now);
        if !self.pane.is_typing() {
            return;
        }
        let esc = key.code == KeyCode::Esc && key.modifiers.is_empty();
        match (self.pane, esc) {
            (Pane::Terminal(Keys::ShellHoldingEsc(_)), true) => {
                self.pane = Pane::Terminal(Keys::Gunt);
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

    /// Quits when `buffers`, nvim's unsaved ones, is empty and `error` is none. Otherwise opens (or refreshes) the
    /// quit prompt, showing `error` from the step that led here, or why `buffers` is unknown.
    pub(crate) fn quit(
        &mut self,
        buffers: rootcause::Result<Vec<PathBuf>>,
        error: Option<String>,
    ) -> Flow {
        let (buffers, error) = match buffers {
            Ok(buffers) if buffers.is_empty() && error.is_none() => return Flow::Quit,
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
                Flow::TryQuit(error.map(|report| report.format_current_context().to_string()))
            }
            KeyCode::Char('d') => Flow::Quit,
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

    fn open_commit_prompt(&mut self) {
        match self.commit_prompt.pending {
            Some(_) => self.message = Some("a commit is already running".to_owned()),
            None => self.commit_prompt.open = true,
        }
    }

    /// Edits the message, Enter commits it and Esc closes the prompt. Keys held with a modifier other than Shift
    /// are dropped, so a Ctrl-c meant to cancel never lands in the message.
    fn type_commit_message(&mut self, key: KeyEvent) {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return;
        }
        match key.code {
            KeyCode::Char(ch) => self.commit_prompt.draft.push(ch),
            KeyCode::Backspace => {
                self.commit_prompt.draft.pop();
            }
            KeyCode::Esc => self.commit_prompt.open = false,
            KeyCode::Enter => self.start_commit(),
            _ => {}
        }
    }

    /// Commits the index under the draft on a thread of its own, as hooks can take a while.
    #[tracing::instrument(skip_all)]
    fn start_commit(&mut self) {
        self.commit_prompt.open = false;
        // A stage asked for before is still to change the index this commits.
        self.settle_refresh();
        let repo = self.repo.clone();
        let message = self.commit_prompt.draft.clone();
        match Self::spawn_worker("commit", move || repo.commit(&message)) {
            Ok(outcome) => self.commit_prompt.pending = Some(outcome),
            Err(error) => self.message = Some(format!("spawning git commit: {error}")),
        }
    }

    /// Runs `work` on a thread named `name`, traced as the caller is, for the event loop to poll for its outcome.
    fn spawn_worker<T: Send + 'static>(
        name: &str,
        work: impl FnOnce() -> rootcause::Result<T> + Send + 'static,
    ) -> std::io::Result<Receiver<Result<T, String>>> {
        let (reply, outcome) = mpsc::channel();
        let trace = dispatcher::get_default(Dispatch::clone);
        thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                dispatcher::with_default(&trace, || {
                    let outcome =
                        work().map_err(|report| report.format_current_context().to_string());
                    // Note: the send fails only once gunt has quit, when nothing waits for the outcome.
                    let _ = reply.send(outcome);
                });
            })?;
        Ok(outcome)
    }

    /// Shows the pending commit's outcome once git has finished; whether it has, so needs drawing.
    pub(crate) fn poll_commit(&mut self) -> bool {
        let Some(pending) = &self.commit_prompt.pending else {
            return false;
        };
        let outcome = match pending.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(outcome) => outcome,
            Err(TryRecvError::Disconnected) => Err(COMMIT_STOPPED.to_owned()),
        };
        self.show_commit(outcome);
        true
    }

    /// Shows the pending commit's outcome, waiting for it.
    #[cfg(test)]
    pub(crate) fn settle_commit(&mut self) {
        if let Some(pending) = &self.commit_prompt.pending {
            let outcome = pending
                .recv()
                .unwrap_or_else(|_| Err(COMMIT_STOPPED.to_owned()));
            self.show_commit(outcome);
        }
    }

    /// Refreshes both lists, as hooks can change files even when they refuse. A commit clears the draft; a
    /// refusal shows what git printed in the diff pane, from its top.
    fn show_commit(&mut self, outcome: Result<CommitOutcome, String>) {
        self.commit_prompt.pending = None;
        match outcome {
            Ok(outcome) => {
                self.refresh();
                match outcome {
                    CommitOutcome::Made => self.commit_prompt.draft.clear(),
                    CommitOutcome::Refused(output) => self.show_refusal(Action::Commit, output),
                }
            }
            Err(message) => self.message = Some(message),
        }
    }

    /// Shows what git printed in the diff pane, from its top, in place of any push waiting to be forced.
    fn show_refusal(&mut self, of: Action, output: String) {
        self.refusal = Some(Refusal { of, output });
        self.diff_scroll = 0;
        self.push.asking_force = None;
    }

    /// Pushes `target` on a thread of its own, as reading the branch, the network and hooks can take a while.
    #[tracing::instrument(skip_all)]
    fn start_push(&mut self, target: PushTarget, force: Force) {
        if self.push.is_pending() {
            self.message = Some("a push is already running".to_owned());
            return;
        }
        let repo = self.repo.clone();
        match Self::spawn_worker("push", move || {
            let branch = match target {
                PushTarget::Current => repo.branch_to_push()?,
                PushTarget::Branch(branch) => branch,
            };
            repo.push(&branch, force).map(|outcome| (branch, outcome))
        }) {
            Ok(outcome) => self.push.pending = Some(outcome),
            Err(error) => self.message = Some(format!("spawning git push: {error}")),
        }
    }

    /// The y/n answer to forcing a rejected push of `branch`, which `y` forces wherever `HEAD` has gone since.
    /// Half-page keys scroll what git said and keep asking; any other key is a no and does nothing else.
    fn answer_force(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, ctrl) {
            (KeyCode::Char('d'), true) => self.scroll_diff(Scroll::Down),
            (KeyCode::Char('u'), true) => self.scroll_diff(Scroll::Up),
            (code, _) => {
                let branch = self.push.asking_force.take();
                self.refusal = None;
                self.diff_scroll = 0;
                if let (Some(branch), (KeyCode::Char('y'), false)) = (branch, (code, ctrl)) {
                    self.start_push(PushTarget::Branch(branch), Force::WithLease);
                }
            }
        }
    }

    /// Shows the pending push's outcome once git has finished; whether it has, so needs drawing.
    pub(crate) fn poll_push(&mut self) -> bool {
        let Some(pending) = &self.push.pending else {
            return false;
        };
        let outcome = match pending.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(outcome) => outcome,
            Err(TryRecvError::Disconnected) => Err(PUSH_STOPPED.to_owned()),
        };
        self.show_push(outcome);
        true
    }

    /// Shows the pending push's outcome, waiting for it.
    #[cfg(test)]
    pub(crate) fn settle_push(&mut self) {
        if let Some(pending) = &self.push.pending {
            let outcome = pending
                .recv()
                .unwrap_or_else(|_| Err(PUSH_STOPPED.to_owned()));
            self.show_push(outcome);
        }
    }

    /// A push refreshes the log, whose remote-tracking refs moved; a rejection shows why and asks whether to force.
    fn show_push(&mut self, outcome: Result<(String, PushOutcome), String>) {
        self.push.pending = None;
        match outcome {
            Ok((_, PushOutcome::Pushed)) => self.refresh(),
            Ok((branch, PushOutcome::Rejected(output))) => {
                self.show_refusal(Action::Push, output);
                self.push.asking_force = Some(branch);
            }
            Ok((_, PushOutcome::Refused(output))) => self.show_refusal(Action::Push, output),
            Err(message) => self.message = Some(message),
        }
    }

    /// The Files list's visible rows.
    pub(crate) fn rows(&self) -> Vec<Row> {
        self.files.rows(self.view, &self.status.files)
    }

    /// The Files list's selected row; `None` in the log.
    pub(crate) fn selected_row(&self) -> Option<Row> {
        if self.focus != Focus::Files {
            return None;
        }
        self.files.selected_row(self.view, &self.status.files)
    }

    /// The Files list's selected file; `None` in the log or on a directory.
    pub(crate) fn selected(&self) -> Option<&File> {
        match self.selected_row()?.node {
            Node::File(index) => self.status.files.get(index),
            Node::Dir { .. } => None,
        }
    }

    /// The Files list's selected row, as a key that finds it again.
    pub(crate) fn selected_key(&self) -> Option<Key> {
        self.files.selected_key(self.view, &self.status.files)
    }

    /// Selects `key`'s row in the Files list where it is a row, else the row at `index` clamped to the list.
    fn reselect(&mut self, key: Option<Key>, index: usize) {
        self.files
            .reselect(self.view, &self.status.files, key, index);
    }

    /// The row of the file at `path`, expanding its collapsed directories first.
    pub(crate) fn reveal(&mut self, path: &std::path::Path) -> Option<usize> {
        self.files.expand_to(path);
        let key = Some(Key::File(path.to_owned()));
        self.rows()
            .iter()
            .position(|row| row.key(&self.status.files) == key)
    }

    /// Switches the Files list and an open commit's files between tree and flat, each keeping its selected file.
    fn toggle_view(&mut self) {
        self.files.switch_view(self.view, &self.status.files);
        if let Some(files) = &mut self.log.files {
            // Note: the fields are borrowed apart because `entries()` would borrow all of `files`.
            let entries = match &files.changes {
                Listing::Read(Ok(changes)) => &changes.files[..],
                Listing::Reading(_) | Listing::Read(Err(_)) => &[],
            };
            files.list.switch_view(self.view, entries);
        }
        self.view = self.view.other();
        self.reload_diff();
    }

    /// The selected commit in the log.
    pub(crate) fn selected_commit(&self) -> Option<&Commit> {
        let history = self.log.history.as_ref().ok()?;
        history.commits().get(self.log.state.selected()?)
    }

    /// The selected file of the open commit; `None` on a directory.
    pub(crate) fn commit_file(&self) -> Option<&Entry> {
        self.log.files.as_ref()?.selected(self.view)
    }

    /// The open commit's selected row.
    pub(crate) fn commit_row(&self) -> Option<Row> {
        self.log.files.as_ref()?.selected_row(self.view)
    }

    /// Lists the selected commit's files in place of the log; on a directory row, collapses or expands it; on a
    /// file, selects the diff's hunks.
    #[tracing::instrument(skip_all)]
    fn enter(&mut self) {
        let commit = match (self.focus, self.log.files.is_some()) {
            (Focus::Log, false) => self.selected_commit().cloned(),
            (Focus::Files, _) => match self.selected_row().map(|row| row.node) {
                Some(Node::Dir { path, .. }) => return self.files.toggle(path),
                _ => return self.focus_diff(),
            },
            (Focus::Log, true) => match self.commit_row().map(|row| row.node) {
                Some(Node::Dir { path, .. }) => {
                    if let Some(files) = &mut self.log.files {
                        files.list.toggle(path);
                    }
                    return;
                }
                _ => return self.focus_diff(),
            },
        };
        let Some(commit) = commit else {
            return;
        };
        let repo = self.repo.clone();
        let read = commit.clone();
        let changes = match Self::spawn_worker("changes", move || repo.changes(&read)) {
            Ok(reading) => Listing::Reading(reading),
            Err(error) => Listing::Read(Err(format!("spawning the commit's file reader: {error}"))),
        };
        self.log.files = Some(CommitFiles {
            commit,
            changes,
            list: FileList::default(),
        });
        self.reload_diff();
    }

    /// Shows the open commit's files once read; whether they were, so need drawing.
    pub(crate) fn poll_changes(&mut self) -> bool {
        let read = self.log.files.as_mut().is_some_and(CommitFiles::poll);
        if read && self.focus == Focus::Log {
            self.reload_diff();
        }
        read
    }

    /// Shows the open commit's files, waiting for them to be read.
    fn settle_changes(&mut self) {
        let read = self.log.files.as_mut().is_some_and(CommitFiles::settle);
        if read && self.focus == Focus::Log {
            self.reload_diff();
        }
    }

    /// Closes the open commit back to the log.
    fn close_commit(&mut self) {
        if self.log.files.take().is_some() && self.focus == Focus::Log {
            self.reload_diff();
        }
    }

    fn move_selection(&mut self, delta: isize) {
        match (self.focus, &mut self.log.files) {
            (Focus::Files, _) => {
                let len = self.rows().len();
                if Self::step(&mut self.files.state, len, delta) {
                    self.reload_diff();
                }
            }
            (Focus::Log, Some(files)) => {
                let len = files.rows(self.view).len();
                if Self::step(&mut files.list.state, len, delta) {
                    self.reload_diff();
                }
            }
            (Focus::Log, None) => self.move_commit(delta),
        }
    }

    /// Half the rows the focused list showed at the last draw, at least one.
    fn half_list(&self) -> usize {
        let height = match (self.focus, &self.log.files) {
            (Focus::Files, _) => self.files.height,
            (Focus::Log, Some(files)) => files.list.height,
            (Focus::Log, None) => self.log.height,
        };
        (height / 2).max(1)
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
        let target = current.saturating_add_signed(delta);
        let last = history.commits().len().saturating_sub(1);
        let next = target.min(last);
        self.log.state.select(Some(next));
        if history.is_complete() || last - next > self.log.height {
            return;
        }
        match history.load_page(&self.repo) {
            Ok(()) => {
                let last = history.commits().len().saturating_sub(1);
                self.log.state.select(Some(target.min(last)));
            }
            Err(report) => {
                self.log.history = Err(report.format_current_context().to_string());
                self.log.state.select(None);
            }
        }
    }

    /// Tab order: Files list, log, terminal; the terminal only while shown.
    fn cycle_pane(&mut self, cycle: Cycle) {
        let (pane, focus) = match self.next_pane(cycle, self.pane, self.focus) {
            (Pane::Terminal(_), focus) if !self.terminal_shown => {
                self.next_pane(cycle, Pane::Terminal(Keys::Gunt), focus)
            }
            next => next,
        };
        self.pane = pane;
        if focus != self.focus {
            self.focus = focus;
            self.reload_diff();
        }
    }

    fn next_pane(&self, cycle: Cycle, pane: Pane, focus: Focus) -> (Pane, Focus) {
        let open = self.log.files.is_some();
        match (cycle, pane, focus) {
            // The Files list is hidden behind an open commit's files, so the ring skips it.
            (_, Pane::Terminal(_), _) if open => (Pane::Files, Focus::Log),
            _ if open => (Pane::Terminal(Keys::Gunt), Focus::Log),
            (Cycle::Next, Pane::Terminal(_), _) => (Pane::Files, Focus::Files),
            (Cycle::Next, _, Focus::Files) => (Pane::Files, Focus::Log),
            (Cycle::Next, _, Focus::Log) => (Pane::Terminal(Keys::Gunt), Focus::Log),
            (Cycle::Previous, Pane::Terminal(_), _) => (Pane::Files, Focus::Log),
            (Cycle::Previous, _, Focus::Log) => (Pane::Files, Focus::Files),
            (Cycle::Previous, _, Focus::Files) => (Pane::Terminal(Keys::Gunt), Focus::Files),
        }
    }

    /// Shows the terminal with the keys in its shell, or hides it, giving the keys to the list it was over.
    fn toggle_terminal(&mut self) {
        self.terminal_shown = !self.terminal_shown;
        match (self.terminal_shown, self.pane) {
            (true, _) => {
                self.pane = Pane::Terminal(Keys::Gunt);
                self.type_in_shell();
            }
            (false, Pane::Terminal(_)) => self.pane = Pane::Files,
            (false, _) => {}
        }
    }

    /// The selected file's hunks, across its sections.
    pub(crate) fn hunks(&self) -> impl Iterator<Item = &Hunk> {
        self.sections().iter().flat_map(Section::hunks)
    }

    /// The selected file's sections; none for a directory, whose diff has no hunk keys.
    pub(crate) fn sections(&self) -> &[Section] {
        self.diff.sections()
    }

    /// Shows the pending diff once read; whether it was, so needs drawing.
    pub(crate) fn poll_diff(&mut self) -> bool {
        self.diff_load
            .poll()
            .map(|diff| self.show_diff(diff))
            .is_some()
    }

    /// Shows the pending diff, waiting for it, for keys that act on its hunks; the diff it replaced, if any.
    pub(crate) fn settle_diff(&mut self) -> Option<Diff> {
        self.settle_changes();
        self.diff_load.settle().map(|diff| self.show_diff(diff))
    }

    /// Asks for the shown diff's highlighting once nvim has started and shows any that has come; whether
    /// anything did, so needs drawing. Failing to highlight leaves the diff plain and says why.
    pub(crate) fn poll_paint(&mut self) -> bool {
        self.request_paint();
        self.paint_load
            .poll()
            .map(|paint| self.show_paint(paint))
            .is_some()
    }

    /// Asks for the shown diff's highlighting if it wants some and nvim has started.
    fn request_paint(&mut self) {
        if !self.paint_load.is_wanted() || !self.server.started() {
            return;
        }
        match self.server.client() {
            Ok(client) => self.paint_load.load(client, &self.diff),
            Err(report) => {
                self.paint_load.cancel();
                self.notify(format!("highlighting: {}", report.format_current_context()));
            }
        }
    }

    fn show_paint(&mut self, paint: Result<Paint, String>) {
        match paint {
            Ok(paint) => self.paint = Some(paint),
            Err(message) => self.notify(format!("highlighting: {message}")),
        }
    }

    /// Shows the shown diff's highlighting, waiting for nvim to start and then for the highlighting.
    #[cfg(test)]
    pub(crate) fn settle_paint(&mut self) {
        self.server
            .wait_started(std::time::Duration::from_secs(10))
            .unwrap();
        self.request_paint();
        if let Some(paint) = self.paint_load.settle() {
            self.show_paint(paint);
        }
    }

    /// `flow`, with a `TryQuit` carried out as the main loop does, but blocking without a terminal to draw on.
    #[cfg(test)]
    pub(crate) fn settle_quit(&mut self, flow: Flow) -> Flow {
        match flow {
            Flow::TryQuit(error) => {
                let buffers = self.server.modified_buffers();
                self.quit(buffers, error)
            }
            flow => flow,
        }
    }

    fn focus_diff(&mut self) {
        self.settle_diff();
        if self.hunks().next().is_some() {
            self.pane = Pane::Diff(Select::Hunks);
            self.scroll_to_hunk();
        }
    }

    fn move_hunk(&mut self, delta: isize) {
        self.settle_diff();
        let last = self.hunks().count().saturating_sub(1);
        self.hunk = self.hunk.saturating_add_signed(delta).min(last);
        self.scroll_to_hunk();
    }

    /// `v`: starts a line selection anchored at the selected hunk's first changed line; in one, drops its anchor,
    /// or anchors a new range at the cursor.
    fn select_lines(&mut self) {
        self.settle_diff();
        let select = match self.pane {
            Pane::Diff(Select::Hunks) => {
                let first = self.hunks().nth(self.hunk).and_then(|hunk| {
                    hunk.lines()
                        .iter()
                        .position(|line| line.kind != LineKind::Context)
                });
                let line = first.unwrap_or(0);
                Select::Lines {
                    line,
                    anchor: Some((self.hunk, line)),
                }
            }
            Pane::Diff(Select::Lines { line, anchor }) => Select::Lines {
                line,
                anchor: match anchor {
                    Some(_) => None,
                    None => Some((self.hunk, line)),
                },
            },
            Pane::Files | Pane::Terminal(_) => return,
        };
        self.pane = Pane::Diff(select);
        self.scroll_to_line();
    }

    /// Moves the line cursor `delta` lines, across hunks but not out of its section.
    fn move_line(&mut self, delta: isize) {
        self.settle_diff();
        let Pane::Diff(Select::Lines { line, anchor }) = self.pane else {
            return;
        };
        let Some((start, section)) = self.section_of(self.hunk) else {
            return;
        };
        let positions = section
            .positioned(start)
            .map(|(at, _)| at)
            .collect::<Vec<_>>();
        let Some(at) = positions.iter().position(|at| *at == (self.hunk, line)) else {
            return;
        };
        let to = at.saturating_add_signed(delta).min(positions.len() - 1);
        let (hunk, line) = positions[to];
        self.hunk = hunk;
        self.pane = Pane::Diff(Select::Lines { line, anchor });
        self.scroll_to_line();
    }

    /// Each section of the selected file with the index of its first hunk across the file's sections.
    fn section_starts(&self) -> impl Iterator<Item = (usize, &Section)> {
        self.sections().iter().scan(0, |first, section| {
            let start = *first;
            *first += section.hunks().len();
            Some((start, section))
        })
    }

    /// The section of the selected file holding hunk `hunk`, with the index of its first hunk.
    pub(crate) fn section_of(&self, hunk: usize) -> Option<(usize, &Section)> {
        self.section_starts()
            .find(|(start, section)| (*start..start + section.hunks().len()).contains(&hunk))
    }

    /// `space` in the diff pane: moves the line selection, else the selected hunk, to the other side on the refresh
    /// worker, which then refreshes with the same hunk index selected. A failure shows in the status line and
    /// changes nothing.
    #[tracing::instrument(skip_all)]
    fn stage_selection(&mut self) {
        let (Pane::Diff(before), hunk) = (self.pane, self.hunk) else {
            return;
        };
        self.settle_refresh();
        let replaced = self.settle_diff();
        let Pane::Diff(select) = self.pane else {
            return;
        };
        // The selection was made on the diff a newer one replaced: staging it unless it is the same one would
        // stage lines the user never saw selected.
        let moved = replaced.is_some_and(|shown| {
            select != before || shown.target(hunk) != self.diff.target(self.hunk)
        });
        if moved {
            self.message = Some("the diff changed; select again".to_owned());
            return;
        }
        match self.selection_patch(select) {
            Ok(patch) => {
                self.pane = Pane::Diff(Select::Hunks);
                self.refresh_load.stage(StageJob::Lines(patch));
            }
            Err(report) => self.message = Some(report.format_current_context().to_string()),
        }
    }

    /// The patch that moves the changed lines `select` covers to the other side of the selected file.
    fn selection_patch(&self, select: Select) -> rootcause::Result<LinePatch> {
        let Some((start, section)) = self.section_of(self.hunk) else {
            bail!("no hunk is selected");
        };
        let Some(side) = section.side else {
            bail!("a commit's diff cannot be staged");
        };
        let (Ok(diff), Some(file)) = (&section.diff, self.selected()) else {
            bail!("no file is selected");
        };
        let range = select.range(self.hunk);
        let selection = section
            .positioned(start)
            .filter(|(at, line)| line.kind != LineKind::Context && range.contains(at))
            .map(|((hunk, line), _)| (hunk - start, line))
            .collect::<Selection>();
        file.line_patch(side, diff, &selection)
    }

    fn scroll_diff(&mut self, scroll: Scroll) {
        let half = (self.diff_height / 2).max(1);
        self.diff_scroll = match scroll {
            Scroll::Down => {
                (self.diff_scroll + half).min(self.diff_rows.saturating_sub(self.diff_height))
            }
            Scroll::Up => self.diff_scroll.saturating_sub(half),
        };
        // Note: the cursor moves by lines, the view by rows; they differ only by a no-newline marker row.
        if let Pane::Diff(Select::Lines { .. }) = self.pane
            && self.refusal.is_none()
        {
            self.move_line(match scroll {
                Scroll::Down => half.cast_signed(),
                Scroll::Up => -half.cast_signed(),
            });
        }
    }

    /// Stages the selected file in full when it has an unstaged change, else unstages it, on the refresh worker,
    /// which then refreshes. On a directory, the same for every file under it at once: all are staged when any has
    /// an unstaged change. A failure is shown in the status line once the worker has run it, and leaves the list as
    /// it was.
    #[tracing::instrument(skip_all)]
    fn toggle_stage(&mut self) {
        // Whether to stage or unstage is read off the status, which a pending refresh may change.
        self.settle_refresh();
        let Some(row) = self.selected_row() else {
            return;
        };
        let job = match row.node {
            Node::File(_) => match self.selected() {
                Some(file) if file.unstaged.is_some() => StageJob::Stage(vec![file.clone()]),
                Some(file) => StageJob::Unstage(vec![file.clone()]),
                None => return,
            },
            Node::Dir { path, .. } => {
                let files = FileList::files_under(&self.status.files, &path);
                let any_unstaged = files.iter().any(|file| file.unstaged.is_some());
                let files = files.into_iter().cloned().collect();
                match any_unstaged {
                    true => StageJob::Stage(files),
                    false => StageJob::Unstage(files),
                }
            }
        };
        // Note: staging cannot move HEAD, so the log is left alone; a commit made elsewhere shows on the next
        // refresh.
        self.refresh_load.stage(job);
    }

    /// Asks for status and the log to be re-read on the refresh worker; each list stays as it is until they are.
    /// Status saves what it refreshed into the index, as these refreshes follow edits made outside gunt.
    pub(crate) fn refresh(&mut self) {
        let log = self.log_job();
        self.refresh_load.load(RefreshJob {
            log: Some(log),
            index: IndexWrite::Save,
        });
    }

    /// The log as read, for a refresh to re-read.
    fn log_job(&self) -> LogJob {
        let history = self.log.history.as_ref().ok();
        LogJob {
            shown: history
                .map(|history| (history.head().map(str::to_owned), history.refs().clone())),
            pages: history.map_or(1, History::pages),
            selected: self.selected_commit().map(|commit| commit.id.clone()),
        }
    }

    /// Shows the pending refresh once read; whether it was, or has just run long enough to say so on screen, so
    /// needs drawing.
    pub(crate) fn poll_refresh(&mut self) -> bool {
        match self.refresh_load.poll() {
            Some(refreshed) => {
                self.show_refresh(refreshed);
                true
            }
            None => self.refresh_load.notice(Instant::now()),
        }
    }

    /// Shows the pending refresh, waiting for it, for keys that act on what it reads.
    pub(crate) fn settle_refresh(&mut self) {
        if let Some(refreshed) = self.refresh_load.settle() {
            self.show_refresh(refreshed);
        }
    }

    /// Quits once staging asked for has changed the index; where it failed, stays to say why.
    fn ask_quit(&mut self) -> Flow {
        let Some(refreshed) = self.refresh_load.settle_staging() else {
            return Flow::TryQuit(None);
        };
        let failed = !refreshed.failures.is_empty();
        self.show_refresh(refreshed);
        match failed {
            true => Flow::Continue,
            false => Flow::TryQuit(None),
        }
    }

    /// Shows a refresh, keeping each list on the same file or commit where it still exists. On a status failure
    /// the last status stays on screen and the status line says why.
    #[tracing::instrument(skip_all)]
    fn show_refresh(&mut self, refreshed: Refreshed) {
        self.lists = Lists::Read;
        self.apply_log(refreshed.log);
        let before = self.selected_key();
        match refreshed.status {
            Ok(status) => {
                self.apply_status(status);
                if self.focus == Focus::Files && self.selected_key() != before {
                    self.diff_scroll = 0;
                    self.hunk = 0;
                }
                self.load_diff();
            }
            Err(message) => self.message = Some(message),
        }
        if !refreshed.failures.is_empty() {
            self.message = Some(refreshed.failures.join("; "));
        }
        self.land_file();
    }

    /// Shows a re-read log. The selected commit stays selected, else the top one is. A log read with fewer pages
    /// than have been read since, or for another selected commit it lacks, is read again rather than shown, as
    /// the commit selected now may be past the pages read.
    fn apply_log(&mut self, log: LogRefresh) {
        let selected = self.selected_commit().map(|commit| commit.id.clone());
        match log {
            LogRefresh::Unchanged => {}
            LogRefresh::Read {
                history,
                pages,
                selected: read_for,
            } if self
                .log
                .history
                .as_ref()
                .is_ok_and(|shown| shown.pages() > pages)
                || selected.as_ref().is_some_and(|id| {
                    read_for.as_ref() != Some(id) && history.position(id).is_none()
                }) =>
            {
                let log = self.log_job();
                self.refresh_load.load(RefreshJob {
                    log: Some(log),
                    index: IndexWrite::Skip,
                });
            }
            LogRefresh::Read { history, .. } => {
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
                self.log.history = Ok(*history);
            }
            LogRefresh::Failed(message) => {
                self.log.history = Err(message);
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

    /// Replaces the status. Each list keeps its selected row if it is still listed, else the same index,
    /// clamped to the new length.
    fn apply_status(&mut self, status: Status) {
        let index = self.files.state.selected().unwrap_or(0);
        let key = self.selected_key();
        self.status = status;
        self.forget_lost_directories();
        self.reselect(key, index);
    }

    /// Drops collapsed paths that are no longer a directory row, so one that comes back returns expanded.
    fn forget_lost_directories(&mut self) {
        let files = &self.status.files;
        let directories = View::Tree
            .rows(files, &HashSet::new())
            .iter()
            .filter_map(|row| match row.key(files) {
                Some(Key::Dir(path)) => Some(path),
                _ => None,
            })
            .collect::<HashSet<_>>();
        self.files
            .collapsed
            .retain(|path| directories.contains(path));
    }

    /// Asks for the selected file's or directory's diff, which shows once read; with nothing selected the diff
    /// empties at once.
    #[tracing::instrument(skip_all)]
    pub(crate) fn load_diff(&mut self) {
        match self.diff_job() {
            Some(job) => self.diff_load.load(job),
            None => {
                self.diff_load.cancel();
                self.show_diff(Diff::empty());
            }
        }
    }

    /// The diff to read for the selected row, or the open commit's selected file.
    fn diff_job(&self) -> Option<DiffJob> {
        match (self.focus, &self.log.files) {
            (Focus::Files, _) => match self.selected_row()?.node {
                Node::Dir { path, .. } => Some(DiffJob::Dir {
                    files: FileList::files_under(&self.status.files, &path)
                        .into_iter()
                        .cloned()
                        .collect(),
                    path,
                }),
                Node::File(_) => self.selected().cloned().map(DiffJob::File),
            },
            (Focus::Log, Some(files)) => files.diff_job(self.view),
            (Focus::Log, None) => None,
        }
    }

    /// Shows `diff`, keeping the hunk selection within it and dropping a line selection, whose lines it may no
    /// longer have, and returns the diff it replaced. Keys in the diff pane go back to the file list when it has
    /// no hunks to select.
    fn show_diff(&mut self, diff: Diff) -> Diff {
        let replaced = std::mem::replace(&mut self.diff, diff);
        self.paint = None;
        self.paint_load.want();
        self.hunk = self.hunk.min(self.hunks().count().saturating_sub(1));
        if let Pane::Diff(_) = self.pane {
            let any = self.hunks().next().is_some();
            self.pane = match any {
                true => Pane::Diff(Select::Hunks),
                false => Pane::Files,
            };
        }
        self.land_hunk();
        replaced
    }
}

pub(crate) enum Scroll {
    Up,
    Down,
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use super::*;
    use crate::{
        git::{
            diff::LineKind,
            log::{PAGE, RefKind},
        },
        test_support::{Remote, TempRepo, traced},
    };

    /// Presses `code`, then shows any diff it asked for, as the event loop does within a frame, and the outcome of
    /// any commit or push it started.
    fn press(app: &mut App, code: KeyCode) -> Flow {
        let flow = app.handle(KeyEvent::from(code));
        let flow = app.settle_quit(flow);
        app.settle_commit();
        app.settle_push();
        app.settle_refresh();
        app.settle_diff();
        flow
    }

    fn selected_path(app: &App) -> Option<&Path> {
        app.selected().map(|file| file.path.as_path())
    }

    fn diff_lines(app: &App) -> Vec<(LineKind, String)> {
        let lines = app.hunks().flat_map(|hunk| hunk.lines());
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
    fn tab_cycles_files_log_and_a_shown_terminal_and_backtab_reverses() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.terminal_shown = true;
        let mut visit = |code| {
            press(&mut app, code);
            (app.pane, app.focus)
        };

        let forward = [KeyCode::Tab; 3].map(&mut visit);
        let back = [KeyCode::BackTab; 3].map(&mut visit);

        let files = (Pane::Files, Focus::Files);
        let log = (Pane::Files, Focus::Log);
        assert_eq!(
            (forward, back),
            (
                [log, (Pane::Terminal(Keys::Gunt), Focus::Log), files],
                [(Pane::Terminal(Keys::Gunt), Focus::Files), log, files],
            )
        );
    }

    #[test]
    fn while_the_terminal_is_hidden_tab_and_backtab_skip_it() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        let mut visit = |code| {
            press(&mut app, code);
            (app.pane, app.focus)
        };

        let forward = [KeyCode::Tab; 2].map(&mut visit);
        let back = [KeyCode::BackTab; 2].map(&mut visit);

        let files = (Pane::Files, Focus::Files);
        let log = (Pane::Files, Focus::Log);
        assert_eq!((forward, back), ([log, files], [log, files]));
    }

    #[test]
    fn t_shows_the_terminal_with_the_keys_in_the_shell_and_t_hides_it_again() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        let at_start = app.terminal_shown;

        press(&mut app, KeyCode::Char('t'));
        let shown = (app.terminal_shown, app.pane);
        let start = Instant::now();
        app.handle_at(ESC, start);
        app.handle_at(ESC, start);
        press(&mut app, KeyCode::Char('t'));

        assert_eq!(
            (at_start, shown, (app.terminal_shown, app.pane)),
            (
                false,
                (true, Pane::Terminal(Keys::Shell)),
                (false, Pane::Files)
            )
        );
    }

    #[test]
    fn while_a_commit_is_open_tab_and_backtab_go_between_its_files_and_the_terminal() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        let mut app = repo.app();
        app.terminal_shown = true;
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);
        let mut visit = |code| {
            press(&mut app, code);
            (app.pane, app.focus)
        };

        let forward = [KeyCode::Tab; 2].map(&mut visit);
        let back = [KeyCode::BackTab; 2].map(&mut visit);

        let (files, terminal) = (
            (Pane::Files, Focus::Log),
            (Pane::Terminal(Keys::Gunt), Focus::Log),
        );
        assert_eq!((forward, back), ([terminal, files], [terminal, files]));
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
    fn a_log_refresh_asked_for_before_reading_on_keeps_the_commit_selected_since() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 50);
        let mut app = repo.app();
        app.focus = Focus::Log;
        app.log.height = 10;
        repo.git(["commit", "-q", "--allow-empty", "-m", "new"]);

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        (0..PAGE).for_each(|_| _ = app.handle(KeyEvent::from(KeyCode::Char('j'))));
        let selected = app.selected_commit().map(|commit| commit.id.clone());
        app.settle_refresh();
        app.settle_refresh();

        assert_eq!(
            app.selected_commit().map(|commit| commit.id.clone()),
            selected
        );
    }

    #[test]
    fn a_log_refresh_keeps_a_commit_selected_since_that_new_commits_pushed_past_the_pages_read() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE);
        let mut app = repo.app();
        app.focus = Focus::Log;
        app.log.height = 10;
        repo.git(["commit", "-q", "--allow-empty", "-m", "new"]);

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        (0..PAGE).for_each(|_| _ = app.handle(KeyEvent::from(KeyCode::Char('j'))));
        let selected = app.selected_commit().map(|commit| commit.id.clone());
        app.settle_refresh();
        app.settle_refresh();

        assert_eq!(
            app.selected_commit().map(|commit| commit.id.clone()),
            selected
        );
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
    fn refresh_reads_the_refs_once_when_it_reads_on_to_find_the_selected_commit() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE);
        let mut app = repo.app();
        app.focus = Focus::Log;
        (0..PAGE - 2).for_each(|_| {
            press(&mut app, KeyCode::Char('j'));
        });
        repo.git(["commit", "-q", "--allow-empty", "-m", "new 1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "new 2"]);

        let written = traced(|| {
            press(&mut app, KeyCode::Char('r'));
        });

        let reads = written
            .lines()
            .filter(|line| {
                line.contains(r#""subcommand":"for-each-ref""#) && line.contains(r#""ph":"B""#)
            })
            .count();
        assert_eq!(
            (reads, selected_subject(&app)),
            (1, Some("c2")),
            "{written}"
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
                Pane::Diff(Select::Hunks),
            )
        );
        assert_eq!(
            (
                app.pane,
                app.log.files.is_some(),
                selected_subject(&app),
                app.sections().is_empty()
            ),
            (Pane::Files, false, Some("second"), true)
        );
    }

    fn commit_outline(app: &App) -> Vec<(usize, String)> {
        let files = app.log.files.as_ref().expect("an open commit");
        files
            .rows(app.view)
            .iter()
            .map(|row| (row.depth, row.name.to_string_lossy().into_owned()))
            .collect()
    }

    #[test]
    fn an_open_commits_files_are_a_tree_that_enter_folds_and_backtick_flattens_with_the_files_list()
    {
        let repo = TempRepo::new();
        repo.write("first", "1\n");
        repo.commit_all();
        ["d/a", "d/b", "z"]
            .into_iter()
            .for_each(|path| repo.write(path, "x\n"));
        repo.commit_all();
        repo.write("w/x.txt", "w\n");
        let mut app = repo.app();
        app.focus = Focus::Log;

        press(&mut app, KeyCode::Enter);
        let tree = (commit_outline(&app), commit_file_path(&app));
        press(&mut app, KeyCode::Enter);
        let folded = commit_outline(&app);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('`'));
        let flat = (commit_outline(&app), commit_file_path(&app));

        let rows = |rows: &[(usize, &str)]| {
            rows.iter()
                .map(|(depth, name)| (*depth, (*name).to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            (tree, folded, flat, selected_key(&app)),
            (
                (rows(&[(0, "d"), (1, "a"), (1, "b"), (0, "z")]), None),
                rows(&[(0, "d"), (0, "z")]),
                (
                    rows(&[(0, "d/a"), (0, "d/b"), (0, "z")]),
                    Some(PathBuf::from("d/b"))
                ),
                Some(Key::File("w/x.txt".into())),
            )
        );
    }

    #[test]
    fn an_open_commits_directory_row_shows_each_file_under_it_as_its_own_row_does() {
        let repo = TempRepo::new();
        repo.write("d/m", "1\n2\n");
        repo.write("d/del", "gone\n");
        repo.write("d/p", "p\n");
        repo.write("x/r", "1\n2\n3\n4\n");
        repo.write("dx/f", "1\n");
        repo.commit_all();
        repo.write("d/m", "1\nM\n");
        repo.write("d/a", "a\n");
        repo.git(["rm", "-q", "d/del", "d/p"]);
        repo.write("d/p/q", "q\n");
        repo.git(["mv", "x/r", "d/r"]);
        repo.write("d/r", "1\n2\n3\nR\n");
        repo.write("dx/f", "X\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;

        press(&mut app, KeyCode::Enter);
        let Diff::Dir { files, .. } = &app.diff else {
            panic!("not a directory diff: {:?}", app.diff);
        };
        let shown = files
            .iter()
            .map(|(file, sections)| (file.path().to_owned(), format!("{sections:?}")))
            .collect::<Vec<_>>();
        let alone = shown
            .iter()
            .map(|(path, _)| {
                let files = app.log.files.as_mut().expect("an open commit");
                let key = Some(Key::File(path.clone()));
                let row = files
                    .rows(app.view)
                    .iter()
                    .position(|row| row.key(files.entries()) == key);
                files.list.state.select(row);
                app.reload_diff();
                app.settle_diff();
                (path.clone(), format!("{:?}", app.sections()))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            shown
                .iter()
                .map(|(path, _)| path.to_str())
                .collect::<Vec<_>>(),
            ["d/p/q", "d/a", "d/del", "d/m", "d/p", "d/r"].map(Some)
        );
        assert!(shown.iter().all(|(_, sections)| sections.contains("Ok(")));
        assert_eq!(shown, alone);
    }

    #[test]
    fn a_refresh_with_head_unmoved_does_not_read_the_log_again() {
        let repo = TempRepo::new();
        repo.empty_commits(2);
        let mut app = repo.app();
        let parent = String::from_utf8(repo.git(["rev-parse", "HEAD~1"])).unwrap();
        let (dir, file) = parent.trim_end().split_at(2);
        // Any `git log` from HEAD now fails on the missing parent, while HEAD itself still resolves.
        std::fs::remove_file(repo.path().join(".git/objects").join(dir).join(file))
            .expect("remove parent");

        press(&mut app, KeyCode::Char('r'));

        let commits = app
            .log
            .history
            .as_ref()
            .map(|history| history.commits().len());
        assert_eq!(commits, Ok(2));
    }

    #[test]
    fn a_refresh_with_head_unmoved_rereads_the_log_when_refs_moved() {
        let repo = TempRepo::new();
        repo.empty_commits(2);
        let mut app = repo.app();
        repo.git(["checkout", "-q", "-b", "other"]);
        repo.git(["tag", "t1", "HEAD~1"]);

        press(&mut app, KeyCode::Char('r'));

        let names = app.log.history.as_ref().map(|history| {
            let names = history
                .commits()
                .iter()
                .flat_map(|commit| &commit.refs)
                .filter(|label| label.kind != RefKind::Branch)
                .map(|label| format!("{:?} {}", label.kind, label.name));
            names.collect::<Vec<_>>()
        });
        assert_eq!(
            names,
            Ok(vec!["Head other".to_owned(), "Tag t1".to_owned()])
        );
    }

    #[test]
    fn r_saves_the_stat_data_status_refreshed_so_later_reads_skip_rehashing() {
        let repo = TempRepo::new();
        repo.write("f", "f\n");
        repo.commit_all();
        let mut app = repo.app();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(repo.path().join("f"))
            .and_then(|file| file.set_modified(hour_ago))
            .expect("touch f");

        press(&mut app, KeyCode::Char('r'));

        // diff-files never refreshes the index, so it lists any file whose saved stat data is stale.
        assert_eq!(repo.git(["diff-files", "--name-only"]), b"");
    }

    #[test]
    fn a_refresh_keeps_an_open_commits_diff_position_when_the_status_selection_goes() {
        let repo = TempRepo::new();
        repo.write("f", (1..=40).map(|n| format!("{n}\n")).collect::<String>());
        repo.commit_all();
        repo.write("w.txt", "w\n");
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);
        (app.diff_scroll, app.hunk) = (3, 0);
        std::fs::remove_file(repo.path().join("w.txt")).expect("remove w.txt");

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(
            (app.diff_scroll, commit_file_path(&app)),
            (3, Some(PathBuf::from("f")))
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
                app.sections().is_empty()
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
        app.terminal_shown = true;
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
        app.terminal_shown = true;
        press(&mut app, KeyCode::BackTab);

        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char(' '));

        let staged = app.status.files.iter().filter(|file| file.staged.is_some());
        assert_eq!(
            (selected_path(&app), staged.count()),
            (Some(Path::new("a.txt")), 0)
        );
    }

    /// Focuses the terminal and hands it the keys, returning when.
    fn type_in_terminal(app: &mut App) -> Instant {
        press(app, KeyCode::Char('t'));
        assert_eq!(app.pane, Pane::Terminal(Keys::Shell));
        Instant::now()
    }

    fn shell(app: &mut App) -> &mut Shell {
        app.shell.as_mut().unwrap()
    }

    const ESC: KeyEvent = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

    #[test]
    fn a_trace_records_gunt_keys_but_not_keys_typed_into_the_shell() {
        let repo = TempRepo::new();
        let mut app = repo.app();

        let written = traced(|| {
            let start = type_in_terminal(&mut app);
            app.handle_at(KeyEvent::from(KeyCode::Char('%')), start);
        });

        assert!(
            written.contains(&format!(r#""key":"{}""#, KeyCode::Char('t'))),
            "{written}"
        );
        assert!(!written.contains(r#""key":"%""#), "{written}");
    }

    #[test]
    fn staging_a_file_reads_the_status_but_not_the_log() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all();
        repo.write("f.txt", "2\n");
        let mut app = repo.app();

        let written = traced(|| {
            press(&mut app, KeyCode::Char(' '));
        });

        assert!(written.contains(r#""subcommand":"add""#), "{written}");
        assert!(written.contains(r#""subcommand":"status""#), "{written}");
        assert!(!written.contains(r#""subcommand":"log""#), "{written}");
        assert!(
            !written.contains(r#""subcommand":"rev-parse""#),
            "{written}"
        );
    }

    #[test]
    fn in_input_mode_gunt_keys_go_to_the_shell() {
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
    fn ctrl_c_on_the_focused_terminal_enters_input_mode_and_reaches_the_shell() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.terminal_shown = true;
        press(&mut app, KeyCode::BackTab);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        let flow = app.handle(ctrl_c);

        assert_eq!(
            (flow, app.pane),
            (Flow::Continue, Pane::Terminal(Keys::Shell))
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
        app.settle_refresh();

        assert_eq!(
            (app.pane, app.status.files.len()),
            (Pane::Terminal(Keys::Gunt), 1)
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
                Pane::Terminal(Keys::Gunt),
                Some("shell exited (code 0) - Enter to restart")
            )
        );

        press(&mut app, KeyCode::Enter);

        assert_eq!(app.pane, Pane::Terminal(Keys::Shell));
        press(&mut app, KeyCode::Char('z'));
        shell(&mut app).wait_for_screen("z");
    }

    #[test]
    fn enter_restarts_a_shell_that_exited_while_gunt_was_not_looking() {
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
        app.shell_command = CommandBuilder::new("/nonexistent/gunt-shell");
        app.shell = Err("earlier failure".into());
        app.terminal_shown = true;
        press(&mut app, KeyCode::BackTab);

        press(&mut app, KeyCode::Enter);

        let message = app.shell.as_ref().err().map(String::as_str);
        assert_eq!(app.pane, Pane::Terminal(Keys::Gunt));
        assert!(
            message.is_some_and(|message| message.starts_with("no shell: ")),
            "{message:?}"
        );
    }

    #[test]
    fn refreshing_with_nothing_changed_keeps_the_terminal_focused() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.terminal_shown = true;
        press(&mut app, KeyCode::BackTab);

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(app.pane, Pane::Terminal(Keys::Gunt));
    }

    #[test]
    fn a_partly_staged_file_shows_its_unstaged_then_staged_diff() {
        let repo = TempRepo::new();
        repo.write("f.txt", "committed\n");
        repo.commit_all();
        repo.write("f.txt", "staged\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "worktree\n");

        let app = repo.app();

        assert_eq!(
            diff_lines(&app),
            vec![
                (LineKind::Removed, "staged".into()),
                (LineKind::Added, "worktree".into()),
                (LineKind::Removed, "committed".into()),
                (LineKind::Added, "staged".into()),
            ]
        );
    }

    #[test]
    fn a_shown_diff_is_painted_once_nvim_has_started() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local a = 1\n");
        let mut app = repo.app();

        app.settle_paint();

        let paint = app.paint.as_ref().expect("the diff shown is painted");
        assert!(!paint.sections[0].new[&1].is_empty());
    }

    #[test]
    fn selecting_another_file_drops_the_paint_of_the_last() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local a = 1\n");
        repo.write("b.lua", "local b = 2\n");
        let mut app = repo.app();
        app.settle_paint();
        assert!(app.paint.is_some());

        press(&mut app, KeyCode::Down);

        assert!(app.paint.is_none());
    }

    #[test]
    fn one_side_failing_leaves_the_other_shown() {
        let repo = TempRepo::new();
        repo.write("f.txt", "committed\n");
        repo.commit_all();
        repo.git(["rm", "-q", "--cached", "f.txt"]);
        let unreadable = std::os::unix::fs::PermissionsExt::from_mode(0o000);
        std::fs::set_permissions(repo.path().join("f.txt"), unreadable).unwrap();

        let app = repo.app();

        let sections = app
            .sections()
            .iter()
            .map(|section| (section.side, section.diff.is_ok()))
            .collect::<Vec<_>>();
        assert_eq!(
            (sections, diff_lines(&app)),
            (
                vec![(Some(Side::Unstaged), false), (Some(Side::Staged), true)],
                vec![(LineKind::Removed, "committed".into())]
            )
        );
    }

    #[test]
    fn j_from_the_last_unstaged_hunk_selects_the_first_staged_hunk_and_scrolls_to_it() {
        let repo = TempRepo::new();
        let lines = (1..=20).map(|n| format!("{n}\n")).collect::<Vec<_>>();
        repo.write("f.txt", lines.concat());
        repo.commit_all();
        let mut staged = lines;
        staged[19] = "twenty\n".to_owned();
        repo.write("f.txt", staged.concat());
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "new\n".to_owned() + &staged.concat());
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        press(&mut app, KeyCode::Char('j'));

        // The unstaged header, its hunk's header, one added and three context lines, then the staged header.
        assert_eq!((app.hunk, app.diff_scroll), (1, 7));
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
    fn j_returns_before_the_next_files_diff_is_read_which_shows_once_loaded() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("b.txt", "b\n");
        let mut app = repo.app();

        app.handle(KeyEvent::from(KeyCode::Char('j')));
        let shown = diff_lines(&app);
        app.settle_diff();

        assert_eq!(
            (shown, diff_lines(&app)),
            (
                vec![(LineKind::Added, "a".into())],
                vec![(LineKind::Added, "b".into())]
            )
        );
    }

    #[test]
    fn enter_straight_after_j_selects_the_next_files_hunks() {
        let repo = TempRepo::new();
        repo.write("a", b"\0bin\n");
        repo.write("b", "b\n");
        let mut app = repo.app();

        app.handle(KeyEvent::from(KeyCode::Char('j')));
        app.handle(KeyEvent::from(KeyCode::Enter));

        assert_eq!(app.pane, Pane::Diff(Select::Hunks));
    }

    #[test]
    fn a_diff_superseded_before_it_loads_is_never_shown() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("b.txt", "b\n");
        let mut app = repo.app();

        app.handle(KeyEvent::from(KeyCode::Char('j')));
        app.handle(KeyEvent::from(KeyCode::Char('k')));
        app.settle_diff();

        assert_eq!(diff_lines(&app), vec![(LineKind::Added, "a".into())]);
    }

    /// f.txt's 20 numbered lines, committed.
    fn numbered() -> String {
        (1..=20).map(|n| format!("{n}\n")).collect()
    }

    /// Commits f.txt's numbered lines, then changes lines 2 and 17 in the worktree, two hunks apart.
    fn two_changes(repo: &TempRepo) {
        repo.write("f.txt", numbered());
        repo.commit_all();
        repo.write("f.txt", both_changed());
    }

    fn both_changed() -> String {
        numbered()
            .replace("\n2\n", "\ntwo\n")
            .replace("17\n", "seventeen\n")
    }

    fn staged_text(repo: &TempRepo) -> String {
        String::from_utf8(repo.git(["show", ":f.txt"])).unwrap()
    }

    #[test]
    fn space_on_a_hunk_stages_only_it_and_the_next_hunk_takes_its_place() {
        let repo = TempRepo::new();
        two_changes(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        press(&mut app, KeyCode::Char(' '));

        let selected = app.hunks().nth(app.hunk).unwrap();
        let added = selected
            .lines()
            .iter()
            .find(|line| line.kind == LineKind::Added)
            .map(|line| line.content.clone());
        assert_eq!(
            (staged_text(&repo), app.pane, added),
            (
                numbered().replace("\n2\n", "\ntwo\n"),
                Pane::Diff(Select::Hunks),
                Some(b"seventeen".to_vec())
            )
        );
    }

    #[test]
    fn space_on_a_staged_hunk_unstages_it() {
        let repo = TempRepo::new();
        two_changes(&repo);
        repo.git(["add", "f.txt"]);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        press(&mut app, KeyCode::Char(' '));

        assert_eq!(staged_text(&repo), numbered().replace("\n2\n", "\ntwo\n"));
    }

    #[test]
    fn v_anchors_at_the_first_changed_line_and_j_extends_the_range_space_stages() {
        let repo = TempRepo::new();
        repo.write("f.txt", "a\nb\nc\n");
        repo.commit_all();
        repo.write("f.txt", "A\nB\nC\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('j'));
        let selecting = app.pane;
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            (selecting, staged_text(&repo), app.pane),
            (
                Pane::Diff(Select::Lines {
                    line: 1,
                    anchor: Some((0, 0))
                }),
                "c\n".to_owned(),
                Pane::Diff(Select::Hunks)
            )
        );
    }

    #[test]
    fn a_second_v_drops_the_anchor_so_space_stages_the_cursor_line_alone() {
        let repo = TempRepo::new();
        repo.write("f.txt", "a\nb\nc\n");
        repo.commit_all();
        repo.write("f.txt", "A\nB\nC\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        press(&mut app, KeyCode::Char('v'));
        (0..3).for_each(|_| {
            press(&mut app, KeyCode::Char('j'));
        });
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(staged_text(&repo), "a\nb\nc\nA\n");
    }

    #[test]
    fn esc_leaves_the_line_selection_then_the_diff() {
        let repo = TempRepo::new();
        two_changes(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('v'));

        press(&mut app, KeyCode::Esc);
        let hunks = app.pane;
        press(&mut app, KeyCode::Esc);

        assert_eq!((hunks, app.pane), (Pane::Diff(Select::Hunks), Pane::Files));
    }

    #[test]
    fn the_line_cursor_crosses_hunks_but_stops_at_the_end_of_its_section() {
        let repo = TempRepo::new();
        repo.write("f.txt", numbered());
        repo.commit_all();
        repo.write("f.txt", numbered().replace("\n9\n", "\nnine\n"));
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", both_changed().replace("\n9\n", "\nnine\n"));
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        press(&mut app, KeyCode::Char('v'));
        (0..30).for_each(|_| {
            press(&mut app, KeyCode::Char('j'));
        });
        let end = (app.hunk, app.pane);
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            end,
            (
                1,
                Pane::Diff(Select::Lines {
                    line: 7,
                    anchor: Some((0, 1))
                })
            )
        );
        assert_eq!(
            staged_text(&repo),
            both_changed().replace("\n9\n", "\nnine\n")
        );
    }

    #[test]
    fn the_line_cursor_scrolls_the_diff_only_as_far_as_keeps_it_in_view() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        let added = (1..=30).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("f.txt", format!("x\n{added}"));
        let mut app = repo.app();
        app.diff_height = 5;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('v'));

        (0..10).for_each(|_| {
            press(&mut app, KeyCode::Char('j'));
        });
        let down = app.diff_scroll;
        (0..10).for_each(|_| {
            press(&mut app, KeyCode::Char('k'));
        });

        // The hunk header is row 0 and its context line row 1, so the cursor on line 11 is row 12.
        assert_eq!((down, app.diff_scroll), (8, 2));
    }

    #[test]
    fn space_once_a_reload_has_moved_the_selected_hunk_stages_nothing() {
        let repo = TempRepo::new();
        two_changes(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));
        repo.write("f.txt", numbered().replace("\n2\n", "\ntwo\n"));
        let index = repo.index();

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        app.handle(KeyEvent::from(KeyCode::Char(' ')));

        assert_eq!(
            (app.message.as_deref(), repo.index()),
            (Some("the diff changed; select again"), index)
        );
    }

    #[test]
    fn space_once_a_reload_has_selected_another_file_with_the_same_hunk_stages_nothing() {
        let repo = TempRepo::new();
        repo.write("a.txt", "x\n");
        repo.write("b.txt", "x\n");
        repo.commit_all();
        repo.write("a.txt", "y\n");
        repo.write("b.txt", "y\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        repo.write("a.txt", "x\n");
        let index = repo.index();

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        app.handle(KeyEvent::from(KeyCode::Char(' ')));

        assert_eq!(
            (app.message.as_deref(), repo.index()),
            (Some("the diff changed; select again"), index)
        );
    }

    #[test]
    fn ctrl_d_and_ctrl_u_in_line_mode_carry_the_cursor_with_the_page() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        let added = (1..=30).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("f.txt", format!("x\n{added}"));
        let mut app = repo.app();
        app.diff_height = 5;
        app.diff_rows = 32;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('v'));

        [KeyCode::Char('d'), KeyCode::Char('d'), KeyCode::Char('u')]
            .into_iter()
            .for_each(|code| {
                app.handle(KeyEvent::new(code, KeyModifiers::CONTROL));
            });

        // Half a page is 2 rows: the cursor goes from line 1 to 5 and back to 3, row 4 in a view from row 2.
        assert_eq!(
            (app.pane, app.diff_scroll),
            (
                Pane::Diff(Select::Lines {
                    line: 3,
                    anchor: Some((0, 1))
                }),
                2
            )
        );
    }

    #[test]
    fn space_once_a_reload_has_dropped_the_line_selection_stages_nothing() {
        let repo = TempRepo::new();
        two_changes(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('v'));
        let index = repo.index();

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        app.handle(KeyEvent::from(KeyCode::Char(' ')));

        assert_eq!(
            (app.message.as_deref(), repo.index()),
            (Some("the diff changed; select again"), index)
        );
    }

    #[test]
    fn space_in_a_commits_diff_is_refused() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all();
        repo.write("f.txt", "2\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        let index = repo.index();

        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            (app.message.as_deref(), repo.index()),
            (Some("a commit's diff cannot be staged"), index)
        );
    }

    #[test]
    fn space_on_a_renamed_files_hunk_is_refused_with_the_reason() {
        let repo = TempRepo::new();
        repo.write("a.txt", numbered());
        repo.commit_all();
        repo.git(["mv", "a.txt", "b.txt"]);
        repo.write("b.txt", numbered().replace("\n2\n", "\ntwo\n"));
        repo.git(["add", "b.txt"]);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        let index = repo.index();

        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            (app.message.as_deref(), repo.index()),
            (Some("b.txt is renamed; unstage it whole"), index)
        );
    }

    /// The `tid` of each event in a trace whose line contains `needle`.
    fn threads_of(written: &str, needle: &str) -> HashSet<String> {
        written
            .lines()
            .filter(|line| line.contains(needle))
            .filter_map(|line| line.split(r#""tid":"#).nth(1))
            .filter_map(|rest| rest.split([',', '}']).next())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_traced_diff_read_is_recorded_off_the_thread_handling_keys() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("b.txt", "b\n");
        let mut app = repo.app();

        let written = traced(|| {
            app.handle(KeyEvent::from(KeyCode::Char('j')));
            app.settle_diff();
        });

        let keys = threads_of(&written, r#""name":"handle_at""#);
        let diffs = threads_of(&written, r#""subcommand":"diff""#);
        assert!(!keys.is_empty() && !diffs.is_empty(), "{written}");
        assert!(keys.is_disjoint(&diffs), "{written}");
    }

    #[test]
    fn space_stages_a_file_off_the_thread_handling_keys() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        let mut app = repo.app();

        let written = traced(|| {
            app.handle(KeyEvent::from(KeyCode::Char(' ')));
            app.settle_refresh();
        });

        let keys = threads_of(&written, r#""name":"handle_at""#);
        let adds = threads_of(&written, r#""subcommand":"add""#);
        assert!(!keys.is_empty() && !adds.is_empty(), "{written}");
        assert!(keys.is_disjoint(&adds), "{written}");
        assert!(app.status.files[0].staged.is_some());
    }

    #[test]
    fn space_on_a_hunk_stages_it_off_the_thread_handling_keys() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.commit_all();
        repo.write("a.txt", "b\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        let written = traced(|| {
            app.handle(KeyEvent::from(KeyCode::Char(' ')));
            app.settle_refresh();
        });

        let keys = threads_of(&written, r#""name":"handle_at""#);
        let applies = threads_of(&written, r#""subcommand":"apply""#);
        assert!(!keys.is_empty() && !applies.is_empty(), "{written}");
        assert!(keys.is_disjoint(&applies), "{written}");
        assert_eq!(app.status.files[0].unstaged, None);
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
    fn refresh_leaves_both_lists_as_they_were_until_git_answers() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        let mut app = repo.app();
        repo.commit_all();
        repo.write("b", "1\n");

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        let before = (selected_path(&app).map(Path::to_owned), commits_read(&app));
        app.settle_refresh();

        assert_eq!(
            (
                before,
                (selected_path(&app).map(Path::to_owned), commits_read(&app))
            ),
            ((Some("a".into()), 0), (Some("b".into()), 1))
        );
    }

    #[test]
    fn space_waits_for_a_pending_refresh_and_toggles_the_file_as_it_now_is() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        let mut app = repo.app();
        repo.git(["add", "a"]);

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(repo.index(), "");
    }

    #[test]
    fn space_in_the_diff_waits_for_a_pending_refresh_and_refuses_a_hunk_it_moved() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        repo.commit_all();
        repo.write("a", "2\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        repo.git(["add", "a"]);
        let index = repo.index();

        app.handle(KeyEvent::from(KeyCode::Char('r')));
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            (app.message.as_deref(), repo.index()),
            (Some("the diff changed; select again"), index)
        );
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
        assert_eq!(app.files.state.selected(), Some(1));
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

        assert_eq!(
            (selected_path(&app), app.sections().is_empty()),
            (None, true)
        );
    }

    #[test]
    fn a_diff_git_cannot_give_is_shown_in_the_diff_pane() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");

        let app = repo.app();

        assert!(
            matches!(app.sections(), [Section { diff: Err(message), .. }] if !message.is_empty()),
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
    fn ctrl_c_is_ignored_and_q_quits() {
        let repo = TempRepo::new();
        let mut app = repo.app();

        let ctrl_c = app.handle(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let ctrl_c = app.settle_quit(ctrl_c);

        assert_eq!(
            (ctrl_c, press(&mut app, KeyCode::Char('q'))),
            (Flow::Continue, Flow::Quit)
        );
    }

    #[test]
    fn q_with_nvim_busy_answers_at_once_and_leaves_the_wait_to_the_main_loop() {
        let repo = TempRepo::new();
        let mut app = repo.app();
        app.server.wait_started(Duration::from_secs(10)).unwrap();
        app.server
            .lua(
                "vim.schedule(function() vim.uv.sleep(2000) end)",
                Vec::new(),
            )
            .unwrap();

        let start = Instant::now();
        let flow = app.handle(KeyEvent::from(KeyCode::Char('q')));

        assert_eq!(
            (flow, start.elapsed() < Duration::from_secs(1)),
            (Flow::TryQuit(None), true)
        );
    }

    /// An app whose nvim has been readied for a UI, as a switch leaves it, and holds `path` with the unsaved contents
    /// `line`.
    fn editing(repo: &TempRepo, path: &str, line: &str) -> App {
        let mut app = repo.app();
        app.server.wait_started(Duration::from_secs(10)).unwrap();
        let mut preparing = app.server.prepare_attach(None).unwrap();
        app.server
            .poll_attach(&mut preparing, Duration::from_secs(30))
            .expect("nvim answered within 30s")
            .unwrap();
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
    }

    #[test]
    fn a_quit_leaves_nvim_running_until_quit_nvim_so_the_terminal_is_restored_first() {
        let repo = TempRepo::new();
        let mut app = editing(&repo, "f.txt", "edited");
        press(&mut app, KeyCode::Char('q'));

        let flow = press(&mut app, KeyCode::Char('d'));
        let running = app.server.pid().is_some();
        app.quit_nvim();

        assert_eq!((flow, running, app.server.pid()), (Flow::Quit, true, None));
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

    fn type_text(app: &mut App, text: &str) {
        text.chars().for_each(|ch| {
            press(app, KeyCode::Char(ch));
        });
    }

    #[test]
    fn a_commit_includes_a_stage_asked_for_before_it() {
        let repo = TempRepo::new();
        repo.write(".gitattributes", "b.txt filter=slow\n");
        repo.commit_all();
        repo.write("b.txt", "b\n");
        // Slows `git add`, so the commit would otherwise overtake it.
        repo.git(["config", "filter.slow.clean", "sleep 0.5; cat"]);
        let mut app = repo.app();

        [
            KeyCode::Char(' '),
            KeyCode::Char('c'),
            KeyCode::Char('x'),
            KeyCode::Enter,
        ]
        .into_iter()
        .for_each(|code| _ = app.handle(KeyEvent::from(code)));
        app.settle_commit();
        app.settle_refresh();

        assert_eq!(
            repo.git(["show", "--name-only", "--format=", "HEAD"]),
            b"b.txt\n"
        );
    }

    #[test]
    fn q_quits_once_a_stage_asked_for_before_it_is_done() {
        let repo = TempRepo::new();
        repo.write(".gitattributes", "b.txt filter=slow\n");
        repo.commit_all();
        repo.write("b.txt", "b\n");
        // Slows `git add`, so quitting would otherwise overtake it.
        repo.git(["config", "filter.slow.clean", "sleep 0.5; cat"]);
        let mut app = repo.app();

        _ = app.handle(KeyEvent::from(KeyCode::Char(' ')));
        let flow = app.handle(KeyEvent::from(KeyCode::Char('q')));

        assert_eq!(flow, Flow::TryQuit(None));
        assert_eq!(repo.git(["diff", "--cached", "--name-only"]), b"b.txt\n");
    }

    #[test]
    fn q_after_a_stage_that_fails_stays_to_say_why() {
        let repo = TempRepo::new();
        repo.write(".gitattributes", "b.txt filter=broken\n");
        repo.commit_all();
        repo.write("b.txt", "b\n");
        repo.git(["config", "filter.broken.clean", "exit 1"]);
        repo.git(["config", "filter.broken.required", "true"]);
        let mut app = repo.app();

        _ = app.handle(KeyEvent::from(KeyCode::Char(' ')));
        let flow = app.handle(KeyEvent::from(KeyCode::Char('q')));

        assert_eq!(flow, Flow::Continue);
        let message = app.message.unwrap_or_default();
        assert!(message.contains("git add failed"), "{message}");
    }

    #[test]
    fn c_then_a_message_then_enter_commits_the_staged_changes_and_refreshes_both_lists() {
        let repo = TempRepo::new();
        repo.write("staged.txt", "1\n");
        repo.write("unstaged.txt", "1\n");
        repo.commit_all();
        repo.write("staged.txt", "2\n");
        repo.write("unstaged.txt", "2\n");
        repo.git(["add", "staged.txt"]);
        let mut app = repo.app();

        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "Tidy up");
        press(&mut app, KeyCode::Enter);

        let files = app
            .status
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(files, [PathBuf::from("unstaged.txt")]);
        let top = app
            .log
            .history
            .as_ref()
            .ok()
            .and_then(|history| history.commits().first())
            .map(|commit| commit.subject.as_str());
        assert_eq!(top, Some("Tidy up"));
        assert_eq!(
            (app.commit_prompt.open, app.commit_prompt.draft.as_str()),
            (false, "")
        );
    }

    #[test]
    fn a_refused_commit_shows_what_git_said_in_the_diff_pane_and_keeps_the_message() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all();
        repo.write("f.txt", "2\n");
        let mut app = repo.app();

        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "Nothing staged");
        press(&mut app, KeyCode::Enter);

        let Some(refusal) = app.refusal.as_ref().map(|refusal| refusal.output.clone()) else {
            panic!("no refusal shown");
        };
        assert!(refusal.contains("no changes added to commit"), "{refusal}");
        app.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.refusal.is_some(), "scrolling hid the refusal");
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(
            (
                app.refusal.is_none(),
                app.commit_prompt.open,
                app.commit_prompt.draft.as_str()
            ),
            (true, true, "Nothing staged")
        );
    }

    #[test]
    fn the_commit_prompt_edits_its_message_ignores_control_keys_and_esc_keeps_it() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all();
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('c'));

        type_text(&mut app, "Fix q");
        press(&mut app, KeyCode::Backspace);
        let ctrl_c = app.handle(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        press(&mut app, KeyCode::Esc);
        let typed_after_esc = press(&mut app, KeyCode::Char('j'));

        assert_eq!(
            (
                ctrl_c,
                typed_after_esc,
                app.commit_prompt.open,
                app.commit_prompt.draft.as_str()
            ),
            (Flow::Continue, Flow::Continue, false, "Fix ")
        );
    }

    #[test]
    fn q_while_a_commit_runs_says_so_and_does_not_quit() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.git(["add", "f.txt"]);
        repo.hook(
            "pre-commit",
            "#!/bin/sh\nwhile [ ! -e .git/go ]; do sleep 0.01; done\n",
        );
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "Slow hook");
        app.handle(KeyEvent::from(KeyCode::Enter));

        let flow = app.handle(KeyEvent::from(KeyCode::Char('q')));
        let message = app.message.clone();
        repo.write(repo.path().join(".git/go"), "");
        app.settle_commit();

        assert_eq!(
            (flow, message.as_deref()),
            (Flow::Continue, Some(COMMIT_RUNNING))
        );
    }

    fn top_refs(app: &App) -> Vec<(RefKind, String)> {
        app.log
            .history
            .as_ref()
            .ok()
            .and_then(|history| history.commits().first())
            .map(|commit| {
                commit
                    .refs
                    .iter()
                    .map(|label| (label.kind, label.name.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A repository whose `origin` has its one commit, since amended locally, so a push is rejected for want of
    /// force.
    fn amended_after_pushing() -> (TempRepo, Remote) {
        let repo = TempRepo::new();
        let remote = Remote::new(&repo);
        remote.add_to(&repo, "origin");
        repo.commit_all();
        repo.git(["push", "-q", "-u", "origin", "HEAD"]);
        repo.git(["commit", "-q", "--amend", "--allow-empty", "-m", "amended"]);
        (repo, remote)
    }

    #[test]
    fn capital_p_pushes_the_branch_and_the_log_shows_the_remote_at_it() {
        let repo = TempRepo::new();
        let origin = Remote::new(&repo);
        origin.add_to(&repo, "origin");
        repo.commit_all();
        let mut app = repo.app();

        press(&mut app, KeyCode::Char('P'));

        assert_eq!(
            (top_refs(&app), app.refusal.is_none()),
            (
                vec![
                    (RefKind::Head, "master".to_owned()),
                    (RefKind::Remote, "origin/master".to_owned())
                ],
                true
            )
        );
    }

    #[test]
    fn a_rejected_push_shows_why_and_asks_and_y_forces_it_with_lease() {
        let (repo, remote) = amended_after_pushing();
        let mut app = repo.app();

        press(&mut app, KeyCode::Char('P'));
        let asked = (
            app.refusal.as_ref().map(|refusal| refusal.of),
            app.push.asking_force.clone(),
        );
        app.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        let asking_after_scroll = app.push.asking_force.is_some();
        press(&mut app, KeyCode::Char('y'));

        assert_eq!(
            (
                asked,
                asking_after_scroll,
                remote.head_of(&repo, "master") == repo.git(["rev-parse", "HEAD"]),
                app.push.asking_force.is_some(),
                app.refusal.is_none()
            ),
            (
                (Some(Action::Push), Some("master".to_owned())),
                true,
                true,
                false,
                true
            )
        );
    }

    #[test]
    fn any_other_key_declines_a_forced_push_and_does_nothing_else() {
        let (repo, remote) = amended_after_pushing();
        let pushed = remote.head_of(&repo, "master");
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('P'));

        let flow = press(&mut app, KeyCode::Char('q'));

        assert_eq!(
            (
                flow,
                remote.head_of(&repo, "master") == pushed,
                app.push.asking_force.is_some(),
                app.refusal.is_none()
            ),
            (Flow::Continue, true, false, true)
        );
    }

    #[test]
    fn a_refused_push_shows_what_git_said_without_offering_force() {
        let repo = TempRepo::new();
        let origin = Remote::new(&repo);
        origin.add_to(&repo, "origin");
        repo.commit_all();
        repo.hook("pre-push", "#!/bin/sh\necho not on fridays\nexit 1\n");
        let mut app = repo.app();

        press(&mut app, KeyCode::Char('P'));

        let Some(refusal) = app.refusal.as_ref() else {
            panic!("no refusal shown");
        };
        assert!(
            refusal.output.contains("not on fridays"),
            "{}",
            refusal.output
        );
        assert_eq!(
            (refusal.of, app.push.asking_force.is_some()),
            (Action::Push, false)
        );
    }

    #[test]
    fn capital_p_on_a_detached_head_says_there_is_no_branch_to_push() {
        let repo = TempRepo::new();
        let origin = Remote::new(&repo);
        origin.add_to(&repo, "origin");
        repo.commit_all();
        repo.git(["checkout", "-q", "--detach"]);
        let mut app = repo.app();

        press(&mut app, KeyCode::Char('P'));

        let message = app.message.clone().unwrap_or_default();
        assert!(message.contains("detached"), "{message}");
    }

    #[test]
    fn capital_p_reads_the_branch_to_push_off_the_thread_handling_keys() {
        let repo = TempRepo::new();
        let origin = Remote::new(&repo);
        origin.add_to(&repo, "origin");
        repo.commit_all();
        let mut app = repo.app();

        let written = traced(|| {
            app.handle(KeyEvent::from(KeyCode::Char('P')));
            app.settle_push();
        });

        let keys = threads_of(&written, r#""name":"handle_at""#);
        let reads = threads_of(&written, r#""subcommand":"symbolic-ref""#);
        assert!(!keys.is_empty() && !reads.is_empty(), "{written}");
        assert!(keys.is_disjoint(&reads), "{written}");
    }

    #[test]
    fn y_forces_the_branch_that_was_rejected_though_head_has_moved_to_another() {
        let (repo, remote) = amended_after_pushing();
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('P'));
        let amended = repo.git(["rev-parse", "master"]);
        repo.git(["checkout", "-q", "-b", "other"]);

        press(&mut app, KeyCode::Char('y'));

        assert_eq!(
            (
                remote.head_of(&repo, "master") == amended,
                repo.git(["ls-remote", "--heads", remote.path(), "other"])
            ),
            (true, Vec::new())
        );
    }

    #[test]
    fn a_commit_refused_while_asking_to_force_a_push_ends_the_question() {
        let (repo, _remote) = amended_after_pushing();
        repo.write("f.txt", "1\n");
        repo.git(["add", "f.txt"]);
        repo.hook(
            "pre-commit",
            "#!/bin/sh\nwhile [ ! -e .git/go ]; do sleep 0.01; done\necho lint failed\nexit 1\n",
        );
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "Slow hook");
        app.handle(KeyEvent::from(KeyCode::Enter));
        app.handle(KeyEvent::from(KeyCode::Char('P')));
        app.settle_push();
        let asked = app.push.asking_force.is_some();

        repo.write(repo.path().join(".git/go"), "");
        app.settle_commit();

        assert_eq!(
            (
                asked,
                app.refusal.as_ref().map(|refusal| refusal.of),
                app.push.asking_force
            ),
            (true, Some(Action::Commit), None)
        );
    }

    #[test]
    fn q_while_a_push_runs_says_so_and_does_not_quit() {
        let repo = TempRepo::new();
        let origin = Remote::new(&repo);
        origin.add_to(&repo, "origin");
        repo.commit_all();
        repo.hook(
            "pre-push",
            "#!/bin/sh\nwhile [ ! -e .git/go ]; do sleep 0.01; done\n",
        );
        let mut app = repo.app();
        app.handle(KeyEvent::from(KeyCode::Char('P')));

        let flow = app.handle(KeyEvent::from(KeyCode::Char('q')));
        let message = app.message.clone();
        let again = app.handle(KeyEvent::from(KeyCode::Char('P')));
        let message_again = app.message.clone();
        repo.write(repo.path().join(".git/go"), "");
        app.settle_push();

        assert_eq!(
            (flow, message.as_deref(), again, message_again.as_deref()),
            (
                Flow::Continue,
                Some(PUSH_RUNNING),
                Flow::Continue,
                Some("a push is already running")
            )
        );
    }

    #[test]
    fn ctrl_d_in_the_terminal_pane_scrolls_a_shown_refusal() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        let mut app = repo.app();
        app.terminal_shown = true;
        app.handle(KeyEvent::from(KeyCode::BackTab));
        app.refusal = Some(Refusal {
            of: Action::Commit,
            output: "failed\n".repeat(20),
        });
        (app.diff_rows, app.diff_height) = (20, 4);

        app.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));

        assert_eq!(
            (app.pane, app.refusal.is_some(), app.diff_scroll),
            (Pane::Terminal(Keys::Gunt), true, 2)
        );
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
    fn ctrl_j_and_ctrl_k_move_the_list_selection_half_a_page_within_the_list() {
        let repo = TempRepo::new();
        ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .for_each(|name| repo.write(name, "1\n"));
        let mut app = repo.app();
        app.files.height = 4;

        let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
        app.handle(ctrl('j'));
        let after_one = app.files.state.selected();
        (0..5).for_each(|_| _ = app.handle(ctrl('j')));
        let at_end = app.files.state.selected();
        app.handle(ctrl('k'));

        assert_eq!(
            (
                after_one,
                at_end,
                app.files.state.selected(),
                app.diff_scroll
            ),
            (Some(2), Some(5), Some(3), 0)
        );
        assert_eq!(selected_path(&app), Some(Path::new("d")));
    }

    #[test]
    fn ctrl_j_past_the_last_commit_read_lands_in_the_next_page() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 50);
        let mut app = repo.app();
        app.focus = Focus::Log;
        app.log.state.select(Some(PAGE - 12));
        // A taller terminal since the last move: half the new height reaches past the commits read.
        app.log.height = 40;

        app.handle(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));

        assert_eq!(
            (commits_read(&app), app.log.state.selected()),
            (PAGE + 50, Some(PAGE + 8))
        );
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
    fn space_stages_a_partly_staged_file_in_full_then_unstages_it() {
        let repo = TempRepo::new();
        repo.write("f.txt", "one\n");
        repo.commit_all();
        repo.write("f.txt", "two\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "three\n");
        repo.write("n.txt", "new\n");
        let mut app = repo.app();
        let codes = |app: &App| {
            let code =
                |entry: &Option<Entry>| entry.as_ref().map_or(".", |entry| entry.change.code());
            app.status
                .files
                .iter()
                .map(|file| {
                    let path = file.path.to_string_lossy().into_owned();
                    (path, code(&file.staged), code(&file.unstaged))
                })
                .collect::<Vec<_>>()
        };

        press(&mut app, KeyCode::Char(' '));
        let staged = (codes(&app), selected_path(&app).map(Path::to_owned));
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            staged,
            (
                vec![("f.txt".into(), "M", "."), ("n.txt".into(), ".", "?")],
                Some("f.txt".into())
            )
        );
        assert_eq!(
            codes(&app),
            [("f.txt".into(), ".", "M"), ("n.txt".into(), ".", "?")]
        );
        assert_eq!(
            diff_lines(&app),
            vec![
                (LineKind::Removed, "one".into()),
                (LineKind::Added, "three".into()),
            ]
        );
    }

    #[test]
    fn space_on_a_directory_stages_every_file_under_it_then_unstages_them() {
        let repo = TempRepo::new();
        repo.write("ui/a", "1\n");
        repo.write("ui/b", "1\n");
        repo.write("uix/c", "1\n");
        repo.commit_all();
        repo.write("ui/a", "2\n");
        repo.write("ui/b", "2\n");
        repo.git(["add", "ui/b"]);
        repo.write("ui/n", "new\n");
        repo.write("uix/c", "2\n");
        let mut app = repo.app();
        let codes = |app: &App| {
            let code =
                |entry: &Option<Entry>| entry.as_ref().map_or(".", |entry| entry.change.code());
            app.status
                .files
                .iter()
                .map(|file| {
                    let path = file.path.to_string_lossy().into_owned();
                    (path, code(&file.staged), code(&file.unstaged))
                })
                .collect::<Vec<_>>()
        };
        let dir = app
            .rows()
            .iter()
            .position(|row| row.key(&app.status.files) == Some(Key::Dir("ui".into())));
        app.files.state.select(dir);

        press(&mut app, KeyCode::Char(' '));
        let staged = (codes(&app), app.selected_key());
        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            staged,
            (
                vec![
                    ("ui/a".into(), "M", "."),
                    ("ui/b".into(), "M", "."),
                    ("ui/n".into(), "A", "."),
                    ("uix/c".into(), ".", "M"),
                ],
                Some(Key::Dir("ui".into()))
            )
        );
        assert_eq!(
            (codes(&app), app.selected_key()),
            (
                vec![
                    ("ui/a".into(), ".", "M"),
                    ("ui/b".into(), ".", "M"),
                    ("uix/c".into(), ".", "M"),
                    ("ui/n".into(), ".", "?"),
                ],
                Some(Key::Dir("ui".into()))
            )
        );
    }

    #[test]
    fn space_on_a_directory_with_a_conflict_under_it_names_it_and_leaves_the_index_alone() {
        let repo = TempRepo::new();
        repo.conflict("ui/f.txt");
        repo.write("ui/a.txt", "new\n");
        let index = repo.index();
        let mut app = repo.app();
        let dir = app
            .rows()
            .iter()
            .position(|row| row.key(&app.status.files) == Some(Key::Dir("ui".into())));
        app.files.state.select(dir);

        press(&mut app, KeyCode::Char(' '));

        assert_eq!(
            app.message.as_deref(),
            Some("ui/f.txt has a merge conflict; resolve it with your merge tool")
        );
        assert_eq!(repo.index(), index);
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
    fn nvim_is_not_warmed_before_the_first_status_is_shown() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app_before_first_read();
        app.server.wait_started(Duration::from_secs(10)).unwrap();

        let warmed = app.warm_lsp();

        assert_eq!((warmed, app.server.wants_warming()), (false, true));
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

    /// The Files list's rows, each its depth and name.
    fn outline(app: &App) -> Vec<(usize, String)> {
        app.rows()
            .iter()
            .map(|row| (row.depth, row.name.to_string_lossy().into_owned()))
            .collect()
    }

    fn selected_key(app: &App) -> Option<Key> {
        app.selected_key()
    }

    #[test]
    fn enter_on_a_directory_collapses_and_expands_it_and_r_keeps_both() {
        let repo = TempRepo::new();
        repo.write("d/a.txt", "a\n");
        repo.write("d/b.txt", "b\n");
        repo.write("z.txt", "z\n");
        let mut app = repo.app();

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('r'));
        let collapsed = (outline(&app), selected_key(&app), app.pane);
        press(&mut app, KeyCode::Enter);

        assert_eq!(
            collapsed,
            (
                vec![(0, "d".to_owned()), (0, "z.txt".to_owned())],
                Some(Key::Dir("d".into())),
                Pane::Files
            )
        );
        assert_eq!(outline(&app).len(), 4);
    }

    #[test]
    fn a_directory_shows_each_file_under_it_as_selecting_that_file_does() {
        let repo = TempRepo::new();
        ["d/m", "d/del", "d/ps", "d/nl", "d/p", "x/r", "dx/f"]
            .iter()
            .for_each(|path| repo.write(path, "1\n2\n"));
        repo.write("d/b", b"\0bin\n");
        repo.commit_all();
        repo.write("d/m", "1\nM\n");
        std::fs::remove_file(repo.path().join("d/del")).unwrap();
        repo.write("d/u", "u\n");
        repo.write("d/sub/s", "s\n");
        repo.git(["mv", "x/r", "d/r"]);
        repo.write("d/ps", "1\nS\n");
        repo.git(["add", "d/ps"]);
        repo.write("d/ps", "U\nS\n");
        repo.write("d/nl", "1\n2");
        repo.write("d/b", b"\0bin2\n");
        repo.git(["rm", "-q", "d/p"]);
        repo.write("d/p/q", "q\n");
        repo.git(["add", "d/p/q"]);
        repo.write("dx/f", "1\nX\n");
        let mut app = repo.app();
        app.files.collapsed.insert("d/sub".into());
        let dir = app
            .rows()
            .iter()
            .position(|row| row.key(&app.status.files) == Some(Key::Dir("d".into())));
        app.files.state.select(dir);
        app.reload_diff();
        app.settle_diff();

        let Diff::Dir { files, .. } = &app.diff else {
            panic!("not a directory diff");
        };
        let shown = files
            .iter()
            .map(|(file, sections)| (file.path().to_owned(), format!("{sections:?}")))
            .collect::<Vec<_>>();
        let alone = shown
            .iter()
            .map(|(path, _)| {
                let row = app.reveal(path);
                app.files.state.select(row);
                app.reload_diff();
                app.settle_diff();
                (path.clone(), format!("{:?}", app.sections()))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            shown
                .iter()
                .map(|(path, _)| path.to_str())
                .collect::<Vec<_>>(),
            [
                "d/p/q", "d/sub/s", "d/b", "d/del", "d/m", "d/nl", "d/p", "d/ps", "d/r", "d/u"
            ]
            .map(Some)
        );
        assert!(
            shown.iter().all(|(_, sections)| !sections.contains("Err(")),
            "{shown:#?}"
        );
        assert_eq!(shown, alone);
    }

    #[test]
    fn the_selected_row_survives_a_refresh_that_adds_a_row_above_it() {
        let repo = TempRepo::new();
        repo.write("m/x.txt", "x\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));
        repo.write("b/y.txt", "y\n");

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(
            (app.files.state.selected(), selected_path(&app)),
            (Some(3), Some(Path::new("m/x.txt")))
        );
    }

    #[test]
    fn backtick_switches_to_flat_and_back_keeping_the_selected_file() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("d/f.txt", "f\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));

        press(&mut app, KeyCode::Char('`'));
        let flat = (
            app.view,
            app.files.state.selected(),
            selected_path(&app).map(Path::to_owned),
        );
        press(&mut app, KeyCode::Char('`'));

        assert_eq!(flat, (View::Flat, Some(0), Some("a.txt".into())));
        assert_eq!(
            (app.view, app.files.state.selected(), selected_path(&app)),
            (View::Tree, Some(2), Some(Path::new("a.txt")))
        );
    }

    #[test]
    fn backtick_on_a_collapsed_directory_selects_its_first_file_in_tree_order() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("d/b.txt", "b\n");
        repo.write("d/e/c.txt", "c\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);

        press(&mut app, KeyCode::Char('`'));

        assert_eq!(selected_path(&app), Some(Path::new("d/e/c.txt")));
    }

    #[test]
    fn backtick_back_to_the_tree_expands_the_selected_files_collapsed_directory() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("d/f.txt", "f\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('`'));
        press(&mut app, KeyCode::Char('j'));

        press(&mut app, KeyCode::Char('`'));

        assert_eq!(
            (outline(&app).len(), selected_path(&app)),
            (3, Some(Path::new("d/f.txt")))
        );
    }

    #[test]
    fn a_collapsed_directory_that_stops_being_a_row_is_forgotten() {
        let repo = TempRepo::new();
        repo.write("d/a.txt", "a\n");
        repo.write("d/e/f.txt", "f\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        std::fs::remove_file(repo.path().join("d/a.txt")).unwrap();
        press(&mut app, KeyCode::Char('r'));
        repo.write("d/a.txt", "a\n");

        press(&mut app, KeyCode::Char('r'));

        assert_eq!(outline(&app).len(), 4);
    }
}
