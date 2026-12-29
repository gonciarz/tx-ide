//! `tx neywa transcribe` and `tx neywa talk`: CLI integration tests through the real `tx` and
//! `tx-engine-neywa` binaries, with a stand-in for the model server and one for the recorder.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::json;
use tx_tests::Cli;

/// What a stand-in server got: each request line, and its body.
type Requests = Arc<Mutex<Vec<(String, String)>>>;

/// A model server that holds a speech model and hears `heard` in whatever it is sent: the
/// request lines it got, and the bodies of the transcriptions.
fn serve_speech(heard: &'static str) -> (String, Requests) {
    serve_speech_on(TcpListener::bind("127.0.0.1:0").unwrap(), vec![heard])
}

/// [`serve_speech`] at `listener`, hearing the next of `heard` each time and then the last again.
fn serve_speech_on(listener: TcpListener, heard: Vec<&'static str>) -> (String, Requests) {
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::clone(&seen);
    thread::spawn(move || {
        let mut heard = heard.into_iter().peekable();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            // Whether anything listens is found out by connecting, and no more.
            if reader.read_line(&mut request_line).unwrap() == 0 {
                continue;
            }
            let mut length = 0;
            let mut expects_continue = false;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                let header = header.to_ascii_lowercase();
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                expects_continue |= header.starts_with("expect:");
            }
            if expects_continue {
                stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let request_line = request_line.trim().trim_end_matches(" HTTP/1.1").to_owned();
            let answer = match request_line.as_str() {
                "GET /health" => json!({
                    "status": "healthy", "loaded_model": "org/qwen4",
                    // A server just started has its model still to load.
                    "preload_in_progress": requests.lock().unwrap().is_empty(),
                    "loaded_models": {
                        "stt": { "model": "org/speech", "model_kind": "audio_stt" },
                        "text_generation": { "model": "org/qwen4", "model_kind": "text_generation" },
                    },
                }),
                "POST /v1/audio/transcriptions" => {
                    let text = *heard.peek().unwrap();
                    if heard.len() > 1 {
                        heard.next();
                    }
                    json!({ "text": text })
                },
                other => panic!("unexpected request {other:?}"),
            }
            .to_string();
            requests
                .lock()
                .unwrap()
                .push((request_line, String::from_utf8_lossy(&body).into_owned()));
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .as_bytes(),
            );
        }
    });
    (format!("http://{address}"), seen)
}

/// What a stand-in live session got: the bytes of audio appended so far, and the events that
/// ended it.
#[derive(Default)]
struct LiveSession {
    model: String,
    audio: usize,
    events: Vec<String>,
}

/// One frame of a WebSocket client: its opcode and its payload, unmasked.
fn client_frame(reader: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    reader.read_exact(&mut head).ok()?;
    let length = match head[1] & 0x7f {
        126 => {
            let mut extended = [0u8; 2];
            reader.read_exact(&mut extended).ok()?;
            usize::from(u16::from_be_bytes(extended))
        }
        127 => {
            let mut extended = [0u8; 8];
            reader.read_exact(&mut extended).ok()?;
            usize::try_from(u64::from_be_bytes(extended)).ok()?
        }
        short => usize::from(short),
    };
    let mut mask = [0u8; 4];
    reader.read_exact(&mut mask).ok()?;
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload).ok()?;
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[index % 4];
    }
    Some((head[0] & 0x0f, payload))
}

/// One text frame of a WebSocket server.
fn server_frame(message: &serde_json::Value) -> Vec<u8> {
    let text = message.to_string();
    let mut frame = vec![0x81];
    match text.len() {
        length @ 0..=125 => frame.push(length as u8),
        length => {
            frame.push(126);
            frame.extend((length as u16).to_be_bytes());
        }
    }
    frame.extend(text.as_bytes());
    frame
}

/// A model server with a live speech model: each session is one WebSocket, and it hears the
/// next of `words` in every piece of audio it is fed, and `last` in what is left at the commit.
fn serve_live(
    words: &'static [&'static str],
    last: &'static str,
) -> (String, Arc<Mutex<Vec<LiveSession>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sessions = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            // Whether anything listens is found out by connecting, and no more.
            if reader.read_line(&mut request_line).unwrap() == 0 {
                continue;
            }
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
            }
            let model = request_line
                .trim()
                .strip_prefix("GET /v1/audio/transcriptions/realtime?model=")
                .unwrap_or_else(|| panic!("unexpected request {request_line:?}"))
                .trim_end_matches(" HTTP/1.1")
                .to_owned();
            let index = {
                let mut sessions = sessions.lock().unwrap();
                sessions.push(LiveSession {
                    model,
                    ..LiveSession::default()
                });
                sessions.len() - 1
            };
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n")
                .unwrap();
            let created = json!({ "type": "session.created",
                "session": { "input_audio_sample_rate": 24_000 } });
            stream.write_all(&server_frame(&created)).unwrap();
            let mut words = words.iter();
            let delta = |text: &str| {
                server_frame(&json!({
                    "type": "conversation.item.input_audio_transcription.delta",
                    "delta": text,
                }))
            };
            while let Some((opcode, payload)) = client_frame(&mut reader) {
                if opcode != 0x1 {
                    break;
                }
                let message: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                let kind = message["type"].as_str().unwrap().to_owned();
                match kind.as_str() {
                    "input_audio_buffer.append" => {
                        let audio = message["audio"].as_str().unwrap();
                        sessions.lock().unwrap()[index].audio += audio.len() / 4 * 3
                            - audio.bytes().rev().take_while(|byte| *byte == b'=').count();
                        if let Some(word) = words.next() {
                            let _ = stream.write_all(&delta(word));
                        }
                    }
                    "input_audio_buffer.commit" => {
                        sessions.lock().unwrap()[index].events.push(kind);
                        let _ = stream.write_all(&delta(last));
                        let completed = json!({
                            "type": "conversation.item.input_audio_transcription.completed",
                        });
                        let _ = stream.write_all(&server_frame(&completed));
                    }
                    _ => sessions.lock().unwrap()[index].events.push(kind),
                }
            }
        }
    });
    (format!("http://{address}"), seen)
}

fn configured(cli: &Cli, base_url: &str) {
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{base_url}\"\n      speech_language: en\n"
    ));
}

/// [`configured`], with no speech model named: the one the server holds is asked.
fn configured_for_the_held_model(cli: &Cli, base_url: &str) {
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{base_url}\"\n      speech_language: en\n      speech_model: null\n"
    ));
}

#[test]
fn a_file_is_sent_to_the_speech_model_the_server_holds_and_its_text_printed() {
    let cli = Cli::new();
    let (base_url, seen) = serve_speech("  Run the tests, please. ");
    configured_for_the_held_model(&cli, &base_url);
    let audio = cli.dir.path().join("a \"clip\".wav");
    std::fs::write(&audio, "RIFF-the-sound").unwrap();

    assert_eq!(
        cli.ok(&["neywa", "transcribe", audio.to_str().unwrap()]),
        "Run the tests, please.\n"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].0, "GET /health");
    let (request, form) = &seen[1];
    assert_eq!(request, "POST /v1/audio/transcriptions");
    // The file, the model the server holds for speech, and the language of the settings.
    assert!(form.contains("RIFF-the-sound"), "{form}");
    assert!(
        form.contains("name=\"model\"\r\n\r\norg/speech\r\n"),
        "{form}"
    );
    assert!(form.contains("name=\"language\"\r\n\r\nen\r\n"), "{form}");
}

/// Starts a private tmux session whose one pane echoes what is typed into it: the pane.
fn echo_pane(cli: &Cli) -> String {
    assert!(
        cli.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "probe",
            "-x",
            "100",
            "-y",
            "10",
            "cat"
        ])
        .status
        .success()
    );
    cli.tmux_out(&["display-message", "-p", "-t", "=probe:", "#{pane_id}"])
}

/// A press of a talk key, with `path` first on `PATH` for its recorder: not yet run.
fn press(cli: &Cli, path: &str, arguments: &[&str]) -> std::process::Command {
    let mut words = vec!["neywa", "talk"];
    words.extend_from_slice(arguments);
    let mut command = cli.command(&words, &[("PATH", path)]);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command
}

/// What a press that went well said.
fn said(output: std::process::Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Waits until the press that listens has taken its recorder's pace: from then on it hears.
fn listening(cli: &Cli) {
    let state = cli.state().join("neywa-talk.json");
    assert!(cli.wait_for(20, || {
        std::fs::read_to_string(&state).is_ok_and(|state| state.contains("\"listening\":true"))
    }));
}

#[test]
fn a_talk_key_records_and_its_second_press_types_what_was_heard_into_the_pane() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let (base_url, seen) = serve_speech_on(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec!["Spawner.", "Spawn a\ndeveloper."],
    );
    configured(&cli, &base_url);
    let path = cli.shim_path(&[("ffmpeg", LIVE_RECORDER)]);
    let pane = echo_pane(&cli);
    let state = cli.state().join("neywa-talk.json");
    let audio = cli.state().join("neywa-talk.wav");

    // The press that starts stays, and what was said so far stands in the pane while it does;
    // what the server takes back is taken back there. The sentence is not over yet.
    let shown = || cli.tmux_out(&["capture-pane", "-p", "-t", &pane]);
    let recording = press(&cli, &path, &[&pane, "nobody"]).spawn().unwrap();
    assert!(
        cli.wait_for(10, || shown() == "Spawn a developer"),
        "{:?}",
        shown()
    );
    assert!(state.exists() && !audio.exists());

    // The press that ends it has nothing to say. The one that recorded sends the recording
    // once more, whole, and what was heard stands in the pane, typed and not sent.
    assert_eq!(
        said(press(&cli, &path, &[&pane, "nobody"]).output().unwrap()),
        ""
    );
    assert_eq!(
        said(recording.wait_with_output().unwrap()),
        "heard: Spawn a developer.\n"
    );
    assert!(cli.wait_for(5, || shown() == "Spawn a developer."));
    assert!(!state.exists() && !audio.exists());
    assert!(!cli.state().join("neywa-preview.wav").exists());
    assert!(!cli.state().join("neywa-talk.stop").exists());
    {
        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 3);
        assert!(
            seen.iter()
                .all(|(request, _)| request == "POST /v1/audio/transcriptions")
        );
        // A WAV file of what the recorder gave, for the speech model tx ships with.
        let form = &seen.last().unwrap().1;
        assert!(form.contains("RIFF") && form.contains("WAVEfmt "));
        assert!(form.contains("abcdefabcdef"), "{form}");
        assert!(
            form.contains(
                "name=\"model\"\r\n\r\nmlx-community/cohere-transcribe-2.0-nano-8bit\r\n"
            ),
            "{form}"
        );
    }

    // A recording that is dropped takes what it typed with it.
    let recording = press(&cli, &path, &[&pane, "nobody"]).spawn().unwrap();
    assert!(cli.wait_for(10, || shown() == "Spawn a developer.Spawn a developer"));
    assert_eq!(
        said(
            press(&cli, &path, &["--cancel", "nobody"])
                .output()
                .unwrap()
        ),
        ""
    );
    assert_eq!(
        said(recording.wait_with_output().unwrap()),
        "recording dropped\n"
    );
    assert!(cli.wait_for(5, || shown() == "Spawn a developer."));
    assert!(!state.exists() && !audio.exists());
    assert!(!cli.state().join("neywa-preview.wav").exists());
    assert_eq!(
        said(
            press(&cli, &path, &["--cancel", "nobody"])
                .output()
                .unwrap()
        ),
        "nothing was being recorded\n"
    );
    cli.fails(&["neywa", "talk"], 2);
    let _ = cli.tmux(&["kill-server"]);
}

#[test]
fn a_recording_that_could_not_be_transcribed_is_kept_and_its_file_named() {
    let cli = Cli::new();
    // A server that takes no request: it hangs up on each.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    configured(&cli, &format!("http://{}", listener.local_addr().unwrap()));
    thread::spawn(move || listener.incoming().for_each(drop));
    let path = cli.shim_path(&[("ffmpeg", LIVE_RECORDER)]);
    let recording = press(&cli, &path, &["%0", "nobody"]).spawn().unwrap();
    listening(&cli);
    assert_eq!(
        said(press(&cli, &path, &["%0", "nobody"]).output().unwrap()),
        ""
    );
    let failed = recording.wait_with_output().unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let audio = cli.state().join("neywa-talk.wav");
    let complaint = String::from_utf8_lossy(&failed.stderr).into_owned();
    assert!(
        complaint.contains(&format!("`tx neywa transcribe {}`", audio.display())),
        "{complaint}"
    );
    assert!(std::fs::read(&audio).unwrap().starts_with(b"RIFF"));
    assert!(!cli.state().join("neywa-talk.json").exists());
}

#[test]
fn a_recorder_that_cannot_record_says_why() {
    let cli = Cli::new();
    configured(&cli, &serve_speech("").0);
    // At once, or after a while: the press that listens is there to say it either way.
    for recorder in [
        "echo 'Input/output error: no such device' >&2; exit 1",
        "sleep 1; echo 'Input/output error: no such device' >&2; exit 1",
    ] {
        let path = cli.shim_path(&[("ffmpeg", recorder)]);
        let refused = press(&cli, &path, &["%0", "nobody"]).output().unwrap();
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            "tx: neywa: ffmpeg could not record: Input/output error: no such device\n"
        );
        assert!(!cli.state().join("neywa-talk.json").exists());
    }
}

/// A live recorder: samples on its output, a few at a time, until it is killed.
const LIVE_RECORDER: &str = "while :; do printf 'abcdef'; sleep 0.05; done";

#[test]
fn with_a_live_speech_model_what_is_said_is_typed_while_it_is_said() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let (base_url, sessions) = serve_live(&[" spawn", " a\ndeveloper"], " on tx");
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{base_url}\"\n      live_speech_model: org/streaming asr\n"
    ));
    let path = cli.shim_path(&[("ffmpeg", LIVE_RECORDER)]);
    let press = |arguments: &[&str]| {
        let mut words = vec!["neywa", "talk"];
        words.extend_from_slice(arguments);
        let mut command = cli.command(&words, &[("PATH", path.as_str())]);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    };
    let said = |output: std::process::Output| {
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert!(
        cli.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "probe",
            "-x",
            "100",
            "-y",
            "10",
            "cat"
        ])
        .status
        .success()
    );
    let pane = cli.tmux_out(&["display-message", "-p", "-t", "=probe:", "#{pane_id}"]);
    let shown = || cli.tmux_out(&["capture-pane", "-p", "-t", &pane]);
    let state = cli.state().join("neywa-talk.json");

    // The press that starts stays, and the pane fills while it does: nothing was ended yet.
    let listening = press(&[&pane, "nobody"]).spawn().unwrap();
    assert!(
        cli.wait_for(10, || shown() == "spawn a developer"),
        "{:?}",
        shown()
    );
    assert!(state.is_file());
    assert!(sessions.lock().unwrap()[0].events.is_empty());

    // The press that ends it has nothing to say; the one that listened says what it heard,
    // once the server has transcribed the rest.
    assert_eq!(said(press(&[&pane, "nobody"]).output().unwrap()), "");
    assert_eq!(
        said(listening.wait_with_output().unwrap()),
        "heard: spawn a developer on tx\n"
    );
    assert_eq!(shown(), "spawn a developer on tx");
    assert!(!state.exists() && !cli.state().join("neywa-talk.stop").exists());
    assert!(!cli.state().join("neywa-talk.wav").exists());
    {
        let sessions = sessions.lock().unwrap();
        assert_eq!(sessions[0].model, "org%2Fstreaming%20asr");
        assert_eq!(sessions[0].events, ["input_audio_buffer.commit"]);
        assert!(sessions[0].audio >= 12 && sessions[0].audio % 2 == 0);
    }
    assert!(
        cli.tmux(&["send-keys", "-t", &pane, "C-u"])
            .status
            .success()
    );

    // One that is dropped: the session is cancelled, and what was typed is taken back.
    let listening = press(&[&pane, "nobody"]).spawn().unwrap();
    assert!(cli.wait_for(10, || shown() == "spawn a developer"));
    assert_eq!(said(press(&["--cancel", "nobody"]).output().unwrap()), "");
    assert_eq!(
        said(listening.wait_with_output().unwrap()),
        "recording dropped\n"
    );
    assert!(cli.wait_for(5, || shown().is_empty()), "{:?}", shown());
    assert!(cli.wait_for(5, || {
        sessions.lock().unwrap()[1].events == ["session.cancel"]
    }));
    assert!(!state.exists());
    let _ = cli.tmux(&["kill-server"]);
}

#[test]
fn a_speech_model_that_cannot_transcribe_live_is_said_at_the_first_press() {
    let cli = Cli::new();
    // A server that refuses the session, as one does for a model that is not a streaming one.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        // Twice it is found to listen; then a session is asked for.
        let mut stream = listener.incoming().nth(2).unwrap().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header.trim().is_empty() {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .unwrap();
        let refusal = json!({ "type": "error",
            "error": { "message": "Model does not support live-input STT" } });
        stream.write_all(&server_frame(&refusal)).unwrap();
    });
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{base_url}\"\n      live_speech_model: org/granite\n"
    ));
    let refused = cli.run(&["neywa", "talk", "--assistant", "nobody"], &[], "");
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        "tx: neywa: no live transcription by org/granite: Model does not support live-input STT\n"
    );
    assert!(!cli.state().join("neywa-talk.json").exists());
}

#[test]
fn a_live_recorder_out_of_pace_is_opened_again_and_what_it_garbled_is_not_sent() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let (base_url, sessions) = serve_live(&[" run", " the tests"], "");
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{base_url}\"\n      live_speech_model: org/streaming\n"
    ));
    // A recorder that hands on many times the bytes its sample rate makes, the first `$GARBLED`
    // times it is started; after that, one that keeps pace. One piece of it alone is too much
    // for a pace window, so that a loaded machine does not slow it down into pace.
    let opened = cli.dir.path().join("opened");
    let recorder = format!(
        "opened=$(cat '{0}' 2>/dev/null || echo 0)\n\
         echo $((opened + 1)) > '{0}'\n\
         if [ \"$opened\" -lt \"$GARBLED\" ]; then\n\
         while :; do head -c 100000 /dev/zero || exit; done\n\
         fi\n\
         {LIVE_RECORDER}",
        opened.display()
    );
    let path = cli.shim_path(&[("ffmpeg", &recorder)]);
    assert!(
        cli.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "probe",
            "-x",
            "100",
            "-y",
            "10",
            "cat"
        ])
        .status
        .success()
    );
    let pane = cli.tmux_out(&["display-message", "-p", "-t", "=probe:", "#{pane_id}"]);
    let press = |garbled: &str| {
        let mut command = cli.command(
            &["neywa", "talk", &pane, "nobody"],
            &[("PATH", path.as_str()), ("GARBLED", garbled)],
        );
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    };

    // Twice out of pace, then in it: the third is the one that is heard.
    let listening = press("2").spawn().unwrap();
    assert!(cli.wait_for(20, || {
        cli.tmux_out(&["capture-pane", "-p", "-t", &pane]) == "run the tests"
    }));
    assert!(press("2").output().unwrap().status.success());
    let heard = listening.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&heard.stdout),
        "heard: run the tests\n"
    );
    assert_eq!(std::fs::read_to_string(&opened).unwrap().trim(), "3");
    assert!(
        sessions.lock().unwrap()[0].audio < 10_000,
        "the garbled recorders' bytes stayed here: {}",
        sessions.lock().unwrap()[0].audio
    );

    // One that never keeps pace is given up on, and said.
    std::fs::remove_file(&opened).unwrap();
    let refused = press("99").output().unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        format!(
            "tx: neywa: ffmpeg garbled what it recorded from {:?}, 4 times of 4\n",
            // The system's default input, as ffmpeg names it on macOS (avfoundation) and
            // elsewhere (pulse).
            if cfg!(target_os = "macos") {
                ":default"
            } else {
                "default"
            }
        )
    );
    assert_eq!(std::fs::read_to_string(&opened).unwrap().trim(), "4");
    assert!(!cli.state().join("neywa-talk.json").exists());
    assert_eq!(sessions.lock().unwrap()[1].audio, 0);
    let _ = cli.tmux(&["kill-server"]);
}

/// A machine with `uv` and `brew` and nothing else for speech, as its `PATH`: both write what
/// they were asked in the file `log`, and install stand-ins. The model server's says in the
/// file `served` how it was called, and stays.
fn bare_machine(cli: &Cli) -> String {
    let machine = cli.dir.path().join("machine");
    let shown = machine.display();
    let hugging_face = format!("echo \"hf $* xet-off=$HF_HUB_DISABLE_XET\" >> '{shown}/log'");
    let server = format!(
        "echo \"$*\" > '{shown}/draft'; mv '{shown}/draft' '{shown}/served'; exec sleep 60"
    );
    tx_tests::shim_path_in(
        &machine.join("packages"),
        &[
            ("ffmpeg", LIVE_RECORDER),
            ("python", ""),
            ("hf", &hugging_face),
            ("mlx_vlm.server", &server),
        ],
    );
    let uv = format!(
        "tools='{shown}/tools'\n\
         if [ \"$*\" = 'tool dir' ]; then echo \"$tools\"; exit; fi\n\
         echo \"uv $*\" >> '{shown}/log'\n\
         mkdir -p \"$tools/mlx-vlm/bin\"\n\
         cd '{shown}/packages' && cp python hf mlx_vlm.server \"$tools/mlx-vlm/bin\""
    );
    let brew =
        format!("echo \"brew $*\" >> '{shown}/log'\ncp '{shown}/packages/ffmpeg' '{shown}/ffmpeg'");
    tx_tests::shim_path_in(&machine, &[("uv", &uv), ("brew", &brew)]);
    // tmux is where this machine's own ffmpeg may be.
    let path = std::env::var_os("PATH").unwrap();
    let tmux = std::env::split_paths(&path)
        .map(|directory| directory.join("tmux"))
        .find(|tmux| tmux.exists())
        .unwrap();
    std::os::unix::fs::symlink(tmux, machine.join("tmux")).unwrap();
    format!("{shown}:/usr/bin:/bin")
}

#[test]
fn setup_installs_what_is_missing_and_a_press_starts_the_server_when_none_answers() {
    // With Nativ, or on another machine than a Mac with Apple silicon, there is nothing to install.
    let installs = cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && !std::path::Path::new("/Applications/Nativ.app").exists();
    if !installs || !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let path = bare_machine(&cli);
    let machine = cli.dir.path().join("machine");
    // An address nothing listens at, until the server that is started there does.
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    configured(&cli, &format!("http://{address}"));
    let run = |arguments: &[&str]| {
        cli.command(arguments, &[("PATH", path.as_str())])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    let complaint = |output: std::process::Output| {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    // Before: a press says at once what to do, and nothing was recorded.
    assert_eq!(
        complaint(run(&["neywa", "talk", "%0", "nobody"])),
        format!(
            "tx: neywa: no model server answers at http://{address}, and none is installed: \
             run `tx neywa setup`\n"
        )
    );

    let served = machine.join("served");
    let answering = thread::spawn({
        let served = served.clone();
        move || {
            while !served.exists() {
                thread::sleep(std::time::Duration::from_millis(20));
            }
            serve_speech_on(TcpListener::bind(address).unwrap(), vec!["hello"])
        }
    });
    let ready = said(run(&["neywa", "setup"]));
    assert!(ready.contains("✓ it transcribes"), "{ready}");
    assert!(ready.contains("keys: { talk: v, talk_assistant: V, talk_cancel: C-v }"));
    assert!(ready.contains(cli.state().join("config.yaml").to_str().unwrap()));
    let model = "mlx-community/cohere-transcribe-2.0-nano-8bit";
    let installed = format!(
        "brew install ffmpeg\nuv tool install mlx-vlm --with mlx-audio>=0.6.10\n\
         hf download {model} xet-off=1\n"
    );
    let log = machine.join("log");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), installed);
    assert_eq!(
        std::fs::read_to_string(&served).unwrap(),
        format!(
            "--host 127.0.0.1 --port {} --stt-model {model}\n",
            address.port()
        )
    );
    let process = format!("speech-server-{}", address.port());
    assert!(cli.ok(&["process", "ls"]).contains(&process));
    let (_, seen) = answering.join().unwrap();
    let asked: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(line, _)| line.clone())
        .collect();
    assert_eq!(
        asked,
        [
            "GET /health",
            "GET /health",
            "POST /v1/audio/transcriptions"
        ]
    );

    // Again: nothing is installed twice, and one server is enough.
    said(run(&["neywa", "setup"]));
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        format!("{installed}hf download {model} xet-off=1\n")
    );

    // With a live model that one is downloaded, and tried.
    let (live, sessions) = serve_live(&[], "");
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{live}\"\n      live_speech_model: org/streaming\n"
    ));
    let ready = said(run(&["neywa", "setup"]));
    assert!(ready.contains("✓ it transcribes"), "{ready}");
    let downloads = std::fs::read_to_string(&log).unwrap();
    assert!(
        downloads.ends_with("hf download org/streaming xet-off=1\n"),
        "{downloads}"
    );
    assert_eq!(sessions.lock().unwrap()[0].model, "org%2Fstreaming");

    // One that ends as it starts is said to, and what mends it. The one that runs is at another
    // address, and is not waited for.
    let gone = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    configured(&cli, &format!("http://{gone}"));
    let server = machine.join("tools/mlx-vlm/bin/mlx_vlm.server");
    std::fs::write(&server, "#!/bin/sh\nexit 1\n").unwrap();
    let complaint_of_setup = complaint(run(&["neywa", "setup"]));
    assert!(
        complaint_of_setup
            .contains("uv tool install --reinstall mlx-vlm --with 'mlx-audio>=0.6.10'"),
        "{complaint_of_setup}"
    );

    // With the server elsewhere, it is not this machine's to start.
    configured(&cli, "http://localhost.invalid:1");
    assert_eq!(
        complaint(run(&["neywa", "talk", "%0", "nobody"])),
        "tx: neywa: no model server answers at http://localhost.invalid:1: start it on that machine\n"
    );
    let _ = cli.tmux(&["kill-server"]);
}

#[test]
fn setup_without_homebrew_says_where_to_get_it() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let path = bare_machine(&cli);
    std::fs::remove_file(cli.dir.path().join("machine/brew")).unwrap();
    let stopped = cli.run(&["neywa", "setup"], &[("PATH", &path)], "");
    assert_eq!(stopped.status.code(), Some(1), "{stopped:?}");
    // Only a Mac with Apple silicon runs the server, so only there does setup get to Homebrew.
    let expected = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "tx: neywa: ffmpeg is not installed, and Homebrew, which would install it, is not \
         either: install Homebrew (https://brew.sh), then run `tx neywa setup` again\n"
    } else {
        "tx: neywa: the model server needs a Mac with Apple silicon: name one that runs it in \
         plugins.engine-neywa.settings.base_url\n"
    };
    assert_eq!(String::from_utf8_lossy(&stopped.stderr), expected);
}

/// While the microphone is open the terminal says so, and shows what is typed under it: a real
/// client, on a session without a status line and on one that has its own.
#[test]
fn a_bar_shows_that_the_microphone_is_open_and_holds_nothing_back() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let (base_url, _) = serve_speech("spawn a developer");
    configured(&cli, &base_url);
    let path = cli.shim_path(&[("ffmpeg", LIVE_RECORDER)]);
    let pane = echo_pane(&cli);
    cli.in_outer_pane(&format!(
        "env -u TMUX tmux -S {} attach -t probe",
        cli.sock().display()
    ));
    // Another session, used since, on a terminal of its own.
    let attach = format!(
        "env -u TMUX tmux -S {} attach -t other",
        cli.sock().display()
    );
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "other", "cat"])
            .status
            .success()
    );
    let second = std::process::Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["new-session", "-d", "-s", "second", &attach])
        .status()
        .unwrap();
    assert!(second.success());
    assert!(cli.wait_for(5, || {
        !cli.tmux_out(&["list-clients", "-t", "=other"]).is_empty()
    }));
    let client = || cli.tmux_out(&["list-clients", "-t", "=probe", "-F", "#{client_name}"]);
    assert!(cli.wait_for(5, || !client().is_empty()));
    let client = client();
    let screen = || {
        let shown = std::process::Command::new("tmux")
            .arg("-S")
            .arg(cli.outer_sock())
            .args(["capture-pane", "-p", "-t", "=outer:"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&shown.stdout).into_owned()
    };
    let options = || cli.tmux_out(&["show-options", "-t", "=probe:"]);

    // Without a status line, with the server's, and with one of its own, as a popup's footer is.
    let own = [
        "set-option",
        "-t",
        "=probe:",
        "status-format[0]",
        " my footer",
    ];
    for (status, footer) in [("off", false), ("on", false), ("on", true)] {
        if footer {
            assert!(cli.tmux(&own).status.success());
        }
        assert!(
            cli.tmux(&["set-option", "-g", "status", status])
                .status
                .success()
        );
        let before = options();
        let recording = press(&cli, &path, &[&pane, &client]).spawn().unwrap();
        assert!(
            cli.wait_for(10, || {
                let screen = screen();
                screen.contains("● REC 0:0") && screen.contains("spawn a developer")
            }),
            "{}",
            screen()
        );
        assert!(screen().contains("typed here"));
        said(press(&cli, &path, &["--cancel", &client]).output().unwrap());
        said(recording.wait_with_output().unwrap());
        assert!(
            cli.wait_for(5, || !screen().contains("REC")),
            "{}",
            screen()
        );
        assert!(cli.wait_for(5, || !screen().contains("spawn a developer")));
        assert_eq!(options(), before);
        assert_eq!(screen().contains("my footer"), footer);
    }

    // It goes where its client goes, and a session that is renamed gets its own back.
    let before = options();
    let recording = press(&cli, &path, &[&pane, &client]).spawn().unwrap();
    assert!(cli.wait_for(10, || screen().contains("● REC")));
    assert!(
        cli.tmux(&["rename-session", "-t", "=probe", "renamed"])
            .status
            .success()
    );
    assert!(
        cli.tmux(&["switch-client", "-c", &client, "-t", "=other"])
            .status
            .success()
    );
    assert!(
        cli.wait_for(5, || screen().contains("typed in the pane you started in")),
        "{}",
        screen()
    );
    assert_eq!(cli.tmux_out(&["show-options", "-t", "=renamed:"]), before);
    said(press(&cli, &path, &["--cancel", &client]).output().unwrap());
    said(recording.wait_with_output().unwrap());
    assert_eq!(cli.tmux_out(&["show-options", "-t", "=other:"]), "");
    for command in [
        ["rename-session", "-t", "=renamed", "probe"].as_slice(),
        ["switch-client", "-c", &client, "-t", "=probe"].as_slice(),
    ] {
        assert!(cli.tmux(command).status.success());
    }

    // One that was killed leaves its bar up; the next press takes it down.
    let before = options();
    let mut recording = press(&cli, &path, &[&pane, &client]).spawn().unwrap();
    assert!(cli.wait_for(10, || screen().contains("● REC")));
    recording.kill().unwrap();
    recording.wait().unwrap();
    assert!(screen().contains("● REC"));
    said(press(&cli, &path, &["--cancel", &client]).output().unwrap());
    assert_eq!(options(), before);
    let _ = cli.tmux(&["kill-server"]);
}

#[test]
fn a_screen_of_tx_that_would_take_words_for_keys_is_not_talked_to() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    configured(&cli, &serve_speech("stop everything").0);
    let path = cli.shim_path(&[("ffmpeg", LIVE_RECORDER)]);
    cli.ok(&["update"]);
    cli.ok(&["ui", "view", "open", "console"]);
    // In the pane itself, and in a session that a pane shows.
    let nested = format!(
        "env -u TMUX tmux -S {} attach -t console",
        cli.sock().display()
    );
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "view", &nested])
            .status
            .success()
    );
    assert!(cli.wait_for(5, || !cli.tmux_out(&["list-clients"]).is_empty()));
    for session in ["=console:", "=view:"] {
        assert!(cli.wait_for(5, || {
            cli.tmux_out(&[
                "display-message",
                "-p",
                "-t",
                "=console:",
                "#{pane_current_command}",
            ]) == "tx-home"
        }));
        let pane = cli.tmux_out(&["display-message", "-p", "-t", session, "#{pane_id}"]);
        let refused = press(&cli, &path, &[&pane, "nobody"]).output().unwrap();
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        assert!(String::from_utf8_lossy(&refused.stderr).contains("take your words for keys"));
    }
    // In a pager, as in an editor, a letter is a command.
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "pager", "less /etc/hosts"])
            .status
            .success()
    );
    let shown = |format| cli.tmux_out(&["display-message", "-p", "-t", "=pager:", format]);
    assert!(cli.wait_for(5, || shown("#{pane_current_command}") == "less"));
    let refused = press(&cli, &path, &[&shown("#{pane_id}"), "nobody"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let _ = cli.tmux(&["kill-server"]);
}

#[test]
fn a_pane_its_user_has_changed_is_left_alone_and_the_text_can_be_pasted() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    configured(&cli, &serve_speech("spawn a developer.").0);
    let path = cli.shim_path(&[("ffmpeg", LIVE_RECORDER)]);
    let pane = echo_pane(&cli);
    let shown = || cli.tmux_out(&["capture-pane", "-p", "-t", &pane]);
    for (last, outcome) in [
        (
            vec![pane.as_str(), "nobody"],
            "heard: spawn a developer. (the pane has changed: prefix+] pastes it)\n",
        ),
        (
            vec!["--cancel", "nobody"],
            "recording dropped; the pane has changed, and keeps what was typed\n",
        ),
    ] {
        let recording = press(&cli, &path, &[&pane, "nobody"]).spawn().unwrap();
        assert!(cli.wait_for(10, || shown().ends_with("spawn a developer")));
        // Its user takes the line, and writes another.
        assert!(
            cli.tmux(&["send-keys", "-t", &pane, "C-u", "mine"])
                .status
                .success()
        );
        assert!(cli.wait_for(5, || shown().ends_with("mine")));
        said(press(&cli, &path, &last).output().unwrap());
        assert_eq!(said(recording.wait_with_output().unwrap()), outcome);
        assert_eq!(shown(), "mine");
        assert!(
            cli.tmux(&["send-keys", "-t", &pane, "C-u"])
                .status
                .success()
        );
        assert!(cli.wait_for(5, || shown().is_empty()));
    }
    assert_eq!(cli.tmux_out(&["show-buffer"]), "spawn a developer.");

    // Blanks are a change too, though none can be seen.
    let recording = press(&cli, &path, &[&pane, "nobody"]).spawn().unwrap();
    assert!(cli.wait_for(10, || shown().ends_with("spawn a developer")));
    assert!(
        cli.tmux(&["send-keys", "-t", &pane, "-l", "   "])
            .status
            .success()
    );
    said(press(&cli, &path, &[&pane, "nobody"]).output().unwrap());
    let outcome = said(recording.wait_with_output().unwrap());
    assert!(outcome.ends_with("prefix+] pastes it)\n"), "{outcome}");
    assert_eq!(shown(), "spawn a developer");
    let _ = cli.tmux(&["kill-server"]);
}

#[test]
fn what_was_said_outlives_the_pane_and_the_recorder() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    configured(&cli, &serve_speech("spawn a developer.").0);
    let path = cli.shim_path(&[("ffmpeg", LIVE_RECORDER)]);
    let pane = echo_pane(&cli);
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "other", "cat"])
            .status
            .success()
    );
    let shown = || cli.tmux_out(&["capture-pane", "-p", "-t", &pane]);
    let recording = press(&cli, &path, &[&pane, "nobody"]).spawn().unwrap();
    assert!(cli.wait_for(10, || shown() == "spawn a developer"));
    assert!(cli.tmux(&["kill-pane", "-t", &pane]).status.success());
    said(press(&cli, &path, &["other", "nobody"]).output().unwrap());
    assert_eq!(
        said(recording.wait_with_output().unwrap()),
        "heard: spawn a developer. (the pane has changed: prefix+] pastes it)\n"
    );
    assert_eq!(cli.tmux_out(&["show-buffer"]), "spawn a developer.");

    // A microphone that is unplugged ends its recorder.
    let unplugged = cli.dir.path().join("unplugged");
    let recorder = format!(
        "while [ ! -e '{}' ]; do printf 'abcdef'; sleep 0.05; done; echo 'no such device' >&2; exit 1",
        unplugged.display()
    );
    let path = cli.shim_path(&[("ffmpeg", &recorder)]);
    let recording = press(&cli, &path, &["--assistant", "nobody"])
        .spawn()
        .unwrap();
    listening(&cli);
    thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(&unplugged, "").unwrap();
    let output = recording.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let complaint = String::from_utf8_lossy(&output.stderr).into_owned();
    let audio = cli.state().join("neywa-talk.wav");
    assert!(
        complaint.contains("no such device")
            && complaint.ends_with(&format!(
                "; it is kept for `tx neywa transcribe {}`\n",
                audio.display()
            )),
        "{complaint}"
    );
    assert_eq!(
        cli.ok(&["neywa", "transcribe", audio.to_str().unwrap()]),
        "spawn a developer.\n"
    );
    let _ = cli.tmux(&["kill-server"]);
}

/// Off macOS, `setup` for a server on another machine wants an ffmpeg of the system's that reads
/// PulseAudio, and says how to get one; Homebrew is no part of it.
#[test]
#[cfg_attr(target_os = "macos", ignore = "macOS records through avfoundation")]
fn setup_off_macos_asks_for_an_ffmpeg_that_reads_pulseaudio() {
    let cli = Cli::new();
    configured(&cli, "http://localhost.invalid:1");
    let machine = cli.dir.path().join("machine");
    std::fs::create_dir_all(&machine).unwrap();
    let setup = |path: &str| cli.run(&["neywa", "setup"], &[("PATH", path)], "");
    let stopped = setup(machine.to_str().unwrap());
    assert_eq!(stopped.status.code(), Some(1), "{stopped:?}");
    assert_eq!(
        String::from_utf8_lossy(&stopped.stderr),
        "tx: neywa: ffmpeg is not installed: install it with the system's package manager, then \
         run `tx neywa setup` again\n"
    );
    // One built without PulseAudio lists other inputs only.
    let without = tx_tests::shim_path_in(
        &machine.join("without"),
        &[(
            "ffmpeg",
            "printf ' DE alsa            ALSA audio output\\n  E pulse           Pulse audio output\\n'",
        )],
    );
    let stopped = setup(&without);
    assert_eq!(stopped.status.code(), Some(1), "{stopped:?}");
    assert_eq!(
        String::from_utf8_lossy(&stopped.stderr),
        "tx: neywa: ffmpeg cannot record from pulse: install one built with it (Gentoo: \
         USE=pulseaudio), then run `tx neywa setup` again\n"
    );
    let with = tx_tests::shim_path_in(
        &machine.join("with"),
        &[(
            "ffmpeg",
            "printf ' DE pulse           Pulse audio output\\n'",
        )],
    );
    let output = setup(&with);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("✓ ffmpeg (pulse)"),
        "{output:?}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("Homebrew"),
        "{output:?}"
    );
}
