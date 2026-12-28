//! The picker plugin through the binary: the feed, the nesting `pick`, the plugin switch.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use tx_tests::{Cli, pane_id_of};

fn assert_rows(feed: &str, expected: usize) {
    let lines: Vec<&str> = feed.lines().collect();
    assert_eq!(lines.len(), expected, "{feed:?}");
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields.len(), 5, "{line:?}");
        assert!(fields[3].starts_with('$'), "{line:?}");
    }
}

#[test]
fn list_prints_one_row_per_running_session() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    cli.create_fake("a");
    cli.create_fake("b");
    assert_rows(&cli.ok(&["_list"]), 2);
}

#[test]
fn list_tolerates_malformed_hooks_ext() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    let id = cli.create_fake("a");
    cli.create_fake("b");
    let record = tx_tests::record_path(&cli, &id);
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    json["ext"] = serde_json::json!({"hooks": 5});
    std::fs::write(&record, json.to_string()).unwrap();
    assert_rows(&cli.ok(&["_list"]), 2);
}

#[test]
fn list_is_empty_newline_without_sessions() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["picker"]);
    assert_eq!(cli.ok(&["_list"]), "\n");
}

/// A program of the agent `parent`.
fn open_program(cli: &Cli, name: &str, parent: &str) {
    cli.ok(&[
        "process", "open", name, "--kind", "shell", "--parent", parent, "--", "sleep", "600",
    ]);
}

fn has_session(cli: &Cli, name: &str) -> bool {
    cli.tmux(&["has-session", "-t", &format!("={name}")])
        .status
        .success()
}

/// The names in the feed of `tx _list`, run with a `tmux` on PATH that logs each call, one line
/// each, after `before`; with those lines.
fn list_logging_tmux(cli: &Cli, before: &str) -> (Vec<String>, Vec<String>) {
    let tmux = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("tmux"))
        .find(|candidate| candidate.is_file())
        .unwrap();
    let log: PathBuf = cli.state().join("tmux-calls");
    let path = cli.shim_path(&[(
        "tmux",
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\n{before}\nexec '{}' \"$@\"",
            log.display(),
            tmux.display()
        ),
    )]);
    let output = cli
        .command(&["_list"], &[("PATH", &path)])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let names = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.split('\t').next().unwrap().to_owned())
        .collect();
    let calls = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    (names, calls)
}

#[test]
fn list_takes_two_tmux_calls_however_many_programs_there_are() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    cli.create_fake("a");
    cli.create_fake("b");
    open_program(&cli, "one", "a");
    open_program(&cli, "two", "a");
    open_program(&cli, "three", "b");
    let (mut names, calls) = list_logging_tmux(&cli, "");
    names.sort();
    assert_eq!(names, ["a", "b", "one", "three", "two"]);
    assert_eq!(calls.len(), 2, "{calls:#?}");
}

#[test]
fn list_closes_the_program_of_an_ended_agent() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    cli.create_fake("a");
    cli.create_fake("b");
    open_program(&cli, "orphan", "a");
    assert!(cli.tmux(&["kill-session", "-t", "=a"]).status.success());
    let (names, _) = list_logging_tmux(&cli, "");
    assert_eq!(names, ["b"]);
    assert!(!has_session(&cli, "orphan"));
}

/// The agent and its program can both start after the records were read: here the record shows
/// up just before the listing that holds the program.
#[test]
fn list_keeps_a_program_whose_agent_the_first_reading_missed() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    let id = cli.create_fake("a");
    open_program(&cli, "program", "a");
    let record = tx_tests::record_path(&cli, &id);
    let hidden = cli.state().join("hidden-record");
    std::fs::rename(&record, &hidden).unwrap();
    let reveal = format!(
        "case \"$*\" in *list-panes*) mv '{}' '{}' ;; esac",
        hidden.display(),
        record.display()
    );
    let (names, _) = list_logging_tmux(&cli, &reveal);
    assert_eq!(names, ["program"]);
    assert!(has_session(&cli, "program"));
}

#[test]
fn pick_nests_into_a_view_pane() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    let shell = if Command::new("zsh").arg("-c").arg(":").output().is_ok() {
        "zsh"
    } else {
        "sh"
    };
    cli.create_fake("inner");
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "Views", "-c", "/tmp", shell])
            .status
            .success()
    );
    // A home base, as `tx ui attach` marks it: its shell pane hosts nested attaches.
    for (option, value) in [("@tx-view", "1"), ("@tx-view-kind", "home")] {
        let set = cli.tmux(&["set-option", "-t", "=Views:", option, value]);
        assert!(
            set.status.success(),
            "{}",
            String::from_utf8_lossy(&set.stderr)
        );
    }
    let pane = pane_id_of(&cli, "Views");
    // `run-shell` stands in for the prefix+t popup: like the popup it runs `pick` with `$TMUX`
    // set while the pane's foreground process is still the shell.
    let pick = format!(
        "FZF_DEFAULT_OPTS='--filter=inner' {} {} pick",
        tx_tests::tx_bin().display(),
        cli.arguments()
    );
    assert!(
        cli.tmux(&["run-shell", "-b", "-t", &pane, &pick])
            .status
            .success()
    );
    let mut clients = String::new();
    let mut pane_tty = String::new();
    let nested = cli.wait_for(5, || {
        pane_tty = cli.tmux_out(&["display-message", "-p", "-t", &pane, "#{pane_tty}"]);
        clients = cli.tmux_out(&["list-clients", "-F", "#{client_tty} #{session_name}"]);
        let expected = format!("{pane_tty} inner");
        clients.lines().any(|line| line == expected)
    });
    assert!(
        nested,
        "pane never hosted the nested session (pane_tty={pane_tty:?}): {clients:?}"
    );
}

/// The voice command only counts its runs; the paste stands in for the transcription.
#[test]
fn shift_m_dictates_a_message_to_the_highlighted_agent() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["ui", "picker"]);
    let toggles = cli.dir.path().join("toggles");
    cli.write_yaml(&format!(
        "plugins:\n  ui: {{ settings: {{ voice: [sh, -c, 'echo toggle >> {}'] }} }}\n",
        toggles.display()
    ));
    cli.create_fake("inner");
    let pick = format!("{} {} pick", tx_tests::tx_bin().display(), cli.arguments());
    let started = cli.tmux(&[
        "new-session",
        "-d",
        "-s",
        "Picker",
        "-x",
        "160",
        "-y",
        "30",
        &pick,
    ]);
    assert!(started.status.success());
    let shows = |target: &str, text: &str| {
        let shown = cli.wait_for(10, || {
            cli.tmux_out(&["capture-pane", "-p", "-t", target])
                .contains(text)
        });
        assert!(
            shown,
            "{target} never showed {text:?}: {}",
            cli.tmux_out(&["capture-pane", "-p", "-t", target])
        );
    };
    let toggled = |times: usize| {
        cli.wait_for(5, || {
            std::fs::read_to_string(&toggles).is_ok_and(|runs| runs.lines().count() == times)
        })
    };
    shows("=Picker:", "m/M message");
    shows("=Picker:", "inner");

    cli.tmux(&["send-keys", "-t", "=Picker:", "M"]);
    shows("=Picker:", "M finish & send");
    assert!(toggled(1), "M did not start the dictation");

    cli.tmux(&["send-keys", "-t", "=Picker:", "M"]);
    shows("=Picker:", "transcribing…");
    assert!(toggled(2), "the second M did not stop the dictation");

    cli.tmux(&["set-buffer", "ship it"]);
    cli.tmux(&["paste-buffer", "-p", "-t", "=Picker:"]);
    shows("=Picker:", "→ inner: sent");
    shows("=inner:", "<from-user>ship it</from-user>");
}

/// A picker in its own tmux session, driven by keys and by `paste-buffer -p`, which brackets the
/// text as a terminal brackets a paste.
struct PickerSession<'a> {
    cli: &'a Cli,
    name: &'static str,
}

impl<'a> PickerSession<'a> {
    fn start(cli: &'a Cli, name: &'static str) -> Self {
        let pick = format!("{} {} pick", tx_tests::tx_bin().display(), cli.arguments());
        let started = cli.tmux(&[
            "new-session",
            "-d",
            "-s",
            name,
            "-x",
            "160",
            "-y",
            "30",
            &pick,
        ]);
        assert!(started.status.success());
        let picker = Self { cli, name };
        picker.shows("NORMAL");
        picker.shows("inner");
        picker
    }

    fn screen(&self) -> String {
        self.cli
            .tmux_out(&["capture-pane", "-p", "-t", &format!("={}:", self.name)])
    }

    fn shows(&self, text: &str) {
        let shown = self.cli.wait_for(10, || self.screen().contains(text));
        assert!(shown, "the picker never showed {text:?}: {}", self.screen());
    }

    fn hides(&self, text: &str) {
        let hidden = self.cli.wait_for(10, || !self.screen().contains(text));
        assert!(hidden, "the picker kept {text:?}: {}", self.screen());
    }

    /// `/` shows on screen once fzf has handled the keys pressed before it.
    fn settle(&self) {
        self.press("/");
        self.shows("SEARCH");
    }

    fn press(&self, key: &str) {
        self.cli
            .tmux(&["send-keys", "-t", &format!("={}:", self.name), key]);
    }

    fn paste(&self, text: &str) {
        self.cli.tmux(&["set-buffer", text]);
        self.cli
            .tmux(&["paste-buffer", "-p", "-t", &format!("={}:", self.name)]);
    }
}

fn runs(cli: &Cli, session: &str) -> bool {
    cli.tmux(&["has-session", "-t", &format!("={session}")])
        .status
        .success()
}

#[test]
fn pasted_text_kills_nothing() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["kill", "picker"]);
    cli.create_fake("inner");

    let picker = PickerSession::start(&cli, "OneLine");
    picker.paste("hey buddy");
    // `/` shows on screen once fzf has read the paste.
    picker.press("/");
    picker.shows("SEARCH");
    assert!(runs(&cli, "inner"), "the paste stopped the agent");

    let picker = PickerSession::start(&cli, "Lines");
    picker.paste("hey buddy\nready today, buddy\ndy\n");
    // The first newline is Enter, which closes the picker.
    assert!(cli.wait_for(10, || !picker.screen().contains("NORMAL")));
    assert!(runs(&cli, "inner"), "the lines stopped the agent");
}

#[test]
fn only_ctrl_y_confirms_a_kill() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["kill", "picker"]);
    cli.create_fake("inner");
    let picker = PickerSession::start(&cli, "Picker");

    picker.press("d");
    picker.shows("Kill \"inner\"? [ctrl-y/N]");
    picker.paste("y");
    picker.press("y");
    picker.press("n");
    picker.press("C-y");
    picker.press("/");
    picker.shows("SEARCH");
    assert!(
        runs(&cli, "inner"),
        "`y`, or ctrl-y after `n`, stopped the agent"
    );

    picker.press("Escape");
    picker.shows("NORMAL");
    picker.press("d");
    picker.shows("Kill \"inner\"?");
    picker.press("C-y");
    assert!(
        cli.wait_for(10, || !runs(&cli, "inner")),
        "ctrl-y did not kill"
    );
    // The record stays intact so `tx respawn` still works.
    cli.ok(&["respawn", "inner"]);
    assert!(runs(&cli, "inner"));
}

#[test]
fn d_refuses_guarded_tx_assistant_and_stops_remote_agents() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["kill", "picker", "remote"]);
    cli.write_yaml("remotes:\n  rbox: { ssh: rbox.example }\n");
    cli.create_fake("tx-assistant");

    let remote_worker = serde_json::json!({
        "version": 2,
        "id": "r1",
        "name": "worker",
        "engine": "claude",
        "working_directory": "/repo",
        "roles": [],
        "state": "idle",
        "created_at": 10.0,
        "last_modified_at": 10.0,
        "tags": []
    });
    let cache_dir = cli.state().join("remotes");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        cache_dir.join("rbox.json"),
        serde_json::json!({
            "host": "rbox",
            "ssh": "rbox.example",
            "fetched_at": 100.0,
            "agents": [{
                "host": "rbox",
                "target": "rbox:worker",
                "remote_tag": "remote:rbox",
                "agent": remote_worker,
            }]
        })
        .to_string(),
    )
    .unwrap();
    let stops_file = cli.state().join("remote-stops");
    let path = cli.shim_path(&[(
        "ssh",
        &format!(
            r#"case "$*" in
  *"-O check"*|*tx_program=*) exit 1 ;;
  *show*) echo '{remote_worker}' ;;
  *stop*) echo "$*" >> '{}'; exit 0 ;;
esac"#,
            stops_file.display()
        ),
    )]);
    cli.tmux_out(&["set-environment", "-g", "PATH", &path]);

    let pick = format!(
        "env PATH='{path}' {} {} pick",
        tx_tests::tx_bin().display(),
        cli.arguments()
    );
    assert!(
        cli.tmux(&[
            "new-session",
            "-d",
            "-s",
            "GuardPicker",
            "-x",
            "160",
            "-y",
            "30",
            &pick,
        ])
        .status
        .success()
    );
    let picker = PickerSession {
        cli: &cli,
        name: "GuardPicker",
    };
    picker.shows("NORMAL");
    picker.shows("tx-assistant");
    picker.shows("worker");

    // Highlight `tx-assistant` (newest activity: local fake agent was created now).
    picker.press("d");
    picker.shows("is guarded");
    picker.press("C-y");
    assert!(runs(&cli, "tx-assistant"), "tx-assistant must not be stopped");

    // Move to `rbox:worker` (notice clears) and stop it with d then Ctrl-Y.
    picker.press("j");
    picker.hides("is guarded");
    picker.press("d");
    picker.shows("Kill \"rbox:worker\"? [ctrl-y/N]");
    picker.press("C-y");
    assert!(
        cli.wait_for(10, || {
            std::fs::read_to_string(&stops_file)
                .is_ok_and(|content| content.contains("r1"))
        }),
        "remote stop never ran; screen:\n{}",
        picker.screen()
    );
    assert!(
        cli.wait_for(10, || !picker.screen().contains("rbox:worker")),
        "stopped remote worker stayed in picker:\n{}",
        picker.screen()
    );
    assert!(runs(&cli, "tx-assistant"));
}

/// The picker reloads its list every second.
const RELOADS: Duration = Duration::from_millis(3500);

#[test]
fn the_kill_question_outlives_reloads() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["kill", "picker"]);
    cli.create_fake("other");
    cli.create_fake("inner");
    let picker = PickerSession::start(&cli, "Picker");

    picker.press("d");
    picker.shows("Kill \"inner\"?");
    std::thread::sleep(RELOADS);
    picker.shows("Kill \"inner\"?");
    picker.press("C-y");
    assert!(
        cli.wait_for(10, || !runs(&cli, "inner")),
        "ctrl-y did not kill"
    );
    picker.hides("Kill \"");
    assert!(runs(&cli, "other"), "ctrl-y stopped the other agent too");
}

#[test]
fn moving_the_cursor_takes_the_kill_question_back() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["kill", "picker"]);
    cli.create_fake("other");
    cli.create_fake("inner");
    let picker = PickerSession::start(&cli, "Picker");

    picker.press("d");
    picker.shows("Kill \"inner\"?");
    picker.press("j");
    picker.hides("Kill \"");
    picker.press("C-y");
    picker.press("k");
    picker.press("C-y");
    picker.settle();
    assert!(runs(&cli, "inner") && runs(&cli, "other"));
}

#[test]
fn a_kill_question_goes_when_its_agent_ends() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["kill", "picker"]);
    cli.create_fake("other");
    cli.create_fake("inner");
    let picker = PickerSession::start(&cli, "Picker");

    picker.press("d");
    picker.shows("Kill \"inner\"?");
    cli.ok(&["kill", "inner"]);
    picker.hides("Kill \"");
    picker.press("C-y");
    picker.settle();
    assert!(
        runs(&cli, "other"),
        "ctrl-y stopped the agent that moved up"
    );

    picker.press("Escape");
    picker.shows("NORMAL");
    picker.press("d");
    picker.shows("Kill \"other\"?");
    cli.ok(&["kill", "other"]);
    picker.hides("Kill \"");
}

#[test]
fn a_kill_question_goes_when_another_agent_takes_its_row() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["kill", "picker"]);
    let other = cli.create_fake("other");
    cli.create_fake("inner");
    let picker = PickerSession::start(&cli, "Picker");

    picker.press("d");
    picker.shows("Kill \"inner\"?");
    // The newest activity is listed first, where the cursor stays.
    let hook = cli.txi(
        &["hook", "UserPromptSubmit"],
        &[("TX_SESSION_ID", &other)],
        "{}",
    );
    assert!(hook.status.success());
    picker.hides("Kill \"");
    picker.press("C-y");
    picker.settle();
    assert!(
        runs(&cli, "inner") && runs(&cli, "other"),
        "ctrl-y stopped an agent after its question was gone"
    );
}

#[test]
fn pick_with_explicit_client_and_pane_nests_over_existing_remote_proxy() {
    tx_tests::require_tmux!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins(&["ui", "picker"]);
    cli.ok(&["update"]);
    let shell = if Command::new("zsh").arg("-c").arg(":").output().is_ok() {
        "zsh"
    } else {
        "sh"
    };
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "home", "-x", "130", "-y", "40", "-c", "/tmp", shell])
            .status
            .success()
    );
    for (option, value) in [("@tx-view", "1"), ("@tx-view-kind", "home")] {
        assert!(
            cli.tmux(&["set-option", "-t", "=home:", option, value])
                .status
                .success()
        );
    }
    assert!(
        cli.tmux(&["split-window", "-h", "-t", "=home:", "-c", "/tmp", shell])
            .status
            .success()
    );
    for name in ["worker@vps", "target@vps"] {
        assert!(
            cli.tmux(&["new-session", "-d", "-s", name, "sleep", "60"])
                .status
                .success()
        );
        for (option, value) in [("@tx-view", "1"), ("@tx-view-kind", "remote")] {
            assert!(
                cli.tmux(&["set-option", "-t", &format!("={name}:"), option, value])
                    .status
                    .success()
            );
        }
    }
    let panes: Vec<String> = cli
        .tmux_out(&["list-panes", "-t", "=home:", "-F", "#{pane_id}"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(panes.len(), 2, "{panes:?}");
    let hosting_pane = &panes[1];
    let sock = cli.sock().display().to_string();
    cli.in_outer_pane(&format!("TMUX= tmux -S {sock} attach -t =home"));
    assert!(
        cli.wait_for(10, || cli
            .tmux_out(&["list-clients", "-F", "#{client_session}"])
            .lines()
            .any(|session| session == "home")),
        "outer client never attached to home"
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
        "worker@vps never attached into hosting_pane"
    );

    let pick = format!(
        "FZF_DEFAULT_OPTS='--filter=target@vps' {} {} pick --client '{}' --pane '{}'",
        tx_tests::tx_bin().display(),
        cli.arguments(),
        outer_client,
        hosting_pane
    );
    assert!(
        cli.tmux(&[
            "display-popup",
            "-c",
            &outer_client,
            "-w",
            "118",
            "-h",
            "30",
            "-E",
            &pick,
        ])
        .status
        .success()
    );
    let hosting_tty = cli.tmux_out(&["display-message", "-p", "-t", hosting_pane, "#{pane_tty}"]);
    let landed = cli.wait_for(10, || {
        cli.tmux_out(&["list-clients", "-t", "=target@vps", "-F", "#{client_tty}"]) == hosting_tty
    });
    assert!(
        landed,
        "target@vps did not land in hosting_pane; clients={:?}",
        cli.tmux_out(&["list-clients", "-F", "#{client_name} #{client_session}"])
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
}

fn plugin_row(cli: &Cli, id: &str) -> serde_json::Value {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    rows.into_iter().find(|row| row["id"] == id).unwrap()
}

#[test]
fn picker_is_listed_active() {
    let cli = Cli::with_plugins(&["picker"]);
    assert_eq!(plugin_row(&cli, "picker")["origin"], "shipped");
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "picker\tactive"),
        "{}",
        cli.ok(&["plugins"])
    );
}

#[test]
fn at_messages_tx_assistant_with_selected_session_and_paste_protection() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["ui", "engine-claude", "assistant", "picker"]);
    let assistant_def = cli.state().join("harness/agents/tx-assistant.md");
    std::fs::create_dir_all(assistant_def.parent().unwrap()).unwrap();
    std::fs::write(
        &assistant_def,
        "---\nname: tx-assistant\ndescription: stand-in assistant\ntools: [Read]\n---\nStand-in.\n",
    )
    .unwrap();
    let assistant_repo = cli.repository("assistant-home");
    cli.ok(&[
        "create",
        "tx-assistant",
        "--cwd",
        assistant_repo.to_str().unwrap(),
        "--engine",
        "fake",
        "--agent",
        "tx-assistant",
        "--tag",
        "tx-system",
        "--prompt",
        "start",
    ]);
    cli.create_fake("inner");

    let picker = PickerSession::start(&cli, "AtPicker");
    picker.shows("@ ask");

    picker.press("@");
    picker.shows("@tx-assistant (inner)");
    // Dictated/pasted text containing newlines and picker/kill shortcuts stays literal inside the box.
    picker.paste("hey buddy\nfix /q @d in this session");
    picker.shows("hey buddy fix /q @d in this session");
    picker.press("Enter");
    picker.shows("→ tx-assistant (inner): sent");
    assert!(runs(&cli, "inner"), "pasted text must not kill inner");

    let assistant_pane = cli.wait_for(10, || {
        let screen = cli.tmux_out(&[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-50",
            "-t",
            "=tx-assistant:",
        ]);
        screen.contains(
            "<from-user session=\"inner\">hey buddy fix /q @d in this session</from-user>",
        ) && !screen.contains("<tx-command-prompt")
    });
    assert!(
        assistant_pane,
        "tx-assistant never received focused message: {}",
        cli.tmux_out(&[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-50",
            "-t",
            "=tx-assistant:"
        ])
    );

    // `/` still enters search mode, and `@` inside search types `@` instead of opening the drawer.
    picker.press("/");
    picker.shows("SEARCH");
    picker.press("@");
    picker.shows("/ @");
}

#[test]
fn disabled_picker_hides_its_verbs() {
    let cli = Cli::with_plugins(&["picker"]);
    cli.write_yaml("plugins:\n  picker: { enabled: false }\n");
    cli.fails(&["pick"], 2);
    cli.fails(&["_list"], 2);
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "picker\tdisabled"),
        "{}",
        cli.ok(&["plugins"])
    );
}
