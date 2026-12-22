//! What a local model server (`neywa`: Nativ, or `mlx_vlm server`) says of itself, asked with a
//! minimal std-only HTTP `GET`.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ServerHealth {
    pub base_url: String,
    pub loaded_model: Option<String>,
    pub effective_context_limit: Option<u64>,
    /// What reads the loaded model's tool calls out of its text. Without one an agent's calls
    /// arrive as plain text and nothing runs.
    pub loaded_tool_parser: Option<String>,
    pub apc: PrefixCache,
}

/// The server's automatic prefix cache. The figures are the server's own, over every client
/// since the model was loaded, not one agent's.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PrefixCache {
    pub enabled: Option<bool>,
    /// The share of the prompt tokens it was asked for that it had, `0.0` to `1.0`.
    pub token_hit_rate: Option<f64>,
    /// How many checkpoints of a prompt it keeps: what a new turn can resume from.
    pub checkpoint_entries: Option<u64>,
    /// What it may keep in memory, and what it does.
    pub memory_max_bytes: Option<u64>,
    pub resident_bytes: Option<u64>,
}

/// The JSON object `GET <base_url><path>` answers over plain HTTP; `None` if non-HTTP,
/// unreachable, non-200, or not a JSON object.
pub(crate) fn get(base_url: &str, path: &str) -> Option<Value> {
    // shortcut: expects `http://host:port` and uses HTTP/1.0 to avoid chunked decoding;
    // upgrade if a local server uses a path prefix, HTTPS, or requires HTTP/1.1.
    let authority = base_url.strip_prefix("http://")?.trim_end_matches('/');
    let address = authority.to_socket_addrs().ok()?.next()?;

    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT).ok()?;
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    stream
        .write_all(format!("GET {path} HTTP/1.0\r\nHost: {authority}\r\n\r\n").as_bytes())
        .ok()?;

    let mut response = Vec::new();
    stream
        .take(MAX_RESPONSE_BYTES)
        .read_to_end(&mut response)
        .ok()?;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")?;
    let status_line = std::str::from_utf8(&response[..split])
        .ok()?
        .lines()
        .next()?;
    if status_line.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    serde_json::from_slice::<Value>(&response[split + 4..])
        .ok()
        .filter(Value::is_object)
}

/// What the server at `base_url` says of itself: `/health`, without which there is nothing to
/// say, then its settings and its cache's figures, each of which a server may not have.
pub fn fetch_health(base_url: &str) -> Option<ServerHealth> {
    let health = get(base_url, "/health")?;
    let settings = get(base_url, "/v1/settings").unwrap_or_default();
    let cache = get(base_url, "/v1/cache/stats").unwrap_or_default();
    Some(ServerHealth {
        base_url: base_url.to_owned(),
        loaded_model: health["loaded_model"].as_str().map(str::to_owned),
        effective_context_limit: health["effective_context_limit"].as_u64(),
        loaded_tool_parser: health["loaded_tool_parser"].as_str().map(str::to_owned),
        apc: PrefixCache {
            enabled: health["apc_enabled"].as_bool(),
            token_hit_rate: cache["token_hit_rate"].as_f64(),
            checkpoint_entries: settings["current"]["apc_checkpoint_entries"].as_u64(),
            memory_max_bytes: cache["memory_max_bytes"].as_u64(),
            resident_bytes: cache["resident_bytes"].as_u64(),
        },
    })
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// A server that answers each of `answers` once, in order, whatever is asked.
    fn serving(answers: &'static [&'static str]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0u8; 512]);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        format!("http://{address}")
    }

    #[test]
    fn the_health_the_settings_and_the_cache_figures_are_one_report() {
        let health = fetch_health(&serving(&[
            "HTTP/1.0 200 OK\r\n\r\n{\"loaded_model\":\"qwen3\",\"effective_context_limit\":262144,\"loaded_tool_parser\":\"qwen3_coder\",\"apc_enabled\":true}",
            "HTTP/1.0 200 OK\r\n\r\n{\"schema\":[],\"current\":{\"apc_checkpoint_entries\":16}}",
            "HTTP/1.0 200 OK\r\n\r\n{\"token_hit_rate\":0.5,\"memory_max_bytes\":8,\"resident_bytes\":2}",
        ]))
        .expect("health");
        assert_eq!(health.loaded_model.as_deref(), Some("qwen3"));
        assert_eq!(health.effective_context_limit, Some(262_144));
        assert_eq!(health.loaded_tool_parser.as_deref(), Some("qwen3_coder"));
        assert_eq!(
            health.apc,
            PrefixCache {
                enabled: Some(true),
                token_hit_rate: Some(0.5),
                checkpoint_entries: Some(16),
                memory_max_bytes: Some(8),
                resident_bytes: Some(2),
            }
        );
    }

    #[test]
    fn a_server_with_health_alone_reports_that_and_one_without_reports_nothing() {
        let health = fetch_health(&serving(&[
            "HTTP/1.0 200 OK\r\n\r\n{\"loaded_model\":\"qwen3\",\"loaded_tool_parser\":null}",
            "HTTP/1.0 404 Not Found\r\n\r\n{}",
            "HTTP/1.0 200 OK\r\n\r\nnot json",
        ]))
        .expect("health");
        assert_eq!(health.loaded_model.as_deref(), Some("qwen3"));
        assert_eq!(health.loaded_tool_parser, None);
        assert_eq!(health.apc, PrefixCache::default());
        assert!(fetch_health(&serving(&["HTTP/1.0 503 Down\r\n\r\n{}"])).is_none());
        assert!(fetch_health("https://127.0.0.1:1").is_none());
    }
}
