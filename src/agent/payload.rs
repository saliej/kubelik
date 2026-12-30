//! The container runtime that is included in the binary.

use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::read::GzDecoder;
use rustix::fs::{MemfdFlags, memfd_create};
use tar::Archive;

use crate::files;

/// A compressed archive with programs, and the checksum that identifies it.
#[derive(Clone, Copy)]
pub struct Payload<'a> {
    pub id: &'a str,
    pub archive: &'a [u8],
}

/// The runtime of this binary. Development builds do not have one.
#[cfg(kubelik_payload)]
pub fn embedded() -> Option<Payload<'static>> {
    Some(Payload {
        id: env!("KUBELIK_PAYLOAD_ID"),
        archive: include_bytes!(env!("KUBELIK_PAYLOAD")),
    })
}

/// The runtime of this binary. Development builds do not have one.
#[cfg(not(kubelik_payload))]
pub fn embedded() -> Option<Payload<'static>> {
    None
}

impl Payload<'_> {
    /// Unpack the archive into its own directory below `parent` unless this was done before, and
    /// remove other versions. Returns the directory.
    pub fn extract(&self, parent: &Path) -> io::Result<PathBuf> {
        let name = &self.id[..self.id.len().min(16)];
        let directory = parent.join(name);
        DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(parent)?;
        if !directory.is_dir() {
            // The final name only exists once everything is complete and on disk.
            let temporary = parent.join(format!("{name}.partial"));
            remove(&temporary)?;
            unpack(self.archive, &temporary)?;
            files::rename(&temporary, &directory)?;
        }
        // Running programs keep working when their files are removed.
        for entry in fs::read_dir(parent)? {
            let path = entry?.path();
            if path != directory {
                remove(&path)?;
            }
        }
        Ok(directory)
    }
}

impl Payload<'_> {
    /// Run a program without unpacking the archive, and return its output.
    pub(super) fn run(&self, name: &str, arguments: &[&str]) -> io::Result<String> {
        let mut archive = Archive::new(GzDecoder::new(self.archive));
        for entry in archive.entries()? {
            let mut entry = entry?;
            if entry.path()?.file_name().is_none_or(|file| file != name) {
                continue;
            }
            // Exists only in memory.
            let file = memfd_create(name, MemfdFlags::CLOEXEC)?;
            io::copy(&mut entry, &mut File::from(file.try_clone()?))?;
            // A program does not start while it can be written.
            let path = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
            let program = File::open(path)?;
            drop(file);
            let path = format!("/proc/{}/fd/{}", std::process::id(), program.as_raw_fd());
            let output = Command::new(path)
                .args(arguments)
                .stdin(Stdio::null())
                .output()?;
            if !output.status.success() {
                let message = String::from_utf8_lossy(&output.stderr);
                return Err(io::Error::other(format!("{name}: {}", message.trim())));
            }
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(io::ErrorKind::NotFound.into())
    }
}

fn unpack(archive: impl Read, directory: &Path) -> io::Result<()> {
    let mut archive = Archive::new(GzDecoder::new(archive));
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(false);
    // Root would otherwise create the files for the user IDs in the archive.
    archive.set_preserve_ownerships(false);
    archive.unpack(directory)?;
    sync_all(directory)
}

fn sync_all(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            sync_all(&entry?.path())?;
        }
    }
    files::sync(path)
}

fn remove(path: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tar::{Builder, Header};

    use super::*;

    fn archive(contents: &str) -> Vec<u8> {
        let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o755);
        builder
            .append_data(&mut header, "bin/tool", contents.as_bytes())
            .expect("append");
        let mut encoder = builder.into_inner().expect("finish archive");
        encoder.flush().expect("flush");
        encoder.finish().expect("finish compression")
    }

    #[test]
    fn versions_replace_each_other_completely() {
        let parent = tempfile::tempdir().expect("create temp directory");
        let parent = parent.path().join("runtime");
        let extract = |id: &str, contents: &str| {
            let archive = archive(contents);
            let payload = Payload {
                id,
                archive: &archive,
            };
            let directory = payload.extract(&parent).expect("extract");
            let tool = directory.join("bin/tool");
            assert_eq!(
                fs::metadata(&tool).expect("metadata").permissions().mode() & 0o777,
                0o755
            );
            fs::read_to_string(tool).expect("read")
        };
        // What an interrupted extraction leaves behind is not used.
        fs::create_dir_all(parent.join("1111.partial/bin/tool")).expect("create leftover");
        assert_eq!(extract("1111", "first"), "first");
        // The same version is not unpacked again.
        assert_eq!(extract("1111", "ignored"), "first");
        assert_eq!(extract("2222", "second"), "second");
        assert_eq!(fs::read_dir(&parent).expect("list").count(), 1);
    }

    #[test]
    fn damaged_archives_are_not_installed() {
        let parent = tempfile::tempdir().expect("create temp directory");
        let mut archive = archive("contents");
        archive.truncate(archive.len() / 2);
        let payload = Payload {
            id: "1111",
            archive: &archive,
        };
        assert!(payload.extract(parent.path()).is_err());
        assert!(!parent.path().join("1111").exists());
    }

    /// Runs only for builds that contain the runtime.
    #[test]
    fn the_embedded_runtime_is_complete() {
        let Some(payload) = embedded() else {
            return;
        };
        let parent = tempfile::tempdir().expect("create temp directory");
        let directory = payload.extract(parent.path()).expect("extract");
        for program in [
            "containerd",
            "containerd-shim-runc-v2",
            "ctr",
            "runc",
            "host-local",
            "loopback",
            "portmap",
            "ptp",
        ] {
            assert!(directory.join("bin").join(program).is_file(), "{program}");
        }
        let version = payload.run("nft", &["--version"]).expect("run");
        assert!(version.starts_with("nftables v"), "{version}");
        assert!(payload.run("missing", &[]).is_err());
    }
}
