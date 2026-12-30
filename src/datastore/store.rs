use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, Row, Transaction, TransactionBehavior, ffi, params,
};
use serde::de::IgnoredAny;
use serde_json::Value;
use tokio::sync::watch;

use super::snapshot;
use super::watch::{EventType, Watch};
use super::{Revision, StoreError};

/// Marks the file as a Konex datastore ("KNEX").
const APPLICATION_ID: i64 = 0x4b4e_4558;
pub(crate) const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// Entry N upgrades schema version N to N + 1. Released entries must never change.
const MIGRATIONS: [&str; 3] = [
    "
    CREATE TABLE state (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        revision INTEGER NOT NULL,
        compacted INTEGER NOT NULL
    ) STRICT;
    INSERT INTO state (id, revision, compacted) VALUES (1, 0, 0);

    CREATE TABLE objects (
        api_group TEXT NOT NULL,
        resource TEXT NOT NULL,
        namespace TEXT NOT NULL,
        name TEXT NOT NULL,
        revision INTEGER NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (api_group, resource, namespace, name)
    ) STRICT, WITHOUT ROWID;

    CREATE TABLE events (
        revision INTEGER PRIMARY KEY,
        type TEXT NOT NULL,
        api_group TEXT NOT NULL,
        resource TEXT NOT NULL,
        namespace TEXT NOT NULL,
        name TEXT NOT NULL,
        value TEXT NOT NULL
    ) STRICT;
    ",
    // The document before the change, so that watches can tell when an object starts or stops
    // matching a selector. It is NULL for new objects and for events of version 1.
    "ALTER TABLE events ADD COLUMN previous TEXT;",
    // The revision of that document, for lists as of an earlier revision.
    "ALTER TABLE events ADD COLUMN previous_revision INTEGER;",
];

/// Identifies one object. The core API group and the namespace of cluster-scoped objects are
/// empty strings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResourceKey {
    pub group: String,
    pub resource: String,
    pub namespace: String,
    pub name: String,
}

impl ResourceKey {
    pub fn new(group: &str, resource: &str, namespace: &str, name: &str) -> Self {
        Self {
            group: group.to_owned(),
            resource: resource.to_owned(),
            namespace: namespace.to_owned(),
            name: name.to_owned(),
        }
    }
}

impl fmt::Display for ResourceKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.resource)?;
        if !self.group.is_empty() {
            write!(formatter, ".{}", self.group)?;
        }
        if !self.namespace.is_empty() {
            write!(formatter, " {}/{}", self.namespace, self.name)
        } else {
            write!(formatter, " {}", self.name)
        }
    }
}

/// Selects the objects of one resource type, in one namespace or in all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    pub group: String,
    pub resource: String,
    pub namespace: Option<String>,
}

impl Selector {
    pub fn new(group: &str, resource: &str, namespace: Option<&str>) -> Self {
        Self {
            group: group.to_owned(),
            resource: resource.to_owned(),
            namespace: namespace.map(str::to_owned),
        }
    }
}

/// A stored document and the revision that last changed it.
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub key: ResourceKey,
    pub revision: Revision,
    pub value: Value,
}

/// Matching objects, ordered by namespace and name, as of `revision`. Watching from `revision`
/// continues without gaps.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectList {
    pub revision: Revision,
    pub items: Vec<Object>,
}

/// Handle to the open datastore. Clones share the same connection.
#[derive(Clone)]
pub struct Store {
    pub(super) inner: Arc<Inner>,
    /// Whether changes are only tried.
    dry_run: bool,
}

pub(super) struct Inner {
    pub(super) path: PathBuf,
    connection: Mutex<Connection>,
    /// Latest committed revision, for waking watches.
    head: Mutex<Revision>,
    changed: Condvar,
    /// The same revision, for async code.
    revisions: watch::Sender<Revision>,
    /// Why the last change was not possible, unless it was the fault of the caller.
    write_error: Mutex<Option<String>>,
    /// Whether SQLite found damage in the file.
    damage: watch::Sender<bool>,
    /// Held for the lifetime of the store so that no other process opens it.
    _lock: File,
}

impl Store {
    /// Open the datastore at `path`, creating it if it does not exist.
    ///
    /// Takes an exclusive lock, completes an interrupted restore, and checks integrity.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(StoreError::io(parent))?;
        }
        let lock = lock(path)?;
        snapshot::finish_restore(path)?;
        create_private_file(path)?;

        let mut connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        initialize(&mut connection, path).map_err(|error| corruption(error, path))?;
        check(&connection, path)?;
        let head = current_revision(&connection)?;

        Ok(Self {
            inner: Arc::new(Inner {
                path: path.to_path_buf(),
                connection: Mutex::new(connection),
                head: Mutex::new(head),
                changed: Condvar::new(),
                revisions: watch::Sender::new(head),
                write_error: Mutex::default(),
                damage: watch::Sender::new(false),
                _lock: lock,
            }),
            dry_run: false,
        })
    }

    /// The same datastore for changes that are checked, but not stored. Objects keep the revision
    /// that they have, which is zero for new ones.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn dry_run(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            dry_run: true,
        }
    }

    /// The size of the database on disk, in bytes.
    pub(crate) fn size(&self) -> Result<u64, StoreError> {
        let path = &self.inner.path;
        let size = fs::metadata(path).map_err(StoreError::io(path))?.len();
        // This file only exists while the database is open.
        let log = fs::metadata(with_suffix(path, "-wal"));
        Ok(size + log.map_or(0, |log| log.len()))
    }

    /// Why the last change failed, for example because the disk is full.
    pub(crate) fn write_error(&self) -> Option<String> {
        guard(&self.inner.write_error).clone()
    }

    /// Becomes true when SQLite finds damage in the file. Only opening the datastore again can
    /// help then.
    pub(crate) fn damage(&self) -> watch::Receiver<bool> {
        self.inner.damage.subscribe()
    }

    fn observe<T>(&self, result: Result<T, StoreError>) -> Result<T, StoreError> {
        let is_damaged = match &result {
            Err(StoreError::Sqlite(error)) => is_damage(error),
            // Only documents that can be read are ever written.
            Err(StoreError::Json(_)) => true,
            _ => false,
        };
        if is_damaged {
            self.inner.damage.send_replace(true);
        }
        result
    }

    /// Latest committed revision. Zero means that nothing was ever written.
    pub fn revision(&self) -> Revision {
        *guard(&self.inner.head)
    }

    /// Follow the latest revision from async code.
    pub fn revisions(&self) -> watch::Receiver<Revision> {
        self.inner.revisions.subscribe()
    }

    /// Store a new object. Fails if the key exists.
    pub fn create(&self, key: &ResourceKey, value: Value) -> Result<Object, StoreError> {
        let document = serialize(key, &value)?;
        self.write(|transaction, revision| {
            if find(transaction, key)?.is_some() {
                return Err(StoreError::AlreadyExists(key.clone()));
            }
            transaction
                .prepare_cached(
                    "INSERT INTO objects (api_group, resource, namespace, name, revision, value)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    key.group,
                    key.resource,
                    key.namespace,
                    key.name,
                    revision,
                    document
                ])?;
            record(transaction, EventType::Added, key, revision, &value, None)?;
            Ok(Object {
                key: key.clone(),
                revision: if self.dry_run { 0 } else { revision },
                value,
            })
        })
    }

    /// Replace an object that is still at revision `expected`.
    ///
    /// On [`StoreError::Conflict`], read the object again and reapply the change.
    pub fn update(
        &self,
        key: &ResourceKey,
        expected: Revision,
        value: Value,
    ) -> Result<Object, StoreError> {
        let document = serialize(key, &value)?;
        self.write(|transaction, revision| {
            let previous = find_at(transaction, key, Some(expected))?;
            transaction
                .prepare_cached(
                    "UPDATE objects SET revision = ?5, value = ?6
                     WHERE api_group = ?1 AND resource = ?2 AND namespace = ?3 AND name = ?4",
                )?
                .execute(params![
                    key.group,
                    key.resource,
                    key.namespace,
                    key.name,
                    revision,
                    document
                ])?;
            let previous = Some(&previous);
            record(
                transaction,
                EventType::Modified,
                key,
                revision,
                &value,
                previous,
            )?;
            Ok(Object {
                key: key.clone(),
                revision: if self.dry_run { expected } else { revision },
                value,
            })
        })
    }

    /// Delete an object, optionally only if it is still at revision `expected`.
    ///
    /// Returns the last document with the revision of the deletion.
    pub fn delete(
        &self,
        key: &ResourceKey,
        expected: Option<Revision>,
    ) -> Result<Object, StoreError> {
        self.write(|transaction, revision| {
            let object = find_at(transaction, key, expected)?;
            transaction
                .prepare_cached(
                    "DELETE FROM objects
                     WHERE api_group = ?1 AND resource = ?2 AND namespace = ?3 AND name = ?4",
                )?
                .execute(params![key.group, key.resource, key.namespace, key.name])?;
            record(
                transaction,
                EventType::Deleted,
                key,
                revision,
                &object.value,
                Some(&object),
            )?;
            if self.dry_run {
                return Ok(object);
            }
            Ok(Object { revision, ..object })
        })
    }

    pub fn get(&self, key: &ResourceKey) -> Result<Option<Object>, StoreError> {
        self.observe(find(&self.connection(), key))
    }

    pub fn list(&self, selector: &Selector) -> Result<ObjectList, StoreError> {
        self.list_part(selector, None, ("", ""))
    }

    /// List the objects that come after a namespace and a name, optionally as of an earlier
    /// revision.
    pub fn list_part(
        &self,
        selector: &Selector,
        at: Option<Revision>,
        after: (&str, &str),
    ) -> Result<ObjectList, StoreError> {
        self.observe(self.read_part(selector, at, after))
    }

    fn read_part(
        &self,
        selector: &Selector,
        at: Option<Revision>,
        after: (&str, &str),
    ) -> Result<ObjectList, StoreError> {
        // The connection is locked for all reads, so they see the same revision.
        let connection = self.connection();
        let items = connection
            .prepare_cached(
                "SELECT api_group, resource, namespace, name, revision, value FROM objects
                 WHERE api_group = ?1 AND resource = ?2 AND (?3 IS NULL OR namespace = ?3)
                   AND (namespace, name) > (?4, ?5)
                 ORDER BY namespace, name",
            )?
            .query_and_then(
                params![
                    selector.group,
                    selector.resource,
                    selector.namespace,
                    after.0,
                    after.1
                ],
                read_object,
            )?
            .collect::<Result<_, _>>()?;
        let current = current_revision(&connection)?;
        let list = ObjectList {
            revision: at.unwrap_or(current),
            items,
        };
        match at {
            Some(requested) if requested > current => {
                Err(StoreError::FutureRevision { requested, current })
            }
            Some(requested) if requested < current => {
                undo_changes(&connection, selector, after, list)
            }
            _ => Ok(list),
        }
    }

    /// List the objects in one namespace whose names start with this text.
    pub(crate) fn list_prefix(
        &self,
        selector: &Selector,
        prefix: &str,
    ) -> Result<Vec<Object>, StoreError> {
        // No name contains the last character.
        let end = format!("{prefix}\u{10ffff}");
        self.connection()
            .prepare_cached(
                "SELECT api_group, resource, namespace, name, revision, value FROM objects
                 WHERE api_group = ?1 AND resource = ?2 AND namespace = ?3
                   AND name >= ?4 AND name < ?5",
            )?
            .query_and_then(
                params![
                    selector.group,
                    selector.resource,
                    selector.namespace.as_deref().unwrap_or_default(),
                    prefix,
                    end
                ],
                read_object,
            )?
            .collect()
    }

    /// Watch matching changes made after revision `after`.
    pub fn watch(&self, selector: Selector, after: Revision) -> Result<Watch, StoreError> {
        Watch::new(self.clone(), selector, after)
    }

    /// Forget the events up to and including `revision`. Stored objects are not affected.
    pub fn compact(&self, revision: Revision) -> Result<(), StoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = current_revision(&transaction)?;
        if revision > current {
            return Err(StoreError::FutureRevision {
                requested: revision,
                current,
            });
        }
        transaction.execute("DELETE FROM events WHERE revision <= ?1", [revision])?;
        transaction.execute(
            "UPDATE state SET compacted = max(compacted, ?1)",
            [revision],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Write a verified copy of the datastore to `destination`, which must not exist.
    ///
    /// Other callers can keep reading and writing meanwhile.
    pub fn snapshot(&self, destination: &Path) -> Result<Revision, StoreError> {
        self.observe(snapshot::create(&self.inner.path, destination))
    }

    pub(super) fn connection(&self) -> MutexGuard<'_, Connection> {
        guard(&self.inner.connection)
    }

    /// Wait until the head passes `revision` or the timeout ends.
    pub(super) fn wait_past(&self, revision: Revision, timeout: std::time::Duration) {
        let head = guard(&self.inner.head);
        drop(
            self.inner
                .changed
                .wait_timeout_while(head, timeout, |head| *head <= revision),
        );
    }

    /// Run `change` with the next revision, and commit only if it succeeds.
    fn write<T>(
        &self,
        change: impl FnOnce(&Transaction<'_>, Revision) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let result = self.observe(self.try_write(change));
        let failure = match &result {
            Err(error @ (StoreError::Sqlite(_) | StoreError::Io { .. })) => Some(error.to_string()),
            _ => None,
        };
        let mut write_error = guard(&self.inner.write_error);
        if *write_error != failure {
            *write_error = failure;
        }
        result
    }

    fn try_write<T>(
        &self,
        change: impl FnOnce(&Transaction<'_>, Revision) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let revision = transaction
            .prepare_cached("UPDATE state SET revision = revision + 1 RETURNING revision")?
            .query_row([], |row| row.get(0))?;
        let result = change(&transaction, revision)?;
        if self.dry_run {
            transaction.rollback()?;
            return Ok(result);
        }
        transaction.commit()?;

        // Updated while the connection is still locked, so the head never moves backwards.
        *guard(&self.inner.head) = revision;
        self.inner.changed.notify_all();
        self.inner.revisions.send_replace(revision);
        Ok(result)
    }
}

/// Lock without regard to poisoning: an unfinished transaction rolls back when a panic unwinds,
/// so the protected data stays consistent.
fn guard<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The size of the largest document. Reading many larger ones would need too much memory.
pub(crate) const MAX_SIZE: usize = 3 * 1024 * 1024;
/// How many levels a document can have. The parser gives up at 128.
pub(crate) const MAX_DEPTH: usize = 100;

/// Count the levels of lists and objects.
pub(crate) fn depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        Value::Object(fields) => 1 + fields.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// Refuses documents that nobody could read again.
fn serialize(key: &ResourceKey, value: &Value) -> Result<String, StoreError> {
    if depth(value) > MAX_DEPTH {
        return Err(StoreError::TooLarge(key.clone()));
    }
    let document = value.to_string();
    if document.len() > MAX_SIZE {
        return Err(StoreError::TooLarge(key.clone()));
    }
    Ok(document)
}

pub(super) fn current_revision(connection: &Connection) -> Result<Revision, StoreError> {
    Ok(connection
        .prepare_cached("SELECT revision FROM state")?
        .query_row([], |row| row.get(0))?)
}

fn find(connection: &Connection, key: &ResourceKey) -> Result<Option<Object>, StoreError> {
    connection
        .prepare_cached(
            "SELECT api_group, resource, namespace, name, revision, value FROM objects
             WHERE api_group = ?1 AND resource = ?2 AND namespace = ?3 AND name = ?4",
        )?
        .query_and_then(
            params![key.group, key.resource, key.namespace, key.name],
            read_object,
        )?
        .next()
        .transpose()
}

fn find_at(
    connection: &Connection,
    key: &ResourceKey,
    expected: Option<Revision>,
) -> Result<Object, StoreError> {
    let object = find(connection, key)?.ok_or_else(|| StoreError::NotFound(key.clone()))?;
    match expected {
        Some(expected) if expected != object.revision => Err(StoreError::Conflict {
            key: key.clone(),
            expected,
            current: object.revision,
        }),
        _ => Ok(object),
    }
}

/// Turn the present objects into those that existed at the revision of the list.
fn undo_changes(
    connection: &Connection,
    selector: &Selector,
    after: (&str, &str),
    list: ObjectList,
) -> Result<ObjectList, StoreError> {
    let requested = list.revision;
    let compacted = compacted_revision(connection)?;
    let is_gone = StoreError::Compacted {
        requested,
        compacted,
    };
    if requested < compacted {
        return Err(is_gone);
    }
    let mut objects: BTreeMap<_, _> = list
        .items
        .into_iter()
        .map(|object| (object.key.clone(), object))
        .collect();
    let mut statement = connection.prepare_cached(
        "SELECT namespace, name, type, previous, previous_revision FROM events
         WHERE revision > ?1 AND api_group = ?2 AND resource = ?3
           AND (?4 IS NULL OR namespace = ?4) AND (namespace, name) > (?5, ?6)
         ORDER BY revision",
    )?;
    let mut rows = statement.query(params![
        requested,
        selector.group,
        selector.resource,
        selector.namespace,
        after.0,
        after.1
    ])?;
    let mut seen = HashSet::new();
    while let Some(row) = rows.next()? {
        let (namespace, name): (String, String) = (row.get(0)?, row.get(1)?);
        let key = ResourceKey::new(&selector.group, &selector.resource, &namespace, &name);
        // Only the first change says what was there before.
        if !seen.insert(key.clone()) {
            continue;
        }
        let kind = row.get_ref(2)?.as_str().map_err(rusqlite::Error::from)?;
        let previous: (Option<String>, Option<Revision>) = (row.get(3)?, row.get(4)?);
        match previous {
            _ if kind == EventType::Added.as_str() => {
                objects.remove(&key);
            }
            (Some(text), Some(revision)) => {
                let value = serde_json::from_str(&text)?;
                let object = Object {
                    key: key.clone(),
                    revision,
                    value,
                };
                objects.insert(key, object);
            }
            // Written by an earlier version.
            _ => return Err(is_gone),
        }
    }
    Ok(ObjectList {
        revision: requested,
        items: objects.into_values().collect(),
    })
}

/// The history starts after this revision.
pub(super) fn compacted_revision(connection: &Connection) -> Result<Revision, StoreError> {
    Ok(connection
        .prepare_cached("SELECT compacted FROM state")?
        .query_row([], |row| row.get(0))?)
}

/// Read the columns `api_group, resource, namespace, name, revision, value`.
pub(super) fn read_object(row: &Row<'_>) -> Result<Object, StoreError> {
    Ok(Object {
        key: ResourceKey {
            group: row.get(0)?,
            resource: row.get(1)?,
            namespace: row.get(2)?,
            name: row.get(3)?,
        },
        revision: row.get(4)?,
        value: serde_json::from_str(row.get_ref(5)?.as_str().map_err(rusqlite::Error::from)?)?,
    })
}

fn record(
    transaction: &Transaction<'_>,
    event_type: EventType,
    key: &ResourceKey,
    revision: Revision,
    value: &Value,
    previous: Option<&Object>,
) -> Result<(), StoreError> {
    transaction
        .prepare_cached(
            "INSERT INTO events
                 (revision, type, api_group, resource, namespace, name, value, previous,
                  previous_revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?
        .execute(params![
            revision,
            event_type.as_str(),
            key.group,
            key.resource,
            key.namespace,
            key.name,
            value.to_string(),
            previous.map(|object| object.value.to_string()),
            previous.map(|object| object.revision)
        ])?;
    Ok(())
}

/// Take the exclusive lock that protects the datastore at `path`.
pub(crate) fn lock(path: &Path) -> Result<File, StoreError> {
    let lock_path = with_suffix(path, ".lock");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(StoreError::io(&lock_path))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(StoreError::InUse(path.to_path_buf())),
        Err(TryLockError::Error(source)) => Err(StoreError::io(&lock_path)(source)),
    }
}

/// Append to the file name, as SQLite does for its `-wal` and `-shm` files.
pub(super) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Create the file if necessary. SQLite gives its companion files the same permissions.
fn create_private_file(path: &Path) -> Result<(), StoreError> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map(drop)
        .map_err(StoreError::io(path))
}

fn initialize(connection: &mut Connection, path: &Path) -> Result<(), StoreError> {
    let is_empty = fs::metadata(path).map_err(StoreError::io(path))?.len() == 0;
    if !is_empty {
        check_header(connection, path)?;
    }
    // FULL syncs the log on every commit, so committed writes survive a power failure.
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    // The file can also be empty because an earlier first start was interrupted.
    let version = schema_version(connection)?;
    if version < SCHEMA_VERSION {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        for migration in &MIGRATIONS[version as usize..] {
            transaction.execute_batch(migration)?;
        }
        transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.commit()?;
    }
    Ok(())
}

/// The schema version of a datastore, which can be newer than this program.
pub(crate) fn schema(path: &Path) -> Result<i64, StoreError> {
    // Gives a clearer error than SQLite if the file is missing.
    File::open(path).map_err(StoreError::io(path))?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags)?;
    schema_version(&connection).map_err(|error| corruption(error, path))
}

fn schema_version(connection: &Connection) -> Result<i64, StoreError> {
    Ok(connection.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

/// Reject files that belong to another application or to a newer schema version.
fn check_header(connection: &Connection, path: &Path) -> Result<(), StoreError> {
    let application_id: i64 =
        connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let found = schema_version(connection)?;
    let tables: i64 =
        connection.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
    if application_id == 0 && found == 0 && tables == 0 {
        // Interrupted between enabling the write-ahead log and creating the schema.
        return Ok(());
    }
    if application_id != APPLICATION_ID {
        return Err(StoreError::NotADatastore(path.to_path_buf()));
    }
    if !(1..=SCHEMA_VERSION).contains(&found) {
        return Err(StoreError::UnsupportedSchema {
            path: path.to_path_buf(),
            found,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(())
}

/// Check the header and the integrity of an open datastore.
pub(super) fn verify(connection: &Connection, path: &Path) -> Result<Revision, StoreError> {
    check_header(connection, path).map_err(|error| corruption(error, path))?;
    check(connection, path)?;
    current_revision(connection).map_err(|error| corruption(error, path))
}

fn check(connection: &Connection, path: &Path) -> Result<(), StoreError> {
    let detail: String = connection
        .query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))
        .map_err(|error| corruption(error.into(), path))?;
    let corrupt = |detail| StoreError::Corrupt {
        path: path.to_path_buf(),
        detail,
    };
    if detail != "ok" {
        return Err(corrupt(detail));
    }
    // SQLite does not know what the text should be.
    check_documents(connection)
        .map_err(|error| corruption(error, path))?
        .map_or(Ok(()), |name| {
            Err(corrupt(format!("the document of {name} is damaged")))
        })
}

/// Returns the name of an object that cannot be read.
fn check_documents(connection: &Connection) -> Result<Option<String>, StoreError> {
    let tables = "SELECT count(*) FROM sqlite_schema WHERE name = 'objects'";
    let tables: i64 = connection.query_row(tables, [], |row| row.get(0))?;
    if tables == 0 {
        return Ok(None);
    }
    let mut statement = connection.prepare("SELECT resource, name, value FROM objects")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let text = row.get_ref(2)?.as_str().ok();
        if !text.is_some_and(|text| serde_json::from_str::<IgnoredAny>(text).is_ok()) {
            let part = |index| row.get_ref(index).ok()?.as_str().ok().map(str::to_owned);
            let name = [part(0), part(1)].map(Option::unwrap_or_default);
            return Ok(Some(name.join(" ")));
        }
    }
    Ok(None)
}

fn is_damage(error: &rusqlite::Error) -> bool {
    match error {
        // File systems with checksums report damage as an error of the disk.
        rusqlite::Error::SqliteFailure(failure, _) => {
            matches!(
                failure.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
            ) || [ffi::SQLITE_IOERR_CORRUPTFS, ffi::SQLITE_IOERR_DATA]
                .contains(&failure.extended_code.get())
        }
        rusqlite::Error::Utf8Error(..) | rusqlite::Error::FromSqlConversionFailure(..) => true,
        _ => false,
    }
}

/// Report SQLite's corruption errors as [`StoreError::Corrupt`].
pub(super) fn corruption(error: StoreError, path: &Path) -> StoreError {
    match &error {
        StoreError::Sqlite(source)
            if is_damage(source) || matches!(source, rusqlite::Error::QueryReturnedNoRows) =>
        {
            StoreError::Corrupt {
                path: path.to_path_buf(),
                detail: source.to_string(),
            }
        }
        _ => error,
    }
}
