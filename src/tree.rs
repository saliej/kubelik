//! Work on all files of a directory.
//!
//! Containers can replace files and directories with links at any time. That is why nothing here
//! uses a path twice: every directory is opened once, relative to its parent, without following
//! links. They can also nest directories without a limit, so that the depth must not matter.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::Path;

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Gid, Mode, OFlags, Stat, chmod, chownat, fstat, openat, statat,
    unlinkat,
};
use rustix::io::Errno;

const SET_GROUP: u32 = 0o2000;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// What happens to the files below a directory.
trait Visitor {
    /// Handle a file, or anything else apart from a directory.
    fn file(&mut self, parent: BorrowedFd, name: &CStr, status: &Stat) -> io::Result<()>;

    /// Whether to look into a directory.
    fn enters(&mut self, _status: &Stat) -> bool {
        true
    }

    /// Handle a directory after its contents.
    fn leave(&mut self, _directory: &OwnedFd) -> io::Result<()> {
        Ok(())
    }

    /// Handle a directory after its contents, from its parent.
    fn left(&mut self, _parent: BorrowedFd, _name: &CStr) -> io::Result<()> {
        Ok(())
    }
}

/// A directory above the current one.
struct Level {
    device: u64,
    inode: u64,
    /// Directories inside that are still to visit.
    pending: Vec<CString>,
    /// The name of the directory below.
    name: CString,
}

/// Visit everything in a directory. Only one directory is open at a time.
fn walk(root: OwnedFd, visitor: &mut impl Visitor) -> io::Result<()> {
    let mut levels: Vec<Level> = Vec::new();
    let mut pending = visit_entries(&root, visitor)?;
    let mut current = root;
    loop {
        if let Some(name) = pending.pop() {
            let Some(child) = unless_changed(open_directory(&current, &name))? else {
                continue;
            };
            let status = fstat(&current)?;
            levels.push(Level {
                device: status.st_dev,
                inode: status.st_ino,
                pending,
                name,
            });
            current = child;
            pending = visit_entries(&current, visitor)?;
            continue;
        }
        visitor.leave(&current)?;
        let Some(level) = levels.pop() else {
            return Ok(());
        };
        let parent = open_directory(&current, c"..")?;
        let status = fstat(&parent)?;
        // Somebody can move a directory, which must not lead out of the tree.
        if (status.st_dev, status.st_ino) != (level.device, level.inode) {
            return Err(io::Error::other("a directory was moved in the meantime"));
        }
        (current, pending) = (parent, level.pending);
        unless_changed(visitor.left(current.as_fd(), &level.name))?;
    }
}

/// Handle the files of a directory, and return the names of the directories in it.
fn visit_entries(directory: &OwnedFd, visitor: &mut impl Visitor) -> io::Result<Vec<CString>> {
    let mut directories = Vec::new();
    let Some(entries) = unless_changed(Dir::read_from(directory).map_err(io::Error::from))? else {
        return Ok(directories);
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let status = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from);
        let Some(status) = unless_changed(status)? else {
            continue;
        };
        if FileType::from_raw_mode(status.st_mode) != FileType::Directory {
            unless_changed(visitor.file(directory.as_fd(), name, &status))?;
        } else if visitor.enters(&status) {
            directories.push(name.to_owned());
        }
    }
    Ok(directories)
}

fn open_directory(parent: &OwnedFd, name: &CStr) -> io::Result<OwnedFd> {
    Ok(openat(parent, name, DIRECTORY, Mode::empty())?)
}

/// Ignore an error that only says that a file was removed or replaced.
fn unless_changed<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    let is_change = |error: &io::Error| {
        [Errno::NOENT, Errno::NOTDIR, Errno::LOOP]
            .iter()
            .any(|expected| error.raw_os_error() == Some(expected.raw_os_error()))
    };
    match result {
        Err(error) if is_change(&error) => Ok(None),
        result => result.map(Some),
    }
}

/// Give a group access to everything in a directory. With `only_mismatch`, a directory that already
/// belongs to the group stays as it is, together with its contents.
pub(crate) fn give_access(directory: &Path, group: u32, only_mismatch: bool) -> io::Result<()> {
    let root = openat(CWD, directory, DIRECTORY, Mode::empty())?;
    let status = fstat(&root)?;
    let is_accessible = status.st_mode & 0o2770 == 0o2770;
    if only_mismatch && status.st_gid == group && is_accessible {
        return Ok(());
    }
    walk(root, &mut Access { group })
}

struct Access {
    group: u32,
}

impl Visitor for Access {
    fn file(&mut self, parent: BorrowedFd, name: &CStr, _status: &Stat) -> io::Result<()> {
        give_file(parent, name, self.group)
    }

    // The directory itself is last, because it shows whether everything is done.
    fn leave(&mut self, directory: &OwnedFd) -> io::Result<()> {
        change(directory, self.group, SET_GROUP | 0o770)
    }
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

/// What files take on the disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) bytes: u64,
    /// The number of files and directories.
    pub(crate) files: u64,
}

impl std::ops::Add for Size {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            files: self.files + other.files,
        }
    }
}

/// How much a directory and its contents take on the disk. Other file systems inside do not count.
pub(crate) fn disk_usage(directory: &Path) -> io::Result<Size> {
    let root = openat(CWD, directory, DIRECTORY, Mode::empty())?;
    let status = fstat(&root)?;
    let mut usage = Usage {
        device: status.st_dev,
        seen: HashSet::new(),
        blocks: status.st_blocks.cast_unsigned(),
        files: 1,
    };
    walk(root, &mut usage)?;
    Ok(Size {
        bytes: usage.blocks * 512,
        files: usage.files,
    })
}

struct Usage {
    device: u64,
    /// Files with several names, which count once.
    seen: HashSet<u64>,
    blocks: u64,
    files: u64,
}

impl Usage {
    fn add(&mut self, status: &Stat) {
        self.blocks += status.st_blocks.cast_unsigned();
        self.files += 1;
    }
}

impl Visitor for Usage {
    fn file(&mut self, _parent: BorrowedFd, _name: &CStr, status: &Stat) -> io::Result<()> {
        let is_new = status.st_nlink <= 1 || self.seen.insert(status.st_ino);
        if status.st_dev == self.device && is_new {
            self.add(status);
        }
        Ok(())
    }

    fn enters(&mut self, status: &Stat) -> bool {
        let is_inside = status.st_dev == self.device;
        if is_inside {
            self.add(status);
        }
        is_inside
    }
}

/// Remove a directory with its contents.
pub(crate) fn remove(directory: &Path) -> io::Result<()> {
    let root = openat(CWD, directory, DIRECTORY, Mode::empty())?;
    walk(root, &mut Removal)?;
    std::fs::remove_dir(directory)
}

struct Removal;

impl Visitor for Removal {
    fn file(&mut self, parent: BorrowedFd, name: &CStr, _status: &Stat) -> io::Result<()> {
        Ok(unlinkat(parent, name, AtFlags::empty())?)
    }

    fn left(&mut self, parent: BorrowedFd, name: &CStr) -> io::Result<()> {
        Ok(unlinkat(parent, name, AtFlags::REMOVEDIR)?)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use rustix::fs::mkdirat;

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
        assert!(one.bytes >= empty.bytes + 100_000, "{empty:?} {one:?}");
        assert_eq!((empty.files, one.files), (1, 2));
        fs::hard_link(directory.path().join("a"), directory.path().join("b")).expect("link");
        symlink("/usr", directory.path().join("c")).expect("link");
        let all = disk_usage(directory.path()).expect("measure");
        assert!(all.bytes < one.bytes + 50_000);
        assert_eq!(all.files, 3);
    }

    /// More levels than a process can have open files, and longer than any path.
    #[test]
    fn the_depth_does_not_matter() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let volume = directory.path().join("volume");
        fs::create_dir(&volume).expect("create");
        let mut current = openat(CWD, &volume, DIRECTORY, Mode::empty()).expect("open");
        for _ in 0..3_000 {
            mkdirat(&current, "a", Mode::from_raw_mode(0o700)).expect("create");
            current = open_directory(&current, c"a").expect("open");
        }
        let flags = OFlags::CREATE | OFlags::WRONLY;
        let file = openat(&current, "file", flags, Mode::from_raw_mode(0o600)).expect("create");
        let group = fs::metadata(&volume).expect("metadata").gid();
        give_access(&volume, group, false).expect("give access");
        assert_eq!(fstat(&file).expect("status").st_mode & 0o777, 0o660);
        disk_usage(&volume).expect("measure");
        remove(&volume).expect("remove");
        assert!(!volume.exists());
    }

    #[test]
    fn links_are_removed_without_their_targets() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let outside = directory.path().join("outside");
        fs::create_dir(&outside).expect("create");
        fs::write(outside.join("file"), "").expect("write");
        let volume = directory.path().join("volume");
        fs::create_dir_all(volume.join("a/b")).expect("create");
        symlink(&outside, volume.join("a/link")).expect("link");
        symlink("missing", volume.join("broken")).expect("link");
        remove(&volume).expect("remove");
        assert!(!volume.exists() && outside.join("file").exists());
    }
}
