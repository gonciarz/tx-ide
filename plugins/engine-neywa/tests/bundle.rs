//! The bundle says what the code does: `plugin.yaml` against what `NeywaPlugin` registers and
//! what `NeywaAdapter` answers.

use std::path::Path;

use tx_core::plugin::EngineMethod;
use tx_core::{Agent, Input, LlmEngine};
use tx_engine_claude::ClaudeAdapter;
use tx_engine_neywa::{NeywaAdapter, NeywaPlugin, Settings};

#[test]
fn the_manifest_matches_the_plugin() {
    tx_core::testing::check_bundle(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        vec![Box::new(NeywaPlugin)],
    );
}

/// Core stores the engine's data under the manifest's `ext_key` and answers `interrupt` from
/// the manifest, without starting the program: both must be what the adapter says. The
/// manifest's settings are the ones the code falls back to.
#[test]
fn the_manifest_says_what_the_adapter_answers() {
    let manifest = tx_core::testing::check_manifest(Path::new(env!("CARGO_MANIFEST_DIR")));
    // The key table is the IDE's to read; the rest are the adapter's settings.
    let mut given = manifest.settings.clone();
    given.as_object_mut().unwrap().remove("keys");
    let settings: Settings = serde_json::from_value(given).unwrap();
    assert_eq!(settings, Settings::default());
    let engine = manifest.engine.unwrap();
    let adapter = NeywaAdapter::new(ClaudeAdapter::new("/nowhere"), settings);
    assert_eq!(engine.ext_key, adapter.ext_key());
    let session = Agent::from_json(
        r#"{"version":2,"id":"a1","name":"worker","engine":"neywa","working_directory":"/w","roles":[],"state":"working","created_at":1.0,"last_modified_at":1.0,"tags":[]}"#,
    )
    .unwrap();
    assert_eq!(engine.notes, adapter.notes());
    // Models are queried dynamically from the server via `EngineMethod::Models`; the manifest
    // leaves static `models` empty and sets efforts from Claude.
    assert!(engine.models.is_empty());
    assert_eq!(engine.efforts, adapter.efforts());
    assert_eq!(
        engine.methods,
        [
            EngineMethod::Prepare,
            EngineMethod::Archive,
            EngineMethod::Restore,
            EngineMethod::Tools,
            EngineMethod::Check,
            EngineMethod::Models,
        ]
    );
    let fixed = engine.interrupt.unwrap();
    assert_eq!(
        adapter.interrupt(&session),
        Some((Input::Key(fixed.key), fixed.state))
    );
}
