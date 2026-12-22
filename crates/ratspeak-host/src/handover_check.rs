//! Android's hand-over checks. Ratspeak Core reads its pulled copy of
//! Ratspeak's profile before sealing it, and the profile its host serves
//! afterwards; Ratspeak deletes its own copy only once the served profile is
//! at this build's schema and keeps every row, file and key the copy had.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::db::{self, adoption};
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
    /// It does not open, or fails `PRAGMA integrity_check` even reindexed.
    Damaged(String),
}

impl CheckError {
    /// The reason Kotlin and the apps read.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Newer => "newer_schema",
            Self::Damaged(_) => "damaged",
        }
    }
}

/// Read `root`'s profile; `integrity` also runs SQLite's full check.
pub fn summarize(root: &Path, integrity: bool) -> Result<Summary, CheckError> {
    if let Err(error) = db::refuse_newer_database(root) {
        return Err(if crate::host::is_newer_schema(&error) {
            CheckError::Newer
        } else {
            CheckError::Damaged(error.to_string())
        });
    }
    let keys = ratspeak_runtime::has_identity_material(&root.join(".ratspeak"));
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
    // The copy is this host's own: an index 1.x never checked is rebuilt in it.
    if integrity && !db::db::integrity_ok_after_reindex(&conn).map_err(|error| damaged(&error))? {
        return Err(CheckError::Damaged("integrity_check failed".into()));
    }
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
    })
}

/// The served profile at `served_root` keeps everything the copy had: this
/// build's schema, no count below the copy's (the host may have received more
/// since), keys wherever the copy had them, and every file the copy held.
pub fn kept(copy: &Summary, served: &Summary, served_root: &Path) -> bool {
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
