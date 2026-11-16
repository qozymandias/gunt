//! The nvim server: one `nvim --embed --headless` per gzy process, driven over msgpack-RPC on its stdio.

use std::{
    ffi::{OsStr, OsString},
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use nvim_rs::{
    Handler, Neovim, Value, compat::tokio::Compat, create::tokio::new_child_cmd, error::LoopError,
};
use rootcause::prelude::*;
use tokio::{
    process::{Child, ChildStdin},
    runtime::Runtime,
    sync::Notify,
    task::JoinHandle,
};

use crate::version::Version;

const MINIMUM: Version = Version(0, 11);
/// How long any request may take. nvim answers nothing while it waits on a prompt, such as a swap file warning.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long nvim gets to exit once its stdin closes, before it is killed.
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const GZY_LUA: &str = include_str!("gzy.lua");
const QUIT_LUA: &str = include_str!("quit.lua");

type Nvim = Neovim<Compat<ChildStdin>>;

/// A line of a file, as nvim shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// Absolute.
    pub path: PathBuf,
    /// 1-based.
    pub line: u32,
}

/// Where nvim's cursor is, with its line on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub place: Place,
    pub buffer: Buffer,
}

/// Whether a file's buffer matches the file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Buffer {
    Saved,
    Unsaved,
}

/// What a UI needs to attach, and what gzy should tell the user about getting there.
pub struct Attach {
    /// `v:servername`, which `nvim --remote-ui --server` connects to.
    pub server_name: OsString,
    pub notices: Vec<String>,
}

/// Whether `Server::revive` found nvim running.
#[derive(Debug, PartialEq, Eq)]
pub enum Revival {
    Alive,
    /// It had exited and a new one was started, so nothing the old one loaded (LSP clients) is warm.
    Restarted,
}

/// Which nvim configuration the server loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Config {
    /// The user's own config, as plain `nvim` loads it.
    User,
    /// No config and no swap files (`--clean -n`), so tests neither depend on nor touch the developer's setup.
    Clean,
}

impl Config {
    /// `Clean` when `GZY_TEST_NVIM_CLEAN` is set, for tests that run the gzy binary; otherwise `User`.
    pub fn from_env() -> Self {
        if std::env::var_os("GZY_TEST_NVIM_CLEAN").is_some() {
            Self::Clean
        } else {
            Self::User
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::User => &[],
            Self::Clean => &["--clean", "-n"],
        }
    }
}

/// gzy's nvim, started in the background so gzy draws at once, and stopped when gzy quits or this is dropped.
/// The child also exits when its stdin closes, which covers gzy dying to a signal.
pub struct Server {
    runtime: Runtime,
    root: PathBuf,
    config: Config,
    /// `None` once stopped.
    session: Option<Session>,
}

struct Session {
    nvim: Nvim,
    child: Child,
    io: JoinHandle<Result<(), Box<LoopError>>>,
    startup: Startup,
    /// Whether the return keymap and quit override are installed.
    set_up: bool,
}

/// Loading gzy's Lua helpers and waiting for nvim's VimEnter.
enum Startup {
    Running(JoinHandle<rootcause::Result<()>>),
    /// The outcome as a message, so it can be reported more than once.
    Finished(Result<(), String>),
}

/// How a session ends.
#[derive(Clone, Copy)]
enum Stop {
    /// `:qa!`, which removes swap files, then close the channel.
    Quit,
    /// Only close the channel. Swap files are left, so unsaved edits stay recoverable.
    Close,
}

/// Receives nvim's notifications.
#[derive(Clone)]
struct Events {
    entered: Arc<Notify>,
}

impl Handler for Events {
    type Writer = Compat<ChildStdin>;

    async fn handle_notify(&self, name: String, _args: Vec<Value>, _nvim: Nvim) {
        if name == "gzy_entered" {
            // Stores a permit when nobody waits yet, so a notification that arrives first is not lost.
            self.entered.notify_one();
        }
    }
}

impl Server {
    /// Spawns nvim in `root` and returns without waiting for its startup, which `wait_started` waits for.
    pub fn start(root: &Path, config: Config) -> rootcause::Result<Self> {
        let version = match std::process::Command::new("nvim").arg("--version").output() {
            Err(err) if err.kind() == ErrorKind::NotFound => bail!(
                "gzy needs nvim {}.{} or newer, and found none on PATH",
                MINIMUM.0,
                MINIMUM.1
            ),
            output => output.context("running nvim --version")?,
        };
        Self::check_version(&version.stdout)?;
        // One worker, so RPC traffic and startup progress while the UI thread blocks on the terminal.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let session = Session::spawn(&runtime, root, config)?;
        Ok(Self {
            runtime,
            root: root.to_owned(),
            config,
            session: Some(session),
        })
    }

    /// Starts a new nvim if this one has exited. A server stopped by `quit` counts as exited.
    pub fn revive(&mut self) -> rootcause::Result<Revival> {
        if self.alive() {
            return Ok(Revival::Alive);
        }
        if let Some(session) = self.session.take() {
            self.runtime.block_on(session.stop(Stop::Close));
        }
        self.session = Some(Session::spawn(&self.runtime, &self.root, self.config)?);
        Ok(Revival::Restarted)
    }

    /// Whether nvim is still running.
    pub fn alive(&mut self) -> bool {
        self.session
            .as_mut()
            .is_some_and(|session| matches!(session.child.try_wait(), Ok(None)))
    }

    /// nvim's process id while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.session.as_ref()?.child.id()
    }

    /// Waits up to `limit` for nvim to finish starting.
    pub fn wait_started(&mut self, limit: Duration) -> rootcause::Result<()> {
        let Some(session) = &mut self.session else {
            bail!("nvim has stopped");
        };
        match session.startup.wait(&self.runtime, limit) {
            None => bail!("nvim did not finish starting within {}s", limit.as_secs()),
            Some(Err(message)) => bail!("nvim failed to start: {message}"),
            Some(Ok(())) => Ok(()),
        }
    }

    /// Whether nvim has finished starting, without waiting.
    pub fn started(&mut self) -> bool {
        self.session.as_mut().is_some_and(|session| {
            matches!(
                session.startup.wait(&self.runtime, Duration::ZERO),
                Some(Ok(()))
            )
        })
    }

    /// Names of nvim's buffers with unsaved changes: absolute, or empty for an unnamed buffer.
    pub fn modified_buffers(&mut self) -> rootcause::Result<Vec<PathBuf>> {
        // Nothing can be edited before startup finishes, and an nvim that has exited holds nothing.
        if !self.started() || !self.alive() {
            return Ok(Vec::new());
        }
        let names = self.lua("return require('gzy').modified_buffers()", Vec::new())?;
        Self::paths(names)
    }

    /// Gets a started nvim ready for a UI: on the first call, maps `<leader>gg` to `:detach` and installs the
    /// quit override; then arranges for the attaching UI to open `path`, as `:edit` would.
    pub fn prepare_attach(&mut self, path: Option<&Path>) -> rootcause::Result<Attach> {
        let mut notices = Vec::new();
        if !self.session.as_ref().is_some_and(|session| session.set_up) {
            let set_up = "return require('gzy').set_up(...)";
            match self.lua(set_up, vec![QUIT_LUA.into()])? {
                Value::Boolean(false) => {}
                Value::Boolean(true) => notices.push(
                    "<leader>gg was mapped in your nvim config; gzy maps it to :detach".to_owned(),
                ),
                other => bail!("nvim answered set-up with {other}"),
            }
            if let Some(session) = &mut self.session {
                session.set_up = true;
            }
        }
        let path = path.map_or_else(Vec::new, |path| {
            vec![Value::Binary(path.as_os_str().as_bytes().to_vec())]
        });
        let name = match self.lua("return require('gzy').prepare_attach(...)", path)? {
            Value::String(name) if !name.as_bytes().is_empty() => name,
            other => {
                bail!("nvim has no server address for a UI to attach to (v:servername is {other})")
            }
        };
        Ok(Attach {
            server_name: OsStr::from_bytes(name.as_bytes()).to_owned(),
            notices,
        })
    }

    /// Where nvim's cursor is, when it is in a file. In a buffer with unsaved changes, the line is mapped to
    /// the file on disk.
    pub fn place(&mut self) -> rootcause::Result<Option<Cursor>> {
        match self.lua("return require('gzy').place()", Vec::new())? {
            Value::Nil => Ok(None),
            Value::Array(fields) => match fields.as_slice() {
                [
                    Value::String(path),
                    Value::Integer(line),
                    Value::Boolean(modified),
                ] => Ok(line
                    .as_u64()
                    .and_then(|line| u32::try_from(line).ok())
                    .map(|line| Cursor {
                        place: Place {
                            path: PathBuf::from(OsStr::from_bytes(path.as_bytes())),
                            line,
                        },
                        buffer: if *modified {
                            Buffer::Unsaved
                        } else {
                            Buffer::Saved
                        },
                    })),
                _ => bail!("nvim gave its cursor as {fields:?}"),
            },
            other => bail!("nvim gave its cursor as {other}"),
        }
    }

    /// `:wall`. Fails with nvim's message for the first buffer it could not write.
    pub fn write_all(&mut self) -> rootcause::Result<()> {
        match self.lua("return require('gzy').write_all()", Vec::new())? {
            Value::Nil => Ok(()),
            Value::String(message) => bail!("{}", String::from_utf8_lossy(message.as_bytes())),
            other => bail!("nvim answered :wall with {other}"),
        }
    }

    /// Stops nvim, discarding unsaved changes. A server that has not finished starting is closed instead, as
    /// it cannot hold any.
    pub fn quit(&mut self) {
        let stop = if self.started() {
            Stop::Quit
        } else {
            Stop::Close
        };
        if let Some(session) = self.session.take() {
            self.runtime.block_on(session.stop(stop));
        }
    }

    /// Runs Lua in nvim, where `args` are `...`.
    pub(crate) fn lua(&mut self, code: &str, args: Vec<Value>) -> rootcause::Result<Value> {
        let Some(session) = &self.session else {
            bail!("nvim has stopped");
        };
        let call = async {
            tokio::time::timeout(REQUEST_TIMEOUT, session.nvim.exec_lua(code, args)).await
        };
        match self.runtime.block_on(call) {
            Err(_) => bail!("nvim did not answer within {}s", REQUEST_TIMEOUT.as_secs()),
            Ok(Err(err)) => bail!("nvim: {err}"),
            Ok(Ok(value)) => Ok(value),
        }
    }

    /// A Lua list of paths.
    fn paths(list: Value) -> rootcause::Result<Vec<PathBuf>> {
        match list {
            Value::Array(paths) => paths
                .into_iter()
                .map(|path| match path {
                    Value::String(path) => Ok(PathBuf::from(OsStr::from_bytes(path.as_bytes()))),
                    other => bail!("nvim gave a path as {other}"),
                })
                .collect(),
            // An empty Lua table is ambiguous, and may come back as a map.
            Value::Map(entries) if entries.is_empty() => Ok(Vec::new()),
            other => bail!("nvim listed paths as {other}"),
        }
    }

    fn check_version(output: &[u8]) -> rootcause::Result<()> {
        Version::parse(output, "NVIM v")?.require("nvim", MINIMUM)
    }
}

impl Drop for Server {
    /// Closes rather than quits, so that after a panic the swap files still hold any unsaved edits.
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            self.runtime.block_on(session.stop(Stop::Close));
        }
    }
}

impl Startup {
    /// The outcome, once startup has finished within `limit`; a zero `limit` only checks.
    fn wait(&mut self, runtime: &Runtime, limit: Duration) -> Option<&Result<(), String>> {
        if let Self::Running(task) = self {
            let joined = runtime
                .block_on(async { tokio::time::timeout(limit, task).await })
                .ok()?;
            *self = Self::Finished(match joined {
                Ok(Ok(())) => Ok(()),
                Ok(Err(report)) => Err(report.format_current_context().to_string()),
                Err(err) => Err(err.to_string()),
            });
        }
        match self {
            Self::Finished(outcome) => Some(outcome),
            Self::Running(_) => None,
        }
    }
}

impl Session {
    /// Spawns `nvim --embed --headless` in `root`, then loads gzy's helpers and waits for VimEnter in the
    /// background.
    fn spawn(runtime: &Runtime, root: &Path, config: Config) -> rootcause::Result<Self> {
        let mut command = tokio::process::Command::new("nvim");
        command
            .args(config.args())
            .args(["--embed", "--headless"])
            .current_dir(root)
            // Startup errors would otherwise land on gzy's screen.
            .stderr(Stdio::null());
        let entered = Arc::new(Notify::new());
        let events = Events {
            entered: entered.clone(),
        };
        let (nvim, io, child) = runtime
            .block_on(new_child_cmd(&mut command, events))
            .context("spawning nvim")?;
        let startup = runtime.spawn({
            let nvim = nvim.clone();
            async move {
                let load = "package.loaded.gzy = assert(loadstring(..., '=gzy.lua'))()";
                nvim.exec_lua(load, vec![GZY_LUA.into()])
                    .await
                    .map_err(|err| report!("loading gzy.lua: {err}"))?;
                let channel = nvim
                    .get_api_info()
                    .await
                    .map_err(|err| report!("{err}"))?
                    .into_iter()
                    .next()
                    .unwrap_or(Value::Nil);
                nvim.exec_lua("require('gzy').notify_entered(...)", vec![channel])
                    .await
                    .map_err(|err| report!("{err}"))?;
                entered.notified().await;
                Ok(())
            }
        });
        Ok(Self {
            nvim,
            child,
            io,
            startup: Startup::Running(startup),
            set_up: false,
        })
    }

    /// Ends nvim, killing it if it has not exited `EXIT_TIMEOUT` after its stdin closed.
    async fn stop(mut self, stop: Stop) {
        if let Startup::Running(task) = &self.startup {
            task.abort();
        }
        if let Stop::Quit = stop {
            // nvim exits before it can answer, so the request fails with a closed channel; nothing to report.
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, self.nvim.command("qa!")).await;
        }
        // stdin closes only when every handle on it is dropped, and the io and startup tasks each hold one.
        self.io.abort();
        let _ = (&mut self.io).await;
        if let Startup::Running(task) = self.startup {
            let _ = task.await;
        }
        drop(self.nvim);
        if tokio::time::timeout(EXIT_TIMEOUT, self.child.wait())
            .await
            .is_err()
        {
            // Nothing more to do if the kill fails: the process is gone or beyond reach.
            let _ = self.child.kill().await;
        }
    }
}

#[cfg(test)]
impl Server {
    /// Attaches a UI on gzy's own channel, as `nvim --remote-ui` would, so UIEnter fires. Its redraws are
    /// ignored. Never `:detach` it: that closes gzy's channel, and nvim with it.
    pub(crate) fn attach_test_ui(&mut self) -> rootcause::Result<()> {
        let Some(session) = &self.session else {
            bail!("nvim has stopped");
        };
        let mut options = nvim_rs::UiAttachOptions::new();
        options.set_linegrid_external(true);
        self.runtime
            .block_on(session.nvim.ui_attach(80, 24, &options))
            .map_err(|err| report!("{err}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::test_support::TempDir;

    fn started_server(dir: &Path) -> Server {
        let mut server = Server::start(dir, Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        server
    }

    /// nvim's cursor once it is in a file, within 5s.
    fn place_in_file(server: &mut Server) -> Cursor {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(cursor) = server.place().unwrap() {
                return cursor;
            }
            assert!(Instant::now() < deadline, "nvim never showed a file");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn lua_string(server: &mut Server, code: &str) -> String {
        match server.lua(code, Vec::new()).unwrap() {
            Value::String(text) => String::from_utf8_lossy(text.as_bytes()).into_owned(),
            other => panic!("expected a string, got {other}"),
        }
    }

    fn five_lines(dir: &TempDir) -> PathBuf {
        let path = dir.path().join("five.txt");
        std::fs::write(&path, "1\n2\n3\n4\n5\n").unwrap();
        path
    }

    #[test]
    fn preparing_an_attach_maps_leader_gg_to_detach() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());

        let attach = server.prepare_attach(None).unwrap();

        let rhs = lua_string(&mut server, "return vim.fn.maparg('<leader>gg', 'n')");
        assert_eq!((rhs.as_str(), attach.notices), ("<Cmd>detach<CR>", vec![]));
    }

    #[test]
    fn replacing_the_users_leader_gg_says_so_once() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server
            .lua("vim.keymap.set('n', '<leader>gg', '<Nop>')", Vec::new())
            .unwrap();

        let first = server.prepare_attach(None).unwrap().notices;
        let second = server.prepare_attach(None).unwrap().notices;

        let notice = "<leader>gg was mapped in your nvim config; gzy maps it to :detach";
        assert_eq!((first, second), (vec![notice.to_owned()], vec![]));
    }

    #[test]
    fn the_attaching_ui_opens_a_new_file_at_its_top() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());

        server.prepare_attach(Some(&path)).unwrap();
        server.attach_test_ui().unwrap();

        assert_eq!(place_in_file(&mut server).place, Place { path, line: 1 });
    }

    #[test]
    fn reopening_a_file_keeps_the_cursor_where_nvim_left_it() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        let leave = "vim.cmd.edit(vim.fn.fnameescape(...)) vim.api.nvim_win_set_cursor(0, {4, 0}) vim.cmd.enew()";
        server
            .lua(leave, vec![path.to_str().unwrap().into()])
            .unwrap();

        server.prepare_attach(Some(&path)).unwrap();
        server.attach_test_ui().unwrap();

        assert_eq!(place_in_file(&mut server).place.line, 4);
    }

    #[test]
    fn opening_the_current_modified_buffer_keeps_its_changes_and_cursor() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        let edit = "vim.cmd.edit(vim.fn.fnameescape(...)) vim.api.nvim_buf_set_lines(0, 0, 1, false, {'one'}) \
                    vim.api.nvim_win_set_cursor(0, {3, 0})";
        server
            .lua(edit, vec![path.to_str().unwrap().into()])
            .unwrap();

        server.prepare_attach(Some(&path)).unwrap();
        server.attach_test_ui().unwrap();

        let landed = place_in_file(&mut server).place.line;
        let state = lua_string(
            &mut server,
            "return vim.fn.getline(1) .. ' ' .. tostring(vim.bo.modified) .. ' ' .. vim.v.errmsg",
        );
        assert_eq!((landed, state.as_str()), (3, "one true "));
    }

    #[test]
    fn a_file_opened_on_attach_gets_its_filetype_when_plugins_load_on_read() {
        let dir = TempDir::new();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "return 1\n").unwrap();
        let mut server = started_server(dir.path());
        // As lazy.nvim loading plugins on BufReadPre does: a FileType event there marks the buffer as typed until the
        // outermost autocmd ends, so detection inside an enclosing UIEnter skips the file.
        let lazy_loader = "vim.api.nvim_create_autocmd('BufReadPre', { callback = function(args) \
                           vim.api.nvim_exec_autocmds('FileType', { buffer = args.buf }) end })";
        server.lua(lazy_loader, Vec::new()).unwrap();

        server.prepare_attach(Some(&path)).unwrap();
        server.attach_test_ui().unwrap();
        place_in_file(&mut server);

        assert_eq!(lua_string(&mut server, "return vim.bo.filetype"), "lua");
    }

    #[test]
    fn opening_a_file_on_attach_fires_gzy_edit_with_it_current() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        let record = "_G.gzy_edits = {} vim.api.nvim_create_autocmd('User', { pattern = 'GzyEdit', \
                      callback = function() table.insert(_G.gzy_edits, vim.api.nvim_buf_get_name(0)) end })";
        server.lua(record, Vec::new()).unwrap();

        server.prepare_attach(Some(&path)).unwrap();
        server.attach_test_ui().unwrap();
        place_in_file(&mut server);

        let edits = lua_string(&mut server, "return table.concat(_G.gzy_edits, ',')");
        assert_eq!(edits, path.to_str().unwrap());
    }

    #[test]
    fn a_file_opened_on_attach_is_listed() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());

        server.prepare_attach(Some(&five_lines(&dir))).unwrap();
        server.attach_test_ui().unwrap();
        place_in_file(&mut server);

        assert_eq!(
            lua_string(&mut server, "return tostring(vim.bo.buflisted)"),
            "true"
        );
    }

    #[test]
    fn an_edit_whose_ui_left_before_it_ran_is_dropped() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.prepare_attach(Some(&five_lines(&dir))).unwrap();

        // UIEnter with no UI left attached; vim.wait runs the scheduled edit.
        let enter =
            "vim.api.nvim_exec_autocmds('UIEnter', {}) vim.wait(100, function() return false end)";
        server.lua(enter, Vec::new()).unwrap();

        assert_eq!(server.place().unwrap(), None);
    }

    #[test]
    fn an_edit_superseded_before_it_ran_is_dropped() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.attach_test_ui().unwrap();
        server.prepare_attach(Some(&five_lines(&dir))).unwrap();

        let supersede = "vim.api.nvim_exec_autocmds('UIEnter', {}) require('gzy').prepare_attach(nil) \
                         vim.wait(100, function() return false end)";
        server.lua(supersede, Vec::new()).unwrap();

        assert_eq!(server.place().unwrap(), None);
    }

    /// Opens five.txt, inserts two unsaved lines above its first, then runs the Lua `then`.
    fn insert_unsaved_above(server: &mut Server, path: &Path, then: &str) {
        let insert = format!(
            "vim.cmd.edit(vim.fn.fnameescape(...)) \
             vim.api.nvim_buf_set_lines(0, 0, 0, false, {{'a', 'b'}}) {then}"
        );
        server
            .lua(&insert, vec![path.to_str().unwrap().into()])
            .unwrap();
    }

    #[test]
    fn place_in_an_unsaved_buffer_is_its_line_on_disk() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());

        insert_unsaved_above(&mut server, &path, "vim.api.nvim_win_set_cursor(0, {5, 0})");

        let cursor = Cursor {
            place: Place { path, line: 3 },
            buffer: Buffer::Unsaved,
        };
        assert_eq!(server.place().unwrap(), Some(cursor));
    }

    #[test]
    fn place_on_an_unsaved_inserted_line_is_the_line_after_it_on_disk() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());

        insert_unsaved_above(&mut server, &path, "vim.api.nvim_win_set_cursor(0, {2, 0})");

        assert_eq!(
            server.place().unwrap().map(|cursor| cursor.place.line),
            Some(1)
        );
    }

    #[test]
    fn place_on_an_unsaved_line_added_at_the_end_is_the_last_line_on_disk() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        let append = "vim.cmd.edit(vim.fn.fnameescape(...)) \
                      vim.api.nvim_buf_set_lines(0, 5, 5, false, {'six'}) \
                      vim.api.nvim_win_set_cursor(0, {6, 0})";

        server
            .lua(append, vec![path.to_str().unwrap().into()])
            .unwrap();

        assert_eq!(
            server.place().unwrap().map(|cursor| cursor.place.line),
            Some(5)
        );
    }

    #[test]
    fn place_in_an_unsaved_file_with_mixed_line_endings_matches_unchanged_lines() {
        let dir = TempDir::new();
        let path = dir.path().join("mixed.txt");
        std::fs::write(&path, "one\r\ntwo\r\nthree\n").unwrap();
        let mut server = started_server(dir.path());
        // nvim reads a file with some LF-only lines as unix, keeping the CRs in the buffer.
        let change = "vim.cmd.edit(vim.fn.fnameescape(...)) \
                      vim.api.nvim_buf_set_lines(0, 2, 3, false, {'THREE'}) \
                      vim.api.nvim_win_set_cursor(0, {2, 0}) \
                      return vim.bo.fileformat";

        let format = server
            .lua(change, vec![path.to_str().unwrap().into()])
            .unwrap();

        assert_eq!(
            (
                format.as_str(),
                server.place().unwrap().map(|cursor| cursor.place.line)
            ),
            (Some("unix"), Some(2))
        );
    }

    #[test]
    fn place_in_an_unsaved_file_with_a_bom_matches_unchanged_lines() {
        let dir = TempDir::new();
        let path = dir.path().join("bom.txt");
        std::fs::write(&path, "\u{feff}one\ntwo\n").unwrap();
        let mut server = started_server(dir.path());
        let change = "vim.cmd.edit(vim.fn.fnameescape(...)) \
                      vim.api.nvim_buf_set_lines(0, 1, 2, false, {'TWO'}) \
                      vim.api.nvim_win_set_cursor(0, {2, 0})";

        server
            .lua(change, vec![path.to_str().unwrap().into()])
            .unwrap();

        assert_eq!(
            server.place().unwrap().map(|cursor| cursor.place.line),
            Some(2)
        );
    }

    #[test]
    fn place_after_changing_only_the_fileformat_is_unshifted() {
        let dir = TempDir::new();
        let path = dir.path().join("dos.txt");
        std::fs::write(&path, "one\r\ntwo\r\nthree\r\n").unwrap();
        let mut server = started_server(dir.path());
        let change = "vim.cmd.edit(vim.fn.fnameescape(...)) vim.bo.fileformat = 'unix' \
                      vim.api.nvim_win_set_cursor(0, {3, 0})";

        server
            .lua(change, vec![path.to_str().unwrap().into()])
            .unwrap();

        assert_eq!(
            server.place().unwrap().map(|cursor| cursor.place.line),
            Some(3)
        );
    }

    #[test]
    fn place_is_none_outside_a_file() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());

        assert_eq!(server.place().unwrap(), None);
    }

    #[test]
    fn a_killed_server_is_restarted_once() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        let pid = server.pid().unwrap().to_string();
        std::process::Command::new("kill")
            .args(["-KILL", &pid])
            .status()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.alive() {
            assert!(Instant::now() < deadline, "nvim survived SIGKILL");
            std::thread::sleep(Duration::from_millis(20));
        }

        let first = server.revive().unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        let second = server.revive().unwrap();

        let answer = server.lua("return 1 + 1", Vec::new()).unwrap();
        assert_eq!(
            (first, second, answer),
            (Revival::Restarted, Revival::Alive, Value::from(2))
        );
    }

    #[test]
    fn nvim_versions_from_0_11_are_supported() {
        let supported = [
            &b"NVIM v0.11.0\nBuild type: Release\n"[..],
            b"NVIM v0.12.4\nBuild type: Release\nLuaJIT 2.1\n",
            b"NVIM v0.12.0-dev-1234+gabcdef0\n",
            b"NVIM v1.0.0\n",
        ];

        let checked = supported.map(Server::check_version);

        assert!(checked.iter().all(Result::is_ok), "{checked:?}");
    }

    #[test]
    fn nvim_before_0_11_is_refused_by_name() {
        let report = Server::check_version(b"NVIM v0.10.4\nBuild type: Release\n").unwrap_err();

        assert_eq!(
            report.format_current_context().to_string(),
            "gzy needs nvim 0.11 or newer, found 0.10"
        );
    }
}
