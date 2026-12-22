//! Types what is heard into a pane, and changes it as it is heard better.
//!
//! The pane is its user's too, who may type, move the cursor or send the prompt meanwhile. So
//! before anything is changed the screen is read: only when the cursor stands right behind
//! what was typed here is any of it taken back, or more typed. Otherwise the pane is left
//! alone, until it is so again.

use std::thread;
use std::time::{Duration, Instant};

use tx_core::TxCore;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::ide;

/// How long a program may take to show what was typed, before the pane counts as changed.
const SETTLE_LIMIT: Duration = Duration::from_secs(1);
const SETTLE_POLL: Duration = Duration::from_millis(50);
/// How much of a text that no longer fits its prompt has to stand before the cursor.
const TAIL_CHARACTERS: usize = 200;
/// How much is enough where nothing else is on the screen above the cursor.
const SCROLLED_CHARACTERS: usize = 20;

/// What stands before the cursor of a pane.
#[derive(Debug, PartialEq, Eq)]
enum Stand {
    /// What was typed.
    Behind,
    /// It cannot be told: the program hides the cursor.
    Hidden,
    /// Something else, or the pane is being scrolled, or gone.
    Elsewhere,
}

pub struct Typist<'a> {
    core: &'a TxCore,
    pane: &'a str,
    typed: String,
}

impl<'a> Typist<'a> {
    pub fn new(core: &'a TxCore, pane: &'a str) -> Self {
        Self {
            core,
            pane,
            typed: String::new(),
        }
    }

    /// Has the pane show `text`, if it can be now.
    pub fn follow(&mut self, text: &str) {
        if self.stand() == Stand::Behind {
            // One that cannot be typed into any more is found out by `finish`.
            let _ = self.retype(text);
        }
    }

    /// Has the pane show `text`, the last there is. False if the pane was changed, or is gone:
    /// it is left as it is.
    pub fn finish(&mut self, text: &str) -> bool {
        let since = Instant::now();
        while self.typed != text {
            let stand = self.stand();
            if stand == Stand::Behind || stand == Stand::Hidden && self.typed.is_empty() {
                return self.retype(text).is_ok();
            }
            if since.elapsed() > SETTLE_LIMIT {
                return false;
            }
            thread::sleep(SETTLE_POLL);
        }
        true
    }

    fn stand(&self) -> Stand {
        let format = "#{pane_in_mode} #{cursor_flag} #{cursor_x} #{cursor_y} #{pane_width}";
        let ask = ["display-message", "-p", "-t", self.pane, format, ";"];
        let read = ["capture-pane", "-p", "-t", self.pane];
        let Ok(answer) = ide::run(self.core, &[&ask[..], &read[..]].concat()) else {
            return Stand::Elsewhere;
        };
        let (cursor, screen) = answer.split_once('\n').unwrap_or((&answer, ""));
        let cursor: Vec<usize> = cursor.split(' ').flat_map(str::parse).collect();
        let [scrolled, shown, column, row, width] = cursor[..] else {
            return Stand::Elsewhere;
        };
        if scrolled != 0 {
            return Stand::Elsewhere;
        }
        // The program says whether it would be text. It is asked before the first is typed.
        if self.typed.is_empty() && !ide::takes_text(self.core, self.pane) {
            return Stand::Elsewhere;
        }
        if shown == 0 {
            return Stand::Hidden;
        }
        let cursor = Cursor { column, row, width };
        match stands_behind(screen, cursor, &self.typed) {
            true => Stand::Behind,
            false => Stand::Elsewhere,
        }
    }

    /// Makes of what was typed `text`: from where they part, one is taken back and the other
    /// typed.
    fn retype(&mut self, text: &str) -> Result<(), String> {
        let same = self
            .typed
            .chars()
            .zip(text.chars())
            .take_while(|(before, now)| before == now)
            .count();
        let stale = self.typed.chars().count() - same;
        if stale > 0 {
            let count = stale.to_string();
            let back = ["send-keys", "-t", self.pane, "-N", &count, "BSpace"];
            ide::run(self.core, &back)?;
        }
        let new: String = text.chars().skip(same).collect();
        if !new.is_empty() {
            ide::tmux(self.core)
                .send_keys_literal(self.pane, &new)
                .map_err(|error| error.to_string())?;
        }
        text.clone_into(&mut self.typed);
        Ok(())
    }
}

/// Where the cursor of a pane stands, in cells, and how wide the pane is.
#[derive(Clone, Copy)]
struct Cursor {
    column: usize,
    row: usize,
    width: usize,
}

/// `text` without what a prompt adds where it breaks a line: blanks, and the lines of its box.
fn bare(text: &str) -> Vec<char> {
    text.chars()
        .filter(|letter| !letter.is_whitespace() && !('\u{2500}'..='\u{257f}').contains(letter))
        .collect()
}

/// The first `column` cells of `line`, whose blanks at the end tmux leaves out.
fn cells(line: &str, column: usize) -> String {
    let mut taken = String::new();
    let mut width = 0;
    for letter in line.chars() {
        width += letter.width().unwrap_or(0);
        if width > column {
            break;
        }
        taken.push(letter);
    }
    let missing = column.saturating_sub(taken.width());
    taken + &" ".repeat(missing)
}

/// How many blanks `text` ends with.
fn blanks(text: &str) -> usize {
    text.chars()
        .rev()
        .take_while(|letter| letter.is_whitespace())
        .count()
}

/// Whether `typed` stands right before the cursor on `screen`, with nothing between: blanks
/// that someone added are something. On a row with nothing before the cursor that is a line
/// break of theirs, unless the row above is full.
fn stands_behind(screen: &str, cursor: Cursor, typed: &str) -> bool {
    if typed.is_empty() {
        return true;
    }
    // A letter made of several characters is one press of the key that takes back.
    if typed.chars().any(|letter| letter.width() == Some(0)) {
        return false;
    }
    let rows: Vec<&str> = screen.lines().collect();
    let line = cells(rows.get(cursor.row).unwrap_or(&""), cursor.column);
    let above = rows[..cursor.row.min(rows.len())].concat();
    let adjoins = match bare(&line).is_empty() {
        true => {
            cursor.row > 0 && rows.get(cursor.row - 1).map(|row| row.width()) == Some(cursor.width)
        }
        false => blanks(&line) == blanks(typed),
    };
    let before = bare(&(above + &line));
    let typed = bare(typed);
    let tail = &typed[typed.len().saturating_sub(TAIL_CHARACTERS)..];
    // In a low pane the prompt has moved up, and all there is above the cursor is its end.
    let scrolled = before.len() >= SCROLLED_CHARACTERS && typed.ends_with(&before);
    adjoins && (before.ends_with(tail) || scrolled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn behind(screen: &str, column: usize, row: usize, typed: &str) -> bool {
        let width = 20;
        stands_behind(screen, Cursor { column, row, width }, typed)
    }

    #[test]
    fn what_was_typed_stands_behind_the_cursor_until_someone_else_touches_it() {
        let screen = "│ ❯ mine Spawn a   │\n│   developer      │\n  status";
        assert!(behind(screen, 13, 1, "Spawn a developer"));
        assert!(!behind(screen, 12, 1, "Spawn a developer"), "moved");
        assert!(!behind(screen, 14, 1, "Spawn a developer"), "a blank added");
        assert!(behind(screen, 14, 1, "Spawn a developer "), "a blank typed");
        assert!(!behind(screen, 13, 1, "Spawn the developer"), "edited");
        assert!(!behind("❯ ", 2, 0, "Spawn a developer"), "sent");
        assert!(behind("❯ mine", 6, 0, ""), "nothing typed yet");
    }

    #[test]
    fn an_empty_row_is_a_line_break_of_its_users_unless_the_one_above_is_full() {
        assert!(!behind("❯ Spawn", 0, 1, "Spawn"));
        assert!(!behind("❯ Spawn\n ", 2, 1, "Spawn"));
        assert!(behind("❯ Spawn a developers", 0, 1, "Spawn a developers"));
    }

    #[test]
    fn a_text_longer_than_its_prompt_is_known_by_its_end() {
        let typed = "word ".repeat(100);
        let shown = "word ".repeat(60);
        assert!(behind(&shown, 300, 0, &typed));
        assert!(!behind(&shown, 299, 0, &typed));
        assert!(!behind(&shown, 300, 0, &format!("{typed}end ")));

        let low = "a nested session and\n  on a busy machine";
        let typed = "They wait for a nested session and on a busy machine";
        assert!(behind(low, 19, 1, typed));
        assert!(!behind(low, 19, 1, &typed.replace("nested", "new")));
        assert!(!behind("machine", 7, 0, typed), "too little to tell");
    }

    #[test]
    fn wide_letters_are_counted_and_ones_made_of_two_are_not_taken_back() {
        assert!(behind("❯ 日本語", 8, 0, "日本語"));
        assert!(!behind("❯ 日本語", 9, 0, "日本語"));
        assert!(!behind("ko\u{301}t", 3, 0, "ko\u{301}t"));
    }
}
