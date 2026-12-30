//! The audit log: who did what through the API, in the format of Kubernetes (`audit.k8s.io/v1`).
//!
//! Each line is one event. The contents of objects are never part of it.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;
use tracing::error;

use crate::files;

/// The directory in the data directory.
pub(crate) const DIRECTORY: &str = "audit";
const FILE: &str = "audit.log";
/// A full file gets a number, and a new one starts.
const MAX_SIZE: u64 = 20 * 1024 * 1024;
const KEEP: u32 = 4;
/// The longest value of an annotation, as in upstream.
const MAX_VALUE: usize = 10 * 1024;

/// The number of different warnings that a client gets.
const MAX_WARNINGS: usize = 50;

/// What the API says about one request in the audit log, and warnings for the client. For requests
/// inside the server, this does nothing.
#[derive(Debug, Clone, Default)]
pub(crate) struct Notes(Option<Arc<Mutex<Content>>>);

#[derive(Debug, Default)]
struct Content {
    /// The name that a new object got.
    name: String,
    annotations: BTreeMap<String, String>,
    warnings: Vec<String>,
    is_logged: bool,
}

impl Notes {
    pub(crate) fn new(is_logged: bool) -> Self {
        let content = Content {
            is_logged,
            ..Content::default()
        };
        Self(Some(Arc::new(Mutex::new(content))))
    }

    /// Whether they get into an audit log.
    pub(crate) fn is_used(&self) -> bool {
        self.content().is_some_and(|content| content.is_logged)
    }

    fn content(&self) -> Option<MutexGuard<'_, Content>> {
        let content = self.0.as_ref()?;
        Some(content.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Set the value of an annotation.
    pub(crate) fn annotate(&self, key: impl Into<String>, value: impl Into<String>) {
        if let Some(mut content) = self.content().filter(|content| content.is_logged) {
            let mut value = value.into();
            value.truncate(value.floor_char_boundary(MAX_VALUE));
            content.annotations.insert(key.into(), value);
        }
    }

    /// Add a value to an annotation unless it has it.
    pub(crate) fn append(&self, key: String, value: &str) {
        let present = self
            .content()
            .and_then(|content| content.annotations.get(&key).cloned());
        match present {
            Some(present) if present.split(", ").any(|part| part == value) => {}
            Some(present) => self.annotate(key, format!("{present}, {value}")),
            None => self.annotate(key, value),
        }
    }

    pub(crate) fn set_name(&self, name: &str) {
        if let Some(mut content) = self.content() {
            name.clone_into(&mut content.name);
        }
    }

    /// Tell the client something, unless it knows this already.
    pub(crate) fn warn(&self, warnings: Vec<String>) {
        if let Some(mut content) = self.content() {
            for warning in warnings {
                if content.warnings.len() < MAX_WARNINGS && !content.warnings.contains(&warning) {
                    content.warnings.push(warning);
                }
            }
        }
    }

    pub(crate) fn take_warnings(&self) -> Vec<String> {
        let content = self.content();
        content.map_or_else(Vec::new, |mut content| {
            std::mem::take(&mut content.warnings)
        })
    }

    /// The name of a new object, and the annotations.
    pub(crate) fn take(&self) -> (String, BTreeMap<String, String>) {
        self.content().map_or_else(Default::default, |mut content| {
            let name = std::mem::take(&mut content.name);
            (name, std::mem::take(&mut content.annotations))
        })
    }
}

/// A file that starts again when it is full.
pub(crate) struct Log {
    path: PathBuf,
    max_size: u64,
    output: Mutex<Output>,
}

struct Output {
    file: Option<File>,
    size: u64,
    /// Whether the last event could be written.
    is_working: bool,
}

impl Log {
    pub(crate) fn open(data_dir: &Path) -> io::Result<Self> {
        Self::with_size(data_dir, MAX_SIZE)
    }

    fn with_size(data_dir: &Path, max_size: u64) -> io::Result<Self> {
        let directory = data_dir.join(DIRECTORY);
        files::create_private_directory(&directory)?;
        let path = directory.join(FILE);
        let (file, size) = open(&path)?;
        Ok(Self {
            path,
            max_size,
            output: Mutex::new(Output {
                file: Some(file),
                size,
                is_working: true,
            }),
        })
    }

    /// Append an event. Problems do not stop the API, but are in the log of the server.
    pub(crate) fn write(&self, event: &Value) {
        let line = format!("{event}\n");
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        let result = self.append(&mut output, line.as_bytes());
        if let Err(error) = &result
            && output.is_working
        {
            error!(
                "cannot write the audit log {}: {error}",
                self.path.display()
            );
        }
        output.is_working = result.is_ok();
    }

    fn append(&self, output: &mut Output, line: &[u8]) -> io::Result<()> {
        if output.size > 0 && output.size + line.len() as u64 > self.max_size {
            output.file = None;
            self.rotate()?;
        }
        let file = match &mut output.file {
            Some(file) => file,
            None => {
                let (file, size) = open(&self.path)?;
                output.size = size;
                output.file.insert(file)
            }
        };
        let result = file.write_all(line);
        // A part of the line can be there.
        output.size = file
            .metadata()
            .map_or(output.size, |metadata| metadata.len());
        result
    }

    fn rotate(&self) -> io::Result<()> {
        let numbered = |number: u32| self.path.with_file_name(format!("{FILE}.{number}"));
        for number in (0..KEEP).rev() {
            let from = match number {
                0 => self.path.clone(),
                _ => numbered(number),
            };
            match fs::rename(from, numbered(number + 1)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
}

fn open(path: &Path) -> io::Result<(File, u64)> {
    let mut options = OpenOptions::new();
    let file = options.create(true).append(true).mode(0o600).open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn old_files_are_deleted() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let log = Log::with_size(directory.path(), 100).expect("open");
        // Two events fit into a file.
        let event = |number: u32| json!({"number": number, "text": "a".repeat(20)});
        for number in 0..5 {
            log.write(&event(number));
        }
        drop(log);
        let log = Log::with_size(directory.path(), 100).expect("open again");
        for number in 5..20 {
            log.write(&event(number));
        }
        let read = |name: &str| -> Vec<u64> {
            let text = fs::read_to_string(directory.path().join(DIRECTORY).join(name));
            let text = text.unwrap_or_default();
            let events = text.lines().map(serde_json::from_str::<Value>);
            let events = events.map(|event| event.expect("event")["number"].as_u64());
            events.flatten().collect()
        };
        assert_eq!(read("audit.log"), [18, 19]);
        assert_eq!(read("audit.log.1"), [16, 17]);
        assert_eq!(read("audit.log.4"), [10, 11]);
        assert_eq!(read("audit.log.5"), [0; 0]);
    }

    #[test]
    fn notes_have_limits() {
        let notes = Notes::new(true);
        notes.annotate("long", "\u{e4}".repeat(MAX_VALUE));
        for value in ["a", "b", "a"] {
            notes.append("list".to_owned(), value);
        }
        notes.set_name("web");
        let (name, annotations) = notes.take();
        assert_eq!(name, "web");
        assert_eq!(annotations["long"].len(), MAX_VALUE);
        assert_eq!(annotations["list"], "a, b");
        for unused in [Notes::default(), Notes::new(false)] {
            unused.annotate("a", "b");
            assert!(!unused.is_used() && unused.take().1.is_empty());
        }
        for number in 0..100 {
            notes.warn(vec!["same".to_owned(), number.to_string()]);
        }
        assert_eq!(notes.take_warnings().len(), MAX_WARNINGS);
    }
}
