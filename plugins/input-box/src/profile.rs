//! Engine-specific input box & footer patterns for Claude Code, Codex CLI, and Antigravity.

use regex::Regex;

pub struct EngineProfile {
    pub input_prompt: &'static str,
    pub interrupt_key: &'static str,
    pub clear_input_key: Option<&'static str>,
    pub hidden_markers: Regex,
    pub status_pattern: Regex,
    /// Non-message lines starting with `input_prompt` that lack a user-message background fill
    /// (empty input placeholders and numbered selection menus).
    non_message_prompt: Regex,
    background_sgr: Regex,
}

impl EngineProfile {
    pub fn for_engine(engine: &str) -> Self {
        let non_message_prompt =
            Regex::new(r"^(?:Ask Codex to do anything|[0-9]+\.\s)").expect("non_message regex");
        let background_sgr = Regex::new(r"\x1b\[[0-9;:]*48[;:]").expect("background sgr regex");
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
                non_message_prompt,
                background_sgr,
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
                non_message_prompt,
                background_sgr,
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
                non_message_prompt,
                background_sgr,
            },
        }
    }

    /// True when `raw_line` (with `plain_text` already stripped of ANSI) is a real operator
    /// message rather than a dimmed placeholder or interactive numbered menu item.
    pub fn is_user_message(&self, raw_line: &str, plain_text: &str) -> bool {
        let prefix = format!("{} ", self.input_prompt);
        let Some(rest) = plain_text.strip_prefix(&prefix) else {
            return false;
        };
        let trimmed = rest.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.non_message_prompt.is_match(trimmed) && !self.background_sgr.is_match(raw_line) {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_ignores_placeholder_and_trust_menu_but_keeps_user_messages() {
        let profile = EngineProfile::for_engine("codex");
        assert!(!profile.is_user_message(
            "\x1b[1m\x1b[39m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m",
            "› Ask Codex to do anything"
        ));
        assert!(!profile.is_user_message(
            "\x1b[1;7m› 1. Trust and continue",
            "› 1. Trust and continue"
        ));
        assert!(profile.is_user_message(
            "\x1b[1;2m› \x1b[0m\x1b[48;2;68;68;68mThe calculations seem to be slightly off",
            "› The calculations seem to be slightly off"
        ));
        assert!(profile.is_user_message(
            "\x1b[1;2m› \x1b[0m\x1b[48;2;68;68;68m1. First item in my real message",
            "› 1. First item in my real message"
        ));
    }
}
