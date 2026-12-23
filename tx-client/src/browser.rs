//! The program that opens a URL or file in the operator's browser: `$TX_OPEN` when set, else
//! `open` on macOS and `xdg-open` elsewhere.

use std::ffi::OsStr;
use std::process::{Command, Stdio};

/// The opener command for `target`, its stdout discarded; the caller decides on stderr and
/// spawns or runs it.
pub fn command(target: impl AsRef<OsStr>) -> Command {
    let opener = std::env::var("TX_OPEN").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "open".to_owned()
        } else {
            "xdg-open".to_owned()
        }
    });
    let mut command = Command::new(opener);
    command
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}
