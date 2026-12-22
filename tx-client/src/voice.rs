//! External voice dictation trigger (`M` in message drawers).
//!
//! Reads `plugins.ui.settings.voice` from `config.yaml` via `core.plugin_settings("ui")`:
//! - `null` / `true` / omitted ([`VoiceConfig::Auto`]): auto-detects Handy (`handy` on `$PATH`
//!   or `/Applications/Handy.app/Contents/MacOS/handy`) and runs it with `--toggle-transcription`.
//! - `false` ([`VoiceConfig::Disabled`]): disabled even when Handy is installed.
//! - String or argv list ([`VoiceConfig::Command`]): explicit command and arguments.
//!
//! Spawns asynchronously and reaps the child process in a background thread so the TUI never
//! blocks or accumulates zombies.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;
use tx_core::TxCore;

const UI_PLUGIN_ID: &str = "ui";
const VOICE_SETTING_KEY: &str = "voice";
const HANDY_BINARY: &str = "handy";
const HANDY_APP_PATH: &str = "/Applications/Handy.app/Contents/MacOS/handy";
const HANDY_TOGGLE_FLAG: &str = "--toggle-transcription";
const HANDY_CANCEL_FLAG: &str = "--cancel";

/// `plugins.ui.settings.voice`: external voice dictation command triggered by `M`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum VoiceConfig {
    #[default]
    Auto,
    Disabled,
    Command(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum VoiceValue {
    Flag(bool),
    Line(String),
    Arguments(Vec<String>),
}

fn split_command_line(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut token_started = false;

    for character in line.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            token_started = true;
            continue;
        }
        match quote {
            Some('\'') => {
                if character == '\'' {
                    quote = None;
                } else {
                    current.push(character);
                }
            }
            Some('"') => match character {
                '"' => quote = None,
                '\\' => escaped = true,
                _ => current.push(character),
            },
            Some(_) => unreachable!(),
            None => match character {
                '\'' | '"' => {
                    quote = Some(character);
                    token_started = true;
                }
                '\\' => {
                    escaped = true;
                    token_started = true;
                }
                character if character.is_whitespace() => {
                    if token_started {
                        words.push(std::mem::take(&mut current));
                        token_started = false;
                    }
                }
                _ => {
                    current.push(character);
                    token_started = true;
                }
            },
        }
    }
    if escaped {
        return Err("voice: trailing backslash in command".to_owned());
    }
    if let Some(open) = quote {
        return Err(format!("voice: unclosed {open} quote in command"));
    }
    if token_started {
        words.push(current);
    }
    if words.is_empty() || words[0].is_empty() {
        return Err("voice: command must not be empty".to_owned());
    }
    Ok(words)
}

impl<'de> Deserialize<'de> for VoiceConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match Option::<VoiceValue>::deserialize(deserializer)? {
            None | Some(VoiceValue::Flag(true)) => Ok(Self::Auto),
            Some(VoiceValue::Flag(false)) => Ok(Self::Disabled),
            Some(VoiceValue::Line(line)) => split_command_line(&line)
                .map(Self::Command)
                .map_err(serde::de::Error::custom),
            Some(VoiceValue::Arguments(arguments)) => {
                if arguments.is_empty() || arguments[0].trim().is_empty() {
                    return Err(serde::de::Error::custom(
                        "voice: command list must start with a non-empty program",
                    ));
                }
                Ok(Self::Command(arguments))
            }
        }
    }
}

/// Read `plugins.ui.settings.voice` from `core`, defaulting to [`VoiceConfig::Auto`].
pub fn from_core(core: &TxCore) -> VoiceConfig {
    let Some(value) = core
        .plugin_settings(UI_PLUGIN_ID)
        .and_then(|settings| settings.get(VOICE_SETTING_KEY))
    else {
        return VoiceConfig::Auto;
    };
    serde_json::from_value(value.clone()).unwrap_or(VoiceConfig::Auto)
}

/// Whether a voice dictation command is configured (or Handy is installed) and executable.
pub fn available(config: &VoiceConfig) -> bool {
    let path_variable = std::env::var_os("PATH");
    resolve_executable(config, path_variable.as_deref(), Path::new(HANDY_APP_PATH)).is_some()
}

/// Trigger voice dictation in the background. Returns an explanatory message when disabled,
/// missing, or failing to spawn so the caller can degrade gracefully.
pub fn trigger(config: &VoiceConfig) -> Result<(), String> {
    let path_variable = std::env::var_os("PATH");
    trigger_with(config, path_variable.as_deref(), Path::new(HANDY_APP_PATH))
}

/// Best-effort cancel of an active Handy recording when the drawer is dismissed via Esc / Ctrl-C.
/// Only runs `--cancel` when Handy is the active voice binary; a no-op for other commands.
pub fn cancel(config: &VoiceConfig) {
    let path_variable = std::env::var_os("PATH");
    cancel_with(config, path_variable.as_deref(), Path::new(HANDY_APP_PATH));
}

fn cancel_with(config: &VoiceConfig, path_variable: Option<&OsStr>, handy_app_path: &Path) {
    let program = match config {
        VoiceConfig::Disabled => return,
        VoiceConfig::Auto => {
            let Some((program, _)) = resolve_executable(config, path_variable, handy_app_path)
            else {
                return;
            };
            program
        }
        VoiceConfig::Command(words) => {
            let candidate = expand_home(&words[0]);
            let is_handy = candidate
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(HANDY_BINARY));
            if !is_handy {
                return;
            }
            candidate
        }
    };
    if let Ok(mut child) = Command::new(&program)
        .arg(HANDY_CANCEL_FLAG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

fn trigger_with(
    config: &VoiceConfig,
    path_variable: Option<&OsStr>,
    handy_app_path: &Path,
) -> Result<(), String> {
    let (program, arguments, label) = match config {
        VoiceConfig::Disabled => {
            return Err("voice is disabled in plugins.ui.settings.voice".to_owned());
        }
        VoiceConfig::Auto => {
            let Some((program, arguments)) =
                resolve_executable(config, path_variable, handy_app_path)
            else {
                return Err(
                    "voice unavailable: install Handy or set plugins.ui.settings.voice".to_owned(),
                );
            };
            let label = program.display().to_string();
            (program, arguments, label)
        }
        VoiceConfig::Command(words) => {
            let label = words[0].clone();
            let program = expand_home(&words[0]);
            (program, words[1..].to_vec(), label)
        }
    };
    let mut child = Command::new(&program)
        .args(&arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("voice command \"{label}\": {error}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn resolve_executable(
    config: &VoiceConfig,
    path_variable: Option<&OsStr>,
    handy_app_path: &Path,
) -> Option<(PathBuf, Vec<String>)> {
    match config {
        VoiceConfig::Disabled => None,
        VoiceConfig::Auto => find_executable(HANDY_BINARY, path_variable)
            .or_else(|| is_executable(handy_app_path).then(|| handy_app_path.to_path_buf()))
            .map(|program| (program, vec![HANDY_TOGGLE_FLAG.to_owned()])),
        VoiceConfig::Command(words) => {
            find_executable(&words[0], path_variable).map(|program| (program, words[1..].to_vec()))
        }
    }
}

fn expand_home(program: &str) -> PathBuf {
    if let Some(rest) = program.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(program)
}

fn find_executable(program: &str, path_variable: Option<&OsStr>) -> Option<PathBuf> {
    if program.contains(std::path::MAIN_SEPARATOR)
        || program.contains('/')
        || program.starts_with("~/")
    {
        let expanded = expand_home(program);
        return is_executable(&expanded).then_some(expanded);
    }
    let path_variable = path_variable?;
    for directory in std::env::split_paths(path_variable) {
        let candidate = directory.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    fn write_executable(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn voice_config_parses_auto_disabled_string_or_argv_list() {
        assert_eq!(
            serde_json::from_value::<VoiceConfig>(json!(null)).unwrap(),
            VoiceConfig::Auto
        );
        assert_eq!(
            serde_json::from_value::<VoiceConfig>(json!(true)).unwrap(),
            VoiceConfig::Auto
        );
        assert_eq!(
            serde_json::from_value::<VoiceConfig>(json!(false)).unwrap(),
            VoiceConfig::Disabled
        );
        assert_eq!(
            serde_json::from_value::<VoiceConfig>(json!(
                "/Applications/Handy.app/Contents/MacOS/handy --toggle-post-process"
            ))
            .unwrap(),
            VoiceConfig::Command(vec![
                "/Applications/Handy.app/Contents/MacOS/handy".to_owned(),
                "--toggle-post-process".to_owned(),
            ])
        );
        assert_eq!(
            serde_json::from_value::<VoiceConfig>(json!(["/opt/My App/voice", "--start"])).unwrap(),
            VoiceConfig::Command(vec!["/opt/My App/voice".to_owned(), "--start".to_owned()])
        );
        assert_eq!(
            serde_json::from_value::<VoiceConfig>(json!("'/opt/My App/voice' --start")).unwrap(),
            VoiceConfig::Command(vec!["/opt/My App/voice".to_owned(), "--start".to_owned()])
        );
        for bad in [
            json!(""),
            json!("   "),
            json!([]),
            json!([""]),
            json!("'unclosed"),
        ] {
            assert!(
                serde_json::from_value::<VoiceConfig>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn auto_detects_handy_on_path_then_app_bundle() {
        let temporary = tempfile::tempdir().unwrap();
        let path_directory = temporary.path().join("bin");
        std::fs::create_dir(&path_directory).unwrap();
        let app_binary = temporary.path().join("Handy");

        assert_eq!(
            resolve_executable(
                &VoiceConfig::Auto,
                Some(path_directory.as_os_str()),
                &app_binary
            ),
            None
        );

        write_executable(&app_binary, "#!/bin/sh\n");
        assert_eq!(
            resolve_executable(
                &VoiceConfig::Auto,
                Some(path_directory.as_os_str()),
                &app_binary
            ),
            Some((app_binary.clone(), vec![HANDY_TOGGLE_FLAG.to_owned()]))
        );

        let path_binary = path_directory.join("handy");
        write_executable(&path_binary, "#!/bin/sh\n");
        assert_eq!(
            resolve_executable(
                &VoiceConfig::Auto,
                Some(path_directory.as_os_str()),
                &app_binary
            ),
            Some((path_binary, vec![HANDY_TOGGLE_FLAG.to_owned()]))
        );
    }

    #[test]
    fn disabled_and_missing_degrade_gracefully() {
        let temporary = tempfile::tempdir().unwrap();
        let missing = temporary.path().join("missing-handy");

        assert!(
            trigger_with(&VoiceConfig::Disabled, None, &missing)
                .unwrap_err()
                .contains("disabled")
        );
        assert!(
            trigger_with(&VoiceConfig::Auto, None, &missing)
                .unwrap_err()
                .contains("voice unavailable")
        );
        assert!(
            trigger_with(
                &VoiceConfig::Command(vec![missing.display().to_string()]),
                None,
                &missing,
            )
            .unwrap_err()
            .contains("voice command")
        );
    }

    #[test]
    fn trigger_runs_configured_command_with_arguments() {
        let temporary = tempfile::tempdir().unwrap();
        let marker = temporary.path().join("invoked.txt");
        let script = temporary.path().join("fake-voice.sh");
        write_executable(
            &script,
            &format!("#!/bin/sh\nprintf '%s' \"$*\" > '{}'\n", marker.display()),
        );

        let config = VoiceConfig::Command(vec![
            script.display().to_string(),
            "--toggle-transcription".to_owned(),
        ]);
        assert!(resolve_executable(&config, None, Path::new("/nonexistent")).is_some());
        trigger_with(&config, None, Path::new("/nonexistent")).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "--toggle-transcription"
        );
    }

    #[test]
    fn cancel_runs_cancel_flag_for_handy_only() {
        let temporary = tempfile::tempdir().unwrap();
        let marker = temporary.path().join("cancelled.txt");
        let handy_binary = temporary.path().join("handy");
        write_executable(
            &handy_binary,
            &format!("#!/bin/sh\nprintf '%s' \"$*\" > '{}'\n", marker.display()),
        );

        let config = VoiceConfig::Command(vec![
            handy_binary.display().to_string(),
            "--toggle-transcription".to_owned(),
        ]);
        cancel_with(&config, None, Path::new("/nonexistent"));

        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "--cancel");
    }
}
