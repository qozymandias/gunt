//! The binary's behaviour before the TUI starts, and signals it receives while running.

use std::{
    ffi::OsStr,
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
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
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir.0)
        .status()
        .unwrap();
    assert!(init.success());
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            ..PtySize::default()
        })
        .unwrap();
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_gunt"));
    command.arg(&dir.0);
    command.env("TERM", "xterm-256color");
    command.env("GUNT_TEST_NVIM_CLEAN", "1");
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let (output, screen) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(read @ 1..) = reader.read(&mut buffer) {
            if output.send(buffer[..read].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + STARTUP;
    let mut seen = Vec::new();
    while !seen.windows(4).any(|window| window == b"quit") {
        let left = deadline.saturating_duration_since(Instant::now());
        seen.extend(
            screen
                .recv_timeout(left)
                .expect("gunt never drew its key hints"),
        );
    }

    let pid = child.process_id().unwrap().to_string();
    let kill = Command::new("kill").args(["-INT", &pid]).status().unwrap();
    writer.write_all(b"q").unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "gunt did not quit on q");
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(kill.success());
    assert!(status.success(), "{status:?}");
}
