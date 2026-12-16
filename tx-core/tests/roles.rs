//! The core harness slice (`tx_core::roles`), which `tx update` publishes under `<data>/harness/`.

use tx_core::roles;

#[test]
fn the_core_ships_its_harness_slice() {
    let names: Vec<&str> = roles::SHIPPED.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        [
            "harness/roles/COMMON.md",
            "harness/skills/tx-agents/SKILL.md",
            "harness/skills/tx-agents/templates/SKILL.md",
            "harness/skills/tx-agents/templates/agent.md",
            "harness/skills/tx-agents/templates/mcp.json",
            "harness/skills/tx-sessions/SKILL.md",
        ]
    );
}

#[test]
fn every_file_of_tx_core_harness_is_shipped() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut expected = Vec::new();
    fn files(dir: &std::path::Path, root: &std::path::Path, prefix: &str, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, root, prefix, out);
            } else {
                let relative = path.strip_prefix(root).unwrap().to_string_lossy();
                out.push(format!("{prefix}/{relative}"));
            }
        }
    }
    let harness = manifest.join("harness");
    files(&harness, &harness, "harness", &mut expected);
    expected.sort();
    let mut shipped: Vec<String> = roles::SHIPPED
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();
    shipped.sort();
    assert_eq!(shipped, expected);
}
