//! `packaging/check-release-tag.sh`: only a tag on `main` that names the workspace's version is
//! released. Each test tags a commit of a throwaway repository that has an `origin/main`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/check-release-tag.sh")
}

fn git(repository: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(arguments)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {arguments:?}: {output:?}");
}

/// Version 1.2.3 on `develop`, merged into `main` the way a release is, and `main` checked out.
fn released() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path();
    git(repository, &["init", "-q", "-b", "main"]);
    git(repository, &["commit", "-q", "--allow-empty", "-m", "start"]);
    git(repository, &["switch", "-q", "-c", "develop"]);
    std::fs::write(
        repository.join("Cargo.toml"),
        "[workspace.package]\nversion = \"1.2.3\"\n\n[workspace.dependencies]\nserde = { version = \"1\" }\n",
    )
    .unwrap();
    git(repository, &["add", "Cargo.toml"]);
    git(repository, &["commit", "-q", "-m", "version 1.2.3"]);
    git(repository, &["switch", "-q", "main"]);
    git(repository, &["merge", "-q", "--no-ff", "-m", "release", "develop"]);
    git(repository, &["update-ref", "refs/remotes/origin/main", "main"]);
    directory
}

/// The exit code and what was printed for `tag` on the commit that is checked out.
fn check(repository: &Path, tag: &str) -> (bool, String) {
    let output = Command::new("bash")
        .arg(script())
        .arg(tag)
        .current_dir(repository)
        .output()
        .unwrap();
    let printed = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8(printed).unwrap(),
    )
}

#[test]
fn the_release_commit_with_its_own_version_passes() {
    let repository = released();
    let (passed, printed) = check(repository.path(), "v1.2.3");
    assert!(passed, "{printed}");
}

#[test]
fn a_tag_that_does_not_name_the_version_is_refused() {
    let repository = released();
    for tag in ["v1.2.4", "1.2.3", "v1.2.3-rc1"] {
        let (passed, printed) = check(repository.path(), tag);
        assert!(!passed && printed.contains("1.2.3"), "{tag}: {printed}");
    }
}

/// The commit of `develop` became part of `main`'s history with the merge, and carries the same
/// version. It is still not the release.
#[test]
fn a_commit_that_reached_main_only_through_the_merge_is_refused() {
    let repository = released();
    git(repository.path(), &["switch", "-q", "develop"]);
    let (passed, printed) = check(repository.path(), "v1.2.3");
    assert!(!passed && printed.contains("main"), "{printed}");
}

#[test]
fn a_commit_that_is_not_on_main_at_all_is_refused() {
    let repository = released();
    git(repository.path(), &["commit", "-q", "--allow-empty", "-m", "later"]);
    let (passed, printed) = check(repository.path(), "v1.2.3");
    assert!(!passed && printed.contains("main"), "{printed}");
}
