//! Durable file operations.

use std::ffi::{CString, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};

/// Marks the file systems that Konex mounts for volumes, so that it only unmounts its own.
const MEMORY: &str = "konex-volume";

/// Replace `path` with `contents`. After a crash, the file has either its old or its new contents.
pub(crate) fn write_atomically(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    let mut temporary = OsString::from(path);
    temporary.push(".partial");
    let temporary = Path::new(&temporary);

    // A leftover of an interrupted attempt could have other permissions.
    match fs::remove_file(temporary) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(temporary)?;
    // The umask can only remove permissions when creating a file, so set them explicitly.
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    rename(temporary, path)
}

/// Rename within a directory and make the change durable.
pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)?;
    match to.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => sync(parent),
        _ => sync(Path::new(".")),
    }
}

pub(crate) fn sync(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Remove a directory with its contents if it exists. Refuses if something is mounted there, because
/// this could remove files that belong to somebody else.
pub(crate) fn remove_tree(directory: &Path) -> io::Result<()> {
    let directory = match fs::canonicalize(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    if let Some((mount, _)) = mounts_below(&mounts, &directory).next() {
        let message = format!("not removed, because {} is still mounted", mount.display());
        return Err(io::Error::other(message));
    }
    fs::remove_dir_all(directory)
}

/// Mount a file system in memory at an existing directory unless there already is one. Returns
/// whether it is new.
pub(crate) fn mount_memory(directory: &Path, size: u64) -> io::Result<bool> {
    let directory = fs::canonicalize(directory)?;
    if memory_below(&directory)?.contains(&directory) {
        return Ok(false);
    }
    let options = CString::new(format!("size={size}"))?;
    let flags = MountFlags::empty();
    mount(MEMORY, &directory, "tmpfs", flags, Some(options.as_c_str()))?;
    Ok(true)
}

/// Undo [`mount_memory`] for a directory and all directories below, if they exist.
pub(crate) fn unmount_memory(directory: &Path) -> io::Result<()> {
    let directory = match fs::canonicalize(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    for point in memory_below(&directory)? {
        unmount(point, UnmountFlags::DETACH | UnmountFlags::NOFOLLOW)?;
    }
    Ok(())
}

fn memory_below(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    let mounts = mounts_below(&mounts, directory).filter(|(_, source)| *source == MEMORY);
    Ok(mounts.map(|(point, _)| point).collect())
}

/// Find the mount points at or below a directory, and what is mounted there, in the format of
/// `mountinfo`.
fn mounts_below<'a>(mounts: &'a str, directory: &Path) -> impl Iterator<Item = (PathBuf, &'a str)> {
    let mounts = mounts.lines().filter_map(|line| {
        let (mount, file_system) = line.split_once(" - ")?;
        // The kernel replaces these characters, because they separate fields and lines.
        let point = mount
            .split(' ')
            .nth(4)?
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        Some((PathBuf::from(point), file_system.split(' ').nth(1)?))
    });
    mounts.filter(move |(point, _)| point.starts_with(directory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_protect_directories() {
        let mounts =
            "1 0 8:1 / / rw - ext4 /dev/a rw\n2 1 8:1 /x /data/my\\040pods/a rw - ext4 b rw\n";
        let find = |directory: &str| mounts_below(mounts, Path::new(directory)).next();
        let expected = (PathBuf::from("/data/my pods/a"), "b");
        assert_eq!(find("/data/my pods"), Some(expected));
        assert_eq!(find("/data/my"), None);
        assert_eq!(find("/data/my pods/a/b"), None);
    }

    #[test]
    fn directories_are_removed_if_they_exist() {
        let parent = tempfile::tempdir().expect("create temp directory");
        let directory = parent.path().join("a");
        fs::create_dir_all(directory.join("b")).expect("create");
        remove_tree(&directory).expect("remove");
        assert!(!directory.exists());
        remove_tree(&directory).expect("remove again");
    }
}
