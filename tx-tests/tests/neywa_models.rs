//! `tx neywa models | load | unload`: CLI integration tests through the real `tx` and
//! `tx-engine-neywa` binaries, against a stand-in for a model server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};
use tx_tests::Cli;

/// A model server that lists three models and holds what it was last told to: the request
/// lines it got.
fn serve_models() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::clone(&seen);
    thread::spawn(move || {
        let mut loaded: Option<String> = Some("org/qwen4".to_owned());
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let request_line = request_line.trim().trim_end_matches(" HTTP/1.1").to_owned();
            requests.lock().unwrap().push(request_line.clone());
            let answer = match request_line.as_str() {
                "GET /v1/models" => json!({ "data": [
                    { "id": "org/speech" }, { "id": "org/qwen4" }, { "id": "org/qwen3" },
                ] }),
                "GET /health" => {
                    let mut slots =
                        json!({ "stt": { "model": "org/speech", "model_kind": "audio_stt" } });
                    if let Some(model) = &loaded {
                        slots["text_generation"] =
                            json!({ "model": model, "model_kind": "text_generation" });
                    }
                    json!({ "status": "healthy", "loaded_model": loaded, "loaded_models": slots })
                }
                "POST /v1/models/load" => {
                    let asked: Value = serde_json::from_slice(&body).unwrap();
                    loaded = Some(asked["model"].as_str().unwrap().to_owned());
                    json!({ "status": "loaded", "model": loaded })
                }
                "POST /unload" => match loaded.take() {
                    Some(_) => json!({ "status": "success" }),
                    None => json!({ "status": "no_model_loaded" }),
                },
                other => panic!("unexpected request {other:?}"),
            }
            .to_string();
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

fn write_agent(cli: &Cli, id: &str, name: &str, base_url: &str, model: &str) {
    let path = tx_tests::record_path(cli, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = json!({
        "version": 2, "id": id, "name": name, "engine": "neywa",
        "working_directory": cli.dir.path().to_str().unwrap(), "roles": [],
        "state": "idle", "created_at": 1.0, "last_modified_at": 2.0, "tags": [],
        "ext": {"neywa": {"model": model, "base_url": base_url}}
    });
    std::fs::write(path, record.to_string()).unwrap();
}

#[test]
fn the_models_of_a_server_are_listed_loaded_and_unloaded() {
    let cli = Cli::new();
    let (base_url, seen) = serve_models();
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{base_url}\"\n      models: {{ small: org/qwen3 }}\n"
    ));
    write_agent(
        &cli,
        "11111111-1111-4111-8111-111111111111",
        "coder",
        &base_url,
        "org/qwen4",
    );
    assert!(
        cli.fails(&["neywa"], 2)
            .contains("tx neywa models [--server URL]")
    );

    assert_eq!(
        cli.ok(&["neywa", "models"]),
        format!(
            "{base_url}\n\
             ● org/speech  loaded · audio_stt\n\
             ● org/qwen4   loaded · coder\n\
             \u{20} org/qwen3\n"
        )
    );

    // A name the settings give a model is the model; the server answers when it holds it.
    assert_eq!(
        cli.ok(&["neywa", "load", "small"]),
        format!("loaded org/qwen3 on {base_url}\n")
    );
    let listing: Value = serde_json::from_str(&cli.ok(&["neywa", "models", "--json"])).unwrap();
    assert_eq!(listing["base_url"], base_url);
    assert_eq!(
        listing["models"],
        json!([
            { "id": "org/speech", "loaded": true, "kind": "audio_stt", "agents": [] },
            { "id": "org/qwen4", "loaded": false, "kind": null, "agents": ["coder"] },
            { "id": "org/qwen3", "loaded": true, "kind": "text_generation", "agents": [] },
        ])
    );

    assert_eq!(
        cli.ok(&["neywa", "unload", "--server", &format!("{base_url}/")]),
        format!("unloaded every model {base_url} held\n")
    );
    assert_eq!(
        cli.ok(&["neywa", "unload"]),
        format!("{base_url} held no model\n")
    );
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with("POST"))
            .collect::<Vec<_>>(),
        ["POST /v1/models/load", "POST /unload", "POST /unload"]
    );

    // No server there: the engine's own words, and exit 1.
    let refused = cli.fails(&["neywa", "models", "--server", "http://127.0.0.1:1"], 1);
    assert!(
        refused.starts_with("tx: neywa: no model server at http://127.0.0.1:1"),
        "{refused}"
    );
}
