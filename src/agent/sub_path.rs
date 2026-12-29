//! Mounts of a part of a volume.
//!
//! Containers can replace every part of the path at any time, for example with a link to a file of
//! the host. That is why the kernel resolves the path and refuses to leave the volume, and why the
//! result is mounted at a place that containers cannot reach.

use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};

use rustix::fs::{FileType, Mode, OFlags, ResolveFlags, fstat, mkdirat, open, openat2};
use rustix::io::Errno;
use rustix::mount::{UnmountFlags, mount_bind, unmount};

/// Mount a part of a volume at `target`, and replace what was there. Missing directories are created
/// with the permissions of the volume.
pub(super) fn bind(volume: &Path, path: &Path, target: &Path) -> io::Result<()> {
    let source = find(volume, path)?;
    match unmount(target, UnmountFlags::DETACH | UnmountFlags::NOFOLLOW) {
        // There was no mount.
        Ok(()) | Err(Errno::INVAL | Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir(target)?,
        Ok(_) => fs::remove_file(target)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if FileType::from_raw_mode(fstat(&source)?.st_mode).is_dir() {
        fs::create_dir(target)?;
    } else {
        File::create(target)?;
    }
    Ok(mount_bind(
        format!("/proc/self/fd/{}", source.as_raw_fd()),
        target,
    )?)
}

/// Open a part of a volume without permission to use its contents.
fn find(volume: &Path, path: &Path) -> io::Result<OwnedFd> {
    let volume = open(volume, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?;
    let mode = fstat(&volume)?.st_mode & 0o7777;
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS;
    let open = |parent: &OwnedFd, path: &Path, flags| {
        openat2(
            parent,
            path,
            flags | OFlags::CLOEXEC,
            Mode::empty(),
            resolve,
        )
    };
    match open(&volume, path, OFlags::PATH) {
        Err(Errno::NOENT) => {}
        result => return Ok(result?),
    }
    let mut current = open(&volume, Path::new("."), OFlags::PATH)?;
    let mut done = Path::new("").to_owned();
    for part in path.components() {
        let Component::Normal(name) = part else {
            continue;
        };
        done.push(name);
        current = match open(&volume, &done, OFlags::PATH) {
            Err(Errno::NOENT) => {
                match mkdirat(&current, name, Mode::RWXU) {
                    // Another container can have created it.
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                // The umask does not affect changes of the permissions.
                let created = open(&volume, &done, OFlags::RDONLY | OFlags::DIRECTORY)?;
                File::from(created).set_permissions(Permissions::from_mode(mode))?;
                open(&volume, &done, OFlags::PATH)?
            }
            result => result?,
        };
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn paths_stay_in_the_volume() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let volume = directory.path().join("volume");
        fs::create_dir(&volume).expect("create volume");
        fs::set_permissions(&volume, Permissions::from_mode(0o777)).expect("set permissions");
        let secret = directory.path().join("secret");
        fs::write(&secret, "secret").expect("write");

        find(&volume, Path::new("a/b")).expect("create directories");
        let metadata = fs::metadata(volume.join("a/b")).expect("metadata");
        assert!(metadata.is_dir());
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o777);
        find(&volume, Path::new("a/b")).expect("find again");

        symlink("a/b", volume.join("inside")).expect("link");
        find(&volume, Path::new("inside/c")).expect("follow a link in the volume");
        assert!(volume.join("a/b/c").is_dir());

        symlink("../secret", volume.join("relative")).expect("link");
        symlink(&secret, volume.join("absolute")).expect("link");
        symlink("..", volume.join("parent")).expect("link");
        symlink("missing", volume.join("broken")).expect("link");
        for path in [
            "relative",
            "absolute",
            "parent/new",
            "../secret",
            "broken/new",
        ] {
            assert!(find(&volume, Path::new(path)).is_err(), "{path}");
        }
        assert!(!directory.path().join("new").exists());
    }
}
