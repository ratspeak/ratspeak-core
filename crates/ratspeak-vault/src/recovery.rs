//! The way back into an encrypted profile whose device key is gone, after a
//! restored backup or a cleared keystore: the recovery phrase, or an exported
//! key, of an identity in it.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::Duration;

use rns_identity::identity::Identity;

use crate::identity_text::{KeyBytes, key_from_phrase, parse_private_identity};
use crate::opened::{self, KeystoreChoice};
use crate::profile_key::{self, ProfileKeyError};

/// `ratspeak_runtime::owner_lock`'s, which every host holds.
const OWNER_LOCK_FILE: &str = ".ratspeak-host.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecoverError {
    #[error("not a recovery phrase or an identity's key")]
    NotAKey,
    #[error("a PIN is needed to open this backup, and this is not it")]
    BackupPin,
    #[error("no identity here has this phrase or key")]
    NoSuchIdentity,
    #[error("the device's keystore cannot be reached")]
    KeystoreUnavailable,
    #[error("a host is using the profile")]
    Busy,
    #[error("the profile's key file does not open")]
    Failed,
}

impl RecoverError {
    pub const ALL: [Self; 6] = [
        Self::NotAKey,
        Self::BackupPin,
        Self::NoSuchIdentity,
        Self::KeystoreUnavailable,
        Self::Busy,
        Self::Failed,
    ];

    /// Its name for an app.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::NotAKey => "not_a_key",
            Self::BackupPin => "backup_pin",
            Self::NoSuchIdentity => "no_such_identity",
            Self::KeystoreUnavailable => "keystore_unavailable",
            Self::Busy => "busy",
            Self::Failed => "failed",
        }
    }
}

impl From<ProfileKeyError> for RecoverError {
    fn from(error: ProfileKeyError) -> Self {
        match error {
            ProfileKeyError::WrongKey => Self::NoSuchIdentity,
            ProfileKeyError::KeystoreUnavailable(_) => Self::KeystoreUnavailable,
            _ => Self::Failed,
        }
    }
}

/// Open the profile at `data_root` with `secret`, a recovery phrase or an
/// exported identity (`pin` opens a protected one), and let this device open
/// it by itself from now on. No host may be serving it. Nothing in the
/// profile but its key file changes, and a refusal changes nothing.
pub fn recover(
    data_root: &Path,
    secret: &str,
    pin: Option<&str>,
    keystore: KeystoreChoice,
) -> Result<(), RecoverError> {
    let private_key = private_key_in(secret, pin)?;
    let hash = Identity::from_private_key(&private_key)
        .map_err(|_| RecoverError::NotAKey)?
        .hash;
    let app_dir = data_root.join(".ratspeak");
    if !profile_key::exists(&app_dir) {
        return Err(RecoverError::Failed);
    }
    // A host in this process may have it open.
    if matches!(opened::key(&app_dir), Ok(Some(_))) {
        return Ok(());
    }
    let _owner = own(data_root)?;
    opened::recover(&app_dir, &hex::encode(hash), &private_key, keystore)?;
    Ok(())
}

/// The profile's owner lock, through a handle of its own, so a host in this
/// process is refused like any other.
fn own(data_root: &Path) -> Result<File, RecoverError> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(data_root.join(OWNER_LOCK_FILE))
        .map_err(|_| RecoverError::Failed)?;
    match rns_identity::persistence::try_lock_exclusive(&file) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(RecoverError::Busy),
        // A filesystem that cannot lock is accepted, as a host accepts it.
        _ => Ok(file),
    }
}

fn private_key_in(secret: &str, pin: Option<&str>) -> Result<KeyBytes, RecoverError> {
    if let Some(key) = key_from_phrase(secret) {
        return Ok(key);
    }
    // One passcode check at a time: this waits for another to end.
    let job = loop {
        match crate::try_acquire_job() {
            Ok(job) => break job,
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let protected = secret.trim_start().starts_with('{');
    parse_private_identity(secret.as_bytes(), pin, &job)
        .map(|parsed| parsed.key_bytes)
        .map_err(|_| {
            if protected {
                RecoverError::BackupPin
            } else {
                RecoverError::NotAKey
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHRASE: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";
    const OTHER: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    /// A profile one identity belongs to, whose device key is lost.
    fn lost_profile() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path().join(".ratspeak");
        std::fs::create_dir(&app_dir).unwrap();
        opened::key_or_new(&app_dir, KeystoreChoice::File).unwrap();
        opened::admit(&app_dir, &key_from_phrase(PHRASE).unwrap()).unwrap();
        std::fs::remove_file(app_dir.join("device.key")).unwrap();
        opened::forget(&app_dir);
        assert!(!opens(root.path()));
        root
    }

    /// Whether this device opens it by itself.
    fn opens(root: &Path) -> bool {
        let app_dir = root.join(".ratspeak");
        opened::forget(&app_dir);
        matches!(opened::key(&app_dir), Ok(Some(_)))
    }

    fn try_with(root: &Path, secret: &str) -> Result<(), RecoverError> {
        recover(root, secret, None, KeystoreChoice::File)
    }

    #[test]
    fn a_phrase_opens_the_profile_and_the_device_opens_it_after() {
        let root = lost_profile();
        let key_file = root.path().join(".ratspeak").join(profile_key::KEY_FILE);
        let before = std::fs::read(&key_file).unwrap();
        for (secret, refused) in [
            ("", RecoverError::NotAKey),
            ("legal winner", RecoverError::NotAKey),
            (OTHER, RecoverError::NoSuchIdentity),
        ] {
            assert_eq!(try_with(root.path(), secret), Err(refused), "{secret}");
        }
        assert_eq!(std::fs::read(&key_file).unwrap(), before);
        assert!(!opens(root.path()));

        // As a person types it.
        let typed = format!("  {}\n", PHRASE.to_uppercase().replace(' ', "  "));
        try_with(root.path(), &typed).unwrap();
        assert!(opens(root.path()));
    }

    #[test]
    fn an_exported_key_opens_the_profile_too() {
        let root = lost_profile();
        let key = key_from_phrase(PHRASE).unwrap();
        try_with(root.path(), &hex::encode(&key[..])).unwrap();
        assert!(opens(root.path()));
    }

    #[test]
    fn a_served_profile_is_left_alone() {
        let root = lost_profile();
        // Another process's host.
        let lock = File::create(root.path().join(".ratspeak-host.lock")).unwrap();
        rns_identity::persistence::try_lock_exclusive(&lock).unwrap();
        assert_eq!(try_with(root.path(), PHRASE), Err(RecoverError::Busy));
        assert!(!opens(root.path()));
        drop(lock);
        try_with(root.path(), PHRASE).unwrap();
        // One that opens has nothing to recover.
        try_with(root.path(), OTHER).unwrap();
    }
}
