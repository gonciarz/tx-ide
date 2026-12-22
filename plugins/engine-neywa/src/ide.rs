//! The IDE `talk` runs in: its tmux server, asked and told, and `tx` itself.

use std::process::{Command, Stdio};

use tx_core::{Tmux, TxCore};

/// A message on tmux's message line stays this long, in milliseconds.
const MESSAGE_MILLISECONDS: &str = "4000";
/// How deep sessions are shown in panes of others, at the most.
const NESTING_LIMIT: usize = 8;
/// Editors and pagers: outside of an insert mode a letter is a command.
const COMMANDED: [&str; 7] = ["nvim", "vim", "vi", "less", "more", "man", "most"];
/// The programs of tx's that text is typed into: the input box, and an agent on another host.
const TYPED_INTO: [&str; 2] = ["tx-input-box", "tx-remote"];

/// Runs `tx` with `arguments` on this IDE: what it printed, or its complaint.
pub fn tx(core: &TxCore, arguments: &[&str]) -> Result<String, String> {
    let ran = Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .args(arguments)
        .output()
        .map_err(|error| error.to_string())?;
    if !ran.status.success() {
        let complaint = String::from_utf8_lossy(&ran.stderr);
        return Err(complaint.trim().trim_start_matches("tx: ").to_owned());
    }
    Ok(String::from_utf8_lossy(&ran.stdout).trim().to_owned())
}

pub fn tmux(core: &TxCore) -> Tmux {
    Tmux::new("tmux", core.socket_path(), core.config().tmux_conf_path())
}

/// Runs a tmux command (or several, a `;` between them) on the IDE's server: what it printed,
/// or its complaint.
pub fn run(core: &TxCore, arguments: &[&str]) -> Result<String, String> {
    let tmux = tmux(core);
    let arguments: Vec<std::ffi::OsString> = arguments.iter().map(Into::into).collect();
    let ran = Command::new(tmux.binary())
        .args(tmux.argv(&arguments))
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if !ran.status.success() {
        return Err(String::from_utf8_lossy(&ran.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&ran.stdout).trim_end().to_owned())
}

/// What a client shows: ids, which outlive a rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub session: String,
    pub pane: String,
}

/// What the client whose `field` is `value` shows. `display-message -c` does not say: it goes
/// by the session used last.
pub fn shown(core: &TxCore, field: &str, value: &str) -> Option<Shown> {
    let format = format!("#{{{field}}}\t#{{session_id}}\t#{{pane_id}}");
    let clients = run(core, &["list-clients", "-F", &format]).ok()?;
    clients.lines().find_map(|client| {
        let mut fields = client.split('\t');
        (fields.next()? == value).then_some(())?;
        Some(Shown {
            session: fields.next()?.to_owned(),
            pane: fields.next()?.to_owned(),
        })
    })
}

/// Whether what is typed into `pane` is text. One of tx's own screens takes each letter for a
/// key, and some of those stop agents; an editor may delete lines. A pane that shows a session
/// is asked about that one's.
pub fn takes_text(core: &TxCore, pane: &str) -> bool {
    let mut pane = pane.to_owned();
    for _ in 0..NESTING_LIMIT {
        let format = "#{pane_tty}\t#{pane_current_command}";
        let Ok(answer) = run(core, &["display-message", "-p", "-t", &pane, format]) else {
            return true;
        };
        let (terminal, program) = answer.split_once('\t').unwrap_or_default();
        match shown(core, "client_tty", terminal) {
            Some(nested) => pane = nested.pane,
            None => {
                return TYPED_INTO.contains(&program)
                    || !(program.starts_with("tx-") || COMMANDED.contains(&program));
            }
        }
    }
    true
}

/// The tmux key that `action` of this plugin is bound to, with its prefix.
pub fn bound(core: &TxCore, action: &str) -> Option<String> {
    let key = tx_core::keys::label(core, crate::PLUGIN_ID, action);
    (key != crate::PLUGIN_ID).then_some(key)
}

/// `text` on the message line of the tmux client `client`.
pub fn tell(core: &TxCore, client: &str, text: &str) {
    // As it is: tmux would read a format, or a date, into it.
    let text = text.replace('#', "##").replace('%', "%%");
    let message = ["display-message", "-c", client, "-d", MESSAGE_MILLISECONDS];
    let _ = run(core, &[&message[..], &[&text]].concat());
}
