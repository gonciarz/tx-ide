//! Thin zero-VT local tmux pane proxy (`tx _remote-proxy <host> <agent> <agent id>`).
//!
//! Hydrates history + visible screen + cursor + alt-screen once via remote `tmux -C`, streams raw
//! `%output` bytes straight to local tmux stdout, forwards raw stdin via chunked `send-keys -H`,
//! tracks local `SIGWINCH` resizes (`refresh-client -C`), and on SSH disconnect preserves local
//! tmux scrollback while it reconnects on its own with growing delays. After `tx remote
//! disconnect` / `disable`, or when the agent is gone, it waits for `r` / `Enter` or `q` instead.
//! The proxy of an ended agent closes once nobody is attached to it.

use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::process::Child;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use tx_client::tmux::Ui;
use tx_client::views::{self, REMOTE_AGENT_ID_OPTION, REMOTE_STATE_OPTION};
use tx_core::{LlmEngineState, RemoteHost, TxCore};

use crate::control::{
    ControlLine, build_hydrate_sequence, format_cancel_mode_guard, format_send_keys_hex,
    parse_control_line, unescape_tmux_output,
};
use crate::ssh;

const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const LONGEST_RETRY_DELAY: Duration = Duration::from_secs(30);

static WINCH_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_sigwinch(_signal: libc::c_int) {
    let fd = WINCH_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = b'w';
        // SAFETY: `write` on a non-blocking pipe fd is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
        }
    }
}

/// RAII guard restoring local stdin termios on drop.
struct RawTerminal {
    fd: RawFd,
    original: libc::termios,
}

impl RawTerminal {
    fn enter(fd: RawFd) -> io::Result<Option<Self>> {
        // SAFETY: `isatty` and `tcgetattr` are standard POSIX termios queries on `fd`.
        unsafe {
            if libc::isatty(fd) == 0 {
                return Ok(None);
            }
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut original) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Some(Self { fd, original }))
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // SAFETY: restoring previously fetched `termios` for the same fd.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

/// Self-pipe turning `SIGWINCH` into a pollable fd without busy-waiting.
struct WinchPipe {
    read_fd: RawFd,
    write_fd: RawFd,
    previous_action: libc::sigaction,
}

impl WinchPipe {
    fn install() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `pipe` writes two valid file descriptors into `fds`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            set_nonblocking(fd)?;
            set_cloexec(fd)?;
        }
        WINCH_WRITE_FD.store(fds[1], Ordering::SeqCst);
        let mut previous_action: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handle_sigwinch as *const () as usize;
        action.sa_flags = 0;
        // SAFETY: installs async-signal-safe `handle_sigwinch` and saves previous handler.
        if unsafe { libc::sigaction(libc::SIGWINCH, &action, &mut previous_action) } != 0 {
            WINCH_WRITE_FD.store(-1, Ordering::SeqCst);
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
            previous_action,
        })
    }

    fn drain(&self) {
        let mut scratch = [0u8; 64];
        loop {
            // SAFETY: non-blocking read from owned pipe fd.
            let read = unsafe { libc::read(self.read_fd, scratch.as_mut_ptr().cast(), scratch.len()) };
            if read <= 0 {
                break;
            }
        }
    }
}

impl Drop for WinchPipe {
    fn drop(&mut self) {
        WINCH_WRITE_FD.store(-1, Ordering::SeqCst);
        // SAFETY: restores previous `SIGWINCH` handler and closes owned fds.
        unsafe {
            let _ = libc::sigaction(libc::SIGWINCH, &self.previous_action, std::ptr::null_mut());
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: standard `fcntl` F_GETFL/F_SETFL on an open fd.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: standard `fcntl` F_GETFD/F_SETFD on an open fd.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn terminal_size(fd: RawFd) -> (u16, u16) {
    // SAFETY: `TIOCGWINSZ` fills `winsize` on a tty fd; falls back to 80x24 if not a tty.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) == 0 && size.ws_col > 0 && size.ws_row > 0 {
            return (size.ws_col, size.ws_row);
        }
    }
    (80, 24)
}

fn write_all_stdout(bytes: &[u8]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    let mut offset = 0;
    while offset < bytes.len() {
        match stdout.write(&bytes[offset..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "stdout closed")),
            Ok(written) => offset += written,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    stdout.flush()
}

fn set_local_state(core: &TxCore, session: &str, state: &str) {
    let ui = Ui::from_core(core);
    if ui.has_session(session) {
        let _ = ui.set_session_option(session, REMOTE_STATE_OPTION, state);
    }
}

fn local_state(core: &TxCore, session: &str) -> Option<String> {
    Ui::from_core(core).session_option(session, REMOTE_STATE_OPTION)
}

/// Every open proxy session with the id of its remote agent.
fn open_proxies(ui: &Ui) -> Vec<(String, String)> {
    let format = format!("#{{session_name}}\t#{{{REMOTE_AGENT_ID_OPTION}}}");
    let (_, listing) = ui.quiet(&["list-sessions", "-F", &format]);
    listing
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(session, agent_id)| (session.to_owned(), agent_id.to_owned()))
        .collect()
}

/// Closes the proxies of the remote agent `agent_id`, attached or not.
pub fn close(ui: &Ui, agent_id: &str) {
    for (session, proxied_id) in open_proxies(ui) {
        if proxied_id == agent_id {
            let _ = views::close(ui, &session);
        }
    }
}

/// Closes the proxies of the ended remote agents `agent_ids`: at once where nobody is attached,
/// else when the last viewer leaves, so that a viewer can still read the ended notice.
pub fn close_when_unattached(ui: &Ui, agent_ids: &BTreeSet<&str>) {
    for (session, proxied_id) in open_proxies(ui) {
        if agent_ids.contains(proxied_id.as_str()) {
            let _ = ui.set_session_option(&session, "destroy-unattached", "on");
        }
    }
}

/// Takes back [`close_when_unattached`] for a proxy whose agent runs again.
fn keep_when_unattached(ui: &Ui, session: &str) {
    ui.quiet(&[
        "set-option",
        "-u",
        "-t",
        &format!("={session}:"),
        "destroy-unattached",
    ]);
}

/// Closes this proxy when its host confirms that the agent ended. An agent whose program exits by
/// itself is only marked ended once something asks for it, so no event announces it.
fn close_if_agent_ended(core: &TxCore, host_name: &str, host: &RemoteHost, agent_id: &str) {
    let ended = ssh::show_agent(host_name, host, agent_id)
        .is_ok_and(|record| record.state == LlmEngineState::Ended);
    if ended {
        close_when_unattached(&Ui::from_core(core), &BTreeSet::from([agent_id]));
    }
}

enum SessionEnd {
    Disconnected(String),
    Ended(String),
}

/// Runs the local proxy loop for `remote_target` on `host_name` under `local_session`.
///
/// For remote agents (`agent_name` is `Some`), `remote_target` is the remote `agent_id` (so
/// reconnect follows renames) and ended sessions wait for reconnect or close. For managed remote
/// views (`agent_name` is `None`), `remote_target` is the remote session name and the proxy exits
/// cleanly as soon as the remote session ends.
pub fn run(
    core: &TxCore,
    host_name: &str,
    host: &RemoteHost,
    remote_target: &str,
    local_session: &str,
    agent_name: Option<&str>,
) -> Result<i32, String> {
    let stdin_fd = io::stdin().as_raw_fd();
    let stdout_fd = io::stdout().as_raw_fd();
    let _raw_guard = RawTerminal::enter(stdin_fd).map_err(|error| format!("termios: {error}"))?;
    let winch_pipe = WinchPipe::install().map_err(|error| format!("sigwinch: {error}"))?;
    let label = format!("{host_name}:{}", agent_name.unwrap_or(remote_target));

    let mut clear_on_hydrate = false;
    let mut retry_delay = FIRST_RETRY_DELAY;
    let mut announced = false;
    loop {
        set_local_state(core, local_session, "connecting");
        let outcome = connect_and_stream(
            core,
            host_name,
            host,
            remote_target,
            local_session,
            agent_name,
            stdin_fd,
            stdout_fd,
            &winch_pipe,
            clear_on_hydrate,
        );
        clear_on_hydrate = true;

        if agent_name.is_none() && matches!(outcome, Ok(SessionEnd::Ended(_))) {
            return Ok(0);
        }

        let state = local_state(core, local_session);
        if state.as_deref() == Some("connected") {
            retry_delay = FIRST_RETRY_DELAY;
            announced = false;
        }
        let (state_label, banner, retry_after) = match outcome {
            Ok(SessionEnd::Ended(reason)) if reason.is_empty() => ("ended", "ended".to_owned(), None),
            Ok(SessionEnd::Ended(reason)) => ("ended", format!("ended: {reason}"), None),
            Ok(SessionEnd::Disconnected(reason)) if state.as_deref() != Some("disconnected") => {
                ("connecting", reason, Some(retry_delay))
            }
            Ok(SessionEnd::Disconnected(reason)) => ("disconnected", reason, None),
            Err(error) => ("disconnected", error, None),
        };
        set_local_state(core, local_session, state_label);
        if (retry_after.is_none() || !announced)
            && write_all_stdout(notice(&label, &banner, retry_after.is_some()).as_bytes()).is_err()
        {
            return Ok(0);
        }
        announced = true;
        if state_label == "ended" && agent_name.is_some() {
            close_if_agent_ended(core, host_name, host, remote_target);
        }
        let mut decision = wait_for_reconnect_or_close(stdin_fd, retry_after);
        retry_delay = (retry_delay * 2).min(LONGEST_RETRY_DELAY);
        if matches!(decision, WaitDecision::Retry)
            && local_state(core, local_session).as_deref() == Some("disconnected")
        {
            if write_all_stdout(notice(&label, "disconnected", false).as_bytes()).is_err() {
                return Ok(0);
            }
            decision = wait_for_reconnect_or_close(stdin_fd, None);
        }
        if matches!(decision, WaitDecision::Close) {
            return Ok(0);
        }
    }
}

fn notice(label: &str, banner: &str, retrying: bool) -> String {
    let hint = if retrying {
        "reconnecting, press r or Enter to retry now"
    } else {
        "press r or Enter to reconnect"
    };
    format!("\r\n\x1b[0m\x1b[2m[{label} {banner} — {hint}, q to close]\x1b[0m")
}

enum WaitDecision {
    Reconnect,
    Retry,
    Close,
}

fn wait_for_reconnect_or_close(stdin_fd: RawFd, retry_after: Option<Duration>) -> WaitDecision {
    let deadline = retry_after.map(|delay| Instant::now() + delay);
    let mut byte = [0u8; 1];
    loop {
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut poll_fd = libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `poll` operates on one valid open file descriptor.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, remaining.as_millis() as libc::c_int) };
            if ready == 0 {
                return WaitDecision::Retry;
            }
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return WaitDecision::Close;
            }
        }
        // SAFETY: blocking single-byte read on raw stdin; retries on `EINTR` (e.g. `SIGWINCH`).
        let read = unsafe { libc::read(stdin_fd, byte.as_mut_ptr().cast(), 1) };
        if read == 0 {
            return WaitDecision::Close;
        }
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return WaitDecision::Close;
        }
        match byte[0] {
            b'r' | b'R' | b'\r' | b'\n' => return WaitDecision::Reconnect,
            b'q' | b'Q' | 0x04 => return WaitDecision::Close,
            _ => continue,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn connect_and_stream(
    core: &TxCore,
    host_name: &str,
    host: &RemoteHost,
    remote_target: &str,
    local_session: &str,
    agent_name: Option<&str>,
    stdin_fd: RawFd,
    stdout_fd: RawFd,
    winch_pipe: &WinchPipe,
    clear_existing: bool,
) -> Result<SessionEnd, String> {
    let location = match ssh::where_session(host_name, host, remote_target) {
        Ok(location) => location,
        Err(error @ ssh::SshError::Unreachable { .. }) => {
            return Ok(SessionEnd::Disconnected(error.to_string()));
        }
        Err(error) => return Err(error.to_string()),
    };
    let mut child = ssh::spawn_tmux_control(host_name, host, &location)
        .map_err(|error| error.to_string())?;
    let result = stream_child(
        core,
        host_name,
        local_session,
        agent_name,
        &location.pane_target,
        &mut child,
        stdin_fd,
        stdout_fd,
        winch_pipe,
        clear_existing,
    );
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Captures one `%begin ... %end` block from `reader`, buffering any interleaved `%output`
/// notifications for `pane_target` so zero live output is lost during hydration.
fn read_control_block(
    reader: &mut LineBuffer,
    remote_stdout_fd: RawFd,
    pane_target: &str,
    buffered_output: &mut Vec<Vec<u8>>,
) -> Result<Result<Vec<Vec<u8>>, String>, SessionEnd> {
    let mut active_block: Option<u64> = None;
    let mut lines = Vec::new();
    loop {
        let line = match reader.next_line_blocking(remote_stdout_fd) {
            Ok(Some(line)) => line,
            Ok(None) => return Err(SessionEnd::Disconnected("connection closed".to_owned())),
            Err(error) => return Err(SessionEnd::Disconnected(format!("read: {error}"))),
        };
        match parse_control_line(&line, active_block) {
            ControlLine::Begin { command_number } => {
                active_block = Some(command_number);
            }
            ControlLine::End { .. } => {
                return Ok(Ok(lines));
            }
            ControlLine::Error { .. } => {
                let message = lines
                    .iter()
                    .map(|entry| String::from_utf8_lossy(entry).into_owned())
                    .collect::<Vec<_>>()
                    .join("; ");
                return Ok(Err(message));
            }
            ControlLine::Data(data) if active_block.is_some() => {
                lines.push(data.to_vec());
            }
            ControlLine::Output { pane, payload } if pane == pane_target => {
                buffered_output.push(unescape_tmux_output(payload));
            }
            ControlLine::Exit { reason } => {
                return Err(SessionEnd::Ended(reason.to_owned()));
            }
            ControlLine::Output { .. } | ControlLine::Notification | ControlLine::Data(_) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_child(
    core: &TxCore,
    host_name: &str,
    local_session: &str,
    agent_name: Option<&str>,
    pane_target: &str,
    child: &mut Child,
    stdin_fd: RawFd,
    stdout_fd: RawFd,
    winch_pipe: &WinchPipe,
    clear_existing: bool,
) -> Result<SessionEnd, String> {
    let mut remote_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing ssh stdin pipe".to_owned())?;
    let remote_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing ssh stdout pipe".to_owned())?;
    let mut remote_stderr = child.stderr.take();
    let remote_stdout_fd = remote_stdout.as_raw_fd();
    let remote_stdin_fd = remote_stdin.as_raw_fd();

    let mut line_buffer = LineBuffer::new();
    let mut buffered_output = Vec::new();

    // 1. Wait for tmux -C's initial attach-session %begin/%end block.
    if let Err(ended) = read_control_block(
        &mut line_buffer,
        remote_stdout_fd,
        pane_target,
        &mut buffered_output,
    ) {
        return Ok(enrich_disconnect(ended, &mut remote_stderr));
    }

    // 2. Resize remote pane to active viewer, query cursor/alt-screen, capture full history +
    //    visible screen, and enable live %output — all pipelined in one round trip.
    let (columns, rows) = terminal_size(stdout_fd);
    let hydrate_commands = format!(
        "refresh-client -C {columns}x{rows}\n\
         display-message -p -t {pane_target} '#{{cursor_x}} #{{cursor_y}} #{{alternate_on}}'\n\
         capture-pane -e -p -S - -t {pane_target}\n\
         refresh-client -f !no-output\n"
    );
    remote_stdin
        .write_all(hydrate_commands.as_bytes())
        .and_then(|_| remote_stdin.flush())
        .map_err(|error| format!("ssh write during hydrate: {error}"))?;

    // Reply 1: refresh-client -C
    let _ = match read_control_block(
        &mut line_buffer,
        remote_stdout_fd,
        pane_target,
        &mut buffered_output,
    ) {
        Ok(reply) => reply,
        Err(ended) => return Ok(enrich_disconnect(ended, &mut remote_stderr)),
    };

    // Reply 2: cursor_x cursor_y alternate_on
    let meta_lines = match read_control_block(
        &mut line_buffer,
        remote_stdout_fd,
        pane_target,
        &mut buffered_output,
    ) {
        Ok(Ok(lines)) => lines,
        Ok(Err(error)) => return Err(format!("remote display-message failed: {error}")),
        Err(ended) => return Ok(enrich_disconnect(ended, &mut remote_stderr)),
    };
    let (cursor_x, cursor_y, alternate_on) = parse_pane_meta(&meta_lines);

    // Reply 3: capture-pane -e -p -S -
    let capture_lines = match read_control_block(
        &mut line_buffer,
        remote_stdout_fd,
        pane_target,
        &mut buffered_output,
    ) {
        Ok(Ok(lines)) => lines,
        Ok(Err(error)) => return Err(format!("remote capture-pane failed: {error}")),
        Err(ended) => return Ok(enrich_disconnect(ended, &mut remote_stderr)),
    };

    // Reply 4: refresh-client -f !no-output
    let _ = match read_control_block(
        &mut line_buffer,
        remote_stdout_fd,
        pane_target,
        &mut buffered_output,
    ) {
        Ok(reply) => reply,
        Err(ended) => return Ok(enrich_disconnect(ended, &mut remote_stderr)),
    };

    // 3. Emit hydrated history + screen + cursor + any buffered live bytes to local tmux.
    let hydrate_bytes = build_hydrate_sequence(
        &capture_lines,
        cursor_x,
        cursor_y,
        alternate_on,
        clear_existing,
    );
    write_all_stdout(&hydrate_bytes).map_err(|error| format!("stdout: {error}"))?;
    for chunk in buffered_output.drain(..) {
        write_all_stdout(&chunk).map_err(|error| format!("stdout: {error}"))?;
    }
    set_local_state(core, local_session, "connected");
    keep_when_unattached(&Ui::from_core(core), local_session);
    tx_client::remote::ensure_artifact_watcher(core, host_name);
    if let Some(agent) = agent_name
        && tx_client::remote::read_mirrored_agent_artifacts(core, host_name, agent).is_none()
    {
        tx_client::remote::trigger_artifacts_refresh(core, host_name, Some(agent));
    }

    // 4. Switch SSH pipes to non-blocking for the single-threaded poll(2) loop.
    set_nonblocking(remote_stdout_fd).map_err(|error| format!("nonblock stdout: {error}"))?;
    set_nonblocking(remote_stdin_fd).map_err(|error| format!("nonblock stdin: {error}"))?;
    winch_pipe.drain();

    let mut outbound: VecDeque<u8> = VecDeque::new();
    let mut active_block: Option<u64> = None;
    let mut input_scratch = [0u8; 4096];

    loop {
        // Flush any already-buffered lines from the hydrate read before sleeping in poll.
        if let Some(ended) = drain_parsed_lines(&mut line_buffer, pane_target, &mut active_block)? {
            return Ok(enrich_disconnect(ended, &mut remote_stderr));
        }

        let stdin_events = if outbound.is_empty() {
            0
        } else {
            libc::POLLOUT
        };
        let mut poll_fds = [
            libc::pollfd {
                fd: remote_stdout_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: winch_pipe.read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: remote_stdin_fd,
                events: stdin_events,
                revents: 0,
            },
        ];

        // SAFETY: `poll` operates on 4 valid open file descriptors.
        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll: {error}"));
        }

        // Handle local SIGWINCH resize -> resize remote pane to match active viewer.
        if (poll_fds[2].revents & libc::POLLIN) != 0 {
            winch_pipe.drain();
            let (new_columns, new_rows) = terminal_size(stdout_fd);
            let resize_command = format!("refresh-client -C {new_columns}x{new_rows}\n");
            outbound.extend(resize_command.as_bytes());
        }

        // Handle local stdin keystrokes -> chunked `send-keys -H` to remote pane.
        if (poll_fds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            // SAFETY: reads available bytes from local stdin fd.
            let read = unsafe {
                libc::read(stdin_fd, input_scratch.as_mut_ptr().cast(), input_scratch.len())
            };
            if read == 0 {
                let _ = remote_stdin.write_all(b"detach-client\n");
                return Ok(SessionEnd::Ended("local terminal closed".to_owned()));
            }
            if read > 0 {
                outbound.extend(format_cancel_mode_guard(pane_target).as_bytes());
                for command in format_send_keys_hex(pane_target, &input_scratch[..read as usize]) {
                    outbound.extend(command.as_bytes());
                }
            }
        }

        // Flush queued commands to remote_stdin without blocking.
        if !outbound.is_empty()
            && let Err(error) = flush_outbound(remote_stdin_fd, &mut outbound)
        {
            return Ok(enrich_disconnect(
                SessionEnd::Disconnected(format!("ssh write failed: {error}")),
                &mut remote_stderr,
            ));
        }

        // Read remote `tmux -C` stdout -> stream `%output` straight into local tmux.
        if (poll_fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match line_buffer.read_nonblocking(remote_stdout_fd) {
                Ok(ReadStatus::Progress) => {
                    if let Some(ended) =
                        drain_parsed_lines(&mut line_buffer, pane_target, &mut active_block)?
                    {
                        return Ok(enrich_disconnect(ended, &mut remote_stderr));
                    }
                }
                Ok(ReadStatus::Eof) => {
                    if let Some(ended) =
                        drain_parsed_lines(&mut line_buffer, pane_target, &mut active_block)?
                    {
                        return Ok(enrich_disconnect(ended, &mut remote_stderr));
                    }
                    return Ok(enrich_disconnect(
                        SessionEnd::Disconnected("connection dropped".to_owned()),
                        &mut remote_stderr,
                    ));
                }
                Err(error) => {
                    return Ok(enrich_disconnect(
                        SessionEnd::Disconnected(format!("ssh read failed: {error}")),
                        &mut remote_stderr,
                    ));
                }
            }
        }

        if (poll_fds[3].revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
            return Ok(enrich_disconnect(
                SessionEnd::Disconnected("ssh pipe closed".to_owned()),
                &mut remote_stderr,
            ));
        }
    }
}

fn drain_parsed_lines(
    line_buffer: &mut LineBuffer,
    pane_target: &str,
    active_block: &mut Option<u64>,
) -> Result<Option<SessionEnd>, String> {
    while let Some(line) = line_buffer.take_line() {
        match parse_control_line(&line, *active_block) {
            ControlLine::Begin { command_number } => {
                *active_block = Some(command_number);
            }
            ControlLine::End { .. } | ControlLine::Error { .. } => {
                *active_block = None;
            }
            ControlLine::Output { pane, payload } if pane == pane_target => {
                let decoded = unescape_tmux_output(payload);
                write_all_stdout(&decoded).map_err(|error| format!("stdout: {error}"))?;
            }
            ControlLine::Exit { reason } => {
                return Ok(Some(SessionEnd::Ended(reason.to_owned())));
            }
            ControlLine::Output { .. } | ControlLine::Notification | ControlLine::Data(_) => {}
        }
    }
    Ok(None)
}

fn flush_outbound(fd: RawFd, outbound: &mut VecDeque<u8>) -> io::Result<()> {
    while !outbound.is_empty() {
        let slice = outbound.as_slices().0;
        // SAFETY: non-blocking write to owned remote ssh stdin pipe fd.
        let written = unsafe { libc::write(fd, slice.as_ptr().cast(), slice.len()) };
        if written > 0 {
            outbound.drain(..written as usize);
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            break;
        }
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
    Ok(())
}

fn parse_pane_meta(lines: &[Vec<u8>]) -> (u16, u16, bool) {
    let Some(first) = lines.first() else {
        return (0, 0, false);
    };
    let text = String::from_utf8_lossy(first);
    let mut parts = text.split_ascii_whitespace();
    let cursor_x = parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    let cursor_y = parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    let alternate_on = parts.next().is_some_and(|value| value == "1");
    (cursor_x, cursor_y, alternate_on)
}

fn enrich_disconnect(
    ended: SessionEnd,
    remote_stderr: &mut Option<std::process::ChildStderr>,
) -> SessionEnd {
    let SessionEnd::Disconnected(reason) = ended else {
        return ended;
    };
    let Some(mut stderr) = remote_stderr.take() else {
        return SessionEnd::Disconnected(reason);
    };
    let _ = set_nonblocking(stderr.as_raw_fd());
    let mut detail = String::new();
    let _ = stderr.read_to_string(&mut detail);
    let detail = detail.trim();
    if detail.is_empty() {
        SessionEnd::Disconnected(reason)
    } else {
        SessionEnd::Disconnected(detail.lines().next().unwrap_or(detail).to_owned())
    }
}

enum ReadStatus {
    Progress,
    Eof,
}

/// Byte-level line accumulator for `tmux -C` stdout (never forces UTF-8 validation on raw bytes).
struct LineBuffer {
    bytes: Vec<u8>,
}

impl LineBuffer {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(16 * 1024),
        }
    }

    fn take_line(&mut self) -> Option<Vec<u8>> {
        let newline = self.bytes.iter().position(|&byte| byte == b'\n')?;
        let mut line: Vec<u8> = self.bytes.drain(..=newline).collect();
        line.pop(); // strip '\n'
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(line)
    }

    fn next_line_blocking(&mut self, fd: RawFd) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(line) = self.take_line() {
                return Ok(Some(line));
            }
            let mut chunk = [0u8; 8192];
            // SAFETY: blocking read from owned ssh stdout pipe fd.
            let read = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if read == 0 {
                if self.bytes.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(&mut self.bytes)));
            }
            if read < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            self.bytes.extend_from_slice(&chunk[..read as usize]);
        }
    }

    fn read_nonblocking(&mut self, fd: RawFd) -> io::Result<ReadStatus> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            // SAFETY: non-blocking read from owned ssh stdout pipe fd.
            let read = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if read > 0 {
                self.bytes.extend_from_slice(&chunk[..read as usize]);
                continue;
            }
            if read == 0 {
                return Ok(ReadStatus::Eof);
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(ReadStatus::Progress);
            }
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
    }
}
