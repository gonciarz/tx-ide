//! The ui plugin in isolation: `ui attach`, `tx update` guards, and `_show-session attach-to`.

use std::path::PathBuf;
use std::process::{Command, Output};

use tx_tests::Cli;

fn conf(cli: &Cli) -> PathBuf {
    cli.state().join("tmux.conf")
}

fn tmux_with_conf(cli: &Cli, args: &[&str]) -> Output {
    Command::new("tmux")
        .arg("-S")
        .arg(cli.sock())
        .arg("-f")
        .arg(conf(cli))
        .args(args)
        .env_remove("TMUX")
        .output()
        .unwrap()
}

/// What `tx update` prints when no update step is pending and only `ui` prints: the ui
/// updater's lines, each prefixed with the plugin id.
fn updated(ui_lines: &[&str]) -> String {
    let mut out = format!(
        "update steps are at {}: nothing pending\n",
        tx_core::updates::latest()
    );
    for line in ui_lines {
        out.push_str(&format!("ui: {line}\n"));
    }
    out
}

fn attach_command(cli: &Cli) -> String {
    format!(
        "env SHELL={} {} {} ui attach",
        tx_tests::suite_shell(),
        tx_tests::tx_bin().display(),
        cli.arguments()
    )
}

#[test]
fn ui_install_is_gone() {
    let cli = Cli::with_plugins(&["ui"]);
    assert!(
        cli.fails(&["ui", "install"], 2)
            .starts_with("usage: tx ui view")
    );
    cli.fails(&["update", "x"], 2);
    let text = std::fs::read_to_string(conf(&cli)).unwrap_or_default();
    assert!(!text.contains("@tx-bin"), "{text:?}");
}

#[test]
fn no_reload_and_no_hint_without_a_server() {
    let cli = Cli::with_plugins(&["ui"]);
    assert_eq!(
        cli.ok(&["update"]),
        updated(&[&conf(&cli).display().to_string()])
    );
}

#[test]
fn update_refuses_unsafe_paths() {
    let cli = Cli::with_plugins(&["ui"]);
    let state = cli.dir.path().join("with space");
    let output = Command::new(tx_tests::tx_bin())
        .args(tx_tests::directory_flags(&state))
        .args(tx_tests::plugin_flags(&cli.plugin_dirs))
        .args(["update"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "tx: update: ui: path contains unsafe characters: {}\ntx: update: ui: exit 1\n",
            state.display()
        )
    );
    let text = std::fs::read_to_string(state.join("tmux.conf")).unwrap_or_default();
    assert!(!text.contains("@tx-bin"), "{text:?}");
    // The resources are `tx update`'s own to publish, and no path of theirs goes into a config.
    assert!(state.join("harness/roles/COMMON.md").is_file());
    assert!(!state.join("keys/.installed").exists());
}

#[test]
fn ui_attach_lands_in_a_view_home() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui"]);
    cli.create_fake("a");
    cli.in_outer_pane(&attach_command(&cli));
    assert!(
        cli.wait_for(5, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "home"),
        "no client attached to home"
    );
    let option = |name: &str| cli.tmux_out(&["show-options", "-vt", "=home:", name]);
    assert_eq!(option("@tx-view"), "1");
    assert_eq!(option("@tx-view-kind"), "home");
    assert_eq!(option("status"), "on");
    assert_eq!(
        cli.tmux_out(&["show-window-options", "-vt", "=home:", "pane-border-status"]),
        "top"
    );
    assert_eq!(
        cli.tmux_out(&["display-message", "-p", "-t", "=home:", "#{window_name}"]),
        "home"
    );
}

/// A tmux server keeps the environment of the call that starts it, and every pane inherits it.
/// `tx ui attach` is that call, and as a bundle it is the program `tx-ide`, which holds
/// everything `tx` gave it: the core's coordinates, the roots the harness names for this one
/// command (`TX_PROFILE_PATH`, `TX_PLUGIN_PATH`), its own `TX_PLUGIN_*`. None of that becomes
/// the server's: it holds what the caller of `tx` held, and the `TX_BIN` the composed config
/// sets.
#[test]
fn the_server_ui_attach_starts_holds_what_the_caller_of_tx_held() {
    tx_tests::require_tmux!();
    // What reaches `tx` from the suite's own environment (the harness drops `TX_SESSION_ID`),
    // one more variable this caller holds, and the config's `TX_BIN`.
    let mut expected: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("TX_") && name != "TX_SESSION_ID")
        .chain(["TX_APPNAME".to_owned(), "TX_BIN".to_owned()])
        .collect();
    expected.sort_unstable();
    expected.dedup();
    let cli = Cli::with_plugins(&["ui"]);
    cli.ok(&["update"]);
    cli.run(
        &["ui", "attach"],
        &[
            ("SHELL", tx_tests::suite_shell()),
            ("TMUX", "/tmp/not-the-core.sock,1,0"),
            ("TX_APPNAME", "tx-ide"),
        ],
        "",
    );
    assert!(cli.tmux(&["has-session", "-t", "=home"]).status.success());
    let mut held: Vec<String> = cli
        .tmux_out(&["show-environment", "-g"])
        .lines()
        .filter(|line| line.starts_with("TX_"))
        .map(|line| line.split('=').next().unwrap().to_owned())
        .collect();
    held.sort_unstable();
    assert_eq!(held, expected);
}

#[test]
fn ui_attach_inside_another_tmux_says_its_prefix_wins() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["ui"]);
    let output = cli.run(
        &["ui", "attach"],
        &[
            ("SHELL", tx_tests::suite_shell()),
            ("TMUX", "/tmp/not-the-core.sock,1,0"),
        ],
        "",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(
            "tx ui attach: nesting inside another tmux (socket /tmp/not-the-core.sock); its prefix wins \u{2014} press the prefix twice to reach the IDE's keys\n"
        ),
        "{stderr:?}"
    );
    assert!(cli.tmux(&["has-session", "-t", "=home"]).status.success());
}

#[test]
fn ui_attach_inside_the_core_switches_the_client() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui"]);
    cli.create_fake("other");
    cli.in_outer_pane(&format!(
        "TMUX= tmux -S {} attach -t =other",
        cli.sock().display()
    ));
    assert!(
        cli.wait_for(5, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "other"),
        "client never attached"
    );
    let inside = format!("{},1,0", cli.sock().display());
    let output = cli.run(
        &["ui", "attach"],
        &[("SHELL", tx_tests::suite_shell()), ("TMUX", &inside)],
        "",
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        cli.tmux_out(&["list-clients", "-F", "#{client_session}"]),
        "home"
    );
    assert_eq!(
        cli.tmux_out(&["show-options", "-vt", "=home:", "@tx-view"]),
        "1"
    );
}

/// `tx _show-session <client> attach-to <session> <pane>` from a terminal attached through an outer
/// tmux: the `tx-attach-to` table takes the terminal's keys under a gold border, a pane number
/// attaches directly (one with no pane, and a stray key, stay in the mode).
#[test]
fn attach_to_a_pane_number_attaches_directly_and_invalid_keys_stay() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["ui"]);
    cli.ok(&["update"]);
    for args in [
        &[
            "new-session",
            "-d",
            "-s",
            "host",
            "-x",
            "120",
            "-y",
            "40",
            "sh",
        ][..],
        &["split-window", "-d", "-t", "=host:", "sh"],
        &["new-session", "-d", "-s", "target", "sh"],
    ] {
        assert!(tmux_with_conf(&cli, args).status.success(), "{args:?}");
    }
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-keys", "-T", "tx-attach-to", "Enter"])
            .contains("_attach-to-pane")),
        "tx-attach-to never bound"
    );
    let sock = cli.sock().display().to_string();
    cli.in_outer_pane(&format!("TMUX= tmux -S {sock} attach -t =host"));
    assert!(
        cli.wait_for(10, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "host"),
        "the terminal never attached"
    );
    let client = cli.tmux_out(&["list-clients", "-F", "#{client_name}"]);
    let panes = cli.tmux_out(&[
        "list-panes",
        "-t",
        "=host:",
        "-F",
        "#{pane_id} #{pane_index}",
    ]);
    let panes: Vec<(&str, &str)> = panes
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let [(first, _), (second, second_index)] = panes[..] else {
        panic!("{panes:?}");
    };
    let table = || {
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-c",
            &client,
            "#{client_key_table}",
        ])
    };
    let border = || {
        cli.tmux_out(&[
            "show-options",
            "-wv",
            "-t",
            "=host:",
            "pane-active-border-style",
        ])
    };
    let press = |key: &str| {
        let sent = Command::new("tmux")
            .arg("-S")
            .arg(cli.outer_sock())
            .args(["-f", "/dev/null", "send-keys", "-t", "=outer:", key])
            .env_remove("TMUX")
            .output()
            .unwrap();
        assert!(sent.status.success(), "{sent:?}");
    };

    cli.ok(&["_show-session", &client, "attach-to", "target", first]);
    assert_eq!(table(), "tx-attach-to");
    let signal = cli.tmux_out(&["show-option", "-gv", "@tx-picking-style"]);
    assert!(!signal.is_empty(), "theme never set @tx-picking-style");
    assert_eq!(border(), signal);

    // A number for a pane that does not exist stays in the picker.
    press("9");
    assert_eq!(
        table(),
        "tx-attach-to",
        "a missing pane number left the mode"
    );

    // A stray key stays in the picker.
    press("x");
    assert_eq!(table(), "tx-attach-to", "a stray key left the mode");

    // A number for an existing pane attaches directly (no Enter needed).
    press(second_index);
    assert!(
        cli.wait_for(10, || cli
            .tmux_out(&["list-clients", "-F", "#{client_session}"])
            .lines()
            .any(|session| session == "target")),
        "the pane number never attached target"
    );
    assert_eq!(
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            second,
            "#{pane_current_command}"
        ]),
        "tmux"
    );
    assert_eq!(table(), "root");
    assert_eq!(border(), "");
    cli.tmux(&["kill-server"]);
}

/// Issue #266: `_show-session` invoked with a nested client and inner pane (such as a remote proxy
/// `<agent>@<host>` nested inside `home`) must resolve up to `home`'s hosting pane — never switch
/// the outer terminal directly away from `home` or paint the picking border on the inner session.
#[test]
fn show_session_from_nested_remote_proxy_keeps_home_view_intact() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["ui"]);
    cli.ok(&["update"]);
    for args in [
        &[
            "new-session",
            "-d",
            "-s",
            "home",
            "-x",
            "120",
            "-y",
            "40",
            "sh",
        ][..],
        &["set-option", "-t", "=home:", "@tx-view", "1"],
        &["set-option", "-t", "=home:", "@tx-view-kind", "home"],
        &["split-window", "-d", "-t", "=home:", "sh"],
        &["new-session", "-d", "-s", "worker@vps", "sleep", "60"],
        &["set-option", "-t", "=worker@vps:", "@tx-view", "1"],
        &["set-option", "-t", "=worker@vps:", "@tx-view-kind", "remote"],
        &["new-session", "-d", "-s", "target@vps", "sleep", "60"],
        &["set-option", "-t", "=target@vps:", "@tx-view", "1"],
        &["set-option", "-t", "=target@vps:", "@tx-view-kind", "remote"],
    ] {
        assert!(tmux_with_conf(&cli, args).status.success(), "{args:?}");
    }
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-keys", "-T", "tx-attach-to", "Enter"])
            .contains("_attach-to-pane")),
        "tx-attach-to never bound"
    );
    let panes: Vec<String> = cli
        .tmux_out(&["list-panes", "-t", "=home:", "-F", "#{pane_id}"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(panes.len(), 2, "{panes:?}");
    let hosting_pane = &panes[1];
    let inner_pane = cli.tmux_out(&["list-panes", "-t", "=worker@vps:", "-F", "#{pane_id}"]);
    let sock = cli.sock().display().to_string();
    cli.in_outer_pane(&format!("TMUX= tmux -S {sock} attach -t =home"));
    assert!(
        cli.wait_for(10, || cli
            .tmux_out(&["list-clients", "-F", "#{client_session}"])
            .lines()
            .any(|session| session == "home")),
        "outer terminal never attached to home"
    );
    let outer_client = cli
        .tmux_out(&["list-clients", "-t", "=home", "-F", "#{client_name}"])
        .lines()
        .next()
        .unwrap()
        .to_owned();
    cli.ok(&["_attach-to-pane", &outer_client, "worker@vps", hosting_pane]);
    assert!(
        cli.wait_for(10, || !cli
            .tmux_out(&["list-clients", "-t", "=worker@vps", "-F", "#{client_name}"])
            .is_empty()),
        "worker@vps never attached inside home"
    );
    let nested_client = cli
        .tmux_out(&["list-clients", "-t", "=worker@vps", "-F", "#{client_name}"])
        .lines()
        .next()
        .unwrap()
        .to_owned();

    // 1. attach-to with nested client + inner pane must highlight `home`, never `worker@vps`.
    cli.ok(&[
        "_show-session",
        &nested_client,
        "attach-to",
        "target@vps",
        &inner_pane,
    ]);
    let signal = cli.tmux_out(&["show-option", "-gv", "@tx-picking-style"]);
    assert_eq!(
        cli.tmux_out(&[
            "show-options",
            "-wv",
            "-t",
            "=home:",
            "pane-active-border-style",
        ]),
        signal,
        "home did not get the picking border"
    );
    assert_eq!(
        cli.tmux_out(&[
            "show-options",
            "-wv",
            "-t",
            "=worker@vps:",
            "pane-active-border-style",
        ]),
        "",
        "inner remote proxy should not receive the picking border"
    );
    let sent = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["-f", "/dev/null", "send-keys", "-t", "=outer:", "Escape"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(sent.status.success(), "{sent:?}");
    assert!(
        cli.wait_for(5, || cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            &outer_client,
            "#{client_key_table}",
        ]) == "root"),
        "Escape never left tx-attach-to"
    );

    // 2. focus of a target no pane shows is refused and moves nothing.
    let client_sessions = || {
        cli.tmux_out(&["list-clients", "-F", "#{client_name} #{client_session} #{pane_id}"])
    };
    let before = client_sessions();
    let refused = cli.fails(
        &["_show-session", &nested_client, "focus", "target@vps", &inner_pane],
        1,
    );
    assert!(refused.contains("not attached to any pane"), "{refused}");
    assert_eq!(client_sessions(), before);

    // 3. open (unattached target) with nested client + inner pane must nest into `hosting_pane`
    //    and keep `outer_client` on `home`.
    cli.ok(&[
        "_show-session",
        &nested_client,
        "open",
        "target@vps",
        &inner_pane,
    ]);
    assert!(
        cli.wait_for(10, || !cli
            .tmux_out(&["list-clients", "-t", "=target@vps", "-F", "#{client_name}"])
            .is_empty()),
        "target@vps never attached into hosting_pane"
    );
    assert_eq!(
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            &outer_client,
            "#{client_session}",
        ]),
        "home",
        "outer client was switched away from home"
    );
    let hosting_tty = cli.tmux_out(&["display-message", "-p", "-t", hosting_pane, "#{pane_tty}"]);
    let target_tty = cli.tmux_out(&["list-clients", "-t", "=target@vps", "-F", "#{client_tty}"]);
    assert_eq!(
        target_tty, hosting_tty,
        "target@vps did not land in hosting_pane"
    );
    cli.tmux(&["kill-server"]);
}

/// A directory with an executable `name` that appends its arguments, one a line, to `log`.
fn shim(cli: &Cli, name: &str, log: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = cli.dir.path().join(format!("bin-{name}"));
    std::fs::create_dir_all(&bin).unwrap();
    let program = bin.join(name);
    std::fs::write(
        &program,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn with_no_command_set_a_hop_under_wayland_takes_the_compositors_own() {
    let cli = Cli::with_plugins(&["ui"]);
    let asked = cli.dir.path().join("asked");
    let path = format!(
        "{}:{}",
        shim(&cli, "swaymsg", &asked).display(),
        std::env::var("PATH").unwrap()
    );
    let sway = [
        ("PATH", path.as_str()),
        ("WAYLAND_DISPLAY", "wayland-1"),
        ("SWAYSOCK", "/run/user/1000/sway-ipc.sock"),
    ];
    let output = cli.run(&["_focus-adjacent-screen", "L", "%0"], &sway, "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(&asked).unwrap(),
        "focus\noutput\nleft\n"
    );
}

#[test]
fn a_hop_past_the_outer_edge_runs_the_command_set_for_its_direction() {
    let cli = Cli::with_plugins(&["ui"]);
    let hopped = cli.dir.path().join("hopped");
    cli.write_yaml(&format!(
        "plugins:\n  ui:\n    settings:\n      screen_hop:\n        left: \"echo left >> '{0}'\"\n        right: \"echo nothing here >&2; exit 3\"\n",
        hopped.display()
    ));
    let output = cli.run(&["_focus-adjacent-screen", "L", "%0"], &[], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(&hopped).unwrap(), "left\n");
    // A failing command is said, with what it said; the hop itself is not an error.
    let output = cli.run(&["_focus-adjacent-screen", "R", "%0"], &[], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "screen hop: echo nothing here >&2; exit 3: exit status: 3: nothing here\n"
    );
    // A direction with no command takes the built-in hop, which has nothing to say here.
    cli.write_yaml("plugins:\n  ui:\n    settings:\n      screen_hop: { left: null }\n");
    assert_eq!(cli.ok(&["_focus-adjacent-screen", "L", "%0"]), "");
    // A misspelt direction is refused like any unknown setting.
    cli.write_yaml("plugins:\n  ui:\n    settings:\n      screen_hop: { lfet: x }\n");
    let output = cli.run(&["_focus-adjacent-screen", "L", "%0"], &[], "");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown field `lfet`"),
        "{output:?}"
    );
}
