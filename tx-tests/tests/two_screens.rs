//! Two terminals on two home views (`tx ui attach left`, `tx ui attach right`), each with an
//! agent nested in its home pane: every plugin key pressed on one screen shows on that screen
//! only, and what one screen picks or closes leaves the other alone.

use std::process::Command;
use std::time::Duration;

use tx_tests::Cli;

/// The outer tmux session standing in for each terminal, and the home view it attaches to.
const SCREENS: [(&str, &str); 2] = [("outer", "left"), ("outer2", "right")];

fn outer(cli: &Cli, args: &[&str]) -> String {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["-f", "/dev/null"])
        .args(args)
        .env_remove("TMUX")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn shown(cli: &Cli, terminal: &str) -> Vec<String> {
    outer(cli, &["capture-pane", "-p", "-t", &format!("={terminal}:")])
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A terminal's screen without its status line, where the clock and the load tick.
fn screen(cli: &Cli, terminal: &str) -> String {
    let lines = shown(cli, terminal);
    lines[..lines.len().saturating_sub(1)].join("\n")
}

/// A terminal's status line: the bar (` tx  1 <view> …`), else a message or a prompt.
fn status(cli: &Cli, terminal: &str) -> String {
    shown(cli, terminal).pop().unwrap_or_default()
}

fn press(cli: &Cli, terminal: &str, keys: &[&str]) {
    let target = format!("={terminal}:");
    let mut args = vec!["send-keys", "-t", target.as_str()];
    args.extend_from_slice(keys);
    outer(cli, &args);
}

fn client_on(cli: &Cli, session: &str) -> String {
    cli.tmux_out(&[
        "list-clients",
        "-t",
        &format!("={session}"),
        "-F",
        "#{client_name}",
    ])
}

fn settle() {
    std::thread::sleep(Duration::from_millis(2500));
}

/// Two terminals, screen 1 on `left` and screen 2 on `right`, each with an agent nested in its
/// home pane, as an operator works.
fn two_screens() -> Cli {
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n");
    cli.ok(&["update"]);
    let attach = |view: &str| {
        format!(
            "env SHELL={} {} {} ui attach {view}",
            tx_tests::suite_shell(),
            tx_tests::tx_bin().display(),
            cli.arguments()
        )
    };
    cli.in_outer_pane(&attach("left"));
    outer(
        &cli,
        &[
            "new-session",
            "-d",
            "-s",
            "outer2",
            "-x",
            "120",
            "-y",
            "40",
            "sh",
        ],
    );
    press(&cli, "outer2", &[&attach("right"), "Enter"]);
    assert!(cli.wait_for(10, || {
        !client_on(&cli, "left").is_empty() && !client_on(&cli, "right").is_empty()
    }));
    for ((terminal, view), agent) in SCREENS.into_iter().zip(["agent-left", "agent-right"]) {
        cli.create(agent);
        let pane = cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            &format!("={view}:"),
            "#{pane_id}",
        ]);
        cli.ok(&["_attach-into", &client_on(&cli, view), agent, &pane]);
        // The home pane's header names the agent only once tmux's `#()` job has answered, well
        // after the attach under load: a screen read earlier changes on its own.
        assert!(
            cli.wait_for(30, || screen(&cli, terminal).contains(agent)),
            "{terminal} never showed {agent}:\n{}",
            screen(&cli, terminal)
        );
    }
    settle();
    cli
}

/// The other screen shows what it showed (a full redraw may blank it for a moment) and its
/// status line holds the bar, not another screen's message or prompt.
fn untouched(cli: &Cli, terminal: &str, before: &str) -> bool {
    cli.wait_for(3, || {
        screen(cli, terminal) == before && status(cli, terminal).trim_start().starts_with("tx")
    })
}

/// prefix+`key` on each screen in turn: the pressing screen reacts (its screen or its status
/// line), the other is untouched while it is open and after Escape (then q) closes it.
fn on_one_screen_only(key: &str, shows_something: bool) {
    let cli = two_screens();
    for (index, (pressed, _)) in SCREENS.iter().enumerate() {
        let (other, _) = SCREENS[1 - index];
        let pressed_before = (screen(&cli, pressed), status(&cli, pressed));
        let other_before = screen(&cli, other);
        press(&cli, pressed, &["C-a", key]);
        settle();
        if shows_something {
            // Under load a popup can take longer than the settle to draw.
            assert!(
                cli.wait_for(10, || {
                    (screen(&cli, pressed), status(&cli, pressed)) != pressed_before
                }),
                "prefix+{key} on {pressed} showed nothing there"
            );
        }
        assert!(
            untouched(&cli, other, &other_before),
            "prefix+{key} on {pressed} reached {other}:\n{}\n{}",
            screen(&cli, other),
            status(&cli, other)
        );
        press(&cli, pressed, &["Escape"]);
        settle();
        if screen(&cli, pressed) != pressed_before.0 {
            press(&cli, pressed, &["q"]);
            settle();
        }
        assert!(
            untouched(&cli, other, &other_before),
            "closing prefix+{key} on {pressed} reached {other}:\n{}\n{}",
            screen(&cli, other),
            status(&cli, other)
        );
    }
}

macro_rules! keys {
    ($($name:ident => $key:expr, $shows:expr;)*) => {
        $(
            #[test]
            fn $name() {
                tx_tests::require_tmux!();
                on_one_screen_only($key, $shows);
            }
        )*
    };
}

// Every prefix key a plugin binds, but the assistant's (disabled here: it starts an engine).
// prefix+Space shows nothing with no agent waiting.
keys! {
    picker => "t", true;
    keymap => "?", true;
    switch => "P", true;
    timeline => "T", true;
    board => "b", true;
    graph => "g", true;
    home => "m", true;
    usage => "U", true;
    tune => "u", true;
    artifacts => "A", true;
    attention => "Space", false;
    edit => "e", true;
    fork => "f", true;
    spawn => "n", true;
    kill => "X", true;
    views => "s", true;
    labels => "S", true;
    nuke => "Q", true;
}

/// Supply only the two test IDEs and the unrelated outer server to discovery. The target
/// has no switcher, like an older test build, so detaching should return to the source.
#[test]
fn switch_to_a_view_on_another_instance_and_back() {
    tx_tests::require_tmux!();
    let source = Cli::new();
    let target = Cli::new();
    target.write_yaml(
        "plugins:\n  home: { enabled: false }\n  ui: { settings: { keys: { views: null } } }\n",
    );
    target.ok(&["update"]);
    target.create("hidden-agent");
    for name in ["first", "second"] {
        target.ok(&["ui", "view", "open", name]);
    }
    for (name, kind) in [
        ("home-console", "shell"),
        ("hidden-editor", "editor"),
        ("hidden-timeline", "timeline"),
    ] {
        target.ok(&["process", "open", name, "--kind", kind, "--", "sleep", "60"]);
    }
    source.write_yaml("plugins:\n  assistant: { enabled: false }\n");
    source.ok(&["update"]);
    let sockets = format!(
        "printf 'n%s\\0' {} {} {}",
        source.sock().display(),
        source.outer_sock().display(),
        target.sock().display(),
    );
    source.shim_path(&[("lsof", &sockets)]);
    // First execution of a new script on macOS can outlast the discovery timeout.
    let listing = Command::new(source.dir.path().join("shim/lsof"))
        .output()
        .unwrap();
    assert!(listing.status.success());
    source.in_outer_pane(&format!(
        "env SHELL={} PATH={}/shim:$PATH {} {} ui attach original",
        tx_tests::suite_shell(),
        source.dir.path().display(),
        tx_tests::tx_bin().display(),
        source.arguments()
    ));
    assert!(source.wait_for(10, || !client_on(&source, "original").is_empty()));
    press(&source, "outer", &["C-a", "s"]);
    let tree = || screen(&source, "outer");
    assert!(
        source.wait_for(10, || tree().contains("original*")),
        "{}",
        tree()
    );
    assert!(tree().contains("(0) - "), "{}", tree());
    assert!(tree().contains("(current)  1 view"), "{}", tree());
    assert!(tree().contains("(1)   └─ original*"), "{}", tree());
    assert!(tree().contains("(2) + "), "{}", tree());
    assert!(!tree().contains("preview"));
    press(&source, "outer", &["-"]);
    assert!(source.wait_for(5, || !tree().contains("original*")));
    assert!(tree().contains("(0) + "), "{}", tree());
    assert!(!tree().contains("outer.sock"));
    assert!(!tree().contains("second"));
    press(&source, "outer", &["Tab", "+"]);
    assert!(
        source.wait_for(5, || tree().contains("second")),
        "{}",
        tree()
    );
    assert!(tree().contains("2 views"), "{}", tree());
    for name in [
        "hidden-agent",
        "home-console",
        "hidden-editor",
        "hidden-timeline",
    ] {
        assert!(!tree().contains(name), "{}", tree());
    }
    assert!(tree().contains("C-a d returns here"), "{}", tree());
    press(&source, "outer", &["Down", "Down", "Enter"]);
    assert!(
        source.wait_for(5, || !client_on(&target, "second").is_empty()),
        "{}",
        tree()
    );
    assert!(client_on(&source, "original").is_empty());
    press(&source, "outer", &["C-a", "d"]);
    assert!(
        source.wait_for(5, || !client_on(&source, "original").is_empty()),
        "{}",
        tree()
    );
    assert!(client_on(&target, "second").is_empty());
    assert_eq!(
        source.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            "=original:",
            "#{pane_in_mode}"
        ]),
        "0",
        "the handoff left the launcher’s exit status in view mode"
    );
}

/// Attach-to started on both screens at once: each Enter attaches its own screen's pick.
#[test]
fn attach_to_on_both_screens_keeps_each_pick() {
    tx_tests::require_tmux!();
    let cli = two_screens();
    cli.create("pick-left");
    cli.create("pick-right");
    cli.ok(&["_show", &client_on(&cli, "left"), "attach-to", "pick-left"]);
    cli.ok(&[
        "_show",
        &client_on(&cli, "right"),
        "attach-to",
        "pick-right",
    ]);
    press(&cli, "outer", &["Enter"]);
    assert!(
        cli.wait_for(5, || !client_on(&cli, "pick-left").is_empty()),
        "screen 1 did not attach its own pick"
    );
    assert!(client_on(&cli, "pick-right").is_empty());
    press(&cli, "outer2", &["Enter"]);
    assert!(
        cli.wait_for(5, || !client_on(&cli, "pick-right").is_empty()),
        "screen 2 did not attach its own pick"
    );
}

/// A resident popup (one TUI session shared by every screen) open on both screens: q on one
/// closes that screen's popup only.
fn resident_popup_closes_on_one_screen(key: &str, resident: &str) {
    let cli = two_screens();
    press(&cli, "outer", &["C-a", key]);
    settle();
    press(&cli, "outer2", &["C-a", key]);
    settle();
    let viewers = || {
        cli.tmux_out(&[
            "list-clients",
            "-t",
            &format!("={resident}"),
            "-F",
            "#{client_name}",
        ])
        .lines()
        .count()
    };
    assert_eq!(viewers(), 2, "prefix+{key} did not open on both screens");
    press(&cli, "outer", &["q"]);
    assert!(
        cli.wait_for(5, || viewers() == 1),
        "q closed {} popups",
        2 - viewers()
    );
}

#[test]
fn timeline_closes_on_one_screen() {
    tx_tests::require_tmux!();
    resident_popup_closes_on_one_screen("T", "tx-timeline");
}

#[test]
fn graph_closes_on_one_screen() {
    tx_tests::require_tmux!();
    resident_popup_closes_on_one_screen("g", "tx-graph");
}
