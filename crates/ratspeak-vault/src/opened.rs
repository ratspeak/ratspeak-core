//! The profile keys this process holds open. A key opens from its file the
//! first time something needs it, so a stopped profile's readers, a staged
//! one's, and the host's all find it the same way.

use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use rns_identity::identity::Identity;

use crate::native::NativeKeystore;
pub use crate::profile_key::passcode::Left;
use crate::profile_key::passcode::{self, PasscodeError};
use crate::profile_key::{self, FileKeystore, Keystore, ProfileKey, ProfileKeyError};
use crate::{VaultError, VaultJob, boot};

/// Where a new profile's device secret goes. Opening needs no choice: the
/// key file names its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeystoreChoice {
    /// The device's keystore, for the apps.
    Native,
    /// A private file in the profile, for a host that has none to use.
    #[default]
    File,
}

impl KeystoreChoice {
    /// The apps' own: the device's keystore, or a file for a debug build,
    /// whose signature changes with every compile.
    pub fn for_apps() -> Self {
        if cfg!(debug_assertions) {
            Self::File
        } else {
            Self::Native
        }
    }
}

/// Where SQLite's header says how much of each page it leaves alone:
/// SQLCipher's IV and HMAC-SHA512.
const RESERVED_AT: usize = 20;
const CIPHER_RESERVED: u8 = 16 + 64;

/// Whether the file at `path` is an encrypted database; `None` when there is
/// no database there yet.
pub fn is_encrypted(path: &Path) -> io::Result<Option<bool>> {
    let mut header = [0; 32];
    match std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header)) {
        Ok(()) => Ok(Some(header[RESERVED_AT] == CIPHER_RESERVED)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn held() -> std::sync::MutexGuard<'static, HashMap<PathBuf, ProfileKey>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, ProfileKey>>> = OnceLock::new();
    HELD.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The key of the profile in `app_dir` (its `.ratspeak`); `None` for one that
/// has none.
pub fn key(app_dir: &Path) -> Result<Option<ProfileKey>, ProfileKeyError> {
    let dir = match app_dir.canonicalize() {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if let Some(key) = held().get(&dir) {
        return Ok(Some(key.clone()));
    }
    let file = FileKeystore::beside(&dir);
    let stores: [&dyn Keystore; 2] = [&NativeKeystore, &file];
    let opened = match profile_key::open(&dir, &stores) {
        Err(ProfileKeyError::PasscodeNeeded) => {
            let kept = match boot::id() {
                Some(boot) => passcode::opened(&dir, &stores, &boot)?,
                None => None,
            };
            Some(kept.ok_or(ProfileKeyError::PasscodeNeeded)?.0)
        }
        opened => opened?,
    };
    if let Some(key) = &opened {
        held().insert(dir, key.clone());
    }
    Ok(opened)
}

/// Make the profile in `app_dir` its key, or open the one it has.
pub fn key_or_new(app_dir: &Path, keystore: KeystoreChoice) -> Result<ProfileKey, ProfileKeyError> {
    if let Some(key) = key(app_dir)? {
        return Ok(key);
    }
    let dir = app_dir.canonicalize()?;
    let key = with_store(&dir, keystore, |store| profile_key::create(&dir, store))?;
    held().insert(dir, key.clone());
    Ok(key)
}

/// Open the profile in `app_dir` with the private key of its identity `hash`,
/// and let this device open it from now on.
pub fn recover(
    app_dir: &Path,
    hash: &str,
    private_key: &[u8],
    keystore: KeystoreChoice,
) -> Result<ProfileKey, ProfileKeyError> {
    let dir = app_dir.canonicalize()?;
    let key = with_store(&dir, keystore, |store| {
        profile_key::recover(&dir, hash, private_key, store)
    })?;
    held().insert(dir, key.clone());
    Ok(key)
}

/// [`recover`] into whichever keystore the profile already uses.
pub fn recover_in_place(
    app_dir: &Path,
    hash: &str,
    private_key: &[u8],
) -> Result<ProfileKey, ProfileKeyError> {
    let dir = app_dir.canonicalize()?;
    let file = FileKeystore::beside(&dir);
    let store = profile_key::store_of(&dir, &[&NativeKeystore, &file])?;
    let key = profile_key::recover(&dir, hash, private_key, store)?;
    held().insert(dir, key.clone());
    Ok(key)
}

/// Open the profile in `app_dir` with the passcode someone typed, for this
/// and later processes until the device restarts.
pub fn unlock(app_dir: &Path, typed: &str) -> Result<ProfileKey, PasscodeError> {
    let dir = app_dir.canonicalize().map_err(ProfileKeyError::from)?;
    let file = FileKeystore::beside(&dir);
    let key = passcode::open(&dir, &[&NativeKeystore, &file], typed, boot::uptime())?;
    held().insert(dir.clone(), key.clone());
    set_left(&dir, Left::Open)?;
    Ok(key)
}

/// Whether the profile in `app_dir` has a passcode.
pub fn has_passcode(app_dir: &Path) -> Result<bool, ProfileKeyError> {
    passcode::is_set(app_dir)
}

/// Whether that passcode is digits alone; `None` when it was never noted.
pub fn passcode_is_digits(app_dir: &Path) -> Result<Option<bool>, ProfileKeyError> {
    passcode::is_digits(app_dir)
}

/// How the app was left when a host last ran; `Locked` if the device restarted
/// since. `Open` without a passcode.
pub fn was_left(app_dir: &Path) -> Result<Left, ProfileKeyError> {
    if !passcode::is_set(app_dir)? {
        return Ok(Left::Open);
    }
    let file = FileKeystore::beside(app_dir);
    let kept = match boot::id() {
        Some(boot) => passcode::opened(app_dir, &[&NativeKeystore, &file], &boot)?,
        None => None,
    };
    Ok(kept.map_or(Left::Locked, |(_, left)| left))
}

/// The open profile in `app_dir` stays open for the next host, and says how
/// the app was left.
pub fn set_left(app_dir: &Path, left: Left) -> Result<(), ProfileKeyError> {
    let (dir, key) = opened_here(app_dir)?;
    let file = FileKeystore::beside(&dir);
    let boot = boot::id()
        .ok_or_else(|| ProfileKeyError::KeystoreUnavailable("this boot has no id".into()))?;
    passcode::keep_opened(&dir, &key, left, &[&NativeKeystore, &file], &boot)
}

/// How many wrong passcodes were typed, and how long until another try.
pub fn passcode_wait(app_dir: &Path) -> Result<(u32, Duration), PasscodeError> {
    let file = FileKeystore::beside(app_dir);
    passcode::waiting(app_dir, &[&NativeKeystore, &file], boot::uptime())
}

/// From now on the open profile in `app_dir` opens only with `chosen`.
pub fn set_passcode(app_dir: &Path, chosen: &str) -> Result<(), PasscodeError> {
    let (dir, key) = opened_here(app_dir)?;
    let file = FileKeystore::beside(&dir);
    let store = profile_key::store_of(&dir, &[&NativeKeystore, &file])?;
    passcode::set(&dir, &key, chosen, store)?;
    set_left(&dir, Left::Open)?;
    Ok(())
}

/// The open profile in `app_dir` needs no passcode any more.
pub fn remove_passcode(app_dir: &Path) -> Result<(), ProfileKeyError> {
    let (dir, key) = opened_here(app_dir)?;
    let file = FileKeystore::beside(&dir);
    let store = profile_key::store_of(&dir, &[&NativeKeystore, &file])?;
    passcode::remove(&dir, &key, store)
}

/// Open `hash`, an identity still under a PIN of its own, and end that PIN:
/// it becomes the passcode of an encrypted profile that has none, and the
/// identity opens with the profile from now on. In a plain profile the
/// identity keeps its PIN, and the answer says false.
pub fn fold_pin(
    app_dir: &Path,
    hash: &str,
    pin: &str,
    job: &VaultJob,
) -> Result<(Identity, bool), PasscodeError> {
    let home = app_dir.join("identities").join(hash);
    let prepared = job
        .prepare_unprotection(&home, pin)
        .map_err(PasscodeError::Unchecked)?;
    let identity = Identity::from_private_key(prepared.key()).map_err(|_| {
        PasscodeError::Unchecked(VaultError::InvalidFormat("private identity".into()))
    })?;
    if hex::encode(identity.hash) != hash {
        return Err(PasscodeError::Unchecked(VaultError::InvalidFormat(
            "vault identity does not match selected profile".into(),
        )));
    }
    let encrypted = key(app_dir)?.is_some();
    if encrypted {
        admit(app_dir, prepared.key())?;
        // First, so the key is never left with no PIN at all.
        if !passcode::is_set(app_dir)? {
            set_passcode(app_dir, pin)?;
        }
        job.commit_unprotection(prepared)
            .map_err(PasscodeError::Unchecked)?;
    }
    Ok((identity, encrypted))
}

/// [`fold_pin`] every other identity that `passcode` opens too. One it does
/// not open has not been tried: that is no miss.
/// Has every PIN of an identity's own that `passcode` may be stretched, where
/// the app does that, so that [`fold_same_pins`] then can check them.
pub fn stretch_for_pins(app_dir: &Path, passcode: &str) -> Result<(), PasscodeError> {
    let homes = std::fs::read_dir(app_dir.join("identities"));
    let vaults = homes
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|home| crate::read_vault(&home.path().join("identity.enc")).ok());
    let mut asked = Ok(());
    for vault in vaults {
        if let Err(error) = vault.stretched(passcode) {
            asked = Err(PasscodeError::Unchecked(error));
        }
    }
    asked
}

pub fn fold_same_pins(app_dir: &Path, passcode: &str, job: &VaultJob) {
    let Ok(entries) = std::fs::read_dir(app_dir.join("identities")) else {
        return;
    };
    for home in entries.flatten().map(|entry| entry.path()) {
        let (Ok(vault), Some(hash)) = (
            crate::read_vault(&home.join("identity.enc")),
            home.file_name().and_then(|name| name.to_str()),
        ) else {
            continue;
        };
        if job.decrypt_identity(passcode, &vault).is_ok()
            && let Err(error) = fold_pin(app_dir, hash, passcode, job)
        {
            tracing::warn!(
                reason = "pin_not_folded",
                kind = error.reason(),
                "an identity keeps its PIN until it is next opened"
            );
        }
    }
}

/// The next host asks for the passcode even if this device stays on.
pub fn forget_unlocked(app_dir: &Path) -> Result<(), ProfileKeyError> {
    passcode::forget_opened(app_dir)
}

/// Its key, only when this process already holds it.
fn opened_here(app_dir: &Path) -> Result<(PathBuf, ProfileKey), ProfileKeyError> {
    let dir = app_dir.canonicalize()?;
    let key = held().get(&dir).cloned();
    Ok((dir, key.ok_or(ProfileKeyError::PasscodeNeeded)?))
}

/// Let a software identity open the profile it belongs to, if that has a key.
pub fn admit(app_dir: &Path, private_key: &[u8]) -> Result<(), ProfileKeyError> {
    let Some(key) = key(app_dir)? else {
        return Ok(());
    };
    let hash = Identity::from_private_key(private_key)
        .map_err(|_| ProfileKeyError::WrongKey)?
        .hash;
    profile_key::add_identity(app_dir, &key, &hex::encode(hash), private_key)
}

/// [`admit`] every identity whose key can be read now. One under a PIN joins
/// when it is unlocked.
pub fn admit_readable(app_dir: &Path) -> Result<(), ProfileKeyError> {
    let entries = match std::fs::read_dir(app_dir.join("identities")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let file = entry?.path().join("identity");
        if !file.is_file() {
            continue;
        }
        let Ok(private_key) = crate::read_plain_identity_key(&file) else {
            tracing::warn!(
                reason = "identity_unreadable",
                "an identity's key did not read"
            );
            continue;
        };
        match admit(app_dir, &private_key[..]) {
            Err(ProfileKeyError::WrongKey) => {
                tracing::warn!(reason = "identity_invalid", "an identity's key is not one");
            }
            done => done?,
        }
    }
    Ok(())
}

/// Whether the profile's device key has a copy in iCloud Keychain; `None`
/// where nothing syncs one.
pub fn is_synced(app_dir: &Path) -> Result<Option<bool>, ProfileKeyError> {
    profile_key::is_synced(app_dir, &NativeKeystore)
}

/// Keep that copy, or delete every device's.
pub fn set_synced(app_dir: &Path, synced: bool) -> Result<(), ProfileKeyError> {
    profile_key::set_synced(app_dir, &NativeKeystore, synced)
}

fn with_store<T>(
    dir: &Path,
    choice: KeystoreChoice,
    run: impl Fn(&dyn Keystore) -> Result<T, ProfileKeyError>,
) -> Result<T, ProfileKeyError> {
    let file = FileKeystore::beside(dir);
    if choice == KeystoreChoice::File {
        return run(&file);
    }
    match run(&NativeKeystore) {
        // A Linux computer may have no keyring, or none before anyone signs in.
        Err(ProfileKeyError::KeystoreUnavailable(_)) if cfg!(target_os = "linux") => {
            tracing::warn!(
                reason = "no_keyring",
                "keeping the profile's device key in a file beside it"
            );
            run(&file)
        }
        done => done,
    }
}

/// Forget the key of the profile in `app_dir`: before another profile takes
/// its place. Databases already open keep working.
pub fn forget(app_dir: &Path) {
    if let Ok(dir) = app_dir.canonicalize() {
        held().remove(&dir);
    }
}

/// The profile in `app_dir`, which is not the one in `live`, is being deleted:
/// this device forgets its key.
pub fn discard(app_dir: &Path, live: &Path) {
    forget(app_dir);
    let gone = profile_key::name(app_dir).and_then(|name| {
        if name.is_none() || name == profile_key::name(live)? {
            return Ok(());
        }
        profile_key::discard(app_dir, &NativeKeystore)
    });
    if let Err(error) = gone {
        tracing::warn!(
            reason = "device_key_left",
            kind = error.kind(),
            "a deleted profile's key stays in the keystore"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_opens_once_made_and_again_after_it_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        assert!(key(dir.path()).unwrap().is_none());
        assert!(key(&dir.path().join("nowhere")).unwrap().is_none());
        let made = key_or_new(dir.path(), KeystoreChoice::File).unwrap();
        for _ in 0..2 {
            let opened = key(dir.path()).unwrap().unwrap();
            assert_eq!(opened.database(), made.database());
            forget(dir.path());
        }
        let again = key_or_new(dir.path(), KeystoreChoice::File).unwrap();
        assert_eq!(again.database(), made.database());
    }

    #[test]
    fn another_profile_in_its_place_opens_with_its_own_key() {
        let root = tempfile::tempdir().unwrap();
        let (live, staged) = (root.path().join("live"), root.path().join("staged"));
        for dir in [&live, &staged] {
            std::fs::create_dir(dir).unwrap();
        }
        key_or_new(&live, KeystoreChoice::File).unwrap();
        let theirs = key_or_new(&staged, KeystoreChoice::File).unwrap();
        forget(&live);
        forget(&staged);
        std::fs::remove_dir_all(&live).unwrap();
        std::fs::rename(&staged, &live).unwrap();
        assert_eq!(key(&live).unwrap().unwrap().database(), theirs.database());
    }

    #[test]
    fn an_identity_opens_the_profile_when_its_device_key_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let made = key_or_new(dir.path(), KeystoreChoice::File).unwrap();
        let identity = Identity::new();
        let hash = hex::encode(identity.hash);
        let private_key = identity.get_private_key().unwrap();
        let home = dir.path().join("identities").join(&hash);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("identity"), &private_key[..]).unwrap();
        // One that cannot be read does not stop the rest.
        let broken = dir.path().join("identities/broken");
        std::fs::create_dir(&broken).unwrap();
        std::fs::write(broken.join("identity"), b"short").unwrap();
        admit_readable(dir.path()).unwrap();
        assert_eq!(
            profile_key::identities(dir.path()).unwrap(),
            std::slice::from_ref(&hash)
        );

        std::fs::remove_file(dir.path().join("device.key")).unwrap();
        forget(dir.path());
        assert!(matches!(
            key(dir.path()),
            Err(ProfileKeyError::NotOnThisDevice)
        ));
        let found = recover(dir.path(), &hash, &private_key[..], KeystoreChoice::File).unwrap();
        assert_eq!(found.database(), made.database());
        forget(dir.path());
        assert_eq!(
            key(dir.path()).unwrap().unwrap().database(),
            made.database()
        );

        profile_key::remove_identities(dir.path()).unwrap();
        assert!(profile_key::identities(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn a_passcode_is_needed_again_once_the_key_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let made = key_or_new(dir.path(), KeystoreChoice::File).unwrap();
        set_passcode(dir.path(), "tidal-88").unwrap();
        assert!(key(dir.path()).unwrap().is_some());
        for left in [Left::Open, Left::Locked, Left::Typed] {
            set_left(dir.path(), left).unwrap();
            forget(dir.path());
            assert!(key(dir.path()).unwrap().is_some());
            assert_eq!(was_left(dir.path()).unwrap(), left);
        }
        passcode::forget_opened(dir.path()).unwrap();
        assert_eq!(was_left(dir.path()).unwrap(), Left::Locked);
        forget(dir.path());
        assert!(matches!(
            key_or_new(dir.path(), KeystoreChoice::File),
            Err(ProfileKeyError::PasscodeNeeded)
        ));
        assert!(remove_passcode(dir.path()).is_err());
        // Another process would have opened it: this boot's copy stays.
        passcode::forget_opened(dir.path()).unwrap();
        assert!(unlock(dir.path(), "wrong-1").is_err());
        assert_eq!(passcode_wait(dir.path()).unwrap(), (1, Duration::ZERO));
        let opened = unlock(dir.path(), "tidal-88").unwrap();
        assert_eq!(opened.database(), made.database());
        remove_passcode(dir.path()).unwrap();
        forget(dir.path());
        assert!(key(dir.path()).unwrap().is_some());
        assert_eq!(was_left(dir.path()).unwrap(), Left::Open);
    }

    #[test]
    fn an_identitys_pin_becomes_the_passcode_and_the_same_one_elsewhere_joins() {
        let _serial = crate::tests::TEST_LOCK.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        let job = crate::try_acquire_job().unwrap();
        let add = |pin: &str| {
            let identity = Identity::new();
            let hash = hex::encode(identity.hash);
            let home = app.join("identities").join(&hash);
            std::fs::create_dir_all(&home).unwrap();
            let key = identity.get_private_key().unwrap();
            std::fs::write(home.join("identity"), &key[..]).unwrap();
            job.protect_identity(&home, pin, None).unwrap();
            (hash, home)
        };
        let (first, first_home) = add("old-pin");
        // A plain profile has nothing to fold into.
        fold_pin(app, &first, "old-pin", &job).unwrap();
        assert!(first_home.join("identity.enc").exists());

        key_or_new(app, KeystoreChoice::File).unwrap();
        let ((_, same_home), (other, other_home)) = (add("old-pin"), add("another-pin"));
        assert!(fold_pin(app, &first, "wrong-pin", &job).is_err());
        assert!(!has_passcode(app).unwrap());
        fold_pin(app, &first, "old-pin", &job).unwrap();
        fold_same_pins(app, "old-pin", &job);
        assert!(has_passcode(app).unwrap());
        for home in [&first_home, &same_home] {
            assert!(!home.join("identity.enc").exists());
            assert!(crate::read_identity(&home.join("identity")).is_ok());
        }
        assert!(other_home.join("identity.enc").exists());
        assert!(!other_home.join("pin-attempts").exists());
        assert_eq!(profile_key::identities(app).unwrap().len(), 2);

        // A different PIN joins without changing the passcode.
        fold_pin(app, &other, "another-pin", &job).unwrap();
        assert_eq!(profile_key::identities(app).unwrap().len(), 3);
        passcode::forget_opened(app).unwrap();
        forget(app);
        assert!(unlock(app, "another-pin").is_err());
        unlock(app, "old-pin").unwrap();
    }

    #[test]
    #[ignore = "uses this computer's own keystore, and removes what it adds"]
    fn the_devices_keystore_keeps_a_profiles_secret() {
        let profile = format!("test-{}", uuid::Uuid::new_v4().simple());
        assert!(NativeKeystore.read(&profile).is_err());
        NativeKeystore.write(&profile, &[7; 32]).unwrap();
        let read = NativeKeystore.read(&profile);
        NativeKeystore.delete(&profile).unwrap();
        assert_eq!(*read.unwrap(), [7; 32]);
        assert!(matches!(
            NativeKeystore.read(&profile),
            Err(profile_key::KeystoreError::Missing)
        ));
    }
}
