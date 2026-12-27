//! Local zero-latency line editor pane (Rust port of `input_box.py`).
//!
//! Typing stays local; `Enter` delivers the finished text to the agent pane as a single bracketed
//! paste (`\x1b[200~...\x1b[201~\r`). Draws matching engine rules (or configures tmux pane
//! borders when positioned above the viewer) carrying `@tx_message`, `@tx_status`, and
//! `@tx_background`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

use crate::ansi::{char_width, display_width};
use crate::profile::EngineProfile;
use crate::terminal::{RawTerminal, SignalPipe, poll_readable, read_fd, terminal_size};
use crate::tmux_cmd::TmuxServer;

/// OSC 777 notification sent to the viewer pane when the operator submits a message.
pub const SENT_KEY: &str = "\x1b]777;tx;sent\x1b\\";
const INDENT: usize = 2;
const RIGHT_MARGIN: usize = 2;
const MIN_ROWS: usize = 3;
const MAX_ROWS: usize = 10;
const HISTORY_SIZE: usize = 500;
const RULE_ANSI: &str = "\x1b[38;5;240m";
const DIM_ANSI: &str = "\x1b[38;5;246m";
const BORDER_STYLE: &str = "fg=colour240";
const BORDER_LINE: &str = "#[fg=colour240]";
const BORDER_TEXT: &str = "#[fg=colour246]";
const RESET_ANSI: &str = "\x1b[0m";
const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";
const PULL_WINDOW_SECONDS: f64 = 5.0;

pub struct EditorConfig {
    pub outer_socket: String,
    pub session_id: String,
    pub agent_pane: String,
    pub engine: String,
    pub view_pane: String,
    pub agent_id: String,
    pub plugin_data_dir: PathBuf,
    pub show_host: bool,
}

fn escape_tmux(text: &str) -> String {
    text.replace('#', "##")
}

/// Byte ranges `(start, end)` for each visual row of `text` wrapped at `width` columns.
/// Trailing spaces stay on the row they end, matching Claude's input box.
pub fn wrap(text: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut line_start = 0;

    for line in text.split('\n') {
        let line_end = line_start + line.len();
        let mut start = line_start;
        let mut used = 0;
        let mut last_space: Option<usize> = None;
        let mut index = line_start;

        while index < line_end {
            let character = text[index..].chars().next().expect("valid char boundary");
            let char_len = character.len_utf8();
            let width_of_char = char_width(character);

            if used + width_of_char > width && index > start {
                if character == ' ' {
                    rows.push((start, index + char_len));
                    start = index + char_len;
                    index = start;
                } else if let Some(space_index) = last_space {
                    rows.push((start, space_index + 1));
                    start = space_index + 1;
                    index = start;
                } else {
                    rows.push((start, index));
                    start = index;
                }
                used = 0;
                last_space = None;
                continue;
            }
            if character == ' ' {
                last_space = Some(index);
            }
            used += width_of_char;
            index += char_len;
        }
        rows.push((start, line_end));
        line_start = line_end + 1;
    }

    rows
}

/// Visual row index containing byte offset `cursor`; at a soft wrap, belongs to the next row.
pub fn row_of(rows: &[(usize, usize)], cursor: usize) -> usize {
    for (number, &(start, end)) in rows.iter().enumerate() {
        let following = rows.get(number + 1).map(|&(next_start, _)| next_start);
        if (start <= cursor && cursor < end) || (cursor == end && following != Some(end)) {
            return number;
        }
    }
    rows.len().saturating_sub(1)
}

pub fn run(config: EditorConfig) -> Result<i32, String> {
    let mut editor = InputBox::new(config)?;
    let _raw = RawTerminal::enter(libc::STDIN_FILENO)
        .map_err(|error| format!("enter raw mode: {error}"))?;
    let signals = SignalPipe::install(&[libc::SIGWINCH, libc::SIGUSR1, libc::SIGUSR2])
        .map_err(|error| format!("install signal pipe: {error}"))?;

    let mut stdout = io::stdout();
    let _ = stdout.write_all(b"\x1b[?2004h\x1b[2J");
    let _ = stdout.flush();

    let mut pending_text = String::new();
    let mut utf8_remainder = Vec::<u8>::new();
    let mut read_buffer = [0_u8; 4096];

    editor.draw(&mut stdout);

    let fds = [libc::STDIN_FILENO, signals.read_fd()];
    loop {
        let ready = poll_readable(&fds, -1);
        if ready[1] {
            for signal_number in signals.drain() {
                if signal_number == libc::SIGUSR1 {
                    editor.take_pulled();
                } else if signal_number == libc::SIGUSR2 {
                    editor.hand_over();
                } else {
                    editor.read_status();
                }
            }
        }
        if ready[0] {
            match read_fd(libc::STDIN_FILENO, &mut read_buffer) {
                Ok(0) => break,
                Ok(count) => {
                    utf8_remainder.extend_from_slice(&read_buffer[..count]);
                    let decoded = decode_utf8_incremental(&mut utf8_remainder);
                    if !decoded.is_empty() {
                        pending_text.push_str(&decoded);
                        let input = std::mem::take(&mut pending_text);
                        pending_text = editor.handle(&input);
                    }
                }
                Err(_) => break,
            }
        }
        editor.draw(&mut stdout);
    }

    let _ = stdout.write_all(b"\x1b[?2004l");
    let _ = stdout.flush();
    Ok(0)
}

fn decode_utf8_incremental(buffer: &mut Vec<u8>) -> String {
    let mut output = String::new();
    loop {
        match std::str::from_utf8(buffer) {
            Ok(valid) => {
                output.push_str(valid);
                buffer.clear();
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if valid_up_to > 0 {
                    output.push_str(
                        std::str::from_utf8(&buffer[..valid_up_to]).expect("valid prefix"),
                    );
                }
                if let Some(invalid_len) = error.error_len() {
                    output.push('\u{FFFD}');
                    buffer.drain(..valid_up_to + invalid_len);
                } else {
                    buffer.drain(..valid_up_to);
                    break;
                }
            }
        }
    }
    output
}

struct InputBox {
    server: TmuxServer,
    session_id: String,
    agent_pane: String,
    view_pane: String,
    own_pane: String,
    prompt: &'static str,
    interrupt_key: &'static str,
    clear_input_key: Option<&'static str>,
    show_host: bool,
    host: String,
    details: String,
    text: String,
    cursor: usize,
    history_path: PathBuf,
    history: Vec<String>,
    history_index: usize,
    draft: String,
    goal_column: Option<usize>,
    moved_vertically: bool,
    message: String,
    box_rows: usize,
    draft_path: PathBuf,
    pulled_path: PathBuf,
    saved_text: String,
    top_row: usize,
    borders: bool,
    border_label: Option<(String, String)>,
}

impl InputBox {
    fn new(config: EditorConfig) -> Result<Self, String> {
        let profile = EngineProfile::for_engine(&config.engine);
        let server = TmuxServer::by_path(&config.outer_socket);
        let own_pane = std::env::var("TMUX_PANE").unwrap_or_default();

        let view_dir = config.plugin_data_dir.join("views").join(&config.agent_id);
        let _ = fs::create_dir_all(&view_dir);
        let history_path = config.plugin_data_dir.join("input-history.jsonl");
        let draft_path = view_dir.join("draft.txt");
        let pulled_path = view_dir.join("pulled.txt");

        let history = load_history(&history_path);
        let history_index = history.len();
        let saved_text = fs::read_to_string(&draft_path).unwrap_or_default();
        let cursor = saved_text.len();

        let borders = server
            .output_lossy(&["display", "-p", "-t", &own_pane, "#{pane_at_top}"])
            .trim()
            == "1";
        let host = server
            .output(&[
                "show-options",
                "-vqt",
                &config.session_id,
                "@tx-remote-host",
            ])
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_default();
        if borders {
            let window = server
                .output_lossy(&["display", "-p", "-t", &own_pane, "#{window_id}"])
                .trim()
                .to_owned();
            for (option, value) in [
                ("pane-border-status", "top"),
                ("pane-border-lines", "single"),
                ("pane-border-style", BORDER_STYLE),
                ("pane-active-border-style", BORDER_STYLE),
            ] {
                let _ = server.status(&["set", "-w", "-t", &window, option, value]);
            }
        }

        let mut editor = Self {
            server,
            session_id: config.session_id,
            agent_pane: config.agent_pane,
            view_pane: config.view_pane,
            own_pane,
            prompt: profile.input_prompt,
            interrupt_key: profile.interrupt_key,
            clear_input_key: profile.clear_input_key,
            show_host: config.show_host,
            host,
            details: String::new(),
            text: saved_text.clone(),
            cursor,
            history_path,
            history,
            history_index,
            draft: String::new(),
            goal_column: None,
            moved_vertically: false,
            message: String::new(),
            box_rows: 0,
            draft_path,
            pulled_path,
            saved_text,
            top_row: 0,
            borders,
            border_label: None,
        };
        editor.read_status();
        Ok(editor)
    }

    fn send_hex(&self, payload: &[u8]) {
        let hex_bytes: Vec<String> = payload.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut arguments = vec!["send-keys", "-t", &self.agent_pane, "-H"];
        arguments.extend(hex_bytes.iter().map(String::as_str));
        self.server.leave_copy_mode(&self.agent_pane);
        let _ = self.server.status(&arguments);
    }

    fn send_text(&self, text: &str) {
        let mut payload = Vec::with_capacity(PASTE_START.len() + text.len() + PASTE_END.len() + 1);
        payload.extend_from_slice(PASTE_START.as_bytes());
        payload.extend_from_slice(text.as_bytes());
        payload.extend_from_slice(PASTE_END.as_bytes());
        payload.push(b'\r');
        self.send_hex(&payload);
    }

    fn forward_key(&self, key: &str) {
        self.server.leave_copy_mode(&self.agent_pane);
        let _ = self
            .server
            .status(&["send-keys", "-t", &self.agent_pane, key]);
    }

    fn view_key(&self, key: &str) {
        let _ = self
            .server
            .status(&["send-keys", "-t", &self.view_pane, key]);
    }

    fn take_pulled(&mut self) {
        let Ok(pulled) = fs::read_to_string(&self.pulled_path) else {
            return;
        };
        let _ = fs::remove_file(&self.pulled_path);
        if self.text.contains(&pulled) {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(&pulled);
        self.cursor = self.text.len();
    }

    fn hand_over(&mut self) {
        if !self.text.is_empty() {
            let mut payload =
                Vec::with_capacity(PASTE_START.len() + self.text.len() + PASTE_END.len());
            payload.extend_from_slice(PASTE_START.as_bytes());
            payload.extend_from_slice(self.text.as_bytes());
            payload.extend_from_slice(PASTE_END.as_bytes());
            self.send_hex(&payload);
            self.text.clear();
            self.cursor = 0;
            self.top_row = 0;
        }
    }

    fn read_status(&mut self) {
        self.details = self
            .server
            .output_lossy(&["show-options", "-vqt", &self.session_id, "@tx_status"])
            .trim()
            .to_owned();
    }

    fn remember(&mut self, text: &str) {
        if self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_owned());
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.history_path)
                && let Ok(encoded) = serde_json::to_string(text)
            {
                let _ = writeln!(file, "{encoded}");
            }
        }
        self.history_index = self.history.len();
    }

    fn walk_history(&mut self, step: isize) {
        let next = self.history_index as isize + step;
        if next < 0 || (next as usize) > self.history.len() {
            return;
        }
        if self.history_index == self.history.len() {
            self.draft = self.text.clone();
        }
        self.history_index = next as usize;
        self.text = if self.history_index < self.history.len() {
            self.history[self.history_index].clone()
        } else {
            self.draft.clone()
        };
        self.cursor = self.text.len();
    }

    fn insert(&mut self, snippet: &str) {
        self.text.insert_str(self.cursor, snippet);
        self.cursor += snippet.len();
    }

    fn delete_range(&mut self, start: usize, end: usize) {
        if start < end {
            self.text.replace_range(start..end, "");
            self.cursor = start;
        }
    }

    fn prev_char_boundary(&self, position: usize) -> usize {
        self.text[..position]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_char_boundary(&self, position: usize) -> usize {
        self.text[position..]
            .chars()
            .next()
            .map_or(self.text.len(), |character| position + character.len_utf8())
    }

    fn word_start(&self) -> usize {
        let mut index = self.cursor;
        while index > 0 {
            let prev = self.prev_char_boundary(index);
            let character = self.text[prev..index].chars().next().expect("char");
            if character.is_alphanumeric() {
                break;
            }
            index = prev;
        }
        while index > 0 {
            let prev = self.prev_char_boundary(index);
            let character = self.text[prev..index].chars().next().expect("char");
            if !character.is_alphanumeric() {
                break;
            }
            index = prev;
        }
        index
    }

    fn word_end(&self) -> usize {
        let mut index = self.cursor;
        while index < self.text.len() {
            let character = self.text[index..].chars().next().expect("char");
            if character.is_alphanumeric() {
                break;
            }
            index += character.len_utf8();
        }
        while index < self.text.len() {
            let character = self.text[index..].chars().next().expect("char");
            if !character.is_alphanumeric() {
                break;
            }
            index += character.len_utf8();
        }
        index
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |offset| self.cursor + offset)
    }

    fn text_width(&self) -> usize {
        let (columns, _) = terminal_size();
        columns.saturating_sub(INDENT + RIGHT_MARGIN).max(1)
    }

    fn move_vertically(&mut self, step: isize) {
        self.moved_vertically = true;
        let rows = wrap(&self.text, self.text_width());
        let row = row_of(&rows, self.cursor);
        let target = row as isize + step;
        if target < 0 || (target as usize) >= rows.len() {
            self.walk_history(step);
            self.goal_column = None;
            return;
        }
        let target = target as usize;
        if self.goal_column.is_none() {
            let start = rows[row].0;
            self.goal_column = Some(display_width(&self.text[start..self.cursor]));
        }
        let goal = self.goal_column.unwrap_or(0);
        let (start, mut end) = rows[target];
        if target + 1 < rows.len() && rows[target + 1].0 == end && end > start {
            end = self.prev_char_boundary(end);
        }
        let mut index = start;
        let mut used = 0;
        while index < end {
            let character = self.text[index..].chars().next().expect("char");
            let width = char_width(character);
            if used + width > goal {
                break;
            }
            used += width;
            index += character.len_utf8();
        }
        self.cursor = index;
    }

    fn submit(&mut self) {
        let text = self.text.clone();
        if text.trim().is_empty() {
            self.forward_key("Enter");
        } else {
            self.remember(&text);
            if let Some(clear_key) = self.clear_input_key {
                let stale = self
                    .server
                    .output_lossy(&["show-options", "-vqt", &self.session_id, "@tx_engine_stale"])
                    .trim()
                    == "1";
                if stale {
                    self.forward_key(clear_key);
                }
            }
            self.send_text(&text);
            let _ = self
                .server
                .status(&["send-keys", "-t", &self.view_pane, "-l", SENT_KEY]);
        }
        self.text.clear();
        self.cursor = 0;
        self.draft.clear();
        self.top_row = 0;
    }

    fn handle(&mut self, data: &str) -> String {
        self.message.clear();
        let mut index = 0;
        while index < data.len() {
            let rest = &data[index..];
            if let Some(after_start) = rest.strip_prefix(PASTE_START) {
                let Some(end) = after_start.find(PASTE_END) else {
                    return rest.to_owned();
                };
                let pasted = after_start[..end].replace("\r\n", "\n").replace('\r', "\n");
                self.insert(&pasted);
                index += PASTE_START.len() + end + PASTE_END.len();
                continue;
            }
            self.moved_vertically = false;
            index += self.apply_key(rest);
            if !self.moved_vertically {
                self.goal_column = None;
            }
        }
        String::new()
    }

    fn apply_key(&mut self, rest: &str) -> usize {
        for (sequence, action) in [
            ("\x1b[A", KeyAction::Up),
            ("\x1bOA", KeyAction::Up),
            ("\x1b[B", KeyAction::Down),
            ("\x1bOB", KeyAction::Down),
            ("\x1b[C", KeyAction::Right),
            ("\x1bOC", KeyAction::Right),
            ("\x1b[D", KeyAction::Left),
            ("\x1bOD", KeyAction::Left),
            ("\x1b[1;3C", KeyAction::WordRight),
            ("\x1b[1;5C", KeyAction::WordRight),
            ("\x1bf", KeyAction::WordRight),
            ("\x1b[1;3D", KeyAction::WordLeft),
            ("\x1b[1;5D", KeyAction::WordLeft),
            ("\x1bb", KeyAction::WordLeft),
            ("\x1b\x7f", KeyAction::DeleteWordLeft),
            ("\x1b[3~", KeyAction::DeleteForward),
            ("\x1b[H", KeyAction::Home),
            ("\x1bOH", KeyAction::Home),
            ("\x1b[1~", KeyAction::Home),
            ("\x1b[5~", KeyAction::ViewPageUp),
            ("\x1b[6~", KeyAction::ViewPageDown),
            ("\x1b[F", KeyAction::ViewEnd),
            ("\x1bOF", KeyAction::ViewEnd),
            ("\x1b[4~", KeyAction::ViewEnd),
            ("\x1b[1;5F", KeyAction::ViewEnd),
            ("\x1b[Z", KeyAction::ShiftTab),
            ("\x1b[I", KeyAction::Noop),
            ("\x1b[O", KeyAction::Noop),
        ] {
            if rest.starts_with(sequence) {
                self.run_action(action);
                return sequence.len();
            }
        }

        let character = rest.chars().next().expect("non-empty rest");
        if character == '\x1b' {
            if rest.len() == 1 {
                self.forward_key(self.interrupt_key);
                self.message = "→ interrupt sent".to_owned();
                let until = format!("{:.3}", tx_core::events::now() + PULL_WINDOW_SECONDS);
                let _ = self.server.status(&[
                    "set-option",
                    "-t",
                    &self.session_id,
                    "@tx_pull_until",
                    &until,
                ]);
                return 1;
            }
            return consume_unknown_escape(rest);
        }

        match character {
            '\r' => self.submit(),
            '\n' => self.insert("\n"),
            '\x7f' | '\x08' => {
                let prev = self.prev_char_boundary(self.cursor);
                self.delete_range(prev, self.cursor);
            }
            '\x01' => self.cursor = self.line_start(),
            '\x05' => self.cursor = self.line_end(),
            '\x0b' => {
                let end = self.line_end();
                self.delete_range(self.cursor, end);
            }
            '\x17' => {
                let start = self.word_start();
                self.delete_range(start, self.cursor);
            }
            '\x03' => {
                if !self.text.is_empty() {
                    self.text.clear();
                    self.cursor = 0;
                } else {
                    self.forward_key("C-c");
                    self.message = "→ Ctrl-C sent".to_owned();
                }
            }
            '\x15' => self.view_key("C-u"),
            '\x04' => self.view_key("C-d"),
            '\x06' => self.view_key("End"),
            '\x07' => self.view_key("C-g"),
            other if other >= ' ' || other == '\t' => {
                let mut encoded = [0_u8; 4];
                self.insert(other.encode_utf8(&mut encoded));
            }
            _ => {}
        }
        character.len_utf8()
    }

    fn run_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::Up => self.move_vertically(-1),
            KeyAction::Down => self.move_vertically(1),
            KeyAction::Right => {
                if self.text.is_empty() {
                    self.view_key("C-n");
                } else {
                    self.cursor = self.next_char_boundary(self.cursor);
                }
            }
            KeyAction::Left => {
                if self.text.is_empty() {
                    self.view_key("C-g");
                } else {
                    self.cursor = self.prev_char_boundary(self.cursor);
                }
            }
            KeyAction::WordRight => self.cursor = self.word_end(),
            KeyAction::WordLeft => self.cursor = self.word_start(),
            KeyAction::DeleteWordLeft => {
                let start = self.word_start();
                self.delete_range(start, self.cursor);
            }
            KeyAction::DeleteForward => {
                let next = self.next_char_boundary(self.cursor);
                self.delete_range(self.cursor, next);
            }
            KeyAction::Home => self.cursor = self.line_start(),
            KeyAction::ViewPageUp => self.view_key("PPage"),
            KeyAction::ViewPageDown => self.view_key("NPage"),
            KeyAction::ViewEnd => self.view_key("End"),
            KeyAction::ShiftTab => {
                self.forward_key("BTab");
                self.message = "→ Shift-Tab sent".to_owned();
            }
            KeyAction::Noop => {}
        }
    }

    fn save_draft(&mut self) {
        if self.text != self.saved_text {
            let _ = fs::write(&self.draft_path, &self.text);
            self.saved_text = self.text.clone();
        }
    }

    fn draw(&mut self, stdout: &mut io::Stdout) {
        self.save_draft();
        let (columns, height) = terminal_size();
        let rows = wrap(&self.text, self.text_width());
        let rules = if self.borders { 0 } else { 2 };
        let wanted = (rows.len() + 2).clamp(MIN_ROWS, MAX_ROWS) - 2 + rules;
        if wanted != self.box_rows || height != wanted {
            self.box_rows = wanted;
            let wanted_str = wanted.to_string();
            let _ = self
                .server
                .status(&["resize-pane", "-t", &self.own_pane, "-y", &wanted_str]);
        }
        let visible = height.min(wanted).saturating_sub(rules).max(1);
        let cursor_row = row_of(&rows, self.cursor);
        self.top_row = self
            .top_row
            .max(cursor_row.saturating_sub(visible - 1))
            .min(cursor_row);
        self.top_row = self.top_row.min(rows.len().saturating_sub(visible));

        let mut lines = Vec::new();
        if !self.borders {
            lines.push(self.top_rule(columns));
        }
        for number in self.top_row..self.top_row + visible {
            if let Some(&(start, end)) = rows.get(number) {
                let lead = if number == 0 {
                    format!("\x1b[1m{}\x1b[22m ", self.prompt)
                } else {
                    " ".repeat(INDENT)
                };
                lines.push(format!(
                    "{lead}{}",
                    self.text[start..end].replace('\t', " ")
                ));
            } else {
                lines.push(String::new());
            }
        }
        if self.borders {
            self.set_border_label();
        } else {
            lines.push(self.bottom_rule(columns));
        }

        let mut output = String::from("\x1b[?25l\x1b[H");
        for (number, line) in lines.iter().enumerate() {
            output.push_str(&format!("\x1b[{};1H\x1b[2K{line}{RESET_ANSI}", number + 1));
        }
        let start = rows[cursor_row].0;
        let column = INDENT + display_width(&self.text[start..self.cursor]);
        output.push_str(&format!(
            "\x1b[{};{}H\x1b[?25h",
            cursor_row - self.top_row + 1 + rules / 2,
            column + 1
        ));
        let _ = stdout.write_all(output.as_bytes());
        let _ = stdout.flush();
    }

    fn set_border_label(&mut self) {
        let details = if self.message.is_empty() {
            self.details.as_str()
        } else {
            self.message.as_str()
        };
        let right = if details.is_empty() {
            String::new()
        } else {
            format!(
                "#[align=right]{BORDER_TEXT} {} {BORDER_LINE}─",
                escape_tmux(details)
            )
        };
        let above = format!("#{{?@tx_message,{BORDER_TEXT} #{{@tx_message}} ,}}{right}");
        let below = if self.show_host && !self.host.is_empty() {
            format!(
                "#[align=right]{BORDER_TEXT} #{{?@tx_background,#{{@tx_background}} - ,}}{} {BORDER_LINE}─",
                escape_tmux(&self.host)
            )
        } else {
            format!(
                "#{{?@tx_background,#[align=right]{BORDER_TEXT} #{{@tx_background}} {BORDER_LINE}─,}}"
            )
        };
        let pair = (above, below);
        if self.border_label.as_ref() != Some(&pair) {
            let _ = self.server.status(&[
                "set",
                "-p",
                "-t",
                &self.own_pane,
                "pane-border-format",
                &pair.0,
            ]);
            let _ = self.server.status(&[
                "set",
                "-p",
                "-t",
                &self.view_pane,
                "pane-border-format",
                &pair.1,
            ]);
            self.border_label = Some(pair);
        }
    }

    fn top_rule(&self, columns: usize) -> String {
        let details = if self.message.is_empty() {
            self.details.as_str()
        } else {
            self.message.as_str()
        };
        let label = if details.is_empty() {
            String::new()
        } else {
            format!(" {details} ")
        };
        let label_width = display_width(&label);
        if columns <= label_width + 1 {
            return format!("{RULE_ANSI}{}", "─".repeat(columns));
        }
        let fill = columns - label_width - 1;
        let tail = if label.is_empty() { "" } else { "─" };
        format!(
            "{RULE_ANSI}{}{DIM_ANSI}{label}{RULE_ANSI}{tail}",
            "─".repeat(fill)
        )
    }

    fn bottom_rule(&self, columns: usize) -> String {
        if !self.show_host || self.host.is_empty() {
            return format!("{RULE_ANSI}{}", "─".repeat(columns));
        }
        let host = format!(" {} ", self.host);
        let host_width = display_width(&host);
        if columns <= host_width + 1 {
            return format!("{RULE_ANSI}{}", "─".repeat(columns));
        }
        let fill = columns - host_width - 1;
        format!(
            "{RULE_ANSI}{}{DIM_ANSI}{host}{RULE_ANSI}─",
            "─".repeat(fill)
        )
    }
}

#[derive(Clone, Copy)]
enum KeyAction {
    Up,
    Down,
    Right,
    Left,
    WordRight,
    WordLeft,
    DeleteWordLeft,
    DeleteForward,
    Home,
    ViewPageUp,
    ViewPageDown,
    ViewEnd,
    ShiftTab,
    Noop,
}

fn consume_unknown_escape(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    if bytes.get(1) == Some(&b'[') {
        let mut index = 2;
        while index < bytes.len() {
            let byte = bytes[index];
            if (0x40..=0x7e).contains(&byte) {
                return index + 1;
            }
            index += 1;
        }
        return bytes.len();
    }
    rest.chars()
        .take(2)
        .map(char::len_utf8)
        .sum::<usize>()
        .max(1)
}

fn load_history(path: &PathBuf) -> Vec<String> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<String> = content
        .lines()
        .filter_map(|line| serde_json::from_str::<String>(line).ok())
        .collect();
    if entries.len() > HISTORY_SIZE {
        let drop_count = entries.len() - HISTORY_SIZE;
        entries.drain(..drop_count);
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_at_word_boundaries_and_keeps_trailing_space() {
        let text = "hello world foo";
        let rows = wrap(text, 8);
        let slices: Vec<&str> = rows.iter().map(|&(s, e)| &text[s..e]).collect();
        assert_eq!(slices, vec!["hello ", "world ", "foo"]);
    }

    #[test]
    fn wrap_cuts_overlong_words_and_preserves_newlines() {
        let text = "abcdefghij\nhi";
        let rows = wrap(text, 4);
        let slices: Vec<&str> = rows.iter().map(|&(s, e)| &text[s..e]).collect();
        assert_eq!(slices, vec!["abcd", "efgh", "ij", "hi"]);
    }

    #[test]
    fn row_of_places_cursor_at_start_of_next_row_on_soft_wrap() {
        let text = "hello world";
        let rows = wrap(text, 6);
        assert_eq!(row_of(&rows, 6), 1);
        assert_eq!(row_of(&rows, 5), 0);
    }
}
