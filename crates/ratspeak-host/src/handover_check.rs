//! Android's hand-over checks. Ratspeak Core reads its pulled copy of
//! Ratspeak's profile before sealing it, and the profile its host serves
//! afterwards; Ratspeak deletes its own copy only once the served profile is
//! at this build's schema and keeps every row, file and key the copy had.

use std::path::Path;

use serde::{Deserialize, Serialize};

use ratspeak_runtime::vault::profile_key;

use crate::db::{self, adoption};
use crate::host::KeyFailure;
use crate::profile_move::{has_file, plain_name};

/// What a profile holds, as a check reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// The stored schema; 0 with no database.
    pub schema: i64,
    pub identities: i64,
    pub contacts: i64,
    pub messages: i64,
    pub attachments: i64,
    /// Key material for at least one identity.
    pub keys: bool,
    /// Every file a message names that the profile holds.
    #[serde(default)]
    pub files: Vec<KeptFile>,
    /// This phone has no key for the profile, named here: nothing in it was
    /// counted, and a recovery phrase opens it where it arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<String>,
}

/// A message's attachment, image or voice memo, by its identity and stored name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptFile {
    pub identity: String,
    pub name: String,
}

/// Why a copy cannot be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckError {
    /// A newer Ratspeak wrote it; this build must not open it.
    Newer,
    /// It does not open, and cannot be rebuilt from what still reads.
    Damaged(String),
    /// The device's keystore did not answer; the next try may do.
    KeystoreUnavailable,
}

impl CheckError {
    /// The reason Kotlin and the apps read.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Newer => "newer_schema",
            Self::Damaged(_) => "damaged",
            Self::KeystoreUnavailable => "keystore_unavailable",
        }
    }
}

/// Read `root`'s profile; `integrity` also runs SQLite's full check.
pub fn summarize(root: &Path, integrity: bool) -> Result<Summary, CheckError> {
    let app_dir = root.join(".ratspeak");
    let keys = ratspeak_runtime::has_identity_material(&app_dir);
    if let Err(error) = db::refuse_newer_database(root) {
        if crate::host::is_newer_schema(&error) {
            return Err(CheckError::Newer);
        }
        let damaged = CheckError::Damaged(error.to_string());
        return match crate::host::key_failure(&error) {
            None => Err(damaged),
            Some(KeyFailure::KeystoreUnavailable) => Err(CheckError::KeystoreUnavailable),
            Some(KeyFailure::Lost | KeyFailure::PasscodeNeeded) => {
                match profile_key::name(&app_dir) {
                    Ok(Some(name)) => Ok(Summary {
                        keys,
                        locked: Some(name),
                        ..Summary::default()
                    }),
                    _ => Err(damaged),
                }
            }
        };
    }
    let path = root.join(".ratspeak").join("ratspeak.db");
    match path.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            return Ok(Summary {
                keys,
                ..Summary::default()
            });
        }
        Err(error) => return Err(CheckError::Damaged(error.to_string())),
    }
    let damaged = |error: &dyn std::fmt::Display| CheckError::Damaged(error.to_string());
    let conn = db::cipher::open(&path).map_err(|error| damaged(&error))?;
    conn.busy_timeout(std::time::Duration::from_secs(30))
        .map_err(|error| damaged(&error))?;
    // The copy is this host's own: an index 1.x never checked is rebuilt in
    // it, and a damaged database from what still reads.
    let conn = if integrity && !db::db::integrity_ok_after_reindex(&conn).unwrap_or(false) {
        drop(conn);
        db::salvage::rebuild_in_place(&path).map_err(|error| damaged(&error))?
    } else {
        conn
    };
    let schema = db::db::stored_version(&conn)
        .map_err(|error| damaged(&error))?
        .unwrap_or(0);
    let counts = db::db::kept_counts(&conn).map_err(|error| damaged(&error))?;
    let mut files = db::db::kept_file_refs(&conn)
        .map_err(|error| damaged(&error))?
        .into_iter()
        .filter(|(identity, name)| plain_name(name) && has_file(root, identity, name))
        .map(|(identity, name)| KeptFile { identity, name })
        .collect::<Vec<_>>();
    files.sort_by(|a, b| (&a.identity, &a.name).cmp(&(&b.identity, &b.name)));
    files.dedup();
    Ok(Summary {
        schema,
        identities: counts.identities,
        contacts: counts.contacts,
        messages: counts.messages,
        attachments: counts.attachments,
        keys,
        files,
        locked: None,
    })
}

/// The served profile at `served_root` keeps everything the copy had: this
/// build's schema, no count below the copy's (the host may have received more
/// since), keys wherever the copy had them, and every file the copy held. A
/// copy that was locked must be the profile served now, open again.
pub fn kept(copy: &Summary, served: &Summary, served_root: &Path) -> bool {
    if let Some(name) = &copy.locked {
        let served_name = profile_key::name(&served_root.join(".ratspeak"));
        if served.locked.is_some() || served_name.ok().flatten().as_ref() != Some(name) {
            return false;
        }
    }
    served.schema == adoption::CURRENT_SCHEMA
        && served.identities >= copy.identities
        && served.contacts >= copy.contacts
        && served.messages >= copy.messages
        && served.attachments >= copy.attachments
        && (served.keys || !copy.keys)
        && copy
            .files
            .iter()
            .all(|file| has_file(served_root, &file.identity, &file.name))
}

/// A profile has an identity to serve: Ratspeak Core with one imports a
/// hand-over beside it instead of taking it whole.
pub fn has_identity(root: &Path) -> bool {
    ratspeak_runtime::has_identity_material(&root.join(".ratspeak"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(schema: i64, messages: i64) -> Summary {
        Summary {
            schema,
            identities: 2,
            contacts: 5,
            messages,
            attachments: 1,
            keys: true,
            files: Vec::new(),
            locked: None,
        }
    }

    #[test]
    fn the_served_profile_keeps_every_row_and_key_the_copy_had() {
        let now = adoption::CURRENT_SCHEMA;
        let root = Path::new("/nonexistent");
        let copy = summary(54, 10);
        assert!(kept(&copy, &summary(now, 10), root));
        assert!(
            kept(&copy, &summary(now, 12), root),
            "new mail since is fine"
        );
        assert!(!kept(&copy, &summary(now, 9), root), "a lost message");
        assert!(!kept(&copy, &summary(54, 10), root), "not adopted");
        for lose in 0..4 {
            let mut served = summary(now, 10);
            match lose {
                0 => served.identities -= 1,
                1 => served.contacts -= 1,
                2 => served.attachments -= 1,
                _ => served.keys = false,
            }
            assert!(!kept(&copy, &served, root), "{lose}");
        }
    }

    #[test]
    fn a_pulled_copy_with_a_damaged_index_is_reindexed_and_counted_whole() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".ratspeak")).unwrap();
        let path = root.path().join(".ratspeak/ratspeak.db");
        let conn = crate::db::cipher::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (id TEXT, timestamp REAL);
             INSERT INTO messages VALUES ('a', 1), ('b', 2), ('c', 3);
             CREATE INDEX idx_damaged ON messages(timestamp) WHERE 0;
             PRAGMA writable_schema = ON;
             UPDATE sqlite_master SET sql = 'CREATE INDEX idx_damaged ON messages(timestamp)'
                 WHERE name = 'idx_damaged';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            summarize(root.path(), false).unwrap().messages,
            0,
            "read through the damaged index"
        );
        assert_eq!(summarize(root.path(), true).unwrap().messages, 3);
        assert!(db::db::integrity_ok(&crate::db::cipher::open(&path).unwrap()).unwrap());
    }

    #[test]
    fn a_locked_copy_is_kept_only_once_the_same_profile_opens_again() {
        use ratspeak_runtime::vault::opened::{self, KeystoreChoice};
        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path().join(".ratspeak");
        std::fs::create_dir_all(&app_dir).unwrap();
        opened::key_or_new(&app_dir, KeystoreChoice::File).unwrap();
        let conn = db::cipher::open(app_dir.join("ratspeak.db")).unwrap();
        conn.execute_batch("CREATE TABLE messages (id TEXT); INSERT INTO messages VALUES ('a');")
            .unwrap();
        drop(conn);
        assert_eq!(
            db::cipher::profile_encrypted(root.path()).unwrap(),
            Some(true)
        );
        assert_eq!(summarize(root.path(), true).unwrap().messages, 1);

        let device = app_dir.join("device.key");
        let secret = std::fs::read(&device).unwrap();
        std::fs::remove_file(&device).unwrap();
        opened::forget(&app_dir);
        let copy = summarize(root.path(), true).unwrap();
        assert_eq!(copy.locked, profile_key::name(&app_dir).unwrap());
        assert!(copy.locked.is_some() && copy.messages == 0);

        let now = summary(adoption::CURRENT_SCHEMA, 1);
        let locked = Summary {
            locked: copy.locked.clone(),
            ..now.clone()
        };
        assert!(!kept(&copy, &locked, root.path()), "still locked");
        std::fs::write(&device, secret).unwrap();
        assert_eq!(summarize(root.path(), true).unwrap().locked, None);
        assert!(kept(&copy, &now, root.path()));
        let other = tempfile::tempdir().unwrap();
        assert!(!kept(&copy, &now, other.path()), "another profile");
    }

    #[test]
    fn a_missing_database_reads_as_empty_and_keys_are_seen() {
        let root =
            std::env::temp_dir().join(format!("ratspeak-handover-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".ratspeak/identities/ab")).unwrap();
        assert_eq!(summarize(&root, true).unwrap(), Summary::default());
        assert!(!has_identity(&root));
        std::fs::write(root.join(".ratspeak/identities/ab/identity"), b"k").unwrap();
        assert!(summarize(&root, true).unwrap().keys);
        assert!(has_identity(&root));
        std::fs::write(root.join(".ratspeak/ratspeak.db"), b"not a database").unwrap();
        assert!(matches!(
            summarize(&root, true),
            Err(CheckError::Damaged(_))
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
