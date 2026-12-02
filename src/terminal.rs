//! The terminal pane's shell: a login shell on a pty, its output parsed into a screen by a reader thread so it
//! never blocks on a full pty, even while gunt is suspended in nvim.

use std::{
    io::{ErrorKind, Read, Write},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
};

use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Size,
};
use rootcause::prelude::*;

use crate::app::Scroll;

/// Rows of history kept above the screen; at 32 bytes a cell, about 13 MB at 200 columns.
const SCROLLBACK: usize = 2_000;

pub struct Shell {
    master: Box<dyn MasterPty + Send>,
    input: SyncSender<Vec<u8>>,
    child: Box<dyn Child + Send + Sync>,
    shared: Arc<Shared>,
    exit: Option<ExitStatus>,
}

/// What the reader thread writes and the UI reads.
struct Shared {
    parser: Mutex<vt100::Parser>,
    /// Set by the reader on new output, cleared by `Shell::take_output`.
    output: AtomicBool,
    /// Set by the writer when the pty stops taking input.
    write_error: OnceLock<String>,
}

impl Shell {
    /// The user's login shell (`$SHELL`, else the passwd entry) in `cwd`, as a terminal emulator starts it.
    pub fn login(cwd: &Path) -> CommandBuilder {
        let mut command = CommandBuilder::new_default_prog();
        command.cwd(cwd);
        command
    }

    #[tracing::instrument(name = "shell_spawn", skip_all)]
    pub(crate) fn spawn(mut command: CommandBuilder, size: Size) -> rootcause::Result<Self> {
        command.env("TERM", "xterm-256color");
        let size = Self::fit(size);
        let pair = native_pty_system()
            .openpty(Self::pty_size(size))
            .into_rootcause()
            .context("opening a pty for the shell")?;
        // Everything that can fail runs before the shell starts, so a failure leaves no child to kill and reap.
        let reader = pair
            .master
            .try_clone_reader()
            .into_rootcause()
            .context("reading the shell's pty")?;
        let writer = pair
            .master
            .take_writer()
            .into_rootcause()
            .context("writing to the shell's pty")?;
        let shared = Arc::new(Shared {
            parser: Mutex::new(vt100::Parser::new(size.height, size.width, SCROLLBACK)),
            output: AtomicBool::new(false),
            write_error: OnceLock::new(),
        });
        Self::start_reader(reader, Arc::clone(&shared))?;
        let input = Self::start_writer(writer, Arc::clone(&shared))?;
        let child = pair
            .slave
            .spawn_command(command)
            .into_rootcause()
            .context("starting the shell")?;
        // Only the shell may hold the slave, so the reader sees EOF once the shell and its jobs are gone.
        drop(pair.slave);
        Ok(Self {
            master: pair.master,
            input,
            child,
            shared,
            exit: None,
        })
    }

    /// Drains the pty into the screen until the shell and its jobs are gone.
    fn start_reader(
        mut reader: Box<dyn Read + Send>,
        shared: Arc<Shared>,
    ) -> rootcause::Result<()> {
        std::thread::Builder::new()
            .name("gunt-shell-reader".into())
            .spawn(move || {
                let mut buf = [0; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            shared.parser().process(&buf[..n]);
                            shared.output.store(true, Ordering::Release);
                        }
                        Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                        // EIO once the shell has gone, on macOS and Linux.
                        Err(_) => break,
                    }
                }
            })
            .context("starting the shell reader thread")?;
        Ok(())
    }

    /// Writes what `Shell::write` queues. On its own thread because a write blocks while the pty's input queue is
    /// full, which a raw-mode program that is not reading leaves it.
    fn start_writer(
        mut writer: Box<dyn Write + Send>,
        shared: Arc<Shared>,
    ) -> rootcause::Result<SyncSender<Vec<u8>>> {
        // About a long paste's worth of keys; bounds the memory a program that is not reading can tie up.
        let (input, queued) = mpsc::sync_channel(1 << 16);
        std::thread::Builder::new()
            .name("gunt-shell-writer".into())
            .spawn(move || {
                let written = queued.iter().try_for_each(|bytes: Vec<u8>| {
                    writer.write_all(&bytes).and_then(|()| writer.flush())
                });
                if let Err(error) = written {
                    shared.write_error.get_or_init(|| error.to_string());
                }
            })
            .context("starting the shell writer thread")?;
        Ok(input)
    }

    /// vt100 needs at least one row, and two columns to place a double-width character.
    fn fit(size: Size) -> Size {
        Size::new(size.width.max(2), size.height.max(1))
    }

    fn pty_size(size: Size) -> PtySize {
        PtySize {
            rows: size.height,
            cols: size.width,
            ..PtySize::default()
        }
    }

    /// Queues `bytes` for the shell, without waiting for the program on the pty to read them.
    pub fn write(&mut self, bytes: &[u8]) -> rootcause::Result<()> {
        self.input
            .try_send(bytes.to_vec())
            .map_err(|error| match error {
                TrySendError::Full(_) => {
                    report!("the program in the terminal is not reading its input; key dropped")
                }
                TrySendError::Disconnected(_) => report!(
                    "writing to the shell: {}",
                    self.write_error().unwrap_or("its writer thread stopped")
                ),
            })
    }

    /// Why the pty stopped taking input, once a write to it has failed.
    pub fn write_error(&self) -> Option<&str> {
        self.shared.write_error.get().map(String::as_str)
    }

    /// Types `key` into the shell as xterm would, in the cursor key mode the program on the pty last set. Like a
    /// terminal, typing returns a scrolled view to the bottom.
    pub fn send_key(&mut self, key: KeyEvent) -> rootcause::Result<()> {
        self.scroll_to_bottom();
        let cursor = if self.parser().screen().application_cursor() {
            CursorKeys::Application
        } else {
            CursorKeys::Normal
        };
        match cursor.encode(key) {
            Some(bytes) => self.write(&bytes),
            None => Ok(()),
        }
    }

    /// Resizes the pty, so the shell gets SIGWINCH, and the screen; a no-op at the current size.
    pub fn resize(&mut self, size: Size) -> rootcause::Result<()> {
        let size = Self::fit(size);
        let mut parser = self.shared.parser();
        if parser.screen().size() == (size.height, size.width) {
            return Ok(());
        }
        self.master
            .resize(Self::pty_size(size))
            .into_rootcause()
            .context("resizing the shell's pty")?;
        parser.screen_mut().set_size(size.height, size.width);
        Ok(())
    }

    /// The parsed terminal; hold it only while drawing, since the reader thread waits on it.
    pub fn parser(&self) -> MutexGuard<'_, vt100::Parser> {
        self.shared.parser()
    }

    /// Moves the view half a screen through the scrollback, stopping at either end. Only the main screen keeps
    /// scrollback; a full-screen program's alternate screen has none to move through.
    pub(crate) fn scroll(&self, scroll: Scroll) {
        let mut parser = self.parser();
        let screen = parser.screen_mut();
        let half = usize::from(screen.size().0 / 2).max(1);
        let rows = match scroll {
            Scroll::Up => screen.scrollback() + half,
            Scroll::Down => screen.scrollback().saturating_sub(half),
        };
        // vt100 clamps this to the rows it holds.
        screen.set_scrollback(rows);
    }

    /// Returns the view to the live screen.
    pub fn scroll_to_bottom(&self) {
        self.parser().screen_mut().set_scrollback(0);
    }

    /// How many rows the view is above the live screen; 0 at the bottom.
    pub fn scrolled(&self) -> usize {
        self.parser().screen().scrollback()
    }

    /// Whether the shell has written anything since the last call.
    pub fn take_output(&self) -> bool {
        self.shared.output.swap(false, Ordering::AcqRel)
    }

    /// The shell's exit status once it has exited.
    pub fn exited(&mut self) -> rootcause::Result<Option<&ExitStatus>> {
        if self.exit.is_none() {
            self.exit = self
                .child
                .try_wait()
                .context("checking whether the shell exited")?;
        }
        Ok(self.exit.as_ref())
    }

    pub fn process_id(&self) -> Option<u32> {
        self.child.process_id()
    }
}

impl Shared {
    /// A reader thread that panicked mid-update leaves at worst a garbled screen, so a poisoned lock is used as is.
    fn parser(&self) -> MutexGuard<'_, vt100::Parser> {
        self.parser.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How a program on the pty asked for unmodified cursor keys (DECCKM): `CSI` by default, `SS3` once it sends
/// `CSI ? 1 h`, as readline and full-screen programs do.
#[derive(Debug, Clone, Copy)]
enum CursorKeys {
    Normal,
    Application,
}

impl CursorKeys {
    /// The bytes xterm sends for `key` (with Alt as an Esc prefix, as most terminals and tmux send it), or `None`
    /// for a key it sends nothing for. Sequences as in xterm-256color's terminfo and
    /// https://invisible-island.net/xterm/ctlseqs/ctlseqs.html#h2-PC-Style-Function-Keys; Backspace is DEL, the
    /// pty's default erase character.
    fn encode(self, key: KeyEvent) -> Option<Vec<u8>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // xterm's modifier parameter: 1, plus 1 for Shift, 2 for Alt, 4 for Ctrl.
        let modifier = [
            (KeyModifiers::SHIFT, 1),
            (KeyModifiers::ALT, 2),
            (KeyModifiers::CONTROL, 4),
        ]
        .iter()
        .filter(|(flag, _)| key.modifiers.contains(*flag))
        .fold(1, |sum, (_, value)| sum + value);
        // Cursor keys and Home/End: the final byte after `CSI 1 ; m`, or alone after CSI or SS3.
        let cursor = |last: char| match (modifier, self) {
            (1, Self::Normal) => format!("\x1b[{last}"),
            (1, Self::Application) => format!("\x1bO{last}"),
            (modifier, _) => format!("\x1b[1;{modifier}{last}"),
        };
        let function = |last: char| match modifier {
            1 => format!("\x1bO{last}"),
            modifier => format!("\x1b[1;{modifier}{last}"),
        };
        let tilde = |number: u8| match modifier {
            1 => format!("\x1b[{number}~"),
            modifier => format!("\x1b[{number};{modifier}~"),
        };
        // The sequences above carry Alt in their modifier parameter; plain characters get an Esc in front.
        let alt = |plain: String| {
            if key.modifiers.contains(KeyModifiers::ALT) {
                format!("\x1b{plain}")
            } else {
                plain
            }
        };
        let sequence = match key.code {
            KeyCode::Up => cursor('A'),
            KeyCode::Down => cursor('B'),
            KeyCode::Right => cursor('C'),
            KeyCode::Left => cursor('D'),
            KeyCode::Home => cursor('H'),
            KeyCode::End => cursor('F'),
            KeyCode::Insert => tilde(2),
            KeyCode::Delete => tilde(3),
            KeyCode::PageUp => tilde(5),
            KeyCode::PageDown => tilde(6),
            KeyCode::F(number @ 1..=4) => function(char::from(b'P' + number - 1)),
            KeyCode::F(number @ 5..=12) => {
                tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(number - 5)])
            }
            KeyCode::BackTab => "\x1b[Z".to_owned(),
            KeyCode::Char(c) if ctrl => alt(Self::control(c)),
            KeyCode::Char(c) => alt(c.to_string()),
            KeyCode::Enter => alt("\r".to_owned()),
            KeyCode::Tab => alt("\t".to_owned()),
            KeyCode::Backspace if ctrl => alt("\x08".to_owned()),
            KeyCode::Backspace => alt("\x7f".to_owned()),
            KeyCode::Esc => alt("\x1b".to_owned()),
            _ => return None,
        };
        Some(sequence.into_bytes())
    }

    /// Ctrl with `c`: the C0 control xterm sends, including the ones crossterm reports as Ctrl-Space and Ctrl-4
    /// to Ctrl-7; `c` itself when Ctrl has no control character for it.
    fn control(c: char) -> String {
        let byte = match c.to_ascii_lowercase() {
            ' ' | '@' | '2' => 0,
            c @ 'a'..='z' => c as u8 - b'a' + 1,
            c @ '['..='_' => c as u8 - b'[' + 0x1b,
            c @ '3'..='7' => c as u8 - b'3' + 0x1b,
            '?' | '8' => 0x7f,
            _ => return c.to_string(),
        };
        char::from(byte).to_string()
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if self.exit.is_none() {
            // SIGHUP, then SIGKILL if the shell is still there after a grace period. Errors are ignored: the shell may
            // already have exited, and there is nothing else to do while dropping.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
impl Shell {
    /// Polls the screen until it contains `text`, failing with the screen after 5s.
    pub(crate) fn wait_for_screen(&self, text: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if self.parser().screen().contents().contains(text) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!(
            "{text:?} never appeared; screen:\n{}",
            self.parser().screen().contents()
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    use portable_pty::CommandBuilder;
    use ratatui::{
        crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
        layout::Size,
    };

    use super::*;

    fn sh() -> Shell {
        Shell::spawn(CommandBuilder::new("/bin/sh"), Size::new(80, 24)).unwrap()
    }

    /// Each key's encoding, escaped so a mismatch reads as the bytes a terminal shows.
    fn encodings(
        cursor: CursorKeys,
        cases: &[(KeyCode, KeyModifiers, &[u8])],
    ) -> [Vec<(KeyCode, KeyModifiers, Option<String>)>; 2] {
        let escaped = |bytes: &[u8]| bytes.escape_ascii().to_string();
        [
            cases
                .iter()
                .map(|&(code, modifiers, _)| {
                    let key = KeyEvent::new(code, modifiers);
                    (code, modifiers, cursor.encode(key).as_deref().map(escaped))
                })
                .collect(),
            cases
                .iter()
                .map(|&(code, modifiers, bytes)| (code, modifiers, Some(escaped(bytes))))
                .collect(),
        ]
    }

    #[test]
    fn keys_encode_as_xterm_sends_them() {
        use KeyCode::*;
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let shift = KeyModifiers::SHIFT;
        let cases = [
            (Char('q'), none, b"q".as_slice()),
            (Char('\u{e9}'), none, "\u{e9}".as_bytes()),
            (Char('Q'), shift, b"Q"),
            (Char('c'), ctrl, b"\x03"),
            (Char('C'), ctrl | shift, b"\x03"),
            (Char(' '), ctrl, b"\x00"),
            // crossterm reports the bytes 0x1c-0x1f (Ctrl-\ ] ^ _) as Ctrl-4 to Ctrl-7.
            (Char('4'), ctrl, b"\x1c"),
            (Char('7'), ctrl, b"\x1f"),
            (Char(']'), ctrl, b"\x1d"),
            (Char('?'), ctrl, b"\x7f"),
            (Char('x'), alt, b"\x1bx"),
            (Char('b'), alt | ctrl, b"\x1b\x02"),
            (Enter, none, b"\r"),
            (Tab, none, b"\t"),
            (BackTab, shift, b"\x1b[Z"),
            (Backspace, none, b"\x7f"),
            (Backspace, alt, b"\x1b\x7f"),
            (Esc, none, b"\x1b"),
            (Up, none, b"\x1b[A"),
            (Left, ctrl, b"\x1b[1;5D"),
            (Right, alt, b"\x1b[1;3C"),
            (Down, shift, b"\x1b[1;2B"),
            (Home, none, b"\x1b[H"),
            (End, none, b"\x1b[F"),
            (Insert, none, b"\x1b[2~"),
            (Delete, none, b"\x1b[3~"),
            (Delete, ctrl, b"\x1b[3;5~"),
            (PageUp, none, b"\x1b[5~"),
            (PageDown, shift, b"\x1b[6;2~"),
            (F(1), none, b"\x1bOP"),
            (F(4), none, b"\x1bOS"),
            (F(1), shift, b"\x1b[1;2P"),
            (F(5), none, b"\x1b[15~"),
            (F(10), none, b"\x1b[21~"),
            (F(11), none, b"\x1b[23~"),
            (F(12), ctrl, b"\x1b[24;5~"),
        ];

        let [encoded, expected] = encodings(CursorKeys::Normal, &cases);

        assert_eq!(encoded, expected);
        assert_eq!(CursorKeys::Normal.encode(KeyEvent::from(CapsLock)), None);
    }

    #[test]
    fn unmodified_cursor_keys_follow_the_application_cursor_mode() {
        use KeyCode::*;
        let none = KeyModifiers::NONE;
        let cases = [
            (Up, none, b"\x1bOA".as_slice()),
            (Down, none, b"\x1bOB"),
            (Right, none, b"\x1bOC"),
            (Left, none, b"\x1bOD"),
            (Home, none, b"\x1bOH"),
            (End, none, b"\x1bOF"),
            (Up, KeyModifiers::CONTROL, b"\x1b[1;5A"),
            (PageUp, none, b"\x1b[5~"),
        ];

        let [encoded, expected] = encodings(CursorKeys::Application, &cases);

        assert_eq!(encoded, expected);
    }

    #[test]
    fn send_key_honours_the_cursor_mode_the_program_set() {
        let mut shell = sh();
        shell.write(b"printf '\\033[?1h'; cat -v\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shell.parser().screen().application_cursor() {
            assert!(Instant::now() < deadline, "application mode never set");
            std::thread::sleep(Duration::from_millis(10));
        }

        shell.send_key(KeyEvent::from(KeyCode::Up)).unwrap();

        shell.wait_for_screen("^[OA");
    }

    fn is_running(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    #[test]
    fn shell_output_reaches_the_screen_without_the_caller_reading_it() {
        let mut shell = sh();
        shell.write(b"echo gunt-$((40 + 2))\n").unwrap();
        shell.wait_for_screen("gunt-42");
        assert!(shell.take_output());
        assert!(!shell.take_output());
    }

    #[test]
    fn a_resize_reaches_the_shell() {
        let mut shell = sh();
        shell.resize(Size::new(50, 10)).unwrap();
        shell.write(b"stty size\n").unwrap();
        shell.wait_for_screen("10 50");
    }

    /// 30 numbered rows on a 6-row screen, then a program that writes nothing more.
    fn scrolled_off() -> Shell {
        let mut command = CommandBuilder::new("/bin/sh");
        command.args([
            "-c",
            "for i in $(seq 1 30); do echo row-$i; done; printf end; sleep 30",
        ]);
        let shell = Shell::spawn(command, Size::new(80, 6)).unwrap();
        shell.wait_for_screen("end");
        shell
    }

    #[test]
    fn scrolling_moves_half_a_screen_and_stops_at_either_end() {
        let shell = scrolled_off();

        shell.scroll(Scroll::Up);
        let one_step = shell.scrolled();
        (0..100).for_each(|_| shell.scroll(Scroll::Up));
        let top = (shell.scrolled(), shell.parser().screen().contents());
        shell.scroll(Scroll::Up);
        let past_top = shell.scrolled();
        (0..100).for_each(|_| shell.scroll(Scroll::Down));

        assert_eq!(one_step, 3);
        assert_eq!(top.0, 25);
        assert!(top.1.starts_with("row-1\n"), "{}", top.1);
        assert_eq!(past_top, 25);
        assert_eq!(shell.scrolled(), 0);
    }

    #[test]
    fn typing_returns_the_view_to_the_bottom() {
        let mut shell = scrolled_off();
        shell.scroll(Scroll::Up);

        shell.send_key(KeyEvent::from(KeyCode::Char('x'))).unwrap();

        assert_eq!(shell.scrolled(), 0);
    }

    #[test]
    fn a_pane_too_small_to_draw_in_gets_the_smallest_usable_screen() {
        let mut shell = Shell::spawn(CommandBuilder::new("cat"), Size::new(0, 0)).unwrap();
        shell.resize(Size::new(0, 0)).unwrap();
        shell.write(b"x").unwrap();
        shell.wait_for_screen("x");
        assert_eq!(shell.parser().screen().size(), (1, 2));
    }

    #[test]
    fn writing_to_a_program_that_reads_nothing_does_not_block() {
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "stty raw -echo; echo ready; sleep 30"]);
        let mut shell = Shell::spawn(command, Size::new(80, 24)).unwrap();
        shell.wait_for_screen("ready");

        let (sent, written) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = shell
                .write(&[b'x'; 1 << 20])
                .map_err(|report| report.to_string());
            sent.send(result).unwrap();
        });

        let result = written.recv_timeout(Duration::from_secs(5));
        assert_eq!(
            result,
            Ok(Ok(())),
            "a full pty input queue blocked the write"
        );
    }

    #[test]
    fn keys_a_program_is_not_reading_are_dropped_once_the_queue_is_full() {
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "stty raw -echo; echo ready; sleep 30"]);
        let mut shell = Shell::spawn(command, Size::new(80, 24)).unwrap();
        shell.wait_for_screen("ready");

        let error = (0..1 << 17).find_map(|_| shell.write(b"x").err());

        let message = error.map(|report| report.format_current_context().to_string());
        assert_eq!(
            message.as_deref(),
            Some("the program in the terminal is not reading its input; key dropped")
        );
    }

    #[test]
    fn a_failed_write_is_kept_for_the_ui_to_report() {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let shared = Arc::new(Shared {
            parser: Mutex::new(vt100::Parser::new(24, 80, 0)),
            output: AtomicBool::new(false),
            write_error: OnceLock::new(),
        });
        let input = Shell::start_writer(Box::new(writer), Arc::clone(&shared)).unwrap();

        input.send(b"x".to_vec()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while shared.write_error.get().is_none() {
            assert!(Instant::now() < deadline, "the failed write was never kept");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn an_exited_shell_reports_its_status() {
        let mut shell = sh();
        shell.write(b"exit 3\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = shell.exited().unwrap() {
                break status.clone();
            }
            assert!(Instant::now() < deadline, "shell never exited");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.exit_code(), 3);
    }

    #[test]
    fn dropping_the_shell_ends_it_and_its_foreground_job() {
        let mut shell = sh();
        let pid = shell.process_id().unwrap();
        shell.write(b"sleep 3017; echo after\n").unwrap();
        let job = || {
            Command::new("pgrep")
                .args(["-f", "sleep 3017"])
                .output()
                .unwrap()
                .stdout
                .is_empty()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while job() {
            assert!(Instant::now() < deadline, "sleep never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(shell);
        assert!(!is_running(pid), "shell {pid} still running");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !job() {
            assert!(
                Instant::now() < deadline,
                "foreground job outlived the shell"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
