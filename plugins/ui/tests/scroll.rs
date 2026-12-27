//! The scroll keys (`C-u` / `C-d`) typed at a terminal, in a real tmux. The agent's program is
//! replaced by a recorder, so the engine's name says nothing: tx has to know the pane is an
//! agent's.

use std::path::PathBuf;
use std::process::Command;

use tx_tests::{Cli, pane_id_of};

const PAGE_UP: &[u8] = b"\x1b[5~";
const PAGE_DOWN: &[u8] = b"\x1b[6~";
const CTRL_U: &[u8] = b"\x15";
const CTRL_D: &[u8] = b"\x04";

/// How the program in the pane draws.
#[derive(Clone, Copy)]
enum Screen {
    /// On the terminal's own screen: the history is tmux's.
    Inline,
    /// On the alternate screen: the program keeps its history itself.
    Fullscreen,
}

/// A program in `pane` that records every byte it is sent.
struct Recorder<'a> {
    cli: &'a Cli,
    pane: String,
    received: PathBuf,
}

impl<'a> Recorder<'a> {
    fn start(cli: &'a Cli, pane: String, screen: Screen) -> Self {
        let received = cli.dir.path().join("received");
        let (draw, drawn) = match screen {
            Screen::Inline => ("seq 200", "#{e|>:#{history_size},100}"),
            Screen::Fullscreen => ("printf '\\033[?1049h'", "#{alternate_on}"),
        };
        let script = format!(
            "{draw}; stty raw -echo; exec cat -u > '{}'",
            received.display()
        );
        assert!(
            cli.tmux(&["respawn-pane", "-k", "-t", &pane, &script])
                .status
                .success()
        );
        let recorder = Self {
            cli,
            pane,
            received,
        };
        assert!(
            cli.wait_for(10, || recorder.format("#{pane_current_command}") == "cat"
                && recorder.format(drawn) == "1"),
            "the recorder never started"
        );
        recorder
    }

    fn format(&self, format: &str) -> String {
        self.cli
            .tmux_out(&["display-message", "-p", "-t", &self.pane, format])
    }

    /// Waits for the program to have received exactly `bytes`.
    fn expect_received(&self, bytes: &[u8]) {
        let read = || std::fs::read(&self.received).unwrap_or_default();
        self.cli.wait_for(5, || read() == bytes);
        assert_eq!(read(), bytes);
    }

    fn expect_format(&self, format: &str, expected: &str) {
        self.cli.wait_for(5, || self.format(format) == expected);
        assert_eq!(self.format(format), expected, "{format}");
    }
}

/// A server with the ui plugin's keys and the agent `a`.
fn server_with_an_agent() -> Cli {
    server_with_scroll_keys("C-u", "C-d")
}

fn server_with_scroll_keys(up: &str, down: &str) -> Cli {
    let cli = Cli::with_plugins_and_fake_engine(&["ui"]);
    cli.write_yaml(&format!(
        "plugins:\n  ui: {{ settings: {{ keys: {{ scroll_up: {up}, scroll_down: {down} }} }} }}\n"
    ));
    cli.ok(&["update"]);
    // `update` installs the plugins' harness over the sandbox's stand-in definition.
    tx_tests::stand_in_definition(&cli.state());
    cli.create_fake("a");
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-keys", "-T", "root", up])
            .contains(up)),
        "the scroll keys were never bound"
    );
    cli
}

/// Attach a terminal to `session`: keys typed at it go through the server's key tables.
fn attach_terminal(cli: &Cli, session: &str) {
    cli.in_outer_pane(&format!(
        "TMUX= tmux -S {} attach -t ={session}",
        cli.sock().display()
    ));
    assert!(
        cli.wait_for(10, || cli
            .tmux_out(&["list-clients", "-F", "#{client_session}"])
            .lines()
            .any(|line| line == session)),
        "the terminal never attached to {session}"
    );
}

fn type_key(cli: &Cli, key: &str) {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["send-keys", "-t", "=outer:", key])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(output.status.success());
}

/// `C-u` and `C-d` in an inline agent: tmux scrolls its own history by half a page, and the
/// program gets nothing.
fn assert_scrolls_the_history_of(cli: &Cli, recorder: &Recorder) {
    let half = (recorder.format("#{pane_height}").parse::<u32>().unwrap() / 2).to_string();
    type_key(cli, "C-u");
    recorder.expect_format("#{pane_in_mode} #{scroll_position}", &format!("1 {half}"));
    type_key(cli, "C-d");
    recorder.expect_format("#{pane_in_mode}", "0");
    recorder.expect_received(b"");
}

#[test]
fn an_inline_agent_scrolls_the_history_of_tmux() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = server_with_an_agent();
    let recorder = Recorder::start(&cli, pane_id_of(&cli, "a"), Screen::Inline);
    attach_terminal(&cli, "a");
    assert_scrolls_the_history_of(&cli, &recorder);
}

/// Codex, Cursor and Antigravity quit on `C-d`, so at the bottom it must go nowhere.
#[test]
fn ctrl_d_at_the_bottom_never_reaches_an_inline_agent() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = server_with_an_agent();
    let recorder = Recorder::start(&cli, pane_id_of(&cli, "a"), Screen::Inline);
    attach_terminal(&cli, "a");
    type_key(&cli, "C-d");
    type_key(&cli, "C-d");
    type_key(&cli, "x");
    recorder.expect_received(b"x");
    assert_eq!(recorder.format("#{pane_in_mode}"), "0");
}

#[test]
fn a_fullscreen_agent_is_sent_page_keys() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = server_with_an_agent();
    let recorder = Recorder::start(&cli, pane_id_of(&cli, "a"), Screen::Fullscreen);
    attach_terminal(&cli, "a");
    type_key(&cli, "C-u");
    type_key(&cli, "C-d");
    recorder.expect_received(&[PAGE_UP, PAGE_DOWN].concat());
}

/// A key of the operator's choice is not in tmux's copy-mode table, so tx's binding has to
/// scroll in copy mode too.
#[test]
fn moved_scroll_keys_scroll_both_ways() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = server_with_scroll_keys("M-u", "M-d");
    let recorder = Recorder::start(&cli, pane_id_of(&cli, "a"), Screen::Inline);
    attach_terminal(&cli, "a");
    type_key(&cli, "M-u");
    type_key(&cli, "M-u");
    let height = recorder.format("#{pane_height}").parse::<u32>().unwrap();
    recorder.expect_format("#{scroll_position}", &(height / 2 * 2).to_string());
    type_key(&cli, "M-d");
    recorder.expect_format("#{scroll_position}", &(height / 2).to_string());
    type_key(&cli, "M-d");
    recorder.expect_format("#{pane_in_mode}", "0");
    recorder.expect_received(b"");
}

/// A view shows an agent through a tmux nested in its pane.
#[test]
fn an_agent_shown_in_a_view_scrolls_too() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = server_with_an_agent();
    let recorder = Recorder::start(&cli, pane_id_of(&cli, "a"), Screen::Inline);
    assert!(
        cli.tmux(&[
            "new-session",
            "-d",
            "-s",
            "view",
            "-x",
            "120",
            "-y",
            "40",
            "sh"
        ])
        .status
        .success()
    );
    let nested = format!("TMUX= tmux -S {} attach -t =a", cli.sock().display());
    cli.tmux(&["send-keys", "-t", "=view:", &nested, "Enter"]);
    assert!(
        cli.wait_for(10, || recorder.format("#{session_attached}") == "1"),
        "the view never showed the agent"
    );
    attach_terminal(&cli, "view");
    assert_scrolls_the_history_of(&cli, &recorder);
}

#[test]
fn a_pane_that_is_no_agents_gets_the_keys() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = server_with_an_agent();
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "shell", "sh"])
            .status
            .success()
    );
    let pane = cli.tmux_out(&["display-message", "-p", "-t", "=shell:", "#{pane_id}"]);
    let recorder = Recorder::start(&cli, pane, Screen::Inline);
    attach_terminal(&cli, "shell");
    type_key(&cli, "C-u");
    type_key(&cli, "C-d");
    recorder.expect_received(&[CTRL_U, CTRL_D].concat());
}
