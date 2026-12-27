//! GitHub through `gh`: the repository of a checkout, the issues and labels of a repository
//! and the few mutations the board makes. `gh` holds the operator's login; the board holds no
//! token.

use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

/// The fields `gh issue list --json` is asked for; [`Issue`] reads exactly these.
pub const FIELDS: &str =
    "number,title,state,labels,assignees,milestone,url,body,createdAt,updatedAt,closedAt,author";
/// Open issues are the plain board; closed ones only its Done column, the most recently updated.
const OPEN_LIMIT: usize = 200;
const CLOSED_LIMIT: usize = 20;
/// How many issues a query brings back at most.
pub const QUERY_LIMIT: usize = 200;
/// How many issues the field list counts.
pub const FIELDS_LIMIT: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Repository {
    pub owner: String,
    pub name: String,
}

impl Repository {
    /// `owner/name`.
    pub fn parse(slug: &str) -> Option<Self> {
        let (owner, name) = slug.trim().split_once('/')?;
        let word = |text: &str| {
            !text.is_empty()
                && text
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
        };
        (word(owner) && word(name)).then(|| Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    /// `git@github.com:owner/name.git`, `ssh://git@github.com/owner/name.git`,
    /// `https://github.com/owner/name(.git)`; `None` for a remote that is not on GitHub.
    pub fn from_remote_url(url: &str) -> Option<Self> {
        let url = url.trim();
        let path = url
            .strip_prefix("git@github.com:")
            .or_else(|| url.strip_prefix("ssh://git@github.com/"))
            .or_else(|| url.strip_prefix("https://github.com/"))
            .or_else(|| url.strip_prefix("http://github.com/"))?;
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        Self::parse(path)
    }

    /// The repository `origin` of the checkout holding `directory` points at.
    pub fn of_checkout(directory: &Path) -> Option<Self> {
        let url = git(directory, &["remote", "get-url", "origin"])?;
        Self::from_remote_url(&url)
    }

    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// Trimmed stdout of `git -C <directory> <arguments>`; `None` on any failure or empty output.
pub fn git(directory: &Path, arguments: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The top of the git checkout holding `directory`, if it is in one.
pub fn checkout_of(directory: &Path) -> Option<std::path::PathBuf> {
    git(directory, &["rev-parse", "--show-toplevel"]).map(std::path::PathBuf::from)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Label {
    pub name: String,
    /// Six hex digits, as GitHub keeps it (`d73a4a`).
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct User {
    pub login: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Milestone {
    pub title: String,
}

/// The open pull request that closes an issue once merged.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct PullRequest {
    pub number: u64,
    pub draft: bool,
}

impl PullRequest {
    pub fn state(&self) -> &'static str {
        if self.draft { "draft" } else { "ready" }
    }
}

/// One issue as `gh issue list --json` prints it, and its pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    /// `OPEN` or `CLOSED`.
    pub state: String,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub assignees: Vec<User>,
    #[serde(default)]
    pub milestone: Option<Milestone>,
    pub url: String,
    #[serde(default)]
    pub body: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    #[serde(default, rename = "closedAt")]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub author: User,
    /// Not a field of `gh issue list`: [`fetch_pull_requests`] says it.
    #[serde(
        default,
        rename = "pullRequest",
        skip_serializing_if = "Option::is_none"
    )]
    pub pull_request: Option<PullRequest>,
}

impl Issue {
    pub fn is_open(&self) -> bool {
        self.state == "OPEN"
    }

    pub fn assigned_to(&self, login: &str) -> bool {
        self.assignees.iter().any(|user| user.login == login)
    }

    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|label| label.name == name)
    }
}

/// `d73a4a` (GitHub's label colour, six hex digits, `#` optional) as channels.
pub fn rgb_of(hex: &str) -> Option<(u8, u8, u8)> {
    let hex = hex.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let channel = |index: usize| u8::from_str_radix(&hex[index..index + 2], 16).ok();
    Some((channel(0)?, channel(2)?, channel(4)?))
}

/// What one fetch brings back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fetched {
    pub issues: Vec<Issue>,
    pub labels: Vec<Label>,
}

/// Why `gh` could not answer: the board tells the operator what to do about the first two and
/// keeps its last frame on the third.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// `gh` is not on `PATH`.
    NotInstalled,
    /// `gh` runs but is not signed in; the line it printed.
    NotLoggedIn(String),
    /// Anything else, as `gh` said it.
    Failed(String),
}

/// How to get `gh`: Homebrew's formula on macOS; elsewhere the package's name differs from one
/// distribution to the next, and its site says each.
pub const INSTALL_GH: &str = if cfg!(target_os = "macos") {
    "brew install gh"
} else {
    "install gh"
};

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::NotInstalled if cfg!(target_os = "macos") => {
                write!(f, "gh is not installed ({INSTALL_GH})")
            }
            Failure::NotInstalled => f.write_str("gh is not installed (https://cli.github.com)"),
            Failure::NotLoggedIn(_) => f.write_str("gh is not signed in (gh auth login)"),
            Failure::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Trimmed stdout of `gh <arguments>`; the failure carries `gh`'s last stderr line.
pub fn gh(arguments: &[&str]) -> Result<String, Failure> {
    let output = Command::new("gh")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Failure::NotInstalled,
            _ => Failure::Failed(format!("gh: {error}")),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("failed")
            .trim()
            .to_owned();
        if stderr.contains("gh auth login") || stderr.to_lowercase().contains("not logged in") {
            return Err(Failure::NotLoggedIn(reason));
        }
        return Err(Failure::Failed(format!(
            "gh {}: {reason}",
            arguments.first().unwrap_or(&"")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// `gh` as a plain message, for the footer.
fn text(failure: Failure) -> String {
    failure.to_string()
}

pub fn parse_issues(json: &str) -> Result<Vec<Issue>, String> {
    serde_json::from_str(json).map_err(|error| format!("gh issue list: {error}"))
}

fn parsed(json: &str) -> Result<Vec<Issue>, Failure> {
    parse_issues(json).map_err(Failure::Failed)
}

fn list_issues(
    repository: &Repository,
    state: &str,
    limit: usize,
    query: Option<&str>,
) -> Result<Vec<Issue>, Failure> {
    let (slug, limit) = (repository.slug(), limit.to_string());
    let mut arguments = vec![
        "issue", "list", "--repo", &slug, "--state", state, "--limit", &limit, "--json", FIELDS,
    ];
    if let Some(query) = query {
        arguments.extend(["--search", query]);
    }
    parsed(&gh(&arguments)?)
}

/// What GitHub finds for `query`, in its order. No query: the open issues (newest activity
/// first) followed by the recently closed ones.
fn find_issues(repository: &Repository, query: &str) -> Result<Vec<Issue>, Failure> {
    if !query.is_empty() {
        return list_issues(repository, "all", QUERY_LIMIT, Some(query));
    }
    let mut issues = list_issues(repository, "open", OPEN_LIMIT, None)?;
    issues.extend(list_issues(repository, "closed", CLOSED_LIMIT, None)?);
    Ok(issues)
}

#[derive(Deserialize)]
struct OpenPullRequest {
    number: u64,
    #[serde(rename = "isDraft")]
    draft: bool,
    #[serde(rename = "closingIssuesReferences")]
    closes: Vec<ClosedIssue>,
}

#[derive(Deserialize)]
struct ClosedIssue {
    number: u64,
}

fn fetch_pull_requests(repository: &Repository) -> Result<Vec<OpenPullRequest>, Failure> {
    let json = gh(&[
        "pr",
        "list",
        "--repo",
        &repository.slug(),
        "--state",
        "open",
        "--limit",
        "200",
        "--json",
        "number,isDraft,closingIssuesReferences",
    ])?;
    serde_json::from_str(&json).map_err(|error| Failure::Failed(format!("gh pr list: {error}")))
}

/// Gives each issue the pull request that closes it; one that is ready wins over a draft.
fn link(issues: &mut [Issue], pull_requests: &[OpenPullRequest]) {
    for issue in issues {
        issue.pull_request = pull_requests
            .iter()
            .filter(|open| {
                open.closes
                    .iter()
                    .any(|closed| closed.number == issue.number)
            })
            .min_by_key(|open| open.draft)
            .map(|open| PullRequest {
                number: open.number,
                draft: open.draft,
            });
    }
}

/// The repository's labels, by name.
fn fetch_labels(repository: &Repository) -> Result<Vec<Label>, Failure> {
    let json = gh(&[
        "label",
        "list",
        "--repo",
        &repository.slug(),
        "--limit",
        "200",
        "--json",
        "name,color,description",
    ])?;
    let mut labels: Vec<Label> = serde_json::from_str(&json)
        .map_err(|error| Failure::Failed(format!("gh label list: {error}")))?;
    labels.sort_by_key(|label| label.name.to_lowercase());
    Ok(labels)
}

/// Issues, with their pull requests, and the repository's labels: three questions at once.
fn fetch_with(
    repository: &Repository,
    issues: impl FnOnce() -> Result<Vec<Issue>, Failure> + Send,
) -> Result<Fetched, Failure> {
    std::thread::scope(|scope| {
        let issues = scope.spawn(issues);
        let labels = scope.spawn(|| fetch_labels(repository));
        let pull_requests = fetch_pull_requests(repository);
        let mut issues = issues.join().expect("fetching issues does not panic")?;
        let labels = labels.join().expect("fetching labels does not panic")?;
        link(&mut issues, &pull_requests?);
        Ok(Fetched { issues, labels })
    })
}

/// The issues `query` finds and the labels.
pub fn fetch(repository: &Repository, query: &str) -> Result<Fetched, Failure> {
    fetch_with(repository, || find_issues(repository, query))
}

/// What the field list counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counted {
    /// Every issue, open and closed.
    pub issues: Vec<Issue>,
    pub labels: Vec<Label>,
    /// How many issues each of [`crate::fields::probes`] finds.
    pub found: Vec<usize>,
}

pub fn fetch_counted(repository: &Repository) -> Result<Counted, Failure> {
    std::thread::scope(|scope| {
        let found = scope.spawn(|| count_found(repository, &crate::fields::probes()));
        let fetched = fetch_with(repository, || {
            list_issues(repository, "all", FIELDS_LIMIT, None)
        })?;
        Ok(Counted {
            issues: fetched.issues,
            labels: fetched.labels,
            found: found.join().expect("counting does not panic")?,
        })
    })
}

/// How many issues each of `queries` finds, in one request.
fn count_found(repository: &Repository, queries: &[&str]) -> Result<Vec<usize>, Failure> {
    let searches: String = queries
        .iter()
        .enumerate()
        .map(|(index, query)| {
            let text = format!("repo:{} is:issue {query}", repository.slug());
            format!(
                "q{index}:search(query:{},type:ISSUE_ADVANCED,first:1){{issueCount}} ",
                serde_json::Value::String(text)
            )
        })
        .collect();
    let json = gh(&["api", "graphql", "-f", &format!("query={{{searches}}}")])?;
    let answer: serde_json::Value =
        serde_json::from_str(&json).map_err(|error| Failure::Failed(format!("gh api: {error}")))?;
    (0..queries.len())
        .map(|index| {
            answer["data"][format!("q{index}")]["issueCount"]
                .as_u64()
                .map(|count| count as usize)
                .ok_or_else(|| Failure::Failed("gh api: no issue count".to_owned()))
        })
        .collect()
}

/// The login `gh` is signed in as.
pub fn viewer() -> Result<String, String> {
    gh(&["api", "user", "--jq", ".login"]).map_err(text)
}

pub fn close(repository: &Repository, number: u64) -> Result<(), String> {
    gh(&[
        "issue",
        "close",
        &number.to_string(),
        "--repo",
        &repository.slug(),
    ])
    .map(drop)
    .map_err(text)
}

pub fn reopen(repository: &Repository, number: u64) -> Result<(), String> {
    gh(&[
        "issue",
        "reopen",
        &number.to_string(),
        "--repo",
        &repository.slug(),
    ])
    .map(drop)
    .map_err(text)
}

pub fn assign(repository: &Repository, number: u64, login: &str, on: bool) -> Result<(), String> {
    let flag = if on {
        "--add-assignee"
    } else {
        "--remove-assignee"
    };
    gh(&[
        "issue",
        "edit",
        &number.to_string(),
        "--repo",
        &repository.slug(),
        flag,
        login,
    ])
    .map(drop)
    .map_err(text)
}

/// `gh issue edit <n> --add-label a,b --remove-label c`; nothing to change is no call.
pub fn edit_labels(
    repository: &Repository,
    number: u64,
    add: &[String],
    remove: &[String],
) -> Result<(), String> {
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }
    let number = number.to_string();
    let slug = repository.slug();
    let (added, removed) = (add.join(","), remove.join(","));
    let mut arguments = vec!["issue", "edit", &number, "--repo", &slug];
    if !add.is_empty() {
        arguments.extend(["--add-label", &added]);
    }
    if !remove.is_empty() {
        arguments.extend(["--remove-label", &removed]);
    }
    gh(&arguments).map(drop).map_err(text)
}

pub fn open_in_browser(repository: &Repository, number: u64) -> Result<(), String> {
    gh(&[
        "issue",
        "view",
        &number.to_string(),
        "--repo",
        &repository.slug(),
        "--web",
    ])
    .map(drop)
    .map_err(text)
}

/// `gh issue comment <n>` / `gh issue create` on the caller's terminal: `gh` opens the editor.
pub fn interactive(repository: &Repository, arguments: &[&str]) -> Result<(), String> {
    let status = Command::new("gh")
        .args(arguments)
        .args(["--repo", &repository.slug()])
        .status()
        .map_err(|error| format!("gh: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "gh {}: exit {}",
            arguments.join(" "),
            status.code().unwrap_or(1)
        ))
    }
}

/// Seconds since the epoch of an ISO 8601 UTC stamp (`2026-11-20T16:38:34Z`), `None` for
/// anything else.
pub fn epoch_of(stamp: &str) -> Option<f64> {
    let (date, time) = stamp.split_once('T')?;
    let time = time.strip_suffix('Z')?;
    let mut date = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let mut time = time.split(':').map(str::parse::<i64>);
    let (hour, minute, second) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    // days from civil (Howard Hinnant)
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some((days * 86_400 + hour * 3600 + minute * 60 + second) as f64)
}

/// `3m`, `2h`, `5d`, `3w`: how long ago `stamp` was at `now`.
pub fn age(stamp: &str, now: f64) -> String {
    let Some(then) = epoch_of(stamp) else {
        return "?".to_owned();
    };
    let seconds = (now - then).max(0.0);
    let minutes = seconds / 60.0;
    if minutes < 1.0 {
        "now".to_owned()
    } else if minutes < 60.0 {
        format!("{}m", minutes as u64)
    } else if minutes < 1440.0 {
        format!("{}h", (minutes / 60.0) as u64)
    } else if minutes < 1440.0 * 14.0 {
        format!("{}d", (minutes / 1440.0) as u64)
    } else {
        format!("{}w", (minutes / (1440.0 * 7.0)) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_from_remote_urls() {
        for url in [
            "git@github.com:tx-devs/tx-ide.git",
            "git@github.com:tx-devs/tx-ide",
            "ssh://git@github.com/tx-devs/tx-ide.git",
            "https://github.com/tx-devs/tx-ide.git",
            "https://github.com/tx-devs/tx-ide/",
        ] {
            assert_eq!(
                Repository::from_remote_url(url).map(|repository| repository.slug()),
                Some("tx-devs/tx-ide".to_owned()),
                "{url}"
            );
        }
        assert_eq!(Repository::from_remote_url("git@gitlab.com:a/b.git"), None);
        assert_eq!(Repository::parse("a"), None);
        assert_eq!(Repository::parse("a/b c"), None);
    }

    #[test]
    fn stamps_become_epochs_and_ages() {
        assert_eq!(epoch_of("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(epoch_of("2026-11-20T16:38:34Z"), Some(1_795_192_714.0));
        assert_eq!(epoch_of("yesterday"), None);
        let now = 1_795_192_714.0;
        assert_eq!(age("2026-11-20T16:38:34Z", now), "now");
        assert_eq!(age("2026-11-20T16:00:00Z", now), "38m");
        assert_eq!(age("2026-11-20T10:00:00Z", now), "6h");
        assert_eq!(age("2026-11-17T10:00:00Z", now), "3d");
        assert_eq!(age("2026-10-17T10:00:00Z", now), "4w");
        assert_eq!(age("nope", now), "?");
    }

    #[test]
    fn failures_say_what_to_do() {
        let hint = if cfg!(target_os = "macos") {
            "brew install gh"
        } else {
            "https://cli.github.com"
        };
        assert_eq!(
            Failure::NotInstalled.to_string(),
            format!("gh is not installed ({hint})")
        );
        assert_eq!(
            Failure::NotLoggedIn("x".to_owned()).to_string(),
            "gh is not signed in (gh auth login)"
        );
        assert_eq!(Failure::Failed("boom".to_owned()).to_string(), "boom");
    }

    #[test]
    fn label_colours_are_six_hex_digits() {
        assert_eq!(rgb_of("d73a4a"), Some((0xd7, 0x3a, 0x4a)));
        assert_eq!(rgb_of("#A2EEEF"), Some((0xa2, 0xee, 0xef)));
        assert_eq!(rgb_of("red"), None);
        assert_eq!(rgb_of(""), None);
    }

    #[test]
    fn an_issue_gets_the_pull_request_that_closes_it() {
        let open: Vec<OpenPullRequest> = serde_json::from_str(
            r#"[{"number":7,"isDraft":true,"closingIssuesReferences":[{"number":1},{"number":2}]},
                {"number":8,"isDraft":false,"closingIssuesReferences":[{"number":2}]}]"#,
        )
        .unwrap();
        let mut issues: Vec<Issue> = (1..=3)
            .map(|number| Issue {
                number,
                ..Issue::default()
            })
            .collect();
        link(&mut issues, &open);
        let linked = |index: usize| {
            issues[index]
                .pull_request
                .as_ref()
                .map(|pull_request| (pull_request.number, pull_request.state()))
        };
        assert_eq!(linked(0), Some((7, "draft")));
        assert_eq!(linked(1), Some((8, "ready")));
        assert_eq!(linked(2), None);
    }

    #[test]
    fn issues_read_what_gh_prints() {
        let json = r#"[{"number":1,"title":"t","state":"OPEN","labels":[{"name":"bug","color":"d73a4a"}],
          "assignees":[{"login":"me","name":"Me"}],"milestone":null,"url":"u","body":"b",
          "createdAt":"2026-11-20T16:38:34Z","updatedAt":"2026-11-20T16:54:16Z","author":{"login":"me","is_bot":false}}]"#;
        let issues = parse_issues(json).unwrap();
        assert_eq!(issues.len(), 1);
        assert!(issues[0].is_open());
        assert!(issues[0].assigned_to("me"));
        assert!(issues[0].has_label("bug"));
    }
}
