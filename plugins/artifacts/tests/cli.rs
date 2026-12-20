//! The artifacts plugin through the binary: `tx artifact …`, `tx group`, and error paths.

use std::path::PathBuf;
use std::process::{Child, Stdio};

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

fn record(cli: &Cli, id: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(data_dir(cli).join(format!("{id}.json"))).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn revs(cli: &Cli, id: &str) -> Vec<u64> {
    record(cli, id)["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|touch| touch["rev"].as_u64().unwrap())
        .collect()
}

#[test]
fn help_lists_the_verbs() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let help = cli.ok(&["help"]);
    for verb in [
        "artifact",
        "group",
        "_artifact-menu",
        "_artifact-pick",
        "_artifact-go",
    ] {
        assert!(lists_verb(&help, verb), "{verb}: {help}");
    }
    let usage = cli.ok(&["artifact", "help"]);
    assert!(
        usage.starts_with("usage: tx artifact <subcommand>"),
        "{usage}"
    );
}

#[test]
fn disabled_plugin_hides_the_verbs() {
    let cli = Cli::with_plugins(&["artifacts"]);
    cli.write_yaml("plugins:\n  artifacts: { enabled: false }\n");
    let stderr = cli.fails(&["artifact", "ls"], 2);
    assert_eq!(
        stderr,
        "tx: verb \"artifact\" belongs to plugin \"artifacts\", which is disabled\n"
    );
}

#[test]
fn create_modify_show_diff_and_ls() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let actor = "11111111-1111-4111-8111-111111111111";
    let id = create(&cli, actor, "plan.md", "a\nb\n");
    let dir = data_dir(&cli);
    assert_eq!(
        std::fs::read(dir.join(&id).join("current.md")).unwrap(),
        b"a\nb\n"
    );
    assert_eq!(
        std::fs::read(dir.join(&id).join("revs/0.md")).unwrap(),
        b"a\nb\n"
    );
    assert_eq!(record(&cli, &id)["history"][0]["session_id"], actor);

    let same = write_file(&cli, "same.md", "a\nb\n");
    let out = ok_as(&cli, actor, &["artifact", "modify", &id[..8], &same]);
    assert!(
        out.starts_with("No change: the supplied file is identical to rev 0"),
        "{out}"
    );

    let next = write_file(&cli, "next.md", "a\nc\n");
    let out = cli.ok(&["artifact", "modify", &id, &next, "--changes", "swap b"]);
    assert_eq!(out, format!("Modified artifact {id} → rev 1\n"));
    assert_eq!(record(&cli, &id)["history"][1]["session_id"], "user");
    assert_eq!(record(&cli, &id)["history"][1]["changes"], "swap b");

    assert_eq!(
        cli.ok(&["artifact", "diff", &id]),
        "--- rev0\n+++ rev1\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n"
    );
    assert_eq!(
        cli.ok(&["artifact", "diff", &id, "1", "1"]),
        "(no differences)\n"
    );

    std::fs::write(dir.join(&id).join("current.md"), "a\nc\nd\n").unwrap();
    let show = cli.ok(&["artifact", "show", &id]);
    assert!(show.starts_with(&format!("plan.md  ({id})\n")), "{show}");
    assert!(show.contains("  working:    dirty"), "{show}");
    assert!(show.contains("  group:      derived: "), "{show}");
    let out = cli.ok(&["artifact", "modify", &id]);
    assert_eq!(out, format!("Modified artifact {id} → rev 2\n"));
    assert!(
        cli.ok(&["artifact", "show", &id])
            .contains("working:    clean")
    );

    let ls = cli.ok(&["artifact", "ls"]);
    assert!(ls.starts_with("ARTIFACTS\n  "), "{ls}");
    assert!(ls.contains(&id[..8]) && ls.contains("3r"), "{ls}");
    let mine = cli.ok(&["artifact", "ls", "--session", actor]);
    assert!(mine.contains(&id[..8]), "{mine}");
    let none = cli.ok(&[
        "artifact",
        "ls",
        "--session",
        "22222222-2222-4222-8222-222222222222",
    ]);
    assert_eq!(none, "ARTIFACTS\n  (none)\n");
    assert_eq!(cli.ok(&["artifact", "doctor"]), "artifacts: clean\n");
}

#[test]
fn artifact_errors_exit_1_and_usage_exits_2() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let stderr = cli.fails(&["artifact", "show", "nope"], 1);
    assert_eq!(stderr, "tx artifact: artifact 'nope' not found\n");
    let stderr = cli.fails(&["artifact", "show", "../x"], 1);
    assert!(stderr.contains("not found"), "{stderr}");
    let stderr = cli.fails(&["artifact", "create", "/no/such/file"], 2);
    assert!(stderr.contains("no such file: /no/such/file"), "{stderr}");
    let id = create(&cli, "user", "p.md", "x");
    let stderr = cli.fails(&["artifact", "diff", &id], 1);
    assert!(stderr.contains("has only one revision"), "{stderr}");
    let stderr = cli.fails(&["artifact", "diff", &id, "0"], 2);
    assert!(stderr.contains("both revs or neither"), "{stderr}");
    cli.fails(&["artifact", "frob"], 2);
}

#[test]
fn artifact_group_sets_reads_and_clears_the_override() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let id = create(&cli, "user", "p.md", "x");
    assert_eq!(
        cli.ok(&["artifact", "group", &id]),
        "own:      —\nresolved: ungrouped\n"
    );
    cli.ok(&["artifact", "group", &id, "effort"]);
    assert_eq!(
        cli.ok(&["artifact", "group", &id]),
        "own:      effort\nresolved: effort\n"
    );
    cli.fails(&["artifact", "group", &id, "x", "--clear"], 2);
    cli.ok(&["artifact", "group", &id, "--clear"]);
    assert_eq!(record(&cli, &id)["group"], serde_json::Value::Null);
    assert_eq!(cli.ok(&["artifact", "doctor"]), "artifacts: clean\n");
}

/// Gate: two `modify` calls racing produce contiguous revs, none lost.
#[test]
fn two_concurrent_modifies_produce_two_contiguous_revs() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let id = create(&cli, "user", "plan.md", "base\n");
    for round in 0..5 {
        let files: Vec<String> = (0..2)
            .map(|n| {
                let body = format!("round {round} writer {n}\n");
                write_file(&cli, &format!("w{n}.md"), &body)
            })
            .collect();
        let before = revs(&cli, &id).len() as u64;
        let children: Vec<Child> = files
            .iter()
            .map(|file| {
                cli.command(&["artifact", "modify", &id, file], &[])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in children {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(
            revs(&cli, &id),
            (0..before + 2).collect::<Vec<u64>>(),
            "both writes landed, contiguously"
        );
    }
    let dir = data_dir(&cli).join(&id).join("revs");
    let recorded = revs(&cli, &id);
    let latest = *recorded.last().unwrap();
    for rev in recorded {
        let name = if rev == latest {
            format!("{rev}.md")
        } else {
            format!("{rev}.md.gz")
        };
        assert!(dir.join(&name).is_file(), "rev {rev} ({name})");
    }
    assert_eq!(cli.ok(&["artifact", "doctor"]), "artifacts: clean\n");
}

/// Gate: `doctor --repair` removes only the orphan rev file.
#[test]
fn doctor_repair_removes_only_the_orphan_rev() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let id = create(&cli, "user", "plan.md", "v0\n");
    let next = write_file(&cli, "v1.md", "v1\n");
    cli.ok(&["artifact", "modify", &id, &next]);
    let revs_dir = data_dir(&cli).join(&id).join("revs");
    std::fs::write(revs_dir.join("2.md"), "crash debris").unwrap();
    std::fs::write(revs_dir.join("notes.txt"), "not a rev").unwrap();
    std::fs::write(revs_dir.join(".3.abc.tmp"), "staging").unwrap();

    let output = cli.run(&["artifact", "doctor"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        out.contains(&format!("{id}: orphan rev file 2 not in history")),
        "{out}"
    );
    assert!(out.ends_with("artifacts: 1 problem(s)\n"), "{out}");

    // The orphan blocks the slot the next modify needs.
    let blocked = write_file(&cli, "v2.md", "v2\n");
    let stderr = cli.fails(&["artifact", "modify", &id, &blocked], 1);
    assert!(stderr.contains("rev 2 is already claimed"), "{stderr}");

    let out = cli.ok(&["artifact", "doctor", "--repair"]);
    assert_eq!(
        out,
        format!("  {id}: removed orphan rev file 2\nartifacts: clean\n")
    );
    let mut left: Vec<String> = std::fs::read_dir(&revs_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, [".3.abc.tmp", "0.md.gz", "1.md", "notes.txt"]);
    assert_eq!(std::fs::read(revs_dir.join("1.md")).unwrap(), b"v1\n");
    cli.ok(&["artifact", "modify", &id, &blocked]);
    assert_eq!(revs(&cli, &id), [0, 1, 2]);
}

#[test]
fn doctor_reports_dirty_missing_and_out_of_band() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let id = create(&cli, "user", "plan.md", "v0\n");
    let dir = data_dir(&cli);
    std::fs::write(dir.join(&id).join("current.md"), "edited").unwrap();
    std::fs::create_dir_all(dir.join("stray")).unwrap();
    std::fs::remove_file(dir.join(".log.jsonl")).unwrap();
    let output = cli.run(&["artifact", "doctor"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        out.contains("working copy differs from last rev 0"),
        "{out}"
    );
    assert!(
        out.contains("rev 0 touch has no matching log line"),
        "{out}"
    );
    assert!(
        out.contains("stray: content directory has no record"),
        "{out}"
    );
    assert!(out.ends_with("artifacts: 3 problem(s)\n"), "{out}");
}

#[test]
fn group_sets_reads_and_clears_a_sessions_override() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["artifacts"]);
    let id = cli.create_fake("worker");
    cli.ok(&["tag", "worker", "feat-x"]);
    assert_eq!(
        cli.ok(&["group", "worker"]),
        "own:      —\nresolved: feat-x\n"
    );
    assert_eq!(
        cli.ok(&["group", "worker", "effort"]),
        "Grouped 'worker' (group=effort)\n"
    );
    let shown: serde_json::Value = serde_json::from_str(&cli.ok(&["show", &id])).unwrap();
    assert_eq!(shown["ext"]["artifacts"]["group"], "effort");
    assert_eq!(
        cli.ok(&["group", "worker"]),
        "own:      effort\nresolved: effort\n"
    );

    // An artifact the worker created takes its group.
    let artifact = create(&cli, &id, "p.md", "x");
    assert_eq!(
        cli.ok(&["artifact", "group", &artifact]),
        "own:      —\nresolved: effort\n"
    );

    cli.ok(&["group", "worker", "--clear"]);
    let shown: serde_json::Value = serde_json::from_str(&cli.ok(&["show", &id])).unwrap();
    assert!(shown["ext"].get("artifacts").is_none(), "{shown}");
    cli.fails(&["group", "worker", ""], 2);
}

/// Review focus 1: a malformed `ext["artifacts"]` is reported by this plugin's verb and never
/// makes `ls` or `show` fail.
#[test]
fn a_malformed_ext_is_reported_and_never_breaks_ls_or_show() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["artifacts"]);
    let id = cli.create_fake("worker");
    let path = tx_tests::record_path(&cli, &id);
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    json["ext"] = serde_json::json!({"artifacts": {"group": 5}});
    std::fs::write(&path, json.to_string()).unwrap();

    assert!(cli.ok(&["ls"]).contains("worker"));
    cli.ok(&["show", "worker"]);
    let output = cli.run(&["group", "worker"], &[], "");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("session worker has a malformed ext.artifacts"),
        "{stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "own:      —\nresolved: worker\n"
    );
    cli.ok(&["artifact", "ls"]);
    let artifact = create(&cli, &id, "p.md", "x");
    cli.ok(&["artifact", "show", &artifact]);
}

#[test]
fn the_menu_reports_a_session_it_does_not_know() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["artifacts"]);
    cli.create_fake("a");
    let output = cli.run(&["_artifact-menu", "nosuch", "/dev/null"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("prefix+a: not a tx session"),
        "{output:?}"
    );
    cli.fails(&["_artifact-go", "a", "c", "jump", "artifact", "x"], 2);
}

#[test]
fn purge_archived_deletes_archived_artifacts_and_keeps_active_ones() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let keep = create(&cli, "user", "keep.md", "keep\n");
    let drop_one = create(&cli, "user", "drop.md", "drop\n");
    cli.ok(&["artifact", "archive", &drop_one]);

    // Refuses to purge without `--archived`.
    let stderr = cli.fails(&["artifact", "purge"], 2);
    assert!(stderr.contains("--archived"), "{stderr}");

    // Dry run reports without deleting.
    let dry = cli.ok(&["artifact", "purge", "--archived", "--dry-run"]);
    assert!(dry.contains("Would purge 1 archived artifact(s)"), "{dry}");
    assert!(data_dir(&cli).join(format!("{drop_one}.json")).is_file());

    // Real purge removes the archived artifact's record and content dir.
    let purged = cli.ok(&["artifact", "purge", "--archived"]);
    assert!(purged.contains("Purged 1 archived artifact(s)"), "{purged}");
    assert!(!data_dir(&cli).join(format!("{drop_one}.json")).exists());
    assert!(!data_dir(&cli).join(&drop_one).exists());
    assert!(data_dir(&cli).join(format!("{keep}.json")).is_file());
    assert_eq!(cli.ok(&["artifact", "doctor"]), "artifacts: clean\n");
    assert_eq!(
        cli.ok(&["artifact", "purge", "--archived"]),
        "No archived artifacts to purge.\n"
    );
}

#[test]
fn multi_revision_artifact_compresses_history_and_keeps_diff_and_cow_clean() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let base = "benchmark prose line for compression\n".repeat(80);
    let id = create(&cli, "user", "spec.md", &base);
    let next = write_file(&cli, "spec-v2.md", &format!("{base}added line\n"));
    cli.ok(&["artifact", "modify", &id, &next]);

    let revs_dir = data_dir(&cli).join(&id).join("revs");
    assert!(!revs_dir.join("0.md").exists());
    assert!(revs_dir.join("0.md.gz").is_file());
    assert!(revs_dir.join("1.md").is_file());

    let diff = cli.ok(&["artifact", "diff", &id]);
    assert!(diff.contains("+added line"), "{diff}");
    assert_eq!(cli.ok(&["artifact", "doctor"]), "artifacts: clean\n");
}

#[test]
fn compact_retroactively_compresses_legacy_uncompressed_revisions() {
    let cli = Cli::with_plugins(&["artifacts"]);
    let base = "legacy uncompressed artifact line\n".repeat(100);
    let id = create(&cli, "user", "legacy.md", &base);
    let next = write_file(&cli, "legacy-v2.md", &format!("{base}v2\n"));
    cli.ok(&["artifact", "modify", &id, &next]);

    // Plant an uncompressed rev 0 like a pre-Wave-3 store.
    let revs_dir = data_dir(&cli).join(&id).join("revs");
    std::fs::remove_file(revs_dir.join("0.md.gz")).unwrap();
    std::fs::write(revs_dir.join("0.md"), &base).unwrap();

    let dry = cli.ok(&["artifact", "compact", "--dry-run"]);
    assert!(
        dry.contains("Would compact 1 historical revision(s)"),
        "{dry}"
    );
    assert!(revs_dir.join("0.md").is_file());

    let compacted = cli.ok(&["artifact", "compact"]);
    assert!(
        compacted.contains("Compacted 1 historical revision(s)"),
        "{compacted}"
    );
    assert!(!revs_dir.join("0.md").exists());
    assert!(revs_dir.join("0.md.gz").is_file());
    assert_eq!(cli.ok(&["artifact", "doctor"]), "artifacts: clean\n");
    assert_eq!(
        cli.ok(&["artifact", "compact"]),
        "Artifacts are already compact.\n"
    );
}
