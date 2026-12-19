//! Engine-specific input box & footer patterns for Claude Code, Codex CLI, and Antigravity.

use regex::Regex;

pub struct EngineProfile {
    pub input_prompt: &'static str,
    pub interrupt_key: &'static str,
    pub clear_input_key: Option<&'static str>,
    pub hidden_markers: Regex,
    pub status_pattern: Regex,
}

impl EngineProfile {
    pub fn for_engine(engine: &str) -> Self {
        match engine {
            "codex" => Self {
                input_prompt: "›",
                interrupt_key: "Escape",
                clear_input_key: Some("C-c"),
                hidden_markers: Regex::new(r"[0-9]+ background terminals?|agents? running")
                    .expect("codex hidden_markers regex"),
                status_pattern: Regex::new(
                    r"(?m)(?P<model>[^\s·]+(?: [^\s·]+)*) · (?P<effort>minimal|low|medium|high|xhigh|max) ·[^\n]*?Context (?P<context>[0-9]+%)",
                )
                .expect("codex status_pattern regex"),
            },
            "antigravity" | "agy" => Self {
                input_prompt: ">",
                interrupt_key: "Escape",
                clear_input_key: None,
                hidden_markers: Regex::new(r"[0-9]+ background (tasks?|shells?)|subagents?")
                    .expect("antigravity hidden_markers regex"),
                status_pattern: Regex::new(
                    r"(?m)(?:Gemini )?(?P<model>[^\s·()]+(?: [^\s·()]+)*) · (?P<effort>minimal|low|medium|high|xhigh|max)(?:\)| *$)",
                )
                .expect("antigravity status_pattern regex"),
            },
            _ => Self {
                input_prompt: "❯",
                interrupt_key: "Escape",
                clear_input_key: Some("C-c"),
                hidden_markers: Regex::new(
                    r"(?m)^ *(❯ )?[●◯] |[0-9]+ (shell|shells|background tasks?)|to manage|to select",
                )
                .expect("claude hidden_markers regex"),
                status_pattern: Regex::new(
                    r"(?m)^ *(?P<model>[^\n]*?) effort:(?P<effort>\d)(?: (?P<context>[0-9.]+[KM]))?",
                )
                .expect("claude status_pattern regex"),
            },
        }
    }
}
