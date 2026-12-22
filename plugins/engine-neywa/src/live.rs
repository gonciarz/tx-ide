//! Live transcription: what is said is typed while it is said.
//!
//! A server with a streaming speech model takes audio as it is recorded and answers with the
//! text piece by piece (`/v1/audio/transcriptions/realtime`, a WebSocket): the client sends
//! `input_audio_buffer.append` with base64 PCM16 at the rate the session names, then
//! `input_audio_buffer.commit`; the server sends `…transcription.delta` for each piece and
//! `…transcription.completed` at the end. A session is one utterance, two minutes at most.
//!
//! Only some speech models can (the server refuses the session for the others, and [`open`]
//! says so), and `talk` ends there: a recording kept whole is for a `talk` with no live model.
//!
//! The WebSocket client here is the little of the protocol this needs, over plain TCP: text
//! frames, pings and the close. The engine depends on tx-core alone, and the server is on this
//! machine or one next to it.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

/// How long the server gets to answer the handshake and to create the session; a speech model
/// that is not in memory is loaded for it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `bytes` in base64, padded.
pub fn base64(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let sextets = [
            group[0] >> 2,
            (group[0] & 0x03) << 4 | group[1] >> 4,
            (group[1] & 0x0f) << 2 | group[2] >> 6,
            group[2] & 0x3f,
        ];
        for (index, sextet) in sextets.into_iter().enumerate() {
            text.push(if index <= chunk.len() {
                ALPHABET[sextet as usize] as char
            } else {
                '='
            });
        }
    }
    text
}

/// Eight bytes nobody chose: a frame's mask and the handshake's key need no more than that.
fn arbitrary() -> [u8; 8] {
    RandomState::new().build_hasher().finish().to_be_bytes()
}

/// `text` as a query value: everything but letters, digits and `-._~` percent-encoded.
fn query_value(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The half of a WebSocket that sends: shared, as a ping is answered from the reading side.
#[derive(Clone)]
pub struct Sender {
    stream: Arc<Mutex<TcpStream>>,
}

impl Sender {
    fn frame(&self, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        // A client's frames are masked; the frame is whole (FIN).
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            length @ 0..=125 => frame.push(0x80 | length as u8),
            length @ 126..=65_535 => {
                frame.push(0x80 | 126);
                frame.extend((length as u16).to_be_bytes());
            }
            length => {
                frame.push(0x80 | 127);
                frame.extend((length as u64).to_be_bytes());
            }
        }
        let mask = &arbitrary()[..4];
        frame.extend(mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        self.stream
            .lock()
            .expect("no sender panics")
            .write_all(&frame)
    }

    /// One JSON message.
    pub fn send(&self, message: &Value) -> std::io::Result<()> {
        self.frame(0x1, message.to_string().as_bytes())
    }

    /// The close, said and not waited for.
    pub fn close(&self) {
        let _ = self.frame(0x8, &[]);
    }
}

/// The half of a WebSocket that receives.
pub struct Receiver {
    reader: BufReader<TcpStream>,
    sender: Sender,
}

impl Receiver {
    /// The next JSON message; `None` once the server has closed or what it sent is not one.
    pub fn receive(&mut self) -> Option<Value> {
        let mut message = Vec::new();
        loop {
            let mut head = [0u8; 2];
            self.reader.read_exact(&mut head).ok()?;
            let length = match head[1] & 0x7f {
                126 => {
                    let mut extended = [0u8; 2];
                    self.reader.read_exact(&mut extended).ok()?;
                    u64::from(u16::from_be_bytes(extended))
                }
                127 => {
                    let mut extended = [0u8; 8];
                    self.reader.read_exact(&mut extended).ok()?;
                    u64::from_be_bytes(extended)
                }
                short => u64::from(short),
            };
            let mut mask = [0u8; 4];
            let masked = head[1] & 0x80 != 0;
            if masked {
                self.reader.read_exact(&mut mask).ok()?;
            }
            let mut payload = vec![0u8; usize::try_from(length).ok()?];
            self.reader.read_exact(&mut payload).ok()?;
            if masked {
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[index % 4];
                }
            }
            match head[0] & 0x0f {
                // Text, or more of it.
                0x0 | 0x1 => {
                    message.extend(payload);
                    if head[0] & 0x80 != 0 {
                        return serde_json::from_slice(&message).ok();
                    }
                }
                0x8 => return None,
                0x9 => self.sender.frame(0xA, &payload).ok()?,
                _ => {}
            }
        }
    }
}

/// A live session, created: its two halves, and the sample rate the server wants its audio at.
pub struct Session {
    pub sender: Sender,
    pub receiver: Receiver,
    pub sample_rate: u32,
}

/// Opens a live transcription session with the speech `model` on the server at `base_url`.
/// A server that is not there, an address this cannot reach (`https`), and a model that cannot
/// transcribe live are all an error, in the server's words where it has any.
pub fn open(base_url: &str, api_key: &str, model: &str) -> Result<Session, String> {
    let authority = crate::local::authority(base_url)
        .ok_or_else(|| format!("{base_url}: live transcription needs an http:// address"))?;
    let failed = |error: std::io::Error| format!("{base_url}: {error}");
    let mut stream = TcpStream::connect(&authority).map_err(failed)?;
    stream
        .set_read_timeout(Some(OPEN_TIMEOUT))
        .map_err(failed)?;
    let key = base64(&[arbitrary(), arbitrary()].concat());
    write!(
        stream,
        "GET /v1/audio/transcriptions/realtime?model={} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {api_key}\r\n\r\n",
        query_value(model)
    )
    .map_err(failed)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(failed)?);
    let mut status = String::new();
    reader.read_line(&mut status).map_err(failed)?;
    if !status.starts_with("HTTP/1.1 101") {
        return Err(format!(
            "{base_url} has no live transcription ({})",
            status.trim()
        ));
    }
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).map_err(failed)?;
        if header.trim().is_empty() {
            break;
        }
    }
    let sender = Sender {
        stream: Arc::new(Mutex::new(stream)),
    };
    let mut receiver = Receiver {
        reader,
        sender: sender.clone(),
    };
    let first = receiver
        .receive()
        .ok_or_else(|| format!("{base_url} closed the live session at once"))?;
    if first["type"] != "session.created" {
        return Err(first["error"]["message"]
            .as_str()
            .unwrap_or("the server did not create a live session")
            .to_owned());
    }
    let sample_rate = first["session"]["input_audio_sample_rate"]
        .as_u64()
        .and_then(|rate| u32::try_from(rate).ok())
        .ok_or("the live session names no sample rate")?;
    // From here on the reading side waits as long as the session lasts.
    receiver
        .reader
        .get_ref()
        .set_read_timeout(None)
        .map_err(failed)?;
    Ok(Session {
        sender,
        receiver,
        sample_rate,
    })
}

/// What the server said, as far as typing needs it.
#[derive(Debug, PartialEq, Eq)]
pub enum Said {
    /// More of the text.
    Delta(String),
    /// The utterance is whole: there is no more to come.
    Completed,
    /// The session failed, in the server's words.
    Failed(String),
    /// Something else (the session's bookkeeping).
    Other,
}

pub fn said(message: &Value) -> Said {
    match message["type"].as_str().unwrap_or_default() {
        "conversation.item.input_audio_transcription.delta" => {
            Said::Delta(message["delta"].as_str().unwrap_or_default().to_owned())
        }
        "conversation.item.input_audio_transcription.completed" => Said::Completed,
        "error" => Said::Failed(
            message["error"]["message"]
                .as_str()
                .unwrap_or("the live session failed")
                .to_owned(),
        ),
        _ => Said::Other,
    }
}

/// `audio`, PCM16, as the message that appends it to the utterance.
pub fn append(audio: &[u8]) -> Value {
    json!({ "type": "input_audio_buffer.append", "audio": base64(audio) })
}

/// The message that ends the utterance: the server transcribes what is left and completes.
pub fn commit() -> Value {
    json!({ "type": "input_audio_buffer.commit" })
}

/// The message that ends the session without a transcript.
pub fn cancel() -> Value {
    json!({ "type": "session.cancel" })
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn base64_pads_what_is_not_a_multiple_of_three() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd, 0x00]), "//79AA==");
    }

    #[test]
    fn a_model_id_is_a_query_value() {
        assert_eq!(
            query_value("mlx-community/nemotron-3.5 asr"),
            "mlx-community%2Fnemotron-3.5%20asr"
        );
    }

    /// One unmasked text frame, as a server sends it.
    fn server_frame(text: &str) -> Vec<u8> {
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

    /// The payload of one masked frame a client sent, and its opcode.
    fn client_frame(reader: &mut impl Read) -> (u8, Vec<u8>) {
        let mut head = [0u8; 2];
        reader.read_exact(&mut head).unwrap();
        assert_ne!(head[1] & 0x80, 0, "a client masks its frames");
        let length = match head[1] & 0x7f {
            126 => {
                let mut extended = [0u8; 2];
                reader.read_exact(&mut extended).unwrap();
                usize::from(u16::from_be_bytes(extended))
            }
            short => usize::from(short),
        };
        let mut mask = [0u8; 4];
        reader.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; length];
        reader.read_exact(&mut payload).unwrap();
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        (head[0] & 0x0f, payload)
    }

    #[test]
    fn a_session_is_opened_fed_and_read_over_a_websocket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                request.push_str(&line);
            }
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n")
                .unwrap();
            let created = json!({ "type": "session.created",
                "session": { "input_audio_sample_rate": 16_000 } });
            stream
                .write_all(&server_frame(&created.to_string()))
                .unwrap();
            let (_, appended) = client_frame(&mut reader);
            // A ping in the middle is answered and not taken for a message.
            stream.write_all(&[0x89, 0x02, b'h', b'i']).unwrap();
            // Longer than 125 bytes: the extended length, and a message in two frames.
            let long = json!({ "type": "conversation.item.input_audio_transcription.delta",
                "delta": "word ".repeat(40) })
            .to_string();
            let (first, second) = long.split_at(60);
            let mut split = vec![0x01, first.len() as u8];
            split.extend(first.as_bytes());
            split.extend([0x80, 126]);
            split.extend((second.len() as u16).to_be_bytes());
            split.extend(second.as_bytes());
            stream.write_all(&split).unwrap();
            let (opcode, payload) = client_frame(&mut reader);
            assert_eq!((opcode, payload.as_slice()), (0xA, &b"hi"[..]));
            stream.write_all(&[0x88, 0x00]).unwrap();
            (request, String::from_utf8(appended).unwrap())
        });

        let mut session = open(&base_url, "secret", "org/streaming asr").unwrap();
        assert_eq!(session.sample_rate, 16_000);
        session.sender.send(&append(&[1, 0, 2, 0])).unwrap();
        assert_eq!(
            said(&session.receiver.receive().unwrap()),
            Said::Delta("word ".repeat(40))
        );
        assert_eq!(session.receiver.receive(), None, "the server closed");

        let (request, appended) = server.join().unwrap();
        assert!(
            request.starts_with(
                "GET /v1/audio/transcriptions/realtime?model=org%2Fstreaming%20asr HTTP/1.1\r\n"
            ),
            "{request}"
        );
        assert!(request.contains("Authorization: Bearer secret\r\n"));
        assert_eq!(
            appended,
            r#"{"type":"input_audio_buffer.append","audio":"AQACAA=="}"#
        );
    }

    #[test]
    fn a_model_that_cannot_transcribe_live_is_refused_in_the_servers_words() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .unwrap();
            let refusal = json!({ "type": "error",
                "error": { "message": "Model does not support live-input STT" } });
            stream
                .write_all(&server_frame(&refusal.to_string()))
                .unwrap();
        });
        assert_eq!(
            open(&base_url, "secret", "org/granite").err().as_deref(),
            Some("Model does not support live-input STT")
        );
        assert!(
            open("https://example.invalid", "secret", "m")
                .err()
                .unwrap()
                .contains("needs an http:// address")
        );
        assert_eq!(said(&commit()), Said::Other);
        assert_eq!(cancel()["type"], "session.cancel");
    }
}
