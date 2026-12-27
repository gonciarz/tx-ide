//! Thin wrapper for invoking tmux on either a named private server (`-L`) or a socket path (`-S`).

use std::process::Command;

#[derive(Clone, Debug)]
pub enum TmuxServer {
    Named(String),
    SocketPath(String),
}

impl TmuxServer {
    pub fn by_name(name: impl Into<String>) -> Self {
        Self::Named(name.into())
    }

    pub fn by_path(path: impl Into<String>) -> Self {
        Self::SocketPath(path.into())
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("tmux");
        match self {
            Self::Named(name) => {
                command.args(["-L", name]);
            }
            Self::SocketPath(path) => {
                command.args(["-S", path]);
            }
        }
        command.args(arguments);
        command
    }

    pub fn output(&self, arguments: &[&str]) -> Option<String> {
        let output = self.command(arguments).output().ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub fn output_lossy(&self, arguments: &[&str]) -> String {
        self.command(arguments)
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default()
    }

    pub fn status(&self, arguments: &[&str]) -> bool {
        self.command(arguments)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Ends a copy mode on `pane`: what is sent to it next would be read as tmux's own keys, and
    /// `send-keys` could wait on them for ever.
    pub fn leave_copy_mode(&self, pane: &str) {
        self.status(&["copy-mode", "-q", "-t", pane]);
    }

    pub fn run(&self, arguments: &[&str]) -> Result<(), String> {
        let output = self
            .command(arguments)
            .output()
            .map_err(|error| format!("could not run tmux: {error}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(format!("tmux {} failed: {stderr}", arguments.join(" ")))
    }

    pub fn has_session(&self) -> bool {
        self.status(&["has-session"])
    }
}

/// POSIX single-quote escaping for building shell command strings handed to tmux.
pub fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b':')
        })
    {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}
