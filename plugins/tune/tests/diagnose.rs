//! `tx tune diagnose <agent>`: CLI integration tests through the real `tx` and `tx-tune` binaries.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use serde_json::{Value, json};
use tx_tests::{Cli, lists_verb};

fn write_record(cli: &Cli, id: &str, record: &Value) {
    let path = tx_tests::record_path(cli, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, record.to_string()).unwrap();
}

fn serve_health(body: &'static str, requests: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for _ in 0..requests {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.read(&mut [0u8; 512]);
                let _ = stream.write_all(format!("HTTP/1.0 200 OK\r\n\r\n{body}").as_bytes());
            }
        }
    });
    format!("http://{address}")
}

#[test]
fn help_usage_and_unknown_agent() {
    let cli = Cli::with_plugins(&["tune"]);
    assert!(lists_verb(&cli.ok(&["help"]), "tune"));
    cli.fails(&["tune", "diagnose"], 2);
    cli.fails(&["tune", "diagnose", "alice", "--bogus"], 2);
    assert!(
        cli.fails(&["tune", "diagnose", "nobody"], 1)
            .contains("not found")
    );
}

#[test]
fn diagnoses_live_claude_archived_neywa_mismatched_server_and_unsupported_engine() {
    let cli = Cli::with_plugins(&["tune", "engine-claude"]);

    // 1. Live Claude session
    let claude_id = "11111111-1111-4111-8111-111111111111";
    let transcript = cli.dir.path().join("claude.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"api-request\",\"id\":\"r1\",\"timestamp\":\"2026-12-01T10:00:00.000Z\"}\n\
         {\"type\":\"assistant\",\"requestRef\":\"r1\",\"timestamp\":\"2026-12-01T10:00:04.000Z\",\"thinkingDurationMs\":1500,\"message\":{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"\"},{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"input_tokens\":2,\"cache_creation_input_tokens\":7811,\"cache_read_input_tokens\":8050,\"output_tokens\":123,\"output_tokens_details\":{\"thinking_tokens\":22}}}}\n\
         {\"type\":\"system\",\"subtype\":\"turn_duration\",\"durationMs\":4000}\n",
    )
    .unwrap();
    write_record(
        &cli,
        claude_id,
        &json!({
            "version": 2, "id": claude_id, "name": "cloud-dev", "engine": "claude",
            "working_directory": cli.dir.path().to_str().unwrap(), "roles": [],
            "state": "idle", "created_at": 1.0, "last_modified_at": 2.0, "tags": [],
            "ext": {"claude": {"model": "claude-opus-5-5", "effort": "high",
                "conversation_id": claude_id, "transcript_path": transcript.to_str().unwrap()}}
        }),
    );

    let report: Value =
        serde_json::from_str(&cli.ok(&["tune", "diagnose", "cloud-dev", "--json"])).unwrap();
    assert_eq!(report["transcript_source"], "live");
    assert_eq!(report["summary"]["first_prompt_tokens"], 15_863);
    assert_eq!(report["summary"]["cache_creation_tokens"], 7_811);
    assert_eq!(report["summary"]["thinking_tokens"], 22);
    assert!(report["summary"]["thinking_characters"].is_null());
    assert!(
        cli.ok(&["tune", "diagnose", "cloud-dev"])
            .contains("15,863")
    );

    // 2. Archived Neywa session (disabled engine fallback + matching server /health + signals)
    let neywa_id = "22222222-2222-4222-8222-222222222222";
    let archived = tx_tests::record_path(&cli, neywa_id)
        .parent()
        .unwrap()
        .join("archive")
        .join(format!("{neywa_id}.jsonl"));
    std::fs::create_dir_all(archived.parent().unwrap()).unwrap();
    std::fs::write(
        &archived,
        "{\"type\":\"api-request\",\"id\":\"r1\",\"timestamp\":\"2026-12-01T13:00:00.000Z\"}\n\
         {\"type\":\"assistant\",\"requestRef\":\"r1\",\"timestamp\":\"2026-12-01T13:00:10.000Z\",\"message\":{\"id\":\"m1\",\"model\":\"qwen-27b\",\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Read\"}],\"usage\":{\"input_tokens\":10000,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":100}}}\n\
         {\"type\":\"api-request\",\"id\":\"r2\",\"timestamp\":\"2026-12-01T13:00:30.000Z\"}\n\
         {\"type\":\"assistant\",\"requestRef\":\"r2\",\"timestamp\":\"2026-12-01T13:02:10.000Z\",\"thinkingDurationMs\":95000,\"message\":{\"id\":\"m2\",\"model\":\"qwen-27b\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"try <tool_call>bash</tool_call>\"}],\"usage\":{\"input_tokens\":40000,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":2000}}}\n",
    )
    .unwrap();
    // Two agents are diagnosed against it, and each asks for its health, settings and cache.
    let health_url = serve_health(
        r#"{"loaded_model":"qwen-27b","effective_context_limit":200000,"loaded_tool_parser":"qwen3_coder"}"#,
        6,
    );
    write_record(
        &cli,
        neywa_id,
        &json!({
            "version": 2, "id": neywa_id, "name": "local-qwen", "engine": "neywa",
            "working_directory": cli.dir.path().to_str().unwrap(), "roles": [],
            "state": "ended", "created_at": 1.0, "last_modified_at": 2.0, "tags": [],
            "ext": {"neywa": {"model": "qwen-27b", "base_url": health_url,
                "conversation_id": neywa_id, "transcript_path": "/nonexistent/deleted.jsonl"}}
        }),
    );

    let report: Value =
        serde_json::from_str(&cli.ok(&["tune", "diagnose", "local-qwen", "--json"])).unwrap();
    assert_eq!(report["transcript_source"], "archive");
    assert_eq!(report["summary"]["context_window"], 200_000);
    assert_eq!(report["summary"]["peak_context_pct"], 20.0);
    assert_eq!(report["summary"]["full_cache_misses"], 1);
    assert_eq!(report["summary"]["longest_step"]["step"], 2);
    assert_eq!(report["summary"]["longest_step"]["output_tokens"], 2_000);
    assert_eq!(report["signals"][0]["kind"], "full_cache_miss");
    assert_eq!(report["signals"][1]["kind"], "thinking_only_end");
    assert_eq!(report["signals"][1]["tool_call_in_thinking"], true);

    // 3. Neywa session whose model differs from server's loaded_model leaves context_window null
    let other_id = "44444444-4444-4444-8444-444444444444";
    let other_transcript = cli.dir.path().join("qwen4b.jsonl");
    std::fs::write(
        &other_transcript,
        "{\"type\":\"api-request\",\"id\":\"r1\",\"timestamp\":\"2026-12-01T13:00:00.000Z\"}\n\
         {\"type\":\"assistant\",\"requestRef\":\"r1\",\"timestamp\":\"2026-12-01T13:00:02.000Z\",\"message\":{\"id\":\"m1\",\"model\":\"qwen-4b\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"input_tokens\":5000,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":20}}}\n",
    )
    .unwrap();
    write_record(
        &cli,
        other_id,
        &json!({
            "version": 2, "id": other_id, "name": "old-qwen", "engine": "neywa",
            "working_directory": cli.dir.path().to_str().unwrap(), "roles": [],
            "state": "ended", "created_at": 1.0, "last_modified_at": 2.0, "tags": [],
            "ext": {"neywa": {"model": "qwen-4b", "base_url": health_url,
                "conversation_id": other_id, "transcript_path": other_transcript.to_str().unwrap()}}
        }),
    );
    let report: Value =
        serde_json::from_str(&cli.ok(&["tune", "diagnose", "old-qwen", "--json"])).unwrap();
    assert!(report["summary"]["context_window"].is_null());
    assert!(report["summary"]["peak_context_pct"].is_null());
    assert_eq!(report["server"]["loaded_model"], "qwen-27b");
    assert_eq!(report["server"]["loaded_tool_parser"], "qwen3_coder");
    assert!(report["server"]["apc"]["checkpoint_entries"].is_null());

    // 4. Unsupported engine exits 0 with an explicit note
    let codex_id = "33333333-3333-4333-8333-333333333333";
    write_record(
        &cli,
        codex_id,
        &json!({
            "version": 2, "id": codex_id, "name": "codex-a", "engine": "codex",
            "working_directory": cli.dir.path().to_str().unwrap(), "roles": [],
            "state": "ended", "created_at": 1.0, "last_modified_at": 2.0, "tags": [], "ext": {}
        }),
    );
    let report: Value =
        serde_json::from_str(&cli.ok(&["tune", "diagnose", "codex-a", "--json"])).unwrap();
    assert!(report["summary"].is_null());
    assert!(
        report["note"]
            .as_str()
            .unwrap()
            .contains("no transcript reader")
    );
}
