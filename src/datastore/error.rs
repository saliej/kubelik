use std::io;
use std::path::PathBuf;

use thiserror::Error;

use super::{ResourceKey, Revision};

/// Errors produced by the resource store.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{0} already exists")]
    AlreadyExists(ResourceKey),
    #[error("{0} not found")]
    NotFound(ResourceKey),
    #[error("{key} was changed: expected revision {expected}, current revision is {current}")]
    Conflict {
        key: ResourceKey,
        expected: Revision,
        current: Revision,
    },
    #[error("revision {requested} is no longer available; history starts after {compacted}")]
    Compacted {
        requested: Revision,
        compacted: Revision,
    },
    #[error("revision {requested} is in the future; current revision is {current}")]
    FutureRevision {
        requested: Revision,
        current: Revision,
    },
    #[error("{0} is too large or nested too deeply")]
    TooLarge(ResourceKey),
    #[error("datastore {0} is in use by another process")]
    InUse(PathBuf),
    #[error("datastore {path} is corrupt: {detail}")]
    Corrupt { path: PathBuf, detail: String },
    #[error("{0} is not a kubelik datastore")]
    NotADatastore(PathBuf),
    #[error(
        "datastore {path} has schema version {found}; this version of kbk supports {supported}"
    )]
    UnsupportedSchema {
        path: PathBuf,
        found: i64,
        supported: i64,
    },
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("stored document is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Somebody changed the document, or it is damaged.
    #[error("cannot decrypt {0}")]
    Undecipherable(ResourceKey),
    #[error(
        "the key for {0} is not in pki/secrets.key; restore this file, or a backup that contains it"
    )]
    MissingKey(ResourceKey),
    #[error("{path} can be accessed by other users (mode {mode:03o}); run: chmod 600 {path}")]
    KeyPermissions { path: PathBuf, mode: u32 },
    #[error("{0} does not contain usable keys; restore it from a backup")]
    InvalidKeys(PathBuf),
    #[error("cannot encrypt")]
    Encryption,
    #[error("datastore error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl StoreError {
    pub(super) fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}
