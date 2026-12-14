//! `tx gc`: deletes the build output (`worktree.build_outputs`) in the worktrees of agents that
//! ended longer ago than a threshold. The worktree, its branch, the record and the conversation
//! stay, so `tx respawn` still works and the agent just rebuilds.
//!
//! The paths come from the user's config, which already refuses absolute paths, `..` and `.git`.
//! Here each one is checked again on disk: no symlink is ever followed (a path that is one, or
//! lies under one, is left alone), and git must track nothing under it.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;

use crate::core::{ARCHIVE_LOCK, LOCKS_DIR, PROFILES_DIR};
use crate::{Agent, CoreError, LlmEngineState, TxCore};

use crate::host::user_config::BuildOutput;
use crate::locks::CREATE_LOCK;

/// `--older-than` as minutes: `30m`, `2h`, `90s`, `1d`, `1.5h`, or bare minutes.
pub fn parse_duration_minutes(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    let (number, unit) = match raw.chars().last()? {
        'd' => (&raw[..raw.len() - 1], 1440.0),
        'h' => (&raw[..raw.len() - 1], 60.0),
        'm' => (&raw[..raw.len() - 1], 1.0),
        's' => (&raw[..raw.len() - 1], 1.0 / 60.0),
        _ => (raw, 1.0),
    };
    let value: f64 = number.trim().parse().ok()?;
    (value.is_finite() && value > 0.0).then_some(value * unit)
}

/// A worktree whose agents all ended before the threshold.
#[derive(Debug)]
pub struct Worktree {
    pub directory: PathBuf,
    /// The ended agents that ran here, by name.
    pub agents: Vec<String>,
}

/// A configured path `clean` left alone, and why.
#[derive(Debug)]
pub struct Refusal {
    pub path: PathBuf,
    pub reason: &'static str,
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// Bytes on disk under the paths deleted (or, on a dry run, that would be).
    pub bytes: u64,
    /// Whether any configured path existed.
    pub found: bool,
    pub refusals: Vec<Refusal>,
    /// The paths that could not be measured or deleted; the others still were.
    pub failures: Vec<GcError>,
}

#[derive(Debug, thiserror::Error)]
pub enum GcError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("git {subcommand} in {directory}: {detail}")]
    Git {
        subcommand: &'static str,
        directory: PathBuf,
        detail: String,
    },
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> GcError + '_ {
    move |source| GcError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Single-pass agent snapshot reused across `tx gc`'s worktree, lock, profile, and archive passes.
pub struct GcSnapshot {
    running: Vec<Agent>,
    ended_recent: Vec<Agent>,
    ended_stale: Vec<Agent>,
}

impl GcSnapshot {
    /// Refreshes vanished tmux sessions once and partitions all agent records against `older_than`.
    pub fn collect(core: &TxCore, older_than: Duration) -> Result<Self, CoreError> {
        let (records, _) = core.refresh_all_records()?;
        let cutoff = crate::events::now() - older_than.as_secs_f64();
        let mut running = Vec::new();
        let mut ended_recent = Vec::new();
        let mut ended_stale = Vec::new();
        for agent in records {
            if agent.state != LlmEngineState::Ended {
                running.push(agent);
            } else if agent.last_modified_at > cutoff {
                ended_recent.push(agent);
            } else {
                ended_stale.push(agent);
            }
        }
        Ok(Self {
            running,
            ended_recent,
            ended_stale,
        })
    }

    /// The worktrees of agents ended longer ago than `older_than`, plus any orphaned worktrees
    /// under `<data>/worktrees/<repo-key>/*` with no agent record at all, each once.
    pub fn ended_worktrees(&self, core: &TxCore) -> Vec<Worktree> {
        let worktrees_dir = canonical_or_self(&core.config().worktrees_dir());
        let mut busy = HashSet::new();
        for agent in self.running.iter().chain(&self.ended_recent) {
            busy.insert(canonical_or_self(&agent.working_directory));
        }
        let mut worktrees: Vec<Worktree> = Vec::new();
        let mut seen_directories: HashSet<PathBuf> = HashSet::new();
        for agent in &self.ended_stale {
            let directory = canonical_or_self(&agent.working_directory);
            let made_by_core = directory
                .parent()
                .is_some_and(|parent| parent.starts_with(&worktrees_dir));
            if !made_by_core || busy.contains(&directory) {
                continue;
            }
            seen_directories.insert(directory.clone());
            match worktrees
                .iter_mut()
                .find(|worktree| worktree.directory == directory)
            {
                Some(worktree) => worktree.agents.push(agent.name.clone()),
                None => worktrees.push(Worktree {
                    directory,
                    agents: vec![agent.name.clone()],
                }),
            }
        }
        // Scan `<data>/worktrees/<repo-key>/*` directly so orphaned worktrees with no agent record
        // are discovered too, without ever following symlinks.
        for directory in orphaned_worktree_directories(&worktrees_dir, &busy, &seen_directories) {
            worktrees.push(Worktree {
                directory,
                agents: Vec::new(),
            });
        }
        worktrees
    }
}

/// Combined clean + optional prune result for one worktree, returned in deterministic input order.
#[derive(Debug)]
pub struct WorktreeOutcome {
    pub worktree: Worktree,
    pub clean: Outcome,
    pub prune: Option<Result<PruneOutcome, GcError>>,
}

/// Cleans (and optionally prunes) `worktrees` concurrently across bounded worker threads while
/// returning results in the exact order of `worktrees`.
pub fn process_worktrees(
    worktrees: Vec<Worktree>,
    build_outputs: &[BuildOutput],
    worktrees_dir: &Path,
    dry_run: bool,
    prune_worktrees: bool,
) -> Vec<WorktreeOutcome> {
    let count = worktrees.len();
    if count <= 1 {
        return worktrees
            .into_iter()
            .map(|worktree| {
                run_one_worktree(
                    worktree,
                    build_outputs,
                    worktrees_dir,
                    dry_run,
                    prune_worktrees,
                )
            })
            .collect();
    }
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(1, 8)
        .min(count);
    let next_index = AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<WorktreeOutcome>>> =
        (0..count).map(|_| std::sync::Mutex::new(None)).collect();
    let worktrees_ref = &worktrees;
    let slots_ref = &slots;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next_index.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    let item = &worktrees_ref[index];
                    let outcome = run_one_worktree(
                        Worktree {
                            directory: item.directory.clone(),
                            agents: item.agents.clone(),
                        },
                        build_outputs,
                        worktrees_dir,
                        dry_run,
                        prune_worktrees,
                    );
                    *slots_ref[index].lock().expect("gc slot mutex") = Some(outcome);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().expect("gc slot mutex").expect("filled"))
        .collect()
}

fn run_one_worktree(
    worktree: Worktree,
    build_outputs: &[BuildOutput],
    worktrees_dir: &Path,
    dry_run: bool,
    prune_worktrees: bool,
) -> WorktreeOutcome {
    let clean = clean(&worktree.directory, build_outputs, dry_run);
    let prune = if prune_worktrees && clean.failures.is_empty() {
        Some(prune_worktree(&worktree.directory, worktrees_dir, dry_run))
    } else {
        None
    };
    WorktreeOutcome {
        worktree,
        clean,
        prune,
    }
}

/// Real directories at `<worktrees_dir>/<repo-key>/<worktree>` not referenced by `busy` or
/// `already_seen`. Symlinks and hidden entries are skipped.
fn orphaned_worktree_directories(
    worktrees_dir: &Path,
    busy: &HashSet<PathBuf>,
    already_seen: &HashSet<PathBuf>,
) -> Vec<PathBuf> {
    let Ok(root_metadata) = std::fs::symlink_metadata(worktrees_dir) else {
        return Vec::new();
    };
    if !root_metadata.file_type().is_dir() {
        return Vec::new();
    }
    let Ok(repo_entries) = std::fs::read_dir(worktrees_dir) else {
        return Vec::new();
    };
    let mut orphans = Vec::new();
    for repo_entry in repo_entries.flatten() {
        if repo_entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if !repo_entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(worktree_entries) = std::fs::read_dir(repo_entry.path()) else {
            continue;
        };
        for worktree_entry in worktree_entries.flatten() {
            if worktree_entry
                .file_name()
                .to_string_lossy()
                .starts_with('.')
            {
                continue;
            }
            if !worktree_entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let directory = canonical_or_self(&worktree_entry.path());
            let inside_root = directory
                .parent()
                .is_some_and(|parent| parent.starts_with(worktrees_dir));
            if inside_root && !busy.contains(&directory) && !already_seen.contains(&directory) {
                orphans.push(directory);
            }
        }
    }
    orphans.sort();
    orphans.dedup();
    orphans
}

/// Result of attempting to prune a single ended/orphaned worktree (`--prune-worktrees`).
#[derive(Debug)]
pub enum PruneOutcome {
    Missing,
    Refused(&'static str),
    Pruned {
        bytes: u64,
        common_directory: PathBuf,
    },
}

/// Removes a clean, merged linked worktree under `worktrees_dir` via `git worktree remove`.
/// Refuses dirty worktrees (uncommitted or untracked changes), worktrees with unmerged/unpushed
/// commits, symlinks, and anything that is not a linked git worktree inside `worktrees_dir`.
pub fn prune_worktree(
    worktree: &Path,
    worktrees_dir: &Path,
    dry_run: bool,
) -> Result<PruneOutcome, GcError> {
    let worktrees_dir = canonical_or_self(worktrees_dir);
    let metadata = match std::fs::symlink_metadata(worktree) {
        Ok(found) => found,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PruneOutcome::Missing);
        }
        Err(source) => {
            return Err(GcError::Io {
                path: worktree.to_owned(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() {
        return Ok(PruneOutcome::Refused("worktree is a symlink"));
    }
    if !metadata.is_dir() {
        return Ok(PruneOutcome::Refused("worktree is not a directory"));
    }
    let canonical = canonical_or_self(worktree);
    let inside_root = canonical
        .parent()
        .is_some_and(|parent| parent.starts_with(&worktrees_dir));
    if !inside_root {
        return Ok(PruneOutcome::Refused(
            "worktree is outside the tx worktrees directory",
        ));
    }

    let Ok(git_directory_raw) = git_output(&canonical, &["rev-parse", "--git-dir"], "rev-parse")
    else {
        return Ok(PruneOutcome::Refused("not a linked git worktree"));
    };
    let Ok(common_directory_raw) =
        git_output(&canonical, &["rev-parse", "--git-common-dir"], "rev-parse")
    else {
        return Ok(PruneOutcome::Refused("not a linked git worktree"));
    };
    let git_directory = canonical_or_self(&canonical.join(git_directory_raw.trim()));
    let common_directory = canonical_or_self(&canonical.join(common_directory_raw.trim()));
    if git_directory == common_directory {
        return Ok(PruneOutcome::Refused("not a linked git worktree"));
    }

    let status = git_output(&canonical, &["status", "--porcelain"], "status")?;
    if !status.trim().is_empty() {
        return Ok(PruneOutcome::Refused(
            "worktree has uncommitted or untracked changes",
        ));
    }

    let current_branch = git_output(&canonical, &["symbolic-ref", "-q", "HEAD"], "symbolic-ref")
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    let containing = git_output(
        &canonical,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "--contains",
            "HEAD",
            "refs/heads",
            "refs/remotes",
        ],
        "for-each-ref",
    )?;
    let merged_or_pushed = containing.lines().any(|reference| {
        let reference = reference.trim();
        !reference.is_empty() && current_branch.as_deref() != Some(reference)
    });
    if !merged_or_pushed {
        return Ok(PruneOutcome::Refused(
            "HEAD has unmerged or unpushed commits",
        ));
    }

    let mut seen = HashSet::new();
    let bytes = disk_usage(&canonical, &mut seen)?;
    if !dry_run {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(&common_directory)
            .args(["worktree", "remove", "--force"])
            .arg(&canonical)
            .output()
            .map_err(io_error(&canonical))?;
        if !output.status.success() {
            return Err(GcError::Git {
                subcommand: "worktree remove",
                directory: canonical,
                detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        if let Some(parent) = canonical.parent()
            && parent.starts_with(&worktrees_dir)
            && parent != worktrees_dir
        {
            let _ = std::fs::remove_dir(parent);
        }
    }
    Ok(PruneOutcome::Pruned {
        bytes,
        common_directory,
    })
}

/// Runs `git worktree prune` on a repository's shared git directory.
pub fn prune_git_metadata(common_directory: &Path) -> Result<(), GcError> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(common_directory)
        .args(["worktree", "prune"])
        .output()
        .map_err(io_error(common_directory))?;
    if !output.status.success() {
        return Err(GcError::Git {
            subcommand: "worktree prune",
            directory: common_directory.to_owned(),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(())
}

/// Removes stale `<state>/locks/<id>.lock` files belonging to ended (past `older_than`) or
/// missing agents, skipping `create.lock` and any lock currently held by another process.
pub fn prune_stale_locks(
    core: &TxCore,
    snapshot: &GcSnapshot,
    dry_run: bool,
) -> Result<usize, CoreError> {
    let locks_directory = core.config().directories.state.join(LOCKS_DIR);
    let Ok(entries) = std::fs::read_dir(&locks_directory) else {
        return Ok(0);
    };
    let keep: HashSet<&str> = snapshot
        .running
        .iter()
        .chain(&snapshot.ended_recent)
        .map(|agent| agent.id.as_str())
        .collect();
    let mut pruned = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == CREATE_LOCK {
            continue;
        }
        let Some(stem) = name_str.strip_suffix(".lock") else {
            continue;
        };
        if keep.contains(stem) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        if dry_run {
            pruned += 1;
            continue;
        }
        let path = entry.path();
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        let same_inode = match (file.metadata(), std::fs::symlink_metadata(&path)) {
            (Ok(held), Ok(at_path)) => held.dev() == at_path.dev() && held.ino() == at_path.ino(),
            _ => false,
        };
        if same_inode && std::fs::remove_file(&path).is_ok() {
            pruned += 1;
        }
    }
    Ok(pruned)
}

/// Removes stale `<state>/profiles/<id>.md` files belonging to ended or missing agents.
pub fn prune_stale_profiles(
    core: &TxCore,
    snapshot: &GcSnapshot,
    dry_run: bool,
) -> Result<usize, CoreError> {
    let profiles_directory = core.config().directories.state.join(PROFILES_DIR);
    let Ok(entries) = std::fs::read_dir(&profiles_directory) else {
        return Ok(0);
    };
    let running: HashSet<&str> = snapshot
        .running
        .iter()
        .map(|agent| agent.id.as_str())
        .collect();
    let mut pruned = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(stem) = name_str.strip_suffix(".md") else {
            continue;
        };
        if running.contains(stem) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        if dry_run || std::fs::remove_file(entry.path()).is_ok() {
            pruned += 1;
        }
    }
    Ok(pruned)
}

/// Result of compressing archived `.jsonl` transcripts for ended agents.
#[derive(Debug, Default)]
pub struct ArchiveCompression {
    pub files: usize,
    pub bytes_saved: u64,
}

/// Gzip-compresses `<data>/agents/<id>/archive/*.jsonl` → `*.jsonl.gz` for ended agents older
/// than `older_than`, respecting `.archive.lock`. On `dry_run`, leaves files untouched and counts
/// candidate `.jsonl` files. `respawn_agent` transparently decompresses `.jsonl.gz` before
/// calling the engine's `restore`.
pub fn compress_ended_archives(
    core: &TxCore,
    snapshot: &GcSnapshot,
    dry_run: bool,
) -> ArchiveCompression {
    let mut summary = ArchiveCompression::default();
    for agent in &snapshot.ended_stale {
        let archive_dir = core.config().archive_directory(&agent.id);
        let Ok(entries) = std::fs::read_dir(&archive_dir) else {
            continue;
        };
        let mut candidates: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') || !name_str.ends_with(".jsonl") {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                candidates.push(entry.path());
            }
        }
        if candidates.is_empty() {
            continue;
        }
        if dry_run {
            summary.files += candidates.len();
            continue;
        }
        let lock_path = archive_dir.join(ARCHIVE_LOCK);
        let Ok(lock_file) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        else {
            continue;
        };
        if lock_file.try_lock().is_err() {
            continue;
        }
        for path in candidates {
            if let Ok(saved) = compress_jsonl_file(&archive_dir, &path) {
                summary.files += 1;
                summary.bytes_saved += saved;
            }
        }
    }
    summary
}

fn compress_jsonl_file(archive_dir: &Path, path: &Path) -> io::Result<u64> {
    let before = std::fs::symlink_metadata(path)?.blocks() * 512;
    let mut source = File::open(path)?;
    let temp = tempfile::Builder::new()
        .prefix(".compress.")
        .suffix(".tmp")
        .tempfile_in(archive_dir)?;
    let mut encoder = GzEncoder::new(temp, Compression::default());
    io::copy(&mut source, &mut encoder)?;
    let temp = encoder.finish()?;
    temp.as_file().sync_all()?;
    let mut gz_os = path.as_os_str().to_owned();
    gz_os.push(".gz");
    let gz_path = PathBuf::from(gz_os);
    temp.persist(&gz_path).map_err(|error| error.error)?;
    let after = std::fs::symlink_metadata(&gz_path)?.blocks() * 512;
    std::fs::remove_file(path)?;
    Ok(before.saturating_sub(after))
}

fn git_output(
    worktree: &Path,
    arguments: &[&str],
    subcommand: &'static str,
) -> Result<String, GcError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(arguments)
        .output()
        .map_err(io_error(worktree))?;
    if !output.status.success() {
        return Err(GcError::Git {
            subcommand,
            directory: worktree.to_owned(),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// Deletes each of `build_outputs` that exists in `worktree` (canonical), unless it is or lies
/// under a symlink, or git tracks something under it; with `dry_run`, only measures. All existing
/// symlink-free paths are checked in a single batched `git ls-files` call. A path that fails is
/// recorded and the rest go on.
pub fn clean(worktree: &Path, build_outputs: &[BuildOutput], dry_run: bool) -> Outcome {
    let mut outcome = Outcome::default();
    let mut candidates: Vec<(&Path, PathBuf, bool)> = Vec::new();
    for output in build_outputs {
        let relative = output.path();
        match inspect_relative_path(worktree, relative) {
            Ok(PathCheck::Missing) => {}
            Ok(PathCheck::Symlink(path)) => {
                outcome.found = true;
                outcome.refusals.push(Refusal {
                    path,
                    reason: "it is a symlink or lies under one",
                });
            }
            Ok(PathCheck::Present { path, is_dir }) => {
                candidates.push((relative, path, is_dir));
            }
            Err(error) => {
                outcome.found = true;
                outcome.failures.push(error);
            }
        }
    }
    if candidates.is_empty() {
        return outcome;
    }
    let relatives: Vec<&Path> = candidates
        .iter()
        .map(|(relative, _, _)| *relative)
        .collect();
    let tracked_paths = match tracked_any(worktree, &relatives) {
        Ok(paths) => paths,
        Err(error) => {
            outcome.found = true;
            outcome.failures.push(error);
            return outcome;
        }
    };
    let mut seen = HashSet::new();
    for (relative, path, is_dir) in candidates {
        if tracked_paths
            .iter()
            .any(|tracked_path| tracked_path.starts_with(relative))
        {
            outcome.found = true;
            outcome.refusals.push(Refusal {
                path,
                reason: "git tracks files under it",
            });
            continue;
        }
        match remove_checked_path(&path, is_dir, dry_run, &mut seen) {
            Ok(bytes) => {
                outcome.found = true;
                outcome.bytes += bytes;
            }
            Err(error) => {
                outcome.found = true;
                outcome.failures.push(error);
            }
        }
    }
    outcome
}

enum PathCheck {
    Missing,
    Symlink(PathBuf),
    Present { path: PathBuf, is_dir: bool },
}

fn inspect_relative_path(worktree: &Path, relative: &Path) -> Result<PathCheck, GcError> {
    // Walk down one name at a time without following links: the config allows plain names only,
    // so a path free of symlinks stays inside the worktree.
    let mut path = worktree.to_owned();
    let mut metadata = None;
    for component in relative.components() {
        path.push(component);
        match std::fs::symlink_metadata(&path) {
            Ok(found) if found.file_type().is_symlink() => {
                return Ok(PathCheck::Symlink(worktree.join(relative)));
            }
            Ok(found) => metadata = Some(found),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PathCheck::Missing);
            }
            Err(source) => return Err(GcError::Io { path, source }),
        }
    }
    Ok(PathCheck::Present {
        path,
        is_dir: metadata.is_some_and(|found| found.is_dir()),
    })
}

fn remove_checked_path(
    path: &Path,
    is_dir: bool,
    dry_run: bool,
    seen: &mut HashSet<(u64, u64)>,
) -> Result<u64, GcError> {
    let bytes = disk_usage(path, seen)?;
    if !dry_run {
        let removed = if is_dir {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        removed.map_err(io_error(path))?;
    }
    Ok(bytes)
}

/// Every tracked file git knows under any of `relatives` in `worktree`, in one `git ls-files` call.
fn tracked_any(worktree: &Path, relatives: &[&Path]) -> Result<Vec<PathBuf>, GcError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["ls-files", "-z", "--"])
        .args(relatives)
        .output()
        .map_err(io_error(worktree))?;
    if !output.status.success() {
        return Err(GcError::Git {
            subcommand: "ls-files",
            directory: worktree.to_owned(),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(OsStr::from_bytes(entry)))
        .collect())
}

/// The bytes allocated on disk under `path`, symlinks not followed; a file with several hard
/// links counts once (`seen` holds device and inode).
fn disk_usage(path: &Path, seen: &mut HashSet<(u64, u64)>) -> Result<u64, GcError> {
    let metadata = std::fs::symlink_metadata(path).map_err(io_error(path))?;
    let mut bytes = 0;
    if seen.insert((metadata.dev(), metadata.ino())) {
        bytes += metadata.blocks() * 512;
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path).map_err(io_error(path))? {
            bytes += disk_usage(&entry.map_err(io_error(path))?.path(), seen)?;
        }
    }
    Ok(bytes)
}

/// `1.7 GB`, `312.0 MB`, `4.0 KB`, `0 B`: decimal units, as `du -h --si` and Finder count.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_in_decimal_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(4096), "4.1 KB");
        assert_eq!(human_size(1_700_000_000), "1.7 GB");
        assert_eq!(human_size(21_000_000_000_000), "21.0 TB");
    }

    #[test]
    fn durations_read_as_minutes() {
        assert_eq!(parse_duration_minutes("30m"), Some(30.0));
        assert_eq!(parse_duration_minutes("2h"), Some(120.0));
        assert_eq!(parse_duration_minutes("90s"), Some(1.5));
        assert_eq!(parse_duration_minutes("1d"), Some(1440.0));
        assert_eq!(parse_duration_minutes("45"), Some(45.0));
        assert_eq!(parse_duration_minutes("1.5h"), Some(90.0));
        assert_eq!(parse_duration_minutes("soon"), None);
        assert_eq!(parse_duration_minutes("-5m"), None);
    }
}
