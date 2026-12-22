//! Live companion session (`tx timeline peek [--key NAME] [--interactive] [--open]`): a
//! separate `tx` process linked to the timeline's focused lane for both local agents and remote
//! `<host>:<agent>` agents.
//!
//! By default it renders a clean, flicker-free live view of the focused session's conversation
//! with the bottom Claude / Codex / Antigravity input box stripped, instant scrollback
//! (`j`/`k`, `Ctrl-u`/`Ctrl-d`, mouse wheel, `G`), and `i`/`Enter` to drop into live interactive
//! `tmux attach-session` whenever needed (`prefix d` returns to the stripped view). Passing
//! `--interactive` keeps a nested `tmux attach-session` client attached at all times.

use std::ffi::CStr;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{self, disable_raw_mode, enable_raw_mode};

use tx_client::show::Show;
use tx_client::theme::active;
use tx_client::tmux::{BADGE_OPTION, SHOWS_OPTION, Ui};
use tx_client::views::{self, ViewKind, ViewRequest};
use tx_core::TxCore;
use tx_core::host::user_config::GlyphTier;

use crate::focus::{self, FocusEntry};
use crate::strip;

const POLL_INTERVAL: Duration = Duration::from_millis(80);
/// Brief settle delay when switching between local or already-proxied sessions during key-repeat.
const LOCAL_DEBOUNCE: Duration = Duration::from_millis(80);
/// Longer dwell before opening a brand-new SSH remote proxy for an unproxied remote lane.
const REMOTE_OPEN_DWELL: Duration = Duration::from_millis(350);
const SWITCH_RETRY_DELAY: Duration = Duration::from_millis(30);
const DETACH_WAIT_TIMEOUT: Duration = Duration::from_millis(1_500);
const MOUSE_WHEEL_LINES: usize = 3;
const FOCUS_IN_BYTES: &str = "1b 5b 49";

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_signal: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

/// Not SIGHUP: it means the terminal is gone, so its default (the process ends) is right.
/// crossterm's `poll` never returns on a dead terminal, so a flag would never be read.
fn install_signal_handlers() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_stop_signal as *const () as usize;
    action.sa_flags = 0;
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: async-signal-safe handler writing an AtomicBool.
        unsafe {
            let _ = libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

fn stdin_tty_path() -> Option<String> {
    // SAFETY: `ttyname` returns a pointer to a static NUL-terminated path or null.
    let pointer = unsafe { libc::ttyname(libc::STDIN_FILENO) };
    if pointer.is_null() {
        return None;
    }
    // SAFETY: non-null return from `ttyname` is a valid C string.
    let text = unsafe { CStr::from_ptr(pointer) }.to_str().ok()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// Terminal guard active ONLY while the follower itself owns the TTY (stripped viewer or status
/// screens). Dropping it restores cooked mode and leaves the alternate screen cleanly before
/// handing the TTY to a child `tmux attach-session`.
struct ViewerTerminal;

impl ViewerTerminal {
    fn enter() -> io::Result<Option<Self>> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(None);
        }
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        write!(stdout, "\x1b[?1049h\x1b[?25l")?;
        execute!(stdout, EnableMouseCapture, EnableFocusChange)?;
        stdout.flush()?;
        Ok(Some(Self))
    }
}

impl Drop for ViewerTerminal {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableMouseCapture, DisableFocusChange);
        let _ = write!(stdout, "\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = stdout.flush();
        let _ = disable_raw_mode();
    }
}

fn badge_text(key: Option<&str>) -> String {
    let glyph = if active().glyph_tier == GlyphTier::Ascii {
        "<>"
    } else {
        "⇄"
    };
    match focus::normalize_key(key) {
        Some(channel) => format!("{glyph} peek:{channel}"),
        None => format!("{glyph} peek"),
    }
}

fn set_pane_option(ui: &Ui, pane: &str, option: &str, value: &str) {
    ui.quiet(&["set-option", "-p", "-t", pane, option, value]);
}

fn unset_pane_option(ui: &Ui, pane: &str, option: &str) {
    ui.quiet(&["set-option", "-p", "-u", "-t", pane, option]);
}

fn unset_session_option(ui: &Ui, session: &str, option: &str) {
    ui.quiet(&["set-option", "-u", "-t", &format!("={session}:"), option]);
}

/// Ensures transient peek options are cleaned up on exit without wiping `@tx-badge`
/// from a managed `timeline-peek` session during a pane respawn.
struct PaneCleanup<'a> {
    ui: &'a Ui,
    own_pane: Option<String>,
    own_session: Option<String>,
    owns_peek_session: bool,
}

impl Drop for PaneCleanup<'_> {
    fn drop(&mut self) {
        if let Some(pane) = self.own_pane.as_deref() {
            unset_pane_option(self.ui, pane, BADGE_OPTION);
        }
        if self.owns_peek_session
            && let Some(session) = self.own_session.as_deref()
        {
            unset_session_option(self.ui, session, SHOWS_OPTION);
        }
        if self.own_pane.is_some() || self.owns_peek_session {
            self.ui.refresh_labels();
        }
    }
}

/// Background proxy opener result for an unproxied `<host>:<agent>` lane.
struct PendingProxy {
    target: String,
    receiver: Receiver<Result<String, String>>,
}

/// Active child `tmux attach-session` running in the foreground of this pane's TTY.
struct ActiveAttach {
    child: Child,
    session: String,
}

struct SizeHolder {
    child: Child,
    commands: ChildStdin,
}

impl SizeHolder {
    fn attach(ui: &Ui, session: &str) -> io::Result<Self> {
        let mut child = ui
            .command(&[
                "-C",
                "attach-session",
                "-f",
                "no-output,read-only",
                "-t",
                &format!("={session}"),
            ])
            .env_remove("TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let commands = child.stdin.take().expect("stdin is piped");
        Ok(Self { child, commands })
    }

    fn hold(&mut self, session: &str, columns: usize, rows: usize) -> io::Result<()> {
        write!(
            self.commands,
            "switch-client -t '={session}'\nrefresh-client -C {columns}x{rows}\n"
        )
    }
}

impl Drop for SizeHolder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Creates (or reuses) the managed `timeline-peek[-<key>]` `tx` session and optionally shows it.
pub fn open_session(
    core: &TxCore,
    key: Option<&str>,
    interactive: bool,
    detach: bool,
    show: Show,
) -> Result<Option<String>, String> {
    let ui = Ui::from_core(core);
    let session_name = focus::peek_session_name(key);
    let normalized_key = focus::normalize_key(key);

    if !ui.has_session(&session_name) {
        let mut arguments = core.config().cli_arguments();
        arguments.extend(["timeline".to_owned(), "peek".to_owned()]);
        if let Some(channel) = normalized_key {
            arguments.extend(["--key".to_owned(), channel.to_owned()]);
        }
        if interactive {
            arguments.push("--interactive".to_owned());
        }
        let program = tx_core::sdk::tx_bin().to_string_lossy().into_owned();
        views::open(
            &ui,
            &ViewRequest {
                name: &session_name,
                kind: ViewKind::Timeline,
                program: &program,
                arguments: &arguments,
                working_directory: &core.config().directories.data,
                tags: &[],
                parent_id: None,
                bound: normalized_key,
            },
        )
        .map_err(|error| error.to_string())?;
        ui.set_session_option(&session_name, "status", "off")
            .map_err(|error| error.to_string())?;
        let badge = badge_text(key);
        ui.set_session_option(&session_name, BADGE_OPTION, &badge)
            .map_err(|error| error.to_string())?;
    }

    if !detach && ui.inside() {
        let pane = std::env::var("TMUX_PANE").ok();
        let client = pane
            .as_deref()
            .and_then(|pane_id| ui.client_for_pane(pane_id))
            .or_else(|| ui.display_message("#{client_name}", None));
        if let Some(client) = client {
            ui.show_session(&client, show, &session_name, pane.as_deref())?;
            return Ok(None);
        }
    }

    if !detach && io::stdin().is_terminal() {
        let error = ui.attach_exec(&format!("={session_name}"));
        return Err(format!("cannot attach tmux: {error}"));
    }

    Ok(Some(session_name))
}

/// Runs the foreground follower loop in the current pane/terminal.
pub fn run(core: &TxCore, key: Option<&str>, interactive: bool) -> io::Result<()> {
    install_signal_handlers();

    let ui = Ui::from_core(core);
    let own_pane = ui.current_pane_id();
    let own_session = ui.current_session_name();
    let own_tty =
        stdin_tty_path().or_else(|| ui.display_message("#{pane_tty}", own_pane.as_deref()));

    let tx_program = tx_core::sdk::tx_bin();
    let tx_arguments = core.config().cli_arguments();
    let channel_label = focus::peek_session_name(key);
    let badge = badge_text(key);
    let owns_peek_session = own_session.as_deref() == Some(channel_label.as_str());

    if let Some(pane) = own_pane.as_deref() {
        set_pane_option(&ui, pane, BADGE_OPTION, &badge);
    }
    if owns_peek_session
        && let Some(session) = own_session.as_deref()
    {
        let _ = ui.set_session_option(session, BADGE_OPTION, &badge);
    }
    if owns_peek_session
        && let (Some(session), Some(pane)) = (own_session.as_deref(), own_pane.as_deref())
    {
        ui.quiet(&[
            "set-hook",
            "-t",
            &format!("={session}:"),
            "client-focus-in",
            &format!("send-keys -H -t {pane} {FOCUS_IN_BYTES}"),
        ]);
    }
    if own_pane.is_some() || owns_peek_session {
        ui.refresh_labels();
    }
    let _cleanup = PaneCleanup {
        ui: &ui,
        own_pane: own_pane.clone(),
        own_session: own_session.clone(),
        owns_peek_session,
    };

    let mut state = PeekState {
        ui: &ui,
        key,
        always_interactive: interactive,
        own_tty,
        own_session,
        owns_peek_session,
        tx_program,
        tx_arguments,
        channel_label,
        active: None,
        viewer_terminal: None,
        published_target: None,
        last_seen_focus: None,
        focus_changed_at: None,
        has_shown_once: false,
        detached_focus_key: None,
        pending_proxy: None,
        remote_error: None,
        last_frame: None,
        size_holder: None,
        held_size: None,
        displayed_session: None,
        scroll_offset: 0,
    };

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        if state.step()? {
            break;
        }
    }

    state.detach_active();
    state.viewer_terminal = None;
    Ok(())
}

struct PeekState<'a> {
    ui: &'a Ui,
    key: Option<&'a str>,
    always_interactive: bool,
    own_tty: Option<String>,
    own_session: Option<String>,
    owns_peek_session: bool,
    tx_program: PathBuf,
    tx_arguments: Vec<String>,
    channel_label: String,
    active: Option<ActiveAttach>,
    viewer_terminal: Option<ViewerTerminal>,
    published_target: Option<String>,
    last_seen_focus: Option<FocusEntry>,
    focus_changed_at: Option<Instant>,
    has_shown_once: bool,
    /// Set when the operator detaches (`prefix d`) in `--interactive` mode so we don't loop back.
    detached_focus_key: Option<(String, String)>,
    pending_proxy: Option<PendingProxy>,
    remote_error: Option<(String, String)>,
    last_frame: Option<String>,
    size_holder: Option<SizeHolder>,
    held_size: Option<(String, usize, usize)>,
    displayed_session: Option<String>,
    scroll_offset: usize,
}

impl PeekState<'_> {
    /// One tick of the supervisor loop. Returns `Ok(true)` when the operator asked to quit.
    fn step(&mut self) -> io::Result<bool> {
        // 1. Check whether an active nested tmux client exited on its own.
        if let Some(exited_session) = self.poll_active_exit()? {
            if self.always_interactive {
                self.clear_shows();
                if self.ui.has_session(&exited_session)
                    && let Some(focus) = &self.last_seen_focus
                {
                    self.detached_focus_key = Some((focus.sid.clone(), focus.name.clone()));
                }
            } else {
                // Returning from an on-demand interactive escape hatch (`i`/`Enter`) back into
                // the clean stripped-text viewer.
                self.last_frame = None;
            }
        }

        // 2. Poll any in-flight background remote proxy creation.
        self.poll_pending_proxy();

        // 3. Read the shared focus key from tmux.
        let current_focus = focus::read(self.ui, self.key);
        if current_focus != self.last_seen_focus {
            let previous_identity = self
                .last_seen_focus
                .as_ref()
                .map(|entry| (entry.sid.clone(), entry.name.clone()));
            let next_identity = current_focus
                .as_ref()
                .map(|entry| (entry.sid.clone(), entry.name.clone()));
            if previous_identity != next_identity {
                self.detached_focus_key = None;
                self.pending_proxy = None;
                self.remote_error = None;
                self.scroll_offset = 0;
                self.focus_changed_at = Some(Instant::now());
            }
            self.last_seen_focus = current_focus;
        }

        // 4. Reconcile active attachment / stripped capture view / status screen with focus.
        self.reconcile()?;
        if self.displayed_session.is_none() || self.active.is_some() {
            self.size_holder = None;
            self.held_size = None;
        }

        // 5. Wait for the next tick (handling viewer input only when no child tmux owns stdin).
        if self.active.is_some() {
            thread::sleep(POLL_INTERVAL);
            return Ok(false);
        }

        self.ensure_viewer_terminal()?;
        if event::poll(POLL_INTERVAL)? {
            if self.handle_viewer_event(event::read()?)? {
                return Ok(true);
            }
            while self.active.is_none() && event::poll(Duration::ZERO)? {
                if self.handle_viewer_event(event::read()?)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn handle_viewer_event(&mut self, incoming: Event) -> io::Result<bool> {
        let (_, rows) = terminal_dimensions();
        let half_page = (rows / 2).max(1);
        if incoming != Event::FocusLost {
            self.held_size = None;
        }
        match incoming {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('q') => return Ok(true),
                    KeyCode::Char('c') if control => return Ok(true),
                    KeyCode::Char('j') | KeyCode::Down => {
                        self.scroll_offset = self.scroll_offset.saturating_sub(1);
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.scroll_offset = self.scroll_offset.saturating_add(1);
                    }
                    KeyCode::Char('d') if control => {
                        self.scroll_offset = self.scroll_offset.saturating_sub(half_page);
                    }
                    KeyCode::Char('u') if control => {
                        self.scroll_offset = self.scroll_offset.saturating_add(half_page);
                    }
                    KeyCode::PageDown => {
                        self.scroll_offset = self.scroll_offset.saturating_sub(half_page);
                    }
                    KeyCode::PageUp => {
                        self.scroll_offset = self.scroll_offset.saturating_add(half_page);
                    }
                    KeyCode::Char('G') => self.scroll_offset = 0,
                    KeyCode::Char('g') => self.scroll_offset = usize::MAX / 2,
                    KeyCode::Char('i') | KeyCode::Enter => {
                        if self.always_interactive && self.detached_focus_key.is_some() {
                            self.detached_focus_key = None;
                            self.focus_changed_at = None;
                        } else if let Some(target) = self.displayed_session.clone()
                            && self.ui.has_session(&target)
                        {
                            self.attach_or_switch(&target)?;
                        }
                    }
                    _ => {}
                }
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => {
                    self.scroll_offset = self.scroll_offset.saturating_add(MOUSE_WHEEL_LINES);
                }
                MouseEventKind::ScrollDown => {
                    self.scroll_offset = self.scroll_offset.saturating_sub(MOUSE_WHEEL_LINES);
                }
                _ => {}
            },
            Event::Resize(_, _) => {
                self.last_frame = None;
            }
            _ => {}
        }
        Ok(false)
    }

    fn ensure_viewer_terminal(&mut self) -> io::Result<()> {
        if self.viewer_terminal.is_none() {
            self.viewer_terminal = ViewerTerminal::enter()?;
            self.last_frame = None;
        }
        Ok(())
    }

    fn poll_active_exit(&mut self) -> io::Result<Option<String>> {
        let Some(active) = self.active.as_mut() else {
            return Ok(None);
        };
        match active.child.try_wait()? {
            Some(_) => {
                let session = active.session.clone();
                self.active = None;
                self.last_frame = None;
                Ok(Some(session))
            }
            None => Ok(None),
        }
    }

    fn poll_pending_proxy(&mut self) {
        let Some(pending) = &self.pending_proxy else {
            return;
        };
        match pending.receiver.try_recv() {
            Ok(Ok(_session)) => {
                self.pending_proxy = None;
                self.remote_error = None;
            }
            Ok(Err(error)) => {
                let target = pending.target.clone();
                self.pending_proxy = None;
                self.remote_error = Some((target, error));
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                let target = pending.target.clone();
                self.pending_proxy = None;
                self.remote_error = Some((target, "remote proxy opener aborted".to_owned()));
            }
        }
    }

    fn reconcile(&mut self) -> io::Result<()> {
        let Some(entry) = self.last_seen_focus.clone() else {
            self.detach_active();
            self.displayed_session = None;
            self.clear_shows();
            self.draw_status(
                &self.channel_label.clone(),
                "waiting for timeline focus",
                "move cursor in tx timeline (or prefix+T)  ·  q quit",
            )?;
            return Ok(());
        };

        let focus_identity = (entry.sid.clone(), entry.name.clone());
        if self.always_interactive && self.detached_focus_key.as_ref() == Some(&focus_identity) {
            self.detach_active();
            self.displayed_session = None;
            self.publish_shows_entry(&entry);
            self.draw_status(
                &entry.name,
                "detached",
                "Enter re-attach  ·  move cursor in timeline  ·  q quit",
            )?;
            return Ok(());
        }

        if !entry.live {
            self.detach_active();
            self.displayed_session = None;
            self.publish_shows_entry(&entry);
            let detail = if entry.meta.is_empty() {
                "ended".to_owned()
            } else {
                format!("ended  ·  {}", entry.meta)
            };
            self.draw_status(
                &entry.name,
                &detail,
                "j/k in timeline  ·  A artifacts  ·  q quit",
            )?;
            return Ok(());
        }

        // Resolve local vs remote session uniformly.
        if let Some((host, agent)) = tx_client::remote::split_target(&entry.name) {
            let proxy_session = tx_client::remote::proxy_session_name(host, agent);
            if self.ui.has_session(&proxy_session) {
                if self.ready_for_local_switch() {
                    self.show_target(&proxy_session)?;
                }
                return Ok(());
            }

            if let Some(reason) = self
                .remote_error
                .as_ref()
                .filter(|(failed_target, _)| failed_target == &entry.name)
                .map(|(_, reason)| reason.clone())
            {
                self.detach_active();
                self.displayed_session = None;
                self.publish_shows_entry(&entry);
                self.draw_status(&entry.name, &reason, "move cursor in timeline  ·  q quit")?;
                return Ok(());
            }

            let elapsed = self
                .focus_changed_at
                .map_or(REMOTE_OPEN_DWELL, |since| since.elapsed());
            if elapsed < REMOTE_OPEN_DWELL {
                return Ok(());
            }

            self.detach_active();
            self.displayed_session = None;
            self.publish_shows_entry(&entry);
            self.draw_status(
                &entry.name,
                "connecting remote proxy...",
                "move cursor in timeline to cancel  ·  q quit",
            )?;

            if self
                .pending_proxy
                .as_ref()
                .is_none_or(|pending| pending.target != entry.name)
            {
                self.start_remote_proxy(&entry.name);
            }
            return Ok(());
        }

        // Local agent session.
        if !self.ui.has_session(&entry.name) {
            self.detach_active();
            self.displayed_session = None;
            self.publish_shows_entry(&entry);
            self.draw_status(
                &entry.name,
                "session not running",
                "move cursor in timeline  ·  q quit",
            )?;
            return Ok(());
        }

        if self.ready_for_local_switch() {
            self.show_target(&entry.name)?;
        }
        Ok(())
    }

    fn show_target(&mut self, target_session: &str) -> io::Result<()> {
        if self.own_session.as_deref() == Some(target_session) {
            self.detach_active();
            self.displayed_session = None;
            self.clear_shows();
            self.draw_status(
                target_session,
                "cannot peek own session",
                "move cursor in timeline  ·  q quit",
            )?;
            return Ok(());
        }

        if self.always_interactive || self.active.is_some() {
            return self.attach_or_switch(target_session);
        }

        self.render_stripped_target(target_session)
    }

    fn render_stripped_target(&mut self, target_session: &str) -> io::Result<()> {
        self.ensure_viewer_terminal()?;
        if self.displayed_session.as_deref() != Some(target_session) {
            self.displayed_session = Some(target_session.to_owned());
            self.scroll_offset = 0;
            self.last_frame = None;
        }
        self.publish_shows(target_session);
        self.has_shown_once = true;

        let (columns, rows) = terminal_dimensions();
        if columns == 0 || rows == 0 {
            return Ok(());
        }

        self.hold_size(target_session, columns, rows);

        let scrollback_start = if self.scroll_offset > 0 {
            "-2000"
        } else {
            "-300"
        };
        let Ok(captured) = self.ui.run(&[
            "capture-pane",
            "-p",
            "-e",
            "-N",
            "-S",
            scrollback_start,
            "-t",
            &format!("={target_session}:"),
        ]) else {
            return Ok(());
        };

        let lines = strip::prepare_lines(&captured);
        let max_scroll = lines.len().saturating_sub(rows);
        if self.scroll_offset > max_scroll {
            self.scroll_offset = max_scroll;
        }

        let mut frame = String::with_capacity(columns * rows + 256);
        frame.push_str("\x1b[H");
        if self.scroll_offset == 0 {
            let start = lines.len().saturating_sub(rows);
            for row_index in 0..rows {
                if let Some(line) = lines.get(start + row_index) {
                    frame.push_str(&strip::clip_ansi(line, columns));
                }
                frame.push_str("\x1b[0m\x1b[K");
                if row_index + 1 < rows {
                    frame.push_str("\r\n");
                }
            }
        } else {
            let content_rows = rows.saturating_sub(1);
            let end = lines.len().saturating_sub(self.scroll_offset);
            let start = end.saturating_sub(content_rows);
            for row_index in 0..content_rows {
                if let Some(line) = lines.get(start + row_index) {
                    frame.push_str(&strip::clip_ansi(line, columns));
                }
                frame.push_str("\x1b[0m\x1b[K\r\n");
            }
            let bar = format!(
                "  ↑ {} lines  ·  G live  ·  i interact  ·  q quit",
                self.scroll_offset
            );
            frame.push_str("\x1b[2m");
            frame.push_str(&strip::clip_ansi(&bar, columns));
            frame.push_str("\x1b[0m\x1b[K");
        }

        self.write_frame(frame)
    }

    fn hold_size(&mut self, session: &str, columns: usize, rows: usize) {
        let size = (session.to_owned(), columns, rows);
        if self.held_size.as_ref() == Some(&size) {
            return;
        }
        if self.size_holder.is_none() {
            self.size_holder = SizeHolder::attach(self.ui, session).ok();
        }
        let held = self
            .size_holder
            .as_mut()
            .is_some_and(|holder| holder.hold(session, columns, rows).is_ok());
        if held {
            self.held_size = Some(size);
        } else {
            self.size_holder = None;
        }
    }

    fn ready_for_local_switch(&self) -> bool {
        if !self.has_shown_once {
            return true;
        }
        self.focus_changed_at
            .is_none_or(|since| since.elapsed() >= LOCAL_DEBOUNCE)
    }

    fn start_remote_proxy(&mut self, target: &str) {
        let (sender, receiver) = mpsc::channel();
        let worker_ui = self.ui.clone();
        let tx_program = self.tx_program.clone();
        let tx_arguments = self.tx_arguments.clone();
        let target_owned = target.to_owned();
        thread::spawn(move || {
            let result = tx_client::remote::ensure_proxy_via(
                &worker_ui,
                &tx_program,
                &tx_arguments,
                &target_owned,
            );
            let _ = sender.send(result);
        });
        self.pending_proxy = Some(PendingProxy {
            target: target.to_owned(),
            receiver,
        });
    }

    fn attach_or_switch(&mut self, target_session: &str) -> io::Result<()> {
        if let Some(active) = &self.active
            && active.session == target_session
        {
            return Ok(());
        }

        if self.active.is_some()
            && let Some(tty) = self.own_tty.clone()
        {
            let target_flag = format!("={target_session}");
            let switched = self
                .ui
                .run(&["switch-client", "-c", &tty, "-t", &target_flag])
                .is_ok()
                || {
                    thread::sleep(SWITCH_RETRY_DELAY);
                    self.ui
                        .run(&["switch-client", "-c", &tty, "-t", &target_flag])
                        .is_ok()
                };
            if switched {
                if let Some(active) = self.active.as_mut() {
                    active.session = target_session.to_owned();
                }
                self.displayed_session = Some(target_session.to_owned());
                self.publish_shows(target_session);
                return Ok(());
            }
            self.detach_active();
        }

        // Restore cooked terminal mode and leave alt-screen before handing the TTY to tmux.
        self.viewer_terminal = None;
        self.last_frame = None;
        let child = self
            .ui
            .command(&["attach-session", "-t", &format!("={target_session}")])
            .env_remove("TMUX")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;

        self.active = Some(ActiveAttach {
            child,
            session: target_session.to_owned(),
        });
        self.displayed_session = Some(target_session.to_owned());
        self.has_shown_once = true;
        self.publish_shows(target_session);
        Ok(())
    }

    fn detach_active(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        if let Some(tty) = self.own_tty.as_deref() {
            self.ui.quiet(&["detach-client", "-t", tty]);
        }
        let deadline = Instant::now() + DETACH_WAIT_TIMEOUT;
        loop {
            match active.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = active.child.kill();
                    let _ = active.child.wait();
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(15)),
            }
        }
        self.last_frame = None;
    }

    fn publish_shows_entry(&mut self, entry: &FocusEntry) {
        let token = if tx_client::remote::split_target(&entry.name).is_some()
            || entry.sid.is_empty()
        {
            entry.name.clone()
        } else {
            entry.sid.clone()
        };
        self.publish_shows(&token);
    }

    fn publish_shows(&mut self, target: &str) {
        if self.published_target.as_deref() == Some(target) {
            return;
        }
        self.published_target = Some(target.to_owned());
        if self.owns_peek_session
            && let Some(session) = self.own_session.as_deref()
        {
            let _ = self.ui.set_session_option(session, SHOWS_OPTION, target);
        }
        self.ui.refresh_labels();
    }

    fn clear_shows(&mut self) {
        if self.published_target.take().is_none() {
            return;
        }
        if self.owns_peek_session
            && let Some(session) = self.own_session.as_deref()
        {
            unset_session_option(self.ui, session, SHOWS_OPTION);
        }
        self.ui.refresh_labels();
    }

    fn draw_status(&mut self, title: &str, detail: &str, hint: &str) -> io::Result<()> {
        self.ensure_viewer_terminal()?;
        let frame = format!(
            "\x1b[0m\x1b[2J\x1b[H\r\n  \x1b[1m{title}\x1b[0m\r\n  \x1b[2m{detail}\x1b[0m\r\n\r\n  \x1b[2m{hint}\x1b[0m\r\n"
        );
        self.write_frame(frame)
    }

    fn write_frame(&mut self, frame: String) -> io::Result<()> {
        if self.last_frame.as_deref() == Some(frame.as_str()) {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(frame.as_bytes())?;
        stdout.flush()?;
        self.last_frame = Some(frame);
        Ok(())
    }
}

fn terminal_dimensions() -> (usize, usize) {
    match terminal::size() {
        Ok((columns, rows)) if columns > 0 && rows > 0 => (usize::from(columns), usize::from(rows)),
        _ => (80, 24),
    }
}
