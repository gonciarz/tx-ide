//! Moves sessions to another group in their records, so everything that shows groups follows.
//!
//! The first tag names a session's group. An override, its own or inherited from the session that
//! spawned it, beats the tag: `ext.edit.group` everywhere, `ext.artifacts.group` (`tx group`) only
//! in the graph and the artifacts. Where one would still win, the session gets its own under the
//! same key, and no other: sessions that inherit from it would follow a new one.

use std::collections::HashSet;

use serde_json::{Value, json};
use tx_core::{Agent, AgentId, CoreError, TxCore};

use crate::model::{ARTIFACTS_OVERRIDE, EDIT_OVERRIDE, group_by_overrides, load_sessions};

/// The override keys, the stronger first. The timeline honours the first one only, the graph and
/// the artifacts both.
const OVERRIDES: [&str; 2] = [EDIT_OVERRIDE, ARTIFACTS_OVERRIDE];

/// The sessions to move, as the timeline asked for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Regroup {
    pub sids: Vec<String>,
    pub from: String,
    pub to: String,
    /// The move goes down the screen: into the top of `to`, else its bottom.
    pub down: bool,
}

/// Writes moves to the records, and remembers what a session's record can't say while it is in a
/// group: that it already had that group's tag before.
#[derive(Default)]
pub struct Mover {
    /// `(session, tag)`: tags to keep when the session leaves the group of that name.
    kept: HashSet<(String, String)>,
}

impl Mover {
    /// Writes the move to every record, or to none.
    pub fn write(&mut self, core: &TxCore, regroup: &Regroup) -> Result<(), String> {
        let changes = self.plan(core, regroup)?;
        save_all(core, &changes)?;
        for (before, _) in changes {
            let sid = before.id.to_string();
            self.kept.remove(&(sid.clone(), regroup.from.clone()));
            if before.tags.contains(&regroup.to) {
                self.kept.insert((sid, regroup.to.clone()));
            }
        }
        Ok(())
    }

    /// Each session's record before and after the move, unwritten.
    fn plan(&self, core: &TxCore, regroup: &Regroup) -> Result<Vec<(Agent, Agent)>, String> {
        let mut sessions = load_sessions(core).map_err(|error| error.to_string())?;
        let mut changes = Vec::new();
        for sid in &regroup.sids {
            let index = sessions
                .iter()
                .position(|session| session.id.as_str() == sid)
                .ok_or_else(|| format!("no session {sid}"))?;
            let before = sessions[index].clone();
            sessions[index].tags = self.retagged(&before, regroup);
            for (position, key) in OVERRIDES.iter().enumerate() {
                let by_id = sessions
                    .iter()
                    .map(|session| (session.id.as_str(), session))
                    .collect();
                let group = group_by_overrides(&sessions[index], &by_id, &OVERRIDES[..=position]);
                if group != regroup.to {
                    let ext = &mut sessions[index].ext;
                    set_group(ext.entry((*key).to_owned()).or_default(), &regroup.to);
                }
            }
            changes.push((before, sessions[index].clone()));
        }
        Ok(changes)
    }

    /// The new group's tag first, in place of the old one's; every other tag stays.
    fn retagged(&self, session: &Agent, regroup: &Regroup) -> Vec<String> {
        let kept = (session.id.to_string(), regroup.from.clone());
        let keeps_old = self.kept.contains(&kept);
        let others = session
            .tags
            .iter()
            .filter(|tag| **tag != regroup.to && (keeps_old || **tag != regroup.from));
        std::iter::once(&regroup.to)
            .chain(others)
            .cloned()
            .collect()
    }
}

/// Writes every record, or none: a failure restores the ones already written.
fn save_all(core: &TxCore, changes: &[(Agent, Agent)]) -> Result<(), String> {
    for (done, (before, after)) in changes.iter().enumerate() {
        if let Err(error) = save(core, before, after) {
            let mut report = format!("{}: {error}", before.name);
            for (before, _) in &changes[..=done] {
                if let Err(error) = restore(core, before) {
                    report += &format!("; {} not restored: {error}", before.name);
                }
            }
            return Err(report);
        }
    }
    Ok(())
}

fn set_group(ext: &mut Value, group: &str) {
    match ext.as_object_mut() {
        Some(object) => {
            object.insert("group".to_owned(), group.into());
        }
        None => *ext = json!({ "group": group }),
    }
}

/// Takes the record from `before` to `after`, writing only what differs.
fn save(core: &TxCore, before: &Agent, after: &Agent) -> Result<(), CoreError> {
    let id: &AgentId = &after.id;
    if after.tags != before.tags {
        core.set_agent_tags(id, after.tags.clone())?;
    }
    for key in OVERRIDES {
        let ext = after.ext.get(key);
        if ext != before.ext.get(key) {
            let ext = ext.cloned().unwrap_or_default();
            core.update_ext(id, key, |value| *value = ext)?;
        }
    }
    Ok(())
}

fn restore(core: &TxCore, before: &Agent) -> Result<(), CoreError> {
    save(core, &core.get_agent(&before.id)?, before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Builder, Transcripts, session_group};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use tx_core::{CoreConfig, Directories};

    struct World {
        directory: tempfile::TempDir,
        core: TxCore,
        mover: Mover,
    }

    impl World {
        fn new(records: &[(&str, &[&str], Option<&str>, Value)]) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let directories = Directories::under(directory.path());
            let world = Self {
                core: TxCore::open(CoreConfig::new(directories)).unwrap(),
                directory,
                mover: Mover::default(),
            };
            for (name, tags, parent, ext) in records {
                let folder = world.folder(name);
                fs::create_dir_all(&folder).unwrap();
                let record = json!({
                    "version": 2,
                    "id": id(name),
                    "name": name,
                    "engine": "claude",
                    "working_directory": "/tmp",
                    "roles": [],
                    "state": "ended",
                    "created_at": 1.0,
                    "last_modified_at": 1.0,
                    "tags": tags,
                    "parent_id": parent.map(id),
                    "ext": ext,
                });
                fs::write(folder.join("agent.json"), record.to_string()).unwrap();
            }
            world
        }

        fn folder(&self, name: &str) -> std::path::PathBuf {
            Directories::under(self.directory.path())
                .data
                .join("agents")
                .join(id(name))
        }

        fn record(&self, name: &str) -> Agent {
            let sessions = load_sessions(&self.core).unwrap();
            sessions
                .into_iter()
                .find(|session| session.name == name)
                .unwrap()
        }

        fn move_to(&mut self, names: &[&str], from: &str, to: &str) -> Result<(), String> {
            self.mover.write(
                &self.core,
                &Regroup {
                    sids: names.iter().map(|name| id(name)).collect(),
                    from: from.to_owned(),
                    to: to.to_owned(),
                    down: true,
                },
            )
        }

        /// The group the timeline shows, and the one the graph and the artifacts show.
        fn groups(&self, name: &str) -> (String, String) {
            let sessions = load_sessions(&self.core).unwrap();
            let by_id = sessions
                .iter()
                .map(|session| (session.id.as_str(), session))
                .collect();
            let session = sessions
                .iter()
                .find(|session| session.name == name)
                .unwrap();
            (
                session_group(session, &by_id),
                group_by_overrides(session, &by_id, &OVERRIDES),
            )
        }
    }

    /// A record id that is the same for the same name.
    fn id(name: &str) -> String {
        let number = name
            .bytes()
            .fold(7u64, |sum, byte| sum * 31 + u64::from(byte));
        format!("00000000-0000-4000-8000-{number:012x}")
    }

    fn both(group: &str) -> (String, String) {
        (group.to_owned(), group.to_owned())
    }

    #[test]
    fn the_group_tag_is_replaced_and_the_others_stay() {
        let mut world = World::new(&[("one", &["alpha", "urgent"], None, json!({}))]);
        world.move_to(&["one"], "alpha", "beta").unwrap();
        assert_eq!(world.record("one").tags, ["beta", "urgent"]);
        assert!(!world.record("one").ext.contains_key("edit"));
        assert_eq!(world.groups("one"), both("beta"));
    }

    #[test]
    fn a_tag_the_session_already_had_survives_the_group_of_that_name() {
        let mut world = World::new(&[("one", &["alpha", "gamma", "keep"], None, json!({}))]);
        world.move_to(&["one"], "alpha", "beta").unwrap();
        world.move_to(&["one"], "beta", "gamma").unwrap();
        assert_eq!(world.record("one").tags, ["gamma", "keep"]);
        world.move_to(&["one"], "gamma", "delta").unwrap();
        assert_eq!(world.record("one").tags, ["delta", "gamma", "keep"]);
        world.move_to(&["one"], "delta", "beta").unwrap();
        assert_eq!(world.record("one").tags, ["beta", "gamma", "keep"]);
    }

    #[test]
    fn a_session_moves_into_and_out_of_the_group_of_an_untagged_one() {
        let mut world = World::new(&[
            ("loner", &[], None, json!({})),
            ("one", &["alpha"], None, json!({})),
        ]);
        world.move_to(&["one"], "alpha", "loner").unwrap();
        assert_eq!(world.record("one").tags, ["loner"]);
        world.move_to(&["loner"], "loner", "alpha").unwrap();
        assert_eq!(world.record("loner").tags, ["alpha"]);
        assert_eq!(world.groups("loner"), both("alpha"));
    }

    #[test]
    fn an_override_that_would_keep_the_old_group_is_replaced() {
        for key in ["edit", "artifacts"] {
            let mut world = World::new(&[
                (
                    "own",
                    &["alpha"],
                    None,
                    json!({ key: {"group": "alpha", "kept": 1} }),
                ),
                ("child", &["other"], Some("own"), json!({})),
            ]);
            world.move_to(&["child"], "alpha", "beta").unwrap();
            assert_eq!(world.groups("child"), both("beta"), "inherited ext.{key}");
            assert_eq!(world.record("child").tags, ["beta", "other"]);

            world.move_to(&["own"], "alpha", "beta").unwrap();
            assert_eq!(world.groups("own"), both("beta"), "own ext.{key}");
            assert_eq!(world.record("own").ext[key]["kept"], 1);
        }
    }

    /// The timeline ignores `tx group`, so answering it with `ext.edit.group` would make every
    /// session that inherits from the moved one follow on screen.
    #[test]
    fn a_tx_group_override_does_not_drag_a_child_that_stays() {
        let mut world = World::new(&[
            (
                "boss",
                &["alpha"],
                None,
                json!({"artifacts": {"group": "alpha"}}),
            ),
            ("child", &["gamma"], Some("boss"), json!({})),
        ]);
        world.move_to(&["boss"], "alpha", "beta").unwrap();
        assert_eq!(world.groups("boss"), both("beta"));
        assert_eq!(world.groups("child").0, "gamma");
        assert!(!world.record("boss").ext.contains_key("edit"));
    }

    #[test]
    fn a_failed_write_restores_the_records_already_written() {
        let mut world = World::new(&[
            ("one", &["alpha"], None, json!({"edit": {"group": "alpha"}})),
            (
                "grouped",
                &["alpha"],
                None,
                json!({"artifacts": {"group": "alpha"}}),
            ),
            ("two", &["alpha"], Some("one"), json!({})),
        ]);
        let locked = world.folder("two");
        fs::set_permissions(&locked, Permissions::from_mode(0o555)).unwrap();
        let outcome = world.move_to(&["one", "grouped", "two"], "alpha", "beta");
        fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();

        let report = outcome.unwrap_err();
        assert!(report.starts_with("two: "), "{report}");
        assert!(!report.contains("not restored"), "{report}");
        for name in ["one", "grouped", "two"] {
            assert_eq!(world.record(name).tags, ["alpha"]);
            assert_eq!(world.groups(name), both("alpha"));
        }
        let alpha = json!({"group": "alpha"});
        assert_eq!(world.record("one").ext["edit"], alpha);
        assert_eq!(world.record("grouped").ext["artifacts"], alpha);
    }

    /// Two records of one name with no transcript share a lane, which shows the group of one.
    #[test]
    fn a_lane_of_several_records_moves_by_the_record_that_names_its_group() {
        let world = World::new(&[
            ("first", &["alpha"], None, json!({})),
            ("second", &["alpha"], None, json!({})),
        ]);
        for name in ["first", "second"] {
            let path = world.folder(name).join("agent.json");
            let record = fs::read_to_string(&path).unwrap();
            fs::write(&path, record.replace(&format!("\"{name}\""), "\"same\"")).unwrap();
        }
        let lanes = || {
            let sessions = load_sessions(&world.core).unwrap();
            Builder::new(world.directory.path().join("timeline"))
                .build(&sessions, &Transcripts::new(), 1.0, 100.0)
                .lanes
        };
        let before = lanes();
        assert_eq!(before.len(), 1);
        Mover::default()
            .write(
                &world.core,
                &Regroup {
                    sids: vec![before[0].sid.clone()],
                    from: "alpha".into(),
                    to: "beta".into(),
                    down: true,
                },
            )
            .unwrap();
        let after = lanes();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].sid, before[0].sid);
        assert_eq!(after[0].group, "beta");
    }

    #[test]
    fn a_missing_session_moves_nothing() {
        let mut world = World::new(&[("one", &["alpha"], None, json!({}))]);
        assert!(world.move_to(&["one", "gone"], "alpha", "beta").is_err());
        assert_eq!(world.record("one").tags, ["alpha"]);
    }
}
