//! Profiles: the file-backed [`Profile`] passed to engine adapters over the wire, re-exports of
//! [`ResolvedProfile`], [`RoleDefinition`], and [`SkillProvider`] from [`tx_harness`], and the
//! legacy [`Profiles`] / [`RoleError`] compatibility wrapper.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use tx_harness::{McpServer, ResolvedProfile, RoleDefinition, SkillProvider};

pub const ROLE_SUFFIX: &str = tx_harness::ROLE_SUFFIX;
pub const LOCAL_SUFFIX: &str = tx_harness::LOCAL_SUFFIX;
pub const SKILL_FILE: &str = tx_harness::SKILL_FILE;
const FRONTMATTER_DELIMITER: &str = "---";

/// A bad role or skill grant. Retained for compatibility with legacy callers and fuzz tests;
/// [`crate::TxCore`] resolves roles and agents directly through [`tx_harness::Harness`].
#[derive(Debug, thiserror::Error)]
pub enum RoleError {
    #[error("invalid role or skill name {0:?} (must be a bare name: [A-Za-z0-9_-]+)")]
    InvalidName(String),
    #[error(
        "unknown role {name:?} (no {name}{ROLE_SUFFIX} under {})",
        dirs(searched)
    )]
    UnknownRole {
        name: String,
        searched: Vec<PathBuf>,
    },
    #[error(
        "unknown skill {name:?} (no {name}/{SKILL_FILE} under {})",
        dirs(searched)
    )]
    UnknownSkill {
        name: String,
        searched: Vec<PathBuf>,
    },
    #[error("{}: unclosed frontmatter block", .0.display())]
    UnclosedFrontmatter(PathBuf),
    #[error("{}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

fn dirs(searched: &[PathBuf]) -> String {
    if searched.is_empty() {
        return "no search dirs".to_owned();
    }
    searched
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Role and skill search dirs, in order; a later dir overrides an earlier one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profiles {
    profile_dirs: Vec<PathBuf>,
    skill_dirs: Vec<PathBuf>,
}

/// What an engine adapter receives: the resolved profile, and a file holding its text. On the
/// wire it is its fields; an engine that runs as its own program reads the same file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    text: String,
    file: PathBuf,
    skill_dirs: Vec<PathBuf>,
    tools: Option<Vec<String>>,
    disallowed_tools: Vec<String>,
    mcp_servers: BTreeMap<String, McpServer>,
    provided_skills: Vec<(String, SkillProvider)>,
}

impl Profile {
    /// Writes `resolved.text` to `path` (creating parents) and returns the profile.
    pub fn write(resolved: ResolvedProfile, path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &resolved.text)?;
        Ok(Self {
            text: resolved.text,
            file: path.to_owned(),
            skill_dirs: resolved.skill_dirs,
            tools: resolved.tools,
            disallowed_tools: resolved.disallowed_tools,
            mcp_servers: resolved.mcp_servers,
            provided_skills: resolved.provided_skills,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    pub fn skill_dirs(&self) -> &[PathBuf] {
        &self.skill_dirs
    }

    pub fn tools(&self) -> Option<&[String]> {
        self.tools.as_deref()
    }

    pub fn disallowed_tools(&self) -> &[String] {
        &self.disallowed_tools
    }

    pub fn mcp_servers(&self) -> &BTreeMap<String, McpServer> {
        &self.mcp_servers
    }

    pub fn provided_skills(&self) -> &[(String, SkillProvider)] {
        &self.provided_skills
    }

    /// The names of the provided skills from `provider`.
    pub fn provided_by(&self, provider: SkillProvider) -> Vec<&str> {
        self.provided_skills
            .iter()
            .filter(|(_, from)| *from == provider)
            .map(|(name, _)| name.as_str())
            .collect()
    }
}

impl Profiles {
    pub fn new(profile_dirs: Vec<PathBuf>, skill_dirs: Vec<PathBuf>) -> Self {
        Self {
            profile_dirs,
            skill_dirs,
        }
    }

    /// Resolves `roles` (deduplicated, first position kept) into one text and the skill dirs
    /// they grant (deduplicated, in grant order).
    pub fn resolve(&self, roles: &[String]) -> Result<ResolvedProfile, RoleError> {
        let mut ordered: Vec<&str> = Vec::new();
        for role in roles {
            if !tx_harness::is_bare_name(role) {
                return Err(RoleError::InvalidName(role.clone()));
            }
            if !ordered.contains(&role.as_str()) {
                ordered.push(role);
            }
        }
        let mut bodies = Vec::new();
        let mut skills: Vec<String> = Vec::new();
        for role in ordered {
            for path in self.role_files(role)? {
                let (frontmatter, body) = split_frontmatter(&path)?;
                let body = body.trim();
                if !body.is_empty() {
                    bodies.push(body.to_owned());
                }
                let lines: Vec<&str> = frontmatter.iter().map(String::as_str).collect();
                for skill in skills_in(&lines) {
                    if !skills.contains(&skill) {
                        skills.push(skill);
                    }
                }
            }
        }
        let skill_dirs = skills
            .iter()
            .map(|skill| self.skill_dir(skill))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ResolvedProfile {
            text: bodies.join("\n\n"),
            skill_dirs,
            ..ResolvedProfile::default()
        })
    }

    /// Whether a role of that name resolves: a bare name with a `<role>.md` in some dir.
    pub fn has_role(&self, role: &str) -> bool {
        tx_harness::is_bare_name(role) && self.role_files(role).is_ok()
    }

    fn role_files(&self, role: &str) -> Result<Vec<PathBuf>, RoleError> {
        let base_name = format!("{role}{ROLE_SUFFIX}");
        let base = self
            .profile_dirs
            .iter()
            .rev()
            .map(|dir| dir.join(&base_name))
            .find(|path| path.is_file())
            .ok_or_else(|| RoleError::UnknownRole {
                name: role.to_owned(),
                searched: self.profile_dirs.clone(),
            })?;
        let local_name = format!("{role}{LOCAL_SUFFIX}");
        let mut files = vec![base];
        files.extend(
            self.profile_dirs
                .iter()
                .map(|dir| dir.join(&local_name))
                .filter(|path| path.is_file()),
        );
        Ok(files)
    }

    fn skill_dir(&self, name: &str) -> Result<PathBuf, RoleError> {
        if !tx_harness::is_bare_name(name) {
            return Err(RoleError::InvalidName(name.to_owned()));
        }
        self.skill_dirs
            .iter()
            .rev()
            .map(|dir| dir.join(name))
            .find(|dir| dir.join(SKILL_FILE).is_file())
            .ok_or_else(|| RoleError::UnknownSkill {
                name: name.to_owned(),
                searched: self.skill_dirs.clone(),
            })
    }
}

fn split_frontmatter(path: &Path) -> Result<(Vec<String>, String), RoleError> {
    let raw = std::fs::read_to_string(path).map_err(|source| RoleError::Read {
        path: path.to_owned(),
        source,
    })?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let text = if raw.contains('\r') {
        raw.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        raw.to_owned()
    };
    let lines: Vec<&str> = text.split('\n').collect();
    if lines[0].trim() != FRONTMATTER_DELIMITER {
        return Ok((Vec::new(), text));
    }
    let close = (1..lines.len())
        .find(|&index| lines[index].trim() == FRONTMATTER_DELIMITER)
        .ok_or_else(|| RoleError::UnclosedFrontmatter(path.to_owned()))?;
    let frontmatter = lines[1..close]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
    Ok((frontmatter, lines[close + 1..].join("\n")))
}

fn skills_in(lines: &[&str]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix("skills:")?;
            let rest = rest.trim_start().strip_prefix('[')?;
            rest.trim_end().strip_suffix(']')
        })
        .flat_map(|list| list.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_write_creates_the_file_and_parent() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = ResolvedProfile {
            text: "hello".into(),
            skill_dirs: vec![dir.path().join("s/one")],
            ..ResolvedProfile::default()
        };
        let path = dir.path().join("profiles/abc.md");
        let profile = Profile::write(resolved, &path).unwrap();
        assert_eq!(profile.file(), path);
        assert_eq!(profile.text(), "hello");
        assert_eq!(profile.skill_dirs(), [dir.path().join("s/one")]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    }
}
