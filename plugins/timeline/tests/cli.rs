//! `tx timeline`, `_timeline-json`, `_timeline-attach` through the binary: main's fixture
//! payload and frame, malformed ext tolerance, and disabled engine reporting.

mod world;

use std::path::PathBuf;
use std::process::Output;

use serde_json::Value;
use tx_tests::{Cli, lists_verb};

fn fixtures() -> PathBuf {
    world::fixture_dir()
}

/// The fixture world's records in the state dir.
fn seed(cli: &Cli) -> Value {
    for record in world::records(&fixtures()) {
        let id = record["id"].as_str().unwrap();
        let path = tx_tests::record_path(cli, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, record.to_string()).unwrap();
    }
    world::world(&fixtures())
}

fn utc(cli: &Cli, args: &[&str]) -> Output {
    cli.run(args, &[("TZ", "UTC")], "")
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn help_lists_timeline() {
    let cli = Cli::with_plugins(&["timeline"]);
    let help = cli.ok(&["help"]);
    for verb in [
        "timeline",
        "_timeline-resident",
        "_timeline-attach",
        "_timeline-json",
    ] {
        assert!(lists_verb(&help, verb), "{verb}: {help}");
    }
}

#[test]
fn timeline_json_matches_mains_fixture() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    let world = seed(&cli);
    let now = world["now"].to_string();
    let out = stdout(&utc(
        &cli,
        &["_timeline-json", "--days", "1", "--now", &now],
    ));
    let ours: Value = serde_json::from_str(&out).unwrap();
    let main: Value = serde_json::from_str(&world::expected(&fixtures(), "timeline.json")).unwrap();
    assert_eq!(ours, main);
}

#[test]
fn timeline_snapshot_matches_mains_frame() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    let world = seed(&cli);
    let now = world["now"].to_string();
    let args = [
        "timeline",
        "--snapshot",
        "--days",
        "1",
        "--last",
        "4h",
        "--cols",
        "120",
        "--rows",
        "40",
        "--now",
        &now,
    ];
    let out = stdout(&utc(&cli, &args));
    let main = world::expected(&fixtures(), "snapshot-120x40-4h.txt");
    assert_eq!(out, format!("{main}\n"));
}

/// The group names of a snapshot, top to bottom.
fn group_headers(cli: &Cli, now: &str) -> Vec<String> {
    let args = ["timeline", "--snapshot", "--last", "4h", "--now", now];
    stdout(&utc(cli, &args))
        .lines()
        .filter_map(|line| line.split_once(" (")?.0.split_whitespace().nth(1))
        .map(str::to_owned)
        .filter(|name| ["ALPHA", "BETA", "TX-SYSTEM"].contains(&name.as_str()))
        .collect()
}

#[test]
fn groups_start_in_todays_order_until_one_is_moved() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    let now = seed(&cli)["now"].to_string();
    let data = cli.state().join("plugins/timeline");
    std::fs::create_dir_all(&data).unwrap();
    assert_eq!(group_headers(&cli, &now), ["BETA", "TX-SYSTEM", "ALPHA"]);

    std::fs::write(data.join("group-order.json"), r#"["alpha", "beta"]"#).unwrap();
    assert_eq!(group_headers(&cli, &now), ["ALPHA", "BETA", "TX-SYSTEM"]);

    std::fs::write(
        data.join("identity-default.json"),
        r#"{"order_of_groups": ["tx-system", "alpha", "beta"]}"#,
    )
    .unwrap();
    assert_eq!(group_headers(&cli, &now), ["TX-SYSTEM", "ALPHA", "BETA"]);
}

#[test]
fn a_disabled_engine_never_fails_the_view_and_health_reports_it() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    seed(&cli);
    // The lead's engine plugin is disabled: core cannot ask it for the conversation.
    cli.write_yaml("plugins:\n  engine-claude: { enabled: false }\n");
    let out = stdout(&utc(
        &cli,
        &["_timeline-json", "--days", "1", "--now", "1791720000"],
    ));
    let payload: Value = serde_json::from_str(&out).unwrap();
    let lead = payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|lane| lane["id"] == "lead")
        .expect("the lane survives without its transcript");
    assert_eq!(lead["state"], "working");
    let snapshot = utc(&cli, &["timeline", "--snapshot", "--now", "1791720000"]);
    stdout(&snapshot);
    let health = cli.run(&["timeline", "health"], &[], "");
    assert_eq!(health.status.code(), Some(1));
    let text = String::from_utf8_lossy(&health.stdout);
    let line = text
        .lines()
        .find(|line| line.starts_with("lead\t"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains("0/0 transcripts"), "{line}");
    assert!(
        line.contains("conversation: engine claude is not enabled"),
        "{line}"
    );
    assert!(
        text.lines()
            .any(|line| line.starts_with("worker\t") && line.ends_with("1/1 transcripts\tok")),
        "{text}"
    );
}

#[test]
fn usage_mistakes_exit_2() {
    let cli = Cli::with_plugins(&["timeline"]);
    for args in [
        &["timeline", "--last", "soon"][..],
        &["timeline", "--bogus"],
        &["timeline", "health", "x"],
        &["_timeline-json", "--snapshot"],
        &["_timeline-attach", "x"],
    ] {
        cli.fails(args, 2);
    }
}
