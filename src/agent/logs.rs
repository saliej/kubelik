//! The output of containers, in the files that containerd writes.
//!
//! Each line has the form `TIME STREAM TAG TEXT`. The tag `P` marks a part of a longer line.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use time::OffsetDateTime;

use crate::api::document::parse_timestamp;

/// Files are rotated at this size. Upstream uses the same limits.
const MAX_SIZE: u64 = 10 * 1024 * 1024;
/// How many files of a container are kept, including the current one.
const MAX_FILES: usize = 5;
/// How often the end of a file is checked for more.
const INTERVAL: Duration = Duration::from_millis(200);
/// Text is handed over in pieces of about this size.
const PIECE: usize = 32 * 1024;

/// What a client wants to see.
#[derive(Debug, Clone, Default)]
pub struct LogOptions {
    pub follow: bool,
    pub previous: bool,
    pub timestamps: bool,
    pub tail_lines: Option<u64>,
    pub since: Option<OffsetDateTime>,
    pub limit_bytes: Option<u64>,
}

/// The directory with the output of a container.
pub(super) fn directory(pod: &Path, container: &str) -> PathBuf {
    pod.join("logs").join(container)
}

/// The file with the output of a container.
pub(super) fn file(pod: &Path, container: &str, attempt: u32) -> PathBuf {
    directory(pod, container).join(format!("{attempt}.log"))
}

/// The name of an older file. Higher numbers are older.
fn rotated(path: &Path, number: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{number}"));
    name.into()
}

/// Remove all files of a container that does not exist anymore.
pub(super) fn remove(path: &Path) {
    let _ = fs::remove_file(path);
    for number in 1..MAX_FILES {
        let _ = fs::remove_file(rotated(path, number));
    }
}

/// Move a large file of a running container away. The runtime has to open a new one if this returns
/// true. That is also the case if it could not do so after an earlier call.
pub(super) fn rotate(path: &Path) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.len() >= MAX_SIZE => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    }
    for number in (0..MAX_FILES - 1).rev() {
        let from = match number {
            0 => path.to_owned(),
            number => rotated(path, number),
        };
        match fs::rename(from, rotated(path, number + 1)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(true)
}

/// The end of the output of a container, as an explanation of why it failed.
pub(super) fn last_lines(path: &Path) -> io::Result<String> {
    // Upstream uses the same limits.
    const LINES: u64 = 80;
    const LENGTH: usize = 2048;
    let options = LogOptions {
        tail_lines: Some(LINES),
        ..LogOptions::default()
    };
    let mut output = VecDeque::new();
    let send = |piece: Vec<u8>| {
        output.extend(piece);
        output.drain(..output.len().saturating_sub(LENGTH));
        true
    };
    read(path, &options, send, || End::Finish)?;
    Ok(String::from_utf8_lossy(output.make_contiguous()).into_owned())
}

/// Whether to continue at the end of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// The container still runs.
    Wait,
    /// The container ended. Read what is left.
    Finish,
    /// Nobody is interested anymore.
    Abort,
}

/// Send the output of a container in pieces, until `send` returns false. Blocks while it waits for
/// more output. `state` tells whether there can be more.
pub(super) fn read(
    path: &Path,
    options: &LogOptions,
    mut send: impl FnMut(Vec<u8>) -> bool,
    state: impl Fn() -> End,
) -> io::Result<()> {
    let mut files = open(path, options.tail_lines)?;
    let mut formatter = Formatter::new(options);
    let mut line = Vec::new();
    let mut output = Vec::new();
    // The state must be read before the end of the file. Otherwise, the last lines can get lost.
    let mut end = state();
    while let Some(file) = files.front_mut() {
        if file.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
            let has_more = formatter.add(&line, &mut output);
            line.clear();
            if !has_more {
                send(output);
                return Ok(());
            }
            if output.len() >= PIECE && !send(std::mem::take(&mut output)) {
                return Ok(());
            }
            continue;
        }
        if files.len() > 1 {
            files.pop_front();
            line.clear();
            continue;
        }
        if !output.is_empty() && !send(std::mem::take(&mut output)) {
            return Ok(());
        }
        if !options.follow || end != End::Wait {
            return Ok(());
        }
        if let Some(next) = successor(&files[0], path)? {
            // More can have been written to the old file before it was moved.
            files.push_back(next);
            continue;
        }
        std::thread::sleep(INTERVAL);
        end = state();
        if end == End::Abort {
            return Ok(());
        }
    }
    Ok(())
}

/// Open the file that replaced the current one, if there is one.
fn successor(current: &BufReader<File>, path: &Path) -> io::Result<Option<BufReader<File>>> {
    let next = match File::open(path) {
        // The runtime creates it soon.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        next => next?,
    };
    let is_same = next.metadata()?.ino() == current.get_ref().metadata()?.ino();
    Ok((!is_same).then(|| BufReader::new(next)))
}

/// Open all files of a container at the position where the output starts. The oldest comes first.
fn open(path: &Path, lines: Option<u64>) -> io::Result<VecDeque<BufReader<File>>> {
    let mut files = VecDeque::new();
    let mut seen = Vec::new();
    let mut remaining = lines;
    for number in 0..MAX_FILES {
        let path = match number {
            0 => path.to_owned(),
            number => rotated(path, number),
        };
        let mut file = match File::open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && number > 0 => break,
            file => file?,
        };
        // A rotation in the meantime moves a file that is already open.
        let id = file.metadata()?.ino();
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        if let Some(lines) = &mut remaining {
            *lines -= seek_to_last_lines(&mut file, *lines)?;
        }
        files.push_front(BufReader::new(file));
        if remaining == Some(0) {
            break;
        }
    }
    Ok(files)
}

/// Move to the start of the last lines. Returns how many lines follow, at most `lines`.
fn seek_to_last_lines(file: &mut File, lines: u64) -> io::Result<u64> {
    let mut position = file.seek(SeekFrom::End(0))?;
    let mut found = 0;
    let mut block = vec![0; PIECE];
    while position > 0 {
        let size = position.min(PIECE as u64);
        position -= size;
        file.seek(SeekFrom::Start(position))?;
        let block = &mut block[..usize::try_from(size).unwrap_or(PIECE)];
        file.read_exact(block)?;
        for (index, _) in block
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
        {
            // Each line ends with a line break, so that one more marks the start.
            if found == lines {
                file.seek(SeekFrom::Start(position + index as u64 + 1))?;
                return Ok(lines);
            }
            found += 1;
        }
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(found)
}

/// Converts lines to what clients see.
struct Formatter {
    timestamps: bool,
    since: Option<OffsetDateTime>,
    remaining: Option<u64>,
    is_line_start: bool,
}

impl Formatter {
    fn new(options: &LogOptions) -> Self {
        Self {
            timestamps: options.timestamps,
            since: options.since,
            remaining: options.limit_bytes,
            is_line_start: true,
        }
    }

    /// Append the text of a line. Returns whether the client wants more.
    fn add(&mut self, line: &[u8], output: &mut Vec<u8>) -> bool {
        let mut parts = line.splitn(4, |byte| *byte == b' ');
        let (Some(time), Some(_), Some(tag), Some(text)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return true;
        };
        if let Some(since) = self.since {
            let time = std::str::from_utf8(time).ok().and_then(parse_timestamp);
            if time.is_none_or(|time| time < since) {
                return true;
            }
            // Everything after this is newer.
            self.since = None;
        }
        let start = output.len();
        if self.timestamps && self.is_line_start {
            output.extend_from_slice(time);
            output.push(b' ');
        }
        let is_partial = tag.split(|byte| *byte == b':').next() == Some(b"P");
        output.extend_from_slice(if is_partial {
            text.strip_suffix(b"\n").unwrap_or(text)
        } else {
            text
        });
        self.is_line_start = !is_partial;
        let Some(remaining) = &mut self.remaining else {
            return true;
        };
        let added = (output.len() - start) as u64;
        if added >= *remaining {
            output.truncate(start + usize::try_from(*remaining).unwrap_or(usize::MAX));
            return false;
        }
        *remaining -= added;
        true
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Write;

    use super::*;

    fn collect(path: &Path, options: &LogOptions) -> String {
        let mut output = Vec::new();
        let send = |piece: Vec<u8>| {
            output.extend(piece);
            true
        };
        read(path, options, send, || End::Finish).expect("read");
        String::from_utf8(output).expect("text")
    }

    fn line(second: u32, tag: &str, text: &str) -> String {
        format!("2026-01-01T00:00:{second:02}.5+02:00 stdout {tag} {text}\n")
    }

    #[test]
    fn the_end_of_the_output_has_a_limit() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let path = directory.path().join("0.log");
        let lines: Vec<_> = (0..100)
            .map(|number| line(1, "F", &number.to_string()))
            .collect();
        fs::write(&path, lines.concat()).expect("write");
        let end = last_lines(&path).expect("read");
        assert_eq!(end.lines().next(), Some("20"));
        assert_eq!(end.lines().last(), Some("99"));
        fs::write(&path, line(1, "F", &"a".repeat(3000))).expect("write");
        assert_eq!(last_lines(&path).expect("read").len(), 2048);
    }

    #[test]
    fn options_select_the_output() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let path = directory.path().join("0.log");
        fs::write(rotated(&path, 2), line(1, "F", "one")).expect("write");
        fs::write(rotated(&path, 1), line(2, "F", "two")).expect("write");
        let current = [
            line(3, "P", "thr"),
            line(3, "F", "ee"),
            line(4, "F", ""),
            line(5, "F", "a b"),
        ];
        // The last line is not complete yet.
        fs::write(&path, current.concat() + "2026").expect("write");
        let all = LogOptions::default();
        assert_eq!(collect(&path, &all), "one\ntwo\nthree\n\na b\n");
        let tail = |lines| {
            let tail_lines = Some(lines);
            collect(
                &path,
                &LogOptions {
                    tail_lines,
                    ..all.clone()
                },
            )
        };
        assert_eq!(tail(0), "");
        assert_eq!(tail(1), "a b\n");
        assert_eq!(tail(5), "two\nthree\n\na b\n");
        assert_eq!(tail(100), collect(&path, &all));
        let since = LogOptions {
            since: parse_timestamp("2025-12-31T22:00:04Z"),
            timestamps: true,
            ..all.clone()
        };
        assert_eq!(
            collect(&path, &since),
            "2026-01-01T00:00:04.5+02:00 \n2026-01-01T00:00:05.5+02:00 a b\n"
        );
        let limit = LogOptions {
            limit_bytes: Some(6),
            ..all
        };
        assert_eq!(collect(&path, &limit), "one\ntw");
    }

    #[test]
    fn the_last_lines_are_found_across_blocks() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let path = directory.path().join("0.log");
        let text = "x".repeat(PIECE - 100);
        let lines: String = (0..5).map(|second| line(second, "F", &text)).collect();
        fs::write(&path, lines).expect("write");
        let options = LogOptions {
            tail_lines: Some(3),
            ..LogOptions::default()
        };
        assert_eq!(collect(&path, &options), format!("{text}\n").repeat(3));
    }

    #[test]
    fn following_continues_after_a_rotation() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let path = directory.path().join("0.log");
        fs::write(&path, line(1, "F", "one")).expect("write");
        let mut old = fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        let pass = Cell::new(0);
        let state = || {
            pass.set(pass.get() + 1);
            match pass.get() {
                2 => {
                    fs::rename(&path, rotated(&path, 1)).expect("rename");
                    old.write_all(line(2, "F", "two").as_bytes())
                        .expect("write");
                }
                3 => fs::write(&path, line(3, "F", "three")).expect("write"),
                4 => return End::Finish,
                _ => {}
            }
            End::Wait
        };
        let state = std::cell::RefCell::new(state);
        let mut output = Vec::new();
        let options = LogOptions {
            follow: true,
            ..LogOptions::default()
        };
        let send = |piece: Vec<u8>| {
            output.extend(piece);
            true
        };
        read(&path, &options, send, || state.borrow_mut()()).expect("read");
        assert_eq!(output, b"one\ntwo\nthree\n");
    }

    #[test]
    fn only_large_files_are_rotated() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let path = directory.path().join("0.log");
        // The runtime did not open it again.
        assert!(rotate(&path).expect("missing file"));
        for round in 0..MAX_FILES + 1 {
            fs::write(&path, round.to_string()).expect("write");
            assert!(!rotate(&path).expect("small file"));
            let file = fs::OpenOptions::new().append(true).open(&path);
            file.expect("open").set_len(MAX_SIZE).expect("grow");
            assert!(rotate(&path).expect("large file"));
            assert!(!path.exists());
        }
        let count = || fs::read_dir(directory.path()).expect("list").count();
        assert_eq!(count(), MAX_FILES - 1);
        let newest = fs::read(rotated(&path, 1)).expect("read");
        assert_eq!(newest[0], b'5');
        remove(&path);
        assert_eq!(count(), 0);
    }
}
