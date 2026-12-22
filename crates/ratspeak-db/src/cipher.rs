//! The database's encryption: SQLCipher 4's file format under a raw key.
//!
//! The first 32 bytes stay readable: iOS recognises a shared SQLite file by
//! them, and byte 20 tells an encrypted file from a plain one, so the file
//! itself always says which it is. The salt those bytes would hold comes
//! with the key.
//!
//! Every connection takes the key from the profile's own
//! ([`ratspeak_vault::opened`]).

use std::io::{self, Read};
use std::path::Path;

use ratspeak_vault::opened;
use ratspeak_vault::profile_key::{ProfileKey, ProfileKeyError};
use rusqlite::{Connection, OpenFlags, ffi};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::adoption::{free_space, sync_dir, sync_file};
use crate::db;

const HEADER_LEN: usize = 32;
/// Where SQLite's header says how much of each page it leaves alone:
/// SQLCipher's IV and HMAC-SHA512.
const RESERVED_AT: usize = 20;
const CIPHER_RESERVED: u8 = 16 + 64;
const SPACE_MARGIN: u64 = 64 * 1024 * 1024;
const STAGED: &str = "ratspeak.db.encrypting";

/// A database's key and salt.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct DbKey {
    key: [u8; 32],
    salt: [u8; 16],
}

impl DbKey {
    pub fn of(profile: &ProfileKey) -> Self {
        let (key, salt) = profile.database();
        Self {
            key: *key,
            salt: *salt,
        }
    }

    /// SQLCipher's raw form, `x'<key><salt>'`, which skips its own derivation.
    fn raw(&self) -> Zeroizing<String> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut raw = Zeroizing::new(String::with_capacity(99));
        raw.push_str("x'");
        for byte in self.key.iter().chain(&self.salt) {
            raw.push(HEX[usize::from(byte >> 4)].into());
            raw.push(HEX[usize::from(byte & 15)].into());
        }
        raw.push('\'');
        raw
    }

    /// Key a connection just opened, before anything reads through it.
    pub fn apply(&self, conn: &Connection) -> rusqlite::Result<()> {
        readable_header(conn)?;
        let raw = self.raw();
        // SAFETY: the connection is open and `raw` outlives the call.
        let code = unsafe {
            ffi::sqlite3_key_v2(
                conn.handle(),
                c"main".as_ptr(),
                raw.as_ptr().cast(),
                raw.len() as std::ffi::c_int,
            )
        };
        if code != ffi::SQLITE_OK {
            return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
        }
        Ok(())
    }
}

/// Every key set after this leaves the header readable. SQLCipher keeps it
/// for the process; a database attached with its key is read at once, too
/// soon for a setting of its own.
fn readable_header(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(
        None,
        "cipher_default_plaintext_header_size",
        HEADER_LEN as i64,
    )
}

impl std::fmt::Debug for DbKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DbKey(..)")
    }
}

/// Whether the file at `path` is an encrypted database; `None` when there is
/// no database there yet.
pub fn is_encrypted(path: &Path) -> io::Result<Option<bool>> {
    let mut header = [0; HEADER_LEN];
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

/// [`is_encrypted`] for `data_root`'s database.
pub fn profile_encrypted(data_root: &Path) -> io::Result<Option<bool>> {
    is_encrypted(&data_root.join(".ratspeak").join("ratspeak.db"))
}

/// Why the profile's key did not open, when that is what `error` came from.
pub fn key_error<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a ProfileKeyError> {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(found) = error.downcast_ref() {
            return Some(found);
        }
        // An I/O error's source is its cause's, not its cause.
        next = match error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
        {
            Some(cause) => Some(cause),
            None => error.source(),
        };
    }
    None
}

fn boxed(error: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

/// The key a connection to `path` needs: `None` for a plain database, the
/// profile's own for an encrypted one and for one not made yet.
pub(crate) fn key_for(path: &Path) -> rusqlite::Result<Option<DbKey>> {
    let encrypted = is_encrypted(path).map_err(boxed)?;
    if encrypted == Some(false) {
        return Ok(None);
    }
    let profile = path.parent().unwrap_or(Path::new("."));
    match opened::key(profile).map_err(boxed)? {
        Some(key) => Ok(Some(DbKey::of(&key))),
        None if encrypted == Some(true) => {
            Err(boxed(ProfileKeyError::Damaged("it is missing".into())))
        }
        None => Ok(None),
    }
}

/// Attach the database at `path` as `name`, keyed when it is encrypted.
pub fn attach(conn: &Connection, path: &Path, name: &str) -> rusqlite::Result<()> {
    let target = path
        .to_str()
        .ok_or_else(|| rusqlite::Error::InvalidPath(path.into()))?;
    let key = key_for(path)?;
    readable_header(conn)?;
    // Without a key of its own it would be read with the main database's.
    let raw = key.as_ref().map(DbKey::raw).unwrap_or_default();
    conn.execute(
        &format!("ATTACH DATABASE ?1 AS {name} KEY ?2"),
        [target, raw.as_str()],
    )
    .map(drop)
}

/// Open the database at `path`, keyed when it is encrypted.
pub fn open_with_flags(path: impl AsRef<Path>, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let path = path.as_ref();
    let key = key_for(path)?;
    let conn = Connection::open_with_flags(path, flags)?;
    if let Some(key) = key {
        key.apply(&conn)?;
    }
    Ok(conn)
}

/// [`open_with_flags`] to read and write, creating the database if needed.
pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Connection> {
    open_with_flags(path, OpenFlags::default())
}

/// Why a database was not encrypted. It is then as it was.
#[derive(Debug, thiserror::Error)]
pub enum EncryptError {
    #[error("not enough free space: {needed} bytes needed, {available} available")]
    NoSpace { needed: u64, available: u64 },
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("the encrypted copy does not match: {0}")]
    Mismatch(&'static str),
}

/// Everything but the search index and SQLite's own tables, which the copy
/// rebuilds.
type Shape = (Vec<(String, String, String)>, Vec<(String, i64)>);

fn shape(conn: &Connection) -> rusqlite::Result<Shape> {
    let objects = conn
        .prepare(
            "SELECT type, name, coalesce(sql, '') FROM sqlite_schema
             WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY type, name",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
    let mut rows = Vec::new();
    for (kind, name, sql) in &objects {
        let searches = name == "messages_fts" || name.starts_with("messages_fts_");
        if kind == "table" && !searches && !sql.starts_with("CREATE VIRTUAL") {
            // Not through an index, which 1.x never checked.
            let quoted = name.replace('"', "\"\"");
            let count = conn.query_row(
                &format!("SELECT count(*) FROM \"{quoted}\" NOT INDEXED"),
                [],
                |row| row.get(0),
            )?;
            rows.push((name.clone(), count));
        }
    }
    Ok((objects, rows))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

/// Replace `data_root`'s plain database with an encrypted copy, once the copy
/// is written, read back whole, and durable; `false` when there is no plain
/// one. Stopped at any point, the profile has one complete database. The
/// caller holds the owner lock and nothing has the database open.
pub fn encrypt(data_root: &Path, key: &DbKey) -> Result<bool, EncryptError> {
    let dir = data_root.join(".ratspeak");
    let path = dir.join("ratspeak.db");
    let staged = dir.join(STAGED);
    remove_if_present(&staged)?;
    remove_if_present(&dir.join(format!("{STAGED}-journal")))?;
    if is_encrypted(&path)? != Some(false) {
        return Ok(false);
    }
    let size = file_len(&path) + file_len(&dir.join("ratspeak.db-wal"));
    let needed = size + size / 10 + SPACE_MARGIN;
    let available = free_space(&dir)?;
    if available < needed {
        return Err(EncryptError::NoSpace { needed, available });
    }

    let plain = Connection::open_with_flags(
        &path,
        // Create, for the attached copy.
        OpenFlags::default(),
    )?;
    plain.execute_batch("PRAGMA busy_timeout=5000; PRAGMA cache_size=-2048;")?;
    // Folds the write-ahead log in and removes it: a plain log left beside
    // the encrypted database would belong to neither.
    let mode: String = plain.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    if mode != "delete" {
        return Err(EncryptError::Mismatch("the database is still in use"));
    }
    let before = shape(&plain)?;
    let target = staged
        .to_str()
        .ok_or(EncryptError::Mismatch("the profile path is not UTF-8"))?;
    readable_header(&plain)?;
    {
        let raw = key.raw();
        plain.execute("ATTACH DATABASE ?1 AS enc KEY ?2", [target, raw.as_str()])?;
    }
    plain.execute_batch(
        "PRAGMA enc.journal_mode=OFF;
         PRAGMA enc.synchronous=OFF;
         PRAGMA enc.cache_size=-2048;",
    )?;
    plain.query_row("SELECT sqlcipher_export('enc')", [], |_| Ok(()))?;
    plain.execute_batch("DETACH DATABASE enc;")?;
    drop(plain);

    let copy = Connection::open(&staged)?;
    key.apply(&copy)?;
    copy.execute_batch("PRAGMA journal_mode=OFF; PRAGMA cache_size=-2048;")?;
    if before.0.iter().any(|(_, name, _)| name == "messages_fts") {
        // The index points at row numbers, which the copy may have changed.
        copy.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('rebuild');")?;
    }
    if !db::integrity_ok(&copy)? {
        return Err(EncryptError::Mismatch("integrity_check"));
    }
    if shape(&copy)? != before {
        return Err(EncryptError::Mismatch("rows or tables"));
    }
    drop(copy);
    if is_encrypted(&staged)? != Some(true) {
        return Err(EncryptError::Mismatch("it is not encrypted"));
    }
    sync_file(&staged)?;
    std::fs::rename(&staged, &path)?;
    sync_dir(&dir)?;
    Ok(true)
}

#[cfg(test)]
mod tests;
