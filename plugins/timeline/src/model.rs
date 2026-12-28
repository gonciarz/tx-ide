//! The timeline payload: swimlanes of session activity over a window; a port of main's
//! `plugins/timeline/model.rs` (itself `_build` in the artifact-browser's `timeline.py`) over
//! tx-core records.
//!
//! - lanes: agent records are MERGED when they share a transcript path (resume chains
//!   re-record the same conversation under a new record id).
//! - segments: activity runs split on > `SEG_GAP_MIN` minutes of silence (`FSEG_GAP_MIN` for the
//!   reference's fine tier; the view draws exact turn spans, [`super::turns`], when zoomed in).
//! - events: `u` rows (burst-capped per minute) + milestone tool calls.
//! - edges: peer-message envelopes (`tx-chat`'s parser) and spawn / resume parentage.
//!
//! Where main read its own record fields, this reads tx-core's record and other plugins'
//! `ext` entries, never failing on a malformed one (`timeline health` reports those):
//! the transcript of each record's current conversation, asked from its engine
//! (`TxCore::conversation`), model and effort from the engine data, the live state from the record's `status`, the group override from
//! `ext.edit.group`. Artifacts have no plugin yet, so milestones name the raw command.
//!
//! Times inside the payload are MINUTES from `epoch` (the local midnight `days` days back), as
//! in the reference, so `tx _timeline-json` diffs against main's `tx _timeline-json`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use tx_core::{
    Agent, AgentId, CoreError, ListFilter, LlmEngineState, TxCore, WaitingOn,
    state_display,
};

use super::cache::TranscriptCache;
use super::clock;
use super::metadata::Metadata;
use super::rows::{BLURB_CAP, EV_TEXT, Kind, Row, cap, milestone_label};
use super::turns::{Activities, ActivityKind, ActivitySpan, Turns};

pub const ASSISTANT_NAME: &str = "tx-assistant";
pub const SEG_GAP_MIN: f64 = 180.0;
pub const FSEG_GAP_MIN: f64 = 10.0;
pub const BURST_PER_MIN: usize = 4;
/// An unclosed turn (a crash, a thinking-only final message) counts as working for at most this
/// long after the transcript's last entry.
pub const HOLD_CAP_S: f64 = 900.0;
pub const DEFAULT_DAYS: f64 = 14.0;
/// The user-dragged group order, in the plugin's data dir.
pub const ORDER_FILE: &str = "group-order.json";
/// The parent walk of the group cascade stops AT a hub.
pub const HUB_SESSION_NAMES: [&str; 1] = [ASSISTANT_NAME];

static SUFFIX_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@\w+$").unwrap());

#[derive(Clone, Debug, PartialEq)]
pub struct Day {
    /// Minutes from the epoch.
    pub offset: f64,
    pub label: String,
    pub weekend: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub key: String,
    /// xterm-256 cube index ([`tag_cube`]).
    pub cube: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// The human typed (`u`): a ring.
    User,
    /// A milestone tool call (`m`): a diamond.
    Milestone,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub at: f64,
    pub kind: EventKind,
    pub text: String,
    pub artifact: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeKind {
    Message,
    Spawn,
    Resume,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Edge {
    pub at: f64,
    /// Sender lane; `None` when the sender has no lane (out of window).
    pub from: Option<usize>,
    pub to: usize,
    pub token: String,
    pub snippet: String,
    pub kind: EdgeKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    pub sid: String,
    /// Bare display name (`model-backtest-scout`, `tx-assistant`).
    pub name: String,
    /// Remote host short name (`Some("vps-wiktor")`), or `None` for local lanes.
    pub host: Option<String>,
    pub group: String,
    /// Real tags on the agent record (never includes synthetic `remote:<host>` tags).
    pub tags: Vec<String>,
    /// Parent lane's `sid` (or raw parent agent id when the parent is outside the window).
    pub parent_sid: Option<String>,
    pub meta: String,
    pub metadata: Metadata,
    pub blurb: String,
    pub state: String,
    pub waiting: bool,
    pub waiting_on: Option<WaitingOn>,
    pub sys: bool,
    pub guarded: bool,
    pub live: bool,
    pub attached: bool,
    pub kill: Option<f64>,
    pub a: f64,
    pub b: f64,
    pub segs: Vec<(f64, f64)>,
    pub fsegs: Vec<(f64, f64)>,
    /// Exact turn spans (the agent held the floor), minutes, merged across the lane's
    /// transcripts; a live turn runs to `now`. Not in the reference payload.
    pub work: Vec<(f64, f64)>,
    /// Background shell, subagent, and operator-wait spans, window minutes, sorted by start.
    pub activities: Vec<ActivitySpan>,
    pub events: Vec<Event>,
    /// Every parsed row, time-sorted; epoch seconds.
    pub rows: Vec<Row>,
}

impl Lane {
    /// The operator's hub conversation (`tx-assistant`, any `@MonDD` suffix, local or remote).
    pub fn hub(&self) -> bool {
        let base_name = tx_client::remote::split_target(&self.name)
            .map_or(self.name.as_str(), |(_, agent)| agent);
        SUFFIX_RX.replace(base_name, "") == ASSISTANT_NAME
    }

    /// Routing target for tmux / remote commands: `<host>:<name>` when remote, else `<name>`.
    pub fn target(&self) -> String {
        match &self.host {
            Some(host) => format!("{host}:{}", self.name),
            None => self.name.clone(),
        }
    }

    /// Plain host label for display and filtering (`"local"` or the remote host name).
    pub fn host_label(&self) -> &str {
        self.host.as_deref().unwrap_or("local")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Payload {
    /// Epoch seconds of the window start (a local midnight).
    pub epoch: f64,
    /// Data-max, minutes — the view extends the viewport to its own clock.
    pub t1: f64,
    pub days: Vec<Day>,
    pub groups: Vec<Group>,
    pub lanes: Vec<Lane>,
    pub edges: Vec<Edge>,
}

impl Payload {
    pub fn minutes(&self, timestamp: f64) -> f64 {
        (timestamp - self.epoch) / 60.0
    }

    pub fn timestamp(&self, minutes: f64) -> f64 {
        self.epoch + minutes * 60.0
    }

    pub fn group_cube(&self, key: &str) -> u8 {
        self.groups
            .iter()
            .find(|group| group.key == key)
            .map_or(250, |group| group.cube)
    }

    /// The reference's JSON shape (`/api/timeline`), for parity diffs.
    pub fn to_json(&self) -> Value {
        let sessions: Vec<Value> = self
            .lanes
            .iter()
            .map(|lane| {
                let events: Vec<Value> = lane
                    .events
                    .iter()
                    .map(|event| {
                        let kind = match event.kind {
                            EventKind::User => "u",
                            EventKind::Milestone => "m",
                        };
                        match &event.artifact {
                            Some(artifact) => json!([event.at, kind, event.text, artifact]),
                            None => json!([event.at, kind, event.text]),
                        }
                    })
                    .collect();
                json!({
                    "sid": lane.sid,
                    "id": lane.name,
                    "g": lane.group,
                    "meta": lane.meta,
                    "blurb": lane.blurb,
                    "state": lane.state,
                    "sys": u8::from(lane.sys),
                    "live": u8::from(lane.live),
                    "kill": lane.kill,
                    "a": lane.a,
                    "b": lane.b,
                    "segs": lane.segs.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
                    "fsegs": lane.fsegs.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
                    "ev": events,
                })
            })
            .collect();
        let edges: Vec<Value> = self
            .edges
            .iter()
            .map(|edge| {
                let from = edge.from.map_or(-1, |index| index as i64);
                let kind = match edge.kind {
                    EdgeKind::Message => "msg",
                    EdgeKind::Spawn => "spawn",
                    EdgeKind::Resume => "resume",
                };
                // the reference carries no body on spawn / resume edges; the TUI does
                let snippet = match edge.kind {
                    EdgeKind::Message => edge.snippet.as_str(),
                    EdgeKind::Spawn | EdgeKind::Resume => "",
                };
                json!([edge.at, from, edge.to, edge.token, snippet, kind])
            })
            .collect();
        json!({
            "epoch_ms": (self.epoch * 1000.0) as i64,
            "t1": self.t1,
            "days": self.days.iter().map(|day| json!({
                "o": day.offset, "label": day.label, "wk": u8::from(day.weekend),
            })).collect::<Vec<_>>(),
            "groups": self.groups.iter().map(|group| json!({
                "k": group.key, "color": cube_to_hex(group.cube),
            })).collect::<Vec<_>>(),
            "sessions": sessions,
            "edges": edges,
        })
    }

    /// Extended JSON shape for cross-host sync (`tx _timeline-json --extended`), adding exact
    /// turn spans (`work`), `waiting` (needs-you), `waiting_on`, and `metadata` on top of
    /// [`Self::to_json`] so local and remote lanes render with identical fidelity.
    pub fn to_remote_json(&self) -> Value {
        let mut value = self.to_json();
        if let Some(sessions) = value.get_mut("sessions").and_then(Value::as_array_mut) {
            for (session, lane) in sessions.iter_mut().zip(&self.lanes) {
                let Some(object) = session.as_object_mut() else {
                    continue;
                };
                object.insert(
                    "work".into(),
                    Value::Array(
                        lane.work
                            .iter()
                            .map(|(start, end)| json!([start, end]))
                            .collect(),
                    ),
                );
                if !lane.activities.is_empty() {
                    object.insert(
                        "activities".into(),
                        Value::Array(
                            lane.activities
                                .iter()
                                .map(|span| json!([span.kind.as_str(), span.start, span.end]))
                                .collect(),
                        ),
                    );
                }
                object.insert("waiting".into(), Value::Bool(lane.waiting));
                if let Some(waiting_on) = lane.waiting_on {
                    object.insert("waiting_on".into(), json!(waiting_on));
                }
                let mut metadata = serde_json::Map::new();
                if let Some(model) = &lane.metadata.model {
                    metadata.insert("model".into(), json!(model));
                }
                if let Some(effort) = &lane.metadata.effort {
                    metadata.insert("effort".into(), json!(effort));
                }
                if let Some(context_tokens) = lane.metadata.context_tokens {
                    metadata.insert("context_tokens".into(), json!(context_tokens));
                }
                if let Some(context_window) = lane.metadata.context_window {
                    metadata.insert("context_window".into(), json!(context_window));
                }
                if !metadata.is_empty() {
                    object.insert("metadata".into(), Value::Object(metadata));
                }
                if !lane.tags.is_empty() {
                    object.insert("tags".into(), json!(lane.tags));
                }
                if let Some(parent_sid) = &lane.parent_sid {
                    object.insert("parent_sid".into(), json!(parent_sid));
                }
            }
        }
        value
    }

    /// Merges one remote host's pre-parsed `_timeline-json` payload into this payload under each
    /// lane's own remote group (`g`), storing `host = Some(host_name)` separately from `name` and
    /// `tags`. Timestamps are shifted from the remote payload's `epoch_ms` into `self.epoch`.
    pub fn merge_remote_json(
        &mut self,
        host_name: &str,
        raw: &Value,
        waiting_targets: &HashSet<String>,
        remote_waiting_on: &HashMap<String, WaitingOn>,
        remote_tags: &HashMap<String, Vec<String>>,
    ) {
        let Some(remote_epoch_ms) = raw.get("epoch_ms").and_then(Value::as_f64) else {
            return;
        };
        let Some(sessions) = raw.get("sessions").and_then(Value::as_array) else {
            return;
        };
        if sessions.is_empty() {
            return;
        }
        let remote_epoch = remote_epoch_ms / 1000.0;
        let shift = (remote_epoch - self.epoch) / 60.0;

        let base_index = self.lanes.len();
        let parse_spans = |value: Option<&Value>| -> Vec<(f64, f64)> {
            value
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|pair| {
                            let pair = pair.as_array()?;
                            Some((pair.first()?.as_f64()? + shift, pair.get(1)?.as_f64()? + shift))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        for session in sessions {
            let Some(remote_name) = session.get("id").and_then(Value::as_str) else {
                continue;
            };
            let remote_sid = session
                .get("sid")
                .and_then(Value::as_str)
                .unwrap_or(remote_name);
            let qualified_name = format!("{host_name}:{remote_name}");
            let remote_group = session
                .get("g")
                .and_then(Value::as_str)
                .filter(|group| !group.is_empty())
                .unwrap_or(remote_name)
                .to_owned();
            if !self.groups.iter().any(|group| group.key == remote_group) {
                self.groups.push(Group {
                    cube: tag_cube(&remote_group),
                    key: remote_group.clone(),
                });
            }
            let tags: Vec<String> = session
                .get("tags")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|tag| !tag.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .filter(|items| !items.is_empty())
                .or_else(|| remote_tags.get(&qualified_name).cloned())
                .unwrap_or_else(|| vec![remote_group.clone()]);
            let a = session.get("a").and_then(Value::as_f64).unwrap_or(0.0) + shift;
            let b = (session.get("b").and_then(Value::as_f64).unwrap_or(0.0) + shift).max(a);
            let kill = session.get("kill").and_then(Value::as_f64).map(|value| value + shift);
            let segs = parse_spans(session.get("segs"));
            let fsegs = parse_spans(session.get("fsegs"));
            let work = match session.get("work") {
                Some(work_value) => parse_spans(Some(work_value)),
                None => fsegs.clone(),
            };
            let activities = session
                .get("activities")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|entry| {
                            let fields = entry.as_array()?;
                            let kind = ActivityKind::parse(fields.first()?.as_str()?)?;
                            let start = fields.get(1)?.as_f64()? + shift;
                            let end = fields.get(2)?.as_f64()? + shift;
                            Some(ActivitySpan { kind, start, end })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let metadata = session
                .get("metadata")
                .and_then(Value::as_object)
                .map(|object| Metadata {
                    model: object.get("model").and_then(Value::as_str).map(str::to_owned),
                    effort: object.get("effort").and_then(Value::as_str).map(str::to_owned),
                    context_tokens: object.get("context_tokens").and_then(Value::as_u64),
                    context_window: object.get("context_window").and_then(Value::as_u64),
                })
                .unwrap_or_default();
            let waiting_on = session
                .get("waiting_on")
                .and_then(|value| serde_json::from_value::<WaitingOn>(value.clone()).ok())
                .or_else(|| remote_waiting_on.get(&qualified_name).copied());
            let waiting = session
                .get("waiting")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    waiting_on.is_some_and(WaitingOn::needs_operator)
                        || waiting_targets.contains(&qualified_name)
                });
            let events = session
                .get("ev")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|entry| {
                            let fields = entry.as_array()?;
                            let at = fields.first()?.as_f64()? + shift;
                            let kind = match fields.get(1)?.as_str()? {
                                "m" => EventKind::Milestone,
                                _ => EventKind::User,
                            };
                            let text = fields.get(2)?.as_str()?.to_owned();
                            let artifact = fields
                                .get(3)
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            Some(Event {
                                at,
                                kind,
                                text,
                                artifact,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let parent_sid = session
                .get("parent_sid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(|value| format!("{host_name}__{value}"));

            self.lanes.push(Lane {
                sid: format!("{host_name}__{remote_sid}"),
                name: remote_name.to_owned(),
                host: Some(host_name.to_owned()),
                group: remote_group,
                tags,
                parent_sid,
                meta: session
                    .get("meta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                metadata,
                blurb: session
                    .get("blurb")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                state: session
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("idle")
                    .to_owned(),
                waiting,
                waiting_on,
                sys: session.get("sys").and_then(Value::as_u64) == Some(1),
                guarded: tx_client::stop::is_assistant_name(remote_name),
                live: session.get("live").and_then(Value::as_u64) == Some(1),
                attached: false,
                kill,
                a,
                b,
                segs,
                fsegs,
                work,
                activities,
                events,
                rows: Vec::new(),
            });
        }

        let added_count = self.lanes.len() - base_index;
        if let Some(edges) = raw.get("edges").and_then(Value::as_array) {
            for edge in edges {
                let Some(fields) = edge.as_array() else {
                    continue;
                };
                let (Some(at), Some(from_raw), Some(to_raw), Some(token), Some(snippet), Some(kind_str)) = (
                    fields.first().and_then(Value::as_f64),
                    fields.get(1).and_then(Value::as_i64),
                    fields.get(2).and_then(Value::as_u64),
                    fields.get(3).and_then(Value::as_str),
                    fields.get(4).and_then(Value::as_str),
                    fields.get(5).and_then(Value::as_str),
                ) else {
                    continue;
                };
                let to_offset = to_raw as usize;
                if to_offset >= added_count {
                    continue;
                }
                let from = if from_raw >= 0 && (from_raw as usize) < added_count {
                    Some(base_index + from_raw as usize)
                } else {
                    None
                };
                let kind = match kind_str {
                    "spawn" => EdgeKind::Spawn,
                    "resume" => EdgeKind::Resume,
                    _ => EdgeKind::Message,
                };
                self.edges.push(Edge {
                    at: at + shift,
                    from,
                    to: base_index + to_offset,
                    token: token.to_owned(),
                    snippet: snippet.to_owned(),
                    kind,
                });
            }
        }
        self.resolve_cross_host_edges();
        if let Some(remote_t1) = raw.get("t1").and_then(Value::as_f64) {
            self.t1 = self.t1.max(remote_t1 + shift);
        }
    }

    /// Overlays live agent state from `<host>.json` onto matching remote lanes so pushed
    /// transitions appear immediately without waiting for the next remote timeline snapshot.
    pub fn apply_live_remote_states(
        &mut self,
        cached: &[tx_client::remote::CachedRemoteAgent],
        now: f64,
    ) {
        let by_sid: HashMap<String, &Agent> = cached
            .iter()
            .map(|entry| (format!("{}__{}", entry.host, entry.agent.id), &entry.agent))
            .collect();
        let by_target: HashMap<&str, &Agent> = cached
            .iter()
            .map(|entry| (entry.target.as_str(), &entry.agent))
            .collect();
        let epoch = self.epoch;
        let now_minutes = round2((now - epoch) / 60.0);
        for lane in &mut self.lanes {
            let target = lane.target();
            let Some(agent) = by_sid
                .get(&lane.sid)
                .or_else(|| lane.live.then(|| by_target.get(target.as_str())).flatten())
                .copied()
            else {
                continue;
            };
            if lane.parent_sid.is_none()
                && let (Some(host), Some(parent_id)) = (&lane.host, &agent.parent_id)
            {
                let scoped = format!("{host}__{parent_id}");
                if scoped != lane.sid {
                    lane.parent_sid = Some(scoped);
                }
            }
            lane.guarded |= tx_client::stop::is_assistant_agent(agent);
            lane.live = agent.state != LlmEngineState::Ended;
            lane.state = agent.state.as_str().to_owned();
            if !lane.live && lane.kill.is_none() {
                let ended_at = agent.ended_at.unwrap_or(agent.last_modified_at);
                lane.kill = Some(round2((ended_at - epoch) / 60.0));
            }
            lane.waiting = lane.live && agent.needs_operator();
            lane.waiting_on = (agent.state == LlmEngineState::Waiting)
                .then_some(agent.waiting_on)
                .flatten();
            if agent.state == LlmEngineState::Working {
                let activity = agent.last_activity_at.unwrap_or(agent.last_modified_at);
                let start = round2(((activity - epoch) / 60.0).max(0.0));
                if now_minutes > start {
                    match lane.work.last_mut() {
                        Some(last) if start <= last.1 + 0.05 => last.1 = last.1.max(now_minutes),
                        _ => lane.work.push((start, now_minutes)),
                    }
                    lane.b = lane.b.max(now_minutes);
                    self.t1 = self.t1.max(now_minutes);
                }
            }
        }
    }

    /// Resolves unresolved peer-message sender tokens (`from == None`) across all local and
    /// merged remote lanes so cross-host peer messages draw lane-to-lane arrows.
    fn resolve_cross_host_edges(&mut self) {
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, lane) in self.lanes.iter().enumerate() {
            let target = lane.target();
            let target_base = SUFFIX_RX.replace(&target, "").into_owned();
            if target_base != target {
                by_name.entry(target).or_default().push(index);
            }
            by_name.entry(target_base).or_default().push(index);
            if lane.host.is_some() {
                let bare_base = SUFFIX_RX.replace(&lane.name, "").into_owned();
                if bare_base != lane.name {
                    by_name.entry(lane.name.clone()).or_default().push(index);
                }
                by_name.entry(bare_base).or_default().push(index);
            }
        }
        for edge in &mut self.edges {
            if edge.from.is_some() || edge.kind != EdgeKind::Message {
                continue;
            }
            let Some(candidates) = by_name.get(&edge.token) else {
                continue;
            };
            let at = edge.at;
            let started = |index: &&usize| self.lanes[**index].a <= at;
            let alive = |index: &&usize| self.lanes[**index].kill.is_none_or(|kill| at <= kill);
            edge.from = candidates
                .iter()
                .filter(started)
                .filter(alive)
                .max_by(|left, right| self.lanes[**left].a.total_cmp(&self.lanes[**right].a))
                .or_else(|| {
                    candidates
                        .iter()
                        .filter(started)
                        .max_by(|left, right| self.lanes[**left].a.total_cmp(&self.lanes[**right].a))
                })
                .or_else(|| candidates.first())
                .copied();
        }
    }
}

/// The lane's turn spans in window minutes: open turns run to `end` (now, or the kill) but no
/// further than `HOLD_CAP_S` past the transcript's last entry; overlapping spans from a resume
/// chain are merged.
fn work_spans(
    turns: &[Turns],
    end: f64,
    now: f64,
    minutes: &impl Fn(f64) -> f64,
) -> Vec<(f64, f64)> {
    let mut spans: Vec<(f64, f64)> = Vec::new();
    for turn in turns {
        spans.extend_from_slice(&turn.spans);
        if let Some(start) = turn.open {
            let close = end.min(turn.last_at + HOLD_CAP_S).min(now);
            if close > start {
                spans.push((start, close));
            }
        }
    }
    spans.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (start, close) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(close),
            _ => merged.push((start, close)),
        }
    }
    merged
        .into_iter()
        .filter(|(_, close)| minutes(*close) >= 0.0)
        .map(|(start, close)| (round2(minutes(start).max(0.0)), round2(minutes(close))))
        .collect()
}

/// Live counts of active background tasks reported on the agent record (`waiting_on` plus
/// engine `active_shells` / `active_subagents`).
fn live_activity_counts(primary: &Agent, live: bool) -> (bool, u32, u32) {
    if !live {
        return (false, 0, 0);
    }
    let waiting_on = (primary.state == LlmEngineState::Waiting)
        .then_some(primary.waiting_on)
        .flatten();
    let operator = primary.needs_operator();
    let engine_list_len = |key: &str| -> u32 {
        primary
            .ext
            .get(primary.engine.as_str())
            .and_then(|block| block.get(key))
            .and_then(Value::as_array)
            .map_or(0, |items| items.len() as u32)
    };
    let shells = waiting_on
        .map_or(0, |value| value.shells)
        .max(engine_list_len(tx_core::engine::ACTIVE_SHELLS_KEY));
    let subagents = waiting_on
        .map_or(0, |value| value.subagents)
        .max(engine_list_len("active_subagents"));
    (operator, shells, subagents)
}

/// The lane's background shell, subagent, and operator-wait spans in window minutes.
fn activity_spans(
    activity_logs: &[Activities],
    primary: &Agent,
    live: bool,
    end: f64,
    now: f64,
    minutes: &impl Fn(f64) -> f64,
) -> Vec<ActivitySpan> {
    let (live_operator, live_shells, live_subagents) = live_activity_counts(primary, live);
    let mut spans: Vec<ActivitySpan> = Vec::new();
    let mut open_operator = 0u32;
    let mut open_shells = 0u32;
    let mut open_subagents = 0u32;

    for log in activity_logs {
        spans.extend(log.spans.iter().cloned());
        for open in log.open.values() {
            let live_confirmed = match open.kind {
                ActivityKind::Operator => {
                    open_operator += 1;
                    live_operator
                }
                ActivityKind::Shell => {
                    open_shells += 1;
                    live_shells > 0
                }
                ActivityKind::Subagent => {
                    open_subagents += 1;
                    live_subagents > 0
                }
            };
            let close = if live_confirmed {
                end.min(now)
            } else {
                end.min(log.last_at + HOLD_CAP_S).min(now)
            };
            if close > open.start {
                spans.push(ActivitySpan {
                    kind: open.kind,
                    start: open.start,
                    end: close,
                });
            }
        }
    }

    // If live hooks report waiting_on before the transcript flushes a matching open entry,
    // synthesize the missing active span(s) from the record's latest activity timestamp to now.
    let synthetic_start = primary
        .last_activity_at
        .unwrap_or(primary.last_modified_at)
        .min(now);
    if now > synthetic_start {
        if live_operator && open_operator == 0 {
            spans.push(ActivitySpan {
                kind: ActivityKind::Operator,
                start: synthetic_start,
                end: now,
            });
        }
        for _ in open_shells..live_shells {
            spans.push(ActivitySpan {
                kind: ActivityKind::Shell,
                start: synthetic_start,
                end: now,
            });
        }
        for _ in open_subagents..live_subagents {
            spans.push(ActivitySpan {
                kind: ActivityKind::Subagent,
                start: synthetic_start,
                end: now,
            });
        }
    }

    let mut converted: Vec<ActivitySpan> = spans
        .into_iter()
        .filter(|span| minutes(span.end) >= 0.0 && span.end > span.start)
        .map(|span| ActivitySpan {
            kind: span.kind,
            start: round2(minutes(span.start).max(0.0)),
            end: round2(minutes(span.end)),
        })
        .collect();
    converted.sort_by(|left, right| {
        left.start
            .total_cmp(&right.start)
            .then_with(|| left.end.total_cmp(&right.end))
    });
    converted
}

/// xterm-256 index → `#rrggbb` (the reference's `_cube_to_hex`).
pub fn cube_to_hex(cube: u8) -> String {
    if (16..=231).contains(&cube) {
        let offset = u32::from(cube - 16);
        let steps = [offset / 36, (offset / 6) % 6, offset % 6];
        let channel = |step: u32| if step == 0 { 0 } else { 55 + 40 * step };
        format!(
            "#{:02x}{:02x}{:02x}",
            channel(steps[0]),
            channel(steps[1]),
            channel(steps[2])
        )
    } else {
        let grey = 8 + 10 * u32::from(cube.saturating_sub(232));
        format!("#{grey:02x}{grey:02x}{grey:02x}")
    }
}

/// Python `round(x, 2)` (half away from zero is close enough for a parity diff).
fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// The 256-colour cube value of a group key (the tag chip palette of `tx-client`).
pub fn tag_cube(key: &str) -> u8 {
    let palette = &tx_client::render::TAG_CUBE;
    // Lossless: the remainder is below the palette size.
    palette[(tx_client::render::tag_hash(key) % palette.len() as u64) as usize]
}

/// The body of a spawn / resume edge: the first user row at or after the record's creation.
fn spawn_prompt(rows: &[Row], created: f64) -> String {
    rows.iter()
        .find(|row| row.kind == Kind::User && row.at >= created)
        .map_or_else(String::new, |row| cap(&row.text, 120))
}

/// The user-dragged group order (mirrors the HTML view's drag & drop).
pub fn load_group_order(data_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(data_dir.join(ORDER_FILE)) else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// Where `key` sorts in a saved order: keys it does not hold go last, all alike.
pub fn saved_position(saved: &[String], key: &str) -> usize {
    saved
        .iter()
        .position(|known| known == key)
        .unwrap_or(saved.len())
}

/// Every record that loads in one store pass.
pub fn load_sessions(core: &TxCore) -> Result<Vec<Agent>, CoreError> {
    core.list_agents_full(&ListFilter::new())
}

/// Each record's live transcript: the path of its current conversation, as its engine names it.
pub type Transcripts = HashMap<AgentId, PathBuf>;

/// Asks core for every record's conversation. A record whose conversation is not known yet, or
/// whose engine is not registered (`timeline health` reports those), has no transcript.
pub fn transcripts(core: &TxCore, sessions: &[Agent]) -> Transcripts {
    sessions
        .iter()
        .filter_map(|session| {
            let conversation = core.conversation(&session.id).ok()??;
            Some((session.id.clone(), conversation.transcript_path))
        })
        .collect()
}

/// The engine the record runs.
pub fn engine_of(session: &Agent) -> String {
    session.engine.to_string()
}

/// `(model, effort)` the record was launched with: its engine data (`ext.<engine>`, PR 12a).
fn launch_options(session: &Agent) -> (Option<String>, Option<String>) {
    let option = |key: &str| {
        session
            .ext
            .get(session.engine.as_str())?
            .get(key)?
            .as_str()
            .map(str::to_owned)
    };
    (option("model"), option("effort"))
}

pub fn is_alive(session: &Agent) -> bool {
    session.state != LlmEngineState::Ended
}

/// The latest sign of life: the end of an ended record, else the record's last write. A record
/// that ended before `ended_at` existed and has not been written since has only the latter.
pub fn activity_at(session: &Agent) -> f64 {
    session
        .ended_at
        .filter(|_| !is_alive(session))
        .unwrap_or(session.last_modified_at)
}

/// The agent's state as its engine adapter last reported it.
pub fn agent_state(session: &Agent) -> String {
    session.state.as_str().to_owned()
}

/// The `ext` key of the prefix+e editor's group override.
pub const EDIT_OVERRIDE: &str = "edit";
/// The `ext` key of `tx group`'s override, which the graph and the artifacts honour too.
pub const ARTIFACTS_OVERRIDE: &str = "artifacts";
/// The group of tx's own sessions: the assistant is found by this tag.
pub const SYSTEM_GROUP: &str = "tx-system";

fn group_override<'a>(session: &'a Agent, overrides: &[&str]) -> Option<&'a str> {
    overrides.iter().find_map(|key| {
        session
            .ext
            .get(*key)?
            .get("group")?
            .as_str()
            .filter(|group| !group.is_empty())
    })
}

fn is_hub(session: &Agent) -> bool {
    HUB_SESSION_NAMES.contains(&session.name.as_str())
}

/// Main's group cascade without artifacts: the record's own `ext.edit.group`, else the first
/// override up the parent chain (stopping at hubs and cycles), else `tags[0]`, else the name.
pub fn session_group(session: &Agent, by_id: &HashMap<&str, &Agent>) -> String {
    group_by_overrides(session, by_id, &[EDIT_OVERRIDE])
}

/// The same cascade with the overrides under these `ext` keys, the first one winning.
pub fn group_by_overrides(
    session: &Agent,
    by_id: &HashMap<&str, &Agent>,
    overrides: &[&str],
) -> String {
    if let Some(group) = group_override(session, overrides) {
        return group.to_owned();
    }
    if !is_hub(session) {
        let mut visited = HashSet::from([session.id.as_str()]);
        let mut ancestor = session
            .parent_id
            .as_ref()
            .and_then(|parent| by_id.get(parent.as_str()));
        while let Some(current) = ancestor {
            if !visited.insert(current.id.as_str()) {
                break;
            }
            if let Some(group) = group_override(current, overrides) {
                return group.to_owned();
            }
            if is_hub(current) {
                break;
            }
            ancestor = current
                .parent_id
                .as_ref()
                .and_then(|parent| by_id.get(parent.as_str()));
        }
    }
    session.tags.first().unwrap_or(&session.name).clone()
}

struct LaneSeed {
    name: String,
    records: Vec<Agent>,
    paths: HashSet<String>,
}

/// What one lane's transcripts hold, merged and time-sorted.
struct LaneData {
    rows: Vec<Row>,
    turns: Vec<Turns>,
    activities: Vec<Activities>,
    peers: Vec<super::cache::Peer>,
}

/// Builds payloads over record snapshots, keeping the transcript cache warm between ticks.
pub struct Builder {
    data_dir: PathBuf,
    cache: TranscriptCache,
}

/// The record's transcript when it exists on disk.
pub fn transcript_on_disk<'a>(transcripts: &'a Transcripts, session: &Agent) -> Option<&'a Path> {
    transcripts
        .get(&session.id)
        .map(PathBuf::as_path)
        .filter(|path| path.is_file())
}

impl Builder {
    /// `data_dir` is the timeline's own.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            cache: TranscriptCache::default(),
        }
    }

    /// Window-filtered records merged into lanes, same-name dead lanes disambiguated with a
    /// `@MonDD` suffix.
    fn lane_seeds(&self, everyone: &[Agent], transcripts: &Transcripts, cut: f64) -> Vec<LaneSeed> {
        let mut records: Vec<&Agent> = everyone
            .iter()
            .filter(|session| !session.tags.iter().any(|tag| tag == "temporary"))
            .filter(|session| {
                is_alive(session) || activity_at(session) >= cut || session.created_at >= cut
            })
            .collect();
        records.sort_by(|left, right| left.created_at.total_cmp(&right.created_at));
        let mut seeds: Vec<LaneSeed> = Vec::new();
        for record in records {
            let paths: HashSet<String> = transcripts
                .get(&record.id)
                .map(|path| path.to_string_lossy().into_owned())
                .into_iter()
                .collect();
            let merged = seeds.iter_mut().find(|seed| {
                seed.name == record.name
                    && (!paths.is_disjoint(&seed.paths)
                        || (paths.is_empty() && seed.paths.is_empty()))
            });
            match merged {
                Some(seed) => {
                    seed.records.push(record.clone());
                    seed.paths.extend(paths);
                }
                None => seeds.push(LaneSeed {
                    name: record.name.clone(),
                    records: vec![record.clone()],
                    paths,
                }),
            }
        }
        let mut by_name: HashMap<String, usize> = HashMap::new();
        for seed in &seeds {
            *by_name.entry(seed.name.clone()).or_default() += 1;
        }
        for seed in &mut seeds {
            if by_name[&seed.name] > 1 && !seed.records.iter().any(is_alive) {
                let created = seed.records[0].created_at;
                seed.name = format!("{}@{}", seed.name, clock::month_day(created));
            }
        }
        seeds
    }

    /// All parsed rows, turn spans and peer messages of a lane's merged records, paths
    /// deduplicated.
    fn lane_data(&mut self, seed: &LaneSeed, transcripts: &Transcripts) -> LaneData {
        let mut data = LaneData {
            rows: Vec::new(),
            turns: Vec::new(),
            activities: Vec::new(),
            peers: Vec::new(),
        };
        let mut seen = HashSet::new();
        for record in &seed.records {
            if let Some(path) = transcript_on_disk(transcripts, record)
                && seen.insert(path)
            {
                data.rows.extend_from_slice(self.cache.rows(path));
                data.turns.extend(self.cache.turns(path).cloned());
                data.activities.extend(self.cache.activities(path).cloned());
                data.peers.extend_from_slice(self.cache.peers(path));
            }
        }
        data.rows
            .sort_by(|left, right| left.at.total_cmp(&right.at));
        data.peers
            .sort_by(|left, right| left.at.total_cmp(&right.at));
        data
    }

    pub fn build(
        &mut self,
        everyone: &[Agent],
        transcripts: &Transcripts,
        days: f64,
        now: f64,
    ) -> Payload {
        let epoch = clock::local_midnight(now - days * 86_400.0, 0);
        let minutes = |timestamp: f64| (timestamp - epoch) / 60.0;

        let names: HashMap<&str, &str> = everyone
            .iter()
            .map(|session| (session.id.as_str(), session.name.as_str()))
            .collect();
        let by_id: HashMap<&str, &Agent> = everyone
            .iter()
            .map(|session| (session.id.as_str(), session))
            .collect();
        let seeds = self.lane_seeds(everyone, transcripts, epoch);

        let mut lanes: Vec<Lane> = Vec::new();
        let mut lane_peers: Vec<Vec<(f64, String, String)>> = Vec::new();
        let mut spawns: Vec<(f64, String, usize, String, EdgeKind)> = Vec::new();
        let mut seed_data: Vec<LaneData> = Vec::new();
        for seed in &seeds {
            seed_data.push(self.lane_data(seed, transcripts));
        }
        for (
            seed,
            LaneData {
                rows,
                turns,
                activities: activity_logs,
                peers,
            },
        ) in seeds.iter().zip(seed_data)
        {
            let records = &seed.records;
            let tags: HashSet<&str> = records
                .iter()
                .flat_map(|record| record.tags.iter().map(String::as_str))
                .collect();
            let live = records.iter().any(is_alive);
            let primary = records
                .iter()
                .max_by(|left, right| {
                    (is_alive(left), activity_at(left))
                        .partial_cmp(&(is_alive(right), activity_at(right)))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .expect("a lane has at least one record");
            let kill = (!live).then(|| records.iter().map(activity_at).fold(f64::MIN, f64::max));
            let mut engines: Vec<String> = records
                .iter()
                .filter(|record| transcripts.contains_key(&record.id))
                .map(engine_of)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            engines.sort_unstable();
            if engines.is_empty() {
                engines.push("?".to_owned());
            }

            let mut times: Vec<f64> = rows.iter().map(|row| row.at).collect();
            if times.is_empty() {
                let first = records
                    .iter()
                    .map(|record| record.created_at)
                    .fold(f64::MAX, f64::min);
                let last = records.iter().map(activity_at).fold(f64::MIN, f64::max);
                times = vec![first, last.max(first + 120.0)];
            }
            let segments = |gap_seconds: f64| -> Vec<(f64, f64)> {
                let mut segments = Vec::new();
                let (mut start, mut previous) = (times[0], times[0]);
                for &time in &times[1..] {
                    if time - previous > gap_seconds {
                        segments.push((start, previous.max(start + 60.0)));
                        start = time;
                    }
                    previous = time;
                }
                segments.push((start, previous.max(start + 60.0)));
                segments
                    .into_iter()
                    .filter(|(_, end)| minutes(*end) >= 0.0)
                    .map(|(begin, end)| (round2(minutes(begin).max(0.0)), round2(minutes(end))))
                    .collect()
            };
            let mut segs = segments(SEG_GAP_MIN * 60.0);
            let mut fsegs = segments(FSEG_GAP_MIN * 60.0);
            if segs.is_empty() {
                segs.push((0.0, 1.0));
            }
            if fsegs.is_empty() {
                fsegs.push((0.0, 1.0));
            }
            let work = work_spans(&turns, kill.unwrap_or(now), now, &minutes);
            let activities = activity_spans(
                &activity_logs,
                primary,
                live,
                kill.unwrap_or(now),
                now,
                &minutes,
            );

            let mut events = Vec::new();
            let mut per_minute: HashMap<i64, usize> = HashMap::new();
            for row in &rows {
                let at = minutes(row.at);
                if at < 0.0 {
                    continue;
                }
                match row.kind {
                    Kind::User => {
                        let count = per_minute.entry(at as i64).or_default();
                        *count += 1;
                        if *count > BURST_PER_MIN {
                            if *count == BURST_PER_MIN + 1 {
                                events.push(Event {
                                    at: round2(at),
                                    kind: EventKind::User,
                                    text: "(burst: more messages this minute — open chat)".into(),
                                    artifact: None,
                                });
                            }
                            continue;
                        }
                        events.push(Event {
                            at: round2(at),
                            kind: EventKind::User,
                            text: cap(&row.text, EV_TEXT),
                            artifact: None,
                        });
                    }
                    Kind::Tool => {
                        let Some(probe) = &row.probe else { continue };
                        let Some(label) = milestone_label(probe) else {
                            continue;
                        };
                        let text = if label == "artifact" {
                            let verb = if probe.contains("artifact modify") {
                                "modified"
                            } else {
                                "created"
                            };
                            format!("artifact {verb}: {probe}")
                        } else {
                            format!("{label}: {probe}")
                        };
                        events.push(Event {
                            at: round2(at),
                            kind: EventKind::Milestone,
                            text: cap(&text, EV_TEXT),
                            artifact: None,
                        });
                    }
                    _ => {}
                }
            }

            for (index, record) in records.iter().enumerate() {
                let spawned = minutes(record.created_at);
                let Some(parent) = &record.parent_id else {
                    continue;
                };
                if spawned < 0.0 {
                    continue;
                }
                let kind = if index == 0 {
                    EdgeKind::Spawn
                } else {
                    EdgeKind::Resume
                };
                let prompt = spawn_prompt(&rows, record.created_at);
                spawns.push((
                    round2(spawned),
                    parent.to_string(),
                    lanes.len(),
                    prompt,
                    kind,
                ));
            }

            lane_peers.push(
                peers
                    .into_iter()
                    .filter(|peer| minutes(peer.at) >= 0.0)
                    .map(|peer| (round2(minutes(peer.at)), peer.sender, cap(&peer.body, 120)))
                    .collect(),
            );

            let first_user = rows
                .iter()
                .find(|row| row.kind == Kind::User)
                .map(|row| row.text.as_str())
                .unwrap_or("");
            let message_count = rows.iter().filter(|row| row.kind.is_message()).count();
            let state = if live {
                agent_state(primary)
            } else {
                "killed".to_owned()
            };
            let waiting_on = (live && primary.state == LlmEngineState::Waiting)
                .then_some(primary.waiting_on)
                .flatten();
            let meta_state = if live {
                state_display(primary.state, primary.waiting_on)
            } else {
                "killed".to_owned()
            };
            let blurb = cap(first_user, BLURB_CAP);
            let (model, effort) = launch_options(primary);
            let metadata = transcript_on_disk(transcripts, primary)
                .and_then(|path| self.cache.metadata(path))
                .cloned()
                .unwrap_or_default()
                .with_launch_fallback(model.as_deref(), effort.as_deref());
            let latest_activity = records
                .iter()
                .flat_map(|record| {
                    record
                        .last_activity_at
                        .into_iter()
                        .chain(std::iter::once(record.created_at))
                })
                .fold(times[times.len() - 1], f64::max);
            let lane_start = round2(minutes(times[0]).max(0.0));
            let lane_end = round2(minutes(latest_activity)).max(lane_start);
            let waiting = live && primary.needs_operator();
            let mut lane_tags: Vec<String> = primary.tags.clone();
            for record in records {
                for tag in &record.tags {
                    if !lane_tags.contains(tag) {
                        lane_tags.push(tag.clone());
                    }
                }
            }
            let own_ids: HashSet<&str> = records
                .iter()
                .map(|record| record.id.as_str())
                .collect();
            let raw_parent_id = records.iter().find_map(|record| {
                record
                    .parent_id
                    .as_ref()
                    .map(|parent| parent.as_str())
                    .filter(|parent| !own_ids.contains(parent))
            });
            lanes.push(Lane {
                sid: primary.id.to_string(),
                name: seed.name.clone(),
                host: None,
                group: session_group(primary, &by_id),
                tags: lane_tags,
                parent_sid: raw_parent_id.map(str::to_owned),
                meta: format!("{} · {meta_state} · {message_count} msgs", engines.join("/")),
                metadata,
                blurb: if blurb.is_empty() {
                    "(no user messages recorded)".to_owned()
                } else {
                    blurb
                },
                state,
                waiting,
                waiting_on,
                sys: tags.contains(SYSTEM_GROUP),
                guarded: records.iter().any(tx_client::stop::is_assistant_agent),
                live,
                attached: false,
                kill: kill.map(|at| round2(minutes(at))),
                a: lane_start,
                b: lane_end,
                segs,
                fsegs,
                work,
                activities,
                events,
                rows,
            });
        }
        // Peer-message edges: resolve the envelope's sender token (record uuid, display name, or
        // base name before a @MonDD suffix) to a lane. A name reused by a later session names
        // several lanes: the sender is the one alive when the message was sent.
        let mut by_id: HashMap<String, usize> = HashMap::new();
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, seed) in seeds.iter().enumerate() {
            for record in &seed.records {
                by_id.insert(record.id.to_string(), index);
            }
            let base = SUFFIX_RX.replace(&seed.name, "").into_owned();
            if base != seed.name {
                by_name.entry(seed.name.clone()).or_default().push(index);
            }
            by_name.entry(base).or_default().push(index);
        }
        // Normalize `parent_sid` to the resolved parent lane's primary `sid` when the parent
        // belongs to a merged resume chain in this payload.
        let lane_sids: Vec<String> = lanes.iter().map(|lane| lane.sid.clone()).collect();
        for (index, lane) in lanes.iter_mut().enumerate() {
            if let Some(parent_id) = lane.parent_sid.as_deref()
                && let Some(&parent_index) = by_id.get(parent_id)
            {
                lane.parent_sid = (parent_index != index).then(|| lane_sids[parent_index].clone());
            }
        }
        let lanes_ref = &lanes;
        let sender = |token: &str, at: f64| -> Option<usize> {
            if let Some(index) = by_id.get(token) {
                return Some(*index);
            }
            let candidates = by_name.get(token)?;
            let started = |index: &&usize| lanes_ref[**index].a <= at;
            let alive = |index: &&usize| lanes_ref[**index].kill.is_none_or(|kill| at <= kill);
            candidates
                .iter()
                .filter(started)
                .filter(alive)
                .max_by(|left, right| lanes_ref[**left].a.total_cmp(&lanes_ref[**right].a))
                // none alive then: the latest one started before it, else the first
                .or_else(|| {
                    candidates
                        .iter()
                        .filter(started)
                        .max_by(|left, right| lanes_ref[**left].a.total_cmp(&lanes_ref[**right].a))
                })
                .or_else(|| candidates.first())
                .copied()
        };
        let mut edges: Vec<Edge> = lane_peers
            .iter()
            .enumerate()
            .flat_map(|(to, peers)| {
                peers.iter().map(move |(at, token, snippet)| Edge {
                    at: *at,
                    from: sender(token, *at),
                    to,
                    token: token.clone(),
                    snippet: snippet.clone(),
                    kind: EdgeKind::Message,
                })
            })
            .collect();
        for (at, parent_id, to, snippet, kind) in spawns {
            let token = names.get(parent_id.as_str()).map_or_else(
                || parent_id.chars().take(8).collect(),
                |name| (*name).to_owned(),
            );
            edges.push(Edge {
                at,
                from: by_id.get(&parent_id).copied(),
                to,
                token,
                snippet,
                kind,
            });
        }

        // Lanes by first activity; edges follow the permutation.
        let mut order: Vec<usize> = (0..lanes.len()).collect();
        order.sort_by(|left, right| lanes[*left].a.total_cmp(&lanes[*right].a));
        let mut permutation = vec![0; lanes.len()];
        for (new_index, old_index) in order.iter().enumerate() {
            permutation[*old_index] = new_index;
        }
        let mut sorted_lanes: Vec<Option<Lane>> = lanes.into_iter().map(Some).collect();
        let lanes: Vec<Lane> = order
            .iter()
            .map(|index| sorted_lanes[*index].take().expect("each lane moves once"))
            .collect();
        for edge in &mut edges {
            edge.from = edge.from.map(|from| permutation[from]);
            edge.to = permutation[edge.to];
        }
        edges.sort_by(|left, right| left.at.total_cmp(&right.at));

        let mut group_first: Vec<(String, f64)> = Vec::new();
        for lane in &lanes {
            if !group_first.iter().any(|(key, _)| *key == lane.group) {
                group_first.push((lane.group.clone(), lane.a));
            }
        }
        group_first.sort_by(|left, right| left.1.total_cmp(&right.1));
        let mut groups: Vec<Group> = group_first
            .into_iter()
            .map(|(key, _)| Group {
                cube: tag_cube(&key),
                key,
            })
            .collect();
        let saved = load_group_order(&self.data_dir);
        groups.sort_by_key(|group| saved_position(&saved, &group.key));

        let mut days = Vec::new();
        for offset in 0.. {
            let midnight = clock::local_midnight(epoch, offset);
            if midnight > now {
                break;
            }
            days.push(Day {
                offset: round1(minutes(midnight)),
                label: clock::day_label(midnight),
                weekend: clock::is_weekend(midnight),
            });
        }

        let t1 = lanes
            .iter()
            .map(|lane| lane.b)
            .chain(days.iter().map(|day| day.offset))
            .fold(0.0, f64::max);
        Payload {
            epoch,
            t1: round1(t1),
            days,
            groups,
            lanes,
            edges,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_row(at: f64, text: &str) -> Row {
        Row {
            at,
            kind: Kind::User,
            text: text.to_owned(),
            probe: None,
        }
    }

    #[test]
    fn spawn_prompt_is_the_first_user_row_of_the_record() {
        let rows = vec![
            user_row(100.0, "first chat"),
            Row {
                at: 200.0,
                kind: Kind::Agent,
                text: "ok".into(),
                probe: None,
            },
            user_row(300.5, "resumed with this"),
        ];
        assert_eq!(spawn_prompt(&rows, 99.0), "first chat");
        assert_eq!(spawn_prompt(&rows, 150.0), "resumed with this");
        assert_eq!(spawn_prompt(&rows, 400.0), "");
    }

    #[test]
    fn json_carries_no_body_on_spawn_edges() {
        let payload = Payload {
            epoch: 0.0,
            t1: 0.0,
            days: Vec::new(),
            groups: Vec::new(),
            lanes: Vec::new(),
            edges: vec![Edge {
                at: 1.0,
                from: Some(0),
                to: 1,
                token: "hub".into(),
                snippet: "go".into(),
                kind: EdgeKind::Spawn,
            }],
        };
        assert_eq!(
            payload.to_json()["edges"][0],
            json!([1.0, 0, 1, "hub", "", "spawn"])
        );
    }

    #[test]
    fn cube_hex_matches_reference() {
        assert_eq!(cube_to_hex(16), "#000000");
        assert_eq!(cube_to_hex(231), "#ffffff");
        assert_eq!(cube_to_hex(196), "#ff0000");
        assert_eq!(cube_to_hex(232), "#080808");
        assert_eq!(cube_to_hex(255), "#eeeeee");
    }

    #[test]
    fn tag_cube_matches_the_palette() {
        assert_eq!(tag_cube(""), 210);
        assert_eq!(tag_cube("llm"), 167);
        assert_eq!(tag_cube("nvim"), 80);
    }

    #[test]
    fn remote_extended_json_preserves_work_waiting_metadata_and_cross_host_arrows() {
        let mut local = Payload {
            epoch: 1_000.0,
            t1: 20.0,
            days: Vec::new(),
            groups: vec![Group {
                key: "local".into(),
                cube: 210,
            }],
            lanes: vec![Lane {
                sid: "loc-1".into(),
                name: "local-dev".into(),
                host: None,
                group: "local".into(),
                tags: vec!["local".into()],
                parent_sid: None,
                meta: "antigravity · working · 2 msgs".into(),
                metadata: Metadata::default(),
                blurb: "hi".into(),
                state: "working".into(),
                waiting: false,
                waiting_on: None,
                sys: false,
                guarded: false,
                live: true,
                attached: false,
                kill: None,
                a: 1.0,
                b: 20.0,
                segs: vec![(1.0, 20.0)],
                fsegs: vec![(1.0, 20.0)],
                work: vec![(1.0, 5.0)],
                activities: Vec::new(),
                events: Vec::new(),
                rows: Vec::new(),
            }],
            edges: Vec::new(),
        };

        let remote = Payload {
            epoch: 1_000.0,
            t1: 25.0,
            days: Vec::new(),
            groups: vec![Group {
                key: "work".into(),
                cube: 100,
            }],
            lanes: vec![Lane {
                sid: "rem-1".into(),
                name: "remote-agy".into(),
                host: None,
                group: "work".into(),
                tags: vec!["work".into(), "extra".into()],
                parent_sid: Some("rem-parent".into()),
                meta: "antigravity · waiting · 1 shell · 4 msgs".into(),
                metadata: Metadata {
                    model: Some("gemini-4-neon".into()),
                    effort: Some("high".into()),
                    context_tokens: Some(12_000),
                    context_window: Some(1_000_000),
                },
                blurb: "run tests".into(),
                state: "waiting".into(),
                waiting: false,
                waiting_on: Some(WaitingOn::new(1, 0)),
                sys: false,
                guarded: false,
                live: true,
                attached: false,
                kill: None,
                a: 2.0,
                b: 25.0,
                segs: vec![(2.0, 25.0)],
                fsegs: vec![(2.0, 25.0)],
                work: vec![(2.0, 4.0), (10.0, 12.0)],
                activities: vec![ActivitySpan {
                    kind: ActivityKind::Shell,
                    start: 3.95,
                    end: 10.0,
                }],
                events: Vec::new(),
                rows: Vec::new(),
            }],
            edges: vec![Edge {
                at: 10.0,
                from: None,
                to: 0,
                token: "local-dev".into(),
                snippet: "check this".into(),
                kind: EdgeKind::Message,
            }],
        };

        let extended = remote.to_remote_json();
        local.merge_remote_json(
            "studio",
            &extended,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
        );

        assert_eq!(local.lanes.len(), 2);
        let merged = &local.lanes[1];
        assert_eq!(merged.name, "remote-agy");
        assert_eq!(merged.host.as_deref(), Some("studio"));
        assert_eq!(merged.target(), "studio:remote-agy");
        assert_eq!(merged.group, "work");
        assert_eq!(merged.tags, vec!["work", "extra"]);
        assert_eq!(merged.parent_sid.as_deref(), Some("studio__rem-parent"));
        assert!(local.groups.iter().any(|group| group.key == "work"));
        assert_eq!(merged.work, vec![(2.0, 4.0), (10.0, 12.0)]);
        assert_eq!(
            merged.activities,
            vec![ActivitySpan {
                kind: ActivityKind::Shell,
                start: 3.95,
                end: 10.0,
            }]
        );
        assert_eq!(merged.metadata.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(merged.metadata.effort.as_deref(), Some("high"));
        assert_eq!(merged.metadata.context_tokens, Some(12_000));
        assert_eq!(merged.waiting_on, Some(WaitingOn::new(1, 0)));
        // Cross-host edge from local-dev (lane 0) to studio:remote-agy (lane 1) is resolved!
        assert_eq!(local.edges.len(), 1);
        assert_eq!(local.edges[0].from, Some(0));
        assert_eq!(local.edges[0].to, 1);
    }

    #[test]
    fn a_write_after_the_end_does_not_move_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_790_000_000.0;
        let ended = now - 6.0 * 3600.0;
        // Each was tagged a minute ago, six hours after `ended`.
        let record = |name: &str, state: &str, ended_at: Option<f64>| {
            Agent::from_json(
                &json!({
                    "version": 2,
                    "id": name,
                    "name": name,
                    "engine": "claude",
                    "working_directory": "/tmp",
                    "roles": [],
                    "state": state,
                    "created_at": ended - 3600.0,
                    "last_modified_at": now - 60.0,
                    "ended_at": ended_at,
                    "tags": ["moved"],
                })
                .to_string(),
            )
            .unwrap()
        };
        let records = [
            record("stamped", "ended", Some(ended)),
            record("unstamped", "ended", None),
        ];

        let mut builder = Builder::new(dir.path().join("timeline"));
        let built = builder.build(&records, &Transcripts::new(), 14.0, now);

        let kill = |name: &str| {
            built
                .lanes
                .iter()
                .find(|lane| lane.name == name)
                .and_then(|lane| lane.kill)
                .unwrap()
        };
        assert_eq!(kill("stamped"), round2(built.minutes(ended)));
        assert_eq!(kill("unstamped"), round2(built.minutes(now - 60.0)));
        // A running record's `ended_at` is left over from an earlier run.
        assert_eq!(
            activity_at(&record("running", "idle", Some(ended))),
            now - 60.0
        );
    }

    #[test]
    fn old_transcript_and_respawn_activity_keep_non_negative_span_and_live_lane() {
        let dir = tempfile::tempdir().unwrap();
        let old_transcript = dir.path().join("old.jsonl");
        // Transcript row from 2026-10-01T10:00:00Z (20 days before `now`).
        std::fs::write(
            &old_transcript,
            "{\"type\":\"user\",\"timestamp\":\"2026-10-01T10:00:00Z\",\"message\":{\"content\":\"old msg\"}}\n",
        )
        .unwrap();

        let now = clock::parse_iso("2026-10-21T12:00:00Z").unwrap();
        let old_created = clock::parse_iso("2026-10-01T09:00:00Z").unwrap();
        let recent_respawn = now - 60.0;

        let make_agent = |id: &str,
                          name: &str,
                          last_modified_at: f64,
                          last_activity_at: Option<f64>| {
            Agent::from_json(
                &json!({
                    "version": 2,
                    "id": id,
                    "name": name,
                    "engine": "claude",
                    "working_directory": "/tmp",
                    "roles": [],
                    "state": "idle",
                    "created_at": old_created,
                    "last_modified_at": last_modified_at,
                    "last_activity_at": last_activity_at,
                    "tags": ["sen"],
                    "parent_id": null,
                    "ext": {}
                })
                .to_string(),
            )
            .unwrap()
        };

        // 1. Live agent idle > 14 days with transcript rows older than epoch (like senscience-service-manager).
        let ancient_live = make_agent("a1", "senscience-service-manager", old_created, None);
        // 2. Live agent with old transcript that was just respawned (`last_activity_at = now - 60s`).
        let respawned = make_agent("a2", "respawned-agent", recent_respawn, Some(recent_respawn));

        let mut transcript_map = Transcripts::new();
        transcript_map.insert(ancient_live.id.clone(), old_transcript.clone());
        transcript_map.insert(respawned.id.clone(), old_transcript);

        let mut builder = Builder::new(dir.path().join("timeline"));
        let mut built = builder.build(&[ancient_live, respawned], &transcript_map, 14.0, now);

        let ancient_lane = built
            .lanes
            .iter()
            .find(|lane| lane.name == "senscience-service-manager")
            .expect("live agent older than days cutoff stays in payload");
        assert_eq!(ancient_lane.a, 0.0);
        assert!(
            ancient_lane.b >= ancient_lane.a,
            "lane.b must never be negative or below lane.a: a={}, b={}",
            ancient_lane.a,
            ancient_lane.b
        );

        let respawned_lane = built
            .lanes
            .iter()
            .find(|lane| lane.name == "respawned-agent")
            .expect("respawned agent stays in payload");
        assert_eq!(respawned_lane.a, 0.0);
        let expected_b = round2(built.minutes(recent_respawn));
        assert_eq!(respawned_lane.b, expected_b);
        assert!(respawned_lane.b >= built.minutes(now) - 30.0);

        // Merging a remote payload with a stale negative `b` clamps `b >= a`.
        let corrupt_remote = json!({
            "epoch_ms": (built.epoch * 1000.0) as i64,
            "t1": 100.0,
            "days": [],
            "groups": [],
            "sessions": [{
                "sid": "rem-old",
                "id": "senscience-service-manager",
                "g": "sen",
                "meta": "claude · idle · 1 msgs",
                "blurb": "old",
                "state": "idle",
                "sys": 0,
                "live": 1,
                "kill": null,
                "a": 0.0,
                "b": -500.0,
                "segs": [[0.0, 1.0]],
                "fsegs": [[0.0, 1.0]],
                "ev": []
            }],
            "edges": []
        });
        let mut cached_tags = HashMap::new();
        cached_tags.insert(
            "vps-test:senscience-service-manager".to_owned(),
            vec!["sen".to_owned(), "service".to_owned()],
        );
        built.merge_remote_json(
            "vps-test",
            &corrupt_remote,
            &HashSet::new(),
            &HashMap::new(),
            &cached_tags,
        );
        let merged = built
            .lanes
            .iter()
            .find(|lane| lane.target() == "vps-test:senscience-service-manager")
            .expect("remote lane merged");
        assert_eq!(merged.name, "senscience-service-manager");
        assert_eq!(merged.host.as_deref(), Some("vps-test"));
        assert_eq!(merged.group, "sen");
        assert_eq!(merged.tags, vec!["sen", "service"]);
        assert!(merged.b >= merged.a, "merged remote b >= a: {:?}", (merged.a, merged.b));
    }

    #[test]
    fn apply_live_remote_states_overrides_stale_timeline_state_and_extends_work() {
        let epoch = 1_700_000_000.0;
        let now = epoch + 600.0;
        let mut payload = Payload {
            epoch,
            t1: 8.0,
            days: Vec::new(),
            groups: Vec::new(),
            lanes: Vec::new(),
            edges: Vec::new(),
        };
        let stale = json!({
            "epoch_ms": (epoch * 1000.0) as i64,
            "t1": 8.0,
            "days": [],
            "groups": [],
            "sessions": [{
                "sid": "a1",
                "id": "worker",
                "g": "dev",
                "meta": "claude · idle · 4 msgs",
                "blurb": "hi",
                "state": "idle",
                "sys": 0,
                "live": 1,
                "kill": null,
                "a": 1.0,
                "b": 5.0,
                "segs": [[1.0, 5.0]],
                "fsegs": [[1.0, 5.0]],
                "work": [[1.0, 4.0]],
                "ev": []
            }],
            "edges": []
        });
        payload.merge_remote_json(
            "vps",
            &stale,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        let agent = Agent::from_json(
            &json!({
                "version": 2,
                "id": "a1",
                "name": "worker",
                "engine": "claude",
                "working_directory": "/srv/repo",
                "roles": [],
                "state": "working",
                "created_at": epoch + 60.0,
                "last_modified_at": epoch + 540.0,
                "last_activity_at": epoch + 540.0,
                "tags": []
            })
            .to_string(),
        )
        .unwrap();
        let cached = vec![tx_client::remote::CachedRemoteAgent {
            host: "vps".to_owned(),
            target: "vps:worker".to_owned(),
            remote_tag: "remote:vps".to_owned(),
            agent,
        }];
        payload.apply_live_remote_states(&cached, now);

        let worker = &payload.lanes[0];
        assert_eq!(worker.state, "working");
        assert_eq!(worker.work, vec![(1.0, 4.0), (9.0, 10.0)]);
    }
}
