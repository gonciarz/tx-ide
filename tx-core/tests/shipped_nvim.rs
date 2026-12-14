//! Every Lua file a shipped plugin keeps under `nvim/` reaches nvim: `tx update` publishes it
//! because the manifest lists it under `resources:`, or the plugin's program embeds it with
//! `include_bytes!`. A file that does neither is never there at run time (#219).

use std::path::{Path, PathBuf};

use tx_core::plugin::Manifest;

fn files_under(directory: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn every_nvim_file_of_a_shipped_plugin_is_a_resource_or_embedded() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut checked = 0;
    for entry in std::fs::read_dir(workspace.join("plugins")).unwrap() {
        let plugin = entry.unwrap().path();
        let nvim = plugin.join("nvim");
        if !nvim.is_dir() {
            continue;
        }
        let manifest = Manifest::read(&plugin.join("plugin.yaml")).unwrap();
        let sources: String = if plugin.join("src").is_dir() {
            files_under(&plugin.join("src"))
                .iter()
                .map(|file| std::fs::read_to_string(file).unwrap())
                .collect()
        } else {
            String::new()
        };
        for file in files_under(&nvim) {
            let name = file
                .strip_prefix(&plugin)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let embedded = sources.contains(&format!("include_bytes!(\"../{name}\")"));
            assert!(
                manifest.resources.contains(&name) || embedded,
                "{}: {name} is neither under resources: nor embedded with include_bytes!",
                plugin.join("plugin.yaml").display()
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "no plugin has an nvim/ directory");
}
