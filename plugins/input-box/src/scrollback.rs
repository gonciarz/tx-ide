//! In-process scrollback recorder thread (replaces `scrollback.py`).
//!
//! Polls the target inline agent's tmux pane every 300 ms, capturing scrolled-off lines
//! atomically with `history_size` in a single tmux command, prepending full SGR color state per
//! line, and emitting `Reset` whenever the pane's width changes (after settling) or its history is
//! cleared/reprinted.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use crate::ansi::{SgrState, strip_ansi};
use crate::tmux_cmd::TmuxServer;

const POLL_INTERVAL: Duration = Duration::from_millis(300);
const SETTLE_DURATION: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum ScrollbackEvent {
    Reset,
    Lines(Vec<String>),
    PaneGone,
}

pub fn spawn(
    outer_server: TmuxServer,
    outer_pane: String,
    sender: Sender<ScrollbackEvent>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut recorder = Recorder::new(outer_server, outer_pane, sender);
        while !stop.load(Ordering::Relaxed) {
            if !recorder.poll() {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
    })
}

struct Recorder {
    server: TmuxServer,
    pane: String,
    sender: Sender<ScrollbackEvent>,
    state: SgrState,
    recorded: usize,
    last_line: Option<String>,
    width: Option<usize>,
    settling_since: Option<Instant>,
    settling_size: Option<usize>,
}

impl Recorder {
    fn new(server: TmuxServer, pane: String, sender: Sender<ScrollbackEvent>) -> Self {
        Self {
            server,
            pane,
            sender,
            state: SgrState::default(),
            recorded: 0,
            last_line: None,
            width: None,
            settling_since: None,
            settling_size: None,
        }
    }

    /// Reads `#{history_size}` and the lines from `first` to `-1` in a single tmux command so no
    /// output lands between the two.
    fn snapshot(&self, first: &str) -> Option<(usize, Vec<String>)> {
        let raw = self.server.output(&[
            "display",
            "-p",
            "-t",
            &self.pane,
            "#{history_size}",
            ";",
            "capture-pane",
            "-p",
            "-e",
            "-N",
            "-t",
            &self.pane,
            "-S",
            first,
            "-E",
            "-1",
        ])?;
        let mut split: Vec<&str> = raw.split('\n').collect();
        if split.last() == Some(&"") {
            split.pop();
        }
        let head = split.first()?;
        let history = head.trim().parse::<usize>().ok()?;
        if history == 0 {
            return Some((0, Vec::new()));
        }
        let lines = split[1..].iter().map(|line| (*line).to_owned()).collect();
        Some((history, lines))
    }

    fn emit(&mut self, lines: &[String]) -> bool {
        if lines.is_empty() {
            return true;
        }
        let mut formatted = Vec::with_capacity(lines.len());
        for line in lines {
            let prefix = self.state.prefix();
            formatted.push(format!("{prefix}{line}\x1b[0m"));
            self.state.apply_line(line);
        }
        self.sender.send(ScrollbackEvent::Lines(formatted)).is_ok()
    }

    fn record_all(&mut self, reset: bool) -> bool {
        if reset && self.sender.send(ScrollbackEvent::Reset).is_err() {
            return false;
        }
        self.state.clear();
        let Some((history, lines)) = self.snapshot("-") else {
            return true;
        };
        self.recorded = history;
        if !self.emit(&lines) {
            return false;
        }
        self.last_line = lines.last().map(|line| strip_ansi(line));
        true
    }

    fn poll(&mut self) -> bool {
        let Some(metrics) = self.server.output(&[
            "display",
            "-p",
            "-t",
            &self.pane,
            "#{history_size} #{pane_width}",
        ]) else {
            let _ = self.sender.send(ScrollbackEvent::PaneGone);
            return false;
        };
        let mut parts = metrics.split_whitespace();
        let (Some(history_str), Some(width_str)) = (parts.next(), parts.next()) else {
            return true;
        };
        let (Ok(history), Ok(width)) = (history_str.parse::<usize>(), width_str.parse::<usize>())
        else {
            return true;
        };

        if self.width.is_none() {
            self.width = Some(width);
            return self.record_all(false);
        }
        let now = Instant::now();
        if self.width != Some(width) {
            self.width = Some(width);
            self.settling_since = Some(now);
            self.settling_size = Some(history);
            return true;
        }
        if let Some(since) = self.settling_since {
            if self.settling_size != Some(history) {
                self.settling_since = Some(now);
                self.settling_size = Some(history);
            } else if now.duration_since(since) >= SETTLE_DURATION {
                self.settling_since = None;
                return self.record_all(true);
            }
            return true;
        }
        if self.recorded == 0 {
            if history > 0 {
                return self.record_all(false);
            }
            return true;
        }
        if history < self.recorded {
            return self.record_all(true);
        }

        let start = (self.recorded as isize) - (history as isize) - 1;
        let Some((now_history, lines)) = self.snapshot(&start.to_string()) else {
            return true;
        };
        if now_history != history {
            return true;
        }
        let first_plain = lines.first().map(|line| strip_ansi(line));
        if first_plain != self.last_line {
            return self.record_all(true);
        }
        if lines.len() > 1 {
            if !self.emit(&lines[1..]) {
                return false;
            }
            self.recorded = history;
            self.last_line = lines.last().map(|line| strip_ansi(line));
        }
        true
    }
}
