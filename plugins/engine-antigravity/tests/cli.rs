//! Antigravity as a plugin program, end to end through the `tx` and `tx-engine-antigravity`
//! binaries: fork without `sqlite3` on PATH, loud failure with rollback when the source
//! conversation database is missing or corrupt, and archive/restore without `sqlite3`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tx_tests::Cli;

const SOURCE_CONVERSATION: &str = "11111111-2222-4333-8444-555555555555";
const SOURCE_TRAJECTORY: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

fn fake_home(cli: &Cli) -> PathBuf {
    cli.dir.path().join("home")
}

fn database_path(cli: &Cli, conversation: &str) -> PathBuf {
    fake_home(cli)
        .join(".gemini/antigravity-cli/conversations")
        .join(format!("{conversation}.db"))
}

fn launched_file(cli: &Cli, identifier: &str) -> PathBuf {
    cli.dir.path().join("launched").join(identifier)
}

/// Builds a `PATH` containing a shim for `agy` plus `tmux` and `git`, with `sqlite3` excluded.
fn path_without_sqlite3(cli: &Cli, agy_script: &str) -> String {
    let shimmed = cli.shim_path(&[("agy", agy_script)]);
    let mut kept: Vec<PathBuf> = std::env::split_paths(&shimmed)
        .filter(|directory| !directory.join("sqlite3").exists())
        .collect();
    let tools = cli.dir.path().join("tools-without-sqlite3");
    std::fs::create_dir_all(&tools).unwrap();
    for needed in ["tmux", "git", "sh"] {
        if kept.iter().any(|directory| directory.join(needed).exists()) {
            continue;
        }
        if let Some(found) = std::env::split_paths(&shimmed)
            .map(|directory| directory.join(needed))
            .find(|candidate| candidate.exists())
        {
            let link = tools.join(needed);
            if !link.exists() {
                std::os::unix::fs::symlink(found, &link).unwrap();
            }
        }
    }
    kept.insert(1, tools);
    let joined = std::env::join_paths(kept).unwrap().into_string().unwrap();
    assert!(
        !std::env::split_paths(&joined).any(|directory| directory.join("sqlite3").exists()),
        "sqlite3 remained on PATH: {joined}"
    );
    joined
}

fn recorder_script(cli: &Cli) -> String {
    let launched = cli.dir.path().join("launched");
    std::fs::create_dir_all(&launched).unwrap();
    format!(
        "printf '%s\\0' \"$@\" > '{0}/new.'$TX_SESSION_ID\n\
         mv '{0}/new.'$TX_SESSION_ID '{0}/'$TX_SESSION_ID\nexec sleep 600",
        launched.display()
    )
}

fn launched_args(cli: &Cli, identifier: &str) -> Vec<String> {
    let file = launched_file(cli, identifier);
    assert!(
        cli.wait_for(10, || file.exists()),
        "the CLI of {identifier} never started"
    );
    std::fs::read_to_string(&file)
        .unwrap()
        .trim_end_matches('\0')
        .split('\0')
        .map(str::to_owned)
        .collect()
}

fn show(cli: &Cli, name: &str) -> Value {
    serde_json::from_str(&cli.ok(&["show", name])).unwrap()
}

fn fire_hook(cli: &Cli, command: &str, identifier: &str, payload: &Value) {
    let mut shell = Command::new("sh");
    shell.args(["-c", command]);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("TX_") {
            shell.env_remove(name);
        }
    }
    let mut child = shell
        .env_remove("TMUX")
        .envs(tx_tests::directory_environment(&cli.state()))
        .env("TX_TMUX_SOCKET", cli.sock())
        .env("TX_PLUGIN_PATH", cli.plugin_path())
        .env("TX_SESSION_ID", identifier)
        .env("HOME", fake_home(cli))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "{command}");
}

fn create_live_wal_conversation(
    path: &Path,
    conversation: &str,
    trajectory: &str,
    workspace: &Path,
) -> Connection {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE trajectory_meta (
                 trajectory_id TEXT PRIMARY KEY,
                 cascade_id TEXT,
                 trajectory_type INTEGER,
                 source INTEGER
             );
             CREATE TABLE trajectory_metadata_blob (
                 id TEXT PRIMARY KEY,
                 data BLOB
             );
             CREATE TABLE steps (
                 idx INTEGER PRIMARY KEY,
                 payload TEXT NOT NULL
             );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO trajectory_meta (trajectory_id, cascade_id, trajectory_type, source)
             VALUES (?1, ?2, 4, 17)",
            params![trajectory, conversation],
        )
        .unwrap();
    let workspace_uri = format!("file://{}", workspace.display());
    let mut metadata_blob = Vec::new();
    let push_string = |buffer: &mut Vec<u8>, field_number: u64, value: &str| {
        let mut key = (field_number << 3) | 2;
        loop {
            let byte = (key & 0x7f) as u8;
            key >>= 7;
            if key == 0 {
                buffer.push(byte);
                break;
            }
            buffer.push(byte | 0x80);
        }
        let mut length = value.len() as u64;
        loop {
            let byte = (length & 0x7f) as u8;
            length >>= 7;
            if length == 0 {
                buffer.push(byte);
                break;
            }
            buffer.push(byte | 0x80);
        }
        buffer.extend_from_slice(value.as_bytes());
    };
    push_string(&mut metadata_blob, 6, conversation);
    push_string(&mut metadata_blob, 7, &workspace_uri);
    connection
        .execute(
            "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
            params![metadata_blob],
        )
        .unwrap();
    connection
        .execute("INSERT INTO steps (idx, payload) VALUES (0, 'hello')", [])
        .unwrap();
    connection
        .execute(
            "INSERT INTO steps (idx, payload) VALUES (1, 'live-wal-message')",
            [],
        )
        .unwrap();
    connection
}

fn worktree_count(repository: &Path) -> usize {
    let output = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repository)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count()
}

#[test]
fn antigravity_fork_copies_conversation_without_sqlite3_on_path_and_fails_loudly_on_error() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-antigravity"]);
    let repository = cli.repository("repository");
    let path = path_without_sqlite3(&cli, &recorder_script(&cli));
    let home = fake_home(&cli);
    let environment = [("PATH", path.as_str()), ("HOME", home.to_str().unwrap())];

    let created = cli.run(
        &[
            "create",
            "a",
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "antigravity",
            "--prompt",
            "start",
        ],
        &environment,
        "",
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let source_identifier = String::from_utf8_lossy(&created.stdout).trim().to_owned();
    launched_args(&cli, &source_identifier);

    // Fire the wired SessionStart hook from the worktree's plugin file so the agent records its conversation.
    let source_worktree = PathBuf::from(show(&cli, "a")["working_directory"].as_str().unwrap());
    let hooks_json: Value = serde_json::from_str(
        &std::fs::read_to_string(source_worktree.join(".agents/plugins/tx/hooks.json")).unwrap(),
    )
    .unwrap();
    let session_start_command = hooks_json["tx"]["SessionStart"][0]["command"]
        .as_str()
        .unwrap();
    fire_hook(
        &cli,
        session_start_command,
        &source_identifier,
        &json!({ "conversationId": SOURCE_CONVERSATION }),
    );
    assert_eq!(
        show(&cli, "a")["ext"]["antigravity"]["conversation_id"],
        SOURCE_CONVERSATION
    );

    // Before the DB exists, fork must fail loudly and leave no worktree, tmux session, or record.
    let missing_fork = cli.run(
        &["fork", "a", "--name", "b", "--prompt", "branch"],
        &environment,
        "",
    );
    assert_eq!(missing_fork.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing_fork.stderr);
    assert!(stderr.contains("not found"), "{stderr}");
    assert_eq!(
        worktree_count(&repository),
        2,
        "failed fork left a worktree behind"
    );
    assert_eq!(cli.ok(&["ls", "--ended"]), "");
    assert_eq!(cli.tmux_out(&["list-sessions", "-F", "#S"]), "a");

    // Create an active WAL database (uncheckpointed) and fork without sqlite3 on PATH.
    let source_database = database_path(&cli, SOURCE_CONVERSATION);
    let _live_writer = create_live_wal_conversation(
        &source_database,
        SOURCE_CONVERSATION,
        SOURCE_TRAJECTORY,
        &source_worktree,
    );

    let forked = cli.run(
        &["fork", "a", "--name", "b", "--prompt", "branch"],
        &environment,
        "",
    );
    assert!(
        forked.status.success(),
        "{}",
        String::from_utf8_lossy(&forked.stderr)
    );
    let fork_identifier = String::from_utf8_lossy(&forked.stdout).trim().to_owned();
    let fork_args = launched_args(&cli, &fork_identifier);
    assert_eq!(fork_args[0], "--conversation");
    assert_eq!(fork_args[1], fork_identifier);
    assert_eq!(fork_args.last().map(String::as_str), Some("branch"));

    let fork_database = database_path(&cli, &fork_identifier);
    assert!(fork_database.is_file());
    let connection = Connection::open(&fork_database).unwrap();
    let (cascade_identifier, trajectory_identifier): (String, String) = connection
        .query_row(
            "SELECT cascade_id, trajectory_id FROM trajectory_meta",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(cascade_identifier, fork_identifier);
    assert_ne!(trajectory_identifier, SOURCE_TRAJECTORY);
    let steps: Vec<String> = connection
        .prepare("SELECT payload FROM steps ORDER BY idx")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(steps, ["hello", "live-wal-message"]);

    // Verify trajectory_metadata_blob now points to the fork's worktree and conversation id.
    let fork_worktree = PathBuf::from(show(&cli, "b")["working_directory"].as_str().unwrap());
    let metadata_blob: Vec<u8> = connection
        .query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let expected_uri = format!("file://{}", fork_worktree.display());
    let old_uri = format!("file://{}", source_worktree.display());
    assert!(
        metadata_blob
            .windows(expected_uri.len())
            .any(|window| window == expected_uri.as_bytes()),
        "fork worktree URI missing from trajectory_metadata_blob"
    );
    assert!(
        !metadata_blob
            .windows(old_uri.len())
            .any(|window| window == old_uri.as_bytes()),
        "source worktree URI remained in trajectory_metadata_blob"
    );
    assert!(
        metadata_blob
            .windows(fork_identifier.len())
            .any(|window| window == fork_identifier.as_bytes()),
        "fork conversation id missing from trajectory_metadata_blob"
    );
}
