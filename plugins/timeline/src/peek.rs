//! Live companion session (`tx timeline peek [--key NAME] [--open]`): a separate `tx` process
//! linked to the timeline's focused lane for both local agents and remote `<host>:<agent>` agents.
//!
//! Renders a clean, flicker-free stripped-text view of the focused session's conversation with
//! the bottom Claude / Codex / Antigravity input box stripped and instant scrollback
//! (`j`/`k`, `Ctrl-u`/`Ctrl-d`, `PageUp`/`PageDown`, mouse wheel, `g`/`G`), plus `m`/`M` to
//! open the shared typed/voice message drawer for the shown session while staying view-only
//! otherwise.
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
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{self, disable_raw_mode, enable_raw_mode};

use tx_client::message::{
    DRAWER_HEIGHT, MessageAction, MessageBox, Messenger, deliver_as_operator,
};
use tx_client::show::Show;
use tx_client::theme::{Role, active};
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
/// How long a transient confirmation or error notice stays visible on the bottom row.
const NOTICE_TTL: Duration = Duration::from_secs(4);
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
        execute!(
            stdout,
            EnableMouseCapture,
            EnableFocusChange,
            EnableBracketedPaste
        )?;
        stdout.flush()?;
        Ok(Some(Self))
    }
}

impl Drop for ViewerTerminal {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            DisableBracketedPaste,
            DisableMouseCapture,
            DisableFocusChange
        );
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct MessageTarget {
    sid: String,
    name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PeekTarget {
    Live(MessageTarget),
    NotRunning(String),
    Unavailable(String),
}

enum ViewContent {
    Lines {
        session: String,
        target: MessageTarget,
        lines: Vec<String>,
    },
    Status {
        target: PeekTarget,
        title: String,
        detail: String,
        hint: String,
    },
}

impl ViewContent {
    fn target(&self) -> PeekTarget {
        match self {
            Self::Lines { target, .. } => PeekTarget::Live(target.clone()),
            Self::Status { target, .. } => target.clone(),
        }
    }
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
            displayed_target: None,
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
        messenger: Messenger::from_core(core),
        message_box: None,
        notice: None,
        deliver: |target: &MessageTarget, text: &str| {
            deliver_as_operator(core, &target.sid, &target.name, text)
        },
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
    displayed_target: Option<MessageTarget>,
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
            self.displayed_target = None;
            self.release_size_holder();
            self.send_status(
                PeekTarget::Unavailable("no session focused".to_owned()),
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
            self.displayed_target = None;
            self.has_shown_once = true;
            self.release_size_holder();
            let detail = if entry.meta.is_empty() {
                "ended".to_owned()
            } else {
                format!("ended  ·  {}", entry.meta)
            };
            self.send_status(
                PeekTarget::NotRunning(entry.name.clone()),
                entry.name.clone(),
                detail,
                "j/k in timeline  ·  A artifacts  ·  q quit".to_owned(),
            );
            if !self.queue.is_superseded(generation) {
                self.publish_shows_entry(&entry);
            }
            return;
        }

        let message_target = MessageTarget {
            sid: entry.sid.clone(),
            name: entry.name.clone(),
        };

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
                    self.show_live_session(&proxy_session, message_target, generation);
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
                self.displayed_target = None;
                self.has_shown_once = true;
                self.release_size_holder();
                self.send_status(
                    PeekTarget::Unavailable(format!("{}: {reason}", entry.name)),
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
            self.displayed_target = None;
            self.has_shown_once = true;
            self.release_size_holder();
            self.send_status(
                PeekTarget::Live(message_target),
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
            self.displayed_target = None;
            self.has_shown_once = true;
            self.release_size_holder();
            self.send_status(
                PeekTarget::NotRunning(entry.name.clone()),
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
            self.show_live_session(&entry.name, message_target, generation);
        }
    }

    fn show_live_session(&mut self, capture_session: &str, target: MessageTarget, generation: u64) {
        if self.own_session.as_deref() == Some(capture_session) {
            self.displayed_session = None;
            self.displayed_target = None;
            self.has_shown_once = true;
            self.release_size_holder();
            self.send_status(
                PeekTarget::Unavailable("cannot message own session".to_owned()),
                capture_session.to_owned(),
                "cannot peek own session".to_owned(),
                "move cursor in timeline  ·  q quit".to_owned(),
            );
            if !self.queue.is_superseded(generation) {
                self.clear_shows();
            }
            return;
        }

        self.displayed_session = Some(capture_session.to_owned());
        self.displayed_target = Some(target);
        self.displayed_generation = generation;
        self.has_shown_once = true;

        self.refresh_displayed(capture_session, generation);

        if !self.queue.is_superseded(generation) {
            self.publish_shows(capture_session);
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
                    let display_name = self
                        .displayed_target
                        .take()
                        .map_or_else(|| target_session.to_owned(), |target| target.name);
                    self.displayed_session = None;
                    self.release_size_holder();
                    self.send_status(
                        PeekTarget::NotRunning(display_name.clone()),
                        display_name,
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
        let target = self
            .displayed_target
            .clone()
            .unwrap_or_else(|| MessageTarget {
                sid: String::new(),
                name: target_session.to_owned(),
            });
        let _ = self.sender.send(ViewContent::Lines {
            session: target_session.to_owned(),
            target,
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

    fn send_status(&self, target: PeekTarget, title: String, detail: String, hint: String) {
        let _ = self.sender.send(ViewContent::Status {
            target,
            title,
            detail,
            hint,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeKind {
    Status,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Notice {
    kind: NoticeKind,
    text: String,
    expires_at: Instant,
}

struct PeekViewer<D> {
    queue: Arc<SelectionQueue>,
    content_receiver: Receiver<ViewContent>,
    current_content: Option<ViewContent>,
    displayed_session: Option<String>,
    scroll_offset: usize,
    last_frame: Option<Vec<u8>>,
    messenger: Messenger,
    message_box: Option<(MessageTarget, MessageBox)>,
    notice: Option<Notice>,
    deliver: D,
}

impl<D> PeekViewer<D>
where
    D: FnMut(&MessageTarget, &str) -> Result<String, String>,
{
    fn run(&mut self) -> io::Result<()> {
        'viewer: while !STOP_REQUESTED.load(Ordering::SeqCst) {
            let mut needs_render = false;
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
                needs_render = true;
            }

            let now = Instant::now();
            if self.poll_message_submit(now) {
                needs_render = true;
            }
            if self.expire_notice(now) {
                needs_render = true;
            }

            if needs_render {
                self.render()?;
            }

            let poll_timeout = self.poll_timeout(Instant::now());
            if event::poll(poll_timeout)? {
                let mut should_render = false;
                if self.handle_event(event::read()?, &mut should_render) {
                    break 'viewer;
                }
                while event::poll(Duration::ZERO)? {
                    if self.handle_event(event::read()?, &mut should_render) {
                        break 'viewer;
                    }
                }
                if self.poll_message_submit(Instant::now()) {
                    should_render = true;
                }
                if should_render {
                    self.render()?;
                }
            }
        }
        self.cancel_open_message_box();
        Ok(())
    }

    fn poll_timeout(&self, now: Instant) -> Duration {
        let mut timeout = UI_POLL_INTERVAL;
        if let Some((_, message_box)) = &self.message_box
            && let Some(message_wait) = message_box.pending_timeout()
        {
            timeout = timeout.min(message_wait);
        }
        if let Some(notice) = &self.notice {
            timeout = timeout.min(notice.expires_at.saturating_duration_since(now));
        }
        timeout
    }

    fn set_notice(&mut self, kind: NoticeKind, text: String, now: Instant) {
        self.notice = Some(Notice {
            kind,
            text,
            expires_at: now + NOTICE_TTL,
        });
    }

    fn expire_notice(&mut self, now: Instant) -> bool {
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| now >= notice.expires_at)
        {
            self.notice = None;
            return true;
        }
        false
    }

    fn open_message_box(&mut self, code: char, now: Instant) {
        let target = match self.current_content.as_ref().map(ViewContent::target) {
            Some(PeekTarget::Live(target)) => target,
            Some(PeekTarget::NotRunning(name)) => {
                self.set_notice(NoticeKind::Error, format!("{name}: not running"), now);
                return;
            }
            Some(PeekTarget::Unavailable(reason)) => {
                self.set_notice(NoticeKind::Error, reason, now);
                return;
            }
            None => {
                self.set_notice(NoticeKind::Error, "no session focused".to_owned(), now);
                return;
            }
        };
        match self.messenger.open_for_key(code, &target.name) {
            Ok(message_box) => {
                self.notice = None;
                self.message_box = Some((target, message_box));
            }
            Err(reason) => self.set_notice(NoticeKind::Error, reason, now),
        }
    }

    fn submit_message(&mut self, target: &MessageTarget, text: &str, now: Instant) {
        match (self.deliver)(target, text) {
            Ok(confirmation) => self.set_notice(NoticeKind::Status, confirmation, now),
            Err(error) => self.set_notice(NoticeKind::Error, error, now),
        }
    }

    fn poll_message_submit(&mut self, now: Instant) -> bool {
        let Some((target, mut message_box)) = self.message_box.take() else {
            return false;
        };
        if let Some(text) = message_box.poll_submit() {
            self.submit_message(&target, &text, now);
            true
        } else {
            self.message_box = Some((target, message_box));
            false
        }
    }

    fn cancel_open_message_box(&mut self) {
        if let Some((_, mut message_box)) = self.message_box.take() {
            let _ = message_box.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
    }

    fn handle_event(&mut self, incoming: Event, should_render: &mut bool) -> bool {
        let (columns, rows) = terminal_dimensions();
        let half_page = (rows / 2).max(1);
        let reclaim_size = incoming != Event::FocusLost;
        let previous_scroll = self.scroll_offset;

        match incoming {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if let Some((target, mut message_box)) = self.message_box.take() {
                    match message_box.handle_key(key) {
                        MessageAction::Stay => self.message_box = Some((target, message_box)),
                        MessageAction::Cancel => {}
                        MessageAction::Submit(text) => {
                            self.submit_message(&target, &text, Instant::now());
                        }
                    }
                    *should_render = true;
                } else {
                    if self.notice.take().is_some() {
                        *should_render = true;
                    }
                    let control = key.modifiers.contains(KeyModifiers::CONTROL);
                    let alt = key.modifiers.contains(KeyModifiers::ALT);
                    match key.code {
                        KeyCode::Char('q') => return true,
                        KeyCode::Char('c') if control => return true,
                        KeyCode::Char(code) if !control && !alt && Messenger::accepts_key(code) => {
                            self.open_message_box(code, Instant::now());
                            *should_render = true;
                        }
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
            }
            Event::Paste(text) => {
                if let Some((_, message_box)) = &mut self.message_box {
                    message_box.handle_paste(&text);
                    *should_render = true;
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
        self.queue
            .update_viewport(columns, rows, self.scroll_offset > 0, reclaim_size);
        false
    }

    fn render(&mut self) -> io::Result<()> {
        let (columns, rows) = terminal_dimensions();
        if let Some(frame) = self.build_frame(columns, rows)? {
            self.write_frame(frame)?;
        }
        Ok(())
    }

    fn build_frame(&mut self, columns: usize, rows: usize) -> io::Result<Option<Vec<u8>>> {
        if columns == 0 || rows == 0 {
            return Ok(None);
        }
        if self.current_content.is_none() && self.notice.is_none() && self.message_box.is_none() {
            return Ok(None);
        }

        let width_u16 = columns.min(usize::from(u16::MAX)) as u16;
        let rows_u16 = rows.min(usize::from(u16::MAX)) as u16;
        let drawer_height = self.message_box.as_ref().map(|(_, message_box)| {
            let max_drawer = (rows_u16 / 2).max(DRAWER_HEIGHT).min(rows_u16);
            usize::from(message_box.drawer_height(width_u16).min(max_drawer))
        });

        // Clamp scroll offset before deciding whether the scroll bar is needed.
        if let Some(ViewContent::Lines { lines, .. }) = self.current_content.as_ref() {
            let clamp_rows = match drawer_height {
                Some(height) => rows.saturating_sub(height),
                None if self.notice.is_some() => rows.saturating_sub(1),
                None => rows,
            };
            let max_scroll = lines.len().saturating_sub(clamp_rows);
            if self.scroll_offset > max_scroll {
                self.scroll_offset = max_scroll;
            }
        }

        let bottom_bar = if drawer_height.is_some() {
            None
        } else if let Some(notice) = &self.notice {
            let role = match notice.kind {
                NoticeKind::Status => Role::Working,
                NoticeKind::Error => Role::Failed,
            };
            Some((active().ansi_fg(role), format!("  {}", notice.text)))
        } else if matches!(self.current_content, Some(ViewContent::Lines { .. }))
            && self.scroll_offset > 0
        {
            Some((
                "\x1b[2m".to_owned(),
                format!(
                    "  ↑ {} lines  ·  G live  ·  {}  ·  q quit",
                    self.scroll_offset,
                    self.messenger.key_hint()
                ),
            ))
        } else {
            None
        };

        let reserved_bottom = drawer_height.unwrap_or(usize::from(bottom_bar.is_some()));
        let content_rows = rows.saturating_sub(reserved_bottom);

        let mut frame = Vec::with_capacity(columns * rows + 512);
        frame.extend_from_slice(b"\x1b[H");
        match self.current_content.as_ref() {
            Some(ViewContent::Lines { lines, .. }) => {
                let end = lines.len().saturating_sub(self.scroll_offset);
                let start = end.saturating_sub(content_rows);
                for row_index in 0..content_rows {
                    if let Some(line) = lines.get(start + row_index) {
                        frame.extend_from_slice(strip::clip_ansi(line, columns).as_bytes());
                    }
                    frame.extend_from_slice(b"\x1b[0m\x1b[K");
                    if row_index + 1 < content_rows {
                        frame.extend_from_slice(b"\r\n");
                    }
                }
            }
            Some(ViewContent::Status {
                title,
                detail,
                hint,
                ..
            }) => {
                let status_lines = [
                    String::new(),
                    format!("  \x1b[1m{title}\x1b[0m"),
                    format!("  \x1b[2m{detail}\x1b[0m"),
                    String::new(),
                    format!("  \x1b[2m{hint}\x1b[0m"),
                ];
                for row_index in 0..content_rows {
                    if let Some(line) = status_lines.get(row_index) {
                        frame.extend_from_slice(strip::clip_ansi(line, columns).as_bytes());
                    }
                    frame.extend_from_slice(b"\x1b[0m\x1b[K");
                    if row_index + 1 < content_rows {
                        frame.extend_from_slice(b"\r\n");
                    }
                }
            }
            None => {
                for row_index in 0..content_rows {
                    frame.extend_from_slice(b"\x1b[0m\x1b[K");
                    if row_index + 1 < content_rows {
                        frame.extend_from_slice(b"\r\n");
                    }
                }
            }
        }

        if let Some((prefix_ansi, bar_text)) = bottom_bar {
            if content_rows > 0 {
                frame.extend_from_slice(b"\r\n");
            }
            frame.extend_from_slice(prefix_ansi.as_bytes());
            frame.extend_from_slice(strip::clip_ansi(&bar_text, columns).as_bytes());
            frame.extend_from_slice(b"\x1b[0m\x1b[K");
        } else if let (Some(height), Some((_, message_box))) =
            (drawer_height, self.message_box.as_mut())
        {
            message_box.paint_drawer(&mut frame, content_rows as u16, width_u16, height as u16)?;
        }

        Ok(Some(frame))
    }

    fn write_frame(&mut self, frame: Vec<u8>) -> io::Result<()> {
        if self.last_frame.as_deref() == Some(frame.as_slice()) {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(&frame)?;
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

    fn test_viewer<F>(messenger: Messenger, deliver: F) -> PeekViewer<F>
    where
        F: FnMut(&MessageTarget, &str) -> Result<String, String>,
    {
        let (_sender, content_receiver) = mpsc::channel();
        PeekViewer {
            queue: Arc::new(SelectionQueue::new(100, 30)),
            content_receiver,
            current_content: None,
            displayed_session: None,
            scroll_offset: 0,
            last_frame: None,
            messenger,
            message_box: None,
            notice: None,
            deliver,
        }
    }

    fn key_event(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn press_char<D>(viewer: &mut PeekViewer<D>, character: char) -> bool
    where
        D: FnMut(&MessageTarget, &str) -> Result<String, String>,
    {
        let mut should_render = false;
        let modifiers = if character.is_ascii_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        };
        viewer.handle_event(
            key_event(KeyCode::Char(character), modifiers),
            &mut should_render,
        )
    }

    fn frame_text<D>(viewer: &mut PeekViewer<D>, columns: usize, rows: usize) -> String
    where
        D: FnMut(&MessageTarget, &str) -> Result<String, String>,
    {
        let bytes = viewer
            .build_frame(columns, rows)
            .expect("build_frame")
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn live_lines(session: &str, sid: &str, name: &str, line_count: usize) -> ViewContent {
        ViewContent::Lines {
            session: session.to_owned(),
            target: MessageTarget {
                sid: sid.to_owned(),
                name: name.to_owned(),
            },
            lines: (0..line_count)
                .map(|index| format!("line {index}"))
                .collect(),
        }
    }

    #[test]
    fn m_opens_drawer_types_submits_and_shows_confirmation() {
        let mut sent = Vec::new();
        let mut viewer = test_viewer(Messenger::text_only(), |target, text| {
            sent.push((target.sid.clone(), target.name.clone(), text.to_owned()));
            Ok(tx_client::message::sent_confirmation(&target.name))
        });
        viewer.current_content = Some(live_lines("worker", "sid-1", "worker", 10));

        assert!(!press_char(&mut viewer, 'm'));
        assert!(viewer.message_box.is_some());
        let open_frame = frame_text(&mut viewer, 80, 24);
        assert!(open_frame.contains("message worker"), "{open_frame}");
        assert!(
            open_frame.contains("enter send · esc cancel"),
            "{open_frame}"
        );

        // Typing 'q' inside the drawer inserts 'q' rather than quitting peek.
        for character in "hello q".chars() {
            assert!(!press_char(&mut viewer, character));
        }
        let mut should_render = false;
        assert!(!viewer.handle_event(
            key_event(KeyCode::Enter, KeyModifiers::NONE),
            &mut should_render
        ));
        assert!(viewer.message_box.is_none());
        let confirmation_frame = frame_text(&mut viewer, 80, 24);
        assert!(
            confirmation_frame.contains("→ worker: sent"),
            "{confirmation_frame}"
        );

        // Next key clears the notice; q quits once the drawer is closed.
        assert!(press_char(&mut viewer, 'q'));
        drop(viewer);
        assert_eq!(
            sent,
            vec![(
                "sid-1".to_owned(),
                "worker".to_owned(),
                "hello q".to_owned()
            )]
        );
    }

    #[test]
    fn cancel_with_escape_ctrl_c_or_empty_enter_stays_in_peek() {
        let mut delivered = 0usize;
        let mut viewer = test_viewer(Messenger::text_only(), |_, _| {
            delivered += 1;
            Ok(String::new())
        });
        viewer.current_content = Some(live_lines("worker", "sid-1", "worker", 5));

        for cancel_event in [
            key_event(KeyCode::Esc, KeyModifiers::NONE),
            key_event(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            assert!(!press_char(&mut viewer, 'm'));
            assert!(!press_char(&mut viewer, 'x'));
            let mut should_render = false;
            assert!(!viewer.handle_event(cancel_event, &mut should_render));
            assert!(viewer.message_box.is_none());
        }

        // Empty Enter cancels without delivering.
        assert!(!press_char(&mut viewer, 'm'));
        let mut should_render = false;
        assert!(!viewer.handle_event(
            key_event(KeyCode::Enter, KeyModifiers::NONE),
            &mut should_render
        ));
        assert!(viewer.message_box.is_none());
        assert_eq!(delivered, 0);
    }

    #[test]
    fn m_and_shift_m_refuse_ended_and_missing_sessions_before_voice() {
        let directory = tempfile::tempdir().unwrap();
        let log_path = directory.path().join("voice.log");
        let voice = tx_client::message::VoiceConfig::Command(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("echo triggered >> '{}'", log_path.display()),
        ]);
        let mut viewer = test_viewer(Messenger::with_voice(voice), |_, _| Ok(String::new()));
        viewer.current_content = Some(ViewContent::Status {
            target: PeekTarget::NotRunning("old-worker".to_owned()),
            title: "old-worker".to_owned(),
            detail: "ended".to_owned(),
            hint: "q quit".to_owned(),
        });

        assert!(!press_char(&mut viewer, 'm'));
        assert!(viewer.message_box.is_none());
        assert_eq!(
            viewer.notice.as_ref().map(|notice| notice.text.as_str()),
            Some("old-worker: not running")
        );

        assert!(!press_char(&mut viewer, 'M'));
        assert!(viewer.message_box.is_none());
        assert_eq!(
            viewer.notice.as_ref().map(|notice| notice.text.as_str()),
            Some("old-worker: not running")
        );
        assert!(
            !log_path.exists(),
            "voice command must not run for an ended session"
        );

        viewer.current_content = None;
        assert!(!press_char(&mut viewer, 'm'));
        assert!(viewer.message_box.is_none());
        assert_eq!(
            viewer.notice.as_ref().map(|notice| notice.text.as_str()),
            Some("no session focused")
        );
    }

    #[test]
    fn shift_m_voice_flow_records_pastes_submits_and_handles_disabled() {
        let mut sent = Vec::new();
        let mut viewer = test_viewer(Messenger::text_only(), |target, text| {
            sent.push((target.name.clone(), text.to_owned()));
            Ok(tx_client::message::sent_confirmation(&target.name))
        });
        viewer.current_content = Some(live_lines("worker", "sid-1", "worker", 10));

        // Disabled voice opens no drawer and reports why.
        assert!(!press_char(&mut viewer, 'M'));
        assert!(viewer.message_box.is_none());
        assert!(viewer.notice.is_some());

        // Configured voice opens recording drawer, M finishes, paste + Enter submits cleanly.
        viewer.messenger = Messenger::with_voice(tx_client::message::VoiceConfig::Command(vec![
            "true".to_owned(),
        ]));
        assert!(!press_char(&mut viewer, 'M'));
        assert!(viewer.message_box.is_some());
        let recording_frame = frame_text(&mut viewer, 80, 24);
        assert!(
            recording_frame.contains("M finish & send"),
            "{recording_frame}"
        );

        assert!(!press_char(&mut viewer, 'M'));
        let transcribing_frame = frame_text(&mut viewer, 80, 24);
        assert!(
            transcribing_frame.contains("transcribing…"),
            "{transcribing_frame}"
        );

        let mut should_render = false;
        assert!(!viewer.handle_event(
            Event::Paste("ship the fix\nnow".to_owned()),
            &mut should_render
        ));
        assert!(viewer.message_box.is_some());
        assert!(
            viewer
                .message_box
                .as_ref()
                .and_then(|(_, message_box)| message_box.pending_timeout())
                .is_some()
        );

        // Trailing Enter from Handy auto_submit is absorbed by the drawer and submits immediately.
        assert!(!viewer.handle_event(
            key_event(KeyCode::Enter, KeyModifiers::NONE),
            &mut should_render
        ));
        assert!(viewer.message_box.is_none());
        assert_eq!(
            sent,
            vec![("worker".to_owned(), "ship the fix now".to_owned())]
        );
    }

    #[test]
    fn remote_session_delivers_to_remote_target_not_proxy_session() {
        let mut sent = Vec::new();
        let mut viewer = test_viewer(Messenger::text_only(), |target, text| {
            sent.push((target.sid.clone(), target.name.clone(), text.to_owned()));
            Ok(tx_client::message::sent_confirmation(&target.name))
        });
        viewer.current_content = Some(live_lines(
            "remote-studio-worker",
            "remote-sid",
            "studio:worker",
            10,
        ));

        assert!(!press_char(&mut viewer, 'm'));
        for character in "ping".chars() {
            assert!(!press_char(&mut viewer, character));
        }
        let mut should_render = false;
        assert!(!viewer.handle_event(
            key_event(KeyCode::Enter, KeyModifiers::NONE),
            &mut should_render
        ));
        assert_eq!(
            sent,
            vec![(
                "remote-sid".to_owned(),
                "studio:worker".to_owned(),
                "ping".to_owned()
            )]
        );
    }

    #[test]
    fn focus_change_while_drawer_open_keeps_original_recipient() {
        let mut sent = Vec::new();
        let mut viewer = test_viewer(Messenger::text_only(), |target, text| {
            sent.push((target.name.clone(), text.to_owned()));
            Ok(tx_client::message::sent_confirmation(&target.name))
        });
        viewer.current_content = Some(live_lines("worker-a", "sid-a", "worker-a", 10));

        assert!(!press_char(&mut viewer, 'm'));
        viewer.current_content = Some(live_lines("worker-b", "sid-b", "worker-b", 10));
        for character in "stay".chars() {
            assert!(!press_char(&mut viewer, character));
        }
        let mut should_render = false;
        assert!(!viewer.handle_event(
            key_event(KeyCode::Enter, KeyModifiers::NONE),
            &mut should_render
        ));
        assert_eq!(sent, vec![("worker-a".to_owned(), "stay".to_owned())]);
    }

    #[test]
    fn enter_and_i_stay_view_only_when_drawer_is_closed() {
        let mut delivered = 0usize;
        let mut viewer = test_viewer(Messenger::text_only(), |_, _| {
            delivered += 1;
            Ok(String::new())
        });
        viewer.current_content = Some(live_lines("worker", "sid-1", "worker", 10));

        let mut should_render = false;
        assert!(!viewer.handle_event(
            key_event(KeyCode::Enter, KeyModifiers::NONE),
            &mut should_render
        ));
        assert!(!press_char(&mut viewer, 'i'));
        assert!(viewer.message_box.is_none());
        assert_eq!(viewer.scroll_offset, 0);
        drop(viewer);
        assert_eq!(delivered, 0);
    }

    #[test]
    fn scrolled_bar_advertises_message_hint_based_on_voice_availability() {
        let mut viewer = test_viewer(Messenger::text_only(), |_, _| Ok(String::new()));
        viewer.current_content = Some(live_lines("worker", "sid-1", "worker", 40));
        viewer.scroll_offset = 5;

        let text_only_frame = frame_text(&mut viewer, 100, 20);
        assert!(text_only_frame.contains("m message"), "{text_only_frame}");
        assert!(
            !text_only_frame.contains("m/M message"),
            "{text_only_frame}"
        );

        viewer.messenger = Messenger::with_voice(tx_client::message::VoiceConfig::Command(vec![
            "true".to_owned(),
        ]));
        let voice_frame = frame_text(&mut viewer, 100, 20);
        assert!(voice_frame.contains("m/M message"), "{voice_frame}");
    }
}
