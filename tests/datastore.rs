use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use kubelik::datastore::{
    EventType, RESTORE_REVISION_GAP, ResourceKey, Selector, Store, StoreError, Watch, restore,
};
use serde_json::{Value, json};
use tempfile::TempDir;

/// Upper limit for events that must arrive. Tests do not wait this long unless they fail.
const ARRIVES: Duration = Duration::from_secs(30);
const NOW: Duration = Duration::ZERO;

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("create temp directory"),
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn database(&self) -> PathBuf {
        self.file("state/kubelik.db")
    }

    fn open(&self) -> Store {
        Store::open(&self.database()).expect("open datastore")
    }
}

fn pod(namespace: &str, name: &str) -> ResourceKey {
    ResourceKey::new("", "pods", namespace, name)
}

fn pods(namespace: Option<&str>) -> Selector {
    Selector::new("", "pods", namespace)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

/// Drain the available events as `(type, name, revision)`.
fn drain(watch: &mut Watch) -> Vec<(EventType, String, i64)> {
    std::iter::from_fn(|| watch.next(NOW).expect("read watch"))
        .map(|event| {
            (
                event.event_type,
                event.object.key.name,
                event.object.revision,
            )
        })
        .collect()
}

#[test]
fn objects_can_be_created_read_updated_and_deleted() {
    let store = Fixture::new().open();
    let key = pod("default", "web");
    assert_eq!(store.revision(), 0);
    assert_eq!(store.get(&key).expect("get"), None);

    let document = json!({"spec": {"unknownField": [1, 2.5, null]}});
    let created = store.create(&key, document.clone()).expect("create");
    assert_eq!((created.revision, &created.value), (1, &document));
    assert_eq!(store.get(&key).expect("get"), Some(created));

    let updated = store.update(&key, 1, json!({"v": 2})).expect("update");
    assert_eq!(updated.revision, 2);
    assert_eq!(store.get(&key).expect("get"), Some(updated));

    let deleted = store.delete(&key, Some(2)).expect("delete");
    assert_eq!((deleted.revision, deleted.value), (3, json!({"v": 2})));
    assert_eq!(store.get(&key).expect("get"), None);
    assert_eq!(store.revision(), 3);
}

#[test]
fn rejected_writes_change_nothing() {
    let store = Fixture::new().open();
    let key = pod("default", "web");
    let missing = pod("default", "missing");
    let stored = store.create(&key, json!({"v": 1})).expect("create");

    assert!(matches!(
        store.create(&key, json!({})),
        Err(StoreError::AlreadyExists(found)) if found == key
    ));
    assert!(matches!(
        store.update(&key, 7, json!({})),
        Err(StoreError::Conflict {
            expected: 7,
            current: 1,
            ..
        })
    ));
    assert!(matches!(
        store.delete(&key, Some(7)),
        Err(StoreError::Conflict { .. })
    ));
    assert!(matches!(
        store.update(&missing, 1, json!({})),
        Err(StoreError::NotFound(_))
    ));
    assert!(matches!(
        store.delete(&missing, None),
        Err(StoreError::NotFound(_))
    ));

    assert_eq!(store.revision(), 1);
    assert_eq!(store.get(&key).expect("get"), Some(stored));
    let mut watch = store.watch(pods(None), 0).expect("watch");
    assert_eq!(drain(&mut watch).len(), 1);
}

#[test]
fn lists_select_by_type_and_namespace_in_a_stable_order() {
    let store = Fixture::new().open();
    for key in [
        pod("b", "one"),
        pod("a", "two"),
        pod("a", "one"),
        ResourceKey::new("apps", "pods", "a", "other-group"),
        ResourceKey::new("", "nodes", "", "node"),
    ] {
        store.create(&key, json!({})).expect("create");
    }
    let names = |selector| {
        let list = store.list(&selector).expect("list");
        assert_eq!(list.revision, 5);
        list.items
            .into_iter()
            .map(|object| format!("{}/{}", object.key.namespace, object.key.name))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(pods(None)), ["a/one", "a/two", "b/one"]);
    assert_eq!(names(pods(Some("a"))), ["a/one", "a/two"]);
    assert_eq!(names(pods(Some("none"))), [""; 0]);
    assert_eq!(names(Selector::new("", "nodes", None)), ["/node"]);
}

#[test]
fn a_watch_continues_from_a_list_and_filters_other_objects() {
    let store = Fixture::new().open();
    store.create(&pod("a", "old"), json!({})).expect("create");
    let list = store.list(&pods(Some("a"))).expect("list");

    let web = pod("a", "web");
    store.create(&web, json!({"v": 1})).expect("create");
    store.create(&pod("b", "web"), json!({})).expect("create");
    store.update(&web, 2, json!({"v": 2})).expect("update");
    store.delete(&web, None).expect("delete");

    let mut watch = store.watch(pods(Some("a")), list.revision).expect("watch");
    let mut events = Vec::new();
    while let Some(event) = watch.next(NOW).expect("read watch") {
        events.push((
            event.event_type,
            event.object.revision,
            event.object.value["v"].clone(),
            event.previous.map(|previous| previous["v"].clone()),
        ));
    }
    assert_eq!(
        events,
        [
            (EventType::Added, 2, json!(1), None),
            (EventType::Modified, 4, json!(2), Some(json!(1))),
            (EventType::Deleted, 5, json!(2), Some(json!(2))),
        ]
    );
    assert_eq!(watch.position(), 5);
}

#[test]
fn a_waiting_watch_wakes_up_for_a_write() {
    let store = Fixture::new().open();
    let mut watch = store.watch(pods(None), 0).expect("watch");
    let reader = thread::spawn(move || watch.next(ARRIVES).expect("read watch"));
    // Not matching: must neither end the wait nor be returned.
    store
        .create(&ResourceKey::new("", "nodes", "", "node"), json!({}))
        .expect("create");
    store.create(&pod("a", "web"), json!({})).expect("create");
    let event = reader.join().expect("join").expect("event arrives");
    assert_eq!(event.object.key, pod("a", "web"));
}

#[test]
fn a_slow_watch_receives_every_event_in_order() {
    let store = Fixture::new().open();
    let mut watch = store.watch(pods(None), 0).expect("watch");
    let key = pod("a", "web");
    store.create(&key, json!({})).expect("create");
    for revision in 1..350 {
        store.update(&key, revision, json!({})).expect("update");
    }
    let revisions: Vec<_> = drain(&mut watch).into_iter().map(|event| event.2).collect();
    assert_eq!(revisions, (1..=350).collect::<Vec<_>>());
}

#[test]
fn compaction_ends_watches_that_fall_behind_but_keeps_objects() {
    let store = Fixture::new().open();
    let mut behind = store.watch(pods(None), 0).expect("watch");
    for name in ["one", "two", "three"] {
        store.create(&pod("a", name), json!({})).expect("create");
    }
    store.compact(2).expect("compact");
    // Compacting to an older revision has no effect.
    store.compact(1).expect("compact");

    assert!(matches!(
        behind.next(NOW),
        Err(StoreError::Compacted {
            requested: 0,
            compacted: 2
        })
    ));
    assert!(matches!(
        store.watch(pods(None), 1),
        Err(StoreError::Compacted { .. })
    ));
    let mut current = store.watch(pods(None), 2).expect("watch");
    assert_eq!(
        drain(&mut current),
        [(EventType::Added, "three".to_owned(), 3)]
    );
    assert_eq!(store.list(&pods(None)).expect("list").items.len(), 3);

    assert!(matches!(
        store.watch(pods(None), 4),
        Err(StoreError::FutureRevision {
            requested: 4,
            current: 3
        })
    ));
    assert!(matches!(
        store.compact(4),
        Err(StoreError::FutureRevision { .. })
    ));
}

#[test]
fn concurrent_updates_are_never_lost() {
    const THREADS: i64 = 4;
    const UPDATES: i64 = 25;
    let store = Fixture::new().open();
    let key = pod("a", "counter");
    store.create(&key, json!(0)).expect("create");

    thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                let mut done = 0;
                while done < UPDATES {
                    let object = store.get(&key).expect("get").expect("exists");
                    let next = json!(object.value.as_i64().expect("number") + 1);
                    match store.update(&key, object.revision, next) {
                        Ok(_) => done += 1,
                        Err(StoreError::Conflict { .. }) => {}
                        Err(error) => panic!("unexpected error: {error}"),
                    }
                }
            });
        }
    });

    let object = store.get(&key).expect("get").expect("exists");
    assert_eq!(object.value, json!(THREADS * UPDATES));
    assert_eq!(object.revision, THREADS * UPDATES + 1);
}

#[test]
fn data_survives_reopening_in_private_files() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let object = store.create(&pod("a", "web"), json!({})).expect("create");
    let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
    let database = fixture.database();
    assert_eq!(mode(database.parent().expect("parent")), 0o700);
    for file in [
        database.clone(),
        suffixed(&database, "-wal"),
        suffixed(&database, ".lock"),
    ] {
        assert_eq!(mode(&file), 0o600, "{}", file.display());
    }
    drop(store);

    let store = fixture.open();
    assert_eq!(store.revision(), 1);
    assert_eq!(store.get(&object.key).expect("get"), Some(object));
    let mut watch = store.watch(pods(None), 0).expect("watch");
    assert_eq!(drain(&mut watch).len(), 1);
}

#[test]
fn an_open_datastore_is_locked() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let snapshot = fixture.file("snapshot.db");
    store.snapshot(&snapshot).expect("snapshot");
    assert!(matches!(
        Store::open(&fixture.database()),
        Err(StoreError::InUse(_))
    ));
    assert!(matches!(
        restore(&snapshot, &fixture.database()),
        Err(StoreError::InUse(_))
    ));
}

#[test]
fn foreign_and_newer_files_are_rejected_unchanged() {
    let fixture = Fixture::new();
    let path = fixture.file("other.db");
    let connection = rusqlite::Connection::open(&path).expect("open");
    connection
        .execute_batch("CREATE TABLE other (id INTEGER)")
        .expect("create table");
    let before = fs::read(&path).expect("read");
    assert!(matches!(
        Store::open(&path),
        Err(StoreError::NotADatastore(_))
    ));
    assert_eq!(fs::read(&path).expect("read"), before);

    drop(fixture.open());
    rusqlite::Connection::open(fixture.database())
        .expect("open")
        .pragma_update(None, "user_version", 99)
        .expect("set version");
    assert!(matches!(
        Store::open(&fixture.database()),
        Err(StoreError::UnsupportedSchema { found: 99, .. })
    ));
}

/// Whether the text is anywhere on the disk, also in unused parts of files.
fn is_on_disk(database: &Path, text: &str) -> bool {
    ["", "-wal"].iter().any(|suffix| {
        let content = fs::read(suffixed(database, suffix)).unwrap_or_default();
        content
            .windows(text.len())
            .any(|part| part == text.as_bytes())
    })
}

#[test]
fn secrets_are_encrypted_on_the_disk() {
    let fixture = Fixture::new();
    let database = fixture.database();
    let store = fixture.open();
    let secret = ResourceKey::new("", "secrets", "a", "s");
    let selector = Selector::new("", "secrets", Some("a"));
    let document = |number: i32| json!({"data": {"key": "hidden", "number": number}});
    let first = store.create(&secret, document(1)).expect("create");
    let second = store
        .update(&secret, first.revision, document(2))
        .expect("update");
    store
        .create(&pod("a", "web"), json!("visible"))
        .expect("create");
    let check = |store: &Store| {
        let list = |at| {
            store
                .list_part(&selector, at, ("", ""), None)
                .expect("list")
                .0
        };
        assert_eq!(list(None).items, std::slice::from_ref(&second));
        assert_eq!(
            list(Some(first.revision)).items,
            std::slice::from_ref(&first)
        );
        let mut watch = store.watch(selector.clone(), 0).expect("watch");
        assert_eq!(drain(&mut watch).len(), 2);
        let mut watch = store
            .watch(selector.clone(), first.revision)
            .expect("watch");
        let event = watch.next(NOW).expect("next").expect("event");
        assert_eq!(event.object, second);
        assert_eq!(event.previous, Some(first.value.clone()));
    };
    check(&store);
    assert!(is_on_disk(&database, "visible"));
    assert!(!is_on_disk(&database, "hidden"));
    drop(store);
    let key = fixture.file("state/pki/secrets.key");
    let mode = fs::metadata(&key).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // As version 3 left it, with a deleted Secret.
    let connection = rusqlite::Connection::open(&database).expect("open");
    let update = "UPDATE objects SET value = ?1 WHERE resource = 'secrets'";
    connection
        .execute(update, [document(2).to_string()])
        .expect("update");
    let update = "UPDATE events SET value = ?2, previous = ?3 WHERE revision = ?1";
    let texts = [1, 2].map(|number| document(number).to_string());
    for (revision, value, previous) in [
        (first.revision, &texts[0], None),
        (second.revision, &texts[1], Some(&texts[0])),
    ] {
        let values = rusqlite::params![revision, value, previous];
        connection.execute(update, values).expect("update");
    }
    connection
        .execute_batch(
            "INSERT INTO events (revision, type, api_group, resource, namespace, name, value)
             VALUES (99, 'ADDED', '', 'secrets', 'a', 'old', '{\"data\": \"hidden forever\"}');
             DELETE FROM events WHERE revision = 99;
             ALTER TABLE state DROP COLUMN has_old_secrets;
             PRAGMA user_version = 3;",
        )
        .expect("change the version");
    drop(connection);
    fs::remove_file(&key).expect("remove");
    assert!(is_on_disk(&database, "hidden forever"));
    let store = fixture.open();
    check(&store);
    assert!(!is_on_disk(&database, "hidden"));
    drop(store);
    check(&fixture.open());
}

#[test]
fn a_version_1_datastore_is_upgraded() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let object = store
        .create(&pod("a", "web"), json!({"v": 1}))
        .expect("create");
    drop(store);
    rusqlite::Connection::open(fixture.database())
        .expect("open")
        .execute_batch(
            "ALTER TABLE events DROP COLUMN previous;
             ALTER TABLE events DROP COLUMN previous_revision;
             ALTER TABLE state DROP COLUMN has_old_secrets;
             PRAGMA user_version = 1;",
        )
        .expect("downgrade");

    let store = fixture.open();
    assert_eq!(store.get(&object.key).expect("get"), Some(object.clone()));
    store
        .update(&object.key, 1, json!({"v": 2}))
        .expect("update");
    let mut watch = store.watch(pods(None), 0).expect("watch");
    let previous: Vec<_> = std::iter::from_fn(|| watch.next(NOW).expect("read watch"))
        .map(|event| event.previous)
        .collect();
    assert_eq!(previous, [None, Some(json!({"v": 1}))]);
}

#[test]
fn lists_can_show_an_earlier_revision() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let names = ["a", "b", "c", "d"].map(|name| pod("x", name));
    for key in &names[..3] {
        store.create(key, json!({"v": 1})).expect("create");
    }
    store.create(&pod("y", "a"), json!({})).expect("create");
    let selector = pods(Some("x"));
    let states = |store: &Store| {
        let list = |at| {
            store
                .list_part(&selector, Some(at), ("", ""), None)
                .map(|(list, _)| list)
        };
        (3..=9)
            .map(|at| list(at).expect("list"))
            .collect::<Vec<_>>()
    };
    let mut expected = vec![store.list(&selector).expect("list")];
    expected[0].revision = 3;
    let mut remember = || expected.push(store.list(&selector).expect("list"));
    remember();
    store.update(&names[1], 2, json!({"v": 2})).expect("update");
    remember();
    store.delete(&names[0], None).expect("delete");
    remember();
    store.update(&names[1], 5, json!({"v": 3})).expect("update");
    remember();
    store.create(&names[3], json!({"v": 1})).expect("create");
    remember();
    store.create(&names[0], json!({"v": 9})).expect("create");
    remember();
    assert_eq!(states(&store), expected);

    let part = store.list_part(&selector, Some(4), ("x", "b"), None);
    assert_eq!(part.expect("list").0.items, expected[1].items[2..]);
    let future = store.list_part(&selector, Some(10), ("", ""), None);
    assert!(matches!(future, Err(StoreError::FutureRevision { .. })));
    store.compact(5).expect("compact");
    let list = |at| {
        store
            .list_part(&selector, Some(at), ("", ""), None)
            .map(|(list, _)| list)
    };
    assert!(matches!(list(4), Err(StoreError::Compacted { .. })));
    assert_eq!(list(5).expect("list"), expected[2]);
}

/// Overwrite everything after the first page, which holds the header.
#[test]
fn a_list_can_have_a_limit() {
    let store = Fixture::new().open();
    for (namespace, name) in [("x", "a"), ("x", "b"), ("x", "c"), ("y", "a")] {
        store
            .create(&pod(namespace, name), json!({}))
            .expect("create");
    }
    let config = ResourceKey::new("", "configmaps", "x", "d");
    store.create(&config, json!({})).expect("create");
    let list = |namespace, at, after, limit| {
        let list = store.list_part(&pods(namespace), at, after, Some(limit));
        let (list, missing) = list.expect("list");
        let names = list.items.into_iter().map(|object| object.key.name);
        (names.collect::<Vec<_>>().concat(), missing)
    };
    let start = ("", "");
    assert_eq!(list(None, None, start, 2), ("ab".to_owned(), 2));
    assert_eq!(list(Some("x"), None, start, 2), ("ab".to_owned(), 1));
    assert_eq!(list(Some("x"), None, start, 3), ("abc".to_owned(), 0));
    assert_eq!(list(None, Some(5), ("x", "b"), 1), ("c".to_owned(), 1));
    assert_eq!(list(None, None, ("x", "c"), 9), ("a".to_owned(), 0));
    // An earlier state can need all objects.
    assert_eq!(list(None, Some(3), start, 1), ("abc".to_owned(), 0));
}

/// SQLite cannot start its log again while somebody reads.
#[test]
fn constant_reads_do_not_let_the_log_grow() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let log = suffixed(&fixture.database(), "-wal");
    let size = || fs::metadata(&log).expect("log").len() >> 20;
    let text = "x".repeat(100_000);
    for index in 0..50 {
        let key = pod("a", &index.to_string());
        store.create(&key, json!({"text": text})).expect("create");
    }
    let is_done = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !is_done.load(Ordering::Relaxed) {
                    store.list(&pods(None)).expect("list");
                }
            });
        }
        let key = ResourceKey::new("", "configmaps", "a", "a");
        let mut object = store.create(&key, json!({})).expect("create");
        let mut largest = 0;
        for _ in 0..400 {
            let value = json!({"text": text});
            object = store.update(&key, object.revision, value).expect("update");
            largest = largest.max(size());
        }
        is_done.store(true, Ordering::Relaxed);
        assert!((1..20).contains(&largest), "{largest} MiB");
    });
}

/// Readers have their own connections, and can see a change before it is announced.
#[test]
fn what_was_read_can_be_watched() {
    let store = Fixture::new().open();
    let is_done = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                let mut last = 0;
                while !is_done.load(Ordering::Relaxed) {
                    let list = store.list(&pods(None)).expect("list");
                    assert!(list.revision >= last);
                    assert_eq!(list.items.len() as i64, list.revision);
                    last = list.revision;
                    assert!(store.revision() >= last);
                    store.watch(pods(None), last).expect("watch");
                }
            });
        }
        for index in 0..300 {
            let key = pod("a", &index.to_string());
            store.create(&key, json!({})).expect("create");
            assert!(store.get(&key).expect("get").is_some());
        }
        is_done.store(true, Ordering::Relaxed);
    });
}

fn corrupt_pages(path: &Path) {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open file");
    let length = file.metadata().expect("metadata").len();
    assert!(length > 4096);
    file.write_all_at(&vec![0xa5; (length - 4096) as usize], 4096)
        .expect("overwrite pages");
}

#[test]
fn corruption_is_detected_when_opening() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store.create(&pod("a", "web"), json!({})).expect("create");
    drop(store);
    corrupt_pages(&fixture.database());
    assert!(matches!(
        Store::open(&fixture.database()),
        Err(StoreError::Corrupt { .. })
    ));

    let garbage = fixture.file("garbage.db");
    fs::write(&garbage, "not a database".repeat(1000)).expect("write");
    assert!(matches!(
        Store::open(&garbage),
        Err(StoreError::Corrupt { .. })
    ));
}

#[test]
fn a_snapshot_is_a_consistent_copy_taken_during_writes() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let key = pod("a", "counter");
    store.create(&key, json!(1)).expect("create");
    let snapshot = fixture.file("snapshot.db");

    let revision = thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for revision in 1..100 {
                store
                    .update(&key, revision, json!(revision + 1))
                    .expect("update");
            }
        });
        let revision = store.snapshot(&snapshot).expect("snapshot");
        writer.join().expect("join");
        revision
    });

    assert_eq!(
        fs::metadata(&snapshot)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!suffixed(&snapshot, ".partial").exists());
    // The document always equals its revision, so a torn copy would not match.
    let copy = Store::open(&snapshot).expect("open snapshot");
    let object = copy.get(&key).expect("get").expect("exists");
    assert_eq!(copy.revision(), revision);
    assert_eq!((object.revision, object.value), (revision, json!(revision)));

    let before = fs::read(&snapshot).expect("read");
    assert!(matches!(
        store.snapshot(&snapshot),
        Err(StoreError::Io { .. })
    ));
    assert_eq!(fs::read(&snapshot).expect("read"), before);
}

#[test]
fn restore_brings_back_the_snapshot_and_keeps_the_previous_files() {
    let fixture = Fixture::new();
    let database = fixture.database();
    let snapshot = fixture.file("snapshot.db");
    let store = fixture.open();
    store.create(&pod("a", "kept"), json!({})).expect("create");
    store.snapshot(&snapshot).expect("snapshot");
    store.create(&pod("a", "later"), json!({})).expect("create");
    drop(store);
    corrupt_pages(&database);

    let previous = restore(&snapshot, &database)
        .expect("restore")
        .expect("previous files are kept");
    assert!(previous.exists());

    let store = fixture.open();
    assert_eq!(store.revision(), 1 + RESTORE_REVISION_GAP);
    let list = store.list(&pods(None)).expect("list");
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].key.name, "kept");
    // Revisions from before the restore must not look valid.
    assert!(matches!(
        store.watch(pods(None), 2),
        Err(StoreError::Compacted { .. })
    ));
    store.watch(pods(None), list.revision).expect("watch");
    drop(store);

    let second = restore(&snapshot, &database).expect("restore again");
    assert_ne!(second.expect("previous files are kept"), previous);
}

#[test]
fn restore_works_without_an_existing_datastore() {
    let fixture = Fixture::new();
    let snapshot = fixture.file("snapshot.db");
    fixture.open().snapshot(&snapshot).expect("snapshot");
    let target = fixture.file("new.db");
    assert_eq!(restore(&snapshot, &target).expect("restore"), None);
    assert_eq!(
        Store::open(&target).expect("open").revision(),
        RESTORE_REVISION_GAP
    );
}

#[test]
fn a_bad_snapshot_does_not_replace_the_datastore() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let object = store.create(&pod("a", "web"), json!({})).expect("create");
    let snapshot = fixture.file("snapshot.db");
    store.snapshot(&snapshot).expect("snapshot");
    drop(store);
    corrupt_pages(&snapshot);

    assert!(matches!(
        restore(&snapshot, &fixture.database()),
        Err(StoreError::Corrupt { .. })
    ));
    assert!(matches!(
        restore(&fixture.file("missing.db"), &fixture.database()),
        Err(StoreError::Io { .. })
    ));
    let store = fixture.open();
    assert_eq!(store.get(&object.key).expect("get"), Some(object));
}

#[test]
fn opening_completes_an_interrupted_restore() {
    // The restore can stop before or after the previous files were moved away.
    for (wal_moved, database_moved) in [(false, false), (true, false), (true, true)] {
        let fixture = Fixture::new();
        let database = fixture.database();
        let wal = suffixed(&database, "-wal");
        let previous = suffixed(&database, ".replaced-1");
        let previous_wal = suffixed(&previous, "-wal");
        let store = fixture.open();
        store.create(&pod("a", "kept"), json!({})).expect("create");
        store
            .snapshot(&suffixed(&database, ".restore"))
            .expect("snapshot");
        store.create(&pod("a", "later"), json!({})).expect("create");
        drop(store);
        fs::write(&wal, "previous log").expect("write");
        if wal_moved {
            fs::rename(&wal, &previous_wal).expect("move log");
        }
        if database_moved {
            fs::rename(&database, &previous).expect("move database");
        }

        let store = fixture.open();
        let items = store.list(&pods(None)).expect("list").items;
        assert_eq!(items.len(), 1, "{wal_moved} {database_moved}");
        assert_eq!(items[0].key.name, "kept");
        assert!(previous.exists());
        assert_eq!(
            fs::read_to_string(&previous_wal).expect("read"),
            "previous log"
        );
    }
}

const WRITER_PATH: &str = "KUBELIK_TEST_WRITER_PATH";

/// Not a test by itself: `committed_writes_survive_kill` runs it in a separate process.
#[test]
#[ignore = "helper process"]
fn helper_writer() {
    let path = std::env::var_os(WRITER_PATH).expect("run by committed_writes_survive_kill");
    let store = Store::open(Path::new(&path)).expect("open");
    let mut output = std::io::stderr();
    for number in 0..=i64::MAX {
        let object = store
            .create(&pod("a", &format!("pod-{number}")), json!({"n": number}))
            .expect("create");
        writeln!(output, "committed {}", object.revision).expect("report");
    }
}

#[test]
fn committed_writes_survive_kill() {
    let fixture = Fixture::new();
    let mut writer = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "helper_writer", "--ignored", "--nocapture"])
        .env(WRITER_PATH, fixture.database())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start writer");
    let mut lines = BufReader::new(writer.stderr.take().expect("stderr")).lines();
    let mut committed = 0;
    let mut read = |line: std::io::Result<String>| {
        if let Some(revision) = line.expect("read").strip_prefix("committed ") {
            committed = revision.parse::<i64>().expect("revision");
        }
        committed
    };
    while read(lines.next().expect("writer is running")) < 50 {}
    writer.kill().expect("kill -9");
    writer.wait().expect("wait");
    // Everything reported before the kill counts as committed.
    lines.for_each(|line| {
        read(line);
    });

    let store = fixture.open();
    let revision = store.revision();
    assert!(
        revision == committed || revision == committed + 1,
        "reported {committed}, found {revision}"
    );
    let items = store.list(&pods(None)).expect("list").items;
    assert_eq!(items.len() as i64, revision);
    for object in items {
        assert_eq!(object.value["n"], Value::from(object.revision - 1));
    }
    let mut watch = store.watch(pods(None), 0).expect("watch");
    assert_eq!(drain(&mut watch).len() as i64, revision);
}
