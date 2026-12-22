//! Encryption at rest, once per start: the profile gets its key, and a
//! database still plain is encrypted before anything opens it. Runs under the
//! owner lock.

use std::path::Path;

use ratspeak_vault::opened::{self, KeystoreChoice};
use ratspeak_vault::profile_key::{self, ProfileKeyError};
use ratspeak_vault::stored::StoredFiles;

use ratspeak_runtime::rns_config;

use crate::db::adoption;
use crate::db::cipher::{self, DbKey, EncryptError};

/// Why a profile is served plain this time; the next start tries again.
#[derive(Debug, thiserror::Error)]
pub enum Unprotected {
    #[error("no key: {0}")]
    Key(#[from] ProfileKeyError),
    #[error("the database: {0}")]
    Database(#[from] EncryptError),
}

impl Unprotected {
    /// `keystore`, `no_space`, or `failed`.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Key(ProfileKeyError::KeystoreUnavailable(_)) => "keystore",
            Self::Database(EncryptError::NoSpace { .. }) => "no_space",
            _ => "failed",
        }
    }

    /// Bytes still to free before the database can be encrypted.
    pub fn short_by(&self) -> Option<u64> {
        match self {
            Self::Database(EncryptError::NoSpace { needed, available }) => {
                Some(needed.saturating_sub(*available))
            }
            _ => None,
        }
    }
}

/// Fail now, with the reason, if `data_root`'s database is encrypted and its
/// key does not open.
pub fn check(data_root: &Path) -> Result<(), ProfileKeyError> {
    if cipher::profile_encrypted(data_root)? != Some(true) {
        return Ok(());
    }
    match opened::key(&data_root.join(".ratspeak"))? {
        Some(_) => Ok(()),
        None => Err(ProfileKeyError::Damaged("it is missing".into())),
    }
}

/// Give the profile at `data_root` a key and an encrypted database; its
/// `.ratspeak` exists. `encrypting` hears the size of one about to be
/// converted. A failure leaves the profile plain and working, with no key:
/// files are sealed only beside an encrypted database, so a key a plain one
/// has is never the only way to anything.
pub fn protect(
    data_root: &Path,
    keystore: KeystoreChoice,
    encrypting: &mut dyn FnMut(u64),
) -> Result<(), Unprotected> {
    let app_dir = data_root.join(".ratspeak");
    let plain = cipher::profile_encrypted(data_root).map_err(ProfileKeyError::from)? == Some(false);
    encrypt(data_root, &app_dir, plain, keystore, encrypting).inspect_err(|_| {
        if plain && matches!(cipher::profile_encrypted(data_root), Ok(Some(false))) {
            opened::forget(&app_dir);
            if let Err(error) = profile_key::remove(&app_dir) {
                tracing::warn!(
                    reason = "unused_key_left",
                    kind = error.kind(),
                    "could not remove the unused key"
                );
            }
        }
    })?;
    seal_keys(&app_dir);
    // The 1.x copy is plain, and no use beside an encrypted profile.
    if let Err(error) = adoption::remove_copy(data_root) {
        tracing::warn!(
            reason = "plain_copy_left",
            kind = ?error.kind(),
            "could not remove the 1.x copy; the next start tries again"
        );
    }
    Ok(())
}

fn encrypt(
    data_root: &Path,
    app_dir: &Path,
    plain: bool,
    keystore: KeystoreChoice,
    encrypting: &mut dyn FnMut(u64),
) -> Result<(), Unprotected> {
    let key = match opened::key_or_new(app_dir, keystore) {
        // Nothing is encrypted under a key while the database is plain: an
        // earlier try stopped after making one that is lost since.
        Err(ProfileKeyError::NotOnThisDevice | ProfileKeyError::Damaged(_)) if plain => {
            tracing::warn!(reason = "unused_key_lost", "making the profile a new key");
            profile_key::remove(app_dir)?;
            opened::key_or_new(app_dir, keystore)?
        }
        key => key?,
    };
    // Before anything is encrypted, so no lost keystore can lose the messages.
    opened::admit_readable(app_dir)?;
    if plain {
        let database = app_dir.join("ratspeak.db");
        encrypting(std::fs::metadata(&database).map_or(0, |meta| meta.len()));
        cipher::encrypt(data_root, &DbKey::of(&key))?;
        tracing::info!("encrypted the profile's database");
    }
    Ok(())
}

/// Seal what is still plain of the identity, ratchet, and hub keys, the
/// phrases, and on phones the Reticulum config. One that fails
/// works as it is, and the next start tries again.
fn seal_keys(app_dir: &Path) {
    let mut left = 0;
    let mut count = |done: bool| left += usize::from(!done);
    count(ratspeak_vault::seal_identity_key(&app_dir.join("identity")).is_ok());
    count(seal_reticulum(&app_dir.join("reticulum")));
    for dir in entries(&app_dir.join("identities")) {
        if dir.is_dir() {
            count(ratspeak_vault::seal_identity(&dir).is_ok());
            count(ratspeak_runtime::lxmf::seal_ratchets(&dir).is_ok());
            count(seal_reticulum(&dir.join("reticulum")));
        }
    }
    for key in entries(&app_dir.join("channel_hub")) {
        let hub = key
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("hub_identity_"));
        if hub {
            count(ratspeak_vault::seal_identity_key(&key).is_ok());
        }
    }
    if left > 0 {
        tracing::warn!(
            reason = "keys_left_plain",
            left,
            "some keys are not sealed yet"
        );
    }
}

/// Its transport identity stays plain, like the routing tables beside it: it
/// names a node on the network, not a person.
fn seal_reticulum(config_dir: &Path) -> bool {
    let config = rns_config::seal_config(config_dir).is_ok();
    let bridge = config_dir.join("storage").join("identities").join("bridge");
    config && ratspeak_vault::seal_identity_key(&bridge).is_ok()
}

fn entries(dir: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect()
}

/// Seal the attachments and message archives still plain, while the host
/// serves; `carry_on` is asked after each. A stop loses nothing: every file
/// reads in either form, and the next start carries on.
pub fn seal_files(data_root: &Path, carry_on: &dyn Fn() -> bool) {
    let app_dir = data_root.join(".ratspeak");
    if !matches!(cipher::profile_encrypted(data_root), Ok(Some(true))) {
        return;
    }
    let mut sealed = 0;
    let mut failed = 0;
    let mut dirs = vec![app_dir.join("files")];
    // Beside each identity's folder lies a marker file.
    for identity in entries(&app_dir.join("identities")) {
        if !identity.is_dir() {
            continue;
        }
        dirs.push(identity.join("files"));
        let Some(hash) = identity.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if carry_on() && ratspeak_runtime::seal_archives(&app_dir, hash).is_err() {
            failed += 1;
        }
    }
    for dir in dirs {
        let done = StoredFiles::at(&dir).and_then(|files| files.seal_plain(&mut || carry_on()));
        match done {
            Ok(count) => sealed += count,
            Err(_) => failed += 1,
        }
        if !carry_on() {
            return;
        }
    }
    if sealed > 0 || failed > 0 {
        tracing::info!(sealed, failed, "sealed the profile's files");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHRASE: &str = "a sentence nobody else should read";

    fn plain_profile() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        ratspeak_runtime::lxmf::initialize_storage_namespace(root.path()).unwrap();
        let pool = crate::db::init_pool(root.path()).unwrap();
        crate::db::init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('note', ?1)",
                [PHRASE],
            )
            .unwrap();
        root
    }

    fn note(root: &Path) -> String {
        crate::db::open_untouched(root)
            .unwrap()
            .unwrap()
            .query_row("SELECT value FROM settings WHERE key = 'note'", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn holds(root: &Path, text: &str) -> bool {
        walk(&root.join(".ratspeak")).iter().any(|file| {
            std::fs::read(file)
                .unwrap()
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        })
    }

    fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flat_map(|entry| {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path)
                } else {
                    vec![path]
                }
            })
            .collect()
    }

    #[test]
    fn a_full_disk_says_how_much_to_free() {
        let full = Unprotected::from(EncryptError::NoSpace {
            needed: 300,
            available: 100,
        });
        assert_eq!((full.reason(), full.short_by()), ("no_space", Some(200)));
        let locked = ProfileKeyError::KeystoreUnavailable("locked".into());
        let locked = Unprotected::from(locked);
        assert_eq!((locked.reason(), locked.short_by()), ("keystore", None));
    }

    #[test]
    fn a_plain_profile_is_encrypted_once_and_reads_the_same() {
        let root = plain_profile();
        assert!(holds(root.path(), PHRASE));
        let mut heard = Vec::new();
        for _ in 0..2 {
            protect(root.path(), KeystoreChoice::File, &mut |bytes| {
                heard.push(bytes)
            })
            .unwrap();
        }
        assert_eq!(heard.len(), 1);
        assert!(heard[0] > 0);
        assert!(!holds(root.path(), PHRASE));
        assert_eq!(note(root.path()), PHRASE);
        opened::forget(&root.path().join(".ratspeak"));
        check(root.path()).unwrap();
        assert_eq!(note(root.path()), PHRASE);
    }

    #[test]
    fn everything_private_is_sealed_and_still_opens() {
        use rns_identity::identity::Identity;
        use rns_identity::ratchet::RatchetRing;
        use std::io::Read;

        let root = plain_profile();
        let app_dir = root.path().join(".ratspeak");
        let identity = Identity::new();
        let hash = hex::encode(identity.hash);
        let dir = app_dir.join("identities").join(&hash);
        let bridge = dir.join("reticulum/storage/identities/bridge");
        let hub = app_dir
            .join("channel_hub")
            .join(format!("hub_identity_{hash}"));
        for folder in ["files", "ratchets", "propagation-admissions"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        std::fs::create_dir_all(bridge.parent().unwrap()).unwrap();
        std::fs::create_dir_all(hub.parent().unwrap()).unwrap();
        for path in [
            &dir.join("identity"),
            &app_dir.join("identity"),
            &bridge,
            &hub,
        ] {
            identity.to_file(path).unwrap();
        }
        let phrase = "legal winner thank year wave sausage worth useful legal winner thank yellow";
        std::fs::write(dir.join("identity.seed"), phrase).unwrap();
        let mut ring = RatchetRing::new();
        ring.rotate();
        ring.save_verified(&dir.join("ratchets/ring"), &identity)
            .unwrap();
        std::fs::write(dir.join("files/17_holiday.txt"), PHRASE).unwrap();
        std::fs::write(dir.join("propagation-admissions/a.lxm"), PHRASE).unwrap();

        protect(root.path(), KeystoreChoice::File, &mut |_| {}).unwrap();
        seal_files(root.path(), &|| true);

        let secrets = [
            PHRASE.as_bytes().to_vec(),
            phrase.as_bytes().to_vec(),
            identity.get_private_key().unwrap()[..32].to_vec(),
            ring.private_keys()[0].to_vec(),
        ];
        for file in walk(&app_dir) {
            assert!(!file.to_string_lossy().contains("holiday"), "{file:?}");
            let held = std::fs::read(&file).unwrap();
            for secret in &secrets {
                assert!(
                    !held.windows(secret.len()).any(|part| part == secret),
                    "{file:?}"
                );
            }
        }

        for path in [
            &dir.join("identity"),
            &app_dir.join("identity"),
            &bridge,
            &hub,
        ] {
            assert_eq!(
                ratspeak_vault::read_identity(path).unwrap().hash,
                identity.hash
            );
        }
        assert_eq!(
            ratspeak_runtime::lxmf::read_ratchets(&dir)
                .unwrap()
                .unwrap()
                .private_keys(),
            ring.private_keys()
        );
        let mut text = String::new();
        StoredFiles::at(&dir.join("files"))
            .unwrap()
            .open("17_holiday.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, PHRASE);
        let archive = dir.join("propagation-admissions/a.lxm");
        let archive = ratspeak_vault::stored::read_small(&archive, 1024).unwrap();
        assert_eq!(*archive.unwrap(), PHRASE.as_bytes());
    }

    #[test]
    fn a_profile_that_could_not_be_encrypted_keeps_no_key() {
        let root = plain_profile();
        let app_dir = root.path().join(".ratspeak");
        let database = app_dir.join("ratspeak.db");
        let whole = std::fs::read(&database).unwrap();
        // Its header says plain; nothing after it opens.
        let mut torn = whole.clone();
        torn[100..].fill(0xff);
        std::fs::write(&database, &torn).unwrap();
        protect(root.path(), KeystoreChoice::File, &mut |_| {}).unwrap_err();
        assert!(!profile_key::exists(&app_dir));
        assert!(opened::key(&app_dir).unwrap().is_none());
        assert_eq!(std::fs::read(&database).unwrap(), torn);

        std::fs::write(&database, &whole).unwrap();
        protect(root.path(), KeystoreChoice::File, &mut |_| {}).unwrap();
        assert_eq!(note(root.path()), PHRASE);
    }

    #[test]
    fn a_new_profile_never_has_a_plain_database() {
        let root = tempfile::tempdir().unwrap();
        ratspeak_runtime::lxmf::initialize_storage_namespace(root.path()).unwrap();
        protect(root.path(), KeystoreChoice::File, &mut |_| {
            panic!("converted")
        })
        .unwrap();
        let pool = crate::db::init_pool(root.path()).unwrap();
        crate::db::init_schema(&pool).unwrap();
        drop(pool);
        assert_eq!(cipher::profile_encrypted(root.path()).unwrap(), Some(true));
    }

    #[test]
    fn a_lost_key_stops_an_encrypted_profile_and_not_a_plain_one() {
        let root = plain_profile();
        let app_dir = root.path().join(".ratspeak");
        let lose = || {
            std::fs::remove_file(app_dir.join("device.key")).unwrap();
            opened::forget(&app_dir);
        };
        // A key made by a start that ended before encrypting anything.
        opened::key_or_new(&app_dir, KeystoreChoice::File).unwrap();
        lose();
        check(root.path()).unwrap();
        protect(root.path(), KeystoreChoice::File, &mut |_| {}).unwrap();
        assert_eq!(note(root.path()), PHRASE);

        lose();
        assert!(matches!(
            check(root.path()),
            Err(ProfileKeyError::NotOnThisDevice)
        ));
        let key_file = std::fs::read(app_dir.join(profile_key::KEY_FILE)).unwrap();
        let error = protect(root.path(), KeystoreChoice::File, &mut |_| {}).unwrap_err();
        assert_eq!(error.reason(), "failed");
        assert_eq!(
            std::fs::read(app_dir.join(profile_key::KEY_FILE)).unwrap(),
            key_file,
            "the only way back in is kept"
        );
    }
}
