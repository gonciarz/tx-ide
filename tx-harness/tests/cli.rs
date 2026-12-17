//! Standalone CLI integration tests for `tx-harness` against throwaway temp directories (no `tx`).

use std::path::Path;
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_tx-harness")
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn run(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut command = Command::new(bin());
    command.args(args).env_remove("TX_HARNESS_PATH");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn ls_show_check_with_layered_roots_and_project_trust() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let user = dir.path().join("user");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    write(
        &base.join("roles/COMMON.md"),
        "---\ntx:\n  skills: [core-skill]\n---\n# Base Common\nFollow rules.\n",
    );
    write(
        &base.join("skills/core-skill/SKILL.md"),
        "---\nname: core-skill\ndescription: Core instructions.\n---\nBody.\n",
    );
    write(
        &base.join("agents/dev.md"),
        "---\nname: dev\ndescription: Builds software.\nroles: [COMMON]\ntools: Bash, Read\n---\nWrite code.\n",
    );
    write(
        &base.join("mcp.json"),
        r#"{"mcpServers": {"linear": {"type": "http", "url": "https://mcp.linear.app/mcp"}}}"#,
    );

    // Project root adds a drop-in role fragment, a skill, an http MCP server, and an untrusted stdio server.
    write(
        &repo.join(".harness/roles/COMMON.d/project.md"),
        "---\nskills: [proj-skill]\n---\nProject convention.\n",
    );
    write(
        &repo.join(".harness/skills/proj-skill/SKILL.md"),
        "---\nname: proj-skill\ndescription: Project skill.\n---\nProj body.\n",
    );
    write(
        &repo.join(".harness/mcp.json"),
        r#"{"mcpServers": {"proj-stdio": {"command": "echo"}, "proj-http": {"type": "http", "url": "https://proj.example/mcp"}}}"#,
    );

    // User root overrides dev description.
    write(
        &user.join("agents/dev.md"),
        "---\nname: dev\ndescription: User dev override.\nroles: [COMMON]\ntools: Bash, Read, Write\nmcpServers: [linear]\n---\nUser prompt.\n",
    );

    let (code, stdout, stderr) = run(
        &[
            "ls",
            "--root",
            base.to_str().unwrap(),
            "--project",
            repo.to_str().unwrap(),
            "--root",
            user.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("dev\tUser dev override.\n"), "{stdout}");
    assert!(stdout.contains("COMMON\tBase Common\n"), "{stdout}");
    assert!(
        stdout.contains("core-skill\tCore instructions.\n"),
        "{stdout}"
    );
    assert!(stdout.contains("proj-skill\tProject skill.\n"), "{stdout}");
    assert!(
        stdout.contains("proj-http\thttp https://proj.example/mcp\n"),
        "{stdout}"
    );
    // Untrusted project stdio server must NOT appear.
    assert!(!stdout.contains("proj-stdio"), "{stdout}");

    // Show resolved JSON
    let (code, stdout, stderr) = run(
        &[
            "show",
            "dev",
            "--resolved",
            "--tool",
            "Edit",
            "--json",
            "--root",
            base.to_str().unwrap(),
            "--project",
            repo.to_str().unwrap(),
            "--root",
            user.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["agent"], "dev");
    assert_eq!(
        json["tools"],
        serde_json::json!(["Bash", "Read", "Write", "Edit"])
    );
    let text = json["text"].as_str().unwrap();
    assert!(text.contains("Follow rules."), "{text}");
    assert!(text.contains("Project convention."), "{text}");
    assert!(text.contains("User prompt."), "{text}");

    // Check succeeds
    let (code, stdout, stderr) = run(
        &[
            "check",
            "--root",
            base.to_str().unwrap(),
            "--root",
            user.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "ok: 1 agents, 1 roles, 1 skills, 1 MCP servers\n");

    // TX_HARNESS_PATH fallback works
    let joined = format!("{}:{}", base.display(), user.display());
    let (code, stdout, stderr) = run(&["ls", "agents"], &[("TX_HARNESS_PATH", &joined)]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "dev\tUser dev override.\n");
}

#[test]
fn import_sync_only_once_dry_run_and_conflict_flow() {
    let dir = tempfile::tempdir().unwrap();
    let src1 = dir.path().join("src1");
    let src2 = dir.path().join("src2");
    let target = dir.path().join("combined");

    write(
        &src1.join("roles/COMMON.md"),
        "---\nskills: [a]\n---\nCommon.\n",
    );
    write(
        &src1.join("skills/a/SKILL.md"),
        "---\nname: a\ndescription: Skill A.\n---\nA.\n",
    );
    write(
        &src1.join("mcp.json"),
        r#"{"mcpServers": {"one": {"type": "http", "url": "https://one.example"}}}"#,
    );

    write(
        &src2.join("agents/keep.md"),
        "---\nname: keep\ndescription: Kept.\ntools: [Read]\nroles: [COMMON]\n---\nKeep.\n",
    );
    write(
        &src2.join("agents/skip.md"),
        "---\nname: skip\ndescription: Skipped.\ntools: [Read]\n---\nSkip.\n",
    );
    write(
        &src2.join("mcp.json"),
        r#"{"mcpServers": {"two": {"type": "http", "url": "https://two.example"}}}"#,
    );

    // Import full src1
    let (code, stdout, stderr) = run(
        &[
            "import",
            src1.to_str().unwrap(),
            "--into",
            target.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("add roles/COMMON.md"), "{stdout}");

    // Import filtered src2
    let (code, stdout, stderr) = run(
        &[
            "import",
            src2.to_str().unwrap(),
            "--into",
            target.to_str().unwrap(),
            "--only",
            "agents:keep,mcp:two",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("add agents/keep.md"), "{stdout}");
    assert!(!target.join("agents/skip.md").exists());

    // Combined harness checks clean!
    let (code, stdout, stderr) = run(&["check", "--root", target.to_str().unwrap()], &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "ok: 1 agents, 1 roles, 1 skills, 2 MCP servers\n");

    // Local edit causes sync conflict
    write(&target.join("agents/keep.md"), "hand edited\n");
    write(
        &src2.join("agents/keep.md"),
        "---\nname: keep\ndescription: Updated.\ntools: [Read]\nroles: [COMMON]\n---\nKeep v2.\n",
    );
    let (code, _, stderr) = run(&["sync", "--root", target.to_str().unwrap()], &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("conflict: agents/keep.md"), "{stderr}");

    // --dry-run with --force reports update without touching disk
    let (code, stdout, stderr) = run(
        &[
            "sync",
            "--root",
            target.to_str().unwrap(),
            "--dry-run",
            "--force",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("would update agents/keep.md"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(target.join("agents/keep.md")).unwrap(),
        "hand edited\n"
    );

    // --force applies it
    let (code, stdout, stderr) = run(
        &["sync", "--root", target.to_str().unwrap(), "--force"],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("update agents/keep.md"), "{stdout}");
    assert!(
        std::fs::read_to_string(target.join("agents/keep.md"))
            .unwrap()
            .contains("Keep v2.")
    );
}

#[test]
fn ls_origin_path_and_new_agent_clone() {
    let dir = tempfile::TempDir::new().unwrap();
    let shipped = dir.path().join("shipped");
    let user = dir.path().join("user");
    write(&shipped.join("roles/COMMON.md"), "Common body.\n");
    write(
        &shipped.join("agents/developer.md"),
        "---\nname: developer\ndescription: Dev.\ntools: [Bash, Read]\nroles: [COMMON]\n---\nDev prompt.\n",
    );
    std::fs::create_dir_all(&user).unwrap();

    // Clone developer into user root.
    let (code, stdout, stderr) = run(
        &[
            "--root",
            shipped.to_str().unwrap(),
            "--root",
            user.to_str().unwrap(),
            "new",
            "agent",
            "researcher",
            "--from",
            "developer",
            "--into",
            user.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.trim().ends_with("agents/researcher.md"), "{stdout}");

    // Override developer in user root and verify --origin marks `(overrides)`.
    write(
        &user.join("agents/developer.md"),
        "---\nname: developer\ndescription: Custom dev.\ntools: [Read]\nroles: [COMMON]\n---\nCustom.\n",
    );
    let (code, stdout, stderr) = run(
        &[
            "--root",
            shipped.to_str().unwrap(),
            "--root",
            user.to_str().unwrap(),
            "ls",
            "agents",
            "--origin",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("developer\tCustom dev.\t"), "{stdout}");
    assert!(stdout.contains("(overrides)"), "{stdout}");
    assert!(stdout.contains("researcher\tDev.\t"), "{stdout}");

    // `path` returns the winning file path.
    let (code, stdout, stderr) = run(
        &[
            "--root",
            shipped.to_str().unwrap(),
            "--root",
            user.to_str().unwrap(),
            "path",
            "developer",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout.trim(),
        user.join("agents/developer.md").to_str().unwrap()
    );
}
