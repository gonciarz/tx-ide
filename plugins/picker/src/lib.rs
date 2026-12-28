//! tx-core plugin `picker`: the fzf process picker (prefix+t). It lists the running agents and
//! other managed programs in one flat list, newest activity first, without the roles the
//! TAB panel hides. `_list` is its feed (fzf re-runs it to reload), `pick` is the interactive
//! loop with its vim normal and search modes. Enter attaches the pick where the picker was opened
//! ([`Ui::open_session`]); the other keys show it as other lists of agents do
//! ([`Ui::show_session`]): `f` focuses the pane showing it, `a` attaches it to a pane, `p` opens it in a popup.
//! `_picker-key`, `_roles`, `_toggle-hide` and `_roles-panel` serve the fzf binds. Port of main's `tx attach` without `--host`/`--all` and without the digit
//! picks. Publishes `keys/picker.tmux`.

mod picker_filter;
mod picker_keys;

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use tx_core::events::now;
use tx_core::{Agent, AgentId, Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

use tx_client::message::{MessageMode, Messenger, compose, compose_assistant};
use tx_client::render::{
    BOLD, LOCATION_W, PickerEntry, RESET, ROLE_W, Row, listed, picker_hostw,
    picker_namew_with_host, picker_rows_with_host, role_of,
};
use tx_client::show::Show;
use tx_client::stop;
use tx_client::theme::{Role, active};
use tx_client::tmux::{ListSnapshot, Ui};
use tx_client::views;

use picker_filter::{
    LOCAL_HOST, chips_line_with_hosts, hidden_hosts_path, hidden_path, panel_legend,
    panel_rows_with_hosts, read_hidden, read_hidden_hosts,
};
use picker_keys::{
    NORMAL_PROMPT, SEARCH_PROMPT, ignored_keys, normal_footer, search_footer, toggle_normal_keys,
};

pub const PLUGIN_ID: &str = "picker";

#[derive(Clone, Copy, Debug, Default)]
pub struct PickerPlugin;

impl Plugin for PickerPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        r.verb(Arc::new(List));
        r.verb(Arc::new(Pick));
        r.verb(Arc::new(PickerKey));
        r.verb(Arc::new(Roles));
        r.verb(Arc::new(ToggleHide));
        r.verb(Arc::new(RolesPanel));
        Ok(())
    }
}

const DEFAULT_NAMEW: i64 = 18;
const DEFAULT_COLS: i64 = 80;
const RETRY_PAUSE: Duration = Duration::from_millis(1200);

const PICK_USAGE: &str = "\
usage: tx pick [-f|--filter QUERY]
(--host and --all are not supported)
";

/// `NAMEW` as the picker exports it: ASCII digits only, else 18.
fn namew_from(raw: Option<&str>) -> i64 {
    raw.filter(|raw| !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(DEFAULT_NAMEW)
}

/// `HOSTW` as the picker exports it: ASCII digits only, else `None`.
fn hostw_from(raw: Option<&str>) -> Option<i64> {
    raw.filter(|raw| !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|raw| raw.parse().ok())
}

/// Hosts offered in the picker filter & HOST column: empty when no enabled remotes exist,
/// else `["local", <sorted remote hosts...>]`.
fn configured_hosts(core: &TxCore) -> Vec<String> {
    let mut remotes = BTreeSet::new();
    if tx_client::remote::available(core) {
        for (host_name, host) in &core.config().remotes {
            if host.enabled {
                remotes.insert(host_name.clone());
            }
        }
    }
    if remotes.is_empty() {
        return Vec::new();
    }
    let mut hosts = Vec::with_capacity(1 + remotes.len());
    hosts.push(LOCAL_HOST.to_owned());
    hosts.extend(remotes);
    hosts
}

/// Terminal width: the controlling tty, else `COLUMNS`, else 80.
pub fn detect_term_cols() -> i64 {
    tty_columns()
        .or_else(|| {
            std::env::var("COLUMNS")
                .ok()
                .and_then(|raw| raw.trim().parse().ok())
                .filter(|columns| *columns > 0)
        })
        .unwrap_or(DEFAULT_COLS)
}

fn tty_columns() -> Option<i64> {
    let tty = File::open("/dev/tty").ok()?;
    // SAFETY: TIOCGWINSZ fills a winsize we own; the fd is valid for the call.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let status = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
    (status == 0 && size.ws_col > 0).then_some(i64::from(size.ws_col))
}

/// Which binds of other plugins' verbs the picker offers: `t` and ctrl-t need `_edit-tag`, `d`
/// and `ctrl-y` need `kill`, `A` and alt-A need `ui` and `_artifact-menu`, `@` and `alt-@` need
/// `assistant`; without them those keys are ignored. `message_hint` is how the footer names the
/// message keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binds {
    pub edit_tag: bool,
    pub kill: bool,
    pub artifacts: bool,
    pub assistant: bool,
    pub message_hint: &'static str,
}

impl Binds {
    fn of(core: &TxCore) -> Self {
        Self {
            edit_tag: core.verb("_edit-tag").is_some(),
            kill: core.verb("kill").is_some(),
            artifacts: core.verb("ui").is_some() && core.verb("_artifact-menu").is_some(),
            assistant: core.verb("assistant").is_some(),
            message_hint: Messenger::from_core(core).key_hint(),
        }
    }
}

/// Shell for the fzf binds: whether the kill question is about the row under the cursor. The arm
/// file holds the armed target on line 1 and the formatted confirmation banner on line 2; it is
/// empty when disarmed. The notice file holds the target on line 1 and a formatted guard/error
/// line on line 2 so notices survive 1-second reloads on the same row and clear when moving away.
const IS_ARMED: &str = r#"{ IFS= read -r _a < "$TX_ARM_FILE"; [ -n "$_a" ] && [ "$_a" = {1} ]; }"#;
const DISARM: &str = r#": >"$TX_ARM_FILE"; : >"$TX_KILL_NOTICE_FILE""#;

/// The fzf argv, a port of main's `Attach::fzf_opts`: normal mode (`❯`) unless a query is
/// given, search mode (`/`) then. `{1}`, `{2}`, `$TX_ARM_FILE` and `$FZF_PORT` stay literal for
/// fzf and the shells it spawns; the file reaches them through the child's environment. Enter,
/// `f`, `a` and `p` (alt-f, alt-a and alt-p while searching, where they type) print the name of
/// their [`Choice`] ahead of the selection. `hidden` seeds the chips line.
///
/// Two command prefixes, each a program followed by the core's `cli_arguments()` (see
/// `own_command` and `tx_command`): `own` runs the picker's own verbs (the reload, the key
/// handler, the roles) as children of fzf, one process each; `tx` runs what belongs to other
/// plugins, `_edit-tag` and `kill`, through `tx`.
pub fn fzf_args(
    own: &str,
    tx: &str,
    client: &str,
    namew: i64,
    query: &str,
    hidden: &[&str],
    binds: Binds,
) -> Vec<String> {
    fzf_args_with_hosts(own, tx, client, namew, 0, query, hidden, &[], &[], binds)
}

#[allow(clippy::too_many_arguments)]
pub fn fzf_args_with_hosts(
    own: &str,
    tx: &str,
    client: &str,
    namew: i64,
    hostw: i64,
    query: &str,
    hidden: &[&str],
    available_hosts: &[String],
    hidden_hosts: &[String],
    binds: Binds,
) -> Vec<String> {
    let namew = namew.max(0) as usize;
    let hostw = hostw.max(0) as usize;
    let reload = format!("reload({own} _list)");
    let chips = r#"IFS= read -r _c < "$TX_CHIPS_FILE" && printf '%s\n' "$_c""#;
    let choose = |choice: Choice| format!("print({})+accept", choice.name());
    let message = |mode, searching| choose(Choice::Message { mode, searching });
    let header_cols = if hostw > 0 {
        format!(
            "{:<namew$}   {:<hostw$}  {:<LOCATION_W$} {:<7} {:<6} {:<ROLE_W$} TAGS",
            "NAME", "HOST", "LOCATION", "STARTED", "IDLE", "ROLE"
        )
    } else {
        format!(
            "{:<namew$}   {:<LOCATION_W$} {:<7} {:<6} {:<ROLE_W$} TAGS",
            "NAME", "LOCATION", "STARTED", "IDLE", "ROLE"
        )
    };
    let theme = active();
    let accent_ansi = theme.ansi_fg(Role::Accent);
    let fg_ansi = theme.ansi_fg(Role::Text);
    // The kill question (or refusal/error notice) while its row stays under the cursor; any other
    // row clears both and restores the focus line.
    let header_cmd = format!(
        "if {{ IFS= read -r _a && IFS= read -r _m; }} < \"$TX_ARM_FILE\" && [ -n \"$_a\" ] && [ \"$_a\" = {{1}} ]; then \
         printf '%s\\n' \"$_m\"; \
         else : >\"$TX_ARM_FILE\"; \
         if {{ IFS= read -r _n && IFS= read -r _m; }} < \"$TX_KILL_NOTICE_FILE\" && [ -n \"$_n\" ] && [ \"$_n\" = {{1}} ]; then \
         printf '%s\\n' \"$_m\"; \
         else : >\"$TX_KILL_NOTICE_FILE\"; \
         printf '{accent_ansi}{BOLD}%s{RESET} {fg_ansi}{BOLD}%s{RESET}\\n' {{1}} {{2}}; fi; fi; {chips}; \
         printf '%s' '{header_cols}'"
    );
    let unbind_normal = toggle_normal_keys("unbind");
    let (prompt, start_mode, footer) = if query.is_empty() {
        (
            NORMAL_PROMPT,
            String::new(),
            normal_footer(binds.message_hint),
        )
    } else {
        (
            SEARCH_PROMPT,
            format!("+{unbind_normal}"),
            search_footer(binds.message_hint),
        )
    };
    let enter_search = format!(
        "change-prompt({SEARCH_PROMPT})+{unbind_normal}+execute-silent({DISARM})+transform-header({header_cmd})+change-footer:{}",
        search_footer(binds.message_hint)
    );
    let mut args: Vec<String> = [
        "fzf".to_owned(),
        "--exact".to_owned(),
        "--ansi".to_owned(),
        format!("--prompt={prompt}"),
        "--height=100%".to_owned(),
        "--reverse".to_owned(),
        "--no-clear".to_owned(),
        "--print-query".to_owned(),
        "--delimiter=\t".to_owned(),
        "--with-nth=5..".to_owned(),
        "--listen".to_owned(),
        "--track".to_owned(),
        "--with-shell=sh -c".to_owned(),
        theme.fzf_color_arg(false),
        format!(
            "--header={}\n{header_cols}",
            chips_line_with_hosts(hidden, available_hosts, hidden_hosts)
        ),
        format!("--footer={footer}"),
        format!("--query={query}"),
        format!(
            "--bind=start:execute-silent(( while sleep 1; do \
             curl -fsS -XPOST \"localhost:$FZF_PORT\" -d \"{reload}\" >/dev/null 2>&1 || exit 0; \
             done ) &){start_mode}"
        ),
        format!("--bind=ctrl-r:{reload}"),
        format!("--bind=r:{reload}"),
        format!("--bind=enter:{}", choose(Choice::Attach)),
        format!("--bind=f:{}", choose(Choice::Show(Show::Focus))),
        format!("--bind=alt-f:{}", choose(Choice::Show(Show::Focus))),
        format!("--bind=a:{}", choose(Choice::Show(Show::AttachTo))),
        format!("--bind=alt-a:{}", choose(Choice::Show(Show::AttachTo))),
        format!("--bind=p:{}", choose(Choice::Show(Show::Popup))),
        format!("--bind=alt-p:{}", choose(Choice::Show(Show::Popup))),
        format!("--bind=m:{}", message(MessageMode::Text, false)),
        format!("--bind=alt-m:{}", message(MessageMode::Text, true)),
        format!("--bind=M:{}", message(MessageMode::Voice, false)),
        format!("--bind=alt-M:{}", message(MessageMode::Voice, true)),
        // A reload can put another row under the cursor. Every fzf fires `result` after one, but
        // only 0.74.5 and later fire `focus` too.
        format!("--bind=focus,result:transform-header({header_cmd})"),
        // The roles panel runs in the picker's own terminal (fzf hands it over for the
        // duration): a tmux popup cannot nest inside the prefix+t picker popup.
        format!("--bind=tab:execute({own} _roles-panel)+{reload}+transform-header({header_cmd})"),
        format!(
            "--bind=click-header:execute-silent({own} _toggle-hide --click \"$FZF_CLICK_HEADER_COLUMN\" \"$FZF_CLICK_HEADER_WORD\")+{reload}+transform-header({header_cmd})"
        ),
    ]
    .into();
    if binds.assistant {
        args.push(format!(
            "--bind=@:{}",
            choose(Choice::Assistant { searching: false })
        ));
        args.push(format!(
            "--bind=alt-@:{}",
            choose(Choice::Assistant { searching: true })
        ));
    } else {
        args.push("--bind=@:ignore".to_owned());
    }
    if binds.artifacts {
        args.push(format!(
            "--bind=A:{}",
            choose(Choice::Artifacts { searching: false })
        ));
        args.push(format!(
            "--bind=alt-A:{}",
            choose(Choice::Artifacts { searching: true })
        ));
    } else {
        args.push("--bind=A:ignore".to_owned());
    }
    if binds.edit_tag {
        let edit_tag_bind =
            format!("execute({tx} ui _popup '{client}' 60% 4 C tag _edit-tag {{1}})+{reload}");
        args.push(format!("--bind=ctrl-t:{edit_tag_bind}"));
        args.push(format!("--bind=t:{edit_tag_bind}"));
    } else {
        args.push("--bind=t:ignore".to_owned());
    }
    if binds.kill {
        args.push(format!(
            "--bind=d:execute-silent({own} _picker-key arm {{1}})+transform-header({header_cmd})"
        ));
        // fzf runs the binds for pasted text too, so what confirms is a control character, which
        // text does not hold.
        args.push(format!(
            "--bind=ctrl-y:execute-silent({IS_ARMED} && {own} _picker-key confirm {{1}}; : >\"$TX_ARM_FILE\")+{reload}+transform-header({header_cmd})"
        ));
    } else {
        args.push("--bind=d:ignore,ctrl-y:ignore".to_owned());
    }
    args.extend([
        format!("--bind=n:execute-silent({DISARM})+transform-header({header_cmd})"),
        "--bind=j:down,k:up,g:first,G:last,q:abort".to_owned(),
        "--bind=ctrl-d:half-page-down,ctrl-u:half-page-up".to_owned(),
        format!("--bind=/:{enter_search}"),
        format!("--bind=i:{enter_search}"),
        format!("--bind=esc:transform({own} _picker-key esc)"),
    ]);
    args.extend(
        ignored_keys()
            .iter()
            .map(|key| format!("--bind={key}:ignore")),
    );
    args
}

/// What the picker lists: reconciled with tmux and with the views whose agent is gone closed,
/// the running agents and programs, less the hidden roles and hosts.
struct Listing {
    agents: Vec<Agent>,
    /// With the targets and attachments of the same moment.
    tmux: ListSnapshot,
    hidden: Vec<&'static str>,
    available_hosts: Vec<String>,
    hidden_hosts: Vec<String>,
}

impl Listing {
    fn gather(core: &TxCore, ui: &Ui) -> Result<Self, VerbError> {
        let (records, _) = core.refresh_all_records()?;
        let mut tmux = snapshot_without_orphans(core, ui, &records)?;
        tx_client::remote::trigger_refresh(core);
        let remote_entries = tx_client::remote::cached_agents(core);
        let mut available_hosts = configured_hosts(core);
        if !remote_entries.is_empty() {
            let mut host_set: BTreeSet<String> = available_hosts
                .iter()
                .filter(|host| host.as_str() != LOCAL_HOST)
                .cloned()
                .collect();
            for entry in &remote_entries {
                host_set.insert(entry.host.clone());
            }
            available_hosts.clear();
            available_hosts.push(LOCAL_HOST.to_owned());
            available_hosts.extend(host_set);
        }
        let remote_targets: HashSet<String> = remote_entries
            .iter()
            .map(|entry| entry.target.clone())
            .collect();
        let mut agents: Vec<Agent> = records
            .into_iter()
            .filter(|agent| agent.state != tx_core::LlmEngineState::Ended)
            .collect();
        agents.extend(
            remote_entries
                .into_iter()
                .filter(|entry| entry.agent.state != tx_core::LlmEngineState::Ended)
                .map(|entry| entry.to_display_agent()),
        );
        tmux.views.retain(|view| {
            !(view.kind == views::ViewKind::Remote
                && view
                    .bound
                    .as_deref()
                    .is_some_and(|bound| remote_targets.contains(bound)))
        });
        let hidden = read_hidden(&hidden_path(core)).map_err(hidden_failed)?;
        let hidden_hosts = read_hidden_hosts(&hidden_hosts_path(core)).map_err(hidden_failed)?;
        Ok(Listing {
            agents,
            tmux,
            hidden,
            available_hosts,
            hidden_hosts,
        })
    }

    fn entries(&self) -> impl Iterator<Item = PickerEntry<'_>> {
        self.agents
            .iter()
            .map(PickerEntry::Agent)
            .chain(self.tmux.views.iter().map(PickerEntry::View))
            .filter(|entry| {
                listed(*entry)
                    && !self.hidden.contains(&role_of(*entry))
                    && (self.available_hosts.is_empty()
                        || !self
                            .hidden_hosts
                            .iter()
                            .any(|hidden| hidden == entry.host()))
            })
    }

    /// The widest NAME cell (bare display name, without `<host>:` prefix).
    fn longest_name(&self) -> i64 {
        self.entries()
            .map(|entry| entry.display_name().chars().count() as i64)
            .max()
            .unwrap_or(0)
    }

    /// Width of the optional `HOST` column (`0` when no remotes are active).
    fn hostw(&self) -> i64 {
        if self.available_hosts.is_empty() {
            return 0;
        }
        let longest = self
            .available_hosts
            .iter()
            .map(|host| host.chars().count() as i64)
            .max()
            .unwrap_or(0);
        picker_hostw(longest)
    }

    /// The picker feed, newline-terminated.
    fn feed(&self, namew: i64, hostw: i64) -> String {
        let rows: Vec<Row<'_>> = self
            .entries()
            .map(|entry| {
                let tmux_name = tx_client::remote::split_target(entry.name())
                    .map(|(host, agent)| tx_client::remote::proxy_session_name(host, agent));
                let lookup = tmux_name.as_deref().unwrap_or(entry.name());
                Row {
                    entry,
                    target: self.tmux.targets.get(lookup).map_or("", String::as_str),
                    attached: self
                        .tmux
                        .attachments
                        .iter()
                        .find(|(name, _)| name == lookup)
                        .map_or(&[][..], |(_, locations)| locations.as_slice()),
                }
            })
            .collect();
        format!("{}\n", picker_rows_with_host(&rows, namew, hostw, now()))
    }
}

/// What tmux holds, once the programs whose agent is gone are closed. `records`, just
/// refreshed, only say which to suspect: an agent and its program can both have started since,
/// so core confirms each before it is closed.
fn snapshot_without_orphans(
    core: &TxCore,
    ui: &Ui,
    records: &[Agent],
) -> Result<ListSnapshot, VerbError> {
    let running: HashSet<&AgentId> = records
        .iter()
        .filter(|agent| agent.state != tx_core::LlmEngineState::Ended)
        .map(|agent| &agent.id)
        .collect();
    let snapshot = ui.list_snapshot().map_err(ui_failed)?;
    let suspects = snapshot.views.iter().filter(|view| {
        view.parent_id
            .as_ref()
            .is_some_and(|parent| !running.contains(parent))
    });
    let closed = views::close_orphans_among(ui, core, suspects).map_err(ui_failed)?;
    if closed.is_empty() {
        Ok(snapshot)
    } else {
        // Closing also ends what the program's panes showed: read again.
        ui.list_snapshot().map_err(ui_failed)
    }
}

pub struct List;

impl Verb for List {
    fn name(&self) -> &'static str {
        "_list"
    }

    fn usage(&self) -> &'static str {
        "_list   picker feed (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
        let namew = namew_from(std::env::var("NAMEW").ok().as_deref());
        let ui = Ui::from_core(core);
        let listing = Listing::gather(core, &ui)?;
        let hostw =
            hostw_from(std::env::var("HOSTW").ok().as_deref()).unwrap_or_else(|| listing.hostw());
        let text = listing.feed(namew, hostw);
        io.stdout
            .write_all(text.as_bytes())
            .map_err(|e| VerbError::Failed(format!("write: {e}")))?;
        Ok(0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PickOptions {
    query: String,
    client: Option<String>,
    pane: Option<String>,
}

/// `None` is a usage error; else the parsed query and optional firing client/pane.
fn parse_pick(argv: &[String]) -> Option<PickOptions> {
    let mut options = PickOptions::default();
    let mut index = 0;
    while index < argv.len() {
        let value = argv.get(index + 1)?;
        match argv[index].as_str() {
            "-f" | "--filter" => options.query = value.clone(),
            "--client" => options.client = Some(value.clone()),
            "--pane" => options.pane = Some(value.clone()),
            _ => return None,
        }
        index += 2;
    }
    Some(options)
}

pub struct Pick;

impl Verb for Pick {
    fn name(&self) -> &'static str {
        "pick"
    }

    fn usage(&self) -> &'static str {
        "pick [-f QUERY]   fzf process picker (prefix+t)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let Some(options) = parse_pick(argv) else {
            let _ = write!(io.stderr, "{PICK_USAGE}");
            return Ok(2);
        };
        let ui = Ui::from_core(core);
        let mut initial_listing = Some(Listing::gather(core, &ui)?);
        let hostw = initial_listing.as_ref().map_or(0, Listing::hostw);
        let namew = picker_namew_with_host(
            detect_term_cols(),
            initial_listing.as_ref().map_or(0, Listing::longest_name),
            hostw,
        );
        // The two-press kill's arm/notice files and cached role-chips header line; removed on drop.
        let arm_file = tempfile::Builder::new()
            .prefix("tx-kill-arm.")
            .rand_bytes(8)
            .tempfile()
            .map_err(|error| VerbError::Failed(format!("arm file: {error}")))?
            .into_temp_path();
        let kill_notice_file = tempfile::Builder::new()
            .prefix("tx-kill-notice.")
            .rand_bytes(8)
            .tempfile()
            .map_err(|error| VerbError::Failed(format!("kill notice file: {error}")))?
            .into_temp_path();
        let chips_file = tempfile::Builder::new()
            .prefix("tx-picker-chips.")
            .rand_bytes(8)
            .tempfile()
            .map_err(|error| VerbError::Failed(format!("chips file: {error}")))?
            .into_temp_path();
        let own = own_command(core)?;
        let tx = tx_command(core);
        let binds = Binds::of(core);
        let client = options
            .client
            .filter(|value| !value.is_empty())
            .or_else(|| ui.display_message("#{client_name}", None))
            .unwrap_or_default();
        let pane = options
            .pane
            .filter(|value| !value.is_empty())
            .or_else(|| ui.current_pane_id());
        let mut query = options.query;
        let mut start_in_search = !query.is_empty();
        let mut focus_target: Option<String> = None;
        let mut status_banner: Option<String> = None;
        loop {
            let listing = match initial_listing.take() {
                Some(listing) => listing,
                None => Listing::gather(core, &ui)?,
            };
            let hidden = &listing.hidden;
            let available_hosts = &listing.available_hosts;
            let hidden_hosts = &listing.hidden_hosts;
            let _ = std::fs::write(
                &chips_file,
                format!(
                    "{}\n",
                    chips_line_with_hosts(hidden, available_hosts, hidden_hosts)
                ),
            );
            // A question or notice left open when fzf closed is not shown again.
            let _ = std::fs::write(&arm_file, "");
            let _ = std::fs::write(&kill_notice_file, "");
            let text = listing.feed(namew, hostw);
            let mut args = fzf_args_with_hosts(
                &own,
                &tx,
                &client,
                namew,
                hostw,
                &query,
                hidden,
                available_hosts,
                hidden_hosts,
                binds,
            );
            let mut load_actions = Vec::new();
            if start_in_search && query.is_empty() {
                load_actions.push(format!(
                    "change-prompt({SEARCH_PROMPT})+{}+change-footer({})",
                    toggle_normal_keys("unbind"),
                    search_footer(binds.message_hint)
                ));
            }
            if let Some(target) = focus_target.take()
                && let Some(index) = text
                    .lines()
                    .position(|line| line.split('\t').next() == Some(target.as_str()))
            {
                load_actions.push(format!("pos({})", index + 1));
            }
            if let Some(banner) = status_banner.take() {
                load_actions.push("unbind(load)".to_owned());
                // In the footer: the cursor landing on its row redraws the header.
                let keys = if start_in_search {
                    search_footer(binds.message_hint)
                } else {
                    normal_footer(binds.message_hint)
                };
                load_actions.push(format!("change-footer:{banner}\n{keys}"));
            } else if !load_actions.is_empty() {
                load_actions.push("unbind(load)".to_owned());
            }
            if !load_actions.is_empty() {
                args.push(format!("--bind=load:{}", load_actions.join("+")));
            }
            let Some(output) = select(
                &args,
                namew,
                hostw,
                &arm_file,
                &kill_notice_file,
                &chips_file,
                &text,
            )?
            else {
                if !ui.inside() {
                    print!("\x1b[2J\x1b[H");
                    let _ = std::io::stdout().flush();
                }
                return Ok(0);
            };
            let (returned_query, choice, selection) = split_pick(&output);
            if let Choice::Assistant { searching } = choice {
                let selected = (!selection.trim().is_empty())
                    .then(|| selection.split('\t').next().unwrap_or_default())
                    .filter(|name| !name.is_empty());
                query = returned_query.to_owned();
                start_in_search = searching || !query.is_empty();
                focus_target = selected.map(str::to_owned);
                status_banner = match compose_assistant(core, selected) {
                    Ok(Some(confirmation)) => Some(format!(
                        "{}{BOLD} {confirmation}{RESET}",
                        active().ansi_fg(Role::Working)
                    )),
                    Ok(None) => None,
                    Err(reason) => Some(format!(
                        "{}{BOLD} {}  {reason}{RESET}",
                        active().ansi_fg(Role::Signal),
                        active().glyphs.needs_you
                    )),
                };
                continue;
            }
            // A pick on an empty list prints only the query and choice lines: nothing picked.
            if selection.trim().is_empty() {
                return Ok(0);
            }
            let name = selection.split('\t').next().unwrap_or_default();
            if let Choice::Message { mode, searching } = choice {
                query = returned_query.to_owned();
                start_in_search = searching || !query.is_empty();
                focus_target = Some(name.to_owned());
                status_banner = match compose(core, name, mode) {
                    Ok(Some(confirmation)) => Some(format!(
                        "{}{BOLD} {confirmation}{RESET}",
                        active().ansi_fg(Role::Working)
                    )),
                    Ok(None) => None,
                    Err(reason) => Some(format!(
                        "{}{BOLD} {}  {reason}{RESET}",
                        active().ansi_fg(Role::Signal),
                        active().glyphs.needs_you
                    )),
                };
                continue;
            }
            if let Choice::Artifacts { searching } = choice {
                query = returned_query.to_owned();
                start_in_search = searching || !query.is_empty();
                focus_target = Some(name.to_owned());
                let artifact_target = match core.resolve(name) {
                    Ok(agent_id) => Some(agent_id.to_string()),
                    Err(_) if tx_client::remote::split_target(name).is_some() => {
                        Some(name.to_owned())
                    }
                    Err(_) => None,
                };
                match artifact_target {
                    Some(target) => {
                        if !ui.inside() {
                            status_banner = Some(format!(
                                "{}{BOLD} {}  not inside tmux{RESET}",
                                active().ansi_fg(Role::Signal),
                                active().glyphs.needs_you
                            ));
                            continue;
                        }
                        match run_artifacts_overlay(core, &client, pane.as_deref(), &target) {
                            Ok(true) => {
                                drop(arm_file);
                                return Ok(0);
                            }
                            Ok(false) => continue,
                            Err(reason) => {
                                status_banner = Some(format!(
                                    "{}{BOLD} {}  {reason}{RESET}",
                                    active().ansi_fg(Role::Signal),
                                    active().glyphs.needs_you
                                ));
                                continue;
                            }
                        }
                    }
                    None => {
                        status_banner = Some(format!(
                            "{}{BOLD} {}  {name} is not an agent{RESET}",
                            active().ansi_fg(Role::Signal),
                            active().glyphs.needs_you
                        ));
                        continue;
                    }
                }
            }
            if choice == Choice::Show(Show::Focus)
                && ui.inside()
                && let Err(reason) = ui.check_focus(&client, name)
            {
                query = returned_query.to_owned();
                start_in_search = !query.is_empty();
                focus_target = Some(name.to_owned());
                status_banner = Some(format!(
                    "{}{BOLD} {}  {name}: {reason} (enter opens it here){RESET}",
                    active().ansi_fg(Role::Signal),
                    active().glyphs.needs_you
                ));
                continue;
            }
            let session_name = if tx_client::remote::split_target(name).is_some() {
                match tx_client::remote::ensure_proxy(core, &ui, name) {
                    Ok(proxy_session) => proxy_session,
                    Err(reason) => {
                        query = returned_query.to_owned();
                        focus_target = Some(name.to_owned());
                        status_banner = Some(format!(
                            "{}{BOLD} {}  {reason}{RESET}",
                            active().ansi_fg(Role::Signal),
                            active().glyphs.needs_you
                        ));
                        continue;
                    }
                }
            } else {
                if !ui.has_session(name) {
                    eprintln!("tx: session '{name}' does not exist");
                    std::thread::sleep(RETRY_PAUSE);
                    continue;
                }
                name.to_owned()
            };
            drop(arm_file);
            return show_pick(&ui, &client, pane.as_deref(), choice, &session_name);
        }
    }
}

/// What a pick does: Enter attaches it where the picker was opened, `m`/`alt-m` opens the bottom
/// message drawer, `M`/`alt-M` opens it dictating, `@`/`alt-@` asks `tx-assistant` about the
/// highlighted session, `A`/`alt-A` opens its artifacts popup, and the other keys show it as other
/// lists of agents do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Attach,
    Show(Show),
    Message { mode: MessageMode, searching: bool },
    Assistant { searching: bool },
    Artifacts { searching: bool },
}

impl Choice {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "attach" => Some(Self::Attach),
            "message" => Some(Self::Message {
                mode: MessageMode::Text,
                searching: false,
            }),
            "message-search" => Some(Self::Message {
                mode: MessageMode::Text,
                searching: true,
            }),
            "voice-message" => Some(Self::Message {
                mode: MessageMode::Voice,
                searching: false,
            }),
            "voice-message-search" => Some(Self::Message {
                mode: MessageMode::Voice,
                searching: true,
            }),
            "assistant" => Some(Self::Assistant { searching: false }),
            "assistant-search" => Some(Self::Assistant { searching: true }),
            "artifacts" => Some(Self::Artifacts { searching: false }),
            "artifacts-search" => Some(Self::Artifacts { searching: true }),
            _ => Show::parse(text).map(Self::Show),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Attach => "attach",
            Self::Show(show) => show.name(),
            Self::Message { mode, searching } => match (mode, searching) {
                (MessageMode::Text, false) => "message",
                (MessageMode::Text, true) => "message-search",
                (MessageMode::Voice, false) => "voice-message",
                (MessageMode::Voice, true) => "voice-message-search",
            },
            Self::Assistant { searching: false } => "assistant",
            Self::Assistant { searching: true } => "assistant-search",
            Self::Artifacts { searching: false } => "artifacts",
            Self::Artifacts { searching: true } => "artifacts-search",
        }
    }
}

/// fzf's output with `--print-query`: query line, then choice line, then selection.
fn split_pick(output: &str) -> (&str, Choice, &str) {
    let (query, rest) = output.split_once('\n').unwrap_or(("", output));
    let (choice, selection) = split_choice(rest);
    (query, choice, selection)
}

/// fzf's output: the choice line ahead of the selection. `--filter` (the tests) prints the
/// selection alone, an attach.
fn split_choice(output: &str) -> (Choice, &str) {
    let (first, rest) = output.split_once('\n').unwrap_or((output, ""));
    match Choice::parse(first) {
        Some(choice) => (choice, rest),
        None => (Choice::Attach, output),
    }
}

/// Shows the pick on the terminal this picker runs on, from the pane it was opened in; outside
/// tmux this terminal attaches it.
fn show_pick(
    ui: &Ui,
    client: &str,
    pane: Option<&str>,
    choice: Choice,
    name: &str,
) -> Result<i32, VerbError> {
    if !ui.inside() {
        let _ = std::io::stdout().flush();
        return Err(ui_failed(ui.attach_exec(&format!("={name}"))));
    }
    let shown = match choice {
        Choice::Attach => ui.open_session(client, name, pane),
        Choice::Show(show) => ui.show_session(client, show, name, pane),
        Choice::Message { .. } | Choice::Assistant { .. } | Choice::Artifacts { .. } => {
            unreachable!("message, assistant and artifacts choices are handled in Pick")
        }
    };
    match shown {
        Ok(()) => Ok(0),
        Err(reason) => {
            ui.display_status(client, &format!("prefix+t: {name}: {reason}"));
            Ok(1)
        }
    }
}

/// Runs `tx ui artifacts --overlay --after-popup` centered over the picker.
/// Returns `Ok(true)` when the operator picked an entry (closing the picker), `Ok(false)` when
/// cancelled with Esc/q (returning to the picker), or `Err` with the reason on failure.
fn run_artifacts_overlay(
    core: &TxCore,
    client: &str,
    pane: Option<&str>,
    agent_id: &str,
) -> Result<bool, String> {
    if client.is_empty() {
        return Err("not inside tmux".to_owned());
    }
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command
        .args(core.config().cli_arguments())
        .args([
            "ui",
            "artifacts",
            agent_id,
            "--overlay",
            "--after-popup",
            "--client",
            client,
        ])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
    if let Some(pane) = pane {
        command.args(["--pane", pane]);
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let mut stderr = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut stderr);
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    match status.code() {
        Some(0) => Ok(true),
        Some(3) => Ok(false),
        _ => Err(String::from_utf8_lossy(&stderr)
            .lines()
            .rfind(|line| !line.trim().is_empty())
            .unwrap_or("failed")
            .to_owned()),
    }
}

/// Run fzf once over `feed`; `None` on abort or an empty selection.
fn select(
    args: &[String],
    namew: i64,
    hostw: i64,
    arm_file: &Path,
    kill_notice_file: &Path,
    chips_file: &Path,
    feed: &str,
) -> Result<Option<String>, VerbError> {
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .env("NAMEW", namew.to_string())
        .env("HOSTW", hostw.to_string())
        .env("TX_ARM_FILE", arm_file)
        .env("TX_KILL_NOTICE_FILE", kill_notice_file)
        .env("TX_CHIPS_FILE", chips_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| VerbError::Failed(format!("could not run fzf: {e}")))?;
    let mut stdin = child.stdin.take();
    let mut stdout = Vec::new();
    let status = std::thread::scope(|scope| {
        // fzf may exit without reading the whole feed; a broken pipe is fine.
        scope.spawn(|| {
            if let Some(stdin) = stdin.as_mut() {
                let _ = stdin.write_all(feed.as_bytes());
            }
            drop(stdin.take());
        });
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_end(&mut stdout);
        }
        child.wait()
    })
    .map_err(|e| VerbError::Failed(format!("fzf: {e}")))?;
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    Ok((status.success() && !stdout.trim().is_empty()).then_some(stdout))
}

fn ui_failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

fn hidden_failed(error: std::io::Error) -> VerbError {
    VerbError::Failed(format!("picker hidden roles: {error}"))
}

/// This program and the core's arguments, as the roles panel's binds re-invoke it: its own
/// verbs, run directly.
fn own_command(core: &TxCore) -> Result<String, VerbError> {
    let bin = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| VerbError::Failed(format!("current_exe: {e}")))?;
    Ok(format!(
        "{} {}",
        bin.display(),
        core.config().cli_arguments().join(" ")
    ))
}

/// `tx` and the core's arguments, for what runs another plugin's verb, or runs later from tmux.
fn tx_command(core: &TxCore) -> String {
    format!(
        "{} {}",
        tx_core::sdk::tx_bin().display(),
        core.config().cli_arguments().join(" ")
    )
}

fn format_signal_line(message: &str) -> String {
    let theme = active();
    let signal_ansi = theme.ansi_fg(Role::Signal);
    let single_line = message.replace(['\r', '\n'], " ");
    format!("{signal_ansi}{BOLD} {single_line}{RESET}")
}

fn write_optional_env_file(variable: &str, content: &str) {
    if let Ok(path) = std::env::var(variable) {
        let _ = std::fs::write(path, content);
    }
}

fn write_target_line(variable: &str, target: &str, formatted_line: &str) {
    write_optional_env_file(variable, &format!("{target}\n{formatted_line}\n"));
}

fn take_armed_target() -> String {
    let Ok(path) = std::env::var("TX_ARM_FILE") else {
        return String::new();
    };
    let target = std::fs::read_to_string(&path)
        .ok()
        .and_then(|content| content.lines().next().map(str::to_owned))
        .unwrap_or_default();
    let _ = std::fs::write(&path, "");
    target
}

/// `_picker-key`: fzf key handlers (`esc`, `arm`, `confirm`).
pub struct PickerKey;

impl Verb for PickerKey {
    fn name(&self) -> &'static str {
        "_picker-key"
    }

    fn usage(&self) -> &'static str {
        "_picker-key esc|arm|confirm   the picker's key handlers (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let Some(action) = argv.first().map(String::as_str) else {
            let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
            return Ok(2);
        };
        match action {
            "esc" if argv.len() == 1 => {
                let searching =
                    std::env::var("FZF_PROMPT").is_ok_and(|prompt| prompt == SEARCH_PROMPT);
                let message_hint = Messenger::from_core(core).key_hint();
                writeln!(io.stdout, "{}", picker_keys::esc(searching, message_hint))
                    .map_err(|error| VerbError::Failed(format!("write: {error}")))?;
                Ok(0)
            }
            "arm" => {
                let target = argv.get(1).map_or("", String::as_str);
                write_optional_env_file("TX_KILL_NOTICE_FILE", "");
                if target.is_empty() {
                    write_optional_env_file("TX_ARM_FILE", "");
                } else {
                    let ui = Ui::from_core(core);
                    match stop::check_target(core, &ui, target) {
                        Ok(checked) => {
                            let banner =
                                format_signal_line(&stop::confirm_banner(&checked.display_name));
                            write_target_line("TX_ARM_FILE", target, &banner);
                        }
                        Err(error) => {
                            write_optional_env_file("TX_ARM_FILE", "");
                            let needs_you = active().glyphs.needs_you;
                            let notice = format_signal_line(&format!("{needs_you}  {error}"));
                            write_target_line("TX_KILL_NOTICE_FILE", target, &notice);
                        }
                    }
                }
                Ok(0)
            }
            "confirm" => {
                let target = argv.get(1).map_or("", String::as_str);
                let armed = take_armed_target();
                write_optional_env_file("TX_KILL_NOTICE_FILE", "");
                if !target.is_empty() && armed == target {
                    let ui = Ui::from_core(core);
                    if let Err(error) = stop::stop_session(core, &ui, target) {
                        let needs_you = active().glyphs.needs_you;
                        let notice = format_signal_line(&format!("{needs_you}  {error}"));
                        write_target_line("TX_KILL_NOTICE_FILE", target, &notice);
                    }
                }
                Ok(0)
            }
            _ => {
                let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
                Ok(2)
            }
        }
    }
}

/// `_roles [--chips]`: the header's chips line, else the TAB panel's feed.
pub struct Roles;

impl Verb for Roles {
    fn name(&self) -> &'static str {
        "_roles"
    }

    fn usage(&self) -> &'static str {
        "_roles [--chips]   the picker's role chips: header line, else TAB panel feed (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let hidden = read_hidden(&hidden_path(core)).map_err(hidden_failed)?;
        let available_hosts = configured_hosts(core);
        let hidden_hosts = read_hidden_hosts(&hidden_hosts_path(core)).map_err(hidden_failed)?;
        let text = if argv.iter().any(|arg| arg == "--chips") {
            chips_line_with_hosts(&hidden, &available_hosts, &hidden_hosts)
        } else {
            panel_rows_with_hosts(&hidden, &available_hosts, &hidden_hosts)
        };
        writeln!(io.stdout, "{text}").map_err(|e| VerbError::Failed(format!("write: {e}")))?;
        Ok(0)
    }
}

/// `_toggle-hide <role>|--all|--click <column> <line>`: flip a role or host in the hidden set.
/// `--click` takes the word of the clicked header line under the column; a word that is neither a
/// role nor an active host is ignored.
pub struct ToggleHide;

impl Verb for ToggleHide {
    fn name(&self) -> &'static str {
        "_toggle-hide"
    }

    fn usage(&self) -> &'static str {
        "_toggle-hide <role>|--all|--click <column> <line>   flip a role or host the picker hides; --all: all on, or all off when none is hidden (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let path = hidden_path(core);
        let hosts_path = hidden_hosts_path(core);
        let available_hosts = configured_hosts(core);
        let word = match argv {
            [all] if all == "--all" => {
                picker_filter::toggle_all_with_hosts(&path, &hosts_path, &available_hosts)
                    .map_err(hidden_failed)?;
                refresh_chips_cache(&path, &hosts_path, &available_hosts);
                return Ok(0);
            }
            [click, column, line] if click == "--click" => {
                picker_filter::word_at(line, column.parse().unwrap_or_default())
            }
            [word] => word.as_str(),
            _ => {
                let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
                return Ok(2);
            }
        };
        if let Some(role_token) = word.strip_prefix("role:") {
            if let Some(role) = picker_filter::role_named(role_token) {
                picker_filter::toggle(&path, role).map_err(hidden_failed)?;
                refresh_chips_cache(&path, &hosts_path, &available_hosts);
            }
        } else if let Some(host_token) = word.strip_prefix("host:") {
            if available_hosts.iter().any(|host| host == host_token) {
                picker_filter::toggle_host(&hosts_path, host_token).map_err(hidden_failed)?;
                refresh_chips_cache(&path, &hosts_path, &available_hosts);
            }
        } else if let Some(role) = picker_filter::role_named(word) {
            picker_filter::toggle(&path, role).map_err(hidden_failed)?;
            refresh_chips_cache(&path, &hosts_path, &available_hosts);
        } else if available_hosts.iter().any(|host| host == word) {
            picker_filter::toggle_host(&hosts_path, word).map_err(hidden_failed)?;
            refresh_chips_cache(&path, &hosts_path, &available_hosts);
        }
        Ok(0)
    }
}

fn refresh_chips_cache(hidden_file: &Path, hidden_hosts_file: &Path, available_hosts: &[String]) {
    if let Ok(chips_file) = std::env::var("TX_CHIPS_FILE")
        && let Ok(hidden) = read_hidden(hidden_file)
    {
        let hidden_hosts = read_hidden_hosts(hidden_hosts_file).unwrap_or_default();
        let _ = std::fs::write(
            chips_file,
            format!(
                "{}\n",
                chips_line_with_hosts(&hidden, available_hosts, &hidden_hosts)
            ),
        );
    }
}

/// `_roles-panel`: the TAB filter panel, an fzf over roles (and hosts when remotes are active) in
/// the picker's own terminal; space toggles the cursor's item, `a` toggles all, Enter/TAB/q/Esc close.
pub struct RolesPanel;

impl Verb for RolesPanel {
    fn name(&self) -> &'static str {
        "_roles-panel"
    }

    fn usage(&self) -> &'static str {
        "_roles-panel   the picker's TAB roles panel (internal)"
    }

    fn run(&self, core: &TxCore, _io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
        let own = own_command(core)?;
        let reload = format!("reload-sync({own} _roles)");
        let toggle = format!("execute-silent({own} _toggle-hide {{1}})+{reload}");
        let toggle_all = format!("execute-silent({own} _toggle-hide --all)+{reload}");
        let color = active().fzf_color_arg(true);
        let available_hosts = configured_hosts(core);
        let hidden = read_hidden(&hidden_path(core)).map_err(hidden_failed)?;
        let hidden_hosts = read_hidden_hosts(&hidden_hosts_path(core)).map_err(hidden_failed)?;
        let feed = panel_rows_with_hosts(&hidden, &available_hosts, &hidden_hosts);
        let prompt = if available_hosts.is_empty() {
            "--prompt=  roles "
        } else {
            "--prompt=  filter "
        };
        let mut child = Command::new("fzf")
            .args([
                "--ansi",
                "--disabled",
                "--reverse",
                "--no-info",
                "--no-separator",
                "--track",
                "--id-nth=1",
                "--delimiter=\t",
                "--with-nth=2..",
                "--height=100%",
                "--with-shell=sh -c",
                prompt,
                &format!("--header={}", panel_legend()),
                &color,
                &format!("--bind=space:{toggle}"),
                &format!("--bind=a:{toggle_all}"),
                "--bind=j:down,k:up",
                "--bind=enter,tab,q,esc:abort",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| VerbError::Failed(format!("could not run fzf: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(feed.as_bytes());
        }
        child
            .wait()
            .map_err(|e| VerbError::Failed(format!("fzf: {e}")))?;
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use picker_filter::chips_line;

    const HEADER: &str = "NAME           LOCATION                  STARTED IDLE   ROLE  TAGS";

    const ALL: Binds = Binds {
        edit_tag: true,
        kill: true,
        artifacts: true,
        assistant: true,
        message_hint: "m/M message",
    };

    fn args(binds: Binds) -> Vec<String> {
        fzf_args(
            "/x/tx-picker --data-dir /s",
            "/x/tx --data-dir /s",
            "/dev/ttys1",
            12,
            "",
            &["shell"],
            binds,
        )
    }

    fn bind_of<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
        args.iter().find_map(|arg| {
            arg.strip_prefix("--bind=")
                .and_then(|bind| bind.strip_prefix(key))
                .and_then(|bind| bind.strip_prefix(':'))
        })
    }

    #[test]
    fn namew_env_parsing() {
        assert_eq!(namew_from(Some("7")), 7);
        assert_eq!(namew_from(Some("")), 18);
        assert_eq!(namew_from(Some("7a")), 18);
        assert_eq!(namew_from(None), 18);
    }

    #[test]
    fn parse_pick_accepts_query_client_and_pane() {
        let words = |items: &[&str]| {
            items
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(parse_pick(&words(&[])), Some(PickOptions::default()));
        assert_eq!(
            parse_pick(&words(&[
                "--client",
                "/dev/ttys1",
                "--pane",
                "%4",
                "-f",
                "remote",
            ])),
            Some(PickOptions {
                query: "remote".to_owned(),
                client: Some("/dev/ttys1".to_owned()),
                pane: Some("%4".to_owned()),
            })
        );
        assert_eq!(parse_pick(&words(&["--client"])), None);
        assert_eq!(parse_pick(&words(&["--bogus", "x"])), None);
    }

    #[test]
    fn fzf_args_are_exact() {
        let own = "/x/tx-picker --data-dir /s";
        let tx = "/x/tx --data-dir /s";
        let reload = format!("reload({own} _list)");
        let chips = r#"IFS= read -r _c < "$TX_CHIPS_FILE" && printf '%s\n' "$_c""#;
        let theme = active();
        let accent_ansi = theme.ansi_fg(Role::Accent);
        let fg_ansi = theme.ansi_fg(Role::Text);
        let armed = r#"{ IFS= read -r _a < "$TX_ARM_FILE"; [ -n "$_a" ] && [ "$_a" = {1} ]; }"#;
        let disarm = r#": >"$TX_ARM_FILE"; : >"$TX_KILL_NOTICE_FILE""#;
        let header = format!(
            "if {{ IFS= read -r _a && IFS= read -r _m; }} < \"$TX_ARM_FILE\" && [ -n \"$_a\" ] && [ \"$_a\" = {{1}} ]; then \
             printf '%s\\n' \"$_m\"; \
             else : >\"$TX_ARM_FILE\"; \
             if {{ IFS= read -r _n && IFS= read -r _m; }} < \"$TX_KILL_NOTICE_FILE\" && [ -n \"$_n\" ] && [ \"$_n\" = {{1}} ]; then \
             printf '%s\\n' \"$_m\"; \
             else : >\"$TX_KILL_NOTICE_FILE\"; \
             printf '{accent_ansi}\x1b[1m%s\x1b[0m {fg_ansi}\x1b[1m%s\x1b[0m\\n' {{1}} {{2}}; fi; fi; {chips}; printf '%s' '{HEADER}'"
        );
        let unbind = toggle_normal_keys("unbind");
        let search = format!(
            "change-prompt(  / )+{unbind}+execute-silent({disarm})+transform-header({header})+change-footer:{}",
            search_footer(ALL.message_hint)
        );
        let mut expected: Vec<String> = vec![
            "fzf".into(),
            "--exact".into(),
            "--ansi".into(),
            "--prompt=  › ".into(),
            "--height=100%".into(),
            "--reverse".into(),
            "--no-clear".into(),
            "--print-query".into(),
            "--delimiter=\t".into(),
            "--with-nth=5..".into(),
            "--listen".into(),
            "--track".into(),
            "--with-shell=sh -c".into(),
            theme.fzf_color_arg(false),
            format!("--header={}\n{HEADER}", chips_line(&["shell"])),
            format!("--footer={}", normal_footer(ALL.message_hint)),
            "--query=".into(),
            format!(
                "--bind=start:execute-silent(( while sleep 1; do curl -fsS -XPOST \"localhost:$FZF_PORT\" -d \"{reload}\" >/dev/null 2>&1 || exit 0; done ) &)"
            ),
            format!("--bind=ctrl-r:{reload}"),
            format!("--bind=r:{reload}"),
            "--bind=enter:print(attach)+accept".into(),
            "--bind=f:print(focus)+accept".into(),
            "--bind=alt-f:print(focus)+accept".into(),
            "--bind=a:print(attach-to)+accept".into(),
            "--bind=alt-a:print(attach-to)+accept".into(),
            "--bind=p:print(popup)+accept".into(),
            "--bind=alt-p:print(popup)+accept".into(),
            "--bind=m:print(message)+accept".into(),
            "--bind=alt-m:print(message-search)+accept".into(),
            "--bind=M:print(voice-message)+accept".into(),
            "--bind=alt-M:print(voice-message-search)+accept".into(),
            format!("--bind=focus,result:transform-header({header})"),
            format!("--bind=tab:execute({own} _roles-panel)+{reload}+transform-header({header})"),
            format!(
                "--bind=click-header:execute-silent({own} _toggle-hide --click \"$FZF_CLICK_HEADER_COLUMN\" \"$FZF_CLICK_HEADER_WORD\")+{reload}+transform-header({header})"
            ),
            "--bind=@:print(assistant)+accept".into(),
            "--bind=alt-@:print(assistant-search)+accept".into(),
            "--bind=A:print(artifacts)+accept".into(),
            "--bind=alt-A:print(artifacts-search)+accept".into(),
            format!(
                "--bind=ctrl-t:execute({tx} ui _popup '/dev/ttys1' 60% 4 C tag _edit-tag {{1}})+{reload}"
            ),
            format!(
                "--bind=t:execute({tx} ui _popup '/dev/ttys1' 60% 4 C tag _edit-tag {{1}})+{reload}"
            ),
            format!(
                "--bind=d:execute-silent({own} _picker-key arm {{1}})+transform-header({header})"
            ),
            format!(
                "--bind=ctrl-y:execute-silent({armed} && {own} _picker-key confirm {{1}}; : >\"$TX_ARM_FILE\")+{reload}+transform-header({header})"
            ),
            format!("--bind=n:execute-silent({disarm})+transform-header({header})"),
            "--bind=j:down,k:up,g:first,G:last,q:abort".into(),
            "--bind=ctrl-d:half-page-down,ctrl-u:half-page-up".into(),
            format!("--bind=/:{search}"),
            format!("--bind=i:{search}"),
            format!("--bind=esc:transform({own} _picker-key esc)"),
        ];
        expected.extend(
            ignored_keys()
                .iter()
                .map(|key| format!("--bind={key}:ignore")),
        );
        assert_eq!(args(ALL), expected);
    }

    #[test]
    fn a_query_starts_in_search_mode() {
        let actual = fzf_args("/x/tx-picker", "/x/tx", "/dev/ttys1", 12, "foo", &[], ALL);
        assert!(actual.contains(&"--prompt=  / ".to_owned()));
        assert!(actual.contains(&format!("--footer={}", search_footer(ALL.message_hint))));
        let start = bind_of(&actual, "start").unwrap();
        assert!(start.ends_with(&format!(") &)+{}", toggle_normal_keys("unbind"))));
    }

    #[test]
    fn digits_are_ignored_in_normal_mode() {
        let actual = args(ALL);
        for digit in '0'..='9' {
            assert_eq!(
                bind_of(&actual, &digit.to_string()),
                Some("ignore"),
                "{digit}"
            );
        }
    }

    #[test]
    fn fzf_args_without_edit_tag_ignores_t() {
        let actual = args(Binds {
            edit_tag: false,
            ..ALL
        });
        assert_eq!(bind_of(&actual, "ctrl-t"), None, "{actual:?}");
        assert_eq!(bind_of(&actual, "t"), Some("ignore"));
        assert!(!actual.iter().any(|arg| arg.contains("_edit-tag")));
        assert_eq!(actual.len(), args(ALL).len() - 1);
        for key in ["d", "ctrl-y", "n", "ctrl-r"] {
            assert!(bind_of(&actual, key).is_some(), "{key}");
        }
    }

    #[test]
    fn fzf_args_without_kill_ignores_d_and_ctrl_y() {
        let actual = args(Binds { kill: false, ..ALL });
        assert!(actual.contains(&"--bind=d:ignore,ctrl-y:ignore".to_owned()));
        assert!(!actual.iter().any(|arg| arg.contains("_picker-key arm")));
        assert!(!actual.iter().any(|arg| arg.contains("_picker-key confirm")));
        assert_eq!(actual.len(), args(ALL).len() - 1);
        for key in ["ctrl-t", "t", "n", "ctrl-r"] {
            assert!(bind_of(&actual, key).is_some(), "{key}");
        }
    }

    #[test]
    fn fzf_args_without_artifacts_ignores_shift_a() {
        let actual = args(Binds {
            artifacts: false,
            ..ALL
        });
        assert_eq!(bind_of(&actual, "A"), Some("ignore"));
        assert_eq!(bind_of(&actual, "alt-A"), None, "{actual:?}");
        assert_eq!(actual.len(), args(ALL).len() - 1);
    }

    #[test]
    fn fzf_args_without_assistant_ignores_at() {
        let actual = args(Binds {
            assistant: false,
            ..ALL
        });
        assert_eq!(bind_of(&actual, "@"), Some("ignore"));
        assert_eq!(bind_of(&actual, "alt-@"), None, "{actual:?}");
        assert_eq!(actual.len(), args(ALL).len() - 1);
    }

    #[test]
    fn the_choice_line_is_split_from_the_selection() {
        let row = "sh\t\tL\t$4\tsh\n";
        let popup = Choice::Show(Show::Popup);
        assert_eq!(split_choice(&format!("popup\n{row}")), (popup, row));
        assert_eq!(
            split_choice(&format!("attach-to\n{row}")),
            (Choice::Show(Show::AttachTo), row)
        );
        assert_eq!(
            split_choice(&format!("focus\n{row}")),
            (Choice::Show(Show::Focus), row)
        );
        assert_eq!(
            split_choice(&format!("attach\n{row}")),
            (Choice::Attach, row)
        );
        assert_eq!(
            split_choice(&format!("assistant\n{row}")),
            (Choice::Assistant { searching: false }, row)
        );
        assert_eq!(
            split_choice(&format!("assistant-search\n{row}")),
            (Choice::Assistant { searching: true }, row)
        );
        assert_eq!(
            split_choice(&format!("artifacts\n{row}")),
            (Choice::Artifacts { searching: false }, row)
        );
        assert_eq!(
            split_choice(&format!("artifacts-search\n{row}")),
            (Choice::Artifacts { searching: true }, row)
        );
        for mode in [MessageMode::Text, MessageMode::Voice] {
            for searching in [false, true] {
                let message = Choice::Message { mode, searching };
                assert_eq!(
                    split_choice(&format!("{}\n{row}", message.name())),
                    (message, row)
                );
            }
        }
        assert_eq!(split_choice(row), (Choice::Attach, row));
        assert_eq!(split_choice("popup\n"), (popup, ""));
        assert_eq!(split_choice("popup"), (popup, ""));
        // A session named `popup`, as `--filter` prints it, is an attach.
        let named = "popup\t\tL\t$1\tpopup\n";
        assert_eq!(split_choice(named), (Choice::Attach, named));
    }

    #[test]
    fn fzf_args_with_hosts_adds_host_column_and_host_chips() {
        let hosts = vec!["local".to_owned(), "vps-wiktor".to_owned()];
        let hidden_hosts = vec!["local".to_owned()];
        let actual = fzf_args_with_hosts(
            "/x/tx-picker",
            "/x/tx",
            "/dev/ttys1",
            16,
            10,
            "",
            &[],
            &hosts,
            &hidden_hosts,
            ALL,
        );
        let header = actual
            .iter()
            .find_map(|arg| arg.strip_prefix("--header="))
            .unwrap();
        assert!(header.contains("○ local"), "{header}");
        assert!(header.contains("● vps-wiktor"), "{header}");
        assert!(
            header.contains("NAME               HOST        LOCATION"),
            "{header}"
        );
    }
}
