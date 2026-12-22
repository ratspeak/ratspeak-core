//! Encryption at rest, once per start: the profile gets its key, and a
//! database still plain is encrypted before anything opens it. Runs under the
//! owner lock.

use std::path::Path;

use ratspeak_vault::opened::{self, KeystoreChoice};
use ratspeak_vault::profile_key::{self, ProfileKeyError};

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
/// converted. A failure leaves the profile plain and working.
pub fn protect(
    data_root: &Path,
    keystore: KeystoreChoice,
    encrypting: &mut dyn FnMut(u64),
) -> Result<(), Unprotected> {
    let app_dir = data_root.join(".ratspeak");
    let plain = cipher::profile_encrypted(data_root).map_err(ProfileKeyError::from)? == Some(false);
    let key = match opened::key_or_new(&app_dir, keystore) {
        // Nothing is encrypted under a key while the database is plain: an
        // earlier try stopped after making one that is lost since.
        Err(ProfileKeyError::NotOnThisDevice | ProfileKeyError::Damaged(_)) if plain => {
            tracing::warn!(reason = "unused_key_lost", "making the profile a new key");
            profile_key::remove(&app_dir)?;
            opened::key_or_new(&app_dir, keystore)?
        }
        key => key?,
    };
    // Before anything is encrypted, so no lost keystore can lose the messages.
    opened::admit_readable(&app_dir)?;
    if plain {
        let database = app_dir.join("ratspeak.db");
        encrypting(std::fs::metadata(&database).map_or(0, |meta| meta.len()));
        cipher::encrypt(data_root, &DbKey::of(&key))?;
        tracing::info!("encrypted the profile's database");
    }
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
