//! Capture-pane ANSI processing and bottom input-box stripping for `tx timeline peek`.
//!
//! Preserves SGR colors across lines, trims the bottom Claude / Codex / Antigravity input box
//! and footer chrome while keeping active approval/selection menus intact, and clips each row
//! cleanly to the follower pane's column width without breaking ANSI escape sequences.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;
use unicode_width::UnicodeWidthChar;

/// Maximum distance from the last non-empty captured row to look for an active bottom input box.
const MAX_TAIL_SCAN_LINES: usize = 20;
const MIN_RULE_WIDTH: usize = 10;

fn sgr_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"\x1b\[([0-9;:]*)m").expect("sgr regex"))
}

fn ansi_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;:?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
            .expect("ansi regex")
    })
}

fn interactive_prompt_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\bto select\b|\bto confirm\b|\besc to cancel\b|\bdo you want to proceed\b|\ballow once\b|^\s*[❯›>]?\s*[1-9]\.\s+\S)",
        )
        .expect("interactive prompt regex")
    })
}

/// Active SGR attributes carried from line to line so scrolled/sliced rows render true colors.
#[derive(Clone, Debug, Default)]
struct SgrState {
    attributes: BTreeMap<u32, String>,
}

impl SgrState {
    fn prefix(&self) -> String {
        if self.attributes.is_empty() {
            "\x1b[0m".to_owned()
        } else {
            let joined: Vec<&str> = self.attributes.values().map(String::as_str).collect();
            format!("\x1b[0;{}m", joined.join(";"))
        }
    }

    fn apply_line(&mut self, line: &str) {
        for captures in sgr_regex().captures_iter(line) {
            if let Some(parameters) = captures.get(1) {
                self.apply_parameters(parameters.as_str());
            }
        }
    }

    fn apply_parameters(&mut self, parameters: &str) {
        let normalized = parameters.replace(':', ";");
        let codes: Vec<&str> = if normalized.is_empty() {
            vec!["0"]
        } else {
            normalized.split(';').collect()
        };
        let mut index = 0;
        while index < codes.len() {
            let code = codes[index].parse::<u32>().unwrap_or(0);
            match code {
                0 => self.attributes.clear(),
                38 | 48 | 58 => {
                    let width = if codes.get(index + 1).copied() == Some("5") {
                        3
                    } else {
                        5
                    };
                    if index + width <= codes.len() {
                        self.attributes
                            .insert(code, codes[index..index + width].join(";"));
                        index += width - 1;
                    }
                }
                30..=37 | 90..=97 => {
                    self.attributes.insert(38, code.to_string());
                }
                40..=47 | 100..=107 => {
                    self.attributes.insert(48, code.to_string());
                }
                39 => {
                    self.attributes.remove(&38);
                }
                49 => {
                    self.attributes.remove(&48);
                }
                59 => {
                    self.attributes.remove(&58);
                }
                22 => {
                    self.attributes.remove(&1);
                    self.attributes.remove(&2);
                }
                23 => {
                    self.attributes.remove(&3);
                }
                24 => {
                    self.attributes.remove(&4);
                }
                25 => {
                    self.attributes.remove(&5);
                }
                27 => {
                    self.attributes.remove(&7);
                }
                28 => {
                    self.attributes.remove(&8);
                }
                29 => {
                    self.attributes.remove(&9);
                }
                1..=9 => {
                    self.attributes.insert(code, code.to_string());
                }
                _ => {}
            }
            index += 1;
        }
    }
}

pub fn plain(line: &str) -> String {
    ansi_regex().replace_all(line, "").into_owned()
}

fn is_box_rule(plain_line: &str) -> bool {
    let trimmed = plain_line.trim();
    let count = trimmed.chars().count();
    count >= MIN_RULE_WIDTH
        && trimmed
            .chars()
            .all(|character| matches!(character, '─' | '━' | '═' | '┄' | '┈' | '⎯' | '-'))
}

fn is_input_prompt(plain_line: &str) -> bool {
    let trimmed_start = plain_line.trim_start_matches(' ');
    let mut chars = trimmed_start.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '❯' | '›' | '>') {
        return false;
    }
    match chars.next() {
        None | Some(' ') | Some('\u{a0}') => true,
        Some(_) => false,
    }
}

fn has_interactive_prompt(lines: &[String]) -> bool {
    lines
        .iter()
        .any(|line| interactive_prompt_regex().is_match(line))
}

/// Turns raw `tmux capture-pane -p -e -N` output into self-contained ANSI lines with the bottom
/// Claude / Codex / Antigravity input box (and trailing blank lines) stripped when no interactive
/// approval/selection prompt is active inside it.
pub fn prepare_lines(captured: &str) -> Vec<String> {
    let mut raw_lines: Vec<&str> = captured.split('\n').collect();
    if raw_lines.last() == Some(&"") {
        raw_lines.pop();
    }

    let mut sgr = SgrState::default();
    let mut styled = Vec::with_capacity(raw_lines.len());
    let mut plains = Vec::with_capacity(raw_lines.len());
    for line in raw_lines {
        let stripped = line.strip_suffix('\r').unwrap_or(line);
        styled.push(format!("{}{stripped}", sgr.prefix()));
        sgr.apply_line(stripped);
        plains.push(plain(stripped));
    }

    // Trim trailing empty screen rows first so tail search is anchored to actual content.
    while plains
        .last()
        .is_some_and(|line| line.trim().is_empty())
    {
        plains.pop();
        styled.pop();
    }

    if plains.len() >= 2 {
        let floor = plains.len().saturating_sub(MAX_TAIL_SCAN_LINES);
        for top in (floor..=plains.len() - 2).rev() {
            if is_box_rule(&plains[top]) && is_input_prompt(&plains[top + 1]) {
                let below = &plains[top + 1..];
                if !has_interactive_prompt(below) {
                    styled.truncate(top);
                    plains.truncate(top);
                    while plains
                        .last()
                        .is_some_and(|line| line.trim().is_empty())
                    {
                        plains.pop();
                        styled.pop();
                    }
                }
                break;
            }
        }
    }

    styled
}

/// Clips an ANSI-styled line to at most `max_columns` display cells, preserving escape sequences
/// so the terminal never wraps unexpectedly.
pub fn clip_ansi(line: &str, max_columns: usize) -> String {
    if max_columns == 0 {
        return String::new();
    }
    let bytes = line.as_bytes();
    let mut output = String::with_capacity(line.len());
    let mut index = 0;
    let mut used = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            let start = index;
            index += 1;
            if index < bytes.len() && bytes[index] == b'[' {
                index += 1;
                while index < bytes.len() && !(0x40..=0x7e).contains(&bytes[index]) {
                    index += 1;
                }
                if index < bytes.len() {
                    index += 1;
                }
            } else if index < bytes.len() && bytes[index] == b']' {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == 0x07 {
                        index += 1;
                        break;
                    }
                    if bytes[index] == 0x1b && index + 1 < bytes.len() && bytes[index + 1] == b'\\'
                    {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
            }
            output.push_str(&line[start..index]);
            continue;
        }
        let character = line[index..].chars().next().expect("valid utf-8 boundary");
        let char_width = character.width().unwrap_or(0);
        if used + char_width > max_columns {
            break;
        }
        output.push(character);
        used += char_width;
        index += character.len_utf8();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_claude_bottom_input_box_with_nbsp() {
        let capture = "\
● Your messages are coming through fine.\n\
\n\
✻ Cooked for 2s · done 9:06 PM\n\
\n\
────────────────────────────────────────────────────────────\n\
❯\u{a0}how's the backtest scout doing?\n\
────────────────────────────────────────────────────────────\n\
  home--tx-assistant\n\
  Opus 5.5 effort:2 28.2K\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle)\n\
\n";
        let lines = prepare_lines(capture);
        let texts: Vec<String> = lines.iter().map(|line| plain(line)).collect();
        assert_eq!(
            texts,
            vec![
                "● Your messages are coming through fine.",
                "",
                "✻ Cooked for 2s · done 9:06 PM",
            ]
        );
    }

    #[test]
    fn strips_only_bottom_antigravity_box_keeping_earlier_turns() {
        let capture = [
            "────────────────────────────────────────────────────────────",
            "> one tow three, test?",
            "",
            "  Loud and clear — model-backtest-scout is online.",
            "",
            "────────────────────────────────────────────────────────────",
            ">",
            "────────────────────────────────────────────────────────────",
            "Gemini Neon · high · 214.4K",
            "",
        ]
        .join("\n");
        let lines = prepare_lines(&capture);
        let texts: Vec<String> = lines.iter().map(|line| plain(line)).collect();
        assert_eq!(
            texts,
            vec![
                "────────────────────────────────────────────────────────────",
                "> one tow three, test?",
                "",
                "  Loud and clear — model-backtest-scout is online.",
            ]
        );
    }

    #[test]
    fn keeps_active_selection_or_permission_prompt_visible() {
        let capture = "\
● Wants to run a shell command\n\
────────────────────────────────────────────────────────────\n\
❯ 1. Yes, allow once\n\
  2. No, cancel\n\
  Enter to confirm · Esc to cancel\n";
        let lines = prepare_lines(capture);
        let texts: Vec<String> = lines.iter().map(|line| plain(line)).collect();
        assert_eq!(texts.len(), 5);
        assert!(texts[2].contains("1. Yes, allow once"));
    }

    #[test]
    fn clips_ansi_without_breaking_escape_sequences() {
        let styled = "\x1b[32mhello world\x1b[0m";
        assert_eq!(clip_ansi(styled, 5), "\x1b[32mhello");
    }
}
