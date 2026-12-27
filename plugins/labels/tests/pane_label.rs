//! `_pane-label` against a real tmux server: the exact text of every kind of label, and how
//! many tmux processes one label costs.

use tx_client::remote::{CachedRemoteAgent, HostCache};
use tx_core::Agent;
use tx_tests::{Cli, pane_id_of};

const EMPTY: &str = "#[fg=default,dim]\u{2014}#[default]";

fn name_body(name: &str) -> String {
    format!("#[#{{?pane_active,bold,nobold}}]{name}#[default]")
}

fn chips(badges: &[&str]) -> String {
    badges
        .iter()
        .map(|badge| format!("#[#{{@tx-chip-style}}] {badge} #[default]"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn sandbox() -> Cli {
    Cli::with_plugins_and_fake_engine(&["labels"])
}

fn set(cli: &Cli, scope: &[&str], option: &str, value: &str) {
    let arguments = [&["set-option"], scope, &[option, value]].concat();
    let output = cli.tmux(&arguments);
    assert!(output.status.success(), "{arguments:?}: {output:?}");
}

fn set_on_session(cli: &Cli, session: &str, option: &str, value: &str) {
    set(cli, &["-t", &format!("={session}:")], option, value);
}

fn new_session(cli: &Cli, name: &str) {
    let output = cli.tmux(&["new-session", "-d", "-s", name, "-c", "/tmp", "sh"]);
    assert!(output.status.success(), "{output:?}");
}

/// A pane of a new `outer` session with a tmux client on `inner` in it; its id.
fn nest(cli: &Cli, inner: &str) -> String {
    new_session(cli, "outer");
    let attach = format!(
        "TMUX= tmux -S {} attach -t '={inner}'",
        cli.sock().to_str().unwrap()
    );
    assert!(
        cli.tmux(&["send-keys", "-t", "=outer:", &attach, "Enter"])
            .status
            .success()
    );
    // A shell typing into a fresh pane can take seconds under load.
    assert!(
        cli.wait_for(15, || !cli.tmux_out(&["list-clients"]).is_empty()),
        "nested client never attached"
    );
    pane_id_of(cli, "outer")
}

fn label(cli: &Cli, pane: &str) -> String {
    cli.ok(&["_pane-label", pane])
}

/// The label of `pane` and how many tmux processes it took.
fn counted_label(cli: &Cli, pane: &str) -> (String, usize) {
    let log = cli.state().join("tmux-calls");
    let _ = std::fs::remove_file(&log);
    let real_path = std::env::var("PATH").unwrap();
    let path = cli.shim_path(&[(
        "tmux",
        &format!(
            "echo call >> '{}'\nPATH='{real_path}' exec tmux \"$@\"",
            log.display()
        ),
    )]);
    let output = cli.run(&["_pane-label", pane], &[("PATH", path.as_str())], "");
    assert!(output.status.success(), "{output:?}");
    let calls = std::fs::read_to_string(&log).unwrap().lines().count();
    (String::from_utf8(output.stdout).unwrap(), calls)
}

#[test]
fn an_empty_pane_takes_one_tmux_call() {
    tx_tests::require_tmux!();
    let cli = sandbox();
    new_session(&cli, "outer");
    let pane = pane_id_of(&cli, "outer");
    assert_eq!(counted_label(&cli, &pane), (EMPTY.to_owned(), 1));
}

#[test]
fn a_badged_empty_pane_is_waiting() {
    tx_tests::require_tmux!();
    let cli = sandbox();
    new_session(&cli, "outer");
    let pane = pane_id_of(&cli, "outer");
    set(&cli, &["-p", "-t", &pane], "@tx-badge", " a\tb , c,, c ");
    assert_eq!(
        counted_label(&cli, &pane),
        (
            format!(
                "#[fg=default,dim]waiting#[default] #[align=right]{}",
                chips(&["a\tb", "c"])
            ),
            1
        )
    );
}

#[test]
fn a_remote_pane_ignores_its_badge() {
    tx_tests::require_tmux!();
    let cli = sandbox();
    new_session(&cli, "outer");
    let pane = pane_id_of(&cli, "outer");
    set(&cli, &["-p", "-t", &pane], "@remote-session", "rbox:worker");
    set(&cli, &["-p", "-t", &pane], "@tx-badge", "a");
    assert_eq!(
        counted_label(&cli, &pane),
        ("(r) rbox:worker".to_owned(), 1)
    );
}

#[test]
fn a_session_without_a_record_shows_its_name_and_both_badges() {
    tx_tests::require_tmux!();
    let cli = sandbox();
    new_session(&cli, "inner");
    let pane = nest(&cli, "inner");
    assert_eq!(counted_label(&cli, &pane), (name_body("inner"), 2));

    set(&cli, &["-p", "-t", &pane], "@tx-badge", "pane,both");
    set_on_session(&cli, "inner", "@tx-badge", "both,session");
    assert_eq!(
        label(&cli, &pane),
        format!(
            "#[fg=default,dim]waiting#[default] #[align=right]{}",
            chips(&["pane", "both", "session"])
        )
    );
}

#[test]
fn badges_of_the_inner_sessions_pane_window_and_server_are_not_the_sessions() {
    tx_tests::require_tmux!();
    let cli = sandbox();
    new_session(&cli, "inner");
    let inner_pane = pane_id_of(&cli, "inner");
    let pane = nest(&cli, "inner");
    set(&cli, &["-p", "-t", &inner_pane], "@tx-badge", "inner-pane");
    set(&cli, &["-w", "-t", "=inner:"], "@tx-badge", "window");
    set(&cli, &["-g"], "@tx-badge", "global");
    assert_eq!(label(&cli, &pane), name_body("inner"));

    set_on_session(&cli, "inner", "@tx-badge", "session");
    set(&cli, &["-p", "-t", &inner_pane], "@tx-badge", "");
    assert_eq!(
        label(&cli, &pane),
        format!(
            "#[fg=default,dim]waiting#[default] #[align=right]{}",
            chips(&["session"])
        )
    );
}

#[test]
fn an_agent_with_a_record_takes_two_tmux_calls() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = sandbox();
    cli.create_fake("inner");
    cli.ok(&["tag", "inner", "t1"]);
    let pane = nest(&cli, "inner");
    set_on_session(&cli, "inner", "@tx-badge", "a");
    let (text, calls) = counted_label(&cli, &pane);
    assert!(text.contains(&name_body("inner")), "{text:?}");
    assert!(text.contains("]t1#[default]"), "{text:?}");
    assert!(
        text.ends_with(&format!(" #[align=right]{}", chips(&["a"]))),
        "{text:?}"
    );
    assert_eq!(calls, 2);
}

#[test]
fn a_view_stands_for_the_agent_it_shows() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = sandbox();
    cli.create_fake("shown");
    cli.ok(&["tag", "shown", "t1"]);
    new_session(&cli, "view");
    let pane = nest(&cli, "view");
    set_on_session(&cli, "view", "@tx-shows", "shown");
    let text = label(&cli, &pane);
    assert!(text.contains(&name_body("shown")), "{text:?}");
    assert!(text.contains("]t1#[default]"), "{text:?}");

    set_on_session(&cli, "view", "@tx-shows", "no\trecord");
    assert_eq!(label(&cli, &pane), name_body("no\trecord"));
}

fn proxy(cli: &Cli, session: &str, state: Option<&str>) {
    set_on_session(cli, session, "@tx-remote-host", "rbox");
    set_on_session(cli, session, "@tx-remote-agent", "worker");
    if let Some(state) = state {
        set_on_session(cli, session, "@tx-remote-state", state);
    }
}

const MUTED_HOST: &str = "  #[fg=default,dim]rbox#[default]";

#[test]
fn a_remote_proxy_shows_its_state() {
    tx_tests::require_tmux!();
    let cli = sandbox();
    new_session(&cli, "inner");
    let pane = nest(&cli, "inner");
    proxy(&cli, "inner", None);
    let (connecting, calls) = counted_label(&cli, &pane);
    assert_eq!(calls, 2);
    assert!(connecting.contains(&name_body("worker")), "{connecting:?}");
    assert!(connecting.contains("  connecting#[default]"), "{connecting:?}");
    assert!(connecting.ends_with(MUTED_HOST), "{connecting:?}");

    for (state, suffix) in [
        ("connecting", Some("  connecting")),
        ("ended", Some("  ended")),
        ("disconnected", Some("  disconnected")),
        ("connected", None),
    ] {
        set_on_session(&cli, "inner", "@tx-remote-state", state);
        let text = label(&cli, &pane);
        assert!(text.contains(&name_body("worker")), "{state}: {text:?}");
        assert!(text.ends_with(MUTED_HOST), "{state}: {text:?}");
        match suffix {
            Some(suffix) => assert!(text.contains(suffix), "{state}: {text:?}"),
            None => assert!(!text.contains("  connect"), "{state}: {text:?}"),
        }
    }
}

#[test]
fn a_view_showing_a_remote_proxy_is_labelled_as_the_proxy() {
    tx_tests::require_tmux!();
    let cli = sandbox();
    new_session(&cli, "proxy");
    proxy(&cli, "proxy", Some("ended"));
    new_session(&cli, "view");
    set_on_session(&cli, "view", "@tx-shows", "proxy");
    let pane = nest(&cli, "view");
    let text = label(&cli, &pane);
    assert!(text.contains(&name_body("worker")), "{text:?}");
    assert!(text.contains("  ended"), "{text:?}");
}

#[test]
fn a_connected_proxy_shows_the_cached_remote_agent() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["labels", "remote"]);
    cli.write_yaml("remotes:\n  rbox: rbox.example\n");
    let agent: Agent = serde_json::from_value(serde_json::json!({
        "id": "0b7c4d3e-1111-4222-8333-944455556666",
        "name": "worker",
        "engine": "claude",
        "working_directory": "/tmp",
        "roles": [],
        "state": "working",
        "created_at": 1.0,
        "last_modified_at": 1.0,
        "tags": ["far"],
    }))
    .unwrap();
    let cache = HostCache {
        host: "rbox".to_owned(),
        ssh: "rbox.example".to_owned(),
        fetched_at: 1.0,
        agents: vec![CachedRemoteAgent {
            host: "rbox".to_owned(),
            target: "rbox:worker".to_owned(),
            remote_tag: "remote:rbox".to_owned(),
            agent,
        }],
    };
    let directory = cli.state().join("remotes");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("rbox.json"),
        serde_json::to_vec(&cache).unwrap(),
    )
    .unwrap();
    new_session(&cli, "inner");
    proxy(&cli, "inner", Some("connected"));
    let pane = nest(&cli, "inner");
    let (text, calls) = counted_label(&cli, &pane);
    assert!(text.contains(&name_body("worker")), "{text:?}");
    assert!(text.contains("]far#[default]"), "{text:?}");
    assert!(text.ends_with(MUTED_HOST), "{text:?}");
    assert_eq!(calls, 2);
}
