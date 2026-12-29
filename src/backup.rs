//! `knx backup` and `knx restore`: the state of the cluster in one file.
//!
//! A backup is a tar archive with the datastore, the certificates and keys, and a description. The
//! files of volumes are not part of it.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use tar::{Archive, Builder, EntryType, Header};
use thiserror::Error;
use time::OffsetDateTime;

use crate::api::document::format_time;
use crate::datastore::{self, Revision, StoreError};
use crate::files;
use crate::pki::{self, PkiError};
use crate::{KUBERNETES_VERSION, VERSION};

const FORMAT: u32 = 1;
const DESCRIPTION: &str = "metadata.json";
const DATABASE: &str = "konex.db";
const PKI: &str = "pki";
const SQLITE: &[u8] = b"SQLite format 3\0";
/// The description and each key are much smaller.
const MAX_SMALL: u64 = 1024 * 1024;

#[derive(Debug, Error)]
pub enum BackupError {
    #[error("{0} does not contain the state of Konex; --mode and --data-dir select another one")]
    NoData(PathBuf),
    #[error("{0} already exists")]
    Exists(PathBuf),
    #[error("{path} is not a backup of Konex: {reason}")]
    NotABackup { path: PathBuf, reason: String },
    #[error("the server uses {0}; stop it first")]
    Running(PathBuf),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Pki(#[from] PkiError),
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> BackupError {
    let path = path.to_path_buf();
    move |source| BackupError::Io { path, source }
}

/// What a backup contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Description {
    format_version: u32,
    pub konex_version: String,
    pub kubernetes_version: String,
    pub created_at: String,
    pub revision: Revision,
}

/// What a restore replaced.
#[derive(Debug)]
pub struct Restored {
    /// Snapshots have no description.
    pub description: Option<Description>,
    /// Where the previous state is now.
    pub previous: Vec<PathBuf>,
}

/// Write a backup of the data directory to `destination`, which can be a directory, or to the
/// standard output if it is `-`. The server can run meanwhile. Returns the path of the file.
pub fn create(
    data_dir: &Path,
    destination: &Path,
    now: OffsetDateTime,
) -> Result<Option<PathBuf>, BackupError> {
    let database = data_dir.join(DATABASE);
    if !database.exists() {
        return Err(BackupError::NoData(data_dir.to_path_buf()));
    }
    let to_output = destination == Path::new("-");
    let destination = if destination.is_dir() {
        destination.join(format!("konex-{}.tar", datastore::file_time(now)))
    } else {
        destination.to_path_buf()
    };
    if !to_output && destination.exists() {
        return Err(BackupError::Exists(destination));
    }

    // The next backup or reset removes the copy if this one is interrupted.
    let directory = data_dir.join("snapshots");
    create_directory(&directory)?;
    let copy = directory.join("backup");
    let _lock = datastore::lock(&copy)?;
    for name in ["backup", "backup.partial", "backup.partial-journal"] {
        datastore::remove_if_exists(&directory.join(name))?;
    }
    let revision = datastore::copy(&database, &copy)?;
    let description = Description {
        format_version: FORMAT,
        konex_version: VERSION.to_owned(),
        kubernetes_version: KUBERNETES_VERSION.to_owned(),
        created_at: format_time(now),
        revision,
    };
    let result = if to_output {
        write_archive(io::stdout().lock(), data_dir, &copy, &description, now)
            .and_then(|mut output| output.flush().map_err(io_error(&destination)))
            .map(|()| None)
    } else {
        write_file(&destination, data_dir, &copy, &description, now).map(|()| Some(destination))
    };
    datastore::remove_if_exists(&copy)?;
    result
}

fn write_file(
    destination: &Path,
    data_dir: &Path,
    database: &Path,
    description: &Description,
    now: OffsetDateTime,
) -> Result<(), BackupError> {
    let mut partial = destination.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    datastore::remove_if_exists(&partial)?;
    // It contains private keys.
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)
        .map_err(io_error(&partial))?;
    let result = write_archive(file, data_dir, database, description, now)
        .and_then(|file| file.sync_all().map_err(io_error(&partial)))
        .and_then(|()| files::rename(&partial, destination).map_err(io_error(destination)));
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

fn write_archive<W: Write>(
    output: W,
    data_dir: &Path,
    database: &Path,
    description: &Description,
    now: OffsetDateTime,
) -> Result<W, BackupError> {
    let mut archive = Builder::new(output);
    let mut add = |name: &Path, size: u64, contents: &mut dyn Read| {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_mode(0o600);
        header.set_mtime(now.unix_timestamp().try_into().unwrap_or(0));
        header.set_size(size);
        archive.append_data(&mut header, name, contents)
    };
    let mut text = serde_json::to_vec_pretty(description).map_err(|error| BackupError::Io {
        path: DESCRIPTION.into(),
        source: error.into(),
    })?;
    text.push(b'\n');
    add(Path::new(DESCRIPTION), text.len() as u64, &mut &text[..]).map_err(io_error(database))?;
    let directory = data_dir.join(PKI);
    for path in pki::files(&directory).map_err(io_error(&directory))? {
        // Renewing a certificate can replace the file at any time.
        let contents = fs::read(&path).map_err(io_error(&path))?;
        let name = Path::new(PKI).join(path.file_name().unwrap_or_default());
        add(&name, contents.len() as u64, &mut &contents[..]).map_err(io_error(&path))?;
    }
    let mut file = File::open(database).map_err(io_error(database))?;
    let size = file.metadata().map_err(io_error(database))?.len();
    add(Path::new(DATABASE), size, &mut file).map_err(io_error(database))?;
    archive.into_inner().map_err(io_error(database))
}

/// Replace the state in the data directory with that of a backup, or only the datastore with a
/// snapshot. The server must not run. The previous state is kept.
pub fn restore(
    data_dir: &Path,
    source: &Path,
    now: OffsetDateTime,
) -> Result<Restored, BackupError> {
    let mut start = Vec::new();
    File::open(source)
        .and_then(|file| file.take(SQLITE.len() as u64).read_to_end(&mut start))
        .map_err(io_error(source))?;
    create_directory(data_dir)?;
    let database = data_dir.join(DATABASE);
    let _lock = datastore::lock(&database).map_err(|error| match error {
        StoreError::InUse(_) => BackupError::Running(data_dir.to_path_buf()),
        error => error.into(),
    })?;
    if start == SQLITE {
        let previous = datastore::replace(source, &database)?;
        return Ok(Restored {
            description: None,
            previous: previous.into_iter().collect(),
        });
    }

    let staging = data_dir.join("restore.partial");
    files::remove_tree(&staging).map_err(io_error(&staging))?;
    create_directory(&staging)?;
    let result = restore_archive(data_dir, source, &staging, now);
    let cleaned = files::remove_tree(&staging).map_err(io_error(&staging));
    let restored = result?;
    cleaned?;
    Ok(restored)
}

fn restore_archive(
    data_dir: &Path,
    source: &Path,
    staging: &Path,
    now: OffsetDateTime,
) -> Result<Restored, BackupError> {
    // Everything is checked before something changes.
    let description = unpack(source, staging)?;
    let new_database = staging.join(DATABASE);
    datastore::verify_file(&new_database)?;
    let new_pki = staging.join(PKI);
    pki::check(&new_pki, now)?;

    let mut previous = Vec::new();
    let pki = data_dir.join(PKI);
    // The directory must not be missing at any time, because a server would then create a new
    // certificate authority.
    match renameat_with(CWD, &new_pki, CWD, &pki, RenameFlags::EXCHANGE) {
        Ok(()) => {
            previous.push(datastore::set_aside(&new_pki, &pki)?);
        }
        Err(Errno::NOENT) => files::rename(&new_pki, &pki).map_err(io_error(&pki))?,
        // Not every file system can exchange names.
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            previous.push(datastore::set_aside(&pki, &pki)?);
            files::rename(&new_pki, &pki).map_err(io_error(&pki))?;
        }
        Err(error) => return Err(io_error(&pki)(error.into())),
    }
    files::sync(data_dir).map_err(io_error(data_dir))?;
    previous.extend(datastore::replace(&new_database, &data_dir.join(DATABASE))?);
    Ok(Restored {
        description: Some(description),
        previous,
    })
}

/// Unpack the parts of a backup, and nothing else.
fn unpack(source: &Path, staging: &Path) -> Result<Description, BackupError> {
    let refuse = |reason: String| BackupError::NotABackup {
        path: source.to_path_buf(),
        reason,
    };
    let broken = |error: io::Error| refuse(error.to_string());
    create_directory(&staging.join(PKI))?;
    let mut archive = Archive::new(File::open(source).map_err(io_error(source))?);
    let mut description = None;
    let mut has_database = false;
    for entry in archive.entries().map_err(broken)? {
        let mut entry = entry.map_err(broken)?;
        let name = entry.path().map_err(broken)?.into_owned();
        let parts: Vec<_> = name.components().collect();
        let is_small = match &*parts {
            _ if entry.header().entry_type() != EntryType::Regular => None,
            [Component::Normal(name)] if *name == DATABASE => Some(false),
            [Component::Normal(name)] if *name == DESCRIPTION => Some(true),
            [Component::Normal(directory), Component::Normal(_)] if *directory == PKI => Some(true),
            _ => None,
        };
        let Some(is_small) = is_small else {
            return Err(refuse(format!("it contains {}", name.display())));
        };
        if is_small && entry.size() > MAX_SMALL {
            return Err(refuse(format!("{} is too large", name.display())));
        }
        if name == Path::new(DESCRIPTION) {
            let value: Description =
                serde_json::from_reader(&mut entry).map_err(|error| refuse(error.to_string()))?;
            if value.format_version != FORMAT {
                let version = value.format_version;
                return Err(refuse(format!("its format {version} is not supported")));
            }
            description = Some(value);
            continue;
        }
        has_database |= !is_small;
        let path = staging.join(&name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(io_error(&path))?;
        io::copy(&mut entry, &mut file).map_err(io_error(&path))?;
        file.sync_all().map_err(io_error(&path))?;
    }
    if !has_database {
        return Err(refuse(format!("{DATABASE} is missing")));
    }
    let pki = staging.join(PKI);
    files::sync(&pki).map_err(io_error(&pki))?;
    description.ok_or_else(|| refuse(format!("{DESCRIPTION} is missing")))
}

fn create_directory(path: &Path) -> Result<(), BackupError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(io_error(path))
}
