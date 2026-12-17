//! Frontmatter-preserving authoring and copy-on-write helpers for harness agent definitions.

use std::fs;
use std::path::{Path, PathBuf};

use crate::{
    AGENTS_DIR, AGENT_SUFFIX, FRONTMATTER_DELIMITER, Harness, HarnessError, is_bare_name,
    normalize_text, read_agent,
};

/// List-valued frontmatter fields of an agent definition (`agents/<name>.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentListField {
    Roles,
    Tools,
    McpServers,
    Skills,
    DisallowedTools,
}

impl AgentListField {
    pub fn key(self) -> &'static str {
        match self {
            AgentListField::Roles => "roles",
            AgentListField::Tools => "tools",
            AgentListField::McpServers => "mcpServers",
            AgentListField::Skills => "skills",
            AgentListField::DisallowedTools => "disallowedTools",
        }
    }

    fn keep_when_empty(self) -> bool {
        matches!(self, AgentListField::Tools)
    }
}

/// Replaces or inserts `key` inside the YAML frontmatter of `raw`, preserving every other key,
/// comment, and the markdown body verbatim. Passing `value: None` removes `key` (and any indented
/// continuation lines belonging to a block list/map).
pub fn with_frontmatter_key(raw: &str, key: &str, value: Option<&str>) -> String {
    let normalized = normalize_text(raw);
    let Some(rest) = normalized
        .strip_prefix(FRONTMATTER_DELIMITER)
        .and_then(|rest| rest.strip_prefix('\n'))
    else {
        return normalized;
    };

    let mut offset = 0;
    let mut closing = None;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == FRONTMATTER_DELIMITER {
            closing = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((frontmatter_end, body_start)) = closing else {
        return normalized;
    };

    let frontmatter = &rest[..frontmatter_end];
    let body = &rest[body_start..];
    let lines: Vec<&str> = frontmatter.lines().collect();

    let mut output = String::with_capacity(normalized.len() + 64);
    output.push_str("---\n");

    let mut index = 0;
    let mut replaced = false;
    while index < lines.len() {
        let line = lines[index];
        let matches_key = line
            .strip_prefix(key)
            .is_some_and(|after| after.starts_with(':'));
        if matches_key && !replaced {
            replaced = true;
            if let Some(new_value) = value {
                output.push_str(key);
                output.push_str(": ");
                output.push_str(new_value);
                output.push('\n');
            }
            index += 1;
            // Skip any indented continuation lines (e.g. YAML block sequences or maps).
            while index < lines.len() && is_continuation_line(lines[index]) {
                index += 1;
            }
            continue;
        }
        output.push_str(line);
        output.push('\n');
        index += 1;
    }

    if !replaced && let Some(new_value) = value {
        output.push_str(key);
        output.push_str(": ");
        output.push_str(new_value);
        output.push('\n');
    }

    output.push_str("---\n");
    output.push_str(body);
    output
}

fn is_continuation_line(line: &str) -> bool {
    line.starts_with(' ') || line.starts_with('\t')
}

/// Writes an updated list field on `agent_name` into `writable_root/agents/<agent_name>.md`
/// (copy-on-write from whichever root currently defines `agent_name`). Validates the rendered
/// markdown with [`read_agent`] before writing.
pub fn set_agent_list(
    harness: &Harness,
    writable_root: &Path,
    agent_name: &str,
    field: AgentListField,
    values: &[String],
) -> Result<PathBuf, HarnessError> {
    let existing = harness.agent(agent_name)?;
    let source_text = fs::read_to_string(&existing.path)
        .map_err(|error| HarnessError::new(&existing.path, None, error.to_string()))?;
    let serialized = if values.is_empty() && !field.keep_when_empty() {
        None
    } else {
        Some(serde_json::to_string(values).expect("string slice serializes as JSON array"))
    };
    let updated = with_frontmatter_key(&source_text, field.key(), serialized.as_deref());
    write_validated_agent(writable_root, agent_name, &updated)
}

/// Scaffolds a new `agents/<name>.md` under `writable_root`, either cloning an existing visible
/// agent (`from: Some(base)`) or writing a minimal starter template.
pub fn create_agent(
    harness: &Harness,
    writable_root: &Path,
    name: &str,
    from: Option<&str>,
    force: bool,
) -> Result<PathBuf, HarnessError> {
    if !is_bare_name(name) {
        return Err(HarnessError::new(
            Path::new(""),
            None,
            format!("invalid agent name {name:?} (must be a bare name: [A-Za-z0-9_-]+)"),
        ));
    }
    let destination = agent_path(writable_root, name);
    if destination.exists() && !force {
        return Err(HarnessError::new(
            &destination,
            None,
            format!("agent {name:?} already exists (pass --force to overwrite)"),
        ));
    }

    let text = match from {
        Some(base) => {
            let existing = harness.agent(base)?;
            let source_text = fs::read_to_string(&existing.path)
                .map_err(|error| HarnessError::new(&existing.path, None, error.to_string()))?;
            with_frontmatter_key(&source_text, "name", Some(name))
        }
        None => {
            let roles_line = if harness.has_role("COMMON") {
                "roles: [COMMON]\n"
            } else {
                ""
            };
            format!(
                "---\n\
                 name: {name}\n\
                 description: Describe what {name} does.\n\
                 tools: [Read, Glob, Grep]\n\
                 {roles_line}\
                 ---\n\
                 You are {name}.\n"
            )
        }
    };

    write_validated_agent(writable_root, name, &text)
}

/// Removes an override at `writable_root/agents/<name>.md` so resolution falls back to a lower
/// root. Refuses if no lower root defines `<name>`.
pub fn reset_agent(
    harness: &Harness,
    writable_root: &Path,
    name: &str,
) -> Result<(), HarnessError> {
    let target = agent_path(writable_root, name);
    if !target.is_file() {
        return Err(HarnessError::new(
            &target,
            None,
            format!("no override for agent {name:?} in {}", writable_root.display()),
        ));
    }
    let origins = harness.agent_origins()?;
    let has_lower = origins
        .get(name)
        .is_some_and(|paths| paths.iter().any(|path| path != &target));
    if !has_lower {
        return Err(HarnessError::new(
            &target,
            None,
            format!("agent {name:?} has no lower layer to reset to (delete it instead)"),
        ));
    }
    fs::remove_file(&target).map_err(|error| HarnessError::new(&target, None, error.to_string()))
}

/// Deletes `writable_root/agents/<name>.md`.
pub fn delete_agent(writable_root: &Path, name: &str) -> Result<(), HarnessError> {
    let target = agent_path(writable_root, name);
    if !target.is_file() {
        return Err(HarnessError::new(
            &target,
            None,
            format!("no agent {name:?} in {}", writable_root.display()),
        ));
    }
    fs::remove_file(&target).map_err(|error| HarnessError::new(&target, None, error.to_string()))
}

/// Path of `agents/<name>.md` inside `root`.
pub fn agent_path(root: &Path, name: &str) -> PathBuf {
    root.join(AGENTS_DIR).join(format!("{name}{AGENT_SUFFIX}"))
}

/// Validates `text` as `agents/<name>.md` in a sibling temporary file, then writes it to
/// `writable_root/agents/<name>.md`.
pub fn write_validated_agent(
    writable_root: &Path,
    name: &str,
    text: &str,
) -> Result<PathBuf, HarnessError> {
    let directory = writable_root.join(AGENTS_DIR);
    fs::create_dir_all(&directory)
        .map_err(|error| HarnessError::new(&directory, None, error.to_string()))?;
    let destination = directory.join(format!("{name}{AGENT_SUFFIX}"));

    let staging_dir = std::env::temp_dir().join(format!(
        "tx-harness-validate-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&staging_dir)
        .map_err(|error| HarnessError::new(&staging_dir, None, error.to_string()))?;
    let draft = staging_dir.join(format!("{name}{AGENT_SUFFIX}"));
    let write_result = fs::write(&draft, text)
        .map_err(|error| HarnessError::new(&draft, None, error.to_string()))
        .and_then(|()| read_agent(&draft).map(|_| ()));
    let _ = fs::remove_dir_all(&staging_dir);
    write_result?;

    fs::write(&destination, text)
        .map_err(|error| HarnessError::new(&destination, None, error.to_string()))?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn with_frontmatter_key_replaces_multiline_list_and_preserves_body() {
        let raw = "\
---
name: developer
description: Writes code.
tools:
  - Bash
  - Read
skills: [tx-sessions]
---
Body line 1.

Body line 2.
";
        let updated = with_frontmatter_key(raw, "tools", Some(r#"["Read","Edit"]"#));
        assert_eq!(
            updated,
            "\
---
name: developer
description: Writes code.
tools: [\"Read\",\"Edit\"]
skills: [tx-sessions]
---
Body line 1.

Body line 2.
"
        );
    }

    #[test]
    fn with_frontmatter_key_removes_optional_key_and_inserts_new_key() {
        let raw = "---\nname: dev\ndescription: D\ntools: [Read]\nskills: [a]\n---\nHi.\n";
        let removed = with_frontmatter_key(raw, "skills", None);
        assert_eq!(
            removed,
            "---\nname: dev\ndescription: D\ntools: [Read]\n---\nHi.\n"
        );
        let added = with_frontmatter_key(&removed, "mcpServers", Some(r#"["linear"]"#));
        assert_eq!(
            added,
            "---\nname: dev\ndescription: D\ntools: [Read]\nmcpServers: [\"linear\"]\n---\nHi.\n"
        );
    }

    #[test]
    fn copy_on_write_set_clone_reset_and_delete() {
        let shipped = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        write_file(&shipped.path().join("roles/COMMON.md"), "Common body.\n");
        write_file(
            &shipped.path().join("agents/developer.md"),
            "---\nname: developer\ndescription: Dev\ntools: [Bash, Read]\nroles: [COMMON]\n---\nDev prompt.\n",
        );

        let harness = Harness::new([shipped.path().to_path_buf(), user.path().to_path_buf()]);

        // Copy-on-write toggle updates user root without modifying shipped.
        let path = set_agent_list(
            &harness,
            user.path(),
            "developer",
            AgentListField::Tools,
            &["Read".to_owned(), "Edit".to_owned()],
        )
        .unwrap();
        assert_eq!(path, user.path().join("agents/developer.md"));
        assert_eq!(
            harness.agent("developer").unwrap().tools,
            vec!["Read".to_owned(), "Edit".to_owned()]
        );
        assert_eq!(
            read_agent(&shipped.path().join("agents/developer.md"))
                .unwrap()
                .tools,
            vec!["Bash".to_owned(), "Read".to_owned()]
        );

        // Clone into a new agent.
        let cloned = create_agent(&harness, user.path(), "researcher", Some("developer"), false)
            .unwrap();
        assert_eq!(cloned, user.path().join("agents/researcher.md"));
        let researcher = harness.agent("researcher").unwrap();
        assert_eq!(researcher.name, "researcher");
        assert_eq!(researcher.tools, vec!["Read".to_owned(), "Edit".to_owned()]);
        assert_eq!(researcher.prompt, "Dev prompt.");

        // Reset developer falls back to shipped; resetting researcher fails (no lower layer).
        reset_agent(&harness, user.path(), "developer").unwrap();
        assert_eq!(
            harness.agent("developer").unwrap().tools,
            vec!["Bash".to_owned(), "Read".to_owned()]
        );
        assert!(reset_agent(&harness, user.path(), "researcher").is_err());

        // Delete custom researcher succeeds.
        delete_agent(user.path(), "researcher").unwrap();
        assert!(harness.agent("researcher").is_err());
    }
}
