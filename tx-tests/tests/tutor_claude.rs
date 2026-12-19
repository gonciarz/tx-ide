//! `tutor` + `engine-claude` integration: lesson checks against spawned Claude workers.

use std::path::PathBuf;
use std::process::Output;

use tx_tests::Cli;

struct Tutor {
    cli: Cli,
    path: String,
}

impl Tutor {
    fn new() -> Self {
        let cli = Cli::shipped();
        let path = cli.shim_path(&[("nvim", "exec sleep 60"), ("claude", "exec sleep 60")]);
        Self { cli, path }
    }
    fn project(&self) -> PathBuf {
        self.cli.dir.path().join("project")
    }
    fn run(&self, args: &[&str], stdin: &str) -> Output {
        self.cli.run(args, &[("PATH", self.path.as_str())], stdin)
    }
    fn ok(&self, args: &[&str], stdin: &str) -> String {
        let output = self.run(args, stdin);
        assert!(
            output.status.success(),
            "tx {args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
    fn code(&self, args: &[&str], stdin: &str) -> (Option<i32>, String, String) {
        let output = self.run(args, stdin);
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
    fn start(&self) -> String {
        let project = self.project();
        self.ok(
            &[
                "tutor",
                "start",
                "python",
                "--dir",
                project.to_str().unwrap(),
                "--detach",
            ],
            "",
        )
    }
    fn create(&self, args: &[&str]) {
        let cwd = self.project();
        let mut argv = vec!["create"];
        argv.extend_from_slice(&args[..1]);
        argv.extend(["--cwd", cwd.to_str().unwrap()]);
        argv.extend_from_slice(&args[1..]);
        self.ok(&argv, "");
    }
}

/// Gate: the session checks pass against a spawned worker (lesson 5: a Claude worker tagged
/// `tutor`), and lesson 3's against a session tagged `http-tutor`.
#[test]
fn session_checks_pass_against_a_spawned_worker() {
    tx_tests::require_tmux!();
    let tutor = Tutor::new();
    tutor.start();
    tutor.ok(&["tutor", "goto", "03"], "");
    let (code, out, _) = tutor.code(&["tutor", "check"], "");
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("expected at least 1 matching sessions, found 0"),
        "{out}"
    );
    tutor.create(&[
        "server",
        "--tag",
        "http-tutor",
        "--engine",
        "claude",
        "--prompt",
        "start",
    ]);
    let out = tutor.ok(&["tutor", "check"], "");
    assert!(out.contains("✓ server is tagged http-tutor"), "{out}");

    tutor.ok(&["tutor", "goto", "05-spawn-worker"], "");
    let (code, out, _) = tutor.code(&["tutor", "check"], "");
    assert_eq!(
        code,
        Some(1),
        "an agent without the tutor tag is not a worker: {out}"
    );
    tutor.create(&[
        "worker", "--engine", "claude", "--prompt", "start", "--tag", "tutor",
    ]);
    let out = tutor.ok(&["tutor", "check"], "");
    assert!(
        out.contains("✓ a Claude worker tagged tutor exists"),
        "{out}"
    );
    assert!(out.contains("Lesson 6/13"), "{out}");

    // Lesson 13: the worker must be stopped.
    tutor.ok(&["tutor", "goto", "13"], "");
    let (code, out, _) = tutor.code(&["tutor", "check"], "");
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("expected no matching sessions, found: worker"),
        "{out}"
    );
    tutor.ok(&["stop", "worker"], "");
    let out = tutor.ok(&["tutor", "check"], "");
    assert!(
        out.contains("You finished the Python (stdlib http.server) tutorial."),
        "{out}"
    );
}
