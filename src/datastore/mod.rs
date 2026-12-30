//! Embedded, revisioned resource store on SQLite.
//!
//! The store keeps Kubernetes objects as JSON documents. Every write gets a new revision from a
//! single counter and is recorded in an event log, which watches read from. The store does not
//! interpret documents: the API layer handles `metadata`, defaulting, and validation.
//!
//! All calls block. Async code must run them on a blocking thread.

mod error;
mod keyring;
mod rolling;
mod snapshot;
mod store;
mod watch;

pub use error::StoreError;
pub(crate) use keyring::Keyring;
pub(crate) use rolling::{Recovery, Snapshots, file_time, open};
pub use snapshot::{RESTORE_REVISION_GAP, restore};
pub(crate) use snapshot::{copy, remove_database, remove_if_exists, replace, rotate_keys};
pub(crate) use store::{MAX_DEPTH, MAX_SIZE, SCHEMA_VERSION, depth, lock, schema};
pub use store::{Object, ObjectList, ResourceKey, Selector, Store};
pub use watch::{Event, EventType, Watch};

/// Position in the store's history. Later writes have higher revisions.
pub type Revision = i64;
