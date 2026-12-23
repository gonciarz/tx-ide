//! What the remote refreshes leave behind in a view that stays open, with a stand-in for `tx`.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tx_client::remote::{
    self, REMOTE_ARTIFACT_WATCH_VERB, REMOTE_SYNC_VERB, REMOTE_VERB, cache_directory,
    host_directory,
};
use tx_core::{
    CoreConfig, Directories, Plugin, PluginConfig, PluginError, Registry, RemoteHost, TxCore, Verb,
    VerbError, VerbIo,
};

struct NamedVerb(&'static str);

impl Verb for NamedVerb {
    fn name(&self) -> &str {
        self.0
    }

    fn usage(&self) -> &str {
        self.0
    }

    fn run(&self, _: &TxCore, _: &mut VerbIo<'_>, _: &[String]) -> Result<i32, VerbError> {
        unreachable!("the stand-in runs instead")
    }
}

struct RemoteVerbs;

impl Plugin for RemoteVerbs {
    fn id(&self) -> &'static str {
        "remote"
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        for name in [REMOTE_VERB, REMOTE_SYNC_VERB, REMOTE_ARTIFACT_WATCH_VERB] {
            registry.verb(Arc::new(NamedVerb(name)));
        }
        Ok(())
    }
}

fn core_with_host(directory: &Path, host: &str) -> TxCore {
    tx_core::sdk::set_tx_bin(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stand-in-tx"));
    let mut config = CoreConfig::new(Directories::under(directory));
    config
        .remotes
        .insert(host.to_owned(), RemoteHost::new("example.host"));
    let mut core = TxCore::open(config).unwrap();
    core.plug(vec![Box::new(RemoteVerbs)], &PluginConfig::default())
        .unwrap();
    std::fs::create_dir_all(directory.join("cache")).unwrap();
    core
}

fn calls(directory: &Path) -> Vec<String> {
    std::fs::read_to_string(directory.join("cache/calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn count(directory: &Path, call: &str) -> usize {
    calls(directory)
        .iter()
        .filter(|line| line.starts_with(call))
        .count()
}

/// Long enough for a program that was started to write its call.
fn settle() {
    std::thread::sleep(Duration::from_millis(300));
}

fn eventually(expected: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "never happened: {expected}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn dead_children() -> usize {
    let listed = Command::new("ps")
        .args(["-A", "-o", "ppid=,stat="])
        .output()
        .unwrap();
    let parent = std::process::id().to_string();
    String::from_utf8(listed.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.trim().split_once(char::is_whitespace))
        .filter(|(ppid, state)| *ppid == parent && state.trim().starts_with('Z'))
        .count()
}

/// Whether the refresh that dated `stamp` has ended.
fn is_unlocked(stamp: &Path) -> bool {
    let file = std::fs::File::open(stamp).unwrap();
    // Closing the file is not enough: a program that another test is starting may hold a copy.
    file.try_lock().is_ok() && file.unlock().is_ok()
}

fn set_age(stamp: &Path, modified: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(stamp)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

fn a_minute_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(60)
}

#[test]
fn ended_programs_are_reaped() {
    let temporary = tempfile::tempdir().unwrap();
    let core = core_with_host(temporary.path(), "offline");
    for _ in 0..5 {
        remote::ensure_artifact_watcher(&core, "offline");
    }
    remote::trigger_artifacts_refresh(&core, "offline", None);
    remote::trigger_refresh(&core);
    eventually("every program ran", || calls(temporary.path()).len() >= 8);
    eventually("no dead process is left", || dead_children() == 0);
}

#[test]
fn a_view_that_redraws_leaves_starting_watchers_to_the_sync() {
    let temporary = tempfile::tempdir().unwrap();
    let core = core_with_host(temporary.path(), "offline");
    for _ in 0..5 {
        remote::trigger_refresh(&core);
    }
    eventually("the sync ran", || !calls(temporary.path()).is_empty());
    settle();
    assert_eq!(calls(temporary.path()), [REMOTE_SYNC_VERB]);
}

#[test]
fn a_host_that_hangs_has_one_artifacts_refresh_at_a_time() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path();
    let core = core_with_host(directory, "hanging");
    let refresh = || {
        remote::trigger_artifacts_refresh(&core, "hanging", Some("worker"));
    };
    let stamp = host_directory(&core, "hanging").join(".artifacts-refresh");
    refresh();
    eventually("the first refresh runs", || {
        count(directory, REMOTE_SYNC_VERB) == 1
    });
    for _ in 0..3 {
        set_age(&stamp, a_minute_ago());
        refresh();
    }
    settle();
    assert_eq!(count(directory, REMOTE_SYNC_VERB), 1);

    std::fs::write(directory.join("cache/release"), "").unwrap();
    eventually("the first refresh ends", || is_unlocked(&stamp));
    set_age(&stamp, a_minute_ago());
    refresh();
    eventually("the next refresh runs", || {
        count(directory, REMOTE_SYNC_VERB) == 2
    });
}

/// Not a test of its own: what the stand-in runs as the sync of the host `watched`.
#[test]
#[ignore = "run by the stand-in tx"]
fn start_the_watcher() {
    if let Some(directory) = std::env::var_os("WATCHED_DIRECTORY") {
        let core = core_with_host(Path::new(&directory), "watched");
        remote::ensure_artifact_watcher(&core, "watched");
    }
}

#[test]
fn a_watcher_outlives_the_sync_that_started_it_without_holding_the_next_one_back() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path();
    let core = core_with_host(directory, "watched");
    let this_program = std::env::current_exe().unwrap();
    std::os::unix::fs::symlink(this_program, directory.join("cache/test-program")).unwrap();
    let refresh = || remote::trigger_artifacts_refresh(&core, "watched", None);
    let stamp = host_directory(&core, "watched").join(".artifacts-refresh");
    refresh();
    // One was started from here and one by the sync.
    eventually("both watchers run", || {
        count(directory, REMOTE_ARTIFACT_WATCH_VERB) == 2
    });
    eventually("the sync ends", || is_unlocked(&stamp));
    set_age(&stamp, a_minute_ago());
    refresh();
    eventually("the next sync runs", || {
        count(directory, REMOTE_SYNC_VERB) == 2
    });
    assert_eq!(count(directory, "ended _remote-artifact-watch"), 0);

    std::fs::write(directory.join("cache/release"), "").unwrap();
    eventually("the watcher the sync left behind was still running", || {
        count(directory, "ended _remote-artifact-watch") >= 2
    });
}

#[test]
fn a_stamp_from_the_future_does_not_hold_a_refresh_back() {
    let temporary = tempfile::tempdir().unwrap();
    let core = core_with_host(temporary.path(), "offline");
    let stamp = cache_directory(&core).join(".refresh");
    std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    std::fs::write(&stamp, "").unwrap();
    set_age(&stamp, SystemTime::now() + Duration::from_secs(3600));
    remote::trigger_refresh(&core);
    eventually("the sync ran", || {
        calls(temporary.path()).contains(&REMOTE_SYNC_VERB.to_owned())
    });
}
