//! The assistant plugin's create options, through the core.

use tx_assistant::{AssistantPlugin, Settings, create_options, latest_ended};
use tx_core::{CoreConfig, LaunchOptions, PluginConfig, TxCore};

fn core(config: &PluginConfig) -> (tempfile::TempDir, TxCore) {
    let dir = tempfile::Builder::new()
        .prefix("tx")
        .tempdir_in("/tmp")
        .unwrap();
    let mut core = TxCore::open(CoreConfig::new(tx_core::Directories::under(
        dir.path().join("state"),
    )))
    .unwrap();
    core.plug(vec![Box::new(AssistantPlugin)], config).unwrap();
    (dir, core)
}

#[test]
fn the_assistant_is_claude_with_common_and_its_role_in_its_own_repository() {
    let (dir, core) = core(&PluginConfig::default());
    // Trust seeding reads Claude's config file from the environment; keep it off the real HOME.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", dir.path().join("claude-config")) };
    let options = create_options(&core, &Settings::default()).unwrap();
    assert_eq!(options.name, "tx-assistant");
    let home = core.config().plugin_data_dir("assistant").join("home");
    assert_eq!(options.cwd, home);
    assert!(
        home.join(".git").is_dir(),
        "a repository, made on first use"
    );
    assert!(home.join("README.md").is_file());
    let head = std::process::Command::new("git")
        .args([
            "-C",
            home.to_str().unwrap(),
            "rev-parse",
            "--verify",
            "HEAD",
        ])
        .output()
        .unwrap();
    assert!(head.status.success(), "one commit to branch worktrees from");
    // Second time: the same repository, untouched.
    assert_eq!(
        create_options(&core, &Settings::default()).unwrap().cwd,
        home
    );
    assert_eq!(options.tags, ["tx-system"]);
    let LaunchOptions::Agent {
        engine,
        profile,
        definition,
        options,
        initial_prompt,
        ..
    } = options.launch
    else {
        panic!("an agent launch");
    };
    assert_eq!(engine, tx_core::EngineKind::CLAUDE);
    assert!(profile.is_empty());
    assert_eq!(
        definition,
        Some(tx_core::harness::DefinitionChoice::new("tx-assistant"))
    );
    assert_eq!(options, serde_json::json!({"model": "opus", "effort": "2"}));
    assert_eq!(initial_prompt, tx_assistant::GREETING);
}

#[test]
fn a_disabled_plugin_has_no_verb() {
    let mut config = PluginConfig::default();
    config.disabled.insert("assistant".to_owned());
    let (_dir, core) = core(&config);
    assert!(core.verb("assistant").is_none());
}

fn plant_ended(
    core: &TxCore,
    id: &str,
    roles: &[&str],
    definition: Option<&str>,
    last_modified_at: f64,
) {
    let path = core
        .config()
        .agent_dir(&id.parse().unwrap())
        .join("agent.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let definition_json = definition
        .map(|agent| serde_json::json!({ "agent": agent }))
        .unwrap_or(serde_json::Value::Null);
    std::fs::write(
        path,
        serde_json::json!({
            "version": 2, "id": id, "name": id, "engine": "claude", "working_directory": "/",
            "roles": roles, "definition": definition_json, "state": "ended", "created_at": 1.0,
            "last_modified_at": last_modified_at,
            "tags": ["tx-system"], "parent_id": null,
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn latest_ended_is_the_newest_ended_assistant() {
    let (_dir, core) = core(&PluginConfig::default());
    assert_eq!(latest_ended(&core).unwrap(), None);
    let older = "00000000-0000-4000-8000-000000000001";
    let newer = "00000000-0000-4000-8000-000000000002";
    plant_ended(&core, older, &[], Some("tx-assistant"), 10.0);
    plant_ended(&core, newer, &[], Some("tx-assistant"), 20.0);
    // Newer still, but not an assistant: developer definition.
    plant_ended(
        &core,
        "00000000-0000-4000-8000-000000000004",
        &["COMMON"],
        Some("developer"),
        40.0,
    );
    assert_eq!(
        latest_ended(&core).unwrap().map(|id| id.to_string()),
        Some(newer.to_owned())
    );
}
