//! Regular snapshots of the datastore, and the way back to them.

use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;

use super::keyring::Keyring;
use super::snapshot::{
    create, is_lost, keys_of, remove_database, remove_if_exists, replace, verify_file,
};
use super::store::lock;
use super::{Revision, Store, StoreError};

/// Sorts by time as text, and has no characters that need quotes in a shell.
const TIME: &[BorrowedFormatItem<'_>] =
    format_description!("[year][month][day]T[hour][minute][second]Z");

/// The directory with the snapshots that kubelik makes on its own.
#[derive(Debug, Clone)]
pub(crate) struct Snapshots {
    directory: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) path: PathBuf,
    pub(crate) revision: Revision,
    pub(crate) time: OffsetDateTime,
}

/// What happened when a damaged datastore was replaced.
#[derive(Debug)]
pub(crate) struct Recovery {
    /// What was wrong.
    pub(crate) damage: String,
    pub(crate) snapshot: Snapshot,
    /// Where the damaged files are now.
    pub(crate) previous: Option<PathBuf>,
    /// Snapshots that could not be used.
    pub(crate) unusable: Vec<(PathBuf, String)>,
}

/// A time for the name of a file.
pub(crate) fn file_time(time: OffsetDateTime) -> String {
    let time = time.to_offset(time::UtcOffset::UTC);
    time.format(TIME).unwrap_or_default()
}

impl Snapshots {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// The snapshots, starting with the latest one. Revisions decide, because they continue even
    /// if the clock of the machine was wrong.
    pub(crate) fn list(&self) -> Result<Vec<Snapshot>, StoreError> {
        let entries = match fs::read_dir(&self.directory) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            result => result.map_err(StoreError::io(&self.directory))?,
        };
        let entries = entries.collect::<io::Result<Vec<_>>>();
        let entries = entries.map_err(StoreError::io(&self.directory))?;
        let mut snapshots: Vec<_> = entries
            .iter()
            .filter_map(|entry| parse(&entry.path()))
            .collect();
        snapshots.sort_by_key(|snapshot| std::cmp::Reverse((snapshot.revision, snapshot.time)));
        Ok(snapshots)
    }

    /// Write a snapshot, and then delete old ones so that `keep` remain. Does nothing if there is
    /// one of the same state.
    pub(crate) fn create(
        &self,
        store: &Store,
        now: OffsetDateTime,
        keep: usize,
    ) -> Result<(), StoreError> {
        let latest = self.list()?.first().map(|snapshot| snapshot.revision);
        if latest != Some(store.revision()) {
            self.add(now, |path| store.snapshot(path))?;
        }
        for old in self.list()?.iter().skip(keep.max(1)) {
            remove_if_exists(&old.path)?;
        }
        Ok(())
    }

    /// Write a snapshot of a datastore that is not open, so that it becomes the latest one.
    pub(crate) fn save(&self, database: &Path, now: OffsetDateTime) -> Result<(), StoreError> {
        self.add(now, |path| create(database, path))
    }

    fn add(
        &self,
        now: OffsetDateTime,
        write: impl FnOnce(&Path) -> Result<Revision, StoreError>,
    ) -> Result<(), StoreError> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)
            .map_err(StoreError::io(&self.directory))?;
        // The name contains the revision, which is only known afterwards.
        let unnamed = self.directory.join("new");
        remove_if_exists(&unnamed)?;
        remove_database(&self.directory.join("new.partial"))?;
        let revision = write(&unnamed)?;
        let name = format!("{}-{revision}.db", file_time(now));
        let path = self.directory.join(name);
        crate::files::rename(&unnamed, &path).map_err(StoreError::io(&path))
    }

    /// The highest revision of all snapshots, or zero.
    pub(crate) fn highest(&self) -> Result<Revision, StoreError> {
        Ok(self.list()?.first().map_or(0, |latest| latest.revision))
    }
}

fn parse(path: &Path) -> Option<Snapshot> {
    let name = path.file_name()?.to_str()?.strip_suffix(".db")?;
    let (time, revision) = name.split_once('-')?;
    let time = time::PrimitiveDateTime::parse(time, TIME).ok()?;
    Some(Snapshot {
        path: path.to_path_buf(),
        revision: revision.parse().ok()?,
        time: time.assume_utc(),
    })
}

/// Open the datastore. If it is damaged or gone, first replace it with the latest snapshot that
/// works.
pub(crate) fn open(
    path: &Path,
    snapshots: &Snapshots,
) -> Result<(Store, Option<Recovery>), StoreError> {
    let result = if is_lost(path)? && !snapshots.list()?.is_empty() {
        Err(StoreError::Corrupt {
            path: path.to_path_buf(),
            detail: "it is empty or missing, but has snapshots".to_owned(),
        })
    } else {
        Store::open(path)
    };
    let error = match result {
        Err(error @ (StoreError::Corrupt { .. } | StoreError::NotADatastore(_))) => error,
        result => return Ok((result?, None)),
    };
    let highest = snapshots.highest()?;
    let keys = Keyring::load(&keys_of(path).0)?.unwrap_or_default();
    let mut unusable = Vec::new();
    for snapshot in snapshots.list()? {
        if let Err(error) = verify_file(&snapshot.path, Some(&keys)) {
            unusable.push((snapshot.path, error.to_string()));
            continue;
        }
        // Problems from here on, such as a full disk, are not the fault of the snapshot.
        let lock = lock(path)?;
        let previous = replace(&snapshot.path, path, None, highest)?.pop();
        drop(lock);
        let recovery = Recovery {
            damage: error.to_string(),
            snapshot,
            previous,
            unusable,
        };
        return Ok((Store::open(path)?, Some(recovery)));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::Duration;

    use super::super::ResourceKey;
    use super::super::snapshot::rotate_keys;
    use super::super::store::with_suffix;
    use super::*;

    struct Fixture {
        directory: tempfile::TempDir,
        snapshots: Snapshots,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("create temp directory");
            let snapshots = Snapshots::new(directory.path().join("snapshots"));
            Self {
                directory,
                snapshots,
            }
        }

        fn path(&self) -> PathBuf {
            self.directory.path().join("kubelik.db")
        }

        fn open(&self) -> (Store, Option<Recovery>) {
            open(&self.path(), &self.snapshots).expect("open")
        }

        /// Store an object, and make a snapshot.
        fn step(&self, store: &Store, minute: i64) {
            let key = key(&format!("o{minute}"));
            store.create(&key, json!({})).expect("create");
            let now = OffsetDateTime::UNIX_EPOCH + Duration::minutes(minute);
            self.snapshots.create(store, now, 3).expect("snapshot");
        }

        fn names(&self) -> Vec<String> {
            let list = self.snapshots.list().expect("list");
            let names = list.iter().map(|snapshot| snapshot.path.file_name());
            names
                .map(|name| name.expect("name").to_string_lossy().into_owned())
                .collect()
        }
    }

    fn key(name: &str) -> ResourceKey {
        ResourceKey::new("", "pods", "a", name)
    }

    fn damage(path: &Path) {
        fs::write(path, "damaged".repeat(2000)).expect("damage");
    }

    #[test]
    fn only_the_latest_snapshots_stay() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        // The clock goes back once.
        for minute in [1, 9, 2, 3] {
            fixture.step(&store, minute);
        }
        let expected = [
            "19700101T000300Z-4.db",
            "19700101T000200Z-3.db",
            "19700101T000900Z-2.db",
        ];
        assert_eq!(fixture.names(), expected);
        let now = OffsetDateTime::UNIX_EPOCH;
        let result = fixture.snapshots.create(&store, now, 3);
        result.expect("repeat without changes");
        assert_eq!(fixture.names(), expected);
    }

    #[test]
    fn a_damaged_datastore_returns_to_a_snapshot_that_works() {
        let fixture = Fixture::new();
        let (store, recovery) = fixture.open();
        assert!(recovery.is_none());
        fixture.step(&store, 1);
        fixture.step(&store, 2);
        store.create(&key("late"), json!({})).expect("create");
        drop(store);
        damage(&fixture.path());
        damage(&fixture.snapshots.list().expect("list")[0].path);

        let (store, recovery) = fixture.open();
        let recovery = recovery.expect("recovery");
        assert!(recovery.damage.contains("corrupt"), "{}", recovery.damage);
        assert_eq!(recovery.snapshot.revision, 1);
        assert_eq!(recovery.unusable.len(), 1);
        assert!(recovery.previous.expect("previous files").exists());
        assert!(store.get(&key("o1")).expect("get").is_some());
        assert!(store.get(&key("o2")).expect("get").is_none());
        drop(store);
        assert!(fixture.open().1.is_none(), "it works again");
    }

    #[test]
    fn revisions_never_go_back() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        fixture.step(&store, 1);
        let first = fixture.snapshots.list().expect("list").remove(0).path;
        drop(store);
        let mut last = 0;
        for minute in 2..5 {
            let lock = lock(&fixture.path()).expect("lock");
            let highest = fixture.snapshots.highest().expect("highest");
            replace(&first, &fixture.path(), None, highest).expect("restore");
            drop(lock);
            let (store, _) = fixture.open();
            assert!(store.revision() > last, "{} > {last}", store.revision());
            fixture.step(&store, minute);
            last = store.revision();
            assert_eq!(fixture.snapshots.highest().expect("highest"), last);
            // Even if the datastore is gone, its snapshots show how far it was.
            if minute == 3 {
                drop(store);
                fs::remove_file(fixture.path()).expect("remove");
            }
        }
    }

    #[test]
    fn a_restore_includes_changes_in_the_log_and_new_keys() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        store.create(&key("late"), json!({})).expect("create");
        // As after the end of a process: the change is only in the log.
        let directory = tempfile::tempdir().expect("create temp directory");
        let source = directory.path().join("old.db");
        for suffix in ["", "-wal"] {
            let from = with_suffix(&fixture.path(), suffix);
            fs::copy(from, with_suffix(&source, suffix)).expect("copy");
        }
        drop(store);
        let target = directory.path().join("data").join("kubelik.db");
        let keys = |name: &str| target.with_file_name(name).join("ca.crt");
        for (name, content) in [("pki", "old"), ("new", "new")] {
            fs::create_dir_all(target.with_file_name(name)).expect("create");
            fs::write(keys(name), content).expect("write");
        }
        // SQLite would add this to the next file with the same name.
        fs::write(with_suffix(&target, ".partial-journal"), "left").expect("write");

        let new_keys = target.with_file_name("new");
        let previous = replace(&source, &target, Some(&new_keys), 0).expect("restore");
        assert_eq!(previous, [target.with_file_name("pki.replaced-1")]);
        assert_eq!(fs::read_to_string(keys("pki")).expect("read"), "new");
        let store = Store::open(&target).expect("open");
        assert!(store.get(&key("late")).expect("get").is_some());
    }

    #[test]
    fn an_interrupted_restore_changes_the_keys_as_well() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        fixture.step(&store, 1);
        drop(store);
        let keys = |name: &str| fixture.path().with_file_name(name);
        for name in ["pki", "pki.restore"] {
            fs::create_dir_all(keys(name)).expect("create");
            fs::write(keys(name).join("name"), name).expect("write");
        }
        // Without a new datastore, the restore has not begun.
        drop(fixture.open());
        let current = || fs::read_to_string(keys("pki").join("name")).expect("read");
        assert_eq!(current(), "pki");
        let snapshot = &fixture.snapshots.list().expect("list")[0].path;
        fs::copy(snapshot, with_suffix(&fixture.path(), ".restore")).expect("copy");
        drop(fixture.open());
        assert_eq!(current(), "pki.restore");
        assert!(keys("pki.replaced-1").exists());
    }

    #[test]
    fn damage_inside_of_a_document_is_found() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        fixture.step(&store, 1);
        store
            .create(&key("late"), json!({"field": "valuable"}))
            .expect("create");
        drop(store);
        let connection = rusqlite::Connection::open(fixture.path()).expect("open");
        connection
            .execute(
                "UPDATE objects SET value = replace(value, '\":', '\"=')",
                [],
            )
            .expect("damage");
        drop(connection);
        let (store, recovery) = fixture.open();
        assert!(recovery.is_some());
        assert!(store.get(&key("o1")).expect("get").is_some());
    }

    #[test]
    fn snapshots_work_after_the_keys_change() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        let secret = ResourceKey::new("", "secrets", "a", "s");
        store.create(&secret, json!({"a": 1})).expect("create");
        fixture.step(&store, 1);
        drop(store);
        let directory = fixture.path().with_file_name("pki");
        let ring = || fs::read_to_string(directory.join("secrets.key")).expect("read");
        let before = ring();
        let previous = rotate_keys(&fixture.path()).expect("rotate");
        assert_eq!(previous, directory.with_file_name("pki.replaced-1"));
        let after = ring();
        assert_ne!(after, before);

        // As if it was interrupted between the two directories.
        fs::rename(&directory, directory.with_file_name("pki.restore")).expect("rename");
        let (store, recovery) = fixture.open();
        assert!(recovery.is_none());
        assert_eq!(ring(), after);
        assert!(store.get(&secret).expect("get").is_some());
        drop(store);

        damage(&fixture.path());
        let (store, recovery) = fixture.open();
        assert!(recovery.is_some());
        assert!(store.get(&secret).expect("get").is_some());
        // Documents with the previous key do not stay.
        drop(store);
        let current = after.lines().find(|line| !line.starts_with('#'));
        fs::write(directory.join("secrets.key"), current.expect("key")).expect("write");
        assert!(fixture.open().0.get(&secret).expect("get").is_some());
    }

    #[test]
    fn lost_keys_are_not_replaced() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        let secret = ResourceKey::new("", "secrets", "a", "s");
        store.create(&secret, json!({})).expect("create");
        fixture.step(&store, 1);
        drop(store);
        let directory = fixture.path().with_file_name("pki");
        let other = directory.with_file_name("other");
        fs::rename(&directory, &other).expect("rename");
        let result = open(&fixture.path(), &fixture.snapshots).map(drop);
        assert!(matches!(result, Err(StoreError::MissingKey(_))));
        assert!(!directory.exists());
        let snapshot = &fixture.snapshots.list().expect("list")[0].path;
        let result = replace(snapshot, &fixture.path(), None, 0);
        assert!(matches!(result, Err(StoreError::MissingKey(_))));
        fs::rename(&other, &directory).expect("rename");
        assert!(fixture.open().0.get(&secret).expect("get").is_some());
    }

    #[test]
    fn damaged_secrets_are_found() {
        let fixture = Fixture::new();
        let (store, _) = fixture.open();
        for name in ["one", "two"] {
            let secret = ResourceKey::new("", "secrets", "a", name);
            store.create(&secret, json!({})).expect("create");
        }
        fixture.step(&store, 1);
        drop(store);
        let connection = rusqlite::Connection::open(fixture.path()).expect("open");
        let exchange = "UPDATE objects SET value = (SELECT value FROM objects WHERE name = 'one')
                        WHERE name = 'two'";
        connection.execute(exchange, []).expect("damage");
        drop(connection);
        assert!(fixture.open().1.is_some());
    }

    #[test]
    fn a_missing_datastore_returns_as_well() {
        for is_empty in [false, true] {
            let fixture = Fixture::new();
            let (store, _) = fixture.open();
            fixture.step(&store, 1);
            drop(store);
            fs::remove_file(fixture.path()).expect("remove");
            if is_empty {
                fs::write(fixture.path(), "").expect("write");
            }
            let (store, recovery) = fixture.open();
            assert!(recovery.is_some());
            assert!(store.get(&key("o1")).expect("get").is_some());
        }
    }

    #[test]
    fn damage_without_snapshots_is_an_error() {
        let fixture = Fixture::new();
        damage(&fixture.path());
        let result = open(&fixture.path(), &fixture.snapshots);
        assert!(matches!(result, Err(StoreError::Corrupt { .. })));
        assert!(fixture.path().exists());
    }
}
