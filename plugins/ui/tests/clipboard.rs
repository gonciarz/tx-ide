//! Where `conf/tmux.conf` sends a copy: the system clipboard's own program for the session the
//! server starts in. Each case is a tmux server of its own on that file, with only stand-ins of
//! the clipboard programs on its PATH.

use std::path::{Path, PathBuf};
use std::process::Command;

const CONF: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/conf/tmux.conf");

/// The tmux on the suite's PATH, found before the server's PATH is the stand-ins alone.
fn tmux() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("tmux"))
        .find(|path| path.is_file())
        .expect("tmux on PATH")
}

/// The copy command and the `pane-set-clipboard` hook of a server started with `display` (its
/// WAYLAND_DISPLAY and DISPLAY), where `programs` are on PATH.
fn clipboard(display: &[(&str, &str)], programs: &[&str]) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for program in programs {
        stand_in(&bin.join(program));
    }
    let output = Command::new(tmux())
        .env_clear()
        .env("PATH", &bin)
        .env("HOME", dir.path())
        .env("TERM", "xterm-256color")
        .envs(display.iter().copied())
        .arg("-S")
        .arg(dir.path().join("sock"))
        .args(["-f", CONF, "new-session", "-d", "read line", ";"])
        .args(["show", "-sv", "copy-command", ";"])
        .args(["show-hooks", "-g", "pane-set-clipboard", ";"])
        .arg("kill-server")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let (command, hook) = stdout.split_once('\n').unwrap_or((&stdout, ""));
    (command.to_owned(), hook.trim().to_owned())
}

fn stand_in(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, "#!/bin/sh\ncat >/dev/null\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

const WAYLAND: [(&str, &str); 2] = [("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")];
const X11: [(&str, &str); 1] = [("DISPLAY", ":0")];

/// A case: its name, the session's display, the programs on PATH, the copy command they give.
type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str], &'a str);

#[test]
fn each_desktop_gets_its_own_clipboard_program() {
    tx_tests::require_tmux!();
    let all = ["pbcopy", "wl-copy", "xclip", "xsel"];
    let cases: [Case; 7] = [
        ("macOS", &X11, &all, "pbcopy"),
        ("Wayland", &WAYLAND, &all[1..], "wl-copy"),
        (
            "Xwayland, no wl-copy",
            &WAYLAND,
            &all[2..],
            "xclip -in -selection clipboard",
        ),
        ("X11", &X11, &all[1..], "xclip -in -selection clipboard"),
        ("X11, no xclip", &X11, &all[3..], "xsel --clipboard --input"),
        ("X11, none", &X11, &[], ""),
        ("no desktop (ssh)", &[], &all[1..], ""),
    ];
    for (name, display, programs, expected) in cases {
        let (command, hook) = clipboard(display, programs);
        assert_eq!(command, expected, "{name}: copy-command");
        if expected.is_empty() {
            // An unset hook is listed by its name alone.
            assert!(!hook.contains("run-shell"), "{name}: hook {hook:?}");
        } else {
            assert!(
                hook.contains(&format!("| {expected}")),
                "{name}: hook {hook:?}"
            );
        }
    }
}
