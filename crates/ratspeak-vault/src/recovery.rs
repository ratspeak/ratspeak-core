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
use crate::profile_key::passcode::PasscodeError;
use crate::profile_key::{self, ProfileKeyError};
use crate::{VaultError, VaultJob};

/// `ratspeak_runtime::owner_lock`'s, which every host holds.
const OWNER_LOCK_FILE: &str = ".ratspeak-host.lock";

/// What a host keeps at the top of its data root
/// (`ratspeak_host::host::PROFILE_ENTRIES`). The profile itself goes last:
/// without its markers it still reads as one.
pub const PROFILE_ENTRIES: [&str; 4] = [
    "browser-access",
    ".ratspeak-namespace-witness",
    ".ratspeak-namespace-ready",
    ".ratspeak",
];
/// A profile left behind by [`start_over`] until it is deleted.
const ABANDONED: &str = ".ratspeak-abandoned";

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

/// End the passcode of the profile in `app_dir`, which this process may have
/// open, with `secret`, as [`recover`] takes it. A refusal changes nothing.
pub fn end_passcode(app_dir: &Path, secret: &str, pin: Option<&str>) -> Result<(), RecoverError> {
    let private_key = private_key_in(secret, pin)?;
    let hash = Identity::from_private_key(&private_key)
        .map_err(|_| RecoverError::NotAKey)?
        .hash;
    opened::recover_in_place(app_dir, &hex::encode(hash), &private_key)?;
    Ok(())
}

/// Open the profile at `data_root` with the passcode someone typed, so the
/// next host does and is not locked. No host may be serving it.
pub fn unlock(data_root: &Path, typed: &str) -> Result<(), PasscodeError> {
    let _owner = own(data_root).map_err(|_| PasscodeError::Unchecked(VaultError::Busy))?;
    let _job = job();
    let app_dir = data_root.join(".ratspeak");
    opened::unlock(&app_dir, typed)?;
    opened::set_left(&app_dir, opened::Left::Typed)?;
    Ok(())
}

/// Whether the profile at `data_root` opens by now: iCloud Keychain can bring
/// its key after the app. False while a host serves it.
pub fn opens(data_root: &Path) -> bool {
    let Ok(_owner) = own(data_root) else {
        return false;
    };
    matches!(opened::key(&data_root.join(".ratspeak")), Ok(Some(_)))
}

/// Delete the profile at `data_root`, which nothing here opens, so the next
/// host begins a new one. One that opens after all is kept, and that host
/// serves it. Its synced keys stay: another device may still use them.
pub fn start_over(data_root: &Path) -> Result<(), RecoverError> {
    let owner = own(data_root)?;
    let app_dir = data_root.join(".ratspeak");
    match opened::key(&app_dir) {
        Ok(Some(_)) => return Ok(()),
        Err(
            ProfileKeyError::NotOnThisDevice
            | ProfileKeyError::PasscodeNeeded
            | ProfileKeyError::Damaged(_),
        ) => {}
        Ok(None)
            if matches!(
                opened::is_encrypted(&app_dir.join("ratspeak.db")),
                Ok(Some(true))
            ) => {}
        Ok(None) => return Err(RecoverError::Failed),
        Err(error) => return Err(error.into()),
    }
    let abandoned = data_root.join(ABANDONED);
    delete_abandoned(data_root)
        .and_then(|()| std::fs::create_dir(&abandoned))
        .map_err(|_| RecoverError::Failed)?;
    for entry in PROFILE_ENTRIES {
        match std::fs::rename(data_root.join(entry), abandoned.join(entry)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(RecoverError::Failed);
            }
            _ => {}
        }
    }
    opened::forget(&app_dir);
    // iOS ends a suspended app that holds a lock, and deleting can take a while.
    drop(owner);
    if let Err(error) = delete_abandoned(data_root) {
        tracing::warn!(
            reason = "abandoned_profile_left",
            kind = ?error.kind(),
            "a deleted profile is not gone yet; the next start tries again"
        );
    }
    Ok(())
}

/// Finish what [`start_over`] was stopped in.
pub fn delete_abandoned(data_root: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(data_root.join(ABANDONED)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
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

/// One passcode check at a time: this waits for another to end.
fn job() -> VaultJob {
    loop {
        match crate::try_acquire_job() {
            Ok(job) => return job,
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn private_key_in(secret: &str, pin: Option<&str>) -> Result<KeyBytes, RecoverError> {
    if let Some(key) = key_from_phrase(secret) {
        return Ok(key);
    }
    let job = job();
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
        opened::forget(&root.join(".ratspeak"));
        super::opens(root)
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

    fn names(root: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn starting_over_deletes_only_a_profile_nothing_opens() {
        let root = lost_profile();
        let keep = [".ratspeak-host.lock", ".ratspeak-host.off"];
        std::fs::write(root.path().join(keep[1]), "").unwrap();
        for entry in &PROFILE_ENTRIES[..3] {
            std::fs::write(root.path().join(entry), "").unwrap();
        }
        // One that opens is kept whole.
        try_with(root.path(), PHRASE).unwrap();
        let before = names(root.path());
        start_over(root.path()).unwrap();
        assert_eq!(names(root.path()), before);
        assert!(opens(root.path()));

        let app_dir = root.path().join(".ratspeak");
        std::fs::remove_file(app_dir.join("device.key")).unwrap();
        opened::forget(&app_dir);
        // One a host serves too.
        let lock = File::create(root.path().join(keep[0])).unwrap();
        rns_identity::persistence::try_lock_exclusive(&lock).unwrap();
        assert_eq!(start_over(root.path()), Err(RecoverError::Busy));
        drop(lock);
        assert_eq!(names(root.path()), before);

        // What an earlier try left goes as well.
        std::fs::create_dir_all(root.path().join(ABANDONED).join(".ratspeak")).unwrap();
        start_over(root.path()).unwrap();
        assert_eq!(names(root.path()), keep);
        // A new profile begins there.
        std::fs::create_dir(&app_dir).unwrap();
        opened::key_or_new(&app_dir, KeystoreChoice::File).unwrap();
        assert!(opens(root.path()));
    }

    #[test]
    fn starting_over_leaves_a_plain_profile_and_an_empty_folder() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(start_over(root.path()), Err(RecoverError::Failed));
        let database = root.path().join(".ratspeak/ratspeak.db");
        std::fs::create_dir(database.parent().unwrap()).unwrap();
        let mut header = [0; 100];
        std::fs::write(&database, header).unwrap();
        assert_eq!(start_over(root.path()), Err(RecoverError::Failed));
        assert!(database.exists());
        // An encrypted one whose key files are gone can never open.
        header[20] = 80;
        std::fs::write(&database, header).unwrap();
        start_over(root.path()).unwrap();
        assert!(!database.exists());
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
