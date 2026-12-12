//! A plugin's key table: the `keys` mapping of its settings, action name → tmux key. The
//! plugin's default settings name every action it has; the user's block may move one
//! (`keys.<action>: <key>`) or unbind it (`null`). A default that is modifiers and nothing else
//! (`M-`) is a modifier family: the action binds those modifiers with each digit 1-9, and a
//! user's value is modifiers too. The default decides it, never the spelling of a key: `-`, `C--`
//! and `M--` are keys, and no key is modifiers alone, so a table that passed [`check`] holds
//! modifiers for a family and for nothing else. The front end turns the table into tmux
//! bindings; core only checks the table, the plugin's own when its manifest is read
//! ([`check_defaults`]) and the user's block against it ([`check`]).

use serde_json::Value;

use crate::core::TxCore;

/// The settings key that holds a plugin's key table.
pub const KEYS: &str = "keys";

/// Refuses a plugin's own settings whose `keys` is not a key table: every action name must
/// match `[a-z_]+` and every value be a tmux key, modifiers (a family) or `null`. The front end
/// makes each action a part of a tmux option's name and splices its key into quoted tmux config
/// ([`option_word`]), so a plugin that keeps anything else under `keys` would break the server's
/// config or put its values into the server's options. No `keys`, or a `null` one: nothing to check.
/// `Err`: why, naming the key from `settings` on.
pub fn check_defaults(settings: &Value) -> Result<(), String> {
    let table = match settings.get(KEYS) {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Object(table)) => table,
        Some(other) => {
            return Err(format!(
                "settings.{KEYS} must map an action to a tmux key, got {other}"
            ));
        }
    };
    for (action, value) in table {
        let named = !action.is_empty()
            && action
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_');
        if !named {
            return Err(format!(
                "settings.{KEYS}: the action name {action:?} must match [a-z_]+"
            ));
        }
        let valid = match value {
            Value::Null => true,
            Value::String(key) => is_tmux_key(key) || is_modifiers(key),
            _ => false,
        };
        if !valid {
            return Err(format!(
                "settings.{KEYS}.{action}: {value} is not a tmux key such as t, C-t, M-Left or \
                 F5, modifiers such as M- (the digits 1-9 are added), or null"
            ));
        }
    }
    Ok(())
}

/// Refuses a user settings block whose `keys` names an action `defaults` does not have, or holds
/// a value that is not a tmux key (or, for a modifier family, not modifiers). No `keys`: nothing
/// to check. `Err`: why, naming the key from `settings` on.
pub fn check(defaults: &Value, user: &Value) -> Result<(), String> {
    let Some(table) = user.get(KEYS) else {
        return Ok(());
    };
    let refuse = |reason: String| reason;
    let Value::Object(table) = table else {
        return Err(refuse(format!(
            "settings.{KEYS} must map an action to a tmux key, got {table}"
        )));
    };
    let known = defaults.get(KEYS).and_then(Value::as_object);
    for (action, value) in table {
        let Some(default) = known.and_then(|known| known.get(action)) else {
            let actions: Vec<&str> = known
                .into_iter()
                .flat_map(|known| known.keys().map(String::as_str))
                .collect();
            return Err(refuse(format!(
                "settings.{KEYS}.{action}: no such action (this plugin has: {})",
                if actions.is_empty() {
                    "none".to_owned()
                } else {
                    actions.join(", ")
                }
            )));
        };
        let family = default.as_str().is_some_and(is_modifiers);
        let valid = match value {
            Value::Null => true,
            Value::String(key) if family => is_modifiers(key),
            Value::String(key) => is_tmux_key(key),
            _ => false,
        };
        if !valid {
            let expected = if family {
                "modifiers such as M- or C-M- (the digits 1-9 are added), or null"
            } else {
                "a tmux key such as t, C-t, M-Left or F5, or null"
            };
            return Err(refuse(format!(
                "settings.{KEYS}.{action}: {value} is not {expected}"
            )));
        }
    }
    Ok(())
}

/// tmux's names for keys that are not one character (case-insensitive, as tmux reads them).
const NAMED: &[&str] = &[
    "Tab", "BTab", "Space", "BSpace", "Enter", "Escape", "Up", "Down", "Left", "Right", "Home",
    "End", "IC", "Insert", "DC", "Delete", "NPage", "PageDown", "PgDn", "PPage", "PageUp", "PgUp",
];

/// Modifiers (`C-`, `M-`, `S-`) and then one key: a printable ASCII character, a named key, or
/// F1-F12. A quote or a backslash is a key like any other: [`option_word`] quotes it for tmux.
pub fn is_tmux_key(text: &str) -> bool {
    let mut base = text;
    while let Some(rest) = strip_modifier(base).filter(|rest| !rest.is_empty()) {
        base = rest;
    }
    let mut characters = base.chars();
    let single = match (characters.next(), characters.next()) {
        (Some(character), None) => Some(character),
        _ => None,
    };
    match single {
        Some(character) => character.is_ascii_graphic(),
        None => {
            NAMED.iter().any(|name| name.eq_ignore_ascii_case(base))
                || base
                    .strip_prefix(['F', 'f'])
                    .and_then(|number| number.parse::<u8>().ok())
                    .is_some_and(|number| (1..=12).contains(&number))
        }
    }
}

/// One or more modifiers and nothing else: `M-`, `C-M-`.
pub fn is_modifiers(text: &str) -> bool {
    let mut rest = text;
    while let Some(after) = strip_modifier(rest) {
        rest = after;
    }
    rest.is_empty() && !text.is_empty()
}

fn strip_modifier(text: &str) -> Option<&str> {
    let mut characters = text.chars();
    match (characters.next(), characters.next()) {
        (Some('C' | 'c' | 'M' | 'm' | 'S' | 's'), Some('-')) => Some(&text[2..]),
        _ => None,
    }
}

/// One spelling per key, for telling whether two settings name the same one: tmux reads
/// modifiers in any case and order (`c-M-x` is `M-C-x`) and key names in any case (`pgup`), but
/// a single character as written (`t` is not `T`).
pub fn canonical(key: &str) -> String {
    let mut modifiers = Vec::new();
    let mut base = key;
    while let Some(rest) = strip_modifier(base).filter(|rest| !rest.is_empty()) {
        modifiers.push(base[..1].to_ascii_uppercase());
        base = rest;
    }
    modifiers.sort();
    modifiers.dedup();
    let base = if base.chars().count() > 1 {
        base.to_ascii_lowercase()
    } else {
        base.to_owned()
    };
    modifiers
        .into_iter()
        .map(|modifier| format!("{modifier}-"))
        .chain([base])
        .collect()
}

/// The word of tmux config that sets a key option to `key`: `set -g @tx-key-<plugin>-<action>
/// <word>`. A key fragment splices the option's value between single quotes (`bind '$KEY' …`),
/// and tmux's single quotes hold every character but `'` itself. So the value spells a `'` as
/// `'"'"'`: that ends the fragment's quotes, gives the `'` in double quotes and opens single
/// quotes again, and tmux joins the pieces into one word as a shell does. No fragment has to
/// know. The word is the value in single quotes, or in double quotes when it holds a `'`; a key
/// holds one character besides its modifiers, so such a value has nothing else to escape.
pub fn option_word(key: &str) -> String {
    if key.contains('\'') {
        format!("\"{}\"", key.replace('\'', "'\\\"'\\\"'"))
    } else {
        format!("'{key}'")
    }
}

/// How a message names what the user pressed for a plugin's prefix-table action: `prefix+t` with
/// the key the settings give it, or the plugin's id when the action is unbound (it ran some other
/// way).
pub fn label(core: &TxCore, plugin: &str, action: &str) -> String {
    match core
        .plugin_settings(plugin)
        .and_then(|settings| settings.get(KEYS)?.get(action)?.as_str())
    {
        Some(key) => format!("prefix+{key}"),
        None => plugin.to_owned(),
    }
}

/// The tmux keys one entry of a checked table binds: a modifier family ([`is_modifiers`], which
/// the action's default made it) is its nine digits, a key itself, `-` and `C--` included.
pub fn expand(key: &str) -> Vec<String> {
    if is_modifiers(key) {
        (1..=9).map(|digit| format!("{key}{digit}")).collect()
    } else {
        vec![key.to_owned()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_key_has_one_canonical_spelling() {
        assert_eq!(canonical("c-t"), canonical("C-t"));
        assert_eq!(canonical("m-C-x"), canonical("C-M-x"));
        assert_eq!(canonical("pgup"), canonical("PgUp"));
        assert_eq!(canonical("C-Tab"), "C-tab");
        assert_ne!(canonical("t"), canonical("T"));
        assert_ne!(canonical("C-t"), canonical("C-T"));
        assert_eq!(canonical("-"), "-");
        assert_eq!(canonical("M--"), "M--");
    }

    #[test]
    fn plausible_keys() {
        for key in [
            "t", "T", "/", "-", "|", ";", "#", "C-t", "M-Left", "C-S-Tab", "c-h", "F5", "f12",
            "C--", "Space", "pageup", "M-C-x", "'", "\"", "\\", "C-'", "M-\\",
        ] {
            assert!(is_tmux_key(key), "{key:?}");
        }
        for key in [
            "",
            " ",
            "tt",
            "C-",
            "F13",
            "F0",
            "''",
            "é",
            "open picker",
            "X-t",
            "None",
        ] {
            assert!(!is_tmux_key(key), "{key:?}");
        }
    }

    /// What a fragment splices between single quotes reads as the key: tmux's own parser is
    /// asked in `tests/ide.rs`.
    #[test]
    fn a_key_option_is_written_as_a_word_of_tmux_config() {
        assert_eq!(option_word("t"), "'t'");
        assert_eq!(option_word(""), "''");
        assert_eq!(option_word("\""), "'\"'");
        assert_eq!(option_word("\\"), "'\\'");
        assert_eq!(option_word("#"), "'#'");
        assert_eq!(option_word("'"), r#""'\"'\"'""#);
        assert_eq!(option_word("C-'"), r#""C-'\"'\"'""#);
    }

    #[test]
    fn modifier_families() {
        for text in ["M-", "C-M-", "s-"] {
            assert!(is_modifiers(text), "{text:?}");
        }
        for text in ["", "M", "M-1", "-", "X-"] {
            assert!(!is_modifiers(text), "{text:?}");
        }
        assert_eq!(expand("M-").len(), 9);
        assert_eq!(expand("M-")[0], "M-1");
        assert_eq!(expand("C-Tab"), ["C-Tab"]);
    }

    #[test]
    fn a_plugins_own_table_is_checked() {
        for settings in [
            json!(null),
            json!("text"),
            json!({"editor": "nvim"}),
            json!({"keys": null}),
            json!({"keys": {}}),
            json!({"keys": {"open": "t", "new_agent": "C-S-Tab", "pane": "C-M-", "off": null}}),
        ] {
            assert_eq!(check_defaults(&settings), Ok(()), "{settings}");
        }
        for (settings, names) in [
            (json!({"keys": ["a", "b"]}), "settings.keys must map"),
            (json!({"keys": "sk-secret"}), "settings.keys must map"),
            (json!({"keys": {"open picker": "t"}}), "\"open picker\""),
            (json!({"keys": {"open'": "t"}}), "\"open'\""),
            (json!({"keys": {"Open": "t"}}), "[a-z_]+"),
            (json!({"keys": {"open-it": "t"}}), "[a-z_]+"),
            (json!({"keys": {"": "t"}}), "[a-z_]+"),
            (json!({"keys": {"open": "''"}}), "settings.keys.open"),
            (json!({"keys": {"open": "two words"}}), "\"two words\""),
            (json!({"keys": {"open": ""}}), "settings.keys.open"),
            (json!({"keys": {"open": 1}}), "settings.keys.open: 1"),
            (
                json!({"keys": {"api": {"token": "sk-secret"}}}),
                "settings.keys.api",
            ),
        ] {
            let error = check_defaults(&settings).unwrap_err();
            assert!(error.contains(names), "{settings}: {error}");
        }
    }

    /// A key that ends in `-` is a key: the default of its action is one, so it is never a
    /// family, in the table's keys or in what a user may set.
    #[test]
    fn a_key_ending_in_a_dash_is_one_key() {
        for key in ["-", "C--", "M--", "C-M--"] {
            assert!(is_tmux_key(key) && !is_modifiers(key), "{key:?}");
            assert_eq!(expand(key), [key]);
        }
        let defaults = json!({"keys": {"split": "-", "shrink": "C--", "open": "t", "pane": "M-"}});
        let ok = |user| check(&defaults, &user);
        assert!(ok(json!({"keys": {"split": "s", "shrink": "M--", "open": "-"}})).is_ok());
        let error = ok(json!({"keys": {"split": "M-"}})).unwrap_err();
        assert!(
            error.contains("keys.split") && error.contains("a tmux key"),
            "{error}"
        );
        let error = ok(json!({"keys": {"pane": "-"}})).unwrap_err();
        assert!(
            error.contains("keys.pane") && error.contains("modifiers"),
            "{error}"
        );
    }

    #[test]
    fn a_user_table_is_checked_against_the_defaults() {
        let defaults = json!({"keys": {"open": "t", "pane": "M-"}});
        let ok = |user| check(&defaults, &user);
        assert!(ok(json!(null)).is_ok());
        assert!(ok(json!({"other": 1})).is_ok());
        assert!(ok(json!({"keys": {"open": "p", "pane": "C-M-"}})).is_ok());
        assert!(ok(json!({"keys": {"open": null, "pane": null}})).is_ok());
        let error = ok(json!({"keys": {"opne": "p"}})).unwrap_err().to_string();
        assert!(error.contains("keys.opne"), "{error}");
        assert!(error.contains("open, pane"), "{error}");
        let error = ok(json!({"keys": {"open": "two words"}}))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("keys.open") && error.contains("two words"),
            "{error}"
        );
        assert!(ok(json!({"keys": {"pane": "M-1"}})).is_err());
        assert!(ok(json!({"keys": {"open": "M-"}})).is_err());
        assert!(ok(json!({"keys": {"open": 1}})).is_err());
        assert!(ok(json!({"keys": null})).is_err());
        assert!(check(&json!(null), &json!({"keys": {"a": "b"}})).is_err());
    }
}
