//! Switches `plugins.<id>.enabled` in the text of `config.yaml`, line by line, so the user's
//! comments and layout survive. Only overrides are written: switching a plugin off writes
//! `enabled: false`, while switching it back on removes `enabled:` and prunes the plugin entry
//! (and `plugins:`) when that leaves them empty. Both entry forms are handled: flow
//! (`id: { enabled: false }`) and block (`id:` with `enabled:` on a line below). The result is
//! parsed back by the caller.

/// The text with `id` switched to `enabled`.
pub fn set_enabled(text: &str, id: &str, enabled: bool) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let Some(block) = lines
        .iter()
        .position(|line| without_comment(line) == "plugins:")
    else {
        if enabled {
            return joined(lines);
        }
        lines.push("plugins:".to_owned());
        lines.push(format!("  {id}: {{ enabled: false }}"));
        return joined(lines);
    };
    // The block: every line after `plugins:` up to the next one at column 0.
    let end = (block + 1..lines.len())
        .find(|&index| {
            let line = &lines[index];
            !line.starts_with([' ', '\t']) && !without_comment(line).is_empty()
        })
        .unwrap_or(lines.len());
    let indent = (block + 1..end)
        .map(|index| &lines[index])
        .find(|line| !without_comment(line).is_empty())
        .map_or(2, |line| line.len() - line.trim_start().len());
    let key = format!("{id}:");
    let entry = (block + 1..end).find(|&index| {
        let line = &lines[index];
        line.len() - line.trim_start().len() == indent && line.trim_start().starts_with(&key)
    });
    let Some(entry) = entry else {
        if enabled {
            return joined(lines);
        }
        let last = (block..end)
            .rev()
            .find(|&index| !without_comment(&lines[index]).is_empty())
            .unwrap_or(block);
        lines.insert(
            last + 1,
            format!("{}{id}: {{ enabled: false }}", " ".repeat(indent)),
        );
        return joined(lines);
    };
    let value = without_comment(&lines[entry])[key.len()..]
        .trim()
        .to_owned();
    if value.starts_with('{') {
        if enabled {
            match remove_flow_enabled(&lines[entry]) {
                FlowRemoval::Updated(line) => lines[entry] = line,
                FlowRemoval::Empty => {
                    lines.remove(entry);
                    prune_empty_plugins(&mut lines, block, end - 1);
                }
                FlowRemoval::Unchanged => {}
            }
            return joined(lines);
        }
        lines[entry] = match replaced(&lines[entry], false) {
            Some(line) => line,
            None if value == "{}" => lines[entry].replacen("{}", "{ enabled: false }", 1),
            None => lines[entry].replacen('{', "{ enabled: false,", 1),
        };
        return joined(lines);
    }
    // Block form: `enabled:` among the lines indented under the entry.
    let children_end = (entry + 1..end)
        .find(|&index| {
            let line = &lines[index];
            !without_comment(line).is_empty() && line.len() - line.trim_start().len() <= indent
        })
        .unwrap_or(end);
    if enabled {
        let Some(enabled_line) = (entry + 1..children_end)
            .find(|&index| lines[index].trim_start().starts_with("enabled:"))
        else {
            return joined(lines);
        };
        lines.remove(enabled_line);
        let new_children_end = children_end - 1;
        let has_remaining_children = (entry + 1..new_children_end)
            .any(|index| !without_comment(&lines[index]).is_empty());
        if !has_remaining_children {
            lines.remove(entry);
            prune_empty_plugins(&mut lines, block, end - 2);
        }
        return joined(lines);
    }
    for index in entry + 1..children_end {
        if lines[index].trim_start().starts_with("enabled:") {
            lines[index] = replaced(&lines[index], false).expect("an enabled: line");
            return joined(lines);
        }
    }
    lines.insert(
        entry + 1,
        format!("{}enabled: false", " ".repeat(indent + 2)),
    );
    joined(lines)
}

/// Removes `plugins:` at `block` when no non-comment entries remain in `block + 1..end`.
fn prune_empty_plugins(lines: &mut Vec<String>, block: usize, end: usize) {
    let has_entries = (block + 1..end).any(|index| !without_comment(&lines[index]).is_empty());
    if !has_entries {
        lines.remove(block);
    }
}

enum FlowRemoval {
    Updated(String),
    Empty,
    Unchanged,
}

/// Removes a top-level `enabled: <word>` key from a single-line flow mapping `id: { ... }`.
fn remove_flow_enabled(line: &str) -> FlowRemoval {
    let code_end = line.find(" #").unwrap_or(line.len());
    let code = &line[..code_end];
    let Some(open) = code.find('{') else {
        return FlowRemoval::Unchanged;
    };
    let Some(close) = code.rfind('}') else {
        return FlowRemoval::Unchanged;
    };
    let inner = &line[open + 1..close];
    let Some((key_start, value_end)) = find_top_level_enabled(inner) else {
        return FlowRemoval::Unchanged;
    };
    let before = inner[..key_start].trim_end();
    let after = inner[value_end..].trim_start();
    let updated_inner = match (before.strip_suffix(','), after.strip_prefix(',')) {
        (_, Some(rest)) => {
            let leading = if before.is_empty() {
                " "
            } else {
                &inner[..key_start]
            };
            format!("{leading}{}", rest.trim_start())
        }
        (Some(head), None) => format!("{head} "),
        (None, None) => return FlowRemoval::Empty,
    };
    if updated_inner.trim().is_empty() {
        return FlowRemoval::Empty;
    }
    FlowRemoval::Updated(format!(
        "{}{{{}}}{}",
        &line[..open],
        updated_inner,
        &line[close + 1..]
    ))
}

/// Byte span of `enabled: <word>` at brace depth 0 inside a flow mapping body.
fn find_top_level_enabled(inner: &str) -> Option<(usize, usize)> {
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && inner[index..].starts_with("enabled:") => {
                let boundary = index == 0
                    || matches!(bytes[index - 1], b' ' | b'\t' | b',');
                if boundary {
                    let after_colon = index + "enabled:".len();
                    let rest = &inner[after_colon..];
                    let word_start = after_colon + rest.len() - rest.trim_start().len();
                    let word_end = inner[word_start..]
                        .find(|character: char| !character.is_ascii_alphanumeric())
                        .map_or(inner.len(), |offset| word_start + offset);
                    return Some((index, word_end));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// `line` with the word after its `enabled:` replaced, `None` without one.
fn replaced(line: &str, enabled: bool) -> Option<String> {
    let start = line.find("enabled:")? + "enabled:".len();
    let rest = &line[start..];
    let word_start = start + rest.len() - rest.trim_start().len();
    let word_end = line[word_start..]
        .find(|character: char| !character.is_ascii_alphanumeric())
        .map_or(line.len(), |offset| word_start + offset);
    Some(format!("{} {enabled}{}", &line[..start], &line[word_end..]))
}

fn without_comment(line: &str) -> &str {
    let line = line.trim();
    if line.starts_with('#') {
        return "";
    }
    line.find(" #")
        .map_or(line, |index| line[..index].trim_end())
}

fn joined(lines: Vec<String>) -> String {
    if lines.is_empty() {
        return String::new();
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::set_enabled;

    #[test]
    fn every_form_of_entry_is_switched_and_the_rest_is_kept() {
        let text = "# mine\nagent:\n  engine: claude\nplugins:\n  board: { enabled: true }   # b\n  \
                    home: {}\n  tour: { settings: { a: 1 } }\n  assistant:\n    enabled: true\n    \
                    settings: { model: opus }\n  mockup:\n    settings: {}\n";
        let text = set_enabled(text, "board", false);
        let text = set_enabled(&text, "home", false);
        let text = set_enabled(&text, "tour", false);
        let text = set_enabled(&text, "assistant", false);
        let text = set_enabled(&text, "mockup", false);
        let text = set_enabled(&text, "graph", false);
        assert_eq!(
            text,
            "# mine\nagent:\n  engine: claude\nplugins:\n  board: { enabled: false }   # b\n  \
             home: { enabled: false }\n  tour: { enabled: false, settings: { a: 1 } }\n  assistant:\n    \
             enabled: false\n    settings: { model: opus }\n  mockup:\n    enabled: false\n    \
             settings: {}\n  graph: { enabled: false }\n"
        );
        // Switching on a plugin that has no entry writes nothing.
        assert_eq!(set_enabled("agent: {}\n", "board", true), "agent: {}\n");
    }

    #[test]
    fn switching_back_on_removes_enabled_and_prunes_empty_entries() {
        let text = "# mine\nagent:\n  engine: claude\nplugins:\n  \
                    board: { enabled: false }   # b\n  \
                    tour: { enabled: false, settings: { a: 1 } }\n  \
                    labels: { settings: { x: 1 }, enabled: false }   # l\n  \
                    assistant:\n    enabled: false\n    settings: { model: opus }\n  \
                    solo:\n    enabled: false\n";
        let text = set_enabled(text, "board", true);
        let text = set_enabled(&text, "tour", true);
        let text = set_enabled(&text, "labels", true);
        let text = set_enabled(&text, "assistant", true);
        let text = set_enabled(&text, "solo", true);
        assert_eq!(
            text,
            "# mine\nagent:\n  engine: claude\nplugins:\n  \
             tour: { settings: { a: 1 } }\n  \
             labels: { settings: { x: 1 } }   # l\n  \
             assistant:\n    settings: { model: opus }\n"
        );
        // Removing the last disabled plugin prunes `plugins:` too.
        assert_eq!(
            set_enabled("plugins:\n  timeline: { enabled: false }\n", "timeline", true),
            ""
        );
        assert_eq!(
            set_enabled(
                "agent:\n  model: sonnet\nplugins:\n  timeline:\n    enabled: false\n",
                "timeline",
                true
            ),
            "agent:\n  model: sonnet\n"
        );
    }
}
