//! A model server on this machine that hears speech: installed by `tx neywa setup`, started
//! when speech needs it.
//!
//! `setup` installs what is missing, with the tools its user would: `ffmpeg` with Homebrew,
//! the server (`mlx-vlm`) with uv, in an environment of its own. It fetches the speech model,
//! then has the server transcribe a second of silence, so that what it says works, does.
//!
//! Nothing is started at login. [`wake`] opens the server as a process of the IDE's
//! (`speech-server-<port>` in `tx process ls`, ended with `tx process close`) when nothing answers at an
//! address on this machine. A server elsewhere, and Nativ, are their owner's to start.

use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tx_core::host::sessions::KIND_OPTION;
use tx_core::program::on_path;
use tx_core::{TxCore, VerbIo};

use crate::ide::{self, bound, tx};
use crate::speech::{RECORDER_BIN, try_out};
use crate::{
    AUDIO_INPUT, NATIV_APP, NeywaAdapter, Settings, is_localhost_url, server_health,
    try_auto_start_nativ,
};

/// The server's name among the processes of the IDE, before its port.
const PROCESS: &str = "speech-server";
const SERVER_PACKAGE: &str = "mlx-vlm";
const SERVER_BIN: &str = "mlx_vlm.server";
/// The first release of `mlx-audio` that reads Cohere Transcribe 2, which `mlx-vlm` alone does
/// not ask for.
const AUDIO_RELEASE: &str = "0.6.10";
const AUDIO_CHECK: &str = "import importlib.metadata as metadata, sys\n\
    numbers = lambda version: [int(part) for part in version.split('.')[:3] if part.isdigit()]\n\
    sys.exit(numbers(metadata.version('mlx-audio')) < numbers(sys.argv[1]))";
/// How long a server may take until it can be asked, after it was started: its first start is the slowest.
pub const START_LIMIT: Duration = Duration::from_secs(50);
const START_POLL: Duration = Duration::from_millis(100);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// The host and port of an `http://` address.
pub fn authority(base_url: &str) -> Option<String> {
    let authority = base_url.strip_prefix("http://")?.split('/').next()?;
    Some(match authority.contains(':') {
        true => authority.to_owned(),
        false => format!("{authority}:80"),
    })
}

/// Whether anything listens at `base_url`. An `https://` one is taken to: the request itself
/// says otherwise.
fn answers(base_url: &str) -> bool {
    let Some(authority) = authority(base_url) else {
        return true;
    };
    authority.to_socket_addrs().is_ok_and(|mut addresses| {
        addresses.any(|address| TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).is_ok())
    })
}

/// Where uv keeps `program` of the server's environment.
fn installed(program: &str) -> Option<PathBuf> {
    let directory = Command::new("uv").args(["tool", "dir"]).output().ok()?;
    let directory = String::from_utf8(directory.stdout).ok()?;
    let program = Path::new(directory.trim())
        .join(SERVER_PACKAGE)
        .join("bin")
        .join(program);
    program.exists().then_some(program)
}

/// The process of the IDE's that serves `base_url`, if [`wake`] started it: each port has its
/// own.
fn process(base_url: &str) -> Option<String> {
    let authority = authority(base_url).filter(|_| is_localhost_url(base_url))?;
    let (_, port) = authority.rsplit_once(':')?;
    Some(format!("{PROCESS}-{port}"))
}

fn running(core: &TxCore, base_url: &str) -> bool {
    process(base_url).is_some_and(|process| {
        ide::tmux(core)
            .session_option(&process, KIND_OPTION)
            .is_some()
    })
}

/// Sees to it that a server answers at `base_url`, or soon will: [`wait`] waits for it. One
/// that nothing here can start is an error that says what to do.
pub fn wake(core: &TxCore, settings: &Settings, base_url: &str) -> Result<(), String> {
    if answers(base_url) {
        return Ok(());
    }
    let silent = format!("neywa: no model server answers at {base_url}");
    if !is_localhost_url(base_url) {
        return Err(format!("{silent}: start it on that machine"));
    }
    if Path::new(NATIV_APP).exists() {
        if settings.auto_start && try_auto_start_nativ(base_url, &settings.api_key) {
            return Ok(());
        }
        return Err(format!("{silent}: open Nativ"));
    }
    if running(core, base_url) {
        return Ok(());
    }
    let server = installed(SERVER_BIN)
        .ok_or_else(|| format!("{silent}, and none is installed: run `tx neywa setup`"))?;
    let (process, command) = process(base_url)
        .zip(server_command(&server, settings, base_url))
        .ok_or_else(|| format!("{silent}: a server on this machine needs an http:// address"))?;
    let mut arguments = vec!["process", "open", &process, "--kind", "shell", "--"];
    arguments.extend(command.iter().map(String::as_str));
    // One that ends at once may be gone before tx has noted its process: that fails too.
    tx(core, &arguments).map(drop).map_err(|complaint| {
        format!(
            "neywa: the model server did not start ({complaint}). {}",
            mend()
        )
    })
}

/// The command that serves `base_url`, an address on this machine, and no other.
fn server_command(server: &Path, settings: &Settings, base_url: &str) -> Option<Vec<String>> {
    let authority = authority(base_url)?;
    let (host, port) = authority.rsplit_once(':')?;
    let mut command = vec![server.display().to_string()];
    command.extend(["--host", host, "--port", port].map(str::to_owned));
    if let Some(model) = settings.talk_model() {
        command.extend(["--stt-model".to_owned(), model.to_owned()]);
    }
    Some(command)
}

/// What to do about a server that does not stay up.
fn mend() -> String {
    let requirement = requirement();
    format!(
        "If it does so again, its installation is broken: run \
         `uv tool install --reinstall {SERVER_PACKAGE} --with '{requirement}'`"
    )
}

/// Whether the server at `base_url` can be asked. One that [`wake`] started answers before it
/// has its model in memory, and refuses to transcribe until then.
pub fn ready(core: &TxCore, settings: &Settings, base_url: &str) -> bool {
    answers(base_url)
        && (!running(core, base_url)
            || server_health(base_url, &settings.api_key)
                .is_ok_and(|health| health.preload_in_progress != Some(true)))
}

/// Waits until the server at `base_url` can be asked ([`ready`]).
pub fn wait(core: &TxCore, settings: &Settings, base_url: &str) -> Result<(), String> {
    let since = Instant::now();
    while !ready(core, settings, base_url) {
        if !running(core, base_url) {
            let gone = format!("neywa: the model server at {base_url} no longer answers");
            return Err(
                match is_localhost_url(base_url) && !Path::new(NATIV_APP).exists() {
                    true => format!("{gone}. {}", mend()),
                    false => gone,
                },
            );
        }
        if since.elapsed() > START_LIMIT {
            return Err(format!(
                "neywa: the model server at {base_url} is not ready after {} seconds: \
                 `tx process close {}`, then `tx neywa setup`",
                START_LIMIT.as_secs(),
                process(base_url).unwrap_or_default()
            ));
        }
        thread::sleep(START_POLL);
    }
    Ok(())
}

fn say(io: &mut VerbIo<'_>, text: &str) -> Result<(), String> {
    writeln!(io.stdout, "{text}")
        .and_then(|()| io.stdout.flush())
        .map_err(|error| format!("write: {error}"))
}

/// Shows a command and runs it on the terminal `setup` was called from.
fn run(io: &mut VerbIo<'_>, command: &mut Command) -> Result<(), String> {
    let words: Vec<_> = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|word| word.to_string_lossy())
        .collect();
    let line = words.join(" ");
    say(io, &format!("  $ {line}"))?;
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(format!("neywa: setup stopped: `{line}` failed, see above")),
        Err(error) => Err(format!("neywa: setup stopped: `{line}`: {error}")),
    }
}

/// The recorder, ffmpeg, able to read the audio input: installed with Homebrew on macOS; elsewhere
/// it is the system's package to install, and must read PulseAudio (Gentoo builds it so with
/// `USE=pulseaudio`).
fn recorder(io: &mut VerbIo<'_>) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return brew(io, RECORDER_BIN);
    }
    if !on_path(RECORDER_BIN) {
        return Err(format!(
            "neywa: {RECORDER_BIN} is not installed: install it with the system's package \
             manager, then run `tx neywa setup` again"
        ));
    }
    let devices = Command::new(RECORDER_BIN)
        .args(["-hide_banner", "-devices"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| recorder_failed(&error))?;
    if !reads_audio_input(&String::from_utf8_lossy(&devices.stdout)) {
        return Err(format!(
            "neywa: {RECORDER_BIN} cannot record from {AUDIO_INPUT}: install one built with it \
             (Gentoo: USE=pulseaudio), then run `tx neywa setup` again"
        ));
    }
    say(io, &format!("✓ {RECORDER_BIN} ({AUDIO_INPUT})"))
}

/// Whether `ffmpeg -devices` lists [`AUDIO_INPUT`] as one it reads (`D` in the first column).
fn reads_audio_input(devices: &str) -> bool {
    devices.lines().any(|line| {
        let mut fields = line.split_whitespace();
        matches!(
            (fields.next(), fields.next()),
            (Some(flags), Some(name)) if flags.starts_with('D') && name == AUDIO_INPUT
        )
    })
}

/// Installs the Homebrew formula `program`, whose program has the same name, if it is missing.
fn brew(io: &mut VerbIo<'_>, program: &str) -> Result<(), String> {
    if on_path(program) {
        return say(io, &format!("✓ {program}"));
    }
    if !on_path("brew") {
        return Err(format!(
            "neywa: {program} is not installed, and Homebrew, which would install it, is not \
             either: install Homebrew (https://brew.sh), then run `tx neywa setup` again"
        ));
    }
    say(io, &format!("{program} is missing:"))?;
    run(io, Command::new("brew").args(["install", program]))
}

fn requirement() -> String {
    format!("mlx-audio>={AUDIO_RELEASE}")
}

fn hears_cohere(python: &Path) -> bool {
    Command::new(python)
        .args(["-c", AUDIO_CHECK, AUDIO_RELEASE])
        .output()
        .is_ok_and(|checked| checked.status.success())
}

/// Installs the server, or brings it up to date where it is too old for the speech model.
fn install_server(io: &mut VerbIo<'_>) -> Result<(), String> {
    let requirement = requirement();
    let Some(python) = installed("python") else {
        say(io, &format!("{SERVER_PACKAGE} is missing:"))?;
        let install = ["tool", "install", SERVER_PACKAGE, "--with", &requirement];
        return run(io, Command::new("uv").args(install));
    };
    if hears_cohere(&python) {
        return say(io, &format!("✓ {SERVER_PACKAGE}"));
    }
    say(io, &format!("{SERVER_PACKAGE} needs {requirement}:"))?;
    // An upgrade keeps what else its user has put in the environment.
    run(
        io,
        Command::new("uv").args(["tool", "upgrade", SERVER_PACKAGE]),
    )?;
    match hears_cohere(&python) {
        true => Ok(()),
        false => Err(format!(
            "neywa: setup stopped: {SERVER_PACKAGE} is held at an older version: run \
             `uv tool install --upgrade {SERVER_PACKAGE} --with '{requirement}'`"
        )),
    }
}

/// Makes this machine ready for `talk` and `transcribe`; run again, it does what is left.
pub fn setup(adapter: &NeywaAdapter, core: &TxCore, io: &mut VerbIo<'_>) -> Result<(), String> {
    let settings = &adapter.settings;
    let base_url = settings.base_url.trim_end_matches('/');
    // Another machine's server, and Nativ, come with what they need.
    let local_server = is_localhost_url(base_url) && !Path::new(NATIV_APP).exists();
    if local_server && !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Err(
            "neywa: the model server needs a Mac with Apple silicon: name one that runs \
             it in plugins.engine-neywa.settings.base_url"
                .to_owned(),
        );
    }
    recorder(io)?;
    if local_server {
        brew(io, "uv")?;
        install_server(io)?;
        if let Some(model) = settings.talk_model() {
            say(io, &format!("{model}:"))?;
            let hugging_face = installed("hf")
                .ok_or("neywa: setup stopped: the server's environment has no `hf`")?;
            // Hugging Face's own transfer, Xet, took three times as long as plain HTTP does.
            run(
                io,
                Command::new(hugging_face)
                    .args(["download", model])
                    .env("HF_HUB_DISABLE_XET", "1"),
            )?;
        }
    }
    say(io, &format!("Trying {base_url} …"))?;
    wake(core, settings, base_url)?;
    try_out(adapter, core)?;
    say(io, "✓ it transcribes")?;
    match bound(core, "talk") {
        None => say(
            io,
            &format!(
                "\nLast, the keys. In {}, under plugins: engine-neywa: settings: add\n\n  \
                 keys: {{ talk: v, talk_assistant: V, talk_cancel: C-v }}\n\n\
                 and run `tx update`. Then prefix+v records, and prefix+v again types what you said.",
                tx(core, &["config", "--path"])?
            ),
        ),
        Some(key) => say(
            io,
            &format!("\n{key} records, and {key} again types what you said."),
        ),
    }
}

/// What went wrong with starting the recorder.
pub fn recorder_failed(error: &std::io::Error) -> String {
    match error.kind() {
        ErrorKind::NotFound => {
            format!("neywa: {RECORDER_BIN} is not installed: run `tx neywa setup`")
        }
        _ => format!("neywa: {RECORDER_BIN}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_audio_input_is_read_only_when_ffmpeg_lists_it_as_input() {
        let line = |flags: &str| format!(" {flags} {AUDIO_INPUT:<15} the input\n");
        let listing = format!("Devices:\n D. = Demuxing supported\n --\n{}", line("DE"));
        assert!(reads_audio_input(&listing));
        assert!(reads_audio_input(&line("D ")));
        assert!(!reads_audio_input(&line(" E")), "output only");
        assert!(!reads_audio_input(" DE alsa  ALSA audio output\n"));
        assert!(!reads_audio_input(""));
    }

    #[test]
    fn a_server_is_started_on_the_address_of_the_settings_alone() {
        let settings = Settings::default();
        let command = |url| server_command(Path::new("/bin/server"), &settings, url);
        assert_eq!(
            command("http://127.0.0.1:8123").unwrap().join(" "),
            "/bin/server --host 127.0.0.1 --port 8123 \
             --stt-model mlx-community/cohere-transcribe-2.0-nano-8bit"
        );
        assert_eq!(command("http://localhost").unwrap()[4], "80");
        assert_eq!(command("https://localhost"), None);
        assert_eq!(authority("http://host:1/path").unwrap(), "host:1");
    }
}
