//! The timeline's settings: what `C` shows and `config.yaml`'s `plugins.timeline.settings`
//! holds. [`declarations`] lists them;
//! [`Settings::parse`] turns values (saved, plus this run's keys and flags) into what the view
//! uses. Every setting is optional; the defaults are the view as it always was.

use serde_json::{Value, json};
use tx_client::settings::{Kind, Setting, Values, value_of};
use tx_core::keys::KEYS;

use crate::verbs::parse_duration_minutes;

pub const WINDOWS: [&str; 10] = [
    "15m", "30m", "1h", "2h", "4h", "8h", "12h", "1d", "2d", "7d",
];
pub const DEFAULT_WINDOW: &str = "30m";

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Minutes.
    pub window: f64,
    pub hide_inactive: bool,
    pub hide_ended: bool,
    pub state_marker: bool,
    pub engine_icons: bool,
    pub attached_marker: bool,
    pub host_column: bool,
    pub arrows: bool,
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// Every setting, in the panel's order.
pub fn declarations() -> Vec<Setting> {
    vec![
        Setting {
            key: "window",
            section: "time",
            label: "Window",
            description: "How far back the view reaches from now (--last overrides it for a run).",
            kind: Kind::Choice(names(&WINDOWS)),
            default: json!(DEFAULT_WINDOW),
        },
        Setting {
            key: "hide_inactive",
            section: "lanes",
            label: "Hide inactive",
            description: "Hide live agents whose last activity is outside the time window.",
            kind: Kind::Toggle,
            default: json!(false),
        },
        Setting {
            key: "hide_ended",
            section: "lanes",
            label: "Hide ended",
            description: "Hide lanes whose agents have all ended (the × lanes).",
            kind: Kind::Toggle,
            default: json!(false),
        },
        Setting {
            key: "state_marker",
            section: "lanes",
            label: "State icons",
            description: "Show the state icon (● working, ▲ needs you, ◷ waiting, ○ idle) on the left of each lane; the right-side gutter stays on.",
            kind: Kind::Toggle,
            default: json!(true),
        },
        Setting {
            key: "engine_icons",
            section: "lanes",
            label: "Engine icons",
            description: "Show the engine icon (✳ Claude, ✦ Antigravity, ⬡ Codex) beside each lane name.",
            kind: Kind::Toggle,
            default: json!(true),
        },
        Setting {
            key: "attached_marker",
            section: "lanes",
            label: "Attached icons",
            description: "Show the attached icon (◫) beside lanes that have an attached tmux client.",
            kind: Kind::Toggle,
            default: json!(true),
        },
        Setting {
            key: "host_column",
            section: "lanes",
            label: "Host column",
            description: "Show a plain host column beside each lane name when remote hosts are active.",
            kind: Kind::Toggle,
            default: json!(false),
        },
        Setting {
            key: "arrows",
            section: "details",
            label: "Arrows",
            description: "Draw message and spawn arrows between lanes (a selected one always shows).",
            kind: Kind::Toggle,
            default: json!(true),
        },
    ]
}

fn bad(key: &str, expected: &str, value: &Value) -> String {
    format!("plugins.timeline.settings.{key}: expected {expected}, got {value}")
}

impl Settings {
    /// `values` over the declared defaults. `Err` names the first key that is unknown or holds
    /// the wrong kind of value: the file is the operator's, so this is the boundary. `keys`,
    /// the plugin's key table, is the IDE's to read (`tx_core::keys`) and is left alone here.
    pub fn parse(declarations: &[Setting], values: &Values) -> Result<Self, String> {
        if let Some(unknown) = values.keys().find(|key| {
            key.as_str() != KEYS
                && !declarations
                    .iter()
                    .any(|setting| setting.key == key.as_str())
        }) {
            return Err(format!(
                "plugins.timeline.settings.{unknown}: unknown setting"
            ));
        }
        let get = |key: &str| value_of(declarations, values, key);
        let toggle = |key: &str| {
            get(key)
                .as_bool()
                .ok_or_else(|| bad(key, "true or false", get(key)))
        };
        let window = get("window")
            .as_str()
            .and_then(parse_duration_minutes)
            .ok_or_else(|| bad("window", "a duration like 30m, 2h or 1d", get("window")))?;
        Ok(Self {
            window,
            hide_inactive: toggle("hide_inactive")?,
            hide_ended: toggle("hide_ended")?,
            state_marker: toggle("state_marker")?,
            engine_icons: toggle("engine_icons")?,
            attached_marker: toggle("attached_marker")?,
            host_column: toggle("host_column")?,
            arrows: toggle("arrows")?,
        })
    }

    pub fn defaults() -> Self {
        Self::parse(&declarations(), &Values::new()).expect("the declared defaults parse")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(value: Value) -> Values {
        value.as_object().expect("a mapping").clone()
    }

    #[test]
    fn a_moved_key_leaves_the_other_settings_in_effect() {
        let settings = Settings::parse(
            &declarations(),
            &values(json!({"keys": {"open": "C-t"}, "window": "2h", "arrows": false})),
        );
        assert_eq!(
            settings,
            Ok(Settings {
                window: 120.0,
                hide_inactive: false,
                hide_ended: false,
                state_marker: true,
                engine_icons: true,
                attached_marker: true,
                host_column: false,
                arrows: false,
            })
        );
        assert_eq!(
            Settings::parse(&declarations(), &values(json!({"keys": {"open": null}}))),
            Ok(Settings::defaults())
        );
    }

    /// The manifest's `settings` are what `tx config --defaults` documents and what `tx config`
    /// checks a setting's name against: they name every declared setting with its default, and
    /// besides the key table nothing else.
    #[test]
    fn the_manifest_names_every_setting_with_its_default() {
        let manifest = tx_core::plugin::Manifest::read(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.yaml"),
        )
        .expect("the timeline's manifest reads");
        let mut expected: Values = declarations()
            .into_iter()
            .map(|setting| (setting.key.to_owned(), setting.default))
            .collect();
        expected.insert(KEYS.to_owned(), manifest.settings[KEYS].clone());
        assert_eq!(manifest.settings, Value::Object(expected));
    }

    #[test]
    fn an_unknown_setting_is_still_refused_next_to_keys() {
        assert_eq!(
            Settings::parse(
                &declarations(),
                &values(json!({"keys": {"open": "C-t"}, "windw": "2h"})),
            ),
            Err("plugins.timeline.settings.windw: unknown setting".to_owned())
        );
    }
}
