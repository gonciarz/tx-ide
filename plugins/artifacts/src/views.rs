//! An artifact's editor view, bound to the artifact through `@tx-view-bound`: for a document a
//! tx-client view of kind `editor` running the editor on `current<ext>`; for a diff one of kind
//! `diff` running diffview against the base in the worktree (`kinds::open` decides). No core
//! record. Shared by `artifact open` and prefix+A.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use tx_client::remote::{FetchedRemoteArtifact, REMOTE_PROXY_VERB, remote_artifact_bound};
use tx_client::tmux::Ui;
use tx_client::views::{
    self, REMOTE_ARTIFACT_OWNER_OPTION, REMOTE_HOST_OPTION, REMOTE_STATE_OPTION, View, ViewKind,
    ViewRequest, sanitize,
};
use tx_core::{Agent, AgentId, TxCore, VerbError};

const REMOTE_RELOAD_DEBOUNCE_MS: u64 = 30;

use crate::artifact::{Artifact, USER_ACTOR};
use crate::kinds::view_suffix;
use crate::service::ArtifactService;

/// Who opens the view: the calling session (its id becomes the view's parent) and the tags the
/// view inherits.
pub struct Opener {
    pub id: Option<AgentId>,
    pub tags: Vec<String>,
}

/// The view's name: the sanitized title (plus `-diff` for a diff), with the id's first 8 chars
/// appended when a tmux session (an agent's or a view) already holds that name.
pub fn view_name(ui: &Ui, artifact: &Artifact) -> String {
    let base = format!(
        "{}{}",
        sanitize(artifact.display_name()),
        view_suffix(&artifact.kind)
    );
    if ui.has_session(&base) {
        let short: String = artifact.id.chars().take(8).collect();
        return format!("{base}-{}", sanitize(&short));
    }
    base
}

/// A tmux session prefix+A or `artifact open` shows: an agent's or a view's. The tags go on the popup's title.
pub struct Shown {
    pub name: String,
    pub tags: Vec<String>,
}

impl From<Agent> for Shown {
    fn from(session: Agent) -> Self {
        Self {
            name: session.name,
            tags: session.tags,
        }
    }
}

impl From<View> for Shown {
    fn from(view: View) -> Self {
        Self {
            name: view.name,
            tags: view.tags,
        }
    }
}

/// The session showing the artifact: the tx-client view bound to it. Every open path looks
/// here first.
pub fn live_view(ui: &Ui, artifact_id: &str) -> Result<Option<Shown>, VerbError> {
    Ok(views::list(ui)
        .map_err(failed)?
        .into_iter()
        .find(|view| view.bound.as_deref() == Some(artifact_id))
        .map(Shown::from))
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

/// A live checkout needs no preparation. Only probe a configured Neovim ahead of
/// time when opening the diff would otherwise create a temporary worktree.
fn use_diffview(ui: &Ui, editor: &str, artifact: &Artifact) -> bool {
    let Some(worktree) = artifact.kind.worktree() else {
        return false;
    };
    if !views::is_nvim(editor) || !ui.nvim_runtime().join("plugin/tx.lua").is_file() {
        return false;
    }
    worktree.is_dir()
        || views::run_nvim_quietly(
            Command::new(editor).args([
                "--headless",
                "-n",
                "-i",
                "NONE",
                "-c",
                "if exists(':DiffviewOpen') != 2 | cquit | endif",
                "-c",
                "qa!",
            ]),
            Duration::from_secs(5),
        )
}

/// Starts the view, bound to the artifact, and logs the open. Close steps left by earlier views
/// of the artifact that have ended run first; the one this open leaves (a diff's temporary
/// worktree) is recorded under the view's name. `cwd` overrides where a document's editor runs.
pub fn open(
    ui: &Ui,
    artifacts: &ArtifactService,
    artifact: &Artifact,
    opener: &Opener,
    tags: Option<Vec<String>>,
    cwd: Option<&Path>,
    editor: &str,
) -> Result<View, VerbError> {
    let actor = opener
        .id
        .as_ref()
        .map_or(USER_ACTOR.to_owned(), ToString::to_string);
    artifacts
        .close_stale(&artifact.id, &|name| ui.has_session(name))
        .map_err(failed)?;
    let (artifact, opened) = artifacts
        .open(&artifact.id, &actor, use_diffview(ui, editor, artifact))
        .map_err(failed)?;
    let tags = tags
        .or_else(|| (!opener.tags.is_empty()).then(|| opener.tags.clone()))
        .unwrap_or_else(|| vec!["artifact".to_owned()]);
    let name = view_name(ui, &artifact);
    let kind = if opened.diffview {
        ViewKind::Diff
    } else {
        ViewKind::Editor
    };
    let working_directory = match (&artifact.kind, cwd) {
        (crate::artifact::Kind::Document { .. }, Some(cwd)) => cwd,
        _ => &opened.working_directory,
    };
    let view = views::open(
        ui,
        &ViewRequest {
            name: &name,
            kind,
            program: editor,
            arguments: &opened.arguments,
            working_directory,
            tags: &tags,
            parent_id: opener.id.as_ref(),
            bound: Some(&artifact.id),
        },
    )
    .map_err(failed)?;
    if let Some(cleanup) = opened.cleanup {
        artifacts
            .record_cleanup(&artifact.id, &view.name, cleanup)
            .map_err(failed)?;
    }
    artifacts.opened(&artifact.id, &actor).map_err(failed)?;
    Ok(view)
}

/// The local view name for a remote artifact: sanitized title (plus `-diff` / `-tour`), with
/// the id's first 8 chars appended on collision (same convention as local [`view_name`]).
pub fn remote_view_name(ui: &Ui, artifact: &FetchedRemoteArtifact) -> String {
    let suffix = match artifact.kind.as_str() {
        "diff" => "-diff",
        "tour" => "-tour",
        _ => "",
    };
    let base = sanitize(&format!("{}{suffix}", artifact.display_name()));
    if ui.has_session(&base) {
        let short: String = artifact.id.chars().take(8).collect();
        return format!("{base}-{}", sanitize(&short));
    }
    base
}

fn lua_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Neovim `-c` command that watches the local mirror directory with `vim.uv.new_fs_event()`
/// (plus a local `vim.uv.new_fs_poll()` backstop for macOS FSEvents startup/symlink races) and
/// reloads the read-only buffer via `checktime` as soon as the host watcher atomically swaps
/// `current<ext>` into place. Zero SSH calls from Neovim.
pub fn remote_refresh_lua(watch_directory: &Path, local_path: &Path) -> String {
    let quoted_dir = lua_string(&watch_directory.to_string_lossy());
    let quoted_file = lua_string(&local_path.to_string_lossy());
    format!(
        "lua local uv = vim.uv or vim.loop; \
         vim.api.nvim_create_autocmd({{'FocusGained', 'BufEnter'}}, {{ callback = function() pcall(vim.cmd, 'silent! checktime') end }}); \
         if uv then \
           local fs_event = uv.new_fs_event(); \
           local fs_poll = uv.new_fs_poll(); \
           local debounce = uv.new_timer(); \
           _G.tx_remote_artifact_watch = {{ fs_event = fs_event, fs_poll = fs_poll, debounce = debounce }}; \
           local function schedule_reload() \
             debounce:stop(); \
             debounce:start({REMOTE_RELOAD_DEBOUNCE_MS}, 0, vim.schedule_wrap(function() \
               pcall(vim.cmd, 'silent! checktime') \
             end)) \
           end; \
           local target_dir = uv.fs_realpath({quoted_dir}) or {quoted_dir}; \
           fs_event:start(target_dir, {{}}, function(err) if not err then schedule_reload() end end); \
           fs_poll:start({quoted_file}, 250, function(err) if not err then schedule_reload() end end); \
           vim.api.nvim_create_autocmd('VimLeavePre', {{ callback = function() \
             pcall(function() fs_event:stop(); fs_event:close() end); \
             pcall(function() fs_poll:stop(); fs_poll:close() end); \
             pcall(function() debounce:stop(); debounce:close() end) \
           end }}) \
         end"
    )
}

fn remote_proxy_argv(
    core: &TxCore,
    host: &str,
    remote_session: &str,
    local_session: &str,
) -> Vec<String> {
    let mut argv = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    argv.extend(core.config().cli_arguments());
    argv.extend([
        REMOTE_PROXY_VERB.to_owned(),
        host.to_owned(),
        remote_session.to_owned(),
        "--view".to_owned(),
        local_session.to_owned(),
    ]);
    argv
}

/// Opens a local view for a remote artifact, ensuring the per-host real-time watcher is running.
/// Remote diff artifacts open on the remote host and attach via a local tmux proxy; other kinds
/// open read-only on the local mirror with instant `fs_event` reload in Neovim.
pub fn open_remote(
    core: &TxCore,
    ui: &Ui,
    host: &str,
    owner_agent: &str,
    artifact: &FetchedRemoteArtifact,
    tags: &[String],
    editor: &str,
) -> Result<View, VerbError> {
    tx_client::remote::ensure_artifact_watcher(core, host);
    let name = remote_view_name(ui, artifact);
    let bound = remote_artifact_bound(host, &artifact.id);
    let working_directory = artifact
        .local_path
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"));
    let owner = format!("{host}:{owner_agent}");

    if artifact.kind == "diff" {
        let remote_session =
            tx_client::remote::open_remote_artifact_view(core, host, &artifact.id)
                .map_err(VerbError::Failed)?;
        let proxy_argv = remote_proxy_argv(core, host, &remote_session, &name);
        let view = views::open(
            ui,
            &ViewRequest {
                name: &name,
                kind: ViewKind::Diff,
                program: &proxy_argv[0],
                arguments: &proxy_argv[1..],
                working_directory,
                tags,
                parent_id: None,
                bound: Some(&bound),
            },
        )
        .map_err(failed)?;
        for (option, value) in [
            (REMOTE_ARTIFACT_OWNER_OPTION, owner.as_str()),
            (REMOTE_HOST_OPTION, host),
            (REMOTE_STATE_OPTION, "connecting"),
        ] {
            ui.set_session_option(&view.name, option, value)
                .map_err(failed)?;
        }
        return Ok(view);
    }

    let local_path = artifact.local_path.to_string_lossy().into_owned();
    let arguments = if views::is_nvim(editor) {
        vec![
            "-R".to_owned(),
            "-c".to_owned(),
            "set autoread".to_owned(),
            "-c".to_owned(),
            remote_refresh_lua(working_directory, &artifact.local_path),
            local_path,
        ]
    } else {
        vec![local_path]
    };
    let view = views::open(
        ui,
        &ViewRequest {
            name: &name,
            kind: ViewKind::Editor,
            program: editor,
            arguments: &arguments,
            working_directory,
            tags,
            parent_id: None,
            bound: Some(&bound),
        },
    )
    .map_err(failed)?;
    ui.set_session_option(&view.name, REMOTE_ARTIFACT_OWNER_OPTION, &owner)
        .map_err(failed)?;
    Ok(view)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Stdio;

    use tx_core::{CoreConfig, Directories};

    use super::*;

    #[test]
    fn remote_diff_errors_when_remote_unavailable_and_builds_proxy_argv() {
        if Command::new("tmux")
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let root = tempfile::Builder::new()
            .prefix("txrd")
            .tempdir_in("/tmp")
            .unwrap();
        let directories = Directories::under(root.path());
        fs::create_dir_all(&directories.data).unwrap();
        fs::create_dir_all(&directories.config).unwrap();
        fs::create_dir_all(&directories.run).unwrap();
        fs::write(directories.data.join("tmux.conf"), "").unwrap();
        let core = TxCore::open(CoreConfig::new(directories)).unwrap();
        let ui = Ui::from_core(&core);

        let fetched = FetchedRemoteArtifact {
            host: "vps".to_owned(),
            id: "diff-1".to_owned(),
            kind: "diff".to_owned(),
            title: Some("Review".to_owned()),
            filename: "diff.patch".to_owned(),
            local_path: root.path().join("current.patch"),
            changed: false,
        };
        let error = open_remote(&core, &ui, "vps", "worker", &fetched, &[], "nvim").unwrap_err();
        assert!(error.to_string().contains("remote plugin is not active"));
        assert!(
            remote_proxy_argv(&core, "vps", "remote-diff", "Review-diff").ends_with(&[
                REMOTE_PROXY_VERB.to_owned(),
                "vps".to_owned(),
                "remote-diff".to_owned(),
                "--view".to_owned(),
                "Review-diff".to_owned(),
            ])
        );
    }
}
