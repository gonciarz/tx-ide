//! Git worktree creation: every agent runs in its own detached worktree under
//! `CoreConfig::worktrees_dir`. Ported from production `crates/tx/src/worktree.rs`.

use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// A requested worktree could not be created (or git could not answer).
#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error("invalid worktree name '{0}'")]
    InvalidName(String),
    #[error("worktree path already exists: {}", .0.display())]
    PathExists(PathBuf),
    #[error("could not find a free worktree name based on '{0}'")]
    NoFreeName(String),
    #[error("git did not report a main checkout")]
    NoMainCheckout,
    /// git's stripped stderr (else stdout, else a generic line).
    #[error("{0}")]
    Git(String),
    #[error("could not run git: {0}")]
    Spawn(#[source] io::Error),
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Create tx-owned detached worktrees from a repository checkout, under `root`
/// (`CoreConfig::worktrees_dir()`).
#[derive(Clone, Debug)]
pub struct WorktreeManager {
    root: PathBuf,
    /// What a new worktree starts with a copy of, relative to the checkout.
    copy: Vec<PathBuf>,
}

struct RepositoryContext {
    main_checkout: PathBuf,
    common_directory: PathBuf,
    registered_paths: HashSet<PathBuf>,
}

impl WorktreeManager {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            copy: Vec::new(),
        }
    }

    /// The directories (plain relative paths) a new worktree starts with a copy of.
    pub fn copying(mut self, directories: Vec<PathBuf>) -> Self {
        self.copy = directories;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn create(
        &self,
        starting_directory: &Path,
        worktree_name: &str,
    ) -> Result<PathBuf, WorktreeError> {
        if !is_valid_name(worktree_name) {
            return Err(WorktreeError::InvalidName(worktree_name.to_owned()));
        }
        let context = repository_context(starting_directory)?;
        let worktree_directory = self.path_for(&context, worktree_name);
        if worktree_directory.exists()
            || context
                .registered_paths
                .contains(&resolve_path(&worktree_directory))
        {
            return Err(WorktreeError::PathExists(worktree_directory));
        }
        if let Some(parent) = worktree_directory.parent() {
            std::fs::create_dir_all(parent).map_err(|source| WorktreeError::Io {
                path: parent.to_owned(),
                source,
            })?;
        }
        git(
            starting_directory,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                worktree_directory.as_os_str(),
                OsStr::new("HEAD"),
            ],
        )?;
        #[cfg(target_os = "macos")]
        copy_directories(&self.copy, starting_directory, &worktree_directory);
        Ok(worktree_directory)
    }

    /// First `<base>`, `<base>-2`, … `<base>-99` free in both the session namespace
    /// (`unavailable_names`) and Git paths.
    pub fn next_name(
        &self,
        starting_directory: &Path,
        base_name: &str,
        unavailable_names: &HashSet<String>,
    ) -> Result<String, WorktreeError> {
        let context = repository_context(starting_directory)?;
        candidate_names(base_name)
            .filter(|candidate| is_valid_name(candidate) && !unavailable_names.contains(candidate))
            .find(|candidate| {
                let path = self.path_for(&context, candidate);
                !path.exists() && !context.registered_paths.contains(&resolve_path(&path))
            })
            .ok_or_else(|| WorktreeError::NoFreeName(base_name.to_owned()))
    }

    /// Create a detached worktree for a session. The session name is the first of `<base>`,
    /// `<base>-2`, … not in `unavailable_names`; the worktree's directory label is, separately,
    /// the first of `<name>`, `<name>-2`, … free on disk. The two differ when an ended
    /// session still keeps its worktree under the name. Returns the name and the path.
    pub fn create_unique(
        &self,
        starting_directory: &Path,
        base_name: &str,
        unavailable_names: &HashSet<String>,
    ) -> Result<(String, PathBuf), WorktreeError> {
        let name = candidate_names(base_name)
            .find(|candidate| is_valid_name(candidate) && !unavailable_names.contains(candidate))
            .ok_or_else(|| WorktreeError::NoFreeName(base_name.to_owned()))?;
        let label = self.next_name(starting_directory, &name, &HashSet::new())?;
        let path = self.create(starting_directory, &label)?;
        Ok((name, path))
    }

    /// Stable readable key for this repository under the global worktree root.
    pub fn repository_key(&self, starting_directory: &Path) -> Result<String, WorktreeError> {
        let context = repository_context(starting_directory)?;
        Ok(repository_key(
            &context.main_checkout,
            &context.common_directory,
        ))
    }

    /// Every registered checkout (sorted by path string) a read-only worker must not modify.
    pub fn repository_worktrees(&self, directory: &Path) -> Result<Vec<PathBuf>, WorktreeError> {
        let mut paths: Vec<PathBuf> = repository_context(directory)?
            .registered_paths
            .into_iter()
            .collect();
        paths.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        Ok(paths)
    }

    /// Whether `directory` belongs to a linked worktree rather than the main checkout; `false`
    /// when git cannot answer.
    pub fn is_linked(&self, directory: &Path) -> bool {
        let git_path = |flag: &str| -> Result<PathBuf, WorktreeError> {
            let out = git(directory, [OsStr::new("rev-parse"), OsStr::new(flag)])?;
            Ok(resolve_git_path(directory, out.trim()))
        };
        match (git_path("--git-dir"), git_path("--git-common-dir")) {
            (Ok(git_directory), Ok(common_directory)) => git_directory != common_directory,
            _ => false,
        }
    }

    /// Canonical shared Git metadata directory for a checkout or linked worktree.
    pub fn git_common_directory(&self, directory: &Path) -> Result<PathBuf, WorktreeError> {
        git_common_directory(directory)
    }

    /// Remove a tx-created worktree after a pre-launch failure or temporary helper exit.
    pub fn remove(&self, directory: &Path) -> Result<(), WorktreeError> {
        git(
            directory,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                directory.as_os_str(),
            ],
        )
        .map(drop)
    }

    fn path_for(&self, context: &RepositoryContext, worktree_name: &str) -> PathBuf {
        let label = format!(
            "{}--{worktree_name}",
            repository_slug(&context.main_checkout)
        );
        self.root
            .join(repository_key(
                &context.main_checkout,
                &context.common_directory,
            ))
            .join(label)
    }
}

/// `<slug>-<sha256(common dir)[:8]>`: the readable prefix keeps the root browsable, the digest of
/// the canonical shared Git directory keeps same-named repositories apart.
pub fn repository_key(main_checkout: &Path, common_directory: &Path) -> String {
    let digest = sha256_hex(common_directory.as_os_str().as_encoded_bytes());
    format!("{}-{}", repository_slug(main_checkout), &digest[..8])
}

/// Copies `directories` from the checkout into the new worktree, so that its first build finds
/// what the checkout already built or fetched. APFS shares the blocks until one side writes. For
/// cargo the worktree's sources are newer than the copy, so it compiles the workspace's own crates
/// again.
///
/// Only a directory that git ignores is copied: another one would show up as the agent's own
/// change. A listed directory that is a link, or lies behind one, is left out, so nothing outside
/// the checkout is copied and nothing outside the worktree is written. Links inside a directory are
/// copied as links.
///
/// It only ever saves time: where it cannot be done (no checkout, no such directory, another
/// filesystem) the worktree starts without.
#[cfg(target_os = "macos")]
fn copy_directories(directories: &[PathBuf], starting_directory: &Path, worktree: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let toplevel = ["rev-parse", "--show-toplevel"].map(OsStr::new);
    let Ok(checkout) = git(starting_directory, toplevel) else {
        return;
    };
    // Only git's own newline: a name may end in white space.
    let checkout = Path::new(checkout.strip_suffix('\n').unwrap_or(&checkout));
    let roots = [checkout, worktree].map(resolve_path);
    let ignores = |root: &Path, path: &Path| {
        let words = ["check-ignore", "--quiet", "--"].map(OsStr::new);
        git(root, words.into_iter().chain([path.as_os_str()])).is_ok()
    };
    for directory in directories {
        let [source, destination] = roots.each_ref().map(|root| root.join(directory));
        let through_a_link = [&source, &destination]
            .into_iter()
            .any(|path| resolve_path(path) != *path);
        if through_a_link || !source.is_dir() {
            continue;
        }
        // Both are asked. The checkout has the directory, so git can tell whether it ignores the
        // directory itself or only what is in it (`target/*`). The worktree lacks the edits to
        // .gitignore that are not committed; the slash stands for the directory it lacks too.
        if !ignores(checkout, directory) || !ignores(worktree, &directory.join("")) {
            continue;
        }
        // `web/dist` without a `web`. Where this fails, so does the copy.
        destination.parent().map(std::fs::create_dir_all);
        let [source, destination] = [source, destination].map(|path| {
            CString::new(path.as_os_str().as_bytes()).expect("no path on disk holds a NUL")
        });
        // SAFETY: both are NUL-terminated paths that outlive the call.
        unsafe { libc::clonefile(source.as_ptr(), destination.as_ptr(), 0) };
    }
}

/// Filesystem-safe repository label: `re.sub(r"[^A-Za-z0-9._-]+", "-", name).strip("-._")`, or
/// `repository` when nothing is left.
pub fn repository_slug(main_checkout: &Path) -> String {
    let name = main_checkout
        .file_name()
        .map(OsStr::to_string_lossy)
        .unwrap_or_default();
    let mut slug = String::with_capacity(name.len());
    let mut in_run = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            slug.push(c);
            in_run = false;
        } else if !in_run {
            slug.push('-');
            in_run = true;
        }
    }
    let slug = slug.trim_matches(['-', '.', '_']);
    if slug.is_empty() {
        "repository".to_owned()
    } else {
        slug.to_owned()
    }
}

/// `<base>`, `<base>-2`, … `<base>-99`.
fn candidate_names(base_name: &str) -> impl Iterator<Item = String> + '_ {
    (1..100).map(move |suffix| {
        if suffix == 1 {
            base_name.to_owned()
        } else {
            format!("{base_name}-{suffix}")
        }
    })
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

fn repository_context(starting_directory: &Path) -> Result<RepositoryContext, WorktreeError> {
    let listing = git(
        starting_directory,
        [
            OsStr::new("worktree"),
            OsStr::new("list"),
            OsStr::new("--porcelain"),
        ],
    )?;
    let worktree_lines: Vec<&str> = listing
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .collect();
    let first = worktree_lines
        .first()
        .ok_or(WorktreeError::NoMainCheckout)?;
    Ok(RepositoryContext {
        main_checkout: resolve_path(Path::new(first)),
        common_directory: git_common_directory(starting_directory)?,
        registered_paths: worktree_lines
            .iter()
            .map(|path| resolve_path(Path::new(path)))
            .collect(),
    })
}

fn git_common_directory(directory: &Path) -> Result<PathBuf, WorktreeError> {
    let out = git(
        directory,
        [OsStr::new("rev-parse"), OsStr::new("--git-common-dir")],
    )?;
    Ok(resolve_git_path(directory, out.trim()))
}

fn resolve_git_path(starting_directory: &Path, git_path: &str) -> PathBuf {
    resolve_path(&starting_directory.join(git_path))
}

/// `git -C <dir> <args…>`; stdout on success, git's stripped stderr (else stdout) as the error.
fn git<'a>(
    starting_directory: &Path,
    arguments: impl IntoIterator<Item = &'a OsStr>,
) -> Result<String, WorktreeError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(starting_directory)
        .args(arguments)
        .stdin(Stdio::inherit())
        .output()
        .map_err(WorktreeError::Spawn)?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or("git worktree command failed");
    Err(WorktreeError::Git(detail.to_owned()))
}

const MAX_SYMLINK_HOPS: usize = 40;

/// `Path.resolve()` (non-strict `os.path.realpath`): absolute against the cwd, every existing
/// symlink followed, `..` applied after resolution, missing tails kept as written.
pub(crate) fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_owned())
    };
    let mut pending: Vec<OsString> = components_of(&absolute);
    pending.reverse();
    let mut resolved = PathBuf::from("/");
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&part);
        let is_link = std::fs::symlink_metadata(&next).is_ok_and(|m| m.file_type().is_symlink());
        match std::fs::read_link(&next) {
            Ok(target) if is_link && hops < MAX_SYMLINK_HOPS => {
                hops += 1;
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                pending.extend(components_of(&target).into_iter().rev());
            }
            _ => resolved = next,
        }
    }
    resolved
}

fn components_of(path: &Path) -> Vec<OsString> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_owned()),
            Component::ParentDir => Some(OsString::from("..")),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
        })
        .collect()
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    /// A temp git repo with one commit, isolated from the host's git config.
    pub(crate) fn git_repo(parent: &Path, name: &str) -> PathBuf {
        let repo = parent.join(name);
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("f"), "x").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "f"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        ] {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(status.success());
        }
        repo
    }

    #[test]
    fn slug_matches_python() {
        for (name, slug) in [
            ("My Repo", "My-Repo"),
            ("proj.git", "proj.git"),
            ("..x!!y__", "x-y"),
            ("日本", "repository"),
            ("a  b@@c", "a-b-c"),
        ] {
            assert_eq!(
                repository_slug(&Path::new("/p").join(name)),
                slug,
                "{name:?}"
            );
        }
        assert_eq!(repository_slug(Path::new("/")), "repository");
    }

    #[test]
    fn resolve_path_follows_symlinks_and_keeps_missing_tail() {
        let dir = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(real.join("target")).unwrap();
        std::os::unix::fs::symlink(real.join("target"), real.join("link")).unwrap();
        std::os::unix::fs::symlink("target/../target", real.join("rel")).unwrap();
        assert_eq!(
            resolve_path(&dir.path().join("link/missing/../x")),
            real.join("target/x")
        );
        assert_eq!(
            resolve_path(&dir.path().join("rel/./a")),
            real.join("target/a")
        );
        assert_eq!(resolve_path(Path::new("/")), PathBuf::from("/"));
    }

    #[test]
    fn create_next_name_and_linked() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = git_repo(&base, "My Repo");
        let manager = WorktreeManager::new(base.join("wt"));
        let key = manager.repository_key(&repo).unwrap();
        let digest = &sha256_hex(repo.join(".git").as_os_str().as_encoded_bytes())[..8];
        assert_eq!(key, format!("My-Repo-{digest}"));

        let none = HashSet::new();
        let (name, path) = manager.create_unique(&repo, "w", &none).unwrap();
        assert_eq!(name, "w");
        assert_eq!(path, base.join("wt").join(&key).join("My-Repo--w"));
        assert!(path.join("f").is_file());
        assert!(manager.is_linked(&path));
        assert!(!manager.is_linked(&repo));
        assert!(!manager.is_linked(&base));
        assert_eq!(
            manager.git_common_directory(&path).unwrap(),
            repo.join(".git")
        );
        assert_eq!(manager.repository_key(&path).unwrap(), key);

        let taken: HashSet<String> = ["w-2".to_owned()].into();
        fs::create_dir_all(base.join("wt").join(&key).join("My-Repo--w-3")).unwrap();
        assert_eq!(manager.next_name(&repo, "w", &taken).unwrap(), "w-4");

        let mut listed = vec![repo.clone(), path.clone()];
        listed.sort();
        assert_eq!(manager.repository_worktrees(&repo).unwrap(), listed);

        assert_eq!(
            manager.create(&repo, "w").unwrap_err().to_string(),
            format!("worktree path already exists: {}", path.display())
        );
        manager.remove(&path).unwrap();
        assert!(!path.exists());
        assert_eq!(manager.repository_worktrees(&repo).unwrap(), vec![repo]);
    }

    /// A repository whose git ignores what `ignored` says, with a file in each of `directories`.
    #[cfg(target_os = "macos")]
    fn built_repo(parent: &Path, ignored: &str, directories: &[&str]) -> PathBuf {
        let repo = git_repo(parent, "r");
        fs::write(repo.join(".git/info/exclude"), ignored).unwrap();
        for directory in directories {
            fs::create_dir_all(repo.join(directory)).unwrap();
            fs::write(repo.join(directory).join("built"), "artifact").unwrap();
        }
        repo
    }

    /// A new worktree of `repo` that is to start with a copy of `directories`.
    #[cfg(target_os = "macos")]
    fn worktree_copying(repo: &Path, directories: &[&str]) -> PathBuf {
        WorktreeManager::new(repo.with_file_name("wt"))
            .copying(directories.iter().map(PathBuf::from).collect())
            .create(repo, "w")
            .unwrap()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_worktree_starts_with_a_copy_of_the_listed_directories() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let directories = ["target", "node_modules", "dist"];
        let repo = built_repo(&base, "/target/\nnode_modules/\ndist/\n", &directories);

        let worktree = worktree_copying(&repo, &["target", "node_modules", "absent"]);

        for copied in ["target/built", "node_modules/built"] {
            assert_eq!(
                fs::read_to_string(worktree.join(copied)).unwrap(),
                "artifact"
            );
        }
        assert!(!worktree.join("dist").exists(), "not listed");
        fs::write(worktree.join("target/built"), "rebuilt").unwrap();
        assert_eq!(
            fs::read_to_string(repo.join("target/built")).unwrap(),
            "artifact",
            "the checkout keeps its own"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_empty_list_copies_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = built_repo(&base, "/target/\n", &["target"]);
        assert!(!worktree_copying(&repo, &[]).join("target").exists());
    }

    /// A directory that git does not ignore is somebody's work: copied, it would show up as the
    /// agent's own change.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_directory_git_does_not_ignore_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = built_repo(&base, "", &["target"]);
        assert!(!worktree_copying(&repo, &["target"]).join("target").exists());
    }

    /// Its files are for git to decide one by one, and some of them are not ignored.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_directory_of_which_git_ignores_only_the_contents_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = built_repo(&base, "target/*\n!target/built\n", &["target"]);
        assert!(!worktree_copying(&repo, &["target"]).join("target").exists());
    }

    /// The checkout may ignore it only in an edit that is not committed.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_directory_the_worktree_does_not_ignore_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = built_repo(&base, "", &["target"]);
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        assert!(!worktree_copying(&repo, &["target"]).join("target").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_nested_directory_brings_its_parents() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = built_repo(&base, "build/\n", &["build/cache", "build/other"]);
        let worktree = worktree_copying(&repo, &["build/cache"]);
        assert!(worktree.join("build/cache/built").exists());
        assert!(!worktree.join("build/other").exists());
    }

    /// `r ` and `r` are two repositories.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_checkout_whose_name_ends_in_white_space_is_not_mistaken_for_another() {
        for end in [" ", "\n"] {
            let dir = tempfile::tempdir().unwrap();
            let base = fs::canonicalize(dir.path()).unwrap();
            let repo = base.join(format!("r{end}"));
            fs::rename(built_repo(&base, "target/\n", &["target"]), &repo).unwrap();
            let other = built_repo(&base, "target/\n", &["target"]);
            fs::write(other.join("target/secret"), "").unwrap();

            let worktree = worktree_copying(&repo, &["target"]);

            assert!(worktree.join("target/built").exists(), "{end:?}");
            assert!(!worktree.join("target/secret").exists(), "{end:?}");
        }
    }

    /// A link leads out of the checkout, whether it is the listed directory or on the way to it.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_is_copied_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = built_repo(&base, "target\nweb\n", &[]);
        let outside = base.join("outside");
        fs::create_dir_all(outside.join("dist")).unwrap();
        fs::write(outside.join("dist/secret"), "").unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("target")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("web")).unwrap();

        let worktree = worktree_copying(&repo, &["target", "web/dist", "web"]);

        for name in ["target", "web"] {
            assert!(worktree.join(name).symlink_metadata().is_err(), "{name}");
        }
    }

    /// Nothing to copy from is no reason to fail: a bare repository has no checkout.
    #[test]
    fn a_bare_repository_gets_a_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = git_repo(&base, "r");
        let bare = base.join("bare.git");
        git(
            &base,
            ["clone", "-q", "--bare"]
                .map(OsStr::new)
                .into_iter()
                .chain([repo.as_os_str(), bare.as_os_str()]),
        )
        .unwrap();

        let worktree = WorktreeManager::new(base.join("wt"))
            .create(&bare, "w")
            .unwrap();

        assert!(worktree.join("f").exists());
    }

    #[test]
    fn name_errors() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let repo = git_repo(&base, "r");
        let manager = WorktreeManager::new(base.join("wt"));
        for bad in ["", ".", "..", "a/b"] {
            assert_eq!(
                manager.create(&repo, bad).unwrap_err().to_string(),
                format!("invalid worktree name '{bad}'")
            );
        }
        let none = HashSet::new();
        assert_eq!(
            manager
                .next_name(&repo, "a/b", &none)
                .unwrap_err()
                .to_string(),
            "could not find a free worktree name based on 'a/b'"
        );
        // `.` is skipped, `.-2` is a legal name.
        assert_eq!(manager.next_name(&repo, ".", &none).unwrap(), ".-2");
        let err = manager.create(&base, "w").unwrap_err();
        assert!(
            matches!(err, WorktreeError::Git(ref m) if m.starts_with("fatal: not a git repository")),
            "{err}"
        );
    }
}
