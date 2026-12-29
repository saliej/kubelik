use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::store::{corruption, lock, verify, with_suffix};
use super::{Revision, StoreError};
use crate::files;

/// Added to the revision counter by [`restore`].
///
/// Clients may have seen revisions newer than the snapshot. Skipping far ahead prevents those
/// revisions from being used again for different content.
pub const RESTORE_REVISION_GAP: Revision = 1_000_000_000;
/// How many replaced files stay. Without a limit, repeated damage would fill the disk.
const KEEP_REPLACED: u32 = 3;

/// Like [`super::Store::snapshot`], for a datastore that another process may have open.
pub(crate) fn copy(source: &Path, destination: &Path) -> Result<Revision, StoreError> {
    match lock(source) {
        // Nobody else completes an interrupted restore now.
        Ok(_lock) => {
            finish_restore(source)?;
            create(source, destination)
        }
        Err(StoreError::InUse(_)) => create(source, destination),
        Err(error) => Err(error),
    }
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
    create_empty(&partial)?;

    // A separate connection reads one consistent state without blocking the store.
    let connection = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.execute("VACUUM INTO ?1", [path_text(&partial)?])?;
    drop(connection);

    sync(&partial)?;
    let revision = verify_file(&partial)?;
    rename(&partial, destination)?;
    Ok(revision)
}

/// Replace the datastore at `path` with a snapshot. The datastore must not be open.
///
/// The previous files are kept: returns their location, or `None` if there were none. Existing
/// watches and lists become invalid, so clients have to list again. If the process stops during
/// the restore, the datastore is either unchanged or the next open completes the restore.
pub fn restore(snapshot: &Path, path: &Path) -> Result<Option<PathBuf>, StoreError> {
    let _lock = lock(path)?;
    replace(snapshot, path)
}

/// Like [`restore`]. The caller must hold the lock.
pub(crate) fn replace(snapshot: &Path, path: &Path) -> Result<Option<PathBuf>, StoreError> {
    finish_restore(path)?;
    verify_file(snapshot)?;

    let partial = with_suffix(path, ".partial");
    create_empty(&partial)?;
    fs::copy(snapshot, &partial).map_err(StoreError::io(&partial))?;
    // The copy also has the permissions of the snapshot.
    fs::set_permissions(&partial, fs::Permissions::from_mode(0o600))
        .map_err(StoreError::io(&partial))?;
    let connection = Connection::open_with_flags(&partial, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    connection.execute_batch(&format!(
        "BEGIN;
         UPDATE state SET revision = revision + {RESTORE_REVISION_GAP};
         UPDATE state SET compacted = revision;
         DELETE FROM events;
         COMMIT;"
    ))?;
    drop(connection);
    sync(&partial)?;
    verify_file(&partial)?;

    // From this rename on, the restore is completed even after a crash.
    rename(&partial, &pending(path))?;
    finish_restore(path)
}

/// Complete a restore whose verified copy is in place. The caller must hold the lock.
pub(super) fn finish_restore(path: &Path) -> Result<Option<PathBuf>, StoreError> {
    let pending = pending(path);
    if !pending.try_exists().map_err(StoreError::io(&pending))? {
        return Ok(None);
    }
    let previous = unused_name(path)?;
    // The log moves first. If this is interrupted, the main file is still there, so the next
    // attempt picks the same name and the two files stay together.
    move_if_exists(&with_suffix(path, "-wal"), &with_suffix(&previous, "-wal"))?;
    remove_if_exists(&with_suffix(path, "-shm"))?;
    let moved = move_if_exists(path, &previous)?;
    rename(&pending, path)?;
    remove_replaced(path)?;
    Ok(moved.then_some(previous))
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
pub(crate) fn set_aside(from: &Path, path: &Path) -> Result<PathBuf, StoreError> {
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
            remove_if_exists(&with_suffix(&path, "-wal"))?;
            remove_if_exists(&path)?;
        }
    }
    Ok(())
}

/// Check a datastore file that no process is writing to.
pub(crate) fn verify_file(path: &Path) -> Result<Revision, StoreError> {
    // Gives a clearer error than SQLite if the file is missing or unreadable.
    File::open(path).map_err(StoreError::io(path))?;
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| corruption(error.into(), path))?;
    verify(&connection, path)
}

fn path_text(path: &Path) -> Result<&str, StoreError> {
    path.to_str().ok_or_else(|| {
        StoreError::io(path)(io::Error::new(
            ErrorKind::InvalidInput,
            "path is not valid UTF-8",
        ))
    })
}

/// Create an empty private file, replacing leftovers of an interrupted attempt.
fn create_empty(path: &Path) -> Result<(), StoreError> {
    remove_if_exists(path)?;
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
