//! From an agent definition to the launch its engine would make: the profile tx composes, a
//! record that is never stored, and the engine's own plan for it. Nothing here knows an engine:
//! the plan comes from whichever one the launch names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use tx_core::engine::{EngineKind, apply_workspace};
use tx_core::{
    Agent, AgentId, CoreError, DefinitionChoice, LaunchOptions, LaunchPlan, LaunchRequest,
    LlmEngineState, Profile, TxCore, VerbError, effort_word,
};

/// The agent's first message: the least a turn can be about.
pub const TASK: &str = "Reply with the single word: ok";
/// The file of the working directory a stand-in may have the engine read.
pub const READABLE_FILE: &str = "probe.txt";
const AGENT_NAME: &str = "tune-probe";

/// What the caller chose; the rest is `config.yaml`'s `agent:` block, as for `tx create`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choice {
    pub definition: String,
    pub engine: Option<EngineKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// As `tx create --no-tool` and `--env` would give one agent.
    pub disallowed_tools: Vec<String>,
    pub environment: Vec<(String, String)>,
}

/// A launch that has not happened: the plan and what it was made from.
#[derive(Clone, Debug)]
pub struct Launch {
    pub engine: EngineKind,
    /// The effort tx asked the engine for, as its word.
    pub effort: Option<String>,
    /// The roles' text and the definition's prompt, as the engine was handed them.
    pub profile_text: String,
    /// The definition's own `env`, then the agent's.
    pub definition_environment: Vec<(String, String)>,
    /// The variables the definition's MCP servers name, from the caller's environment.
    pub server_environment: Vec<(String, String)>,
    pub working_directory: PathBuf,
    pub plan: LaunchPlan,
}

fn failed(context: &str, error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(format!("{context}: {error}"))
}

/// A git repository with one commit under `directory`: an agent's working directory is a
/// worktree, and an engine may say different things outside one.
fn repository(directory: &Path) -> Result<PathBuf, VerbError> {
    std::fs::create_dir_all(directory).map_err(|error| failed("working directory", error))?;
    std::fs::write(directory.join(READABLE_FILE), "probe\n")
        .map_err(|error| failed(READABLE_FILE, error))?;
    for arguments in [
        &["init", "--quiet"][..],
        &["add", READABLE_FILE],
        &[
            "-c",
            "user.name=tx tune",
            "-c",
            "user.email=tune@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--message",
            "probe",
        ],
    ] {
        let output = Command::new("git")
            .args(arguments)
            .current_dir(directory)
            .output()
            .map_err(|error| failed("git", error))?;
        if !output.status.success() {
            return Err(failed(
                "git",
                String::from_utf8_lossy(&output.stderr).trim(),
            ));
        }
    }
    std::fs::canonicalize(directory).map_err(|error| failed("working directory", error))
}

/// The launch of `choice` as `tx create --agent <definition>` would make it, with everything it
/// writes under `scratch`: the profile, and a working directory holding the plan's workspace.
/// Hooks are not wired and the engine's `prepare` is not run: both act on the operator's own
/// state for an agent that does not exist.
pub fn plan(core: &TxCore, choice: &Choice, scratch: &Path) -> Result<Launch, VerbError> {
    let configuration = core.config();
    let options = [("model", &choice.model), ("effort", &choice.effort)]
        .into_iter()
        .filter_map(|(key, value)| value.clone().map(|value| (key.to_owned(), value)));
    let definition = DefinitionChoice {
        disallowed_tools: choice.disallowed_tools.clone(),
        ..DefinitionChoice::new(&choice.definition)
    };
    let LaunchOptions::Agent {
        engine, options, ..
    } = configuration.agent_defaults.launch(
        choice.engine,
        Vec::new(),
        Some(definition.clone()),
        options,
        TASK,
    )
    else {
        unreachable!("a launch is an agent's")
    };
    let adapter = core
        .engine(engine)
        .ok_or(CoreError::EngineDisabled(engine))?;

    let harness = configuration.harness(None);
    let roles = harness
        .agent(&choice.definition)
        .map_err(CoreError::from)?
        .roles;
    let resolved = harness
        .resolve_agent(&definition, &[])
        .map_err(CoreError::from)?;

    let mut server_environment = Vec::new();
    for (server, server_definition) in &resolved.mcp_servers {
        for variable in server_definition.variables() {
            let value = configuration
                .caller_env
                .iter()
                .find(|(key, _)| key == variable)
                .ok_or_else(|| CoreError::MissingVariable {
                    server: server.clone(),
                    variable: variable.to_owned(),
                })?;
            server_environment.push(value.clone());
        }
    }

    let mut definition_environment = resolved.env.clone();
    definition_environment.extend(choice.environment.iter().cloned());
    let working_directory = repository(&scratch.join("work"))?;
    let mut session = Agent {
        id: AgentId::mint(),
        name: AGENT_NAME.to_owned(),
        engine,
        working_directory: working_directory.clone(),
        roles,
        definition: Some(definition),
        state: LlmEngineState::Starting,
        idle_reason: None,
        waiting_on: None,
        created_at: 0.0,
        last_modified_at: 0.0,
        last_activity_at: None,
        tags: Vec::new(),
        env: Vec::new(),
        parent_id: None,
        ext: BTreeMap::new(),
        other: serde_json::Map::new(),
    };
    let engine_data = adapter
        .configure(&session, &options)
        .map_err(CoreError::from)?;
    session
        .ext
        .insert(adapter.ext_key().to_owned(), engine_data);
    let profile = Profile::write(resolved, &scratch.join("profile.md"))
        .map_err(|error| failed("profile", error))?;
    let plan = adapter
        .start(&LaunchRequest::new(&session, &profile), TASK)
        .map_err(CoreError::from)?;
    apply_workspace(&working_directory, &plan.workspace).map_err(CoreError::from)?;
    let effort = options.get("effort").and_then(serde_json::Value::as_str);
    Ok(Launch {
        engine,
        effort: effort.map(|effort| effort_word(effort).unwrap_or(effort).to_owned()),
        profile_text: profile.text().to_owned(),
        definition_environment,
        server_environment,
        working_directory,
        plan,
    })
}
