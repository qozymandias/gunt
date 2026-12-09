//! The nvim server: one `nvim --embed --headless` per gunt process, driven over msgpack-RPC on its stdio.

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
    runtime::{Handle, Runtime},
    sync::{Notify, watch},
    task::JoinHandle,
};
use tracing::Instrument;

use crate::version::Version;

mod highlight;
mod lsp;

pub use highlight::{Code, Enclosing, Highlight, Parsed, Rgb, Span, Style, Theme};
use lsp::Table;
pub use lsp::{ClientState, LspClient, Task};

const MINIMUM: Version = Version(0, 11);
/// How long any request may take. nvim answers nothing while it waits on a prompt, such as a swap file warning.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long nvim gets to exit once its stdin closes, before it is killed.
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const GUNT_LUA: &str = include_str!("gunt.lua");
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

/// A file for nvim to open as the UI attaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    /// Absolute.
    pub path: PathBuf,
    /// 1-based line for the cursor, clamped to the buffer; `None` keeps the cursor nvim remembers for the file.
    pub line: Option<u32>,
}

/// What a UI needs to attach, and what gunt should tell the user about getting there.
pub struct Attach {
    /// `v:servername`, which `nvim --remote-ui --server` connects to.
    pub server_name: OsString,
    pub notices: Vec<String>,
}

/// nvim being got ready for a UI. Dropping it stops waiting; whatever was already sent still runs in nvim.
#[must_use = "dropping it abandons getting nvim ready"]
pub struct Preparing(JoinHandle<rootcause::Result<Prepared>>);

impl Drop for Preparing {
    /// Aborted, so the task's handle on nvim's stdin goes with it and cannot hold up stopping nvim.
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// nvim being asked for its unsaved buffers. Dropping it stops waiting.
#[must_use = "dropping it abandons the question"]
pub struct Asking(JoinHandle<rootcause::Result<Vec<PathBuf>>>);

impl Drop for Asking {
    /// Aborted, so the task's handle on nvim's stdin goes with it and cannot hold up stopping nvim.
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Prepared {
    attach: Attach,
    /// Whether this ran the set-up.
    set_up: bool,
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
    /// `Clean` when `GUNT_TEST_NVIM_CLEAN` is set, for tests that run the gunt binary; otherwise `User`.
    pub fn from_env() -> Self {
        if std::env::var_os("GUNT_TEST_NVIM_CLEAN").is_some() {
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

/// gunt's nvim, started in the background so gunt draws at once, and stopped when gunt quits or this is dropped.
/// The child also exits when its stdin closes, which covers gunt dying to a signal.
pub struct Server {
    runtime: Runtime,
    root: PathBuf,
    config: Config,
    /// `None` once stopped.
    session: Option<Session>,
}

/// Sends requests to one nvim from any thread outside the server's runtime. Once that nvim stops, or gunt's runtime
/// shuts down, every request fails.
#[derive(Clone)]
pub struct Client {
    nvim: Nvim,
    runtime: Handle,
}

impl Client {
    /// Runs Lua in nvim, where `args` are `...`.
    #[tracing::instrument(name = "nvim_lua", skip_all, fields(code = %code))]
    pub(crate) fn lua(&self, code: &str, args: Vec<Value>) -> rootcause::Result<Value> {
        let (reply, answer) = std::sync::mpsc::channel();
        let nvim = self.nvim.clone();
        let code = code.to_owned();
        // Spawned rather than run with `Handle::block_on`, whose timer panics once the runtime has shut down; a
        // task spawned then is dropped, with `reply`.
        self.runtime.spawn(async move {
            let call = tokio::time::timeout(REQUEST_TIMEOUT, nvim.exec_lua(&code, args)).await;
            // Note: the send fails only once the caller has stopped waiting.
            let _ = reply.send(call);
        });
        match answer.recv() {
            Err(_) => bail!("nvim has stopped"),
            Ok(Err(_)) => bail!("nvim did not answer within {}s", REQUEST_TIMEOUT.as_secs()),
            Ok(Ok(Err(err))) => bail!("nvim: {err}"),
            Ok(Ok(Ok(value))) => Ok(value),
        }
    }
}

struct Session {
    nvim: Nvim,
    child: Child,
    io: JoinHandle<Result<(), Box<LoopError>>>,
    startup: Startup,
    /// Whether the return keymap and quit override are installed.
    set_up: bool,
    /// Whether `warm` has been asked of this nvim.
    warmed: bool,
    /// Whether a failed startup has been handed out by `unreported_startup_failure`.
    failure_reported: bool,
    lsp: watch::Receiver<LspReport>,
}

/// Loading gunt's Lua helpers and waiting for nvim's VimEnter.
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

/// The LSP clients nvim last reported, or why its report could not be read.
type LspReport = Result<Vec<LspClient>, String>;

/// Receives nvim's notifications.
#[derive(Clone)]
struct Events {
    entered: Arc<Notify>,
    lsp: watch::Sender<LspReport>,
    /// The dispatcher that started nvim, as notifications are handled on a runtime thread, which a scoped one
    /// does not reach.
    trace: tracing::Dispatch,
}

impl Events {
    /// Records `gunt_stall`'s delay and autocmd events as an `nvim_stall` trace event.
    fn trace_stall(&self, args: &[Value]) {
        let ms = args.first().and_then(Value::as_u64);
        let events = args
            .get(1)
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |events| {
                events
                    .iter()
                    .map(|event| match event {
                        Value::String(text) => {
                            String::from_utf8_lossy(text.as_bytes()).into_owned()
                        }
                        other => other.to_string(),
                    })
                    .collect()
            });
        tracing::dispatcher::with_default(&self.trace, || {
            tracing::info!(name: "nvim_stall", ms, events = events.join(", "));
        });
    }
}

impl Handler for Events {
    type Writer = Compat<ChildStdin>;

    async fn handle_notify(&self, name: String, args: Vec<Value>, _nvim: Nvim) {
        match name.as_str() {
            // Stores a permit when nobody waits yet, so a notification that arrives first is not lost.
            "gunt_entered" => self.entered.notify_one(),
            "gunt_lsp" => {
                let report = LspClient::list(&args)
                    .map_err(|report| report.format_current_context().to_string());
                self.lsp.send_modify(|lsp| *lsp = report);
            }
            "gunt_stall" => self.trace_stall(&args),
            _ => {}
        }
    }
}

impl Server {
    /// Spawns nvim in `root` and returns without waiting for its startup, which `wait_started` waits for.
    #[tracing::instrument(skip_all)]
    pub fn start(root: &Path, config: Config) -> rootcause::Result<Self> {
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
    #[tracing::instrument(skip_all)]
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

    /// Stops SIGINT ending gunt for the rest of its life. The terminal sends one for Ctrl-c outside raw mode, as in
    /// the moments either side of handing it to nvim. A child started later gets the default back, since a caught
    /// signal is reset to it in the child (POSIX `execve` and `posix_spawn`).
    pub fn catch_interrupts(&self) -> rootcause::Result<()> {
        let _runtime = self.runtime.enter();
        // Note: tokio keeps its handler installed after the listener is dropped (tokio `signal::ctrl_c`, Caveats),
        // which is all that is wanted: SIGINT has nothing to do in gunt.
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .map(drop)
            .context("catching SIGINT")?;
        Ok(())
    }

    /// Waits up to `limit` for nvim to finish starting.
    #[tracing::instrument(skip_all)]
    pub fn wait_started(&mut self, limit: Duration) -> rootcause::Result<()> {
        self.poll_started(limit).unwrap_or_else(|| {
            Err(report!(
                "nvim did not finish starting within {}s",
                limit.as_secs()
            ))
        })
    }

    /// How nvim's startup ended, once it has within `limit`; a zero `limit` only checks.
    pub fn poll_started(&mut self, limit: Duration) -> Option<rootcause::Result<()>> {
        let Some(session) = &mut self.session else {
            return Some(Err(report!("nvim has stopped")));
        };
        Some(match session.startup.wait(&self.runtime, limit)? {
            Err(message) => Err(report!("nvim failed to start: {message}")),
            Ok(()) => Ok(()),
        })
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
        let mut asking = self.ask_modified_buffers();
        self.poll_modified_buffers(&mut asking, REQUEST_TIMEOUT)
            .unwrap_or_else(|| {
                Err(report!(
                    "nvim did not answer within {}s",
                    REQUEST_TIMEOUT.as_secs()
                ))
            })
    }

    /// Starts asking for `modified_buffers`. Unlike other requests it has no deadline, as nvim answers only once
    /// its main loop is free; `poll_modified_buffers` waits on it.
    pub fn ask_modified_buffers(&mut self) -> Asking {
        // Nothing can be edited before a UI is readied to attach, and an nvim that has exited holds nothing.
        let set_up = self.session.as_ref().is_some_and(|session| session.set_up);
        let nvim = (set_up && self.alive())
            .then(|| self.session.as_ref().map(|session| session.nvim.clone()))
            .flatten();
        let ask = async move {
            let Some(nvim) = nvim else {
                return Ok(Vec::new());
            };
            match nvim
                .exec_lua("return require('gunt').modified_buffers()", Vec::new())
                .await
            {
                Err(err) => bail!("nvim: {err}"),
                Ok(names) => Self::paths(names),
            }
        };
        Asking(
            self.runtime
                .spawn(ask.instrument(tracing::info_span!("modified_buffers"))),
        )
    }

    /// The buffers `asking` gets, once nvim has answered within `limit`; a zero `limit` only checks. Once this has
    /// returned `Some`, `asking` is spent.
    pub fn poll_modified_buffers(
        &mut self,
        asking: &mut Asking,
        limit: Duration,
    ) -> Option<rootcause::Result<Vec<PathBuf>>> {
        let joined = self
            .runtime
            .block_on(async { tokio::time::timeout(limit, &mut asking.0).await })
            .ok()?;
        Some(joined.unwrap_or_else(|err| Err(report!("asking nvim for unsaved buffers: {err}"))))
    }

    /// Starts getting a started nvim ready for a UI: on the first call, maps `<leader>gg` to `:detach` and installs
    /// the quit override; then arranges for the attaching UI to open `edit`'s file, as `:edit` would. Unlike other
    /// requests it has no deadline, as nvim answers only once its main loop is free; `poll_attach` waits on it.
    pub fn prepare_attach(&mut self, edit: Option<&Edit>) -> rootcause::Result<Preparing> {
        let Some(session) = &self.session else {
            bail!("nvim has stopped");
        };
        let nvim = session.nvim.clone();
        let set_up = !session.set_up;
        // Omitted rather than sent as Nil, which reaches Lua as the truthy vim.NIL.
        let args = edit.map_or_else(Vec::new, |edit| {
            [Value::Binary(edit.path.as_os_str().as_bytes().to_vec())]
                .into_iter()
                .chain(edit.line.map(Value::from))
                .collect()
        });
        let prepare = async move {
            let mut notices = Vec::new();
            if set_up {
                let code = "return require('gunt').set_up(...)";
                match nvim.exec_lua(code, vec![QUIT_LUA.into()]).await {
                    Err(err) => bail!("nvim: {err}"),
                    Ok(Value::Boolean(false)) => {}
                    Ok(Value::Boolean(true)) => notices.push(
                        "<leader>gg was mapped in your nvim config; gunt maps it to :detach"
                            .to_owned(),
                    ),
                    Ok(other) => bail!("nvim answered set-up with {other}"),
                }
            }
            let code = "return require('gunt').prepare_attach(...)";
            let name = match nvim.exec_lua(code, args).await {
                Err(err) => bail!("nvim: {err}"),
                Ok(Value::String(name)) if !name.as_bytes().is_empty() => name,
                Ok(other) => bail!(
                    "nvim has no server address for a UI to attach to (v:servername is {other})"
                ),
            };
            Ok(Prepared {
                attach: Attach {
                    server_name: OsStr::from_bytes(name.as_bytes()).to_owned(),
                    notices,
                },
                set_up,
            })
        };
        let task = self
            .runtime
            .spawn(prepare.instrument(tracing::info_span!("prepare_attach")));
        Ok(Preparing(task))
    }

    /// The attach `preparing` gets, once nvim has answered within `limit`; a zero `limit` only checks. Once this
    /// has returned `Some`, `preparing` is spent.
    pub fn poll_attach(
        &mut self,
        preparing: &mut Preparing,
        limit: Duration,
    ) -> Option<rootcause::Result<Attach>> {
        let joined = self
            .runtime
            .block_on(async { tokio::time::timeout(limit, &mut preparing.0).await })
            .ok()?;
        let prepared = match joined {
            Err(err) => return Some(Err(report!("getting nvim ready for a UI: {err}"))),
            Ok(prepared) => prepared,
        };
        Some(prepared.map(|prepared| {
            if prepared.set_up
                && let Some(session) = &mut self.session
            {
                session.set_up = true;
            }
            prepared.attach
        }))
    }

    /// Where nvim's cursor is, when it is in a file. In a buffer with unsaved changes, the line is mapped to
    /// the file on disk.
    #[tracing::instrument(skip_all)]
    pub fn place(&mut self) -> rootcause::Result<Option<Cursor>> {
        match self.lua("return require('gunt').place()", Vec::new())? {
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
        match self.lua("return require('gunt').write_all()", Vec::new())? {
            Value::Nil => Ok(()),
            Value::String(message) => bail!("{}", String::from_utf8_lossy(message.as_bytes())),
            other => bail!("nvim answered :wall with {other}"),
        }
    }

    /// Stops nvim, discarding unsaved changes. A server that has not finished starting is closed instead, as
    /// it cannot hold any.
    #[tracing::instrument(skip_all)]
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

    /// Whether this nvim has started and has not yet been asked to `warm`.
    pub fn wants_warming(&mut self) -> bool {
        self.started() && self.session.as_ref().is_some_and(|session| !session.warmed)
    }

    /// Why this nvim failed to start, on the first call after it has; `None` on every other.
    pub fn unreported_startup_failure(&mut self) -> Option<String> {
        let session = self
            .session
            .as_mut()
            .filter(|session| !session.failure_reported)?;
        let Some(Err(message)) = session.startup.wait(&self.runtime, Duration::ZERO) else {
            return None;
        };
        let failure = format!("nvim failed to start: {message}");
        session.failure_reported = true;
        Some(failure)
    }

    /// Asks nvim to load, unlisted and unshown, the first file of each filetype among `paths` that loads cleanly,
    /// so their LSP clients start before any `e`. nvim loads them after answering. Asked once per nvim, even when
    /// the request fails, so a failure is not retried on every frame.
    #[tracing::instrument(skip_all, fields(paths = paths.len()))]
    pub fn warm(&mut self, paths: &[PathBuf]) -> rootcause::Result<()> {
        if let Some(session) = &mut self.session {
            session.warmed = true;
        }
        let paths = paths
            .iter()
            .map(|path| Value::Binary(path.as_os_str().as_bytes().to_vec()))
            .collect();
        self.lua("require('gunt').warm(...)", vec![Value::Array(paths)])?;
        Ok(())
    }

    /// The LSP clients, when they changed since the last call; why not, when nvim's report could not be read.
    pub fn lsp_update(&mut self) -> Option<LspReport> {
        // `Ref::has_changed`, not `Receiver::has_changed`: the latter errs once nvim's channel closes, even with a
        // report still unseen, such as the empty one a revived server starts with.
        let lsp = self.session.as_mut()?.lsp.borrow_and_update();
        lsp.has_changed().then(|| lsp.clone())
    }

    /// Runs Lua in nvim, where `args` are `...`.
    pub(crate) fn lua(&mut self, code: &str, args: Vec<Value>) -> rootcause::Result<Value> {
        self.client()?.lua(code, args)
    }

    /// A handle for requests to this nvim from another thread.
    pub fn client(&self) -> rootcause::Result<Client> {
        let Some(session) = &self.session else {
            bail!("nvim has stopped");
        };
        Ok(Client {
            nvim: session.nvim.clone(),
            runtime: self.runtime.handle().clone(),
        })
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
}

impl Version {
    /// nvim's version from its `nvim_get_api_info` answer, `[channel, {version = {major, minor, ...}, ...}]`.
    fn from_api_info(info: &[Value]) -> rootcause::Result<Self> {
        let metadata = Table::read(
            info.get(1)
                .ok_or_else(|| report!("nvim's API info has no metadata"))?,
        )?;
        let version = Table::read(
            metadata
                .get("version")
                .ok_or_else(|| report!("nvim's API info has no version"))?,
        )?;
        let part = |name| {
            version
                .integer::<u32>(name)?
                .ok_or_else(|| report!("nvim's version has no {name}"))
        };
        Ok(Self(part("major")?, part("minor")?))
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
    /// Spawns `nvim --embed --headless` in `root`, then loads gunt's helpers and waits for VimEnter in the
    /// background.
    #[tracing::instrument(name = "nvim_spawn", skip_all)]
    fn spawn(runtime: &Runtime, root: &Path, config: Config) -> rootcause::Result<Self> {
        let mut command = tokio::process::Command::new("nvim");
        command
            .args(config.args())
            // Set before the user's config loads, which can then leave `<leader>gg` to gunt. A variable rather than
            // the environment, which would reach a nested nvim started from a :terminal.
            .args(["--cmd", "let g:gunt = 1"])
            .args(["--embed", "--headless"])
            .current_dir(root)
            // Startup errors would otherwise land on gunt's screen.
            .stderr(Stdio::null());
        let entered = Arc::new(Notify::new());
        let (lsp_sender, mut lsp) = watch::channel(Ok(Vec::new()));
        // Clears the old server's clients on a restart at once, not only when the new one sends its list (which a
        // failed startup never does).
        lsp.mark_changed();
        let events = Events {
            entered: entered.clone(),
            lsp: lsp_sender,
            trace: tracing::dispatcher::get_default(tracing::Dispatch::clone),
        };
        // Only a trace shows a stall, so nvim is spared the checks otherwise. Not `tracing::enabled!`, whose cached
        // callsite interest can miss a dispatcher scoped to this thread while other threads use none.
        let watch = if events.trace.is::<tracing::subscriber::NoSubscriber>() {
            "local chan = ...; require('gunt').watch_lsp(chan); require('gunt').notify_entered(chan)"
        } else {
            "local chan = ...; require('gunt').watch_lsp(chan); require('gunt').watch_stalls(chan); \
             require('gunt').notify_entered(chan)"
        };
        let (nvim, io, child) = match runtime.block_on(new_child_cmd(&mut command, events)) {
            Err(err) if err.kind() == ErrorKind::NotFound => bail!(
                "gunt needs nvim {}.{} or newer, and found none on PATH",
                MINIMUM.0,
                MINIMUM.1
            ),
            spawned => spawned.context("spawning nvim")?,
        };
        let startup = runtime.spawn({
            let nvim = nvim.clone();
            async move {
                let info = nvim.get_api_info().await.map_err(|err| report!("{err}"))?;
                Version::from_api_info(&info)?.require("nvim", MINIMUM)?;
                let load = "package.loaded.gunt = assert(loadstring(..., '=gunt.lua'))()";
                nvim.exec_lua(load, vec![GUNT_LUA.into()])
                    .await
                    .map_err(|err| report!("loading gunt.lua: {err}"))?;
                let channel = info.into_iter().next().unwrap_or(Value::Nil);
                nvim.exec_lua(watch, vec![channel])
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
            warmed: false,
            failure_reported: false,
            lsp,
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
    /// Attaches a UI on gunt's own channel, as `nvim --remote-ui` would, so UIEnter fires. Its redraws are
    /// ignored. Never `:detach` it: that closes gunt's channel, and nvim with it.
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

    /// Starts an in-process LSP client named `fake` on a new file in `dir`, faking its server as nvim's own tests
    /// do (`test/functional/plugin/lsp/testutil.lua`). Its dispatchers are `_G.fake_lsp`, for sending `$/progress`.
    pub(crate) fn start_fake_lsp(&mut self, dir: &Path) -> rootcause::Result<()> {
        let path = dir.join("fake_lsp.txt");
        std::fs::write(&path, "a\n")?;
        let start = r"
            local path = ...
            vim.cmd.edit(path)
            vim.lsp.start({ name = 'fake', root_dir = vim.fs.dirname(path), cmd = _G.fake_lsp_cmd })
        ";
        self.lua(FAKE_LSP_CMD, Vec::new())?;
        self.lua(
            start,
            vec![Value::Binary(path.as_os_str().as_bytes().to_vec())],
        )?;
        Ok(())
    }

    /// Enables the `fake` LSP client, rooted at `dir`, for buffers of `filetype`, as a user's
    /// `vim.lsp.enable()` would.
    pub(crate) fn enable_fake_lsp(&mut self, filetype: &str, dir: &Path) -> rootcause::Result<()> {
        let enable = r"
            local filetype, dir = ...
            vim.lsp.config('fake', { cmd = _G.fake_lsp_cmd, filetypes = { filetype }, root_dir = dir })
            vim.lsp.enable('fake')
        ";
        self.lua(FAKE_LSP_CMD, Vec::new())?;
        self.lua(
            enable,
            vec![
                filetype.into(),
                Value::Binary(dir.as_os_str().as_bytes().to_vec()),
            ],
        )?;
        Ok(())
    }
}

/// Defines `_G.fake_lsp_cmd`, an LSP client `cmd` that answers in process.
#[cfg(test)]
const FAKE_LSP_CMD: &str = r"
    _G.fake_lsp_cmd = function(dispatchers)
      _G.fake_lsp = dispatchers
      local closing, requests = false, 0
      return {
        request = function(method, _, callback)
          requests = requests + 1
          if method == 'initialize' then
            callback(nil, { capabilities = {} })
          elseif method == 'shutdown' then
            callback(nil, nil)
          end
          return true, requests
        end,
        notify = function(method)
          if method == 'exit' then
            closing = true
            dispatchers.on_exit(0, 15)
          end
          return true
        end,
        is_closing = function()
          return closing
        end,
        terminate = function()
          closing = true
        end,
      }
    end
";

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::{test_support::TempDir, trace::Trace};
    use tracing_subscriber::layer::SubscriberExt;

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

    /// Gets nvim ready for a UI, as a switch does.
    fn prepare(server: &mut Server, edit: Option<&Edit>) -> rootcause::Result<Attach> {
        let mut preparing = server.prepare_attach(edit)?;
        server
            .poll_attach(&mut preparing, Duration::from_secs(30))
            .unwrap_or_else(|| Err(report!("nvim did not answer within 30s")))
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

    fn file(path: &Path) -> Edit {
        Edit {
            path: path.to_owned(),
            line: None,
        }
    }

    /// Sends `$/progress` for `token` from the fake LSP server, where `value` is a Lua table constructor.
    fn send_progress(server: &mut Server, token: &str, value: &str) {
        let send = format!(
            "_G.fake_lsp.notification('$/progress', {{ token = '{token}', value = {value} }})"
        );
        server.lua(&send, Vec::new()).unwrap();
    }

    /// Waits up to 5s for `lsp_update` to report `expected`.
    fn wait_for_lsp(server: &mut Server, expected: &[LspClient]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last = None;
        while last
            .as_ref()
            .is_none_or(|clients: &Result<Vec<_>, _>| clients.as_deref() != Ok(expected))
        {
            assert!(
                Instant::now() < deadline,
                "LSP clients never became {expected:?}, last {last:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
            last = server.lsp_update().or(last);
        }
    }

    fn fake(state: ClientState) -> LspClient {
        LspClient {
            name: "fake".to_owned(),
            state,
        }
    }

    fn working(
        title: &str,
        message: Option<&str>,
        percentage: Option<u32>,
        others: usize,
    ) -> LspClient {
        fake(ClientState::Working(Task {
            title: title.to_owned(),
            message: message.map(str::to_owned),
            percentage,
            others,
        }))
    }

    #[test]
    fn lsp_progress_is_reported_from_begin_through_its_reports_to_ready() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);

        send_progress(
            &mut server,
            "t",
            "{ kind = 'begin', title = 'Indexing', percentage = 0 }",
        );
        wait_for_lsp(&mut server, &[working("Indexing", None, Some(0), 0)]);
        // Servers do send fractions, though the LSP specification says the percentage is an integer.
        send_progress(
            &mut server,
            "t",
            "{ kind = 'report', message = '1/2', percentage = 49.6 }",
        );
        wait_for_lsp(
            &mut server,
            &[working("Indexing", Some("1/2"), Some(49), 0)],
        );
        send_progress(&mut server, "t", "{ kind = 'report', percentage = 75 }");
        wait_for_lsp(
            &mut server,
            &[working("Indexing", Some("1/2"), Some(75), 0)],
        );
        send_progress(&mut server, "t", "{ kind = 'end' }");
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
    }

    #[test]
    fn a_client_with_several_tasks_shows_the_last_begun_and_counts_the_rest() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();

        send_progress(&mut server, "a", "{ kind = 'begin', title = 'Indexing' }");
        send_progress(&mut server, "b", "{ kind = 'begin', title = 'Fetching' }");
        send_progress(&mut server, "a", "{ kind = 'report', message = 'core' }");
        wait_for_lsp(&mut server, &[working("Fetching", None, None, 1)]);
        send_progress(&mut server, "b", "{ kind = 'end' }");
        wait_for_lsp(&mut server, &[working("Indexing", Some("core"), None, 0)]);
    }

    #[test]
    fn a_stopped_lsp_client_is_no_longer_listed() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);

        server
            .lua(
                "vim.lsp.get_clients({ name = 'fake' })[1]:stop()",
                Vec::new(),
            )
            .unwrap();

        wait_for_lsp(&mut server, &[]);
    }

    #[test]
    fn a_client_stopped_after_its_last_buffer_detached_is_no_longer_listed() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
        let detach = "local client = vim.lsp.get_clients({ name = 'fake' })[1]
            vim.lsp.buf_detach_client(0, client.id)";
        server.lua(detach, Vec::new()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);

        server
            .lua(
                "vim.lsp.get_clients({ name = 'fake' })[1]:stop()",
                Vec::new(),
            )
            .unwrap();

        wait_for_lsp(&mut server, &[]);
    }

    #[test]
    fn a_client_that_never_attached_is_no_longer_listed_once_stopped() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
        let start = "local config = vim.lsp.get_clients({ name = 'fake' })[1].config
            vim.lsp.start(vim.tbl_extend('force', config, { name = 'unattached' }), { attach = false })";
        server.lua(start, Vec::new()).unwrap();
        // Progress from the new client, whose dispatchers replaced the first one's, is what lists it.
        send_progress(&mut server, "t", "{ kind = 'begin', title = 'Indexing' }");
        send_progress(&mut server, "t", "{ kind = 'end' }");
        let unattached = LspClient {
            name: "unattached".to_owned(),
            state: ClientState::Ready,
        };
        wait_for_lsp(&mut server, &[fake(ClientState::Ready), unattached]);

        server
            .lua(
                "vim.lsp.get_clients({ name = 'unattached' })[1]:stop()",
                Vec::new(),
            )
            .unwrap();

        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
    }

    #[test]
    fn hooking_a_client_exit_leaves_the_users_on_exit_list_as_it_was() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
        let start = "local config = vim.lsp.get_clients({ name = 'fake' })[1].config
            _G.user_on_exit = { function() end }
            local mine = vim.tbl_extend('force', config, { name = 'mine', on_exit = _G.user_on_exit })
            vim.lsp.start(mine)";
        server.lua(start, Vec::new()).unwrap();
        let mine = LspClient {
            name: "mine".to_owned(),
            state: ClientState::Ready,
        };
        wait_for_lsp(&mut server, &[fake(ClientState::Ready), mine]);

        let count = server.lua("return #_G.user_on_exit", Vec::new()).unwrap();

        assert_eq!(count.as_u64(), Some(1));
    }

    /// Waits up to 5s for Lua `code`, given `path`, to return true.
    fn wait_for_lua(server: &mut Server, code: &str, path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let arg = || vec![Value::Binary(path.as_os_str().as_bytes().to_vec())];
        while server.lua(code, arg()).unwrap() != Value::Boolean(true) {
            assert!(Instant::now() < deadline, "never true for {path:?}: {code}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// How nvim holds each of `paths`: `none`, `unloaded`, `loaded` (and unlisted) or `listed`.
    fn buffer_states(server: &mut Server, paths: &[&Path]) -> Vec<String> {
        let state = "local path = ...
            if vim.fn.bufexists(path) == 0 then return 'none' end
            if vim.fn.bufloaded(path) == 0 then return 'unloaded' end
            return vim.fn.buflisted(path) == 1 and 'listed' or 'loaded'";
        paths
            .iter()
            .map(|path| {
                let arg = Value::Binary(path.as_os_str().as_bytes().to_vec());
                match server.lua(state, vec![arg]).unwrap() {
                    Value::String(text) => String::from_utf8_lossy(text.as_bytes()).into_owned(),
                    other => panic!("expected a string, got {other}"),
                }
            })
            .collect()
    }

    const LOADED: &str = "return vim.fn.bufloaded(...) == 1";

    #[test]
    fn warming_loads_the_first_readable_file_of_each_filetype_and_starts_its_lsp() {
        let dir = TempDir::new();
        let [first, second, other] = ["a.txt", "b.txt", "c.md"].map(|name| {
            let path = dir.path().join(name);
            std::fs::write(&path, "a\n").unwrap();
            path
        });
        let gone = dir.path().join("gone.txt");
        let mut server = started_server(dir.path());
        server.enable_fake_lsp("text", dir.path()).unwrap();

        let paths = [gone.clone(), first.clone(), second.clone(), other.clone()];
        server.warm(&paths).unwrap();

        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
        wait_for_lua(&mut server, LOADED, &other);
        let states = buffer_states(&mut server, &[&gone, &first, &second, &other]);
        assert_eq!(states, ["none", "loaded", "none", "loaded"]);
    }

    #[test]
    fn warming_detects_a_script_by_its_shebang() {
        let dir = TempDir::new();
        let script = dir.path().join("build");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        let mut server = started_server(dir.path());
        server.enable_fake_lsp("sh", dir.path()).unwrap();

        server.warm(std::slice::from_ref(&script)).unwrap();

        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
    }

    /// Another nvim editing a file, holding its swap file in `swaps` until dropped.
    struct OtherNvim {
        child: std::process::Child,
        swaps: PathBuf,
    }

    impl OtherNvim {
        fn editing(dir: &TempDir, path: &Path) -> Self {
            let swaps = dir.path().join("swaps");
            std::fs::create_dir(&swaps).unwrap();
            let child = std::process::Command::new("nvim")
                .args(["--clean", "--headless", "--cmd"])
                .arg(format!("set directory={}//", swaps.display()))
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let other = Self { child, swaps };
            let deadline = Instant::now() + Duration::from_secs(5);
            while std::fs::read_dir(&other.swaps).unwrap().next().is_none() {
                assert!(
                    Instant::now() < deadline,
                    "the other nvim made no swap file"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            other
        }

        /// Turns swap files on in `server`, as without `-n`, beside this nvim's.
        fn share_swaps(&self, server: &mut Server) {
            let swap = "vim.o.directory = ... vim.o.updatecount = 200";
            let directory = format!("{}//", self.swaps.display());
            server.lua(swap, vec![directory.into()]).unwrap();
        }

        /// How many swap files there are for files named `name`.
        fn swap_files(&self, name: &str) -> usize {
            std::fs::read_dir(&self.swaps)
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(name)
                })
                .count()
        }
    }

    impl Drop for OtherNvim {
        fn drop(&mut self) {
            // Best effort: a test that failed must not leave nvim running.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn warming_leaves_a_file_another_nvim_is_editing_for_e_to_ask_about() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let after = dir.path().join("after.md");
        std::fs::write(&after, "a\n").unwrap();
        let other = OtherNvim::editing(&dir, &path);
        let mut server = started_server(dir.path());
        other.share_swaps(&mut server);

        server.warm(&[path.clone(), after.clone()]).unwrap();

        // The files are taken in order, so `after` loading means `path` was dealt with.
        wait_for_lua(&mut server, LOADED, &after);
        assert_eq!(
            (
                buffer_states(&mut server, &[&path]),
                other.swap_files("five.txt")
            ),
            (vec!["unloaded".to_owned()], 1)
        );
    }

    #[test]
    fn warming_leaves_a_file_another_nvim_is_editing_unloaded_when_its_hooks_fail_too() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let after = dir.path().join("after.md");
        std::fs::write(&after, "a\n").unwrap();
        let other = OtherNvim::editing(&dir, &path);
        let mut server = started_server(dir.path());
        other.share_swaps(&mut server);
        // The hook changes the buffer before failing, so a plain :bunload would refuse with E89. On BufWinEnter, as
        // nvim resets 'modified' after BufReadPost.
        let fail = "vim.notify = function() end
            vim.api.nvim_create_autocmd('BufWinEnter', { pattern = '*.txt', callback = function(args)
                vim.api.nvim_buf_set_lines(args.buf, 0, 1, false, { 'changed' })
                error('no reading') end })";
        server.lua(fail, Vec::new()).unwrap();

        server.warm(&[path.clone(), after.clone()]).unwrap();

        wait_for_lua(&mut server, LOADED, &after);
        assert_eq!(buffer_states(&mut server, &[&path]), ["unloaded"]);
    }

    #[test]
    fn a_warmed_file_opens_where_a_buf_read_post_autocmd_put_the_cursor() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        // As configs restoring the last position from the '" mark do, here from a plugin loaded on BufReadPre, so
        // the BufReadPost autocmd is defined only once the read has begun.
        let restore =
            "vim.api.nvim_create_autocmd('BufReadPre', { once = true, callback = function()
            vim.api.nvim_create_autocmd('BufReadPost', {
                callback = function() vim.api.nvim_win_set_cursor(0, { 3, 0 }) end })
            end })";
        server.lua(restore, Vec::new()).unwrap();
        server.warm(std::slice::from_ref(&path)).unwrap();
        wait_for_lua(&mut server, LOADED, &path);

        prepare(&mut server, Some(&file(&path))).unwrap();
        server.attach_test_ui().unwrap();

        assert_eq!(place_in_file(&mut server).place, Place { path, line: 3 });
    }

    #[test]
    fn a_warming_error_waits_for_the_next_ui_and_warming_moves_on() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let after = dir.path().join("after.md");
        std::fs::write(&after, "a\n").unwrap();
        let mut server = started_server(dir.path());
        // Recorded as a notifier plugin would, rather than as a message the test UI could not dismiss.
        let fail = "_G.notified = {}
            vim.notify = function(message) table.insert(_G.notified, message) end
            vim.api.nvim_create_autocmd('BufReadPost', { pattern = '*.txt', callback = function()
                error('no reading') end })";
        server.lua(fail, Vec::new()).unwrap();
        let notified = "local path = ...
            return vim.iter(_G.notified):any(function(m) return m:find('gunt: warming ' .. path, 1, true) end)";

        server.warm(&[path.clone(), after.clone()]).unwrap();
        wait_for_lua(&mut server, LOADED, &after);
        let before_ui = server.lua(
            notified,
            vec![Value::Binary(path.as_os_str().as_bytes().to_vec())],
        );
        prepare(&mut server, None).unwrap();
        server.attach_test_ui().unwrap();

        assert_eq!(before_ui.unwrap(), Value::Boolean(false));
        wait_for_lua(&mut server, notified, &path);
    }

    #[test]
    fn a_restarted_server_has_no_lsp_clients() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
        kill_nvim(&mut server);

        server.revive().unwrap();

        assert_eq!(server.lsp_update(), Some(Ok(Vec::new())));
    }

    #[test]
    fn a_restarted_server_that_dies_unread_still_clears_the_lsp_clients() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server.start_fake_lsp(dir.path()).unwrap();
        wait_for_lsp(&mut server, &[fake(ClientState::Ready)]);
        kill_nvim(&mut server);
        server.revive().unwrap();

        kill_nvim(&mut server);
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.session.as_ref().unwrap().lsp.has_changed().is_ok() {
            assert!(Instant::now() < deadline, "the LSP channel outlived nvim");
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(server.lsp_update(), Some(Ok(Vec::new())));
        assert_eq!(server.lsp_update(), None);
    }

    fn kill_nvim(server: &mut Server) {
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
    }

    #[test]
    fn preparing_an_attach_maps_leader_gg_to_detach() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());

        let attach = prepare(&mut server, None).unwrap();

        let rhs = lua_string(&mut server, "return vim.fn.maparg('<leader>gg', 'n')");
        assert_eq!((rhs.as_str(), attach.notices), ("<Cmd>detach<CR>", vec![]));
    }

    #[test]
    fn quitting_the_last_window_lets_the_users_autocmds_see_it_close() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        // As plugins that float a window beside each window (a minimap, say) do, to close it along with it.
        let record = "_G.gunt_closed = {} vim.api.nvim_create_autocmd('WinClosed', { callback = function(args)
            table.insert(_G.gunt_closed, args.match) end })";
        server.lua(record, Vec::new()).unwrap();
        prepare(&mut server, Some(&file(&path))).unwrap();
        server.attach_test_ui().unwrap();
        let win = lua_string(
            &mut server,
            "return tostring(vim.api.nvim_get_current_win())",
        );

        // In the same request: the detach that follows closes this channel, which the test UI shares.
        let closed = lua_string(
            &mut server,
            "vim.cmd.quit() return table.concat(_G.gunt_closed, ',')",
        );

        assert_eq!(closed, win);
    }

    #[test]
    fn replacing_the_users_leader_gg_says_so_once() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server
            .lua("vim.keymap.set('n', '<leader>gg', '<Nop>')", Vec::new())
            .unwrap();

        let first = prepare(&mut server, None).unwrap().notices;
        let second = prepare(&mut server, None).unwrap().notices;

        let notice = "<leader>gg was mapped in your nvim config; gunt maps it to :detach";
        assert_eq!((first, second), (vec![notice.to_owned()], vec![]));
    }

    #[test]
    fn a_set_up_gunt_never_heard_back_from_does_not_take_its_own_leader_gg_for_the_users() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        // As a switch cancelled while nvim was busy leaves it: the set-up ran once nvim got to it.
        server
            .lua("require('gunt').set_up(...)", vec![QUIT_LUA.into()])
            .unwrap();

        let notices = prepare(&mut server, None).unwrap().notices;

        assert_eq!(notices, Vec::<String>::new());
    }

    #[test]
    fn zq_after_a_repeated_set_up_still_detaches_rather_than_stopping_nvim() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        // As a switch cancelled after nvim ran the set-up leaves it: the next switch sets up again.
        server
            .lua("require('gunt').set_up(...)", vec![QUIT_LUA.into()])
            .unwrap();
        prepare(&mut server, Some(&file(&path))).unwrap();
        server.attach_test_ui().unwrap();

        // In one request, as the detach that follows closes this channel, which the test UI shares.
        let answer = server.lua(
            "vim.api.nvim_buf_set_lines(0, 0, 1, false, { 'changed' })
            vim.api.nvim_feedkeys('ZQ', 'x', false)
            return 'running'",
            Vec::new(),
        );

        assert_eq!(
            answer.map_err(|report| report.to_string()),
            Ok(Value::from("running"))
        );
    }

    #[test]
    fn an_nvim_busy_past_the_request_timeout_still_gets_ready_for_a_ui() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        let busy = (REQUEST_TIMEOUT + Duration::from_secs(1)).as_millis();
        server
            .lua(
                &format!("vim.schedule(function() vim.uv.sleep({busy}) end)"),
                Vec::new(),
            )
            .unwrap();

        let attach = prepare(&mut server, None);

        assert!(attach.is_ok(), "{:?}", attach.err());
    }

    #[test]
    fn asking_a_busy_nvim_for_unsaved_buffers_waits_past_the_request_timeout_without_blocking() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        prepare(&mut server, None).unwrap();
        let busy = (REQUEST_TIMEOUT + Duration::from_secs(1)).as_millis();
        server
            .lua(
                &format!("vim.schedule(function() vim.uv.sleep({busy}) end)"),
                Vec::new(),
            )
            .unwrap();

        let mut asking = server.ask_modified_buffers();
        let while_busy = server.poll_modified_buffers(&mut asking, Duration::from_millis(200));
        let answer = server.poll_modified_buffers(&mut asking, Duration::from_secs(30));

        assert!(while_busy.is_none(), "{while_busy:?}");
        assert_eq!(
            answer.map(|buffers| buffers.map_err(|report| report.to_string())),
            Some(Ok(Vec::new()))
        );
    }

    #[test]
    fn an_nvim_never_readied_for_a_ui_holds_no_unsaved_buffers_so_is_not_asked_while_busy() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());
        server
            .lua(
                "vim.api.nvim_buf_set_lines(0, 0, 1, false, { 'changed' })
                vim.schedule(function() vim.uv.sleep(5000) end)",
                Vec::new(),
            )
            .unwrap();

        let mut asking = server.ask_modified_buffers();
        let answer = server.poll_modified_buffers(&mut asking, Duration::from_millis(500));

        assert_eq!(
            answer.map(|buffers| buffers.map_err(|report| report.to_string())),
            Some(Ok(Vec::new()))
        );
    }

    #[test]
    fn a_stall_in_nvim_is_traced_with_the_files_read_during_it() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let traces = TempDir::new();
        let (trace, layer) = Trace::create(traces.path()).unwrap();

        let subscriber = tracing_subscriber::registry().with(layer);
        let written = tracing::subscriber::with_default(subscriber, || {
            let mut server = started_server(dir.path());
            let block = "local path = ... vim.schedule(function() vim.cmd.edit(vim.fn.fnameescape(path)) \
                         vim.uv.sleep(400) end)";
            server
                .lua(block, vec![path.to_str().unwrap().into()])
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let written = trace.written();
                if written.contains("nvim_stall") || Instant::now() > deadline {
                    return written;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });

        let stall = written
            .lines()
            .find(|line| line.contains("nvim_stall"))
            .unwrap_or_else(|| panic!("no stall in {written}"));
        assert!(
            stall.contains("BufReadPost") && stall.contains("five.txt"),
            "{stall}"
        );
    }

    #[test]
    fn nothing_in_nvim_watches_for_stalls_when_not_tracing() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());

        let watching =
            "return tostring(pcall(vim.api.nvim_get_autocmds, { group = 'gunt_stall' }))";

        assert_eq!(lua_string(&mut server, watching), "false");
    }

    #[test]
    fn the_attaching_ui_opens_a_new_file_at_its_top() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());

        prepare(&mut server, Some(&file(&path))).unwrap();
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

        prepare(&mut server, Some(&file(&path))).unwrap();
        server.attach_test_ui().unwrap();

        assert_eq!(place_in_file(&mut server).place.line, 4);
    }

    /// Opens five.txt with the cursor left on line 4, asking for `line`; returns where the cursor lands.
    fn open_at(line: u32) -> u32 {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        let leave = "vim.cmd.edit(vim.fn.fnameescape(...)) vim.api.nvim_win_set_cursor(0, {4, 0}) vim.cmd.enew()";
        server
            .lua(leave, vec![path.to_str().unwrap().into()])
            .unwrap();

        let edit = Edit {
            path,
            line: Some(line),
        };
        prepare(&mut server, Some(&edit)).unwrap();
        server.attach_test_ui().unwrap();

        place_in_file(&mut server).place.line
    }

    #[test]
    fn opening_a_file_at_a_line_puts_the_cursor_there_over_the_one_nvim_remembers() {
        assert_eq!(open_at(2), 2);
    }

    #[test]
    fn opening_a_file_past_its_end_puts_the_cursor_on_its_last_line() {
        assert_eq!(open_at(9), 5);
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

        prepare(&mut server, Some(&file(&path))).unwrap();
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

        prepare(&mut server, Some(&file(&path))).unwrap();
        server.attach_test_ui().unwrap();
        place_in_file(&mut server);

        assert_eq!(lua_string(&mut server, "return vim.bo.filetype"), "lua");
    }

    #[test]
    fn user_config_can_tell_it_runs_in_gunt() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());

        assert_eq!(lua_string(&mut server, "return tostring(vim.g.gunt)"), "1");
    }

    #[test]
    fn opening_a_file_on_attach_fires_gunt_edit_with_it_current() {
        let dir = TempDir::new();
        let path = five_lines(&dir);
        let mut server = started_server(dir.path());
        let record = "_G.gunt_edits = {} vim.api.nvim_create_autocmd('User', { pattern = 'GuntEdit', \
                      callback = function() table.insert(_G.gunt_edits, vim.api.nvim_buf_get_name(0)) end })";
        server.lua(record, Vec::new()).unwrap();

        prepare(&mut server, Some(&file(&path))).unwrap();
        server.attach_test_ui().unwrap();
        place_in_file(&mut server);

        let edits = lua_string(&mut server, "return table.concat(_G.gunt_edits, ',')");
        assert_eq!(edits, path.to_str().unwrap());
    }

    #[test]
    fn a_file_opened_on_attach_is_listed() {
        let dir = TempDir::new();
        let mut server = started_server(dir.path());

        prepare(&mut server, Some(&file(&five_lines(&dir)))).unwrap();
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
        prepare(&mut server, Some(&file(&five_lines(&dir)))).unwrap();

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
        prepare(&mut server, Some(&file(&five_lines(&dir)))).unwrap();

        let supersede = "vim.api.nvim_exec_autocmds('UIEnter', {}) require('gunt').prepare_attach(nil) \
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

    fn api_info(major: u64, minor: u64) -> Vec<Value> {
        let version = Value::Map(vec![
            ("major".into(), major.into()),
            ("minor".into(), minor.into()),
            ("patch".into(), 4.into()),
            ("prerelease".into(), true.into()),
        ]);
        vec![3.into(), Value::Map(vec![("version".into(), version)])]
    }

    #[test]
    fn nvim_versions_from_0_11_are_supported() {
        let supported = [api_info(0, 11), api_info(0, 12), api_info(1, 0)];

        let checked = supported.map(|info| {
            Version::from_api_info(&info).and_then(|version| version.require("nvim", MINIMUM))
        });

        assert!(checked.iter().all(Result::is_ok), "{checked:?}");
    }

    #[test]
    fn nvim_before_0_11_is_refused_by_name() {
        let report = Version::from_api_info(&api_info(0, 10))
            .and_then(|version| version.require("nvim", MINIMUM))
            .unwrap_err();

        assert_eq!(
            report.format_current_context().to_string(),
            "gunt needs nvim 0.11 or newer, found 0.10"
        );
    }

    #[test]
    fn api_info_without_a_version_is_refused() {
        let report = Version::from_api_info(&[3.into(), Value::Map(Vec::new())]).unwrap_err();

        assert_eq!(
            report.format_current_context().to_string(),
            "nvim's API info has no version"
        );
    }
}
