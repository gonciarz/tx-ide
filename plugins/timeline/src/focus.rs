//! Shared focus channel linking `tx timeline` (producer) and `tx timeline peek` (consumer).
//!
//! Stored as a tmux server global option (`@tx-timeline-focus` for the default key, or
//! `@tx-timeline-focus-<key>` for named channels), so focus state stays scoped to the `tx`
//! server instance with zero disk I/O and sub-millisecond reads/writes.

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
            name: lane.name.clone(),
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
}
