//! Regular snapshots of the datastore, and the way back to them.

use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;

use super::snapshot::{is_lost, remove_if_exists, restore};
use super::{Revision, Store, StoreError};

/// Sorts by time as text, and has no characters that need quotes in a shell.
const TIME: &[BorrowedFormatItem<'_>] =
    format_description!("[year][month][day]T[hour][minute][second]Z");

/// The directory with the snapshots that Konex makes on its own.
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
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)
            .map_err(StoreError::io(&self.directory))?;
        self.remove_leftovers()?;
        let latest = self.list()?.first().map(|snapshot| snapshot.revision);
        if latest != Some(store.revision()) {
            // The name contains the revision, which is only known afterwards.
            let unnamed = self.directory.join("new");
            remove_if_exists(&unnamed)?;
            let revision = store.snapshot(&unnamed)?;
            let name = format!("{}-{revision}.db", file_time(now));
            let path = self.directory.join(name);
            crate::files::rename(&unnamed, &path).map_err(StoreError::io(&path))?;
        }
        for old in self.list()?.iter().skip(keep.max(1)) {
            remove_if_exists(&old.path)?;
        }
        Ok(())
    }

    /// Remove what an interrupted attempt left.
    fn remove_leftovers(&self) -> Result<(), StoreError> {
        for name in ["new", "new.partial", "new.partial-journal"] {
            remove_if_exists(&self.directory.join(name))?;
        }
        Ok(())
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
        Err(error @ StoreError::Corrupt { .. }) => error,
        result => return Ok((result?, None)),
    };
    let mut unusable = Vec::new();
    for snapshot in snapshots.list()? {
        match restore(&snapshot.path, path) {
            Ok(previous) => {
                let recovery = Recovery {
                    damage: error.to_string(),
                    snapshot,
                    previous,
                    unusable,
                };
                return Ok((Store::open(path)?, Some(recovery)));
            }
            Err(
                error @ (StoreError::Corrupt { .. }
                | StoreError::NotADatastore(_)
                | StoreError::Io { .. }),
            ) => unusable.push((snapshot.path, error.to_string())),
            Err(error) => return Err(error),
        }
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::Duration;

    use super::super::ResourceKey;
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
            self.directory.path().join("konex.db")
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
