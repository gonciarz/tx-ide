//! `_artifact-menu` / `_artifact-pick` / `_artifact-go`: the prefix+A seam, ported from main's
//! `verbs/artifact_menu.rs`.
//!
//! The key fires INSIDE the nested session (the bind forwards it one level down while the pane
//! hosts a `tmux` client), so `#{session_name}` is the session's name and `#{client_name}` the
//! nested client whose screen is the hosting pane. In an agent session `_artifact-menu` opens a
//! popup over the pane running `_artifact-pick`: the artifacts the session touched, its parent,
//! its live children. The popup fits inside the pane, scrolling a long list; a pane too small
//! for any list gets it over the terminal instead. A pick is shown through tx-client's
//! [`Ui::show_session`], as the timeline's are: a row's key moves the cursor to it, then Enter
//! focuses the chosen view (else opens it from the pane prefix+A fired in), a lets the operator
//! pick the pane to attach it into, starting on that pane (attach-to); p nest-attaches it in a
//! full-screen popup, titled with its tags and owner.
//! In an artifact's view (a tx-client view bound to it) the key goes back to the controlling
//! session: the artifact's most recent live non-`user` toucher, else its creator, else the view's
//! parent agent; in another view, to its parent agent.

use std::fmt::Display;

use tx_client::remote::{
    RemoteAgentArtifacts, RemoteArtifactSummary, parse_remote_artifact_bound, proxy_session_name,
    remote_artifact_bound,
};
use tx_client::render::{
    DIM_FG_ANSI, FG_ANSI, LOCATION_W, RESET_FG, location_text, tag_ansi, tag_hex,
};
use tx_client::show::Show;
use tx_client::tmux::{SHOWS_OPTION, Ui, shell_quote};
use tx_client::views::{
    REMOTE_AGENT_OPTION, REMOTE_ARTIFACT_OWNER_OPTION, REMOTE_HOST_OPTION, View, ViewKind,
};
use tx_core::{Agent, AgentId, LlmEngineState, TxCore, VerbError, VerbIo};

use crate::artifact::{Artifact, Kind, USER_ACTOR};
use crate::kinds;
use crate::picker::{self, CHROME_ROWS, HINT, Item, row_label, visible_width};
use crate::render::{actor_label, updated_at};
use crate::service::ArtifactService;
use crate::tmux::{self as tm, DIM_FG_HEX};
use crate::views::{self, Opener, Shown};

const NAME_FLOOR: usize = 12;
const NAME_CEILING: usize = 40;
/// The `(k) ` choice key drawn at the row's left: `(1)` up to nine rows, `(M-a)` past that.
const DIGIT_LABEL_WIDTH: usize = 4;
const META_LABEL_WIDTH: usize = 6;
/// Popup border plus one column of padding each side.
const POPUP_FRAME: usize = 4;
/// The popup's top and bottom border.
const POPUP_BORDER_ROWS: usize = 2;
/// Assumed client size when tmux cannot report one.
const DEFAULT_SIZE: (usize, usize) = (120, 40);
const NAME_GAP: usize = 3;

pub const MENU_VERB: &str = "_artifact-menu";
pub const PICK_VERB: &str = "_artifact-pick";
pub const GO_VERB: &str = "_artifact-go";
/// Exit code returned by `--overlay` when the operator cancels with Esc/q without picking.
pub const CANCELLED_EXIT: i32 = 3;

/// What a row stands for, as `_artifact-go` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub kind: &'static str,
    pub id: String,
}

/// One picker line before layout: (n) NAME   LOCATION chips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub location: String,
    pub chips: Vec<String>,
}

/// The picker's sections for one session, in display order, with a target per row.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sections {
    pub sections: Vec<(&'static str, Vec<Row>)>,
    pub targets: Vec<Target>,
}

/// Pure: the ARTIFACTS the session touched (newest first; a kind other than document is the
/// row's first chip), its live PARENT, its live CHILDREN
/// (agents and unbound views; an artifact's view is a row under its artifact). `views` are the
/// tx-client views; `live` the running core records. `locate` gives a tmux session's LOCATION
/// cell, `name_of` a touch author's name.
pub fn sections(
    record: &Agent,
    touched: &[Artifact],
    live: &[Agent],
    views: &[View],
    locate: impl Fn(&str) -> String,
    name_of: impl Fn(&str) -> String,
) -> Sections {
    let mut touched: Vec<&Artifact> = touched.iter().collect();
    touched.sort_by(|a, b| updated_at(b).total_cmp(&updated_at(a)));
    let mut out = Sections::default();
    let mut rows = Vec::new();
    for artifact in touched {
        let bound_view = views
            .iter()
            .find(|view| view.bound.as_deref() == Some(artifact.id.as_str()))
            .map(|view| view.name.as_str());
        let mut chips = Vec::new();
        if !matches!(artifact.kind, Kind::Document { .. }) {
            chips.push(artifact.kind.name().to_owned());
        }
        for touch in artifact.history() {
            let author = name_of(&touch.session_id);
            if !chips.contains(&author) {
                chips.push(author);
            }
        }
        rows.push(Row {
            name: artifact.display_name().to_owned(),
            location: bound_view.map_or_else(|| "—".to_owned(), &locate),
            chips,
        });
        out.targets.push(Target {
            kind: "artifact",
            id: artifact.id.clone(),
        });
    }
    if !rows.is_empty() {
        out.sections.push(("ARTIFACTS", std::mem::take(&mut rows)));
    }
    let session_row = |session: &Agent| {
        (
            Row {
                name: session.name.clone(),
                location: locate(&session.name),
                chips: session.tags.clone(),
            },
            Target {
                kind: "session",
                id: session.id.to_string(),
            },
        )
    };
    let parent: Vec<(Row, Target)> = record
        .parent_id
        .as_ref()
        .and_then(|parent| live.iter().find(|candidate| &candidate.id == parent))
        .map(session_row)
        .into_iter()
        .collect();
    let child_agents = live
        .iter()
        .filter(|candidate| candidate.parent_id.as_ref() == Some(&record.id))
        .map(session_row);
    let child_views = views
        .iter()
        .filter(|view| view.parent_id.as_ref() == Some(&record.id) && view.bound.is_none())
        .map(|view| {
            (
                Row {
                    name: view.name.clone(),
                    location: locate(&view.name),
                    chips: view.tags.clone(),
                },
                Target {
                    kind: "view",
                    id: view.name.clone(),
                },
            )
        });
    let children: Vec<(Row, Target)> = child_agents.chain(child_views).collect();
    for (title, related) in [("PARENT", parent), ("CHILDREN", children)] {
        if related.is_empty() {
            continue;
        }
        let (section, targets): (Vec<Row>, Vec<Target>) = related.into_iter().unzip();
        out.targets.extend(targets);
        out.sections.push((title, section));
    }
    out
}

/// Pure: the picker sections for a remote agent, matching [`sections`] for local agents.
pub fn remote_sections(
    payload: &RemoteAgentArtifacts,
    views: &[View],
    locate: impl Fn(&str) -> String,
) -> Sections {
    let mut artifacts: Vec<&RemoteArtifactSummary> = payload.artifacts.iter().collect();
    artifacts.sort_by(|left, right| right.updated_at.total_cmp(&left.updated_at));
    let mut out = Sections::default();
    let mut rows = Vec::new();
    for artifact in artifacts {
        let bound_key = remote_artifact_bound(&payload.host, &artifact.id);
        let bound_view = views
            .iter()
            .find(|view| view.bound.as_deref() == Some(bound_key.as_str()))
            .map(|view| view.name.as_str());
        let mut chips = Vec::new();
        if artifact.kind != "document" {
            chips.push(artifact.kind.clone());
        }
        for author in &artifact.authors {
            if !chips.contains(author) {
                chips.push(author.clone());
            }
        }
        rows.push(Row {
            name: artifact.display_name().to_owned(),
            location: bound_view.map_or_else(|| "—".to_owned(), &locate),
            chips,
        });
        out.targets.push(Target {
            kind: "artifact",
            id: artifact.id.clone(),
        });
    }
    if !rows.is_empty() {
        out.sections.push(("ARTIFACTS", std::mem::take(&mut rows)));
    }
    let session_row = |session: &Agent| {
        let proxy = proxy_session_name(&payload.host, &session.name);
        (
            Row {
                name: session.name.clone(),
                location: locate(&proxy),
                chips: session.tags.clone(),
            },
            Target {
                kind: "session",
                id: session.name.clone(),
            },
        )
    };
    let parent: Vec<(Row, Target)> = payload
        .agent
        .parent_id
        .as_ref()
        .and_then(|parent| {
            payload
                .live_agents
                .iter()
                .find(|candidate| &candidate.id == parent)
        })
        .map(session_row)
        .into_iter()
        .collect();
    let children: Vec<(Row, Target)> = payload
        .live_agents
        .iter()
        .filter(|candidate| candidate.parent_id.as_ref() == Some(&payload.agent.id))
        .map(session_row)
        .collect();
    for (title, related) in [("PARENT", parent), ("CHILDREN", children)] {
        if related.is_empty() {
            continue;
        }
        let (section, targets): (Vec<Row>, Vec<Target>) = related.into_iter().unzip();
        out.targets.extend(targets);
        out.sections.push((title, section));
    }
    out
}

/// The picker's content laid out for a width; `targets` are per row.
struct Listing {
    title: String,
    header: String,
    items: Vec<Item>,
    targets: Vec<Target>,
}

pub struct Nav<'a> {
    pub core: &'a TxCore,
    pub ui: Ui,
    pub artifacts: ArtifactService,
    pub editor: &'a str,
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

impl Nav<'_> {
    /// How the status line names the key that opened the menu (`prefix+A`).
    fn label(&self) -> String {
        tx_core::keys::label(self.core, crate::PLUGIN_ID, "menu")
    }

    /// The record of the session the key fired in; `None` is reported on the status line.
    fn record(&self, session: &str, client: &str) -> Option<Agent> {
        let record = self
            .core
            .resolve(session)
            .and_then(|id| self.core.get_agent(&id))
            .ok();
        if record.is_none() {
            self.ui
                .display_status(client, &format!("{}: not a tx session", self.label()));
        }
        record
    }

    /// Running records, after a refresh so a vanished session does not show (best effort).
    fn live(&self) -> Vec<Agent> {
        self.core
            .refresh_all_records()
            .map(|(records, _)| {
                records
                    .into_iter()
                    .filter(|agent| agent.state != tx_core::LlmEngineState::Ended)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn views(&self) -> Result<Vec<View>, VerbError> {
        tx_client::views::list(&self.ui).map_err(failed)
    }

    fn name_of(&self, session_id: &str) -> String {
        let names = session_id
            .parse::<AgentId>()
            .ok()
            .and_then(|id| self.core.get_agent(&id).ok())
            .map(|session| (session_id.to_owned(), session.name))
            .into_iter()
            .collect();
        actor_label(session_id, &names)
    }

    pub fn menu(&self, session: &str, client: &str) -> Result<i32, VerbError> {
        if let Some(shown) = self.ui.session_option(session, SHOWS_OPTION)
            && shown != session
        {
            return self.menu(&shown, client);
        }
        if let Some(view) = tx_client::views::get(&self.ui, session).map_err(failed)? {
            if view.kind == ViewKind::Remote {
                let target = view.bound.clone().or_else(|| {
                    let host = self.ui.session_option(session, REMOTE_HOST_OPTION)?;
                    let agent = self.ui.session_option(session, REMOTE_AGENT_OPTION)?;
                    Some(format!("{host}:{agent}"))
                });
                let Some(target) = target else {
                    self.ui.display_status(
                        client,
                        &format!("{}: remote view is missing host/agent", self.label()),
                    );
                    return Ok(1);
                };
                return self.open_remote_popup(&target, client, None, &self.label());
            }
            if let Some(bound) = view.bound.as_deref()
                && parse_remote_artifact_bound(bound).is_some()
            {
                let owner = self
                    .ui
                    .session_option(session, REMOTE_ARTIFACT_OWNER_OPTION);
                return self.back_to_remote(client, owner);
            }
            let parent = view.parent_id.as_ref().map(ToString::to_string);
            let back = match &view.bound {
                Some(artifact_id) => self.controlling_of(artifact_id)?.or(parent),
                None => parent,
            };
            return self.back_to(client, back);
        }
        if let Ok(record) = self
            .core
            .resolve(session)
            .and_then(|id| self.core.get_agent(&id))
        {
            return self.open_popup(session, &record, client, None, &self.label());
        }
        if let Some((host, agent)) = tx_client::remote::resolve_target(self.core, session) {
            let target = format!("{host}:{agent}");
            return self.open_remote_popup(&target, client, None, &self.label());
        }
        self.ui
            .display_status(client, &format!("{}: not a tx session", self.label()));
        Ok(1)
    }

    /// `tx ui artifacts <agent> [--client <client>] [--pane <pane>] [--overlay] [--after-popup]`:
    /// opens the artifact menu for `<agent>` directly, rejecting views and unknown targets.
    /// With `overlay`, paints a centered modal on the current terminal (returning
    /// [`CANCELLED_EXIT`] on Esc/q so the caller stays open); otherwise opens a centered tmux
    /// popup on the outer terminal client.
    pub fn agent_menu(
        &self,
        io: &mut VerbIo<'_>,
        target: &str,
        client: Option<&str>,
        pane: Option<&str>,
        overlay: bool,
        after_popup: bool,
    ) -> Result<i32, VerbError> {
        let client = client
            .map(str::to_owned)
            .or_else(|| self.ui.display_message("#{client_name}", None));
        let local_record = self
            .core
            .resolve(target)
            .and_then(|id| self.core.get_agent(&id))
            .ok();
        let remote_target = if local_record.is_none() {
            tx_client::remote::resolve_target(self.core, target)
        } else {
            None
        };
        if local_record.is_none() && remote_target.is_none() {
            let message = format!("tx ui artifacts: '{target}' is not a tx agent");
            let _ = writeln!(io.stderr, "{message}");
            if let Some(client) = client.as_deref() {
                self.ui
                    .quiet(&["display-message", "-c", client, "-d", "4000", &message]);
            }
            return Ok(1);
        }
        let Some(client) = client else {
            let _ = writeln!(io.stderr, "tx ui artifacts: not inside tmux");
            return Ok(1);
        };
        let pane = tm::pane_hosting_client(&self.ui, &client)
            .or_else(|| pane.map(str::to_owned))
            .or_else(|| self.ui.current_pane_id());
        let outer_client = self
            .ui
            .outer_client(&client)
            .map(|(outer, _)| outer)
            .unwrap_or_else(|| client.clone());
        if let Some((host, agent)) = remote_target {
            let qualified = format!("{host}:{agent}");
            if overlay {
                return self.pick_remote_overlay(
                    io,
                    &qualified,
                    &outer_client,
                    pane.as_deref(),
                    after_popup,
                );
            }
            return self.open_remote_popup(
                &qualified,
                &outer_client,
                pane.as_deref(),
                "tx ui artifacts",
            );
        }
        let record = local_record.expect("checked local or remote above");
        if overlay {
            return self.pick_overlay(
                record.id.as_str(),
                &record,
                &outer_client,
                pane.as_deref(),
                after_popup,
            );
        }
        self.open_popup(
            record.id.as_str(),
            &record,
            &outer_client,
            pane.as_deref(),
            "tx ui artifacts",
        )
    }

    fn remote_agent_artifacts(&self, target: &str) -> Result<RemoteAgentArtifacts, String> {
        let (host, agent) = tx_client::remote::parse_target(target)?;
        tx_client::remote::ensure_artifact_watcher(self.core, host);
        if let Some(mirrored) =
            tx_client::remote::read_mirrored_agent_artifacts(self.core, host, agent)
        {
            tx_client::remote::trigger_artifacts_refresh(self.core, host, Some(agent));
            return Ok(mirrored);
        }
        tx_client::remote::sync_agent_artifacts(self.core, target)
    }

    fn pick_remote_overlay(
        &self,
        io: &mut VerbIo<'_>,
        target: &str,
        client: &str,
        pane: Option<&str>,
        after_popup: bool,
    ) -> Result<i32, VerbError> {
        let payload = match self.remote_agent_artifacts(target) {
            Ok(payload) => payload,
            Err(error) => {
                let _ = writeln!(io.stderr, "{error}");
                return Ok(1);
            }
        };
        let (_, columns) = tx_client::editor::Terminal::size();
        let listing = self.remote_listing(&payload, columns)?;
        let chosen = picker::pick_overlay(&payload.agent.name, &listing.header, &listing.items)
            .map_err(|error| failed(format!("picker: {error}")))?;
        let Some((show, index)) = chosen else {
            return Ok(CANCELLED_EXIT);
        };
        let picked = &listing.targets[index];
        let mut go_argv = vec![
            GO_VERB,
            target,
            client,
            show.name(),
            picked.kind,
            &picked.id,
        ];
        if let Some(pane) = pane {
            go_argv.push(pane);
        }
        let command = format!("{} || true", self.tx_command(&go_argv));
        if after_popup {
            self.ui.run_after_popup(client, &command).map_err(failed)?;
        } else {
            self.ui.run_shell_background(&command).map_err(failed)?;
        }
        Ok(0)
    }

    fn open_remote_popup(
        &self,
        target: &str,
        client: &str,
        pane: Option<&str>,
        prefix: &str,
    ) -> Result<i32, VerbError> {
        let payload = match self.remote_agent_artifacts(target) {
            Ok(payload) => payload,
            Err(error) => {
                self.ui
                    .display_status(client, &format!("{prefix}: {error}"));
                return Ok(1);
            }
        };
        let (popup_client, columns, rows) = self.popup_area(client);
        let listing = self.remote_listing(&payload, columns)?;
        self.display_listing_popup(
            target,
            client,
            pane,
            prefix,
            &popup_client,
            columns,
            rows,
            &listing,
        )
    }

    fn pick_overlay(
        &self,
        session: &str,
        record: &Agent,
        client: &str,
        pane: Option<&str>,
        after_popup: bool,
    ) -> Result<i32, VerbError> {
        let (_, columns) = tx_client::editor::Terminal::size();
        let listing = self.listing(record, columns)?;
        let chosen = picker::pick_overlay(&record.name, &listing.header, &listing.items)
            .map_err(|error| failed(format!("picker: {error}")))?;
        let Some((show, index)) = chosen else {
            return Ok(CANCELLED_EXIT);
        };
        let target = &listing.targets[index];
        let mut go_argv = vec![
            GO_VERB,
            session,
            client,
            show.name(),
            target.kind,
            &target.id,
        ];
        if let Some(pane) = pane {
            go_argv.push(pane);
        }
        let command = format!("{} || true", self.tx_command(&go_argv));
        if after_popup {
            self.ui.run_after_popup(client, &command).map_err(failed)?;
        } else {
            self.ui.run_shell_background(&command).map_err(failed)?;
        }
        Ok(0)
    }

    fn open_popup(
        &self,
        session: &str,
        record: &Agent,
        client: &str,
        pane: Option<&str>,
        prefix: &str,
    ) -> Result<i32, VerbError> {
        let (popup_client, columns, rows) = self.popup_area(client);
        let listing = self.listing(record, columns)?;
        self.display_listing_popup(
            session,
            client,
            pane,
            prefix,
            &popup_client,
            columns,
            rows,
            &listing,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn display_listing_popup(
        &self,
        session: &str,
        client: &str,
        pane: Option<&str>,
        prefix: &str,
        popup_client: &str,
        columns: usize,
        rows: usize,
        listing: &Listing,
    ) -> Result<i32, VerbError> {
        let content = listing
            .items
            .iter()
            .map(|item| visible_width(item.text()))
            .chain([visible_width(&listing.header), HINT.chars().count()])
            .max()
            .unwrap_or(0);
        let width = (content + POPUP_FRAME).min(columns);
        let height = (listing.items.len().max(1) + CHROME_ROWS + POPUP_BORDER_ROWS).min(rows);
        let mut pick_argv = vec![PICK_VERB, session, client];
        if let Some(pane) = pane {
            pick_argv.push(pane);
        }
        let shown = self.ui.display_popup(
            popup_client,
            &width.to_string(),
            &height.to_string(),
            &listing.title,
            &self.tx_command(&pick_argv),
        );
        if let Err(error) = shown {
            self.ui
                .display_status(client, &format!("{prefix}: {error}"));
            return Ok(1);
        }
        Ok(0)
    }

    /// The client the picker's popup goes on, with its columns and rows: `client`, whose screen
    /// is the pane prefix+A fired in, unless that pane cannot hold the header, one row and the
    /// hint inside a border; then the terminal it is shown on. `_artifact-pick` asks again, so
    /// both lay the list out for the same width.
    fn popup_area(&self, client: &str) -> (String, usize, usize) {
        let size = |client: &str| {
            self.ui
                .popup_area(client)
                .map(|area| (area.columns, area.rows))
                .unwrap_or(DEFAULT_SIZE)
        };
        let (columns, rows) = size(client);
        if rows > CHROME_ROWS + POPUP_BORDER_ROWS && columns >= HINT.chars().count() + POPUP_FRAME {
            return (client.to_owned(), columns, rows);
        }
        match self.ui.outer_client(client) {
            Some((outer, _)) => {
                let (columns, rows) = size(&outer);
                (outer, columns, rows)
            }
            None => (client.to_owned(), columns, rows),
        }
    }

    /// From a view: to the session it goes back to, or a notice when there is none.
    fn back_to(&self, client: &str, back: Option<String>) -> Result<i32, VerbError> {
        match back {
            Some(back) => self.go_back(client, &back),
            None => {
                self.ui
                    .display_status(client, &format!("{}: nothing to go back to", self.label()));
                Ok(1)
            }
        }
    }

    fn controlling_of(&self, artifact_id: &str) -> Result<Option<String>, VerbError> {
        self.artifacts
            .require(artifact_id)
            .map(|artifact| self.controlling_session(&artifact))
            .map_err(failed)
    }

    /// Inside the popup: run the list, then hand the choice to a background `_artifact-go` so the
    /// popup is gone before the view is shown.
    pub fn pick(&self, session: &str, client: &str, pane: Option<&str>) -> Result<i32, VerbError> {
        let (_, columns, _) = self.popup_area(client);
        let listing = if let Some((host, agent)) = tx_client::remote::split_target(session) {
            let payload = match tx_client::remote::read_mirrored_agent_artifacts(
                self.core, host, agent,
            ) {
                Some(cached) => cached,
                None => match tx_client::remote::sync_agent_artifacts(self.core, session) {
                    Ok(fetched) => fetched,
                    Err(error) => {
                        self.ui
                            .display_status(client, &format!("{}: {error}", self.label()));
                        return Ok(1);
                    }
                },
            };
            self.remote_listing(&payload, columns)?
        } else {
            let Some(record) = self.record(session, client) else {
                return Ok(1);
            };
            self.listing(&record, columns)?
        };
        let chosen = picker::pick(&listing.header, &listing.items)
            .map_err(|error| failed(format!("picker: {error}")))?;
        let Some((show, index)) = chosen else {
            return Ok(0);
        };
        let target = &listing.targets[index];
        let mut go_argv = vec![
            GO_VERB,
            session,
            client,
            show.name(),
            target.kind,
            &target.id,
        ];
        if let Some(pane) = pane {
            go_argv.push(pane);
        }
        let command = self.tx_command(&go_argv);
        self.ui
            .run_shell_background(&format!("{command} || true"))
            .map_err(failed)?;
        Ok(0)
    }

    /// The listing laid out for a popup on a client `columns` wide.
    fn listing(&self, record: &Agent, columns: usize) -> Result<Listing, VerbError> {
        let touched = self.artifacts.artifacts_for_session(record.id.as_str());
        let live = self.live();
        let views = self.views()?;
        let computed = sections(
            record,
            &touched,
            &live,
            &views,
            |name| location_text(&self.ui.attached_to(name)),
            |id| self.name_of(id),
        );
        Ok(layout_listing(format!(" {} ", record.name), computed, columns))
    }

    /// The remote agent's listing laid out for a popup on a client `columns` wide.
    fn remote_listing(
        &self,
        payload: &RemoteAgentArtifacts,
        columns: usize,
    ) -> Result<Listing, VerbError> {
        let views = self.views()?;
        let computed = remote_sections(payload, &views, |name| {
            location_text(&self.ui.attached_to(name))
        });
        Ok(layout_listing(
            format!(" {} ", payload.agent.name),
            computed,
            columns,
        ))
    }

    fn live_view(&self, artifact_id: &str) -> Result<Option<Shown>, VerbError> {
        views::live_view(&self.ui, artifact_id)
    }

    /// `<tx> <cli_arguments> argv…`, shell-quoted: `run-shell` and the popup run in the
    /// server's environment, which knows neither the directories nor the socket. It starts with
    /// `tx`, not with this program: tmux runs it later.
    fn tx_command(&self, argv: &[&str]) -> String {
        let mut words = vec![shell_quote(&tx_core::sdk::tx_bin().to_string_lossy())];
        words.extend(
            self.core
                .config()
                .cli_arguments()
                .iter()
                .map(|word| shell_quote(word)),
        );
        words.extend(argv.iter().map(|word| shell_quote(word)));
        words.join(" ")
    }

    pub fn go_artifact(
        &self,
        session: &str,
        client: &str,
        pane: Option<&str>,
        show: Show,
        artifact_id: &str,
    ) -> Result<i32, VerbError> {
        if let Some((host, agent)) = tx_client::remote::split_target(session) {
            return self.go_remote_artifact(host, agent, client, pane, show, artifact_id);
        }
        let Some(record) = self.record(session, client) else {
            return Ok(1);
        };
        let shown = match self.live_view(artifact_id)? {
            Some(shown) => shown,
            None if show == Show::Focus => return Ok(self.not_open(client, artifact_id)),
            None => {
                let artifact = self.artifacts.require(artifact_id).map_err(failed)?;
                if artifact.kind == Kind::Html {
                    let opened = self
                        .artifacts
                        .open_in_browser(&artifact, &record.id.to_string());
                    return Ok(self.browser_opened(client, opened));
                }
                if let Kind::Other { kind, .. } = &artifact.kind {
                    let Some(shown) =
                        self.open_by_convention(client, kind, artifact_id, &record.tags)?
                    else {
                        return Ok(1);
                    };
                    return self.show(session, client, pane, show, &shown);
                }
                let opener = Opener {
                    id: Some(record.id.clone()),
                    tags: record.tags.clone(),
                };
                views::open(
                    &self.ui,
                    &self.artifacts,
                    &artifact,
                    &opener,
                    None,
                    None,
                    self.editor,
                )?
                .into()
            }
        };
        self.show(session, client, pane, show, &shown)
    }

    fn go_remote_artifact(
        &self,
        host: &str,
        agent: &str,
        client: &str,
        pane: Option<&str>,
        show: Show,
        artifact_id: &str,
    ) -> Result<i32, VerbError> {
        let bound = remote_artifact_bound(host, artifact_id);
        tx_client::remote::ensure_artifact_watcher(self.core, host);
        let shown = match self.live_view(&bound)? {
            Some(shown) => {
                tx_client::remote::trigger_artifacts_refresh(self.core, host, Some(agent));
                shown
            }
            None if show == Show::Focus => return Ok(self.not_open(client, artifact_id)),
            None => {
                let fetched =
                    match tx_client::remote::read_mirrored_artifact(self.core, host, artifact_id) {
                        Some(mirrored) => {
                            tx_client::remote::trigger_artifacts_refresh(
                                self.core,
                                host,
                                Some(agent),
                            );
                            mirrored
                        }
                        None => match tx_client::remote::fetch_artifact(
                            self.core,
                            host,
                            artifact_id,
                            false,
                        ) {
                            Ok(fetched) => fetched,
                            Err(error) => {
                                self.ui
                                    .display_status(client, &format!("{}: {error}", self.label()));
                                return Ok(1);
                            }
                        },
                    };
                if fetched.kind == Kind::Html.name() {
                    let url = kinds::file_url(&fetched.local_path);
                    let opened = kinds::open_in_browser(&url).map(|()| url);
                    return Ok(self.browser_opened(client, opened));
                }
                let tags = self.remote_agent_tags(host, agent);
                views::open_remote(
                    self.core,
                    &self.ui,
                    host,
                    agent,
                    &fetched,
                    &tags,
                    self.editor,
                )?
                .into()
            }
        };
        self.show_with_owner(Some(agent), client, pane, show, &shown)
    }

    /// An html artifact has no view to show: report the URL the browser was given, or why the
    /// opener failed, on the client's status line.
    fn browser_opened(&self, client: &str, opened: Result<String, impl Display>) -> i32 {
        let (message, code) = match opened {
            Ok(url) => (format!("opened in the browser: {url}"), 0),
            Err(error) => (error.to_string(), 1),
        };
        self.ui
            .display_status(client, &format!("{}: {message}", self.label()));
        code
    }

    fn remote_agent_tags(&self, host: &str, agent: &str) -> Vec<String> {
        tx_client::remote::cached_agents(self.core)
            .into_iter()
            .find(|entry| entry.host == host && entry.agent.name == agent)
            .map(|entry| entry.agent.tags)
            .unwrap_or_default()
    }

    /// Open-by-convention, as `artifact open` does: runs `tx <kind> open <id> [--tag …]`
    /// in-process, then finds the view it bound to the artifact. A missing opener or a failed
    /// open goes to the client's status line (`None`).
    fn open_by_convention(
        &self,
        client: &str,
        kind: &str,
        artifact_id: &str,
        tags: &[String],
    ) -> Result<Option<Shown>, VerbError> {
        let Some(verb) = self.core.verb(kind) else {
            self.ui.display_status(
                client,
                &format!(
                    "{}: no opener for kind `{kind}` (expected verb `tx {kind} open`)",
                    self.label()
                ),
            );
            return Ok(None);
        };
        let mut argv = vec!["open".to_owned(), artifact_id.to_owned()];
        if !tags.is_empty() {
            argv.extend(["--tag".to_owned(), tags.join(",")]);
        }
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut io = VerbIo {
            stdin: &mut std::io::empty(),
            stdout: &mut stdout,
            stderr: &mut stderr,
        };
        let code = match verb.run(self.core, &mut io, &argv) {
            Ok(code) => code,
            Err(error) => {
                self.ui
                    .display_status(client, &format!("{}: {kind} open: {error}", self.label()));
                return Ok(None);
            }
        };
        if code != 0 {
            let reason = String::from_utf8_lossy(&stderr);
            self.ui.display_status(
                client,
                &format!("{}: {kind} open: {}", self.label(), reason.trim()),
            );
            return Ok(None);
        }
        self.live_view(artifact_id)
    }

    pub fn go_session(
        &self,
        session: &str,
        client: &str,
        pane: Option<&str>,
        show: Show,
        target_id: &str,
    ) -> Result<i32, VerbError> {
        if let Some((host, owner_agent)) = tx_client::remote::split_target(session) {
            let qualified = format!("{host}:{target_id}");
            if show == Show::Focus
                && let Err(reason) = self.ui.check_focus(client, &qualified)
            {
                return Ok(self.reported(client, &qualified, Err(reason)));
            }
            let proxy = match tx_client::remote::ensure_proxy(self.core, &self.ui, &qualified) {
                Ok(proxy) => proxy,
                Err(error) => {
                    self.ui
                        .display_status(client, &format!("{}: {error}", self.label()));
                    return Ok(1);
                }
            };
            let shown = Shown {
                name: proxy,
                tags: self.remote_agent_tags(host, target_id),
            };
            return self.show_with_owner(Some(owner_agent), client, pane, show, &shown);
        }
        let Some(target) = self.running(client, target_id) else {
            return Ok(1);
        };
        self.show(session, client, pane, show, &target.into())
    }

    pub fn go_view(
        &self,
        session: &str,
        client: &str,
        pane: Option<&str>,
        show: Show,
        name: &str,
    ) -> Result<i32, VerbError> {
        let Some(view) = tx_client::views::get(&self.ui, name).map_err(failed)? else {
            self.ui
                .display_status(client, &format!("{}: {name} has ended", self.label()));
            return Ok(1);
        };
        self.show(session, client, pane, show, &view.into())
    }

    /// The target record when it runs and its tmux session exists; otherwise reported.
    fn running(&self, client: &str, target_id: &str) -> Option<Agent> {
        let target = target_id
            .parse::<AgentId>()
            .ok()
            .and_then(|id| self.core.get_agent(&id).ok());
        let Some(target) = target else {
            self.ui.display_status(
                client,
                &format!("{}: session {target_id} not found", self.label()),
            );
            return None;
        };
        if target.state == LlmEngineState::Ended || !self.ui.has_session(&target.name) {
            self.ui.display_status(
                client,
                &format!("{}: {} has ended", self.label(), target.name),
            );
            return None;
        }
        Some(target)
    }

    /// The way back from a view: to the pane still showing the controlling session when this
    /// terminal can reach one, else attach it into the pane the firing client paints into.
    fn go_back(&self, client: &str, target_id: &str) -> Result<i32, VerbError> {
        let Some(target) = self.running(client, target_id) else {
            return Ok(1);
        };
        if self.ui.focus_session(client, &target.name).is_ok() {
            return Ok(0);
        }
        let Some(pane) = tm::pane_hosting_client(&self.ui, client) else {
            self.ui.display_status(
                client,
                &format!("{}: this session is not hosted in a pane", self.label()),
            );
            return Ok(1);
        };
        let outcome = self.ui.attach_into(&pane, &target.name);
        Ok(self.reported(client, &target.name, outcome))
    }

    /// The way back from a local remote-artifact view: focus or attach the remote agent proxy.
    fn back_to_remote(&self, client: &str, owner: Option<String>) -> Result<i32, VerbError> {
        let Some(owner) = owner else {
            self.ui
                .display_status(client, &format!("{}: nothing to go back to", self.label()));
            return Ok(1);
        };
        let proxy = match tx_client::remote::ensure_proxy(self.core, &self.ui, &owner) {
            Ok(proxy) => proxy,
            Err(error) => {
                self.ui
                    .display_status(client, &format!("{}: {error}", self.label()));
                return Ok(1);
            }
        };
        if self.ui.focus_session(client, &proxy).is_ok() {
            return Ok(0);
        }
        let Some(pane) = tm::pane_hosting_client(&self.ui, client) else {
            self.ui.display_status(
                client,
                &format!("{}: this session is not hosted in a pane", self.label()),
            );
            return Ok(1);
        };
        let outcome = self.ui.attach_into(&pane, &proxy);
        Ok(self.reported(client, &proxy, outcome))
    }

    /// Show `target` through tx-client: attach-to starts on `pane` (else the pane the firing
    /// client paints into); the popup is titled with the view's tags and the target agent.
    fn show(
        &self,
        session: &str,
        client: &str,
        pane: Option<&str>,
        show: Show,
        target: &Shown,
    ) -> Result<i32, VerbError> {
        let owner = self
            .core
            .resolve(session)
            .and_then(|id| self.core.get_agent(&id))
            .ok();
        self.show_with_owner(
            owner.as_ref().map(|agent| agent.name.as_str()),
            client,
            pane,
            show,
            target,
        )
    }

    fn show_with_owner(
        &self,
        owner_name: Option<&str>,
        client: &str,
        pane: Option<&str>,
        show: Show,
        target: &Shown,
    ) -> Result<i32, VerbError> {
        let outcome = match show {
            Show::Popup => {
                let title = popup_title(target, owner_name);
                self.ui.show_popup(client, &target.name, &title)
            }
            Show::Focus | Show::Open | Show::AttachTo => {
                let pane = pane
                    .map(str::to_owned)
                    .or_else(|| tm::pane_hosting_client(&self.ui, client));
                self.ui
                    .show_session(client, show, &target.name, pane.as_deref())
            }
        };
        Ok(self.reported(client, &target.name, outcome))
    }

    /// Focus never starts the artifact's view: says there is none.
    fn not_open(&self, client: &str, artifact_id: &str) -> i32 {
        self.reported(client, artifact_id, Err("not open (Enter opens it)".to_owned()))
    }

    /// 0, else the reason on `client`'s status line and 1.
    fn reported(&self, client: &str, name: &str, outcome: Result<(), String>) -> i32 {
        match outcome {
            Ok(()) => 0,
            Err(reason) => {
                self.ui
                    .display_status(client, &format!("{}: {name}: {reason}", self.label()));
                1
            }
        }
    }

    /// The artifact's most recent live non-`user` toucher, else its creator (`None` when the
    /// creator was the bare terminal).
    fn controlling_session(&self, artifact: &Artifact) -> Option<String> {
        let history = artifact.history();
        for touch in history.iter().rev() {
            if touch.session_id == USER_ACTOR {
                continue;
            }
            let running = touch
                .session_id
                .parse::<AgentId>()
                .ok()
                .and_then(|id| self.core.get_agent(&id).ok())
                .is_some_and(|session| session.state != LlmEngineState::Ended);
            if running {
                return Some(touch.session_id.clone());
            }
        }
        let creator = &history[0].session_id;
        (creator != USER_ACTOR).then(|| creator.clone())
    }
}

fn layout_listing(title: String, computed: Sections, columns: usize) -> Listing {
    let Sections { sections, targets } = computed;
    let all_rows: Vec<&Row> = sections.iter().flat_map(|(_, rows)| rows).collect();
    let layout = Layout::fit(&all_rows, columns.saturating_sub(POPUP_FRAME));
    let mut items = Vec::new();
    let mut index = 0;
    for (section_title, rows) in &sections {
        items.push(Item::Section((*section_title).to_owned()));
        for row in rows {
            items.push(Item::Row(row.render(index, &layout)));
            index += 1;
        }
    }
    Listing {
        title,
        header: layout.header(),
        items,
        targets,
    }
}

/// The popup's title: the view's name, its tags as chips, then `◂ owner`.
fn popup_title(view: &Shown, owner_name: Option<&str>) -> String {
    let mut title = format!(" {} ", view.name);
    for tag in &view.tags {
        title.push_str(&format!("#[fg={},nobold][{tag}]#[default] ", tag_hex(tag)));
    }
    if let Some(owner_name) = owner_name {
        title.push_str(&format!(
            "#[fg={DIM_FG_HEX},nobold]◂ {owner_name}#[default] "
        ));
    }
    title
}

impl Row {
    fn chips_width(&self) -> usize {
        self.chips.iter().map(|chip| chip.chars().count() + 3).sum()
    }

    /// The picker's SGR styling; chips past the layout's chip budget are dropped.
    fn render(&self, index: usize, layout: &Layout) -> String {
        let name = pad(&truncate(&self.name, layout.namew), layout.namew);
        let mut line = format!(
            "{DIM_FG_ANSI}{:<label_width$}{FG_ANSI}{name}{RESET_FG}   ",
            row_label(index),
            label_width = layout.label_width
        );
        if layout.location {
            line.push_str(&format!(
                "{DIM_FG_ANSI}{}{RESET_FG} ",
                pad(&self.location, LOCATION_W)
            ));
        }
        let mut used = 0;
        for chip in &self.chips {
            used += chip.chars().count() + 3;
            if used > layout.chips {
                break;
            }
            line.push_str(&format!(" {}[{chip}]{RESET_FG}", tag_ansi(chip)));
        }
        line
    }
}

/// Which picker columns fit: the number and NAME always, LOCATION when there is room, chips in
/// whatever is left.
struct Layout {
    label_width: usize,
    namew: usize,
    location: bool,
    chips: usize,
}

impl Layout {
    fn fit(rows: &[&Row], width: usize) -> Self {
        let longest = rows
            .iter()
            .map(|row| row.name.chars().count())
            .max()
            .unwrap_or(0);
        let chips_wanted = rows.iter().map(|row| row.chips_width()).max().unwrap_or(0);
        let label_width = if rows.len() > 9 {
            META_LABEL_WIDTH
        } else {
            DIGIT_LABEL_WIDTH
        };
        let fixed = label_width + NAME_GAP;
        let mut namew = longest.clamp(NAME_FLOOR, NAME_CEILING);
        let spare = |namew: usize| width.saturating_sub(namew + fixed);
        if spare(namew) < chips_wanted {
            namew = NAME_FLOOR.max(width.saturating_sub(fixed + chips_wanted).min(namew));
        }
        let mut left = spare(namew);
        let mut chips = chips_wanted.min(left);
        left -= chips;
        let location = left > LOCATION_W;
        if location {
            left -= LOCATION_W + 1;
        }
        chips += left;
        Self {
            label_width,
            namew,
            location,
            chips,
        }
    }

    fn header(&self) -> String {
        let mut line = format!(
            "{:<label_width$}{:<namew$}   ",
            "",
            "NAME",
            label_width = self.label_width,
            namew = self.namew
        );
        if self.location {
            line.push_str(&format!("{:<LOCATION_W$} ", "LOCATION"));
        }
        line.push_str(" TAGS");
        line
    }
}

fn pad(text: &str, width: usize) -> String {
    let fill = width.saturating_sub(text.chars().count());
    format!("{text}{}", " ".repeat(fill))
}

fn truncate(text: &str, width: usize) -> String {
    let mut characters: Vec<char> = text.chars().collect();
    if characters.len() <= width {
        return text.to_owned();
    }
    characters.truncate(width - 1);
    characters.push('…');
    characters.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn session(id: &str, name: &str, extra: Value) -> Agent {
        let mut record = json!({
            "version": 2, "id": id, "name": name, "engine": "claude", "working_directory": "/r",
            "roles": [], "state": "idle", "created_at": 1.0, "last_modified_at": 1.0,
            "archived_at": null, "tags": [], "parent_id": null,
        });
        for (key, value) in extra.as_object().unwrap() {
            record[key] = value.clone();
        }
        Agent::from_json(&record.to_string()).unwrap()
    }

    fn artifact(id: &str, title: &str, at: f64, authors: &[&str]) -> Artifact {
        let history: Vec<Value> = authors
            .iter()
            .enumerate()
            .map(|(rev, author)| json!({"session_id": author, "at": at, "rev": rev, "changes": null}))
            .collect();
        Artifact::from_value(&json!({
            "artifact_schema_version": 2, "id": id, "title": title, "filename": "f.md",
            "created_at": at, "group": null, "history": history,
        }))
        .unwrap()
    }

    fn view(name: &str, parent: Option<&str>, bound: Option<&str>) -> View {
        View {
            name: name.to_owned(),
            kind: tx_client::views::ViewKind::Editor,
            working_directory: "/r".into(),
            tags: vec!["t".to_owned()],
            parent_id: parent.map(|parent| parent.parse().unwrap()),
            bound: bound.map(str::to_owned),
            created_at: 1.0,
        }
    }

    #[test]
    fn the_listing_holds_what_the_session_touched_its_parent_and_its_children() {
        let record = session("a1", "agent", json!({"parent_id": "p1"}));
        let live = vec![
            record.clone(),
            session("p1", "boss", json!({"tags": ["x"]})),
            session("c1", "worker", json!({"parent_id": "a1"})),
        ];
        let views = [
            view("plan-md", Some("a1"), Some("art-new")),
            view("shell", Some("a1"), None),
            view("elsewhere", Some("p1"), None),
        ];
        let touched = [
            artifact("art-old", "Old", 10.0, &["a1"]),
            artifact("art-new", "New", 20.0, &["a1", "user", "a1"]),
            artifact("art-shut", "Shut", 5.0, &["a1"]),
        ];
        let out = sections(
            &record,
            &touched,
            &live,
            &views,
            |name| format!("at-{name}"),
            |id| id.to_owned(),
        );
        let titles: Vec<&str> = out.sections.iter().map(|(title, _)| *title).collect();
        assert_eq!(titles, ["ARTIFACTS", "PARENT", "CHILDREN"]);
        let artifacts = &out.sections[0].1;
        assert_eq!(artifacts[0].name, "New");
        assert_eq!(artifacts[0].location, "at-plan-md");
        assert_eq!(artifacts[0].chips, ["a1", "user"]);
        assert_eq!(artifacts[1].location, "—");
        assert_eq!(artifacts[2].location, "—");
        assert_eq!(out.sections[1].1[0].name, "boss");
        let children: Vec<&str> = out.sections[2].1.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            children,
            ["worker", "shell"],
            "bound views are not child rows"
        );
        assert_eq!(out.sections[2].1[1].chips, ["t"]);
        let kinds: Vec<(&str, &str)> = out
            .targets
            .iter()
            .map(|t| (t.kind, t.id.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("artifact", "art-new"),
                ("artifact", "art-old"),
                ("artifact", "art-shut"),
                ("session", "p1"),
                ("session", "c1"),
                ("view", "shell"),
            ]
        );
    }

    #[test]
    fn nothing_touched_and_no_relatives_is_empty() {
        let record = session("a1", "agent", json!({}));
        let out = sections(
            &record,
            &[],
            std::slice::from_ref(&record),
            &[],
            |_| String::new(),
            str::to_owned,
        );
        assert_eq!(out, Sections::default());
    }

    #[test]
    fn rows_fit_the_width() {
        let row = Row {
            name: "a-very-long-artifact-title-that-goes-on".into(),
            location: "home[1]".into(),
            chips: vec!["worker".into()],
        };
        let layout = Layout::fit(&[&row], 40);
        assert!(!layout.location);
        assert!(visible_width(&row.render(0, &layout)) <= 40);
        let wide = Layout::fit(&[&row], 120);
        assert!(wide.location);
        assert!(wide.header().contains("LOCATION"));
    }

    #[test]
    fn remote_sections_lists_artifacts_parent_and_children_with_proxy_locations() {
        let record = session("a1", "worker", json!({"parent_id": "p1"}));
        let payload = RemoteAgentArtifacts {
            host: "vps-wiktor".to_owned(),
            remote_tag: "remote:vps-wiktor".to_owned(),
            agent: record.clone(),
            artifacts: vec![
                RemoteArtifactSummary {
                    id: "art-doc".to_owned(),
                    kind: "document".to_owned(),
                    title: Some("Plan".to_owned()),
                    filename: "plan.md".to_owned(),
                    updated_at: 10.0,
                    archived: false,
                    authors: vec!["worker".to_owned()],
                },
                RemoteArtifactSummary {
                    id: "art-diff".to_owned(),
                    kind: "diff".to_owned(),
                    title: Some("Review".to_owned()),
                    filename: "diff.patch".to_owned(),
                    updated_at: 20.0,
                    archived: false,
                    authors: vec!["worker".to_owned(), "user".to_owned()],
                },
            ],
            live_agents: vec![
                record,
                session("p1", "boss", json!({"tags": ["core"]})),
                session("c1", "helper", json!({"parent_id": "a1"})),
            ],
        };
        let bound_diff = remote_artifact_bound("vps-wiktor", "art-diff");
        let views = [view("Review-diff", None, Some(&bound_diff))];
        let out = remote_sections(&payload, &views, |name| format!("at-{name}"));
        let titles: Vec<&str> = out.sections.iter().map(|(title, _)| *title).collect();
        assert_eq!(titles, ["ARTIFACTS", "PARENT", "CHILDREN"]);
        let artifacts = &out.sections[0].1;
        assert_eq!(artifacts[0].name, "Review");
        assert_eq!(artifacts[0].location, "at-Review-diff");
        assert_eq!(artifacts[0].chips, ["diff", "worker", "user"]);
        assert_eq!(artifacts[1].name, "Plan");
        assert_eq!(artifacts[1].location, "—");
        assert_eq!(artifacts[1].chips, ["worker"]);
        assert_eq!(out.sections[1].1[0].name, "boss");
        assert_eq!(out.sections[1].1[0].location, "at-boss@vps-wiktor");
        assert_eq!(out.sections[1].1[0].chips, ["core"]);
        assert_eq!(out.sections[2].1[0].name, "helper");
        assert_eq!(out.sections[2].1[0].location, "at-helper@vps-wiktor");
        let kinds: Vec<(&str, &str)> = out
            .targets
            .iter()
            .map(|target| (target.kind, target.id.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("artifact", "art-diff"),
                ("artifact", "art-doc"),
                ("session", "boss"),
                ("session", "helper"),
            ]
        );
    }
}
