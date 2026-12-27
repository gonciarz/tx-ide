//! Live companion session (`tx timeline peek [--key NAME] [--open]`): a separate `tx` process
//! linked to the timeline's focused lane for both local agents and remote `<host>:<agent>` agents.
//!
//! Renders a clean, flicker-free stripped-text view of the focused session's conversation with
//! the bottom Claude / Codex / Antigravity input box stripped and instant scrollback
//! (`j`/`k`, `Ctrl-u`/`Ctrl-d`, `PageUp`/`PageDown`, mouse wheel, `g`/`G`).
//!
//! Focus observation and all tmux switching / sizing / capture work run off the UI thread behind
//! a single-element latest-wins queue, so timeline navigation never waits on peek and rapid moves
//! drop skipped lanes without building a backlog.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, Event,
    KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{self, disable_raw_mode, enable_raw_mode};

use tx_client::show::Show;
use tx_client::theme::active;
use tx_client::tmux::{BADGE_OPTION, PREVIEW_CLIENT_TERM, SHOWS_OPTION, Ui};
use tx_client::views::{self, ViewKind, ViewRequest};
use tx_core::TxCore;
use tx_core::host::user_config::GlyphTier;

use crate::focus::{self, FocusEntry};
use crate::strip;

/// How often the focus observer polls `@tx-timeline-focus`.
const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How often the worker refreshes captured text for a settled live session.
const CAPTURE_INTERVAL: Duration = Duration::from_millis(80);
/// Main-thread UI event poll cadence for responsive scrolling and frame updates.
const UI_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Uniform settle window after any cursor move before switching targets, resizing `SizeHolder`,
/// or updating `@tx-shows` (coalesces both key-repeat and rapid manual taps).
const SETTLE_DEBOUNCE: Duration = Duration::from_millis(150);
/// Longer dwell before opening a brand-new SSH remote proxy for an unproxied remote lane.
const REMOTE_OPEN_DWELL: Duration = Duration::from_millis(350);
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

/// Terminal guard active for the lifetime of the text viewer. Dropping it restores cooked mode
/// and leaves the alternate screen cleanly.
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
    generation: u64,
    entry: FocusEntry,
    changed_at: Instant,
    receiver: Receiver<Result<String, String>>,
}

struct SizeHolder {
    child: Child,
    commands: ChildStdin,
}

impl SizeHolder {
    /// Not read-only: from tmux 3.7 such a client makes `send-keys` fail for others.
    fn attach(ui: &Ui, session: &str) -> io::Result<Self> {
        let mut child = ui
            .command(&[
                "-C",
                "attach-session",
                "-f",
                "no-output",
                "-t",
                &format!("={session}"),
            ])
            .env_remove("TMUX")
            .env("TERM", PREVIEW_CLIENT_TERM)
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

fn focus_identity(entry: Option<&FocusEntry>) -> Option<(&str, &str)> {
    entry.map(|item| (item.sid.as_str(), item.name.as_str()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingSelection {
    generation: u64,
    entry: Option<FocusEntry>,
    changed_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewerViewport {
    columns: usize,
    rows: usize,
    deep_scrollback: bool,
    size_reclaim_generation: u64,
}

struct SelectionQueueState {
    initialized: bool,
    latest: Option<FocusEntry>,
    generation: u64,
    changed_at: Instant,
    pending: Option<PendingSelection>,
    viewport: ViewerViewport,
    viewport_dirty: bool,
    closed: bool,
}

/// Single-element latest-wins queue linking the focus observer and UI viewport to the async
/// switcher worker. Queue depth is strictly <= 1: every newer selection overwrites any pending
/// switch request and bumps `generation` so in-flight work for a skipped lane aborts immediately.
struct SelectionQueue {
    lock: Mutex<SelectionQueueState>,
    signal: Condvar,
}

impl SelectionQueue {
    fn new(columns: usize, rows: usize) -> Self {
        Self {
            lock: Mutex::new(SelectionQueueState {
                initialized: false,
                latest: None,
                generation: 0,
                changed_at: Instant::now(),
                pending: None,
                viewport: ViewerViewport {
                    columns,
                    rows,
                    deep_scrollback: false,
                    size_reclaim_generation: 0,
                },
                viewport_dirty: false,
                closed: false,
            }),
            signal: Condvar::new(),
        }
    }

    /// Records the latest observed focus. Overwrites any unstarted pending selection so skipped
    /// lanes are dropped immediately rather than queued.
    fn observe(&self, entry: Option<FocusEntry>, now: Instant) {
        let mut state = self.lock.lock().expect("selection queue lock");
        if state.initialized && state.latest == entry {
            return;
        }
        let identity_changed =
            !state.initialized || focus_identity(entry.as_ref()) != focus_identity(state.latest.as_ref());
        state.initialized = true;
        if identity_changed {
            state.generation += 1;
            state.changed_at = now;
        }
        state.latest = entry.clone();
        state.pending = Some(PendingSelection {
            generation: state.generation,
            entry,
            changed_at: state.changed_at,
        });
        self.signal.notify_all();
    }

    #[cfg(test)]
    fn current_generation(&self) -> u64 {
        self.lock.lock().expect("selection queue lock").generation
    }

    fn is_superseded(&self, generation: u64) -> bool {
        let state = self.lock.lock().expect("selection queue lock");
        state.closed || state.generation != generation
    }

    fn is_closed(&self) -> bool {
        self.lock.lock().expect("selection queue lock").closed
    }

    fn update_viewport(
        &self,
        columns: usize,
        rows: usize,
        deep_scrollback: bool,
        reclaim_size: bool,
    ) {
        let mut state = self.lock.lock().expect("selection queue lock");
        let changed = state.viewport.columns != columns
            || state.viewport.rows != rows
            || state.viewport.deep_scrollback != deep_scrollback
            || reclaim_size;
        if !changed {
            return;
        }
        state.viewport.columns = columns;
        state.viewport.rows = rows;
        state.viewport.deep_scrollback = deep_scrollback;
        if reclaim_size {
            state.viewport.size_reclaim_generation += 1;
        }
        state.viewport_dirty = true;
        self.signal.notify_all();
    }

    fn viewport(&self) -> ViewerViewport {
        self.lock.lock().expect("selection queue lock").viewport
    }

    fn take_viewport_dirty(&self) -> bool {
        let mut state = self.lock.lock().expect("selection queue lock");
        std::mem::take(&mut state.viewport_dirty)
    }

    /// Takes the single pending selection if its settle window has elapsed (or immediately before
    /// any target has been shown). Otherwise returns the remaining time until it becomes ready.
    fn take_ready(
        &self,
        has_shown_once: bool,
        now: Instant,
    ) -> Result<PendingSelection, Option<Duration>> {
        let mut state = self.lock.lock().expect("selection queue lock");
        let Some(pending) = state.pending.as_ref() else {
            return Err(None);
        };
        if !has_shown_once {
            return Ok(state.pending.take().expect("pending selection present"));
        }
        let elapsed = now.saturating_duration_since(pending.changed_at);
        if elapsed >= SETTLE_DEBOUNCE {
            return Ok(state.pending.take().expect("pending selection present"));
        }
        Err(Some(SETTLE_DEBOUNCE - elapsed))
    }

    /// Waits up to `duration` unless a new selection, viewport change, or close arrives first.
    fn wait_for_change(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let state = self.lock.lock().expect("selection queue lock");
        if state.closed || state.viewport_dirty {
            return;
        }
        let _ = self
            .signal
            .wait_timeout(state, duration)
            .expect("selection queue wait");
    }

    /// Sleeps the focus observer up to `duration`, waking immediately on `close()`.
    fn wait_observer(&self, duration: Duration) -> bool {
        let state = self.lock.lock().expect("selection queue lock");
        if state.closed {
            return false;
        }
        let (state, _) = self
            .signal
            .wait_timeout(state, duration)
            .expect("selection queue observer wait");
        !state.closed
    }

    fn close(&self) {
        let mut state = self.lock.lock().expect("selection queue lock");
        state.closed = true;
        self.signal.notify_all();
    }
}

enum ViewContent {
    Lines {
        session: String,
        lines: Vec<String>,
    },
    Status {
        title: String,
        detail: String,
        hint: String,
    },
}

/// Creates (or reuses) the managed `timeline-peek[-<key>]` `tx` session and optionally shows it.
pub fn open_session(
    core: &TxCore,
    key: Option<&str>,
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

/// Runs the foreground stripped-text follower loop in the current pane/terminal.
pub fn run(core: &TxCore, key: Option<&str>) -> io::Result<()> {
    install_signal_handlers();

    let ui = Ui::from_core(core);
    let own_pane = ui.current_pane_id();
    let own_session = ui.current_session_name();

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

    let _viewer_terminal = ViewerTerminal::enter()?;
    let (columns, rows) = terminal_dimensions();
    let queue = Arc::new(SelectionQueue::new(columns, rows));
    let (content_sender, content_receiver) = mpsc::channel();

    let observer_queue = Arc::clone(&queue);
    let observer_ui = ui.clone();
    let observer_key = key.map(str::to_owned);
    let observer_handle = thread::spawn(move || {
        run_focus_observer(observer_ui, observer_key, observer_queue);
    });

    let worker_queue = Arc::clone(&queue);
    let worker_ui = ui.clone();
    let remote_cache_directory = tx_client::remote::cache_directory(core);
    let worker_handle = thread::spawn(move || {
        let mut worker = PeekWorker {
            ui: worker_ui,
            queue: worker_queue,
            sender: content_sender,
            own_session,
            owns_peek_session,
            tx_program,
            tx_arguments,
            remote_cache_directory,
            opened_proxy: None,
            channel_label,
            published_target: None,
            has_shown_once: false,
            pending_proxy: None,
            remote_error: None,
            waiting_remote: None,
            size_holder: None,
            held_size: None,
            displayed_session: None,
            displayed_generation: 0,
        };
        worker.run();
    });

    let mut viewer = PeekViewer {
        queue: Arc::clone(&queue),
        content_receiver,
        current_content: None,
        displayed_session: None,
        scroll_offset: 0,
        last_frame: None,
    };

    let result = viewer.run();

    queue.close();
    let _ = observer_handle.join();
    let _ = worker_handle.join();
    result
}

fn run_focus_observer(ui: Ui, key: Option<String>, queue: Arc<SelectionQueue>) {
    loop {
        if STOP_REQUESTED.load(Ordering::SeqCst) || queue.is_closed() {
            break;
        }
        let entry = focus::read(&ui, key.as_deref());
        queue.observe(entry, Instant::now());
        if !queue.wait_observer(FOCUS_POLL_INTERVAL) {
            break;
        }
    }
}

struct WaitingRemote {
    generation: u64,
    entry: FocusEntry,
    changed_at: Instant,
}

struct PeekWorker {
    ui: Ui,
    queue: Arc<SelectionQueue>,
    sender: Sender<ViewContent>,
    own_session: Option<String>,
    owns_peek_session: bool,
    tx_program: PathBuf,
    tx_arguments: Vec<String>,
    remote_cache_directory: PathBuf,
    /// The proxy session that was just opened: shown even if the sync is behind on its agent.
    opened_proxy: Option<String>,
    channel_label: String,
    published_target: Option<String>,
    has_shown_once: bool,
    pending_proxy: Option<PendingProxy>,
    remote_error: Option<(String, String)>,
    waiting_remote: Option<WaitingRemote>,
    size_holder: Option<SizeHolder>,
    held_size: Option<(String, usize, usize, u64)>,
    displayed_session: Option<String>,
    displayed_generation: u64,
}

impl PeekWorker {
    fn run(&mut self) {
        let mut next_capture = Instant::now();
        while !STOP_REQUESTED.load(Ordering::SeqCst) && !self.queue.is_closed() {
            if let Some(completed) = self.poll_pending_proxy()
                && !self.queue.is_superseded(completed.generation)
            {
                self.apply_selection(completed);
                next_capture = Instant::now() + CAPTURE_INTERVAL;
                continue;
            }

            let now = Instant::now();
            let pending_wait = match self.queue.take_ready(self.has_shown_once, now) {
                Ok(selection) => {
                    self.waiting_remote = None;
                    self.pending_proxy = None;
                    self.remote_error = None;
                    self.apply_selection(selection);
                    next_capture = Instant::now() + CAPTURE_INTERVAL;
                    continue;
                }
                Err(remaining) => remaining,
            };

            let remote_wait = if let Some(waiting) = &self.waiting_remote {
                if self.queue.is_superseded(waiting.generation) {
                    self.waiting_remote = None;
                    self.pending_proxy = None;
                    None
                } else {
                    let elapsed = now.saturating_duration_since(waiting.changed_at);
                    if elapsed >= REMOTE_OPEN_DWELL {
                        let ready = self.waiting_remote.take().expect("waiting remote");
                        self.apply_selection(PendingSelection {
                            generation: ready.generation,
                            entry: Some(ready.entry),
                            changed_at: ready.changed_at,
                        });
                        next_capture = Instant::now() + CAPTURE_INTERVAL;
                        continue;
                    }
                    Some(REMOTE_OPEN_DWELL - elapsed)
                }
            } else {
                None
            };

            let viewport_dirty = self.queue.take_viewport_dirty();
            if let Some(session) = self.displayed_session.clone()
                && pending_wait.is_none()
                && self.waiting_remote.is_none()
                && (viewport_dirty || now >= next_capture)
            {
                self.refresh_displayed(&session, self.displayed_generation);
                next_capture = Instant::now() + CAPTURE_INTERVAL;
                continue;
            }

            let mut wait = CAPTURE_INTERVAL;
            if let Some(remaining) = pending_wait {
                wait = wait.min(remaining);
            }
            if let Some(remaining) = remote_wait {
                wait = wait.min(remaining);
            }
            if self.displayed_session.is_some() && self.waiting_remote.is_none() {
                wait = wait.min(next_capture.saturating_duration_since(Instant::now()));
            }
            self.queue.wait_for_change(wait);
        }
        self.release_size_holder();
    }

    fn poll_pending_proxy(&mut self) -> Option<PendingSelection> {
        let pending = self.pending_proxy.as_ref()?;
        match pending.receiver.try_recv() {
            Ok(Ok(session)) => {
                self.opened_proxy = Some(session);
                let completed = self.pending_proxy.take().expect("pending proxy");
                self.remote_error = None;
                Some(PendingSelection {
                    generation: completed.generation,
                    entry: Some(completed.entry),
                    changed_at: completed.changed_at,
                })
            }
            Ok(Err(error)) => {
                let completed = self.pending_proxy.take().expect("pending proxy");
                self.remote_error = Some((completed.entry.name.clone(), error));
                Some(PendingSelection {
                    generation: completed.generation,
                    entry: Some(completed.entry),
                    changed_at: completed.changed_at,
                })
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                let completed = self.pending_proxy.take().expect("pending proxy");
                self.remote_error = Some((
                    completed.entry.name.clone(),
                    "remote proxy opener aborted".to_owned(),
                ));
                Some(PendingSelection {
                    generation: completed.generation,
                    entry: Some(completed.entry),
                    changed_at: completed.changed_at,
                })
            }
        }
    }

    fn apply_selection(&mut self, selection: PendingSelection) {
        let generation = selection.generation;
        if self.queue.is_superseded(generation) {
            return;
        }

        let Some(entry) = selection.entry else {
            self.displayed_session = None;
            self.release_size_holder();
            self.send_status(
                self.channel_label.clone(),
                "waiting for timeline focus".to_owned(),
                "move cursor in tx timeline (or prefix+T)  ·  q quit".to_owned(),
            );
            if !self.queue.is_superseded(generation) {
                self.clear_shows();
            }
            return;
        };

        if !entry.live {
            self.displayed_session = None;
            self.has_shown_once = true;
            self.release_size_holder();
            let detail = if entry.meta.is_empty() {
                "ended".to_owned()
            } else {
                format!("ended  ·  {}", entry.meta)
            };
            self.send_status(
                entry.name.clone(),
                detail,
                "j/k in timeline  ·  A artifacts  ·  q quit".to_owned(),
            );
            if !self.queue.is_superseded(generation) {
                self.publish_shows_entry(&entry);
            }
            return;
        }

        if let Some((host, agent)) = tx_client::remote::split_target(&entry.name) {
            let proxy_session = tx_client::remote::proxy_session_name(host, agent);
            let just_opened = self.opened_proxy.take().as_ref() == Some(&proxy_session);
            if just_opened
                || tx_client::remote::reusable_proxy(
                    &self.ui,
                    &self.remote_cache_directory,
                    host,
                    agent,
                )
                .is_some()
            {
                if !self.queue.is_superseded(generation) {
                    self.show_live_session(&proxy_session, generation);
                }
                return;
            }
            if self.queue.is_superseded(generation) {
                return;
            }

            if let Some(reason) = self
                .remote_error
                .as_ref()
                .filter(|(failed_target, _)| failed_target == &entry.name)
                .map(|(_, reason)| reason.clone())
            {
                self.displayed_session = None;
                self.has_shown_once = true;
                self.release_size_holder();
                self.send_status(
                    entry.name.clone(),
                    reason,
                    "move cursor in timeline  ·  q quit".to_owned(),
                );
                if !self.queue.is_superseded(generation) {
                    self.publish_shows_entry(&entry);
                }
                return;
            }

            let elapsed = Instant::now().saturating_duration_since(selection.changed_at);
            if elapsed < REMOTE_OPEN_DWELL {
                self.waiting_remote = Some(WaitingRemote {
                    generation,
                    entry,
                    changed_at: selection.changed_at,
                });
                return;
            }

            self.displayed_session = None;
            self.has_shown_once = true;
            self.release_size_holder();
            self.send_status(
                entry.name.clone(),
                "connecting remote proxy...".to_owned(),
                "move cursor in timeline to cancel  ·  q quit".to_owned(),
            );
            if self.queue.is_superseded(generation) {
                return;
            }
            self.publish_shows_entry(&entry);
            if self.queue.is_superseded(generation) {
                return;
            }
            if self
                .pending_proxy
                .as_ref()
                .is_none_or(|pending| pending.entry.name != entry.name)
            {
                self.start_remote_proxy(generation, entry, selection.changed_at);
            }
            return;
        }

        // Local agent session.
        if !self.ui.has_session(&entry.name) {
            if self.queue.is_superseded(generation) {
                return;
            }
            self.displayed_session = None;
            self.has_shown_once = true;
            self.release_size_holder();
            self.send_status(
                entry.name.clone(),
                "session not running".to_owned(),
                "move cursor in timeline  ·  q quit".to_owned(),
            );
            if !self.queue.is_superseded(generation) {
                self.publish_shows_entry(&entry);
            }
            return;
        }

        if !self.queue.is_superseded(generation) {
            self.show_live_session(&entry.name, generation);
        }
    }

    fn show_live_session(&mut self, target_session: &str, generation: u64) {
        if self.own_session.as_deref() == Some(target_session) {
            self.displayed_session = None;
            self.has_shown_once = true;
            self.release_size_holder();
            self.send_status(
                target_session.to_owned(),
                "cannot peek own session".to_owned(),
                "move cursor in timeline  ·  q quit".to_owned(),
            );
            if !self.queue.is_superseded(generation) {
                self.clear_shows();
            }
            return;
        }

        self.displayed_session = Some(target_session.to_owned());
        self.displayed_generation = generation;
        self.has_shown_once = true;

        self.refresh_displayed(target_session, generation);

        if !self.queue.is_superseded(generation) {
            self.publish_shows(target_session);
        }
    }

    fn refresh_displayed(&mut self, target_session: &str, generation: u64) {
        if self.queue.is_superseded(generation) {
            return;
        }
        let viewport = self.queue.viewport();
        if viewport.columns == 0 || viewport.rows == 0 {
            return;
        }

        self.hold_size(
            target_session,
            viewport.columns,
            viewport.rows,
            viewport.size_reclaim_generation,
        );

        if self.queue.is_superseded(generation) {
            return;
        }

        let scrollback_start = if viewport.deep_scrollback {
            "-2000"
        } else {
            "-300"
        };
        let captured = match self.ui.run(&[
            "capture-pane",
            "-p",
            "-e",
            "-N",
            "-S",
            scrollback_start,
            "-t",
            &format!("={target_session}:"),
        ]) {
            Ok(output) => output,
            Err(_) => {
                if !self.queue.is_superseded(generation) && !self.ui.has_session(target_session) {
                    self.displayed_session = None;
                    self.release_size_holder();
                    self.send_status(
                        target_session.to_owned(),
                        "session not running".to_owned(),
                        "move cursor in timeline  ·  q quit".to_owned(),
                    );
                }
                return;
            }
        };

        if self.queue.is_superseded(generation) {
            return;
        }

        let lines = strip::prepare_lines(&captured);
        let _ = self.sender.send(ViewContent::Lines {
            session: target_session.to_owned(),
            lines,
        });
    }

    fn hold_size(
        &mut self,
        session: &str,
        columns: usize,
        rows: usize,
        reclaim_generation: u64,
    ) {
        let size = (session.to_owned(), columns, rows, reclaim_generation);
        if self.held_size.as_ref() == Some(&size) {
            return;
        }
        if self.size_holder.is_none() {
            self.size_holder = SizeHolder::attach(&self.ui, session).ok();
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

    fn release_size_holder(&mut self) {
        self.size_holder = None;
        self.held_size = None;
    }

    fn start_remote_proxy(&mut self, generation: u64, entry: FocusEntry, changed_at: Instant) {
        let (sender, receiver) = mpsc::channel();
        let worker_ui = self.ui.clone();
        let tx_program = self.tx_program.clone();
        let tx_arguments = self.tx_arguments.clone();
        let cache_directory = self.remote_cache_directory.clone();
        let target_owned = entry.name.clone();
        thread::spawn(move || {
            let result = tx_client::remote::ensure_proxy_via(
                &worker_ui,
                &tx_program,
                &tx_arguments,
                &cache_directory,
                &target_owned,
            );
            let _ = sender.send(result);
        });
        self.pending_proxy = Some(PendingProxy {
            generation,
            entry,
            changed_at,
            receiver,
        });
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
            unset_session_option(&self.ui, session, SHOWS_OPTION);
        }
        self.ui.refresh_labels();
    }

    fn send_status(&self, title: String, detail: String, hint: String) {
        let _ = self.sender.send(ViewContent::Status {
            title,
            detail,
            hint,
        });
    }
}

struct PeekViewer {
    queue: Arc<SelectionQueue>,
    content_receiver: Receiver<ViewContent>,
    current_content: Option<ViewContent>,
    displayed_session: Option<String>,
    scroll_offset: usize,
    last_frame: Option<String>,
}

impl PeekViewer {
    fn run(&mut self) -> io::Result<()> {
        while !STOP_REQUESTED.load(Ordering::SeqCst) {
            let mut content_updated = false;
            while let Ok(content) = self.content_receiver.try_recv() {
                match &content {
                    ViewContent::Lines { session, .. } => {
                        if self.displayed_session.as_deref() != Some(session.as_str()) {
                            self.displayed_session = Some(session.clone());
                            self.scroll_offset = 0;
                            self.last_frame = None;
                        }
                    }
                    ViewContent::Status { .. } => {
                        self.displayed_session = None;
                        self.scroll_offset = 0;
                    }
                }
                self.current_content = Some(content);
                content_updated = true;
            }

            if content_updated {
                self.render()?;
            }

            if event::poll(UI_POLL_INTERVAL)? {
                let mut should_render = false;
                if self.handle_event(event::read()?, &mut should_render) {
                    break;
                }
                while event::poll(Duration::ZERO)? {
                    if self.handle_event(event::read()?, &mut should_render) {
                        return Ok(());
                    }
                }
                if should_render {
                    self.render()?;
                }
            }
        }
        Ok(())
    }

    fn handle_event(&mut self, incoming: Event, should_render: &mut bool) -> bool {
        let (columns, rows) = terminal_dimensions();
        let half_page = (rows / 2).max(1);
        let reclaim_size = incoming != Event::FocusLost;
        let previous_scroll = self.scroll_offset;

        match incoming {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('q') => return true,
                    KeyCode::Char('c') if control => return true,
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
                *should_render = true;
            }
            _ => {}
        }

        if self.scroll_offset != previous_scroll {
            *should_render = true;
        }
        self.queue.update_viewport(
            columns,
            rows,
            self.scroll_offset > 0,
            reclaim_size,
        );
        false
    }

    fn render(&mut self) -> io::Result<()> {
        let Some(content) = self.current_content.as_ref() else {
            return Ok(());
        };
        let frame = match content {
            ViewContent::Status {
                title,
                detail,
                hint,
            } => format!(
                "\x1b[0m\x1b[2J\x1b[H\r\n  \x1b[1m{title}\x1b[0m\r\n  \x1b[2m{detail}\x1b[0m\r\n\r\n  \x1b[2m{hint}\x1b[0m\r\n"
            ),
            ViewContent::Lines { lines, .. } => {
                let (columns, rows) = terminal_dimensions();
                if columns == 0 || rows == 0 {
                    return Ok(());
                }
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
                    let bar = format!("  ↑ {} lines  ·  G live  ·  q quit", self.scroll_offset);
                    frame.push_str("\x1b[2m");
                    frame.push_str(&strip::clip_ansi(&bar, columns));
                    frame.push_str("\x1b[0m\x1b[K");
                }
                frame
            }
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn focus_entry(name: &str, live: bool) -> FocusEntry {
        FocusEntry {
            name: name.to_owned(),
            sid: name.to_owned(),
            live,
            state: if live { "idle" } else { "ended" }.to_owned(),
            meta: String::new(),
        }
    }

    #[test]
    fn queue_delivers_first_selection_immediately() {
        let queue = SelectionQueue::new(100, 30);
        let start = Instant::now();
        queue.observe(Some(focus_entry("agent-1", true)), start);

        let selection = queue
            .take_ready(false, start)
            .expect("initial selection should be ready without debounce");
        assert_eq!(
            selection.entry.as_ref().map(|entry| entry.name.as_str()),
            Some("agent-1")
        );
        assert!(queue.take_ready(true, start).is_err());
    }

    #[test]
    fn queue_drops_skipped_selections_and_keeps_only_latest() {
        let queue = SelectionQueue::new(100, 30);
        let start = Instant::now();
        queue.observe(Some(focus_entry("agent-1", true)), start);
        let _ = queue.take_ready(false, start).expect("initial");

        // Rapid burst across live and ended lanes before settle expires.
        let first_move = start + Duration::from_millis(30);
        let second_move = start + Duration::from_millis(60);
        let third_move = start + Duration::from_millis(120);
        let fourth_move = start + Duration::from_millis(200);
        queue.observe(Some(focus_entry("agent-2", true)), first_move);
        queue.observe(Some(focus_entry("ended-1", false)), second_move);
        queue.observe(Some(focus_entry("agent-3", true)), third_move);
        queue.observe(Some(focus_entry("agent-4", true)), fourth_move);

        // Before settle window expires after fourth_move, nothing is taken (no backlog!).
        assert!(
            queue
                .take_ready(true, fourth_move + Duration::from_millis(100))
                .is_err()
        );

        // Once settled after fourth_move, ONLY agent-4 is delivered; earlier moves are gone.
        let settled = queue
            .take_ready(true, fourth_move + SETTLE_DEBOUNCE)
            .expect("settled selection");
        assert_eq!(
            settled.entry.as_ref().map(|entry| entry.name.as_str()),
            Some("agent-4")
        );
        assert_eq!(
            queue.take_ready(true, fourth_move + SETTLE_DEBOUNCE),
            Err(None)
        );
    }

    #[test]
    fn queue_applies_uniform_settle_debounce_to_ended_lanes() {
        let queue = SelectionQueue::new(100, 30);
        let start = Instant::now();
        queue.observe(Some(focus_entry("agent-1", true)), start);
        let _ = queue.take_ready(false, start).expect("initial");

        let moved_at = start + Duration::from_millis(50);
        queue.observe(Some(focus_entry("ended-1", false)), moved_at);

        // Ended lane must wait for the same SETTLE_DEBOUNCE instead of flashing immediately.
        assert!(matches!(
            queue.take_ready(true, moved_at + Duration::from_millis(40)),
            Err(Some(_))
        ));
        let settled = queue
            .take_ready(true, moved_at + SETTLE_DEBOUNCE)
            .expect("ended lane ready after settle");
        assert_eq!(
            settled.entry.as_ref().map(|entry| entry.name.as_str()),
            Some("ended-1")
        );
    }

    #[test]
    fn queue_marks_in_flight_generation_superseded_immediately() {
        let queue = SelectionQueue::new(100, 30);
        let start = Instant::now();
        queue.observe(Some(focus_entry("agent-1", true)), start);
        let first = queue.take_ready(false, start).expect("initial");
        assert!(!queue.is_superseded(first.generation));

        queue.observe(
            Some(focus_entry("agent-2", true)),
            start + Duration::from_millis(10),
        );
        assert!(queue.is_superseded(first.generation));
        assert!(!queue.is_superseded(queue.current_generation()));
    }

    #[test]
    fn queue_delivers_same_lane_status_change_without_resetting_debounce() {
        let queue = SelectionQueue::new(100, 30);
        let start = Instant::now();
        queue.observe(Some(focus_entry("agent-1", true)), start);
        let _ = queue.take_ready(false, start).expect("initial");

        let later = start + SETTLE_DEBOUNCE + Duration::from_secs(1);
        queue.observe(Some(focus_entry("agent-1", false)), later);

        let update = queue
            .take_ready(true, later)
            .expect("same-lane transition should apply immediately");
        assert_eq!(update.entry.as_ref().map(|entry| entry.live), Some(false));
    }
}
