//! `tx harness check` for plugins: every problem and warning of the contract, one plugin of the test's
//! own per case, each seen through `tx harness check --plugins`.

mod common_cli;

use std::path::PathBuf;

use common_cli::Cli;

struct Outcome {
    code: i32,
    out: String,
    err: String,
}

impl Outcome {
    fn lines(&self) -> Vec<&str> {
        self.out.lines().collect()
    }
}

/// `tx <args>` in `cli`.
fn check(cli: &Cli, args: &[&str]) -> Outcome {
    let output = cli.run(args, &[], "");
    Outcome {
        code: output.status.code().unwrap(),
        out: String::from_utf8(output.stdout).unwrap(),
        err: String::from_utf8(output.stderr).unwrap(),
    }
}

/// A sandbox whose shipped stamp is this tx's, with `engine-fake` active and configured as the
/// default engine: nothing in it is wrong.
fn clean() -> Cli {
    let cli = Cli::with_fake_engine();
    write_stamp(&cli, env!("CARGO_PKG_VERSION"));
    cli.write_yaml("agent:\n  engine: fake\n");
    cli
}

/// Writes `config.yaml` with `agent.engine: fake` plus `more`.
fn write_config(cli: &Cli, more: &str) {
    cli.write_yaml(&format!("agent:\n  engine: fake\n{more}"));
}

fn write_stamp(cli: &Cli, version: &str) {
    let shipped = cli.state().join("shipped");
    std::fs::create_dir_all(&shipped).unwrap();
    std::fs::write(
        shipped.join(".stamp"),
        format!(
            r#"{{"tx_version": "{version}", "api": 1, "bundles": "/b", "binaries": "/c", "linked": false}}"#
        ),
    )
    .unwrap();
}

/// A plugin `t` of the test's own whose manifest is the three required lines and `more`, and
/// whose `bin/` holds `programs`.
fn plugin_t(cli: &Cli, more: &str, programs: &[(&str, &str)]) -> PathBuf {
    let manifest = format!("api: 1\nid: t\ndescription: test\n{more}");
    cli.plugin("t", &manifest, programs).join("plugin.yaml")
}

/// How many installed plugins load: the entries of `tx plugins --json` that are not in error or
/// missing.
fn loading(cli: &Cli) -> usize {
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .filter(|row| !matches!(row["status"].as_str().unwrap(), "error" | "missing"))
        .count()
}

#[test]
fn a_clean_sandbox_ends_with_the_plugin_count() {
    let cli = clean();
    let plugins = loading(&cli);
    let all = check(&cli, &["harness", "check"]);
    assert_eq!(all.code, 0, "{}", all.out);
    let last = all.lines().pop().unwrap().to_owned();
    assert!(
        last.starts_with("ok: ") && last.ends_with(&format!(", {plugins} plugins")),
        "{last}"
    );
    assert!(last.contains(" agents, ") && last.contains(" MCP servers, "));
    let only = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(
        (only.code, only.out),
        (0, format!("ok: {plugins} plugins\n"))
    );
}

#[test]
fn an_unknown_key_is_the_parsers_own_message_with_its_line() {
    let cli = clean();
    let path = plugin_t(&cli, "colour: red\n", &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    let line = outcome.lines()[0];
    assert!(
        line.starts_with(&format!("{}:4: ", path.display())) && line.contains("colour"),
        "{line}"
    );
    assert!(!outcome.out.contains("ok:"));
}

#[test]
fn a_bad_tier_and_an_unsupported_api_are_reported() {
    let cli = clean();
    let path = plugin_t(&cli, "tier: huge\n", &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert!(
        outcome.out.starts_with(&format!("{}:4: ", path.display())) && outcome.out.contains("huge"),
        "{}",
        outcome.out
    );
    let path = plugin_t(&cli, "", &[]);
    std::fs::write(&path, "api: 2\nid: t\ndescription: test\nfuture: yes\n").unwrap();
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!("{}: api 2 is not supported (this tx: 1)\n", path.display())
    );
}

#[test]
fn a_directory_that_is_not_the_manifests_id_is_reported() {
    let cli = clean();
    let manifest = "api: 1\nid: y\ndescription: test\n";
    let path = cli.plugin("x", manifest, &[]).join("plugin.yaml");
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: id \"y\" is not the name of its directory, \"x\"\n",
            path.display()
        )
    );
}

#[test]
fn a_second_copy_of_an_id_names_the_first() {
    let mut cli = clean();
    let first = cli.dir.path().join("first");
    common_cli::write_plugin(
        &first,
        "alpha",
        "api: 1\nid: alpha\ndescription: First alpha.\n",
        &[],
    );
    cli.plugin_dirs = vec![first.clone(), cli.plugins_dir()];
    let copy = cli.plugins_dir().join("alpha");
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::copy(first.join("alpha/plugin.yaml"), copy.join("plugin.yaml")).unwrap();
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: plugin \"alpha\" is also installed in {}\n",
            copy.display(),
            first.join("alpha").display()
        )
    );
}

#[test]
fn a_verb_that_is_a_built_in_or_another_plugins_is_the_cores_own_wording() {
    let cli = clean();
    cli.plugin(
        "alpha",
        "api: 1\nid: alpha\ndescription: Alpha.\nverbs:\n  - {name: alpha, usage: \"alpha\", bin: prog}\n",
        &[("prog", "exit 0")],
    );
    let verbs = "verbs:\n  - {name: create, usage: \"create\", bin: prog}\n  \
                 - {name: version, usage: \"version\", bin: prog}\n  \
                 - {name: alpha, usage: \"alpha\", bin: prog}\n";
    let path = plugin_t(&cli, verbs, &[("prog", "exit 0")]);
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{0}: verb \"create\" is a built-in\n{0}: verb \"version\" is a built-in\n\
             {0}: verb \"alpha\" is already \"alpha\"'s\n",
            path.display()
        )
    );
}

#[test]
fn an_engine_kind_or_ext_key_another_plugin_has_goes_to_the_later_plugin() {
    let cli = clean();
    let programs = [("prog", "exit 0")];
    cli.plugin(
        "s",
        "api: 1\nid: s\ndescription: test\nengine: {kind: zz, ext_key: zz, bin: prog}\n",
        &programs,
    );
    let path = plugin_t(
        &cli,
        "engine: {kind: zz, ext_key: other, bin: prog}\n",
        &programs,
    );
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: engine kind \"zz\" is already \"s\"'s\n",
            path.display()
        )
    );
    plugin_t(
        &cli,
        "engine: {kind: yy, ext_key: zz, bin: prog}\n",
        &programs,
    );
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!("{}: ext key \"zz\" is already \"s\"'s\n", path.display())
    );
}

#[test]
fn a_program_that_is_missing_or_not_executable_is_reported() {
    let cli = clean();
    let verb = "verbs:\n  - {name: tt, usage: \"tt\", bin: prog}\n";
    let path = plugin_t(&cli, verb, &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!("{}: bin/prog is missing\n", path.display())
    );
    let program = path.parent().unwrap().join("bin");
    std::fs::create_dir_all(&program).unwrap();
    std::fs::write(program.join("prog"), "#!/bin/sh\n").unwrap();
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!("{}: bin/prog is not executable\n", path.display())
    );
}

#[test]
fn a_resource_that_is_missing_is_reported() {
    let cli = clean();
    let path = plugin_t(&cli, "resources: [keys/t.tmux]\n", &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!("{}: resource keys/t.tmux is missing\n", path.display())
    );
}

#[test]
fn a_required_plugin_that_is_absent_disabled_or_broken_is_reported() {
    let cli = clean();
    let path = plugin_t(&cli, "requires: [nope]\n", &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: requires \"nope\", which is not installed\n",
            path.display()
        )
    );
    cli.plugin("alpha", "api: 1\nid: alpha\ndescription: Alpha.\n", &[]);
    plugin_t(&cli, "requires: [alpha]\n", &[]);
    write_config(&cli, "plugins:\n  alpha: { enabled: false }\n");
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: requires \"alpha\", which is disabled\n",
            path.display()
        )
    );
    write_config(&cli, "");
    let broken = cli
        .plugin(
            "broken",
            "api: 1\nid: broken\ndescription: test\ncolour: red\n",
            &[],
        )
        .join("plugin.yaml");
    plugin_t(&cli, "requires: [broken]\n", &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins", "t"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: requires \"broken\", which does not load\n",
            path.display()
        )
    );
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert!(outcome.out.starts_with(&format!("{}:", broken.display())));
}

#[test]
fn an_engine_that_nothing_provides_is_reported_with_the_active_ones() {
    let cli = clean();
    cli.write_yaml("agent:\n  engine: kodex\n");
    let outcome = check(&cli, &["harness", "check"]);
    assert_eq!(outcome.code, 1);
    let config = cli.state().join("config.yaml");
    assert!(
        outcome.out.contains(&format!(
            "{}: agent.engine \"kodex\" is not an active engine (active: fake)\n",
            config.display()
        )),
        "{}",
        outcome.out
    );
    assert!(!outcome.out.contains("ok:"));
}

#[test]
fn a_stamp_of_another_version_or_none_is_reported() {
    let cli = clean();
    write_stamp(&cli, "0.0.1");
    let shipped = cli.state().join("shipped");
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: plugins are from tx 0.0.1, this is tx {}: run install --upgrade\n",
            shipped.display(),
            env!("CARGO_PKG_VERSION")
        )
    );
    std::fs::remove_dir_all(&shipped).unwrap();
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.out,
        format!(
            "{}: no shipped plugins are installed: run install\n",
            shipped.display()
        )
    );
}

#[test]
fn a_program_not_on_the_path_is_a_warning_and_the_run_is_clean() {
    let cli = clean();
    let path = plugin_t(&cli, "needs: [no-such-program-anywhere]\n", &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 0);
    let plugins = loading(&cli);
    assert_eq!(
        outcome.out,
        format!(
            "{}: warning: needs no-such-program-anywhere, which is not on PATH\nok: {plugins} plugins\n",
            path.display()
        )
    );
}

#[test]
fn an_entry_that_names_no_plugin_is_a_warning_and_a_retired_one_says_why() {
    let cli = clean();
    cli.plugin("alpha", "api: 1\nid: alpha\ndescription: Alpha.\n", &[]);
    cli.plugin("picker", "api: 1\nid: picker\ndescription: Picker.\n", &[]);
    // `alpha` is installed: its entry names a plugin; `ide` is retired.
    write_config(
        &cli,
        "plugins:\n  pikcer: {}\n  hooks: {}\n  ide: {}\n  alpha: { enabled: true }\n",
    );
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 0, "{}", outcome.out);
    let config = cli.state().join("config.yaml");
    let warnings: Vec<&str> = outcome
        .lines()
        .into_iter()
        .filter(|l| l.contains("warning"))
        .collect();
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert_eq!(
        warnings[0],
        format!(
            "{}: warning: plugins.hooks: no such plugin (retired: agent state moved into core and the engine adapters)",
            config.display()
        )
    );
    assert_eq!(
        warnings[1],
        format!(
            "{}: warning: plugins.ide: no such plugin (retired: renamed ui; an old ide entry no longer configures anything)",
            config.display()
        )
    );
    assert_eq!(
        warnings[2],
        format!(
            "{}: warning: plugins.pikcer: no such plugin (did you mean \"picker\"?)",
            config.display()
        )
    );
}

/// A bare `#` is YAML's comment: the key reads as null and the action is unbound without a word.
/// The warning names the setting and what to quote. A key that is null in so many words is not
/// one.
#[test]
fn a_key_that_a_bare_comment_character_emptied_is_a_warning() {
    let cli = clean();
    plugin_t(&cli, "settings: { keys: { open: t, close: c } }\n", &[]);
    write_config(
        &cli,
        "plugins:\n  t:\n    settings:\n      keys:\n        open: #\n        close: null\n",
    );
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 0, "{}", outcome.out);
    let warnings: Vec<&str> = outcome
        .lines()
        .into_iter()
        .filter(|l| l.contains("warning"))
        .collect();
    assert_eq!(
        warnings,
        [format!(
            "{}: warning: plugins.t.settings.keys.open: the value is empty: quote \"#\"",
            cli.state().join("config.yaml").display()
        )]
    );
}

/// A setting the plugin's own settings do not name is marked as the user's and may do nothing:
/// a warning, with the name it is close to or the names there are. A plugin whose manifest has
/// no mapping of settings takes any.
#[test]
fn a_setting_the_plugins_defaults_do_not_name_is_a_warning() {
    let cli = clean();
    plugin_t(&cli, "settings: { greeting: hello, shout: false }\n", &[]);
    cli.plugin("free", "api: 1\nid: free\ndescription: test\n", &[]);
    write_config(
        &cli,
        "plugins:\n  t: { settings: { greting: hi, volume: 3, shout: true } }\n  free: { settings: { anything: 1 } }\n",
    );
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 0, "{}", outcome.out);
    let config = cli.state().join("config.yaml");
    let warnings: Vec<&str> = outcome
        .lines()
        .into_iter()
        .filter(|l| l.contains("warning"))
        .collect();
    assert_eq!(
        warnings,
        [
            format!(
                "{}: warning: plugins.t.settings.greting: the plugin's defaults have no such setting (did you mean \"greeting\"?)",
                config.display()
            ),
            format!(
                "{}: warning: plugins.t.settings.volume: the plugin's defaults have no such setting (it has: greeting, shout)",
                config.display()
            ),
        ]
    );
}

#[test]
fn a_resource_that_replaces_the_cores_is_a_warning() {
    let cli = clean();
    let path = plugin_t(&cli, "resources: [harness/roles/COMMON.md]\n", &[]);
    std::fs::create_dir_all(path.parent().unwrap().join("harness/roles")).unwrap();
    std::fs::write(
        path.parent().unwrap().join("harness/roles/COMMON.md"),
        "mine\n",
    )
    .unwrap();
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert_eq!(outcome.code, 0);
    assert_eq!(
        outcome.lines()[0],
        format!(
            "{}: warning: harness/roles/COMMON.md replaces \"tx-core\"'s",
            path.display()
        )
    );
    // A later plugin replaces the earlier plugin's, not the core's.
    let other = cli.plugin(
        "u",
        "api: 1\nid: u\ndescription: test\nresources: [harness/roles/COMMON.md]\n",
        &[],
    );
    std::fs::create_dir_all(other.join("harness/roles")).unwrap();
    std::fs::write(other.join("harness/roles/COMMON.md"), "later\n").unwrap();
    let outcome = check(&cli, &["harness", "check", "--plugins"]);
    assert!(
        outcome
            .out
            .contains("harness/roles/COMMON.md replaces \"t\"'s"),
        "{}",
        outcome.out
    );
}

#[test]
fn named_plugins_are_the_only_ones_checked_and_an_unknown_id_fails() {
    let cli = clean();
    cli.plugin("alpha", "api: 1\nid: alpha\ndescription: Alpha.\n", &[]);
    plugin_t(&cli, "colour: red\n", &[]);
    let outcome = check(&cli, &["harness", "check", "--plugins", "alpha"]);
    assert_eq!(
        (outcome.code, outcome.out),
        (0, "ok: 1 plugins\n".to_owned())
    );
    let outcome = check(&cli, &["harness", "check", "--plugins", "nope"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(outcome.out, "");
    assert_eq!(outcome.err, "tx harness check: no plugin \"nope\"\n");
}

#[test]
fn definitions_alone_say_nothing_about_plugins() {
    let cli = clean();
    plugin_t(&cli, "colour: red\n", &[]);
    for args in [
        &["harness", "check", "developer"][..],
        &["harness", "check", "--engine", "fake"][..],
    ] {
        let outcome = check(&cli, args);
        assert!(
            !outcome.out.contains("plugin.yaml"),
            "{args:?}: {}",
            outcome.out
        );
        let last = outcome.lines().pop().unwrap().to_owned();
        assert!(
            last.starts_with("ok: ") && last.ends_with(" MCP servers"),
            "{last}"
        );
    }
}

#[test]
fn plugins_and_an_engine_do_not_go_together() {
    let cli = clean();
    for args in [
        &["harness", "check", "--plugins", "--engine", "fake"][..],
        &["harness", "check", "--engine", "fake", "--plugins"][..],
    ] {
        let outcome = check(&cli, args);
        assert_eq!(outcome.code, 2, "{args:?}");
        assert!(
            outcome
                .err
                .starts_with("tx: --plugins takes no --engine\nusage: tx")
        );
    }
}

#[test]
fn a_check_writes_nothing() {
    let cli = clean();
    // The sandbox keeps all five directories in one, so the index would land in it.
    check(&cli, &["harness", "check"]);
    check(&cli, &["harness", "check", "--plugins"]);
    assert!(!cli.state().join("plugins-index.json").exists());
}
