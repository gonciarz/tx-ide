//! Delivery of one [`Input`] to one running session: text is pasted into the pane with
//! `paste-buffer -d -p -r` (bracketed paste for TUI engines, preserving newlines and large
//! payloads; raw verbatim bytes for plain shells), a pause lets the engine's input handling
//! settle, then `Enter` submits it when the input says so; a key is pressed as it is. A receipt
//! means input was submitted: not read, not completed, not retried.

use std::time::Duration;

use crate::engine::Input;
use crate::tmux::{Tmux, TmuxError};

/// Between typing the envelope and pressing `Enter`: long enough for an interactive engine to
/// register pasted-looking input as text rather than a shortcut.
pub const DELIVERY_PAUSE: Duration = Duration::from_millis(300);

/// Who a message is framed as coming from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeSender<'a> {
    /// The operator; `via` names where they typed (a view, an nvim buffer).
    User { via: Option<&'a str> },
    /// Another agent, named by its session name.
    Agent { name: &'a str },
}

pub fn build_envelope(sender: &EnvelopeSender<'_>, text: &str) -> String {
    match sender {
        EnvelopeSender::User { via: None } => format!("<from-user>{text}</from-user>"),
        EnvelopeSender::User { via: Some(via) } => {
            format!("<from-user session=\"{via}\">{text}</from-user>")
        }
        EnvelopeSender::Agent { name } => {
            format!("<from-agent session=\"{name}\">{text}</from-agent>")
        }
    }
}

/// Delivers `input` into `pane`: cancels any active copy-mode or view-mode first so keys reach
/// the running program, pastes text via bracketed paste, then after `pause` presses `Enter` if it
/// is to be submitted, leaving such a mode again first; a key is pressed at once.
pub fn deliver(tmux: &Tmux, pane: &str, input: &Input, pause: Duration) -> Result<(), TmuxError> {
    tmux.cancel_mode(pane)?;
    match input {
        Input::Text { text, submit } => {
            tmux.paste_text(pane, text)?;
            if *submit {
                std::thread::sleep(pause);
                // Scrolled back meanwhile, the pane would take `Enter` for itself.
                tmux.cancel_mode(pane)?;
                tmux.send_enter(pane)?;
            }
            Ok(())
        }
        Input::Key(key) => tmux.send_key(pane, key.tmux_name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    const USER: EnvelopeSender<'static> = EnvelopeSender::User { via: None };

    #[test]
    fn user_envelope() {
        assert_eq!(build_envelope(&USER, "hi"), "<from-user>hi</from-user>");
    }

    #[test]
    fn user_envelope_names_where_the_operator_typed() {
        assert_eq!(
            build_envelope(
                &EnvelopeSender::User {
                    via: Some("plan.md")
                },
                "hi"
            ),
            "<from-user session=\"plan.md\">hi</from-user>"
        );
    }

    #[test]
    fn agent_envelope_names_the_sender() {
        assert_eq!(
            build_envelope(&EnvelopeSender::Agent { name: "worker-1" }, "hi"),
            "<from-agent session=\"worker-1\">hi</from-agent>"
        );
    }

    #[test]
    fn text_is_kept_verbatim() {
        let text = "line one\nline two; <tag> \"q\" ; é 😀";
        assert_eq!(
            build_envelope(&USER, text),
            format!("<from-user>{text}</from-user>")
        );
        assert_eq!(build_envelope(&USER, ""), "<from-user></from-user>");
    }

    #[test]
    fn pause_is_the_documented_value() {
        assert_eq!(DELIVERY_PAUSE, Duration::from_millis(300));
    }

    /// A pane on a private tmux server whose shell `reader` writes its input to a file.
    struct Recipient {
        directory: tempfile::TempDir,
        tmux: Tmux,
        pane: String,
    }

    impl Recipient {
        /// `None` where tmux is not installed.
        fn start(reader: &str) -> Option<Self> {
            if Command::new("tmux").arg("-V").output().is_err() {
                eprintln!("tmux not available; skipping");
                return None;
            }
            let directory = tempfile::Builder::new()
                .prefix("tx")
                .tempdir_in("/tmp")
                .unwrap();
            let tmux = Tmux::new("tmux", directory.path().join("tmux.sock"), "/dev/null");
            let file = directory.path().join("got.txt");
            let id: crate::agent::AgentId = "m".parse().unwrap();
            tmux.new_session(
                "m",
                Path::new("/"),
                "sh",
                &[
                    "-c".into(),
                    format!("{reader} > {}; sleep 30", file.display()),
                ],
                &[],
            )
            .unwrap();
            tmux.set_tx_id("m", &id).unwrap();
            let pane = tmux.is_live(&id).unwrap().unwrap().pane_target;
            std::thread::sleep(Duration::from_millis(200));
            Some(Self {
                directory,
                tmux,
                pane,
            })
        }

        /// What arrived, once it is as long as `expected` or five seconds have passed.
        fn received(&self, expected: &str) -> String {
            let file = self.directory.path().join("got.txt");
            for _ in 0..50 {
                if std::fs::read(&file).is_ok_and(|bytes| bytes.len() >= expected.len()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            std::fs::read_to_string(&file).unwrap()
        }
    }

    impl Drop for Recipient {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(self.tmux.argv(&["kill-server".into()]))
                .output();
        }
    }

    #[test]
    fn deliver_types_the_envelope_and_submits_it() {
        let Some(recipient) = Recipient::start("head -n 2") else {
            return;
        };
        let Recipient { tmux, pane, .. } = &recipient;
        deliver(
            tmux,
            pane,
            &Input::line("-x ; one;"),
            Duration::from_millis(10),
        )
        .unwrap();
        // Unsubmitted text waits in the line for a later key.
        deliver(
            tmux,
            pane,
            &Input::Text {
                text: "two".into(),
                submit: false,
            },
            Duration::from_millis(10),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        deliver(
            tmux,
            pane,
            &Input::Key(crate::engine::Key::Enter),
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(recipient.received("-x ; one;\ntwo\n"), "-x ; one;\ntwo\n");
        assert!(deliver(tmux, "%999", &Input::line("x"), Duration::ZERO).is_err());
    }

    #[test]
    fn deliver_cancels_copy_mode_before_pasting() {
        let Some(recipient) = Recipient::start("head -n 1") else {
            return;
        };
        let Recipient { tmux, pane, .. } = &recipient;
        assert!(
            Command::new("tmux")
                .args(tmux.argv(&["setw".into(), "-g".into(), "mode-keys".into(), "vi".into()]))
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("tmux")
                .args(tmux.argv(&[
                    "copy-mode".into(),
                    "-e".into(),
                    "-t".into(),
                    pane.clone().into()
                ]))
                .status()
                .unwrap()
                .success()
        );
        deliver(
            tmux,
            pane,
            &Input::line("after-copy-mode"),
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(recipient.received("after-copy-mode\n"), "after-copy-mode\n");
    }

    /// The operator may scroll the pane back between the paste and `Enter`.
    #[test]
    fn deliver_submits_when_the_pane_is_scrolled_during_the_pause() {
        let Some(recipient) = Recipient::start("head -n 1") else {
            return;
        };
        let Recipient { tmux, pane, .. } = &recipient;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                deliver(tmux, pane, &Input::line("scrolled"), Duration::from_secs(2)).unwrap();
            });
            std::thread::sleep(Duration::from_millis(500));
            assert!(
                Command::new("tmux")
                    .args(tmux.argv(&["copy-mode".into(), "-t".into(), pane.clone().into()]))
                    .status()
                    .unwrap()
                    .success()
            );
        });
        assert_eq!(recipient.received("scrolled\n"), "scrolled\n");
    }

    /// The message of issue #108. macOS hands a program at most 1022 bytes of terminal input per
    /// read; without the paste markers Claude Code took each piece for an input of its own and
    /// lost the first, `<from-agent>` tag and all.
    #[test]
    fn deliver_marks_a_long_line_as_one_paste() {
        let Some(recipient) = Recipient::start("printf '\\033[?2004h'; stty raw; cat") else {
            return;
        };
        let sender = EnvelopeSender::Agent {
            name: "revise-organization-plan",
        };
        let envelope = build_envelope(&sender, &"x".repeat(1088));
        deliver(
            &recipient.tmux,
            &recipient.pane,
            &Input::line(&envelope),
            Duration::from_millis(10),
        )
        .unwrap();
        let expected = format!("\x1b[200~{envelope}\x1b[201~\r");
        assert_eq!(recipient.received(&expected), expected);
    }
}
