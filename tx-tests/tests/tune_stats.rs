//! `tx tune stats`: CLI integration tests through the real `tx` and `tx-tune` binaries, against
//! a stand-in for a model server's `GET /metrics`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use serde_json::{Value, json};
use tx_tests::Cli;

/// A model server that answers every request with `body`, and counts them.
fn serve_metrics(body: String) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0u8; 512]);
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(format!("HTTP/1.0 200 OK\r\n\r\n{body}").as_bytes());
        }
    });
    (format!("http://{address}"), asked)
}

fn metrics() -> String {
    json!({
        "latest": {
            "timestamp_unix": 100.0, "endpoint": "/v1/messages", "model": "org/qwen4",
            "prompt_tokens": 5060, "prefill_tok_s": 1067.4, "decode_tok_s": 48.7,
            "peak_memory_gb": 52.13,
        },
        "summary": { "in_flight": 0, "prompt_tokens_total": 9000 },
        "server": {
            "loaded_model": "org/qwen4", "model_ready": true, "preload_in_progress": false,
            "model_load_progress": { "stage": "ready", "stage_percent": null, "model": "org/qwen4" },
            "effective_context_limit": 1_048_576,
            "apc": { "matched_tokens": 7000, "token_hit_rate": 1.0 },
        },
    })
    .to_string()
}

fn write_agent(cli: &Cli, id: &str, name: &str, state: &str, base_url: &str, model: &str) {
    let path = tx_tests::record_path(cli, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = json!({
        "version": 2, "id": id, "name": name, "engine": "neywa",
        "working_directory": cli.dir.path().to_str().unwrap(), "roles": [],
        "state": state, "created_at": 1.0, "last_modified_at": 2.0, "tags": [],
        "ext": {"neywa": {"model": model, "base_url": base_url}}
    });
    std::fs::write(path, record.to_string()).unwrap();
}

#[test]
fn the_servers_of_the_running_agents_are_each_asked_once() {
    let cli = Cli::new();
    cli.fails(&["tune", "stats", "--loud"], 2);
    assert_eq!(
        cli.ok(&["tune", "stats"]),
        "no running agent is on a model server\n"
    );
    assert_eq!(cli.ok(&["tune", "stats", "--status"]), "");

    // Two running agents on one server, one of them on another model; an ended one, which is
    // not counted; and one whose server does not answer.
    let (base_url, asked) = serve_metrics(metrics());
    write_agent(
        &cli,
        "11111111-1111-4111-8111-111111111111",
        "coder",
        "working",
        &base_url,
        "org/qwen4",
    );
    write_agent(
        &cli,
        "22222222-2222-4222-8222-222222222222",
        "helper",
        "idle",
        &format!("{base_url}/"),
        "org/qwen3",
    );
    write_agent(
        &cli,
        "33333333-3333-4333-8333-333333333333",
        "done",
        "ended",
        "http://127.0.0.1:1",
        "org/qwen4",
    );

    let servers: Value = serde_json::from_str(&cli.ok(&["tune", "stats", "--json"])).unwrap();
    assert_eq!(servers.as_array().unwrap().len(), 1, "{servers}");
    let server = &servers[0];
    assert_eq!(server["base_url"], base_url);
    assert_eq!(server["agents"], json!(["coder", "helper"]));
    assert_eq!(server["health"], "ready");
    assert_eq!(server["model"], "org/qwen4");
    assert_eq!(server["decode_tok_s"], 48.7);
    assert_eq!(server["peak_memory_gb"], 52.13);
    assert_eq!(
        server["other_model"],
        json!([{ "agent": "helper", "model": "org/qwen3" }])
    );
    assert!(server["cache_share"].is_null(), "one sample has no share");

    // Asked again at once, in both other forms: the sample that was kept answers.
    let segment = cli.ok(&["tune", "stats", "--status"]);
    assert!(
        segment.contains("qwen4 · 49 tok/s · 52 GB") && segment.contains("helper wants qwen3"),
        "{segment:?}"
    );
    assert!(
        cli.ok(&["tune", "stats"])
            .contains("decode        49 tok/s\n")
    );
    // One agent's line, as its engine's own status line shows it: plain text, the engine first.
    assert_eq!(
        cli.ok(&["tune", "stats", "--line", "coder"]),
        "neywa · qwen4 · 49 tok/s · 52 GB"
    );
    assert_eq!(
        cli.ok(&["tune", "stats", "--line", "helper"]),
        "neywa · qwen3 is not loaded · the server holds qwen4"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1, "the server was asked once");
    assert_eq!(
        cli.fails(&["tune", "stats", "--line", "nobody"], 1),
        "tune stats: agent 'nobody' not found\n"
    );
    cli.fails(&["tune", "stats", "--line"], 2);

    write_agent(
        &cli,
        "33333333-3333-4333-8333-333333333333",
        "done",
        "idle",
        "http://127.0.0.1:1",
        "org/qwen4",
    );
    let servers: Value = serde_json::from_str(&cli.ok(&["tune", "stats", "--json"])).unwrap();
    assert_eq!(servers[0]["base_url"], "http://127.0.0.1:1");
    assert_eq!(servers[0]["health"], "down");
    assert!(
        cli.ok(&["tune", "stats", "--status"])
            .contains("model server down")
    );
}

/// The last line of the outer terminal's screen: the status line of what is attached in it.
fn status_line(cli: &Cli) -> String {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["-f", "/dev/null", "capture-pane", "-p", "-t", "=outer:"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .last()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn the_status_line_of_a_view_shows_the_server_of_a_running_agent() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n");
    cli.ok(&["update"]);

    // An agent that runs: one whose session is gone is ended by the server, and has no segment.
    // Its engine data gains the address of a model server, as the `neywa` engine's has.
    let (base_url, asked) = serve_metrics(metrics());
    let record = tx_tests::record_path(&cli, &cli.create("coder"));
    let mut agent: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    agent["ext"]["claude"]["base_url"] = json!(base_url);
    std::fs::write(&record, agent.to_string()).unwrap();
    cli.in_outer_pane(&format!(
        "env SHELL={} {} {} ui attach home",
        tx_tests::suite_shell(),
        tx_tests::tx_bin().display(),
        cli.arguments()
    ));
    assert!(cli.wait_for(10, || {
        cli.tmux_out(&["show-option", "-gv", "@tx-model-stats"])
            .contains("tune stats --status")
    }));
    assert!(
        cli.tmux_out(&["show-option", "-gv", "status-right"])
            .contains("#{?@tx-model-servers,#{E:@tx-model-stats},}")
    );
    // The status line asks for the segment only once it was told that a server is in use:
    // until then nothing runs for it, however often the line is drawn.
    let in_use = || cli.tmux_out(&["show-option", "-gqv", "@tx-model-servers"]);
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert_eq!((asked.load(Ordering::SeqCst), in_use().as_str()), (0, ""));
    assert!(!status_line(&cli).contains("qwen4"));
    // A neywa agent's own status line tells it, every few seconds.
    assert!(
        cli.ok(&["tune", "stats", "--line", "coder"])
            .contains("qwen4")
    );
    assert_eq!(in_use(), "1");
    assert!(
        cli.wait_for(20, || status_line(&cli)
            .contains("qwen4 · 49 tok/s · 52 GB")),
        "the status line: {:?}",
        status_line(&cli)
    );
    // Drawn again and again, the server is still asked no more than once per two seconds.
    std::thread::sleep(std::time::Duration::from_secs(4));
    let requests = asked.load(Ordering::SeqCst);
    assert!((1..=8).contains(&requests), "{requests} requests");

    // With the last agent on a server gone, the line's own asking takes the mark away, and
    // with it the segment and the asking.
    cli.ok(&["stop", "coder"]);
    assert!(cli.wait_for(20, || in_use().is_empty()));
    assert!(cli.wait_for(20, || !status_line(&cli).contains("qwen4")));
}
