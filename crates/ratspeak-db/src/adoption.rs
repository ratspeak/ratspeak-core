//! Adoption: the one-time update of a Ratspeak 1.x profile into Ratspeak 2's
//! schema space. It finishes or changes nothing: free space is checked first,
//! a copy is taken and verified, every step runs in one transaction that
//! commits only after its own checks, and a result that fails its read-back
//! is replaced by the copy. A damaged database is rebuilt into the copy from
//! what still reads, and updated beside the original, which is replaced last.
//! The caller holds the profile's owner lock.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::cipher;
use crate::db::{self, KeptCounts};
use crate::salvage::{self, Rebuilt};

/// The first Ratspeak 2 schema. Anything below it is 1.x data.
pub const FIRST_2X_SCHEMA: i64 = 100;
/// This build's schema, which `host_info` reports.
pub const CURRENT_SCHEMA: i64 = db::SCHEMA_VERSION;
/// The record of a finished adoption, in `.ratspeak/`.
pub const RECORD_FILE: &str = "adoption.json";
/// The verified copy of the 1.x database and identities, under `.ratspeak/`.
pub const COPY_DIR: &str = "backups/before-2";
/// How long the copy is kept after a verified adoption.
pub const KEEP_COPY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PARTIAL_COPY_DIR: &str = "backups/before-2.partial";
/// The damaged original beside its rebuilt copy.
const DAMAGED_FILE: &str = "ratspeak.damaged.db";
const STAGED_FILE: &str = "ratspeak.db.restoring";
const SPACE_MARGIN: u64 = 64 * 1024 * 1024;
/// Identity folders that hold media or caches, which nothing here changes.
const UNCOPIED: [&str; 2] = ["files", "cache"];

/// What an adoption is doing, for a progress line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Saving and checking the copy; `bytes` is the database's size.
    Copy { bytes: u64 },
    /// Updating the database in one transaction.
    Update,
    /// Reading the result back.
    Check,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Copy { .. } => "copy",
            Self::Update => "update",
            Self::Check => "check",
        }
    }
}

/// Why an adoption did not finish. In every case the 1.x data is as it was.
#[derive(Debug, thiserror::Error)]
pub enum AdoptionError {
    #[error("not enough free space: {needed} bytes needed, {available} available")]
    NoSpace { needed: u64, available: u64 },
    #[error("the update could not finish ({stage}): {reason}")]
    Failed { stage: &'static str, reason: String },
}

impl AdoptionError {
    /// The wire reason apps show: `no_space` or `adoption_failed`.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NoSpace { .. } => "no_space",
            Self::Failed { .. } => "adoption_failed",
        }
    }

    /// Free space the update still needs, for "Free up …".
    pub fn short_by(&self) -> Option<u64> {
        match self {
            Self::NoSpace { needed, available } => Some(needed.saturating_sub(*available)),
            Self::Failed { .. } => None,
        }
    }

    fn at(stage: &'static str, reason: impl std::fmt::Display) -> Self {
        Self::Failed {
            stage,
            reason: reason.to_string(),
        }
    }
}

/// A finished adoption, as `.ratspeak/adoption.json` keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptionRecord {
    pub from_schema: i64,
    /// `production` or `split`: which builds wrote the 1.x profile.
    pub from_lineage: String,
    /// Unix seconds.
    pub at: u64,
    /// The copy, relative to `.ratspeak/`; `None` once it is removed.
    pub copy: Option<String>,
    /// Unix seconds after which the copy is removed.
    pub keep_until: u64,
    /// Set when the 1.x database was damaged and rebuilt from what still read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt: Option<Rebuilt>,
}

fn app_dir(data_root: &Path) -> PathBuf {
    data_root.join(".ratspeak")
}

fn db_path(data_root: &Path) -> PathBuf {
    app_dir(data_root).join("ratspeak.db")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The stored schema of a 1.x profile, `None` for a fresh or 2.x one. Reads
/// without writing (see [`db::refuse_newer_database`]); a newer database is
/// refused with [`db::NewerSchema`].
pub fn legacy_schema(
    data_root: &Path,
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    db::refuse_newer_database(data_root)?;
    if !db_path(data_root).try_exists()? {
        return Ok(None);
    }
    let conn = cipher::open_with_flags(db_path(data_root), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(db::stored_version(&conn)?.filter(|version| *version < FIRST_2X_SCHEMA))
}

/// The stored schema of any profile, read-only; `None` without a database.
pub fn stored_schema(
    data_root: &Path,
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(conn) = db::open_untouched(data_root)? else {
        return Ok(None);
    };
    match db::stored_version(&conn) {
        Err(error) => match error.downcast::<db::NewerSchema>() {
            Ok(newer) => Ok(Some(newer.found)),
            Err(error) => Err(error),
        },
        read => read,
    }
}

/// Free space where the profile lives.
pub fn free_space(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: a NUL-terminated path and a zeroed out-parameter.
        if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(clippy::unnecessary_cast)]
        Ok(stat.f_bavail as u64 * stat.f_frsize as u64)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut available = 0u64;
        // SAFETY: a NUL-terminated path; only the first out-parameter is asked for.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(available)
    }
}

fn file_len(path: &Path) -> io::Result<u64> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// The copied part of `identities/`: everything but media and caches.
fn copied_identity_files(identities: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    let mut found = Vec::new();
    let mut pending = vec![(identities.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                let skipped = depth == 1
                    && UNCOPIED
                        .iter()
                        .any(|name| entry.file_name() == std::ffi::OsStr::new(name));
                if !skipped {
                    pending.push((path, depth + 1));
                }
            } else if kind.is_file() {
                found.push((path, entry.metadata()?.len()));
            }
        }
    }
    Ok(found)
}

/// Bytes adoption needs free: the copy, the transaction's growth, a margin.
pub fn space_needed(data_root: &Path) -> io::Result<u64> {
    let dir = app_dir(data_root);
    let database = file_len(&db_path(data_root))? + file_len(&dir.join("ratspeak.db-wal"))?;
    let identities: u64 = copied_identity_files(&dir.join("identities"))?
        .iter()
        .map(|(_, len)| len)
        .sum();
    Ok(database * 22 / 10 + identities + SPACE_MARGIN)
}

fn open_to_update(path: &Path) -> rusqlite::Result<Connection> {
    let conn = cipher::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout=30000;
         PRAGMA synchronous=FULL;",
    )?;
    Ok(conn)
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Windows flushes only through a handle that may write; elsewhere a copied
/// key may be read-only.
pub(crate) fn sync_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    #[cfg(not(windows))]
    let file = std::fs::File::open(path)?;
    file.sync_all()
}

/// Windows copies keep a read-only attribute, which would refuse the
/// writable handle the flush needs; the copy drops it.
fn copy_writable(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::copy(from, to)?;
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(to)?.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false, reason = "Windows only")]
            permissions.set_readonly(false);
            std::fs::set_permissions(to, permissions)?;
        }
    }
    Ok(())
}

fn copy_durably(from: &Path, to: &Path) -> io::Result<()> {
    copy_writable(from, to)?;
    sync_file(to)
}

/// One of many copies, durable once a [`sync_file`] follows the last. On
/// Apple systems `sync_all` also empties the drive's cache (F_FULLFSYNC),
/// several milliseconds each; a plain fsync per file and that one flush
/// after keep a profile's thousands of small files from taking minutes.
fn copy_one_of_many(from: &Path, to: &Path) -> io::Result<()> {
    copy_writable(from, to)?;
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open(to)?;
        // SAFETY: `file` owns the descriptor for the whole call.
        if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_vendor = "apple"))]
    sync_file(to)
}

fn remove_dir_if_present(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn write_durably(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let partial = path.with_extension("partial");
    let mut file = std::fs::File::create(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&partial, path)?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}

/// What the copy says of the 1.x database.
struct Saved {
    /// The counts the update must keep.
    counts: KeptCounts,
    /// Its indexes need rebuilding.
    reindex: bool,
    /// It was damaged: the copy holds what still read.
    rebuilt: Option<Rebuilt>,
}

/// The copy of a database whose index 1.x never checked and which reads
/// short through it: whole once reindexed, and holding every row of the old
/// tables, which are then the counts to keep.
fn reindexed_copy(copy: &Path, source: &Connection) -> rusqlite::Result<Option<KeptCounts>> {
    let copy = Connection::open(copy)?;
    if !db::integrity_ok_after_reindex(&copy)? {
        return Ok(None);
    }
    let tables = db::kept_counts_unindexed(source)?;
    Ok((db::kept_counts(&copy)? == tables).then_some(tables))
}

/// The database written whole to `target` and checked: as it is, reindexed,
/// or, when it is damaged, rebuilt from what still reads. `counts` are the
/// rows it should have, unless they could not be read.
fn copy_database(
    conn: &Connection,
    target: &Path,
    counts: Option<KeptCounts>,
) -> Result<Saved, AdoptionError> {
    let fail = |error: rusqlite::Error| AdoptionError::at("copy", error);
    let path = target
        .to_str()
        .ok_or_else(|| AdoptionError::at("copy", "the profile path is not UTF-8"))?;
    if let Some(counts) = counts {
        match conn.execute("VACUUM INTO ?1", [path]) {
            Err(error) if salvage::is_damage(&error) || is_constraint(&error) => {}
            Err(error) => return Err(fail(error)),
            Ok(_) => {
                let check = Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(fail)?;
                let matches = db::copy_matches(&check, counts).unwrap_or(false);
                drop(check);
                if matches {
                    return Ok(Saved {
                        counts,
                        reindex: false,
                        rebuilt: None,
                    });
                }
                if let Ok(Some(tables)) = reindexed_copy(target, conn) {
                    return Ok(Saved {
                        counts: tables,
                        reindex: true,
                        rebuilt: None,
                    });
                }
            }
        }
    }
    for side in ["", "-journal", "-wal", "-shm"] {
        let mut file = target.as_os_str().to_owned();
        file.push(side);
        remove_file_if_present(Path::new(&file))
            .map_err(|error| AdoptionError::at("copy", error))?;
    }
    let rebuilt = salvage::rebuild(conn, target).map_err(fail)?;
    let copy =
        Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(fail)?;
    let kept = db::kept_counts(&copy).map_err(fail)?;
    Ok(Saved {
        counts: kept,
        reindex: false,
        rebuilt: Some(rebuilt),
    })
}

/// `VACUUM` reads a damaged table's repeated row as a broken rule.
fn is_constraint(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
}

/// Save the database and the identities' keys and state, checked before
/// anything changes.
fn save_copy(
    data_root: &Path,
    conn: &Connection,
    counts: Option<KeptCounts>,
) -> Result<Saved, AdoptionError> {
    let dir = app_dir(data_root);
    let partial = dir.join(PARTIAL_COPY_DIR);
    let copy = dir.join(COPY_DIR);
    let fail = |reason: io::Error| AdoptionError::at("copy", reason);
    remove_dir_if_present(&partial).map_err(fail)?;
    std::fs::create_dir_all(&partial).map_err(fail)?;
    let target = partial.join("ratspeak.db");
    let saved = copy_database(conn, &target, counts)?;
    let identities = dir.join("identities");
    for (path, _) in copied_identity_files(&identities).map_err(fail)? {
        let relative = path
            .strip_prefix(&dir)
            .map_err(|error| AdoptionError::at("copy", error))?;
        let to = partial.join(relative);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        copy_one_of_many(&path, &to).map_err(fail)?;
    }
    sync_file(&target).map_err(fail)?;
    remove_dir_if_present(&copy).map_err(fail)?;
    if let Some(parent) = copy.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    std::fs::rename(&partial, &copy).map_err(fail)?;
    sync_dir(copy.parent().unwrap_or(&dir)).map_err(fail)?;
    Ok(saved)
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// `staged` becomes the profile's database, whose log would not be its own.
fn put_in_place(data_root: &Path, staged: &Path) -> io::Result<()> {
    let dir = app_dir(data_root);
    for side in ["ratspeak.db-wal", "ratspeak.db-shm"] {
        remove_file_if_present(&dir.join(side))?;
    }
    std::fs::rename(staged, db_path(data_root))?;
    sync_dir(&dir)
}

/// Put the copy's database back in place of a result that failed its check.
fn restore_copy(data_root: &Path) -> io::Result<()> {
    let dir = app_dir(data_root);
    let staged = dir.join(STAGED_FILE);
    copy_durably(&dir.join(COPY_DIR).join("ratspeak.db"), &staged)?;
    put_in_place(data_root, &staged)
}

/// Update a rebuilt copy beside the damaged original, and only then let it
/// take the original's place. The original stays with the copy.
fn update_rebuilt(
    data_root: &Path,
    original: Connection,
    from: i64,
    counts: KeptCounts,
    progress: &mut dyn FnMut(Stage),
) -> Result<(), AdoptionError> {
    let dir = app_dir(data_root);
    let copy = dir.join(COPY_DIR);
    let staged = dir.join(STAGED_FILE);
    let update = |error: &dyn std::fmt::Display| AdoptionError::at("update", error);
    progress(Stage::Update);
    copy_durably(&copy.join("ratspeak.db"), &staged).map_err(|error| update(&error))?;
    let mut conn = open_to_update(&staged).map_err(|error| update(&error))?;
    db::adopt_transaction(&mut conn, from, false).map_err(|error| update(&error))?;
    // One file, with no log to leave behind when it moves.
    conn.query_row("PRAGMA journal_mode=DELETE", [], |_| Ok(()))
        .map_err(|error| update(&error))?;
    drop(conn);

    progress(Stage::Check);
    let check = |error: &dyn std::fmt::Display| AdoptionError::at("check", error);
    read_back(&staged, counts).map_err(|reason| check(&reason))?;
    sync_file(&staged).map_err(|error| check(&error))?;
    let _ = original.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    drop(original);
    copy_durably(&db_path(data_root), &copy.join(DAMAGED_FILE)).map_err(|error| check(&error))?;
    put_in_place(data_root, &staged).map_err(|error| check(&error))
}

/// The adopted database reads back at the 2.x schema, whole.
fn read_back(path: &Path, counts: KeptCounts) -> Result<(), String> {
    let conn = cipher::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| error.to_string())?;
    let version = db::stored_version(&conn).map_err(|error| error.to_string())?;
    if version.is_none_or(|version| version < FIRST_2X_SCHEMA) {
        return Err(format!("schema reads {version:?}"));
    }
    if !db::copy_matches(&conn, counts).map_err(|error| error.to_string())? {
        return Err("the updated database does not match".into());
    }
    Ok(())
}

/// Update a healthy database where it is, one transaction, put back from the
/// copy if it does not read back.
fn update_in_place(
    data_root: &Path,
    mut conn: Connection,
    from: i64,
    saved: &Saved,
    progress: &mut dyn FnMut(Stage),
) -> Result<(), AdoptionError> {
    progress(Stage::Update);
    db::adopt_transaction(&mut conn, from, saved.reindex)
        .map_err(|error| AdoptionError::at("update", error))?;
    // A checkpoint folds the transaction into the database file for the read-back.
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    drop(conn);

    progress(Stage::Check);
    if let Err(reason) = read_back(&db_path(data_root), saved.counts) {
        restore_copy(data_root).map_err(|error| {
            AdoptionError::at(
                "check",
                format!("{reason}; restoring the copy failed: {error}"),
            )
        })?;
        return Err(AdoptionError::at(
            "check",
            format!("{reason}; the copy is back"),
        ));
    }
    Ok(())
}

/// Adopt a 1.x profile: `Ok(None)` when there is none to adopt. `progress`
/// hears each stage as it starts. On any error the 1.x data is unchanged.
pub fn adopt(
    data_root: &Path,
    progress: &mut dyn FnMut(Stage),
) -> Result<Option<AdoptionRecord>, AdoptionError> {
    let from = match legacy_schema(data_root) {
        Ok(Some(version)) => version,
        Ok(None) => return Ok(None),
        Err(error) => return Err(AdoptionError::at("preflight", error)),
    };
    let dir = app_dir(data_root);
    let needed = space_needed(data_root).map_err(|error| AdoptionError::at("preflight", error))?;
    let available = free_space(&dir).map_err(|error| AdoptionError::at("preflight", error))?;
    if available < needed {
        return Err(AdoptionError::NoSpace { needed, available });
    }

    let conn = open_to_update(&db_path(data_root))
        .map_err(|error| AdoptionError::at("preflight", error))?;
    let counts = match db::kept_counts(&conn) {
        Err(error) if salvage::is_damage(&error) => None,
        counts => Some(counts.map_err(|error| AdoptionError::at("preflight", error))?),
    };
    let lineage = db::lineage(&conn, from)
        .map_err(|error| AdoptionError::at("preflight", error))?
        .to_owned();
    progress(Stage::Copy {
        bytes: file_len(&db_path(data_root)).unwrap_or(0),
    });
    let saved = save_copy(data_root, &conn, counts)?;
    if saved.rebuilt.is_some() {
        update_rebuilt(data_root, conn, from, saved.counts, progress)?;
    } else {
        update_in_place(data_root, conn, from, &saved, progress)?;
    }

    let at = now_secs();
    let record = AdoptionRecord {
        from_schema: from,
        from_lineage: lineage,
        at,
        copy: Some(COPY_DIR.into()),
        keep_until: at + KEEP_COPY.as_secs(),
        rebuilt: saved
            .rebuilt
            .or_else(|| salvage::take_note(&db_path(data_root))),
    };
    // The database is adopted either way; `settle` writes a record a crash lost.
    if let Err(error) = write_record(data_root, &record) {
        tracing::warn!(
            reason = "adoption_record_not_written",
            kind = ?error.kind(),
            "could not record the adoption; the next start will"
        );
    }
    tracing::info!(from, lineage = %record.from_lineage, "adopted a Ratspeak 1.x profile");
    Ok(Some(record))
}

fn write_record(data_root: &Path, record: &AdoptionRecord) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    write_durably(&app_dir(data_root).join(RECORD_FILE), &bytes)
}

/// The profile's adoption record, if it was adopted.
pub fn record(data_root: &Path) -> Option<AdoptionRecord> {
    let bytes = std::fs::read(app_dir(data_root).join(RECORD_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// After the database is open at a 2.x schema: write the record a crash
/// lost between commit and record, and remove the copy once its time is up.
pub fn settle(data_root: &Path) -> io::Result<Option<AdoptionRecord>> {
    let dir = app_dir(data_root);
    let copy = dir.join(COPY_DIR);
    let mut current = record(data_root);
    if current.is_none() && copy.join("ratspeak.db").try_exists()? {
        let conn =
            Connection::open_with_flags(copy.join("ratspeak.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(io::Error::other)?;
        let from = db::stored_version(&conn)
            .map_err(io::Error::other)?
            .unwrap_or(0);
        let lineage = db::lineage(&conn, from)
            .map_err(io::Error::other)?
            .to_owned();
        drop(conn);
        let at = now_secs();
        let recovered = AdoptionRecord {
            from_schema: from,
            from_lineage: lineage,
            at,
            copy: Some(COPY_DIR.into()),
            keep_until: at + KEEP_COPY.as_secs(),
            rebuilt: copy.join(DAMAGED_FILE).try_exists()?.then(Rebuilt::default),
        };
        write_record(data_root, &recovered)?;
        current = Some(recovered);
    }
    remove_dir_if_present(&dir.join(PARTIAL_COPY_DIR))?;
    if let Some(record) = current.as_mut()
        && record.copy.is_some()
        && now_secs() >= record.keep_until
    {
        remove_dir_if_present(&copy)?;
        record.copy = None;
        write_record(data_root, record)?;
    }
    Ok(current)
}

/// Remove the 1.x copy before its time: the profile is encrypted, and the
/// copy is not.
pub fn remove_copy(data_root: &Path) -> io::Result<()> {
    let dir = app_dir(data_root);
    remove_dir_if_present(&dir.join(PARTIAL_COPY_DIR))?;
    if !dir.join(COPY_DIR).try_exists()? {
        return Ok(());
    }
    // Settled first: the record of a 1.x profile a crash lost is read from it.
    settle(data_root)?;
    remove_dir_if_present(&dir.join(COPY_DIR))?;
    if let Some(mut record) = record(data_root) {
        record.copy = None;
        write_record(data_root, &record)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
