//! Where new versions come from, and why they can be trusted.
//!
//! An update source is a directory or a website with the files `channels/NAME`, which contain a
//! version, and `VERSION/` with the files of each release (see `docs/releasing.md`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use aws_lc_rs::digest::{Context, SHA256};
use flate2::read::GzDecoder;
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use tar::{Archive, EntryType};

use super::{Request, UpgradeError, fetch, io_error};
use crate::VERSION;
use crate::config::{Channel, ResolvedConfig, UpdatesConfig};

const CHECKSUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.minisig";
/// Archives and their contents are much smaller.
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
/// Checksums, signatures, and channels are much smaller.
const MAX_TEXT: u64 = 1024 * 1024;
/// The key of the maintainers, which `scripts/build-release.sh` adds.
const PUBLIC_KEY: Option<&str> = option_env!("KUBELIK_PUBLIC_KEY");

/// Where to get a new version.
#[derive(Debug, Clone)]
pub enum Source {
    /// A release archive, with the checksums and their signature next to it.
    Archive(PathBuf),
    /// The latest version in the channel of the configuration.
    Channel,
}

/// The key that has to sign releases, if there is one.
pub(crate) fn public_key(config: &UpdatesConfig) -> Result<Option<PublicKey>, UpgradeError> {
    let key = config.public_key.as_deref().or(PUBLIC_KEY);
    let key = key
        .filter(|key| !key.is_empty())
        .map(PublicKey::from_base64);
    key.transpose()
        .map_err(|error| UpgradeError::Signature(format!("the public key: {error}")))
}

/// Read a file of the update source. `None` if it does not exist.
fn find(source: &str, name: &str) -> Result<Option<Vec<u8>>, UpgradeError> {
    if source.starts_with("https://") {
        return fetch::small(&url(source, name), MAX_TEXT);
    }
    read_if_exists(&Path::new(source).join(name))
}

fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>, UpgradeError> {
    let mut contents = Vec::new();
    let result = File::open(path).and_then(|file| file.take(MAX_TEXT).read_to_end(&mut contents));
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(|_| Some(contents)).map_err(io_error(path)),
    }
}

fn read(source: &str, name: &str) -> Result<Vec<u8>, UpgradeError> {
    find(source, name)?
        .ok_or_else(|| UpgradeError::Archive(format!("{} does not exist", url(source, name))))
}

fn url(source: &str, name: &str) -> String {
    format!("{}/{name}", source.trim_end_matches('/'))
}

/// The latest version in the configured channel.
pub(crate) fn latest(config: &UpdatesConfig) -> Result<Version, UpgradeError> {
    let source = config.source.as_deref().ok_or_else(|| {
        let message = "there is no update source; name an archive, or set updates.source";
        UpgradeError::Archive(message.to_owned())
    })?;
    let name = format!("channels/{}", config.channel);
    let contents = read(source, &name)?;
    let text = String::from_utf8_lossy(&contents);
    let text = text.trim();
    let refuse = |reason: &str| {
        let text: String = text.chars().take(80).collect();
        UpgradeError::Archive(format!("{}: {text:?}: {reason}", url(source, &name)))
    };
    let version = Version::parse(text).map_err(|error| refuse(&error.to_string()))?;
    if config.channel != Channel::Edge && !version.pre.is_empty() {
        return Err(refuse("only the channel edge can contain previews"));
    }
    Ok(version)
}

/// A new program that was verified.
pub(super) struct Obtained {
    /// What the channel says about it.
    pub version: Option<Version>,
}

/// Write the program of a verified release to `new`. Returns `None` if there is no newer version.
pub(super) fn obtain(
    config: &ResolvedConfig,
    request: &Request,
    staging: &Path,
    new: &Path,
    report: &mut dyn FnMut(&str),
) -> Result<Option<Obtained>, UpgradeError> {
    let updates = &config.effective.updates;
    let key = public_key(updates)?;
    if key.is_none() && !request.allow_unsigned {
        return Err(UpgradeError::Signature(
            "this build does not contain a public key; set updates.publicKey, or use \
             --allow-unsigned if you trust the source"
                .to_owned(),
        ));
    }
    let (archive, checksums, signature, version) = match &request.source {
        Source::Archive(path) => {
            let read = |name: &str| read_if_exists(&path.with_file_name(name));
            (path.clone(), read(CHECKSUMS)?, read(SIGNATURE)?, None)
        }
        Source::Channel => {
            let version = latest(updates)?;
            if !is_newer(&version) {
                return Ok(None);
            }
            let source = updates.source.as_deref().unwrap_or_default();
            let directory = url(source, &version.to_string());
            let checksums = read(&directory, CHECKSUMS)?;
            let signature = find(&directory, SIGNATURE)?;
            let name = format!("kbk-{version}-linux-{}.tar.gz", crate::architecture());
            let archive = if source.starts_with("https://") {
                report(&format!("downloading kubelik {version}"));
                // Checked early, before the download.
                verify(
                    key.as_ref(),
                    Some(&checksums),
                    signature.as_deref(),
                    request,
                )?;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(staging)
                    .map_err(io_error(staging))?;
                let path = staging.join(&name);
                fetch::file(&url(&directory, &name), &path, MAX_ARCHIVE)?;
                path
            } else {
                Path::new(&directory).join(name)
            };
            (archive, Some(checksums), signature, Some(version))
        }
    };
    verify(
        key.as_ref(),
        checksums.as_deref(),
        signature.as_deref(),
        request,
    )?;
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let expected = checksums.map(|checksums| {
        checksum(&String::from_utf8_lossy(&checksums), &name)
            .ok_or_else(|| UpgradeError::Signature(format!("{CHECKSUMS} does not contain {name}")))
    });
    let expected = expected.transpose()?;
    report(&format!("unpacking {}", archive.display()));
    // Until here, nobody has run the program.
    unpack(&archive, expected.as_deref(), new)?;
    let executable = fs::Permissions::from_mode(0o755);
    fs::set_permissions(new, executable)
        .and_then(|()| crate::files::sync(new))
        .map_err(io_error(new))?;
    Ok(Some(Obtained { version }))
}

pub(super) fn is_newer(version: &Version) -> bool {
    Version::parse(VERSION).is_ok_and(|own| version.cmp_precedence(&own).is_gt())
}

/// Check the signature of the checksums.
fn verify(
    key: Option<&PublicKey>,
    checksums: Option<&[u8]>,
    signature: Option<&[u8]>,
    request: &Request,
) -> Result<(), UpgradeError> {
    let Some(key) = key else {
        return Ok(());
    };
    let (Some(checksums), Some(signature)) = (checksums, signature) else {
        return if request.allow_unsigned {
            Ok(())
        } else {
            Err(UpgradeError::Signature(format!(
                "{CHECKSUMS} and {SIGNATURE} must be next to the archive"
            )))
        };
    };
    // A wrong signature is a reason to stop in any case.
    let refuse = |error| UpgradeError::Signature(format!("{SIGNATURE}: {error}"));
    let signature = Signature::decode(&String::from_utf8_lossy(signature)).map_err(refuse)?;
    key.verify(checksums, &signature, false).map_err(refuse)
}

/// Find the checksum of a file in the output of `sha256sum`.
fn checksum(checksums: &str, name: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let (sum, file) = line.split_once(' ')?;
        (file.trim_start_matches([' ', '*']) == name).then(|| sum.to_owned())
    })
}

/// Reads a file, and calculates the checksum of everything that was read.
struct Checked<R> {
    input: R,
    context: Context,
}

impl<R: Read> Checked<R> {
    fn new(input: R) -> Self {
        let context = Context::new(&SHA256);
        Self { input, context }
    }

    /// Read the rest, and return the checksum of everything.
    fn finish(mut self) -> io::Result<String> {
        io::copy(&mut self, &mut io::sink())?;
        let sum = self.context.finish();
        let digits = sum.as_ref().iter().map(|byte| format!("{byte:02x}"));
        Ok(digits.collect())
    }
}

impl<R: Read> Read for Checked<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(buffer)?;
        self.context.update(&buffer[..count]);
        Ok(count)
    }
}

/// Fails instead of reading more than a limit, because a small archive can have huge contents.
struct Limited<R> {
    input: R,
    remaining: u64,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(buffer)?;
        self.remaining = self
            .remaining
            .checked_sub(count as u64)
            .ok_or_else(|| io::Error::other("it is too large"))?;
        Ok(count)
    }
}

/// Write the program from an archive to `destination`, which nobody can run yet. Nothing looks into
/// an archive with another checksum than the expected one.
fn unpack(path: &Path, expected: Option<&str>, destination: &Path) -> Result<(), UpgradeError> {
    let differs =
        || UpgradeError::Signature(format!("{} differs from its checksum", path.display()));
    let mut file = File::open(path).map_err(io_error(path))?;
    let sum = Checked::new(&file).finish().map_err(io_error(path))?;
    if expected.is_some_and(|expected| !expected.eq_ignore_ascii_case(&sum)) {
        return Err(differs());
    }
    file.rewind().map_err(io_error(path))?;
    let mut input = Checked::new(&file);
    let broken = |error: io::Error| {
        UpgradeError::Archive(format!("{} is not a release: {error}", path.display()))
    };
    let contents = Limited {
        input: GzDecoder::new(&mut input),
        remaining: MAX_ARCHIVE,
    };
    let mut is_found = false;
    let mut archive = Archive::new(contents);
    for entry in archive.entries().map_err(broken)? {
        let mut entry = entry.map_err(broken)?;
        let name = entry.path().map_err(broken)?.into_owned();
        let is_program = name.file_name().is_some_and(|name| name == "kbk")
            && name.components().count() == 2
            && entry.header().entry_type() == EntryType::Regular;
        if !is_program || is_found {
            continue;
        }
        is_found = true;
        crate::datastore::remove_if_exists(destination)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)
            .map_err(io_error(destination))?;
        let mut buffer = vec![0; 1024 * 1024];
        loop {
            let count = entry.read(&mut buffer).map_err(broken)?;
            if count == 0 {
                break;
            }
            io::Write::write_all(&mut file, &buffer[..count]).map_err(io_error(destination))?;
        }
    }
    drop(archive);
    if !is_found {
        return Err(broken(io::Error::other("it does not contain kbk")));
    }
    // Somebody could have changed the file in the meantime.
    if input.finish().map_err(io_error(path))? != sum {
        return Err(differs());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::GzEncoder;

    use super::*;

    #[test]
    fn checksums_belong_to_names() {
        let sums = "ab  kbk-1.tar.gz\ncd *kbk-2.tar.gz\n";
        assert_eq!(checksum(sums, "kbk-1.tar.gz").as_deref(), Some("ab"));
        assert_eq!(checksum(sums, "kbk-2.tar.gz").as_deref(), Some("cd"));
        assert_eq!(checksum(sums, "kbk-3.tar.gz"), None);
    }

    #[test]
    fn the_checksum_covers_the_whole_archive() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let path = directory.path().join("kbk.tar.gz");
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Default::default()));
        for (name, content) in [("kbk-1/README.md", "text"), ("kbk-1/kbk", "program")] {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            archive
                .append_data(&mut header, name, content.as_bytes())
                .expect("append");
        }
        let bytes = archive
            .into_inner()
            .and_then(GzEncoder::finish)
            .expect("finish");
        fs::write(&path, &bytes).expect("write");
        let program = directory.path().join("kbk");
        let digest = aws_lc_rs::digest::digest(&SHA256, &bytes);
        let expected: String = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        unpack(&path, Some(&expected), &program).expect("unpack");
        assert_eq!(fs::read_to_string(&program).expect("read"), "program");

        // Anything after the archive counts as well.
        fs::remove_file(&program).expect("remove");
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(b"more").expect("write");
        let error = unpack(&path, Some(&expected), &program).expect_err("differs");
        assert!(error.to_string().contains("differs"), "{error}");
        assert!(!program.exists());
    }

    #[test]
    fn huge_contents_are_refused() {
        let contents = io::repeat(0).take(10_000);
        let mut limited = Limited {
            input: contents,
            remaining: 9_999,
        };
        let error = limited.read_to_end(&mut Vec::new()).expect_err("error");
        assert_eq!(error.to_string(), "it is too large");
    }

    /// All were created with minisign: the first ones with a key of version 1, and the others with one
    /// of version 2, which is safe from quantum computers.
    #[test]
    fn signatures_are_checked() {
        let key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        let signature = "untrusted comment: signature from minisign secret key\n\
             RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n\
             trusted comment: timestamp:1556193335\tfile:test\n\
             y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==";
        let new_key = "U0xYzY/diR2S6BYbzMYXFtIEMwrIsS8/R8/EF/+dBH2YqNWIsiP+5koE";
        let new_signature = include_str!("test.minisig");
        let request = |allow_unsigned| Request {
            source: Source::Channel,
            allow_unsigned,
            health_timeout: 1,
        };
        for (key, signature, other) in [
            (key, signature, new_signature),
            (new_key, new_signature, signature),
        ] {
            let key = PublicKey::from_base64(key).expect("key");
            let verify = |checksums: Option<&[u8]>, signature: Option<&str>, allow| {
                let signature = signature.map(str::as_bytes);
                verify(Some(&key), checksums, signature, &request(allow)).is_ok()
            };
            assert!(verify(Some(b"test"), Some(signature), false));
            assert!(!verify(Some(b"tesT"), Some(signature), false));
            assert!(!verify(Some(b"tesT"), Some(signature), true), "never");
            assert!(!verify(Some(b"test"), Some(other), true), "another key");
            assert!(!verify(Some(b"test"), None, false));
            assert!(verify(Some(b"test"), None, true));
        }
    }
}
