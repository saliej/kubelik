//! Work on all files of a volume.
//!
//! Containers can replace files and directories with links at any time. That is why nothing here
//! uses a path twice: every directory is opened once, relative to its parent, without following
//! links.

use std::collections::HashSet;
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::Path;

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Gid, Mode, OFlags, Stat, chmod, chownat, fstat, openat, statat,
};
use rustix::io::Errno;

/// Each level needs an open directory, and a process can only have some of them.
const MAX_DEPTH: usize = 200;
const SET_GROUP: u32 = 0o2000;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Give a group access to everything in a directory. With `only_mismatch`, a directory that already
/// belongs to the group stays as it is, together with its contents.
pub(super) fn give_access(directory: &Path, group: u32, only_mismatch: bool) -> io::Result<()> {
    let root = openat(CWD, directory, DIRECTORY, Mode::empty())?;
    let status = fstat(&root)?;
    let is_accessible = status.st_mode & 0o2770 == 0o2770;
    if only_mismatch && status.st_gid == group && is_accessible {
        return Ok(());
    }
    give_directory(root, group, 0)
}

fn give_directory(directory: OwnedFd, group: u32, depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(io::Error::other("the directories are nested too deeply"));
    }
    for_entries(&directory, |name, status| {
        let result = if is_directory(status) {
            openat(&directory, name, DIRECTORY, Mode::empty())
                .map_err(io::Error::from)
                .and_then(|child| give_directory(child, group, depth + 1))
        } else {
            give_file(directory.as_fd(), name, group)
        };
        match result {
            // It is gone, or it became something else in the meantime.
            Err(error) if is_change(&error) => Ok(()),
            result => result,
        }
    })?;
    // The directory itself is last, because it shows whether everything is done.
    change(&directory, group, SET_GROUP | 0o770)
}

fn give_file(parent: BorrowedFd, name: &CStr, group: u32) -> io::Result<()> {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = openat(parent, name, flags, Mode::empty())?;
    if FileType::from_raw_mode(fstat(&file)?.st_mode) == FileType::Symlink {
        let flags = AtFlags::EMPTY_PATH;
        return Ok(chownat(
            &file,
            c"",
            None,
            Some(Gid::from_raw(group)),
            flags,
        )?);
    }
    change(&file, group, 0o660)
}

/// Change the group of an open file, and add permissions.
fn change(file: &OwnedFd, group: u32, permissions: u32) -> io::Result<()> {
    let flags = AtFlags::EMPTY_PATH;
    // This can remove permissions, which is why they come afterwards.
    let before = fstat(file)?.st_mode;
    chownat(file, c"", None, Some(Gid::from_raw(group)), flags)?;
    let mode = Mode::from_raw_mode(before | permissions);
    Ok(chmod(format!("/proc/self/fd/{}", file.as_raw_fd()), mode)?)
}

/// How many bytes a directory and its contents take on the disk. Other file systems inside do not
/// count.
pub(super) fn disk_usage(directory: &Path) -> io::Result<u64> {
    let root = openat(CWD, directory, DIRECTORY, Mode::empty())?;
    let status = fstat(&root)?;
    let mut usage = Usage {
        device: status.st_dev,
        seen: HashSet::new(),
        blocks: status.st_blocks.cast_unsigned(),
    };
    usage.add(&root, 0)?;
    Ok(usage.blocks * 512)
}

struct Usage {
    device: u64,
    /// Files with several names, which count once.
    seen: HashSet<u64>,
    blocks: u64,
}

impl Usage {
    fn add(&mut self, directory: &OwnedFd, depth: usize) -> io::Result<()> {
        for_entries(directory, |name, status| {
            if status.st_dev != self.device
                || status.st_nlink > 1 && !is_directory(status) && !self.seen.insert(status.st_ino)
            {
                return Ok(());
            }
            self.blocks += status.st_blocks.cast_unsigned();
            if !is_directory(status) || depth == MAX_DEPTH {
                return Ok(());
            }
            match openat(directory, name, DIRECTORY, Mode::empty()) {
                Ok(child) => self.add(&child, depth + 1),
                Err(error) if is_change(&error.into()) => Ok(()),
                Err(error) => Err(error.into()),
            }
        })
    }
}

fn for_entries(
    directory: &OwnedFd,
    mut action: impl FnMut(&CStr, &Stat) -> io::Result<()>,
) -> io::Result<()> {
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(status) => action(name, &status)?,
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn is_directory(status: &Stat) -> bool {
    FileType::from_raw_mode(status.st_mode) == FileType::Directory
}

/// Whether an error only says that a file was removed or replaced.
fn is_change(error: &io::Error) -> bool {
    let errors = [Errno::NOENT, Errno::NOTDIR, Errno::LOOP];
    errors
        .iter()
        .any(|expected| error.raw_os_error() == Some(expected.raw_os_error()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).expect("metadata").mode() & 0o7777
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set permissions");
    }

    #[test]
    fn groups_get_access_to_all_files_but_not_to_links() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let outside = directory.path().join("outside");
        fs::write(&outside, "").expect("write");
        set_mode(&outside, 0o600);
        let volume = directory.path().join("volume");
        fs::create_dir_all(volume.join("a/b")).expect("create");
        let file = volume.join("a/b/file");
        fs::write(&file, "").expect("write");
        set_mode(&file, 0o600);
        set_mode(&volume.join("a"), 0o700);
        symlink(&outside, volume.join("link")).expect("link");
        symlink(directory.path(), volume.join("parent")).expect("link");
        symlink("missing", volume.join("broken")).expect("link");

        // Without other rights, a user can only choose an own group.
        let group = fs::metadata(&volume).expect("metadata").gid();
        give_access(&volume, group, false).expect("give access");
        assert_eq!(mode(&volume) & 0o2770, 0o2770);
        assert_eq!(mode(&volume.join("a")), 0o2770);
        assert_eq!(mode(&file), 0o660);
        assert_eq!(mode(&outside), 0o600);

        set_mode(&file, 0o600);
        give_access(&volume, group, true).expect("nothing to do");
        assert_eq!(mode(&file), 0o600);
        set_mode(&volume, 0o755);
        give_access(&volume, group, true).expect("give access again");
        assert_eq!(mode(&file), 0o660);
    }

    #[test]
    fn files_count_once() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let empty = disk_usage(directory.path()).expect("measure");
        fs::write(directory.path().join("a"), vec![1; 100_000]).expect("write");
        let one = disk_usage(directory.path()).expect("measure");
        assert!(one >= empty + 100_000, "{empty} {one}");
        fs::hard_link(directory.path().join("a"), directory.path().join("b")).expect("link");
        symlink("/usr", directory.path().join("c")).expect("link");
        assert!(disk_usage(directory.path()).expect("measure") < one + 50_000);
    }
}
