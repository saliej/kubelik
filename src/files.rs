//! Durable file operations.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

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
    if let Some(mount) = mount_below(&mounts, &directory) {
        let message = format!("not removed, because {mount} is still mounted");
        return Err(io::Error::other(message));
    }
    fs::remove_dir_all(directory)
}

/// Find a mount point at or below a directory in the format of `mountinfo`.
fn mount_below(mounts: &str, directory: &Path) -> Option<String> {
    let points = mounts
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        // The kernel replaces these characters, because they separate fields and lines.
        .map(|point| {
            point
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\")
        });
    let mut points = points.filter(|point| Path::new(point).starts_with(directory));
    points.next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_protect_directories() {
        let mounts =
            "1 0 8:1 / / rw - ext4 /dev/a rw\n2 1 8:1 /x /data/my\\040pods/a rw - ext4 b rw\n";
        let find = |directory: &str| mount_below(mounts, Path::new(directory));
        assert_eq!(find("/data/my pods"), Some("/data/my pods/a".to_owned()));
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
