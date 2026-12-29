use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::store::{lock, verify, with_suffix};
use super::{Revision, StoreError};

/// Added to the revision counter by [`restore`].
///
/// Clients may have seen revisions newer than the snapshot. Skipping far ahead prevents those
/// revisions from being used again for different content.
pub const RESTORE_REVISION_GAP: Revision = 1_000_000_000;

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
    finish_restore(path)?;
    verify_file(snapshot)?;

    let partial = with_suffix(path, ".partial");
    create_empty(&partial)?;
    fs::copy(snapshot, &partial).map_err(StoreError::io(&partial))?;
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
    Ok(moved.then_some(previous))
}

fn pending(path: &Path) -> PathBuf {
    with_suffix(path, ".restore")
}

fn unused_name(path: &Path) -> Result<PathBuf, StoreError> {
    let mut number = 1;
    loop {
        let candidate = with_suffix(path, &format!(".replaced-{number}"));
        if !candidate.try_exists().map_err(StoreError::io(&candidate))? {
            return Ok(candidate);
        }
        number += 1;
    }
}

/// Check a datastore file that no process is writing to.
fn verify_file(path: &Path) -> Result<Revision, StoreError> {
    // Gives a clearer error than SQLite if the file is missing or unreadable.
    File::open(path).map_err(StoreError::io(path))?;
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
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
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(StoreError::io(path))
}

/// Rename within a directory and make the change durable.
fn rename(from: &Path, to: &Path) -> Result<(), StoreError> {
    fs::rename(from, to).map_err(StoreError::io(from))?;
    match to.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => sync(parent),
        _ => sync(Path::new(".")),
    }
}

fn move_if_exists(from: &Path, to: &Path) -> Result<bool, StoreError> {
    if !from.try_exists().map_err(StoreError::io(from))? {
        return Ok(false);
    }
    rename(from, to)?;
    Ok(true)
}

fn remove_if_exists(path: &Path) -> Result<(), StoreError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(StoreError::io(path)(error)),
        _ => Ok(()),
    }
}
