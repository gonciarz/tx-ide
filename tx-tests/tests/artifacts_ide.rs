//! Cross-plugin checks for `artifacts` + `tour` + `ide` (bound views, prefix+A picker, attach-to).

use std::path::PathBuf;
use std::process::{Command, Stdio};

use tx_tests::{Cli, lists_verb};

fn data_dir(cli: &Cli) -> PathBuf {
    cli.state().join("plugins/artifacts")
}

fn write_file(cli: &Cli, name: &str, body: &str) -> String {
    let path = cli.dir.path().join(name);
    std::fs::write(&path, body).unwrap();
    path.to_str().unwrap().to_owned()
}

fn run_as(cli: &Cli, actor: &str, args: &[&str]) -> std::process::Output {
    cli.run(args, &[("TX_SESSION_ID", actor)], "")
}

fn ok_as(cli: &Cli, actor: &str, args: &[&str]) -> String {
    let output = run_as(cli, actor, args);
    assert!(
        output.status.success(),
        "tx {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `tx artifact create <file>`; returns the new id.
fn create(cli: &Cli, actor: &str, name: &str, body: &str) -> String {
    let file = write_file(cli, name, body);
    let out = ok_as(cli, actor, &["artifact", "create", &file]);
    let id = out
        .strip_prefix("Created artifact ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("{out:?}"));
    id.to_owned()
}

/// The program of a plugin's bundle, as `tx` runs it.
fn program(id: &str) -> PathBuf {
    tx_tests::shipped()
        .join(id)
        .join("bin")
        .join(format!("tx-{id}"))
}

/// The one row of `id` in `tx plugins --json`.
fn row(cli: &Cli, id: &str) -> serde_json::Value {
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let found: Vec<&serde_json::Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == id)
        .collect();
    assert_eq!(found.len(), 1, "{rows}");
    found[0].clone()
}

/// `tx args…` with `env`, every plugin program it starts traced into `<dir>/trace`: the output
/// of the command, and the trace.
fn traced(cli: &Cli, args: &[&str], env: &[(&str, &str)]) -> (std::process::Output, String) {
    let trace = cli.dir.path().join("trace");
    std::fs::write(&trace, "").unwrap();
    let mut env = env.to_vec();
    env.push(("TX_PLUGIN_TRACE", trace.to_str().unwrap()));
    let output = cli.run(args, &env, "");
    (output, std::fs::read_to_string(&trace).unwrap())
}

#[test]
fn the_bundles_are_the_shipped_plugins_and_their_verbs_are_their_programs() {
    let cli = Cli::shipped();
    assert_eq!(
        row(&cli, "artifacts"),
        serde_json::json!({
            "id": "artifacts", "status": "active", "detail": null, "origin": "shipped",
            "directory": tx_tests::shipped().join("artifacts"),
            "description": "Durable versioned artifacts, effort groups, and the prefix+A menu.",
            "tier": "core", "requires": [], "needs": ["git", "nvim"],
            "verbs": ["artifact", "group", "_artifact-menu", "_artifact-pick", "_artifact-go"],
            "engine": null,
        })
    );
    assert_eq!(
        row(&cli, "tour"),
        serde_json::json!({
            "id": "tour", "status": "active", "detail": null, "origin": "shipped",
            "directory": tx_tests::shipped().join("tour"),
            "description": "Code tours, artifacts of kind `tour` opened as nvim views of their stops.",
            "tier": "extra", "requires": ["artifacts", "ui", "nvim"], "needs": ["nvim"],
            "verbs": ["tour"], "engine": null,
        })
    );
    let help = cli.ok(&["help"]);
    for verb in [
        "artifact",
        "group",
        "_artifact-menu",
        "_artifact-pick",
        "_artifact-go",
        "tour",
    ] {
        let listed = help.lines().filter(|line| lists_verb(line, verb)).count();
        assert_eq!(listed, 1, "{verb}: {help}");
    }
    let (output, trace) = traced(&cli, &["artifact", "ls"], &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        trace,
        format!("verb\tartifacts\t{}\n", program("artifacts").display()),
        "one plugin program was started: tx became it"
    );
}

fn view_option(cli: &Cli, view: &str, option: &str) -> String {
    cli.tmux_out(&["show-options", "-vt", &format!("={view}:"), option])
}

/// A config.yaml naming a stand-in editor that just stays alive.
fn fake_editor(cli: &Cli) -> String {
    let path = cli.shim_path(&[("fake-nvim", "exec sleep 60")]);
    let dir = path.split(':').next().unwrap();
    let editor = format!("{dir}/fake-nvim");
    cli.write_yaml(&format!(
        "plugins:\n  artifacts:\n    settings: {{ editor: \"{editor}\" }}\n"
    ));
    editor
}

#[test]
fn artifact_open_starts_a_bound_view() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let editor = fake_editor(&cli);
    let worker = cli.create("worker");
    cli.ok(&["tag", "worker", "feat-x"]);
    let id = create(&cli, &worker, "plan.md", "x");
    let out = ok_as(&cli, &worker, &["artifact", "open", &id]);
    let current = data_dir(&cli).join(&id).join("current.md");
    assert_eq!(
        out,
        format!(
            "Opened artifact {id} in nvim process 'plan-md' ({})\n",
            current.display()
        )
    );
    // A tx-client view: no core record, its fields in tmux options.
    assert!(!cli.ok(&["ls"]).contains("plan-md"));
    let sessions = std::fs::read_dir(cli.state().join("agents"))
        .unwrap()
        .count();
    assert_eq!(sessions, 1, "only the worker's record");
    assert_eq!(view_option(&cli, "plan-md", "@tx-view"), "1");
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-kind"), "editor");
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-bound"), id);
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-parent"), worker);
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-tags"), "feat-x");
    assert_eq!(
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            "=plan-md:",
            "#{pane_start_command}"
        ]),
        format!("{editor} {}", current.display())
    );
    assert!(cli.ok(&["process", "ls"]).contains("plan-md"));
    // A view takes its artifact's group; it has no override of its own.
    cli.ok(&["group", "worker", "effort"]);
    assert_eq!(
        cli.ok(&["group", "plan-md"]),
        "own:      —\nresolved: effort\n"
    );
    let output = cli.run(&["group", "plan-md", "other"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("'plan-md' is a process"),
        "{output:?}"
    );
    cli.fails(&["group", "nosuch"], 1);
    // A second open shows the view already open; no second view, no second open logged.
    let out = cli.ok(&["artifact", "open", &id, "--tag", "x,y"]);
    assert_eq!(
        out,
        format!("Artifact {id} is already open in nvim process 'plan-md'\n")
    );
    let views = cli.ok(&["process", "ls"]);
    assert_eq!(
        views
            .lines()
            .filter(|row| row.contains("\teditor\t"))
            .count(),
        1,
        "{views}"
    );
    let log = std::fs::read_to_string(data_dir(&cli).join(".log.jsonl")).unwrap();
    assert_eq!(log.matches("\"artifact-open\"").count(), 1, "{log}");
    // Another artifact with the same title finds the name taken in tmux: the id suffix.
    let other = create(&cli, &worker, "plan.md", "y");
    let out = cli.ok(&["artifact", "open", &other]);
    assert!(
        out.contains(&format!("nvim process 'plan-md-{}'", &other[..8])),
        "{out}"
    );
    assert_eq!(
        cli.ok(&["process", "ls"])
            .lines()
            .filter(|row| row.contains("\teditor\t"))
            .count(),
        2
    );
}

/// Cold start: with no tmux server running, `process ls` lists nothing and `artifact open`
/// starts the server (with core's conf) through the view's `new-session`.
#[test]
fn artifact_open_starts_the_server_when_none_runs() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    fake_editor(&cli);
    let id = create(&cli, "user", "plan.md", "x");
    assert!(
        !cli.tmux(&["list-sessions"]).status.success(),
        "no server yet"
    );
    assert_eq!(cli.ok(&["process", "ls"]), "");
    let out = cli.ok(&["artifact", "open", &id]);
    assert!(out.contains("nvim process 'plan-md'"), "{out}");
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-kind"), "editor");
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-bound"), id);
    assert!(cli.ok(&["process", "ls"]).contains("plan-md"));
}

// ----- tours: a kind opened by the plugin whose verb is named after it --------------------

/// A PATH whose `nvim` passes the tour's stops check (`nvim --clean -l -`) and otherwise stays
/// alive: a tour view without nvim.
fn fake_nvim_path(cli: &Cli) -> String {
    cli.shim_path(&[(
        "nvim",
        "[ \"$1\" = --clean ] && { cat >/dev/null; exit 0; }\nexec sleep 60",
    )])
}

/// `tx tour create` of a one-stop tour of a fresh repository, `path` on PATH; its id.
fn create_tour(cli: &Cli, path: &str) -> String {
    let worktree = cli.repository("toured");
    let stops = write_file(
        cli,
        "stops.lua",
        "return {\n  { file = \"README.md\", line = 1, label = \"1/1 start\", body = \"the first line\" },\n}\n",
    );
    let output = cli.run(
        &[
            "tour",
            "create",
            &stops,
            "--title",
            "QA tour",
            "--cwd",
            worktree.to_str().unwrap(),
        ],
        &[("PATH", path)],
        "",
    );
    let out = String::from_utf8_lossy(&output.stdout);
    out.strip_prefix("Created tour artifact ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("{output:?}"))
        .to_owned()
}

/// `tx artifact open <tour>`, traced: checks that it opened a `tour` view bound to the tour, and
/// returns the trace.
fn open_tour(cli: &Cli, id: &str, path: &str) -> String {
    let (output, trace) = traced(cli, &["artifact", "open", id], &[("PATH", path)]);
    let out = String::from_utf8_lossy(&output.stdout);
    let view = out
        .strip_prefix(&format!("Opened tour {id} in process '"))
        .and_then(|rest| rest.split('\'').next())
        .unwrap_or_else(|| panic!("{output:?}"));
    assert_eq!(view_option(cli, view, "@tx-view-kind"), "tour");
    assert_eq!(view_option(cli, view, "@tx-view-bound"), id);
    assert!(cli.ok(&["process", "ls"]).contains(view));
    trace
}

/// `artifact open` on a tour runs `tour open` through the proxy: `tx` becomes `tx-artifacts`,
/// which starts `tx-tour`. Without the `tour` plugin, nothing opens that kind.
#[test]
fn artifact_open_of_a_tour_runs_the_tour_program() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let path = fake_nvim_path(&cli);
    let id = create_tour(&cli, &path);
    assert!(
        cli.ok(&["artifact", "ls", "--kind", "tour"])
            .contains(&id[..8])
    );
    assert_eq!(
        open_tour(&cli, &id, &path),
        format!(
            "verb\tartifacts\t{}\nverb\ttour\t{}\n",
            program("artifacts").display(),
            program("tour").display()
        )
    );
    cli.write_yaml("plugins:\n  tour: { enabled: false }\n");
    assert_eq!(
        cli.fails(&["artifact", "open", &id], 1),
        "tx artifact: no opener for kind `tour` (expected verb `tx tour open`)\n"
    );
}

// ----- prefix+A ---------------------------------------------------------------------------

/// The operator's setup for prefix+A: a server set up by `tx update`, an agent `a`, an outer
/// terminal on `home`, whose pane nest-attaches `a`. Returns (a's id, artifact id).
fn operator(cli: &Cli) -> (String, String) {
    fake_editor(cli);
    // The menu would pop up on this first attach and take the keys.
    let yaml = std::fs::read_to_string(cli.state().join("config.yaml")).unwrap();
    cli.write_yaml(&format!("{yaml}  home: {{ enabled: false }}\n"));
    cli.ok(&["update"]);
    let path = cli.fake_claude_path();
    let cwd = cli.repository("a");
    let output = cli.run(
        &[
            "create",
            "a",
            "--cwd",
            cwd.to_str().unwrap(),
            "--engine",
            "claude",
            "--prompt",
            "start",
        ],
        &[("PATH", &path)],
        "",
    );
    assert!(output.status.success(), "{output:?}");
    let a = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-keys", "-T", "prefix", "A"])
            .contains("tmux-artifact-menu")),
        "prefix+A never bound"
    );
    let artifact = create(cli, &a, "plan.md", "the plan\n");
    let sock = cli.sock().display().to_string();
    let nest = format!("bash -c 'set -m; TMUX= tmux -S {sock} attach -t =a; exec sh'");
    assert!(
        cli.tmux(&[
            "new-session",
            "-d",
            "-s",
            "home",
            "-x",
            "120",
            "-y",
            "40",
            &nest
        ])
        .status
        .success()
    );
    cli.in_outer_pane(&format!("TMUX= tmux -S {sock} attach -t =home"));
    assert!(
        cli.wait_for(5, || client_sessions(cli) == ["a", "home"]),
        "{:?}",
        client_sessions(cli)
    );
    (a, artifact)
}

fn client_sessions(cli: &Cli) -> Vec<String> {
    let mut sessions: Vec<String> = cli
        .tmux_out(&["list-clients", "-F", "#{client_session}"])
        .lines()
        .map(str::to_owned)
        .collect();
    sessions.sort();
    sessions
}

/// The nested client showing `a` inside home's pane.
fn nested_client(cli: &Cli) -> String {
    cli.tmux_out(&["list-clients", "-t", "=a", "-F", "#{client_name}"])
}

fn outer_keys(cli: &Cli, keys: &[&str]) {
    let mut args = vec!["send-keys", "-t", "=outer:"];
    args.extend_from_slice(keys);
    let output = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["-f", "/dev/null"])
        .args(&args)
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// The key table of the terminal client (the one on `home`).
fn terminal_table(cli: &Cli) -> String {
    cli.tmux_out(&["list-clients", "-t", "=home", "-F", "#{client_key_table}"])
}

/// The picker's a starts attach-to on the pane prefix+A fired in; Enter there attaches.
fn attach_here(cli: &Cli) {
    outer_keys(cli, &["a"]);
    assert!(
        cli.wait_for(10, || terminal_table(cli) == "tx-attach-to"),
        "attach-to never started"
    );
    outer_keys(cli, &["Enter"]);
}

fn running_pick(cli: &Cli) -> bool {
    let output = Command::new("ps")
        .args(["-axo", "command"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.contains("_artifact-pick") && line.contains(cli.state().to_str().unwrap()))
}

/// Gate: prefix+A in an agent pane lists what it touched; a starts attach-to on that pane,
/// whose Enter attaches the chosen artifact's view there.
#[test]
fn prefix_a_in_an_agent_pane_attaches_the_chosen_artifact() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let (a, artifact) = operator(&cli);
    // What the server runs from now on is traced: only a program `tx` starts leaves a line.
    let trace = cli.dir.path().join("trace");
    std::fs::write(&trace, "").unwrap();
    cli.tmux(&[
        "set-environment",
        "-g",
        "TX_PLUGIN_TRACE",
        trace.to_str().unwrap(),
    ]);
    outer_keys(&cli, &["C-a", "A"]);
    assert!(
        cli.wait_for(10, || running_pick(&cli)),
        "the picker never opened"
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    attach_here(&cli);
    assert!(
        cli.wait_for(10, || client_sessions(&cli) == ["home", "plan-md"]),
        "{:?}",
        client_sessions(&cli)
    );
    // The key's helper, the popup's picker and the background go each start with `tx`.
    let started = std::fs::read_to_string(&trace).unwrap();
    let artifacts: Vec<&str> = started
        .lines()
        .filter(|line| line.contains("\tartifacts\t"))
        .collect();
    let line = format!("verb\tartifacts\t{}", program("artifacts").display());
    assert_eq!(artifacts, [line.as_str(); 3], "{started}");
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-kind"), "editor");
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-bound"), artifact);
    assert_eq!(view_option(&cli, "plan-md", "@tx-view-parent"), a);
    // The agent keeps running, detached.
    assert_ne!(tx_tests::state_of(&cli, "a"), "ended");

    // prefix+A in the view goes back to the controlling session, in the same pane.
    outer_keys(&cli, &["C-a", "A"]);
    assert!(
        cli.wait_for(10, || client_sessions(&cli) == ["a", "home"]),
        "{:?}",
        client_sessions(&cli)
    );

    // prefix+A on the same artifact again shows the view already open; no second one.
    outer_keys(&cli, &["C-a", "A"]);
    assert!(
        cli.wait_for(10, || running_pick(&cli)),
        "the picker never opened"
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    attach_here(&cli);
    assert!(
        cli.wait_for(10, || client_sessions(&cli) == ["home", "plan-md"]),
        "{:?}",
        client_sessions(&cli)
    );
    let views = cli.ok(&["process", "ls"]);
    assert_eq!(views.matches("plan-md").count(), 1, "{views}");
}

fn outer_screen(cli: &Cli) -> String {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["-f", "/dev/null", "capture-pane", "-p", "-t", "=outer:"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Gate: prefix+A in a pane shorter than the list still opens the picker: the popup is clamped
/// to the pane (tmux refuses a taller one) and the list scrolls under the hint.
#[test]
fn prefix_a_in_a_short_pane_opens_a_clamped_scrolling_picker() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let (a, _) = operator(&cli);
    for index in 0..12 {
        create(&cli, &a, &format!("note{index:02}.md"), "x\n");
    }
    // a's pane keeps 9 of home's 40 rows; the list needs 13 lines plus the popup's 6.
    cli.tmux(&["split-window", "-d", "-v", "-l", "30", "-t", "=home:", "sh"]);
    outer_keys(&cli, &["C-a", "A"]);
    assert!(
        cli.wait_for(10, || running_pick(&cli)),
        "the picker never opened"
    );
    assert!(
        cli.wait_for(5, || outer_screen(&cli).contains("note11.md")),
        "{}",
        outer_screen(&cli)
    );
    let screen = outer_screen(&cli);
    assert!(screen.contains("Esc close"), "{screen}");
    assert!(!screen.contains("note00.md"), "{screen}");
    for _ in 0..12 {
        outer_keys(&cli, &["Down"]);
    }
    assert!(
        cli.wait_for(5, || outer_screen(&cli).contains("note00.md")),
        "the list never scrolled: {}",
        outer_screen(&cli)
    );
    assert!(!outer_screen(&cli).contains("note11.md"));
    outer_keys(&cli, &["Escape"]);
    assert!(
        cli.wait_for(5, || !running_pick(&cli)),
        "the picker never closed"
    );
}

/// Gate: an attach-to pick hands the terminal's keys to the `tx-attach-to` table, starting on
/// the pane the firing client paints into; a session or view that is gone is reported, exit 1;
/// focus (f) of a view no pane shows is refused, open (Enter) is a pick too.
#[test]
fn artifact_go_attach_to_starts_on_the_firing_pane() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let (a, artifact) = operator(&cli);
    let client = nested_client(&cli);
    let hosting = cli.tmux_out(&["list-panes", "-t", "=home:", "-F", "#{pane_id}"]);
    cli.ok(&[
        "_artifact-go",
        "a",
        &client,
        "attach-to",
        "artifact",
        &artifact,
    ]);
    assert_eq!(terminal_table(&cli), "tx-attach-to");
    assert_eq!(
        cli.tmux_out(&[
            "show-options",
            "-v",
            "-t",
            "=home:",
            "@tx-attach-to-session"
        ]),
        "plan-md"
    );
    assert_eq!(
        cli.tmux_out(&["display-message", "-p", "-t", "=home:", "#{pane_id}"]),
        hosting
    );
    outer_keys(&cli, &["Escape"]);
    assert!(
        cli.wait_for(5, || terminal_table(&cli) == "root"),
        "Escape never left attach-to"
    );

    cli.ok(&["_artifact-go", "a", &client, "attach-to", "session", &a]);
    assert_eq!(
        cli.tmux_out(&[
            "show-options",
            "-v",
            "-t",
            "=home:",
            "@tx-attach-to-session"
        ]),
        "a"
    );
    outer_keys(&cli, &["Escape"]);
    let output = cli.run(
        &["_artifact-go", "a", &client, "attach-to", "view", "gone"],
        &[],
        "",
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("gone has ended"),
        "{output:?}"
    );
    let refused = cli.fails(
        &["_artifact-go", "a", &client, "focus", "artifact", &artifact],
        1,
    );
    assert!(refused.contains("not attached to any pane"), "{refused}");
    cli.ok(&["_artifact-go", "a", &client, "open", "artifact", &artifact]);
}

/// Gate: a popup pick nest-attaches the view in a popup over the outer terminal; the
/// panes stay as they are.
#[test]
fn artifact_go_popup_nest_attaches_the_view() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let (_a, artifact) = operator(&cli);
    let client = nested_client(&cli);
    let mut child = cli
        .command(
            &["_artifact-go", "a", &client, "popup", "artifact", &artifact],
            &[],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let on_view = || cli.tmux_out(&["list-clients", "-t", "=plan-md", "-F", "#{client_name}"]);
    assert!(
        cli.wait_for(10, || !on_view().is_empty()),
        "no popup client"
    );
    assert_eq!(client_sessions(&cli), ["a", "home", "plan-md"]);
    assert_eq!(
        cli.tmux_out(&["show-options", "-vt", "=plan-md:", "status"]),
        "on"
    );
    cli.tmux(&["detach-client", "-t", &on_view()]);
    let output = child.wait().unwrap();
    assert!(output.success());
    assert_eq!(client_sessions(&cli), ["a", "home"]);
    let _ = child.kill();
}
