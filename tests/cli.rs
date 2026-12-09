//! The binary's behaviour before the TUI starts, and signals it receives while running.

use std::{
    ffi::OsStr,
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

const STARTUP: Duration = Duration::from_secs(10);

/// A scratch directory, removed on drop, so a failed test leaves nothing behind.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_startup_error_cannot_drive_the_terminal() {
    let path = std::env::temp_dir().join(OsStr::from_bytes(b"gunt-missing-\x1b[2J\x07"));

    let output = Command::new(env!("CARGO_BIN_EXE_gunt"))
        .arg(&path)
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.starts_with("gunt: not a git repository: "),
        "{stderr:?}"
    );
    assert!(
        !output
            .stderr
            .iter()
            .any(|byte| *byte == 0x1b || *byte == 0x07),
        "{stderr:?}"
    );
}

#[test]
fn sigint_does_not_end_gunt_and_q_still_quits() {
    let dir = TempDir(std::env::temp_dir().join(format!("gunt-cli-sigint-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    git_init(&dir.0);
    let mut gunt = Gunt::spawn(&dir.0, None);
    gunt.wait_for(b"quit", "gunt never drew its key hints");

    let pid = gunt.child.process_id().unwrap().to_string();
    let kill = Command::new("kill").args(["-INT", &pid]).status().unwrap();
    let status = gunt.quit();

    assert!(kill.success());
    assert!(status.success(), "{status:?}");
}

#[test]
fn without_nvim_on_path_gunt_says_so_and_exits() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("gunt-cli-no-nvim-{}", std::process::id())));
    let bin = dir.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    git_init(&dir.0);
    std::os::unix::fs::symlink(which("git"), bin.join("git")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_gunt"))
        .arg(&dir.0)
        .env("PATH", &bin)
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        (output.status.success(), stderr.trim_end()),
        (
            false,
            "gunt: gunt needs nvim 0.11 or newer, and found none on PATH"
        )
    );
}

#[test]
fn an_nvim_that_fails_to_start_says_so_on_screen_at_once() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("gunt-cli-bad-nvim-{}", std::process::id())));
    let bin = dir.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    git_init(&dir.0);
    let nvim = bin.join("nvim");
    std::fs::write(
        &nvim,
        "#!/bin/sh\n[ \"$1\" = --version ] && echo 'NVIM v0.11.0'\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&nvim, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut gunt = Gunt::spawn(&dir.0, Some(&path));

    gunt.wait_for(
        b"nvim failed to start",
        "gunt never said nvim failed to start",
    );

    assert!(gunt.quit().success());
}

fn git_init(dir: &Path) {
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(init.success());
}

fn which(program: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
        .unwrap()
}

/// gunt running in a pty, its output gathered on another thread.
struct Gunt {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    screen: mpsc::Receiver<Vec<u8>>,
    seen: Vec<u8>,
    deadline: Instant,
}

impl Gunt {
    /// Starts gunt in `dir` with a clean nvim, and `path` as PATH when given.
    fn spawn(dir: &Path, path: Option<&OsStr>) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 120,
                ..PtySize::default()
            })
            .unwrap();
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_gunt"));
        command.arg(dir);
        command.env("TERM", "xterm-256color");
        command.env("GUNT_TEST_NVIM_CLEAN", "1");
        if let Some(path) = path {
            command.env("PATH", path);
        }
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        let (output, screen) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                if output.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            writer,
            screen,
            seen: Vec::new(),
            deadline: Instant::now() + STARTUP,
        }
    }

    /// Waits, within the startup deadline, until gunt has written `needle`, else fails with `missing`.
    fn wait_for(&mut self, needle: &[u8], missing: &str) {
        while !self
            .seen
            .windows(needle.len())
            .any(|window| window == needle)
        {
            let left = self.deadline.saturating_duration_since(Instant::now());
            self.seen
                .extend(self.screen.recv_timeout(left).expect(missing));
        }
    }

    fn quit(&mut self) -> portable_pty::ExitStatus {
        self.writer.write_all(b"q").unwrap();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < self.deadline, "gunt did not quit on q");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
