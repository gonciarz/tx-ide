//! Data types of a harness: agents, roles, skills, MCP servers, resolved profiles, and validation
//! reports.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::HarnessError;

/// The one header that may hold a variable inside its value: `Bearer ${NAME}`.
pub const AUTHORIZATION_HEADER: &str = "Authorization";
const BEARER_PREFIX: &str = "Bearer ";

/// `NAME` when `value` is exactly `${NAME}`.
pub fn variable_name(value: &str) -> Option<&str> {
    value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .filter(|name| {
            name.chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// `NAME` when `value` is exactly `Bearer ${NAME}`.
pub fn bearer_variable(value: &str) -> Option<&str> {
    value.strip_prefix(BEARER_PREFIX).and_then(variable_name)
}

/// A list of names, written as a YAML list or as one comma-separated string (`Bash, Read`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct NameList(pub(crate) Vec<String>);

impl<'de> Deserialize<'de> for NameList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameListVisitor;

        impl<'de> Visitor<'de> for NameListVisitor {
            type Value = NameList;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a list of names or a comma-separated string")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<NameList, E> {
                Ok(NameList(
                    text.split(',')
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                        .collect(),
                ))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<NameList, A::Error> {
                let mut names = Vec::new();
                while let Some(name) = sequence.next_element::<String>()? {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        names.push(trimmed.to_owned());
                    }
                }
                Ok(NameList(names))
            }
        }

        deserializer.deserialize_any(NameListVisitor)
    }
}

/// What an engine needs to know of an agent definition: no prompt, the lines of its keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub name: String,
    pub path: PathBuf,
    pub tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub skills: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// The 1-based line of the file on which each frontmatter key starts.
    pub lines: BTreeMap<String, usize>,
}

/// An agent: its base frontmatter and prompt, plus any drop-in fragments (`agents/<name>.d/*.md`)
/// and local extensions (`agents/<name>.local.md`) merged across roots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    /// The built-in tools it gets: required.
    pub tools: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub skills: Vec<String>,
    /// The roles it runs on when the launch names none: shared prompt layers put before its own
    /// prompt.
    pub roles: Vec<String>,
    /// The environment every agent of this definition is launched with.
    pub env: BTreeMap<String, String>,
    pub prompt: String,
    pub path: PathBuf,
    pub fragment_paths: Vec<PathBuf>,
    pub local_paths: Vec<PathBuf>,
    /// The frontmatter text, for `line_of`; its line 1 is the file's line 2.
    pub(crate) frontmatter: String,
}

impl AgentDefinition {
    /// The 1-based line of the file on which the frontmatter key `key` starts, when present.
    pub fn line_of(&self, key: &str) -> Option<usize> {
        self.frontmatter
            .lines()
            .position(|line| {
                line.strip_prefix(key)
                    .is_some_and(|rest| rest.starts_with(':'))
            })
            .map(|index| index + 2)
    }

    /// What an engine needs to know of this definition: no prompt, and the line of each
    /// frontmatter key (the first, when one is repeated), as [`Self::line_of`] gives it.
    pub fn summary(&self) -> AgentSummary {
        let mut lines = BTreeMap::new();
        for (index, line) in self.frontmatter.lines().enumerate() {
            if let Some((key, _)) = line.split_once(':')
                && !key.is_empty()
                && !key.starts_with([' ', '\t', '-', '#'])
            {
                lines.entry(key.to_owned()).or_insert(index + 2);
            }
        }
        AgentSummary {
            name: self.name.clone(),
            path: self.path.clone(),
            tools: self.tools.clone(),
            disallowed_tools: self.disallowed_tools.clone(),
            skills: self.skills.clone(),
            mcp_servers: self.mcp_servers.clone(),
            lines,
        }
    }
}

/// A resolved role: its base file, drop-in fragments (`roles/<NAME>.d/*.md`), local extensions
/// (`roles/<NAME>.local.md`), granted skills, and combined body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDefinition {
    pub name: String,
    pub path: PathBuf,
    pub fragment_paths: Vec<PathBuf>,
    pub local_paths: Vec<PathBuf>,
    pub skills: Vec<String>,
    pub body: String,
}

impl RoleDefinition {
    /// A concise one-line summary of the role for listings: the first non-empty line (without
    /// leading Markdown heading markers), else its skill grants, else `(empty)`.
    pub fn summary_line(&self) -> String {
        if let Some(first) = self
            .body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
        {
            let stripped = first.trim_start_matches('#').trim();
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
        if !self.skills.is_empty() {
            return format!("skills: {}", self.skills.join(", "));
        }
        "(empty)".to_owned()
    }
}

/// Where an engine-provided skill comes from: a reference skill (`SKILL.md` with frontmatter
/// only and `metadata.provided-by`) names it, and the engine delivers it. Written as its name:
/// `claude-bundled`, `claude-synced`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillProvider {
    /// Built into the Claude binary.
    ClaudeBundled,
    /// The operator's claude.ai-synced copy under `~/.claude/skills/synced/`.
    ClaudeSynced,
}

impl SkillProvider {
    pub const ALL: [SkillProvider; 2] = [SkillProvider::ClaudeBundled, SkillProvider::ClaudeSynced];

    pub fn as_str(self) -> &'static str {
        match self {
            SkillProvider::ClaudeBundled => "claude-bundled",
            SkillProvider::ClaudeSynced => "claude-synced",
        }
    }
}

/// A skill: its directory and the two frontmatter keys every engine reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDefinition {
    pub name: String,
    pub description: String,
    pub directory: PathBuf,
    /// A reference skill's provider: its `SKILL.md` is frontmatter only, and the engine
    /// supplies the skill itself.
    pub provided_by: Option<SkillProvider>,
}

/// One server of `mcp.json`. `type` may be left out for a stdio server, as in Claude's format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpServer {
    Stdio {
        command: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
}

impl McpServer {
    /// Whether this server spawns a local process (`stdio`).
    pub fn is_stdio(&self) -> bool {
        matches!(self, McpServer::Stdio { .. })
    }

    /// The variables its secrets name: `${NAME}` in `env` or `headers`, `Bearer ${NAME}` in
    /// `Authorization`.
    pub fn variables(&self) -> Vec<&str> {
        let values = match self {
            McpServer::Stdio { env, .. } => env.values(),
            McpServer::Http { headers, .. } => headers.values(),
        };
        values
            .filter_map(|value| variable_name(value).or_else(|| bearer_variable(value)))
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpServerFields {
    #[serde(rename = "type")]
    transport: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    url: Option<String>,
    headers: Option<BTreeMap<String, String>>,
}

impl<'de> Deserialize<'de> for McpServer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = McpServerFields::deserialize(deserializer)?;
        let refuse = |transport: &str, key: &str| {
            de::Error::custom(format!("a {transport} server has no `{key}`"))
        };
        match fields.transport.as_deref().unwrap_or("stdio") {
            "stdio" => {
                if fields.url.is_some() {
                    return Err(refuse("stdio", "url"));
                }
                if fields.headers.is_some() {
                    return Err(refuse("stdio", "headers"));
                }
                Ok(McpServer::Stdio {
                    command: fields
                        .command
                        .ok_or_else(|| de::Error::missing_field("command"))?,
                    args: fields.args.unwrap_or_default(),
                    env: fields.env.unwrap_or_default(),
                })
            }
            "http" => {
                for (key, present) in [
                    ("command", fields.command.is_some()),
                    ("args", fields.args.is_some()),
                    ("env", fields.env.is_some()),
                ] {
                    if present {
                        return Err(refuse("http", key));
                    }
                }
                Ok(McpServer::Http {
                    url: fields.url.ok_or_else(|| de::Error::missing_field("url"))?,
                    headers: fields.headers.unwrap_or_default(),
                })
            }
            other => Err(de::Error::custom(format!(
                "unknown server type {other:?} (supported server types: stdio and http)"
            ))),
        }
    }
}

/// One `mcp.json`, read: its servers and its text (for the line of a server key).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpDefinitions {
    pub path: PathBuf,
    pub servers: BTreeMap<String, McpServer>,
    pub(crate) text: String,
}

impl McpDefinitions {
    /// The 1-based line on which the server key `name` is written.
    pub fn line_of(&self, name: &str) -> Option<usize> {
        let quoted = format!("\"{name}\"");
        self.text
            .lines()
            .position(|line| {
                line.split_once(&quoted)
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with(':'))
            })
            .map(|index| index + 1)
    }
}

/// The agent definition an agent runs (`<root>/agents/<agent>.md`) and the extras given at
/// launch, all names.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionChoice {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// Tools this agent does not get, on top of the definition's own `disallowedTools`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
}

impl DefinitionChoice {
    pub fn new(agent: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            ..Self::default()
        }
    }
}

/// A resolved profile: the combined text, the granted skill directories, and what an agent
/// definition adds (roles alone leave those at their defaults).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedProfile {
    pub text: String,
    pub skill_dirs: Vec<PathBuf>,
    /// The built-in tools: an agent definition's `tools` and the `--tool` extras, exactly.
    /// `None` without a definition.
    pub tools: Option<Vec<String>>,
    pub disallowed_tools: Vec<String>,
    /// The MCP servers the agent gets, by name; none means none at all.
    pub mcp_servers: BTreeMap<String, McpServer>,
    /// The engine-provided skills it lists, by name; the engine delivers them, and every other
    /// skill of that provider stays off.
    pub provided_skills: Vec<(String, SkillProvider)>,
    /// The agent definition's `env`: given to every launch, below the agent's own.
    pub env: Vec<(String, String)>,
}

/// What `Harness::check` looked at, and what is wrong.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub agents: usize,
    pub roles: usize,
    pub skills: usize,
    pub servers: usize,
    pub problems: Vec<HarnessError>,
    /// The checked agents that read, for consumer-specific reports.
    pub agent_definitions: Vec<AgentDefinition>,
}
