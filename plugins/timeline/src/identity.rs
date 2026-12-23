//! Per-`focus_key` outline state: manual lane levels (`1` top, `2` nested, `3` deep), folded
//! sessions, per-group lane ordering, and the order of the groups.
//!
//! Stored under `$TX_DATA_DIR/plugins/timeline/identity-<key>.json` (alongside `group-order.json`)
//! so local and remote lanes behave identically with zero SSH writes and state survives restarts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::focus;

pub const MIN_LEVEL: u8 = 1;
pub const MAX_LEVEL: u8 = 3;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Per-`focus_key` persistent store of manual lane levels, folded sessions, per-group order and
/// group order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityStore {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub levels: BTreeMap<String, u8>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub collapsed: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub group_order: BTreeMap<String, Vec<String>>,
    /// The groups themselves, top to bottom; one missing here comes last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order_of_groups: Vec<String>,
}

pub fn store_path(data_dir: &Path, focus_key: Option<&str>) -> PathBuf {
    let channel = focus::normalize_key(focus_key).unwrap_or(focus::DEFAULT_KEY);
    data_dir.join(format!("identity-{channel}.json"))
}

impl IdentityStore {
    pub fn load(data_dir: &Path, focus_key: Option<&str>) -> Self {
        let path = store_path(data_dir, focus_key);
        fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path, focus_key: Option<&str>) -> io::Result<()> {
        let path = store_path(data_dir, focus_key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let temp_name = format!(
            ".{}.{}.{}.tmp",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("identity"),
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let temp_path = path.with_file_name(temp_name);
        fs::write(&temp_path, content)?;
        fs::rename(&temp_path, &path)?;
        Ok(())
    }

    pub fn level_of(&self, sid: &str) -> Option<u8> {
        self.levels
            .get(sid)
            .map(|level| (*level).clamp(MIN_LEVEL, MAX_LEVEL))
    }

    pub fn set_level(&mut self, sid: &str, level: u8) {
        self.levels
            .insert(sid.to_owned(), level.clamp(MIN_LEVEL, MAX_LEVEL));
    }

    pub fn is_collapsed(&self, sid: &str) -> bool {
        self.collapsed.contains(sid)
    }

    pub fn set_collapsed(&mut self, sid: &str, collapsed: bool) {
        if collapsed {
            self.collapsed.insert(sid.to_owned());
        } else {
            self.collapsed.remove(sid);
        }
    }

    pub fn group_order(&self, group: &str) -> Option<&[String]> {
        self.group_order.get(group).map(Vec::as_slice)
    }

    pub fn set_group_order(&mut self, group: &str, order: Vec<String>) {
        if order.is_empty() {
            self.group_order.remove(group);
        } else {
            self.group_order.insert(group.to_owned(), order);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_round_trips_per_focus_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut default_store = IdentityStore::default();
        default_store.set_level("sid-a", 1);
        default_store.set_level("sid-b", 3);
        default_store.set_collapsed("sid-a", true);
        default_store.set_group_order("tx-ide", vec!["sid-b".into(), "sid-a".into()]);
        default_store.order_of_groups = vec!["tx-ide".into(), "docs".into()];
        default_store.save(dir.path(), None).unwrap();

        let mut work_store = IdentityStore::default();
        work_store.set_level("sid-a", 2);
        work_store.save(dir.path(), Some("work")).unwrap();

        let loaded_default = IdentityStore::load(dir.path(), None);
        assert_eq!(loaded_default.level_of("sid-a"), Some(1));
        assert_eq!(loaded_default.level_of("sid-b"), Some(3));
        assert!(loaded_default.is_collapsed("sid-a"));
        assert_eq!(loaded_default.order_of_groups, ["tx-ide", "docs"]);
        assert_eq!(
            loaded_default.group_order("tx-ide"),
            Some(&["sid-b".to_owned(), "sid-a".to_owned()][..])
        );

        let loaded_work = IdentityStore::load(dir.path(), Some("work"));
        assert_eq!(loaded_work.level_of("sid-a"), Some(2));
        assert_eq!(loaded_work.level_of("sid-b"), None);
        assert!(!loaded_work.is_collapsed("sid-a"));
        assert!(loaded_work.order_of_groups.is_empty());
    }
}
