//! `tx gc`: the build output of agents ended longer ago than the threshold goes; running agents,
//! recent ones, tracked paths and paths leading out of the worktree stay.

mod common_cli;

use std::path::{Path, PathBuf};
use std::process::Command;

use common_cli::{Cli, cwd_of, record_path};

/// A started agent, stopped, with its record dated `seconds_ago`; its worktree.
fn ended_agent(cli: &Cli, name: &str, seconds_ago: f64) -> (String, PathBuf) {
    let id = cli.create(name);
    let worktree = cwd_of(cli, &id);
    cli.ok(&["stop", &id]);
    age(cli, &id, seconds_ago);
    (id, worktree)
}

/// Sets the record's `last_modified_at` to `seconds_ago` before now.
fn age(cli: &Cli, id: &str, seconds_ago: f64) {
    let path = record_path(cli, id);
    let mut record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    record["last_modified_at"] = serde_json::json!(now - seconds_ago);
    std::fs::write(&path, record.to_string()).unwrap();
}

/// `<worktree>/target/debug/build.bin` with 64 KB in it.
fn build_output(worktree: &Path) -> PathBuf {
    let file = worktree.join("target/debug/build.bin");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, vec![7u8; 64 * 1024]).unwrap();
    file
}

fn git(worktree: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const TWO_DAYS: f64 = 2.0 * 24.0 * 3600.0;

#[test]
fn ended_agents_lose_their_build_output_and_running_ones_keep_it() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (ended, ended_worktree) = ended_agent(&cli, "ended", TWO_DAYS);
    let running = cli.create("running");
    let running_worktree = cwd_of(&cli, &running);
    let ended_file = build_output(&ended_worktree);
    let running_file = build_output(&running_worktree);
    // Even dated long ago, a running record is never touched.
    age(&cli, &running, TWO_DAYS);

    let printed = cli.ok(&["gc"]);

    assert!(!ended_worktree.join("target").exists(), "{printed}");
    assert!(running_file.exists());
    assert!(!ended_file.exists());
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines.len(), 2, "{printed}");
    let fields: Vec<&str> = lines[0].split('\t').collect();
    assert_eq!(fields[1], "ended", "{printed}");
    assert_eq!(Path::new(fields[2]), ended_worktree, "{printed}");
    assert!(fields[0].ends_with("KB"), "{printed}");
    assert_eq!(lines[1], format!("{}\ttotal", fields[0]), "{printed}");
    // The worktree, its files and the record stay, so the agent respawns.
    assert!(ended_worktree.join("README.md").exists());
    let respawned = cli.run(&["respawn", &ended], &[], "");
    assert!(
        respawned.status.success(),
        "{}",
        String::from_utf8_lossy(&respawned.stderr)
    );
}

#[test]
fn only_agents_ended_before_the_threshold_are_cleaned() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, worktree) = ended_agent(&cli, "recent", 2.0 * 3600.0);
    let file = build_output(&worktree);

    assert_eq!(cli.ok(&["gc"]), "0 B\ttotal\n");
    assert_eq!(cli.ok(&["gc", "--older-than", "3h"]), "0 B\ttotal\n");
    assert!(file.exists());

    cli.ok(&["gc", "--older-than", "1h"]);
    assert!(!file.exists());
}

#[test]
fn a_dry_run_prints_the_same_and_deletes_nothing() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, worktree) = ended_agent(&cli, "dry", TWO_DAYS);
    let file = build_output(&worktree);

    let dry = cli.ok(&["gc", "--dry-run"]);
    assert!(file.exists());
    let real = cli.ok(&["gc"]);
    assert!(!file.exists());

    let size = |text: &str| text.lines().next().unwrap().to_owned();
    assert_eq!(size(&dry), size(&real), "{dry}\n{real}");
    assert!(dry.ends_with("\ttotal, dry run\n"), "{dry}");
    assert!(real.ends_with("\ttotal\n"), "{real}");
}

#[test]
fn a_path_git_tracks_is_left_alone() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, worktree) = ended_agent(&cli, "tracked", TWO_DAYS);
    let file = build_output(&worktree);
    git(&worktree, &["add", "-f", "target/debug/build.bin"]);
    git(&worktree, &["commit", "-q", "-m", "tracked build output"]);

    let output = cli.run(&["gc"], &[], "");

    assert!(output.status.success());
    assert!(file.exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("git tracks files under it"), "{stderr}");
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("0 B\ttotal\n"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn a_symlink_is_never_followed() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, worktree) = ended_agent(&cli, "linked", TWO_DAYS);
    // `target` leads out of the worktree; `web/dist` lies under a link to a directory inside it.
    let outside = cli.dir.path().join("outside");
    let precious = build_output(&outside);
    std::os::unix::fs::symlink(outside.join("target"), worktree.join("target")).unwrap();
    let inside = worktree.join("assets/dist/bundle.js");
    std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
    std::fs::write(&inside, "bundle").unwrap();
    std::os::unix::fs::symlink(worktree.join("assets"), worktree.join("web")).unwrap();
    cli.write_yaml("worktree:\n  build_outputs: [target, web/dist]\n");

    let output = cli.run(&["gc"], &[], "");

    assert!(output.status.success());
    assert!(precious.exists());
    assert!(inside.exists());
    assert!(worktree.join("target").is_symlink());
    assert!(worktree.join("web").is_symlink());
    let stderr = String::from_utf8_lossy(&output.stderr);
    for path in ["target", "web/dist"] {
        assert!(
            stderr.contains(&format!(
                "left {}: it is a symlink or lies under one",
                worktree.join(path).display()
            )),
            "{path}: {stderr}"
        );
    }
}

#[test]
fn a_worktree_that_fails_does_not_stop_the_others() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, stuck) = ended_agent(&cli, "stuck", TWO_DAYS);
    let (_, fine) = ended_agent(&cli, "fine", TWO_DAYS);
    let stuck_file = build_output(&stuck);
    let fine_file = build_output(&fine);
    let locked = stuck.join("target/debug");
    std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();

    let output = cli.run(&["gc"], &[], "");
    std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(stuck_file.exists());
    assert!(!fine_file.exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("tx: gc: {}", stuck.join("target").display())),
        "{stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let fine_line = stdout
        .lines()
        .find(|line| line.contains("\tfine\t"))
        .unwrap_or_else(|| panic!("{stdout}"));
    let fine_size = fine_line.split('\t').next().unwrap();
    assert!(fine_size.ends_with("KB"), "{stdout}");
    assert!(
        stdout.lines().last().unwrap().ends_with("\ttotal"),
        "{stdout}"
    );
}

#[test]
fn a_configured_path_leaving_the_worktree_is_a_usage_error() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, worktree) = ended_agent(&cli, "dotdot", TWO_DAYS);
    let file = build_output(&worktree);

    for bad in ["../dotdot", "/tmp", "target/../.."] {
        cli.write_yaml(&format!("worktree:\n  build_outputs: [{bad}]\n"));
        let stderr = cli.fails(&["gc"], 2);
        assert!(stderr.contains("build_outputs"), "{bad}: {stderr}");
    }
    assert!(file.exists());
}

#[test]
fn orphaned_worktrees_without_records_are_detected_and_cleaned() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (ended_id, ended_worktree) = ended_agent(&cli, "orphan-maker", TWO_DAYS);
    let repo_group = ended_worktree.parent().unwrap().to_path_buf();
    // Create a second linked worktree directly under `<data>/worktrees/<repo-key>/` with no agent record.
    let orphan = repo_group.join("repo--orphan");
    git(
        &ended_worktree,
        &[
            "worktree",
            "add",
            "--detach",
            "-q",
            orphan.to_str().unwrap(),
            "HEAD",
        ],
    );
    let orphan_file = build_output(&orphan);
    let ended_file = build_output(&ended_worktree);
    // Delete the ended agent's record so both worktrees are orphaned, plus keep a running one safe.
    let running = cli.create("running");
    let running_worktree = cwd_of(&cli, &running);
    let running_file = build_output(&running_worktree);
    std::fs::remove_dir_all(record_path(&cli, &ended_id).parent().unwrap()).unwrap();

    let dry = cli.ok(&["gc", "--dry-run"]);
    assert!(dry.contains("\t(orphan)\t"), "{dry}");
    assert!(orphan_file.exists());
    assert!(ended_file.exists());

    let real = cli.ok(&["gc"]);
    assert!(!orphan_file.exists(), "{real}");
    assert!(!ended_file.exists(), "{real}");
    assert!(running_file.exists());
}

#[test]
fn default_build_outputs_include_node_python_and_js_caches() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, worktree) = ended_agent(&cli, "polyglot", TWO_DAYS);
    let mut created = Vec::new();
    for directory in ["target", "node_modules", ".venv", "dist", ".next"] {
        let file = worktree.join(directory).join("cache.bin");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, vec![1u8; 8192]).unwrap();
        created.push(file);
    }

    cli.ok(&["gc"]);

    for file in created {
        assert!(!file.exists(), "{} was not cleaned", file.display());
    }
}

#[test]
fn prune_worktrees_removes_clean_merged_and_refuses_dirty_or_unmerged() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (_, clean_wt) = ended_agent(&cli, "clean-merged", TWO_DAYS);
    let (_, dirty_wt) = ended_agent(&cli, "dirty", TWO_DAYS);
    let (_, unmerged_wt) = ended_agent(&cli, "unmerged", TWO_DAYS);

    // Dirty: uncommitted tracked change.
    std::fs::write(dirty_wt.join("README.md"), "modified\n").unwrap();

    // Unmerged: local commit on a detached HEAD not reachable from any branch.
    std::fs::write(unmerged_wt.join("local.txt"), "unmerged commit\n").unwrap();
    git(&unmerged_wt, &["add", "local.txt"]);
    git(&unmerged_wt, &["commit", "-q", "-m", "unmerged work"]);

    // Dry run deletes nothing.
    let dry = cli.ok(&["gc", "--dry-run", "--prune-worktrees"]);
    assert!(clean_wt.is_dir(), "{dry}");
    assert!(dirty_wt.is_dir(), "{dry}");
    assert!(unmerged_wt.is_dir(), "{dry}");

    let output = cli.run(&["gc", "--prune-worktrees"], &[], "");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!clean_wt.exists(), "clean merged worktree should be pruned");
    assert!(dirty_wt.is_dir(), "dirty worktree must not be pruned");
    assert!(unmerged_wt.is_dir(), "unmerged worktree must not be pruned");
    assert!(
        stderr.contains("worktree has uncommitted or untracked changes"),
        "{stderr}"
    );
    assert!(
        stderr.contains("HEAD has unmerged or unpushed commits"),
        "{stderr}"
    );
}

#[test]
fn gc_prunes_stale_locks_and_keeps_active_and_create_locks() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (ended_id, _) = ended_agent(&cli, "stale-lock", TWO_DAYS);
    let running_id = cli.create("live-lock");
    cli.ok(&["tag", &running_id, "live"]);
    let locks_dir = cli.state().join("locks");
    let missing_lock = locks_dir.join("00000000-0000-4000-8000-000000000000.lock");
    std::fs::write(&missing_lock, "").unwrap();
    let ended_lock = locks_dir.join(format!("{ended_id}.lock"));
    let running_lock = locks_dir.join(format!("{running_id}.lock"));
    let create_lock = locks_dir.join("create.lock");
    assert!(ended_lock.is_file());
    assert!(running_lock.is_file());
    assert!(create_lock.is_file());

    cli.ok(&["gc", "--dry-run"]);
    assert!(missing_lock.is_file());
    assert!(ended_lock.is_file());

    cli.ok(&["gc"]);
    assert!(!missing_lock.is_file());
    assert!(!ended_lock.is_file());
    assert!(running_lock.is_file());
    assert!(create_lock.is_file());
}

#[test]
fn gc_compresses_ended_agent_archives_and_respawn_restores_them() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let (ended_id, _) = ended_agent(&cli, "archived-transcript", TWO_DAYS);
    let archive_dir = cli.state().join(format!("agents/{ended_id}/archive"));
    std::fs::create_dir_all(&archive_dir).unwrap();
    let transcript = archive_dir.join(format!("{ended_id}.jsonl"));
    let payload =
        "{\"role\":\"assistant\",\"content\":\"hello world repeated prose\"}\n".repeat(400);
    std::fs::write(&transcript, &payload).unwrap();

    // Dry run leaves the uncompressed transcript intact, and writes nothing, not even the lock.
    let lock = archive_dir.join(".archive.lock");
    if lock.exists() {
        std::fs::remove_file(&lock).unwrap();
    }
    cli.ok(&["gc", "--dry-run"]);
    assert!(transcript.is_file());
    assert!(!archive_dir.join(format!("{ended_id}.jsonl.gz")).exists());
    assert!(!lock.exists());

    // Real gc compresses the ended agent's archived transcript.
    let output = cli.run(&["gc"], &[], "");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let gz = archive_dir.join(format!("{ended_id}.jsonl.gz"));
    assert!(!transcript.exists());
    assert!(gz.is_file());
    assert!(std::fs::metadata(&gz).unwrap().len() < payload.len() as u64 / 4);

    // Respawn transparently decompresses the archived transcript back to `.jsonl`.
    let respawned = cli.run(&["respawn", &ended_id], &[], "");
    assert!(
        respawned.status.success(),
        "{}",
        String::from_utf8_lossy(&respawned.stderr)
    );
    assert!(transcript.is_file());
    assert!(!gz.exists());
    assert_eq!(std::fs::read_to_string(&transcript).unwrap(), payload);
}

/// What `tx gc` deletes at the end, `worktree.copy` brings along at the start.
#[cfg(target_os = "macos")]
#[test]
fn an_agents_worktree_starts_with_the_directories_of_the_setting() {
    require_tmux!();
    let cli = Cli::with_fake_engine();
    let has = |name: &str| {
        let checkout = cli.repository(name);
        std::fs::write(checkout.join(".git/info/exclude"), "target/\nweb/\n").unwrap();
        build_output(&checkout);
        std::fs::create_dir(checkout.join("web")).unwrap();
        let worktree = cwd_of(&cli, &cli.create(name));
        ["target/debug/build.bin", "web"].map(|path| worktree.join(path).exists())
    };

    assert_eq!(has("by-default"), [true, false]);
    cli.write_yaml("worktree:\n  copy: [web]\n");
    assert_eq!(has("listed"), [false, true]);
    cli.write_yaml("worktree:\n  copy: []\n");
    assert_eq!(has("switched-off"), [false, false]);
}
