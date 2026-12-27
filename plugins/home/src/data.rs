//! Gathering the home's [`Context`]: the agents, projects and views, the assistant's state,
//! the plugins with their status, the cheat sheet and the layouts. Reads only; another plugin
//! is seen through its status, the key fragment it published, its verbs and `Agent.ext` (D3).
//! A context is gathered every second, so nothing here starts a process per context: the one
//! verb it runs, `layout ls`, runs again only when `<config>/layouts` changed. One tmux call
//! asks for the views, which agents still have a session and whether a client can see the
//! home's pane ([`seen`]); only when an agent's session is gone does core ask tmux again.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tx_client::tmux::Ui;
use tx_client::views::{self, View, ViewKind};
use tx_core::{Agent, CoreError, ListFilter, LlmEngineState, PluginStatus, TxCore, Verb, VerbIo};

use crate::model::{AgentRow, AssistantState, Context, KeyHint, Project, ViewRow};
use crate::project::ProjectCache;

/// The prefix keys a key fragment binds (the actions on its `# keys:` lines, through the plugin's
/// `keys` setting `table`; without one the words are the keys) and its first prose comment, up to
/// the first sentence; `None` when it binds no prefix key.
pub fn key_hint(plugin: &str, text: &str, table: Option<&serde_json::Value>) -> Option<KeyHint> {
    let mut keys = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# keys:") {
            keys.extend(
                rest.split_whitespace()
                    .filter(|word| *word != "none")
                    .filter_map(|action| match table {
                        Some(table) => table.get(action)?.as_str(),
                        None => Some(action),
                    })
                    .map(str::to_owned),
            );
            continue;
        }
        if ["#!", "# root-keys:", "# unset:", "# unhook:"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            continue;
        }
        let words = line.strip_prefix('#').map(str::trim);
        match words {
            Some(words) if !words.is_empty() => prose.push(words),
            _ if !prose.is_empty() => break,
            _ => {}
        }
    }
    if keys.is_empty() {
        return None;
    }
    let joined = prose.join(" ");
    let mut text = joined.as_str();
    if let Some((_, rest)) = text
        .strip_prefix("tx key plugin `")
        .and_then(|rest| rest.split_once("`:"))
    {
        text = rest.trim_start();
    }
    let sentence = text.split(". ").next().unwrap_or_default();
    Some(KeyHint {
        plugin: plugin.to_owned(),
        keys,
        text: sentence.trim_end_matches('.').to_owned(),
    })
}

/// How many clients a pane's session has, and whether its window is the active one.
const SEEN_FORMAT: &str = "#{session_attached} #{window_active}";

/// Whether tmux's answer to [`SEEN_FORMAT`] lets a client see the pane. An answer that says
/// neither (no such pane) counts as seen.
fn is_seen(answer: &str) -> bool {
    !answer.split_whitespace().any(|word| word == "0")
}

/// Whether a client can see `pane`; true when there is no telling.
pub fn seen(ui: &Ui, pane: &str) -> bool {
    ui.display_message(SEEN_FORMAT, Some(pane))
        .is_none_or(|answer| is_seen(&answer))
}

/// The views, the `@tx-id` of every session (a line each) and whether a client can see `pane`,
/// from one tmux call.
fn ask_tmux(ui: &Ui, pane: Option<&str>) -> (Vec<View>, String, bool) {
    let views: &[&str] = &["list-sessions", "-F", views::LIST_FORMAT];
    let agent_ids: &[&str] = &["list-sessions", "-F", "#{@tx-id}"];
    let seen = pane.map(|pane| ["display-message", "-p", "-t", pane, SEEN_FORMAT]);
    let mut commands = vec![views, agent_ids];
    commands.extend(seen.as_ref().map(<[&str; 5]>::as_slice));
    let (_, sections) = ui.quiet_batch(&commands);
    let seen = sections.get(2).is_none_or(|answer| is_seen(answer));
    (views::parse_views(&sections[0]), sections[1].clone(), seen)
}

/// Whether a record that has not ended has no session among `session_agent_ids`.
fn any_session_gone(agents: &[Agent], session_agent_ids: &str) -> bool {
    agents.iter().any(|agent| {
        agent.state != LlmEngineState::Ended
            && !session_agent_ids.lines().any(|id| id == agent.id.as_str())
    })
}

const ASSISTANT_TAG: &str = "tx-system";
const ASSISTANT_DEFINITION: &str = "tx-assistant";
const ASSISTANT_PLUGIN: &str = "assistant";
const ASSISTANT_FAILURE_FILE: &str = "warm.failed";

/// The home's whole context, and whether a client can see `pane`. Cheap by design: no
/// transcript, artifact or detail is read here (details are asked for through
/// `Home::needs_detail`, `previous.details` carries over), and no git runs: projects and
/// branches are what `cache` knows, a worktree it does not know yet sits under its parent
/// directory until `ProjectCache::look_up_due` asked git.
pub fn context(
    core: &TxCore,
    ui: &Ui,
    cache: &mut ProjectCache,
    previous: Option<&Context>,
    pane: Option<&str>,
) -> Result<(Context, bool), CoreError> {
    // The records before tmux: a record exists only after its session does, so none is missed
    // by a later listing (see `TxCore::refresh_all`). Core confirms an exit under the lock,
    // records it and emits its event. A failed tmux call lists nothing and ends up there too.
    let mut agents = core.list_agents_full(&ListFilter::new())?;
    let (views, session_agent_ids, seen) = ask_tmux(ui, pane);
    if any_session_gone(&agents, &session_agent_ids) {
        agents = core.refresh_all_records()?.0;
    }
    let mut projects: Vec<Project> = Vec::new();
    let mut rows = Vec::with_capacity(agents.len());
    for agent in &agents {
        let path = cache.main_checkout(&agent.working_directory);
        let project = match projects.iter().position(|project| project.path == path) {
            Some(index) => index,
            None => {
                projects.push(Project {
                    name: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path,
                });
                projects.len() - 1
            }
        };
        rows.push(AgentRow {
            id: agent.id.to_string(),
            name: agent.name.clone(),
            tag: agent.tags.first().cloned().unwrap_or_default(),
            state: agent.state,
            waiting: agent.needs_operator(),
            waiting_on: agent.waiting_on,
            age_at: agent.last_activity_at.unwrap_or(agent.created_at),
            branch: cache.branch(&agent.working_directory),
            chats: cache.chats(agent.id.as_str()),
            project,
            is_assistant: is_assistant(agent),
        });
    }
    tx_client::remote::trigger_refresh(core);
    let remote_entries = tx_client::remote::cached_agents(core);
    let remote_targets: std::collections::HashSet<String> = remote_entries
        .iter()
        .map(|entry| entry.target.clone())
        .collect();
    for entry in &remote_entries {
        if entry.agent.state == LlmEngineState::Ended {
            continue;
        }
        let display = entry.to_display_agent();
        let address = core.config().remotes.get(&entry.host).map_or_else(
            || entry.host.clone(),
            |host| match &host.appname {
                Some(appname) => format!("{} · {appname}", host.ssh),
                None => host.ssh.clone(),
            },
        );
        let remote_project_path = PathBuf::from(format!("remote://{address}"));
        let project = match projects
            .iter()
            .position(|project| project.name == entry.host && project.path == remote_project_path)
        {
            Some(index) => index,
            None => {
                projects.push(Project {
                    name: entry.host.clone(),
                    path: remote_project_path,
                });
                projects.len() - 1
            }
        };
        let remote_directory_name = entry
            .agent
            .working_directory
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty());
        rows.push(AgentRow {
            id: display.id.to_string(),
            name: entry.target.clone(),
            tag: entry.agent.tags.first().cloned().unwrap_or_default(),
            state: entry.agent.state,
            waiting: entry.agent.needs_operator(),
            waiting_on: entry.agent.waiting_on,
            age_at: entry
                .agent
                .last_activity_at
                .unwrap_or(entry.agent.created_at),
            branch: remote_directory_name,
            chats: 0,
            project,
            is_assistant: false,
        });
    }
    let views = views
        .into_iter()
        .filter(|view| {
            !view.kind.is_attachable()
                && !(view.kind == ViewKind::Remote
                    && view
                        .bound
                        .as_deref()
                        .is_some_and(|bound| remote_targets.contains(bound)))
        })
        .map(|view| ViewRow {
            project: project_of(&projects, &view.working_directory),
            parent: view.parent_id.map(|parent| parent.to_string()),
            name: view.name,
        })
        .collect();
    let details = previous
        .map(|previous| {
            previous
                .details
                .iter()
                .filter(|(id, _)| rows.iter().any(|row| &row.id == *id))
                .map(|(id, detail)| (id.clone(), detail.clone()))
                .collect()
        })
        .unwrap_or_default();
    let (layouts, layouts_modified) = layouts(core, previous);
    let (keys, keys_modified) = cached_key_hints(core, previous);
    let context = Context {
        assistant: assistant_from(core, &agents),
        projects,
        agents: rows,
        views,
        details,
        plugins: core
            .plugin_status()
            .iter()
            .map(|(id, status)| (id.clone(), *status == PluginStatus::Active))
            .collect(),
        keys,
        keys_modified,
        now: tx_core::events::now(),
        home_directory: home_directory(std::env::var_os("HOME")),
        layouts,
        layouts_modified,
    };
    Ok((context, seen))
}

/// Under the data directory: the key fragments `tx update` published, `<plugin id>.tmux`.
const KEYS_DIRECTORY: &str = "keys";

/// Reuses `previous.keys` while `<data>/keys`'s mtime is unchanged, avoiding ~20 file reads/sec.
fn cached_key_hints(
    core: &TxCore,
    previous: Option<&Context>,
) -> (Vec<KeyHint>, Option<SystemTime>) {
    let directory = core.config().directories.data.join(KEYS_DIRECTORY);
    let modified = std::fs::metadata(&directory)
        .and_then(|metadata| metadata.modified())
        .ok();
    if let Some(previous) = previous
        && previous.keys_modified == modified
        && modified.is_some()
    {
        return (previous.keys.clone(), modified);
    }
    (key_hints(core), modified)
}

/// The hints of the active plugins' published key fragments, in the order of the plugin list.
/// The fragments are read where `tx update` wrote them: a plugin that runs as its own program
/// holds no resource in this process.
fn key_hints(core: &TxCore) -> Vec<KeyHint> {
    let directory = core.config().directories.data.join(KEYS_DIRECTORY);
    core.plugin_status()
        .iter()
        .filter(|(_, status)| *status == PluginStatus::Active)
        .filter_map(|(id, _)| {
            let fragment = std::fs::read_to_string(directory.join(format!("{id}.tmux"))).ok()?;
            key_hint(
                id,
                &fragment,
                core.plugin_settings(id)
                    .and_then(|settings| settings.get(tx_core::keys::KEYS)),
            )
        })
        .collect()
}

const LAYOUT_VERB: &str = "layout";
/// Under the config directory: where the `layouts` plugin keeps its files. The home looks at
/// the directory's modification time only, never at the files.
const LAYOUTS_DIRECTORY: &str = "layouts";

/// The layouts and the modification time of `<config>/layouts` they were listed at; `None`
/// names without the `layout` verb. `previous`'s names stand while the directory's time is the
/// one they were listed at: listing runs the `layouts` plugin's program, so it happens for the
/// first context and then only when a layout was added, removed or renamed.
fn layouts(core: &TxCore, previous: Option<&Context>) -> (Option<Vec<String>>, Option<SystemTime>) {
    let Some(verb) = core.verb(LAYOUT_VERB) else {
        return (None, None);
    };
    let directory = core.config().directories.config.join(LAYOUTS_DIRECTORY);
    // Read before the listing: a layout added while `ls` runs changes the time again.
    let modified = std::fs::metadata(directory)
        .and_then(|metadata| metadata.modified())
        .ok();
    let names = match previous {
        Some(Context {
            layouts: Some(names),
            layouts_modified,
            ..
        }) if *layouts_modified == modified => names.clone(),
        _ => list_layouts(core, verb.as_ref()),
    };
    (Some(names), modified)
}

/// The names `tx layout ls` prints. A failing `ls` lists nothing.
fn list_layouts(core: &TxCore, verb: &dyn Verb) -> Vec<String> {
    let mut stdin = io::empty();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = verb.run(
        core,
        &mut VerbIo {
            stdin: &mut stdin,
            stdout: &mut stdout,
            stderr: &mut stderr,
        },
        &["ls".to_owned()],
    );
    if !matches!(result, Ok(0)) {
        return Vec::new();
    }
    String::from_utf8_lossy(&stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// `$HOME`, else the root.
fn home_directory(home: Option<OsString>) -> PathBuf {
    home.map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// The innermost project whose path prefixes `directory`. Project paths are canonical, so the
/// directory is too (the raw path when it cannot be).
fn project_of(projects: &[Project], directory: &Path) -> Option<usize> {
    let directory = directory
        .canonicalize()
        .unwrap_or_else(|_| directory.to_owned());
    projects
        .iter()
        .enumerate()
        .filter(|(_, project)| directory.starts_with(&project.path))
        .max_by_key(|(_, project)| project.path.components().count())
        .map(|(index, _)| index)
}

/// The records `filter` lists; `live` ones are refreshed against their engine first. A record
/// that vanished between the listing and the read is skipped.
fn records(core: &TxCore, filter: &ListFilter, live: bool) -> Result<Vec<Agent>, CoreError> {
    Ok(core
        .list_agents(filter)?
        .iter()
        .filter_map(|id| {
            if live {
                core.refresh_agent(id)
                    .ok()
                    .map(|result| result.agent().clone())
            } else {
                core.get_agent(id).ok()
            }
        })
        .collect())
}

fn is_assistant(agent: &Agent) -> bool {
    agent.tags.iter().any(|tag| tag == ASSISTANT_TAG)
        && agent
            .definition
            .as_ref()
            .is_some_and(|choice| choice.agent == ASSISTANT_DEFINITION)
}

/// The assistant's state from the records of tag `tx-system` (or more) and the failure file
/// its last failed `warm` left.
pub fn assistant_state(core: &TxCore) -> AssistantState {
    let tagged = |filter: ListFilter, live| {
        records(core, &filter.tag(ASSISTANT_TAG), live).unwrap_or_default()
    };
    let mut agents = tagged(ListFilter::new().running(), true);
    agents.extend(tagged(ListFilter::new().ended(), false));
    assistant_from(core, &agents)
}

fn assistant_from(core: &TxCore, agents: &[Agent]) -> AssistantState {
    let assistants = || agents.iter().filter(|agent| is_assistant(agent));
    if let Some(running) = assistants().find(|agent| agent.state != LlmEngineState::Ended) {
        return match running.state {
            LlmEngineState::Starting => AssistantState::Starting,
            _ => AssistantState::Ready,
        };
    }
    let failure = core
        .config()
        .plugin_data_dir(ASSISTANT_PLUGIN)
        .join(ASSISTANT_FAILURE_FILE);
    if let Ok(reason) = std::fs::read_to_string(failure) {
        return AssistantState::Failed(reason.trim().to_owned());
    }
    match assistants().max_by(|a, b| a.last_modified_at.total_cmp(&b.last_modified_at)) {
        Some(newest) => AssistantState::Stopped {
            id: newest.id.to_string(),
        },
        None => AssistantState::Absent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fragment_hint_is_its_configured_keys_and_first_sentence() {
        let text = "#!/usr/bin/env bash\n# keys: open\n# tx key plugin `picker`: opens the \
                    tx session picker in a popup. `tx pick` finds the\n# pane to nest into.\n\
                    #\n# The popup is wide.\nset -u\n";
        assert_eq!(
            key_hint("picker", text, Some(&serde_json::json!({"open": "p"}))),
            Some(KeyHint {
                plugin: "picker".into(),
                keys: vec!["p".into()],
                text: "opens the tx session picker in a popup".into(),
            })
        );
    }

    #[test]
    fn declarations_are_not_prose_and_several_keys_add_up() {
        let text = "#!/usr/bin/env bash\n# keys: list\n# root-keys: up\n\
                    # unset: pane-border-format\n# unhook: after-new-window\n# keys: other\n\
                    # tx key plugin `labels`: lists sessions\n# with their tags\nset -u\n";
        let table = serde_json::json!({"list": "s", "other": "S", "up": "C-k"});
        let hint = key_hint("labels", text, Some(&table)).unwrap();
        assert_eq!(hint.keys, ["s", "S"]);
        assert_eq!(hint.text, "lists sessions with their tags");
    }

    #[test]
    fn a_fragment_without_bound_keys_has_no_hint() {
        let unbound = serde_json::json!({"open": null});
        assert_eq!(
            key_hint("x", "#!/bin/sh\n# keys: open\n# words\n", Some(&unbound)),
            None
        );
        assert_eq!(
            key_hint("x", "#!/bin/sh\n# keys: none\n# words\n", None),
            None
        );
        assert_eq!(key_hint("x", "#!/bin/sh\n# words\n", None), None);
    }

    #[test]
    fn a_pane_is_unseen_without_a_client_or_outside_the_active_window() {
        assert!(is_seen("1 1"));
        assert!(is_seen("12 1"));
        assert!(!is_seen("0 1"));
        assert!(!is_seen("1 0"));
        assert!(!is_seen("0 0"));
        assert!(is_seen(" "), "no such pane");
        assert!(is_seen(""), "no tmux answer");
    }

    #[test]
    fn the_views_the_agent_ids_and_the_pane_are_asked_together() {
        if std::process::Command::new("tmux")
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        let directory = tempfile::Builder::new()
            .prefix("tx")
            .tempdir_in("/tmp")
            .unwrap();
        let ui = Ui::new(
            directory.path().join("s"),
            "/dev/null".into(),
            directory.path().join("nvim"),
            directory.path().join("tx.lua"),
        );
        ui.run(&["new-session", "-d", "-s", "view", "sleep", "60"])
            .unwrap();
        for (option, value) in [("@tx-view", "1"), ("@tx-view-kind", "shell")] {
            ui.set_session_option("view", option, value).unwrap();
        }
        ui.run(&["new-session", "-d", "-s", "agent", "sleep", "60"])
            .unwrap();
        ui.set_session_option("agent", "@tx-id", "an-id").unwrap();
        let pane = ui.display_message("#{pane_id}", Some("=view:")).unwrap();
        let listed = views::list(&ui).unwrap();
        assert_eq!(listed.len(), 1);
        // One line per session, by name; the view's is empty.
        let agent_ids = "an-id\n\n".to_owned();
        assert_eq!(
            ask_tmux(&ui, Some(&pane)),
            (listed.clone(), agent_ids.clone(), false),
            "no client is attached"
        );
        assert_eq!(ask_tmux(&ui, None), (listed, agent_ids, true));
        assert!(!seen(&ui, &pane));
        assert!(seen(&ui, "%999"));
        ui.run(&["kill-server"]).unwrap();
    }

    #[test]
    fn an_unset_home_is_the_root() {
        assert_eq!(home_directory(None), Path::new("/"));
        assert_eq!(
            home_directory(Some("/Users/x".into())),
            Path::new("/Users/x")
        );
    }

    #[test]
    fn a_view_under_a_symlinked_path_finds_its_project() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real/project");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path().join("real"), &link).unwrap();
        let projects = [
            Project {
                name: "outer".into(),
                path: root.path().canonicalize().unwrap(),
            },
            Project {
                name: "project".into(),
                path: real.canonicalize().unwrap(),
            },
        ];
        assert_eq!(project_of(&projects, &link.join("project/sub")), Some(1));
        assert_eq!(project_of(&projects, &link), Some(0));
        assert_eq!(project_of(&projects, Path::new("/nowhere/at/all")), None);
    }

    #[test]
    fn the_shipped_fragment_has_a_hint() {
        let manifest: serde_json::Value =
            serde_norway::from_str(include_str!("../plugin.yaml")).unwrap();
        let hint = key_hint(
            "home",
            include_str!("../keys/home.tmux"),
            manifest["settings"].get("keys"),
        )
        .unwrap();
        assert_eq!(hint.keys, ["m"]);
        assert!(
            hint.text.starts_with("opens the tx-ide home"),
            "{}",
            hint.text
        );
    }
}
