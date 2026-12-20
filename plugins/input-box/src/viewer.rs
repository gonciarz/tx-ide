//! Local instant-scroll conversation viewport (Rust port of `viewer.py`).
//!
//! Stacks in-process scrollback history with the live agent pane above its own input area,
//! handles top-box message pinning, `Left`/`Right` message stepping with timestamps, background
//! work counters, bidirectional draft sync, floating pills, and local click-to-open links.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};

use regex::Regex;
use tx_core::CoreConfig;

use crate::ansi::{
    CLOSE_HYPERLINK, SgrState, display_width, fit, format_hm, format_sent_time, link_at, plain,
    unwrap_input,
};
use crate::editor::SENT_KEY;
use crate::launch::COMPOSER_PANE_OPTION;
use crate::metadata::{self, MetadataEvent, MetadataOptions};
use crate::profile::EngineProfile;
use crate::scrollback::{self, ScrollbackEvent};
use crate::terminal::{RawTerminal, SignalPipe, poll_readable, read_fd, terminal_size};
use crate::tmux_cmd::TmuxServer;

const FRAME_MILLIS: libc::c_int = 50;
const WHEEL_LINES: usize = 3;
const PILL_ANSI: &str = "\x1b[0;48;5;238;38;5;252m";
const PILL_URGENT_ANSI: &str = "\x1b[0;48;5;214;38;5;16;1m";
const CLEAR_RETRY_SECONDS: f64 = 2.0;
const DRAFT_STABLE_SECONDS: f64 = 0.4;
const EMPTY_STABLE_SECONDS: f64 = 1.0;
const OPENED_PILL_SECONDS: f64 = 2.0;
const BACKGROUND_STALE_SECONDS: f64 = 30.0;
const MAX_STICKY_ROWS: usize = 2;

pub struct ViewerConfig {
    pub core_config: CoreConfig,
    pub outer_socket: String,
    pub session_id: String,
    pub raw_window: String,
    pub raw_pane: String,
    pub agent_id: String,
    pub engine: String,
    pub plugin_data_dir: PathBuf,
    pub message_times: bool,
    pub background_tasks: bool,
    pub sticky_message: bool,
}

pub fn run(config: ViewerConfig) -> Result<i32, String> {
    let view_dir = config.plugin_data_dir.join("views").join(&config.agent_id);
    let _ = fs::create_dir_all(&view_dir);
    let crash_log = view_dir.join("crash.log");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_inner(config)));
    match result {
        Ok(outcome) => {
            if let Err(error) = &outcome {
                append_crash_log(&crash_log, error);
            }
            outcome
        }
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "viewer panicked".to_owned());
            append_crash_log(&crash_log, &message);
            Err(message)
        }
    }
}

fn append_crash_log(path: &PathBuf, message: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{:.0} {message}", tx_core::events::now());
    }
}

fn run_inner(config: ViewerConfig) -> Result<i32, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (scroll_tx, scroll_rx) = mpsc::channel();
    let (meta_tx, meta_rx) = mpsc::channel();

    let outer_server = TmuxServer::by_path(&config.outer_socket);
    let _scroll_thread = scrollback::spawn(
        outer_server.clone(),
        config.raw_pane.clone(),
        scroll_tx,
        Arc::clone(&stop),
    );
    let _meta_thread = metadata::spawn(
        config.core_config.clone(),
        outer_server,
        config.raw_pane.clone(),
        config.agent_id.clone(),
        MetadataOptions {
            message_times: config.message_times,
            background_tasks: config.background_tasks,
        },
        meta_tx,
        Arc::clone(&stop),
    );

    let mut viewer = Viewer::new(config, scroll_rx, meta_rx);

    let _raw = RawTerminal::enter(libc::STDIN_FILENO)
        .map_err(|error| format!("enter raw mode: {error}"))?;
    let signals = SignalPipe::install(&[libc::SIGWINCH])
        .map_err(|error| format!("install signal pipe: {error}"))?;

    let mut stdout = io::stdout();
    let _ = stdout.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h");
    let _ = stdout.flush();

    let mut page = 20_usize;
    let mut read_buffer = [0_u8; 4096];
    let fds = [libc::STDIN_FILENO, signals.read_fd()];

    loop {
        let ready = poll_readable(&fds, FRAME_MILLIS);
        if ready[1] {
            let _ = signals.drain();
            viewer.resized = true;
        }
        if ready[0] {
            match read_fd(libc::STDIN_FILENO, &mut read_buffer) {
                Ok(0) => break,
                Ok(count) => viewer.handle_input(&read_buffer[..count], page),
                Err(_) => break,
            }
        }
        if !viewer.drain_scrollback() {
            break;
        }
        viewer.drain_metadata();
        viewer.update_background_label();
        let Some(drawn_page) = viewer.draw(&mut stdout) else {
            break;
        };
        page = drawn_page;
    }

    stop.store(true, Ordering::Relaxed);
    let _ = stdout.write_all(b"\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l");
    let _ = stdout.flush();
    if viewer.pane_gone {
        viewer.close_box_window();
    }
    Ok(0)
}

type SentLookupKey = (usize, usize, usize, usize);
type SentLookupCache = (SentLookupKey, Option<f64>);

struct Viewer {
    server: TmuxServer,
    session_id: String,
    raw_window: String,
    raw_pane: String,
    own_pane: String,
    profile: EngineProfile,
    box_top_regex: Regex,
    placeholder_regex: Regex,
    mouse_regex: Regex,
    pulled_path: PathBuf,
    background_enabled: bool,
    sticky_message: bool,
    scroll_rx: Receiver<ScrollbackEvent>,
    meta_rx: Receiver<MetadataEvent>,
    last_raw_size: Option<(usize, usize)>,
    pane_gone: bool,

    status: Option<String>,
    footer_status: String,
    transcript_status: String,
    pull_pending: bool,
    cleared_at: f64,
    empty_since: Option<f64>,
    candidate: Option<String>,
    candidate_since: f64,
    stale_published: Option<bool>,
    pull_armed: bool,
    retry_clear_until: f64,

    history: Vec<String>,
    history_messages: Vec<usize>,
    message_label: Option<String>,
    sent_times: Vec<(f64, String)>,
    sent_lookup: Option<SentLookupCache>,
    background: Option<(usize, usize)>,
    background_updated_at: f64,
    background_label: Option<String>,

    offset: usize,
    anchor: Option<usize>,
    jump: i8,
    held: Option<usize>,
    frame_top: usize,
    seen: Option<(usize, Vec<String>)>,
    opened: Option<(String, f64)>,
    total: usize,
    previous_frame: Vec<String>,
    frame_lines: Vec<String>,
    frame_width: usize,
    resized: bool,
    box_above: bool,

    pinned_text: Option<String>,
    pinning: bool,
    latest_text: Option<String>,
    sent: bool,
}

impl Viewer {
    fn new(
        config: ViewerConfig,
        scroll_rx: Receiver<ScrollbackEvent>,
        meta_rx: Receiver<MetadataEvent>,
    ) -> Self {
        let pulled_path = config
            .plugin_data_dir
            .join("views")
            .join(&config.agent_id)
            .join("pulled.txt");
        Self {
            server: TmuxServer::by_path(&config.outer_socket),
            session_id: config.session_id,
            raw_window: config.raw_window,
            raw_pane: config.raw_pane,
            own_pane: std::env::var("TMUX_PANE").unwrap_or_default(),
            profile: EngineProfile::for_engine(&config.engine),
            box_top_regex: Regex::new(r"^─{5}").expect("box_top regex"),
            placeholder_regex: Regex::new(r"\[(Pasted text|Image)[^\]]*\]")
                .expect("placeholder regex"),
            mouse_regex: Regex::new(r"^\x1b\[<(\d+);(\d+);(\d+)([Mm])").expect("mouse regex"),
            pulled_path,
            background_enabled: config.background_tasks,
            sticky_message: config.sticky_message,
            scroll_rx,
            meta_rx,
            last_raw_size: None,
            pane_gone: false,
            status: None,
            footer_status: String::new(),
            transcript_status: String::new(),
            pull_pending: false,
            cleared_at: 0.0,
            empty_since: None,
            candidate: None,
            candidate_since: 0.0,
            stale_published: None,
            pull_armed: false,
            retry_clear_until: 0.0,
            history: Vec::new(),
            history_messages: Vec::new(),
            message_label: None,
            sent_times: Vec::new(),
            sent_lookup: None,
            background: None,
            background_updated_at: tx_core::events::now(),
            background_label: None,
            offset: 0,
            anchor: None,
            jump: 0,
            held: None,
            frame_top: 0,
            seen: None,
            opened: None,
            total: 0,
            previous_frame: Vec::new(),
            frame_lines: Vec::new(),
            frame_width: 80,
            resized: true,
            box_above: false,
            pinned_text: None,
            pinning: false,
            latest_text: None,
            sent: true,
        }
    }

    fn drain_scrollback(&mut self) -> bool {
        while let Ok(event) = self.scroll_rx.try_recv() {
            match event {
                ScrollbackEvent::Reset => {
                    self.history.clear();
                    self.history_messages.clear();
                    self.anchor = None;
                }
                ScrollbackEvent::Lines(lines) => {
                    for line in lines {
                        if self.is_message(&line) {
                            self.history_messages.push(self.history.len());
                        }
                        self.history.push(line);
                    }
                }
                ScrollbackEvent::PaneGone => {
                    self.pane_gone = true;
                    return false;
                }
            }
        }
        true
    }

    fn close_box_window(&self) {
        if !self.own_pane.is_empty() {
            let _ = self.server.status(&["kill-window", "-t", &self.own_pane]);
        }
    }

    fn drain_metadata(&mut self) {
        while let Ok(event) = self.meta_rx.try_recv() {
            match event {
                MetadataEvent::SentMessage { epoch, first_line } => {
                    self.sent_times.push((epoch, first_line));
                }
                MetadataEvent::BackgroundCount {
                    agents,
                    shells,
                    updated_at,
                } => {
                    self.background = Some((agents, shells));
                    self.background_updated_at = updated_at;
                }
                MetadataEvent::ModelStatus(status) => {
                    self.transcript_status = status;
                    self.sync_status();
                }
            }
        }
    }

    fn update_background_label(&mut self) {
        if !self.background_enabled {
            return;
        }
        let now = tx_core::events::now();
        let stale = now - self.background_updated_at > BACKGROUND_STALE_SECONDS;
        let label = match self.background {
            None => {
                if stale {
                    "background work unknown".to_owned()
                } else {
                    String::new()
                }
            }
            Some((agents, shells)) => {
                let mut parts = Vec::new();
                if agents > 0 {
                    parts.push(format!(
                        "{agents} agent{}",
                        if agents > 1 { "s" } else { "" }
                    ));
                }
                if shells > 0 {
                    parts.push(format!(
                        "{shells} shell{}",
                        if shells > 1 { "s" } else { "" }
                    ));
                }
                let work = parts.join(" - ");
                if !work.is_empty() && stale {
                    format!("{work} at {}", format_hm(self.background_updated_at))
                } else {
                    work
                }
            }
        };
        if self.background_label.as_deref() != Some(&label) {
            self.background_label = Some(label.clone());
            let _ =
                self.server
                    .status(&["set", "-w", "-t", &self.own_pane, "@tx_background", &label]);
        }
    }

    fn sent_at(&self, messages: &[usize], lines: &[String], number: usize) -> Option<f64> {
        let prompt_len = self.profile.input_prompt.chars().count() + 1;
        let mut position = 0_usize;
        let mut sent = None;
        for &index in &messages[..number] {
            let line_plain = plain(&lines[index]);
            let shown: String = line_plain
                .chars()
                .skip(prompt_len)
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let later = (position..self.sent_times.len())
                .find(|&at| self.sent_times[at].1.starts_with(&shown));
            let matched = if let Some(at) = later {
                position = at + 1;
                Some(at)
            } else {
                (0..position)
                    .rev()
                    .find(|&at| self.sent_times[at].1.starts_with(&shown))
            };
            sent = matched.map(|at| self.sent_times[at].0);
        }
        sent
    }

    fn live_screen(&mut self) -> Option<(Vec<String>, bool, bool)> {
        let captured =
            self.server
                .output(&["capture-pane", "-p", "-e", "-N", "-t", &self.raw_pane])?;
        let mut raw_lines: Vec<&str> = captured.split('\n').collect();
        if raw_lines.last() == Some(&"") {
            raw_lines.pop();
        }
        let mut state = SgrState::default();
        let mut rows = Vec::with_capacity(raw_lines.len());
        for line in raw_lines {
            rows.push(format!("{}{line}", state.prefix()));
            state.apply_line(line);
        }
        let texts: Vec<String> = rows.iter().map(|row| plain(row)).collect();

        let meta_raw = self.server.output(&[
            "display",
            "-p",
            "-t",
            &self.raw_pane,
            "#{cursor_x}\t#{cursor_y}\t#{pane_width}\t#{window_active}\t#{@tx_pull_until}",
        ])?;
        let meta_parts: Vec<&str> = meta_raw.trim_end_matches('\n').split('\t').collect();
        let cursor_x = meta_parts
            .first()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let cursor_y = meta_parts
            .get(1)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let width = meta_parts
            .get(2)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(80);
        let direct = meta_parts
            .get(3)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            != 0;
        let pull_until = meta_parts
            .get(4)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0);

        self.pull_armed = tx_core::events::now() < pull_until;

        if texts.len() >= 2 {
            for top in (0..=texts.len() - 2).rev() {
                if self.box_top_regex.is_match(&texts[top])
                    && texts[top + 1].starts_with(self.profile.input_prompt)
                {
                    let below = &texts[top..];
                    let expected_x = self.profile.input_prompt.chars().count() + 1;
                    let typed = (cursor_x, cursor_y) != (expected_x, top + 1);
                    let worth = typed
                        || below
                            .iter()
                            .any(|text| self.profile.hidden_markers.is_match(text));
                    let footer = below.get(2..).unwrap_or(&[]).join("\n");
                    self.publish_status(&footer);
                    if self.profile.clear_input_key.is_some() {
                        self.follow_draft(typed, direct, &texts[top + 1..], width);
                    }
                    let mut live = rows[..top].to_vec();
                    while live.last().is_some_and(|line| plain(line).is_empty()) {
                        live.pop();
                    }
                    return Some((live, worth, false));
                }
            }
        }
        Some((rows, false, true))
    }

    fn follow_draft(&mut self, typed: bool, direct: bool, rows: &[String], width: usize) {
        let now = tx_core::events::now();
        let stale = self.pull_pending && typed;
        if self.stale_published != Some(stale) {
            self.stale_published = Some(stale);
            let _ = self.server.status(&[
                "set",
                "-t",
                &self.session_id,
                "@tx_engine_stale",
                if stale { "1" } else { "0" },
            ]);
        }
        if !typed {
            self.candidate = None;
            let empty_since = *self.empty_since.get_or_insert(now);
            if now - empty_since >= EMPTY_STABLE_SECONDS {
                self.pull_pending = false;
            }
            return;
        }
        self.empty_since = None;
        if self.pull_pending {
            if now < self.retry_clear_until && now - self.cleared_at > CLEAR_RETRY_SECONDS {
                self.clear_engine_input();
            }
            return;
        }
        if direct || !self.pull_armed {
            return;
        }
        let mut input_rows = Vec::new();
        for row in rows {
            if self.box_top_regex.is_match(row) {
                break;
            }
            input_rows.push(row.clone());
        }
        let draft = unwrap_input(&input_rows, self.profile.input_prompt, width);
        if draft.trim().is_empty() {
            return;
        }
        if self.candidate.as_deref() != Some(&draft) {
            self.candidate = Some(draft);
            self.candidate_since = now;
        } else if now - self.candidate_since >= DRAFT_STABLE_SECONDS {
            self.candidate = None;
            self.pull_draft(&draft);
        }
    }

    fn pull_draft(&mut self, draft: &str) {
        if self.placeholder_regex.is_match(draft) {
            return;
        }
        let _ = self
            .server
            .status(&["set", "-u", "-t", &self.session_id, "@tx_pull_until"]);
        self.pull_armed = false;
        self.retry_clear_until = tx_core::events::now() + 2.0 * CLEAR_RETRY_SECONDS + 1.0;
        let _ = fs::write(&self.pulled_path, draft);
        self.pull_pending = true;
        self.signal_other_panes(libc::SIGUSR1);
        self.clear_engine_input();
    }

    fn clear_engine_input(&mut self) {
        if let Some(clear_key) = self.profile.clear_input_key {
            let _ = self
                .server
                .status(&["send-keys", "-t", &self.raw_pane, clear_key]);
            self.cleared_at = tx_core::events::now();
        }
    }

    fn signal_other_panes(&self, signal_number: libc::c_int) {
        let output = self.server.output_lossy(&[
            "list-panes",
            "-t",
            &self.own_pane,
            "-F",
            "#{pane_id} #{pane_pid}",
        ]);
        for line in output.lines() {
            let mut parts = line.split_whitespace();
            let (Some(pane_id), Some(pid_str)) = (parts.next(), parts.next()) else {
                continue;
            };
            if pane_id != self.own_pane
                && let Ok(pid) = pid_str.parse::<libc::pid_t>()
            {
                unsafe {
                    libc::kill(pid, signal_number);
                }
            }
        }
    }

    fn publish_status(&mut self, footer: &str) {
        self.footer_status = if let Some(captures) = self.profile.status_pattern.captures(footer) {
            let mut parts = Vec::new();
            if let Some(model) = captures.name("model") {
                parts.push(model.as_str().trim().to_owned());
            }
            if let Some(context) = captures.name("context") {
                parts.push(context.as_str().to_owned());
            }
            parts.join(" - ")
        } else {
            String::new()
        };
        self.sync_status();
    }

    fn sync_status(&mut self) {
        let status = if !self.footer_status.is_empty() {
            self.footer_status.clone()
        } else {
            self.transcript_status.clone()
        };
        if self.status.as_deref() == Some(&status) {
            return;
        }
        self.status = Some(status.clone());
        let _ = self
            .server
            .status(&["set", "-t", &self.session_id, "@tx_status", &status]);
        self.signal_other_panes(libc::SIGWINCH);
    }

    fn compose(&mut self) -> Option<(Vec<String>, bool, bool)> {
        let (live, worth, waiting) = self.live_screen()?;
        let tail_start = self.history.len().saturating_sub(60);
        let history_texts: Vec<String> = self.history[tail_start..]
            .iter()
            .map(|line| plain(line))
            .collect();
        let live_texts: Vec<String> = live.iter().map(|line| plain(line)).collect();
        let mut overlap = 0;
        let max_overlap = history_texts.len().min(live_texts.len());
        for size in (1..=max_overlap).rev() {
            if history_texts[history_texts.len() - size..] == live_texts[..size] {
                overlap = size;
                break;
            }
        }
        let mut combined = Vec::with_capacity(self.history.len() + live.len() - overlap);
        combined.extend(self.history.iter().cloned());
        combined.extend(live.into_iter().skip(overlap));
        Some((combined, worth, waiting))
    }

    fn handle_input(&mut self, data: &[u8], page: usize) {
        self.anchor = None;
        let offset_before = self.offset;
        let mut index = 0;
        let sent_bytes = SENT_KEY.as_bytes();

        while index < data.len() {
            let rest = &data[index..];
            if rest.starts_with(b"\x1b[<")
                && let Ok(rest_str) = std::str::from_utf8(rest)
                && let Some(captures) = self.mouse_regex.captures(rest_str)
            {
                let button = captures[1].parse::<u32>().unwrap_or(999);
                let col = captures[2].parse::<usize>().unwrap_or(1);
                let row = captures[3].parse::<usize>().unwrap_or(1);
                let kind = &captures[4];
                if button == 0 && kind == "M" {
                    self.open_link(row.saturating_sub(1), col.saturating_sub(1));
                    self.refocus_composer();
                } else if button == 64 {
                    self.offset = self.offset.saturating_add(WHEEL_LINES);
                } else if button == 65 {
                    self.offset = self.offset.saturating_sub(WHEEL_LINES);
                }
                index += captures.get(0).expect("full match").end();
                continue;
            }
            if rest.starts_with(sent_bytes) {
                self.offset = 0;
                self.held = None;
                self.sent = true;
                index += sent_bytes.len();
                continue;
            }
            if rest[0] == 0x07 || rest[0] == 0x0e {
                self.jump = if rest[0] == 0x07 { -1 } else { 1 };
                index += 1;
                continue;
            }
            let half = page / 2;
            if let Some((consumed, delta)) = [
                (b"\x1b[5~".as_slice(), page as isize),
                (b"\x1b[6~".as_slice(), -(page as isize)),
                (b"\x15".as_slice(), half as isize),
                (b"\x04".as_slice(), -(half as isize)),
            ]
            .into_iter()
            .find_map(|(sequence, delta)| {
                rest.starts_with(sequence)
                    .then_some((sequence.len(), delta))
            }) {
                if delta >= 0 {
                    self.offset = self.offset.saturating_add(delta as usize);
                } else {
                    self.offset = self.offset.saturating_sub(delta.unsigned_abs());
                }
                index += consumed;
                continue;
            }
            if let Some(consumed) = [
                b"\x1b[1;5F".as_slice(),
                b"\x1b[F".as_slice(),
                b"\x1b[4~".as_slice(),
                b"\x1bOF".as_slice(),
            ]
            .into_iter()
            .find_map(|sequence| rest.starts_with(sequence).then_some(sequence.len()))
            {
                self.offset = 0;
                self.pinning = false;
                self.held = None;
                index += consumed;
                continue;
            }
            index += 1;
        }

        if self.offset != offset_before {
            self.pinning = false;
            self.held = None;
        }
        if self.jump != 0 {
            self.pinning = false;
        }
    }

    fn open_link(&mut self, row: usize, column: usize) {
        if row >= self.frame_lines.len() {
            return;
        }
        if let Some(url) = link_at(&self.frame_lines, row, column, self.frame_width) {
            let opener = std::env::var("TX_OPEN").unwrap_or_else(|_| {
                if cfg!(target_os = "macos") {
                    "open".to_owned()
                } else {
                    "xdg-open".to_owned()
                }
            });
            let _ = Command::new(opener)
                .arg(&url)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            self.opened = Some((url, tx_core::events::now()));
        }
    }

    fn is_message(&self, line: &str) -> bool {
        self.profile.is_user_message(line, &plain(line))
    }

    fn messages(&self, lines: &[String]) -> Vec<usize> {
        let mut all = self.history_messages.clone();
        for (index, line) in lines.iter().enumerate().skip(self.history.len()) {
            if self.is_message(line) {
                all.push(index);
            }
        }
        all
    }

    fn message_from(&self, messages: &[usize], direction: i8) -> Option<usize> {
        if direction < 0 {
            messages
                .iter()
                .copied()
                .rfind(|&index| index < self.frame_top)
        } else {
            messages
                .iter()
                .copied()
                .find(|&index| index > self.frame_top)
        }
    }

    fn publish_message_label(&mut self, messages: &[usize], lines: &[String]) {
        let current = messages
            .iter()
            .filter(|&&index| index <= self.frame_top)
            .count();
        let mut label = if !messages.is_empty() {
            format!("{current}/{}", messages.len())
        } else {
            String::new()
        };
        let mut sent = None;
        if !label.is_empty() && current > 0 {
            let key = (
                current,
                messages.len(),
                self.history.len(),
                self.sent_times.len(),
            );
            if self.sent_lookup.map(|(cached, _)| cached) != Some(key) {
                let found = self.sent_at(messages, lines, current);
                self.sent_lookup = Some((key, found));
            }
            sent = self.sent_lookup.and_then(|(_, value)| value);
        }
        if let Some(sent_epoch) = sent {
            let formatted = format_sent_time(sent_epoch, tx_core::events::now());
            if !formatted.is_empty() {
                label.push(' ');
                label.push_str(&formatted);
            }
        }
        if self.message_label.as_deref() != Some(&label) {
            self.message_label = Some(label.clone());
            let _ = self
                .server
                .status(&["set", "-w", "-t", &self.own_pane, "@tx_message", &label]);
        }
    }

    fn pills(
        &mut self,
        lines: &[String],
        worth: bool,
        waiting: bool,
    ) -> Vec<(&'static str, String)> {
        let mut pills = Vec::new();
        if let Some((url, when)) = &self.opened
            && tx_core::events::now() - *when < OPENED_PILL_SECONDS
        {
            let truncated: String = url.chars().take(40).collect();
            let ellipsis = if url.chars().count() > 40 { "…" } else { "" };
            pills.push((PILL_ANSI, format!(" ↗ opened {truncated}{ellipsis} ")));
        }
        if waiting {
            pills.push((
                PILL_URGENT_ANSI,
                " ● waiting for your answer · ctrl-] ".to_owned(),
            ));
        }
        if self.offset > 0 {
            let live_slice = &lines[self.history.len().min(lines.len())..];
            let keep = live_slice.len().saturating_sub(2);
            let snapshot = (
                self.history.len(),
                live_slice[..keep]
                    .iter()
                    .map(|line| plain(line))
                    .collect::<Vec<_>>(),
            );
            if self.seen.is_none() {
                self.seen = Some(snapshot.clone());
            }
            if self.seen.as_ref() != Some(&snapshot) {
                pills.push((PILL_ANSI, " ↓ new output · ^F ".to_owned()));
            }
        } else {
            self.seen = None;
        }
        if worth {
            pills.push((PILL_ANSI, " ▼ more below · ctrl-] ".to_owned()));
        }
        pills
    }

    fn refocus_composer(&self) {
        if let Some(composer_pane) = self
            .server
            .output(&[
                "show-options",
                "-vqt",
                &self.session_id,
                COMPOSER_PANE_OPTION,
            ])
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            let _ = self.server.status(&["select-pane", "-t", &composer_pane]);
        }
    }

    fn sync_raw_window_size(&mut self) {
        let Some(info) = self.server.output(&[
            "display",
            "-p",
            "-t",
            &self.own_pane,
            "#{window_width}\t#{window_height}\t#{pane_at_top}\t#{window_active}",
        ]) else {
            return;
        };
        let parts: Vec<&str> = info.trim().split('\t').collect();
        if let [width_str, height_str, at_top, active] = parts.as_slice() {
            self.box_above = *at_top == "0";
            if *active == "1"
                && let (Ok(width), Ok(height)) =
                    (width_str.parse::<usize>(), height_str.parse::<usize>())
            {
                let target_size = (width, height.saturating_sub(1).max(1));
                if self.last_raw_size != Some(target_size) {
                    self.last_raw_size = Some(target_size);
                    let _ = self.server.status(&[
                        "resize-window",
                        "-t",
                        &self.raw_window,
                        "-x",
                        &target_size.0.to_string(),
                        "-y",
                        &target_size.1.to_string(),
                    ]);
                }
            }
        }
    }

    fn draw(&mut self, stdout: &mut io::Stdout) -> Option<usize> {
        let (width, height) = terminal_size();
        if height < 1 {
            return Some(1);
        }
        if self.resized {
            self.sync_raw_window_size();
        }
        let Some((lines, worth, waiting)) = self.compose() else {
            self.pane_gone = true;
            return None;
        };
        let messages = self.messages(&lines);
        let latest = messages
            .last()
            .copied()
            .map(|index| (index, plain(&lines[index])));

        if self.jump != 0 {
            let target = self.message_from(&messages, self.jump);
            self.held = None;
            match target {
                None => {
                    if self.jump < 0 {
                        self.held = Some(0);
                        self.offset = 0;
                    } else {
                        self.held = None;
                        self.offset = 0;
                    }
                }
                Some(target_index) => {
                    if self.box_above
                        && latest
                            .as_ref()
                            .is_some_and(|(latest_index, _)| *latest_index == target_index)
                        && lines.len().saturating_sub(target_index) <= height
                    {
                        self.pinned_text = latest.as_ref().map(|(_, text)| text.clone());
                        self.pinning = true;
                    } else {
                        self.held = Some(target_index);
                    }
                }
            }
            self.anchor = None;
            self.jump = 0;
        }

        if let Some((_, latest_text)) = &latest
            && self.latest_text.as_deref() != Some(latest_text)
        {
            self.latest_text = Some(latest_text.clone());
            if self.sent {
                self.pinned_text = Some(latest_text.clone());
                self.pinning = true;
                self.sent = false;
            }
        }

        let mut pinned = if self.box_above && self.pinning {
            self.pinned_text.as_deref().and_then(|target_text| {
                messages
                    .iter()
                    .copied()
                    .rfind(|&index| plain(&lines[index]) == target_text)
            })
        } else {
            None
        };
        if let Some(pinned_index) = pinned
            && lines.len().saturating_sub(pinned_index) > height
        {
            pinned = None;
            self.offset = 0;
        }

        let top_line = pinned.or(self.held);
        if let Some(top) = top_line {
            self.offset = lines.len().saturating_sub(top + height);
            self.anchor = None;
        } else if self.offset > 0 {
            if let Some(anchor) = self.anchor {
                if anchor < self.history.len() {
                    self.offset = lines.len().saturating_sub(anchor + height);
                } else if lines.len() > self.total {
                    self.offset = self.offset.saturating_add(lines.len() - self.total);
                }
            } else if lines.len() > self.total {
                self.offset = self.offset.saturating_add(lines.len() - self.total);
            }
        }
        self.total = lines.len();
        self.offset = self.offset.min(lines.len().saturating_sub(height));
        let end = lines.len().saturating_sub(self.offset);
        self.anchor = if self.offset > 0 && top_line.is_none() {
            Some(end.saturating_sub(height))
        } else {
            None
        };
        self.frame_top = top_line.unwrap_or_else(|| end.saturating_sub(height));
        self.publish_message_label(&messages, &lines);

        let mut sticky_rows = 0_usize;
        let mut frame: Vec<String> = if let Some(top) = top_line {
            let display_top = message_block_start(&lines, top);
            let slice_end = (display_top + height).min(lines.len());
            let mut built: Vec<String> = lines[display_top..slice_end]
                .iter()
                .map(|line| fit(line, width))
                .collect();
            built.resize(height, String::new());
            built
        } else {
            let base_start = end.saturating_sub(height);
            let sticky = if self.sticky_message && self.box_above {
                sticky_header_lines(&lines, &messages, base_start, width, height)
            } else {
                Vec::new()
            };
            sticky_rows = sticky.len();
            let body_height = height.saturating_sub(sticky_rows);
            let start = end.saturating_sub(body_height);
            let mut built = sticky;
            built.extend(lines[start..end].iter().map(|line| fit(line, width)));
            let pad = height.saturating_sub(built.len());
            if pad > 0 {
                let mut padded = vec![String::new(); pad];
                padded.extend(built);
                padded
            } else {
                built
            }
        };

        self.frame_lines = frame.clone();
        self.frame_width = width;

        let pill_row = if self.box_above {
            sticky_rows.min(height - 1)
        } else {
            height - 1
        };
        let mut column = width as isize;
        let pills = self.pills(&lines, worth, waiting);
        for (style, label) in pills.into_iter().rev() {
            column -= display_width(&label) as isize + 1;
            if column < 0 {
                break;
            }
            frame[pill_row].push_str(&format!(
                "\x1b[{};{}H{style}{label}\x1b[0m",
                pill_row + 1,
                column + 1
            ));
        }

        let mut output = String::new();
        if self.resized {
            output.push_str("\x1b[2J");
            self.previous_frame.clear();
            self.resized = false;
        }
        for (row, line) in frame.iter().enumerate() {
            if self.previous_frame.get(row) == Some(line) {
                continue;
            }
            output.push_str(&format!(
                "\x1b[{};1H\x1b[0m\x1b[2K{line}\x1b[0m{CLOSE_HYPERLINK}",
                row + 1
            ));
        }
        if !output.is_empty() {
            let _ = stdout.write_all(output.as_bytes());
            let _ = stdout.flush();
        }
        self.previous_frame = frame;
        Some(height)
    }
}

fn background_sgr_regex() -> &'static Regex {
    static REGEX: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"\x1b\[[0-9;:]*48[;:]").expect("background sgr regex"))
}

/// Returns `index - 1` when the row right above a message is its own blank background-filled top
/// padding bar (such as Codex's grey bubble padding), so pinned/jumped views keep it intact.
fn message_block_start(lines: &[String], index: usize) -> usize {
    if index > 0
        && let Some(previous) = lines.get(index - 1)
        && plain(previous).is_empty()
        && background_sgr_regex().is_match(previous)
    {
        return index - 1;
    }
    index
}

/// Returns the active user message's prompt block (including its top/bottom padding and a blank
/// separator row) to glue under the top input bar when the prompt has scrolled above `top_index`.
fn sticky_header_lines(
    lines: &[String],
    messages: &[usize],
    top_index: usize,
    width: usize,
    height: usize,
) -> Vec<String> {
    if height < 6 {
        return Vec::new();
    }
    let Some(message_position) = messages.iter().rposition(|&index| index <= top_index) else {
        return Vec::new();
    };
    let message_index = messages[message_position];
    if message_index >= top_index {
        return Vec::new();
    }

    let next_message = messages
        .get(message_position + 1)
        .copied()
        .unwrap_or(lines.len());
    let has_background = background_sgr_regex().is_match(&lines[message_index]);
    let mut prompt_end = message_index + 1;
    while prompt_end < next_message {
        let candidate = &lines[prompt_end];
        let text = plain(candidate);
        if text.is_empty() {
            break;
        }
        let is_continuation = if has_background {
            background_sgr_regex().is_match(candidate)
        } else {
            text.starts_with("  ")
        };
        if !is_continuation {
            break;
        }
        prompt_end += 1;
    }

    let mut sticky = Vec::new();
    // Keep the engine's own top padding row (grey padding bar in Codex, blank row in Claude).
    if message_index > 0 && plain(&lines[message_index - 1]).is_empty() {
        sticky.push(fit(&lines[message_index - 1], width));
    }

    let cap = MAX_STICKY_ROWS.min(height / 3).max(1);
    let total_prompt_rows = prompt_end - message_index;
    let shown_rows = total_prompt_rows.min(cap);
    for line in &lines[message_index..message_index + shown_rows] {
        sticky.push(fit(line, width));
    }
    if total_prompt_rows > shown_rows
        && let Some(last) = sticky.last_mut()
    {
        let trimmed = fit(last, width.saturating_sub(1));
        *last = format!("{trimmed}…");
    }

    // Keep the engine's bottom background-filled padding bar (if present), plus one blank row so
    // the scrolling answer below never sits flush against the glued prompt.
    if prompt_end < next_message
        && plain(&lines[prompt_end]).is_empty()
        && background_sgr_regex().is_match(&lines[prompt_end])
    {
        sticky.push(fit(&lines[prompt_end], width));
    }
    sticky.push(String::new());

    if sticky.len() * 2 >= height {
        return Vec::new();
    }
    sticky
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticky_header_is_empty_when_prompt_is_already_at_top() {
        let lines = vec![
            "\x1b[48;5;236m❯ hello".to_owned(),
            "answer 1".to_owned(),
            "answer 2".to_owned(),
        ];
        assert!(sticky_header_lines(&lines, &[0], 0, 80, 20).is_empty());
    }

    #[test]
    fn sticky_header_glues_prompt_with_top_and_bottom_padding() {
        let lines = vec![
            "\x1b[48;2;68;68;68m    ".to_owned(),
            "\x1b[48;2;68;68;68m› first line".to_owned(),
            "\x1b[48;2;68;68;68m  second line".to_owned(),
            "\x1b[48;2;68;68;68m  third line".to_owned(),
            "\x1b[48;2;68;68;68m    ".to_owned(),
            "".to_owned(),
            "answer 1".to_owned(),
            "answer 2".to_owned(),
        ];
        let sticky = sticky_header_lines(&lines, &[1], 6, 80, 20);
        // top padding + 2 capped prompt lines + bottom padding + blank separator = 5 rows
        assert_eq!(sticky.len(), 5);
        assert!(plain(&sticky[0]).is_empty());
        assert_eq!(plain(&sticky[1]), "› first line");
        assert!(plain(&sticky[2]).ends_with('…'));
        assert!(plain(&sticky[3]).is_empty());
        assert!(sticky[4].is_empty());
    }
}
