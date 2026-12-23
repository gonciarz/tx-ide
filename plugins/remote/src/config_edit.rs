//! Toggles `remotes.<host>.enabled` in `config.yaml` line by line, preserving comments and layout.
//! Handles shorthand (`studio: studio.sokowirowka.dev`), flow mappings
//! (`studio: { ssh: studio.sokowirowka.dev, enabled: false }`), and block mappings.

use std::path::Path;

/// Returns `text` with `remotes.<host>.enabled` set to `enabled`, or `Err` if `<host>` is not
/// declared under `remotes:`.
pub fn set_remote_enabled(text: &str, host: &str, enabled: bool) -> Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let Some(block_start) = lines
        .iter()
        .position(|line| without_comment(line) == "remotes:")
    else {
        return Err(format!("no remotes.{host} entry found in config.yaml"));
    };
    let block_end = (block_start + 1..lines.len())
        .find(|&index| {
            let line = &lines[index];
            !line.starts_with([' ', '\t']) && !without_comment(line).is_empty()
        })
        .unwrap_or(lines.len());
    let indent = (block_start + 1..block_end)
        .map(|index| &lines[index])
        .find(|line| !without_comment(line).is_empty())
        .map_or(2, |line| leading_spaces(line));
    let key = format!("{host}:");
    let Some(entry_index) = (block_start + 1..block_end).find(|&index| {
        let line = &lines[index];
        leading_spaces(line) == indent && line.trim_start().starts_with(&key)
    }) else {
        return Err(format!("no remotes.{host} entry found in config.yaml"));
    };

    let (body, comment) = split_comment(&lines[entry_index]);
    let after_key = body.trim_start()[key.len()..].trim().to_owned();

    if after_key.is_empty() {
        // Block mapping form: children are lines indented deeper than `indent`.
        let children_end = (entry_index + 1..block_end)
            .find(|&index| {
                let line = &lines[index];
                !without_comment(line).is_empty() && leading_spaces(line) <= indent
            })
            .unwrap_or(block_end);
        let child_indent = (entry_index + 1..children_end)
            .map(|index| &lines[index])
            .find(|line| !without_comment(line).is_empty())
            .map_or(indent + 2, |line| leading_spaces(line));

        if let Some(enabled_index) = (entry_index + 1..children_end)
            .find(|&index| lines[index].trim_start().starts_with("enabled:"))
        {
            lines[enabled_index] = replace_enabled_value(&lines[enabled_index], enabled);
        } else {
            lines.insert(
                children_end,
                format!("{}enabled: {enabled}", " ".repeat(child_indent)),
            );
        }
        return Ok(joined(lines));
    }

    if after_key.starts_with('{') && after_key.ends_with('}') {
        // Flow mapping form: `{ ssh: ..., enabled: false }`.
        let updated = update_flow_enabled(&after_key, enabled);
        lines[entry_index] = format!("{}{host}: {updated}{comment}", " ".repeat(indent));
        return Ok(joined(lines));
    }

    // Shorthand scalar form: `studio: studio.sokowirowka.dev`.
    if enabled {
        // Shorthand is already enabled by default; keep it clean.
        return Ok(joined(lines));
    }
    let child_pad = " ".repeat(indent + 2);
    lines[entry_index] = format!("{}{host}:{comment}", " ".repeat(indent));
    lines.insert(entry_index + 1, format!("{child_pad}ssh: {after_key}"));
    lines.insert(entry_index + 2, format!("{child_pad}enabled: false"));
    Ok(joined(lines))
}

/// Reads `path`, toggles `remotes.<host>.enabled`, validates by re-parsing `config.yaml`, and
/// writes back atomically.
pub fn write_remote_enabled(path: &Path, host: &str, enabled: bool) -> Result<(), String> {
    let original = std::fs::read_to_string(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let updated = set_remote_enabled(&original, host, enabled)?;
    tx_core::host::user_config::parse(&updated, path)
        .map_err(|error| format!("refusing to write invalid config: {error}"))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = tempfile::Builder::new()
        .prefix(".config.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    std::fs::write(temporary.path(), &updated)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    temporary
        .persist(path)
        .map_err(|error| format!("{}: {}", path.display(), error.error))?;
    Ok(())
}

fn leading_spaces(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn without_comment(line: &str) -> &str {
    split_comment(line).0.trim()
}

fn split_comment(line: &str) -> (&str, &str) {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && (index == 0 || bytes[index - 1].is_ascii_whitespace()) => {
                let start = line[..index].trim_end().len();
                return (&line[..start], &line[start..]);
            }
            _ => {}
        }
    }
    (line, "")
}

fn replace_enabled_value(line: &str, enabled: bool) -> String {
    let (body, comment) = split_comment(line);
    let prefix_len = leading_spaces(body);
    format!("{}enabled: {enabled}{comment}", &body[..prefix_len])
}

fn update_flow_enabled(flow: &str, enabled: bool) -> String {
    let inner = flow[1..flow.len() - 1].trim();
    let mut fields: Vec<String> = inner
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let mut found = false;
    for field in &mut fields {
        if let Some((key, _)) = field.split_once(':')
            && key.trim() == "enabled"
        {
            *field = format!("enabled: {enabled}");
            found = true;
        }
    }
    if !found {
        fields.push(format!("enabled: {enabled}"));
    }
    format!("{{ {} }}", fields.join(", "))
}

fn joined(lines: Vec<String>) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_shorthand_flow_and_block_remote_entries() {
        let shorthand = "remotes:\n  studio: studio.sokowirowka.dev # mac\n";
        let disabled = set_remote_enabled(shorthand, "studio", false).unwrap();
        let parsed = tx_core::host::user_config::parse(&disabled, Path::new("c.yaml")).unwrap();
        assert_eq!(parsed.remotes["studio"].ssh, "studio.sokowirowka.dev");
        assert!(!parsed.remotes["studio"].enabled);

        let reenabled = set_remote_enabled(&disabled, "studio", true).unwrap();
        let parsed = tx_core::host::user_config::parse(&reenabled, Path::new("c.yaml")).unwrap();
        assert!(parsed.remotes["studio"].enabled);

        let flow = "remotes:\n  studio: { ssh: studio.sokowirowka.dev, enabled: true }\n";
        let flow_off = set_remote_enabled(flow, "studio", false).unwrap();
        let parsed = tx_core::host::user_config::parse(&flow_off, Path::new("c.yaml")).unwrap();
        assert!(!parsed.remotes["studio"].enabled);
    }

    #[test]
    fn toggling_keeps_the_appname() {
        for text in [
            "remotes:\n  studio: { ssh: studio.example, appname: os-285 }\n",
            "remotes:\n  studio:\n    ssh: studio.example\n    appname: os-285\n",
        ] {
            let disabled = set_remote_enabled(text, "studio", false).unwrap();
            let enabled = set_remote_enabled(&disabled, "studio", true).unwrap();
            for (toggled, expected) in [(disabled, false), (enabled, true)] {
                let parsed =
                    tx_core::host::user_config::parse(&toggled, Path::new("c.yaml")).unwrap();
                assert_eq!(parsed.remotes["studio"].enabled, expected);
                assert_eq!(parsed.remotes["studio"].appname.as_deref(), Some("os-285"));
            }
        }
    }
}
