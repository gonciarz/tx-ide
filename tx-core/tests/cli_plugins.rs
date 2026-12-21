//! Which plugins tx has and how their verbs run: the `plugins:` section of config.yaml switches
//! them; a directory with a `plugin.yaml` and a program is a plugin, and its verb replaces the
//! `tx` process.

mod common_cli;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common_cli::{lists_verb, write_plugin};

struct Cli {
    dir: tempfile::TempDir,
    /// The plugin roots every `tx` here is given, in order.
    plugin_dirs: Vec<PathBuf>,
}

impl Cli {
    /// An empty synthetic shipped root, then the sandbox's own `<config>/plugins`.
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("tx")
            .tempdir_in("/tmp")
            .unwrap();
        common_cli::stamp_update_steps(&dir.path().join("state"));
        let plugin_dirs = vec![
            dir.path().join("shipped"),
            dir.path().join("state").join("plugins"),
        ];
        Self { dir, plugin_dirs }
    }
    /// The default roots: `<data>/shipped`, then `<config>/plugins`, both under the state dir.
    fn with_the_default_roots() -> Self {
        let mut cli = Self::new();
        cli.plugin_dirs.clear();
        cli
    }
    /// The stamp `tx update` leaves in the shipped root, as the tx of `version` would.
    fn stamp(&self, version: &str) {
        let shipped = self.state().join("shipped");
        std::fs::create_dir_all(&shipped).unwrap();
        std::fs::write(
            shipped.join(".stamp"),
            format!(
                r#"{{"tx_version": "{version}", "api": 1, "bundles": "/b", "binaries": "/c", "linked": false}}"#
            ),
        )
        .unwrap();
    }
    /// What `tx <args>` wrote on standard error; the command must exit `code`.
    fn stderr(&self, args: &[&str], code: i32) -> String {
        let output = self.run(args);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(code), "tx {args:?}: {stderr}");
        stderr
    }
    /// Two roots of the test's own, outside the five directories: `first`, then `second`.
    /// No update stamp: its tests are about what a command creates, and help, misuse and a
    /// refused command create nothing.
    fn with_two_roots() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("tx")
            .tempdir_in("/tmp")
            .unwrap();
        let plugin_dirs = vec![dir.path().join("first"), dir.path().join("second")];
        Self { dir, plugin_dirs }
    }
    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }
    /// The sandbox's synthetic shipped plugin root: the first one.
    fn shipped_dir(&self) -> &Path {
        &self.plugin_dirs[0]
    }
    /// The sandbox's own plugin root: the last one.
    fn plugins_dir(&self) -> &Path {
        self.plugin_dirs.last().unwrap()
    }
    fn write_yaml(&self, text: &str) {
        std::fs::create_dir_all(self.state()).unwrap();
        std::fs::write(self.state().join("config.yaml"), text).unwrap();
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tx"));
        command
            .args(common_cli::directory_flags(&self.state()))
            .args(common_cli::plugin_flags(&self.plugin_dirs))
            .args(args)
            .env_remove("TMUX")
            .env_remove("TX_SESSION_ID")
            .env_remove("TX_APPNAME")
            .env_remove("TX_PLUGIN_TRACE");
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "tx {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
    fn fails(&self, args: &[&str], code: i32) -> String {
        let output = self.run(args);
        assert_eq!(
            output.status.code(),
            Some(code),
            "tx {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    }
    /// The row of `id` in `tx plugins --json`; panics unless there is exactly one.
    fn json_row(&self, id: &str) -> serde_json::Value {
        let rows: serde_json::Value =
            serde_json::from_str(&self.ok(&["plugins", "--json"])).unwrap();
        let mut found = rows
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["id"] == id)
            .cloned();
        let row = found
            .next()
            .unwrap_or_else(|| panic!("no row for {id}: {rows}"));
        assert!(found.next().is_none(), "two rows for {id}: {rows}");
        row
    }
}

fn rows(listing: &str) -> Vec<&str> {
    listing.lines().collect()
}

fn position(rows: &[&str], row: &str) -> usize {
    rows.iter()
        .position(|candidate| *candidate == row)
        .unwrap_or_else(|| panic!("{row:?} missing from {rows:?}"))
}

/// The manifest of a plugin `id` with one verb of the same name, run by `bin/<id>`.
fn manifest(id: &str) -> String {
    format!(
        "api: 1\nid: {id}\ndescription: Says {id}.\nverbs:\n  - name: {id}\n    \
         usage: \"{id} [WORDS]   print the words and where I run\"\n    bin: {id}\n"
    )
}

/// What the `hello` program prints, then does: `fail` exits 7, `cat` copies its input.
const HELLO: &str = r#"echo "args: $*"; echo "id: $TX_PLUGIN_ID"; echo "settings: $TX_PLUGIN_SETTINGS"
echo "data: $TX_DATA_DIR"; echo "tx: $TX_BIN"
[ "$1" = fail ] && exit 7; [ "$1" = cat ] && cat; exit 0"#;

/// The `hello` plugin, in the sandbox's own root.
fn hello(cli: &Cli) -> PathBuf {
    write_plugin(
        cli.plugins_dir(),
        "hello",
        &manifest("hello"),
        &[("hello", HELLO)],
    )
}

/// An entry for a plugin that is not there (a typo, a plugin of another install, a retired one)
/// stops nothing: it is listed last, as `missing`.
#[test]
fn an_entry_that_names_no_plugin_is_listed_as_missing_and_every_command_works() {
    let cli = Cli::new();
    for id in ["alpha", "beta"] {
        write_plugin(
            cli.shipped_dir(),
            id,
            &manifest(id),
            &[(id, &format!("echo {id}"))],
        );
    }
    for (id, kind) in [("engine-one", "one"), ("engine-two", "two")] {
        write_plugin(
            cli.shipped_dir(),
            id,
            &format!(
                "api: 1\nid: {id}\ndescription: Engine {kind}.\n\
                 engine:\n  kind: {kind}\n  bin: {id}\n"
            ),
            &[(id, "exit 0")],
        );
    }
    cli.write_yaml(
        "plugins:\n  btea: { enabled: false }\n  engine-cloud: {}\n  \
         hooks:\n    settings: { stuck_after_seconds: 600 }\n  alpha: { enabled: false }\n",
    );
    let listing = cli.ok(&["plugins"]);
    let rows = rows(&listing);
    assert_eq!(
        rows[rows.len() - 3..],
        ["btea\tmissing", "engine-cloud\tmissing", "hooks\tmissing"],
        "{rows:?}"
    );
    position(&rows, "alpha\tdisabled");
    position(&rows, "beta\tactive");
    assert_eq!(
        cli.json_row("btea"),
        serde_json::json!({
            "id": "btea", "status": "missing", "detail": null, "origin": null,
            "directory": null, "description": null, "tier": null, "requires": [], "needs": [],
            "verbs": [], "engine": null,
        })
    );
    assert_eq!(cli.ok(&["engines"]), "one\ntwo\n");
    assert!(cli.ok(&["help"]).contains("plugin verbs:"));
    cli.ok(&["ls"]);
    assert_eq!(cli.ok(&["beta"]), "beta\n");
}

#[test]
fn malformed_yaml_is_a_config_error_without_usage() {
    let cli = Cli::new();
    cli.write_yaml("plugins: [\n");
    for verb in ["engines", "plugins", "whoami", "config"] {
        let stderr = cli.fails(&[verb], 2);
        assert!(stderr.contains("config.yaml"), "{verb}: {stderr}");
        assert!(!stderr.contains("usage:"), "{verb}: {stderr}");
    }
}

/// A manifest may write its settings any way YAML allows: here as a flow mapping that goes on
/// over several lines, which cannot be cut out of the file by its lines. The defaults are the
/// settings the manifest parsed to, so `tx config`, `--minimize` and the notice of `tx update`
/// work as for any plugin, and `--defaults` prints the parsed value in place of the text.
#[test]
fn settings_written_as_a_flow_mapping_over_several_lines_are_defaults_like_any_other() {
    let cli = Cli::new();
    write_plugin(
        cli.plugins_dir(),
        "odd",
        "api: 1\nid: odd\ndescription: Odd.\nsettings: {\n  editor: nvim,   # what it runs\n  depth: 2 }\n",
        &[],
    );
    assert!(cli.ok(&["plugins"]).contains("odd\tactive"));
    cli.write_yaml("plugins:\n  odd: { settings: { editor: nvim, depth: 3 } }\n");
    let printed = cli.ok(&["config", "--defaults"]);
    assert!(printed.contains("\n  # your plugins\n  odd:\n"), "{printed}");
    let defaults: serde_json::Value = serde_norway::from_str(&printed).unwrap();
    assert_eq!(
        defaults["plugins"]["odd"],
        serde_json::json!({"enabled": true, "settings": {"editor": "nvim", "depth": 2}}),
        "{printed}"
    );
    let config = cli.ok(&["config"]);
    assert!(config.contains("\n  # your plugins\n  odd:\n"), "{config}");
    let marked = |start: &str, mark: &str| {
        config
            .lines()
            .any(|line| line.trim_start().starts_with(start) && line.ends_with(mark))
    };
    assert!(
        marked("editor: nvim", "# yours, same as the default"),
        "{config}"
    );
    assert!(marked("depth: 3", "# yours"), "{config}");
    let out = cli.ok(&["update"]);
    assert!(
        out.contains("config.yaml: 1 of its values only repeat tx's defaults"),
        "{out}"
    );
    cli.ok(&["config", "--minimize"]);
    let minimized: serde_json::Value =
        serde_norway::from_str(&std::fs::read_to_string(cli.state().join("config.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        minimized,
        serde_json::json!({"plugins": {"odd": {"settings": {"depth": 3}}}})
    );
}

#[test]
fn config_flag_overrides_the_default_file() {
    let cli = Cli::new();
    for (id, kind) in [("engine-one", "one"), ("engine-two", "two")] {
        write_plugin(
            cli.shipped_dir(),
            id,
            &format!(
                "api: 1\nid: {id}\ndescription: Engine {kind}.\n\
                 engine:\n  kind: {kind}\n  bin: {id}\n"
            ),
            &[(id, "exit 0")],
        );
    }
    cli.write_yaml("plugins:\n  engine-two: { enabled: false }\n");
    let other = cli.dir.path().join("other.yaml");
    std::fs::write(&other, "plugins:\n  engine-one: { enabled: false }\n").unwrap();
    assert_eq!(
        cli.ok(&["--config", other.to_str().unwrap(), "engines"]),
        "two\n"
    );
    // The variable stands for the flag, and the flag beats it.
    let run = |args: &[&str]| {
        let output = cli
            .command(args)
            .env("TX_CONFIG_FILE", &other)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert_eq!(run(&["engines"]), "two\n");
    let default = cli.state().join("config.yaml");
    assert_eq!(
        run(&["--config", default.to_str().unwrap(), "engines"]),
        "one\n"
    );
}

#[test]
fn unknown_verb_still_exits_2() {
    let cli = Cli::new();
    let stderr = cli.fails(&["frobnicate"], 2);
    assert!(stderr.contains("unknown verb \"frobnicate\""), "{stderr}");
}

#[test]
fn a_directory_with_a_manifest_and_a_program_is_a_plugin() {
    let cli = Cli::new();
    let directory = hello(&cli);
    cli.write_yaml("plugins:\n  hello:\n    settings: { greeting: hi }\n");
    assert_eq!(
        cli.ok(&["hello", "a", "b"]),
        format!(
            "args: a b\nid: hello\nsettings: {{\"greeting\":\"hi\"}}\ndata: {}\ntx: {}\n",
            cli.state().display(),
            env!("CARGO_BIN_EXE_tx")
        )
    );
    // The exit code and the standard input are the program's own: `tx` became it.
    cli.fails(&["hello", "fail"], 7);
    let mut child = cli
        .command(&["hello", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"piped\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("\npiped\n"),
        "{output:?}"
    );

    let help = cli.ok(&["help"]);
    assert!(
        help.contains("\n  hello [WORDS]   print the words and where I run\n"),
        "{help}"
    );
    let listing = cli.ok(&["plugins"]);
    position(&rows(&listing), "hello\tactive\t(user)");
    assert_eq!(
        cli.json_row("hello"),
        serde_json::json!({
            "id": "hello", "status": "active", "detail": null, "origin": "user",
            "directory": directory, "description": "Says hello.", "tier": "extra",
            "requires": [], "needs": [], "verbs": ["hello"], "engine": null,
        })
    );
}

#[test]
fn a_plugin_program_is_told_which_core_and_which_plugin_it_runs_for() {
    let cli = Cli::new();
    let directory = write_plugin(
        cli.plugins_dir(),
        "probe",
        &manifest("probe").replace(
            "    bin: probe\n",
            "    bin: probe\n    args: [first, second]\n",
        ),
        &[("probe", "echo \"args: $*\"; env | grep '^TX_' | sort")],
    );
    let other = cli.dir.path().join("other.yaml");
    std::fs::write(&other, "plugins:\n  probe:\n    settings: [1, 2]\n").unwrap();
    let state = cli.state();
    // What `tx` added for the program: of the variables below, in the order `tx` gives them,
    // the ones the `tx` of this sandbox does not hold itself, then the plugin's own five. That
    // `tx` holds what this test's process holds (inside a tx session, some of them) as
    // `command` hands it on: less what it takes out.
    let handed_on = cli.command(&[]);
    let held = |name: &str| match handed_on.get_envs().find(|(key, _)| *key == name) {
        Some((_, value)) => value.is_some_and(|value| !value.is_empty()),
        None => std::env::var_os(name).is_some_and(|value| !value.is_empty()),
    };
    let given: Vec<&str> = [
        "TX_BIN",
        "TX_APPNAME",
        "TX_ORIGIN_APPNAME",
        "TX_CONFIG_DIR",
        "TX_DATA_DIR",
        "TX_STATE_DIR",
        "TX_CACHE_DIR",
        "TX_RUN_DIR",
        "TX_TMUX_SOCKET",
        "TX_PLUGIN_PATH",
        "TX_PROFILE_PATH",
        "TX_SKILL_PATH",
        "TX_CONFIG_FILE",
        "TX_SESSION_ENV",
    ]
    .into_iter()
    .filter(|name| !held(name))
    .chain([
        "TX_PLUGIN_API",
        "TX_PLUGIN_ID",
        "TX_PLUGIN_DIR",
        "TX_PLUGIN_DATA_DIR",
        "TX_PLUGIN_SETTINGS",
    ])
    .collect();
    let output = cli.ok(&[
        "--config",
        other.to_str().unwrap(),
        "--env",
        "A=1",
        "--env",
        "B=x y",
        "--profile-dir",
        "/roles",
        "--skill-dir",
        "/skills/a",
        "--skill-dir",
        "/skills/b",
        "probe",
        "third",
    ]);
    let expected = [
        "args: first second third".to_owned(),
        "TX_APPNAME=tx-ide".to_owned(),
        format!("TX_BIN={}", env!("CARGO_BIN_EXE_tx")),
        format!("TX_CACHE_DIR={}", state.display()),
        format!("TX_CONFIG_DIR={}", state.display()),
        format!("TX_CONFIG_FILE={}", other.display()),
        format!("TX_DATA_DIR={}", state.display()),
        "TX_ORIGIN_APPNAME=tx-ide".to_owned(),
        "TX_PLUGIN_API=1".to_owned(),
        format!(
            "TX_PLUGIN_DATA_DIR={}",
            state.join("plugins/probe").display()
        ),
        format!("TX_PLUGIN_DIR={}", directory.display()),
        format!("TX_PLUGIN_GIVEN={}", given.join(":")),
        "TX_PLUGIN_ID=probe".to_owned(),
        format!(
            "TX_PLUGIN_PATH={}:{}",
            cli.shipped_dir().display(),
            cli.plugins_dir().display()
        ),
        "TX_PLUGIN_SETTINGS=[1,2]".to_owned(),
        "TX_PROFILE_PATH=/roles".to_owned(),
        format!("TX_RUN_DIR={}", state.display()),
        "TX_SESSION_ENV={\"A\":\"1\",\"B\":\"x y\"}".to_owned(),
        "TX_SKILL_PATH=/skills/a:/skills/b".to_owned(),
        format!("TX_STATE_DIR={}", state.display()),
        format!("TX_TMUX_SOCKET={}", state.join("tmux.sock").display()),
    ];
    let lines: Vec<&str> = output
        .lines()
        .filter(|line| {
            // What the test process itself may carry when it runs inside a tx session.
            !line.starts_with("TX_SESSION_ID=") && !line.starts_with("TX_PLUGIN_TRACE=")
        })
        .collect();
    assert_eq!(lines, expected, "{output}");
}

/// With its variables a plugin program runs `tx` again on the same core, plugins included.
#[test]
fn a_plugin_runs_tx_again_through_tx_bin_and_finds_the_same_core() {
    let cli = Cli::new();
    write_plugin(
        cli.shipped_dir(),
        "shipped-one",
        &manifest("shipped-one"),
        &[("shipped-one", "echo shipped")],
    );
    write_plugin(
        cli.plugins_dir(),
        "again",
        &manifest("again"),
        &[("again", "exec \"$TX_BIN\" plugins")],
    );
    hello(&cli);
    cli.write_yaml("plugins:\n  hello: { enabled: false }\n");
    let listing = cli.ok(&["again"]);
    let rows = rows(&listing);
    position(&rows, "again\tactive\t(user)");
    position(&rows, "hello\tdisabled\t(user)");
    position(&rows, "shipped-one\tactive");
    // The variable alone names the roots as the flags do.
    let output = Command::new(env!("CARGO_BIN_EXE_tx"))
        .args(common_cli::directory_flags(&cli.state()))
        .arg("plugins")
        .env("TX_PLUGIN_PATH", cli.plugins_dir())
        .env_remove("TMUX")
        .env_remove("TX_SESSION_ID")
        .output()
        .unwrap();
    let listing = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        listing.starts_with("again\tactive\nhello\tdisabled\n"),
        "{listing}"
    );
}

#[test]
fn a_disabled_installed_plugin_has_no_verb() {
    let cli = Cli::new();
    hello(&cli);
    cli.write_yaml("plugins:\n  hello: { enabled: false }\n");
    let stderr = cli.fails(&["hello"], 2);
    assert_eq!(
        stderr,
        "tx: verb \"hello\" belongs to plugin \"hello\", which is disabled\n"
    );
    assert!(!lists_verb(&cli.ok(&["help"]), "hello"));
    position(&rows(&cli.ok(&["plugins"])), "hello\tdisabled\t(user)");
    assert_eq!(cli.json_row("hello")["status"], "disabled");
}

#[test]
fn a_refused_plugin_is_visible_in_config_and_on_verb_lookup() {
    let cli = Cli::new();
    write_plugin(
        cli.plugins_dir(),
        "hello",
        &format!("{}settings:\n  keys:\n    ask: '/'\n", manifest("hello")),
        &[("hello", HELLO)],
    );
    cli.write_yaml("plugins:\n  hello:\n    settings:\n      keys:\n        open: y\n");
    let output = cli.command(&["config"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "an error printed is exit 1");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("hello:") && stdout.contains("# error: config.yaml: plugins.hello.settings.keys.open:"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("open: y"),
        "refused setting must not appear as active\n{stdout}"
    );
    assert!(
        stderr.contains("tx: config:") && stderr.contains("plugins.hello.settings.keys.open:"),
        "{stderr}"
    );
    let verb_stderr = cli.fails(&["hello"], 2);
    assert!(
        verb_stderr.starts_with(
            "tx: verb \"hello\" belongs to plugin \"hello\", which is in error: config.yaml: plugins.hello.settings.keys.open:"
        ),
        "{verb_stderr}"
    );
    assert!(
        !verb_stderr.contains("usage:"),
        "must not dump USAGE\n{verb_stderr}"
    );
}

/// A plugin whose `plugin.yaml` does not read is no longer left out: `tx config` and
/// `tx config --defaults` list it as in error with the reason, name its file on stderr and exit
/// 1, whether or not `config.yaml` has an entry for it; `tx update` names it and goes on.
#[test]
fn a_plugin_whose_manifest_does_not_read_is_in_error_in_config_and_named_by_update() {
    let cli = Cli::new();
    let directory = write_plugin(
        cli.plugins_dir(),
        "hello",
        &format!("{}verbz: []\n", manifest("hello")),
        &[("hello", HELLO)],
    );
    let file = directory.join("plugin.yaml");
    for yaml in ["", "plugins:\n  hello: { settings: { greeting: hi } }\n"] {
        cli.write_yaml(yaml);
        for view in [&["config"][..], &["config", "--defaults"]] {
            let output = cli.command(view).output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{view:?} {yaml:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let line = stdout
                .lines()
                .find(|line| line.starts_with("  hello:"))
                .unwrap_or_else(|| panic!("{view:?} {yaml:?}: no hello\n{stdout}"));
            assert!(
                line.contains("# error: plugin.yaml: line ")
                    && line.contains("unknown field `verbz`"),
                "{line}"
            );
            assert!(
                !stdout.contains("greeting"),
                "no settings of a plugin in error\n{stdout}"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.starts_with(&format!("tx: config: {}: line ", file.display())),
                "{stderr}"
            );
        }
    }
    let output = cli.command(&["update"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("tx: update: {}: line ", file.display()))
            && stderr.contains("unknown field `verbz`"),
        "{stderr}"
    );
    // Mended, both views are whole again.
    std::fs::write(&file, manifest("hello")).unwrap();
    cli.ok(&["config"]);
    cli.ok(&["config", "--defaults"]);
}

#[test]
fn the_index_is_kept_and_follows_the_plugin_directory() {
    let cli = Cli::new();
    let directory = hello(&cli);
    let file = directory.join("plugin.yaml");
    let index = cli.state().join("plugins-index.json");
    assert!(!index.exists());
    cli.ok(&["hello"]);
    assert!(index.is_file(), "kept after the first run");

    // An edit of the same size shows on the next run.
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("print the words", "PRINT THE WORDS")).unwrap();
    assert!(
        cli.ok(&["help"])
            .contains("\n  hello [WORDS]   PRINT THE WORDS and where I run\n")
    );

    std::fs::write(&file, text.replace("api: 1", "api: 2")).unwrap();
    position(
        &rows(&cli.ok(&["plugins"])),
        "hello\terror\tapi 2 is not supported (this tx: 1)\t(user)",
    );
    let stderr = cli.fails(&["hello"], 2);
    assert!(stderr.contains("unknown verb \"hello\""), "{stderr}");

    std::fs::write(&file, format!("{text}colour: red\n")).unwrap();
    let listing = cli.ok(&["plugins"]);
    let row = listing
        .lines()
        .find(|row| row.starts_with("hello\t"))
        .unwrap();
    assert!(
        row.starts_with("hello\terror\tline 8: unknown field `colour`"),
        "{row}"
    );
    let json = cli.json_row("hello");
    assert_eq!(json["status"], "error");
    assert_eq!(json["origin"], "user");
    assert_eq!(json["description"], serde_json::Value::Null);
    assert!(
        json["detail"].as_str().unwrap().contains("colour"),
        "{json}"
    );

    std::fs::write(&file, &text).unwrap();
    cli.ok(&["hello"]);
    std::fs::remove_dir_all(&directory).unwrap();
    let stderr = cli.fails(&["hello"], 2);
    assert!(stderr.contains("unknown verb \"hello\""), "{stderr}");
    assert!(!cli.ok(&["plugins"]).contains("hello"));
}

/// A plugin written into a directory that existed before its manifest did.
#[test]
fn a_manifest_added_to_a_directory_already_there_is_found() {
    let cli = Cli::new();
    let directory = cli.plugins_dir().join("hello");
    std::fs::create_dir_all(directory.join("bin")).unwrap();
    cli.fails(&["hello"], 2);
    cli.ok(&["plugins"]);
    hello(&cli);
    assert!(cli.ok(&["hello"]).starts_with("args: \n"));
}

#[test]
fn a_plugin_takes_neither_a_built_in_verb_nor_another_plugins() {
    let cli = Cli::new();
    hello(&cli);
    let second = format!(
        "{}  - name: create\n    usage: \"create\"\n    bin: hello2\n",
        manifest("hello2").replace("  - name: hello2\n", "  - name: hello\n")
    );
    write_plugin(
        cli.plugins_dir(),
        "hello2",
        &second,
        &[("hello2", "echo the second plugin ran")],
    );
    assert!(cli.ok(&["hello", "x"]).starts_with("args: x\nid: hello\n"));
    // `create` is still the built-in: it asks for its own arguments.
    let stderr = cli.fails(&["create"], 2);
    assert!(stderr.contains("create needs a session name"), "{stderr}");
    let row = cli.json_row("hello2");
    assert_eq!(row["status"], "active", "it only lost the two verbs");
    assert_eq!(
        row["detail"],
        "verb \"hello\" is already \"hello\"'s; verb \"create\" is a built-in"
    );
    assert_eq!(row["verbs"], serde_json::json!(["hello", "create"]));
    position(
        &rows(&cli.ok(&["plugins"])),
        "hello2\tactive\tverb \"hello\" is already \"hello\"'s; verb \"create\" is a built-in\t(user)",
    );
    assert_eq!(cli.json_row("hello")["detail"], serde_json::Value::Null);
}

#[test]
fn the_same_id_in_a_later_root_is_in_error_and_the_first_one_runs() {
    let cli = Cli::with_two_roots();
    let first = write_plugin(
        &cli.plugin_dirs[0],
        "hello",
        &manifest("hello"),
        &[("hello", "echo the first root")],
    );
    let second = write_plugin(
        &cli.plugin_dirs[1],
        "hello",
        &manifest("hello"),
        &[("hello", "echo the second root")],
    );
    assert_eq!(cli.ok(&["hello"]), "the first root\n");
    let listing = cli.ok(&["plugins"]);
    assert!(
        listing.starts_with(&format!(
            "hello\tactive\nhello\terror\talso installed in {}\t(user)\n",
            first.display()
        )),
        "{listing}"
    );
    assert_eq!(cli.ok(&["help"]).matches("\n  hello [WORDS]").count(), 1);
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let hellos: Vec<&serde_json::Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == "hello")
        .collect();
    assert_eq!(hellos.len(), 2);
    assert_eq!(hellos[0]["origin"], "shipped", "the first root's");
    assert_eq!(hellos[0]["status"], "active");
    assert_eq!(hellos[1]["origin"], "user");
    assert_eq!(hellos[1]["status"], "error");
    assert_eq!(hellos[1]["directory"], second.to_str().unwrap());
    // Plugin order is root order, then id: the later root's `alpha` comes after `hello`.
    write_plugin(&cli.plugin_dirs[1], "alpha", &manifest("alpha"), &[]);
    assert!(
        cli.ok(&["plugins"])
            .starts_with("hello\tactive\nalpha\tactive\t(user)\nhello\terror\t")
    );
}

/// A plugin's own key table is spliced into the server's tmux.conf, so one tx could not write
/// there (a quote, a space, something that is no key table at all) puts that plugin in error,
/// naming the manifest's key; every other plugin and command runs.
#[test]
fn a_plugin_whose_own_key_table_cannot_be_bound_is_in_error_naming_the_key() {
    for (keys, reason) in [
        (
            "{ open: \"it's\" }",
            "the manifest's settings.keys.open: \"it's\" is not a tmux key",
        ),
        (
            "{ open: two words }",
            "the manifest's settings.keys.open: \"two words\" is not a tmux key",
        ),
        (
            "{ open picker: t }",
            "the manifest's settings.keys: the action name \"open picker\" must match [a-z_]+",
        ),
        (
            "{ api: { token: sk-secret } }",
            "the manifest's settings.keys.api: {\"token\":\"sk-secret\"} is not a tmux key",
        ),
    ] {
        let cli = Cli::new();
        write_plugin(
            cli.plugins_dir(),
            "hello",
            &format!("{}settings:\n  keys: {keys}\n", manifest("hello")),
            &[("hello", HELLO)],
        );
        let listing = cli.ok(&["plugins"]);
        let row = listing
            .lines()
            .find(|line| line.starts_with("hello\t"))
            .unwrap();
        assert!(
            row.starts_with(&format!("hello\terror\t{reason}")),
            "{keys}: {row}"
        );
        assert_eq!(
            listing
                .lines()
                .filter(|line| line.contains("\terror"))
                .count(),
            1,
            "{listing}"
        );
        cli.fails(&["hello"], 2);
        cli.ok(&["ls"]);
    }
    // A table tx can bind loads, a modifier family included.
    let cli = Cli::new();
    write_plugin(
        cli.plugins_dir(),
        "hello",
        &format!(
            "{}settings:\n  keys: {{ open: N, pane: C-M-, off: null }}\n",
            manifest("hello")
        ),
        &[("hello", HELLO)],
    );
    position(&rows(&cli.ok(&["plugins"])), "hello\tactive\t(user)");
}

#[test]
fn a_program_that_cannot_run_is_named_and_exits_1() {
    let cli = Cli::new();
    let directory = write_plugin(cli.plugins_dir(), "hello", &manifest("hello"), &[]);
    assert_eq!(
        cli.fails(&["hello", "x"], 1),
        format!(
            "tx: hello: cannot run {}: No such file or directory (os error 2)\n",
            directory.join("bin/hello").display()
        )
    );
}

#[test]
fn a_traced_run_appends_one_line_per_plugin_program_started() {
    let cli = Cli::new();
    let directory = hello(&cli);
    let trace = cli.dir.path().join("trace");
    let traced = |args: &[&str]| {
        let output = cli
            .command(args)
            .env("TX_PLUGIN_TRACE", &trace)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    traced(&["hello", "a"]);
    let line = format!("verb\thello\t{}\n", directory.join("bin/hello").display());
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), line);
    // A built-in starts no plugin program.
    traced(&["plugins"]);
    traced(&["hello"]);
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), line.repeat(2));
}

/// A core that refuses to open has created nothing, the index included.
#[test]
fn a_command_the_core_refuses_keeps_no_index() {
    let cli = Cli::with_two_roots();
    write_plugin(
        &cli.plugin_dirs[1],
        "hello",
        &manifest("hello"),
        &[("hello", "echo hello")],
    );
    // A later flag wins: the socket of this run directory cannot fit a socket address.
    let run = cli.dir.path().join("r".repeat(120));
    let stderr = cli.fails(&["--run-dir", run.to_str().unwrap(), "engines"], 1);
    assert!(stderr.contains("tmux socket path is"), "{stderr}");
    assert!(!cli.state().exists(), "the refused command left files");
    cli.ok(&["engines"]);
    assert!(cli.state().join("plugins-index.json").is_file());
}

/// Looking a verb up never opens the core: help and misuse create nothing, and a plugin verb
/// leaves only the index behind.
#[test]
fn help_and_an_unknown_verb_create_nothing_and_a_plugin_verb_only_the_index() {
    let cli = Cli::with_two_roots();
    write_plugin(
        &cli.plugin_dirs[1],
        "hello",
        &manifest("hello"),
        &[("hello", "echo hello")],
    );
    assert!(lists_verb(&cli.ok(&["help"]), "hello"));
    cli.fails(&["frobnicate"], 2);
    cli.fails(&["--plugin-dir"], 2);
    assert!(
        !cli.state().exists(),
        "help or misuse created the directories"
    );
    assert_eq!(cli.ok(&["hello"]), "hello\n");
    let created: Vec<String> = std::fs::read_dir(cli.state())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(created, ["plugins-index.json"]);
}

/// Shipped plugins link the same core as `tx`, so they must come from the same build: a stamp
/// of another version is named once on every verb but `update` and the internal ones, and the
/// command carries on.
#[test]
fn shipped_plugins_of_another_tx_are_named_once_and_the_command_carries_on() {
    const UPGRADE: &str = "tx: shipped plugins are from tx 0.0.1: run install --upgrade\n";
    let cli = Cli::with_the_default_roots();
    cli.stamp("0.0.1");
    write_plugin(
        &cli.state().join("plugins"),
        "hello",
        "api: 1\nid: hello\ndescription: Says hello.\nverbs:\n  - name: hello\n    usage: \"hello\"\n    bin: hello\n  - name: _hello\n    usage: \"_hello\"\n    bin: hello\n",
        &[("hello", "echo hi")],
    );
    for args in [
        &["ls"][..],
        &["help"],
        &["plugins"],
        &["harness", "ls", "skills"],
        &["hello"],
    ] {
        assert_eq!(cli.stderr(args, 0), UPGRADE, "tx {args:?}");
    }
    assert_eq!(cli.ok(&["hello"]), "hi\n", "the verb still runs");
    assert_eq!(
        cli.stderr(&["_hello"], 0),
        "",
        "an internal verb says nothing"
    );
    assert!(!cli.stderr(&["update"], 0).contains("shipped plugins"));
    // `tx harness check` reports it as a problem of its own as well.
    assert_eq!(cli.stderr(&["harness", "check", "--plugins"], 1), UPGRADE);

    cli.stamp(env!("CARGO_PKG_VERSION"));
    assert_eq!(cli.stderr(&["ls"], 0), "");
}

/// No stamp at all: nothing was laid out. A fresh install is not told, one that has data is;
/// a stamp that does not read is named the same way.
#[test]
fn an_install_with_data_and_no_shipped_plugins_is_told_to_install() {
    let cli = Cli::with_the_default_roots();
    assert_eq!(cli.stderr(&["ls"], 0), "", "nothing is installed yet");
    assert_eq!(
        cli.stderr(&["ls"], 0),
        "tx: no shipped plugins are installed: run install\n",
        "the first run left data"
    );
    // With the roots replaced the shipped plugins are not what runs: nothing to say.
    let mut replaced = Cli::new();
    replaced.plugin_dirs = vec![cli.dir.path().join("elsewhere")];
    replaced.ok(&["ls"]);
    assert_eq!(replaced.stderr(&["ls"], 0), "");

    let stamp = cli.state().join("shipped/.stamp");
    std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    std::fs::write(&stamp, "not json").unwrap();
    let stderr = cli.stderr(&["ls"], 0);
    assert!(
        stderr.starts_with(&format!("tx: {}: ", stamp.display())) && stderr.lines().count() == 1,
        "{stderr}"
    );
}

/// `tx ls --all --json` merges local agents with cached agents from enabled remote hosts, and
/// `tx send [--via NAME] <host>:<agent> -- TEXT` delegates through the active `remote` verb.
#[test]
fn ls_all_includes_cached_remotes_and_send_routes_qualified_targets_through_remote_verb() {
    let cli = Cli::new();
    write_plugin(
        cli.shipped_dir(),
        "remote",
        "api: 1\nid: remote\ndescription: Stub remote.\nverbs:\n  - name: remote\n    usage: \"remote\"\n    bin: remote-stub\n",
        &[(
            "remote-stub",
            "for arg in \"$@\"; do printf '%s\\n' \"$arg\"; done",
        )],
    );
    std::fs::write(
        cli.state().join("config.yaml"),
        "remotes:\n  vps:\n    ssh: vps.example\n    enabled: true\n  off:\n    ssh: off.example\n    enabled: false\n",
    )
    .unwrap();
    let remotes_cache = cli.state().join("remotes");
    std::fs::create_dir_all(&remotes_cache).unwrap();
    let host_cache = |host: &str, name: &str, state: &str| {
        serde_json::json!({
            "host": host,
            "ssh": format!("{host}.example"),
            "fetched_at": 1000.0,
            "agents": [
                {
                    "host": host,
                    "target": format!("{host}:{name}"),
                    "remote_tag": format!("remote:{host}"),
                    "agent": {
                        "version": 2,
                        "id": "11111111-1111-1111-1111-111111111111",
                        "name": name,
                        "engine": "claude",
                        "working_directory": "/srv/repo",
                        "roles": [],
                        "state": state,
                        "created_at": 100.0,
                        "last_modified_at": 100.0,
                        "tags": ["backend"],
                    }
                },
                {
                    "host": host,
                    "target": format!("{host}:ended-one"),
                    "remote_tag": format!("remote:{host}"),
                    "agent": {
                        "version": 2,
                        "id": "22222222-2222-2222-2222-222222222222",
                        "name": "ended-one",
                        "engine": "claude",
                        "working_directory": "/srv/repo",
                        "roles": [],
                        "state": "ended",
                        "created_at": 100.0,
                        "last_modified_at": 100.0,
                        "tags": [],
                    }
                }
            ]
        })
    };
    std::fs::write(
        remotes_cache.join("vps.json"),
        serde_json::to_vec(&host_cache("vps", "worker", "idle")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        remotes_cache.join("off.json"),
        serde_json::to_vec(&host_cache("off", "ignored", "idle")).unwrap(),
    )
    .unwrap();

    // Plain `tx ls --json` remains local-only.
    let local_only: serde_json::Value = serde_json::from_str(&cli.ok(&["ls", "--json"])).unwrap();
    assert_eq!(local_only, serde_json::json!([]));

    // `tx ls --all --json` includes enabled remote host's live agents (not ended, not disabled host).
    let all: serde_json::Value =
        serde_json::from_str(&cli.ok(&["ls", "--all", "--json"])).unwrap();
    assert_eq!(
        all,
        serde_json::json!([{
            "id": "remote:vps:worker",
            "name": "vps:worker",
            "target": "vps:worker",
            "host": "vps",
            "remote": true,
            "state": "idle",
            "idle_reason": null,
            "working_directory": "/srv/repo",
            "tags": ["remote:vps", "backend"],
        }])
    );

    // `--tag` filters remote entries uniformly.
    let by_tag: serde_json::Value =
        serde_json::from_str(&cli.ok(&["ls", "--all", "--tag", "remote:vps", "--json"])).unwrap();
    assert_eq!(by_tag.as_array().unwrap().len(), 1);
    let wrong_tag: serde_json::Value =
        serde_json::from_str(&cli.ok(&["ls", "--all", "--tag", "nope", "--json"])).unwrap();
    assert_eq!(wrong_tag, serde_json::json!([]));

    // `tx send [--via NAME] <host>:<agent> -- TEXT` routes directly to the `remote` plugin verb.
    let routed = cli.ok(&["send", "--via", "vps--plan", "vps:worker", "--", "hello world"]);
    let args: Vec<&str> = routed.lines().collect();
    assert_eq!(
        args,
        vec!["send", "--via", "vps--plan", "vps:worker", "--", "hello world"]
    );

    // `tx send --from-agent NAME <host>:<agent> -- TEXT` preserves peer agent identity.
    let routed_peer = cli.ok(&[
        "send",
        "--from-agent",
        "local-a",
        "vps:worker",
        "--",
        "peer hello",
    ]);
    let peer_args: Vec<&str> = routed_peer.lines().collect();
    assert_eq!(
        peer_args,
        vec![
            "send",
            "--from-agent",
            "local-a",
            "vps:worker",
            "--",
            "peer hello"
        ]
    );
}
