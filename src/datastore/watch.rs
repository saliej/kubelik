use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rusqlite::params;
use serde_json::Value;

use super::store::{compacted_revision, current_revision, read_object};
use super::{Object, Revision, Selector, Store, StoreError};

/// Events read from the log at once.
const BATCH_SIZE: usize = 100;

/// Kind of change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    Added,
    Modified,
    Deleted,
}

impl EventType {
    /// Name used in the Kubernetes watch protocol and in the event log.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "ADDED",
            Self::Modified => "MODIFIED",
            Self::Deleted => "DELETED",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Self::Added, Self::Modified, Self::Deleted]
            .into_iter()
            .find(|event_type| event_type.as_str() == name)
    }
}

/// One change. A deletion carries the last document and the revision of the deletion.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub event_type: EventType,
    pub object: Object,
    /// The document before the change. Missing for new objects.
    pub previous: Option<Value>,
}

/// Ordered stream of matching changes, without gaps or duplicates.
///
/// Events come from the log on demand, so a slow reader uses no extra memory. If the log is
/// compacted past its position, it gets [`StoreError::Compacted`] and must list again.
pub struct Watch {
    store: Store,
    selector: Selector,
    /// Every event up to this revision was returned, buffered, or did not match.
    position: Revision,
    buffer: VecDeque<Event>,
}

impl Watch {
    pub(super) fn new(
        store: Store,
        selector: Selector,
        after: Revision,
    ) -> Result<Self, StoreError> {
        let current = store.revision();
        if after > current {
            return Err(StoreError::FutureRevision {
                requested: after,
                current,
            });
        }
        let mut watch = Self {
            store,
            selector,
            position: after,
            buffer: VecDeque::new(),
        };
        // Reports a compacted start position immediately.
        watch.fill()?;
        Ok(watch)
    }

    /// Return the next event, waiting up to `timeout`. `None` means that nothing happened.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Event>, StoreError> {
        let started = Instant::now();
        loop {
            if self.buffer.is_empty() {
                self.fill()?;
            }
            if let Some(event) = self.buffer.pop_front() {
                return Ok(Some(event));
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Ok(None);
            }
            self.store.wait_past(self.position, remaining);
        }
    }

    /// Once [`next`](Self::next) returned `None`, everything up to this revision was handled.
    pub fn position(&self) -> Revision {
        self.position
    }

    /// Read the next batch and advance the position.
    fn fill(&mut self) -> Result<(), StoreError> {
        // The connection stays locked, so all three reads see the same state.
        let connection = self.store.connection();
        let compacted = compacted_revision(&connection)?;
        if self.position < compacted {
            return Err(StoreError::Compacted {
                requested: self.position,
                compacted,
            });
        }
        let head = current_revision(&connection)?;
        let events = connection
            .prepare_cached(
                "SELECT api_group, resource, namespace, name, revision, value, type, previous
                 FROM events
                 WHERE revision > ?1 AND api_group = ?2 AND resource = ?3
                   AND (?4 IS NULL OR namespace = ?4)
                 ORDER BY revision LIMIT ?5",
            )?
            .query_and_then(
                params![
                    self.position,
                    self.selector.group,
                    self.selector.resource,
                    self.selector.namespace,
                    BATCH_SIZE as i64
                ],
                |row| {
                    let keys = &self.store.inner.keys;
                    let object = read_object(row, keys)?;
                    let name: String = row.get(6)?;
                    let previous = row
                        .get::<_, Option<String>>(7)?
                        .map(|text| -> Result<_, StoreError> {
                            Ok(serde_json::from_str(&keys.open(&object.key, &text)?)?)
                        })
                        .transpose()?;
                    Ok(Event {
                        event_type: EventType::parse(&name).ok_or_else(|| {
                            rusqlite::Error::InvalidColumnType(6, name, rusqlite::types::Type::Text)
                        })?,
                        object,
                        previous,
                    })
                },
            )?
            .collect::<Result<VecDeque<_>, StoreError>>()?;
        self.position = match events.back() {
            Some(last) if events.len() == BATCH_SIZE => last.object.revision,
            _ => head,
        };
        self.buffer = events;
        Ok(())
    }
}
