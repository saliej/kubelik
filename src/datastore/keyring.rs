//! Encryption of Secrets in the datastore.
//!
//! The documents of Secrets are encrypted with a key in a file next to the datastore, so that a
//! copy of the datastore alone does not reveal them.

use std::borrow::Cow;
use std::fmt::Write;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::digest::{SHA256, digest};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use super::{ResourceKey, StoreError};
use crate::files;

const FILE: &str = "secrets.key";
const KEY_LENGTH: usize = 32;
/// Starts an encrypted document, which is a JSON string. Other documents are JSON objects.
const MARK: &str = "\"aes256gcm:";
const HEADER: &str = "# Keys of the Secrets in the datastore. Without them, nobody can read the \
                      Secrets.\n# The first one is for new documents.\n";

/// The keys that documents can be encrypted with. The first one is for new documents.
#[derive(Default)]
pub(crate) struct Keyring {
    keys: Vec<Key>,
}

struct Key {
    /// Derived from the key, so that rings can be combined.
    id: String,
    bytes: [u8; KEY_LENGTH],
    cipher: RandomizedNonceKey,
}

impl Key {
    fn new(bytes: [u8; KEY_LENGTH]) -> Self {
        let mut id = String::new();
        for byte in &digest(&SHA256, &bytes).as_ref()[..8] {
            let _ = write!(id, "{byte:02x}");
        }
        let cipher = RandomizedNonceKey::new(&AES_256_GCM, &bytes)
            .unwrap_or_else(|_| unreachable!("the length is correct"));
        Self { id, bytes, cipher }
    }

    fn generate() -> Result<Self, StoreError> {
        let mut bytes = [0; KEY_LENGTH];
        aws_lc_rs::rand::fill(&mut bytes).map_err(|_| StoreError::Encryption)?;
        Ok(Self::new(bytes))
    }
}

/// Whether documents of this resource are encrypted.
pub(super) fn is_protected(group: &str, resource: &str) -> bool {
    group.is_empty() && resource == "secrets"
}

impl Keyring {
    pub(super) fn generate() -> Result<Self, StoreError> {
        Ok(Self {
            keys: vec![Key::generate()?],
        })
    }

    /// Read the keys in a directory, if there are any.
    pub(crate) fn load(directory: &Path) -> Result<Option<Self>, StoreError> {
        let path = directory.join(FILE);
        let text = match fs::read_to_string(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            result => result.map_err(StoreError::io(&path))?,
        };
        let metadata = fs::metadata(&path).map_err(StoreError::io(&path))?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(StoreError::KeyPermissions { path, mode });
        }
        let lines = text.lines().map(str::trim);
        let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
        let keys = lines.map(|line| {
            Some(Key::new(
                BASE64_STANDARD.decode(line).ok()?.try_into().ok()?,
            ))
        });
        match keys.collect::<Option<Vec<_>>>() {
            Some(keys) if !keys.is_empty() => Ok(Some(Self { keys })),
            _ => Err(StoreError::InvalidKeys(path)),
        }
    }

    pub(crate) fn save(&self, directory: &Path) -> Result<(), StoreError> {
        files::create_private_directory(directory).map_err(StoreError::io(directory))?;
        let mut text = HEADER.to_owned();
        for key in &self.keys {
            text.push_str(&BASE64_STANDARD.encode(key.bytes));
            text.push('\n');
        }
        let path = directory.join(FILE);
        files::write_atomically(&path, text.as_bytes(), 0o600).map_err(StoreError::io(&path))
    }

    /// Use a new key for new documents. The others stay for documents in snapshots.
    pub(crate) fn rotate(&mut self) -> Result<(), StoreError> {
        self.keys.insert(0, Key::generate()?);
        Ok(())
    }

    /// Add the keys that are missing here.
    pub(crate) fn extend(&mut self, other: Self) {
        for key in other.keys {
            if !self.keys.iter().any(|present| present.id == key.id) {
                self.keys.push(key);
            }
        }
    }

    /// Whether this is how a new document would be stored.
    pub(super) fn is_current(&self, stored: &str) -> bool {
        let id = split(stored).map(|(id, _)| id);
        id.is_some() && id == self.keys.first().map(|key| &*key.id)
    }

    /// Turn a document into the text for the datastore.
    pub(super) fn seal(&self, key: &ResourceKey, document: String) -> Result<String, StoreError> {
        if !is_protected(&key.group, &key.resource) {
            return Ok(document);
        }
        let current = self.keys.first().ok_or(StoreError::Encryption)?;
        let mut content = document.into_bytes();
        let nonce = current
            .cipher
            .seal_in_place_append_tag(context(key), &mut content)
            .map_err(|_| StoreError::Encryption)?;
        content.splice(0..0, *nonce.as_ref());
        let content = BASE64_STANDARD.encode(content);
        Ok(format!("{MARK}{}:{content}\"", current.id))
    }

    /// Turn the text in the datastore into the document. The key is that of the object, because
    /// nobody should be able to exchange the content of two Secrets.
    pub(super) fn open<'a>(
        &self,
        key: &ResourceKey,
        stored: &'a str,
    ) -> Result<Cow<'a, str>, StoreError> {
        // Earlier versions did not encrypt anything.
        if !is_protected(&key.group, &key.resource) || !stored.starts_with('"') {
            return Ok(stored.into());
        }
        let damaged = || StoreError::Undecipherable(key.clone());
        let (id, content) = split(stored).ok_or_else(damaged)?;
        let mut content = BASE64_STANDARD.decode(content).map_err(|_| damaged())?;
        let used = self.keys.iter().find(|key| key.id == id);
        let used = used.ok_or_else(|| StoreError::MissingKey(key.clone()))?;
        let (nonce, content) = content
            .split_first_chunk_mut::<NONCE_LEN>()
            .ok_or_else(damaged)?;
        let nonce = Nonce::assume_unique_for_key(*nonce);
        let document = used.cipher.open_in_place(nonce, context(key), content);
        let document = document.map_err(|_| damaged())?.to_vec();
        Ok(String::from_utf8(document).map_err(|_| damaged())?.into())
    }
}

/// Split the stored text into the name of the key and the content.
fn split(stored: &str) -> Option<(&str, &str)> {
    stored
        .strip_prefix(MARK)?
        .strip_suffix('"')?
        .split_once(':')
}

/// Names cannot contain slashes.
fn context(key: &ResourceKey) -> Aad<String> {
    let parts = [&*key.group, &key.resource, &key.namespace, &key.name];
    Aad::from(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str = r#"{"data":{"password":"c2VjcmV0"}}"#;

    fn key(resource: &str, name: &str) -> ResourceKey {
        ResourceKey::new("", resource, "a", name)
    }

    #[test]
    fn only_secrets_are_encrypted() {
        let ring = Keyring::generate().expect("generate");
        let secret = key("secrets", "s");
        let seal = |key| ring.seal(key, DOCUMENT.to_owned()).expect("seal");
        let stored = seal(&secret);
        assert!(!stored.contains("password"), "{stored}");
        assert!(ring.is_current(&stored));
        assert!(serde_json::from_str::<String>(&stored).is_ok());
        assert_ne!(stored, seal(&secret), "every document has its own nonce");
        assert_eq!(ring.open(&secret, &stored).expect("open"), DOCUMENT);
        assert_eq!(ring.open(&secret, DOCUMENT).expect("open"), DOCUMENT);
        let config = key("configmaps", "s");
        assert_eq!(seal(&config), DOCUMENT);
    }

    #[test]
    fn changed_documents_are_refused() {
        let ring = Keyring::generate().expect("generate");
        let secret = key("secrets", "s");
        let stored = ring.seal(&secret, DOCUMENT.to_owned()).expect("seal");
        let is_refused = |key: &ResourceKey, stored: &str| {
            matches!(ring.open(key, stored), Err(StoreError::Undecipherable(_)))
        };
        assert!(is_refused(&key("secrets", "other"), &stored));
        let at = stored.len() - 20;
        let other = if &stored[at..=at] == "A" { "B" } else { "A" };
        let mut changed = stored.clone();
        changed.replace_range(at..=at, other);
        assert!(is_refused(&secret, &changed));
        let (start, _) = stored.rsplit_once(':').expect("content");
        for stored in [
            &format!("{start}:AAAA\""),
            &format!("{start}:\""),
            "\"",
            "\"x\"",
        ] {
            assert!(is_refused(&secret, stored), "{stored}");
        }
        let result = Keyring::generate()
            .expect("generate")
            .open(&secret, &stored)
            .map(drop);
        assert!(matches!(result, Err(StoreError::MissingKey(_))));
    }

    #[test]
    fn earlier_keys_stay_for_old_documents() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let directory = directory.path().join("pki");
        assert!(Keyring::load(&directory).expect("load").is_none());
        let mut ring = Keyring::generate().expect("generate");
        let secret = key("secrets", "s");
        let stored = ring.seal(&secret, DOCUMENT.to_owned()).expect("seal");
        ring.rotate().expect("rotate");
        ring.save(&directory).expect("save");
        let ring = Keyring::load(&directory).expect("load").expect("keys");
        assert_eq!(ring.open(&secret, &stored).expect("open"), DOCUMENT);
        assert!(!ring.is_current(&stored));

        let mut other = Keyring::generate().expect("generate");
        other.extend(ring);
        other.extend(Keyring::load(&directory).expect("load").expect("keys"));
        assert_eq!(other.keys.len(), 3);
        assert_eq!(other.open(&secret, &stored).expect("open"), DOCUMENT);
    }

    #[test]
    fn unusable_files_are_errors() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let directory = directory.path();
        Keyring::generate()
            .expect("generate")
            .save(directory)
            .expect("save");
        let path = directory.join(FILE);
        let mode = fs::Permissions::from_mode(0o640);
        fs::set_permissions(&path, mode).expect("change the mode");
        let result = Keyring::load(directory).map(drop);
        assert!(matches!(
            result,
            Err(StoreError::KeyPermissions { mode: 0o640, .. })
        ));
        for text in ["", "# nothing\n", "c2hvcnQ=\n"] {
            files::write_atomically(&path, text.as_bytes(), 0o600).expect("write");
            let result = Keyring::load(directory).map(drop);
            assert!(matches!(result, Err(StoreError::InvalidKeys(_))), "{text}");
        }
    }
}
