//! Shared focus channel linking `tx timeline` (producer) and `tx timeline peek` (consumer).
//!
//! Stored as a tmux server global option (`@tx-timeline-focus` for the default key, or
//! `@tx-timeline-focus-<key>` for named channels), so focus state stays scoped to the `tx`
//! server instance with zero disk I/O and sub-millisecond reads/writes.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use serde_json::{Value, json};
use tx_client::tmux::Ui;

use crate::model::Lane;

pub const DEFAULT_KEY: &str = "default";
const FOCUS_OPTION_PREFIX: &str = "@tx-timeline-focus";
const PEEK_SESSION_PREFIX: &str = "timeline-peek";
const MAX_KEY_LENGTH: usize = 32;

/// Validates a `--key` channel name (`[A-Za-z0-9_-]`, 1..=32 bytes).
pub fn validate_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KEY_LENGTH {
        return Err(format!(
            "focus key must be 1..={MAX_KEY_LENGTH} characters, got {key:?}"
        ));
    }
    if !key
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(format!(
            "focus key may only contain letters, digits, '-' or '_', got {key:?}"
        ));
    }
    Ok(())
}

/// Normalizes `None` / `"default"` to `None` so the default channel has one canonical name.
pub fn normalize_key(key: Option<&str>) -> Option<&str> {
    key.filter(|value| !value.is_empty() && *value != DEFAULT_KEY)
}

/// Global tmux option holding the focused lane for `key`.
pub fn focus_option(key: Option<&str>) -> String {
    match normalize_key(key) {
        Some(channel) => format!("{FOCUS_OPTION_PREFIX}-{channel}"),
        None => FOCUS_OPTION_PREFIX.to_owned(),
    }
}

/// Managed `tx` session name for `tx timeline peek --open [--key <key>]`.
pub fn peek_session_name(key: Option<&str>) -> String {
    match normalize_key(key) {
        Some(channel) => format!("{PEEK_SESSION_PREFIX}-{channel}"),
        None => PEEK_SESSION_PREFIX.to_owned(),
    }
}

/// Snapshot of the lane currently under the timeline's cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusEntry {
    pub name: String,
    pub sid: String,
    pub live: bool,
    pub state: String,
    pub meta: String,
}

impl FocusEntry {
    pub fn from_lane(lane: &Lane) -> Self {
        Self {
            name: lane.target(),
            sid: lane.sid.clone(),
            live: lane.live,
            state: lane.state.clone(),
            meta: lane.meta.clone(),
        }
    }

    pub fn to_json_string(&self) -> String {
        json!({
            "name": self.name,
            "sid": self.sid,
            "live": self.live,
            "state": self.state,
            "meta": self.meta,
        })
        .to_string()
    }

    pub fn from_json_str(raw: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(raw).ok()?;
        let object = value.as_object()?;
        let name = object.get("name")?.as_str()?.to_owned();
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name,
            sid: object
                .get("sid")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            live: object.get("live").and_then(Value::as_bool).unwrap_or(false),
            state: object
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            meta: object
                .get("meta")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }
}

/// Whether a timeline whose cursor is on `entry` writes it to the channel. An operator's key
/// always does; a refresh only while the channel still holds what this timeline had there
/// (`last`), so a timeline in the background never takes it from the one in use.
pub fn publishes(
    entry: &FocusEntry,
    last: Option<&FocusEntry>,
    published: Option<&FocusEntry>,
    operator: bool,
) -> bool {
    let Some(published) = published else {
        return true;
    };
    let ours =
        last.is_some_and(|last| (&last.sid, &last.name) == (&published.sid, &published.name));
    (operator || ours) && published != entry
}

/// Writes `entry` to the tmux server's global focus option (best effort when no server runs).
pub fn publish(ui: &Ui, key: Option<&str>, entry: &FocusEntry) {
    let option = focus_option(key);
    let value = entry.to_json_string();
    let _ = ui.run(&["set-option", "-g", &option, &value]);
}

/// Reads the currently published focus entry for `key`, if any.
pub fn read(ui: &Ui, key: Option<&str>) -> Option<FocusEntry> {
    let option = focus_option(key);
    let (_, raw) = ui.quiet(&["show-options", "-g", "-vq", &option]);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    FocusEntry::from_json_str(trimmed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingPublish {
    entry: FocusEntry,
    operator: bool,
}

#[derive(Default)]
struct PublishSlot {
    pending: Option<PendingPublish>,
    closed: bool,
}

/// Asynchronous, single-element latest-wins focus publisher so the timeline UI thread never
/// waits on tmux subprocesses before drawing a cursor move.
pub struct FocusPublisher {
    shared: Arc<(Mutex<PublishSlot>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl FocusPublisher {
    pub fn spawn(tmux: Ui, key: Option<String>) -> Self {
        let read_tmux = tmux.clone();
        let read_key = key.clone();
        Self::spawn_with(
            move || read(&read_tmux, read_key.as_deref()),
            move |entry| publish(&tmux, key.as_deref(), entry),
        )
    }

    fn spawn_with<FRead, FWrite>(read_channel: FRead, write_channel: FWrite) -> Self
    where
        FRead: Fn() -> Option<FocusEntry> + Send + 'static,
        FWrite: Fn(&FocusEntry) + Send + 'static,
    {
        let shared = Arc::new((Mutex::new(PublishSlot::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || {
            let (lock, signal) = &*worker_shared;
            let mut last_published: Option<FocusEntry> = None;
            loop {
                let pending = {
                    let mut slot = lock.lock().expect("focus publisher lock");
                    while slot.pending.is_none() && !slot.closed {
                        slot = signal.wait(slot).expect("focus publisher wait");
                    }
                    match slot.pending.take() {
                        Some(pending) => pending,
                        None => break,
                    }
                };
                if !pending.operator && last_published.as_ref() == Some(&pending.entry) {
                    continue;
                }
                let should_write =
                    if pending.operator && last_published.as_ref() != Some(&pending.entry) {
                        true
                    } else {
                        let published = read_channel();
                        publishes(
                            &pending.entry,
                            last_published.as_ref(),
                            published.as_ref(),
                            pending.operator,
                        )
                    };
                if should_write {
                    write_channel(&pending.entry);
                }
                last_published = Some(pending.entry);
            }
        });
        Self {
            shared,
            worker: Some(worker),
        }
    }

    /// Overwrites the single pending slot with `entry`, dropping any superseded earlier move.
    pub fn send(&self, entry: FocusEntry, operator: bool) {
        let (lock, signal) = &*self.shared;
        let mut slot = lock.lock().expect("focus publisher lock");
        let preserved_operator = slot.pending.as_ref().is_some_and(|queued| queued.operator);
        slot.pending = Some(PendingPublish {
            entry,
            operator: operator || preserved_operator,
        });
        signal.notify_one();
    }
}

impl Drop for FocusPublisher {
    fn drop(&mut self) {
        let (lock, signal) = &*self.shared;
        {
            let mut slot = lock.lock().expect("focus publisher lock");
            slot.closed = true;
            signal.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_validation_and_naming() {
        assert!(validate_key("work").is_ok());
        assert!(validate_key("screen_2-main").is_ok());
        assert!(validate_key("").is_err());
        assert!(validate_key("bad key").is_err());
        assert!(validate_key("bad:key").is_err());
        assert!(validate_key(&"a".repeat(33)).is_err());

        assert_eq!(focus_option(None), "@tx-timeline-focus");
        assert_eq!(focus_option(Some("default")), "@tx-timeline-focus");
        assert_eq!(focus_option(Some("left")), "@tx-timeline-focus-left");

        assert_eq!(peek_session_name(None), "timeline-peek");
        assert_eq!(peek_session_name(Some("default")), "timeline-peek");
        assert_eq!(peek_session_name(Some("left")), "timeline-peek-left");
    }

    #[test]
    fn a_background_timeline_leaves_the_channel_alone() {
        let entry = |name: &str, state: &str| FocusEntry {
            name: name.to_owned(),
            sid: name.to_owned(),
            live: true,
            state: state.to_owned(),
            meta: String::new(),
        };
        let (idle, working, other) = (
            entry("a", "idle"),
            entry("a", "working"),
            entry("b", "idle"),
        );
        assert!(publishes(&idle, None, None, false), "a free channel");
        assert!(!publishes(&idle, None, Some(&other), false), "just started");
        assert!(publishes(&working, Some(&idle), Some(&idle), false));
        assert!(!publishes(&working, Some(&idle), Some(&other), false));
        assert!(publishes(&idle, Some(&idle), Some(&other), true), "a key");
        assert!(!publishes(&idle, Some(&idle), Some(&idle), true));
    }

    #[test]
    fn focus_entry_round_trips_json() {
        let entry = FocusEntry {
            name: "vps:worker".to_owned(),
            sid: "vps__abc".to_owned(),
            live: true,
            state: "working".to_owned(),
            meta: "claude · working · 4 msgs".to_owned(),
        };
        let encoded = entry.to_json_string();
        assert_eq!(FocusEntry::from_json_str(&encoded), Some(entry));
        assert_eq!(FocusEntry::from_json_str("not json"), None);
        assert_eq!(FocusEntry::from_json_str(r#"{"name":""}"#), None);
    }

    fn sample_entry(name: &str, state: &str) -> FocusEntry {
        FocusEntry {
            name: name.to_owned(),
            sid: name.to_owned(),
            live: true,
            state: state.to_owned(),
            meta: String::new(),
        }
    }

    #[test]
    fn publisher_coalesces_rapid_moves_to_latest_selection() {
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::channel();
        let release_receiver = Arc::new(Mutex::new(release_receiver));
        let written = Arc::new(Mutex::new(Vec::<String>::new()));

        let write_log = Arc::clone(&written);
        let publisher = FocusPublisher::spawn_with(
            || None,
            move |entry| {
                let mut list = write_log.lock().expect("write log");
                let first = list.is_empty();
                list.push(entry.name.clone());
                drop(list);
                if first {
                    let _ = started_sender.send(());
                    let _ = release_receiver.lock().expect("release lock").recv();
                }
            },
        );

        publisher.send(sample_entry("lane-1", "idle"), true);
        started_receiver.recv().expect("first write started");

        // While lane-1 is in flight, overwrite the single slot rapidly.
        publisher.send(sample_entry("lane-2", "idle"), true);
        publisher.send(sample_entry("lane-3", "idle"), true);
        publisher.send(sample_entry("lane-4", "idle"), true);
        publisher.send(sample_entry("lane-5", "idle"), true);

        release_sender.send(()).expect("release worker");
        drop(publisher);

        let recorded = written.lock().expect("write log").clone();
        assert_eq!(recorded, vec!["lane-1", "lane-5"]);
    }

    #[test]
    fn publisher_preserves_operator_flag_across_refresh_coalescing() {
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::channel();
        let release_receiver = Arc::new(Mutex::new(release_receiver));
        let channel_state = Arc::new(Mutex::new(Some(sample_entry("other-timeline", "idle"))));
        let written = Arc::new(Mutex::new(Vec::<String>::new()));

        let read_state = Arc::clone(&channel_state);
        let write_state = Arc::clone(&channel_state);
        let write_log = Arc::clone(&written);
        let publisher = FocusPublisher::spawn_with(
            move || read_state.lock().expect("channel").clone(),
            move |entry| {
                *write_state.lock().expect("channel") = Some(entry.clone());
                let mut list = write_log.lock().expect("write log");
                let first = list.is_empty();
                list.push(entry.name.clone());
                drop(list);
                if first {
                    let _ = started_sender.send(());
                    let _ = release_receiver.lock().expect("release lock").recv();
                }
            },
        );

        publisher.send(sample_entry("lane-1", "idle"), true);
        started_receiver.recv().expect("first write started");

        // Simulate another timeline stealing the channel, then an operator move followed by a
        // background refresh tick before the worker drains the slot.
        *channel_state.lock().expect("channel") = Some(sample_entry("other-timeline", "idle"));
        publisher.send(sample_entry("lane-2", "idle"), true);
        publisher.send(sample_entry("lane-2", "working"), false);

        release_sender.send(()).expect("release worker");
        drop(publisher);

        let recorded = written.lock().expect("write log").clone();
        assert_eq!(recorded, vec!["lane-1", "lane-2"]);
        assert_eq!(
            channel_state
                .lock()
                .expect("channel")
                .as_ref()
                .map(|entry| entry.state.as_str()),
            Some("working")
        );
    }

    #[test]
    fn publisher_respects_other_timeline_on_background_refresh() {
        let channel_state = Arc::new(Mutex::new(Some(sample_entry("other-timeline", "idle"))));
        let written = Arc::new(Mutex::new(Vec::<String>::new()));

        let read_state = Arc::clone(&channel_state);
        let write_log = Arc::clone(&written);
        let publisher = FocusPublisher::spawn_with(
            move || read_state.lock().expect("channel").clone(),
            move |entry| {
                write_log.lock().expect("write log").push(entry.name.clone());
            },
        );

        publisher.send(sample_entry("lane-1", "idle"), false);
        publisher.send(sample_entry("lane-1", "working"), false);
        drop(publisher);

        assert!(written.lock().expect("write log").is_empty());
    }
}
