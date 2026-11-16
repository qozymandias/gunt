//! The binary's behaviour before the TUI starts.

use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};

#[test]
fn a_startup_error_cannot_drive_the_terminal() {
    let path = std::env::temp_dir().join(OsStr::from_bytes(b"gzy-missing-\x1b[2J\x07"));

    let output = Command::new(env!("CARGO_BIN_EXE_gzy"))
        .arg(&path)
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.starts_with("gzy: not a git repository: "),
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
