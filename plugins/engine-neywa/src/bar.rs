//! What `talk` shows while the microphone is open: a bar in place of the status line, on the
//! terminal the key was pressed in.
//!
//! It says what is going on (the microphone opens, records, is transcribed), for how long, how
//! loud it is heard, where the text goes and which keys end it. A tmux message could not: tmux
//! holds back a terminal's panes for as long as it shows one, and with them the text that is
//! typed while it is said.
//!
//! The bar is the session's own `status-format[0]`, over the server's. A session without a
//! status line (an agent's, attached to directly) gets one for as long as the bar is up. What
//! the session had of its own is kept on it ([`BEFORE_OPTION`], [`FORMAT_OPTION`]), so that a
//! bar whose `talk` was killed can be taken down by the next.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use tx_core::TxCore;

use crate::ide::{self, Shown};
use crate::speech::Listener;

/// On a session with a bar: its own `status` option before it, or [`INHERITED`].
const BEFORE_OPTION: &str = "@tx-voice-before";
const INHERITED: &str = "inherited";
/// And its own `status-format[0]`, if it had one: a popup's footer is.
const FORMAT_OPTION: &str = "@tx-voice-format";
/// What every bar starts with. It shows nothing, and tells a bar from what someone else has
/// put in its place since.
const MARK: &str = "#{?@tx-voice-before,,}";
const DRAW_PAUSE: Duration = Duration::from_millis(200);
/// How many of the last loudnesses the meter shows, a column each.
const METER_COLUMNS: usize = 12;
const METER: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// The loudness of the meter's lowest and highest column, in decibels below the loudest sample
/// there is: a quiet room, and speech.
const METER_RANGE: (f64, f64) = (-50.0, -8.0);
/// A microphone that hears no more than this for so long is muted or withheld: a quiet room
/// is louder.
const SILENT: u16 = 33;
const SILENT_FOR: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Opening,
    Recording(Instant),
    Transcribing,
}

/// The loudest of `samples`, 16-bit ones.
pub fn loudness(samples: &[u8]) -> u16 {
    samples
        .as_chunks()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
        .max()
        .unwrap_or(0)
}

fn column(loudness: u16) -> char {
    let decibels = 20.0 * (f64::from(loudness.max(1)) / 32_768.0).log10();
    let (lowest, highest) = METER_RANGE;
    let share = ((decibels - lowest) / (highest - lowest)).clamp(0.0, 1.0);
    METER[(share * (METER.len() - 1) as f64).round() as usize]
}

/// The bar of one recording. It is taken down when this is dropped.
pub struct Bar<'a> {
    core: &'a TxCore,
    client: &'a str,
    listener: &'a Listener,
    /// The keys that end the recording.
    keys: String,
    stage: Stage,
    shown: Option<Shown>,
    drawn: Instant,
    /// The loudest since it was drawn, and what was drawn before.
    loudest: u16,
    meter: VecDeque<char>,
    /// When something was last heard at all.
    sound: Instant,
}

impl<'a> Bar<'a> {
    pub fn new(core: &'a TxCore, client: &'a str, listener: &'a Listener, keys: String) -> Self {
        let now = Instant::now();
        let mut bar = Self {
            core,
            client,
            listener,
            keys,
            stage: Stage::Opening,
            shown: None,
            drawn: now,
            loudest: 0,
            meter: VecDeque::from([METER[0]; METER_COLUMNS]),
            sound: now,
        };
        bar.draw();
        bar
    }

    /// What is said from now on is heard.
    pub fn recording(&mut self) {
        self.sound = Instant::now();
        self.stage = Stage::Recording(self.sound);
        self.draw();
    }

    pub fn transcribing(&mut self) {
        self.stage = Stage::Transcribing;
        self.draw();
    }

    /// The microphone gave samples as loud as `loudness`.
    pub fn heard(&mut self, loudness: u16) {
        self.loudest = self.loudest.max(loudness);
        if loudness > SILENT {
            self.sound = Instant::now();
        }
    }

    /// Brings the clock and the meter up to date, when it is time to.
    pub fn tick(&mut self) {
        if matches!(self.stage, Stage::Recording(_)) && self.drawn.elapsed() >= DRAW_PAUSE {
            self.meter.pop_front();
            self.meter.push_back(column(self.loudest));
            self.loudest = 0;
            self.draw();
        }
    }

    fn text(&self) -> String {
        let goes = match self.listener {
            Listener::Assistant => "to the tx-assistant",
            Listener::Pane(pane) if self.shown.as_ref().is_some_and(|now| now.pane == *pane) => {
                "typed here"
            }
            Listener::Pane(_) => "typed in the pane you started in",
        };
        let keys = &self.keys;
        match self.stage {
            Stage::Opening => {
                "#[#{@tx-signal-style}] ◌ opening the microphone #[default]".to_owned()
            }
            Stage::Transcribing => "#[#{@tx-signal-style}] … transcribing #[default]".to_owned(),
            Stage::Recording(since) => {
                let seconds = since.elapsed().as_secs();
                let clock = format!("{}:{:02}", seconds / 60, seconds % 60);
                let heard = match self.sound.elapsed() > SILENT_FOR {
                    true => "#[fg=red,bold]no sound: microphone muted, or not allowed?".to_owned(),
                    false => format!("#[fg=red]{}", self.meter.iter().collect::<String>()),
                };
                format!(
                    "#[fg=red,bold,reverse] ● REC {clock} #[default] {heard}#[default]  \
                     #[#{{@tx-muted-style}}]{goes}{keys}#[default]"
                )
            }
        }
    }

    /// Draws it on the session the client shows now: it follows to another view.
    fn draw(&mut self) {
        self.drawn = Instant::now();
        let shown = ide::shown(self.core, "client_name", self.client);
        let session = |shown: &Option<Shown>| shown.as_ref().map(|shown| shown.session.clone());
        if session(&shown) != session(&self.shown) {
            self.take_down();
            // One that cannot be put up now is tried again at the next turn.
            self.shown = shown.filter(|shown| put_up(self.core, &shown.session).is_ok());
        } else {
            self.shown = shown;
        }
        if let Some(shown) = &self.shown {
            let text = format!("{MARK}{}", self.text());
            let _ = set(self.core, &shown.session, "status-format[0]", &text);
        }
    }

    fn take_down(&self) {
        if let Some(shown) = &self.shown {
            let _ = take_down(self.core, &shown.session);
        }
    }
}

impl Drop for Bar<'_> {
    fn drop(&mut self) {
        self.take_down();
    }
}

/// The session's own value of `option`; empty if it has none.
fn own(core: &TxCore, session: &str, option: &str) -> Result<String, String> {
    ide::run(core, &["show-options", "-qv", "-t", session, option])
}

fn set(core: &TxCore, session: &str, option: &str, value: &str) -> Result<String, String> {
    ide::run(core, &["set-option", "-t", session, option, value])
}

fn unset(core: &TxCore, session: &str, option: &str) -> Result<String, String> {
    ide::run(core, &["set-option", "-u", "-t", session, option])
}

/// Keeps what `session` has of its own, and gives it a status line.
fn put_up(core: &TxCore, session: &str) -> Result<(), String> {
    let status = own(core, session, "status")?;
    let format = own(core, session, "status-format[0]")?;
    let shown = ide::run(core, &["show-options", "-Aqv", "-t", session, "status"])?;
    if !format.is_empty() {
        set(core, session, FORMAT_OPTION, &format)?;
    }
    let before = match status.is_empty() {
        true => INHERITED,
        false => &status,
    };
    set(core, session, BEFORE_OPTION, before)?;
    if shown == "off" {
        set(core, session, "status", "on")?;
    }
    Ok(())
}

/// Gives `session` back what it had. One whose bar someone else has replaced is theirs.
fn take_down(core: &TxCore, session: &str) -> Result<(), String> {
    let before = own(core, session, BEFORE_OPTION)?;
    if own(core, session, "status-format[0]")?.starts_with(MARK) {
        let format = own(core, session, FORMAT_OPTION)?;
        // The whole array: without `[0]` alone the server's would not show.
        unset(core, session, "status-format")?;
        if !format.is_empty() {
            set(core, session, "status-format[0]", &format)?;
        }
        match before == INHERITED {
            true => unset(core, session, "status")?,
            false => set(core, session, "status", &before)?,
        };
    }
    unset(core, session, FORMAT_OPTION)?;
    unset(core, session, BEFORE_OPTION)?;
    Ok(())
}

/// Takes down the bar a `talk` that was killed left up.
pub fn take_down_left(core: &TxCore) {
    let with_a_bar = format!("#{{?{BEFORE_OPTION},#{{session_id}},}}");
    let sessions = ide::run(core, &["list-sessions", "-F", &with_a_bar]).unwrap_or_default();
    for session in sessions.lines().filter(|session| !session.is_empty()) {
        let _ = take_down(core, session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_meter_is_low_in_a_quiet_room_and_high_for_speech() {
        assert_eq!(loudness(&[0x00, 0x80, 0x10, 0x00]), 32_768);
        assert_eq!(loudness(&[]), 0);
        assert_eq!(column(0), '▁');
        // Fifty decibels down, and eight.
        assert_eq!(column(104), '▁');
        assert_eq!(column(13_046), '█');
    }
}
