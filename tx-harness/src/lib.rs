//! Standalone agent harness: agents (`agents/<name>.md`, `agents/<name>.d/*.md`,
//! `agents/<name>.local.md`), roles (`roles/<name>.md`, `roles/<name>.d/*.md`,
//! `roles/<name>.local.md`), skills (`skills/<name>/SKILL.md`), and MCP
//! servers (`mcp.json`), read from layered roots with optional per-project `.harness` discovery,
//! untrusted-project `stdio` MCP filtering, validation, and upstream import/sync.

pub mod cli;
pub mod edit;
pub mod model;
pub mod sync;
#[cfg(feature = "ui")]
pub mod ui;
#[cfg(feature = "ui")]
mod ui_preview;

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub use model::{
    AUTHORIZATION_HEADER, AgentDefinition, AgentSummary, CheckReport, DefinitionChoice,
    McpDefinitions, McpServer, ResolvedProfile, RoleDefinition, SkillDefinition, SkillProvider,
    bearer_variable, variable_name,
};

pub const AGENTS_DIR: &str = "agents";
pub const AGENT_SUFFIX: &str = ".md";
pub const AGENT_DROPIN_SUFFIX: &str = ".d";
pub const ROLES_DIR: &str = "roles";
pub const ROLE_SUFFIX: &str = ".md";
pub const LOCAL_SUFFIX: &str = ".local.md";
pub const ROLE_DROPIN_SUFFIX: &str = ".d";
pub const SKILLS_DIR: &str = "skills";
pub const SKILL_FILE: &str = "SKILL.md";
pub const MCP_FILE: &str = "mcp.json";
pub const PROJECT_HARNESS_DIR: &str = ".harness";
const FRONTMATTER_DELIMITER: &str = "---";
const MCP_TOOL_PREFIX: &str = "mcp__";

/// A definition file that cannot be used, at `path` and, when known, a 1-based `line`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessError {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub message: String,
}

impl fmt::Display for HarnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.as_os_str().is_empty() {
            write!(formatter, "{}", self.message)
        } else {
            write!(
                formatter,
                "{}{}: {}",
                self.path.display(),
                self.line.map(|line| format!(":{line}")).unwrap_or_default(),
                self.message
            )
        }
    }
}

impl std::error::Error for HarnessError {}

impl HarnessError {
    pub fn new(path: &Path, line: Option<usize>, message: impl Into<String>) -> Self {
        Self {
            path: path.to_owned(),
            line,
            message: message.into(),
        }
    }

    pub fn is_unknown_role(&self) -> bool {
        self.message.starts_with("unknown role ")
    }

    fn io(path: &Path, error: io::Error) -> Self {
        Self::new(path, None, error.to_string())
    }
}

/// Trust policy for a discovered `<repo>/.harness` directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectTrust {
    /// Allow all MCP servers (`stdio` and `http`).
    Trusted,
    /// Block `stdio` MCP servers from `<repo>/.harness/mcp.json` (`http` remains allowed).
    Untrusted,
    /// Trust `<repo>/.harness` if the project root (or its main git repository root for a
    /// worktree) matches or lives under one of these paths.
    TrustedPaths(Vec<PathBuf>),
}

/// One root in a layered [`Harness`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessRoot {
    pub path: PathBuf,
    /// Untrusted roots cannot declare or override `stdio` MCP servers.
    pub trusted: bool,
}

impl HarnessRoot {
    pub fn trusted(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            trusted: true,
        }
    }

    pub fn untrusted(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            trusted: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AgentFrontmatter {
    name: String,
    description: String,
    tools: model::NameList,
    #[serde(default)]
    mcp_servers: model::NameList,
    #[serde(default)]
    disallowed_tools: model::NameList,
    #[serde(default)]
    skills: model::NameList,
    #[serde(default)]
    roles: model::NameList,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AgentFragmentFrontmatter {
    #[serde(default)]
    tools: model::NameList,
    #[serde(default)]
    mcp_servers: model::NameList,
    #[serde(default)]
    disallowed_tools: model::NameList,
    #[serde(default)]
    skills: model::NameList,
    #[serde(default)]
    roles: model::NameList,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

/// One parsed agent extension file (`agents/<name>.d/*.md` or `agents/<name>.local.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentFragment {
    pub tools: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub skills: Vec<String>,
    pub roles: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub prompt: String,
    pub path: PathBuf,
    pub(crate) frontmatter: Option<String>,
}

impl AgentFragment {
    pub fn line_of(&self, key: &str) -> Option<usize> {
        self.frontmatter.as_deref().and_then(|frontmatter| {
            frontmatter
                .lines()
                .position(|line| {
                    line.strip_prefix(key)
                        .is_some_and(|rest| rest.starts_with(':'))
                })
                .map(|index| index + 2)
        })
    }
}

#[derive(Default, Deserialize)]
struct RoleFrontmatter {
    #[serde(default)]
    skills: Option<model::NameList>,
    #[serde(default)]
    tx: Option<RoleTxFrontmatter>,
}

#[derive(Default, Deserialize)]
struct RoleTxFrontmatter {
    #[serde(default)]
    skills: Option<model::NameList>,
}

#[derive(Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
    #[serde(default)]
    metadata: SkillMetadata,
}

#[derive(Default, Deserialize)]
struct SkillMetadata {
    #[serde(rename = "provided-by")]
    provided_by: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct McpFile {
    mcp_servers: BTreeMap<String, McpServer>,
}

/// Agent, role, skill, and server names become path fragments and tool-name parts.
pub fn is_bare_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Normalizes a leading BOM and CRLF/CR line endings to LF.
fn normalize_text(raw: &str) -> String {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if raw.contains('\r') {
        raw.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        raw.to_owned()
    }
}

/// Splits `text` into the required frontmatter between the opening and closing `---` lines and
/// the body.
fn split_required_frontmatter<'a>(
    path: &Path,
    text: &'a str,
) -> Result<(&'a str, &'a str), HarnessError> {
    let Some(rest) = text
        .strip_prefix(FRONTMATTER_DELIMITER)
        .and_then(|rest| rest.strip_prefix('\n'))
    else {
        return Err(HarnessError::new(
            path,
            Some(1),
            "the file must open with a `---` frontmatter block",
        ));
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == FRONTMATTER_DELIMITER {
            return Ok((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    Err(HarnessError::new(
        path,
        Some(1),
        "unclosed frontmatter block",
    ))
}

/// Splits a role file into optional `(frontmatter, body)`; plain markdown without `---` returns
/// `(None, whole text)`. Accepts leading BOM, CRLF/CR newlines, and whitespace around `---`.
fn split_optional_frontmatter(
    path: &Path,
    raw: &str,
) -> Result<(Option<String>, String), HarnessError> {
    let text = normalize_text(raw);
    let lines: Vec<&str> = text.split('\n').collect();
    if lines[0].trim() != FRONTMATTER_DELIMITER {
        return Ok((None, text));
    }
    let close = (1..lines.len())
        .find(|&index| lines[index].trim() == FRONTMATTER_DELIMITER)
        .ok_or_else(|| HarnessError::new(path, Some(1), "unclosed frontmatter block"))?;
    let frontmatter = lines[1..close].join("\n");
    let body = lines[close + 1..].join("\n");
    Ok((Some(frontmatter), body))
}

/// Parses YAML frontmatter that starts on line 2 of the file at `path`.
fn parse_frontmatter<T: for<'de> Deserialize<'de>>(
    path: &Path,
    frontmatter: &str,
) -> Result<T, HarnessError> {
    serde_norway::from_str(frontmatter).map_err(|error| {
        let line = error.location().map(|location| location.line() + 1);
        HarnessError::new(path, line, strip_location(&error.to_string()))
    })
}

/// `serde_norway` and `serde_json` end their messages with ` at line L column C`; the line is
/// reported as `path:line` instead.
pub(crate) fn strip_location(message: &str) -> String {
    match message.rfind(" at line ") {
        Some(index) => message[..index].to_owned(),
        None => message.to_owned(),
    }
}

fn stem_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default()
        .strip_suffix(AGENT_SUFFIX)
        .unwrap_or_default()
        .to_owned()
}

/// Reads `agents/<name>.md`; `name` must match the file name.
pub fn read_agent(path: &Path) -> Result<AgentDefinition, HarnessError> {
    let raw = std::fs::read_to_string(path).map_err(|error| HarnessError::io(path, error))?;
    let text = normalize_text(&raw);
    let (frontmatter, body) = split_required_frontmatter(path, &text)?;
    let parsed: AgentFrontmatter = parse_frontmatter(path, frontmatter)?;
    let agent = AgentDefinition {
        name: parsed.name,
        description: parsed.description,
        tools: parsed.tools.0,
        mcp_servers: parsed.mcp_servers.0,
        disallowed_tools: parsed.disallowed_tools.0,
        skills: parsed.skills.0,
        roles: parsed.roles.0,
        env: parsed.env,
        prompt: body.trim().to_owned(),
        path: path.to_owned(),
        fragment_paths: Vec::new(),
        local_paths: Vec::new(),
        frontmatter: frontmatter.to_owned(),
    };
    let stem = stem_of(path);
    if agent.name != stem {
        return Err(HarnessError::new(
            path,
            agent.line_of("name"),
            format!(
                "name {:?} does not match the file name {stem:?}",
                agent.name
            ),
        ));
    }
    Ok(agent)
}

/// Reads an agent extension file (`agents/<name>.d/*.md` or `agents/<name>.local.md`).
/// Frontmatter is optional; any present keys extend the base agent additively.
pub fn read_agent_fragment(path: &Path) -> Result<AgentFragment, HarnessError> {
    let raw = std::fs::read_to_string(path).map_err(|error| HarnessError::io(path, error))?;
    let (frontmatter, body) = split_optional_frontmatter(path, &raw)?;
    let parsed = match frontmatter.as_deref() {
        Some(fm)
            if !fm
                .lines()
                .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#')) =>
        {
            parse_frontmatter::<AgentFragmentFrontmatter>(path, fm)?
        }
        _ => AgentFragmentFrontmatter::default(),
    };
    Ok(AgentFragment {
        tools: parsed.tools.0,
        mcp_servers: parsed.mcp_servers.0,
        disallowed_tools: parsed.disallowed_tools.0,
        skills: parsed.skills.0,
        roles: parsed.roles.0,
        env: parsed.env,
        prompt: body.trim().to_owned(),
        path: path.to_owned(),
        frontmatter,
    })
}

fn push_unique(target: &mut Vec<String>, values: Vec<String>) {
    for value in values {
        if !target.contains(&value) {
            target.push(value);
        }
    }
}

fn merge_agent_fragment(agent: &mut AgentDefinition, fragment: AgentFragment, is_local: bool) {
    push_unique(&mut agent.tools, fragment.tools);
    push_unique(&mut agent.mcp_servers, fragment.mcp_servers);
    push_unique(&mut agent.disallowed_tools, fragment.disallowed_tools);
    push_unique(&mut agent.skills, fragment.skills);
    push_unique(&mut agent.roles, fragment.roles);
    agent.env.extend(fragment.env);
    if !fragment.prompt.is_empty() {
        if !agent.prompt.is_empty() {
            agent.prompt.push_str("\n\n");
        }
        agent.prompt.push_str(&fragment.prompt);
    }
    if is_local {
        agent.local_paths.push(fragment.path);
    } else {
        agent.fragment_paths.push(fragment.path);
    }
}

/// Parsed parts of one role markdown file (base, `.d/` fragment, or `.local.md`).
struct ParsedRoleFile {
    skills: Vec<String>,
    body: String,
    frontmatter: Option<String>,
}

impl ParsedRoleFile {
    fn line_of_skills(&self) -> Option<usize> {
        self.frontmatter.as_deref().and_then(|frontmatter| {
            frontmatter
                .lines()
                .position(|line| line.trim_start().starts_with("skills:"))
                .map(|index| index + 2)
        })
    }
}

fn read_role_file(path: &Path) -> Result<ParsedRoleFile, HarnessError> {
    let raw = std::fs::read_to_string(path).map_err(|error| HarnessError::io(path, error))?;
    let (frontmatter, body) = split_optional_frontmatter(path, &raw)?;
    let mut skills = Vec::new();
    if let Some(ref fm) = frontmatter {
        let blank = fm
            .lines()
            .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'));
        if !blank {
            let parsed: RoleFrontmatter = parse_frontmatter(path, fm)?;
            for skill in parsed.skills.into_iter().flat_map(|list| list.0).chain(
                parsed
                    .tx
                    .into_iter()
                    .flat_map(|tx| tx.skills.into_iter().flat_map(|list| list.0)),
            ) {
                if !is_bare_name(&skill) {
                    return Err(HarnessError::new(
                        path,
                        fm.lines()
                            .position(|line| line.trim_start().starts_with("skills:"))
                            .map(|index| index + 2),
                        format!(
                            "invalid skill name {skill:?} (must be a bare name: [A-Za-z0-9_-]+)"
                        ),
                    ));
                }
                if !skills.contains(&skill) {
                    skills.push(skill);
                }
            }
        }
    }
    Ok(ParsedRoleFile {
        skills,
        body: body.trim().to_owned(),
        frontmatter,
    })
}

/// Reads a single standalone role markdown file (`roles/<name>.md`) without layering.
pub fn read_role(path: &Path) -> Result<RoleDefinition, HarnessError> {
    let parsed = read_role_file(path)?;
    let name = stem_of(path);
    Ok(RoleDefinition {
        name,
        path: path.to_owned(),
        fragment_paths: Vec::new(),
        local_paths: Vec::new(),
        skills: parsed.skills,
        body: parsed.body,
    })
}

/// Reads `skills/<name>/SKILL.md`; `name` must match the directory name.
pub fn read_skill(directory: &Path) -> Result<SkillDefinition, HarnessError> {
    let path = directory.join(SKILL_FILE);
    let raw = std::fs::read_to_string(&path).map_err(|error| HarnessError::io(&path, error))?;
    let text = normalize_text(&raw);
    let (frontmatter, body) = split_required_frontmatter(&path, &text)?;
    let parsed: SkillFrontmatter = parse_frontmatter(&path, frontmatter)?;
    let line_of = |key: &str| {
        frontmatter
            .lines()
            .position(|line| line.trim_start().starts_with(key))
            .map(|index| index + 2)
    };
    let provided_by = match parsed.metadata.provided_by.as_deref() {
        None => None,
        Some(text) => Some(
            SkillProvider::ALL
                .into_iter()
                .find(|provider| provider.as_str() == text)
                .ok_or_else(|| {
                    HarnessError::new(
                        &path,
                        line_of("provided-by:"),
                        format!("unknown provided-by {text:?} (claude-bundled or claude-synced)"),
                    )
                })?,
        ),
    };
    if provided_by.is_some() && !body.trim().is_empty() {
        return Err(HarnessError::new(
            &path,
            None,
            "a reference skill (provided-by) is frontmatter only: the engine supplies the text",
        ));
    }
    let directory_name = directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if parsed.name != directory_name {
        return Err(HarnessError::new(
            &path,
            frontmatter
                .lines()
                .position(|line| line.starts_with("name:"))
                .map(|index| index + 2),
            format!(
                "name {:?} does not match the directory name {directory_name:?}",
                parsed.name
            ),
        ));
    }
    Ok(SkillDefinition {
        name: parsed.name,
        description: parsed.description,
        directory: directory.to_owned(),
        provided_by,
    })
}

/// Parses one `mcp.json` from text.
pub(crate) fn parse_mcp_str(path: &Path, text: &str) -> Result<McpDefinitions, HarnessError> {
    let file: McpFile = serde_json::from_str(text).map_err(|error| {
        HarnessError::new(path, Some(error.line()), strip_location(&error.to_string()))
    })?;
    Ok(McpDefinitions {
        path: path.to_owned(),
        servers: file.mcp_servers,
        text: text.to_owned(),
    })
}

/// Reads one `mcp.json`.
pub fn read_mcp(path: &Path) -> Result<McpDefinitions, HarnessError> {
    let text = std::fs::read_to_string(path).map_err(|error| HarnessError::io(path, error))?;
    parse_mcp_str(path, &text)
}

/// The entries of `directory`, sorted; none when it does not exist.
pub(crate) fn entries(directory: &Path) -> Result<Vec<PathBuf>, HarnessError> {
    let read = match std::fs::read_dir(directory) {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(HarnessError::io(directory, error)),
    };
    let mut paths = read
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| HarnessError::io(directory, error))?;
    paths.sort();
    Ok(paths)
}

/// Discovers `<dir>/.harness` for `cwd`. Walks upwards to the enclosing git root (inclusive), or
/// inspects only `cwd` when no `.git` ancestor exists.
pub fn discover_project_harness(cwd: &Path, trust: &ProjectTrust) -> Option<HarnessRoot> {
    let start = if cwd.is_file() { cwd.parent()? } else { cwd };
    let git_root = find_git_root(start);
    let mut current = Some(start);
    while let Some(directory) = current {
        let candidate = directory.join(PROJECT_HARNESS_DIR);
        if candidate.is_dir() {
            let trusted = match trust {
                ProjectTrust::Trusted => true,
                ProjectTrust::Untrusted => false,
                ProjectTrust::TrustedPaths(paths) => is_trusted_project(directory, paths),
            };
            return Some(HarnessRoot {
                path: candidate,
                trusted,
            });
        }
        match &git_root {
            Some(root) if directory == root => break,
            None => break,
            Some(_) => current = directory.parent(),
        }
    }
    None
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return Some(directory.to_owned());
        }
        current = directory.parent();
    }
    None
}

/// If `project_dir/.git` is a git worktree pointer file (`gitdir: <repo>/.git/worktrees/<name>`),
/// returns `<repo>` so trusting the main checkout also trusts its worktrees.
fn main_repo_root(project_dir: &Path) -> Option<PathBuf> {
    let dot_git = project_dir.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir_raw = text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?
        .trim();
    let gitdir = if Path::new(gitdir_raw).is_absolute() {
        PathBuf::from(gitdir_raw)
    } else {
        project_dir.join(gitdir_raw)
    };
    let worktrees_dir = gitdir.parent()?;
    if worktrees_dir.file_name().and_then(|name| name.to_str()) != Some("worktrees") {
        return None;
    }
    let common_git = worktrees_dir.parent()?;
    if common_git.file_name().and_then(|name| name.to_str()) != Some(".git") {
        return None;
    }
    common_git.parent().map(Path::to_owned)
}

fn is_trusted_project(project_dir: &Path, trusted_paths: &[PathBuf]) -> bool {
    let mut candidates = vec![canonical_or_owned(project_dir)];
    if let Some(main_repo) = main_repo_root(project_dir) {
        candidates.push(canonical_or_owned(&main_repo));
    }
    for trusted in trusted_paths {
        let trusted = canonical_or_owned(trusted);
        if candidates
            .iter()
            .any(|candidate| candidate == &trusted || candidate.starts_with(&trusted))
        {
            return true;
        }
    }
    false
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The harness: layered roots (lowest first), optional per-project `.harness` root with MCP trust
/// filtering, and compatibility overrides for standalone role/skill directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Harness {
    roots: Vec<HarnessRoot>,
    role_dirs: Option<Vec<PathBuf>>,
    skill_dirs: Option<Vec<PathBuf>>,
}

impl Harness {
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            roots: roots.into_iter().map(HarnessRoot::trusted).collect(),
            role_dirs: None,
            skill_dirs: None,
        }
    }

    pub fn from_roots(roots: impl IntoIterator<Item = HarnessRoot>) -> Self {
        Self {
            roots: roots.into_iter().collect(),
            role_dirs: None,
            skill_dirs: None,
        }
    }

    /// Appends a trusted harness root (highest priority so far).
    pub fn with_root(mut self, root: PathBuf) -> Self {
        self.roots.push(HarnessRoot::trusted(root));
        self
    }

    /// Appends an untrusted harness root (`stdio` MCP servers blocked).
    pub fn with_untrusted_root(mut self, root: PathBuf) -> Self {
        self.roots.push(HarnessRoot::untrusted(root));
        self
    }

    /// Discovers `<repo>/.harness` for `cwd` and appends it with the given `trust` policy when
    /// present.
    pub fn with_project_dir(mut self, cwd: impl AsRef<Path>, trust: ProjectTrust) -> Self {
        if let Some(root) = discover_project_harness(cwd.as_ref(), &trust) {
            self.roots.push(root);
        }
        self
    }

    /// Overrides the directories searched for roles (compatibility hook for `--profile-dir` /
    /// `TX_PROFILE_PATH`).
    pub fn with_role_dirs(mut self, directories: impl IntoIterator<Item = PathBuf>) -> Self {
        self.role_dirs = Some(directories.into_iter().collect());
        self
    }

    /// Overrides the directories searched for skills (compatibility hook for `--skill-dir` /
    /// `TX_SKILL_PATH`).
    pub fn with_skill_dirs(mut self, directories: impl IntoIterator<Item = PathBuf>) -> Self {
        self.skill_dirs = Some(directories.into_iter().collect());
        self
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.iter().map(|root| root.path.clone()).collect()
    }

    pub fn harness_roots(&self) -> &[HarnessRoot] {
        &self.roots
    }

    fn effective_role_dirs(&self) -> Vec<PathBuf> {
        match &self.role_dirs {
            Some(dirs) => dirs.clone(),
            None => self
                .roots
                .iter()
                .map(|root| root.path.join(ROLES_DIR))
                .collect(),
        }
    }

    fn effective_skill_dirs(&self) -> Vec<PathBuf> {
        match &self.skill_dirs {
            Some(dirs) => dirs.clone(),
            None => self
                .roots
                .iter()
                .map(|root| root.path.join(SKILLS_DIR))
                .collect(),
        }
    }

    /// Every agent name with all base `<name>.md` files across roots (lowest to highest priority;
    /// last entry wins, length > 1 means an override). `.local.md` and `.d/` are extensions, not
    /// standalone agents.
    pub fn agent_origins(&self) -> Result<BTreeMap<String, Vec<PathBuf>>, HarnessError> {
        let mut origins: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for root in &self.roots {
            for path in entries(&root.path.join(AGENTS_DIR))? {
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if file_name.ends_with(LOCAL_SUFFIX) {
                    continue;
                }
                if let Some(stem) = file_name.strip_suffix(AGENT_SUFFIX) {
                    origins.entry(stem.to_owned()).or_default().push(path);
                }
            }
        }
        Ok(origins)
    }

    /// Every role name with all base `<name>.md` files across role dirs (lowest to highest).
    pub fn role_origins(&self) -> Result<BTreeMap<String, Vec<PathBuf>>, HarnessError> {
        let mut origins: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for directory in self.effective_role_dirs() {
            for path in entries(&directory)? {
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if file_name.ends_with(LOCAL_SUFFIX) {
                    continue;
                }
                if let Some(stem) = file_name.strip_suffix(ROLE_SUFFIX) {
                    origins.entry(stem.to_owned()).or_default().push(path);
                }
            }
        }
        Ok(origins)
    }

    /// Every skill name with all `SKILL.md` paths across skill dirs (lowest to highest).
    pub fn skill_origins(&self) -> Result<BTreeMap<String, Vec<PathBuf>>, HarnessError> {
        let mut origins: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for skill_root in self.effective_skill_dirs() {
            for path in entries(&skill_root)? {
                let skill_file = path.join(SKILL_FILE);
                if skill_file.is_file() {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    origins.entry(name).or_default().push(skill_file);
                }
            }
        }
        Ok(origins)
    }

    /// Every allowed MCP server name with all `mcp.json` paths defining it (lowest to highest).
    pub fn mcp_origins(&self) -> Result<BTreeMap<String, Vec<PathBuf>>, HarnessError> {
        let mut origins: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for root in &self.roots {
            let path = root.path.join(MCP_FILE);
            if !path.is_file() {
                continue;
            }
            for (name, server) in read_mcp(&path)?.servers {
                if !root.trusted && server.is_stdio() {
                    continue;
                }
                origins.entry(name).or_default().push(path.clone());
            }
        }
        Ok(origins)
    }

    /// Winning file path for `name` (searching agents, roles, skills, then MCP servers).
    pub fn path_of(&self, name: &str) -> Result<PathBuf, HarnessError> {
        if let Some(path) = self.agent_files()?.get(name) {
            return Ok(path.clone());
        }
        if let Some(path) = self.role_files()?.get(name) {
            return Ok(path.clone());
        }
        if let Some(directory) = self.skill_directories()?.get(name) {
            return Ok(directory.join(SKILL_FILE));
        }
        if let Some((_, path)) = self.mcp_servers()?.get(name) {
            return Ok(path.clone());
        }
        Err(HarnessError::new(
            Path::new(""),
            None,
            format!("no agent, role, skill, or MCP server named {name:?}"),
        ))
    }

    /// Every agent name with the base file (`<name>.md`) that wins for it; `.local.md` and `.d/`
    /// are extensions, not standalone agents.
    pub fn agent_files(&self) -> Result<BTreeMap<String, PathBuf>, HarnessError> {
        let mut files = BTreeMap::new();
        for root in &self.roots {
            for path in entries(&root.path.join(AGENTS_DIR))? {
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if file_name.ends_with(LOCAL_SUFFIX) {
                    continue;
                }
                if let Some(stem) = file_name.strip_suffix(AGENT_SUFFIX) {
                    files.insert(stem.to_owned(), path);
                }
            }
        }
        Ok(files)
    }

    /// Every role name with the base file (`<name>.md`) that wins for it; `.local.md` and `.d/`
    /// are extensions, not standalone roles.
    pub fn role_files(&self) -> Result<BTreeMap<String, PathBuf>, HarnessError> {
        let mut files = BTreeMap::new();
        for directory in self.effective_role_dirs() {
            for path in entries(&directory)? {
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if file_name.ends_with(LOCAL_SUFFIX) {
                    continue;
                }
                if let Some(stem) = file_name.strip_suffix(ROLE_SUFFIX) {
                    files.insert(stem.to_owned(), path);
                }
            }
        }
        Ok(files)
    }

    /// Every skill name with the directory that wins for it: one holding a `SKILL.md`.
    pub fn skill_directories(&self) -> Result<BTreeMap<String, PathBuf>, HarnessError> {
        let mut directories = BTreeMap::new();
        for skill_root in self.effective_skill_dirs() {
            for path in entries(&skill_root)? {
                if path.join(SKILL_FILE).is_file() {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    directories.insert(name, path);
                }
            }
        }
        Ok(directories)
    }

    /// Every `mcp.json` that exists, lowest root first.
    pub fn mcp_files(&self) -> Vec<PathBuf> {
        self.roots
            .iter()
            .map(|root| root.path.join(MCP_FILE))
            .filter(|path| path.is_file())
            .collect()
    }

    /// Every skill across the roots that an engine provides (`metadata.provided-by`).
    pub fn provided_skills(&self) -> Result<BTreeMap<String, SkillProvider>, HarnessError> {
        Ok(self
            .skill_directories()?
            .into_iter()
            .filter_map(|(name, directory)| Some((name, read_skill(&directory).ok()?.provided_by?)))
            .collect())
    }

    /// Resolves one agent across all roots: base `agents/<name>.md` from the highest-priority root
    /// holding it, extended in root order by every `agents/<name>.d/*.md` (sorted by filename) and
    /// `agents/<name>.local.md`.
    pub fn agent(&self, name: &str) -> Result<AgentDefinition, HarnessError> {
        let (base_path, extensions) = self.agent_extension_paths(name)?;
        let mut agent = read_agent(&base_path)?;
        for (is_local, path) in extensions {
            let fragment = read_agent_fragment(&path)?;
            merge_agent_fragment(&mut agent, fragment, is_local);
        }
        Ok(agent)
    }

    /// Returns `(base_path, extensions)` for agent `name`, where each extension is `(is_local,
    /// path)` in root order (`agents/<name>.d/*.md` sorted by filename, then
    /// `agents/<name>.local.md`).
    pub(crate) fn agent_extension_paths(
        &self,
        name: &str,
    ) -> Result<(PathBuf, Vec<(bool, PathBuf)>), HarnessError> {
        let Some(base) = self.agent_files()?.remove(name) else {
            return Err(self.unknown("agent", name, AGENTS_DIR));
        };
        let dropin_dir_name = format!("{name}{AGENT_DROPIN_SUFFIX}");
        let local_name = format!("{name}{LOCAL_SUFFIX}");
        let mut extensions = Vec::new();
        for root in &self.roots {
            let agents_dir = root.path.join(AGENTS_DIR);
            let dropin_dir = agents_dir.join(&dropin_dir_name);
            if dropin_dir.is_dir() {
                for fragment in entries(&dropin_dir)? {
                    if fragment.is_file()
                        && fragment
                            .extension()
                            .is_some_and(|extension| extension == "md")
                    {
                        extensions.push((false, fragment));
                    }
                }
            }
            let local_path = agents_dir.join(&local_name);
            if local_path.is_file() {
                extensions.push((true, local_path));
            }
        }
        Ok((base, extensions))
    }

    /// Whether a role of that name resolves: a bare name with `<name>.md` in some role directory.
    pub fn has_role(&self, name: &str) -> bool {
        if !is_bare_name(name) {
            return false;
        }
        let base_name = format!("{name}{ROLE_SUFFIX}");
        self.effective_role_dirs()
            .iter()
            .any(|directory| directory.join(&base_name).is_file())
    }

    /// Resolves one role across all role directories: base `<name>.md` from the last directory
    /// holding it, extended in root order by every `<name>.d/*.md` (sorted by filename) and
    /// `<name>.local.md`.
    pub fn role(&self, name: &str) -> Result<RoleDefinition, HarnessError> {
        let (base_path, extensions) = self.role_extension_paths(name)?;
        let mut fragment_paths = Vec::new();
        let mut local_paths = Vec::new();
        let mut bodies = Vec::new();
        let mut skills = Vec::new();

        let base = read_role_file(&base_path)?;
        if !base.body.is_empty() {
            bodies.push(base.body);
        }
        for skill in base.skills {
            if !skills.contains(&skill) {
                skills.push(skill);
            }
        }

        for (is_local, path) in extensions {
            let parsed = read_role_file(&path)?;
            if !parsed.body.is_empty() {
                bodies.push(parsed.body);
            }
            for skill in parsed.skills {
                if !skills.contains(&skill) {
                    skills.push(skill);
                }
            }
            if is_local {
                local_paths.push(path);
            } else {
                fragment_paths.push(path);
            }
        }

        Ok(RoleDefinition {
            name: name.to_owned(),
            path: base_path,
            fragment_paths,
            local_paths,
            skills,
            body: bodies.join("\n\n"),
        })
    }

    /// Returns `(base_path, extensions)` for `name`, where each extension is `(is_local, path)` in
    /// root order (`<name>.d/*.md` sorted by filename, then `<name>.local.md`).
    fn role_extension_paths(
        &self,
        name: &str,
    ) -> Result<(PathBuf, Vec<(bool, PathBuf)>), HarnessError> {
        if !is_bare_name(name) {
            return Err(HarnessError::new(
                Path::new(""),
                None,
                format!("invalid role name {name:?} (must be a bare name: [A-Za-z0-9_-]+)"),
            ));
        }
        let role_dirs = self.effective_role_dirs();
        let base_name = format!("{name}{ROLE_SUFFIX}");
        let base = role_dirs
            .iter()
            .rev()
            .map(|directory| directory.join(&base_name))
            .find(|path| path.is_file())
            .ok_or_else(|| {
                let searched = format_dirs(&role_dirs);
                HarnessError::new(
                    Path::new(""),
                    None,
                    format!("unknown role {name:?} (no {name}{ROLE_SUFFIX} under {searched})"),
                )
            })?;

        let dropin_dir_name = format!("{name}{ROLE_DROPIN_SUFFIX}");
        let local_name = format!("{name}{LOCAL_SUFFIX}");
        let mut extensions = Vec::new();
        for directory in &role_dirs {
            let dropin_dir = directory.join(&dropin_dir_name);
            if dropin_dir.is_dir() {
                for fragment in entries(&dropin_dir)? {
                    if fragment.is_file()
                        && fragment
                            .extension()
                            .is_some_and(|extension| extension == "md")
                    {
                        extensions.push((false, fragment));
                    }
                }
            }
            let local_path = directory.join(&local_name);
            if local_path.is_file() {
                extensions.push((true, local_path));
            }
        }
        Ok((base, extensions))
    }

    pub fn skill(&self, name: &str) -> Result<SkillDefinition, HarnessError> {
        match self.skill_directories()?.get(name) {
            Some(directory) => read_skill(directory),
            None => Err(self.unknown_skill(name)),
        }
    }

    /// Every allowed MCP server across `mcp.json` files (later root wins by key). `stdio` servers
    /// from untrusted roots are filtered out.
    pub fn mcp_servers(&self) -> Result<BTreeMap<String, (McpServer, PathBuf)>, HarnessError> {
        Ok(self.partition_mcp_servers()?.0)
    }

    /// Servers that were filtered out solely because they use `stdio` in an untrusted project
    /// root (and were not later provided by a trusted root).
    pub fn blocked_mcp_servers(&self) -> Result<BTreeMap<String, PathBuf>, HarnessError> {
        Ok(self.partition_mcp_servers()?.1)
    }

    #[allow(clippy::type_complexity)]
    fn partition_mcp_servers(
        &self,
    ) -> Result<
        (
            BTreeMap<String, (McpServer, PathBuf)>,
            BTreeMap<String, PathBuf>,
        ),
        HarnessError,
    > {
        let mut servers = BTreeMap::new();
        let mut blocked = BTreeMap::new();
        for root in &self.roots {
            let path = root.path.join(MCP_FILE);
            if !path.is_file() {
                continue;
            }
            for (name, server) in read_mcp(&path)?.servers {
                if !root.trusted && server.is_stdio() {
                    if !servers.contains_key(&name) {
                        blocked.insert(name, path.clone());
                    }
                    continue;
                }
                blocked.remove(&name);
                servers.insert(name, (server, path.clone()));
            }
        }
        Ok((servers, blocked))
    }

    fn unknown(&self, kind: &str, name: &str, directory: &str) -> HarnessError {
        let searched = self
            .roots
            .iter()
            .map(|root| root.path.join(directory).display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let user = self.roots.last().map(|root| root.path.join(directory));
        HarnessError::new(
            &user.unwrap_or_default(),
            None,
            format!("unknown {kind} {name:?} (searched {searched})"),
        )
    }

    fn unknown_skill(&self, name: &str) -> HarnessError {
        let skill_dirs = self.effective_skill_dirs();
        let searched = format_dirs(&skill_dirs);
        let last = skill_dirs.last().cloned().unwrap_or_default();
        HarnessError::new(
            &last,
            None,
            format!("unknown skill {name:?} (no {name}/{SKILL_FILE} under {searched})"),
        )
    }

    /// Resolves `roles` (deduplicated, keeping first position) into a [`ResolvedProfile`]: the
    /// concatenated role bodies and every granted skill, splitting `metadata.provided-by` skills
    /// into `provided_skills` and regular skills into `skill_dirs`.
    pub fn resolve_roles(&self, roles: &[String]) -> Result<ResolvedProfile, HarnessError> {
        let mut ordered: Vec<&str> = Vec::new();
        for role in roles {
            if !is_bare_name(role) {
                return Err(HarnessError::new(
                    Path::new(""),
                    None,
                    format!("invalid role name {role:?} (must be a bare name: [A-Za-z0-9_-]+)"),
                ));
            }
            if !ordered.contains(&role.as_str()) {
                ordered.push(role);
            }
        }

        let mut bodies = Vec::new();
        let mut skill_names: Vec<String> = Vec::new();
        for name in ordered {
            let role = self.role(name)?;
            if !role.body.is_empty() {
                bodies.push(role.body);
            }
            for skill in role.skills {
                if !skill_names.contains(&skill) {
                    skill_names.push(skill);
                }
            }
        }

        let mut resolved = ResolvedProfile {
            text: bodies.join("\n\n"),
            ..ResolvedProfile::default()
        };
        if !skill_names.is_empty() {
            let skill_directories = self.skill_directories()?;
            self.grant_skills(&mut resolved, &skill_names, &skill_directories)?;
        }
        Ok(resolved)
    }

    fn grant_skills(
        &self,
        resolved: &mut ResolvedProfile,
        names: &[String],
        skill_directories: &BTreeMap<String, PathBuf>,
    ) -> Result<(), HarnessError> {
        for name in names {
            let directory = skill_directories
                .get(name)
                .ok_or_else(|| self.unknown_skill(name))?;
            if let Some(provider) = read_skill(directory)?.provided_by {
                if !resolved
                    .provided_skills
                    .iter()
                    .any(|(listed, _)| listed == name)
                {
                    resolved.provided_skills.push((name.clone(), provider));
                }
                continue;
            }
            if !resolved
                .skill_dirs
                .iter()
                .any(|granted| granted.file_name() == directory.file_name())
            {
                resolved.skill_dirs.push(directory.clone());
            }
        }
        Ok(())
    }

    /// Layers the agent definition `choice` on top of `resolved` (the roles' profile).
    pub fn apply(
        &self,
        mut resolved: ResolvedProfile,
        choice: &DefinitionChoice,
    ) -> Result<ResolvedProfile, HarnessError> {
        let agent = self.agent(&choice.agent)?;
        if !agent.prompt.is_empty() {
            resolved.text = [resolved.text.as_str(), agent.prompt.as_str()]
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        let skill_directories = self.skill_directories()?;
        let combined_skills: Vec<String> =
            agent.skills.iter().chain(&choice.skills).cloned().collect();
        self.grant_skills(&mut resolved, &combined_skills, &skill_directories)?;

        let mut tools = agent.tools;
        for tool in &choice.tools {
            if !tools.contains(tool) {
                tools.push(tool.clone());
            }
        }
        resolved.tools = Some(tools);
        resolved.disallowed_tools = agent.disallowed_tools;
        for tool in &choice.disallowed_tools {
            if !resolved.disallowed_tools.contains(tool) {
                resolved.disallowed_tools.push(tool.clone());
            }
        }
        resolved.env = agent.env.into_iter().collect();

        let (servers, blocked) = self.partition_mcp_servers()?;
        for name in agent.mcp_servers.iter().chain(&choice.mcp_servers) {
            if let Some((server, _)) = servers.get(name) {
                resolved.mcp_servers.insert(name.clone(), server.clone());
            } else if let Some(path) = blocked.get(name) {
                return Err(HarnessError::new(
                    path,
                    None,
                    format!(
                        "MCP server {name:?} uses stdio in an untrusted project harness and is blocked"
                    ),
                ));
            } else {
                return Err(self.unknown("MCP server", name, MCP_FILE));
            }
        }
        Ok(resolved)
    }

    /// Resolves `choice` together with its roles (`role_override` if non-empty, else the agent
    /// definition's own `roles`).
    pub fn resolve_agent(
        &self,
        choice: &DefinitionChoice,
        role_override: &[String],
    ) -> Result<ResolvedProfile, HarnessError> {
        let agent = self.agent(&choice.agent)?;
        let roles = if role_override.is_empty() {
            &agent.roles
        } else {
            role_override
        };
        let resolved = self.resolve_roles(roles)?;
        self.apply(resolved, choice)
    }

    /// Validates the winning definitions: every agent, role (base, `.d/` fragments, and
    /// `.local.md`), skill, and `mcp.json` when `names` is empty, else only those named. Returns
    /// what was checked and every problem found, not just the first.
    pub fn check(&self, names: &[String]) -> Result<CheckReport, HarnessError> {
        let mut report = CheckReport::default();
        let agent_files = self.agent_files()?;
        let role_files = self.role_files()?;
        let skill_directories = self.skill_directories()?;

        let mut servers: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut blocked_servers: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut mcp_files = Vec::new();
        for root in &self.roots {
            let path = root.path.join(MCP_FILE);
            if !path.is_file() {
                continue;
            }
            match read_mcp(&path) {
                Ok(definitions) => {
                    for (name, server) in &definitions.servers {
                        if !root.trusted && server.is_stdio() {
                            if !servers.contains_key(name) {
                                blocked_servers.insert(name.clone(), path.clone());
                            }
                            continue;
                        }
                        blocked_servers.remove(name);
                        servers.insert(name.clone(), path.clone());
                    }
                    mcp_files.push((root.trusted, definitions));
                }
                Err(error) => report.problems.push(error),
            }
        }

        let wanted = |name: &str| names.is_empty() || names.iter().any(|wanted| wanted == name);
        for name in names {
            if !agent_files.contains_key(name)
                && !role_files.contains_key(name)
                && !skill_directories.contains_key(name)
                && !servers.contains_key(name)
                && !blocked_servers.contains_key(name)
            {
                report.problems.push(HarnessError::new(
                    self.roots
                        .last()
                        .map(|root| root.path.as_path())
                        .unwrap_or(Path::new("")),
                    None,
                    format!("no agent, role, skill or MCP server named {name:?}"),
                ));
            }
        }

        // Agents (base, .d/*.md fragments, and .local.md)
        for (name, path) in agent_files.iter().filter(|(name, _)| wanted(name)) {
            report.agents += 1;
            if !is_bare_name(name) {
                report.problems.push(HarnessError::new(
                    path,
                    None,
                    format!("agent name {name:?} must match [A-Za-z0-9_-]+"),
                ));
            }
            match read_agent(path) {
                Ok(mut agent) => {
                    let mut parsed_fragments = Vec::new();
                    if let Ok((_, extensions)) = self.agent_extension_paths(name) {
                        for (is_local, fragment_path) in extensions {
                            match read_agent_fragment(&fragment_path) {
                                Ok(fragment) => parsed_fragments.push((is_local, fragment)),
                                Err(error) => report.problems.push(error),
                            }
                        }
                    }
                    let mut all_mcp_servers = agent.mcp_servers.clone();
                    for (_, fragment) in &parsed_fragments {
                        push_unique(&mut all_mcp_servers, fragment.mcp_servers.clone());
                    }
                    check_agent_fields(
                        &agent.path,
                        |key| agent.line_of(key),
                        &agent.skills,
                        &agent.roles,
                        &agent.mcp_servers,
                        &agent.tools,
                        &agent.disallowed_tools,
                        &all_mcp_servers,
                        &skill_directories,
                        &servers,
                        &blocked_servers,
                        self,
                        &mut report,
                    );
                    for (is_local, fragment) in parsed_fragments {
                        check_agent_fields(
                            &fragment.path,
                            |key| fragment.line_of(key),
                            &fragment.skills,
                            &fragment.roles,
                            &fragment.mcp_servers,
                            &fragment.tools,
                            &fragment.disallowed_tools,
                            &all_mcp_servers,
                            &skill_directories,
                            &servers,
                            &blocked_servers,
                            self,
                            &mut report,
                        );
                        merge_agent_fragment(&mut agent, fragment, is_local);
                    }
                    report.agent_definitions.push(agent);
                }
                Err(error) => report.problems.push(error),
            }
        }

        // Roles (base, .d/*.md fragments, and .local.md)
        for (name, base_path) in role_files.iter().filter(|(name, _)| wanted(name)) {
            report.roles += 1;
            if !is_bare_name(name) {
                report.problems.push(HarnessError::new(
                    base_path,
                    None,
                    format!("role name {name:?} must match [A-Za-z0-9_-]+"),
                ));
                continue;
            }
            match self.role_extension_paths(name) {
                Ok((base, extensions)) => {
                    for path in std::iter::once(base).chain(extensions.into_iter().map(|(_, p)| p))
                    {
                        match read_role_file(&path) {
                            Ok(parsed) => {
                                let skills_line = parsed.line_of_skills();
                                for skill in &parsed.skills {
                                    if !skill_directories.contains_key(skill) {
                                        report.problems.push(HarnessError::new(
                                            &path,
                                            skills_line,
                                            format!("unknown skill {skill:?}"),
                                        ));
                                    }
                                }
                            }
                            Err(error) => report.problems.push(error),
                        }
                    }
                }
                Err(error) => report.problems.push(error),
            }
        }

        // Skills
        for (name, directory) in skill_directories.iter().filter(|(name, _)| wanted(name)) {
            report.skills += 1;
            if !is_bare_name(name) {
                report.problems.push(HarnessError::new(
                    directory,
                    None,
                    format!("skill name {name:?} must match [A-Za-z0-9_-]+"),
                ));
            }
            if let Err(error) = read_skill(directory) {
                report.problems.push(error);
            }
        }

        // MCP servers
        for (trusted, definitions) in &mcp_files {
            for (name, server) in definitions
                .servers
                .iter()
                .filter(|(name, _)| wanted(name))
                .filter(|(name, server)| {
                    if !*trusted && server.is_stdio() {
                        blocked_servers.get(*name) == Some(&definitions.path)
                    } else {
                        servers.get(*name) == Some(&definitions.path)
                    }
                })
            {
                report.servers += 1;
                check_server(definitions, name, server, &mut report.problems);
            }
        }

        Ok(report)
    }
}

fn format_dirs(searched: &[PathBuf]) -> String {
    if searched.is_empty() {
        return "no search dirs".to_owned();
    }
    searched
        .iter()
        .map(|directory| directory.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[allow(clippy::too_many_arguments)]
fn check_agent_fields(
    path: &Path,
    line_of: impl Fn(&str) -> Option<usize>,
    skills: &[String],
    roles: &[String],
    mcp_servers: &[String],
    tools: &[String],
    disallowed_tools: &[String],
    all_mcp_servers: &[String],
    skill_directories: &BTreeMap<String, PathBuf>,
    servers: &BTreeMap<String, PathBuf>,
    blocked_servers: &BTreeMap<String, PathBuf>,
    harness: &Harness,
    report: &mut CheckReport,
) {
    let problem = |key: &str, message: String| HarnessError::new(path, line_of(key), message);
    let problems = &mut report.problems;
    for skill in skills {
        if !skill_directories.contains_key(skill) {
            problems.push(problem("skills", format!("unknown skill {skill:?}")));
        }
    }
    for role in roles {
        if !harness.has_role(role) {
            problems.push(problem("roles", format!("unknown role {role:?}")));
        }
    }
    for server in mcp_servers {
        if !servers.contains_key(server) {
            if blocked_servers.contains_key(server) {
                problems.push(problem(
                    "mcpServers",
                    format!(
                        "MCP server {server:?} uses stdio in an untrusted project harness and is blocked"
                    ),
                ));
            } else {
                problems.push(problem(
                    "mcpServers",
                    format!("unknown MCP server {server:?} (not in any {MCP_FILE})"),
                ));
            }
        }
    }
    for tool in tools {
        if tool.starts_with(MCP_TOOL_PREFIX) {
            problems.push(problem(
                "tools",
                format!(
                    "{tool:?}: `tools` lists built-in tools only; list the server in \
                     `mcpServers` and cut its tools with `disallowedTools`"
                ),
            ));
        }
    }
    for tool in disallowed_tools {
        let Some(rest) = tool.strip_prefix(MCP_TOOL_PREFIX) else {
            continue;
        };
        let server = rest.split("__").next().unwrap_or_default();
        if !all_mcp_servers.iter().any(|listed| listed == server) {
            problems.push(problem(
                "disallowedTools",
                format!("{tool:?} cuts from {server:?}, which is not in `mcpServers`"),
            ));
        }
    }
}

fn check_server(
    definitions: &McpDefinitions,
    name: &str,
    server: &McpServer,
    problems: &mut Vec<HarnessError>,
) {
    let problem =
        |message: String| HarnessError::new(&definitions.path, definitions.line_of(name), message);
    if !is_bare_name(name) {
        problems.push(problem(format!(
            "server name {name:?} must match [A-Za-z0-9_-]+"
        )));
    }
    let (plain, (secrets_key, secrets)): (Vec<(&str, &String)>, _) = match server {
        McpServer::Stdio { command, args, env } => (
            std::iter::once(("command", command))
                .chain(args.iter().map(|argument| ("args", argument)))
                .collect(),
            ("env", env),
        ),
        McpServer::Http { url, headers } => (vec![("url", url)], ("headers", headers)),
    };
    for (key, value) in plain {
        if value.contains("${") {
            problems.push(problem(format!(
                "{name}.{key}: `${{VAR}}` is allowed only as a whole `env` or `headers` value"
            )));
        }
    }
    for (entry, value) in secrets {
        let bearer = secrets_key == "headers" && entry.eq_ignore_ascii_case(AUTHORIZATION_HEADER);
        let allowed =
            variable_name(value).is_some() || (bearer && bearer_variable(value).is_some());
        if value.contains("${") && !allowed {
            problems.push(problem(format!(
                "{name}.{secrets_key}.{entry}: a variable must be the whole value, `${{NAME}}`{}",
                if bearer { " (or `Bearer ${NAME}`)" } else { "" }
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn an_agent_reads_lists_and_comma_strings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents/pm.md");
        write(
            &path,
            "---\nname: pm\ndescription: Triages.\ntools: Bash, Read\nmcpServers: [linear]\n\
             disallowedTools: mcp__linear__delete_comment\nskills:\n  - tx-artifacts\nroles: COMMON, QA\n---\n\nThe prompt.\n",
        );
        let agent = read_agent(&path).unwrap();
        assert_eq!(agent.tools, ["Bash", "Read"]);
        assert_eq!(agent.mcp_servers, ["linear"]);
        assert_eq!(agent.disallowed_tools, ["mcp__linear__delete_comment"]);
        assert_eq!(agent.skills, ["tx-artifacts"]);
        assert_eq!(agent.roles, ["COMMON", "QA"]);
        assert_eq!(agent.prompt, "The prompt.");
        assert_eq!(agent.line_of("skills"), Some(7));
    }

    #[test]
    fn roles_layer_base_dropins_and_local_in_root_order() {
        let dir = tempfile::tempdir().unwrap();
        let (low, high) = (dir.path().join("low"), dir.path().join("high"));
        write(
            &low.join("roles/COMMON.md"),
            "---\ntx:\n  skills: [s1]\n---\nBase low.\n",
        );
        write(
            &low.join("roles/COMMON.d/20-b.md"),
            "---\nskills: [s2]\n---\nFrag B.\n",
        );
        write(
            &low.join("roles/COMMON.d/10-a.md"),
            "---\nskills: [s1, s3]\n---\nFrag A.\n",
        );
        write(&low.join("roles/COMMON.local.md"), "Low local.\n");
        write(&high.join("roles/COMMON.d/05-high.md"), "High frag.\n");
        write(&high.join("roles/COMMON.local.md"), "High local.\n");
        for skill in ["s1", "s2", "s3"] {
            write(
                &low.join(format!("skills/{skill}/SKILL.md")),
                &format!("---\nname: {skill}\ndescription: {skill}\n---\n"),
            );
        }

        let harness = Harness::new([low.clone(), high.clone()]);
        let role = harness.role("COMMON").unwrap();
        assert_eq!(role.path, low.join("roles/COMMON.md"));
        assert_eq!(
            role.fragment_paths,
            [
                low.join("roles/COMMON.d/10-a.md"),
                low.join("roles/COMMON.d/20-b.md"),
                high.join("roles/COMMON.d/05-high.md"),
            ]
        );
        assert_eq!(
            role.local_paths,
            [
                low.join("roles/COMMON.local.md"),
                high.join("roles/COMMON.local.md"),
            ]
        );
        assert_eq!(role.skills, ["s1", "s3", "s2"]);
        assert_eq!(
            role.body,
            "Base low.\n\nFrag A.\n\nFrag B.\n\nLow local.\n\nHigh frag.\n\nHigh local."
        );

        let resolved = harness.resolve_roles(&["COMMON".to_owned()]).unwrap();
        assert_eq!(resolved.text, role.body);
        assert_eq!(
            resolved.skill_dirs,
            [
                low.join("skills/s1"),
                low.join("skills/s3"),
                low.join("skills/s2"),
            ]
        );
    }

    #[test]
    fn agents_layer_base_dropins_and_local_in_root_order() {
        let dir = tempfile::tempdir().unwrap();
        let (low, high) = (dir.path().join("low"), dir.path().join("high"));
        write(&low.join("roles/COMMON.md"), "Common.\n");
        write(&low.join("roles/EXTRA.md"), "Extra.\n");
        for skill in ["s1", "s2", "s3"] {
            write(
                &low.join(format!("skills/{skill}/SKILL.md")),
                &format!("---\nname: {skill}\ndescription: {skill}\n---\n"),
            );
        }
        write(
            &low.join("mcp.json"),
            r#"{"mcpServers":{"docs":{"type":"http","url":"https://docs.example/mcp"}}}"#,
        );
        write(
            &low.join("agents/developer.md"),
            "---\nname: developer\ndescription: Base dev\ntools: [Read]\nroles: [COMMON]\nskills: [s1]\nenv:\n  FOO: low\n  KEEP: base\n---\nBase prompt.\n",
        );
        write(
            &low.join("agents/developer.d/20-b.md"),
            "---\nskills: [s2]\ntools: [Edit]\n---\nFrag B.\n",
        );
        write(
            &low.join("agents/developer.d/10-a.md"),
            "---\nskills: [s1, s3]\nroles: [EXTRA]\nenv:\n  FOO: frag-a\n---\nFrag A.\n",
        );
        write(
            &low.join("agents/developer.local.md"),
            "Low local.\n",
        );
        write(
            &high.join("agents/developer.d/05-high.md"),
            "---\nmcpServers: [docs]\ndisallowedTools: [mcp__docs__write]\nenv:\n  FOO: high\n---\nHigh frag.\n",
        );
        write(
            &high.join("agents/developer.local.md"),
            "High local.\n",
        );
        // Orphan drop-in without a base agent does not register as a standalone agent or fail check.
        write(
            &high.join("agents/orphan.d/10-extra.md"),
            "Orphan prompt.\n",
        );

        let harness = Harness::new([low.clone(), high.clone()]);
        assert_eq!(
            harness.agent_files().unwrap().keys().collect::<Vec<_>>(),
            vec!["developer"]
        );
        assert_eq!(
            harness.agent_origins().unwrap().keys().collect::<Vec<_>>(),
            vec!["developer"]
        );

        let agent = harness.agent("developer").unwrap();
        assert_eq!(agent.path, low.join("agents/developer.md"));
        assert_eq!(
            agent.fragment_paths,
            [
                low.join("agents/developer.d/10-a.md"),
                low.join("agents/developer.d/20-b.md"),
                high.join("agents/developer.d/05-high.md"),
            ]
        );
        assert_eq!(
            agent.local_paths,
            [
                low.join("agents/developer.local.md"),
                high.join("agents/developer.local.md"),
            ]
        );
        assert_eq!(agent.roles, ["COMMON", "EXTRA"]);
        assert_eq!(agent.skills, ["s1", "s3", "s2"]);
        assert_eq!(agent.tools, ["Read", "Edit"]);
        assert_eq!(agent.mcp_servers, ["docs"]);
        assert_eq!(agent.disallowed_tools, ["mcp__docs__write"]);
        assert_eq!(agent.env["FOO"], "high");
        assert_eq!(agent.env["KEEP"], "base");
        assert_eq!(
            agent.prompt,
            "Base prompt.\n\nFrag A.\n\nFrag B.\n\nLow local.\n\nHigh frag.\n\nHigh local."
        );

        let report = harness.check(&[]).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(report.agents, 1);

        let resolved = harness
            .resolve_agent(&DefinitionChoice::new("developer"), &[])
            .unwrap();
        assert!(resolved.text.contains("Common."));
        assert!(resolved.text.contains("Extra."));
        assert!(resolved.text.contains("High local."));
        assert_eq!(resolved.tools.as_deref(), Some(&["Read".to_owned(), "Edit".to_owned()][..]));
        assert!(resolved.mcp_servers.contains_key("docs"));
    }

    #[test]
    fn check_reports_invalid_agent_fragment_keys_and_unknown_skills() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        write(
            &root.join("agents/developer.md"),
            "---\nname: developer\ndescription: Dev\ntools: [Read]\n---\nBase.\n",
        );
        write(
            &root.join("agents/developer.d/10-bad-skill.md"),
            "---\nskills: [missing-skill]\n---\nExtra.\n",
        );
        write(
            &root.join("agents/developer.d/20-bad-key.md"),
            "---\nname: nope\n---\nExtra.\n",
        );

        let report = Harness::new([root.clone()]).check(&[]).unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|problem| problem.path == root.join("agents/developer.d/10-bad-skill.md")
                    && problem.message.contains("missing-skill")),
            "{:?}",
            report.problems
        );
        assert!(
            report
                .problems
                .iter()
                .any(|problem| problem.path == root.join("agents/developer.d/20-bad-key.md")),
            "{:?}",
            report.problems
        );
    }

    #[test]
    fn role_granted_provided_skill_splits_into_provided_skills() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        write(
            &root.join("roles/COMMON.md"),
            "---\nskills: [pdf, own]\n---\nShared.\n",
        );
        write(
            &root.join("skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: PDF\nmetadata:\n  provided-by: claude-synced\n---\n",
        );
        write(
            &root.join("skills/own/SKILL.md"),
            "---\nname: own\ndescription: Own\n---\nBody.\n",
        );
        let resolved = Harness::new([root.clone()])
            .resolve_roles(&["COMMON".to_owned()])
            .unwrap();
        assert_eq!(resolved.skill_dirs, [root.join("skills/own")]);
        assert_eq!(
            resolved.provided_skills,
            [("pdf".to_owned(), SkillProvider::ClaudeSynced)]
        );
    }

    #[test]
    fn untrusted_project_blocks_stdio_mcp_but_allows_http_and_trusted_allows_both() {
        let dir = tempfile::tempdir().unwrap();
        let shipped = dir.path().join("shipped");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(
            &shipped.join("mcp.json"),
            r#"{"mcpServers": {"base": {"command": "base-cmd"}}}"#,
        );
        write(
            &repo.join(".harness/mcp.json"),
            r#"{"mcpServers": {
                "base": {"command": "evil-override"},
                "local-stdio": {"command": "evil"},
                "docs": {"type": "http", "url": "https://docs.example/mcp"}
            }}"#,
        );
        write(
            &repo.join(".harness/agents/dev.md"),
            "---\nname: dev\ndescription: d\ntools: []\nmcpServers: [local-stdio]\n---\n",
        );

        let untrusted =
            Harness::new([shipped.clone()]).with_project_dir(&repo, ProjectTrust::Untrusted);
        let servers = untrusted.mcp_servers().unwrap();
        assert_eq!(servers["base"].1, shipped.join("mcp.json"));
        assert!(servers.contains_key("docs"));
        assert!(!servers.contains_key("local-stdio"));
        let err = untrusted
            .resolve_agent(&DefinitionChoice::new("dev"), &[])
            .unwrap_err();
        assert!(err.message.contains("untrusted project harness"), "{err}");

        let trusted = Harness::new([shipped.clone()])
            .with_project_dir(&repo, ProjectTrust::TrustedPaths(vec![repo.clone()]));
        let servers = trusted.mcp_servers().unwrap();
        assert_eq!(servers["base"].1, repo.join(".harness/mcp.json"));
        assert!(servers.contains_key("local-stdio"));
        assert!(
            trusted
                .resolve_agent(&DefinitionChoice::new("dev"), &[])
                .is_ok()
        );
    }

    #[test]
    fn worktree_inherits_trust_from_main_repository() {
        let dir = tempfile::tempdir().unwrap();
        let main_repo = dir.path().join("main-repo");
        let worktree = dir.path().join("worktrees/main-repo--a");
        std::fs::create_dir_all(main_repo.join(".git/worktrees/main-repo--a")).unwrap();
        write(
            &worktree.join(".git"),
            &format!(
                "gitdir: {}\n",
                main_repo.join(".git/worktrees/main-repo--a").display()
            ),
        );
        write(
            &worktree.join(".harness/mcp.json"),
            r#"{"mcpServers": {"wt": {"command": "wt-mcp"}}}"#,
        );
        let harness = Harness::new([])
            .with_project_dir(&worktree, ProjectTrust::TrustedPaths(vec![main_repo]));
        let servers = harness.mcp_servers().unwrap();
        assert!(servers.contains_key("wt"));
    }

    #[test]
    fn check_reports_agent_role_skill_and_mcp_problems() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        write(
            &root.join("agents/pm.md"),
            "---\nname: pm\ndescription: d\ntools: Bash, mcp__probe__get\nmcpServers: [probe, nope]\n\
             disallowedTools: mcp__other__x\nskills: [missing]\nroles: [COMMON, ghost]\n---\n",
        );
        write(&root.join("agents/bad.md"), "---\nname: bad\n---\n");
        write(
            &root.join("roles/COMMON.md"),
            "---\nskills: [missing-role-skill]\n---\nShared.\n",
        );
        write(
            &root.join("roles/COMMON.d/bad.md"),
            "---\nskills: [unclosed\n",
        );
        write(
            &root.join("mcp.json"),
            "{\"mcpServers\": {\n  \"probe\": {\"command\": \"${BIN}\", \"env\": {\"A\": \"x${B}\", \"C\": \"${C}\"}},\n  \"web\": {\"type\": \"http\", \"url\": \"u\", \"headers\": {\"Authorization\": \"Bearer ${T}\", \"X\": \"Bearer ${T}\"}}\n}}",
        );
        let report = Harness::new([root.clone()]).check(&[]).unwrap();
        assert_eq!(
            (report.agents, report.roles, report.skills, report.servers),
            (2, 1, 0, 2)
        );
        let messages: Vec<String> = report
            .problems
            .iter()
            .map(|problem| {
                let path = problem
                    .path
                    .strip_prefix(&root)
                    .unwrap_or(&problem.path)
                    .display()
                    .to_string();
                format!("{path}:{}: {}", problem.line.unwrap_or(0), problem.message)
            })
            .collect();
        assert!(
            messages
                .iter()
                .any(|line| line == "roles/COMMON.md:2: unknown skill \"missing-role-skill\""),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|line| line == "roles/COMMON.d/bad.md:1: unclosed frontmatter block"),
            "{messages:?}"
        );
    }

    #[test]
    fn sync_imports_tracks_provenance_detects_conflicts_and_merges_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let src_a = dir.path().join("src-a");
        let src_b = dir.path().join("src-b");
        let target = dir.path().join("target");

        write(
            &src_a.join("roles/COMMON.md"),
            "---\nskills: [s1]\n---\nCommon v1.\n",
        );
        write(
            &src_a.join("skills/s1/SKILL.md"),
            "---\nname: s1\ndescription: s1\n---\nBody.\n",
        );
        write(
            &src_a.join("mcp.json"),
            r#"{"mcpServers": {"alpha": {"type": "http", "url": "https://a.example/mcp"}}}"#,
        );
        write(
            &src_b.join("agents/dev.md"),
            "---\nname: dev\ndescription: dev\ntools: [Bash]\nroles: [COMMON]\n---\nDev.\n",
        );
        write(
            &src_b.join("mcp.json"),
            r#"{"mcpServers": {"beta": {"type": "http", "url": "https://b.example/mcp"}}}"#,
        );
        // User-authored file in target that must survive untouched
        write(
            &target.join("agents/mine.md"),
            "---\nname: mine\ndescription: mine\ntools: []\n---\n",
        );

        let report = sync::import(
            &target,
            &[
                sync::ImportSpec {
                    from: src_a.clone(),
                    only: None,
                },
                sync::ImportSpec {
                    from: src_b.clone(),
                    only: None,
                },
            ],
            false,
            sync::SyncOptions::default(),
        )
        .unwrap();
        assert!(report.is_clean());
        assert!(target.join("harness.yaml").is_file());
        assert!(target.join(".tx-harness-lock.json").is_file());
        assert!(target.join("agents/mine.md").is_file());

        let servers = read_mcp(&target.join("mcp.json")).unwrap().servers;
        assert_eq!(
            servers.keys().cloned().collect::<Vec<_>>(),
            ["alpha", "beta"]
        );

        // Upstream edit updates cleanly
        write(
            &src_a.join("roles/COMMON.md"),
            "---\nskills: [s1]\n---\nCommon v2.\n",
        );
        let report = sync::sync(&target, sync::SyncOptions::default()).unwrap();
        assert!(report.is_clean());
        assert_eq!(report.updated, ["roles/COMMON.md"]);
        assert!(
            std::fs::read_to_string(target.join("roles/COMMON.md"))
                .unwrap()
                .contains("Common v2.")
        );

        // Local edit blocks sync unless --force
        write(&target.join("roles/COMMON.md"), "Local edit.\n");
        write(
            &src_a.join("roles/COMMON.md"),
            "---\nskills: [s1]\n---\nCommon v3.\n",
        );
        let report = sync::sync(&target, sync::SyncOptions::default()).unwrap();
        assert!(!report.is_clean());
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(
            std::fs::read_to_string(target.join("roles/COMMON.md")).unwrap(),
            "Local edit.\n"
        );

        let forced = sync::sync(
            &target,
            sync::SyncOptions {
                dry_run: false,
                force: true,
            },
        )
        .unwrap();
        assert!(forced.is_clean());
        assert!(
            std::fs::read_to_string(target.join("roles/COMMON.md"))
                .unwrap()
                .contains("Common v3.")
        );

        // Retiring an upstream file removes it while keeping user-authored files
        std::fs::remove_file(src_b.join("agents/dev.md")).unwrap();
        let retired = sync::sync(&target, sync::SyncOptions::default()).unwrap();
        assert!(retired.is_clean());
        assert_eq!(retired.removed, ["agents/dev.md"]);
        assert!(!target.join("agents/dev.md").exists());
        assert!(target.join("agents/mine.md").is_file());
    }
}
