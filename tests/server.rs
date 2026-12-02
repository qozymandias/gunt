//! The nvim server never outlives gunt, however gunt ends.

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use gunt::nvim::{Config, Server};

const STARTUP: Duration = Duration::from_secs(10);

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

/// A scratch directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let name = format!(
            "gunt-server-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn started_server() -> Server {
    let mut server = Server::start(&std::env::temp_dir(), Config::Clean).unwrap();
    server.wait_started(STARTUP).unwrap();
    server
}

/// Whether `pid` exists. A child of this process counts until it is reaped.
fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Whether `pid` is gone within 5s. A process that is not this one's child is reaped by init once it exits.
fn exits(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[test]
fn quitting_stops_nvim() {
    let mut server = started_server();
    let pid = server.pid().unwrap();

    server.quit();

    assert!(!alive(pid));
}

#[test]
fn dropping_the_server_stops_nvim() {
    let server = started_server();
    let pid = server.pid().unwrap();

    // What unwinding from a panic does.
    drop(server);

    assert!(!alive(pid));
}

/// Run in a child by the kill tests: holds a started server, prints its pid, then waits to be killed.
#[test]
#[ignore = "a helper for the kill tests"]
fn hold_a_server() {
    let server = started_server();
    println!("nvim-pid {}", server.pid().unwrap());
    std::io::stdin().read_line(&mut String::new()).unwrap();
}

/// Kills a process holding a server with `signal`, which runs none of its destructors, and checks nvim exits.
fn nvim_exits_when_its_holder_gets(signal: &str) {
    let mut holder = Command::new(std::env::current_exe().unwrap())
        .args(["hold_a_server", "--exact", "--ignored", "--nocapture"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(holder.stdout.take().unwrap());
    // Under one test thread, libtest writes "test hold_a_server ... " ahead of the helper's output on that line.
    let pid = stdout
        .lines()
        .find_map(|line| line.unwrap().split_once("nvim-pid ")?.1.parse::<u32>().ok())
        .unwrap();

    let killed = Command::new("kill")
        .args([signal, &holder.id().to_string()])
        .status()
        .unwrap();
    holder.wait().unwrap();

    assert!(killed.success());
    assert!(exits(pid), "nvim {pid} outlived its holder");
}

#[test]
fn sigkill_of_gunt_stops_nvim() {
    nvim_exits_when_its_holder_gets("-KILL");
}

#[test]
fn sigterm_of_gunt_stops_nvim() {
    nvim_exits_when_its_holder_gets("-TERM");
}

#[test]
fn without_nvim_gunt_says_so_and_fails() {
    let dir = TempDir::new();
    let bin = dir.0.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .unwrap();
    std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir.0)
        .status()
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_gunt"))
        .arg(&dir.0)
        .env("PATH", &bin)
        .output()
        .unwrap();

    assert!(init.success());
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gunt: gunt needs nvim 0.11 or newer, and found none on PATH\n"
    );
}
