//! `tmux -C` control-mode wire parsing, octal unescaping, hex keystroke encoding, and initial
//! screen/scrollback hydration. Pure byte transforms — no SSH or terminal I/O here.

/// Maximum raw input bytes encoded in a single `send-keys -H` command line.
const MAX_SEND_KEYS_BYTES: usize = 256;

/// One parsed line from a `tmux -C` stdout stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlLine<'a> {
    Begin { command_number: u64 },
    End { command_number: u64 },
    Error { command_number: u64 },
    Output { pane: &'a str, payload: &'a [u8] },
    Exit { reason: &'a str },
    Notification,
    Data(&'a [u8]),
}

/// Parses one newline-stripped line of `tmux -C` stdout.
///
/// Outside a `%begin`/`%end` block, control-mode notifications start with `%`. Inside a block,
/// callers treat everything until `%end`/`%error` with the matching command number as command data.
pub fn parse_control_line(line: &[u8], inside_block: Option<u64>) -> ControlLine<'_> {
    if let Some(expected_number) = inside_block {
        if let Some(number) = parse_block_marker(line, b"%end ")
            && number == expected_number
        {
            return ControlLine::End {
                command_number: number,
            };
        }
        if let Some(number) = parse_block_marker(line, b"%error ")
            && number == expected_number
        {
            return ControlLine::Error {
                command_number: number,
            };
        }
        return ControlLine::Data(line);
    }

    if let Some(number) = parse_block_marker(line, b"%begin ") {
        return ControlLine::Begin {
            command_number: number,
        };
    }
    if let Some(rest) = line.strip_prefix(b"%output ")
        && let Some((pane, payload)) = split_pane_payload(rest)
    {
        return ControlLine::Output { pane, payload };
    }
    if let Some(rest) = line.strip_prefix(b"%extended-output ")
        && let Some((pane, payload)) = split_extended_output(rest)
    {
        return ControlLine::Output { pane, payload };
    }
    if let Some(rest) = line.strip_prefix(b"%exit") {
        let reason = std::str::from_utf8(rest).unwrap_or("").trim();
        return ControlLine::Exit { reason };
    }
    if line.starts_with(b"%") {
        return ControlLine::Notification;
    }
    ControlLine::Data(line)
}

/// Parses `%begin <time> <number> <flags>` (and `%end` / `%error`), returning `<number>`.
fn parse_block_marker(line: &[u8], prefix: &[u8]) -> Option<u64> {
    let rest = line.strip_prefix(prefix)?;
    let text = std::str::from_utf8(rest).ok()?;
    let mut fields = text.split_ascii_whitespace();
    let _timestamp = fields.next()?;
    let number = fields.next()?.parse::<u64>().ok()?;
    Some(number)
}

/// Splits `<pane_id> <payload>` from `%output`.
fn split_pane_payload(rest: &[u8]) -> Option<(&str, &[u8])> {
    let space = rest.iter().position(|&byte| byte == b' ')?;
    let pane = std::str::from_utf8(&rest[..space]).ok()?;
    Some((pane, &rest[space + 1..]))
}

/// Splits `<pane_id> <age_ms> ... : <payload>` from `%extended-output`.
fn split_extended_output(rest: &[u8]) -> Option<(&str, &[u8])> {
    let space = rest.iter().position(|&byte| byte == b' ')?;
    let pane = std::str::from_utf8(&rest[..space]).ok()?;
    let colon_position = rest[space + 1..].windows(3).position(|window| window == b" : ")?;
    let payload_start = space + 1 + colon_position + 3;
    Some((pane, &rest[payload_start..]))
}

/// Unescapes tmux control-mode `%output` octal escapes (`\NNN` for bytes `< 0x20` and `\`).
/// High bytes (`>= 0x80`, including UTF-8) are emitted raw by tmux and preserved verbatim.
pub fn unescape_tmux_output(raw: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'\\' && index + 3 < raw.len() {
            let first = raw[index + 1];
            let second = raw[index + 2];
            let third = raw[index + 3];
            if is_octal(first) && is_octal(second) && is_octal(third) {
                let value =
                    ((first - b'0') as u16) * 64 + ((second - b'0') as u16) * 8 + ((third - b'0') as u16);
                if value <= 255 {
                    output.push(value as u8);
                    index += 4;
                    continue;
                }
            }
        }
        output.push(raw[index]);
        index += 1;
    }
    output
}

fn is_octal(byte: u8) -> bool {
    (b'0'..=b'7').contains(&byte)
}

/// Builds a synchronous command that exits copy-mode or view-mode on `pane_target` if active, and
/// is a zero-error no-op otherwise.
pub fn format_cancel_mode_guard(pane_target: &str) -> String {
    format!(
        "if-shell -F -t {pane_target} '#{{pane_in_mode}}' 'send-keys -t {pane_target} -X cancel'\n"
    )
}

/// Encodes raw input bytes as one or more `send-keys -H -t <pane> <hex...>\n` commands.
/// Chunks input so large pastes never exceed tmux's command-line limit.
pub fn format_send_keys_hex(pane_target: &str, input: &[u8]) -> Vec<String> {
    if input.is_empty() {
        return Vec::new();
    }
    input
        .chunks(MAX_SEND_KEYS_BYTES)
        .map(|chunk| {
            let mut command = String::with_capacity(24 + pane_target.len() + chunk.len() * 3);
            command.push_str("send-keys -H -t ");
            command.push_str(pane_target);
            for &byte in chunk {
                command.push(' ');
                command.push(hex_digit(byte >> 4));
                command.push(hex_digit(byte & 0x0f));
            }
            command.push('\n');
            command
        })
        .collect()
}

fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'a' + (nibble - 10)) as char,
        _ => unreachable!("nibble is always 0..=15"),
    }
}

/// Builds the raw VT byte sequence to hydrate local tmux from a remote `capture-pane -e -p -S -`
/// snapshot, restoring scrollback, visible rows, alternate-screen state, and cursor coordinates.
pub fn build_hydrate_sequence(
    capture_lines: &[Vec<u8>],
    cursor_x: u16,
    cursor_y: u16,
    alternate_on: bool,
    clear_existing: bool,
) -> Vec<u8> {
    let mut output = Vec::new();
    if clear_existing {
        // Exit any prior alt-screen, reset SGR, clear scrollback and visible screen.
        output.extend_from_slice(b"\x1b[?1049l\x1b[0m\x1b[3J\x1b[2J\x1b[H");
    }
    if alternate_on {
        output.extend_from_slice(b"\x1b[?1049h\x1b[2J\x1b[H");
    }
    for (index, line) in capture_lines.iter().enumerate() {
        if index > 0 {
            output.extend_from_slice(b"\r\n");
        }
        output.extend_from_slice(line);
    }
    output.extend_from_slice(b"\x1b[0m");
    let cursor_sequence = format!("\x1b[{};{}H", cursor_y + 1, cursor_x + 1);
    output.extend_from_slice(cursor_sequence.as_bytes());
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_control_bytes_and_preserves_utf8() {
        let raw = b"\\033[31mza\xc5\xbc\xc3\xb3\xc5\x82\xc4\x87 \\134 \\xf0\\x9f\\015\\012";
        // Notice: \134 becomes \, \xf0 is NOT octal so kept verbatim, \015\012 becomes \r\n.
        let decoded = unescape_tmux_output(raw);
        assert_eq!(decoded, b"\x1b[31mza\xc5\xbc\xc3\xb3\xc5\x82\xc4\x87 \\ \\xf0\\x9f\r\n");

        let raw_emoji = b"\\033[1m\xf0\x9f\x9a\x80\\033[0m";
        assert_eq!(unescape_tmux_output(raw_emoji), b"\x1b[1m\xf0\x9f\x9a\x80\x1b[0m");
    }

    #[test]
    fn parses_control_mode_blocks_and_output() {
        assert_eq!(
            parse_control_line(b"%begin 1797531288 277 1", None),
            ControlLine::Begin {
                command_number: 277
            }
        );
        assert_eq!(
            parse_control_line(b"\x1b[31mRED\x1b[0m", Some(277)),
            ControlLine::Data(b"\x1b[31mRED\x1b[0m")
        );
        assert_eq!(
            parse_control_line(b"%end 1797531288 277 1", Some(277)),
            ControlLine::End {
                command_number: 277
            }
        );
        assert_eq!(
            parse_control_line(b"%output %4 \\033[32mhi", None),
            ControlLine::Output {
                pane: "%4",
                payload: b"\\033[32mhi"
            }
        );
        assert_eq!(
            parse_control_line(b"%extended-output %4 12 : \\033[32mhi", None),
            ControlLine::Output {
                pane: "%4",
                payload: b"\\033[32mhi"
            }
        );
        assert_eq!(
            parse_control_line(b"%exit server exited", None),
            ControlLine::Exit {
                reason: "server exited"
            }
        );
    }

    #[test]
    fn formats_cancel_mode_guard() {
        assert_eq!(
            format_cancel_mode_guard("%36"),
            "if-shell -F -t %36 '#{pane_in_mode}' 'send-keys -t %36 -X cancel'\n"
        );
    }

    #[test]
    fn encodes_send_keys_hex_in_bounded_chunks() {
        assert_eq!(
            format_send_keys_hex("%4", b"\x1b[A\x03"),
            vec!["send-keys -H -t %4 1b 5b 41 03\n"]
        );
        let large = vec![b'a'; MAX_SEND_KEYS_BYTES + 10];
        let commands = format_send_keys_hex("%4", &large);
        assert_eq!(commands.len(), 2);
        assert!(commands[0].starts_with("send-keys -H -t %4 61 "));
        assert!(commands[1].ends_with(" 61\n"));
    }

    #[test]
    fn hydrate_positions_cursor_without_trailing_newline() {
        let lines = vec![b"line1".to_vec(), b"prompt>".to_vec()];
        let sequence = build_hydrate_sequence(&lines, 8, 1, false, false);
        assert_eq!(sequence, b"line1\r\nprompt>\x1b[0m\x1b[2;9H");

        let alt_sequence = build_hydrate_sequence(&lines, 0, 0, true, true);
        assert!(alt_sequence.starts_with(b"\x1b[?1049l\x1b[0m\x1b[3J\x1b[2J\x1b[H\x1b[?1049h\x1b[2J\x1b[H"));
        assert!(alt_sequence.ends_with(b"\x1b[0m\x1b[1;1H"));
    }
}
