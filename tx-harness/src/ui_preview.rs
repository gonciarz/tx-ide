//! Styled Markdown rendering for the built-in side panel and non-blocking Neovim RPC bridge
//! (`--nvim` / `--nvim-server`) for live rendered previews with `<leader>aq` support.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Renders Markdown (with optional leading YAML frontmatter) into styled ratatui [`Line`]s.
pub(crate) fn render_markdown(raw: &str) -> Vec<Line<'static>> {
    let mut output = Vec::new();
    let lines: Vec<&str> = raw.lines().collect();
    let mut index = 0;

    // Optional YAML frontmatter at top of file.
    if lines.first().is_some_and(|line| line.trim() == "---")
        && let Some(end_offset) = lines[1..]
            .iter()
            .position(|line| line.trim() == "---")
            .map(|pos| pos + 1)
    {
        output.push(Line::from(Span::styled(
            "---",
            Style::default().fg(Color::DarkGray),
        )));
        for &line in &lines[1..end_offset] {
            if let Some((key, value)) = line.split_once(':')
                && !key.is_empty()
                && !key.starts_with([' ', '\t', '-', '#'])
            {
                output.push(Line::from(vec![
                    Span::styled(
                        format!("{key}:"),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(value.to_owned(), Style::default().fg(Color::Gray)),
                ]));
            } else {
                output.push(Line::from(Span::styled(
                    line.to_owned(),
                    Style::default().fg(Color::Gray),
                )));
            }
        }
        output.push(Line::from(Span::styled(
            "---",
            Style::default().fg(Color::DarkGray),
        )));
        index = end_offset + 1;
    }

    let mut in_code_block = false;
    while index < lines.len() {
        let line = lines[index];
        index += 1;

        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code_block = !in_code_block;
            output.push(Line::from(Span::styled(
                line.to_owned(),
                Style::default().fg(Color::DarkGray),
            )));
            continue;
        }
        if in_code_block {
            output.push(Line::from(Span::styled(
                format!("  {line}"),
                Style::default().fg(Color::Yellow),
            )));
            continue;
        }

        if let Some(heading) = trimmed.strip_prefix("### ") {
            output.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("## ") {
            output.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("# ") {
            output.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )));
            continue;
        }
        if trimmed == "---"
            || trimmed == "***"
            || (!trimmed.is_empty() && trimmed.chars().all(|character| character == '─'))
        {
            output.push(Line::from(Span::styled(
                "────────────────────────────────────────".to_owned(),
                Style::default().fg(Color::DarkGray),
            )));
            continue;
        }
        if trimmed.starts_with("── ") {
            output.push(Line::from(Span::styled(
                trimmed.to_owned(),
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if let Some(quoted) = trimmed.strip_prefix("> ") {
            let mut spans = vec![Span::styled("│ ", Style::default().fg(Color::Cyan))];
            spans.extend(render_inline(quoted, Style::default().fg(Color::Gray)));
            output.push(Line::from(spans));
            continue;
        }

        let leading_spaces = line.len() - line.trim_start_matches(' ').len();
        let after_indent = &line[leading_spaces..];
        if let Some(bullet_body) = after_indent
            .strip_prefix("- ")
            .or_else(|| after_indent.strip_prefix("* "))
        {
            let mut spans = vec![
                Span::raw(" ".repeat(leading_spaces)),
                Span::styled("• ", Style::default().fg(Color::Cyan)),
            ];
            spans.extend(render_inline(bullet_body, Style::default()));
            output.push(Line::from(spans));
            continue;
        }

        output.push(Line::from(render_inline(line, Style::default())));
    }

    output
}

fn render_inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let next_code = rest.find('`');
        let next_bold = rest.find("**");
        match (next_code, next_bold) {
            (Some(code_pos), Some(bold_pos)) if code_pos < bold_pos => {
                if code_pos > 0 {
                    spans.push(Span::styled(rest[..code_pos].to_owned(), base));
                }
                let after = &rest[code_pos + 1..];
                if let Some(end) = after.find('`') {
                    spans.push(Span::styled(
                        after[..end].to_owned(),
                        Style::default().fg(Color::Yellow),
                    ));
                    rest = &after[end + 1..];
                } else {
                    spans.push(Span::styled(rest[code_pos..].to_owned(), base));
                    break;
                }
            }
            (_, Some(bold_pos)) => {
                if bold_pos > 0 {
                    spans.push(Span::styled(rest[..bold_pos].to_owned(), base));
                }
                let after = &rest[bold_pos + 2..];
                if let Some(end) = after.find("**") {
                    spans.push(Span::styled(
                        after[..end].to_owned(),
                        base.fg(Color::White).add_modifier(Modifier::BOLD),
                    ));
                    rest = &after[end + 2..];
                } else {
                    spans.push(Span::styled(rest[bold_pos..].to_owned(), base));
                    break;
                }
            }
            (Some(code_pos), None) => {
                if code_pos > 0 {
                    spans.push(Span::styled(rest[..code_pos].to_owned(), base));
                }
                let after = &rest[code_pos + 1..];
                if let Some(end) = after.find('`') {
                    spans.push(Span::styled(
                        after[..end].to_owned(),
                        Style::default().fg(Color::Yellow),
                    ));
                    rest = &after[end + 1..];
                } else {
                    spans.push(Span::styled(rest[code_pos..].to_owned(), base));
                    break;
                }
            }
            (None, None) => {
                spans.push(Span::styled(rest.to_owned(), base));
                break;
            }
        }
    }
    if spans.is_empty() {
        spans.push(Span::raw(String::new()));
    }
    spans
}

#[derive(Default)]
struct BridgeState {
    pending: Option<PathBuf>,
    shutdown: bool,
}

/// Companion Neovim preview controller: keeps a right-hand `nvim --listen <sock>` synced with the
/// focused item/agent without ever blocking the TUI event loop.
pub(crate) struct NvimBridge {
    socket: PathBuf,
    spawned_by_us: bool,
    preview_dir: PathBuf,
    state: Arc<(Mutex<BridgeState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    last_sent: Option<PathBuf>,
}

impl NvimBridge {
    /// Connects to an existing `--nvim-server` socket, or (when `spawn_tmux_pane` is true and
    /// `$TMUX` is set) splits a right-hand `nvim --listen <sock>` pane in the current tmux window.
    pub(crate) fn start(
        external_socket: Option<PathBuf>,
        spawn_tmux_pane: bool,
        nvim_args: &[String],
        initial_file: Option<&Path>,
    ) -> Result<Option<Self>, String> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let preview_dir = std::env::temp_dir().join(format!(
            "tx-harness-preview-{}-{stamp}",
            std::process::id()
        ));

        let (socket, spawned_by_us) = if let Some(socket) = external_socket {
            fs::create_dir_all(&preview_dir).map_err(|error| error.to_string())?;
            (socket, false)
        } else if spawn_tmux_pane && std::env::var_os("TMUX").is_some() {
            fs::create_dir_all(&preview_dir).map_err(|error| error.to_string())?;
            let socket = preview_dir.join("nvim.sock");
            let mut command = Command::new("tmux");
            command.args(["split-window", "-h", "-d", "-l", "48%", "--", "nvim", "--listen"]);
            command.arg(&socket);
            command.arg("-R");
            for arg in nvim_args {
                command.arg(arg);
            }
            if let Some(file) = initial_file {
                command.arg(file);
            }
            let status = command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|error| format!("tmux split-window failed: {error}"))?;
            if !status.success() {
                let _ = fs::remove_dir_all(&preview_dir);
                return Err("tmux split-window for nvim preview exited non-zero".to_owned());
            }
            (socket, true)
        } else {
            return Ok(None);
        };

        let state = Arc::new((Mutex::new(BridgeState::default()), Condvar::new()));
        let worker_state = Arc::clone(&state);
        let worker_socket = socket.clone();
        let worker = thread::spawn(move || {
            nvim_worker_loop(&worker_socket, &worker_state);
        });

        Ok(Some(Self {
            socket,
            spawned_by_us,
            preview_dir,
            state,
            worker: Some(worker),
            last_sent: initial_file.map(Path::to_path_buf),
        }))
    }

    /// Writes generated preview markdown to a readable filename inside the temporary preview dir.
    pub(crate) fn write_preview_file(&self, filename: &str, markdown: &str) -> Option<PathBuf> {
        let path = self.preview_dir.join(filename);
        fs::write(&path, markdown).ok()?;
        Some(path)
    }

    /// Schedules Neovim to open `path` read-only (`silent! view!`). Rapid calls coalesce so only
    /// the newest path is sent. Pass `force: true` when the file content at the same path changed.
    pub(crate) fn show_file(&mut self, path: &Path, force: bool) {
        if !force && self.last_sent.as_deref() == Some(path) {
            return;
        }
        self.last_sent = Some(path.to_path_buf());
        let (lock, condvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.pending = Some(path.to_path_buf());
            condvar.notify_one();
        }
    }
}

impl Drop for NvimBridge {
    fn drop(&mut self) {
        {
            let (lock, condvar) = &*self.state;
            if let Ok(mut guard) = lock.lock() {
                guard.shutdown = true;
                condvar.notify_one();
            }
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if self.spawned_by_us && self.socket.exists() {
            let _ = Command::new("nvim")
                .arg("--server")
                .arg(&self.socket)
                .args(["--remote-expr", "execute('qa!')"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.preview_dir);
    }
}

fn nvim_worker_loop(socket: &Path, state: &(Mutex<BridgeState>, Condvar)) {
    let (lock, condvar) = state;
    loop {
        let next_path = {
            let Ok(mut guard) = lock.lock() else {
                return;
            };
            while guard.pending.is_none() && !guard.shutdown {
                guard = match condvar.wait(guard) {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
            }
            if guard.shutdown {
                return;
            }
            guard.pending.take()
        };
        let Some(path) = next_path else {
            continue;
        };

        // Wait briefly for a freshly spawned nvim socket to appear.
        for _ in 0..40 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if !socket.exists() {
            continue;
        }

        let escaped = path.to_string_lossy().replace('\'', "''");
        let expression = format!("execute('silent! view! ' . fnameescape('{escaped}'))");
        let _ = Command::new("nvim")
            .arg("--server")
            .arg(socket)
            .args(["--remote-expr", &expression])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_frontmatter_headings_bullets_and_inline_code() {
        let sample = "\
---
name: tx-artifacts
description: Artifacts
---
# Artifacts

Use `tx artifact create` to **save** files:
- Create once
- Modify in place
";
        let rendered = render_markdown(sample);
        let plain: Vec<String> = rendered
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(plain[0], "---");
        assert_eq!(plain[1], "name: tx-artifacts");
        assert!(plain.iter().any(|line| line == "Artifacts"));
        assert!(plain.iter().any(|line| line == "• Create once"));
        assert!(plain.iter().any(|line| line.contains("tx artifact create")));
    }
}
