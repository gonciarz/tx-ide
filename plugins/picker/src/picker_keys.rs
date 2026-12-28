//! The picker's vim-style normal mode and the Esc handler behind `_picker-key`. Port of main's
//! `crates/tx/src/picker_keys.rs` without the row-number digits.

use tx_client::render::{BOLD, RESET};
use tx_client::theme::{Role, active};

pub const NORMAL_PROMPT: &str = "  › ";
pub const SEARCH_PROMPT: &str = "  / ";

const ACTION_KEYS: [&str; 21] = [
    "j", "k", "g", "G", "ctrl-d", "ctrl-u", "/", "i", "d", "t", "r", "q", "ctrl-y", "n", "a", "p",
    "f", "m", "M", "@", "A",
];

/// Every printable key but the action keys, and space: bound to `ignore` in normal mode.
pub fn ignored_keys() -> Vec<String> {
    (b'!'..=b'~')
        .map(|byte| char::from(byte).to_string())
        .filter(|key| !ACTION_KEYS.contains(&key.as_str()))
        .chain(["space".to_owned()])
        .collect()
}

/// `(` and `)` go in a `[...]` argument: they would end a `(...)` one.
pub fn toggle_normal_keys(action: &str) -> String {
    let (parens, rest): (Vec<String>, Vec<String>) = ACTION_KEYS
        .iter()
        .map(ToString::to_string)
        .chain(ignored_keys())
        .partition(|key| key == "(" || key == ")");
    format!(
        "{action}({})+{action}[{}]",
        rest.join(","),
        parens.join(",")
    )
}

/// `message_hint` is [`tx_client::message::Messenger::key_hint`], in both footers.
pub fn normal_footer(message_hint: &str) -> String {
    let accent = active().ansi_fg(Role::Accent);
    format!(
        "{accent}{BOLD} NORMAL{RESET}  j/k · ⏎ · f focus · a attach · p popup · {message_hint} · @ ask · A artifacts · / find · d ^y kill · t tags"
    )
}

pub fn search_footer(message_hint: &str) -> String {
    let accent = active().ansi_fg(Role::Accent);
    format!(
        "{accent}{BOLD} SEARCH{RESET}  esc · ⏎ here · alt-f focus · alt-a attach · alt-p popup · alt-{message_hint} · alt-@ ask · alt-A artifacts"
    )
}

/// Esc: back to normal mode while searching, else close the picker.
pub fn esc(searching: bool, message_hint: &str) -> String {
    if searching {
        format!(
            "change-prompt({NORMAL_PROMPT})+{}+change-footer:{}",
            toggle_normal_keys("rebind"),
            normal_footer(message_hint)
        )
    } else {
        "abort".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_leaves_search_then_closes() {
        let leave = esc(true, "m/M message");
        assert!(leave.starts_with("change-prompt(  › )+rebind("));
        assert!(leave.ends_with(&normal_footer("m/M message")));
        assert_eq!(esc(false, "m/M message"), "abort");
    }

    #[test]
    fn footers_show_the_message_hint() {
        assert!(normal_footer("m/M message").contains("· m/M message · @ ask ·"));
        assert!(search_footer("m/M message").contains("· alt-m/M message · alt-@ ask ·"));
        assert!(normal_footer("m message").contains("· m message · @ ask ·"));
        assert!(search_footer("m message").contains("· alt-m message · alt-@ ask ·"));
    }

    #[test]
    fn digits_are_not_keys() {
        let ignored = ignored_keys();
        for digit in '0'..='9' {
            assert!(ignored.contains(&digit.to_string()), "{digit}");
        }
        for key in ["j", "/", "a", "p", "f", "m", "M", "@", "A", "d"] {
            assert!(!ignored.contains(&key.to_owned()), "{key}");
        }
        assert!(ignored.contains(&"space".to_owned()));
        assert!(ignored.contains(&"y".to_owned()));
    }

    #[test]
    fn toggling_puts_parens_in_brackets() {
        let unbind = toggle_normal_keys("unbind");
        assert!(
            unbind.starts_with("unbind(j,k,g,G,ctrl-d,ctrl-u,/,i,d,t,r,q,ctrl-y,n,a,p,f,m,M,@,A,")
        );
        assert!(unbind.ends_with("+unbind[(,)]"));
    }
}
