//! Record persistence (`ArtifactStore`) and the content files beside it (`ArtifactContent`),
//! ported from main's `artifact_store.rs`.
//!
//! `<dir>/<id>.json` is written temp-file + fsync + rename and is authoritative: the service
//! writes it LAST. `<dir>/<id>/current<ext>` is the working copy (atomic, last write wins);
//! `<dir>/<id>/revs/<n><ext>` are immutable snapshots claimed by staging a temp file in `revs/`
//! and hard-linking it onto the slot, so `EEXIST` means the slot is taken and a crash can only
//! leave a stray `.tmp`.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

use crate::artifact::{Artifact, UnsupportedArtifactError, suffix};

#[derive(Debug, thiserror::Error)]
pub enum ArtifactStoreError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Unsupported(#[from] UnsupportedArtifactError),
}

/// A record `ArtifactStore::all` skipped; the caller prints `warning()` to stderr.
#[derive(Debug)]
pub struct Skipped {
    pub name: String,
    pub error: ArtifactStoreError,
}

impl Skipped {
    pub fn warning(&self) -> String {
        format!(
            "tx artifact: skipping unreadable artifact {}: {}",
            self.name, self.error
        )
    }
}

/// A tolerant store scan: the readable records (id order) and the skipped files.
#[derive(Debug, Default)]
pub struct Scan {
    pub artifacts: Vec<Artifact>,
    pub skipped: Vec<Skipped>,
}

/// An artifact id is a path fragment: `[A-Za-z0-9_-]+`. Anything else names no record.
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Clone, Debug)]
pub struct ArtifactStore {
    directory: PathBuf,
}

impl ArtifactStore {
    pub fn at(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn record_path(&self, artifact_id: &str) -> PathBuf {
        self.directory.join(format!("{artifact_id}.json"))
    }

    /// Persist the record atomically: `.<id>.*.tmp` in the store dir, fsync, rename.
    pub fn save(&self, artifact: &Artifact) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        let payload = serde_json::to_string_pretty(&artifact.to_value())?;
        atomic_write(
            &self.directory,
            &format!(".{}.", artifact.id),
            payload.as_bytes(),
            &self.record_path(&artifact.id),
        )
    }

    /// Remove a record file (`<id>.json`); a missing file is fine.
    pub fn remove_record(&self, artifact_id: &str) -> io::Result<()> {
        match fs::remove_file(self.record_path(artifact_id)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// One record by id; `Ok(None)` when there is no such file (or the id is not a valid one).
    /// A bad record is an error here: the caller named it.
    pub fn load(&self, artifact_id: &str) -> Result<Option<Artifact>, ArtifactStoreError> {
        if !is_valid_id(artifact_id) {
            return Ok(None);
        }
        let path = self.record_path(artifact_id);
        if !path.exists() {
            return Ok(None);
        }
        read_record(&path).map(Some)
    }

    /// Every `*.json` record (non-hidden, name order). Unreadable records are skipped, not fatal.
    pub fn all(&self) -> Scan {
        let mut scan = Scan::default();
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return scan;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name().is_some_and(|name| {
                    let name = name.as_bytes();
                    !name.starts_with(b".") && name.ends_with(b".json")
                })
            })
            .collect();
        paths.sort();
        for path in paths {
            match read_record(&path) {
                Ok(artifact) => scan.artifacts.push(artifact),
                Err(error) => scan.skipped.push(Skipped {
                    name: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    error,
                }),
            }
        }
        scan
    }
}

fn read_record(path: &Path) -> Result<Artifact, ArtifactStoreError> {
    let bytes = fs::read(path)?;
    let data: serde_json::Value = serde_json::from_slice(&bytes)?;
    Ok(Artifact::from_value(&data)?)
}

#[derive(Debug, thiserror::Error)]
pub enum ClaimRevError {
    /// The slot already exists: a crash orphan holds it.
    #[error("rev {0} is already claimed")]
    Taken(u64),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Working copy + revision file I/O under `<dir>/<id>/`; bytes-clean.
#[derive(Clone, Debug)]
pub struct ArtifactContent {
    directory: PathBuf,
}

impl ArtifactContent {
    pub fn at(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn content_dir(&self, artifact: &Artifact) -> PathBuf {
        self.directory.join(&artifact.id)
    }

    pub fn revs_dir(&self, artifact: &Artifact) -> PathBuf {
        self.content_dir(artifact).join("revs")
    }

    pub fn current_path(&self, artifact: &Artifact) -> PathBuf {
        self.content_dir(artifact)
            .join(format!("current{}", artifact.extension()))
    }

    pub fn rev_path(&self, artifact: &Artifact, rev: u64) -> PathBuf {
        self.revs_dir(artifact)
            .join(format!("{rev}{}", artifact.extension()))
    }

    /// Compressed historical snapshot path: `revs/<rev><ext>.gz`.
    pub fn compressed_rev_path(&self, artifact: &Artifact, rev: u64) -> PathBuf {
        self.revs_dir(artifact)
            .join(format!("{rev}{}.gz", artifact.extension()))
    }

    /// Whether a revision file exists on disk (either uncompressed or gzip-compressed).
    pub fn rev_exists(&self, artifact: &Artifact, rev: u64) -> bool {
        self.rev_path(artifact, rev).exists() || self.compressed_rev_path(artifact, rev).exists()
    }

    /// A file of the plugin's own beside the working copy (`.cleanup.json`).
    pub fn file_path(&self, artifact: &Artifact, name: &str) -> PathBuf {
        self.content_dir(artifact).join(name)
    }

    pub fn read_current(&self, artifact: &Artifact) -> io::Result<Vec<u8>> {
        fs::read(self.current_path(artifact))
    }

    /// Reads `revs/<rev><ext>` (uncompressed) or transparently decompresses `revs/<rev><ext>.gz`.
    pub fn read_rev(&self, artifact: &Artifact, rev: u64) -> io::Result<Vec<u8>> {
        match fs::read(self.rev_path(artifact, rev)) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let compressed = fs::read(self.compressed_rev_path(artifact, rev))?;
                let mut decoder = GzDecoder::new(compressed.as_slice());
                let mut decoded = Vec::new();
                decoder.read_to_end(&mut decoded)?;
                Ok(decoded)
            }
            Err(error) => Err(error),
        }
    }

    /// Refresh the working copy atomically (last write wins between writers).
    pub fn write_current(&self, artifact: &Artifact, content: &[u8]) -> io::Result<()> {
        let dir = self.content_dir(artifact);
        fs::create_dir_all(&dir)?;
        let path = self.current_path(artifact);
        let prefix = format!(".{}.", file_name(&path));
        atomic_write(&dir, &prefix, content, &path)
    }

    /// Refresh `current<ext>` by copy-on-write cloning `revs/<rev><ext>` (zero extra disk blocks
    /// on APFS, and on Linux on XFS with reflink, btrfs and bcachefs; fully independent if edited
    /// in place); falls back to [`Self::write_current`] when copy-on-write cloning is unsupported.
    pub fn clone_rev_to_current(
        &self,
        artifact: &Artifact,
        rev: u64,
        content: &[u8],
    ) -> io::Result<()> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let source = self.rev_path(artifact, rev);
            let dir = self.content_dir(artifact);
            fs::create_dir_all(&dir)?;
            let target = self.current_path(artifact);
            let staging = dir.join(format!(
                ".{}.{}.tmp",
                file_name(&target),
                uuid::Uuid::new_v4()
            ));
            if clone_cow(&source, &staging) {
                match fs::rename(&staging, &target) {
                    Ok(()) => return sync_dir(&dir),
                    Err(error) => {
                        let _ = fs::remove_file(&staging);
                        return Err(error);
                    }
                }
            }
            let _ = fs::remove_file(&staging);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = rev;
        self.write_current(artifact, content)
    }

    /// Gzip-compress an uncompressed revision `revs/<rev><ext>` into `revs/<rev><ext>.gz` and
    /// unlink the uncompressed copy. Returns `true` if a revision was compressed.
    pub fn compress_rev(&self, artifact: &Artifact, rev: u64) -> io::Result<bool> {
        let uncompressed = self.rev_path(artifact, rev);
        let raw = match fs::read(&uncompressed) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&raw)?;
        let compressed = encoder.finish()?;
        let revs = self.revs_dir(artifact);
        let target = self.compressed_rev_path(artifact, rev);
        let prefix = format!(".{rev}.gz.");
        atomic_write(&revs, &prefix, &compressed, &target)?;
        match fs::remove_file(&uncompressed) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        sync_dir(&revs)?;
        Ok(true)
    }

    /// Exclusively claim `revs/<rev><ext>`: stage the full content in `revs/.<rev>.*.tmp`, fsync,
    /// then hard-link it onto the slot. An existing slot (uncompressed or compressed) is never
    /// overwritten (`Taken`); the staging file is always removed.
    pub fn claim_rev(
        &self,
        artifact: &Artifact,
        rev: u64,
        content: &[u8],
    ) -> Result<(), ClaimRevError> {
        let revs = self.revs_dir(artifact);
        fs::create_dir_all(&revs)?;
        if self.compressed_rev_path(artifact, rev).exists() {
            return Err(ClaimRevError::Taken(rev));
        }
        let target = self.rev_path(artifact, rev);
        let mut staged = tempfile::Builder::new()
            .prefix(&format!(".{rev}."))
            .suffix(".tmp")
            .tempfile_in(&revs)?;
        staged.write_all(content)?;
        staged.as_file().sync_all()?;
        match fs::hard_link(staged.path(), &target) {
            Ok(()) => {
                sync_dir(&revs)?;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(ClaimRevError::Taken(rev))
            }
            Err(error) => Err(error.into()),
        }
        // `staged` drops here, unlinking the staging file.
    }

    /// Unlink a rev file (uncompressed and/or compressed; orphan repair only); missing is fine.
    pub fn remove_rev(&self, artifact: &Artifact, rev: u64) -> io::Result<()> {
        for path in [
            self.rev_path(artifact, rev),
            self.compressed_rev_path(artifact, rev),
        ] {
            match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    /// Permanently delete an artifact's content directory (`<dir>/<id>`); missing is fine.
    pub fn remove_content(&self, artifact: &Artifact) -> io::Result<()> {
        match fs::remove_dir_all(self.content_dir(artifact)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Rev files on disk the history does not reference (crash orphans), ascending.
    pub fn orphan_revs(&self, artifact: &Artifact) -> io::Result<Vec<u64>> {
        let revs = self.revs_dir(artifact);
        if !revs.exists() {
            return Ok(Vec::new());
        }
        let recorded: Vec<u64> = artifact.history().iter().map(|touch| touch.rev).collect();
        let mut found = Vec::new();
        for entry in fs::read_dir(&revs)? {
            let name = entry?.file_name();
            if let Some(rev) = rev_number(&name.to_string_lossy())
                && !recorded.contains(&rev)
            {
                found.push(rev);
            }
        }
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// History revs with no file on disk, in history order.
    pub fn missing_revs(&self, artifact: &Artifact) -> Vec<u64> {
        artifact
            .history()
            .iter()
            .map(|touch| touch.rev)
            .filter(|&rev| !self.rev_exists(artifact, rev))
            .collect()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Write `content` to a `<prefix>*.tmp` file in `dir` (mode 0600), fsync it, rename it onto
/// `target`, fsync the directory. The temp file is removed on any failure.
pub(crate) fn atomic_write(
    dir: &Path,
    prefix: &str,
    content: &[u8],
    target: &Path,
) -> io::Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temp.write_all(content)?;
    temp.as_file().sync_all()?;
    temp.persist(target).map_err(|error| error.error)?;
    sync_dir(dir)
}

#[cfg(target_os = "macos")]
fn clone_cow(source: &Path, destination: &Path) -> bool {
    use std::ffi::CString;

    unsafe extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
        -> libc::c_int;
    }

    let Ok(source_cstr) = CString::new(source.as_os_str().as_bytes()) else {
        return false;
    };
    let Ok(destination_cstr) = CString::new(destination.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: both pointers are valid NUL-terminated C strings; flags=0 requests a standard
    // copy-on-write clone on APFS (returning non-zero with ENOTSUP/EXDEV on unsupported FS).
    unsafe { clonefile(source_cstr.as_ptr(), destination_cstr.as_ptr(), 0) == 0 }
}

/// `destination`, a new file, shares `source`'s blocks (`FICLONE`): XFS with reflink, btrfs,
/// bcachefs and OpenZFS with block cloning can; ext4 and tmpfs cannot, and say so (`EOPNOTSUPP`,
/// `EXDEV` across filesystems), which leaves a staging file the caller removes. Synced like
/// [`atomic_write`]'s file, so the rename publishes a durable copy.
#[cfg(target_os = "linux")]
fn clone_cow(source: &Path, destination: &Path) -> bool {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let Ok(source) = fs::File::open(source) else {
        return false;
    };
    // Private like the file `atomic_write` would have made.
    let Ok(destination) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)
    else {
        return false;
    };
    // SAFETY: both descriptors stay open for the call; FICLONE takes the source descriptor as
    // its argument and only reads it.
    let cloned = unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
    cloned == 0 && destination.sync_all().is_ok()
}

/// The rev a `revs/<n><ext>` or `revs/<n><ext>.gz` file name encodes: `None` for a staging temp
/// (leading dot) or a name whose stem is not all ASCII digits.
fn rev_number(name: &str) -> Option<u64> {
    if name.starts_with('.') {
        return None;
    }
    let base = name.strip_suffix(".gz").unwrap_or(name);
    let stem = &base[..base.len() - suffix(base).len()];
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{Kind, USER_ACTOR};
    use serde_json::Number;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        _root: tempfile::TempDir,
        store: ArtifactStore,
        content: ArtifactContent,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("plugins/artifacts");
        Fixture {
            store: ArtifactStore::at(&dir),
            content: ArtifactContent::at(&dir),
            _root: root,
        }
    }

    fn artifact(id: &str, filename: &str) -> Artifact {
        Artifact::new(
            id.into(),
            Kind::Document {
                file: filename.into(),
            },
            None,
            filename.into(),
            Number::from_f64(1.5).unwrap(),
            None,
            "s1".into(),
        )
    }

    fn tmp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    fn write(path: PathBuf, content: &str) {
        fs::write(path, content).unwrap();
    }

    #[test]
    fn save_is_atomic_pretty_and_0600() {
        let f = fixture();
        let a = artifact("a", "plan.md");
        f.store.save(&a).unwrap();
        let path = f.store.record_path("a");
        let bytes = fs::read_to_string(&path).unwrap();
        assert!(bytes.starts_with("{\n  \"artifact_schema_version\": 2,\n  \"id\": \"a\","));
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(tmp_files(f.store.directory()).is_empty());
        assert_eq!(f.store.load("a").unwrap(), Some(a));
        assert!(f.store.load("missing").unwrap().is_none());
    }

    #[test]
    fn load_refuses_ids_that_are_not_path_fragments() {
        let f = fixture();
        f.store.save(&artifact("a", "plan.md")).unwrap();
        for token in ["", "../a", "a/../a", ".a", "a b"] {
            assert!(f.store.load(token).unwrap().is_none(), "{token:?}");
        }
    }

    #[test]
    fn load_propagates_unsupported() {
        let f = fixture();
        fs::create_dir_all(f.store.directory()).unwrap();
        write(
            f.store.record_path("old"),
            r#"{"artifact_schema_version": 1, "id": "old", "foo": 1}"#,
        );
        let error = f.store.load("old").unwrap_err();
        assert!(matches!(error, ArtifactStoreError::Unsupported(_)));
    }

    #[test]
    fn scan_is_tolerant_and_sorted() {
        let f = fixture();
        let dir = f.store.directory().to_path_buf();
        f.store.save(&artifact("good", "plan.md")).unwrap();
        f.store.save(&artifact("b-good", "plan.md")).unwrap();
        write(dir.join("bad.json"), "{");
        write(
            dir.join("old.json"),
            r#"{"artifact_schema_version": 1, "id": "old"}"#,
        );
        fs::create_dir(dir.join("x")).unwrap();
        write(dir.join(".good.abc.tmp"), "{}");
        write(dir.join(".hidden.json"), "{");

        let scan = f.store.all();
        let ids: Vec<&str> = scan.artifacts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["b-good", "good"]);
        let warnings: Vec<String> = scan.skipped.iter().map(Skipped::warning).collect();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].starts_with("tx artifact: skipping unreadable artifact bad.json: "));
        assert!(warnings[1].contains("old.json: record artifact_schema_version=1"));
    }

    #[test]
    fn scan_of_missing_directory_is_empty() {
        let f = fixture();
        let scan = f.store.all();
        assert!(scan.artifacts.is_empty() && scan.skipped.is_empty());
    }

    #[test]
    fn content_layout() {
        let f = fixture();
        let a = artifact("id", "plan.md");
        let dir = f.store.directory().join("id");
        assert_eq!(f.content.current_path(&a), dir.join("current.md"));
        assert_eq!(f.content.rev_path(&a, 3), dir.join("revs/3.md"));
        let bare = artifact("bare", "artifact");
        f.content.claim_rev(&bare, 0, b"b").unwrap();
        f.content.write_current(&bare, b"b").unwrap();
        let bare_dir = f.store.directory().join("bare");
        let mut names: Vec<String> = fs::read_dir(&bare_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["current", "revs"]);
        assert!(bare_dir.join("revs/0").is_file());
    }

    #[test]
    fn claim_rev_is_exclusive() {
        let f = fixture();
        let a = artifact("id", "v0.md");
        f.content.claim_rev(&a, 0, b"v0").unwrap();
        f.content.write_current(&a, b"v0").unwrap();
        write(f.content.rev_path(&a, 1), "other");
        let error = f.content.claim_rev(&a, 1, b"new").unwrap_err();
        assert!(matches!(error, ClaimRevError::Taken(1)));
        assert_eq!(fs::read(f.content.rev_path(&a, 1)).unwrap(), b"other");
        assert_eq!(f.content.read_rev(&a, 0).unwrap(), b"v0");
        assert!(tmp_files(&f.content.revs_dir(&a)).is_empty());
        assert!(tmp_files(&f.content.content_dir(&a)).is_empty());
    }

    #[test]
    fn orphan_and_missing_detection() {
        let f = fixture();
        let mut a = artifact("id", "p.md");
        assert_eq!(f.content.orphan_revs(&a).unwrap(), Vec::<u64>::new());
        f.content.claim_rev(&a, 0, b"p0").unwrap();
        let rev = a.record_touch(USER_ACTOR.into(), Number::from(2), None);
        f.content.claim_rev(&a, rev, b"p1").unwrap();
        let revs = f.content.revs_dir(&a);
        for (name, body) in [
            (".1.xyz.tmp", "stage"),
            ("7.md", "orphan"),
            ("notes.txt", "foreign"),
            ("12.txt", "other ext"),
            ("1.5.md", "not a rev"),
        ] {
            write(revs.join(name), body);
        }
        assert_eq!(f.content.orphan_revs(&a).unwrap(), [7, 12]);
        assert!(f.content.missing_revs(&a).is_empty());
        fs::remove_file(f.content.rev_path(&a, 1)).unwrap();
        assert_eq!(f.content.missing_revs(&a), [1]);
        f.content.remove_rev(&a, 7).unwrap();
        f.content.remove_rev(&a, 7).unwrap();
        assert_eq!(f.content.orphan_revs(&a).unwrap(), [12]);
    }

    #[test]
    fn rev_number_parses_digit_stems_only() {
        let cases = [
            ("7.md", Some(7)),
            ("7.md.gz", Some(7)),
            ("3.gz", Some(3)),
            (".1.x.tmp", None),
            (".gz", None),
            ("notes.txt", None),
            ("notes.txt.gz", None),
            ("007.md", Some(7)),
            ("3", Some(3)),
            ("1.5.md", None),
            ("x.7", None),
        ];
        for (name, rev) in cases {
            assert_eq!(rev_number(name), rev, "{name}");
        }
    }

    #[test]
    fn clone_rev_to_current_keeps_rev_independent_when_current_edited_in_place() {
        let f = fixture();
        let a = artifact("cow", "plan.md");
        let original = b"original revision 0 content\n";
        f.content.claim_rev(&a, 0, original).unwrap();
        f.content.clone_rev_to_current(&a, 0, original).unwrap();
        assert_eq!(f.content.read_current(&a).unwrap(), original);
        assert_eq!(f.content.read_rev(&a, 0).unwrap(), original);

        // Edit `current.md` strictly in-place (without unlinking), simulating an editor that
        // opens O_WRONLY|O_TRUNC directly on the path.
        let mut current = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(f.content.current_path(&a))
            .unwrap();
        current.write_all(b"mutated in place\n").unwrap();
        current.sync_all().unwrap();
        drop(current);

        assert_eq!(f.content.read_current(&a).unwrap(), b"mutated in place\n");
        assert_eq!(
            f.content.read_rev(&a, 0).unwrap(),
            original,
            "in-place edit of current.md must never mutate revs/0.md"
        );
    }

    #[test]
    fn a_cloned_current_is_as_private_as_a_written_one() {
        let f = fixture();
        let a = artifact("mode", "plan.md");
        f.content.claim_rev(&a, 0, b"revision 0\n").unwrap();
        f.content
            .clone_rev_to_current(&a, 0, b"revision 0\n")
            .unwrap();
        let path = f.content.current_path(&a);
        assert_eq!(fs::read(&path).unwrap(), b"revision 0\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let staging: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(staging.is_empty(), "{staging:?}");
    }

    #[test]
    fn compress_rev_reads_transparently_and_blocks_reclaim() {
        let f = fixture();
        let a = artifact("cmp", "notes.md");
        let body = "repeated markdown prose for compression test\n".repeat(200);
        f.content.claim_rev(&a, 0, body.as_bytes()).unwrap();
        assert!(f.content.compress_rev(&a, 0).unwrap());
        assert!(!f.content.rev_path(&a, 0).exists());
        assert!(f.content.compressed_rev_path(&a, 0).is_file());
        assert!(
            fs::metadata(f.content.compressed_rev_path(&a, 0))
                .unwrap()
                .len()
                < body.len() as u64 / 4
        );
        assert_eq!(f.content.read_rev(&a, 0).unwrap(), body.as_bytes());
        assert!(f.content.missing_revs(&a).is_empty());
        assert!(matches!(
            f.content.claim_rev(&a, 0, b"clash").unwrap_err(),
            ClaimRevError::Taken(0)
        ));
        // Second call when already compressed is a no-op.
        assert!(!f.content.compress_rev(&a, 0).unwrap());
        // Orphan compressed rev is detected and removed cleanly.
        write(f.content.compressed_rev_path(&a, 9), "orphan-gz");
        assert_eq!(f.content.orphan_revs(&a).unwrap(), [9]);
        f.content.remove_rev(&a, 9).unwrap();
        assert!(f.content.orphan_revs(&a).unwrap().is_empty());
    }
}
