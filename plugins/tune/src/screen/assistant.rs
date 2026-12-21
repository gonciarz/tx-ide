//! Talking to `tx-assistant` from the tune screen: sending a question through `tx assistant ask`
//! with the screen's context, and reading its reply from its live transcript via `tx-chat`.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};

use tx_chat::transcript::rows::{Kind, Row, parse_line};
use tx_core::{AgentId, ListFilter, LlmEngineState, TxCore};

use crate::toggles::Listing;

const ASSISTANT_DEFINITION: &str = "tx-assistant";
const ASSISTANT_TAG: &str = "tx-system";

/// One in-flight or completed question to `tx-assistant`.
pub struct Watch {
    asked_at: f64,
    delivered_at: Option<f64>,
    delivery: Option<Receiver<Result<(), String>>>,
    assistant_id: Option<AgentId>,
    pub question: String,
    pub reply: Option<String>,
    pub activity: Option<String>,
    pub error: Option<String>,
    pub busy: bool,
}

impl Watch {
    /// Sends `question` (naming the screen's target) via `tx assistant ask` on a background thread.
    pub fn ask(core: &TxCore, listing: &Listing, question: &str) -> Self {
        let asked_at = tx_core::events::now();
        let prompt = build_prompt(listing, question);
        let binary = tx_core::sdk::tx_bin();
        let arguments = core.config().cli_arguments();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let outcome = Command::new(binary)
                .args(arguments)
                .args(["assistant", "ask", &prompt])
                .stdin(Stdio::null())
                .output()
                .map_err(|error| format!("tx assistant ask: {error}"))
                .and_then(|output| {
                    if output.status.success() {
                        Ok(())
                    } else {
                        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                        Err(if detail.is_empty() {
                            format!("tx assistant ask exited {}", output.status)
                        } else {
                            detail
                        })
                    }
                });
            let _ = sender.send(outcome);
        });
        Self {
            asked_at,
            delivered_at: None,
            delivery: Some(receiver),
            assistant_id: find_assistant(core),
            question: question.to_owned(),
            reply: None,
            activity: Some("sending to tx-assistant…".to_owned()),
            error: None,
            busy: true,
        }
    }

    /// Checks delivery status, `tx-assistant`'s state, and any new transcript prose since `asked_at`.
    pub fn poll(&mut self, core: &TxCore) {
        if let Some(receiver) = &self.delivery {
            match receiver.try_recv() {
                Ok(Ok(())) => {
                    self.delivery = None;
                    self.delivered_at = Some(tx_core::events::now());
                    self.activity = Some("working…".to_owned());
                }
                Ok(Err(message)) => {
                    self.delivery = None;
                    self.error = Some(message);
                    self.activity = None;
                    self.busy = false;
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.delivery = None;
                    self.busy = false;
                    return;
                }
            }
        }
        if self.assistant_id.is_none() {
            self.assistant_id = find_assistant(core);
        }
        let Some(assistant_id) = &self.assistant_id else {
            return;
        };
        if let Ok(Some(conversation)) = core.conversation(assistant_id) {
            let (reply, activity) = read_reply(&conversation.transcript_path, self.asked_at);
            if reply.is_some() {
                self.reply = reply;
            }
            if activity.is_some() {
                self.activity = activity;
            }
        }
        if let Ok(agent) = core.get_agent(assistant_id) {
            match agent.state {
                LlmEngineState::Idle | LlmEngineState::Ended => {
                    let settled = self
                        .delivered_at
                        .is_some_and(|at| tx_core::events::now() - at > 5.0);
                    if self.reply.is_some() || settled {
                        self.busy = false;
                        self.activity = None;
                    }
                }
                LlmEngineState::Starting | LlmEngineState::Working | LlmEngineState::Waiting => {
                    self.busy = true;
                }
            }
        }
    }
}

/// Short one-line prompt keeping the target and question up front (safe under issue #108's ~1 KB
/// tmux send-keys limit); the assistant reads current toggles itself with `tx tune ls --json`.
pub fn build_prompt(listing: &Listing, question: &str) -> String {
    if listing.scope == "definition" {
        format!(
            "From the tune screen of shared definition {}: {question} (use tx tune \
             ls/probe/set --definition {} and leave any changes pending)",
            listing.definition, listing.definition
        )
    } else {
        format!(
            "From the tune screen of agent {} (definition {}): {question} (use tx tune \
             ls/probe/diagnose/set and leave any changes pending; do not run tx tune apply)",
            listing.target, listing.definition
        )
    }
}

fn find_assistant(core: &TxCore) -> Option<AgentId> {
    let filter = ListFilter::new().tag(ASSISTANT_TAG).running();
    let ids = core.list_agents(&filter).ok()?;
    for id in ids {
        if let Ok(agent) = core.get_agent(&id)
            && agent.state != LlmEngineState::Ended
            && agent
                .definition
                .as_ref()
                .is_some_and(|choice| choice.agent == ASSISTANT_DEFINITION)
        {
            return Some(id);
        }
    }
    None
}

/// shortcut: reads Claude/Codex JSONL via `tx-chat`; upgrade if tx-assistant ever runs another format.
fn read_reply(path: &Path, since: f64) -> (Option<String>, Option<String>) {
    let Ok(file) = File::open(path) else {
        return (None, None);
    };
    let mut rows: Vec<Row> = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        parse_line(&line, &mut rows);
    }
    let mut reply_blocks = Vec::new();
    let mut last_tool = None;
    for row in rows {
        if row.at < since {
            continue;
        }
        match row.kind {
            Kind::Agent => reply_blocks.push(row.text),
            Kind::Tool => last_tool = Some(row.text),
            _ => {}
        }
    }
    let reply = (!reply_blocks.is_empty()).then(|| reply_blocks.join("\n\n"));
    (reply, last_tool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toggles::{CATALOGUE, Pending, Source, ToggleState};

    #[test]
    fn prompt_puts_target_and_question_up_front_and_stays_short() {
        let listing = Listing {
            target: "issue-170".to_owned(),
            scope: "agent",
            definition: "developer".to_owned(),
            engine: "claude".to_owned(),
            model: Some("opus".to_owned()),
            effort: Some("high".to_owned()),
            tools: vec!["Bash".to_owned(), "Read".to_owned()],
            fixed: None,
            toggles: vec![ToggleState {
                name: CATALOGUE[0].name,
                on: true,
                source: Source::Default,
                pending: Some(Pending {
                    on: false,
                    by: "tx-assistant".to_owned(),
                }),
                cost_characters: None,
                gives: CATALOGUE[0].gives,
                when_off: CATALOGUE[0].when_off,
            }],
        };
        let prompt = build_prompt(&listing, "make this leaner");
        assert!(prompt.starts_with(
            "From the tune screen of agent issue-170 (definition developer): make this leaner"
        ));
        assert!(prompt.contains("do not run tx tune apply"));
        assert!(prompt.len() < 300, "{prompt}");
    }

    #[test]
    fn transcript_reader_keeps_only_prose_after_question_timestamp() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("assistant.jsonl");
        let content = concat!(
            "{\"type\":\"assistant\",\"timestamp\":\"2026-12-01T10:00:00Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"old reply\"}]}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-12-01T10:05:01Z\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{\"command\":\"tx tune ls a\"}}]}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-12-01T10:05:05Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Set subagents off as pending.\"}]}}\n"
        );
        std::fs::write(&path, content).unwrap();
        let since = tx_chat::transcript::clock::parse_iso("2026-12-01T10:05:00Z").unwrap();
        let (reply, activity) = read_reply(&path, since);
        assert_eq!(reply.as_deref(), Some("Set subagents off as pending."));
        assert!(activity.as_deref().unwrap().contains("tx tune ls a"));
    }
}
