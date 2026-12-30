use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::keyring::Keyring;
use super::store::{corruption, current_revision, lock, verify, with_suffix};
use super::{Revision, StoreError};
use crate::files;

/// Added to the revision counter by [`restore`].
///
/// Clients may have seen revisions newer than the snapshot. Skipping far ahead prevents those
/// revisions from being used again for different content.
pub const RESTORE_REVISION_GAP: Revision = 1_000_000_000;
/// What stays free on the disk after a copy, for the changes of the running server.
const RESERVE: u64 = 64 * 1024 * 1024;
/// The directory with the keys, next to the datastore. A restore can replace both together.
const KEYS: &str = "pki";
/// How many replaced files stay. Without a limit, repeated damage would fill the disk.
const KEEP_REPLACED: u32 = 3;

/// Like [`super::Store::snapshot`], for a datastore that another process may have open.
pub(crate) fn copy(source: &Path, destination: &Path) -> Result<Revision, StoreError> {
    match lock(source) {
        // Nobody else completes an interrupted restore now. The server can start during the copy.
        Ok(lock) => {
            finish_restore(source)?;
            drop(lock);
        }
        Err(StoreError::InUse(_)) => {}
        Err(error) => return Err(error),
    }
    create(source, destination)
}

/// Write a verified copy of the datastore at `source` to `destination`.
pub(super) fn create(source: &Path, destination: &Path) -> Result<Revision, StoreError> {
    if destination
        .try_exists()
        .map_err(StoreError::io(destination))?
    {
        return Err(StoreError::io(destination)(ErrorKind::AlreadyExists.into()));
    }
    let partial = with_suffix(destination, ".partial");
    let result = (|| {
        copy_state(source, &partial)?;
        sync(&partial)?;
        // Copies can come from somewhere without keys.
        let keys = Keyring::load(&keys_of(source).0).ok().flatten();
        let revision = verify_file(&partial, keys.as_ref())?;
        rename(&partial, destination)?;
        Ok(revision)
    })();
    if result.is_err() {
        // It could take the last space on the disk.
        let _ = remove_database(&partial);
    }
    result
}

/// Copy a datastore, including changes that are only in its log.
fn copy_state(source: &Path, destination: &Path) -> Result<(), StoreError> {
    remove_database(destination)?;
    check_space(source, destination)?;
    create_private(destination)?;
    // A separate connection reads one consistent state without blocking the store.
    let connection = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection
        .execute("VACUUM INTO ?1", [path_text(destination)?])
        .map_err(|error| corruption(error.into(), source))?;
    Ok(())
}

/// Refuse a copy that would fill the disk.
fn check_space(source: &Path, destination: &Path) -> Result<(), StoreError> {
    let log = fs::metadata(with_suffix(source, "-wal")).map_or(0, |log| log.len());
    let size = fs::metadata(source).map_err(StoreError::io(source))?.len() + log;
    let directory = destination.parent().unwrap_or(Path::new("/"));
    let disk =
        rustix::fs::statvfs(directory).map_err(|error| StoreError::io(directory)(error.into()))?;
    if disk.f_bavail * disk.f_frsize < size + RESERVE {
        let error = io::Error::new(
            ErrorKind::StorageFull,
            format!("a copy needs {} MiB of free space", (size + RESERVE) >> 20),
        );
        return Err(StoreError::io(directory)(error));
    }
    Ok(())
}

/// Replace the datastore at `path` with a snapshot. The datastore must not be open.
///
/// The previous files are kept: returns their location, or `None` if there were none. Existing
/// watches and lists become invalid, so clients have to list again. If the process stops during
/// the restore, the datastore is either unchanged or the next open completes the restore.
pub fn restore(snapshot: &Path, path: &Path) -> Result<Option<PathBuf>, StoreError> {
    let _lock = lock(path)?;
    Ok(replace(snapshot, path, None, 0)?.pop())
}

/// Like [`restore`], and also replace the directory with the keys if there are new ones, which must
/// be on the same file system. Either both change or nothing, even if this is interrupted. The
/// caller must hold the lock.
///
/// Revisions continue after `highest` and after those of the present datastore.
pub(crate) fn replace(
    snapshot: &Path,
    path: &Path,
    keys: Option<&Path>,
    highest: Revision,
) -> Result<Vec<PathBuf>, StoreError> {
    finish_restore(path)?;
    let directory = keys.map_or_else(|| keys_of(path).0, Path::to_path_buf);
    let ring = Keyring::load(&directory)?.unwrap_or_default();
    verify_file(snapshot, Some(&ring))?;
    let partial = with_suffix(path, ".partial");
    let present = revision_of(path).unwrap_or(0);
    if let Err(error) = prepare(snapshot, &partial, highest.max(present)) {
        let _ = remove_database(&partial);
        return Err(error);
    }

    let (_, pending_keys) = keys_of(path);
    // Without the datastore, these belong to a restore that never happened.
    remove_directory(&pending_keys)?;
    if let Some(keys) = keys {
        rename(keys, &pending_keys)?;
    }
    // From this rename on, the restore is completed even after a crash.
    rename(&partial, &pending(path))?;
    finish_restore(path)
}

/// Write a copy of a snapshot whose revisions continue after all that clients can know.
fn prepare(snapshot: &Path, partial: &Path, highest: Revision) -> Result<(), StoreError> {
    copy_state(snapshot, partial)?;
    let connection = Connection::open_with_flags(partial, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    connection.execute_batch(&format!(
        "BEGIN;
         UPDATE state SET revision = max(revision, {highest}) + {RESTORE_REVISION_GAP};
         UPDATE state SET compacted = revision;
         DELETE FROM events;
         COMMIT;"
    ))?;
    drop(connection);
    sync(partial)?;
    verify_file(partial, None).map(drop)
}

/// The revision of a datastore that can be damaged.
fn revision_of(path: &Path) -> Option<Revision> {
    if !path.exists() {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags).ok()?;
    current_revision(&connection).ok()
}

/// The directory with the keys, and where new ones wait for the end of a restore.
pub(super) fn keys_of(path: &Path) -> (PathBuf, PathBuf) {
    let keys = path.with_file_name(KEYS);
    let pending = with_suffix(&keys, ".restore");
    (keys, pending)
}

/// Complete a restore whose verified copy is in place. Returns where the previous files are, with the
/// datastore at the end. The caller must hold the lock.
pub(super) fn finish_restore(path: &Path) -> Result<Vec<PathBuf>, StoreError> {
    let pending = pending(path);
    if !pending.try_exists().map_err(StoreError::io(&pending))? {
        finish_rotation(path)?;
        return Ok(Vec::new());
    }
    let mut all_previous = Vec::new();
    // The datastore comes last, because it marks an incomplete restore.
    let (keys, pending_keys) = keys_of(path);
    if pending_keys
        .try_exists()
        .map_err(StoreError::io(&pending_keys))?
    {
        if keys.try_exists().map_err(StoreError::io(&keys))? {
            all_previous.push(set_aside(&keys, &keys)?);
        }
        rename(&pending_keys, &keys)?;
    }
    let previous = unused_name(path)?;
    // The log moves first. If this is interrupted, the main file is still there, so the next
    // attempt picks the same name and the two files stay together.
    move_if_exists(&with_suffix(path, "-wal"), &with_suffix(&previous, "-wal"))?;
    remove_if_exists(&with_suffix(path, "-shm"))?;
    let moved = move_if_exists(path, &previous)?;
    rename(&pending, path)?;
    remove_replaced(path)?;
    all_previous.extend(moved.then_some(previous));
    Ok(all_previous)
}

/// Replace the directory with the keys, so that the server creates new ones. The keys of Secrets are
/// in both, because snapshots still need the present one. Returns where the previous directory is.
/// The caller must hold the lock.
pub(crate) fn rotate_keys(path: &Path) -> Result<PathBuf, StoreError> {
    finish_restore(path)?;
    if is_lost(path)? {
        // The keys belong to a datastore that has to come back first.
        return Err(StoreError::io(path)(ErrorKind::NotFound.into()));
    }
    let (keys, pending_keys) = keys_of(path);
    let mut ring = Keyring::load(&keys)?.unwrap_or_default();
    ring.rotate()?;
    remove_directory(&pending_keys)?;
    ring.save(&pending_keys)?;
    let previous = set_aside(&keys, &keys)?;
    finish_rotation(path)?;
    Ok(previous)
}

/// Complete [`rotate_keys`]. Without the keys, nobody could read the Secrets.
fn finish_rotation(path: &Path) -> Result<(), StoreError> {
    let (keys, pending_keys) = keys_of(path);
    let exists = |path: &Path| path.try_exists().map_err(StoreError::io(path));
    // Without a datastore, they belong to a restore that never happened.
    if exists(path)? && !exists(&keys)? && exists(&pending_keys)? {
        rename(&pending_keys, &keys)?;
    }
    Ok(())
}

/// Whether the datastore does not exist or has no content, and no restore is about to change that.
pub(super) fn is_lost(path: &Path) -> Result<bool, StoreError> {
    let pending = pending(path);
    if pending.try_exists().map_err(StoreError::io(&pending))? {
        return Ok(false);
    }
    match fs::metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        result => Ok(result.map_err(StoreError::io(path))?.len() == 0),
    }
}

fn pending(path: &Path) -> PathBuf {
    with_suffix(path, ".restore")
}

/// Move a file or directory away from `path`. Returns its new location.
fn set_aside(from: &Path, path: &Path) -> Result<PathBuf, StoreError> {
    let name = unused_name(path)?;
    rename(from, &name)?;
    remove_replaced(path)?;
    Ok(name)
}

/// The numbers of the replaced files that exist.
fn replaced(path: &Path) -> Result<Vec<u32>, StoreError> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(Vec::new());
    };
    let prefix = format!("{}.replaced-", name.to_string_lossy());
    let entries = fs::read_dir(parent).map_err(StoreError::io(parent))?;
    let numbers = entries.filter_map(|entry| {
        let entry = entry.ok()?.file_name();
        entry.to_str()?.strip_prefix(&prefix)?.parse().ok()
    });
    Ok(numbers.collect())
}

fn numbered(path: &Path, number: u32) -> PathBuf {
    with_suffix(path, &format!(".replaced-{number}"))
}

/// Higher numbers are always newer.
fn unused_name(path: &Path) -> Result<PathBuf, StoreError> {
    let last = replaced(path)?.into_iter().max().unwrap_or(0);
    Ok(numbered(path, last + 1))
}

/// Delete all but the newest replaced files.
fn remove_replaced(path: &Path) -> Result<(), StoreError> {
    let mut numbers = replaced(path)?;
    numbers.sort_unstable();
    let old = numbers.len().saturating_sub(KEEP_REPLACED as usize);
    for number in &numbers[..old] {
        let path = numbered(path, *number);
        if path.is_dir() {
            files::remove_tree(&path).map_err(StoreError::io(&path))?;
        } else {
            remove_database(&path)?;
        }
    }
    Ok(())
}

/// Check a datastore file that no process is writing to.
///
/// Secrets are only decrypted if there are keys.
pub(crate) fn verify_file(path: &Path, keys: Option<&Keyring>) -> Result<Revision, StoreError> {
    // Gives a clearer error than SQLite if the file is missing or unreadable.
    File::open(path).map_err(StoreError::io(path))?;
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| corruption(error.into(), path))?;
    verify(&connection, path, keys)
}

fn path_text(path: &Path) -> Result<&str, StoreError> {
    path.to_str().ok_or_else(|| {
        StoreError::io(path)(io::Error::new(
            ErrorKind::InvalidInput,
            "path is not valid UTF-8",
        ))
    })
}

/// Remove a datastore with everything that SQLite would combine with a new file of this name.
pub(crate) fn remove_database(path: &Path) -> Result<(), StoreError> {
    for suffix in ["-journal", "-wal", "-shm"] {
        remove_if_exists(&with_suffix(path, suffix))?;
    }
    remove_if_exists(path)
}

fn remove_directory(path: &Path) -> Result<(), StoreError> {
    files::remove_tree(path).map_err(StoreError::io(path))
}

fn create_private(path: &Path) -> Result<(), StoreError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map(drop)
        .map_err(StoreError::io(path))
}

fn sync(path: &Path) -> Result<(), StoreError> {
    files::sync(path).map_err(StoreError::io(path))
}

fn rename(from: &Path, to: &Path) -> Result<(), StoreError> {
    files::rename(from, to).map_err(StoreError::io(from))
}

fn move_if_exists(from: &Path, to: &Path) -> Result<bool, StoreError> {
    if !from.try_exists().map_err(StoreError::io(from))? {
        return Ok(false);
    }
    rename(from, to)?;
    Ok(true)
}

pub(crate) fn remove_if_exists(path: &Path) -> Result<(), StoreError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(StoreError::io(path)(error)),
        _ => Ok(()),
    }
}
