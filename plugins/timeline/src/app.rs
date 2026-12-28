//! Timeline state and input — pure: keys and mouse in, state out; [`super::ui`] draws it.
//!
//! The view shows two things per lane: when the session was working (bars) or idle, and the
//! arrows between lanes — peer messages it sent or received, and the spawn (or resume) that
//! brought it into being, drawn alike with the spawn prompt as the body. Everything else the
//! payload carries (you-spoke events, milestones) stays in the model for parity and is not drawn.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tx_client::message::{MessageAction, MessageBox, Messenger};
use tx_client::settings::{Setting, Values, display, value_of};
use tx_client::settings_panel::{Action, Panel};
use tx_client::show::Show;
use tx_client::stop;

use super::identity::{IdentityStore, MAX_LEVEL, MIN_LEVEL};
use super::model::{Edge, EdgeKind, Lane, Payload, SYSTEM_GROUP, saved_position};
use super::regroup::Regroup;
use super::settings::{Settings, declarations};

/// Minutes per canvas column, fine to coarse (15 s up to 8 h).
pub const ZOOM_LEVELS: [f64; 12] = [
    0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 240.0, 480.0,
];
/// At or below this many minutes per column the exact turn spans (`work`) are drawn instead of
/// the coarse 3 h-gap segments — the HTML view's 60 px/h switch.
pub const FINE_TIER_MAX: f64 = 10.0;
/// The largest count a movement key takes; no timeline has as many rows.
const MAX_COUNT: usize = 9_999;
/// Display metadata for a single lane row with its resolved outline level and fold state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaneRow {
    pub index: usize,
    pub level: u8,
    /// Number of deeper lanes currently folded under this lane (0 when open or leaf).
    pub hidden_children: usize,
    /// Whether this lane has at least one deeper lane immediately beneath it in its group.
    pub has_nested: bool,
    /// Nearest preceding lane in the same group with a strictly shallower level, if any.
    pub enclosing_parent: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowItem {
    Group { index: usize, total: usize },
    Lane(LaneRow),
}

/// The highlighted row, by its index in the payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Lane(usize),
    Group(usize),
}

impl RowItem {
    fn cursor(&self) -> Cursor {
        match self {
            RowItem::Lane(row) => Cursor::Lane(row.index),
            RowItem::Group { index, .. } => Cursor::Group(*index),
        }
    }
}

/// A pending or confirmed stop for a lane, carried between [`App`] and the event loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopRequest {
    /// Local agent record id (for local lanes) or `<host>:<name>` (for remote lanes).
    pub token: String,
    /// Name shown in the confirmation banner and status feedback.
    pub display_name: String,
    /// Lane `sid`, used to disarm if a refresh removes or ends the lane.
    pub sid: String,
    pub remote: bool,
}

/// Who the open bottom message drawer is addressed to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DrawerTarget {
    Lane(usize),
    Assistant { selected_session: Option<String> },
}

/// A message submitted from the bottom drawer, waiting for the event loop to deliver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutgoingMessage {
    Agent {
        sid: String,
        name: String,
        text: String,
    },
    Assistant {
        selected_session: Option<String>,
        text: String,
    },
}

/// Where the last frame put things; mouse hits resolve against it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Geometry {
    pub label_width: u16,
    pub axis: Rect,
    pub lanes: Rect,
    pub canvas: Rect,
    pub footer: Rect,
}

pub struct App {
    pub payload: Payload,
    /// Minutes from the payload epoch.
    pub now: f64,
    /// The settings `config.yaml` holds for the timeline (only the keys written there).
    pub saved: Values,
    /// This run's values: the saved ones, then what flags and keys changed for the run.
    pub values: Values,
    /// `values` parsed: what the view uses.
    pub settings: Settings,
    pub zoom: usize,
    /// The user zoomed by hand: a resize keeps that zoom instead of re-fitting the window.
    pub custom_zoom: bool,
    /// The minute at canvas column 0.
    pub left: f64,
    pub follow: bool,
    pub cursor: Option<Cursor>,
    /// The digits typed before a movement key, as in Vim: `5j`.
    count: Option<usize>,
    /// Edge index into `payload.edges`: the selected message.
    pub message: Option<usize>,
    pub row_scroll: usize,
    /// `s`: system lanes shown, for this run.
    pub show_sys: bool,
    /// `i`: lanes with no activity in view hidden, for this run.
    pub hide_idle: bool,
    pub search: String,
    pub searching: bool,
    /// `r`: optional host filter (`None` = all, `Some("local")`, `Some("<host>")`).
    pub host_filter: Option<String>,
    pub geometry: Geometry,
    pub quit: bool,
    /// f / a / p on a lane: the event loop shows that session that way, then clears it.
    pub goto: Option<(Show, usize)>,
    /// Enter on a lane: the event loop focuses the linked `timeline-peek` pane if attached.
    pub goto_peek: bool,
    /// `A` on a lane: the event loop opens that agent's artifacts popup, then clears it.
    pub artifacts: Option<usize>,
    /// `d` on a lane armed a stop; only Ctrl-Y confirms it.
    pub confirm_stop: Option<StopRequest>,
    /// Confirmed stop for the event loop to execute through [`tx_client::stop::stop_session`].
    pub stop_lane: Option<StopRequest>,
    /// A one-shot message for the status line (a failed jump); the next key clears it.
    pub notice: Option<String>,
    /// One-line confirmation shown in the status bar until the next key (e.g. `→ agent: sent`).
    pub status: Option<String>,
    /// The `C` settings panel, while open.
    pub panel: Option<Panel>,
    /// Per-`focus_key` manual lane importance levels.
    pub identity: IdentityStore,
    /// Set when the operator changes manual lane levels; the event loop persists it.
    pub identity_dirty: bool,
    /// The message drawer for `(target, box)`, while open.
    pub message_box: Option<(DrawerTarget, MessageBox)>,
    /// Shared message drawer entry point.
    pub messenger: Messenger,
    /// Whether the `assistant` plugin is enabled (checked at startup in `run`).
    pub assistant_available: bool,
    /// A message submitted from `message_box` for the event loop to deliver.
    pub send_message: Option<OutgoingMessage>,
    /// `J` / `K` past the edge of a group: the move for the event loop to write to the records.
    pub regroup: Option<Regroup>,
    /// A change made in the panel: `Some(value)` saves it to `config.yaml` and calls
    /// [`App::saved_setting`]; `None` removes the key and calls [`App::reset_setting`].
    pub save: Option<(&'static str, Option<Value>)>,
    /// `e` in the panel: the event loop opens `config.yaml` in the operator's editor.
    pub edit_config: bool,
    drag: Option<(u16, f64)>,
}

impl App {
    /// `saved` is the config file's block; `run` holds the flags given for this run.
    pub fn new(payload: Payload, now_seconds: f64, saved: Values, run: Values) -> Self {
        let now = payload.minutes(now_seconds);
        let mut values = saved.clone();
        values.extend(run);
        let (settings, notice) = match Settings::parse(&declarations(), &values) {
            Ok(settings) => (settings, None),
            Err(error) => (Settings::defaults(), Some(error)),
        };
        let mut app = Self {
            payload,
            now,
            saved,
            values,
            settings,
            zoom: 4,
            custom_zoom: false,
            left: 0.0,
            follow: true,
            cursor: None,
            count: None,
            message: None,
            row_scroll: 0,
            show_sys: false,
            hide_idle: false,
            search: String::new(),
            searching: false,
            host_filter: None,
            geometry: Geometry::default(),
            quit: false,
            goto: None,
            goto_peek: false,
            artifacts: None,
            confirm_stop: None,
            stop_lane: None,
            notice,
            status: None,
            panel: None,
            identity: IdentityStore::default(),
            identity_dirty: false,
            message_box: None,
            messenger: Messenger::text_only(),
            assistant_available: true,
            send_message: None,
            regroup: None,
            save: None,
            edit_config: false,
            drag: None,
        };
        app.cursor = app.first_lane();
        app
    }

    /// Take the operator's saved outline, and start at the top of the order it gives.
    pub fn load_identity(&mut self, identity: IdentityStore) {
        self.identity = identity;
        self.cursor = self.first_lane();
    }

    /// The rolling observation window, minutes: also what `fit_initial` makes fit.
    pub fn window(&self) -> f64 {
        self.settings.window
    }

    // ----- time ↔ column ---------------------------------------------------------------------

    pub fn minutes_per_column(&self) -> f64 {
        let fitted = self.window() / self.canvas_width();
        if self.custom_zoom {
            ZOOM_LEVELS[self.zoom].min(fitted)
        } else {
            fitted
        }
    }

    pub fn canvas_width(&self) -> f64 {
        f64::from(self.geometry.canvas.width.max(1))
    }

    /// Canvas column (may be off-canvas) of a minute.
    pub fn column_of(&self, minute: f64) -> i64 {
        let column = ((minute - self.left) / self.minutes_per_column()).floor() as i64;
        if minute <= self.right() {
            column.min(self.canvas_width() as i64 - 1)
        } else {
            column
        }
    }

    pub fn on_canvas(&self, column: i64) -> bool {
        column >= 0 && column < i64::from(self.geometry.canvas.width)
    }

    /// The minute at a canvas column.
    pub fn minute_at(&self, column: i64) -> f64 {
        self.left + column as f64 * self.minutes_per_column()
    }

    pub fn right(&self) -> f64 {
        self.left + self.canvas_width() * self.minutes_per_column()
    }

    pub fn observation_start(&self) -> f64 {
        self.now - self.window()
    }

    pub fn observes(&self, minute: f64) -> bool {
        minute >= self.observation_start() && minute <= self.now
    }

    pub fn uses_fine_tier(&self) -> bool {
        self.minutes_per_column() <= FINE_TIER_MAX
    }

    pub fn segments<'a>(&self, lane: &'a Lane) -> &'a [(f64, f64)] {
        if self.uses_fine_tier() {
            &lane.work
        } else {
            &lane.segs
        }
    }

    /// Fit exactly the observation window, with now at the right edge.
    pub fn fit_initial(&mut self) {
        let width = self.canvas_width();
        self.custom_zoom = false;
        self.zoom = ZOOM_LEVELS
            .iter()
            .position(|level| level * width >= self.window())
            .unwrap_or(ZOOM_LEVELS.len() - 1);
        self.jump_to_now();
    }

    pub fn jump_to_now(&mut self) {
        self.left = self.now - self.canvas_width() * self.minutes_per_column();
        self.follow = true;
    }

    fn pan(&mut self, minutes: f64) {
        self.left += minutes;
        let right_limit = self.now;
        let latest_left = right_limit - self.canvas_width() * self.minutes_per_column();
        self.left = self.left.max(self.observation_start().min(latest_left));
        if self.right() >= right_limit {
            self.left = latest_left;
            self.follow = true;
        } else {
            self.follow = false;
        }
    }

    fn zoom_to(&mut self, zoom: usize, anchor_minute: f64, anchor_column: f64) {
        self.zoom = zoom.min(ZOOM_LEVELS.len() - 1);
        if ZOOM_LEVELS[self.zoom] * self.canvas_width() >= self.window() {
            self.fit_initial();
            return;
        }
        self.custom_zoom = true;
        self.left = anchor_minute - anchor_column * self.minutes_per_column();
        self.pan(0.0);
    }

    fn zoom_anchor(&self) -> (f64, f64) {
        if let Some(edge) = self.selected_message() {
            let column = self.column_of(edge.at);
            if self.on_canvas(column) {
                return (edge.at, column as f64);
            }
        }
        let column = (self.canvas_width() / 2.0).floor();
        (self.minute_at(column as i64), column)
    }

    fn zoom_by(&mut self, delta: i64) {
        let zoom = (self.zoom as i64 + delta).clamp(0, ZOOM_LEVELS.len() as i64 - 1) as usize;
        if zoom != self.zoom {
            let (minute, column) = self.zoom_anchor();
            self.zoom_to(zoom, minute, column);
        }
    }

    fn ensure_minute_visible(&mut self, minute: f64) {
        if !self.on_canvas(self.column_of(minute)) {
            let shift = minute - self.minute_at((self.canvas_width() / 2.0) as i64);
            self.pan(shift);
        }
    }

    // ----- rows ------------------------------------------------------------------------------

    /// A lane with no work segment or activity span in the viewport.
    pub fn lane_dim(&self, lane: &Lane) -> bool {
        let (left, right) = (self.left, self.right());
        let has_work = self
            .segments(lane)
            .iter()
            .any(|(begin, end)| *end >= left && *begin <= right);
        let has_activity = lane
            .activities
            .iter()
            .any(|span| span.end >= left && span.start <= right);
        !has_work && !has_activity
    }

    /// Hosts present across the payload (`["local", <sorted remote hosts...>]`), or empty when
    /// all lanes are local.
    pub fn available_hosts(&self) -> Vec<String> {
        let remotes: BTreeSet<&str> = self
            .payload
            .lanes
            .iter()
            .filter_map(|lane| lane.host.as_deref())
            .collect();
        if remotes.is_empty() {
            return Vec::new();
        }
        let mut hosts = Vec::with_capacity(1 + remotes.len());
        hosts.push("local".to_owned());
        hosts.extend(remotes.into_iter().map(str::to_owned));
        hosts
    }

    /// Cycles `host_filter`: all → local → remote host(s) → all.
    fn cycle_host_filter(&mut self) {
        let hosts = self.available_hosts();
        if hosts.is_empty() {
            self.host_filter = None;
            return;
        }
        self.host_filter = match self.host_filter.as_deref() {
            None => hosts.first().cloned(),
            Some(current) => hosts
                .iter()
                .position(|host| host == current)
                .and_then(|index| hosts.get(index + 1))
                .cloned(),
        };
    }

    pub fn lane_matches(&self, lane: &Lane) -> bool {
        if self.search.is_empty() {
            return true;
        }
        let target = lane.target().to_lowercase();
        let host = lane.host_label().to_lowercase();
        let name = lane.name.to_lowercase();
        let group = lane.group.to_lowercase();
        let meta = lane.meta.to_lowercase();
        self.search.split_whitespace().all(|token| {
            let needle = token.to_lowercase();
            name.contains(&needle)
                || target.contains(&needle)
                || host.contains(&needle)
                || group.contains(&needle)
                || meta.contains(&needle)
                || lane
                    .tags
                    .iter()
                    .any(|tag| tag.to_lowercase().contains(&needle))
        })
    }

    /// Whether every filter in effect (window, system, idle, ended, host, search) lets `lane` show.
    fn lane_shown(&self, lane: &Lane) -> bool {
        let latest = lane
            .activities
            .iter()
            .map(|span| span.end)
            .fold(lane.b, f64::max);
        let in_window = latest >= self.observation_start() && lane.a <= self.now;
        (in_window || (!self.settings.hide_inactive && lane.live))
            && (self.show_sys || lane.hub() || !lane.sys)
            && (!self.hide_idle || !self.lane_dim(lane))
            && (!self.settings.hide_ended || lane.live)
            && self
                .host_filter
                .as_deref()
                .is_none_or(|host| lane.host_label() == host)
            && self.lane_matches(lane)
    }

    /// Every group in the payload, in the operator's order.
    fn ordered_groups(&self) -> Vec<usize> {
        let groups = &self.payload.groups;
        let mut ordered: Vec<usize> = (0..groups.len()).collect();
        ordered.sort_by_key(|&index| {
            saved_position(&self.identity.order_of_groups, &groups[index].key)
        });
        ordered
    }

    /// The `included` lanes of each group with their outline levels (before folding). The order
    /// is the whole group's, so a filter never reshuffles the lanes it leaves.
    fn group_lane_levels(
        &self,
        included: impl Fn(&Lane) -> bool,
    ) -> Vec<(usize, Vec<(usize, u8)>)> {
        let mut groups = Vec::new();
        for group_index in self.ordered_groups() {
            let group = &self.payload.groups[group_index];
            let lanes: Vec<usize> = self
                .payload
                .lanes
                .iter()
                .enumerate()
                .filter(|(_, lane)| lane.group == group.key)
                .map(|(index, _)| index)
                .collect();
            let mut ordered = self.order_group_lanes(&group.key, &lanes);
            ordered.retain(|&index| included(&self.payload.lanes[index]));
            if !ordered.is_empty() {
                groups.push((group_index, self.outline_levels(ordered)));
            }
        }
        groups
    }

    fn index_by_sid(&self, lanes: &[usize]) -> HashMap<&str, usize> {
        lanes
            .iter()
            .map(|&index| (self.payload.lanes[index].sid.as_str(), index))
            .collect()
    }

    /// Which of `lanes` spawned which other of them, by child.
    fn spawners(&self, lanes: &[usize]) -> HashMap<usize, usize> {
        let by_sid = self.index_by_sid(lanes);
        lanes
            .iter()
            .filter_map(|&index| {
                let parent_sid = self.payload.lanes[index].parent_sid.as_deref()?;
                let parent = *by_sid.get(parent_sid)?;
                (parent != index).then_some((index, parent))
            })
            .collect()
    }

    /// The lane's stored level, else one below its spawner's.
    fn desired_level(&self, index: usize, parent_of: &HashMap<usize, usize>) -> u8 {
        let mut current = index;
        for hops in 0..MAX_LEVEL {
            if let Some(manual) = self.identity.level_of(&self.payload.lanes[current].sid) {
                return (manual + hops).min(MAX_LEVEL);
            }
            let Some(&parent) = parent_of.get(&current) else {
                return (MIN_LEVEL + hops).min(MAX_LEVEL);
            };
            current = parent;
        }
        MAX_LEVEL
    }

    /// `ordered` with its levels, under the strict outline invariant: the top is level 1, each
    /// lane at most one deeper than the one before.
    fn outline_levels(&self, ordered: Vec<usize>) -> Vec<(usize, u8)> {
        let parent_of = self.spawners(&ordered);
        let mut max_allowed = MIN_LEVEL;
        ordered
            .into_iter()
            .map(|index| {
                let level = self.desired_level(index, &parent_of).min(max_allowed);
                max_allowed = (level + 1).min(MAX_LEVEL);
                (index, level)
            })
            .collect()
    }

    fn order_group_lanes(&self, group_key: &str, lanes: &[usize]) -> Vec<usize> {
        let by_sid = self.index_by_sid(lanes);
        let parent_of = self.spawners(lanes);
        let mut children_of: HashMap<usize, Vec<usize>> = HashMap::new();
        for &index in lanes {
            if let Some(&parent) = parent_of.get(&index) {
                children_of.entry(parent).or_default().push(index);
            }
        }

        let mut natural = Vec::with_capacity(lanes.len());
        let mut visited = HashSet::new();
        let mut stack = Vec::new();
        for &index in lanes
            .iter()
            .filter(|index| !parent_of.contains_key(index))
            .chain(lanes)
        {
            if !visited.contains(&index) {
                stack.push(index);
                while let Some(node) = stack.pop() {
                    if !visited.insert(node) {
                        continue;
                    }
                    natural.push(node);
                    if let Some(children) = children_of.get(&node) {
                        for &child in children.iter().rev() {
                            stack.push(child);
                        }
                    }
                }
            }
        }

        if let Some(saved) = self.identity.group_order(group_key) {
            let mut merged = Vec::with_capacity(lanes.len());
            let mut placed = HashSet::new();
            for sid in saved {
                if let Some(&index) = by_sid.get(sid.as_str())
                    && placed.insert(index)
                {
                    merged.push(index);
                }
            }
            for index in natural {
                if !placed.insert(index) {
                    continue;
                }
                if let Some(&parent_index) = parent_of.get(&index)
                    && let Some(parent_pos) = merged.iter().position(|&item| item == parent_index)
                {
                    let parent_level = self.desired_level(parent_index, &parent_of);
                    let mut insert_at = parent_pos + 1;
                    while insert_at < merged.len()
                        && self.desired_level(merged[insert_at], &parent_of) > parent_level
                    {
                        insert_at += 1;
                    }
                    merged.insert(insert_at, index);
                } else {
                    merged.push(index);
                }
            }
            merged
        } else {
            natural
        }
    }

    /// Group headers and visible lanes after per-session folding (search shows folded lanes too).
    pub fn rows(&self) -> Vec<RowItem> {
        let searching = !self.search.is_empty();
        let mut items = Vec::new();
        for (group_index, lanes) in self.group_lane_levels(|lane| self.lane_shown(lane)) {
            items.push(RowItem::Group {
                index: group_index,
                total: lanes.len(),
            });
            let mut parent_stack: Vec<(usize, u8)> = Vec::new();
            let mut position = 0;
            while position < lanes.len() {
                let (index, level) = lanes[position];
                while parent_stack
                    .last()
                    .is_some_and(|&(_, stack_level)| stack_level >= level)
                {
                    parent_stack.pop();
                }
                let enclosing_parent = parent_stack.last().map(|&(parent_index, _)| parent_index);
                let nested_count = span_deeper(&lanes, position + 1, level) - (position + 1);
                let collapsed = nested_count > 0
                    && !searching
                    && self.identity.is_collapsed(&self.payload.lanes[index].sid);
                items.push(RowItem::Lane(LaneRow {
                    index,
                    level,
                    hidden_children: if collapsed { nested_count } else { 0 },
                    has_nested: nested_count > 0,
                    enclosing_parent,
                }));
                if collapsed {
                    position += 1 + nested_count;
                } else {
                    parent_stack.push((index, level));
                    position += 1;
                }
            }
        }
        items
    }

    pub fn visible_lanes(&self) -> Vec<usize> {
        self.rows()
            .into_iter()
            .filter_map(|row| match row {
                RowItem::Lane(lane) => Some(lane.index),
                RowItem::Group { .. } => None,
            })
            .collect()
    }

    fn first_lane(&self) -> Option<Cursor> {
        self.visible_lanes().first().copied().map(Cursor::Lane)
    }

    /// The highlighted lane's index in `payload.lanes`; none on a group header.
    pub fn cursor_lane_index(&self) -> Option<usize> {
        match self.cursor? {
            Cursor::Lane(index) => Some(index),
            Cursor::Group(_) => None,
        }
    }

    pub fn cursor_lane(&self) -> Option<&Lane> {
        self.cursor_lane_index()
            .map(|index| &self.payload.lanes[index])
    }

    fn cursor_group_key(&self) -> Option<String> {
        match self.cursor? {
            Cursor::Group(index) => Some(self.payload.groups[index].key.clone()),
            Cursor::Lane(_) => None,
        }
    }

    fn group_index(&self, key: &str) -> Option<usize> {
        self.payload
            .groups
            .iter()
            .position(|group| group.key == key)
    }

    /// Where the cursor is in `rows`.
    pub fn cursor_position(&self, rows: &[RowItem]) -> Option<usize> {
        rows.iter()
            .position(|row| Some(row.cursor()) == self.cursor)
    }

    /// One row down (`delta` 1) or up (-1), around the ends; with a `count` that many rows,
    /// stopping at the ends.
    fn move_cursor(&mut self, delta: i64, count: Option<usize>) {
        let rows = self.rows();
        if rows.is_empty() {
            self.cursor = None;
            return;
        }
        let length = rows.len() as i64;
        let position = self.cursor_position(&rows).map_or(0, |position| {
            let position = position as i64;
            let target = match count {
                None => (position + delta).rem_euclid(length),
                Some(count) => (position + delta * count as i64).clamp(0, length - 1),
            };
            target as usize
        });
        self.cursor = Some(rows[position].cursor());
        self.ensure_cursor_row_visible();
    }

    fn ensure_cursor_row_visible(&mut self) {
        let Some(row) = self.cursor_position(&self.rows()) else {
            return;
        };
        let height = usize::from(self.geometry.lanes.height.max(1));
        if row < self.row_scroll {
            self.row_scroll = row.saturating_sub(1);
        } else if row >= self.row_scroll + height {
            self.row_scroll = row + 1 - height;
        }
    }

    // ----- messages --------------------------------------------------------------------------

    /// Edges in the observation window — peer messages and spawns alike — in time order for
    /// selection and arrows.
    pub fn messages(&self) -> Vec<usize> {
        self.payload
            .edges
            .iter()
            .enumerate()
            .filter(|(_, edge)| self.observes(edge.at))
            .map(|(index, _)| index)
            .collect()
    }

    /// Edge indices of the messages and spawns the cursor lane sent or received, in time order.
    pub fn lane_messages(&self) -> Vec<usize> {
        let Some(cursor) = self.cursor_lane_index() else {
            return Vec::new();
        };
        self.messages()
            .into_iter()
            .filter(|index| {
                let edge = &self.payload.edges[*index];
                edge.to == cursor || edge.from == Some(cursor)
            })
            .collect()
    }

    pub fn selected_message(&self) -> Option<&Edge> {
        self.message.map(|index| &self.payload.edges[index])
    }

    fn select_message(&mut self, delta: i64) {
        let messages = self.messages();
        if messages.is_empty() {
            self.message = None;
            return;
        }
        let count = messages.len() as i64;
        let position = match self
            .message
            .and_then(|current| messages.iter().position(|index| *index == current))
        {
            Some(current) => (current as i64 + delta).rem_euclid(count),
            // first step from nothing: the last message in view, else the last message
            None => {
                let right = self.right();
                messages
                    .iter()
                    .rposition(|index| self.payload.edges[*index].at <= right)
                    .map_or(count - 1, |position| position as i64)
            }
        } as usize;
        self.message = Some(messages[position]);
        let minute = self.payload.edges[messages[position]].at;
        self.ensure_minute_visible(minute);
    }

    /// `from → to` for an edge, by lane routing target.
    pub fn message_parties(&self, edge: &Edge) -> (String, String) {
        let sender = edge.from.map_or_else(
            || edge.token.clone(),
            |index| self.payload.lanes[index].target(),
        );
        (sender, self.payload.lanes[edge.to].target())
    }

    // ----- input -----------------------------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.notice = None;
        self.status = None;
        if let Some(mut panel) = self.panel.take() {
            let declarations = self.declarations();
            match panel.handle_key(key, &declarations, &self.saved) {
                Action::Stay => self.panel = Some(panel),
                Action::Close => {}
                Action::Set(key, value) => {
                    self.save = Some((key, Some(value)));
                    self.panel = Some(panel);
                }
                Action::Reset(key) => {
                    self.save = Some((key, None));
                    self.panel = Some(panel);
                }
                Action::Edit => {
                    self.edit_config = true;
                    self.panel = Some(panel);
                }
            }
            return;
        }
        if let Some((target, mut message_box)) = self.message_box.take() {
            match message_box.handle_key(key) {
                MessageAction::Stay => self.message_box = Some((target, message_box)),
                MessageAction::Cancel => {}
                MessageAction::Submit(text) => {
                    self.send_message = Some(self.outgoing_message(target, text));
                }
            }
            return;
        }
        if self.searching {
            self.handle_search_key(key);
            return;
        }
        if let Some(armed) = self.confirm_stop.take() {
            if stop::is_confirm_key(key) {
                self.stop_lane = Some(armed);
                return;
            }
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && matches!(
                    key.code,
                    KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up
                )
            {
                // Fall through so cursor movement disarms and moves in one press, matching picker.
            } else {
                return;
            }
        }
        let count = self.count.take();
        if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && let KeyCode::Char(character) = key.code
            && let Some(digit) = character.to_digit(10)
            && (digit > 0 || count.is_some())
        {
            let count = count.unwrap_or(0) * 10 + digit as usize;
            self.count = Some(count.min(MAX_COUNT));
            return;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let quarter = self.canvas_width() * self.minutes_per_column() / 4.0;
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if control => self.quit = true,
            KeyCode::Left if shift => self.pan(-quarter * 4.0),
            KeyCode::Right if shift => self.pan(quarter * 4.0),
            KeyCode::Left => self.pan(-quarter),
            KeyCode::Right => self.pan(quarter),
            KeyCode::Char('H') => self.step_cursor_level(-1),
            KeyCode::Char('L') => self.step_cursor_level(1),
            KeyCode::Char('h') => self.close_level(),
            KeyCode::Char('l') => self.open_level(),
            KeyCode::Char('+' | '=' | ']') => self.zoom_by(-1),
            KeyCode::Char('-' | '[') => self.zoom_by(1),
            KeyCode::Char('j') | KeyCode::Down => self.move_cursor(1, count),
            KeyCode::Char('k') | KeyCode::Up => self.move_cursor(-1, count),
            KeyCode::Char('J') => self.move_cursor_row(1),
            KeyCode::Char('K') => self.move_cursor_row(-1),
            KeyCode::Enter => self.goto_peek = self.cursor_lane().is_some(),
            KeyCode::Char('f') => self.show_cursor_lane(Show::Focus),
            KeyCode::Char('a') => self.show_cursor_lane(Show::AttachTo),
            KeyCode::Char('p') => self.show_cursor_lane(Show::Popup),
            KeyCode::Char('A') => self.artifacts = self.cursor_lane_index(),
            KeyCode::Char('d') if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.arm_stop_cursor_lane();
            }
            KeyCode::Char(code) if Messenger::accepts_key(code) => {
                if let Some(index) = self.cursor_lane_index() {
                    let lane = &self.payload.lanes[index];
                    if lane.live {
                        match self.messenger.open_for_key(code, lane.target()) {
                            Ok(message_box) => {
                                self.message_box = Some((DrawerTarget::Lane(index), message_box))
                            }
                            Err(reason) => self.notice = Some(reason),
                        }
                    } else {
                        self.notice = Some(format!("{}: not running", lane.target()));
                    }
                }
            }
            KeyCode::Char('@')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if !self.assistant_available {
                    self.notice = Some("assistant plugin is not enabled".to_owned());
                } else {
                    let selected_session = self.cursor_lane().map(Lane::target);
                    let message_box = MessageBox::for_assistant(selected_session.as_deref());
                    self.message_box = Some((
                        DrawerTarget::Assistant { selected_session },
                        message_box,
                    ));
                }
            }
            KeyCode::Tab | KeyCode::Char('.') => self.select_message(1),
            KeyCode::BackTab | KeyCode::Char(',') => self.select_message(-1),
            KeyCode::Char('n') => self.jump_to_now(),
            KeyCode::Char('g') => self.pan(-self.left),
            KeyCode::Esc if count.is_some() => {}
            KeyCode::Esc => {
                if self.message.is_some() {
                    self.message = None;
                } else if !self.search.is_empty() {
                    self.search.clear();
                } else {
                    self.host_filter = None;
                }
            }
            KeyCode::Char('r') => self.cycle_host_filter(),
            KeyCode::Char('s') => self.show_sys = !self.show_sys,
            KeyCode::Char('i') => self.hide_idle = !self.hide_idle,
            KeyCode::Char('C') => self.panel = Some(Panel::default()),
            KeyCode::Char('/') => self.searching = true,
            _ => {}
        }
        self.keep_cursor_visible();
    }

    pub fn handle_paste(&mut self, text: &str) {
        if let Some((_, message_box)) = &mut self.message_box {
            message_box.handle_paste(text);
        } else {
            self.confirm_stop = None;
        }
    }

    pub fn message_timeout(&self) -> Option<std::time::Duration> {
        self.message_box
            .as_ref()
            .and_then(|(_, message_box)| message_box.pending_timeout())
    }

    pub fn poll_message_submit(&mut self) {
        if let Some((target, mut message_box)) = self.message_box.take() {
            if let Some(text) = message_box.poll_submit() {
                self.send_message = Some(self.outgoing_message(target, text));
            } else {
                self.message_box = Some((target, message_box));
            }
        }
    }

    fn outgoing_message(&self, target: DrawerTarget, text: String) -> OutgoingMessage {
        match target {
            DrawerTarget::Lane(lane_index) => {
                let lane = &self.payload.lanes[lane_index];
                OutgoingMessage::Agent {
                    sid: lane.sid.clone(),
                    name: lane.target(),
                    text,
                }
            }
            DrawerTarget::Assistant { selected_session } => OutgoingMessage::Assistant {
                selected_session,
                text,
            },
        }
    }

    fn show_cursor_lane(&mut self, show: Show) {
        self.goto = self.cursor_lane_index().map(|lane| (show, lane));
    }

    fn arm_stop_cursor_lane(&mut self) {
        let Some(index) = self.cursor_lane_index() else {
            return;
        };
        let lane = &self.payload.lanes[index];
        let target = lane.target();
        if !lane.live || lane.state == "ended" {
            self.notice = Some(format!("{target}: not running"));
            return;
        }
        if lane.guarded || lane.hub() {
            self.notice =
                Some(stop::assistant_guard_reason(&target, lane.host.is_some()).to_string());
            return;
        }
        let remote = lane.host.is_some();
        let token = if remote {
            target.clone()
        } else {
            lane.sid.clone()
        };
        self.confirm_stop = Some(StopRequest {
            token,
            display_name: target,
            sid: lane.sid.clone(),
            remote,
        });
    }

    fn cursor_lane_row(&self) -> Option<LaneRow> {
        let cursor = self.cursor_lane_index()?;
        self.rows().into_iter().find_map(|item| match item {
            RowItem::Lane(row) if row.index == cursor => Some(row),
            _ => None,
        })
    }

    /// The `included` lanes of the cursor lane's group, and where the cursor lane sits in them.
    fn cursor_group_lanes(&self, included: impl Fn(&Lane) -> bool) -> Option<CursorGroup> {
        let cursor = self.cursor_lane_index()?;
        let (group, lanes) = self
            .group_lane_levels(included)
            .into_iter()
            .find(|(_, lanes)| lanes.iter().any(|&(index, _)| index == cursor))?;
        let position = lanes.iter().position(|&(index, _)| index == cursor)?;
        Some(CursorGroup {
            group,
            position,
            lanes,
        })
    }

    fn save_group_order(&mut self, group_index: usize, lanes: &[(usize, u8)]) {
        let group_key = self.payload.groups[group_index].key.clone();
        let order = lanes
            .iter()
            .map(|&(index, _)| self.payload.lanes[index].sid.clone())
            .collect();
        self.identity.set_group_order(&group_key, order);
    }

    /// `h`: fold deeper lanes under the cursor lane only (or, if already folded or a leaf, fold
    /// its enclosing shallower lane and move cursor there).
    fn close_level(&mut self) {
        let Some(row) = self.cursor_lane_row() else {
            return;
        };
        if row.has_nested && row.hidden_children == 0 {
            let sid = self.payload.lanes[row.index].sid.clone();
            self.identity.set_collapsed(&sid, true);
            self.identity_dirty = true;
        } else if let Some(parent_index) = row.enclosing_parent {
            let parent_sid = self.payload.lanes[parent_index].sid.clone();
            self.identity.set_collapsed(&parent_sid, true);
            self.cursor = Some(Cursor::Lane(parent_index));
            self.identity_dirty = true;
            self.ensure_cursor_row_visible();
        }
    }

    /// `l`: unfold deeper lanes under the cursor lane only.
    fn open_level(&mut self) {
        let Some(row) = self.cursor_lane_row() else {
            return;
        };
        if row.hidden_children > 0 {
            let sid = self.payload.lanes[row.index].sid.clone();
            self.identity.set_collapsed(&sid, false);
            self.identity_dirty = true;
        }
    }

    /// Preceding visible lane in the same group as `cursor`, if any.
    fn previous_visible_in_group(&self, cursor: usize) -> Option<LaneRow> {
        let mut previous = None;
        for item in self.rows() {
            match item {
                RowItem::Group { .. } => previous = None,
                RowItem::Lane(row) if row.index == cursor => return previous,
                RowItem::Lane(row) => previous = Some(row),
            }
        }
        None
    }

    /// `J` (`delta > 0`) / `K` (`delta < 0`): move what the cursor is on down or up.
    fn move_cursor_row(&mut self, delta: i64) {
        match self.cursor {
            Some(Cursor::Group(group)) => self.move_group(group, delta),
            _ => self.move_cursor_lane(delta),
        }
    }

    /// The next group on screen below (`delta > 0`) or above `group`.
    fn neighbour_group(&self, group: usize, delta: i64) -> Option<usize> {
        let on_screen: Vec<usize> = self
            .group_lane_levels(|lane| self.lane_shown(lane))
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        let position = on_screen.iter().position(|&index| index == group)?;
        let neighbour = position.checked_add_signed(delta as isize)?;
        on_screen.get(neighbour).copied()
    }

    /// The saved group order, then the groups it does not hold yet.
    fn full_group_order(&self) -> Vec<String> {
        let mut order = self.identity.order_of_groups.clone();
        for index in self.ordered_groups() {
            let key = &self.payload.groups[index].key;
            if !order.contains(key) {
                order.push(key.clone());
            }
        }
        order
    }

    /// Move a group past the next one on screen; groups not on screen keep their saved place.
    fn move_group(&mut self, group: usize, delta: i64) {
        let Some(neighbour) = self.neighbour_group(group, delta) else {
            return;
        };

        let mut order = self.full_group_order();
        let moved = &self.payload.groups[group].key;
        order.retain(|key| key != moved);
        let beside = saved_position(&order, &self.payload.groups[neighbour].key);
        order.insert(beside + usize::from(delta > 0), moved.clone());
        self.identity.order_of_groups = order;
        self.identity_dirty = true;
        self.ensure_cursor_row_visible();
    }

    /// `J` / `K` on a session: move the cursor lane (and the lanes nested under it) within its
    /// own group, enforcing the outline invariant, or past the group's edge into the next. What
    /// is on screen decides where it goes; the saved order is the unfiltered one, so hidden lanes
    /// keep their place.
    fn move_cursor_lane(&mut self, delta: i64) {
        let Some(outline) = self.cursor_group_lanes(|_| true) else {
            return;
        };
        let Some(on_screen) = self.cursor_group_lanes(|lane| self.lane_shown(lane)) else {
            return;
        };
        let level = on_screen.lanes[on_screen.position].1;
        let mut order = outline.lanes;
        let end = span_deeper(&order, outline.position + 1, order[outline.position].1);
        let block: Vec<(usize, u8)> = order.drain(outline.position..end).collect();
        let shown_in_block = block
            .iter()
            .filter(|&&(index, _)| self.lane_index_shown(index))
            .count();

        let insert_at = if delta > 0 {
            let below = on_screen.position + shown_in_block;
            if below >= on_screen.lanes.len() {
                return self.leave_group(outline.group, &block, delta);
            }
            self.lane_to_follow(&on_screen.lanes, below, level)
                .map(|lane| self.place_after(&order, lane, level))
        } else {
            if on_screen.position == 0 {
                return self.leave_group(outline.group, &block, delta);
            }
            self.lane_to_precede(&on_screen.lanes, on_screen.position, level)
                .map(|lane| self.place_before(&order, lane, level))
        };
        match insert_at {
            Ok(insert_at) => {
                let block = shifted(&block, level);
                self.store_levels(&block);
                order.splice(insert_at..insert_at, block);
                self.save_group_order(outline.group, &order);
                self.identity_dirty = true;
                self.ensure_cursor_row_visible();
            }
            Err(refusal) => self.notice = Some(refusal),
        }
    }

    /// Ask for the block to move to the next group on screen: a change to its records, which the
    /// run loop makes. [`Self::regrouped`] then moves it on screen.
    fn leave_group(&mut self, group: usize, block: &[(usize, u8)], delta: i64) {
        let Some(neighbour) = self.neighbour_group(group, delta) else {
            return;
        };
        let from = self.payload.groups[group].key.clone();
        let to = self.payload.groups[neighbour].key.clone();
        if from == SYSTEM_GROUP || to == SYSTEM_GROUP {
            self.notice = Some(format!("{SYSTEM_GROUP} is for tx's own sessions"));
            return;
        }
        if let Some(&(remote, _)) = block
            .iter()
            .find(|&&(index, _)| self.payload.lanes[index].host.is_some())
        {
            self.notice = Some(format!(
                "{}: a remote session can't change group from here",
                self.outline_name(remote)
            ));
            return;
        }
        let sids = block
            .iter()
            .map(|&(index, _)| self.payload.lanes[index].sid.clone())
            .collect();
        self.regroup = Some(Regroup {
            sids,
            from,
            to,
            down: delta > 0,
        });
    }

    /// The records are in their new group: move the block there on screen, at the top level.
    pub fn regrouped(&mut self, regroup: &Regroup) {
        let groups = (
            self.group_index(&regroup.from),
            self.group_index(&regroup.to),
        );
        let (Some(from), Some(to)) = groups else {
            return;
        };
        let mut outline: HashMap<usize, Vec<(usize, u8)>> =
            self.group_lane_levels(|_| true).into_iter().collect();
        let (block, left): (Vec<_>, Vec<_>) = outline
            .remove(&from)
            .unwrap_or_default()
            .into_iter()
            .partition(|&(index, _)| regroup.sids.contains(&self.payload.lanes[index].sid));
        let block = shifted(&block, MIN_LEVEL);
        let mut joined = outline.remove(&to).unwrap_or_default();
        let spawned_by_the_block: Vec<(usize, u8)> = joined
            .iter()
            .filter(|&&(index, _)| {
                let spawner = &self.payload.lanes[index].parent_sid;
                spawner
                    .as_ref()
                    .is_some_and(|sid| regroup.sids.contains(sid))
            })
            .copied()
            .collect();
        let insert_at = if regroup.down { 0 } else { joined.len() };
        joined.splice(insert_at..insert_at, block.iter().copied());

        for &(index, _) in &block {
            self.payload.lanes[index].group = regroup.to.clone();
        }
        self.store_levels(&block);
        self.store_levels(&spawned_by_the_block);
        self.save_group_order(from, &left);
        self.save_group_order(to, &joined);
        // The groups sort by their oldest session until an order is saved: keep them in place.
        self.identity.order_of_groups = self.full_group_order();
        self.identity_dirty = true;
        self.ensure_cursor_row_visible();
        let moved = self.payload.lanes[block[0].0].target();
        self.status = Some(format!("{moved}: moved to {}", regroup.to));
    }

    /// The lane a block at `level` lands after when it moves down past `lanes[below]`.
    fn lane_to_follow(
        &self,
        lanes: &[(usize, u8)],
        below: usize,
        level: u8,
    ) -> Result<usize, String> {
        let (next, next_level) = lanes[below];
        let next_end = span_deeper(lanes, below + 1, level.min(next_level));
        if next_level >= level {
            return Ok(lanes[next_end - 1].0);
        }
        let next_lane = &self.payload.lanes[next];
        let folded = next_end > below + 1
            && self.search.is_empty()
            && self.identity.is_collapsed(&next_lane.sid);
        if folded {
            return Err(format!("unfold {} first", next_lane.target()));
        }
        if next_level + 1 < level {
            return Err("cannot move level 3 directly below level 1".to_owned());
        }
        Ok(next)
    }

    /// The lane a block at `level` lands before when it moves up from `position`.
    fn lane_to_precede(
        &self,
        lanes: &[(usize, u8)],
        position: usize,
        level: u8,
    ) -> Result<usize, String> {
        let above = position - 1;
        if lanes[above].1 >= level {
            let start = lanes[..=above]
                .iter()
                .rposition(|&(_, lane_level)| lane_level <= level)
                .unwrap_or(0);
            return Ok(lanes[start].0);
        }
        let parent = lanes[above].0;
        let Some(visible_above) = self.previous_visible_in_group(parent) else {
            return Err("already at top; press H to make top level".to_owned());
        };
        if visible_above.hidden_children > 0 {
            let name = self.payload.lanes[visible_above.index].target();
            return Err(format!("unfold {name} first"));
        }
        if lanes[above - 1].1 + 1 < level {
            return Err("cannot move level 3 directly below level 1".to_owned());
        }
        Ok(parent)
    }

    /// Where a block at `level` goes in `order` to follow `lane` and the hidden lanes under it.
    fn place_after(&self, order: &[(usize, u8)], lane: usize, level: u8) -> usize {
        let mut place = position_of(order, lane) + 1;
        while order
            .get(place)
            .is_some_and(|&(index, deeper)| deeper > level && !self.lane_index_shown(index))
        {
            place += 1;
        }
        place
    }

    /// Where a block at `level` goes in `order` to precede `lane` and the hidden lanes it is
    /// nested under.
    fn place_before(&self, order: &[(usize, u8)], lane: usize, level: u8) -> usize {
        let mut place = position_of(order, lane);
        while place > 0 && order[place].1 > level && !self.lane_index_shown(order[place - 1].0) {
            place -= 1;
        }
        place
    }

    fn lane_index_shown(&self, index: usize) -> bool {
        self.lane_shown(&self.payload.lanes[index])
    }

    fn stored_level(&self, index: usize) -> Option<u8> {
        self.identity.level_of(&self.payload.lanes[index].sid)
    }

    fn store_levels(&mut self, lanes: &[(usize, u8)]) {
        for &(index, level) in lanes {
            self.identity
                .set_level(&self.payload.lanes[index].sid, level);
        }
    }

    /// `H` (`delta < 0`) outdents (`3 → 2 → 1`); `L` (`delta > 0`) indents (`1 → 2 → 3`),
    /// enforcing the strict outline guards.
    ///
    /// What is on screen decides the lane's level, what it can nest under and what it carries.
    /// The unfiltered outline, which may hold the lane at another level under a hidden session,
    /// adds the hidden sessions that shift with it and gives the order to save.
    fn step_cursor_level(&mut self, delta: i8) {
        let Some(row) = self.cursor_lane_row() else {
            return;
        };
        let new_level = (row.level as i8 + delta).clamp(MIN_LEVEL as i8, MAX_LEVEL as i8) as u8;
        if new_level == row.level {
            return;
        }
        let target = self.payload.lanes[row.index].target();
        if new_level > row.level
            && let Some(refusal) = self.nesting_refusal(row.index, new_level)
        {
            self.notice = Some(format!("{target}: {refusal}"));
            return;
        }
        let Some(outline) = self.cursor_group_lanes(|_| true) else {
            return;
        };
        let Some(on_screen) = self.cursor_group_lanes(|lane| self.lane_shown(lane)) else {
            return;
        };
        let carried = shifted(&self.carried_lanes(&outline, &on_screen), new_level);
        let (within_limit, past_limit): (Vec<_>, Vec<_>) =
            carried.iter().partition(|&&(_, level)| level <= MAX_LEVEL);
        if new_level > row.level
            && let Some(&(too_deep, _)) = past_limit.first()
        {
            self.notice = Some(format!(
                "{target}: nested {} cannot go deeper than level {MAX_LEVEL}",
                self.outline_name(too_deep)
            ));
            return;
        }

        let order = self.order_after_level_change(&outline, &on_screen, &carried);
        self.store_levels(&self.levels_from_spawners(&on_screen, &carried));
        // One still past the limit after an outdent keeps following its spawner: a stored level
        // would put it beside that spawner for good.
        self.store_levels(&within_limit);
        // A session spawned after the order was saved takes its place from the levels around it:
        // save it where it is, or the new levels would move it.
        let group_key = &self.payload.groups[outline.group].key;
        if order != outline.lanes || self.identity.group_order(group_key).is_some() {
            self.save_group_order(outline.group, &order);
        }
        self.identity_dirty = true;
        self.ensure_cursor_row_visible();
        self.status = Some(format!("{target}: level {new_level}"));
    }

    /// The cursor lane and the lanes a level change carries with it, at their current levels:
    /// those nested under it on screen, and the hidden ones nested under any of these.
    fn carried_lanes(&self, outline: &CursorGroup, on_screen: &CursorGroup) -> Vec<(usize, u8)> {
        let level = on_screen.lanes[on_screen.position].1;
        let nested_end = span_deeper(&on_screen.lanes, on_screen.position + 1, level);
        let nested_on_screen = &on_screen.lanes[on_screen.position..nested_end];

        let from_cursor = &outline.lanes[outline.position..];
        let spawner_of = self.spawners(&indexes(from_cursor));
        let mut carried = vec![nested_on_screen[0]];
        for (offset, &(index, level)) in from_cursor.iter().enumerate().skip(1) {
            let current_level = if self.lane_index_shown(index) {
                level_in(nested_on_screen, index)
            } else {
                // Hidden sessions above take up levels, and the unfiltered outline stops at
                // `MAX_LEVEL`: there, a session shows beside its spawner, not under it.
                let spawner_at_the_limit = spawner_of.get(&index).copied().filter(|&spawner| {
                    level == MAX_LEVEL
                        && level_in(from_cursor, spawner) == Some(MAX_LEVEL)
                        && self.stored_level(index).is_none()
                });
                spawner_at_the_limit
                    .or_else(|| enclosing_lane(from_cursor, offset))
                    .and_then(|parent| level_in(&carried, parent))
                    .map(|parent_level| parent_level + 1)
            };
            carried.extend(current_level.map(|level| (index, level)));
        }
        carried
    }

    /// The lanes on screen that take their level from a `carried` spawner without being nested
    /// under the cursor lane, at the level they take now.
    fn levels_from_spawners(
        &self,
        on_screen: &CursorGroup,
        carried: &[(usize, u8)],
    ) -> Vec<(usize, u8)> {
        let spawner_on_screen = self.spawners(&indexes(&on_screen.lanes));
        indexes(&on_screen.lanes)
            .into_iter()
            .filter(|index| {
                let spawner = spawner_on_screen.get(index);
                level_in(carried, *index).is_none()
                    && spawner.is_some_and(|&spawner| level_in(carried, spawner).is_some())
                    && self.stored_level(*index).is_none()
            })
            .map(|index| (index, self.desired_level(index, &spawner_on_screen)))
            .collect()
    }

    /// The group's order, with the levels from before, once the `carried` lanes are at their new
    /// ones: they stay where they are, in one run with what else is nested under them, or drop
    /// below the lanes this run would otherwise take in, on screen or in the unfiltered outline.
    fn order_after_level_change(
        &self,
        outline: &CursorGroup,
        on_screen: &CursorGroup,
        carried: &[(usize, u8)],
    ) -> Vec<(usize, u8)> {
        let new_level = carried[0].1;
        let (above, from_cursor) = outline.lanes.split_at(outline.position);
        let mut run = Vec::new();
        // Nested under the run in the unfiltered outline only, starting with a lane on screen.
        let mut along: Vec<(usize, u8)> = Vec::new();
        let mut others = Vec::new();
        for (offset, &lane) in from_cursor.iter().enumerate() {
            let nested = enclosing_lane(from_cursor, offset).is_some_and(|parent| {
                level_in(carried, parent).is_some() || level_in(&along, parent).is_some()
            });
            let level_on_screen = level_in(&on_screen.lanes, lane.0);
            if level_in(carried, lane.0).is_some() {
                run.push(lane);
            } else if nested
                && (!along.is_empty() || level_on_screen.is_some_and(|level| level <= new_level))
            {
                along.push(lane);
            } else {
                others.push(lane);
            }
        }

        let spawner_on_screen = self.spawners(&indexes(&on_screen.lanes));
        let mut place = 0;
        while let Some(&(_, level)) = others.get(place) {
            let taken_in_on_screen = others[place..]
                .iter()
                .position(|&(index, _)| self.lane_index_shown(index))
                .map(|offset| place + offset)
                .filter(|&next| {
                    along.is_empty()
                        && self.desired_level(others[next].0, &spawner_on_screen) > new_level
                });
            place = match taken_in_on_screen {
                Some(next) => next + 1,
                None if level > new_level => place + 1,
                None => break,
            };
        }
        let (passed, below) = others.split_at(place);
        [above, passed, &run, &along, below].concat()
    }

    /// Why the visible lane above `lane` cannot take it in at `new_level`, if it can't.
    fn nesting_refusal(&self, lane: usize, new_level: u8) -> Option<String> {
        let Some(above) = self.previous_visible_in_group(lane) else {
            return Some("no session above to nest under".to_owned());
        };
        if above.hidden_children > 0 && new_level > above.level {
            let above_name = self.payload.lanes[above.index].target();
            return Some(format!("unfold {above_name} first to nest under it"));
        }
        (new_level > above.level + 1).then(|| {
            format!(
                "cannot set level {new_level} directly below level {}",
                above.level
            )
        })
    }

    /// The lane's name for a notice, marked when a filter or a fold keeps it off screen.
    fn outline_name(&self, index: usize) -> String {
        let name = self.payload.lanes[index].target();
        if self.visible_lanes().contains(&index) {
            name
        } else {
            format!("{name} (hidden)")
        }
    }

    fn keep_cursor_visible(&mut self) {
        let visible = self
            .rows()
            .iter()
            .any(|row| Some(row.cursor()) == self.cursor);
        if !visible {
            self.cursor = self.first_lane();
            self.message = None;
        }
    }

    // ----- settings --------------------------------------------------------------------------

    pub fn declarations(&self) -> Vec<Setting> {
        declarations()
    }

    /// A failure to tell the operator about, a line each. The open panel shows all of it, since
    /// the panel covers the status line; with no panel, the first line is the notice.
    pub fn report(&mut self, lines: Vec<String>) {
        match &mut self.panel {
            Some(panel) => panel.error = lines,
            None => self.notice = lines.into_iter().next(),
        }
    }

    /// Change a setting for this run only (a key, not the panel): `config.yaml` keeps its value.
    pub fn set_for_run(&mut self, key: &str, value: Value) {
        let mut values = self.values.clone();
        values.insert(key.to_owned(), value);
        self.apply_values(values, &[key.to_owned()]);
    }

    /// The panel's change landed in `config.yaml`: it is saved and in effect.
    pub fn saved_setting(&mut self, key: &str, value: Value) {
        self.saved.insert(key.to_owned(), value.clone());
        self.set_for_run(key, value);
    }

    /// The panel's reset landed in `config.yaml`: the key is gone and its default is in effect.
    pub fn reset_setting(&mut self, key: &str) {
        self.saved.remove(key);
        let mut values = self.values.clone();
        values.remove(key);
        self.apply_values(values, &[key.to_owned()]);
    }

    /// `config.yaml` changed on disk (a hand edit): the keys that changed there take their new
    /// saved value, or their default when removed; the rest keep this run's value.
    pub fn reloaded(&mut self, saved: Values, changed: &[String]) {
        let mut values = self.values.clone();
        for key in changed {
            match saved.get(key) {
                Some(value) => values.insert(key.clone(), value.clone()),
                None => values.remove(key),
            };
        }
        self.saved = saved;
        self.apply_values(values, changed);
    }

    /// Take `values` if they parse (else keep the current ones and say why), then bring the
    /// view in line with the `changed` keys.
    fn apply_values(&mut self, values: Values, changed: &[String]) {
        match Settings::parse(&self.declarations(), &values) {
            Ok(settings) => {
                self.values = values;
                self.settings = settings;
            }
            Err(error) => {
                self.report(vec![error]);
                return;
            }
        }
        if changed.iter().any(|key| key == "window") {
            self.resized();
        }
        self.keep_cursor_visible();
        let height = usize::from(self.geometry.lanes.height.max(1));
        self.row_scroll = self
            .row_scroll
            .min(self.rows().len().saturating_sub(height));
    }

    /// Settings whose value for this run differs from the saved one, with this run's value.
    pub fn run_notes(&self) -> BTreeMap<&'static str, String> {
        let declarations = self.declarations();
        declarations
            .iter()
            .filter(|setting| {
                value_of(&declarations, &self.values, setting.key)
                    != value_of(&declarations, &self.saved, setting.key)
            })
            .map(|setting| {
                (
                    setting.key,
                    display(value_of(&declarations, &self.values, setting.key)),
                )
            })
            .collect()
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.search.clear();
                self.searching = false;
            }
            KeyCode::Enter => self.searching = false,
            KeyCode::Backspace => {
                self.search.pop();
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.quit = true;
            }
            KeyCode::Char(character) => self.search.push(character),
            _ => {}
        }
        // A search is for a session: leave the header for the first match.
        if !self.search.is_empty() && matches!(self.cursor, Some(Cursor::Group(_))) {
            self.cursor = self.first_lane();
        }
        self.keep_cursor_visible();
        let height = usize::from(self.geometry.lanes.height.max(1));
        self.row_scroll = self
            .row_scroll
            .min(self.rows().len().saturating_sub(height));
    }

    fn inside(rect: Rect, column: u16, row: u16) -> bool {
        column >= rect.x
            && column < rect.x + rect.width
            && row >= rect.y
            && row < rect.y + rect.height
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        let (column, row) = (mouse.column, mouse.row);
        let control = mouse.modifiers.contains(KeyModifiers::CONTROL);
        let over_canvas = Self::inside(self.geometry.canvas, column, row)
            || Self::inside(self.geometry.axis, column, row);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let direction: i64 = if mouse.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                if control && over_canvas {
                    let canvas_column = i64::from(column) - i64::from(self.geometry.canvas.x);
                    let minute = self.minute_at(canvas_column);
                    let zoom =
                        (self.zoom as i64 + direction).clamp(0, ZOOM_LEVELS.len() as i64 - 1);
                    self.zoom_to(zoom as usize, minute, canvas_column as f64);
                } else if over_canvas {
                    self.pan(direction as f64 * 3.0 * self.minutes_per_column());
                } else {
                    let total = self.rows().len();
                    let height = usize::from(self.geometry.lanes.height.max(1));
                    let maximum = total.saturating_sub(height) as i64;
                    self.row_scroll =
                        (self.row_scroll as i64 + direction).clamp(0, maximum) as usize;
                }
            }
            // A click only focuses the pane; on the canvas it can start a drag.
            MouseEventKind::Down(MouseButton::Left) => {
                self.confirm_stop = None;
                self.drag = over_canvas.then_some((column, self.left));
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some((start_column, start_left)) = self.drag {
                    let delta = i64::from(start_column) - i64::from(column);
                    let target = start_left + delta as f64 * self.minutes_per_column();
                    self.pan(target - self.left);
                }
            }
            MouseEventKind::Up(_) => self.drag = None,
            _ => {}
        }
    }

    /// The terminal changed size: re-fit the window (unless zoomed by hand), re-glue to now.
    pub fn resized(&mut self) {
        if !self.custom_zoom || ZOOM_LEVELS[self.zoom] * self.canvas_width() >= self.window() {
            self.fit_initial();
        } else if self.follow {
            self.jump_to_now();
        }
    }

    /// A fresh payload from the refresh tick: keep the cursor by session id or group
    /// key and the selected message by time, keep following.
    pub fn refresh(&mut self, payload: Payload, now_seconds: f64) {
        let cursor_sid = self.cursor_lane().map(|lane| lane.sid.clone());
        let cursor_group = self.cursor_group_key();
        let message_at = self.selected_message().map(|edge| edge.at);
        self.payload = payload;
        self.now = self.payload.minutes(now_seconds);
        if self.follow {
            self.jump_to_now();
        } else {
            self.pan(0.0);
        }
        self.cursor = cursor_sid
            .and_then(|sid| self.payload.lanes.iter().position(|lane| lane.sid == sid))
            .map(Cursor::Lane)
            .or_else(|| Some(Cursor::Group(self.group_index(&cursor_group?)?)));
        self.keep_cursor_visible();
        if let Some(armed) = &self.confirm_stop {
            let still_selected_and_live = self
                .cursor_lane()
                .is_some_and(|lane| lane.sid == armed.sid && lane.live && lane.state != "ended");
            if !still_selected_and_live {
                self.confirm_stop = None;
            }
        }
        self.message = message_at.and_then(|at| {
            self.messages()
                .into_iter()
                .find(|index| self.payload.edges[*index].at == at)
        });
        let height = usize::from(self.geometry.lanes.height.max(1));
        self.row_scroll = self
            .row_scroll
            .min(self.rows().len().saturating_sub(height));
        self.ensure_cursor_row_visible();
    }

    // ----- footer text -----------------------------------------------------------------------

    pub fn status_line(&self) -> String {
        if let Some(armed) = &self.confirm_stop {
            return stop::confirm_banner(&armed.display_name);
        }
        if let Some(notice) = &self.notice {
            return notice.clone();
        }
        if let Some(status) = &self.status {
            return status.clone();
        }
        let summary = match self.cursor {
            None => return "no lanes in the window".to_owned(),
            Some(Cursor::Group(index)) => self.group_summary(index),
            Some(Cursor::Lane(index)) => self.payload.lanes[index].metadata.summary(),
        };
        match self.selected_message() {
            Some(edge) => {
                let (sender, receiver) = self.message_parties(edge);
                let verb = match edge.kind {
                    EdgeKind::Message => "",
                    EdgeKind::Spawn => " · spawned",
                    EdgeKind::Resume => " · resumed",
                };
                format!(
                    "{summary} · {} · {sender} → {receiver}{verb}: {}",
                    super::clock::short_time(self.payload.timestamp(edge.at)),
                    first_line(&edge.snippet)
                )
            }
            None => {
                let Some(lane) = self.cursor_lane() else {
                    return summary;
                };
                let messages = self.lane_messages().len();
                let mut parts = vec![summary];
                if let Some(host) = &lane.host {
                    parts.push(host.clone());
                }
                parts.push(lane.name.clone());
                let show_tags =
                    lane.tags.len() > 1 || lane.tags.iter().any(|tag| tag != &lane.group);
                if show_tags {
                    parts.push(format!("[{}]", lane.tags.join(", ")));
                }
                parts.push(lane.meta.clone());
                parts.push(format!("{messages} messages"));
                parts.join(" · ")
            }
        }
    }

    fn group_summary(&self, group: usize) -> String {
        let sessions = self
            .rows()
            .into_iter()
            .find_map(|row| match row {
                RowItem::Group { index, total } if index == group => Some(total),
                _ => None,
            })
            .unwrap_or(0);
        let plural = if sessions == 1 { "" } else { "s" };
        format!(
            "{} · {sessions} session{plural}",
            self.payload.groups[group].key
        )
    }

    pub fn hint_line(&self) -> String {
        if self.searching {
            return format!("search: {}▏", self.search);
        }
        let minutes_per_column = self.minutes_per_column();
        let (scale, unit) = if minutes_per_column >= 60.0 {
            (minutes_per_column / 60.0, "h")
        } else if minutes_per_column >= 1.0 {
            (minutes_per_column, "m")
        } else {
            (minutes_per_column * 60.0, "s")
        };
        let scale = format!("{scale:.1}");
        let zoom = format!(
            "{}{unit}/col",
            scale.trim_end_matches('0').trim_end_matches('.')
        );
        let mut flags: Vec<String> = Vec::new();
        if let Some(host) = &self.host_filter {
            flags.push(format!("host:{host}"));
        }
        if !self.search.is_empty() {
            flags.push(format!("/{}", self.search));
        }
        if self.show_sys {
            flags.push("sys".to_owned());
        }
        if self.hide_idle {
            flags.push("no-idle".to_owned());
        }
        if self.follow {
            flags.push("follow".to_owned());
        }
        let host_hint = if self.available_hosts().is_empty() {
            ""
        } else {
            "  r host"
        };
        let message_hint = self.messenger.key_hint();
        let count = self
            .count
            .map_or_else(String::new, |count| format!("{count}  "));
        format!(
            "{count}h/l fold  H/L lvl  J/K move  ←/→ pan  [] zoom  j/k  ⏎ peek  f/a/p  {message_hint}  @ ask  A artifacts  d ^y kill  tab  /{host_hint}  s/i  n  C cfg  q   {zoom} {}",
            flags.join(" ")
        )
    }
}

struct CursorGroup {
    group: usize,
    position: usize,
    lanes: Vec<(usize, u8)>,
}

/// First index at or after `from` whose level is no deeper than `level`.
fn span_deeper(lanes: &[(usize, u8)], from: usize, level: u8) -> usize {
    let mut end = from;
    while end < lanes.len() && lanes[end].1 > level {
        end += 1;
    }
    end
}

/// `block` with every level shifted alike, so that its first lane is at `level`.
fn shifted(block: &[(usize, u8)], level: u8) -> Vec<(usize, u8)> {
    let top = block[0].1;
    block
        .iter()
        .map(|&(index, lane_level)| (index, lane_level + level - top))
        .collect()
}

fn indexes(lanes: &[(usize, u8)]) -> Vec<usize> {
    lanes.iter().map(|&(index, _)| index).collect()
}

fn level_in(lanes: &[(usize, u8)], lane: usize) -> Option<u8> {
    lanes
        .iter()
        .find(|&&(index, _)| index == lane)
        .map(|&(_, level)| level)
}

/// The lane that the one at `position` is nested under, if it is in `lanes`.
fn enclosing_lane(lanes: &[(usize, u8)], position: usize) -> Option<usize> {
    lanes[..position]
        .iter()
        .rfind(|&&(_, level)| level < lanes[position].1)
        .map(|&(index, _)| index)
}

fn position_of(lanes: &[(usize, u8)], lane: usize) -> usize {
    lanes
        .iter()
        .position(|&(index, _)| index == lane)
        .expect("a lane on screen is in its group's outline")
}

pub fn first_line(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").to_owned();
    if lines.next().is_some() {
        format!("{first} ⏎")
    } else {
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Day, Group};

    fn lane(name: &str, group: &str, a: f64, b: f64) -> Lane {
        Lane {
            sid: format!("sid-{name}"),
            name: name.into(),
            host: None,
            group: group.into(),
            tags: vec![group.into()],
            parent_sid: None,
            meta: "claude · alive · 3 msgs".into(),
            metadata: Default::default(),
            blurb: "hello".into(),
            state: "alive".into(),
            waiting: false,
            waiting_on: None,
            sys: false,
            guarded: false,
            live: true,
            attached: false,
            kill: None,
            a,
            b,
            segs: vec![(a, b)],
            fsegs: vec![(a, b)],
            work: vec![(a, b)],
            activities: Vec::new(),
            events: Vec::new(),
            rows: Vec::new(),
        }
    }

    fn payload() -> Payload {
        Payload {
            epoch: 0.0,
            t1: 600.0,
            days: vec![Day {
                offset: 0.0,
                label: "Thu Jan 01".into(),
                weekend: false,
            }],
            groups: vec![
                Group {
                    key: "alpha".into(),
                    cube: 210,
                },
                Group {
                    key: "beta".into(),
                    cube: 167,
                },
            ],
            lanes: vec![
                lane("one", "alpha", 10.0, 500.0),
                lane("two", "beta", 50.0, 600.0),
            ],
            edges: vec![
                Edge {
                    at: 450.0,
                    from: Some(0),
                    to: 1,
                    token: "one".into(),
                    snippet: "ping".into(),
                    kind: EdgeKind::Message,
                },
                Edge {
                    at: 480.0,
                    from: None,
                    to: 1,
                    token: "tx-assistant".into(),
                    snippet: "build the thing".into(),
                    kind: EdgeKind::Spawn,
                },
                Edge {
                    at: 600.0,
                    from: Some(1),
                    to: 0,
                    token: "two".into(),
                    snippet: "pong\nmore".into(),
                    kind: EdgeKind::Message,
                },
            ],
        }
    }

    fn window(duration: &str) -> Values {
        let mut values = Values::new();
        values.insert("window".to_owned(), duration.into());
        values
    }

    fn app() -> App {
        let mut app = App::new(payload(), 700.0 * 60.0, Values::new(), window("270m"));
        app.geometry.canvas = Rect::new(20, 3, 60, 10);
        app.geometry.lanes = Rect::new(0, 3, 80, 10);
        app.fit_initial();
        app
    }

    #[test]
    fn initial_fit_glues_to_now() {
        let app = app();
        assert_eq!(app.minutes_per_column(), 4.5);
        assert!(app.follow);
        assert!((app.right() - 700.0).abs() < 1e-9);
        assert!((app.left - 430.0).abs() < 1e-9);
    }

    #[test]
    fn rows_group_lanes_and_cursor_walks_them() {
        let mut app = app();
        let summary: Vec<(bool, usize)> = app
            .rows()
            .into_iter()
            .map(|item| match item {
                RowItem::Group { index, .. } => (true, index),
                RowItem::Lane(row) => (false, row.index),
            })
            .collect();
        assert_eq!(summary, vec![(true, 0), (false, 0), (true, 1), (false, 1)]);
        assert_eq!(app.cursor, Some(Cursor::Lane(0)));
        for expected in [
            Cursor::Group(1),
            Cursor::Lane(1),
            Cursor::Group(0),
            Cursor::Lane(0),
        ] {
            app.handle_key(KeyEvent::from(KeyCode::Char('j')));
            assert_eq!(app.cursor, Some(expected));
        }
        app.handle_key(KeyEvent::from(KeyCode::Char('k')));
        assert_eq!(app.cursor, Some(Cursor::Group(0)));
    }

    /// One lane in each of `alpha`, `beta`, `gamma` and `delta`: lane and group indices agree.
    fn four_groups() -> Payload {
        let mut world = payload();
        for key in ["gamma", "delta"] {
            world.groups.push(Group {
                key: key.into(),
                cube: 0,
            });
            world.lanes.push(lane(key, key, 60.0, 500.0));
        }
        world
    }

    fn visible_groups(app: &App) -> Vec<&str> {
        app.rows()
            .into_iter()
            .filter_map(|item| match item {
                RowItem::Group { index, .. } => Some(app.payload.groups[index].key.as_str()),
                RowItem::Lane(_) => None,
            })
            .collect()
    }

    #[test]
    fn jk_on_a_header_moves_the_whole_group() {
        let mut app = app_with(four_groups());
        assert_eq!(visible_groups(&app), ["alpha", "beta", "gamma", "delta"]);

        app.cursor = Some(Cursor::Group(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('K')));
        assert!(!app.identity_dirty);

        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        assert!(app.identity_dirty);
        assert_eq!(visible_groups(&app), ["beta", "alpha", "gamma", "delta"]);
        assert_eq!(app.visible_lanes(), vec![1, 0, 2, 3]);
        assert_eq!(app.cursor, Some(Cursor::Group(0)));

        app.cursor = Some(Cursor::Group(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        assert_eq!(visible_groups(&app), ["beta", "alpha", "gamma", "delta"]);
        app.handle_key(KeyEvent::from(KeyCode::Char('K')));
        assert_eq!(visible_groups(&app), ["beta", "alpha", "delta", "gamma"]);
    }

    #[test]
    fn moving_a_group_keeps_the_place_of_groups_not_on_screen() {
        let mut app = app_with(four_groups());
        app.identity.order_of_groups = ["alpha", "absent", "beta", "gamma"]
            .map(String::from)
            .to_vec();
        app.payload.lanes[1].live = false;
        app.set_for_run("hide_ended", true.into());
        assert_eq!(visible_groups(&app), ["alpha", "gamma", "delta"]);

        app.cursor = Some(Cursor::Group(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('K')));
        assert_eq!(
            app.identity.order_of_groups,
            ["gamma", "alpha", "absent", "beta", "delta"]
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        assert_eq!(
            app.identity.order_of_groups,
            ["alpha", "gamma", "absent", "beta", "delta"]
        );
    }

    #[test]
    fn refresh_keeps_a_selected_header() {
        let mut app = app_with(four_groups());
        app.cursor = Some(Cursor::Group(2));
        let mut fresh = four_groups();
        fresh.groups.swap(0, 2);
        app.refresh(fresh, 700.0 * 60.0);
        assert_eq!(app.cursor, Some(Cursor::Group(0)));

        let mut without_gamma = four_groups();
        without_gamma.groups.remove(2);
        without_gamma.lanes.remove(2);
        app.refresh(without_gamma, 700.0 * 60.0);
        assert_eq!(app.cursor, Some(Cursor::Lane(0)));
    }

    #[test]
    fn lane_keys_do_nothing_on_a_header() {
        let mut app = app_with(four_groups());
        app.cursor = Some(Cursor::Group(1));
        let before = app.identity.clone();
        for key in "hlHLfapAmM".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(key)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.identity, before);
        assert_eq!(app.goto, None);
        assert!(!app.goto_peek);
        assert_eq!(app.artifacts, None);
        assert!(app.message_box.is_none());
        assert_eq!(app.cursor, Some(Cursor::Group(1)));
        assert_eq!(app.status_line(), "beta · 1 session");
    }

    #[test]
    fn a_search_from_a_header_lands_on_the_first_match() {
        let mut app = app_with(four_groups());
        app.cursor = Some(Cursor::Group(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        assert_eq!(app.cursor, Some(Cursor::Group(2)));
        for character in "gamma".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(character)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.cursor, Some(Cursor::Lane(2)));
    }

    fn press(app: &mut App, keys: &str) {
        for key in keys.chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(key)));
        }
    }

    /// The rows are four headers, each with its one lane.
    #[test]
    fn a_count_moves_that_many_rows_and_stops_at_the_ends() {
        let mut app = app_with(four_groups());
        assert_eq!(app.cursor, Some(Cursor::Lane(0)));
        press(&mut app, "3j");
        assert_eq!(app.cursor, Some(Cursor::Group(2)));
        press(&mut app, "2k");
        assert_eq!(app.cursor, Some(Cursor::Group(1)));
        press(&mut app, "10j");
        assert_eq!(app.cursor, Some(Cursor::Lane(3)));
        press(&mut app, "1j");
        assert_eq!(app.cursor, Some(Cursor::Lane(3)));
        press(&mut app, "99999999999999999999999999k");
        assert_eq!(app.cursor, Some(Cursor::Group(0)));
        press(&mut app, "2");
        app.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.cursor, Some(Cursor::Group(1)));
        press(&mut app, "0j");
        assert_eq!(app.cursor, Some(Cursor::Lane(1)));
    }

    #[test]
    fn any_other_key_clears_the_count_and_does_its_job() {
        let mut app = app_with(four_groups());
        press(&mut app, "12");
        assert!(app.hint_line().starts_with("12  "));
        press(&mut app, "s");
        assert!(app.show_sys);
        assert!(app.hint_line().starts_with("h/l"));
        press(&mut app, "j");
        assert_eq!(app.cursor, Some(Cursor::Group(1)));

        app.search = "a".into();
        press(&mut app, "3");
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.search, "a");
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.search, "");

        app.cursor = Some(Cursor::Group(0));
        press(&mut app, "3J");
        assert_eq!(visible_groups(&app), ["beta", "alpha", "gamma", "delta"]);
        press(&mut app, "/12");
        assert_eq!(app.search, "12");
    }

    /// Terminals send Ctrl-] as Ctrl-5.
    #[test]
    fn a_digit_with_ctrl_or_alt_is_no_count() {
        let mut app = app_with(four_groups());
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            app.handle_key(KeyEvent::new(KeyCode::Char('5'), modifiers));
            assert_eq!(app.count, None);
        }
    }

    #[test]
    fn a_loaded_order_starts_on_its_first_lane() {
        let mut app = app_with(four_groups());
        app.load_identity(IdentityStore {
            order_of_groups: vec!["gamma".into()],
            ..IdentityStore::default()
        });
        assert_eq!(visible_groups(&app), ["gamma", "alpha", "beta", "delta"]);
        assert_eq!(app.cursor, Some(Cursor::Lane(2)));
    }

    #[test]
    fn messages_include_spawns_and_cycle_by_time() {
        let mut app = app();
        assert_eq!(app.messages(), vec![0, 1, 2]);
        // lane "one" neither sent nor received the spawn
        assert_eq!(app.lane_messages(), vec![0, 2]);
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(app.message, Some(2));
        assert!(app.on_canvas(app.column_of(600.0)));
        assert!(app.status_line().ends_with("two → one: pong ⏎"));
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(app.message, Some(0));
        assert!(app.status_line().ends_with("one → two: ping"));
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(app.message, Some(1));
        assert!(
            app.status_line()
                .ends_with("tx-assistant → two · spawned: build the thing")
        );
    }

    #[test]
    fn a_thirty_minute_window_fits_exactly() {
        let mut app = App::new(payload(), 700.0 * 60.0, Values::new(), window("30m"));
        app.geometry.canvas = Rect::new(28, 3, 88, 10);
        app.fit_initial();
        assert_eq!(app.minutes_per_column(), 30.0 / 88.0);
        assert!((app.now - app.left - 30.0).abs() < 1e-9);
        assert!((app.right() - app.now).abs() < 1e-9);
        assert_eq!(app.column_of(app.now), 87);
        assert!(app.hint_line().contains("20.5s/col"));
        app.handle_key(KeyEvent::from(KeyCode::Char('[')));
        assert!((app.right() - app.left - 30.0).abs() < 1e-9);
    }

    #[test]
    fn resize_refits_until_zoomed_by_hand() {
        let mut app = App::new(payload(), 700.0 * 60.0, Values::new(), window("30m"));
        app.geometry.canvas = Rect::new(20, 3, 60, 10);
        app.fit_initial();
        assert_eq!(app.minutes_per_column(), 0.5);
        app.geometry.canvas.width = 120;
        app.resized();
        assert_eq!(app.minutes_per_column(), 0.25);
        app.geometry.canvas.width = 60;
        app.resized();
        app.handle_key(KeyEvent::from(KeyCode::Char(']')));
        app.geometry.canvas.width = 80;
        app.resized();
        assert_eq!(app.minutes_per_column(), 0.25);
        assert!(app.custom_zoom);
        app.geometry.canvas.width = 140;
        app.resized();
        assert!((app.right() - app.left - 30.0).abs() < 1e-9);
        assert!(!app.custom_zoom);
    }

    #[test]
    fn zoom_keeps_anchor_column() {
        let mut app = app();
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        let before = app.column_of(600.0);
        app.handle_key(KeyEvent::from(KeyCode::Char(']')));
        assert_eq!(app.minutes_per_column(), 2.0);
        assert_eq!(app.column_of(600.0), before);
        for _ in 0..4 {
            app.handle_key(KeyEvent::from(KeyCode::Char(']')));
        }
        assert_eq!(app.minutes_per_column(), 0.25);
    }

    #[test]
    fn search_input_and_escape() {
        let mut app = app();
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        app.handle_key(KeyEvent::from(KeyCode::Char('t')));
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.search, "t");
        assert!(!app.lane_matches(&app.payload.lanes[0]));
        assert!(app.lane_matches(&app.payload.lanes[1]));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.search.is_empty());
    }

    #[test]
    fn enter_requests_a_jump_and_a_notice_lasts_one_key() {
        let mut app = app();
        app.cursor = Some(Cursor::Lane(1));
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(app.goto_peek);
        assert_eq!(app.goto, None);
        app.goto_peek = false;
        app.handle_key(KeyEvent::from(KeyCode::Char('f')));
        assert_eq!(app.goto.take(), Some((Show::Focus, 1)));
        app.handle_key(KeyEvent::from(KeyCode::Char('a')));
        assert_eq!(app.goto.take(), Some((Show::AttachTo, 1)));
        app.handle_key(KeyEvent::from(KeyCode::Char('p')));
        assert_eq!(app.goto.take(), Some((Show::Popup, 1)));
        app.notice = Some("two: not attached to any pane".into());
        assert_eq!(app.status_line(), "two: not attached to any pane");
        app.handle_key(KeyEvent::from(KeyCode::Char('k')));
        assert_eq!(app.notice, None);
        assert_eq!(app.goto, None);
        assert!(!app.goto_peek);
        assert_eq!(app.status_line(), "beta · 1 session");
    }

    fn left_button(
        app: &mut App,
        kind: impl Fn(MouseButton) -> MouseEventKind,
        column: u16,
        row: u16,
    ) {
        app.handle_mouse(MouseEvent {
            kind: kind(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn a_click_changes_nothing() {
        let mut app = app();
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        let selected = app.message;
        assert!(selected.is_some());
        let lanes = app.geometry.lanes;
        let on_a_message = app.geometry.canvas.x + app.column_of(450.0) as u16;
        for row in lanes.y..lanes.y + lanes.height {
            for column in [lanes.x, on_a_message] {
                left_button(&mut app, MouseEventKind::Down, column, row);
                left_button(&mut app, MouseEventKind::Up, column, row);
                assert_eq!(app.cursor, Some(Cursor::Lane(0)));
                assert_eq!(app.message, selected);
                assert_eq!(app.search, "");
            }
        }
    }

    #[test]
    fn a_drag_on_the_canvas_pans() {
        let mut app = app();
        app.zoom_by(-1);
        app.pan(-60.0);
        let left = app.left;
        let (column, row) = (app.geometry.canvas.x + 10, app.geometry.canvas.y);
        left_button(&mut app, MouseEventKind::Down, column, row);
        left_button(&mut app, MouseEventKind::Drag, column + 5, row);
        assert_eq!(app.left, left - 5.0 * app.minutes_per_column());
    }

    /// The button can come up over another tmux pane, which the timeline never hears of.
    #[test]
    fn a_drag_whose_release_was_lost_ends_at_the_next_press() {
        let mut app = app();
        app.zoom_by(-1);
        app.pan(-60.0);
        let left = app.left;
        let (labels, canvas) = (app.geometry.lanes.x, app.geometry.canvas.x);
        let row = app.geometry.canvas.y;
        left_button(&mut app, MouseEventKind::Down, canvas + 10, row);
        left_button(&mut app, MouseEventKind::Down, labels, row);
        left_button(&mut app, MouseEventKind::Drag, labels + 1, row);
        assert_eq!(app.left, left);
    }

    #[test]
    fn refresh_keeps_cursor_and_message() {
        let mut app = app();
        app.cursor = Some(Cursor::Lane(1));
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        let selected_at = app.selected_message().unwrap().at;
        let mut next = payload();
        next.lanes.reverse();
        for edge in &mut next.edges {
            edge.to = 1 - edge.to;
            edge.from = edge.from.map(|from| 1 - from);
        }
        app.refresh(next, 710.0 * 60.0);
        assert_eq!(app.cursor_lane().unwrap().name, "two");
        assert_eq!(app.selected_message().unwrap().at, selected_at);
    }

    #[test]
    fn keys_change_the_run_and_the_panel_asks_to_save() {
        let mut app = app();
        app.set_for_run("arrows", false.into());
        assert!(!app.settings.arrows);
        assert!(app.saved.is_empty());
        assert_eq!(
            app.run_notes().get("arrows").map(String::as_str),
            Some("off")
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('C')));
        assert!(app.panel.is_some());
        // the cursor starts on window; space steps the saved value (the 30m default), not the
        // run's 270m flag
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        let (key, value) = app.save.take().unwrap();
        let value = value.unwrap();
        assert_eq!((key, value.as_str()), ("window", Some("1h")));
        app.saved_setting(key, value);
        assert_eq!(app.window(), 60.0);
        assert!(!app.run_notes().contains_key("window"));
        // pressing `d` resets the saved override back to default by removing the key
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert_eq!(app.save.take(), Some(("window", None)));
        app.reset_setting("window");
        assert_eq!(app.window(), 30.0);
        assert!(!app.saved.contains_key("window"));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.panel.is_none());
    }

    #[test]
    fn a_failed_save_is_reported_in_the_open_panel() {
        let mut app = app();
        let lines = vec![
            "config.yaml: Permission denied (os error 13)".to_owned(),
            "to set it by hand, add: plugins: { timeline: { settings: { window: \"1h\" } } }"
                .to_owned(),
        ];
        app.handle_key(KeyEvent::from(KeyCode::Char('C')));
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        assert!(app.save.take().is_some());
        app.report(lines.clone());
        assert_eq!(app.panel.as_ref().unwrap().error, lines);
        assert_eq!(app.notice, None);
        assert!(app.saved.is_empty());
        // the next key clears it
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        assert!(app.panel.as_ref().unwrap().error.is_empty());
        // with no panel, the status line carries the error
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        app.report(lines.clone());
        assert_eq!(app.status_line(), lines[0]);
    }

    #[test]
    fn a_bad_hand_edit_keeps_the_last_good_settings() {
        let mut app = app();
        let mut saved = Values::new();
        saved.insert("arrows".into(), "sideways".into());
        app.reloaded(saved, &["arrows".to_owned()]);
        assert!(app.settings.arrows);
        assert!(app.notice.as_deref().unwrap().contains("arrows"));
    }

    #[test]
    fn hide_ended_keeps_lanes_with_a_live_record() {
        let mut app = app();
        app.payload.lanes[0].live = false;
        assert_eq!(app.visible_lanes(), vec![0, 1]);
        app.set_for_run("hide_ended", true.into());
        assert_eq!(app.visible_lanes(), vec![1]);
        assert_eq!(app.cursor, Some(Cursor::Lane(1)));
    }

    #[test]
    fn m_opens_message_drawer_for_live_lane_and_refuses_ended() {
        let mut app = app();
        assert!(app.hint_line().contains("m message"));
        app.handle_key(KeyEvent::from(KeyCode::Char('m')));
        assert!(app.message_box.is_some());
        for character in "rebase".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(character)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.message_box.is_none());
        assert!(app.send_message.is_none());

        app.handle_key(KeyEvent::from(KeyCode::Char('m')));
        for character in "ship it".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(character)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(app.message_box.is_none());
        assert_eq!(
            app.send_message.take(),
            Some(OutgoingMessage::Agent {
                sid: "sid-one".into(),
                name: "one".into(),
                text: "ship it".into(),
            })
        );

        app.payload.lanes[0].live = false;
        app.handle_key(KeyEvent::from(KeyCode::Char('m')));
        assert!(app.message_box.is_none());
        assert_eq!(app.notice.as_deref(), Some("one: not running"));
    }

    #[test]
    fn shift_m_starts_finishes_and_sends_on_paste_for_live_lane() {
        let mut app = app();
        assert!(app.hint_line().contains("m message"));
        app.handle_key(KeyEvent::from(KeyCode::Char('M')));
        assert!(app.message_box.is_none());
        assert!(app.notice.as_deref().unwrap().contains("disabled"));

        app.messenger = Messenger::with_voice(tx_client::message::VoiceConfig::Command(vec![
            "sh".into(),
            "-c".into(),
            ":".into(),
        ]));
        assert!(app.hint_line().contains("m/M message"));

        app.handle_key(KeyEvent::from(KeyCode::Char('M')));
        assert!(app.message_box.is_some());

        // Second M stops recording; paste arms the grace window so Handy's trailing Enter is
        // consumed inside the drawer (never leaking into timeline's Enter -> goto_peek).
        app.handle_key(KeyEvent::from(KeyCode::Char('M')));
        app.handle_paste("hello\nworld");
        assert!(app.message_box.is_some());
        assert!(app.message_timeout().is_some());
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(app.message_box.is_none());
        assert!(!app.goto_peek);
        assert_eq!(
            app.send_message.take(),
            Some(OutgoingMessage::Agent {
                sid: "sid-one".into(),
                name: "one".into(),
                text: "hello world".into(),
            })
        );

        app.payload.lanes[0].live = false;
        app.handle_key(KeyEvent::from(KeyCode::Char('M')));
        assert!(app.message_box.is_none());
        assert_eq!(app.notice.as_deref(), Some("one: not running"));
    }

    #[test]
    fn at_opens_assistant_drawer_for_live_ended_and_group_rows_and_keeps_pastes_literal() {
        let mut app = app();
        assert!(app.hint_line().contains("@ ask"));
        // Live lane: carries selected session name; pasted text with shortcuts stays literal.
        app.handle_key(KeyEvent::from(KeyCode::Char('@')));
        assert!(app.message_box.is_some());
        app.handle_paste("change foo\nq/d @j k in this session");
        assert!(!app.quit);
        assert!(!app.searching);
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(app.message_box.is_none());
        assert_eq!(
            app.send_message.take(),
            Some(OutgoingMessage::Assistant {
                selected_session: Some("one".into()),
                text: "change foo q/d @j k in this session".into(),
            })
        );

        // Ended lane: `@` still works so the operator can ask tx-assistant to respawn/inspect it.
        app.payload.lanes[0].live = false;
        app.handle_key(KeyEvent::from(KeyCode::Char('@')));
        assert!(app.message_box.is_some());
        for character in "respawn this".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(character)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            app.send_message.take(),
            Some(OutgoingMessage::Assistant {
                selected_session: Some("one".into()),
                text: "respawn this".into(),
            })
        );

        // Group header: opens assistant drawer with no selected session.
        app.cursor = Some(Cursor::Group(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('@')));
        assert!(app.message_box.is_some());
        for character in "status?".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(character)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            app.send_message.take(),
            Some(OutgoingMessage::Assistant {
                selected_session: None,
                text: "status?".into(),
            })
        );

        // `/` still enters search and `@` inside search types `@`.
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        assert!(app.searching);
        app.handle_key(KeyEvent::from(KeyCode::Char('@')));
        assert_eq!(app.search, "@");
        assert!(app.message_box.is_none());
    }

    #[test]
    fn shift_a_requests_artifacts_for_live_and_ended_lanes() {
        let mut app = app();
        assert!(app.hint_line().contains("A artifacts"));
        assert!(app.hint_line().contains("d ^y kill"));
        app.handle_key(KeyEvent::from(KeyCode::Char('A')));
        assert_eq!(app.artifacts.take(), Some(0));

        app.payload.lanes[0].live = false;
        app.handle_key(KeyEvent::from(KeyCode::Char('A')));
        assert_eq!(app.artifacts.take(), Some(0));
    }

    #[test]
    fn d_arms_only_ctrl_y_confirms_and_paste_or_other_keys_disarm() {
        let mut app = app();
        // Ctrl-D is reserved for Vim half-page navigation (#367) and must not arm stop.
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.confirm_stop.is_none());

        // Cursor starts on live lane `one`.
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(app.confirm_stop.is_some());
        assert!(
            app.status_line().contains("Kill \"one\"? [ctrl-y/N]"),
            "{}",
            app.status_line()
        );

        // Plain `y` disarms and does NOT stop.
        app.handle_key(KeyEvent::from(KeyCode::Char('y')));
        assert!(app.confirm_stop.is_none());
        assert!(app.stop_lane.is_none());

        // Pasted text (even containing Ctrl-Y) disarms and does NOT stop.
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(app.confirm_stop.is_some());
        app.handle_paste("hey buddy\x19");
        assert!(app.confirm_stop.is_none());
        assert!(app.stop_lane.is_none());

        // `n` disarms without jumping to now; `Esc` disarms without clearing search.
        app.follow = false;
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        app.handle_key(KeyEvent::from(KeyCode::Char('n')));
        assert!(app.confirm_stop.is_none());
        assert!(!app.follow);

        app.search = "one".into();
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.confirm_stop.is_none());
        assert_eq!(app.search, "one");
        app.search.clear();

        // Refresh keeps confirmation while armed lane stays live under cursor, and disarms if it ends.
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(app.confirm_stop.is_some());
        app.refresh(payload(), 700.0 * 60.0);
        assert!(app.confirm_stop.is_some());
        let mut ended_payload = payload();
        ended_payload.lanes[0].live = false;
        ended_payload.lanes[0].state = "ended".into();
        app.refresh(ended_payload, 700.0 * 60.0);
        assert!(app.confirm_stop.is_none());
        app.refresh(payload(), 700.0 * 60.0);

        // `j` disarms and moves cursor to the next row (the `beta` group header), then `j` again to `two`.
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        assert!(app.confirm_stop.is_none());
        assert_eq!(app.cursor, Some(Cursor::Group(1)));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(app.cursor, Some(Cursor::Lane(1)));

        // `d` then `Ctrl-Y` confirms and requests stopping the lane.
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(
            app.status_line().contains("Kill \"two\"? [ctrl-y/N]"),
            "{}",
            app.status_line()
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(app.confirm_stop.is_none());
        let request = app.stop_lane.take().expect("Ctrl-Y should confirm stop");
        assert_eq!(request.token, "sid-two");
        assert_eq!(request.display_name, "two");
        assert!(!request.remote);
    }

    #[test]
    fn d_refuses_guarded_ended_and_group_headers_and_arms_remote() {
        let mut payload = payload();
        let mut ended = lane("done", "alpha", 10.0, 20.0);
        ended.live = false;
        ended.state = "ended".into();
        let mut local_assistant = lane("tx-assistant", "alpha", 10.0, 50.0);
        local_assistant.guarded = true;
        let mut remote_assistant = lane("tx-assistant", "alpha", 10.0, 50.0);
        remote_assistant.sid = "rbox__asst".into();
        remote_assistant.host = Some("rbox".into());
        remote_assistant.guarded = true;
        let mut remote_worker = lane("worker", "alpha", 10.0, 50.0);
        remote_worker.sid = "rbox__w1".into();
        remote_worker.host = Some("rbox".into());
        payload.lanes = vec![ended, local_assistant, remote_assistant, remote_worker];
        let mut app = App::new(payload, 600.0 * 60.0, Values::new(), Values::new());

        // Group header: no-op.
        app.cursor = Some(Cursor::Group(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(app.confirm_stop.is_none());
        assert!(app.notice.is_none());

        // Ended lane: refused.
        app.cursor = Some(Cursor::Lane(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(app.confirm_stop.is_none());
        assert_eq!(app.notice.as_deref(), Some("done: not running"));

        // Local tx-assistant: refused.
        app.cursor = Some(Cursor::Lane(1));
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(app.confirm_stop.is_none());
        assert_eq!(
            app.notice.as_deref(),
            Some("'tx-assistant' is guarded. Use tx stop tx-assistant to stop it.")
        );

        // Remote tx-assistant: refused.
        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(app.confirm_stop.is_none());
        assert_eq!(
            app.notice.as_deref(),
            Some(
                "'rbox:tx-assistant' is guarded. Use tx remote stop rbox:tx-assistant to stop it."
            )
        );

        // Remote worker: arms with `<host>:<name>` target and confirms on Ctrl-Y.
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(
            app.status_line()
                .contains("Kill \"rbox:worker\"? [ctrl-y/N]"),
            "{}",
            app.status_line()
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        let request = app.stop_lane.take().expect("Ctrl-Y should confirm remote");
        assert_eq!(request.token, "rbox:worker");
        assert_eq!(request.display_name, "rbox:worker");
        assert!(request.remote);
    }

    #[test]
    fn hide_inactive_controls_live_lanes_outside_window() {
        let mut world = payload();
        let mut old_live = lane("old-live", "alpha", 10.0, 20.0);
        old_live.work.clear();
        old_live.segs = vec![(10.0, 20.0)];
        let mut old_ended = lane("old-ended", "alpha", 10.0, 20.0);
        old_ended.live = false;
        old_ended.kill = Some(25.0);
        let mut remote_idle = lane("idle-worker", "alpha", 0.0, 0.0);
        remote_idle.host = Some("vps-test".into());
        remote_idle.tags = vec!["alpha".into(), "extra-tag".into()];
        remote_idle.work.clear();
        remote_idle.segs = vec![(0.0, 1.0)];
        world.lanes.push(old_live);
        world.lanes.push(old_ended);
        world.lanes.push(remote_idle);

        let mut app = App::new(world, 700.0 * 60.0, Values::new(), window("270m"));
        app.geometry.canvas = Rect::new(20, 3, 60, 10);
        app.geometry.lanes = Rect::new(0, 3, 80, 10);
        app.fit_initial();

        assert!(!app.settings.hide_inactive);
        // Lanes 0, 2 (old_live), 4 (remote_idle) in alpha, plus 1 in beta; 3 (old_ended) is hidden.
        assert_eq!(app.visible_lanes(), vec![0, 2, 4, 1]);

        // Cycling host filter (`r`) filters local → vps-test → all.
        app.handle_key(KeyEvent::from(KeyCode::Char('r')));
        assert_eq!(app.host_filter.as_deref(), Some("local"));
        assert_eq!(app.visible_lanes(), vec![0, 2, 1]);
        app.handle_key(KeyEvent::from(KeyCode::Char('r')));
        assert_eq!(app.host_filter.as_deref(), Some("vps-test"));
        assert_eq!(app.visible_lanes(), vec![4]);
        app.handle_key(KeyEvent::from(KeyCode::Char('r')));
        assert_eq!(app.host_filter, None);
        assert_eq!(app.visible_lanes(), vec![0, 2, 4, 1]);

        // `/` search filters by secondary tag and host.
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        for character in "vps-test extra-tag".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(character)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.visible_lanes(), vec![4]);
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.visible_lanes(), vec![0, 2, 4, 1]);

        // Enabling hide_inactive hides live lanes whose latest activity predates the window.
        app.set_for_run("hide_inactive", true.into());
        assert!(app.settings.hide_inactive);
        assert_eq!(app.visible_lanes(), vec![0, 1]);

        // Disabling hide_inactive restores all live lanes.
        app.set_for_run("hide_inactive", false.into());
        assert!(!app.settings.hide_inactive);
        assert_eq!(app.visible_lanes(), vec![0, 2, 4, 1]);

        // Pressing `i` (hide_idle) still hides idle lanes without work in view when explicitly toggled.
        app.handle_key(KeyEvent::from(KeyCode::Char('i')));
        assert_eq!(app.visible_lanes(), vec![0, 1]);
    }

    fn child_lane(name: &str, group: &str, parent: &str, a: f64) -> Lane {
        let mut child = lane(name, group, a, 500.0);
        child.parent_sid = Some(format!("sid-{parent}"));
        child
    }

    fn app_with(world: Payload) -> App {
        let mut app = App::new(world, 700.0 * 60.0, Values::new(), window("270m"));
        app.geometry.canvas = Rect::new(20, 3, 60, 10);
        app.geometry.lanes = Rect::new(0, 3, 80, 10);
        app.fit_initial();
        app
    }

    #[test]
    fn hl_folds_and_unfolds_only_the_selected_session_branch() {
        let mut world = payload();
        world.lanes.extend([
            child_lane("worker", "alpha", "one", 40.0),
            child_lane("subworker", "alpha", "worker", 60.0),
            child_lane("beta-worker", "beta", "two", 80.0),
        ]);
        let mut app = app_with(world);
        assert_eq!(app.visible_lanes(), vec![0, 2, 3, 1, 4]);

        // `h` on `one` folds ONLY alpha; beta stays open.
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        assert_eq!(app.visible_lanes(), vec![0, 1, 4]);
        assert!(app.identity.is_collapsed("sid-one"));

        // `H`/`L` on `beta-worker` never unfolds `one`.
        app.cursor = Some(Cursor::Lane(4));
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert!(app.identity.is_collapsed("sid-one"));
        assert_eq!(app.visible_lanes(), vec![0, 1, 4]);

        // Search finds folded lanes inside `one`.
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        for character in "subworker".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(character)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.visible_lanes(), vec![3]);
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.visible_lanes(), vec![0, 1, 4]);

        // `l` unfolds `one`, then `h` on `worker` folds `subworker`, and second `h` folds `one`.
        app.cursor = Some(Cursor::Lane(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('l')));
        assert_eq!(app.visible_lanes(), vec![0, 2, 3, 1, 4]);
        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        assert_eq!(app.visible_lanes(), vec![0, 2, 1, 4]);
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        assert_eq!(app.cursor, Some(Cursor::Lane(0)));
        assert_eq!(app.visible_lanes(), vec![0, 1, 4]);
    }

    #[test]
    fn level_guard_blocks_invalid_nesting_and_outdent_drops_below_siblings() {
        let mut world = payload();
        world.lanes.extend([
            lane("second", "alpha", 20.0, 500.0),
            lane("third", "alpha", 30.0, 500.0),
        ]);
        let mut app = app_with(world);

        // First lane in group cannot be indented.
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(app.identity.level_of("sid-one"), None);
        assert!(app.notice.as_deref().unwrap().contains("no session above"));

        // `second` below L1: `L` -> 2, second `L` refused (no L3 below L1).
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(app.identity.level_of("sid-second"), Some(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(app.identity.level_of("sid-second"), Some(2));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("cannot set level 3")
        );

        // `third` below L2: `L` -> 2, `L` -> 3; outdenting `second` carries `third` to 2.
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(app.identity.level_of("sid-third"), Some(3));
        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        let third_level = app
            .rows()
            .into_iter()
            .find_map(|item| match item {
                RowItem::Lane(row) if row.index == 3 => Some(row.level),
                _ => None,
            })
            .unwrap();
        assert_eq!(third_level, 2);

        // Outdenting a middle sibling drops it below remaining siblings without capturing them.
        let mut sibling_world = payload();
        sibling_world.lanes.extend([
            child_lane("worker-1", "alpha", "one", 20.0),
            child_lane("worker-2", "alpha", "one", 30.0),
            child_lane("worker-3", "alpha", "one", 40.0),
            lane("lead-next", "alpha", 50.0, 500.0),
        ]);
        let mut app = app_with(sibling_world);
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        assert_eq!(app.visible_lanes(), vec![0, 2, 4, 3, 5, 1]);
        app.cursor = Some(Cursor::Lane(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        assert_eq!(app.visible_lanes(), vec![0, 3, 5, 1]);
    }

    /// Lanes `one`(0), `lead`(2), `worker`(3), `helper`(4) in alpha at levels 1, 1, 2, 3, all
    /// stored; `two`(1) is alone in beta.
    fn nested_app() -> App {
        let mut world = payload();
        world.lanes.extend([
            lane("lead", "alpha", 20.0, 500.0),
            lane("worker", "alpha", 30.0, 500.0),
            lane("helper", "alpha", 40.0, 500.0),
        ]);
        let mut app = app_with(world);
        app.identity.set_level("sid-worker", 2);
        app.identity.set_level("sid-helper", 3);
        app
    }

    fn visible_levels(app: &App) -> Vec<(usize, u8)> {
        app.rows()
            .into_iter()
            .filter_map(|item| match item {
                RowItem::Lane(row) => Some((row.index, row.level)),
                RowItem::Group { .. } => None,
            })
            .collect()
    }

    #[test]
    fn indent_and_outdent_carry_the_nested_sessions() {
        let mut app = nested_app();
        app.identity.set_level("sid-helper", 2);

        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (2, 2), (3, 3), (4, 3), (1, 1)]
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (2, 1), (3, 2), (4, 2), (1, 1)]
        );
    }

    #[test]
    fn indent_carries_nested_sessions_without_a_stored_level() {
        let mut world = payload();
        world.lanes.extend([
            lane("lead", "alpha", 20.0, 500.0),
            child_lane("worker", "alpha", "one", 30.0),
        ]);
        let mut app = app_with(world);
        app.identity.set_group_order(
            "alpha",
            vec!["sid-one".into(), "sid-lead".into(), "sid-worker".into()],
        );
        assert_eq!(visible_levels(&app), vec![(0, 1), (2, 1), (3, 2), (1, 1)]);

        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(visible_levels(&app), vec![(0, 1), (2, 2), (3, 3), (1, 1)]);
    }

    #[test]
    fn level_change_carries_folded_sessions() {
        let mut app = nested_app();
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        assert_eq!(visible_levels(&app), vec![(0, 1), (2, 1), (3, 1), (1, 1)]);
        assert_eq!(app.identity.level_of("sid-helper"), Some(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('l')));
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (2, 1), (3, 1), (4, 2), (1, 1)]
        );
    }

    #[test]
    fn indent_past_the_depth_limit_of_a_nested_session_changes_nothing() {
        let mut app = nested_app();
        let before = app.identity.clone();
        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(app.identity, before);
        assert!(!app.identity_dirty);
        assert_eq!(
            app.notice.as_deref(),
            Some("lead: nested helper cannot go deeper than level 3")
        );

        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(
            app.notice.as_deref(),
            Some("lead: nested helper (hidden) cannot go deeper than level 3")
        );
    }

    #[test]
    fn level_change_carries_nested_sessions_hidden_by_a_filter() {
        let mut app = nested_app();
        app.payload.lanes[4].live = false;
        app.set_for_run("hide_ended", true.into());
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        app.set_for_run("hide_ended", false.into());
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (2, 1), (3, 1), (4, 2), (1, 1)]
        );

        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        app.set_for_run("hide_ended", true.into());
        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(
            app.notice.as_deref(),
            Some("lead: nested helper (hidden) cannot go deeper than level 3")
        );
    }

    /// The visible outline decides the level: `kid` shows at level 1 although the unfiltered
    /// outline has it at level 2, under the `boss` that spawned it and ended before the window.
    #[test]
    fn level_change_starts_from_the_level_on_screen() {
        let mut world = payload();
        let mut boss = lane("boss", "alpha", 10.0, 20.0);
        boss.live = false;
        world.lanes.extend([
            boss,
            lane("peer", "alpha", 20.0, 500.0),
            child_lane("kid", "alpha", "boss", 30.0),
            child_lane("helper", "alpha", "kid", 40.0),
        ]);
        let mut app = app_with(world);
        let start = vec![(0, 1), (4, 1), (5, 2), (3, 1), (1, 1)];
        assert_eq!(visible_levels(&app), start);

        app.cursor = Some(Cursor::Lane(4));
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        assert!(!app.identity_dirty);
        assert_eq!(app.status, None);

        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(app.notice, None);
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (4, 2), (5, 3), (3, 1), (1, 1)]
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        assert_eq!(visible_levels(&app), start);
    }

    /// Two hidden ancestors put `kid` and `sibling` at level 3 in the unfiltered outline and at
    /// level 1 on screen, so an indent to level 2 moves `kid` up there.
    #[test]
    fn level_change_never_captures_a_sibling_under_hidden_ancestors() {
        let mut world = payload();
        let mut boss = lane("boss", "alpha", 10.0, 20.0);
        boss.live = false;
        let mut middle = child_lane("middle", "alpha", "boss", 15.0);
        middle.b = 20.0;
        middle.live = false;
        world.lanes.extend([
            boss,
            middle,
            child_lane("kid", "alpha", "middle", 30.0),
            child_lane("sibling", "alpha", "middle", 40.0),
        ]);
        let mut app = app_with(world);
        assert_eq!(visible_levels(&app), vec![(0, 1), (4, 1), (5, 1), (1, 1)]);

        app.cursor = Some(Cursor::Lane(4));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(visible_levels(&app), vec![(0, 1), (5, 1), (4, 2), (1, 1)]);
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        assert_eq!(visible_levels(&app), vec![(0, 1), (5, 1), (4, 1), (1, 1)]);
        assert_eq!(app.identity.level_of("sid-sibling"), None);
    }

    /// `name (level)` for each lane on screen in alpha.
    fn alpha_on_screen(app: &App) -> String {
        visible_levels(app)
            .into_iter()
            .map(|(index, level)| (&app.payload.lanes[index], level))
            .filter(|(lane, _)| lane.group == "alpha")
            .map(|(lane, level)| format!("{} {level}", lane.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn press_on(app: &mut App, name: &str, keys: &str) {
        let index = app.payload.lanes.iter().position(|lane| lane.name == name);
        app.cursor = index.map(Cursor::Lane);
        press(app, keys);
    }

    /// `one` and then a chain in which each session spawned the next, with `hide_ended` on.
    fn chain_app(chain: &[&str], ended: &[&str]) -> App {
        let mut world = payload();
        world.lanes.push(lane(chain[0], "alpha", 20.0, 500.0));
        for (offset, pair) in chain.windows(2).enumerate() {
            let start = 30.0 + offset as f64;
            world
                .lanes
                .push(child_lane(pair[1], "alpha", pair[0], start));
        }
        for lane in &mut world.lanes {
            lane.live = !ended.contains(&lane.name.as_str());
        }
        let mut app = app_with(world);
        app.set_for_run("hide_ended", true.into());
        app
    }

    #[test]
    fn outdent_carries_what_is_nested_on_screen_below_a_hidden_root() {
        let mut app = chain_app(&["root", "e", "f", "g"], &["root"]);
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, f 2, g 3");
        press_on(&mut app, "f", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, f 1, g 2");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, root 1, e 2, f 1, g 2");
    }

    #[test]
    fn indent_past_the_depth_limit_below_a_hidden_root_changes_nothing() {
        let mut app = chain_app(&["root", "e", "f", "g"], &["root"]);
        let before = app.identity.clone();
        press_on(&mut app, "e", "L");
        assert_eq!(app.identity, before);
        assert_eq!(
            app.notice.as_deref(),
            Some("e: nested g cannot go deeper than level 3")
        );
    }

    #[test]
    fn indent_carries_what_is_nested_on_screen_below_a_hidden_middle() {
        let mut app = chain_app(&["mid", "c", "d"], &["mid"]);
        app.payload.lanes[2].parent_sid = Some("sid-one".into());
        assert_eq!(alpha_on_screen(&app), "one 1, c 1, d 2");
        press_on(&mut app, "c", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, c 2, d 3");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, mid 2, c 2, d 3");
    }

    #[test]
    fn a_hidden_session_at_the_end_of_a_chain_counts_for_the_depth_limit() {
        let mut app = chain_app(&["root", "e", "f", "g"], &["root", "g"]);
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, f 2");
        press_on(&mut app, "e", "L");
        assert_eq!(
            app.notice.as_deref(),
            Some("e: nested g (hidden) cannot go deeper than level 3")
        );

        press_on(&mut app, "f", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, f 1");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, root 1, e 2, f 1, g 2");
    }

    #[test]
    fn level_change_carries_folded_sessions_below_a_hidden_root() {
        let mut app = chain_app(&["root", "e", "f", "g"], &["root"]);
        press_on(&mut app, "f", "hH");
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, f 1");
        press_on(&mut app, "f", "l");
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, f 1, g 2");
    }

    #[test]
    fn level_change_during_a_search_carries_the_matches_nested_on_screen() {
        let mut app = chain_app(&["root", "e-hit", "f-hit", "g-hit"], &[]);
        app.search = "hit".into();
        assert_eq!(alpha_on_screen(&app), "e-hit 1, f-hit 2, g-hit 3");
        press_on(&mut app, "f-hit", "H");
        assert_eq!(alpha_on_screen(&app), "e-hit 1, f-hit 1, g-hit 2");
        app.search.clear();
        assert_eq!(
            alpha_on_screen(&app),
            "one 1, root 1, e-hit 2, f-hit 1, g-hit 2"
        );
    }

    /// `c` counts as nested under `boss` in the unfiltered outline, but shows at the top level
    /// while the `mid` between them is hidden.
    #[test]
    fn level_change_leaves_a_session_not_nested_on_screen() {
        let mut app = chain_app(&["boss", "mid", "c", "d"], &["mid"]);
        assert_eq!(alpha_on_screen(&app), "one 1, boss 1, c 1, d 2");
        press_on(&mut app, "boss", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, boss 2, c 1, d 2");
        press_on(&mut app, "boss", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, boss 1, c 1, d 2");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, boss 1, mid 2, c 3, d 3");
    }

    /// Lanes of alpha below `one`: `(name, spawner, live)`, with `hide_ended` on.
    fn spawned_app(lanes: &[(&str, &str, bool)]) -> App {
        let mut world = payload();
        for (offset, &(name, spawner, live)) in lanes.iter().enumerate() {
            let mut lane = child_lane(name, "alpha", spawner, 20.0 + offset as f64);
            lane.live = live;
            world.lanes.push(lane);
        }
        let mut app = app_with(world);
        app.set_for_run("hide_ended", true.into());
        app
    }

    #[test]
    fn outdent_is_not_refused_for_hidden_sessions_past_the_depth_limit() {
        let mut app = spawned_app(&[
            ("a", "one", true),
            ("b", "a", true),
            ("c", "b", false),
            ("d", "c", false),
        ]);
        assert_eq!(alpha_on_screen(&app), "one 1, a 2, b 3");
        press_on(&mut app, "b", "H");
        assert_eq!(app.notice, None);
        assert_eq!(alpha_on_screen(&app), "one 1, a 2, b 2");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, a 2, b 2, c 3, d 3");

        app.set_for_run("hide_ended", true.into());
        press_on(&mut app, "b", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, a 2, b 1");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, a 2, b 1, c 2, d 3");
    }

    #[test]
    fn outdent_is_not_refused_for_sessions_past_the_depth_limit_hidden_by_a_search() {
        let mut app = spawned_app(&[
            ("a-hit", "one", true),
            ("b-hit", "a-hit", true),
            ("c", "b-hit", true),
            ("d", "c", true),
        ]);
        app.identity.set_level("sid-a-hit", 2);
        app.payload.lanes[0].name = "one-hit".into();
        app.search = "hit".into();
        assert_eq!(alpha_on_screen(&app), "one-hit 1, a-hit 2, b-hit 3");
        press_on(&mut app, "b-hit", "HH");
        assert_eq!(app.notice, None);
        assert_eq!(alpha_on_screen(&app), "one-hit 1, a-hit 2, b-hit 1");
        app.search.clear();
        assert_eq!(
            alpha_on_screen(&app),
            "one-hit 1, a-hit 2, b-hit 1, c 2, d 3"
        );
    }

    #[test]
    fn level_change_never_takes_in_a_hidden_session_beside_it() {
        let mut app = spawned_app(&[
            ("boss", "one", true),
            ("mid", "boss", false),
            ("other", "boss", false),
            ("e", "mid", true),
        ]);
        assert_eq!(alpha_on_screen(&app), "one 1, boss 2, e 1");
        press_on(&mut app, "e", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, boss 2, e 2");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, boss 2, mid 3, other 3, e 2");
    }

    #[test]
    fn a_carried_hidden_session_stays_under_the_moved_one() {
        let mut app = spawned_app(&[
            ("a", "", false),
            ("b", "a", true),
            ("c", "a", true),
            ("d", "a", false),
            ("e", "a", true),
        ]);
        press_on(&mut app, "e", "KL");
        assert_eq!(alpha_on_screen(&app), "one 1, b 1, e 2, c 1");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, a 1, b 2, e 2, d 3, c 2");
    }

    #[test]
    fn outdent_drops_below_a_sibling_on_screen_past_a_hidden_session() {
        let mut app = spawned_app(&[("x", "one", true), ("gone", "", false), ("z", "", true)]);
        app.identity.set_level("sid-z", 2);
        assert_eq!(alpha_on_screen(&app), "one 1, x 2, z 2");
        press_on(&mut app, "x", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, z 2, x 1");
    }

    #[test]
    fn outdent_stays_above_a_session_it_cannot_take_in() {
        let mut app = spawned_app(&[
            ("x", "one", true),
            ("mid", "x", false),
            ("c", "mid", true),
            ("gone", "", false),
            ("z", "", true),
        ]);
        app.identity.set_level("sid-z", 2);
        assert_eq!(alpha_on_screen(&app), "one 1, x 2, c 1, z 2");
        press_on(&mut app, "x", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, x 1, c 1, z 2");
    }

    #[test]
    fn jk_after_a_level_change_moves_the_sessions_it_carried() {
        let mut app = chain_app(&["root", "e", "f", "g"], &["root"]);
        press_on(&mut app, "f", "HK");
        assert_eq!(alpha_on_screen(&app), "one 1, f 1, g 2, e 1");
        press_on(&mut app, "f", "J");
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, f 1, g 2");
    }

    /// A hidden `gone`, with a child of its own, sits between `e` and the `g` shown nested under it.
    fn carried_lanes_apart(gone_level: u8) -> App {
        let mut world = payload();
        world.lanes.extend([
            lane("e", "alpha", 20.0, 500.0),
            lane("gone", "alpha", 30.0, 500.0),
            child_lane("gone-kid", "alpha", "gone", 40.0),
            lane("g", "alpha", 50.0, 500.0),
            lane("last", "alpha", 60.0, 500.0),
        ]);
        world.lanes[3].live = false;
        world.lanes[4].live = false;
        let mut app = app_with(world);
        app.identity.set_level("sid-gone", gone_level);
        app.identity.set_level("sid-g", 2);
        app.set_for_run("hide_ended", true.into());
        assert_eq!(alpha_on_screen(&app), "one 1, e 1, g 2, last 1");
        app
    }

    #[test]
    fn level_change_leaves_nothing_behind_across_a_hidden_session() {
        let mut app = carried_lanes_apart(1);
        press_on(&mut app, "e", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, e 2, g 3, last 1");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(
            alpha_on_screen(&app),
            "one 1, e 2, g 3, gone 1, gone-kid 2, last 1"
        );
    }

    #[test]
    fn level_change_takes_along_the_hidden_sessions_nested_under_the_moved_one() {
        let mut app = carried_lanes_apart(2);
        press_on(&mut app, "e", "L");
        assert_eq!(
            app.notice.as_deref(),
            Some("e: nested gone-kid (hidden) cannot go deeper than level 3")
        );
        app.payload.lanes[4].parent_sid = None;
        press_on(&mut app, "e", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, e 2, g 3, last 1");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(
            alpha_on_screen(&app),
            "one 1, e 2, gone 3, g 3, gone-kid 1, last 1"
        );
    }

    /// `p` and `b` at level 1 in a saved order, then `d` spawned by `p`.
    fn spawned_after_the_order_was_saved() -> App {
        let mut world = payload();
        world.lanes.extend([
            lane("p", "alpha", 20.0, 500.0),
            lane("b", "alpha", 30.0, 500.0),
        ]);
        let mut app = app_with(world);
        press_on(&mut app, "b", "KJ");
        assert!(app.identity.group_order("alpha").is_some());
        app.payload.lanes.push(child_lane("d", "alpha", "p", 40.0));
        assert_eq!(alpha_on_screen(&app), "one 1, p 1, d 2, b 1");
        app
    }

    #[test]
    fn indent_keeps_the_place_of_a_newly_spawned_session() {
        let mut app = spawned_after_the_order_was_saved();
        press_on(&mut app, "b", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, p 1, d 2, b 2");
        press_on(&mut app, "b", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, p 1, d 2, b 1");

        let mut app = spawned_after_the_order_was_saved();
        press_on(&mut app, "d", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, p 1, d 1, b 1");
        press_on(&mut app, "b", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, p 1, d 1, b 2");
    }

    #[test]
    fn indent_keeps_the_place_of_a_newly_spawned_session_that_is_hidden() {
        let mut app = spawned_after_the_order_was_saved();
        app.payload.lanes.last_mut().unwrap().live = false;
        app.set_for_run("hide_ended", true.into());
        press_on(&mut app, "b", "L");
        assert_eq!(alpha_on_screen(&app), "one 1, p 1, b 2");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, p 1, d 2, b 2");
    }

    #[test]
    fn a_session_spawned_after_a_level_change_lands_below_its_spawner() {
        let mut app = spawned_after_the_order_was_saved();
        press_on(&mut app, "d", "H");
        press_on(&mut app, "b", "L");
        app.payload.lanes.extend([
            child_lane("p-kid", "alpha", "p", 50.0),
            child_lane("b-kid", "alpha", "b", 60.0),
        ]);
        assert_eq!(
            alpha_on_screen(&app),
            "one 1, p 1, p-kid 2, d 1, b 2, b-kid 3"
        );
    }

    #[test]
    fn level_change_leaves_the_level_of_a_spawned_session_elsewhere() {
        let mut world = payload();
        world.lanes.extend([
            child_lane("p", "alpha", "one", 20.0),
            child_lane("b", "alpha", "one", 30.0),
            child_lane("p-kid", "alpha", "p", 40.0),
        ]);
        let mut app = app_with(world);
        let order = ["sid-one", "sid-p", "sid-b", "sid-p-kid"].map(String::from);
        app.identity.set_group_order("alpha", order.to_vec());
        assert_eq!(alpha_on_screen(&app), "one 1, p 2, b 2, p-kid 3");
        press_on(&mut app, "p", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, b 2, p-kid 3, p 1");
    }

    #[test]
    fn a_kept_level_is_not_the_lower_one_shown_below_a_hidden_session() {
        let mut app = chain_app(&["a", "b", "c", "d"], &[]);
        press_on(&mut app, "c", "J");
        app.payload.lanes[2].live = false;
        assert_eq!(alpha_on_screen(&app), "one 1, b 1, d 2, c 3");
        press_on(&mut app, "c", "H");
        assert_eq!(alpha_on_screen(&app), "one 1, b 1, d 2, c 2");
        app.set_for_run("hide_ended", false.into());
        assert_eq!(alpha_on_screen(&app), "one 1, a 1, b 2, d 3, c 2");
    }

    #[test]
    fn a_level_change_saves_no_order_for_a_group_without_one() {
        let mut app = nested_app();
        press_on(&mut app, "worker", "H");
        assert_eq!(app.identity.group_order("alpha"), None);
    }

    #[test]
    fn outdent_keeps_the_place_of_sessions_hidden_by_a_filter() {
        let mut world = payload();
        world.lanes.extend([
            child_lane("worker-1", "alpha", "one", 20.0),
            child_lane("worker-2", "alpha", "one", 30.0),
            child_lane("worker-3", "alpha", "one", 40.0),
        ]);
        world.lanes[3].live = false;
        let mut app = app_with(world);
        app.identity.set_group_order(
            "alpha",
            ["sid-one", "sid-worker-2", "sid-worker-1", "sid-worker-3"]
                .map(String::from)
                .to_vec(),
        );
        app.set_for_run("hide_ended", true.into());
        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('H')));
        app.set_for_run("hide_ended", false.into());
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (3, 2), (4, 2), (2, 1), (1, 1)]
        );
    }

    #[test]
    fn jk_keeps_the_place_of_sessions_hidden_by_a_filter() {
        let mut world = payload();
        world.lanes.extend([
            lane("lead", "alpha", 20.0, 500.0),
            child_lane("old", "alpha", "lead", 30.0),
            lane("last", "alpha", 40.0, 500.0),
        ]);
        world.lanes[3].live = false;
        let mut app = app_with(world);
        app.set_for_run("hide_ended", true.into());

        let order_after = |app: &mut App, lane: usize, key: char| {
            app.cursor = Some(Cursor::Lane(lane));
            app.handle_key(KeyEvent::from(KeyCode::Char(key)));
            app.identity.group_order("alpha").unwrap().join(" ")
        };
        let moved_past_a_hidden_child = order_after(&mut app, 0, 'J');
        assert_eq!(
            moved_past_a_hidden_child,
            "sid-lead sid-old sid-one sid-last"
        );
        let moved_with_its_hidden_child = order_after(&mut app, 2, 'J');
        assert_eq!(
            moved_with_its_hidden_child,
            "sid-one sid-lead sid-old sid-last"
        );
        let moved_back = order_after(&mut app, 4, 'K');
        assert_eq!(moved_back, "sid-one sid-last sid-lead sid-old");
    }

    #[test]
    fn a_session_moved_out_from_under_its_spawner_keeps_its_level() {
        let mut world = payload();
        world.lanes.extend([
            lane("lead", "alpha", 20.0, 500.0),
            child_lane("worker", "alpha", "lead", 30.0),
            lane("other", "alpha", 40.0, 500.0),
            child_lane("helper", "alpha", "other", 50.0),
        ]);
        let mut app = app_with(world);
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        app.cursor = Some(Cursor::Lane(2));
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (2, 2), (4, 1), (5, 2), (3, 2), (1, 1)]
        );
    }

    #[test]
    fn hiding_a_spawner_leaves_its_sessions_in_place() {
        let mut world = payload();
        world.lanes.extend([
            lane("boss", "alpha", 20.0, 500.0),
            lane("peer", "alpha", 30.0, 500.0),
            child_lane("kid", "alpha", "boss", 40.0),
        ]);
        world.lanes[2].live = false;
        let mut app = app_with(world);
        assert_eq!(
            visible_levels(&app),
            vec![(0, 1), (2, 1), (4, 2), (3, 1), (1, 1)]
        );
        app.set_for_run("hide_ended", true.into());
        assert_eq!(visible_levels(&app), vec![(0, 1), (4, 1), (3, 1), (1, 1)]);
    }

    fn regroup(app: &mut App) -> Regroup {
        let regroup = app.regroup.take().expect("a move to another group");
        app.regrouped(&regroup);
        regroup
    }

    #[test]
    fn jk_past_the_group_edge_moves_the_block_to_the_next_group() {
        let mut world = payload();
        world.lanes.extend([
            lane("lead", "alpha", 20.0, 500.0),
            child_lane("worker", "alpha", "lead", 30.0),
            child_lane("old", "alpha", "worker", 40.0),
        ]);
        world.lanes[4].live = false;
        let mut app = app_with(world);
        app.set_for_run("hide_ended", true.into());

        // `worker` leaves `lead` for the top of beta, with its hidden nested session.
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        assert_eq!(visible_levels(&app), vec![(0, 1), (2, 1), (3, 2), (1, 1)]);
        assert_eq!(
            regroup(&mut app),
            Regroup {
                sids: vec!["sid-worker".into(), "sid-old".into()],
                from: "alpha".into(),
                to: "beta".into(),
                down: true,
            }
        );
        assert_eq!(visible_levels(&app), vec![(0, 1), (2, 1), (3, 1), (1, 1)]);
        assert_eq!(app.cursor, Some(Cursor::Lane(3)));
        assert_eq!(app.payload.lanes[4].group, "beta");
        assert_eq!(app.identity.level_of("sid-old"), Some(2));
        assert!(app.identity_dirty);

        // `K` from the top of beta takes it to the bottom of alpha.
        app.handle_key(KeyEvent::from(KeyCode::Char('K')));
        assert!(!regroup(&mut app).down);
        assert_eq!(visible_levels(&app), vec![(0, 1), (2, 1), (3, 1), (1, 1)]);
        assert_eq!(app.payload.lanes[3].group, "alpha");

        // Past the last group there is nowhere to go.
        app.cursor = Some(Cursor::Lane(1));
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        assert_eq!(app.regroup, None);
    }

    /// `kid` shows at the top level while its spawner is in another group. It must not slip under
    /// `two` when the spawner arrives above them.
    #[test]
    fn a_spawner_arriving_in_the_group_leaves_its_sessions_level() {
        let mut world = payload();
        world.lanes.push(child_lane("kid", "beta", "one", 60.0));
        let mut app = app_with(world);
        assert_eq!(visible_levels(&app), vec![(0, 1), (1, 1), (2, 1)]);
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        regroup(&mut app);
        assert_eq!(app.payload.lanes[0].group, "beta");
        assert_eq!(visible_levels(&app), vec![(0, 1), (1, 1), (2, 1)]);
    }

    /// Groups sort by their oldest session until an order is saved, so a move would shuffle them.
    #[test]
    fn a_move_to_another_group_leaves_the_groups_in_place() {
        let mut app = app_with(four_groups());
        app.cursor = Some(Cursor::Lane(1));
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        regroup(&mut app);
        let mut fresh = app.payload.clone();
        fresh.groups.swap(1, 2);
        app.refresh(fresh, 700.0 * 60.0);
        assert_eq!(
            app.identity.order_of_groups,
            ["alpha", "beta", "gamma", "delta"]
        );
        assert_eq!(visible_groups(&app), ["alpha", "gamma", "delta"]);
    }

    #[test]
    fn remote_and_system_sessions_stay_in_their_group() {
        let mut world = payload();
        world.lanes.push(child_lane("worker", "alpha", "one", 20.0));
        world.lanes[2].host = Some("studio".into());
        let mut app = app_with(world);
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        assert_eq!(app.regroup, None);
        assert_eq!(
            app.notice.as_deref(),
            Some("studio:worker: a remote session can't change group from here")
        );

        let mut world = payload();
        world.groups[1].key = SYSTEM_GROUP.into();
        world.lanes[1].group = SYSTEM_GROUP.into();
        let mut app = app_with(world);
        for (lane, key) in [(0, 'J'), (1, 'K')] {
            app.cursor = Some(Cursor::Lane(lane));
            app.handle_key(KeyEvent::from(KeyCode::Char(key)));
            assert_eq!(app.regroup, None);
            assert_eq!(
                app.notice.as_deref(),
                Some("tx-system is for tx's own sessions")
            );
        }
    }

    #[test]
    fn jk_moves_lanes_and_subtrees_within_group_to_reparent() {
        let mut world = payload();
        world.lanes.extend([
            child_lane("worker-a", "alpha", "one", 20.0),
            child_lane("worker-b", "alpha", "one", 30.0),
            lane("lead-two", "alpha", 40.0, 500.0),
        ]);
        let mut app = app_with(world);

        // Move `worker-b`(3, L2) down below `lead-two`(4, L1) so it reparents under `lead-two`.
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('J')));
        assert_eq!(app.visible_lanes(), vec![0, 2, 4, 3, 1]);

        // Folding `lead-two`(4) folds `worker-b`, and `K` moves the folded subtree above `[0, 2]`.
        app.cursor = Some(Cursor::Lane(4));
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        assert_eq!(app.visible_lanes(), vec![0, 2, 4, 1]);
        app.handle_key(KeyEvent::from(KeyCode::Char('K')));
        assert_eq!(app.visible_lanes(), vec![4, 0, 2, 1]);
        app.handle_key(KeyEvent::from(KeyCode::Char('l')));
        assert_eq!(app.visible_lanes(), vec![4, 3, 0, 2, 1]);

        // `K` on `worker-b` directly under top row `lead-two` is refused.
        app.cursor = Some(Cursor::Lane(3));
        app.handle_key(KeyEvent::from(KeyCode::Char('K')));
        assert_eq!(app.visible_lanes(), vec![4, 3, 0, 2, 1]);
        assert!(app.notice.as_deref().unwrap().contains("press H"));
    }
}
