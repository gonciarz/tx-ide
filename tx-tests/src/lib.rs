//! Shared CLI and tmux sandbox harness for plugin tests and workspace-level integration suites.
//!
//! Single-plugin crates call [`Cli::with_plugins`] (or [`Cli::with_plugins_and_fake_engine`]) so
//! they only build `tx-core` and their own plugin package. Cross-plugin and full-IDE suites in
//! `tx-tests/tests/` call [`Cli::new`] / [`Cli::shipped`] to link every shipped plugin bundle.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};

use tx_core::plugin::Manifest;

/// The workspace root (`tx-tests`'s parent directory).
pub fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tx-tests lives under the workspace root")
}

/// `<target>/<profile>`: where Cargo places built binaries for the current test process.
pub fn binaries_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let executable = std::env::current_exe().expect("current test executable path");
        profile_directory(&executable).to_path_buf()
    })
}

/// The `<target>/<profile>` a test `executable` was built in. Cargo runs it from `deps/` in
/// there, or, when it keeps a directory per package, from `build/<package>/<hash>/out/`.
fn profile_directory(executable: &Path) -> &Path {
    let named = |directory: &Path, name: &str| directory.file_name() == Some(OsStr::new(name));
    let directory = executable.parent().expect("test executable parent");
    if named(directory, "deps") {
        return directory.parent().expect("profile dir");
    }
    match directory.ancestors().nth(3) {
        Some(build) if named(directory, "out") && named(build, "build") => {
            build.parent().expect("profile dir")
        }
        _ => directory,
    }
}

fn built_packages() -> &'static Mutex<HashSet<String>> {
    static BUILT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    BUILT.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Ensures the binaries of `packages` are built in [`binaries_dir`], serialized across concurrent
/// test processes with a lockfile and memoized in-process per package name.
pub fn ensure_bins(packages: &[&str]) {
    let mut guard = built_packages().lock().unwrap();
    if guard.contains("*") {
        return;
    }
    let missing: Vec<&str> = packages
        .iter()
        .copied()
        .filter(|package| !guard.contains(*package))
        .collect();
    if missing.is_empty() {
        return;
    }
    let mut arguments: Vec<String> = vec!["build".to_owned(), "--bins".to_owned()];
    for package in &missing {
        arguments.push("-p".to_owned());
        arguments.push((*package).to_owned());
    }
    run_cargo_build(&arguments);
    for package in missing {
        guard.insert(package.to_owned());
    }
}

/// Ensures every workspace binary is built in [`binaries_dir`].
pub fn ensure_workspace_bins() {
    let mut guard = built_packages().lock().unwrap();
    if guard.contains("*") {
        return;
    }
    run_cargo_build(&[
        "build".to_owned(),
        "--workspace".to_owned(),
        "--bins".to_owned(),
    ]);
    guard.insert("*".to_owned());
}

fn run_cargo_build(base_arguments: &[String]) {
    let binaries = binaries_dir();
    let workspace = workspace_root();
    let lock = std::fs::File::create(binaries.join("tx-tests-build.lock")).unwrap();
    lock.lock().unwrap();

    let mut build = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    build
        .args(base_arguments)
        .arg("--target-dir")
        .arg(binaries.parent().unwrap())
        .current_dir(workspace);
    match binaries.file_name().unwrap().to_str().unwrap() {
        "debug" => {}
        "release" => {
            build.arg("--release");
        }
        profile => {
            build.args(["--profile", profile]);
        }
    }
    let output = build.output().unwrap();
    assert!(
        output.status.success(),
        "cargo {}: {}",
        base_arguments.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Path to the built `tx` binary (building `tx-core` bins on first call).
pub fn tx_bin() -> PathBuf {
    ensure_bins(&["tx-core"]);
    binaries_dir().join("tx")
}

/// Path to the built `txi` binary (building `tx-core` bins on first call).
pub fn txi_bin() -> PathBuf {
    ensure_bins(&["tx-core"]);
    binaries_dir().join("txi")
}

/// The Cargo package name declared in `plugins/<id>/Cargo.toml`, if the plugin is a Rust crate.
fn plugin_package_name(plugin_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(plugin_dir.join("Cargo.toml")).ok()?;
    let mut in_package = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package
            && let Some(rest) = line.strip_prefix("name")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            return Some(value.trim().trim_matches('"').to_owned());
        }
    }
    None
}

/// The plugin root every full-IDE sandbox shares: `<target>/<profile>/tx-shipped/<id>/` for each
/// `plugins/<id>/plugin.yaml` of the workspace, holding links to the manifest, every resource, and
/// every program a `bin` names.
pub fn shipped() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(link_shipped)
}

fn link_shipped() -> PathBuf {
    ensure_workspace_bins();
    let binaries = binaries_dir();
    let workspace = workspace_root();
    let lock = std::fs::File::create(binaries.join("tx-shipped.lock")).unwrap();
    lock.lock().unwrap();

    let root = binaries.join("tx-shipped");
    std::fs::create_dir_all(&root).unwrap();
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(workspace.join("plugins")).unwrap() {
        let source = entry.unwrap().path();
        if !source.join("plugin.yaml").is_file() {
            continue;
        }
        let id = link_bundle(&source, &root, binaries);
        ids.push(id);
    }
    for entry in std::fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        if !ids.contains(&entry.file_name().to_string_lossy().into_owned()) {
            std::fs::remove_dir_all(entry.path()).unwrap();
        }
    }
    root
}

/// Links one plugin bundle from `source` (`plugins/<id>`) into `root/<id>/`. Returns the plugin id.
fn link_bundle(source: &Path, root: &Path, binaries: &Path) -> String {
    let manifest_file = source.join("plugin.yaml");
    let manifest = Manifest::read(&manifest_file).unwrap_or_else(|error| panic!("{error}"));
    let bundle = root.join(&manifest.id);
    link(&manifest_file, &bundle.join("plugin.yaml"));
    for resource in &manifest.resources {
        link(&source.join(resource), &bundle.join(resource));
    }
    for bin in manifest.bins() {
        let script = source.join("bin").join(bin);
        let program = if script.is_file() {
            script
        } else {
            binaries.join(bin)
        };
        link(&program, &bundle.join("bin").join(bin));
    }
    manifest.id
}

/// Makes `link` a symbolic link to `target`, atomically and only when it does not already match.
fn link(target: &Path, link_path: &Path) {
    if std::fs::read_link(link_path).is_ok_and(|current| current == target) {
        return;
    }
    let directory = link_path.parent().unwrap();
    std::fs::create_dir_all(directory).unwrap();
    let temporary = directory.join(format!(".link-{}", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    std::os::unix::fs::symlink(target, &temporary).unwrap();
    std::fs::rename(&temporary, link_path).unwrap();
}

/// `--plugin-dir DIR` for each of `dirs`.
pub fn plugin_flags(dirs: &[PathBuf]) -> Vec<std::ffi::OsString> {
    dirs.iter()
        .flat_map(|dir| ["--plugin-dir".into(), dir.clone().into_os_string()])
        .collect()
}

/// Writes a plugin of a test's own into `root`: `<root>/<id>/plugin.yaml` with `manifest`, and
/// each of `programs` (a name and the body of a `#!/bin/sh` script) under its `bin/`.
pub fn write_plugin(root: &Path, id: &str, manifest: &str, programs: &[(&str, &str)]) -> PathBuf {
    let directory = root.join(id);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("plugin.yaml"), manifest).unwrap();
    if !programs.is_empty() {
        shim_path_in(&directory.join("bin"), programs);
    }
    directory
}

/// Whether `tx help` lists `verb` on a line of its own.
pub fn lists_verb(help: &str, verb: &str) -> bool {
    help.lines().any(|line| {
        let line = line.trim_start();
        line == verb || line.starts_with(&format!("{verb} "))
    })
}

pub fn tmux_available() -> bool {
    Command::new("tmux").arg("-V").output().is_ok()
}

/// Whether `python3` runs: the stand-in engine of `fixtures/engine-fake` is a Python script.
pub fn python3_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Takes `WAYLAND_DISPLAY` and `DISPLAY` out of this test process's environment, once, before
/// its first sandbox: every program a test starts (tx, its tmux servers, the panes' hooks)
/// inherits that, so none raises a desktop notification or copies to the clipboard of the
/// desktop the suite runs on.
fn leave_the_desktop_alone() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for name in ["WAYLAND_DISPLAY", "DISPLAY"] {
            // SAFETY: std's environment functions and `Command` hold its environment lock; the
            // tests' own threads read the environment only through them.
            unsafe { std::env::remove_var(name) };
        }
    });
}

/// The shell a suite's `ui attach` panes run with (`SHELL=`): one that reads no start-up file, so
/// the runner's own shell (and the user's files behind it) never takes part. `dash` where the
/// system has it (macOS, Debian); else `/bin/sh`, which keeps to POSIX start-up even when it is
/// bash (Gentoo, Arch, Fedora).
pub fn suite_shell() -> &'static str {
    ["/bin/dash", "/usr/bin/dash", "/bin/sh"]
        .into_iter()
        .find(|path| Path::new(path).exists())
        .unwrap_or("/bin/sh")
}

/// The name tmux reports (`#{pane_current_command}`) for a pane running [`suite_shell`].
pub fn suite_shell_name() -> &'static str {
    let shell = suite_shell();
    shell.rsplit('/').next().unwrap_or(shell)
}

/// Copies the directory `from` to `to`, files with their permissions.
fn copy_directory(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A stand-in for the shipped default agent definition, `developer`, under `config_dir`.
pub fn stand_in_definition(config_dir: &Path) {
    let agents = config_dir.join("harness/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("developer.md"),
        "---\nname: developer\ndescription: stand-in\ntools: Bash, Read, Edit, Write\nroles: [COMMON]\n---\n",
    )
    .unwrap();
}

pub fn directory_flags(dir: &Path) -> Vec<std::ffi::OsString> {
    [
        "--config-dir",
        "--data-dir",
        "--state-dir",
        "--cache-dir",
        "--run-dir",
    ]
    .into_iter()
    .flat_map(|flag| [flag.into(), dir.as_os_str().to_owned()])
    .collect()
}

/// The variables core exports into every session, all naming `dir`.
pub fn directory_environment(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    [
        "TX_CONFIG_DIR",
        "TX_DATA_DIR",
        "TX_STATE_DIR",
        "TX_CACHE_DIR",
        "TX_RUN_DIR",
    ]
    .into_iter()
    .map(|key| (key, dir.to_path_buf()))
    .collect()
}

pub struct Cli {
    pub dir: tempfile::TempDir,
    /// The plugin roots every `tx` of this sandbox is given, in order.
    pub plugin_dirs: Vec<PathBuf>,
}

/// Stand-ins for the roles `tx update` writes: COMMON and REVIEWER.
pub const STAND_IN_ROLES: [&str; 2] = ["COMMON", "REVIEWER"];

/// Marks every core update step as applied in `state`.
pub fn stamp_update_steps(state: &Path) {
    std::fs::create_dir_all(state).unwrap();
    std::fs::write(
        state.join("update-version"),
        format!("{}\n", tx_core::updates::latest()),
    )
    .unwrap();
}

impl Cli {
    fn base() -> tempfile::TempDir {
        leave_the_desktop_alone();
        let dir = tempfile::Builder::new()
            .prefix("tx")
            .tempdir_in("/tmp")
            .unwrap();
        let roles = dir.path().join("default-roles");
        std::fs::create_dir_all(&roles).unwrap();
        for role in STAND_IN_ROLES {
            std::fs::write(roles.join(format!("{role}.md")), "stand-in role\n").unwrap();
        }
        stand_in_definition(&dir.path().join("state"));
        stamp_update_steps(&dir.path().join("state"));
        dir
    }

    /// A sandbox whose plugin roots are the shared [`shipped`] one and then its own
    /// `<config>/plugins`: every shipped plugin runs as its own program.
    pub fn new() -> Self {
        Self::shipped()
    }

    /// Same as [`Self::new`]: every shipped plugin in the workspace is active.
    pub fn shipped() -> Self {
        let dir = Self::base();
        let plugin_dirs = vec![
            shipped().to_path_buf(),
            dir.path().join("state").join("plugins"),
        ];
        Self { dir, plugin_dirs }
    }

    /// A sandbox with only the named workspace plugins (under `plugins/<id>`) linked into a
    /// scoped plugin root, plus the sandbox's own `<config>/plugins`. Builds only `tx-core` and
    /// the named plugins' packages.
    pub fn with_plugins(ids: &[&str]) -> Self {
        let workspace = workspace_root();
        let mut packages: Vec<String> = vec!["tx-core".to_owned()];
        for id in ids {
            let source = workspace.join("plugins").join(id);
            assert!(
                source.join("plugin.yaml").is_file(),
                "no plugin bundle at {}",
                source.display()
            );
            if let Some(package) = plugin_package_name(&source) {
                packages.push(package);
            }
        }
        let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
        ensure_bins(&refs);

        let dir = Self::base();
        let scoped = dir.path().join("scoped-plugins");
        std::fs::create_dir_all(&scoped).unwrap();
        let binaries = binaries_dir();
        for id in ids {
            link_bundle(&workspace.join("plugins").join(id), &scoped, binaries);
        }
        let plugin_dirs = vec![scoped, dir.path().join("state").join("plugins")];
        Self { dir, plugin_dirs }
    }

    /// [`Self::with_plugins`] plus the `engine-fake` fixture plugin installed in `<config>/plugins`.
    pub fn with_plugins_and_fake_engine(ids: &[&str]) -> Self {
        let cli = Self::with_plugins(ids);
        cli.fixture("engine-fake");
        cli
    }

    /// The bundle directory for `id` in this sandbox's first plugin root.
    pub fn bundle_dir(&self, id: &str) -> PathBuf {
        self.plugin_dirs[0].join(id)
    }

    /// The sandbox's own plugin root, `<config>/plugins`: where a test writes a plugin.
    pub fn plugins_dir(&self) -> PathBuf {
        self.state().join("plugins")
    }

    /// A plugin of this sandbox's own: see [`write_plugin`].
    pub fn plugin(&self, id: &str, manifest: &str, programs: &[(&str, &str)]) -> PathBuf {
        write_plugin(&self.plugins_dir(), id, manifest, programs)
    }

    /// Installs the fixture `tx-core/tests/fixtures/<id>` into this sandbox's own plugin root.
    pub fn fixture(&self, id: &str) -> PathBuf {
        let source = workspace_root()
            .join("tx-core/tests/fixtures")
            .join(id);
        let directory = self.plugins_dir().join(id);
        copy_directory(&source, &directory);
        directory
    }

    /// `--profile-dir` for the stand-in default roles, then the state dir's own roles, which win.
    pub fn role_flags(&self) -> Vec<std::ffi::OsString> {
        vec![
            "--profile-dir".into(),
            self.dir.path().join("default-roles").into_os_string(),
            "--profile-dir".into(),
            self.state().join("harness/roles").into_os_string(),
        ]
    }

    pub fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// The directory flags and the plugin roots, space-separated, as a shell command line
    /// carries them.
    pub fn arguments(&self) -> String {
        directory_flags(&self.state())
            .iter()
            .chain(&plugin_flags(&self.plugin_dirs))
            .map(|word| word.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn write_yaml(&self, text: &str) {
        std::fs::create_dir_all(self.state()).unwrap();
        std::fs::write(self.state().join("config.yaml"), text).unwrap();
    }

    pub fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(tx_bin());
        command
            .args(directory_flags(&self.state()))
            .args(plugin_flags(&self.plugin_dirs))
            .args(self.role_flags())
            .args(args)
            .env_remove("TMUX")
            .env_remove("TX_SESSION_ID")
            .env("CLAUDE_CONFIG_DIR", self.claude_config_dir());
        for (key, value) in env {
            command.env(key, value);
        }
        command
    }

    pub fn run(&self, args: &[&str], env: &[(&str, &str)], stdin: &str) -> Output {
        let mut child = self
            .command(args, env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// The plugin roots as one value, the way a session carries them (`TX_PLUGIN_PATH`).
    pub fn plugin_path(&self) -> String {
        self.plugin_dirs
            .iter()
            .map(|dir| dir.to_string_lossy())
            .collect::<Vec<_>>()
            .join(":")
    }

    /// `txi` against this state dir, the way a hook inside a session runs it.
    pub fn txi(&self, args: &[&str], env: &[(&str, &str)], stdin: &str) -> Output {
        let mut command = self.txi_command(args, env);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// The `txi` of [`Self::txi`] not yet started, for a test that watches it run.
    pub fn txi_command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(txi_bin());
        command
            .args(args)
            .envs(directory_environment(&self.state()))
            .env("TX_PLUGIN_PATH", self.plugin_path())
            .env_remove("TX_TMUX_SOCKET")
            .env_remove("TMUX")
            .env_remove("TX_SESSION_ID");
        for (key, value) in env {
            command.env(key, value);
        }
        command
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args, &[], "");
        assert!(
            output.status.success(),
            "tx {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// [`Self::ok`] with [`engine_clis_path`] as `PATH`.
    pub fn ok_with_engine_clis(&self, args: &[&str]) -> String {
        let path = engine_clis_path(self.dir.path());
        let output = self.run(args, &[("PATH", path.as_str())], "");
        assert!(
            output.status.success(),
            "tx {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub fn fails(&self, args: &[&str], code: i32) -> String {
        let output = self.run(args, &[], "");
        assert_eq!(
            output.status.code(),
            Some(code),
            "tx {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    pub fn sock(&self) -> PathBuf {
        self.state().join("tmux.sock")
    }

    /// A second tmux server standing in for "the user's own tmux".
    pub fn outer_sock(&self) -> PathBuf {
        self.dir.path().join("outer.sock")
    }

    /// Run `command` in a pane of the outer server (its `$TMUX` names the outer socket).
    pub fn in_outer_pane(&self, command: &str) {
        let outer = |args: &[&str]| {
            Command::new("tmux")
                .arg("-S")
                .arg(self.outer_sock())
                .args(["-f", "/dev/null"])
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap()
        };
        assert!(
            outer(&[
                "new-session",
                "-d",
                "-s",
                "outer",
                "-x",
                "120",
                "-y",
                "40",
                "sh"
            ])
            .status
            .success()
        );
        assert!(
            outer(&["send-keys", "-t", "=outer:", command, "Enter"])
                .status
                .success()
        );
    }

    /// Poll `probe` for up to `seconds`.
    pub fn wait_for(&self, seconds: u64, mut probe: impl FnMut() -> bool) -> bool {
        for _ in 0..seconds * 10 {
            if probe() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        probe()
    }

    pub fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-S")
            .arg(self.sock())
            .args(args)
            .env_remove("TMUX")
            .output()
            .unwrap()
    }

    pub fn tmux_out(&self, args: &[&str]) -> String {
        String::from_utf8_lossy(&self.tmux(args).stdout)
            .trim()
            .to_owned()
    }

    /// A directory of stand-in executables under `<dir>/shim`, returned as a PATH value that
    /// puts it first.
    pub fn shim_path(&self, shims: &[(&str, &str)]) -> String {
        shim_path_in(&self.dir.path().join("shim"), shims)
    }

    /// A `claude` that just stays alive, so agent sessions can be created without the engine.
    pub fn fake_claude_path(&self) -> String {
        self.shim_path(&[("claude", "exec sleep 60")])
    }

    /// `<dir>/claude-config`, made so trust seeding never reaches `~/.claude.json`.
    pub fn claude_config_dir(&self) -> PathBuf {
        let dir = self.dir.path().join("claude-config");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A git repository with one commit under `<dir>/<name>`: an agent's starting checkout.
    pub fn repository(&self, name: &str) -> PathBuf {
        repository_at(&self.dir.path().join(name))
    }

    /// `<data>/worktrees`, canonical: where every agent's worktree lands.
    pub fn worktrees_dir(&self) -> PathBuf {
        let dir = self.state().join("worktrees");
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    /// A Claude agent named `name`, started from a fresh repository `<dir>/<name>` with the
    /// fake `claude` on PATH; its id.
    pub fn create(&self, name: &str) -> String {
        let cwd = self.repository(name);
        let path = self.fake_claude_path();
        let output = self.run(
            &[
                "create",
                name,
                "--cwd",
                cwd.to_str().unwrap(),
                "--engine",
                "claude",
                "--prompt",
                "start",
            ],
            &[("PATH", path.as_str())],
            "",
        );
        assert!(
            output.status.success(),
            "tx create {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A stand-in `engine-fake` agent named `name`, started from a fresh repository `<dir>/<name>`;
    /// its id. Requires `engine-fake` to be installed (e.g., [`Self::with_plugins_and_fake_engine`]).
    pub fn create_fake(&self, name: &str) -> String {
        let cwd = self.repository(name);
        self.ok(&[
            "create",
            name,
            "--cwd",
            cwd.to_str().unwrap(),
            "--engine",
            "fake",
            "--prompt",
            "start",
        ])
        .trim()
        .to_owned()
    }
}

impl Default for Cli {
    fn default() -> Self {
        Self::new()
    }
}

/// The CLIs the shipped engine plugins `need`.
const ENGINE_CLIS: [&str; 4] = ["agy", "claude", "codex", "cursor-agent"];

/// A stand-in for every shipped engine's CLI under `<dir>/engine-clis`, as a PATH value that puts
/// them first.
pub fn engine_clis_path(dir: &Path) -> String {
    let shims: Vec<(&str, &str)> = ENGINE_CLIS
        .iter()
        .map(|program| (*program, "exec sleep 60"))
        .collect();
    shim_path_in(&dir.join("engine-clis"), &shims)
}

/// Stand-in executables (`#!/bin/sh` scripts with the given bodies) written into `dir`, returned
/// as a PATH value that puts `dir` first.
pub fn shim_path_in(dir: &Path, shims: &[(&str, &str)]) -> String {
    std::fs::create_dir_all(dir).unwrap();
    for (name, body) in shims {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    }
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// A git repository with one commit at `repository` (created if missing, left alone if it is one
/// already): an agent's starting checkout, isolated from the host's git config.
pub fn repository_at(repository: &Path) -> PathBuf {
    if repository.join(".git").exists() {
        return repository.to_path_buf();
    }
    std::fs::create_dir_all(repository).unwrap();
    std::fs::write(repository.join("README.md"), "hello\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "README.md"],
        &["commit", "-q", "-m", "init"],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(repository)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    repository.to_path_buf()
}

impl Cli {
    /// Ends the sandbox's servers and the programs that detached from them, and waits until they
    /// are gone. For a test with stand-in executables: a program that outlives the sandbox finds
    /// the real ones on its PATH.
    pub fn end_background_programs(&self) {
        self.kill_servers();
        let sandbox = self.dir.path().to_string_lossy().into_owned();
        let _ = Command::new("pkill").args(["-f", &sandbox]).status();
        let ended = self.wait_for(10, || {
            let running = Command::new("pgrep")
                .args(["-f", &sandbox])
                .output()
                .unwrap();
            running.stdout.is_empty()
        });
        assert!(
            ended || std::thread::panicking(),
            "programs of {sandbox} still run"
        );
    }

    fn kill_servers(&self) {
        for sock in [self.state().join("tmux.sock"), self.outer_sock()] {
            let _ = Command::new("tmux")
                .arg("-S")
                .arg(sock)
                .arg("kill-server")
                .output();
        }
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        self.kill_servers();
    }
}

#[macro_export]
macro_rules! require_tmux {
    () => {
        if !$crate::tmux_available() {
            eprintln!("tmux not available; skipping");
            return;
        }
    };
}

#[macro_export]
macro_rules! require_python3 {
    () => {
        if !$crate::python3_available() {
            eprintln!("python3 not available; skipping");
            return;
        }
    };
}

/// The record's `state`: `starting`, `idle`, `working` or `ended`.
pub fn state_of(cli: &Cli, token: &str) -> String {
    let json: serde_json::Value = serde_json::from_str(&cli.ok(&["show", token])).unwrap();
    json["state"].as_str().unwrap().to_owned()
}

/// Where a session runs: its record's `working_directory`, the agent's worktree.
pub fn cwd_of(cli: &Cli, token: &str) -> PathBuf {
    let json: serde_json::Value = serde_json::from_str(&cli.ok(&["show", token])).unwrap();
    PathBuf::from(json["working_directory"].as_str().unwrap())
}

/// `<data>/agents/<id>/agent.json`: where the record of `id` lives.
pub fn record_path(cli: &Cli, id: &str) -> PathBuf {
    cli.state().join("agents").join(id).join("agent.json")
}

/// Writes a version-2 record of an ended agent by hand.
pub fn plant_record(cli: &Cli, id: &str, name: &str, engine: &str) -> PathBuf {
    let path = record_path(cli, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::json!({
            "version": 2, "id": id, "name": name, "engine": engine, "working_directory": "/",
            "roles": [], "state": "ended", "created_at": 1.0, "last_modified_at": 2.0,
            "archived_at": null, "tags": [], "parent_id": null,
        })
        .to_string(),
    )
    .unwrap();
    path
}

pub fn pane_id_of(cli: &Cli, name: &str) -> String {
    cli.tmux_out(&[
        "display-message",
        "-p",
        "-t",
        &format!("={name}:"),
        "#{pane_id}",
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_directory_is_found_in_every_layout_cargo_has() {
        for (executable, profile) in [
            ("/w/target/debug/deps/cli-1", "/w/target/debug"),
            ("/w/target/debug/build/tx/1/out/cli-1", "/w/target/debug"),
            ("/w/target/debug/cli", "/w/target/debug"),
            // A package, and a directory around the workspace, may have Cargo's own names.
            ("/w/target/debug/build/build/1/out/cli-1", "/w/target/debug"),
            ("/w/target/debug/build/deps/1/out/cli-1", "/w/target/debug"),
            ("/build/w/target/release/cli", "/build/w/target/release"),
            ("/deps/w/target/debug/deps/cli-1", "/deps/w/target/debug"),
        ] {
            assert_eq!(
                profile_directory(Path::new(executable)),
                Path::new(profile),
                "{executable}"
            );
        }
    }
}
