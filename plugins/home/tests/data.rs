//! The data layer against a real core and no artifacts plugin; the refresh also against agents
//! on a real tmux server.

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tx_client::remote::{CachedRemoteAgent, HostCache, cache_directory, write_host_cache};
use tx_client::tmux::Ui;
use tx_core::{
    Agent, AgentId, CoreConfig, LlmEngineState, Plugin, PluginConfig, PluginError, Registry,
    RemoteHost, TxCore, Verb, VerbError, VerbIo,
};
use tx_home::HomePlugin;
use tx_home::data::{assistant_state, context};
use tx_home::detail::artifact_counts;
use tx_home::model::AssistantState;
use tx_home::project::ProjectCache;

fn core() -> (tempfile::TempDir, TxCore) {
    core_with(Vec::new())
}

/// A core with the home and `others` plugged in.
fn core_with(others: Vec<Box<dyn Plugin>>) -> (tempfile::TempDir, TxCore) {
    core_with_settings(others, PluginConfig::default())
}

/// A core with the home and `others` plugged in, given `configuration`.
fn core_with_settings(
    others: Vec<Box<dyn Plugin>>,
    configuration: PluginConfig,
) -> (tempfile::TempDir, TxCore) {
    let dir = tempfile::Builder::new()
        .prefix("tx")
        .tempdir_in("/tmp")
        .unwrap();
    let mut core = TxCore::open(CoreConfig::new(tx_core::Directories::under(
        dir.path().join("state"),
    )))
    .unwrap();
    let mut plugins: Vec<Box<dyn Plugin>> = vec![Box::new(HomePlugin)];
    plugins.extend(others);
    core.plug(plugins, &configuration).unwrap();
    (dir, core)
}

/// A stand-in for the `layouts` plugin: its `layout` verb prints one name and counts its runs.
struct CountingLayouts(Arc<AtomicUsize>);

struct CountingLayout(Arc<AtomicUsize>);

impl Verb for CountingLayout {
    fn name(&self) -> &'static str {
        "layout"
    }

    fn usage(&self) -> &'static str {
        "layout ls"
    }

    fn run(&self, _: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        assert_eq!(argv, ["ls"]);
        let run = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        writeln!(io.stdout, "listing-{run}").unwrap();
        Ok(0)
    }
}

impl Plugin for CountingLayouts {
    fn id(&self) -> &'static str {
        "layouts"
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        registry.verb(Arc::new(CountingLayout(Arc::clone(&self.0))));
        Ok(())
    }
}

#[test]
fn an_empty_core_gives_an_empty_context_and_an_absent_assistant() {
    let (_dir, core) = core();
    let ui = Ui::from_core(&core);
    let mut cache = ProjectCache::new();
    let gathered = context(&core, &ui, &mut cache, None, None).unwrap().0;
    assert!(gathered.agents.is_empty());
    assert!(gathered.projects.is_empty());
    assert!(gathered.views.is_empty());
    assert_eq!(gathered.assistant, AssistantState::Absent);
    assert_eq!(gathered.plugins, [("home".to_owned(), true)]);
    assert!(gathered.keys.is_empty(), "nothing is published yet");
    assert_eq!(gathered.layouts, None, "no layout verb");
    assert!(gathered.now > 0.0);
    assert_eq!(assistant_state(&core), AssistantState::Absent);
}

#[test]
fn a_failed_warm_shows_its_reason() {
    let (_dir, core) = core();
    let directory = core.config().plugin_data_dir("assistant");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("warm.failed"), "no claude binary\n").unwrap();
    assert_eq!(
        assistant_state(&core),
        AssistantState::Failed("no claude binary".to_owned())
    );
}

#[test]
fn without_the_artifact_verb_there_are_no_counts() {
    let (_dir, core) = core();
    assert!(artifact_counts(&core, "anything").is_empty());
}

/// The cheat sheet is what `tx update` published under `<data>/keys`, for the active plugins
/// only: a fragment left by a plugin that is not there gives no hint. A key is the one the
/// plugin's `keys` setting gives the action the fragment declares.
#[test]
fn the_key_hints_are_read_from_the_published_fragments_of_the_active_plugins() {
    let mut configuration = PluginConfig::default();
    configuration.settings.insert(
        "home".to_owned(),
        serde_json::json!({"keys": {"open": "M"}}),
    );
    let (_dir, core) = core_with_settings(Vec::new(), configuration);
    let keys = core.config().directories.data.join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let fragment = "#!/usr/bin/env bash\n# keys: open\n# tx key plugin `home`: opens the home.\n";
    std::fs::write(keys.join("home.tmux"), fragment).unwrap();
    std::fs::write(keys.join("gone.tmux"), fragment).unwrap();
    let ui = Ui::from_core(&core);
    let gathered = context(&core, &ui, &mut ProjectCache::new(), None, None)
        .unwrap()
        .0;
    assert_eq!(gathered.keys.len(), 1, "{:?}", gathered.keys);
    assert_eq!(gathered.keys[0].plugin, "home");
    assert_eq!(gathered.keys[0].keys, ["M"]);
    assert_eq!(gathered.keys[0].text, "opens the home");
}

/// A context is gathered every second and `layout ls` is another plugin's program: it runs for
/// the first context, and again only when `<config>/layouts` changed.
#[test]
fn the_layouts_are_listed_once_and_again_only_when_their_directory_changed() {
    let runs = Arc::new(AtomicUsize::new(0));
    let (_dir, core) = core_with(vec![Box::new(CountingLayouts(Arc::clone(&runs)))]);
    let ui = Ui::from_core(&core);
    let mut cache = ProjectCache::new();
    let listing = |number: usize| Some(vec![format!("listing-{number}")]);

    let first = context(&core, &ui, &mut cache, None, None).unwrap().0;
    assert_eq!(first.layouts, listing(1));
    let second = context(&core, &ui, &mut cache, Some(&first), None)
        .unwrap()
        .0;
    assert_eq!(second.layouts, listing(1));
    assert_eq!(runs.load(Ordering::SeqCst), 1, "nothing changed");

    // The directory appears with its first layout.
    let directory = core.config().directories.config.join("layouts");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("pair.yaml"), "panes: []\n").unwrap();
    let third = context(&core, &ui, &mut cache, Some(&second), None)
        .unwrap()
        .0;
    assert_eq!(third.layouts, listing(2));
    let fourth = context(&core, &ui, &mut cache, Some(&third), None)
        .unwrap()
        .0;
    assert_eq!(fourth.layouts, listing(2));
    assert_eq!(runs.load(Ordering::SeqCst), 2, "one listing per change");

    // A context that starts from nothing (a new home) lists for itself.
    assert_eq!(
        context(&core, &ui, &mut cache, None, None)
            .unwrap()
            .0
            .layouts,
        listing(3)
    );
}

/// A stand-in for the `remote` plugin, without which no cached remote agent is shown.
struct Remote;

impl Verb for Remote {
    fn name(&self) -> &'static str {
        "remote"
    }

    fn usage(&self) -> &'static str {
        "remote"
    }

    fn run(&self, _: &TxCore, _: &mut VerbIo<'_>, _: &[String]) -> Result<i32, VerbError> {
        Ok(0)
    }
}

impl Plugin for Remote {
    fn id(&self) -> &'static str {
        "remote"
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        registry.verb(Arc::new(Remote));
        Ok(())
    }
}

/// Two entries may reach two tx instances on one machine: their agents must not look like one
/// instance's.
#[test]
fn remote_agents_are_grouped_by_entry_even_on_one_machine() {
    let dir = tempfile::Builder::new()
        .prefix("tx")
        .tempdir_in("/tmp")
        .unwrap();
    let mut config = CoreConfig::new(tx_core::Directories::under(dir.path().join("state")));
    let everyday = RemoteHost::new("studio.example");
    let mut test = everyday.clone();
    test.appname = Some("my-test".to_owned());
    config.remotes.insert("studio".to_owned(), everyday);
    config.remotes.insert("studio-test".to_owned(), test);
    let mut core = TxCore::open(config).unwrap();
    core.plug(
        vec![Box::new(HomePlugin), Box::new(Remote)],
        &PluginConfig::default(),
    )
    .unwrap();
    for entry in ["studio", "studio-test"] {
        let agent = Agent::from_json(
            &serde_json::json!({
                "version": 2, "id": format!("id-{entry}"), "name": "worker", "engine": "claude",
                "working_directory": "/remote/repo", "roles": [], "state": "idle",
                "created_at": 100.0, "last_modified_at": 100.0, "tags": []
            })
            .to_string(),
        )
        .unwrap();
        let cache = HostCache {
            host: entry.to_owned(),
            ssh: "studio.example".to_owned(),
            fetched_at: 100.0,
            agents: vec![CachedRemoteAgent {
                host: entry.to_owned(),
                target: format!("{entry}:worker"),
                remote_tag: format!("remote:{entry}"),
                agent,
            }],
        };
        write_host_cache(&cache_directory(&core), &cache).unwrap();
    }

    let gathered = context(
        &core,
        &Ui::from_core(&core),
        &mut ProjectCache::new(),
        None,
        None,
    )
    .unwrap()
    .0;
    let groups: Vec<(&str, &str, &str)> = gathered
        .agents
        .iter()
        .map(|agent| {
            let group = &gathered.projects[agent.project];
            (
                group.name.as_str(),
                group.path.to_str().unwrap(),
                agent.name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("studio", "remote://studio.example", "studio:worker"),
            (
                "studio-test",
                "remote://studio.example · my-test",
                "studio-test:worker"
            ),
        ]
    );
}

fn tmux_available() -> bool {
    std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok()
}

/// A record that has not ended and its tmux session, linked by `@tx-id`, both made by hand.
fn running_agent(core: &TxCore, ui: &Ui, name: &str) -> AgentId {
    let id = format!("id-{name}");
    let record = serde_json::json!({
        "version": 2, "id": id, "name": name, "engine": "claude",
        "working_directory": "/", "roles": [], "state": "idle",
        "created_at": 100.0, "last_modified_at": 100.0, "tags": []
    });
    let directory = core.config().directories.data.join("agents").join(&id);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("agent.json"), record.to_string()).unwrap();
    ui.run(&["new-session", "-d", "-s", name, "sleep", "60"])
        .unwrap();
    ui.set_session_option(name, "@tx-id", &id).unwrap();
    id.parse().unwrap()
}

/// The state of every agent after one refresh, by name.
fn refreshed_states(core: &TxCore, ui: &Ui) -> Vec<(String, LlmEngineState)> {
    let gathered = context(core, ui, &mut ProjectCache::new(), None, None)
        .unwrap()
        .0;
    let mut states: Vec<_> = gathered
        .agents
        .into_iter()
        .map(|agent| (agent.name, agent.state))
        .collect();
    states.sort_by(|a, b| a.0.cmp(&b.0));
    states
}

#[test]
fn an_agent_whose_session_is_gone_ends_in_one_refresh() {
    if !tmux_available() {
        return;
    }
    let (_dir, core) = core();
    let ui = Ui::from_core(&core);
    let killed = running_agent(&core, &ui, "killed");
    let kept = running_agent(&core, &ui, "kept");
    let state_of = |id: &AgentId| core.get_agent(id).unwrap().state;

    ui.run(&["kill-session", "-t", "=killed"]).unwrap();
    assert_eq!(
        refreshed_states(&core, &ui),
        [
            ("kept".to_owned(), LlmEngineState::Idle),
            ("killed".to_owned(), LlmEngineState::Ended),
        ]
    );
    assert_eq!(state_of(&killed), LlmEngineState::Ended);
    assert_eq!(state_of(&kept), LlmEngineState::Idle);

    ui.run(&["kill-server"]).unwrap();
    refreshed_states(&core, &ui);
    assert_eq!(state_of(&kept), LlmEngineState::Ended, "no server");
}

/// Runs itself again in a process of its own, where the `tmux` on PATH logs each call: the PATH
/// of this one is shared with the other tests.
#[test]
fn a_refresh_with_running_agents_starts_one_tmux_process() {
    const LOG: &str = "TX_HOME_TEST_TMUX_CALLS";
    if !tmux_available() {
        return;
    }
    let Some(log) = std::env::var_os(LOG) else {
        let directory = tempfile::tempdir().unwrap();
        let path = std::env::var("PATH").unwrap();
        let shim = directory.path().join("tmux");
        std::fs::write(
            &shim,
            format!("#!/bin/sh\necho call >> \"${LOG}\"\nPATH='{path}' exec tmux \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_refresh_with_running_agents_starts_one_tmux_process",
            ])
            .env("PATH", format!("{}:{path}", directory.path().display()))
            .env(LOG, directory.path().join("calls"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    };
    let (_dir, core) = core();
    let ui = Ui::from_core(&core);
    running_agent(&core, &ui, "first");
    running_agent(&core, &ui, "second");
    let pane = ui.display_message("#{pane_id}", Some("=first:")).unwrap();

    for pane in [Some(pane.as_str()), None] {
        std::fs::write(&log, "").unwrap();
        let gathered = context(&core, &ui, &mut ProjectCache::new(), None, pane)
            .unwrap()
            .0;
        assert_eq!(gathered.agents.len(), 2);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    }
    ui.run(&["kill-server"]).unwrap();
}
