//! ANSI/SGR state tracking, display-width fitting, hyperlink extraction, draft unwrapping, and
//! timestamp helpers shared by scrollback, viewer, editor, and metadata threads.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;
use unicode_width::UnicodeWidthChar;

pub const CLOSE_HYPERLINK: &str = "\x1b]8;;\x1b\\";
const TRAILING_PUNCTUATION: &str = ".,;:!?)]}";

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

fn ansi_or_char_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;:?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|(?s:.)")
            .expect("ansi_or_char regex")
    })
}

fn url_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#"https?://[^\s<>"'`]+"#).expect("url regex"))
}

fn url_char_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#"[^\s<>"'`]+"#).expect("url_char regex"))
}

/// Active SGR attributes across terminal lines, keyed by attribute slot.
#[derive(Clone, Debug, Default)]
pub struct SgrState {
    attributes: BTreeMap<u32, String>,
}

impl SgrState {
    pub fn clear(&mut self) {
        self.attributes.clear();
    }

    pub fn prefix(&self) -> String {
        if self.attributes.is_empty() {
            "\x1b[0m".to_owned()
        } else {
            let joined: Vec<&str> = self.attributes.values().map(String::as_str).collect();
            format!("\x1b[0;{}m", joined.join(";"))
        }
    }

    pub fn apply_line(&mut self, line: &str) {
        for captures in sgr_regex().captures_iter(line) {
            if let Some(parameters) = captures.get(1) {
                self.apply_parameters(parameters.as_str());
            }
        }
    }

    pub fn apply_parameters(&mut self, parameters: &str) {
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
                39 | 49 | 59 => {
                    self.attributes.remove(&(code - 1));
                }
                22 => {
                    self.attributes.remove(&1);
                    self.attributes.remove(&2);
                }
                23 | 24 | 25 | 27 | 28 | 29 => {
                    self.attributes.remove(&(code - 20));
                }
                other => {
                    self.attributes.insert(other, other.to_string());
                }
            }
            index += 1;
        }
    }
}

/// Visible text of a terminal line: ANSI stripped, NBSP normalized to space, trailing spaces trimmed.
pub fn plain(line: &str) -> String {
    ansi_regex()
        .replace_all(line, "")
        .replace('\u{00a0}', " ")
        .trim_end()
        .to_owned()
}

/// Strips ANSI escapes without trimming trailing spaces (for scrollback reprint comparison).
pub fn strip_ansi(line: &str) -> String {
    ansi_regex().replace_all(line, "").into_owned()
}

pub fn char_width(character: char) -> usize {
    character.width().unwrap_or(0)
}

pub fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Cuts `line` to `width` visible columns while keeping its escape sequences intact.
pub fn fit(line: &str, width: usize) -> String {
    let mut columns = 0;
    for matched in ansi_or_char_regex().find_iter(line) {
        let piece = matched.as_str();
        if !piece.starts_with('\x1b')
            && let Some(character) = piece.chars().next()
        {
            columns += char_width(character);
            if columns > width {
                return line[..matched.start()].to_owned();
            }
        }
    }
    line.to_owned()
}

type RowCells = (Vec<Option<char>>, Vec<Option<String>>);

fn cells(line: &str) -> RowCells {
    let mut characters = Vec::new();
    let mut targets = Vec::new();
    let mut current_target: Option<String> = None;

    for matched in ansi_or_char_regex().find_iter(line) {
        let piece = matched.as_str();
        if let Some(after_osc) = piece.strip_prefix("\x1b]8;") {
            if let Some(offset) = after_osc.find(';') {
                let raw = &after_osc[offset + 1..];
                let cleaned = raw
                    .trim_end_matches('\x07')
                    .strip_suffix("\x1b\\")
                    .unwrap_or(raw);
                current_target = if cleaned.is_empty() {
                    None
                } else {
                    Some(cleaned.to_owned())
                };
            }
        } else if !piece.starts_with('\x1b')
            && let Some(character) = piece.chars().next()
        {
            let columns = char_width(character);
            if columns == 0 {
                continue;
            }
            characters.push(Some(character));
            targets.push(current_target.clone());
            for _ in 1..columns {
                characters.push(None);
                targets.push(current_target.clone());
            }
        }
    }

    (characters, targets)
}

fn continues(previous: &str, following: &str, width: usize) -> bool {
    let stripped = previous.trim_end();
    if stripped.chars().count() + 3 < width {
        return false;
    }
    let Some(last) = stripped.chars().last() else {
        return false;
    };
    let last_str = last.to_string();
    url_char_regex().is_match(&last_str)
        && url_char_regex()
            .find(following.trim_start())
            .is_some_and(|matched| matched.start() == 0)
}

/// Returns the URL under `(row, column)` — OSC 8 hyperlink target if present, else a plain URL
/// reconstructed across wrapped rows.
pub fn link_at(rows: &[String], row: usize, column: usize, width: usize) -> Option<String> {
    if row >= rows.len() {
        return None;
    }
    let grid: Vec<RowCells> = rows.iter().map(|line| cells(line)).collect();
    if let Some(Some(target)) = grid[row].1.get(column) {
        return Some(target.clone());
    }
    let texts: Vec<String> = grid
        .iter()
        .map(|(characters, _)| {
            characters
                .iter()
                .map(|character| character.unwrap_or('\0'))
                .collect()
        })
        .collect();

    let mut start = row;
    while start > 0 && continues(&texts[start - 1], &texts[start], width) {
        start -= 1;
    }
    let mut end = row;
    while end + 1 < texts.len() && continues(&texts[end], &texts[end + 1], width) {
        end += 1;
    }

    let mut joined = String::new();
    let mut positions: Vec<(usize, usize)> = Vec::new();
    for (current, text) in texts.iter().enumerate().take(end + 1).skip(start) {
        let trimmed_right = text.trim_end();
        let (piece, offset) = if current > start {
            let trimmed_left = trimmed_right.trim_start();
            let offset = trimmed_right.chars().count() - trimmed_left.chars().count();
            (trimmed_left, offset)
        } else {
            (trimmed_right, 0)
        };
        for (index, character) in piece.chars().enumerate() {
            let start_byte = joined.len();
            joined.push(character);
            let byte_len = joined.len() - start_byte;
            for _ in 0..byte_len {
                positions.push((current, offset + index));
            }
        }
    }

    for matched in url_regex().find_iter(&joined) {
        if positions[matched.start()..matched.end()]
            .iter()
            .any(|&(matched_row, matched_column)| matched_row == row && matched_column == column)
        {
            let cleaned = matched
                .as_str()
                .replace('\0', "")
                .trim_end_matches(|character| TRAILING_PUNCTUATION.contains(character))
                .to_owned();
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

/// Reconstructs unsent input text from the engine's on-screen wrapped input rows.
pub fn unwrap_input(rows: &[String], prompt: &str, width: usize) -> String {
    let lead_chars = prompt.chars().count() + 1;
    let pieces: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let skip = if index == 0 { lead_chars } else { 2 };
            row.chars().skip(skip).collect()
        })
        .collect();
    let Some(first) = pieces.first() else {
        return String::new();
    };
    let mut text = first.clone();
    for index in 1..pieces.len() {
        let previous_width = display_width(&rows[index - 1]);
        let piece = &pieces[index];
        let first_word = piece.split(' ').next().unwrap_or("");
        if piece.is_empty() || previous_width + 1 + display_width(first_word) + 2 <= width {
            text.push('\n');
            text.push_str(piece);
        } else if !pieces[index - 1].contains(' ') && previous_width + 2 >= width {
            text.push_str(piece);
        } else {
            text.push(' ');
            text.push_str(piece);
        }
    }
    text
}

/// Parses an ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)`) into Unix seconds.
pub fn parse_iso8601_epoch(timestamp: &str) -> Option<f64> {
    let trimmed = timestamp.trim();
    if trimmed.len() < 19 {
        return None;
    }
    let year: i64 = trimmed.get(0..4)?.parse().ok()?;
    let month: u32 = trimmed.get(5..7)?.parse().ok()?;
    let day: u32 = trimmed.get(8..10)?.parse().ok()?;
    let hour: i64 = trimmed.get(11..13)?.parse().ok()?;
    let minute: i64 = trimmed.get(14..16)?.parse().ok()?;
    let second: i64 = trimmed.get(17..19)?.parse().ok()?;
    let mut rest = trimmed.get(19..)?;

    let mut fraction = 0.0_f64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits_len > 0 {
            let digits = &after_dot[..digits_len];
            fraction = format!("0.{digits}").parse::<f64>().ok()?;
            rest = &after_dot[digits_len..];
        }
    }

    let offset_seconds: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let sign = match rest.as_bytes().first()? {
            b'+' => 1_i64,
            b'-' => -1_i64,
            _ => return None,
        };
        let tz = &rest[1..];
        let (tz_hour, tz_min) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse::<i64>().ok()?, tz[2..4].parse::<i64>().ok()?)
        } else {
            return None;
        };
        sign * (tz_hour * 3600 + tz_min * 60)
    };

    let days = days_from_civil(year, month, day)?;
    let whole_seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset_seconds;
    Some(whole_seconds as f64 + fraction)
}

/// Howard Hinnant's civil-from-epoch day count (1970-01-01 -> 0).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let adjusted_year = year - i64::from(month <= 2);
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = (adjusted_year - era * 400) as u64;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 } as u64;
    let day_of_year = (153 * shifted_month + 2) / 5 + u64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era as i64 - 719_468)
}

const MONTH_ABBREVIATIONS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn local_tm(epoch: f64) -> Option<libc::tm> {
    let seconds = epoch.floor() as libc::time_t;
    let mut output: libc::tm = unsafe { std::mem::zeroed() };
    let pointer = unsafe { libc::localtime_r(&seconds, &mut output) };
    if pointer.is_null() {
        None
    } else {
        Some(output)
    }
}

/// Formats `epoch` as `HH:MM` if on the same local date as `now_epoch`, else `D Mon HH:MM`.
pub fn format_sent_time(epoch: f64, now_epoch: f64) -> String {
    let (Some(sent), Some(now)) = (local_tm(epoch), local_tm(now_epoch)) else {
        return String::new();
    };
    let same_day =
        sent.tm_year == now.tm_year && sent.tm_mon == now.tm_mon && sent.tm_mday == now.tm_mday;
    if same_day {
        format!("{:02}:{:02}", sent.tm_hour, sent.tm_min)
    } else {
        let month = MONTH_ABBREVIATIONS
            .get(sent.tm_mon as usize)
            .copied()
            .unwrap_or("???");
        format!(
            "{} {} {:02}:{:02}",
            sent.tm_mday, month, sent.tm_hour, sent.tm_min
        )
    }
}

/// Formats `epoch` as local `HH:MM`.
pub fn format_hm(epoch: f64) -> String {
    let Some(local) = local_tm(epoch) else {
        return String::new();
    };
    format!("{:02}:{:02}", local.tm_hour, local.tm_min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sgr_state_carries_foreground_and_background_and_resets() {
        let mut state = SgrState::default();
        state.apply_line("\x1b[48;5;236;1mhello");
        assert_eq!(state.prefix(), "\x1b[0;1;48;5;236m");
        state.apply_line("world\x1b[0m");
        assert_eq!(state.prefix(), "\x1b[0m");
    }

    #[test]
    fn fit_truncates_visible_columns_keeping_ansi() {
        let line = "\x1b[31mhello world\x1b[0m";
        assert_eq!(fit(line, 5), "\x1b[31mhello");
    }

    #[test]
    fn link_at_prefers_osc8_and_reconstructs_wrapped_plain_urls() {
        let rows = vec![
            "\x1b]8;;https://example.com/a\x1b\\click\x1b]8;;\x1b\\".to_owned(),
            "see https://example.com/very-".to_owned(),
            "long-path.".to_owned(),
        ];
        assert_eq!(
            link_at(&rows, 0, 2, 30).as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(
            link_at(&rows, 2, 3, 30).as_deref(),
            Some("https://example.com/very-long-path")
        );
    }

    #[test]
    fn iso8601_epoch_parses_utc_and_offsets() {
        assert_eq!(parse_iso8601_epoch("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_iso8601_epoch("1970-01-01T01:00:00+01:00"), Some(0.0));
        assert_eq!(
            parse_iso8601_epoch("2026-12-20T00:00:00.500Z"),
            Some(1_797_724_800.5)
        );
    }
}
