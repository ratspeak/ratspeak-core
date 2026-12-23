use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use ratspeak_common::delivery::{
    AfterFailure, Failure, OutboundState, OutboxClock, PROGRESS_STEPS, Phase, after_failure,
    policy, sql_list,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use tokio::task::JoinError;

use crate::write_error::{OrReport, report_write_error};

pub type DbPool = Pool<SqliteConnectionManager>;

/// Ratspeak 2's schemas start at [`crate::adoption::FIRST_2X_SCHEMA`], far above
/// any 1.x, so every 1.x build from 1.0.35 refuses an adopted profile.
pub(crate) const SCHEMA_VERSION: i64 = 100;
/// The last 1.x-numbered step; adoption then sets [`SCHEMA_VERSION`].
#[cfg(test)]
const LAST_1X_STEP: i64 = 56;

const VOICE_FORMAT_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS conversation_voice_formats (
    identity_id TEXT NOT NULL,
    dest_hash TEXT NOT NULL CHECK (length(dest_hash) = 32),
    audio_mode INTEGER NOT NULL CHECK (audio_mode IN (3, 16)),
    PRIMARY KEY(identity_id, dest_hash)
);";

pub const PEER_SERVICE_LXMF_DELIVERY: &str = ratspeak_common::LXMF_DELIVERY_APP_NAME;
pub const PEER_SERVICE_LXST_TELEPHONY: &str = "lxst.telephony";
pub const PEER_SERVICE_RATSPEAK_CLIENT: &str = "ratspeak.client";
pub const PEER_SERVICE_RATSPEAK_GAMES: &str = "ratspeak.games";
pub const PEER_SERVICE_RATSPEAK_CHAT: &str = "ratspeak.chat";
pub const LXMF_COMPRESSION_SUPPORT_SUPPORTED: &str = "supported";
pub const LXMF_COMPRESSION_SUPPORT_UNSUPPORTED: &str = "unsupported";
pub const ATTACHMENT_UNAVAILABLE_STORED_NAME: &str = "!unavailable";

// `row_to_message` consumes `SELECT *` rows. Keep these suffix positions
// locked across fresh schema creation and migrations.
const MESSAGE_AUDIO_MODE_COLUMN_INDEX: usize = 22;
const MESSAGE_AUDIO_STORED_NAME_COLUMN_INDEX: usize = 23;
// Read by name; these pin only the fresh schema's order.
#[cfg(test)]
const MESSAGE_RENDERER_COLUMN_INDEX: usize = 24;
#[cfg(test)]
const MESSAGE_CLIENT_MSG_ID_COLUMN_INDEX: usize = 25;
#[cfg(test)]
const MESSAGE_COLUMN_COUNT: usize = 28;

// Extra conversations with one peer (LXMF FIELD_THREAD). Main is the empty
// thread and has no row; `number` labels unnamed ones and is never reused.
const CONVERSATION_THREADS_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS conversation_threads (
    identity_id TEXT NOT NULL,
    peer_hash TEXT NOT NULL,
    thread TEXT NOT NULL CHECK (length(thread) BETWEEN 2 AND 128),
    number INTEGER NOT NULL,
    name TEXT,
    started_by TEXT NOT NULL CHECK (started_by IN ('self', 'contact')),
    opened INTEGER NOT NULL DEFAULT 0,
    created_at REAL NOT NULL,
    PRIMARY KEY (identity_id, peer_hash, thread)
);
CREATE TABLE IF NOT EXISTS conversation_thread_counters (
    identity_id TEXT NOT NULL,
    peer_hash TEXT NOT NULL,
    last_number INTEGER NOT NULL,
    PRIMARY KEY (identity_id, peer_hash)
);";
// rsNode management: decoded FIELD_RESULTS per message, and firmware
// transfers keyed by contact and image so they resume across restarts.
const RSNODE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS message_results (
    message_id TEXT NOT NULL,
    identity_id TEXT NOT NULL,
    results TEXT NOT NULL,
    PRIMARY KEY (message_id, identity_id)
);
CREATE TRIGGER IF NOT EXISTS message_results_ad AFTER DELETE ON messages BEGIN
    DELETE FROM message_results WHERE message_id = old.id AND identity_id = old.identity_id;
END;
CREATE TABLE IF NOT EXISTS rsnode_updates (
    identity_id TEXT NOT NULL,
    contact TEXT NOT NULL CHECK (length(contact) = 32),
    image_sha256 TEXT NOT NULL CHECK (length(image_sha256) = 64),
    release TEXT NOT NULL DEFAULT '',
    stage TEXT NOT NULL,
    sent INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    baseline TEXT,
    detail TEXT NOT NULL DEFAULT '',
    updated_at REAL NOT NULL,
    PRIMARY KEY (identity_id, contact, image_sha256)
);";

// Applied after `messages` exists; migrations only add the column.
const CONVERSATION_THREADS_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_messages_thread ON messages(identity_id, thread) WHERE thread != '';";

// The durable outbox: a message's row lives from the moment it enters the
// network queue until it settles. The trigger clears it on every terminal
// state and the foreign key with the message itself. A client's id for a send
// is unique per identity, so a retried send finds the message it made.
const OUTBOX_SCHEMA_SQL: &str = r#"
CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_client_msg_id
    ON messages(identity_id, client_msg_id) WHERE client_msg_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS lxmf_outbox (
    identity_id TEXT NOT NULL,
    message_id  TEXT NOT NULL,
    preference  TEXT NOT NULL,
    profile     TEXT NOT NULL,
    message     BLOB NOT NULL,
    queued_at   REAL NOT NULL,
    auto_sends  INTEGER NOT NULL DEFAULT 0,
    last_auto_at REAL NOT NULL DEFAULT 0,
    copy_sent   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (identity_id, message_id),
    FOREIGN KEY (message_id, identity_id)
        REFERENCES messages(id, identity_id) ON DELETE CASCADE
);

CREATE TRIGGER IF NOT EXISTS lxmf_outbox_settled
AFTER UPDATE OF state ON messages
WHEN NEW.state IN ('delivered', 'propagated', 'rejected')
BEGIN
    DELETE FROM lxmf_outbox WHERE identity_id = NEW.identity_id AND message_id = NEW.id;
END;

-- A copy of this attempt left the device; a wake or Retry clears it.
CREATE TRIGGER IF NOT EXISTS lxmf_outbox_copy_sent
AFTER UPDATE OF state ON messages
WHEN NEW.state IN ('sent')
BEGIN
    UPDATE lxmf_outbox SET copy_sent = 1 WHERE identity_id = NEW.identity_id AND message_id = NEW.id;
END;
"#;

const PROPAGATION_NODES_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS propagation_nodes (
    identity_id TEXT NOT NULL,
    dest_hash TEXT NOT NULL,
    app_data  BLOB NOT NULL,
    hops      INTEGER,
    last_seen REAL NOT NULL,
    PRIMARY KEY (identity_id, dest_hash)
);
"#;

const IDENTITY_SELECT_COLUMNS: &str = "hash,
    lxmf_hash,
    nickname,
    display_name,
    COALESCE(status, '') AS status,
    created_at,
    last_used,
    is_active,
    propagation_node,
    propagation_enabled,
    propagation_mode,
    propagation_auto_favor_static";

const POOL_MAX_SIZE: u32 = 32;
/// Connections kept open; the rest open on demand and close when idle.
const POOL_MIN_IDLE: u32 = 2;
/// A burst's extra connections, each with its page cache, close this soon.
const POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Run sync `db::*` work on the blocking pool. Wrap multi-statement critical
/// sections in a single call so they share one `Connection`.
pub async fn spawn_db<F, R>(pool: DbPool, f: F) -> Result<R, JoinError>
where
    F: FnOnce(DbPool) -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(move || f(pool)).await
}

/// Keep a lifecycle/transaction lease in the actual worker across cancellation
/// of the async caller. The lease is dropped only after the closure completes.
pub async fn spawn_db_with_lease<F, R, L>(pool: DbPool, lease: L, f: F) -> Result<R, JoinError>
where
    F: FnOnce(DbPool) -> R + Send + 'static,
    R: Send + 'static,
    L: Send + 'static,
{
    spawn_db(pool, move |pool| {
        let _lease = lease;
        f(pool)
    })
    .await
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

/// Connection pool sizing. The default keeps the desktop behaviour; hosts with
/// a tight memory budget lower all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    pub max_size: u32,
    /// Connections kept open while idle; `None` opens `max_size` up front.
    pub min_idle: Option<u32>,
    /// A burst's extra connections, each with its page cache, close after
    /// this long idle; `None` keeps them.
    pub idle_timeout: Option<std::time::Duration>,
    /// Per-connection page cache in KiB; `None` keeps SQLite's default.
    pub cache_kib: Option<u32>,
}

impl PoolConfig {
    pub const DEFAULT: Self = Self {
        max_size: POOL_MAX_SIZE,
        min_idle: Some(POOL_MIN_IDLE),
        idle_timeout: Some(POOL_IDLE_TIMEOUT),
        cache_kib: None,
    };
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What a checkpoint truncates the WAL back to: without a limit SQLite keeps
/// it at its largest, so one burst holds the disk for the profile's life.
pub const WAL_SIZE_LIMIT_BYTES: i64 = 32 * 1024 * 1024;

pub fn init_pool(data_dir: &Path) -> Result<DbPool, Box<dyn std::error::Error + Send + Sync>> {
    init_pool_with(data_dir, PoolConfig::default())
}

pub fn init_pool_with(
    data_dir: &Path,
    config: PoolConfig,
) -> Result<DbPool, Box<dyn std::error::Error + Send + Sync>> {
    let ratspeak_dir = data_dir.join(".ratspeak");
    std::fs::create_dir_all(&ratspeak_dir)?;

    let db_path = ratspeak_dir.join("ratspeak.db");
    let cache_pragma = config
        .cache_kib
        .map(|kib| format!("PRAGMA cache_size=-{kib};"));
    let key = crate::cipher::key_for(&db_path)?;
    let manager = SqliteConnectionManager::file(&db_path).with_init(move |conn| {
        if let Some(key) = &key {
            key.apply(conn)?;
        }
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
                 PRAGMA foreign_keys=ON;
                 PRAGMA busy_timeout=30000;
                 PRAGMA synchronous=NORMAL;",
        )?;
        conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT_BYTES)?;
        if let Some(pragma) = &cache_pragma {
            conn.execute_batch(pragma)?;
        }
        Ok(())
    });
    let pool = Pool::builder()
        .max_size(config.max_size)
        .min_idle(config.min_idle)
        .idle_timeout(config.idle_timeout)
        .event_handler(Box::new(CheckoutTimer))
        .build(manager)?;

    tracing::info!("Database pool initialized");
    Ok(pool)
}

/// A connection taken later than this waited for one.
pub const SLOW_CHECKOUT: std::time::Duration = std::time::Duration::from_millis(5);

// Every pool's checkouts since the process started, counted on the taking
// thread as r2d2 reports them.
static CHECKOUTS: AtomicU64 = AtomicU64::new(0);
static SLOW_CHECKOUTS: AtomicU64 = AtomicU64::new(0);
static CHECKOUT_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static CHECKOUT_WAIT_US_MAX: AtomicU64 = AtomicU64::new(0);
static CHECKOUT_WAIT_US_TOTAL: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct CheckoutTimer;

impl r2d2::HandleEvent for CheckoutTimer {
    fn handle_checkout(&self, event: r2d2::event::CheckoutEvent) {
        record_checkout(event.duration());
    }

    fn handle_timeout(&self, event: r2d2::event::TimeoutEvent) {
        CHECKOUT_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        record_checkout(event.timeout());
    }
}

fn record_checkout(waited: std::time::Duration) {
    let micros = u64::try_from(waited.as_micros()).unwrap_or(u64::MAX);
    CHECKOUTS.fetch_add(1, Ordering::Relaxed);
    CHECKOUT_WAIT_US_TOTAL.fetch_add(micros, Ordering::Relaxed);
    CHECKOUT_WAIT_US_MAX.fetch_max(micros, Ordering::Relaxed);
    if waited > SLOW_CHECKOUT {
        SLOW_CHECKOUTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// A pool's connections now, and how long taking one has waited in this
/// process: `waits` took longer than [`SLOW_CHECKOUT`], `timeouts` never got
/// one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoolLoad {
    pub max: u32,
    pub in_use: u32,
    pub idle: u32,
    pub checkouts: u64,
    pub waits: u64,
    pub timeouts: u64,
    pub wait_ms_max: f64,
    pub wait_ms_total: f64,
}

pub fn pool_load(pool: &DbPool) -> PoolLoad {
    let state = pool.state();
    let millis = |micros: u64| micros as f64 / 1000.0;
    PoolLoad {
        max: pool.max_size(),
        in_use: state.connections.saturating_sub(state.idle_connections),
        idle: state.idle_connections,
        checkouts: CHECKOUTS.load(Ordering::Relaxed),
        waits: SLOW_CHECKOUTS.load(Ordering::Relaxed),
        timeouts: CHECKOUT_TIMEOUTS.load(Ordering::Relaxed),
        wait_ms_max: millis(CHECKOUT_WAIT_US_MAX.load(Ordering::Relaxed)),
        wait_ms_total: millis(CHECKOUT_WAIT_US_TOTAL.load(Ordering::Relaxed)),
    }
}

/// A database written by a newer Ratspeak. [`refuse_newer_database`] and
/// [`init_schema`] refuse it before writing anything.
#[derive(Debug, thiserror::Error)]
#[error("database schema {found} is newer than this build ({supported})")]
pub struct NewerSchema {
    pub found: i64,
    pub supported: i64,
}

/// The recorded schema version, `None` before the schema exists. A version
/// that cannot be read is an error, never a fresh database. Older code must
/// never run against a schema it does not understand.
fn understood_schema_version(
    conn: &Connection,
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    let has_schema: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
        [],
        |row| row.get::<_, i64>(0),
    )? > 0;
    if !has_schema {
        return Ok(None);
    }
    let version = conn
        .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or(0);
    if version > SCHEMA_VERSION {
        return Err(NewerSchema {
            found: version,
            supported: SCHEMA_VERSION,
        }
        .into());
    }
    Ok(Some(version))
}

/// Refuse a database written by a newer Ratspeak, or one whose version cannot
/// be read, before anything opens it for writing. Nothing is written to the
/// database. With no WAL or journal beside it, every committed page is in the
/// file, which is opened as immutable and so gains no side files; otherwise
/// the read goes through the side files already there.
pub fn refuse_newer_database(
    data_dir: &Path,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(conn) = open_untouched(data_dir)? {
        understood_schema_version(&conn)?;
    }
    Ok(())
}

/// The identities the profile's database records, read without writing;
/// none without a database.
pub fn recorded_identities(
    data_dir: &Path,
) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(conn) = open_untouched(data_dir)? else {
        return Ok(Vec::new());
    };
    if !table_exists(&conn, "identities")? {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare("SELECT hash FROM identities")?;
    let hashes = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(hashes)
}

/// A read-only connection to the profile's database that writes nothing and
/// adds no side files; `None` without a database. With no WAL or journal
/// beside it the file is opened immutable; otherwise reads go through the
/// side files already there.
pub fn open_untouched(
    data_dir: &Path,
) -> Result<Option<Connection>, Box<dyn std::error::Error + Send + Sync>> {
    let ratspeak_dir = data_dir.join(".ratspeak");
    let db_path = ratspeak_dir.join("ratspeak.db");
    if !db_path.try_exists()? {
        return Ok(None);
    }
    let mut journaled = false;
    for side_file in ["ratspeak.db-wal", "ratspeak.db-journal"] {
        journaled |= ratspeak_dir.join(side_file).try_exists()?;
    }
    let read_only = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let uri = if journaled {
        None
    } else {
        immutable_uri(&db_path)
    };
    let key = crate::cipher::key_for(&db_path)?;
    let immutable = uri.and_then(|uri| {
        Connection::open_with_flags(uri, read_only | rusqlite::OpenFlags::SQLITE_OPEN_URI).ok()
    });
    let conn = match immutable {
        Some(conn) => conn,
        // A path this platform's URIs cannot express is read the plain way.
        None => Connection::open_with_flags(&db_path, read_only)?,
    };
    if let Some(key) = key {
        key.apply(&conn)?;
    }
    Ok(Some(conn))
}

/// `path` as an SQLite URI that opens it immutable: read-only, with no locks
/// and no side files.
fn immutable_uri(path: &Path) -> Option<String> {
    let path = std::path::absolute(path).ok()?;
    let path = path.to_str()?;
    let mut uri = String::from(if cfg!(windows) { "file:///" } else { "file:" });
    for byte in path.bytes() {
        match byte {
            b'\\' if cfg!(windows) => uri.push('/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                uri.push(char::from(byte))
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?immutable=1");
    Some(uri)
}

/// Open a 2.x schema, creating it in a fresh database. A 1.x profile (below
/// [`crate::adoption::FIRST_2X_SCHEMA`]) is refused with [`LegacySchema`]: only
/// [`crate::adoption::adopt`] takes it, once, after a verified copy.
pub fn init_schema(pool: &DbPool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut conn = pool.get()?;

    if let Some(found) = understood_schema_version(&conn)?
        && found < crate::adoption::FIRST_2X_SCHEMA
    {
        return Err(LegacySchema { found }.into());
    }

    // The schema and its version row commit together: a database never holds
    // a schema without its version.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    apply_current_schema(&tx)?;
    let count: i64 = tx.query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))?;
    if count == 0 {
        tx.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            params![SCHEMA_VERSION],
        )?;
    }
    tx.commit()?;

    tracing::info!("Database schema initialized (version {SCHEMA_VERSION})");
    Ok(())
}

/// Tests' in-memory 1.x profiles: through the adoption transaction (there is
/// no profile folder to copy), then opened as the host opens them.
#[cfg(test)]
pub(crate) fn adopting_init_schema(
    pool: &DbPool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    {
        let mut conn = pool.get()?;
        if let Some(found) = understood_schema_version(&conn)?
            && found < crate::adoption::FIRST_2X_SCHEMA
        {
            adopt_transaction(&mut conn, found, false)?;
        }
    }
    init_schema(pool)
}

/// A Ratspeak 1.x database: stored schema below the 2.x space.
#[derive(Debug, thiserror::Error)]
#[error("database schema {found} is Ratspeak 1.x data, which only adopting opens")]
pub struct LegacySchema {
    pub found: i64,
}

/// Every table, index and trigger of the current schema, idempotently.
fn apply_current_schema(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(OUTBOX_SCHEMA_SQL)?;
    conn.execute_batch(MUTED_CONVERSATIONS_SCHEMA_SQL)?;
    conn.execute_batch(CALL_LOG_SCHEMA_SQL)?;
    conn.execute_batch(DELIVERY_FACTS_SCHEMA_SQL)?;
    conn.execute_batch(PROPAGATION_NODES_SCHEMA_SQL)?;
    conn.execute_batch(crate::admission::SCHEMA_SQL)?;
    conn.execute_batch(VOICE_FORMAT_SCHEMA_SQL)?;
    conn.execute_batch(CONVERSATION_THREADS_SCHEMA_SQL)?;
    conn.execute_batch(CONVERSATION_THREADS_INDEX_SQL)?;
    conn.execute_batch(RSNODE_SCHEMA_SQL)?;
    conn.execute_batch(CHANNEL_HISTORY_SCHEMA_SQL)?;
    conn.execute_batch(CHANNEL_ROOM_STATE_SCHEMA_SQL)?;
    conn.execute_batch(CHANNEL_PARTICIPANT_OBSERVATION_SCHEMA_SQL)?;
    reconcile_channel_history_usage(conn)
}

/// The rows adoption must carry over unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct KeptCounts {
    pub identities: i64,
    pub contacts: i64,
    pub messages: i64,
    pub attachments: i64,
}

pub fn kept_counts(conn: &Connection) -> Result<KeptCounts, rusqlite::Error> {
    counts(conn, "")
}

/// [`kept_counts`] from the tables alone, past an index that may be damaged.
pub fn kept_counts_unindexed(conn: &Connection) -> Result<KeptCounts, rusqlite::Error> {
    counts(conn, " NOT INDEXED")
}

fn counts(conn: &Connection, indexed: &str) -> Result<KeptCounts, rusqlite::Error> {
    let count = |table: &str| -> Result<i64, rusqlite::Error> {
        if !table_exists(conn, table)? {
            return Ok(0);
        }
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table}{indexed}"),
            [],
            |row| row.get(0),
        )
    };
    let attachments = if table_exists(conn, "messages")? {
        let columns = get_column_names(conn, "messages")?;
        let present: Vec<&str> = [
            "attachment_stored_name",
            "image_stored_name",
            "audio_stored_name",
        ]
        .into_iter()
        .filter(|column| columns.iter().any(|name| name == column))
        .collect();
        if present.is_empty() {
            0
        } else {
            let any = present
                .iter()
                .map(|column| format!("COALESCE({column}, '') != ''"))
                .collect::<Vec<_>>()
                .join(" OR ");
            conn.query_row(
                &format!("SELECT COUNT(*) FROM messages{indexed} WHERE {any}"),
                [],
                |row| row.get(0),
            )?
        }
    } else {
        0
    };
    Ok(KeptCounts {
        identities: count("identities")?,
        contacts: count("contacts")?,
        messages: count("messages")?,
        attachments,
    })
}

/// Every `(identity, stored name)` a message gives its attachment, image or
/// voice memo, in any schema that has the columns.
pub fn kept_file_refs(conn: &Connection) -> Result<Vec<(String, String)>, rusqlite::Error> {
    if !table_exists(conn, "messages")? {
        return Ok(Vec::new());
    }
    let columns = get_column_names(conn, "messages")?;
    let present: Vec<&str> = [
        "attachment_stored_name",
        "image_stored_name",
        "audio_stored_name",
    ]
    .into_iter()
    .filter(|column| columns.iter().any(|name| name == column))
    .collect();
    if present.is_empty() {
        return Ok(Vec::new());
    }
    let identity = if columns.iter().any(|name| name == "identity_id") {
        "COALESCE(identity_id, '')"
    } else {
        "''"
    };
    let mut refs = Vec::new();
    for column in present {
        let mut statement = conn.prepare(&format!(
            "SELECT {identity}, {column} FROM messages WHERE COALESCE({column}, '') != ''"
        ))?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        for row in rows {
            refs.push(row?);
        }
    }
    Ok(refs)
}

/// Which builds wrote a 1.x profile: the split's own 51-56 scope the peer
/// cache by identity, production's never do.
pub(crate) fn lineage(conn: &Connection, version: i64) -> Result<&'static str, rusqlite::Error> {
    let scoped = table_exists(conn, "identity_activity")?
        && get_column_names(conn, "identity_activity")?
            .iter()
            .any(|column| column == "identity_id");
    Ok(if version > 50 && scoped {
        "split"
    } else {
        "production"
    })
}

fn foreign_key_violations(conn: &Connection) -> Result<i64, rusqlite::Error> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    let mut count = 0;
    while rows.next()?.is_some() {
        count += 1;
    }
    Ok(count)
}

pub fn integrity_ok(conn: &Connection) -> Result<bool, rusqlite::Error> {
    let result: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    Ok(result == "ok")
}

/// Whether `conn` passes [`integrity_ok`], rebuilding its indexes first if
/// only that makes it pass; the healthy case is one check.
pub fn integrity_ok_after_reindex(conn: &Connection) -> Result<bool, rusqlite::Error> {
    if integrity_ok(conn)? {
        return Ok(true);
    }
    conn.execute_batch("REINDEX")?;
    let repaired = integrity_ok(conn)?;
    if repaired {
        tracing::warn!(
            reason = "index_rebuilt",
            "rebuilt a copied database's damaged indexes"
        );
    }
    Ok(repaired)
}

/// Why the adoption transaction rolled back.
#[derive(Debug, thiserror::Error)]
pub enum AdoptTransactionError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("check failed: {0}")]
    Check(String),
}

/// Every step from `from` to [`SCHEMA_VERSION`], the current schema and its
/// version in one `BEGIN IMMEDIATE` transaction, each step a savepoint. It
/// commits only when the result passes `integrity_check`, adds no foreign-key
/// violation and keeps [`KeptCounts`]; otherwise nothing changed. `reindex`
/// first rebuilds indexes the copy check found damaged.
pub fn adopt_transaction(
    conn: &mut Connection,
    from: i64,
    reindex: bool,
) -> Result<KeptCounts, AdoptTransactionError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if reindex {
        tx.execute_batch("REINDEX")?;
    }
    let before = kept_counts(&tx)?;
    let violations = foreign_key_violations(&tx)?;
    run_migrations(&tx, from)?;
    apply_current_schema(&tx)?;
    let rows = tx.execute(
        "UPDATE schema_version SET version = ?1",
        params![SCHEMA_VERSION],
    )?;
    if rows == 0 {
        tx.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            params![SCHEMA_VERSION],
        )?;
    }
    if !integrity_ok(&tx)? {
        return Err(AdoptTransactionError::Check("integrity_check".into()));
    }
    let added = foreign_key_violations(&tx)? - violations;
    if added > 0 {
        return Err(AdoptTransactionError::Check(format!(
            "{added} new foreign-key violations"
        )));
    }
    let after = kept_counts(&tx)?;
    if after != before {
        return Err(AdoptTransactionError::Check(format!(
            "rows changed: {before:?} became {after:?}"
        )));
    }
    tx.commit()?;
    tracing::info!(from, to = SCHEMA_VERSION, "adopted the profile's database");
    Ok(after)
}

/// The stored version of a database that may be checked without writing.
pub fn stored_version(
    conn: &Connection,
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    understood_schema_version(conn)
}

/// [`integrity_ok`] and [`kept_counts`] for adoption's copy check.
pub(crate) fn copy_matches(
    conn: &Connection,
    expected: KeptCounts,
) -> Result<bool, rusqlite::Error> {
    Ok(integrity_ok(conn)? && kept_counts(conn)? == expected)
}

/// Each identity's calls, as the host saw them end.
const CALL_LOG_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS call_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    identity_id TEXT NOT NULL,
    peer TEXT NOT NULL,
    direction TEXT NOT NULL CHECK (direction IN ('incoming', 'outgoing')),
    outcome TEXT NOT NULL
        CHECK (outcome IN ('answered', 'missed', 'declined', 'no_answer', 'failed')),
    started_at REAL NOT NULL,
    duration_secs INTEGER NOT NULL DEFAULT 0,
    seen INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_call_log_identity ON call_log(identity_id, started_at DESC);
";

/// When a sent message left and arrived, and its last failed try: what
/// Delivery details shows, kept beside the outbox, which settles away.
const DELIVERY_FACTS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS message_delivery (
    identity_id  TEXT NOT NULL,
    message_id   TEXT NOT NULL,
    sent_at      REAL,
    delivered_at REAL,
    attempts     INTEGER NOT NULL DEFAULT 0,
    last_try_at  REAL,
    last_error   TEXT,
    PRIMARY KEY (identity_id, message_id),
    FOREIGN KEY (message_id, identity_id)
        REFERENCES messages(id, identity_id) ON DELETE CASCADE
);

CREATE TRIGGER IF NOT EXISTS message_delivery_sent
AFTER UPDATE OF state ON messages
WHEN NEW.direction = 'outbound' AND NEW.state = 'sent' AND OLD.state IS NOT 'sent'
BEGIN
    INSERT INTO message_delivery (identity_id, message_id, sent_at)
    VALUES (NEW.identity_id, NEW.id, (julianday('now') - 2440587.5) * 86400.0)
    ON CONFLICT (identity_id, message_id) DO UPDATE SET sent_at = COALESCE(sent_at, excluded.sent_at);
END;

CREATE TRIGGER IF NOT EXISTS message_delivery_arrived
AFTER UPDATE OF state ON messages
WHEN NEW.direction = 'outbound' AND NEW.state IN ('delivered', 'propagated')
    AND OLD.state IS NOT NEW.state
BEGIN
    INSERT INTO message_delivery (identity_id, message_id, delivered_at)
    VALUES (NEW.identity_id, NEW.id, (julianday('now') - 2440587.5) * 86400.0)
    ON CONFLICT (identity_id, message_id) DO UPDATE SET delivered_at = excluded.delivered_at;
END;

-- A retry starts the times again; its tries keep counting.
CREATE TRIGGER IF NOT EXISTS message_delivery_retried
AFTER UPDATE OF state ON messages
WHEN NEW.direction = 'outbound' AND NEW.state = 'sending'
    AND OLD.state IN ('failed', 'rejected', 'cancelled')
BEGIN
    UPDATE message_delivery SET sent_at = NULL, delivered_at = NULL
    WHERE identity_id = NEW.identity_id AND message_id = NEW.id;
END;
"#;

const MUTED_CONVERSATIONS_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS muted_conversations (
    dest_hash TEXT NOT NULL,
    identity_id TEXT NOT NULL DEFAULT '',
    muted_at REAL,
    PRIMARY KEY (dest_hash, identity_id)
);
";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS identities (
    hash TEXT PRIMARY KEY,
    lxmf_hash TEXT,
    nickname TEXT DEFAULT '',
    display_name TEXT DEFAULT '',
    status TEXT NOT NULL DEFAULT '',
    created_at REAL NOT NULL,
    last_used REAL,
    is_active INTEGER DEFAULT 0,
    propagation_node TEXT DEFAULT '',
    propagation_enabled INTEGER DEFAULT 0,
    propagation_mode TEXT NOT NULL DEFAULT 'auto',
    propagation_auto_favor_static INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS contacts (
    dest_hash TEXT NOT NULL,
    identity_id TEXT DEFAULT '',
    display_name TEXT,
    identity_pubkey TEXT,
    first_seen REAL,
    last_seen REAL,
    trust TEXT DEFAULT 'pending',
    notes TEXT DEFAULT '',
    kind TEXT NOT NULL DEFAULT 'person',
    caps TEXT NOT NULL DEFAULT '',
    UNIQUE(dest_hash, identity_id)
);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT NOT NULL,
    source TEXT NOT NULL,
    destination TEXT NOT NULL,
    content TEXT DEFAULT '',
    title TEXT DEFAULT '',
    timestamp REAL NOT NULL,
    state TEXT DEFAULT 'unknown',
    direction TEXT DEFAULT 'outbound',
    rtt_ms REAL,
    hops INTEGER,
    path TEXT,
    identity_id TEXT NOT NULL DEFAULT '',
    attachment_name TEXT DEFAULT '',
    attachment_stored_name TEXT DEFAULT '',
    image_name TEXT DEFAULT '',
    image_stored_name TEXT DEFAULT '',
    reply_to_id TEXT DEFAULT '',
    reply_to_preview TEXT DEFAULT '',
    game_id TEXT DEFAULT '',
    game_action TEXT DEFAULT '',
    game_move_san TEXT DEFAULT '',
    delivery_method TEXT,
    audio_mode INTEGER CHECK (audio_mode IS NULL OR audio_mode BETWEEN 0 AND 255),
    audio_stored_name TEXT NOT NULL DEFAULT '',
    renderer INTEGER CHECK (renderer IS NULL OR renderer BETWEEN 0 AND 255),
    client_msg_id TEXT,
    paper_uri TEXT,
    thread TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (id, identity_id)
);

CREATE INDEX IF NOT EXISTS idx_messages_dest ON messages(destination);
CREATE INDEX IF NOT EXISTS idx_messages_source ON messages(source);
CREATE INDEX IF NOT EXISTS idx_messages_timestamp ON messages(timestamp);
CREATE INDEX IF NOT EXISTS idx_messages_identity ON messages(identity_id);
CREATE INDEX IF NOT EXISTS idx_messages_identity_ts ON messages(identity_id, timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_messages_unread ON messages(identity_id, direction, state, source);
CREATE INDEX IF NOT EXISTS idx_contacts_dest_identity ON contacts(dest_hash, identity_id);
CREATE INDEX IF NOT EXISTS idx_messages_identity_state ON messages(identity_id, state);
CREATE INDEX IF NOT EXISTS idx_messages_source_identity ON messages(source, identity_id, timestamp ASC);
CREATE INDEX IF NOT EXISTS idx_messages_dest_identity ON messages(destination, identity_id, timestamp ASC);

CREATE TABLE IF NOT EXISTS hidden_conversations (
    dest_hash TEXT NOT NULL,
    identity_id TEXT NOT NULL DEFAULT '',
    hidden_at REAL,
    PRIMARY KEY (dest_hash, identity_id)
);

CREATE TABLE IF NOT EXISTS blocked_contacts (
    dest_hash TEXT NOT NULL,
    identity_id TEXT NOT NULL DEFAULT '',
    display_name TEXT DEFAULT '',
    blocked_at REAL,
    PRIMARY KEY (dest_hash, identity_id)
);

-- Queue of escalations awaiting an announce. When the user blocks + escalates
-- to network blackhole but we have not yet seen the contact's identity, we
-- store the LXMF dest hash here. The announce-handler resolves and escalates
-- on first sighting, then deletes the row.
CREATE TABLE IF NOT EXISTS pending_blackholes (
    dest_hash       TEXT NOT NULL,
    identity_id     TEXT NOT NULL DEFAULT '',
    reason_label    TEXT DEFAULT NULL,
    ttl_seconds     REAL DEFAULT NULL,
    queued_at       REAL NOT NULL,
    PRIMARY KEY (dest_hash, identity_id)
);
CREATE INDEX IF NOT EXISTS idx_pending_blackholes_dest ON pending_blackholes(dest_hash);
CREATE INDEX IF NOT EXISTS idx_pending_blackholes_identity ON pending_blackholes(identity_id);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT
);

CREATE TABLE IF NOT EXISTS connection_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    identity_id TEXT NOT NULL DEFAULT '',
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    name TEXT DEFAULT '',
    last_used REAL NOT NULL,
    times_used INTEGER DEFAULT 1,
    UNIQUE(identity_id, host, port)
);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    content, title, id UNINDEXED, identity_id UNINDEXED,
    content='messages', content_rowid='rowid'
);

CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, content, title, id, identity_id)
    VALUES (new.rowid, new.content, new.title, new.id, new.identity_id);
END;

CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content, title, id, identity_id)
    VALUES ('delete', old.rowid, old.content, old.title, old.id, old.identity_id);
END;

DROP TRIGGER IF EXISTS messages_au;

CREATE TRIGGER messages_au AFTER UPDATE OF content, title ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content, title, id, identity_id)
    VALUES ('delete', old.rowid, old.content, old.title, old.id, old.identity_id);
    INSERT INTO messages_fts(rowid, content, title, id, identity_id)
    VALUES (new.rowid, new.content, new.title, new.id, new.identity_id);
END;

CREATE TABLE IF NOT EXISTS reactions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL,
    sender TEXT NOT NULL,
    emoji TEXT NOT NULL,
    timestamp REAL NOT NULL,
    identity_id TEXT DEFAULT '',
    UNIQUE(message_id, sender, emoji, identity_id)
);

CREATE INDEX IF NOT EXISTS idx_reactions_msg ON reactions(message_id);

CREATE TABLE IF NOT EXISTS games (
    game_id TEXT NOT NULL,
    game TEXT NOT NULL,
    contact_hash TEXT NOT NULL,
    identity_id TEXT DEFAULT '',
    challenger TEXT NOT NULL,
    state TEXT DEFAULT '',
    status TEXT DEFAULT 'pending',
    winner TEXT DEFAULT '',
    turn TEXT DEFAULT '',
    first_turn TEXT DEFAULT '',
    move_count INTEGER DEFAULT 0,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    PRIMARY KEY (game_id, identity_id)
);

CREATE INDEX IF NOT EXISTS idx_games_contact ON games(contact_hash, identity_id);
CREATE INDEX IF NOT EXISTS idx_games_status ON games(status);

CREATE TABLE IF NOT EXISTS app_sessions (
    session_id    TEXT NOT NULL,
    identity_id   TEXT NOT NULL DEFAULT '',
    app_id        TEXT NOT NULL,
    app_version   INTEGER NOT NULL DEFAULT 1,
    contact_hash  TEXT NOT NULL,
    initiator     TEXT NOT NULL DEFAULT '',
    status        TEXT NOT NULL DEFAULT 'pending',
    metadata      TEXT NOT NULL DEFAULT '{}',
    unread        INTEGER NOT NULL DEFAULT 0,
    created_at    REAL NOT NULL DEFAULT 0,
    updated_at    REAL NOT NULL DEFAULT 0,
    last_action_at REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (session_id, identity_id)
);

CREATE INDEX IF NOT EXISTS idx_app_sessions_contact ON app_sessions(contact_hash, identity_id);
CREATE INDEX IF NOT EXISTS idx_app_sessions_status ON app_sessions(status);
CREATE INDEX IF NOT EXISTS idx_app_sessions_app ON app_sessions(app_id);

CREATE TABLE IF NOT EXISTS app_actions (
    session_id    TEXT NOT NULL,
    identity_id   TEXT NOT NULL DEFAULT '',
    action_num    INTEGER NOT NULL,
    command       TEXT NOT NULL,
    payload_json  TEXT NOT NULL DEFAULT '{}',
    sender        TEXT NOT NULL,
    timestamp     REAL NOT NULL DEFAULT 0,
    -- Packed LRGP envelope, populated for outbound actions so the manual
    -- "Resend last move" path can re-transmit without re-dispatching.
    envelope_mp   BLOB,
    UNIQUE (session_id, identity_id, action_num)
);

-- Sidecar to the on-disk known_identities binary file; avoids per-announce
-- full-file rewrites. Display-name precedence: `contacts.display_name` over
-- `identity_activity.display_name`. Each local identity keeps its own rows:
-- what one identity heard or imported never shows to another.
CREATE TABLE IF NOT EXISTS identity_activity (
    identity_id    TEXT NOT NULL,
    dest_hash      TEXT NOT NULL,
    identity_hash  TEXT NOT NULL DEFAULT '',
    last_seen      REAL NOT NULL,
    first_seen     REAL NOT NULL,
    announce_count INTEGER NOT NULL DEFAULT 1,
    display_name   TEXT NOT NULL DEFAULT '',
    status         TEXT NOT NULL DEFAULT '',
    last_interface TEXT NOT NULL DEFAULT '',
    services       TEXT NOT NULL DEFAULT '',
    lxmf_compression_support TEXT NOT NULL DEFAULT '',
    announce_emitted INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (identity_id, dest_hash)
);
CREATE INDEX IF NOT EXISTS idx_identity_activity_last_seen ON identity_activity(identity_id, last_seen);
CREATE INDEX IF NOT EXISTS idx_identity_activity_identity_hash
    ON identity_activity(identity_hash) WHERE identity_hash <> '';

-- Channels service-state persists user intent and connection conveniences.
-- desired_* is the durable scheduler input; actual Link and JOIN state remains
-- runtime-owned. A separate bounded append log stores accepted transcript
-- observations without routing them through the LXMF conversation store.
CREATE TABLE IF NOT EXISTS channel_hubs (
    identity_id       TEXT NOT NULL,
    destination_hash  TEXT NOT NULL,
    label             TEXT NOT NULL DEFAULT '',
    nickname          TEXT NOT NULL DEFAULT '',
    added_at           REAL NOT NULL,
    last_connected    REAL NOT NULL DEFAULT 0,
    desired_connected INTEGER NOT NULL DEFAULT 0
        CHECK (desired_connected IN (0, 1)),
    PRIMARY KEY (identity_id, destination_hash),
    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS channel_rooms (
    identity_id          TEXT NOT NULL,
    hub_destination_hash TEXT NOT NULL,
    room_name            TEXT NOT NULL,
    added_at              REAL NOT NULL,
    last_joined           REAL NOT NULL DEFAULT 0,
    desired_joined        INTEGER NOT NULL DEFAULT 0
        CHECK (desired_joined IN (0, 1)),
    join_key_required     INTEGER NOT NULL DEFAULT 0
        CHECK (join_key_required IN (0, 1)),
    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
    FOREIGN KEY (identity_id, hub_destination_hash)
        REFERENCES channel_hubs(identity_id, destination_hash) ON DELETE CASCADE
);

-- Recoverable client join keys are encrypted to the owning Reticulum identity
-- before reaching SQLite. Keep ciphertext separate from ordinary room metadata
-- so it can never leak through the bookmark API or its Debug/Serialize shapes.
CREATE TABLE IF NOT EXISTS channel_room_secrets (
    identity_id          TEXT NOT NULL,
    hub_destination_hash TEXT NOT NULL,
    room_name            TEXT NOT NULL,
    seal_scheme          TEXT NOT NULL,
    seal_version         INTEGER NOT NULL CHECK (seal_version > 0),
    ciphertext           BLOB NOT NULL CHECK (length(ciphertext) > 0),
    updated_at           REAL NOT NULL,
    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
    FOREIGN KEY (identity_id, hub_destination_hash, room_name)
        REFERENCES channel_rooms(identity_id, hub_destination_hash, room_name)
        ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_channel_hubs_identity_recent
    ON channel_hubs(identity_id, last_connected DESC);
-- The first scheduler deliberately budgets one live hub. Enforce that in the
-- durable layer so concurrent callers or a crash cannot create two winners.
CREATE UNIQUE INDEX IF NOT EXISTS idx_channel_hubs_identity_desired
    ON channel_hubs(identity_id) WHERE desired_connected = 1;
CREATE INDEX IF NOT EXISTS idx_channel_rooms_identity_hub
    ON channel_rooms(identity_id, hub_destination_hash, room_name);

-- Hub registry: the rooms this node hosts and the operator policy on them.
-- Durable policy only; relayed traffic never lands here. Join keys persist as
-- a verifiable digest, never as a recoverable key.
CREATE TABLE IF NOT EXISTS channel_hub_rooms (
    identity_id      TEXT NOT NULL,
    room_name        TEXT NOT NULL,
    topic            TEXT NOT NULL DEFAULT '',
    key_salt         TEXT NOT NULL DEFAULT '',
    key_mac          TEXT NOT NULL DEFAULT '',
    key_pepper_id    TEXT NOT NULL DEFAULT '',
    moderated        INTEGER NOT NULL DEFAULT 0,
    invite_only      INTEGER NOT NULL DEFAULT 0,
    topic_ops_only   INTEGER NOT NULL DEFAULT 0,
    no_outside_msgs  INTEGER NOT NULL DEFAULT 0,
    private          INTEGER NOT NULL DEFAULT 0,
    created_at       REAL NOT NULL,
    last_used        REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (identity_id, room_name),
    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
);

-- Per-room grants. kind is op|voice|ban|invite; expires_at is 0 for permanent
-- grants and an absolute unix time for invites.
CREATE TABLE IF NOT EXISTS channel_hub_grants (
    identity_id  TEXT NOT NULL,
    room_name    TEXT NOT NULL,
    kind         TEXT NOT NULL,
    subject      TEXT NOT NULL,
    granted_at   REAL NOT NULL,
    expires_at   REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (identity_id, room_name, kind, subject),
    FOREIGN KEY (identity_id, room_name)
        REFERENCES channel_hub_rooms(identity_id, room_name) ON DELETE CASCADE
);

-- Hub-level identity bans (/kline).
CREATE TABLE IF NOT EXISTS channel_hub_klines (
    identity_id  TEXT NOT NULL,
    subject      TEXT NOT NULL,
    banned_at    REAL NOT NULL,
    PRIMARY KEY (identity_id, subject),
    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_contacts_identity ON contacts(identity_id);
CREATE INDEX IF NOT EXISTS idx_contacts_identity_name ON contacts(identity_id, display_name);
CREATE INDEX IF NOT EXISTS idx_blocked_identity ON blocked_contacts(identity_id);
CREATE INDEX IF NOT EXISTS idx_identities_active ON identities(is_active) WHERE is_active = 1;
"#;

// Kept outside `SCHEMA_SQL` so migrations and fresh initialization execute the
// exact same DDL. History deliberately has no bookmark foreign key: forgetting
// a saved hub or room must not silently erase the user's local transcript.
const CHANNEL_HISTORY_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS channel_history (
    sequence             INTEGER PRIMARY KEY AUTOINCREMENT,
    identity_id          TEXT NOT NULL,
    hub_destination_hash TEXT NOT NULL,
    room_name            TEXT NOT NULL,
    event_id             TEXT NOT NULL,
    kind                 TEXT NOT NULL
        CHECK (kind IN ('message', 'notice', 'action', 'join', 'part', 'error', 'system')),
    timestamp_ms          INTEGER NOT NULL CHECK (timestamp_ms >= 0),
    recorded_at_ms        INTEGER NOT NULL CHECK (recorded_at_ms >= 0),
    source_hash           TEXT,
    nickname              TEXT,
    text                  TEXT NOT NULL,
    ours                  INTEGER NOT NULL CHECK (ours IN (0, 1)),
    mentioned             INTEGER NOT NULL DEFAULT 0 CHECK (mentioned IN (0, 1)),
    UNIQUE (identity_id, hub_destination_hash, room_name, event_id),
    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_channel_history_room_sequence
    ON channel_history(
        identity_id, hub_destination_hash, room_name, sequence DESC
    );
CREATE INDEX IF NOT EXISTS idx_channel_history_identity_sequence
    ON channel_history(identity_id, sequence DESC);
CREATE INDEX IF NOT EXISTS idx_channel_history_identity_unread
    ON channel_history(identity_id, ours, sequence);
CREATE INDEX IF NOT EXISTS idx_channel_history_recorded_at
    ON channel_history(recorded_at_ms);
"#;

// Read position, delivery policy, and the last authenticated room topic survive
// history retention and bookmark removal. The sequence is deliberately not a
// foreign key: history rows may be pruned while the monotonic cursor remains
// valid for later appends.
const CHANNEL_ROOM_STATE_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS channel_room_state (
    identity_id          TEXT NOT NULL,
    hub_destination_hash TEXT NOT NULL,
    room_name            TEXT NOT NULL,
    last_read_sequence   INTEGER NOT NULL DEFAULT 0 CHECK (last_read_sequence >= 0),
    notification_level   TEXT NOT NULL DEFAULT 'mentions'
        CHECK (notification_level IN ('all', 'mentions', 'mute')),
    topic                TEXT NOT NULL DEFAULT ''
        CHECK (length(CAST(topic AS BLOB)) <= 512),
    updated_at_ms        INTEGER NOT NULL CHECK (updated_at_ms >= 0),
    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
);
"#;

// Identity-bearing roster observations are kept separately from transcript
// rows. A hub can supply a member in its initial roster without emitting an
// individual JOIN event; retaining that identity ensures a canonical avatar
// that was already shown cannot regress to an anonymous placeholder after an
// app restart. Explicit history clearing removes these rows too, while their
// age follows the configurable known-identity cache lifetime.
const CHANNEL_PARTICIPANT_OBSERVATION_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS channel_participant_observations (
    identity_id              TEXT NOT NULL,
    hub_destination_hash     TEXT NOT NULL,
    room_name                TEXT NOT NULL,
    participant_identity_hash TEXT NOT NULL,
    nickname                 TEXT,
    last_observed_at_ms      INTEGER NOT NULL CHECK (last_observed_at_ms >= 0),
    PRIMARY KEY (
        identity_id, hub_destination_hash, room_name, participant_identity_hash
    ),
    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_channel_participant_observations_room_recent
    ON channel_participant_observations(
        identity_id, hub_destination_hash, room_name, last_observed_at_ms DESC
    );
CREATE INDEX IF NOT EXISTS idx_channel_participant_observations_age
    ON channel_participant_observations(last_observed_at_ms);
"#;

// Estimated payload usage is materialized per room so the hot append path can
// enforce byte ceilings without summing thousands of transcript rows after
// every message. The estimate intentionally includes a fixed allowance for
// SQLite row/index metadata; it bounds retained content, while SQLite may keep
// freed pages at its high-water mark for later reuse.
const CHANNEL_HISTORY_USAGE_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS channel_history_room_usage (
    identity_id          TEXT NOT NULL,
    hub_destination_hash TEXT NOT NULL,
    room_name            TEXT NOT NULL,
    event_count          INTEGER NOT NULL CHECK (event_count >= 0),
    payload_bytes        INTEGER NOT NULL CHECK (payload_bytes >= 0),
    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
);

CREATE TRIGGER IF NOT EXISTS channel_history_usage_after_insert
AFTER INSERT ON channel_history
BEGIN
    INSERT INTO channel_history_room_usage (
        identity_id, hub_destination_hash, room_name, event_count, payload_bytes
    ) VALUES (
        NEW.identity_id,
        NEW.hub_destination_hash,
        NEW.room_name,
        1,
        128
            + length(CAST(NEW.identity_id AS BLOB))
            + length(CAST(NEW.hub_destination_hash AS BLOB))
            + length(CAST(NEW.room_name AS BLOB))
            + length(CAST(NEW.event_id AS BLOB))
            + length(CAST(NEW.kind AS BLOB))
            + length(CAST(COALESCE(NEW.source_hash, '') AS BLOB))
            + length(CAST(COALESCE(NEW.nickname, '') AS BLOB))
            + length(CAST(NEW.text AS BLOB))
    )
    ON CONFLICT (identity_id, hub_destination_hash, room_name)
    DO UPDATE SET
        event_count = event_count + 1,
        payload_bytes = payload_bytes + excluded.payload_bytes;
END;

CREATE TRIGGER IF NOT EXISTS channel_history_usage_after_delete
AFTER DELETE ON channel_history
BEGIN
    UPDATE channel_history_room_usage
    SET
        event_count = event_count - 1,
        payload_bytes = payload_bytes - (
            128
                + length(CAST(OLD.identity_id AS BLOB))
                + length(CAST(OLD.hub_destination_hash AS BLOB))
                + length(CAST(OLD.room_name AS BLOB))
                + length(CAST(OLD.event_id AS BLOB))
                + length(CAST(OLD.kind AS BLOB))
                + length(CAST(COALESCE(OLD.source_hash, '') AS BLOB))
                + length(CAST(COALESCE(OLD.nickname, '') AS BLOB))
                + length(CAST(OLD.text AS BLOB))
        )
    WHERE identity_id = OLD.identity_id
      AND hub_destination_hash = OLD.hub_destination_hash
      AND room_name = OLD.room_name;

    DELETE FROM channel_history_room_usage
    WHERE identity_id = OLD.identity_id
      AND hub_destination_hash = OLD.hub_destination_hash
      AND room_name = OLD.room_name
      AND event_count = 0;
END;
"#;

const CHANNEL_HISTORY_USAGE_REBUILD_SQL: &str = r#"
DELETE FROM channel_history_room_usage;
INSERT INTO channel_history_room_usage (
    identity_id, hub_destination_hash, room_name, event_count, payload_bytes
)
SELECT
    identity_id,
    hub_destination_hash,
    room_name,
    COUNT(*),
    SUM(
        128
            + length(CAST(identity_id AS BLOB))
            + length(CAST(hub_destination_hash AS BLOB))
            + length(CAST(room_name AS BLOB))
            + length(CAST(event_id AS BLOB))
            + length(CAST(kind AS BLOB))
            + length(CAST(COALESCE(source_hash, '') AS BLOB))
            + length(CAST(COALESCE(nickname, '') AS BLOB))
            + length(CAST(text AS BLOB))
    )
FROM channel_history
GROUP BY identity_id, hub_destination_hash, room_name;
"#;

fn reconcile_channel_history_usage(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(CHANNEL_HISTORY_USAGE_SCHEMA_SQL)?;
    // Some migration fixtures (and sufficiently old interrupted installs)
    // reach this step before the base schema has recreated `identities`.
    // Creating the FK table is valid, but touching it is not until the parent
    // exists. `init_schema` reconciles again immediately after `SCHEMA_SQL`.
    if table_exists(conn, "identities")? {
        conn.execute_batch(CHANNEL_HISTORY_USAGE_REBUILD_SQL)?;
    }
    Ok(())
}

/// One schema-version step as a savepoint of the adoption transaction, so a
/// failed step undoes itself and the transaction rolls back everything.
fn migration_step(
    conn: &Connection,
    to_version: i64,
    apply: impl FnOnce(&Connection) -> Result<(), rusqlite::Error>,
) -> Result<(), rusqlite::Error> {
    let name = format!("step_{to_version}");
    conn.execute_batch(&format!("SAVEPOINT {name}"))?;
    match apply(conn) {
        Ok(()) => conn.execute_batch(&format!("RELEASE {name}")),
        Err(e) => {
            if conn
                .execute_batch(&format!("ROLLBACK TO {name}; RELEASE {name}"))
                .is_err()
            {
                tracing::error!(
                    to_version,
                    reason = "rollback_failed",
                    "migration rollback failed"
                );
            }
            tracing::error!(
                to_version,
                reason = "migration_failed",
                "migration step failed; rolled back"
            );
            Err(e)
        }
    }
}

fn run_migrations(conn: &Connection, from_version: i64) -> Result<(), rusqlite::Error> {
    if from_version < 2 {
        migration_step(conn, 2, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS connection_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                host TEXT NOT NULL,
                port INTEGER NOT NULL,
                name TEXT DEFAULT '',
                last_used REAL NOT NULL,
                times_used INTEGER DEFAULT 1,
                UNIQUE(host, port)
            );
            UPDATE schema_version SET version = 2;",
            )?;
            tracing::info!("Migrated to schema version 2 (connection_history)");
            Ok(())
        })?;
    }

    if from_version < 3 {
        migration_step(conn, 3, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS identities (
                hash TEXT PRIMARY KEY,
                lxmf_hash TEXT,
                nickname TEXT DEFAULT '',
                display_name TEXT DEFAULT '',
                created_at REAL NOT NULL,
                last_used REAL,
                is_active INTEGER DEFAULT 0,
                propagation_node TEXT DEFAULT '',
                propagation_enabled INTEGER DEFAULT 0
            );",
            )?;

            let has_identity_id = {
                let mut stmt = conn.prepare("PRAGMA table_info(contacts)")?;
                let cols: Vec<String> = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .collect();
                cols.iter().any(|c| c == "identity_id")
            };

            if !has_identity_id {
                conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS contacts_new (
                    dest_hash TEXT NOT NULL,
                    identity_id TEXT DEFAULT '',
                    display_name TEXT,
                    identity_pubkey TEXT,
                    first_seen REAL,
                    last_seen REAL,
                    trust TEXT DEFAULT 'pending',
                    notes TEXT DEFAULT '',
                    UNIQUE(dest_hash, identity_id)
                );
                INSERT OR IGNORE INTO contacts_new
                    (dest_hash, identity_id, display_name, identity_pubkey, first_seen, last_seen, trust, notes)
                SELECT dest_hash, '', display_name, identity_pubkey, first_seen, last_seen, trust, notes
                FROM contacts;
                DROP TABLE contacts;
                ALTER TABLE contacts_new RENAME TO contacts;"
            )?;
            }

            let has_msg_identity = {
                let mut stmt = conn.prepare("PRAGMA table_info(messages)")?;
                let cols: Vec<String> = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .collect();
                cols.iter().any(|c| c == "identity_id")
            };
            if !has_msg_identity {
                conn.execute_batch("ALTER TABLE messages ADD COLUMN identity_id TEXT DEFAULT ''")?;
            }

            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_messages_identity ON messages(identity_id);
             UPDATE schema_version SET version = 3;",
            )?;
            tracing::info!("Migrated to schema version 3 (identities)");
            Ok(())
        })?;
    }

    if from_version < 4 {
        migration_step(conn, 4, |conn| {
            let msg_cols = get_column_names(conn, "messages")?;
            for col in &[
                "attachment_name",
                "attachment_stored_name",
                "image_name",
                "image_stored_name",
            ] {
                if !msg_cols.iter().any(|c| c == col) {
                    conn.execute_batch(&format!(
                        "ALTER TABLE messages ADD COLUMN {col} TEXT DEFAULT ''"
                    ))?;
                }
            }
            conn.execute_batch("UPDATE schema_version SET version = 4;")?;
            tracing::info!("Migrated to schema version 4 (attachment columns)");
            Ok(())
        })?;
    }

    if from_version < 5 {
        migration_step(conn, 5, |conn| {
            conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                content, title, id UNINDEXED, identity_id UNINDEXED,
                content='messages', content_rowid='rowid'
            );
            CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, content, title, id, identity_id)
                VALUES (new.rowid, new.content, new.title, new.id, new.identity_id);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content, title, id, identity_id)
                VALUES ('delete', old.rowid, old.content, old.title, old.id, old.identity_id);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE OF content, title ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content, title, id, identity_id)
                VALUES ('delete', old.rowid, old.content, old.title, old.id, old.identity_id);
                INSERT INTO messages_fts(rowid, content, title, id, identity_id)
                VALUES (new.rowid, new.content, new.title, new.id, new.identity_id);
            END;
            INSERT INTO messages_fts(messages_fts) VALUES('rebuild');
            UPDATE schema_version SET version = 5;"
        )?;
            tracing::info!("Migrated to schema version 5 (FTS5)");
            Ok(())
        })?;
    }

    if from_version < 6 {
        migration_step(conn, 6, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS reactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                message_id TEXT NOT NULL,
                sender TEXT NOT NULL,
                emoji TEXT NOT NULL,
                timestamp REAL NOT NULL,
                identity_id TEXT DEFAULT '',
                UNIQUE(message_id, sender, emoji, identity_id)
            );
            CREATE INDEX IF NOT EXISTS idx_reactions_msg ON reactions(message_id);",
            )?;
            let msg_cols = get_column_names(conn, "messages")?;
            if !msg_cols.iter().any(|c| c == "reply_to_id") {
                conn.execute_batch("ALTER TABLE messages ADD COLUMN reply_to_id TEXT DEFAULT ''")?;
            }
            if !msg_cols.iter().any(|c| c == "reply_to_preview") {
                conn.execute_batch(
                    "ALTER TABLE messages ADD COLUMN reply_to_preview TEXT DEFAULT ''",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 6;")?;
            tracing::info!("Migrated to schema version 6 (reactions, reply-to)");
            Ok(())
        })?;
    }

    if from_version < 7 {
        migration_step(conn, 7, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS games (
                game_id TEXT PRIMARY KEY,
                game TEXT NOT NULL,
                contact_hash TEXT NOT NULL,
                identity_id TEXT DEFAULT '',
                challenger TEXT NOT NULL,
                state TEXT DEFAULT '',
                status TEXT DEFAULT 'pending',
                winner TEXT DEFAULT '',
                turn TEXT DEFAULT '',
                first_turn TEXT DEFAULT 'challenger',
                move_count INTEGER DEFAULT 0,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_games_contact ON games(contact_hash, identity_id);
            CREATE INDEX IF NOT EXISTS idx_games_status ON games(status);",
            )?;
            let msg_cols = get_column_names(conn, "messages")?;
            if !msg_cols.iter().any(|c| c == "game_id") {
                conn.execute_batch("ALTER TABLE messages ADD COLUMN game_id TEXT DEFAULT ''")?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 7;")?;
            tracing::info!("Migrated to schema version 7 (games)");
            Ok(())
        })?;
    }

    if from_version < 8 {
        migration_step(conn, 8, |conn| {
            let game_cols = get_column_names(conn, "games")?;
            if !game_cols.iter().any(|c| c == "first_turn") {
                conn.execute_batch(
                    "ALTER TABLE games ADD COLUMN first_turn TEXT DEFAULT 'challenger'",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 8;")?;
            tracing::info!("Migrated to schema version 8 (first_turn)");
            Ok(())
        })?;
    }

    if from_version < 9 {
        migration_step(conn, 9, |conn| {
            let mut stmt = conn.prepare(
            "SELECT game_id, identity_id, challenger, contact_hash, turn, first_turn, winner FROM games"
        )?;
            let rows: Vec<(String, String, String, String, String, String, String)> = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2).unwrap_or_default(),
                        row.get::<_, String>(3).unwrap_or_default(),
                        row.get::<_, String>(4).unwrap_or_default(),
                        row.get::<_, String>(5).unwrap_or_default(),
                        row.get::<_, String>(6).unwrap_or_default(),
                    ))
                })?
                .filter_map(|r| r.ok())
                .collect();

            for (gid, iid, ch, co, turn, first_turn, winner) in rows {
                let new_turn = match turn.as_str() {
                    "challenger" => &ch,
                    "opponent" => &co,
                    _ => &turn,
                };
                let new_first = match first_turn.as_str() {
                    "challenger" => &ch,
                    "opponent" => &co,
                    _ => &first_turn,
                };
                let new_winner = match winner.as_str() {
                    "challenger" => &ch,
                    "opponent" => &co,
                    _ => &winner,
                };
                conn.execute(
                "UPDATE games SET turn = ?1, first_turn = ?2, winner = ?3 WHERE game_id = ?4 AND identity_id = ?5",
                params![new_turn, new_first, new_winner, gid, iid],
            )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 9;")?;
            tracing::info!("Migrated to schema version 9 (role→hash)");
            Ok(())
        })?;
    }

    if from_version < 10 {
        migration_step(conn, 10, |conn| {
            conn.execute_batch(
                "DROP TABLE IF EXISTS games;
            CREATE TABLE IF NOT EXISTS games (
                game_id TEXT NOT NULL,
                game TEXT NOT NULL,
                contact_hash TEXT NOT NULL,
                identity_id TEXT DEFAULT '',
                challenger TEXT NOT NULL,
                state TEXT DEFAULT '',
                status TEXT DEFAULT 'pending',
                winner TEXT DEFAULT '',
                turn TEXT DEFAULT '',
                first_turn TEXT DEFAULT '',
                move_count INTEGER DEFAULT 0,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                PRIMARY KEY (game_id, identity_id)
            );
            CREATE INDEX IF NOT EXISTS idx_games_contact ON games(contact_hash, identity_id);
            CREATE INDEX IF NOT EXISTS idx_games_status ON games(status);
            UPDATE schema_version SET version = 10;",
            )?;
            tracing::info!("Migrated to schema version 10 (games composite PK)");
            Ok(())
        })?;
    }

    if from_version < 11 {
        migration_step(conn, 11, |conn| {
            let msg_cols = get_column_names(conn, "messages")?;
            if !msg_cols.iter().any(|c| c == "game_action") {
                conn.execute_batch("ALTER TABLE messages ADD COLUMN game_action TEXT DEFAULT ''")?;
            }
            if !msg_cols.iter().any(|c| c == "game_move_san") {
                conn.execute_batch(
                    "ALTER TABLE messages ADD COLUMN game_move_san TEXT DEFAULT ''",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 11;")?;
            tracing::info!("Migrated to schema version 11 (game_action columns)");
            Ok(())
        })?;
    }

    if from_version < 12 {
        migration_step(conn, 12, |conn| {
            conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS app_sessions (
                session_id    TEXT NOT NULL,
                identity_id   TEXT NOT NULL DEFAULT '',
                app_id        TEXT NOT NULL,
                app_version   INTEGER NOT NULL DEFAULT 1,
                contact_hash  TEXT NOT NULL,
                initiator     TEXT NOT NULL DEFAULT '',
                status        TEXT NOT NULL DEFAULT 'pending',
                metadata      TEXT NOT NULL DEFAULT '{}',
                unread        INTEGER NOT NULL DEFAULT 0,
                created_at    REAL NOT NULL DEFAULT 0,
                updated_at    REAL NOT NULL DEFAULT 0,
                last_action_at REAL NOT NULL DEFAULT 0,
                PRIMARY KEY (session_id, identity_id)
            );
            CREATE INDEX IF NOT EXISTS idx_app_sessions_contact ON app_sessions(contact_hash, identity_id);
            CREATE INDEX IF NOT EXISTS idx_app_sessions_status ON app_sessions(status);
            CREATE INDEX IF NOT EXISTS idx_app_sessions_app ON app_sessions(app_id);
            CREATE TABLE IF NOT EXISTS app_actions (
                session_id    TEXT NOT NULL,
                identity_id   TEXT NOT NULL DEFAULT '',
                action_num    INTEGER NOT NULL,
                command       TEXT NOT NULL,
                payload_json  TEXT NOT NULL DEFAULT '{}',
                sender        TEXT NOT NULL,
                timestamp     REAL NOT NULL DEFAULT 0,
                UNIQUE (session_id, identity_id, action_num)
            );
            UPDATE schema_version SET version = 12;"
        )?;
            tracing::info!("Migrated to schema version 12 (LRGP tables)");
            Ok(())
        })?;
    }

    if from_version < 13 {
        migration_step(conn, 13, |conn| {
            conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_contacts_dest_identity ON contacts(dest_hash, identity_id);
            CREATE INDEX IF NOT EXISTS idx_messages_identity_state ON messages(identity_id, state);
            UPDATE schema_version SET version = 13;"
        )?;
            tracing::info!("Migrated to schema version 13 (additional indexes)");
            Ok(())
        })?;
    }

    if from_version < 14 {
        migration_step(conn, 14, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS blocked_contacts (
                dest_hash TEXT NOT NULL,
                identity_id TEXT NOT NULL DEFAULT '',
                display_name TEXT DEFAULT '',
                blocked_at REAL,
                PRIMARY KEY (dest_hash, identity_id)
            );
            UPDATE schema_version SET version = 14;",
            )?;
            tracing::info!("Migrated to schema version 14 (blocked_contacts)");
            Ok(())
        })?;
    }

    if from_version < 15 {
        migration_step(conn, 15, |conn| {
            conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_messages_source_identity ON messages(source, identity_id, timestamp ASC);
             CREATE INDEX IF NOT EXISTS idx_messages_dest_identity ON messages(destination, identity_id, timestamp ASC);
             UPDATE schema_version SET version = 15;"
        )?;
            tracing::info!("Migrated to schema version 15 (conversation query indexes)");
            Ok(())
        })?;
    }

    if from_version < 16 {
        migration_step(conn, 16, |conn| {
            // Backfill last_seen/first_seen from messages table.
            conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS identity_activity (
                 dest_hash      TEXT PRIMARY KEY,
                 last_seen      REAL NOT NULL,
                 first_seen     REAL NOT NULL,
                 announce_count INTEGER NOT NULL DEFAULT 1
             );
             CREATE INDEX IF NOT EXISTS idx_identity_activity_last_seen ON identity_activity(last_seen);

             CREATE INDEX IF NOT EXISTS idx_contacts_identity ON contacts(identity_id);
             CREATE INDEX IF NOT EXISTS idx_contacts_identity_name ON contacts(identity_id, display_name);
             CREATE INDEX IF NOT EXISTS idx_blocked_identity ON blocked_contacts(identity_id);
             CREATE INDEX IF NOT EXISTS idx_identities_active ON identities(is_active) WHERE is_active = 1;

             INSERT INTO identity_activity(dest_hash, last_seen, first_seen, announce_count)
             SELECT source, MAX(timestamp), MIN(timestamp), 0
             FROM messages
             WHERE source != ''
             GROUP BY source
             ON CONFLICT(dest_hash) DO UPDATE SET
                 last_seen  = MAX(excluded.last_seen,  last_seen),
                 first_seen = MIN(excluded.first_seen, first_seen);

             INSERT INTO identity_activity(dest_hash, last_seen, first_seen, announce_count)
             SELECT destination, MAX(timestamp), MIN(timestamp), 0
             FROM messages
             WHERE destination != ''
             GROUP BY destination
             ON CONFLICT(dest_hash) DO UPDATE SET
                 last_seen  = MAX(excluded.last_seen,  last_seen),
                 first_seen = MIN(excluded.first_seen, first_seen);

             UPDATE schema_version SET version = 16;"
        )?;
            tracing::info!("Migrated to schema version 16 (identity_activity + scaling indexes)");
            Ok(())
        })?;
    }

    if from_version < 17 {
        migration_step(conn, 17, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS lrgp_pending_sends (
                id                   INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id           TEXT NOT NULL,
                identity_id          TEXT NOT NULL,
                contact_hash         TEXT NOT NULL,
                app_id               TEXT NOT NULL,
                command              TEXT NOT NULL,
                envelope_mp          BLOB NOT NULL,
                envelope_hash        TEXT NOT NULL,
                fallback_text        TEXT NOT NULL,
                session_snapshot_json TEXT,
                first_attempt_at     REAL NOT NULL,
                last_attempt_at      REAL NOT NULL,
                attempt_count        INTEGER NOT NULL DEFAULT 0,
                last_transport_tried TEXT,
                msg_id               TEXT,
                UNIQUE (session_id, identity_id, command, envelope_hash)
            );
            CREATE INDEX IF NOT EXISTS idx_lrgp_pending_session
                ON lrgp_pending_sends(session_id, identity_id);
            UPDATE schema_version SET version = 17;",
            )?;
            tracing::info!("Migrated to schema version 17 (lrgp_pending_sends)");
            Ok(())
        })?;
    }

    if from_version < 18 {
        migration_step(conn, 18, |conn| {
            // Self-heal: empty session_id rows orphan the frontend `_allSessions` map.
            let sessions_removed =
                conn.execute("DELETE FROM app_sessions WHERE session_id = ''", [])?;
            let actions_removed =
                conn.execute("DELETE FROM app_actions WHERE session_id = ''", [])?;
            conn.execute_batch("UPDATE schema_version SET version = 18;")?;
            tracing::info!(
                "Migrated to schema version 18 (pruned {sessions_removed} empty-SID sessions, \
             {actions_removed} empty-SID actions)"
            );
            Ok(())
        })?;
    }

    if from_version < 19 {
        migration_step(conn, 19, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS identity_interface_activity (
                dest_hash      TEXT NOT NULL,
                interface_name TEXT NOT NULL,
                last_seen      REAL NOT NULL,
                first_seen     REAL NOT NULL,
                PRIMARY KEY (dest_hash, interface_name)
            );
            CREATE INDEX IF NOT EXISTS idx_iia_interface
                ON identity_interface_activity(interface_name);
            UPDATE schema_version SET version = 19;",
            )?;
            tracing::info!(
                "Migrated to schema version 19 (identity_interface_activity for per-interface peer tracking)"
            );
            Ok(())
        })?;
    }

    if from_version < 20 {
        migration_step(conn, 20, |conn| {
            // Unify peers on identity_activity; drop identity_interface_activity.
            let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
            if !cols.iter().any(|c| c == "display_name") {
                conn.execute_batch(
                    "ALTER TABLE identity_activity
                    ADD COLUMN display_name TEXT NOT NULL DEFAULT '';",
                )?;
            }
            conn.execute_batch(
                "DROP INDEX IF EXISTS idx_iia_interface;
             DROP TABLE IF EXISTS identity_interface_activity;

             UPDATE identity_activity
                SET display_name = (
                    SELECT display_name FROM contacts
                     WHERE contacts.dest_hash = identity_activity.dest_hash
                     LIMIT 1
                )
              WHERE display_name = ''
                AND EXISTS (
                    SELECT 1 FROM contacts
                     WHERE contacts.dest_hash = identity_activity.dest_hash
                       AND COALESCE(contacts.display_name, '') != ''
                );

             UPDATE schema_version SET version = 20;",
            )?;
            tracing::info!(
                "Migrated to schema version 20 (display_name on identity_activity, dropped identity_interface_activity)"
            );
            Ok(())
        })?;
    }

    if from_version < 21 {
        migration_step(conn, 21, |conn| {
            // Add `last_interface`; required by v22's DROP COLUMN below.
            let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
            if !cols.iter().any(|c| c == "last_interface") {
                conn.execute_batch(
                    "ALTER TABLE identity_activity
                    ADD COLUMN last_interface TEXT NOT NULL DEFAULT '';",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 21;")?;
            tracing::info!("Migrated to schema version 21 (last_interface on identity_activity)");
            Ok(())
        })?;
    }

    if from_version < 22 {
        migration_step(conn, 22, |conn| {
            let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
            if cols.iter().any(|c| c == "last_interface") {
                conn.execute_batch("ALTER TABLE identity_activity DROP COLUMN last_interface;")?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 22;")?;
            tracing::info!("Migrated to schema version 22 (dropped last_interface)");
            Ok(())
        })?;
    }

    if from_version < 23 {
        migration_step(conn, 23, |conn| {
            // Re-add `last_interface`; stamped atomically with `last_seen` per announce.
            let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
            if !cols.iter().any(|c| c == "last_interface") {
                conn.execute_batch(
                    "ALTER TABLE identity_activity
                    ADD COLUMN last_interface TEXT NOT NULL DEFAULT '';",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 23;")?;
            tracing::info!(
                "Migrated to schema version 23 (last_interface restored, atomic with announce)"
            );
            Ok(())
        })?;
    }

    if from_version < 24 {
        migration_step(conn, 24, |conn| {
            // Add propagation Off/Auto/Manual mode + favor_static.
            // Pre-existing `propagation_node` and `propagation_enabled` preserved;
            // `enable_propagation` becomes a shim mapping to mode.
            let cols = get_column_names(conn, "identities").unwrap_or_default();
            if !cols.iter().any(|c| c == "propagation_mode") {
                conn.execute_batch(
                    "ALTER TABLE identities
                    ADD COLUMN propagation_mode TEXT NOT NULL DEFAULT 'auto';",
                )?;
            }
            if !cols.iter().any(|c| c == "propagation_auto_favor_static") {
                conn.execute_batch(
                    "ALTER TABLE identities
                    ADD COLUMN propagation_auto_favor_static INTEGER NOT NULL DEFAULT 1;",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 24;")?;
            tracing::info!("Migrated to schema version 24 (propagation_mode + auto_favor_static)");
            Ok(())
        })?;
    }

    if from_version < 25 {
        migration_step(conn, 25, |conn| {
            // Persist the chosen LXMF delivery method per outbound message so the
            // UI can render proof-aware state icons (muted check for opportunistic,
            // accent check for direct, envelope for propagated).
            let cols = get_column_names(conn, "messages").unwrap_or_default();
            if !cols.iter().any(|c| c == "delivery_method") {
                conn.execute_batch("ALTER TABLE messages ADD COLUMN delivery_method TEXT;")?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 25;")?;
            tracing::info!("Migrated to schema version 25 (messages.delivery_method)");
            Ok(())
        })?;
    }

    if from_version < 26 {
        migration_step(conn, 26, |conn| {
            // LRGP application-layer retry queue removed — Direct's
            // MAX_DELIVERY_ATTEMPTS=5 is the actual transport-layer reliability,
            // and the queue's nonce-replay window (30 min) outran LRGP's per-
            // session dedup TTL (10 min), risking duplicate move application.
            conn.execute_batch("DROP TABLE IF EXISTS lrgp_pending_sends;")?;
            conn.execute_batch("UPDATE schema_version SET version = 26;")?;
            tracing::info!("Migrated to schema version 26 (drop lrgp_pending_sends)");
            Ok(())
        })?;
    }

    if from_version < 27 {
        migration_step(conn, 27, |conn| {
            // Persist the packed LRGP envelope per action so the manual "Resend
            // last move" path can re-transmit the exact same envelope without
            // re-dispatching through the LRGP router (which would reject the
            // resend as `not_your_turn` because local state already advanced).
            let cols = get_column_names(conn, "app_actions").unwrap_or_default();
            if !cols.iter().any(|c| c == "envelope_mp") {
                conn.execute_batch("ALTER TABLE app_actions ADD COLUMN envelope_mp BLOB;")?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 27;")?;
            tracing::info!("Migrated to schema version 27 (app_actions.envelope_mp)");
            Ok(())
        })?;
    }

    if from_version < 28 {
        migration_step(conn, 28, |conn| {
            conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS pending_blackholes (
                dest_hash       TEXT NOT NULL,
                identity_id     TEXT NOT NULL DEFAULT '',
                reason_label    TEXT DEFAULT NULL,
                ttl_seconds     REAL DEFAULT NULL,
                queued_at       REAL NOT NULL,
                PRIMARY KEY (dest_hash, identity_id)
            );
            CREATE INDEX IF NOT EXISTS idx_pending_blackholes_dest ON pending_blackholes(dest_hash);
            CREATE INDEX IF NOT EXISTS idx_pending_blackholes_identity ON pending_blackholes(identity_id);
            UPDATE schema_version SET version = 28;",
        )?;
            tracing::info!("Migrated to schema version 28 (pending_blackholes)");
            Ok(())
        })?;
    }

    if from_version < 29 {
        migration_step(conn, 29, |conn| {
            if table_exists(conn, "identity_activity")? {
                let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
                if !cols.iter().any(|c| c == "identity_hash") {
                    conn.execute_batch(
                        "ALTER TABLE identity_activity
                        ADD COLUMN identity_hash TEXT NOT NULL DEFAULT '';",
                    )?;
                }
                if !cols.iter().any(|c| c == "services") {
                    conn.execute_batch(
                        "ALTER TABLE identity_activity
                        ADD COLUMN services TEXT NOT NULL DEFAULT '';",
                    )?;
                }
                conn.execute_batch(
                    "UPDATE identity_activity
                    SET services = 'lxmf.delivery'
                  WHERE services = ''
                    AND (
                        dest_hash IN (SELECT source FROM messages WHERE source != '')
                        OR dest_hash IN (SELECT destination FROM messages WHERE destination != '')
                        OR dest_hash IN (SELECT dest_hash FROM contacts)
                    );",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 29;")?;
            tracing::info!("Migrated to schema version 29 (peer service aspects)");
            Ok(())
        })?;
    }

    if from_version < 30 {
        migration_step(conn, 30, |conn| {
            if table_exists(conn, "messages")? {
                let msg_cols = get_column_names(conn, "messages").unwrap_or_default();
                for (col, ddl) in [
                    ("rtt_ms", "REAL"),
                    ("hops", "INTEGER"),
                    ("path", "TEXT"),
                    ("identity_id", "TEXT DEFAULT ''"),
                    ("attachment_name", "TEXT DEFAULT ''"),
                    ("attachment_stored_name", "TEXT DEFAULT ''"),
                    ("image_name", "TEXT DEFAULT ''"),
                    ("image_stored_name", "TEXT DEFAULT ''"),
                    ("reply_to_id", "TEXT DEFAULT ''"),
                    ("reply_to_preview", "TEXT DEFAULT ''"),
                    ("game_id", "TEXT DEFAULT ''"),
                    ("game_action", "TEXT DEFAULT ''"),
                    ("game_move_san", "TEXT DEFAULT ''"),
                    ("delivery_method", "TEXT"),
                ] {
                    if !msg_cols.iter().any(|c| c == col) {
                        conn.execute_batch(&format!(
                            "ALTER TABLE messages ADD COLUMN {col} {ddl}"
                        ))?;
                    }
                }

                conn.execute_batch(
                "DROP TRIGGER IF EXISTS messages_ai;
                 DROP TRIGGER IF EXISTS messages_ad;
                 DROP TRIGGER IF EXISTS messages_au;
                 DROP TABLE IF EXISTS messages_fts;

                 ALTER TABLE messages RENAME TO messages_old;

                 CREATE TABLE messages (
                    id TEXT NOT NULL,
                    source TEXT NOT NULL,
                    destination TEXT NOT NULL,
                    content TEXT DEFAULT '',
                    title TEXT DEFAULT '',
                    timestamp REAL NOT NULL,
                    state TEXT DEFAULT 'unknown',
                    direction TEXT DEFAULT 'outbound',
                    rtt_ms REAL,
                    hops INTEGER,
                    path TEXT,
                    identity_id TEXT NOT NULL DEFAULT '',
                    attachment_name TEXT DEFAULT '',
                    attachment_stored_name TEXT DEFAULT '',
                    image_name TEXT DEFAULT '',
                    image_stored_name TEXT DEFAULT '',
                    reply_to_id TEXT DEFAULT '',
                    reply_to_preview TEXT DEFAULT '',
                    game_id TEXT DEFAULT '',
                    game_action TEXT DEFAULT '',
                    game_move_san TEXT DEFAULT '',
                    delivery_method TEXT,
                    PRIMARY KEY (id, identity_id)
                 );

                 INSERT OR IGNORE INTO messages (
                    id, source, destination, content, title, timestamp, state, direction,
                    rtt_ms, hops, path, identity_id,
                    attachment_name, attachment_stored_name, image_name, image_stored_name,
                    reply_to_id, reply_to_preview, game_id, game_action, game_move_san,
                    delivery_method
                 )
                 SELECT
                    id,
                    COALESCE(source, ''),
                    COALESCE(destination, ''),
                    COALESCE(content, ''),
                    COALESCE(title, ''),
                    COALESCE(timestamp, 0),
                    COALESCE(state, 'unknown'),
                    COALESCE(direction, 'outbound'),
                    rtt_ms,
                    hops,
                    path,
                    COALESCE(identity_id, ''),
                    COALESCE(attachment_name, ''),
                    COALESCE(attachment_stored_name, ''),
                    COALESCE(image_name, ''),
                    COALESCE(image_stored_name, ''),
                    COALESCE(reply_to_id, ''),
                    COALESCE(reply_to_preview, ''),
                    COALESCE(game_id, ''),
                    COALESCE(game_action, ''),
                    COALESCE(game_move_san, ''),
                    delivery_method
                 FROM messages_old;

                 DROP TABLE messages_old;

                 CREATE INDEX IF NOT EXISTS idx_messages_dest ON messages(destination);
                 CREATE INDEX IF NOT EXISTS idx_messages_source ON messages(source);
                 CREATE INDEX IF NOT EXISTS idx_messages_timestamp ON messages(timestamp);
                 CREATE INDEX IF NOT EXISTS idx_messages_identity ON messages(identity_id);
                 CREATE INDEX IF NOT EXISTS idx_messages_identity_ts ON messages(identity_id, timestamp DESC);
                 CREATE INDEX IF NOT EXISTS idx_messages_unread ON messages(identity_id, direction, state, source);
                 CREATE INDEX IF NOT EXISTS idx_messages_identity_state ON messages(identity_id, state);
                 CREATE INDEX IF NOT EXISTS idx_messages_source_identity ON messages(source, identity_id, timestamp ASC);
                 CREATE INDEX IF NOT EXISTS idx_messages_dest_identity ON messages(destination, identity_id, timestamp ASC);

                 CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    content, title, id UNINDEXED, identity_id UNINDEXED,
                    content='messages', content_rowid='rowid'
                 );
                 CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, content, title, id, identity_id)
                    VALUES (new.rowid, new.content, new.title, new.id, new.identity_id);
                 END;
                 CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content, title, id, identity_id)
                    VALUES ('delete', old.rowid, old.content, old.title, old.id, old.identity_id);
                 END;
                 CREATE TRIGGER messages_au AFTER UPDATE OF content, title ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content, title, id, identity_id)
                    VALUES ('delete', old.rowid, old.content, old.title, old.id, old.identity_id);
                    INSERT INTO messages_fts(rowid, content, title, id, identity_id)
                    VALUES (new.rowid, new.content, new.title, new.id, new.identity_id);
                 END;
                 INSERT INTO messages_fts(messages_fts) VALUES('rebuild');",
            )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 30;")?;
            tracing::info!("Migrated to schema version 30 (messages scoped by identity)");
            Ok(())
        })?;
    }

    if from_version < 31 {
        migration_step(conn, 31, |conn| {
            if table_exists(conn, "identities")? {
                let cols = get_column_names(conn, "identities").unwrap_or_default();
                if !cols.iter().any(|c| c == "status") {
                    conn.execute_batch(
                        "ALTER TABLE identities
                        ADD COLUMN status TEXT NOT NULL DEFAULT '';",
                    )?;
                }
            }
            if table_exists(conn, "identity_activity")? {
                let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
                if !cols.iter().any(|c| c == "status") {
                    conn.execute_batch(
                        "ALTER TABLE identity_activity
                        ADD COLUMN status TEXT NOT NULL DEFAULT '';",
                    )?;
                }
            }
            conn.execute_batch("UPDATE schema_version SET version = 31;")?;
            tracing::info!("Migrated to schema version 31 (announce status metadata)");
            Ok(())
        })?;
    }

    if from_version < 32 {
        migration_step(conn, 32, |conn| {
            // Repair databases that were marked v31 before both status columns were
            // actually present. Without identities.status, identity reads fail and
            // first-run setup incorrectly treats a populated profile as empty.
            if table_exists(conn, "identities")? {
                let cols = get_column_names(conn, "identities").unwrap_or_default();
                if !cols.iter().any(|c| c == "status") {
                    conn.execute_batch(
                        "ALTER TABLE identities
                        ADD COLUMN status TEXT NOT NULL DEFAULT '';",
                    )?;
                }
            }
            if table_exists(conn, "identity_activity")? {
                let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
                if !cols.iter().any(|c| c == "status") {
                    conn.execute_batch(
                        "ALTER TABLE identity_activity
                        ADD COLUMN status TEXT NOT NULL DEFAULT '';",
                    )?;
                }
            }
            conn.execute_batch("UPDATE schema_version SET version = 32;")?;
            tracing::info!("Migrated to schema version 32 (repair identity status columns)");
            Ok(())
        })?;
    }

    if from_version < 33 {
        migration_step(conn, 33, |conn| {
            if table_exists(conn, "identity_activity")? {
                let cols = get_column_names(conn, "identity_activity").unwrap_or_default();
                if !cols.iter().any(|c| c == "lxmf_compression_support") {
                    conn.execute_batch(
                        "ALTER TABLE identity_activity
                        ADD COLUMN lxmf_compression_support TEXT NOT NULL DEFAULT '';",
                    )?;
                }
            }
            conn.execute_batch("UPDATE schema_version SET version = 33;")?;
            tracing::info!("Migrated to schema version 33 (LXMF peer compression capability)");
            Ok(())
        })?;
    }

    if from_version < 34 {
        migration_step(conn, 34, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS channel_hubs (
                    identity_id       TEXT NOT NULL,
                    destination_hash  TEXT NOT NULL,
                    label             TEXT NOT NULL DEFAULT '',
                    nickname          TEXT NOT NULL DEFAULT '',
                    added_at           REAL NOT NULL,
                    last_connected    REAL NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, destination_hash),
                    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
                );
                CREATE TABLE IF NOT EXISTS channel_rooms (
                    identity_id          TEXT NOT NULL,
                    hub_destination_hash TEXT NOT NULL,
                    room_name            TEXT NOT NULL,
                    added_at              REAL NOT NULL,
                    last_joined           REAL NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
                    FOREIGN KEY (identity_id, hub_destination_hash)
                        REFERENCES channel_hubs(identity_id, destination_hash) ON DELETE CASCADE
                );
                CREATE INDEX IF NOT EXISTS idx_channel_hubs_identity_recent
                    ON channel_hubs(identity_id, last_connected DESC);
                CREATE INDEX IF NOT EXISTS idx_channel_rooms_identity_hub
                    ON channel_rooms(identity_id, hub_destination_hash, room_name);
                UPDATE schema_version SET version = 34;",
            )?;
            tracing::info!("Migrated to schema version 34 (Channels bookmarks)");
            Ok(())
        })?;
    }

    if from_version < 35 {
        migration_step(conn, 35, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS channel_hub_rooms (
                    identity_id      TEXT NOT NULL,
                    room_name        TEXT NOT NULL,
                    topic            TEXT NOT NULL DEFAULT '',
                    key_salt         TEXT NOT NULL DEFAULT '',
                    key_mac          TEXT NOT NULL DEFAULT '',
                    key_pepper_id    TEXT NOT NULL DEFAULT '',
                    moderated        INTEGER NOT NULL DEFAULT 0,
                    invite_only      INTEGER NOT NULL DEFAULT 0,
                    topic_ops_only   INTEGER NOT NULL DEFAULT 0,
                    no_outside_msgs  INTEGER NOT NULL DEFAULT 0,
                    private          INTEGER NOT NULL DEFAULT 0,
                    created_at       REAL NOT NULL,
                    last_used        REAL NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, room_name),
                    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
                );
                CREATE TABLE IF NOT EXISTS channel_hub_grants (
                    identity_id  TEXT NOT NULL,
                    room_name    TEXT NOT NULL,
                    kind         TEXT NOT NULL,
                    subject      TEXT NOT NULL,
                    granted_at   REAL NOT NULL,
                    expires_at   REAL NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, room_name, kind, subject),
                    FOREIGN KEY (identity_id, room_name)
                        REFERENCES channel_hub_rooms(identity_id, room_name) ON DELETE CASCADE
                );
                CREATE TABLE IF NOT EXISTS channel_hub_klines (
                    identity_id  TEXT NOT NULL,
                    subject      TEXT NOT NULL,
                    banned_at    REAL NOT NULL,
                    PRIMARY KEY (identity_id, subject),
                    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
                );
                UPDATE schema_version SET version = 35;",
            )?;
            tracing::info!("Migrated to schema version 35 (RRC hub registry)");
            Ok(())
        })?;
    }

    if from_version < 36 {
        migration_step(conn, 36, |conn| {
            if table_exists(conn, "channel_hubs")? {
                let columns = get_column_names(conn, "channel_hubs").unwrap_or_default();
                if !columns.iter().any(|column| column == "desired_connected") {
                    conn.execute_batch(
                        "ALTER TABLE channel_hubs
                         ADD COLUMN desired_connected INTEGER NOT NULL DEFAULT 0
                         CHECK (desired_connected IN (0, 1));",
                    )?;
                }
                conn.execute_batch(
                    "CREATE UNIQUE INDEX IF NOT EXISTS idx_channel_hubs_identity_desired
                     ON channel_hubs(identity_id) WHERE desired_connected = 1;",
                )?;
            }
            if table_exists(conn, "channel_rooms")? {
                let columns = get_column_names(conn, "channel_rooms").unwrap_or_default();
                if !columns.iter().any(|column| column == "desired_joined") {
                    conn.execute_batch(
                        "ALTER TABLE channel_rooms
                         ADD COLUMN desired_joined INTEGER NOT NULL DEFAULT 0
                         CHECK (desired_joined IN (0, 1));",
                    )?;
                }
            }
            conn.execute_batch("UPDATE schema_version SET version = 36;")?;
            tracing::info!("Migrated to schema version 36 (Channels desired state)");
            Ok(())
        })?;
    }

    if from_version < 37 {
        migration_step(conn, 37, |conn| {
            if table_exists(conn, "channel_rooms")? {
                let columns = get_column_names(conn, "channel_rooms").unwrap_or_default();
                if !columns.iter().any(|column| column == "join_key_required") {
                    conn.execute_batch(
                        "ALTER TABLE channel_rooms
                         ADD COLUMN join_key_required INTEGER NOT NULL DEFAULT 0
                         CHECK (join_key_required IN (0, 1));",
                    )?;
                }
            }
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS channel_room_secrets (
                    identity_id          TEXT NOT NULL,
                    hub_destination_hash TEXT NOT NULL,
                    room_name            TEXT NOT NULL,
                    seal_scheme          TEXT NOT NULL,
                    seal_version         INTEGER NOT NULL CHECK (seal_version > 0),
                    ciphertext           BLOB NOT NULL CHECK (length(ciphertext) > 0),
                    updated_at           REAL NOT NULL,
                    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
                    FOREIGN KEY (identity_id, hub_destination_hash, room_name)
                        REFERENCES channel_rooms(
                            identity_id, hub_destination_hash, room_name
                        ) ON DELETE CASCADE
                 );
                 UPDATE schema_version SET version = 37;",
            )?;
            tracing::info!("Migrated to schema version 37 (sealed Channels join keys)");
            Ok(())
        })?;
    }

    if from_version < 38 {
        migration_step(conn, 38, |conn| {
            conn.execute_batch(CHANNEL_HISTORY_SCHEMA_SQL)?;
            conn.execute_batch("UPDATE schema_version SET version = 38;")?;
            tracing::info!("Migrated to schema version 38 (bounded Channels history)");
            Ok(())
        })?;
    }

    if from_version < 39 {
        migration_step(conn, 39, |conn| {
            reconcile_channel_history_usage(conn)?;
            conn.execute_batch("UPDATE schema_version SET version = 39;")?;
            tracing::info!("Migrated to schema version 39 (Channels history payload budgets)");
            Ok(())
        })?;
    }

    if from_version < 40 {
        migration_step(conn, 40, |conn| {
            if table_exists(conn, "channel_history")? {
                let columns = get_column_names(conn, "channel_history").unwrap_or_default();
                if !columns.iter().any(|column| column == "mentioned") {
                    conn.execute_batch(
                        "ALTER TABLE channel_history
                         ADD COLUMN mentioned INTEGER NOT NULL DEFAULT 0
                         CHECK (mentioned IN (0, 1));",
                    )?;
                }
            }
            conn.execute_batch(CHANNEL_ROOM_STATE_SCHEMA_SQL)?;
            if table_exists(conn, "channel_history")? && table_exists(conn, "identities")? {
                // Existing transcripts predate durable read tracking. Treat
                // their current tail as read so an upgrade cannot generate a
                // retroactive wall of unread rooms or mention alerts.
                conn.execute_batch(
                    "INSERT INTO channel_room_state (
                        identity_id, hub_destination_hash, room_name,
                        last_read_sequence, notification_level, updated_at_ms
                     )
                     SELECT
                        identity_id, hub_destination_hash, room_name,
                        MAX(sequence), 'mentions', MAX(recorded_at_ms)
                     FROM channel_history
                     GROUP BY identity_id, hub_destination_hash, room_name
                     ON CONFLICT (
                        identity_id, hub_destination_hash, room_name
                     ) DO NOTHING;",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 40;")?;
            tracing::info!(
                "Migrated to schema version 40 (durable Channels read and mention state)"
            );
            Ok(())
        })?;
    }

    if from_version < 41 {
        migration_step(conn, 41, |conn| {
            conn.execute_batch(CHANNEL_PARTICIPANT_OBSERVATION_SCHEMA_SQL)?;
            conn.execute_batch("UPDATE schema_version SET version = 41;")?;
            tracing::info!(
                "Migrated to schema version 41 (durable Channels participant identities)"
            );
            Ok(())
        })?;
    }

    if from_version < 42 {
        migration_step(conn, 42, |conn| {
            let columns = get_column_names(conn, "channel_room_state")?;
            if !columns.iter().any(|column| column == "topic") {
                conn.execute_batch(
                    "ALTER TABLE channel_room_state
                     ADD COLUMN topic TEXT NOT NULL DEFAULT ''
                     CHECK (length(CAST(topic AS BLOB)) <= 512);",
                )?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 42;")?;
            tracing::info!("Migrated to schema version 42 (durable Channels room topics)");
            Ok(())
        })?;
    }

    if from_version < 43 {
        migration_step(conn, 43, |conn| {
            if table_exists(conn, "messages")? {
                let columns = get_column_names(conn, "messages")?;
                if !columns.iter().any(|column| column == "audio_mode") {
                    conn.execute_batch(
                        "ALTER TABLE messages
                         ADD COLUMN audio_mode INTEGER
                         CHECK (audio_mode IS NULL OR audio_mode BETWEEN 0 AND 255);",
                    )?;
                }
                if !columns.iter().any(|column| column == "audio_stored_name") {
                    conn.execute_batch(
                        "ALTER TABLE messages
                         ADD COLUMN audio_stored_name TEXT NOT NULL DEFAULT '';",
                    )?;
                }
            }
            conn.execute_batch("UPDATE schema_version SET version = 43;")?;
            tracing::info!("Migrated to schema version 43 (first-class LXMF audio messages)");
            Ok(())
        })?;
    }

    if from_version < 44 {
        migration_step(conn, 44, |conn| {
            conn.execute_batch(VOICE_FORMAT_SCHEMA_SQL)?;
            conn.execute_batch("UPDATE schema_version SET version = 44;")?;
            Ok(())
        })?;
    }

    if from_version < 45 {
        migration_step(conn, 45, |conn| {
            conn.execute_batch(crate::admission::SCHEMA_SQL)?;
            conn.execute_batch("UPDATE schema_version SET version = 45;")?;
            Ok(())
        })?;
    }

    if from_version < 46 {
        migration_step(conn, 46, |conn| {
            add_message_renderer_column(conn)?;
            conn.execute_batch("UPDATE schema_version SET version = 46;")?;
            tracing::info!("Migrated to schema version 46 (LXMF message renderer)");
            Ok(())
        })?;
    }

    if from_version < 47 {
        migration_step(conn, 47, |conn| {
            add_message_paper_uri_column(conn)?;
            conn.execute_batch("UPDATE schema_version SET version = 47;")?;
            tracing::info!("Migrated to schema version 47 (LXMF paper message URI)");
            Ok(())
        })?;
    }

    if from_version < 48 {
        migration_step(conn, 48, |conn| {
            if table_exists(conn, "messages")?
                && !get_column_names(conn, "messages")?
                    .iter()
                    .any(|column| column == "thread")
            {
                conn.execute_batch(
                    "ALTER TABLE messages ADD COLUMN thread TEXT NOT NULL DEFAULT '';",
                )?;
            }
            conn.execute_batch(CONVERSATION_THREADS_SCHEMA_SQL)?;
            conn.execute_batch("UPDATE schema_version SET version = 48;")?;
            tracing::info!("Migrated to schema version 48 (LXMF conversation threads)");
            Ok(())
        })?;
    }

    if from_version < 49 {
        migration_step(conn, 49, |conn| {
            if table_exists(conn, "contacts")? {
                let columns = get_column_names(conn, "contacts")?;
                if !columns.iter().any(|column| column == "kind") {
                    conn.execute_batch(
                        "ALTER TABLE contacts ADD COLUMN kind TEXT NOT NULL DEFAULT 'person';",
                    )?;
                }
                if !columns.iter().any(|column| column == "caps") {
                    conn.execute_batch(
                        "ALTER TABLE contacts ADD COLUMN caps TEXT NOT NULL DEFAULT '';",
                    )?;
                }
            }
            if table_exists(conn, "messages")? {
                conn.execute_batch(RSNODE_SCHEMA_SQL)?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 49;")?;
            tracing::info!("Migrated to schema version 49 (rsNode contacts and results)");
            Ok(())
        })?;
    }

    // Production's 47-49 are taken as they are; the split's outbox follows them.
    if from_version < 50 {
        migration_step(conn, 50, |conn| {
            if table_exists(conn, "messages")? {
                // An earlier split build took messages to its own 46 with the
                // outbox but no renderer, or to its own 47 with the outbox but
                // no paper URI.
                add_message_renderer_column(conn)?;
                add_message_paper_uri_column(conn)?;
                let columns = get_column_names(conn, "messages")?;
                if !columns.iter().any(|column| column == "client_msg_id") {
                    conn.execute_batch("ALTER TABLE messages ADD COLUMN client_msg_id TEXT;")?;
                }
                ensure_outbox_copy_sent(conn)?;
                conn.execute_batch(OUTBOX_SCHEMA_SQL)?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 50;")?;
            tracing::info!("Migrated to schema version 50 (durable outbox)");
            Ok(())
        })?;
    }

    if from_version < 51 {
        migration_step(conn, 51, |conn| {
            scope_identity_activity(conn)?;
            scope_connection_history(conn)?;
            scope_trusted_link_hosts(conn)?;
            conn.execute_batch("UPDATE schema_version SET version = 51;")?;
            tracing::info!("Migrated to schema version 51 (peer cache and history per identity)");
            Ok(())
        })?;
    }

    if from_version < 52 {
        migration_step(conn, 52, |conn| {
            // Step 50 creates the table from the current schema, columns included.
            if table_exists(conn, "lxmf_outbox")? {
                let columns = get_column_names(conn, "lxmf_outbox")?;
                if !columns.iter().any(|column| column == "auto_sends") {
                    conn.execute_batch(
                        "ALTER TABLE lxmf_outbox ADD COLUMN auto_sends INTEGER NOT NULL DEFAULT 0;",
                    )?;
                }
                if !columns.iter().any(|column| column == "last_auto_at") {
                    conn.execute_batch(
                        "ALTER TABLE lxmf_outbox ADD COLUMN last_auto_at REAL NOT NULL DEFAULT 0;",
                    )?;
                }
            }
            conn.execute_batch("UPDATE schema_version SET version = 52;")?;
            tracing::info!("Migrated to schema version 52 (outbox wake count)");
            Ok(())
        })?;
    }

    if from_version < 53 {
        migration_step(conn, 53, |conn| {
            scope_identity_activity(conn)?;
            scope_connection_history(conn)?;
            scope_trusted_link_hosts(conn)?;
            scope_propagation_nodes(conn)?;
            conn.execute_batch("UPDATE schema_version SET version = 53;")?;
            Ok(())
        })?;
    }

    // Production 53 added copy tracking; split 53 scoped peer data. Reconcile both
    // lineages idempotently, then install the current outbox triggers atomically.
    if from_version < 54 {
        migration_step(conn, 54, |conn| {
            reconcile_lineages(conn)?;
            conn.execute_batch("UPDATE schema_version SET version = 54;")?;
            Ok(())
        })?;
    }

    // Production 54 (Ratspeak 1.1.1 and 1.1.2) added announce emission times and
    // muted conversations to production 53; split 54 is the reconciliation above.
    // Either lineage arrives here, told apart by its tables, not its number.
    if from_version < 55 {
        migration_step(conn, 55, |conn| {
            reconcile_lineages(conn)?;
            if table_exists(conn, "identity_activity")?
                && !get_column_names(conn, "identity_activity")?
                    .iter()
                    .any(|column| column == "announce_emitted")
            {
                conn.execute_batch(
                    "ALTER TABLE identity_activity
                     ADD COLUMN announce_emitted INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            conn.execute_batch(MUTED_CONVERSATIONS_SCHEMA_SQL)?;
            // A mute belongs to one identity; one that names none is nobody's.
            conn.execute_batch("DELETE FROM muted_conversations WHERE identity_id = '';")?;
            conn.execute_batch("UPDATE schema_version SET version = 55;")?;
            tracing::info!("Migrated to schema version 55 (announce times, muted conversations)");
            Ok(())
        })?;
    }

    // Split 56: the call log and Delivery details' times and last error. Either
    // lineage at 54 passes 55 first; a second pass changes nothing.
    if from_version < 56 {
        migration_step(conn, 56, |conn| {
            reconcile_lineages(conn)?;
            conn.execute_batch(CALL_LOG_SCHEMA_SQL)?;
            if table_exists(conn, "messages")?
                && get_column_names(conn, "messages")?
                    .iter()
                    .any(|column| column == "direction")
            {
                conn.execute_batch(DELIVERY_FACTS_SCHEMA_SQL)?;
            }
            conn.execute_batch("UPDATE schema_version SET version = 56;")?;
            tracing::info!("Migrated to schema version 56 (call log, delivery facts)");
            Ok(())
        })?;
    }

    Ok(())
}

/// Brings either lineage's peer data, histories, and outbox to the split's
/// identity-scoped shape; a second pass changes nothing.
fn reconcile_lineages(conn: &Connection) -> Result<(), rusqlite::Error> {
    scope_identity_activity(conn)?;
    scope_connection_history(conn)?;
    scope_trusted_link_hosts(conn)?;
    scope_propagation_nodes(conn)?;
    if table_exists(conn, "messages")? {
        ensure_outbox_copy_sent(conn)?;
        conn.execute_batch("DROP TRIGGER IF EXISTS lxmf_outbox_settled; DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;")?;
        conn.execute_batch(OUTBOX_SCHEMA_SQL)?;
    }
    Ok(())
}

fn scope_propagation_nodes(conn: &Connection) -> Result<(), rusqlite::Error> {
    if table_exists(conn, "propagation_nodes")?
        && !get_column_names(conn, "propagation_nodes")?
            .iter()
            .any(|column| column == "identity_id")
    {
        conn.execute_batch("ALTER TABLE propagation_nodes RENAME TO unscoped_propagation_nodes;")?;
        conn.execute_batch(PROPAGATION_NODES_SCHEMA_SQL)?;
        conn.execute_batch("INSERT INTO propagation_nodes SELECT '', dest_hash, app_data, hops, last_seen FROM unscoped_propagation_nodes; DROP TABLE unscoped_propagation_nodes;")?;
    } else {
        conn.execute_batch(PROPAGATION_NODES_SCHEMA_SQL)?;
    }
    Ok(())
}

fn ensure_outbox_copy_sent(conn: &Connection) -> Result<(), rusqlite::Error> {
    if table_exists(conn, "lxmf_outbox")?
        && !get_column_names(conn, "lxmf_outbox")?
            .iter()
            .any(|column| column == "copy_sent")
    {
        conn.execute_batch(&format!(
            "ALTER TABLE lxmf_outbox ADD COLUMN copy_sent INTEGER NOT NULL DEFAULT 0;
             UPDATE lxmf_outbox SET copy_sent = 1 WHERE EXISTS (SELECT 1 FROM messages m
                 WHERE m.identity_id = lxmf_outbox.identity_id AND m.id = lxmf_outbox.message_id
                   AND m.state IN {});",
            sql_list(OutboundState::sends_a_copy)
        ))?;
    }
    Ok(())
}

const IDENTITY_ACTIVITY_COLUMNS: &[&str] = &[
    "dest_hash",
    "identity_hash",
    "last_seen",
    "first_seen",
    "announce_count",
    "display_name",
    "status",
    "last_interface",
    "services",
    "lxmf_compression_support",
    "announce_emitted",
];

/// A shared row goes to each identity whose user data names it (contact,
/// block, conversation, inbox node); one no identity names is dropped, since
/// announces rebuild it for whichever identity hears it next.
fn scope_identity_activity(conn: &Connection) -> Result<(), rusqlite::Error> {
    if !table_exists(conn, "identity_activity")? {
        return Ok(());
    }
    let existing = get_column_names(conn, "identity_activity")?;
    if existing.iter().any(|column| column == "identity_id") {
        return Ok(());
    }
    let mut owners = Vec::new();
    if table_exists(conn, "contacts")? {
        owners.push("SELECT identity_id AS owner, dest_hash AS dest FROM contacts");
    }
    if table_exists(conn, "blocked_contacts")? {
        owners.push("SELECT identity_id AS owner, dest_hash AS dest FROM blocked_contacts");
    }
    if table_exists(conn, "messages")? {
        owners.push("SELECT identity_id AS owner, source AS dest FROM messages");
        owners.push("SELECT identity_id AS owner, destination AS dest FROM messages");
    }
    if table_exists(conn, "identities")? {
        owners.push("SELECT hash AS owner, propagation_node AS dest FROM identities");
    }
    let columns: Vec<&str> = IDENTITY_ACTIVITY_COLUMNS
        .iter()
        .copied()
        .filter(|column| existing.iter().any(|have| have == column))
        .collect();
    let list = columns.join(", ");
    let selected = columns
        .iter()
        .map(|column| format!("ia.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    let create = SCHEMA_SQL
        .split("CREATE TABLE IF NOT EXISTS identity_activity (")
        .nth(1)
        .and_then(|rest| rest.split(");").next())
        .expect("identity_activity schema");
    conn.execute_batch(&format!(
        "CREATE TABLE identity_activity_scoped ({create});"
    ))?;
    if !owners.is_empty() {
        conn.execute_batch(&format!(
            "INSERT OR IGNORE INTO identity_activity_scoped (identity_id, {list})
             SELECT owners.owner, {selected}
             FROM identity_activity ia
             JOIN ({owners}) AS owners ON owners.dest = ia.dest_hash
             WHERE COALESCE(owners.owner, '') <> '';",
            owners = owners.join(" UNION ")
        ))?;
    }
    conn.execute_batch(
        "DROP TABLE identity_activity;
         ALTER TABLE identity_activity_scoped RENAME TO identity_activity;",
    )
}

/// Earlier servers stay unassigned (`identity_id = ''`, read by no identity)
/// until each identity claims the ones its own configuration names
/// (`claim_connection_history`).
fn scope_connection_history(conn: &Connection) -> Result<(), rusqlite::Error> {
    if !table_exists(conn, "connection_history")? {
        return Ok(());
    }
    if get_column_names(conn, "connection_history")?
        .iter()
        .any(|column| column == "identity_id")
    {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE connection_history_scoped (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             identity_id TEXT NOT NULL DEFAULT '',
             host TEXT NOT NULL,
             port INTEGER NOT NULL,
             name TEXT DEFAULT '',
             last_used REAL NOT NULL,
             times_used INTEGER DEFAULT 1,
             UNIQUE(identity_id, host, port)
         );
         INSERT INTO connection_history_scoped (host, port, name, last_used, times_used)
         SELECT host, port, COALESCE(name, ''), last_used, COALESCE(times_used, 1)
         FROM connection_history;
         DROP TABLE connection_history;
         ALTER TABLE connection_history_scoped RENAME TO connection_history;",
    )
}

/// The shared trust list can't be attributed, so each identity starts from it.
fn scope_trusted_link_hosts(conn: &Connection) -> Result<(), rusqlite::Error> {
    if !table_exists(conn, "settings")? || !table_exists(conn, "identities")? {
        return Ok(());
    }
    conn.execute_batch(&format!(
        "INSERT OR IGNORE INTO settings (key, value)
         SELECT '{TRUSTED_LINK_HOSTS_PREFIX}' || i.hash, s.value
         FROM settings s, identities i
         WHERE s.key = '{TRUSTED_LINK_HOSTS_LEGACY}';
         DELETE FROM settings WHERE key = '{TRUSTED_LINK_HOSTS_LEGACY}';"
    ))
}

const TRUSTED_LINK_HOSTS_LEGACY: &str = "trusted_link_hosts";
const TRUSTED_LINK_HOSTS_PREFIX: &str = "trusted_link_hosts:";

/// The settings key of an identity's trusted link hosts.
pub fn trusted_link_hosts_key(identity_id: &str) -> String {
    format!("{TRUSTED_LINK_HOSTS_PREFIX}{identity_id}")
}

fn add_message_paper_uri_column(conn: &Connection) -> Result<(), rusqlite::Error> {
    if table_exists(conn, "messages")?
        && !get_column_names(conn, "messages")?
            .iter()
            .any(|column| column == "paper_uri")
    {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN paper_uri TEXT;")?;
    }
    Ok(())
}

fn add_message_renderer_column(conn: &Connection) -> Result<(), rusqlite::Error> {
    if table_exists(conn, "messages")?
        && !get_column_names(conn, "messages")?
            .iter()
            .any(|column| column == "renderer")
    {
        conn.execute_batch(
            "ALTER TABLE messages
             ADD COLUMN renderer INTEGER
             CHECK (renderer IS NULL OR renderer BETWEEN 0 AND 255);",
        )?;
    }
    Ok(())
}

fn get_column_names(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(cols)
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params![table],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
}

pub use ratspeak_api::identity::IdentityRecord;

/// `Ok(None)` only when no identity is active; a failed read is an error.
pub fn get_active_identity(pool: &DbPool) -> Result<Option<IdentityRecord>, String> {
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {IDENTITY_SELECT_COLUMNS} FROM identities WHERE is_active = 1 LIMIT 1"
        ))
        .map_err(|e| format!("prepare: {e}"))?;
    stmt.query_row([], row_to_identity)
        .optional()
        .map_err(|e| format!("active identity: {e}"))
}

/// Identity hashes, most recently used first.
pub fn identity_hashes_by_last_use(pool: &DbPool) -> Result<Vec<String>, String> {
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let mut stmt = conn
        .prepare("SELECT hash FROM identities ORDER BY last_used DESC, created_at DESC")
        .map_err(|e| format!("prepare: {e}"))?;
    stmt.query_map([], |row| row.get(0))
        .and_then(|rows| rows.collect())
        .map_err(|e| format!("identities: {e}"))
}

pub fn get_all_identities(pool: &DbPool) -> Vec<IdentityRecord> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(&format!(
        "SELECT {IDENTITY_SELECT_COLUMNS} FROM identities ORDER BY created_at ASC"
    )) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map([], row_to_identity)
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

pub fn get_identity(pool: &DbPool, hash_hex: &str) -> Option<IdentityRecord> {
    let conn = pool.get().ok()?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {IDENTITY_SELECT_COLUMNS} FROM identities WHERE hash = ?1 LIMIT 1"
        ))
        .ok()?;
    stmt.query_row(params![hash_hex], row_to_identity).ok()
}

/// Process-wide identity-table generation. Bumped by every db-layer write
/// that can change which identity is active or a column the runtime caches
/// (lxmf hash, propagation settings) so runtime caches invalidate without
/// each caller remembering to — see
/// `ratspeak_runtime::helpers::active_identity_row`. Always after the write
/// commits or rolls back: bumped first, a reader could cache the old row under
/// the new generation and keep it.
static IDENTITY_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn identity_generation() -> u64 {
    IDENTITY_GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// For identity-table writes that bypass the helpers in this module
/// (factory reset's raw table wipe), once the write is done.
pub fn note_identity_tables_changed() {
    IDENTITY_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Bumps the identity-table generation when dropped, on every path. Declared
/// before the connection, so it drops after the write has committed or rolled
/// back, an uncertain commit included.
struct IdentityTablesWrite;

impl Drop for IdentityTablesWrite {
    fn drop(&mut self) {
        note_identity_tables_changed();
    }
}

pub fn save_identity(
    pool: &DbPool,
    hash_hex: &str,
    lxmf_hash: &str,
    nickname: &str,
    display_name: &str,
) {
    let _ = try_save_identity(pool, hash_hex, lxmf_hash, nickname, display_name);
}

/// As `save_identity`, reporting a row that was not written.
pub fn try_save_identity(
    pool: &DbPool,
    hash_hex: &str,
    lxmf_hash: &str,
    nickname: &str,
    display_name: &str,
) -> Result<(), String> {
    let _write = IdentityTablesWrite;
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let now = now_ts();
    // ON CONFLICT closes the race between two "not exists" → INSERT callers.
    // Only an activation marks an identity used.
    conn.execute(
        "INSERT INTO identities
             (hash, lxmf_hash, nickname, display_name, created_at, last_used,
              is_active, propagation_node, propagation_enabled)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, '', 0)
         ON CONFLICT(hash) DO UPDATE SET
             lxmf_hash    = excluded.lxmf_hash,
             nickname     = excluded.nickname,
             display_name = excluded.display_name",
        params![hash_hex, lxmf_hash, nickname, display_name, now],
    )
    .map_err(|e| format!("identity: {e}"))?;
    Ok(())
}

pub fn set_identity_propagation_node(
    pool: &DbPool,
    hash_hex: &str,
    propagation_node: &str,
) -> Result<(), String> {
    let _write = IdentityTablesWrite;
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let previous = conn
        .query_row(
            "SELECT COALESCE(propagation_node, '') FROM identities WHERE hash = ?1",
            params![hash_hex],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();
    conn.execute(
        "UPDATE identities SET propagation_node = ?1 WHERE hash = ?2",
        params![propagation_node, hash_hex],
    )
    .map_err(|e| format!("propagation_node: {e}"))?;
    drop(conn);
    // The replaced node was used too; keep it out of the pruner's reach.
    for node in [previous.as_str(), propagation_node] {
        record_used_propagation_node(pool, hash_hex, node);
    }
    Ok(())
}

/// `favor_static: None` keeps the stored value.
pub fn set_identity_propagation_settings(
    pool: &DbPool,
    hash_hex: &str,
    mode: &str,
    favor_static: Option<bool>,
) -> Result<(), String> {
    let _write = IdentityTablesWrite;
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    conn.execute(
        "UPDATE identities
            SET propagation_mode = ?1,
                propagation_auto_favor_static = COALESCE(?2, propagation_auto_favor_static)
          WHERE hash = ?3",
        params![mode, favor_static, hash_hex],
    )
    .map_err(|e| format!("propagation settings: {e}"))?;
    Ok(())
}

pub fn set_active_identity(pool: &DbPool, hash_hex: &str) -> Result<(), String> {
    activate(pool, hash_hex, true)
}

/// As `set_active_identity`, without counting it as a use: a switch counts
/// it once the identity has opened.
pub fn activate_identity(pool: &DbPool, hash_hex: &str) -> Result<(), String> {
    activate(pool, hash_hex, false)
}

pub fn mark_identity_used(pool: &DbPool, hash_hex: &str) -> Result<(), String> {
    let _write = IdentityTablesWrite;
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    conn.execute(
        "UPDATE identities SET last_used = ?1 WHERE hash = ?2",
        params![now_ts(), hash_hex],
    )
    .map_err(|e| format!("use: {e}"))?;
    Ok(())
}

fn activate(pool: &DbPool, hash_hex: &str, used: bool) -> Result<(), String> {
    let _write = IdentityTablesWrite;
    let mut conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin: {e}"))?;
    tx.execute("UPDATE identities SET is_active = 0", [])
        .map_err(|e| format!("deactivate: {e}"))?;
    let updated = if used {
        tx.execute(
            "UPDATE identities SET is_active = 1, last_used = ?1 WHERE hash = ?2",
            params![now_ts(), hash_hex],
        )
    } else {
        tx.execute(
            "UPDATE identities SET is_active = 1 WHERE hash = ?1",
            params![hash_hex],
        )
    }
    .map_err(|e| format!("activate: {e}"))?;
    if updated != 1 {
        return Err("identity not found".into());
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

/// Leave `hash_hex` inactive if it is the active identity.
pub fn deactivate_identity(pool: &DbPool, hash_hex: &str) -> Result<(), String> {
    let _write = IdentityTablesWrite;
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    conn.execute(
        "UPDATE identities SET is_active = 0 WHERE hash = ?1",
        params![hash_hex],
    )
    .map_err(|e| format!("deactivate: {e}"))?;
    Ok(())
}

pub fn update_identity(
    pool: &DbPool,
    hash_hex: &str,
    nickname: Option<&str>,
    display_name: Option<&str>,
) -> Result<(), String> {
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    if let Some(nn) = nickname {
        conn.execute(
            "UPDATE identities SET nickname = ?1 WHERE hash = ?2",
            params![nn, hash_hex],
        )
        .map_err(|e| format!("nickname: {e}"))?;
    }
    if let Some(dn) = display_name {
        conn.execute(
            "UPDATE identities SET display_name = ?1 WHERE hash = ?2",
            params![dn, hash_hex],
        )
        .map_err(|e| format!("display_name: {e}"))?;
    }
    Ok(())
}

pub fn update_identity_status(pool: &DbPool, hash_hex: &str, status: &str) -> Result<(), String> {
    let conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    conn.execute(
        "UPDATE identities SET status = ?1 WHERE hash = ?2",
        params![status, hash_hex],
    )
    .map_err(|e| format!("status: {e}"))?;
    Ok(())
}

/// One call in the call log.
#[derive(Debug, Clone, PartialEq)]
pub struct CallRow {
    pub id: i64,
    pub peer: String,
    pub direction: String,
    pub outcome: String,
    pub started_at: f64,
    pub duration_secs: u64,
    pub seen: bool,
}

/// Log a call of `identity_id` that ended; returns its id.
pub fn record_call(
    pool: &DbPool,
    identity_id: &str,
    peer: &str,
    direction: &str,
    outcome: &str,
    started_at: f64,
    duration_secs: u64,
) -> Result<i64, String> {
    if identity_id.is_empty() {
        return Err("no identity".into());
    }
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO call_log (identity_id, peer, direction, outcome, started_at, duration_secs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            identity_id,
            peer,
            direction,
            outcome,
            started_at,
            duration_secs as i64
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(conn.last_insert_rowid())
}

/// `identity_id`'s calls, newest first, started before `before` when given.
pub fn call_history(
    pool: &DbPool,
    identity_id: &str,
    limit: u32,
    before: Option<f64>,
) -> Result<Vec<CallRow>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT id, peer, direction, outcome, started_at, duration_secs, seen FROM call_log
             WHERE identity_id = ?1 AND (?2 IS NULL OR started_at < ?2)
             ORDER BY started_at DESC, id DESC LIMIT ?3",
        )
        .map_err(|error| error.to_string())?;
    stmt.query_map(params![identity_id, before, limit as i64], |row| {
        Ok(CallRow {
            id: row.get(0)?,
            peer: row.get(1)?,
            direction: row.get(2)?,
            outcome: row.get(3)?,
            started_at: row.get(4)?,
            duration_secs: row.get::<_, i64>(5)?.max(0) as u64,
            seen: row.get::<_, i64>(6)? != 0,
        })
    })
    .and_then(|rows| rows.collect())
    .map_err(|error| error.to_string())
}

/// Missed calls of `identity_id` not shown yet.
pub fn missed_unseen_calls(pool: &DbPool, identity_id: &str) -> u32 {
    pool.get()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM call_log
                 WHERE identity_id = ?1 AND outcome = 'missed' AND seen = 0",
                params![identity_id],
                |row| row.get::<_, i64>(0),
            )
            .ok()
        })
        .map_or(0, |count| count.max(0) as u32)
}

/// Missed calls of `identity_id` up to `until` count as seen.
pub fn mark_calls_seen(pool: &DbPool, identity_id: &str, until: f64) -> Result<(), String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.execute(
        "UPDATE call_log SET seen = 1
         WHERE identity_id = ?1 AND outcome = 'missed' AND seen = 0 AND started_at <= ?2",
        params![identity_id, until],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// What Delivery details shows of a sent message beyond its row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeliveryFacts {
    pub sent_at: Option<f64>,
    pub delivered_at: Option<f64>,
    pub attempts: u32,
    pub last_try_at: Option<f64>,
    pub last_error: Option<String>,
}

/// A try of `identity_id`'s message failed at `at`; `code` names why, or
/// `None` keeps the last reason (attempts ran out, the wait expired).
pub fn record_delivery_failure(
    pool: &DbPool,
    identity_id: &str,
    message_id: &str,
    code: Option<&str>,
    at: f64,
) -> Result<(), String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO message_delivery (identity_id, message_id, attempts, last_try_at, last_error)
         SELECT ?1, ?2, 1, ?4, ?3 WHERE EXISTS
             (SELECT 1 FROM messages WHERE identity_id = ?1 AND id = ?2)
         ON CONFLICT (identity_id, message_id) DO UPDATE SET
             attempts = attempts + 1, last_try_at = excluded.last_try_at,
             last_error = COALESCE(excluded.last_error, last_error)",
        params![identity_id, message_id, code, at],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn delivery_facts(pool: &DbPool, identity_id: &str, message_id: &str) -> DeliveryFacts {
    pool.get()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT sent_at, delivered_at, attempts, last_try_at, last_error
                 FROM message_delivery WHERE identity_id = ?1 AND message_id = ?2",
                params![identity_id, message_id],
                |row| {
                    Ok(DeliveryFacts {
                        sent_at: row.get(0)?,
                        delivered_at: row.get(1)?,
                        attempts: row.get::<_, i64>(2)?.max(0) as u32,
                        last_try_at: row.get(3)?,
                        last_error: row.get(4)?,
                    })
                },
            )
            .ok()
        })
        .unwrap_or_default()
}

/// One of `identity_id`'s own sent messages, as Delivery details reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct SentMessage {
    pub destination: String,
    pub state: String,
    pub timestamp: f64,
    pub delivery_method: Option<String>,
    pub rtt_ms: Option<f64>,
    pub hops: Option<u32>,
    /// When it waits in the outbox: queued at, and the sends Keep trying made.
    pub queued_at: Option<f64>,
    pub auto_sends: u32,
    pub last_auto_at: Option<f64>,
}

/// `identity_id`'s outbound message `message_id`, or `None` for anything else.
pub fn sent_message(pool: &DbPool, identity_id: &str, message_id: &str) -> Option<SentMessage> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT m.destination, COALESCE(m.state, 'unknown'), m.timestamp, m.delivery_method,
                m.rtt_ms, m.hops, o.queued_at, COALESCE(o.auto_sends, 0), o.last_auto_at
         FROM messages m LEFT JOIN lxmf_outbox o
           ON o.identity_id = m.identity_id AND o.message_id = m.id
         WHERE m.identity_id = ?1 AND m.id = ?2 AND m.direction = 'outbound'",
        params![identity_id, message_id],
        |row| {
            Ok(SentMessage {
                destination: row.get(0)?,
                state: row.get(1)?,
                timestamp: row.get(2)?,
                delivery_method: row.get(3)?,
                rtt_ms: row.get(4)?,
                hops: row.get::<_, Option<i64>>(5)?.map(|hops| hops.max(0) as u32),
                queued_at: row.get(6)?,
                auto_sends: row.get::<_, i64>(7)?.max(0) as u32,
                last_auto_at: row.get::<_, Option<f64>>(8)?.filter(|at| *at > 0.0),
            })
        },
    )
    .ok()
}

/// Every user-data table cleared by factory reset (`api_reset_database`).
/// Inventory-checked in tests: a new user-data table must be added here (or
/// explicitly exempted in the test) before it can ship.
pub const RESET_TABLES: &[&str] = &[
    "lxmf_inbound_receipts",
    "lxmf_inbound_effects",
    "lxmf_user_deleted",
    "lxmf_deleted_artifacts",
    "lxmf_download_suppression",
    "lxmf_admission_epochs",
    "lxmf_admission_barrier",
    "conversation_voice_formats",
    "conversation_threads",
    "conversation_thread_counters",
    "message_results",
    "rsnode_updates",
    "lxmf_outbox",
    "message_delivery",
    "call_log",
    "propagation_nodes",
    "messages",
    "contacts",
    "identities",
    "settings",
    "connection_history",
    "reactions",
    "games",
    "app_sessions",
    "app_actions",
    "hidden_conversations",
    "muted_conversations",
    "blocked_contacts",
    "identity_activity",
    "pending_blackholes",
    "channel_history",
    "channel_history_room_usage",
    "channel_room_state",
    "channel_participant_observations",
    "channel_room_secrets",
    "channel_rooms",
    "channel_hubs",
    "channel_hub_grants",
    "channel_hub_rooms",
    "channel_hub_klines",
];

/// Per-identity cascade for `delete_identity`. Static DELETEs (no format!()
/// interpolation), children before parents. Inventory-checked in tests
/// against every table carrying an `identity_id` column.
const IDENTITY_CASCADE: &[(&str, &str)] = &[
    (
        "lxmf_inbound_receipts",
        "DELETE FROM lxmf_inbound_receipts WHERE identity_id = ?1",
    ),
    (
        "lxmf_inbound_effects",
        "DELETE FROM lxmf_inbound_effects WHERE identity_id = ?1",
    ),
    (
        "lxmf_user_deleted",
        "DELETE FROM lxmf_user_deleted WHERE identity_id = ?1",
    ),
    (
        "lxmf_deleted_artifacts",
        "DELETE FROM lxmf_deleted_artifacts WHERE identity_id = ?1",
    ),
    (
        "lxmf_download_suppression",
        "DELETE FROM lxmf_download_suppression WHERE identity_id = ?1",
    ),
    (
        "lxmf_admission_epochs",
        "DELETE FROM lxmf_admission_epochs WHERE identity_id = ?1",
    ),
    (
        "app_actions",
        "DELETE FROM app_actions WHERE identity_id = ?1",
    ),
    (
        "app_sessions",
        "DELETE FROM app_sessions WHERE identity_id = ?1",
    ),
    ("games", "DELETE FROM games WHERE identity_id = ?1"),
    ("reactions", "DELETE FROM reactions WHERE identity_id = ?1"),
    (
        "hidden_conversations",
        "DELETE FROM hidden_conversations WHERE identity_id = ?1",
    ),
    (
        "muted_conversations",
        "DELETE FROM muted_conversations WHERE identity_id = ?1",
    ),
    ("call_log", "DELETE FROM call_log WHERE identity_id = ?1"),
    (
        "message_delivery",
        "DELETE FROM message_delivery WHERE identity_id = ?1",
    ),
    (
        "blocked_contacts",
        "DELETE FROM blocked_contacts WHERE identity_id = ?1",
    ),
    (
        "pending_blackholes",
        "DELETE FROM pending_blackholes WHERE identity_id = ?1",
    ),
    (
        "channel_history",
        "DELETE FROM channel_history WHERE identity_id = ?1",
    ),
    (
        "channel_history_room_usage",
        "DELETE FROM channel_history_room_usage WHERE identity_id = ?1",
    ),
    (
        "channel_room_state",
        "DELETE FROM channel_room_state WHERE identity_id = ?1",
    ),
    (
        "channel_participant_observations",
        "DELETE FROM channel_participant_observations WHERE identity_id = ?1",
    ),
    (
        "channel_room_secrets",
        "DELETE FROM channel_room_secrets WHERE identity_id = ?1",
    ),
    (
        "channel_rooms",
        "DELETE FROM channel_rooms WHERE identity_id = ?1",
    ),
    (
        "channel_hubs",
        "DELETE FROM channel_hubs WHERE identity_id = ?1",
    ),
    (
        "channel_hub_grants",
        "DELETE FROM channel_hub_grants WHERE identity_id = ?1",
    ),
    (
        "channel_hub_rooms",
        "DELETE FROM channel_hub_rooms WHERE identity_id = ?1",
    ),
    (
        "channel_hub_klines",
        "DELETE FROM channel_hub_klines WHERE identity_id = ?1",
    ),
    (
        "conversation_voice_formats",
        "DELETE FROM conversation_voice_formats WHERE identity_id = ?1",
    ),
    (
        "conversation_threads",
        "DELETE FROM conversation_threads WHERE identity_id = ?1",
    ),
    (
        "conversation_thread_counters",
        "DELETE FROM conversation_thread_counters WHERE identity_id = ?1",
    ),
    (
        "rsnode_updates",
        "DELETE FROM rsnode_updates WHERE identity_id = ?1",
    ),
    (
        "identity_activity",
        "DELETE FROM identity_activity WHERE identity_id = ?1",
    ),
    (
        "connection_history",
        "DELETE FROM connection_history WHERE identity_id = ?1",
    ),
    (
        "propagation_nodes",
        "DELETE FROM propagation_nodes WHERE identity_id = ?1",
    ),
    ("contacts", "DELETE FROM contacts WHERE identity_id = ?1"),
    (
        "lxmf_outbox",
        "DELETE FROM lxmf_outbox WHERE identity_id = ?1",
    ),
    ("messages", "DELETE FROM messages WHERE identity_id = ?1"),
    (
        "message_results",
        "DELETE FROM message_results WHERE identity_id = ?1",
    ),
];

pub fn delete_identity(pool: &DbPool, hash_hex: &str, cascade: bool) -> Result<(), String> {
    let _write = IdentityTablesWrite;
    let mut conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin: {e}"))?;
    if cascade {
        for (label, sql) in IDENTITY_CASCADE {
            tx.execute(sql, params![hash_hex])
                .map_err(|e| format!("delete {label}: {e}"))?;
        }
        tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![pending_network_lifts_key(hash_hex)],
        )
        .map_err(|e| format!("delete pending network lifts: {e}"))?;
        tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![trusted_link_hosts_key(hash_hex)],
        )
        .map_err(|e| format!("delete trusted link hosts: {e}"))?;
        tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![identity_backup_key(hash_hex)],
        )
        .map_err(|e| format!("delete identity backup record: {e}"))?;
    }
    tx.execute("DELETE FROM identities WHERE hash = ?1", params![hash_hex])
        .map_err(|e| format!("delete identity: {e}"))?;
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

pub fn save_contact(
    pool: &DbPool,
    dest_hash: &str,
    display_name: Option<&str>,
    trust: &str,
    identity_id: &str,
) {
    save_contact_with_identity_pubkey(pool, dest_hash, display_name, None, trust, identity_id);
}

pub fn save_contact_with_identity_pubkey(
    pool: &DbPool,
    dest_hash: &str,
    display_name: Option<&str>,
    identity_pubkey: Option<&str>,
    trust: &str,
    identity_id: &str,
) {
    // A row without an identity belongs to no one.
    if identity_id.is_empty() {
        tracing::warn!(reason = "no_identity", "save_contact refused");
        return;
    }
    let Some(conn) = pool.get().or_report("save_contact_with_identity_pubkey") else {
        return;
    };
    let now = now_ts();
    let exists: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM contacts WHERE dest_hash = ?1 AND identity_id = ?2",
            params![dest_hash, identity_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0;

    if exists {
        if let Some(dn) = display_name {
            conn.execute(
                "UPDATE contacts
                 SET display_name = ?1,
                     identity_pubkey = COALESCE(?2, identity_pubkey),
                     trust = ?3,
                     last_seen = ?4
                 WHERE dest_hash = ?5 AND identity_id = ?6",
                params![dn, identity_pubkey, trust, now, dest_hash, identity_id],
            )
            .or_report("save_contact_with_identity_pubkey");
        } else {
            conn.execute(
                "UPDATE contacts
                 SET identity_pubkey = COALESCE(?1, identity_pubkey),
                     trust = ?2,
                     last_seen = ?3
                 WHERE dest_hash = ?4 AND identity_id = ?5",
                params![identity_pubkey, trust, now, dest_hash, identity_id],
            )
            .or_report("save_contact_with_identity_pubkey");
        }
    } else {
        let dn = display_name.unwrap_or("");
        conn.execute(
            "INSERT INTO contacts (dest_hash, identity_id, display_name, identity_pubkey, first_seen, last_seen, trust, notes) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '')",
            params![dest_hash, identity_id, dn, identity_pubkey, now, now, trust],
        ).or_report("save_contact_with_identity_pubkey");
    }
}

pub fn delete_contact(pool: &DbPool, dest_hash: &str, identity_id: &str) {
    let Some(conn) = pool.get().or_report("delete_contact") else {
        return;
    };
    conn.execute(
        "DELETE FROM contacts WHERE dest_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .or_report("delete_contact");
}

pub use ratspeak_api::contacts::{BlockedContactRecord, Contact};

/// One saved contact, with its activity-row services.
#[derive(Debug, Clone, PartialEq)]
pub struct ContactRow {
    pub dest_hash: String,
    pub identity_id: String,
    pub display_name: Option<String>,
    pub identity_pubkey: Option<String>,
    pub first_seen: Option<f64>,
    pub last_seen: Option<f64>,
    pub trust: String,
    pub notes: String,
    pub services: Vec<String>,
    pub kind: String,
    pub caps: Vec<String>,
}

impl From<ContactRow> for Contact {
    fn from(row: ContactRow) -> Self {
        Self {
            hash: row.dest_hash,
            display_name: row.display_name,
            trust: row.trust,
            notes: row.notes,
            first_seen: row.first_seen,
            last_seen: row.last_seen,
            services: row.services,
            kind: row.kind,
            caps: row.caps,
        }
    }
}

// `row_to_contact` reads these positions.
macro_rules! contact_select_sql {
    () => {
        "SELECT
            c.dest_hash,
            c.identity_id,
            c.display_name,
            c.identity_pubkey,
            c.first_seen,
            c.last_seen,
            c.trust,
            c.notes,
            COALESCE(ia.services, '') AS services,
            c.kind,
            c.caps
         FROM contacts c
         LEFT JOIN identity_activity ia
           ON ia.dest_hash = c.dest_hash AND ia.identity_id = c.identity_id"
    };
}
const CONTACTS_FOR_IDENTITY_SQL: &str = concat!(
    contact_select_sql!(),
    " WHERE c.identity_id = ?1 ORDER BY c.display_name"
);

pub fn get_all_contacts(pool: &DbPool, identity_id: &str) -> Vec<ContactRow> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(CONTACTS_FOR_IDENTITY_SQL) {
        Ok(s) => s,
        Err(_) => return vec![],
    };

    stmt.query_map(params![identity_id], row_to_contact)
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

pub fn get_all_contacts_conn(conn: &Connection, identity_id: &str) -> Vec<ContactRow> {
    let mut stmt = match conn.prepare(CONTACTS_FOR_IDENTITY_SQL) {
        Ok(s) => s,
        Err(_) => return vec![],
    };

    stmt.query_map(params![identity_id], row_to_contact)
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

/// Updates display_name only when empty; preserves user-chosen names.
/// Names still-unnamed contacts from announced `(dest_hash, display_name)`
/// pairs in one transaction; returns whether any contact changed.
/// Contacts with no display name yet, by destination hash.
pub fn unnamed_contact_hashes(pool: &DbPool, identity_id: &str) -> Vec<String> {
    let Some(conn) = pool.get().or_report("unnamed_contact_hashes") else {
        return Vec::new();
    };
    let Some(mut stmt) = conn
        .prepare_cached(
            "SELECT dest_hash FROM contacts WHERE identity_id = ?1
             AND (display_name IS NULL OR display_name = '')",
        )
        .or_report("unnamed_contact_hashes")
    else {
        return Vec::new();
    };
    stmt.query_map(params![identity_id], |row| row.get::<_, String>(0))
        .or_report("unnamed_contact_hashes")
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

pub fn fill_unnamed_contact_names(
    pool: &DbPool,
    identity_id: &str,
    names: &[(String, String)],
) -> bool {
    let Some(mut conn) = pool.get().or_report("fill_unnamed_contact_names") else {
        return false;
    };
    let unnamed: std::collections::HashSet<String> = {
        let Some(mut stmt) = conn
            .prepare(
                "SELECT dest_hash FROM contacts WHERE identity_id = ?1
             AND (display_name IS NULL OR display_name = '')",
            )
            .or_report("fill_unnamed_contact_names")
        else {
            return false;
        };
        let Some(rows) = stmt
            .query_map(params![identity_id], |row| row.get::<_, String>(0))
            .or_report("fill_unnamed_contact_names")
        else {
            return false;
        };
        rows.filter_map(Result::ok).collect()
    };
    // Runs every stats poll: take the write lock only when an announce names one.
    let matched: Vec<_> = names
        .iter()
        .filter(|(dest, _)| unnamed.contains(dest))
        .collect();
    if matched.is_empty() {
        return false;
    }
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("fill_unnamed_contact_names")
    else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let mut changed = false;
    for (dest_hash, name) in matched {
        changed |= tx
            .execute(
                "UPDATE contacts SET display_name = ?1, last_seen = ?4
                 WHERE dest_hash = ?2 AND identity_id = ?3
                 AND (display_name IS NULL OR display_name = '')",
                params![name, dest_hash, identity_id, now],
            )
            .or_report("fill_unnamed_contact_names")
            .unwrap_or(0)
            > 0;
    }
    tx.commit()
        .or_report("fill_unnamed_contact_names")
        .is_some()
        && changed
}

pub fn get_contact(pool: &DbPool, dest_hash: &str, identity_id: &str) -> Option<ContactRow> {
    let conn = pool.get().ok()?;
    let mut stmt = conn
        .prepare(concat!(
            contact_select_sql!(),
            " WHERE c.dest_hash = ?1 AND c.identity_id = ?2"
        ))
        .ok()?;
    stmt.query_row(params![dest_hash, identity_id], row_to_contact)
        .ok()
}

pub const CONTACT_KIND_PERSON: &str = "person";
pub const CONTACT_KIND_DEVICE: &str = "device";
/// Speaks the rsNode messaging-management contract.
pub const CONTACT_CAP_RSNODE: &str = "rsnode";

fn parse_contact_caps(raw: &str) -> Vec<String> {
    let mut caps: Vec<String> = Vec::new();
    for cap in raw.split(',').map(str::trim).filter(|cap| !cap.is_empty()) {
        if !caps.iter().any(|known| known == cap) {
            caps.push(cap.to_owned());
        }
    }
    caps
}

/// Record a contact's kind and capabilities as a card states them.
pub fn set_contact_kind(
    pool: &DbPool,
    dest_hash: &str,
    identity_id: &str,
    kind: &str,
    caps: &[String],
) -> bool {
    let Some(conn) = pool.get().or_report("set_contact_kind") else {
        return false;
    };
    conn.execute(
        "UPDATE contacts SET kind = ?1, caps = ?2 WHERE dest_hash = ?3 AND identity_id = ?4",
        params![kind, caps.join(","), dest_hash, identity_id],
    )
    .or_report("set_contact_kind")
    .is_some_and(|changed| changed > 0)
}

/// Mark an existing contact as an rsNode device; true when that changed it.
pub fn mark_contact_rsnode_device(pool: &DbPool, dest_hash: &str, identity_id: &str) -> bool {
    let Some(conn) = pool.get().or_report("mark_contact_rsnode_device") else {
        return false;
    };
    let Some(Some((kind, caps))) = conn
        .query_row(
            "SELECT kind, caps FROM contacts WHERE dest_hash = ?1 AND identity_id = ?2",
            params![dest_hash, identity_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .or_report("mark_contact_rsnode_device")
    else {
        return false;
    };
    let mut caps = parse_contact_caps(&caps);
    let had_cap = caps.iter().any(|cap| cap == CONTACT_CAP_RSNODE);
    if kind == CONTACT_KIND_DEVICE && had_cap {
        return false;
    }
    if !had_cap {
        caps.push(CONTACT_CAP_RSNODE.to_owned());
    }
    conn.execute(
        "UPDATE contacts SET kind = ?1, caps = ?2 WHERE dest_hash = ?3 AND identity_id = ?4",
        params![CONTACT_KIND_DEVICE, caps.join(","), dest_hash, identity_id],
    )
    .or_report("mark_contact_rsnode_device")
    .is_some_and(|changed| changed > 0)
}

/// Add one capability to an existing device contact; true when that changed it.
pub fn add_contact_cap(pool: &DbPool, dest_hash: &str, identity_id: &str, cap: &str) -> bool {
    let Some(conn) = pool.get().or_report("add_contact_cap") else {
        return false;
    };
    let Some(Some(caps)) = conn
        .query_row(
            "SELECT caps FROM contacts WHERE dest_hash = ?1 AND identity_id = ?2 AND kind = ?3",
            params![dest_hash, identity_id, CONTACT_KIND_DEVICE],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .or_report("add_contact_cap")
    else {
        return false;
    };
    let mut caps = parse_contact_caps(&caps);
    if caps.iter().any(|known| known == cap) {
        return false;
    }
    caps.push(cap.to_owned());
    conn.execute(
        "UPDATE contacts SET caps = ?1 WHERE dest_hash = ?2 AND identity_id = ?3",
        params![caps.join(","), dest_hash, identity_id],
    )
    .or_report("add_contact_cap")
    .is_some_and(|changed| changed > 0)
}

/// Store a message's decoded FIELD_RESULTS (a JSON object).
pub fn save_message_results(
    pool: &DbPool,
    message_id: &str,
    identity_id: &str,
    results: &serde_json::Value,
) -> bool {
    let Some(conn) = pool.get().or_report("save_message_results") else {
        return false;
    };
    conn.execute(
        "INSERT OR REPLACE INTO message_results (message_id, identity_id, results)
         VALUES (?1, ?2, ?3)",
        params![message_id, identity_id, results.to_string()],
    )
    .or_report("save_message_results")
    .is_some()
}

fn get_message_results_batch(
    conn: &Connection,
    message_ids: &[String],
    identity_id: &str,
) -> std::collections::HashMap<String, serde_json::Value> {
    let mut out = std::collections::HashMap::new();
    for chunk in message_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT message_id, results FROM message_results
             WHERE identity_id = ? AND message_id IN ({placeholders})"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let params = std::iter::once(&identity_id as &dyn rusqlite::ToSql)
            .chain(chunk.iter().map(|id| id as &dyn rusqlite::ToSql))
            .collect::<Vec<_>>();
        let Ok(rows) = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            continue;
        };
        for (id, raw) in rows.filter_map(Result::ok) {
            if let Ok(value) = serde_json::from_str(&raw) {
                out.insert(id, value);
            }
        }
    }
    out
}

/// Attach each message's `results` in place.
fn attach_message_results(conn: &Connection, messages: &mut [Message], identity_id: &str) {
    let ids: Vec<String> = messages.iter().map(|m| m.id.clone()).collect();
    let mut results = get_message_results_batch(conn, &ids, identity_id);
    for message in messages {
        message.results = results.remove(&message.id);
    }
}

/// One firmware transfer to an rsNode, as persisted between attempts.
#[derive(Clone, Debug, PartialEq)]
pub struct RsnodeUpdateRow {
    pub contact: String,
    pub image_sha256: String,
    pub release: String,
    pub stage: String,
    pub sent: u32,
    pub total: u32,
    /// The node's status before the transfer, as the service encodes it.
    pub baseline: Option<String>,
    pub detail: String,
    pub updated_at: f64,
}

fn row_to_rsnode_update(row: &rusqlite::Row<'_>) -> rusqlite::Result<RsnodeUpdateRow> {
    Ok(RsnodeUpdateRow {
        contact: row.get(0)?,
        image_sha256: row.get(1)?,
        release: row.get(2)?,
        stage: row.get(3)?,
        sent: row.get::<_, i64>(4)?.clamp(0, u32::MAX as i64) as u32,
        total: row.get::<_, i64>(5)?.clamp(0, u32::MAX as i64) as u32,
        baseline: row.get(6)?,
        detail: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

const RSNODE_UPDATE_COLUMNS: &str =
    "contact, image_sha256, release, stage, sent, total, baseline, detail, updated_at";

pub fn save_rsnode_update(pool: &DbPool, identity_id: &str, row: &RsnodeUpdateRow) -> bool {
    let Some(conn) = pool.get().or_report("save_rsnode_update") else {
        return false;
    };
    conn.execute(
        "INSERT INTO rsnode_updates
            (identity_id, contact, image_sha256, release, stage, sent, total, baseline, detail, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(identity_id, contact, image_sha256) DO UPDATE SET
            release = excluded.release, stage = excluded.stage, sent = excluded.sent,
            total = excluded.total, baseline = excluded.baseline, detail = excluded.detail,
            updated_at = excluded.updated_at",
        params![
            identity_id,
            row.contact,
            row.image_sha256,
            row.release,
            row.stage,
            i64::from(row.sent),
            i64::from(row.total),
            row.baseline,
            row.detail,
            row.updated_at,
        ],
    )
    .or_report("save_rsnode_update")
    .is_some()
}

pub fn get_rsnode_update(
    pool: &DbPool,
    identity_id: &str,
    contact: &str,
    image_sha256: &str,
) -> Option<RsnodeUpdateRow> {
    let conn = pool.get().ok()?;
    conn.query_row(
        &format!(
            "SELECT {RSNODE_UPDATE_COLUMNS} FROM rsnode_updates
             WHERE identity_id = ?1 AND contact = ?2 AND image_sha256 = ?3"
        ),
        params![identity_id, contact, image_sha256],
        row_to_rsnode_update,
    )
    .optional()
    .ok()
    .flatten()
}

/// Every transfer of this identity whose stage is one of `stages`, newest first.
pub fn rsnode_updates_in_stages(
    pool: &DbPool,
    identity_id: &str,
    stages: &[&str],
) -> Vec<RsnodeUpdateRow> {
    let Ok(conn) = pool.get() else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT {RSNODE_UPDATE_COLUMNS} FROM rsnode_updates
         WHERE identity_id = ?1 ORDER BY updated_at DESC"
    )) else {
        return Vec::new();
    };
    stmt.query_map(params![identity_id], row_to_rsnode_update)
        .map(|rows| {
            rows.filter_map(Result::ok)
                .filter(|row| stages.contains(&row.stage.as_str()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn block_contact(pool: &DbPool, dest_hash: &str, display_name: &str, identity_id: &str) {
    if identity_id.is_empty() {
        tracing::warn!(reason = "no_identity", "block_contact refused");
        return;
    }
    let Some(conn) = pool.get().or_report("block_contact") else {
        return;
    };
    conn.execute(
        "INSERT OR REPLACE INTO blocked_contacts (dest_hash, identity_id, display_name, blocked_at) VALUES (?1, ?2, ?3, ?4)",
        params![dest_hash, identity_id, display_name, now_ts()],
    ).or_report("block_contact");
}

pub fn unblock_contact(pool: &DbPool, dest_hash: &str, identity_id: &str) {
    let Some(conn) = pool.get().or_report("unblock_contact") else {
        return;
    };
    conn.execute(
        "DELETE FROM blocked_contacts WHERE dest_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .or_report("unblock_contact");
}

pub fn get_blocked_contacts(pool: &DbPool, identity_id: &str) -> Vec<BlockedContactRecord> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(
        "SELECT dest_hash, display_name, blocked_at FROM blocked_contacts WHERE identity_id = ?1 ORDER BY blocked_at DESC"
    ) { Ok(s) => s, Err(_) => return vec![] };

    stmt.query_map(params![identity_id], |row| {
        Ok(BlockedContactRecord {
            hash: row.get::<_, String>(0)?,
            display_name: row.get::<_, String>(1).unwrap_or_default(),
            blocked_at: row.get::<_, f64>(2).unwrap_or(0.0),
        })
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

pub fn is_blocked(pool: &DbPool, dest_hash: &str, identity_id: &str) -> bool {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return false,
    };
    conn.query_row(
        "SELECT COUNT(*) FROM blocked_contacts WHERE dest_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

pub fn get_blocked_set(pool: &DbPool, identity_id: &str) -> std::collections::HashSet<String> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return Default::default(),
    };
    let mut stmt =
        match conn.prepare("SELECT dest_hash FROM blocked_contacts WHERE identity_id = ?1") {
            Ok(s) => s,
            Err(_) => return Default::default(),
        };

    stmt.query_map(params![identity_id], |row| row.get::<_, String>(0))
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

/// Whether `dest_hash` is an address this identity knows: heard, or saved as a contact.
pub fn lxmf_address_known(pool: &DbPool, dest_hash: &str, identity_id: &str) -> bool {
    let Ok(conn) = pool.get() else {
        return false;
    };
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM identity_activity WHERE identity_id = ?2 AND dest_hash = ?1)
             OR EXISTS(SELECT 1 FROM contacts WHERE dest_hash = ?1 AND identity_id = ?2)",
        params![dest_hash, identity_id],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

/// Whether this identity has heard an announce from `identity_hash`.
pub fn identity_hash_heard(pool: &DbPool, identity_id: &str, identity_hash: &str) -> bool {
    let Ok(conn) = pool.get() else {
        return false;
    };
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM identity_activity
                       WHERE identity_id = ?1 AND identity_hash = ?2 AND identity_hash <> '')",
        params![identity_id, identity_hash],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

pub fn identity_hash_for_dest(pool: &DbPool, identity_id: &str, dest_hash: &str) -> Option<String> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT identity_hash FROM identity_activity WHERE identity_id = ?1 AND dest_hash = ?2",
        params![identity_id, dest_hash],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

pub fn identity_hashes_for_dests(
    pool: &DbPool,
    identity_id: &str,
    dest_hashes: &[String],
) -> std::collections::HashMap<String, String> {
    if dest_hashes.is_empty() {
        return Default::default();
    }

    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return Default::default(),
    };
    let mut stmt = match conn.prepare(
        "SELECT identity_hash FROM identity_activity WHERE identity_id = ?1 AND dest_hash = ?2",
    ) {
        Ok(s) => s,
        Err(_) => return Default::default(),
    };

    let mut out = std::collections::HashMap::new();
    for dest_hash in dest_hashes {
        let identity_hash = stmt
            .query_row(params![identity_id, dest_hash], |row| {
                row.get::<_, String>(0)
            })
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(identity_hash) = identity_hash {
            out.insert(dest_hash.clone(), identity_hash);
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct PendingBlackholeRow {
    pub dest_hash: String,
    pub identity_id: String,
    pub reason_label: Option<String>,
    pub ttl_seconds: Option<f64>,
    pub queued_at: f64,
}

/// Insert a pending blackhole row. Returns true on success.
/// Uses INSERT OR REPLACE so re-blocking the same dest+identity refreshes the
/// queued_at timestamp without duplicating the row.
pub fn enqueue_pending_blackhole(
    pool: &DbPool,
    dest_hash: &str,
    identity_id: &str,
    reason_label: Option<&str>,
    ttl_seconds: Option<f64>,
) -> bool {
    if identity_id.is_empty() {
        tracing::warn!(reason = "no_identity", "enqueue_pending_blackhole refused");
        return false;
    }
    let Some(conn) = pool.get().or_report("enqueue_pending_blackhole") else {
        return false;
    };
    conn.execute(
        "INSERT OR REPLACE INTO pending_blackholes
            (dest_hash, identity_id, reason_label, ttl_seconds, queued_at)
            VALUES (?1, ?2, ?3, ?4, ?5)",
        params![dest_hash, identity_id, reason_label, ttl_seconds, now_ts()],
    )
    .or_report("enqueue_pending_blackhole")
    .is_some()
}

/// All pending rows for a given dest_hash across local identities. Used by
/// the announce-handler sweep, which sees the dest hash on the wire and may
/// have queued escalations under multiple receivers.
pub fn list_pending_blackholes_by_dest(pool: &DbPool, dest_hash: &str) -> Vec<PendingBlackholeRow> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(
        "SELECT dest_hash, identity_id, reason_label, ttl_seconds, queued_at
            FROM pending_blackholes WHERE dest_hash = ?1",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![dest_hash], |row| {
        Ok(PendingBlackholeRow {
            dest_hash: row.get::<_, String>(0)?,
            identity_id: row.get::<_, String>(1)?,
            reason_label: row.get::<_, Option<String>>(2)?,
            ttl_seconds: row.get::<_, Option<f64>>(3)?,
            queued_at: row.get::<_, f64>(4)?,
        })
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

/// All pending rows for a given local identity. Used by `api_blocked_contacts`
/// to decorate the blocked list with `is_blackhole_pending`.
pub fn list_pending_blackholes_for_identity(
    pool: &DbPool,
    identity_id: &str,
) -> Vec<PendingBlackholeRow> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(
        "SELECT dest_hash, identity_id, reason_label, ttl_seconds, queued_at
            FROM pending_blackholes WHERE identity_id = ?1 ORDER BY queued_at DESC",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![identity_id], |row| {
        Ok(PendingBlackholeRow {
            dest_hash: row.get::<_, String>(0)?,
            identity_id: row.get::<_, String>(1)?,
            reason_label: row.get::<_, Option<String>>(2)?,
            ttl_seconds: row.get::<_, Option<f64>>(3)?,
            queued_at: row.get::<_, f64>(4)?,
        })
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

/// Delete a pending row. Returns true if a row was removed.
pub fn clear_pending_blackhole(pool: &DbPool, dest_hash: &str, identity_id: &str) -> bool {
    let Some(conn) = pool.get().or_report("clear_pending_blackhole") else {
        return false;
    };
    conn.execute(
        "DELETE FROM pending_blackholes WHERE dest_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .map(|n| n > 0)
    .or_report("clear_pending_blackhole")
    .unwrap_or(false)
}

/// Unblocks whose network lift the identity's runtime never took, because it
/// stopped. Lifted when that identity's runtime is next up. A setting, so the
/// schema stays as it is.
/// Whether an identity's recovery phrase or a backup of it was saved.
pub fn identity_backup_key(identity_id: &str) -> String {
    format!("identity_backup:{identity_id}")
}

fn pending_network_lifts_key(identity_id: &str) -> String {
    format!("pending_network_lifts:{identity_id}")
}

/// The destinations whose network block `identity_id` still has to lift.
pub fn pending_network_lifts(pool: &DbPool, identity_id: &str) -> Vec<String> {
    get_setting(pool, &pending_network_lifts_key(identity_id))
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default()
}

/// Adds (`lift`) or removes a pending network lift; false if it was not stored.
fn update_pending_network_lifts(
    pool: &DbPool,
    identity_id: &str,
    dest_hash: &str,
    lift: bool,
) -> bool {
    if identity_id.is_empty() {
        return false;
    }
    let key = pending_network_lifts_key(identity_id);
    let Some(mut conn) = pool.get().or_report("update_pending_network_lifts") else {
        return false;
    };
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("update_pending_network_lifts")
    else {
        return false;
    };
    let mut lifts: Vec<String> = tx
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    lifts.retain(|dest| dest != dest_hash);
    if lift {
        lifts.push(dest_hash.to_string());
    }
    let written = if lifts.is_empty() {
        tx.execute("DELETE FROM settings WHERE key = ?1", params![key])
    } else {
        tx.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, serde_json::to_string(&lifts).unwrap_or_default()],
        )
    };
    written.or_report("update_pending_network_lifts").is_some()
        && tx
            .commit()
            .or_report("update_pending_network_lifts")
            .is_some()
}

pub fn queue_pending_network_lift(pool: &DbPool, identity_id: &str, dest_hash: &str) -> bool {
    update_pending_network_lifts(pool, identity_id, dest_hash, true)
}

pub fn clear_pending_network_lift(pool: &DbPool, identity_id: &str, dest_hash: &str) -> bool {
    update_pending_network_lifts(pool, identity_id, dest_hash, false)
}

pub fn get_message_delivery_method(
    pool: &DbPool,
    msg_id: &str,
    identity_id: &str,
) -> Option<String> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT delivery_method FROM messages \
         WHERE id = ?1 AND identity_id = ?2 AND direction = 'outbound' LIMIT 1",
        params![msg_id, identity_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
}

/// The contact an outbound message went to.
pub fn get_outbound_message_destination(
    pool: &DbPool,
    msg_id: &str,
    identity_id: &str,
) -> Option<String> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT destination FROM messages \
         WHERE id = ?1 AND identity_id = ?2 AND direction = 'outbound' LIMIT 1",
        params![msg_id, identity_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

pub fn update_message_delivery_method(
    pool: &DbPool,
    msg_id: &str,
    identity_id: &str,
    delivery_method: &str,
) {
    let Some(conn) = pool.get().or_report("update_message_delivery_method") else {
        return;
    };
    conn.execute(
        "UPDATE messages SET delivery_method = ?1 \
         WHERE id = ?2 AND identity_id = ?3 AND direction = 'outbound'",
        params![delivery_method, msg_id, identity_id],
    )
    .or_report("update_message_delivery_method");
}

pub fn message_exists(pool: &DbPool, msg_id: &str) -> bool {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return false,
    };
    conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE id = ?1",
        params![msg_id],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

pub fn message_exists_for_identity(pool: &DbPool, msg_id: &str, identity_id: &str) -> bool {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return false,
    };
    conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE id = ?1 AND identity_id = ?2",
        params![msg_id, identity_id],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

// Mirrors the `messages` table insert/update columns. Keeping the call explicit
// makes schema writes easy to trace at each persistence site.
#[allow(clippy::too_many_arguments)]
pub fn save_message(
    pool: &DbPool,
    msg_id: &str,
    source: &str,
    destination: &str,
    content: &str,
    title: &str,
    timestamp: f64,
    state: &str,
    direction: &str,
    identity_id: &str,
    attachment_name: &str,
    attachment_stored_name: &str,
    image_name: &str,
    image_stored_name: &str,
    reply_to_id: &str,
    reply_to_preview: &str,
    delivery_method: Option<&str>,
) {
    save_message_with_audio(
        pool,
        msg_id,
        source,
        destination,
        content,
        title,
        timestamp,
        state,
        direction,
        identity_id,
        attachment_name,
        attachment_stored_name,
        image_name,
        image_stored_name,
        reply_to_id,
        reply_to_preview,
        delivery_method,
        None,
        "",
        None,
        "",
    );
}

/// Persist a message with first-class LXMF audio metadata.
///
/// `audio_stored_name` points into the identity-scoped files directory. A
/// structurally valid but unavailable audio field retains its mode with
/// [`ATTACHMENT_UNAVAILABLE_STORED_NAME`], so media failure never erases the
/// enclosing message.
#[allow(clippy::too_many_arguments)]
pub fn save_message_with_audio(
    pool: &DbPool,
    msg_id: &str,
    source: &str,
    destination: &str,
    content: &str,
    title: &str,
    timestamp: f64,
    state: &str,
    direction: &str,
    identity_id: &str,
    attachment_name: &str,
    attachment_stored_name: &str,
    image_name: &str,
    image_stored_name: &str,
    reply_to_id: &str,
    reply_to_preview: &str,
    delivery_method: Option<&str>,
    audio_mode: Option<u8>,
    audio_stored_name: &str,
    renderer: Option<u8>,
    thread: &str,
) {
    if try_save_message_with_audio(
        pool,
        msg_id,
        source,
        destination,
        content,
        title,
        timestamp,
        state,
        direction,
        identity_id,
        attachment_name,
        attachment_stored_name,
        image_name,
        image_stored_name,
        reply_to_id,
        reply_to_preview,
        delivery_method,
        audio_mode,
        audio_stored_name,
        renderer,
        thread,
    )
    .is_err()
    {
        tracing::warn!(reason = "message_not_saved", "failed to persist message");
    }
}

/// Fallible message persistence for operations that must not enter the
/// network queue unless their local history row is durable.
#[allow(clippy::too_many_arguments)]
pub fn try_save_message(
    pool: &DbPool,
    msg_id: &str,
    source: &str,
    destination: &str,
    content: &str,
    title: &str,
    timestamp: f64,
    state: &str,
    direction: &str,
    identity_id: &str,
    attachment_name: &str,
    attachment_stored_name: &str,
    image_name: &str,
    image_stored_name: &str,
    reply_to_id: &str,
    reply_to_preview: &str,
    delivery_method: Option<&str>,
) -> Result<(), String> {
    try_save_message_with_audio(
        pool,
        msg_id,
        source,
        destination,
        content,
        title,
        timestamp,
        state,
        direction,
        identity_id,
        attachment_name,
        attachment_stored_name,
        image_name,
        image_stored_name,
        reply_to_id,
        reply_to_preview,
        delivery_method,
        None,
        "",
        None,
        "",
    )
}

/// Fallible first-class audio persistence used by outbound admission.
#[allow(clippy::too_many_arguments)]
pub fn try_save_message_with_audio(
    pool: &DbPool,
    msg_id: &str,
    source: &str,
    destination: &str,
    content: &str,
    title: &str,
    timestamp: f64,
    state: &str,
    direction: &str,
    identity_id: &str,
    attachment_name: &str,
    attachment_stored_name: &str,
    image_name: &str,
    image_stored_name: &str,
    reply_to_id: &str,
    reply_to_preview: &str,
    delivery_method: Option<&str>,
    audio_mode: Option<u8>,
    audio_stored_name: &str,
    renderer: Option<u8>,
    thread: &str,
) -> Result<(), String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    try_save_message_with_audio_conn(
        &conn,
        msg_id,
        source,
        destination,
        content,
        title,
        timestamp,
        state,
        direction,
        identity_id,
        attachment_name,
        attachment_stored_name,
        image_name,
        image_stored_name,
        reply_to_id,
        reply_to_preview,
        delivery_method,
        audio_mode,
        audio_stored_name,
        renderer,
        thread,
    )
}

/// Apply on the caller's transaction, including propagation admission.
#[allow(clippy::too_many_arguments)]
pub fn try_save_message_with_audio_conn(
    conn: &Connection,
    msg_id: &str,
    source: &str,
    destination: &str,
    content: &str,
    title: &str,
    timestamp: f64,
    state: &str,
    direction: &str,
    identity_id: &str,
    attachment_name: &str,
    attachment_stored_name: &str,
    image_name: &str,
    image_stored_name: &str,
    reply_to_id: &str,
    reply_to_preview: &str,
    delivery_method: Option<&str>,
    audio_mode: Option<u8>,
    audio_stored_name: &str,
    renderer: Option<u8>,
    thread: &str,
) -> Result<(), String> {
    if identity_id.is_empty() {
        return Err("no active identity".into());
    }
    let exists: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE id = ?1 AND identity_id = ?2",
            params![msg_id, identity_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| error.to_string())?
        > 0;

    if exists {
        conn.execute(
            "UPDATE messages SET state = ?1 WHERE id = ?2 AND identity_id = ?3",
            params![state, msg_id, identity_id],
        )
        .map_err(|error| error.to_string())?;
    } else {
        let audio_mode = audio_mode.map(i64::from);
        let renderer = renderer.map(i64::from);
        if !thread.is_empty() {
            let (peer, started_by) = if direction == "inbound" {
                (source, ThreadStarter::Contact)
            } else {
                (destination, ThreadStarter::Me)
            };
            ensure_conversation_thread_conn(conn, identity_id, peer, thread, started_by)
                .map_err(|error| error.to_string())?;
        }
        conn.execute(
            "INSERT INTO messages (id, source, destination, content, title, timestamp, state, direction, identity_id, attachment_name, attachment_stored_name, image_name, image_stored_name, reply_to_id, reply_to_preview, delivery_method, audio_mode, audio_stored_name, renderer, thread) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![msg_id, source, destination, content, title, timestamp, state, direction, identity_id, attachment_name, attachment_stored_name, image_name, image_stored_name, reply_to_id, reply_to_preview, delivery_method, audio_mode, audio_stored_name, renderer, thread],
        ).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// An outbound message as it enters the network queue: its history row and
/// what a restart or Retry needs to send it again.
#[derive(Default)]
pub struct OutboundMessage<'a> {
    pub msg_id: &'a str,
    pub identity_id: &'a str,
    pub client_msg_id: Option<&'a str>,
    pub source: &'a str,
    pub destination: &'a str,
    pub content: &'a str,
    pub title: &'a str,
    pub timestamp: f64,
    pub delivery_method: &'a str,
    pub attachment_name: &'a str,
    pub attachment_stored_name: &'a str,
    pub image_name: &'a str,
    pub image_stored_name: &'a str,
    pub reply_to_id: &'a str,
    pub reply_to_preview: &'a str,
    pub audio_mode: Option<u8>,
    pub audio_stored_name: &'a str,
    pub renderer: Option<u8>,
    /// FIELD_THREAD hex of its conversation; empty is Main.
    pub thread: &'a str,
    pub resend: Resend<'a>,
    /// It is not handed to the network now: it waits behind earlier messages.
    pub waiting: bool,
}

/// The outbox half of an [`OutboundMessage`].
#[derive(Default)]
pub struct Resend<'a> {
    pub preference: &'a str,
    pub profile: &'a str,
    pub message: &'a [u8],
}

/// Write the history row and its outbox entry in one transaction.
pub fn save_outbound_message(pool: &DbPool, message: &OutboundMessage<'_>) -> Result<(), String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    if !message.thread.is_empty() {
        ensure_conversation_thread_conn(
            &tx,
            message.identity_id,
            message.destination,
            message.thread,
            ThreadStarter::Me,
        )
        .map_err(|error| error.to_string())?;
    }
    tx.execute(
        "INSERT INTO messages (id, source, destination, content, title, timestamp, state, direction, identity_id, attachment_name, attachment_stored_name, image_name, image_stored_name, reply_to_id, reply_to_preview, delivery_method, audio_mode, audio_stored_name, client_msg_id, renderer, thread) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?20, 'outbound', ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            message.msg_id,
            message.source,
            message.destination,
            message.content,
            message.title,
            message.timestamp,
            message.identity_id,
            message.attachment_name,
            message.attachment_stored_name,
            message.image_name,
            message.image_stored_name,
            message.reply_to_id,
            message.reply_to_preview,
            message.delivery_method,
            message.audio_mode.map(i64::from),
            message.audio_stored_name,
            message.client_msg_id,
            message.renderer.map(i64::from),
            message.thread,
            if message.waiting { "waiting" } else { "sending" },
        ],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT INTO lxmf_outbox (identity_id, message_id, preference, profile, message, queued_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            message.identity_id,
            message.msg_id,
            message.resend.preference,
            message.resend.profile,
            message.resend.message,
            now_ts(),
        ],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

/// The message a client already sent under `client_msg_id`, and its state.
pub fn client_sent_message(
    pool: &DbPool,
    identity_id: &str,
    client_msg_id: &str,
) -> Result<Option<(String, String)>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.query_row(
        "SELECT id, COALESCE(state, 'unknown') FROM messages WHERE identity_id = ?1 AND client_msg_id = ?2",
        params![identity_id, client_msg_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(|error| error.to_string())
}

/// `identity_id`'s outbound messages still on their way, all of them or those
/// with `peer` (in `thread`, when given).
pub fn outbound_on_its_way(
    pool: &DbPool,
    identity_id: &str,
    peer: Option<&str>,
    thread: Option<&str>,
) -> Vec<String> {
    let Ok(conn) = pool.get() else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT id FROM messages WHERE identity_id = ?1 AND direction = 'outbound'
           AND (?2 IS NULL OR destination = ?2) AND (?3 IS NULL OR thread = ?3)
           AND state NOT IN {}",
        sql_list(OutboundState::is_final)
    )) else {
        return Vec::new();
    };
    stmt.query_map(params![identity_id, peer, thread], |row| row.get(0))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// One unsettled outbound message to send again.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxRow {
    pub message_id: String,
    pub client_msg_id: Option<String>,
    pub preference: String,
    pub profile: String,
    pub message: Vec<u8>,
}

/// The states Retry sends again, as an SQL list.
fn outbox_ended_states() -> String {
    sql_list(|state| state.phase() == Phase::Ended)
}

/// `identity_id`'s unsettled outbound messages, oldest first.
pub fn outbox_rows(pool: &DbPool, identity_id: &str) -> Result<Vec<OutboxRow>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT o.message_id, o.preference, o.profile, o.message, m.client_msg_id
             FROM lxmf_outbox o JOIN messages m
               ON m.id = o.message_id AND m.identity_id = o.identity_id
             WHERE o.identity_id = ?1 AND m.state NOT IN {}
             ORDER BY o.queued_at ASC, o.rowid ASC",
            sql_list(|state| matches!(state.phase(), Phase::Ended | Phase::Waiting))
        ))
        .map_err(|error| error.to_string())?;
    stmt.query_map(params![identity_id], outbox_row)
        .and_then(|rows| rows.collect())
        .map_err(|error| error.to_string())
}

/// The outbox entry of a message that ended Not delivered or Cancelled.
pub fn retryable_outbox_row(
    pool: &DbPool,
    identity_id: &str,
    msg_id: &str,
) -> Result<Option<OutboxRow>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.query_row(
        &format!(
            "SELECT o.message_id, o.preference, o.profile, o.message, m.client_msg_id
             FROM lxmf_outbox o JOIN messages m
               ON m.id = o.message_id AND m.identity_id = o.identity_id
             WHERE o.identity_id = ?1 AND o.message_id = ?2
               AND m.direction = 'outbound' AND m.state IN {}",
            outbox_ended_states()
        ),
        params![identity_id, msg_id],
        outbox_row,
    )
    .optional()
    .map_err(|error| error.to_string())
}

/// Put a Not delivered or Cancelled message back on its way, sent as
/// `preference` from now on. Returns the state it left, or `None` when it is
/// no longer retryable (already restarted, settled, or without an entry).
pub fn restart_outbound_message(
    pool: &DbPool,
    identity_id: &str,
    msg_id: &str,
    preference: &str,
    delivery_method: &str,
) -> Result<Option<String>, String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let previous = tx
        .query_row(
            &format!(
                "SELECT m.state FROM messages m JOIN lxmf_outbox o
                   ON o.identity_id = m.identity_id AND o.message_id = m.id
                 WHERE m.id = ?1 AND m.identity_id = ?2 AND m.direction = 'outbound'
                   AND m.state IN {}",
                outbox_ended_states()
            ),
            params![msg_id, identity_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if previous.is_some() {
        tx.execute(
            "UPDATE messages SET state = 'sending', delivery_method = ?3, rtt_ms = NULL WHERE id = ?1 AND identity_id = ?2",
            params![msg_id, identity_id, delivery_method],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE lxmf_outbox SET preference = ?3, queued_at = ?4, auto_sends = 0, last_auto_at = 0, copy_sent = 0 \
             WHERE identity_id = ?1 AND message_id = ?2",
            params![identity_id, msg_id, preference, now_ts()],
        )
        .map_err(|error| error.to_string())?;
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(previous)
}

fn outbox_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxRow> {
    Ok(OutboxRow {
        message_id: row.get(0)?,
        preference: row.get(1)?,
        profile: row.get(2)?,
        message: row.get(3)?,
        client_msg_id: row.get(4)?,
    })
}

/// Persist an outbound paper message with the exact `lxm://` URI it was
/// encoded as. `paper` is terminal: no network path ever owns this row.
#[allow(clippy::too_many_arguments)]
pub fn try_save_paper_message(
    pool: &DbPool,
    msg_id: &str,
    source: &str,
    destination: &str,
    content: &str,
    title: &str,
    timestamp: f64,
    identity_id: &str,
    paper_uri: &str,
    thread: &str,
) -> Result<(), String> {
    if identity_id.is_empty() {
        return Err("no active identity".into());
    }
    let conn = pool.get().map_err(|error| error.to_string())?;
    if !thread.is_empty() {
        ensure_conversation_thread_conn(&conn, identity_id, destination, thread, ThreadStarter::Me)
            .map_err(|error| error.to_string())?;
    }
    conn.execute(
        "INSERT INTO messages (id, source, destination, content, title, timestamp, state, direction, identity_id, delivery_method, paper_uri, thread) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'paper', 'outbound', ?7, 'paper', ?8, ?9)",
        params![msg_id, source, destination, content, title, timestamp, identity_id, paper_uri, thread],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// The conversation a stored message belongs to; Main when unknown.
pub fn message_thread(pool: &DbPool, msg_id: &str, identity_id: &str) -> String {
    let Ok(conn) = pool.get() else {
        return String::new();
    };
    conn.query_row(
        "SELECT thread FROM messages WHERE id = ?1 AND identity_id = ?2",
        params![msg_id, identity_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or_default()
}

pub fn get_paper_uri(pool: &DbPool, msg_id: &str, identity_id: &str) -> Option<String> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT paper_uri FROM messages WHERE id = ?1 AND identity_id = ?2 AND paper_uri IS NOT NULL",
        params![msg_id, identity_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Who opened an extra conversation; a contact-started one is unopened until viewed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadStarter {
    Me,
    Contact,
}

impl ThreadStarter {
    fn as_str(self) -> &'static str {
        match self {
            Self::Me => "self",
            Self::Contact => "contact",
        }
    }
}

const MAX_THREAD_NAME_CHARS: usize = 40;

/// Lowercase hex of a 1..=64 byte FIELD_THREAD value.
pub fn is_valid_thread(thread: &str) -> bool {
    (2..=128).contains(&thread.len())
        && thread.len().is_multiple_of(2)
        && thread
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Display label of a conversation; Main is the thread-less one.
fn conversation_thread_label(number: i64, name: Option<&str>) -> String {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => name.to_string(),
        None => format!("Conversation {number}"),
    }
}

fn normalized_thread_name(name: Option<&str>) -> Result<Option<String>, String> {
    let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    if name.chars().count() > MAX_THREAD_NAME_CHARS {
        return Err("conversation name too long".into());
    }
    Ok(Some(name.to_string()))
}

fn ensure_conversation_thread_conn(
    conn: &Connection,
    identity_id: &str,
    peer: &str,
    thread: &str,
    started_by: ThreadStarter,
) -> rusqlite::Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversation_threads WHERE identity_id = ?1 AND peer_hash = ?2 AND thread = ?3)",
        params![identity_id, peer, thread],
        |row| row.get(0),
    )?;
    if exists {
        return Ok(());
    }
    insert_conversation_thread_conn(conn, identity_id, peer, thread, None, started_by)
}

fn insert_conversation_thread_conn(
    conn: &Connection,
    identity_id: &str,
    peer: &str,
    thread: &str,
    name: Option<&str>,
    started_by: ThreadStarter,
) -> rusqlite::Result<()> {
    // Main is number 1, so the first extra conversation is 2.
    let number: i64 = conn.query_row(
        "INSERT INTO conversation_thread_counters (identity_id, peer_hash, last_number) VALUES (?1, ?2, 2)
         ON CONFLICT(identity_id, peer_hash) DO UPDATE SET last_number = last_number + 1
         RETURNING last_number",
        params![identity_id, peer],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO conversation_threads (identity_id, peer_hash, thread, number, name, started_by, opened, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            identity_id,
            peer,
            thread,
            number,
            name,
            started_by.as_str(),
            started_by == ThreadStarter::Me,
            now_ts()
        ],
    )?;
    Ok(())
}

/// Number the next conversation with `peer` would get, for the naming prompt.
pub fn next_conversation_thread_number(pool: &DbPool, identity_id: &str, peer: &str) -> i64 {
    let Ok(conn) = pool.get() else { return 2 };
    conn.query_row(
        "SELECT last_number + 1 FROM conversation_thread_counters WHERE identity_id = ?1 AND peer_hash = ?2",
        params![identity_id, peer],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or(2)
}

pub fn create_conversation_thread(
    pool: &DbPool,
    identity_id: &str,
    peer: &str,
    thread: &str,
    name: Option<&str>,
) -> Result<(), String> {
    if identity_id.is_empty() {
        return Err("no active identity".into());
    }
    if !is_valid_thread(thread) {
        return Err("invalid conversation thread".into());
    }
    let name = normalized_thread_name(name)?;
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    insert_conversation_thread_conn(
        &tx,
        identity_id,
        peer,
        thread,
        name.as_deref(),
        ThreadStarter::Me,
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

pub fn rename_conversation_thread(
    pool: &DbPool,
    identity_id: &str,
    peer: &str,
    thread: &str,
    name: Option<&str>,
) -> Result<bool, String> {
    let name = normalized_thread_name(name)?;
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.execute(
        "UPDATE conversation_threads SET name = ?4 WHERE identity_id = ?1 AND peer_hash = ?2 AND thread = ?3",
        params![identity_id, peer, thread, name],
    )
    .map(|changed| changed > 0)
    .map_err(|error| error.to_string())
}

pub fn mark_conversation_thread_opened(pool: &DbPool, identity_id: &str, peer: &str, thread: &str) {
    let Some(conn) = pool.get().or_report("mark_conversation_thread_opened") else {
        return;
    };
    conn.execute(
        "UPDATE conversation_threads SET opened = 1 WHERE identity_id = ?1 AND peer_hash = ?2 AND thread = ?3 AND opened = 0",
        params![identity_id, peer, thread],
    )
    .or_report("mark_conversation_thread_opened");
}

/// Label for `thread` when `peer` has extra conversations; `None` for a
/// one-conversation peer, whose UI stays unlabelled.
pub fn conversation_thread_display_label(
    pool: &DbPool,
    identity_id: &str,
    peer: &str,
    thread: &str,
) -> Option<String> {
    let conn = pool.get().ok()?;
    conversation_thread_labels_conn(&conn, identity_id)
        .ok()?
        .label(peer, thread)
}

/// Every extra conversation's label for one local identity.
#[derive(Debug, Default)]
pub struct ConversationThreadLabels {
    labels: std::collections::HashMap<(String, String), String>,
}

impl ConversationThreadLabels {
    pub fn label(&self, peer: &str, thread: &str) -> Option<String> {
        if thread.is_empty() {
            let has_threads = self.labels.keys().any(|(owner, _)| owner == peer);
            return has_threads.then(|| "Main".to_string());
        }
        self.labels
            .get(&(peer.to_string(), thread.to_string()))
            .cloned()
    }
}

pub fn conversation_thread_labels_conn(
    conn: &Connection,
    identity_id: &str,
) -> rusqlite::Result<ConversationThreadLabels> {
    let mut stmt = conn.prepare(
        "SELECT peer_hash, thread, number, name FROM conversation_threads WHERE identity_id = ?1",
    )?;
    let labels = stmt
        .query_map(params![identity_id], |row| {
            let number: i64 = row.get(2)?;
            let name: Option<String> = row.get(3)?;
            Ok((
                (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                conversation_thread_label(number, name.as_deref()),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ConversationThreadLabels { labels })
}

/// Main plus each extra conversation with `peer`: label, newest message, and
/// unread count. Main comes first; the rest in creation order.
pub fn conversation_threads(
    pool: &DbPool,
    identity_id: &str,
    peer: &str,
) -> Result<Vec<ConversationThread>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let map_err = |error: rusqlite::Error| error.to_string();
    // (preview, timestamp, direction, renderer) of each conversation's newest message.
    type Latest = (String, f64, String, Option<i64>);
    let mut latest: std::collections::HashMap<String, Latest> = conn
        .prepare(
            "SELECT thread, substr(content, 1, 80), substr(title, 1, 60), timestamp, direction, renderer FROM (
                 SELECT thread, content, title, timestamp, direction, renderer,
                        ROW_NUMBER() OVER (PARTITION BY thread ORDER BY timestamp DESC, rowid DESC) AS rn
                 FROM messages
                 WHERE identity_id = ?1 AND ((source = ?2 AND direction != 'outbound')
                    OR (destination = ?2 AND direction = 'outbound'))
             ) WHERE rn = 1",
        )
        .map_err(map_err)?
        .query_map(params![identity_id, peer], |row| {
            let content: String = row.get::<_, String>(1).unwrap_or_default();
            let title: String = row.get::<_, String>(2).unwrap_or_default();
            let preview = if title.trim().is_empty() {
                content
            } else {
                title.trim().to_string()
            };
            Ok((
                row.get::<_, String>(0)?,
                (
                    preview,
                    row.get::<_, f64>(3)?,
                    row.get::<_, String>(4).unwrap_or_default(),
                    row.get::<_, Option<i64>>(5)?,
                ),
            ))
        })
        .map_err(map_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(map_err)?;
    let unread: std::collections::HashMap<String, i64> = conn
        .prepare(
            "SELECT thread, COUNT(*) FROM messages
             WHERE identity_id = ?1 AND source = ?2 AND direction = 'inbound' AND state != 'read'
             GROUP BY thread",
        )
        .map_err(map_err)?
        .query_map(params![identity_id, peer], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(map_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(map_err)?;
    let summary = |thread: &str,
                   label: String,
                   number: i64,
                   name: Option<String>,
                   started_by: &str,
                   opened: bool,
                   created_at: Option<f64>,
                   latest: Option<Latest>| {
        let (last_message, timestamp, last_direction, preview_renderer) = match latest {
            Some((message, timestamp, direction, renderer)) => {
                (Some(message), Some(timestamp), Some(direction), renderer)
            }
            None => (None, None, None, None),
        };
        ConversationThread {
            thread: thread.to_string(),
            label,
            number,
            name,
            started_by: started_by.to_string(),
            opened,
            created_at,
            unread: unread.get(thread).copied().unwrap_or(0),
            last_message,
            timestamp,
            last_direction,
            preview_renderer,
        }
    };
    let mut threads = vec![summary(
        "",
        "Main".into(),
        1,
        None,
        "self",
        true,
        None,
        latest.remove(""),
    )];
    let mut stmt = conn
        .prepare(
            "SELECT thread, number, name, started_by, opened, created_at FROM conversation_threads
             WHERE identity_id = ?1 AND peer_hash = ?2 ORDER BY number ASC",
        )
        .map_err(map_err)?;
    let rows = stmt
        .query_map(params![identity_id, peer], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, f64>(5)?,
            ))
        })
        .map_err(map_err)?;
    for row in rows {
        let (thread, number, name, started_by, opened, created_at) = row.map_err(map_err)?;
        let label = conversation_thread_label(number, name.as_deref());
        let latest = latest.remove(&thread);
        threads.push(summary(
            &thread,
            label,
            number,
            name,
            &started_by,
            opened,
            Some(created_at),
            latest,
        ));
    }
    Ok(threads)
}

/// One stored message in the conversation-history row shape.
pub fn get_message_for_identity(pool: &DbPool, msg_id: &str, identity_id: &str) -> Option<Message> {
    let conn = pool.get().ok()?;
    let message = conn
        .query_row(
            "SELECT * FROM messages WHERE id = ?1 AND identity_id = ?2",
            params![msg_id, identity_id],
            row_to_message,
        )
        .optional()
        .ok()
        .flatten()?;
    let mut messages = [message];
    attach_message_results(&conn, &mut messages, identity_id);
    let [message] = messages;
    Some(message)
}

/// One-way lattice: a final state (`OutboundState::is_final`) cannot be
/// regressed by later updates. `propagated` is terminal at the LXMF
/// layer because the propagation path only confirms node-deposit, not end-to-end
/// recipient delivery — there is no later signal that upgrades it to `delivered`.
pub fn update_message_state(
    pool: &DbPool,
    msg_id: &str,
    identity_id: &str,
    state: &str,
    rtt_ms: Option<f64>,
) -> bool {
    let Some(conn) = pool.get().or_report("update_message_state") else {
        return false;
    };
    // A proof outranks every earlier outcome: a message that arrived was never
    // undelivered. Nothing else leaves a settled state, and no step of a send
    // that is over moves a waiting message: only a wake's claim does.
    let settled = match OutboundState::parse(state).map(|new| (new, new.phase())) {
        Some((OutboundState::Delivered, _)) => sql_list(|current| !current.yields_to_proof()),
        Some((_, Phase::Ended | Phase::Done)) => sql_list(OutboundState::is_final),
        Some((_, Phase::InFlight)) | None => {
            sql_list(|current| current.is_final() || current == OutboundState::Waiting)
        }
        // Only `settle_failure` decides that a message waits.
        Some((_, Phase::Waiting)) => return false,
    };
    let result = conn
        .execute(
            &format!(
                "UPDATE messages SET state = ?1, rtt_ms = COALESCE(?2, rtt_ms) \
                 WHERE id = ?3 AND identity_id = ?4 AND direction = 'outbound' AND state NOT IN {settled}"
            ),
            params![state, rtt_ms, msg_id, identity_id],
        )
        .map(|updated| updated > 0);
    result.or_report("update_message_state").unwrap_or(false)
}

/// What [`settle_failure`] wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct Settled {
    pub state: OutboundState,
    pub verdict: AfterFailure,
    pub destination: String,
}

/// Decide what a send that did not go through becomes, and write it:
/// `waiting`, or `final_state` when it may not wait. `None`, with nothing
/// written, for a message that already settled or already waits.
pub fn settle_failure(
    pool: &DbPool,
    msg_id: &str,
    identity_id: &str,
    can_wait: bool,
    keep_trying: bool,
    now: f64,
    final_state: OutboundState,
) -> Option<Settled> {
    let mut conn = pool.get().or_report("settle_failure")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("settle_failure")?;
    let (current, destination, entry) = tx
        .query_row(
            "SELECT m.state, m.destination, o.queued_at, o.auto_sends, o.preference
             FROM messages m LEFT JOIN lxmf_outbox o
               ON o.identity_id = m.identity_id AND o.message_id = m.id
             WHERE m.id = ?1 AND m.identity_id = ?2 AND m.direction = 'outbound'",
            params![msg_id, identity_id],
            |row| {
                let entry = match row.get::<_, Option<f64>>(2)? {
                    Some(queued_at) => Some(OutboxClock {
                        queued_at,
                        auto_sends: row.get(3)?,
                        method_waits: policy::method_waits(&row.get::<_, String>(4)?),
                    }),
                    None => None,
                };
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, entry))
            },
        )
        .optional()
        .or_report("settle_failure")??;
    if OutboundState::parse(&current)
        .is_some_and(|current| current.is_final() || current == OutboundState::Waiting)
    {
        return None;
    }
    let verdict = after_failure(&Failure {
        can_wait,
        keep_trying,
        now,
        entry,
    });
    let state = match verdict {
        AfterFailure::Wait => OutboundState::Waiting,
        AfterFailure::Fail | AfterFailure::FailExpired | AfterFailure::FailExhausted => final_state,
    };
    tx.execute(
        "UPDATE messages SET state = ?1 WHERE id = ?2 AND identity_id = ?3 AND direction = 'outbound'",
        params![state.as_str(), msg_id, identity_id],
    )
    .or_report("settle_failure")?;
    tx.commit().or_report("settle_failure")?;
    Some(Settled {
        state,
        verdict,
        destination,
    })
}

/// A waiting message whose time ran out.
#[derive(Debug, Clone, PartialEq)]
pub struct ExpiredWait {
    pub msg_id: String,
    pub destination: String,
    pub delivery_method: Option<String>,
}

/// End, as Not delivered, `identity_id`'s waiting messages whose time to wait
/// has run out by `now`.
pub fn expire_waiting(
    pool: &DbPool,
    identity_id: &str,
    now: f64,
) -> Result<Vec<ExpiredWait>, String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    // The same test as `delivery::wait_expired`, so the two agree to the second.
    let expired = tx
        .prepare(
            "SELECT m.id, m.destination, m.delivery_method
             FROM messages m JOIN lxmf_outbox o
               ON o.identity_id = m.identity_id AND o.message_id = m.id
             WHERE m.identity_id = ?1 AND m.direction = 'outbound' AND m.state = 'waiting'
               AND ?2 - o.queued_at >= ?3
             ORDER BY o.queued_at ASC, o.rowid ASC",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![identity_id, now, policy::WAIT_LIMIT_SECS], |row| {
                Ok(ExpiredWait {
                    msg_id: row.get(0)?,
                    destination: row.get(1)?,
                    delivery_method: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| error.to_string())?;
    for message in &expired {
        tx.execute(
            "UPDATE messages SET state = 'failed' WHERE id = ?1 AND identity_id = ?2 AND state = 'waiting'",
            params![message.msg_id, identity_id],
        )
        .map_err(|error| error.to_string())?;
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(expired)
}

/// Whether any message of `identity_id` waits.
pub fn has_waiting(pool: &DbPool, identity_id: &str) -> bool {
    pool.get().is_ok_and(|conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages
              WHERE identity_id = ?1 AND direction = 'outbound' AND state = 'waiting')",
            params![identity_id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    })
}

/// End every identity's waiting messages as Not delivered. Returns each as
/// `(identity_id, msg_id)`.
pub fn fail_all_waiting(pool: &DbPool) -> Result<Vec<(String, String)>, String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let waiting = tx
        .prepare(
            "SELECT identity_id, id FROM messages
             WHERE direction = 'outbound' AND state = 'waiting' ORDER BY timestamp ASC",
        )
        .and_then(|mut stmt| {
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<(String, String)>, _>>()
        })
        .map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE messages SET state = 'failed' WHERE direction = 'outbound' AND state = 'waiting'",
        [],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(waiting)
}

/// Put back to waiting what a wake of the last run left on its way: a wake's
/// send is taken up again by a wake, under its gate, never by the resume.
/// Returns the ids put back.
pub fn return_woken_to_waiting(pool: &DbPool, identity_id: &str) -> Vec<String> {
    let Some(conn) = pool.get().or_report("return_woken_to_waiting") else {
        return Vec::new();
    };
    conn.prepare(&format!(
        "UPDATE messages SET state = 'waiting'
         WHERE identity_id = ?1 AND direction = 'outbound' AND state IN {}
           AND EXISTS (SELECT 1 FROM lxmf_outbox o
               WHERE o.identity_id = messages.identity_id AND o.message_id = messages.id
                 AND o.auto_sends > 0)
         RETURNING id",
        sql_list(|state| state.phase() == Phase::InFlight)
    ))
    .and_then(|mut stmt| {
        stmt.query_map(params![identity_id], |row| row.get(0))?
            .collect()
    })
    .or_report("return_woken_to_waiting")
    .unwrap_or_default()
}

/// Settle, as delivered, `identity_id`'s unsettled messages to `own_address`,
/// its own: no route leads there, so none of them is on its way. Returns
/// their ids.
pub fn deliver_messages_to_self(
    pool: &DbPool,
    identity_id: &str,
    own_address: &str,
) -> Vec<String> {
    let Some(conn) = pool.get().or_report("deliver_messages_to_self") else {
        return Vec::new();
    };
    conn.prepare(&format!(
        "UPDATE messages SET state = 'delivered'
         WHERE identity_id = ?1 AND direction = 'outbound' AND destination = ?2
           AND state NOT IN {}
         RETURNING id",
        sql_list(OutboundState::is_final)
    ))
    .and_then(|mut stmt| {
        stmt.query_map(params![identity_id, own_address], |row| row.get(0))?
            .collect()
    })
    .or_report("deliver_messages_to_self")
    .unwrap_or_default()
}

/// Bring send and wake times that lie after `now` back to `now`: a clock that
/// was set back must not let a message wait longer than its limit from here
/// on, nor keep it from being woken.
pub fn clamp_future_queue_times(pool: &DbPool, identity_id: &str, now: f64) -> usize {
    let Some(conn) = pool.get().or_report("clamp_future_queue_times") else {
        return 0;
    };
    conn.execute(
        "UPDATE lxmf_outbox SET queued_at = MIN(queued_at, ?2), last_auto_at = MIN(last_auto_at, ?2)
         WHERE identity_id = ?1 AND (queued_at > ?2 OR last_auto_at > ?2)",
        params![identity_id, now],
    )
    .or_report("clamp_future_queue_times")
    .unwrap_or(0)
}

/// The waiting messages for one recipient, sent one way, of one kind, in the
/// order they were sent.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitingQueue {
    pub destination: String,
    pub preference: String,
    pub profile: String,
    /// The oldest waiting message: the only one a wake sends.
    pub head: OutboxRow,
    pub queued_at: f64,
    pub auto_sends: u32,
    pub last_auto_at: f64,
    /// The queue's messages that are on their way.
    pub in_flight: Vec<String>,
}

/// `identity_id`'s queues that hold a waiting message, oldest head first.
pub fn waiting_queues(pool: &DbPool, identity_id: &str) -> Result<Vec<WaitingQueue>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let unsettled = conn
        .prepare(&format!(
            "SELECT m.id, m.destination, m.state, o.preference, o.profile,
                    o.queued_at, o.auto_sends, o.last_auto_at
             FROM lxmf_outbox o JOIN messages m
               ON m.id = o.message_id AND m.identity_id = o.identity_id
             WHERE o.identity_id = ?1 AND m.direction = 'outbound' AND m.state IN {}
             ORDER BY o.queued_at ASC, o.rowid ASC",
            sql_list(|state| matches!(state.phase(), Phase::InFlight | Phase::Waiting))
        ))
        .and_then(|mut stmt| {
            stmt.query_map(params![identity_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    [
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ],
                    row.get::<_, String>(2)? == OutboundState::Waiting.as_str(),
                    row.get::<_, f64>(5)?,
                    row.get::<_, u32>(6)?,
                    row.get::<_, f64>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| error.to_string())?;

    // (queue, in flight, head): rows arrive oldest first, so a queue's first waiting row is its head.
    type Head = (String, f64, u32, f64);
    let mut queues: Vec<([String; 3], Vec<String>, Option<Head>)> = Vec::new();
    for (id, key, waiting, queued_at, auto_sends, last_auto_at) in unsettled {
        let at = match queues.iter().position(|(each, _, _)| *each == key) {
            Some(at) => at,
            None => {
                queues.push((key, Vec::new(), None));
                queues.len() - 1
            }
        };
        let (_, in_flight, head) = &mut queues[at];
        if !waiting {
            in_flight.push(id);
        } else if head.is_none() {
            *head = Some((id, queued_at, auto_sends, last_auto_at));
        }
    }

    let mut waiting = Vec::new();
    for ([destination, preference, profile], in_flight, head) in queues {
        let Some((message_id, queued_at, auto_sends, last_auto_at)) = head else {
            continue;
        };
        let (message, client_msg_id) = conn
            .query_row(
                "SELECT o.message, m.client_msg_id FROM lxmf_outbox o JOIN messages m ON m.id = o.message_id AND m.identity_id = o.identity_id WHERE o.identity_id = ?1 AND o.message_id = ?2",
                params![identity_id, message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| error.to_string())?;
        waiting.push(WaitingQueue {
            head: OutboxRow {
                message_id,
                client_msg_id,
                preference: preference.clone(),
                profile: profile.clone(),
                message,
            },
            destination,
            preference,
            profile,
            queued_at,
            auto_sends,
            last_auto_at,
            in_flight,
        });
    }
    waiting.sort_by(|a, b| a.queued_at.total_cmp(&b.queued_at));
    Ok(waiting)
}

/// Whether a new message to `destination`, sent by `preference` and of kind
/// `profile`, must wait its turn: an earlier one of its queue waits, or a
/// wake of one is on its way.
pub fn queue_blocks_new_send(
    pool: &DbPool,
    identity_id: &str,
    destination: &str,
    preference: &str,
    profile: &str,
) -> bool {
    let Ok(conn) = pool.get() else {
        return false;
    };
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM lxmf_outbox o JOIN messages m
               ON m.id = o.message_id AND m.identity_id = o.identity_id
             WHERE o.identity_id = ?1 AND m.destination = ?2 AND m.direction = 'outbound'
               AND o.preference = ?3 AND o.profile = ?4
               AND (m.state = 'waiting' OR (o.auto_sends > 0 AND m.state IN {})))",
            sql_list(|state| state.phase() == Phase::InFlight)
        ),
        params![identity_id, destination, preference, profile],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Take a waiting message for a new attempt: it goes back on its way, to be
/// sent by `delivery_method`, and the wake is counted. `false` when it no
/// longer waits; nothing is written then. Its send time and the method the
/// user chose stay as they are.
pub fn claim_waiting(
    pool: &DbPool,
    identity_id: &str,
    msg_id: &str,
    now: f64,
    delivery_method: &str,
) -> bool {
    let Some(mut conn) = pool.get().or_report("claim_waiting") else {
        return false;
    };
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("claim_waiting")
    else {
        return false;
    };
    let claimed = tx
        .execute(
            "UPDATE messages SET state = 'sending', delivery_method = ?3, rtt_ms = NULL
             WHERE id = ?1 AND identity_id = ?2 AND direction = 'outbound' AND state = 'waiting'",
            params![msg_id, identity_id, delivery_method],
        )
        .or_report("claim_waiting")
        .is_some_and(|changed| changed == 1)
        && tx
            .execute(
                "UPDATE lxmf_outbox SET auto_sends = auto_sends + 1, last_auto_at = ?3, copy_sent = 0
                 WHERE identity_id = ?1 AND message_id = ?2",
                params![identity_id, msg_id, now],
            )
            .or_report("claim_waiting")
            .is_some_and(|changed| changed == 1);
    claimed && tx.commit().or_report("claim_waiting").is_some()
}

/// The stored state of `identity_id`'s outbound message, `None` when it has no row.
pub fn outbound_message_state(
    pool: &DbPool,
    identity_id: &str,
    msg_id: &str,
) -> Result<Option<String>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.query_row(
        "SELECT state FROM messages WHERE id = ?1 AND identity_id = ?2 AND direction = 'outbound'",
        params![msg_id, identity_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| error.to_string())
}

pub fn cancel_outbound_message_state(pool: &DbPool, msg_id: &str, identity_id: &str) -> bool {
    let Some(conn) = pool.get().or_report("cancel_outbound_message_state") else {
        return false;
    };
    conn.execute(
        &format!(
            "UPDATE messages SET state = 'cancelled' \
             WHERE id = ?1 AND identity_id = ?2 AND direction = 'outbound' AND state NOT IN {}",
            sql_list(OutboundState::is_final)
        ),
        params![msg_id, identity_id],
    )
    .map(|n| n > 0)
    .or_report("cancel_outbound_message_state")
    .unwrap_or(false)
}

pub use ratspeak_api::messaging::{
    ConversationThread, ConversationThreads, Message, MessageAudio, MessageFile, Reaction,
};

/// Every message with `dest_hash`, across all of its conversations.
pub fn get_conversation(
    pool: &DbPool,
    dest_hash: &str,
    identity_id: &str,
    limit: i64,
) -> Vec<Message> {
    get_conversation_scoped(pool, dest_hash, None, identity_id, limit)
}

/// Messages of one conversation with `dest_hash`; `""` is Main.
pub fn get_conversation_in_thread(
    pool: &DbPool,
    dest_hash: &str,
    thread: &str,
    identity_id: &str,
    limit: i64,
) -> Vec<Message> {
    get_conversation_scoped(pool, dest_hash, Some(thread), identity_id, limit)
}

fn get_conversation_scoped(
    pool: &DbPool,
    dest_hash: &str,
    thread: Option<&str>,
    identity_id: &str,
    limit: i64,
) -> Vec<Message> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    // UNION ALL preserves index use (OR would defeat it). Pull the newest
    // rows first, then restore chronological order for rendering. Direction
    // tells the two halves apart: one's own address is on both sides of every row.
    let mut stmt = match conn.prepare(
        "SELECT * FROM (
            SELECT * FROM (
                SELECT *, rowid AS _rw, EXISTS(SELECT 1 FROM lxmf_outbox o WHERE o.identity_id = messages.identity_id AND o.message_id = messages.id) AS retryable, (SELECT o.copy_sent FROM lxmf_outbox o WHERE o.identity_id = messages.identity_id AND o.message_id = messages.id) AS copy_sent FROM messages WHERE source = ?1 AND direction != 'outbound' AND identity_id = ?2 AND (?4 IS NULL OR thread = ?4)
                UNION ALL
                SELECT *, rowid AS _rw, EXISTS(SELECT 1 FROM lxmf_outbox o WHERE o.identity_id = messages.identity_id AND o.message_id = messages.id) AS retryable, (SELECT o.copy_sent FROM lxmf_outbox o WHERE o.identity_id = messages.identity_id AND o.message_id = messages.id) AS copy_sent FROM messages WHERE destination = ?1 AND direction = 'outbound' AND identity_id = ?2 AND (?4 IS NULL OR thread = ?4)
            ) ORDER BY timestamp DESC, _rw DESC LIMIT ?3
        ) ORDER BY timestamp ASC, _rw ASC"
    ) { Ok(s) => s, Err(_) => return vec![] };

    let mut rows: Vec<Message> = stmt
        .query_map(
            params![dest_hash, identity_id, limit, thread],
            row_to_message,
        )
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default();
    attach_message_results(&conn, &mut rows, identity_id);

    let msg_ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
    let mut reactions = get_reactions_batch(&conn, &msg_ids, identity_id);

    rows.into_iter()
        .map(|mut m| {
            m.reactions = Some(reactions.remove(&m.id).unwrap_or_default());
            m
        })
        .collect()
}

/// Return a display timestamp that appends to the current local conversation.
///
/// LXMF payload timestamps are sender-authored protocol data. Chat ordering uses
/// local observation time so delayed/offline deliveries cannot insert ahead of
/// messages the user has already seen or sent.
pub fn next_conversation_observed_timestamp(
    pool: &DbPool,
    dest_hash: &str,
    identity_id: &str,
    observed_at: f64,
) -> f64 {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return observed_at,
    };
    let latest: Option<f64> = conn
        .query_row(
            "SELECT MAX(timestamp) FROM (
                SELECT timestamp FROM messages WHERE source = ?1 AND direction != 'outbound' AND identity_id = ?2
                UNION ALL
                SELECT timestamp FROM messages WHERE destination = ?1 AND direction = 'outbound' AND identity_id = ?2
            )",
            params![dest_hash, identity_id],
            |row| row.get::<_, Option<f64>>(0),
        )
        .ok()
        .flatten();

    match latest {
        Some(ts) if ts.is_finite() && observed_at <= ts => ts + 0.001,
        _ => observed_at,
    }
}

pub fn search_messages(pool: &DbPool, query: &str, identity_id: &str, limit: i64) -> Vec<Message> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => {
            tracing::warn!(
                reason = "pool_unavailable",
                "search_messages: pool.get() failed"
            );
            return vec![];
        }
    };
    // Phrase-search escape; tolerates user-typed FTS5 specials.
    let safe_query = format!("\"{}\"", query.replace('"', "\"\""));

    let result = conn.prepare(
        "SELECT m.* FROM messages m JOIN messages_fts f ON m.rowid = f.rowid WHERE messages_fts MATCH ?1 AND f.identity_id = ?2 ORDER BY m.timestamp DESC LIMIT ?3"
    ).and_then(|mut stmt| {
        stmt.query_map(params![safe_query, identity_id, limit], row_to_message)
            .map(|rows| rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
    });

    match result {
        Ok(rows) => rows,
        Err(_) => {
            // LIKE fallback on FTS errors.
            let pattern = format!("%{query}%");
            conn.prepare(
                "SELECT * FROM messages WHERE (content LIKE ?1 OR title LIKE ?1) AND identity_id = ?2 ORDER BY timestamp DESC LIMIT ?3"
            ).and_then(|mut stmt| {
                stmt.query_map(params![pattern, identity_id, limit], row_to_message)
                    .map(|rows| rows.filter_map(|r| r.ok()).collect())
            }).unwrap_or_default()
        }
    }
}

/// Marks inbound messages from `dest_hash` read: one conversation, or all
/// of them when `thread` is `None`.
pub fn mark_read(pool: &DbPool, dest_hash: &str, thread: Option<&str>, identity_id: &str) {
    let Some(conn) = pool.get().or_report("mark_read") else {
        return;
    };
    conn.execute(
        "UPDATE messages SET state = 'read' WHERE source = ?1 AND direction = 'inbound' AND state != 'read' AND identity_id = ?2 AND (?3 IS NULL OR thread = ?3)",
        params![dest_hash, identity_id, thread],
    ).or_report("mark_read");
}

pub fn get_all_unread_counts(
    pool: &DbPool,
    identity_id: &str,
) -> std::collections::HashMap<String, i64> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return Default::default(),
    };
    let mut stmt = match conn.prepare(
        "SELECT source, COUNT(*) as cnt FROM messages WHERE direction = 'inbound' AND state != 'read' AND identity_id = ?1 GROUP BY source"
    ) { Ok(s) => s, Err(_) => return Default::default() };

    stmt.query_map(params![identity_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

/// Used by the Android foreground-service to render per-sender notifications.
pub fn get_unread_breakdown(
    pool: &DbPool,
    identity_id: &str,
) -> Vec<(String, Option<String>, i64, String, f64)> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let sql = "
        SELECT cnt.source,
               c.display_name,
               cnt.unread,
               CASE WHEN trim(latest.title) != '' THEN trim(latest.title)
                    ELSE latest.content END,
               latest.ts
        FROM (
            SELECT source, COUNT(*) AS unread
            FROM messages
            WHERE direction = 'inbound' AND state != 'read' AND identity_id = ?1
            GROUP BY source
        ) cnt
        JOIN (
            SELECT source,
                   content,
                   title,
                   timestamp AS ts,
                   ROW_NUMBER() OVER (PARTITION BY source ORDER BY timestamp DESC) AS rn
            FROM messages
            WHERE direction = 'inbound' AND state != 'read' AND identity_id = ?1
        ) latest ON latest.source = cnt.source AND latest.rn = 1
        LEFT JOIN contacts c ON c.dest_hash = cnt.source AND c.identity_id = ?1
        ORDER BY latest.ts DESC
    ";
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(_) => {
            tracing::warn!(
                reason = "prepare_failed",
                "get_unread_breakdown: prepare failed"
            );
            return Vec::new();
        }
    };
    stmt.query_map(params![identity_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1).ok().flatten(),
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3).unwrap_or_default(),
            row.get::<_, f64>(4).unwrap_or(0.0),
        ))
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

pub fn get_all_unread_counts_conn(
    conn: &Connection,
    identity_id: &str,
) -> std::collections::HashMap<String, i64> {
    let mut stmt = match conn.prepare(
        "SELECT source, COUNT(*) as cnt FROM messages WHERE direction = 'inbound' AND state != 'read' AND identity_id = ?1 GROUP BY source"
    ) {
        Ok(s) => s,
        Err(_) => {
            tracing::warn!(reason = "prepare_failed", "get_all_unread_counts_conn: prepare failed");
            return Default::default();
        }
    };

    stmt.query_map(params![identity_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_else(|_| {
        tracing::warn!(
            reason = "query_failed",
            "get_all_unread_counts_conn: query_map failed"
        );
        Default::default()
    })
}

/// In-flight names an earlier build may have stored; nothing writes them now.
const RETIRED_IN_FLIGHT_STATES: [&str; 5] = [
    "pending",
    "outbound",
    "generating",
    "resolving",
    "resending",
];

/// Every state name a run can have left unsettled.
fn stale_outbound_states() -> impl Iterator<Item = &'static str> {
    OutboundState::ALL
        .into_iter()
        .filter(|state| matches!(state.phase(), Phase::InFlight | Phase::Waiting))
        .map(OutboundState::as_str)
        .chain(PROGRESS_STEPS)
        .chain(RETIRED_IN_FLIGHT_STATES)
}

/// Fail what the last run left on its way or waiting, except what the outbox
/// sends again and Sent messages, which already left the device.
pub fn cleanup_stale_outbound(pool: &DbPool, identity_id: &str) {
    let Some(conn) = pool.get().or_report("cleanup_stale_outbound") else {
        return;
    };
    let result = conn.execute(
        &format!(
            "UPDATE messages SET state = 'failed' WHERE state IN ({}) \
             AND direction = 'outbound' AND identity_id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM lxmf_outbox o \
                 WHERE o.identity_id = messages.identity_id AND o.message_id = messages.id) \
             AND NOT (state = 'sent' AND lower(COALESCE(delivery_method, '')) <> 'direct')",
            stale_outbound_states()
                .map(|name| format!("'{name}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        params![identity_id],
    );
    if let Some(count) = result
        .or_report("cleanup_stale_outbound")
        .filter(|count| *count > 0)
    {
        tracing::info!("Cleaned up {count} stale outbound message(s)");
    }
}

pub fn hide_conversation(pool: &DbPool, dest_hash: &str, identity_id: &str) {
    if identity_id.is_empty() {
        tracing::warn!(reason = "no_identity", "hide_conversation refused");
        return;
    }
    let Some(conn) = pool.get().or_report("hide_conversation") else {
        return;
    };
    conn.execute(
        "INSERT OR REPLACE INTO hidden_conversations (dest_hash, identity_id, hidden_at) VALUES (?1, ?2, ?3)",
        params![dest_hash, identity_id, now_ts()],
    ).or_report("hide_conversation");
}

pub fn unhide_conversation(pool: &DbPool, dest_hash: &str, identity_id: &str) {
    let Some(conn) = pool.get().or_report("unhide_conversation") else {
        return;
    };
    conn.execute(
        "DELETE FROM hidden_conversations WHERE dest_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .or_report("unhide_conversation");
}

pub fn get_hidden_conversations(
    pool: &DbPool,
    identity_id: &str,
) -> std::collections::HashSet<String> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return Default::default(),
    };
    let mut stmt =
        match conn.prepare("SELECT dest_hash FROM hidden_conversations WHERE identity_id = ?1") {
            Ok(s) => s,
            Err(_) => return Default::default(),
        };

    stmt.query_map(params![identity_id], |row| row.get::<_, String>(0))
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

/// Mute or unmute one conversation. A muted conversation still stores and
/// shows its messages; it raises no alert and leaves the unread badge.
pub fn set_conversation_muted(
    pool: &DbPool,
    dest_hash: &str,
    identity_id: &str,
    muted: bool,
) -> Result<(), String> {
    if identity_id.is_empty() {
        return Err("no active identity".to_string());
    }
    let conn = pool.get().map_err(|e| e.to_string())?;
    if muted {
        conn.execute(
            "INSERT OR REPLACE INTO muted_conversations (dest_hash, identity_id, muted_at) VALUES (?1, ?2, ?3)",
            params![dest_hash, identity_id, now_ts()],
        )
    } else {
        conn.execute(
            "DELETE FROM muted_conversations WHERE dest_hash = ?1 AND identity_id = ?2",
            params![dest_hash, identity_id],
        )
    }
    .map(drop)
    .map_err(|e| e.to_string())
}

pub fn muted_conversations_conn(
    conn: &Connection,
    identity_id: &str,
) -> std::collections::HashSet<String> {
    let Ok(mut stmt) =
        conn.prepare("SELECT dest_hash FROM muted_conversations WHERE identity_id = ?1")
    else {
        return Default::default();
    };
    stmt.query_map(params![identity_id], |row| row.get::<_, String>(0))
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

pub fn is_conversation_muted(pool: &DbPool, dest_hash: &str, identity_id: &str) -> bool {
    pool.get().ok().is_some_and(|conn| {
        conn.query_row(
            "SELECT 1 FROM muted_conversations WHERE dest_hash = ?1 AND identity_id = ?2",
            params![dest_hash, identity_id],
            |_| Ok(()),
        )
        .is_ok()
    })
}

/// Unread inbound messages outside muted conversations: the badge count.
pub fn alerting_unread_total_conn(conn: &Connection, identity_id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE direction = 'inbound' AND state != 'read' AND identity_id = ?1
         AND source NOT IN (SELECT dest_hash FROM muted_conversations WHERE identity_id = ?1)",
        params![identity_id],
        |row| row.get(0),
    )
    .unwrap_or_else(|_| {
        tracing::warn!(reason = "query_failed", "alerting_unread_total_conn failed");
        0
    })
}

pub fn alerting_unread_total(pool: &DbPool, identity_id: &str) -> i64 {
    pool.get()
        .map(|conn| alerting_unread_total_conn(&conn, identity_id))
        .unwrap_or(0)
}

fn query_message_file_refs<P>(conn: &Connection, sql: &str, params: P) -> Vec<String>
where
    P: rusqlite::Params,
{
    let Ok(mut statement) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map(params, |row| {
        Ok((
            row.get::<_, String>(0).unwrap_or_default(),
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, String>(2).unwrap_or_default(),
        ))
    }) else {
        return Vec::new();
    };

    let mut file_refs = Vec::new();
    for (attachment, image, audio) in rows.flatten() {
        if !attachment.is_empty() {
            file_refs.push(attachment);
        }
        if !image.is_empty() {
            file_refs.push(image);
        }
        if !audio.is_empty() {
            file_refs.push(audio);
        }
    }
    file_refs
}

pub fn delete_conversation(pool: &DbPool, dest_hash: &str, identity_id: &str) -> Vec<String> {
    let Some(conn) = pool.get().or_report("delete_conversation") else {
        return vec![];
    };

    let file_refs = query_message_file_refs(
        &conn,
        "SELECT attachment_stored_name, image_stored_name, audio_stored_name FROM messages WHERE ((source = ?1 AND direction != 'outbound') OR (destination = ?1 AND direction = 'outbound')) AND identity_id = ?2",
        params![dest_hash, identity_id],
    );

    conn.execute(
        "DELETE FROM messages WHERE ((source = ?1 AND direction != 'outbound') OR (destination = ?1 AND direction = 'outbound')) AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .or_report("delete_conversation");
    conn.execute(
        "DELETE FROM hidden_conversations WHERE dest_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .or_report("delete_conversation");
    conn.execute(
        "DELETE FROM muted_conversations WHERE dest_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .or_report("delete_conversation");
    conn.execute(
        "DELETE FROM conversation_threads WHERE peer_hash = ?1 AND identity_id = ?2",
        params![dest_hash, identity_id],
    )
    .or_report("delete_conversation");

    file_refs
}

/// Explicit local preference, scoped to a local identity and LXMF destination.
/// Absence keeps legacy Opus; a database error never masquerades as a choice.
pub fn voice_message_format(
    pool: &DbPool,
    identity: &str,
    destination: &str,
) -> Result<u8, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    conn.query_row(
        "SELECT audio_mode FROM conversation_voice_formats WHERE identity_id=?1 AND dest_hash=?2",
        params![identity, destination],
        |row| row.get::<_, u8>(0),
    )
    .optional()
    .map(|v| v.unwrap_or(0x10))
    .map_err(|e| e.to_string())
}
pub fn set_voice_message_format(
    pool: &DbPool,
    identity: &str,
    destination: &str,
    mode: u8,
) -> Result<(), String> {
    if identity.is_empty()
        || destination.len() != 32
        || !destination
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !matches!(mode, 3 | 16)
    {
        return Err("Invalid voice message preference".into());
    }
    let conn = pool.get().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO conversation_voice_formats(identity_id,dest_hash,audio_mode) VALUES(?1,?2,?3)
        ON CONFLICT(identity_id,dest_hash) DO UPDATE SET audio_mode=excluded.audio_mode",
        params![identity, destination, mode],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}
/// Bind stored playback to the authenticated message metadata in this identity.
/// Filenames, caller-provided modes and raw byte patterns are not evidence.
/// Every stored file `identity`'s messages name.
pub fn stored_file_names(pool: &DbPool, identity: &str) -> Result<Vec<String>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    for column in [
        "attachment_stored_name",
        "image_stored_name",
        "audio_stored_name",
    ] {
        let mut statement = conn
            .prepare(&format!(
                "SELECT DISTINCT {column} FROM messages
                 WHERE identity_id = ?1 AND COALESCE({column}, '') NOT IN ('', ?2)"
            ))
            .map_err(|e| e.to_string())?;
        let found = statement
            .query_map(
                params![identity, ATTACHMENT_UNAVAILABLE_STORED_NAME],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        for name in found {
            names.push(name.map_err(|e| e.to_string())?);
        }
    }
    Ok(names)
}

pub fn stored_audio_mode(pool: &DbPool, identity: &str, stored_name: &str) -> Result<u8, String> {
    if stored_name.is_empty() || stored_name == ATTACHMENT_UNAVAILABLE_STORED_NAME {
        return Err("Audio unavailable".into());
    }
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (mode, count): (Option<u8>, u32) = conn.query_row(
        "SELECT MIN(audio_mode),COUNT(DISTINCT audio_mode) FROM messages WHERE identity_id=?1 AND audio_stored_name=?2",
        params![identity,stored_name], |row| Ok((row.get(0)?,row.get(1)?))).map_err(|e| e.to_string())?;
    if count != 1 {
        return Err("Audio message reference unavailable".into());
    }
    mode.ok_or_else(|| "Audio message reference unavailable".into())
}

pub fn get_setting(pool: &DbPool, key: &str) -> Option<String> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// Current wording version for the app-wide, adults-only public-channel
/// acknowledgement. Bump only when the safety acknowledgement materially
/// changes; identity switching must not turn this gate into a bypass.
pub const PUBLIC_CHANNEL_CONSENT_VERSION: u16 = 2;
pub const PUBLIC_CHANNEL_CONSENT_SETTING: &str = "public_channel_consent_version";
pub const PUBLIC_CHANNEL_CONSENT_ACCEPTED_AT_SETTING: &str = "public_channel_consent_accepted_at";

pub fn public_channel_consent_is_current(stored: Option<&str>) -> bool {
    stored.and_then(|value| value.parse::<u16>().ok()) == Some(PUBLIC_CHANNEL_CONSENT_VERSION)
}

pub fn has_current_public_channel_consent(pool: &DbPool) -> bool {
    public_channel_consent_is_current(get_setting(pool, PUBLIC_CHANNEL_CONSENT_SETTING).as_deref())
}

/// Read a related set of settings from one SQLite snapshot. Missing keys are
/// omitted; database failures are surfaced instead of being confused with an
/// unset preference.
pub fn get_settings(
    pool: &DbPool,
    keys: &[&str],
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let mut values = std::collections::HashMap::with_capacity(keys.len());
    for key in keys {
        let value = transaction
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(value) = value {
            values.insert((*key).to_string(), value);
        }
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(values)
}

pub fn set_setting(pool: &DbPool, key: &str, value: &str) {
    let _ = try_set_setting(pool, key, value);
}

pub fn try_set_setting(pool: &DbPool, key: &str, value: &str) -> Result<(), String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Stores `value` unless `key` already holds one; true when it was stored.
pub fn try_insert_setting(pool: &DbPool, key: &str, value: &str) -> Result<bool, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES (?1, ?2)",
        params![key, value],
    )
    .map(|inserted| inserted > 0)
    .map_err(|e| e.to_string())
}

/// Persist a coherent group of settings in one transaction. This is the
/// boundary for controls whose fields are edited and applied as one unit.
pub fn try_set_settings(pool: &DbPool, values: &[(String, String)]) -> Result<(), String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    for (key, value) in values {
        transaction
            .execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod pool_load_tests {
    use super::*;

    #[test]
    fn a_checkout_that_waits_for_a_connection_is_counted() {
        let root = tempfile::tempdir().unwrap();
        let config = PoolConfig {
            max_size: 1,
            min_idle: Some(0),
            ..PoolConfig::DEFAULT
        };
        let pool = init_pool_with(root.path(), config).unwrap();
        let held = pool.get().unwrap();
        let before = pool_load(&pool);
        assert_eq!((before.max, before.in_use, before.idle), (1, 1, 0));
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(held);
        });
        let taken = pool.get().unwrap();
        release.join().unwrap();
        let after = pool_load(&pool);
        assert!(after.checkouts > before.checkouts);
        assert!(after.waits > before.waits, "{after:?}");
        assert!(after.wait_ms_max >= 20.0, "{after:?}");
        assert!(
            after.wait_ms_total - before.wait_ms_total >= 20.0,
            "{after:?}"
        );
        drop(taken);
        assert_eq!(pool_load(&pool).idle, 1);
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    fn test_pool() -> DbPool {
        let manager = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    // An unblock's pending network lift is kept per identity until lifted or
    // cancelled, and goes with its identity.
    #[test]
    fn pending_network_lifts_are_per_identity_and_leave_with_it() {
        let pool = test_pool();
        save_identity(&pool, "a", "la", "A", "A");
        assert!(queue_pending_network_lift(&pool, "a", "d1"));
        assert!(queue_pending_network_lift(&pool, "a", "d2"));
        assert!(queue_pending_network_lift(&pool, "a", "d1"));
        assert!(queue_pending_network_lift(&pool, "b", "d3"));
        assert!(!queue_pending_network_lift(&pool, "", "d4"));
        assert_eq!(pending_network_lifts(&pool, "a"), ["d2", "d1"]);
        assert!(clear_pending_network_lift(&pool, "a", "d2"));
        assert_eq!(pending_network_lifts(&pool, "a"), ["d1"]);
        delete_identity(&pool, "a", true).unwrap();
        assert!(pending_network_lifts(&pool, "a").is_empty());
        assert_eq!(pending_network_lifts(&pool, "b"), ["d3"]);
    }

    #[test]
    fn related_settings_round_trip_as_one_snapshot() {
        let pool = test_pool();
        try_set_settings(
            &pool,
            &[
                ("hub_name".to_string(), "Mountain relay".to_string()),
                ("hub_enabled".to_string(), "1".to_string()),
            ],
        )
        .unwrap();

        let values = get_settings(&pool, &["hub_name", "hub_enabled", "missing"]).unwrap();
        assert_eq!(
            values.get("hub_name").map(String::as_str),
            Some("Mountain relay")
        );
        assert_eq!(values.get("hub_enabled").map(String::as_str), Some("1"));
        assert!(!values.contains_key("missing"));
    }

    #[test]
    fn an_inserted_setting_never_replaces_a_stored_one() {
        let pool = test_pool();
        assert_eq!(try_insert_setting(&pool, "seeded", "first"), Ok(true));
        assert_eq!(try_insert_setting(&pool, "seeded", "second"), Ok(false));
        assert_eq!(get_setting(&pool, "seeded").as_deref(), Some("first"));
    }

    #[test]
    fn a_failed_settings_batch_rolls_back_every_field() {
        let pool = test_pool();
        pool.get()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_test_setting
                 BEFORE INSERT ON settings
                 WHEN NEW.key = 'reject'
                 BEGIN SELECT RAISE(ABORT, 'rejected'); END;",
            )
            .unwrap();

        let result = try_set_settings(
            &pool,
            &[
                ("first".to_string(), "saved-too-early".to_string()),
                ("reject".to_string(), "no".to_string()),
            ],
        );
        assert!(result.is_err());
        assert_eq!(get_setting(&pool, "first"), None);
    }

    #[test]
    fn public_channel_consent_requires_the_current_version() {
        let pool = test_pool();
        assert!(!has_current_public_channel_consent(&pool));
        assert!(!public_channel_consent_is_current(Some("0")));
        assert!(!public_channel_consent_is_current(Some("not-a-version")));

        try_set_settings(
            &pool,
            &[
                (
                    PUBLIC_CHANNEL_CONSENT_SETTING.to_string(),
                    PUBLIC_CHANNEL_CONSENT_VERSION.to_string(),
                ),
                (
                    PUBLIC_CHANNEL_CONSENT_ACCEPTED_AT_SETTING.to_string(),
                    "1786147200".to_string(),
                ),
            ],
        )
        .unwrap();

        assert!(has_current_public_channel_consent(&pool));
        assert_eq!(
            get_setting(&pool, PUBLIC_CHANNEL_CONSENT_ACCEPTED_AT_SETTING).as_deref(),
            Some("1786147200")
        );
    }
}

/// Local Channels history is intentionally finite. These ceilings bound disk
/// growth without asking a constrained hub to become a backlog service.
pub const CHANNEL_HISTORY_RETENTION_DAYS: u64 = 90;
pub const CHANNEL_HISTORY_MAX_EVENTS_PER_ROOM: usize = 5_000;
pub const CHANNEL_HISTORY_MAX_EVENTS_PER_IDENTITY: usize = 50_000;
pub const CHANNEL_HISTORY_MAX_EVENTS_GLOBAL: usize = 200_000;
pub const CHANNEL_HISTORY_MAX_PAYLOAD_BYTES_PER_ROOM: usize = 8 * 1024 * 1024;
pub const CHANNEL_HISTORY_MAX_PAYLOAD_BYTES_PER_IDENTITY: usize = 64 * 1024 * 1024;
pub const CHANNEL_HISTORY_MAX_PAYLOAD_BYTES_GLOBAL: usize = 256 * 1024 * 1024;
pub const CHANNEL_HISTORY_DEFAULT_PAGE_SIZE: usize = 100;
pub const CHANNEL_HISTORY_MAX_PAGE_SIZE: usize = 200;
pub const CHANNEL_PARTICIPANT_MAX_RESULTS: usize = 200;
pub const CHANNEL_PARTICIPANT_MAX_TRANSIENT_PER_ROOM: usize = 100;
pub const CHANNEL_PARTICIPANT_HARD_MAX_PER_ROOM: usize = 500;
pub const CHANNEL_PARTICIPANT_MAX_OBSERVATION_BATCH: usize = 256;
pub const CHANNEL_HISTORY_MAX_APPEND_BATCH: usize = 256;

pub const CHANNEL_HISTORY_MAX_ROOM_BYTES: usize = 256;
const CHANNEL_HISTORY_MAX_EVENT_ID_BYTES: usize = 128;
const CHANNEL_HISTORY_MAX_NICKNAME_BYTES: usize = 256;
const CHANNEL_HISTORY_MAX_TEXT_BYTES: usize = 64 * 1024;
const JAVASCRIPT_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MILLIS_PER_DAY: i64 = 24 * 60 * 60 * 1_000;

pub use ratspeak_api::channels::{
    ChannelHistoryEvent, ChannelHistoryKind, ChannelHistoryPage, ChannelParticipantPage,
    ChannelParticipantSummary, ChannelRoomIndexEntry, ChannelRoomNotificationLevel,
    ChannelRoomReadState, ChannelRoomUnread, ChannelUnreadSummary, SavedChannelHub,
    SavedChannelRoom,
};

/// How the channel enums are written to SQLite; the wire form lives in the contract.
trait StorageForm: Sized {
    fn stored(self) -> &'static str;
    fn from_stored(value: &str) -> Option<Self>;
}

impl StorageForm for ChannelHistoryKind {
    fn stored(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Notice => "notice",
            Self::Action => "action",
            Self::Join => "join",
            Self::Part => "part",
            Self::Error => "error",
            Self::System => "system",
        }
    }

    fn from_stored(value: &str) -> Option<Self> {
        match value {
            "message" => Some(Self::Message),
            "notice" => Some(Self::Notice),
            "action" => Some(Self::Action),
            "join" => Some(Self::Join),
            "part" => Some(Self::Part),
            "error" => Some(Self::Error),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// Only messages and actions can mention someone.
fn allows_mention(kind: ChannelHistoryKind) -> bool {
    matches!(
        kind,
        ChannelHistoryKind::Message | ChannelHistoryKind::Action
    )
}

impl StorageForm for ChannelRoomNotificationLevel {
    fn stored(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Mentions => "mentions",
            Self::Mute => "mute",
        }
    }

    fn from_stored(value: &str) -> Option<Self> {
        match value {
            "all" => Some(Self::All),
            "mentions" => Some(Self::Mentions),
            "mute" => Some(Self::Mute),
            _ => None,
        }
    }
}

/// An accepted transcript observation waiting to enter the local append log.
///
/// `timestamp_ms` is peer-provided display metadata. Retention uses the local
/// insertion clock, and ordering/pagination uses the SQLite sequence.
#[derive(Clone, PartialEq, Eq)]
pub struct NewChannelHistoryEvent {
    pub hub_destination_hash: String,
    pub room_name: String,
    pub event_id: String,
    pub kind: ChannelHistoryKind,
    pub timestamp_ms: u64,
    pub source_hash: Option<String>,
    pub nickname: Option<String>,
    pub text: String,
    pub ours: bool,
    /// Computed locally when the event is accepted. Never trust a remote
    /// sender to classify its own message as a mention.
    pub mentioned: bool,
}

/// A cryptographically identified room participant observed through the
/// authenticated hub Link. This is durable identity metadata, not a claim
/// that the participant is currently online.
#[derive(Clone, PartialEq, Eq)]
pub struct NewChannelParticipantObservation {
    pub hub_destination_hash: String,
    pub room_name: String,
    pub identity_hash: String,
    pub nickname: Option<String>,
}

impl std::fmt::Debug for NewChannelParticipantObservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewChannelParticipantObservation")
            .field("hub_destination_hash", &self.hub_destination_hash)
            .field("room_name", &self.room_name)
            .field("identity_hash", &self.identity_hash)
            .field("nickname_present", &self.nickname.is_some())
            .finish()
    }
}

// Transcript text and nicknames can be private. Keep them out of routine
// diagnostics even if a caller logs a failed batch.
impl std::fmt::Debug for NewChannelHistoryEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewChannelHistoryEvent")
            .field("hub_destination_hash", &self.hub_destination_hash)
            .field("room_name", &self.room_name)
            .field("event_id", &self.event_id)
            .field("kind", &self.kind)
            .field("timestamp_ms", &self.timestamp_ms)
            .field("source_present", &self.source_hash.is_some())
            .field("text", &"<redacted>")
            .field("ours", &self.ours)
            .field("mentioned", &self.mentioned)
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelHistoryAppendOutcome {
    pub inserted: usize,
    pub duplicates: usize,
    pub pruned: usize,
    pub latest_sequence: Option<String>,
    /// Exact batch positions committed by this transaction. This lets the
    /// writer emit native notifications only after a new row exists, without
    /// replaying alerts for deduplicated retries.
    pub inserted_events: Vec<ChannelHistoryInsertedEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelHistoryInsertedEvent {
    pub batch_index: usize,
    pub sequence: String,
}

#[derive(Clone, Copy)]
struct ChannelHistoryRetentionPolicy {
    max_age_ms: i64,
    max_events_per_room: usize,
    max_events_per_identity: usize,
    max_events_global: usize,
    max_payload_bytes_per_room: usize,
    max_payload_bytes_per_identity: usize,
    max_payload_bytes_global: usize,
}

const CHANNEL_HISTORY_RETENTION: ChannelHistoryRetentionPolicy = ChannelHistoryRetentionPolicy {
    max_age_ms: CHANNEL_HISTORY_RETENTION_DAYS as i64 * MILLIS_PER_DAY,
    max_events_per_room: CHANNEL_HISTORY_MAX_EVENTS_PER_ROOM,
    max_events_per_identity: CHANNEL_HISTORY_MAX_EVENTS_PER_IDENTITY,
    max_events_global: CHANNEL_HISTORY_MAX_EVENTS_GLOBAL,
    max_payload_bytes_per_room: CHANNEL_HISTORY_MAX_PAYLOAD_BYTES_PER_ROOM,
    max_payload_bytes_per_identity: CHANNEL_HISTORY_MAX_PAYLOAD_BYTES_PER_IDENTITY,
    max_payload_bytes_global: CHANNEL_HISTORY_MAX_PAYLOAD_BYTES_GLOBAL,
};

fn is_canonical_channel_hash(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_channel_history_scope(
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
) -> Result<(), String> {
    if !is_canonical_channel_hash(identity_id) {
        return Err("invalid Channels history identity".into());
    }
    if !is_canonical_channel_hash(hub_destination_hash) {
        return Err("invalid Channels history hub destination".into());
    }
    if room_name.is_empty()
        || room_name.len() > CHANNEL_HISTORY_MAX_ROOM_BYTES
        || room_name.trim() != room_name
        || room_name.to_lowercase() != room_name
    {
        return Err("invalid normalized Channels history room".into());
    }
    Ok(())
}

pub fn validate_channel_history_event(
    identity_id: &str,
    event: &NewChannelHistoryEvent,
) -> Result<(), String> {
    validate_channel_history_scope(identity_id, &event.hub_destination_hash, &event.room_name)?;
    if event.event_id.is_empty()
        || event.event_id.len() > CHANNEL_HISTORY_MAX_EVENT_ID_BYTES
        || event.event_id.chars().any(char::is_control)
    {
        return Err("invalid Channels history event id".into());
    }
    if event.timestamp_ms > JAVASCRIPT_MAX_SAFE_INTEGER {
        return Err("Channels history timestamp exceeds the safe display range".into());
    }
    if event
        .source_hash
        .as_deref()
        .is_some_and(|source| !is_canonical_channel_hash(source))
    {
        return Err("invalid Channels history source".into());
    }
    if event
        .nickname
        .as_deref()
        .is_some_and(|nickname| nickname.len() > CHANNEL_HISTORY_MAX_NICKNAME_BYTES)
    {
        return Err("Channels history nickname is too long".into());
    }
    if event.text.len() > CHANNEL_HISTORY_MAX_TEXT_BYTES {
        return Err("Channels history text is too long".into());
    }
    if event.mentioned && (event.ours || !allows_mention(event.kind)) {
        return Err("invalid Channels history mention classification".into());
    }
    Ok(())
}

pub fn validate_channel_participant_observation(
    identity_id: &str,
    observation: &NewChannelParticipantObservation,
) -> Result<(), String> {
    validate_channel_history_scope(
        identity_id,
        &observation.hub_destination_hash,
        &observation.room_name,
    )?;
    if !is_canonical_channel_hash(&observation.identity_hash)
        || observation.identity_hash == identity_id
    {
        return Err("invalid Channels participant identity".into());
    }
    if observation.nickname.as_deref().is_some_and(|nickname| {
        nickname.is_empty()
            || nickname.trim() != nickname
            || nickname.len() > CHANNEL_HISTORY_MAX_NICKNAME_BYTES
    }) {
        return Err("invalid Channels participant nickname".into());
    }
    Ok(())
}

fn parse_channel_history_cursor(before: Option<&str>) -> Result<Option<i64>, String> {
    let Some(before) = before else {
        return Ok(None);
    };
    if before.is_empty()
        || before == "0"
        || before.starts_with('0')
        || !before.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("invalid Channels history cursor".into());
    }
    let sequence = before
        .parse::<i64>()
        .map_err(|_| "invalid Channels history cursor".to_string())?;
    if sequence <= 0 {
        return Err("invalid Channels history cursor".into());
    }
    Ok(Some(sequence))
}

pub fn validate_channel_history_cursor(before: Option<&str>) -> Result<(), String> {
    parse_channel_history_cursor(before).map(|_| ())
}

fn parse_channel_history_after_cursor(after: &str) -> Result<i64, String> {
    if after.is_empty()
        || (after.starts_with('0') && after != "0")
        || !after.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("invalid Channels history forward cursor".into());
    }
    let sequence = after
        .parse::<i64>()
        .map_err(|_| "invalid Channels history forward cursor".to_string())?;
    if sequence < 0 {
        return Err("invalid Channels history forward cursor".into());
    }
    Ok(sequence)
}

pub fn validate_channel_history_after_cursor(after: &str) -> Result<(), String> {
    parse_channel_history_after_cursor(after).map(|_| ())
}

fn prune_expired_channel_history_at(
    conn: &Connection,
    now_ms: i64,
    max_age_ms: i64,
) -> Result<usize, String> {
    let cutoff = now_ms.saturating_sub(max_age_ms);
    conn.execute(
        "DELETE FROM channel_history WHERE recorded_at_ms < ?1",
        params![cutoff],
    )
    .map_err(|error| error.to_string())
}

fn prune_expired_channel_participant_observations_at(
    conn: &Connection,
    now_ms: i64,
    max_age_ms: i64,
) -> Result<usize, String> {
    let cutoff = now_ms.saturating_sub(max_age_ms);
    conn.execute(
        "DELETE FROM channel_participant_observations
         WHERE last_observed_at_ms < ?1
           AND NOT EXISTS (
               SELECT 1
               FROM identity_activity
               WHERE identity_activity.identity_id = channel_participant_observations.identity_id
                 AND identity_activity.identity_hash =
                     channel_participant_observations.participant_identity_hash
           )",
        params![cutoff],
    )
    .map_err(|error| error.to_string())
}

fn channel_participant_retention_ms(pool: &DbPool) -> Option<i64> {
    get_prune_days(pool).map(|days| i64::from(days).saturating_mul(MILLIS_PER_DAY))
}

fn channel_participant_cutoff_ms(pool: &DbPool, now_ms: i64) -> Option<i64> {
    channel_participant_retention_ms(pool).map(|max_age_ms| now_ms.saturating_sub(max_age_ms))
}

/// Remove age-expired rows across every identity. The runtime invokes this at
/// startup; append also performs the same pass so dormant identities are
/// eventually cleaned without server participation.
pub fn prune_expired_channel_history(pool: &DbPool) -> Result<usize, String> {
    // Channel participants are identity metadata, so follow the same
    // user-configurable lifetime as the known-identity cache (1 day by
    // default). Read the setting before holding a pooled connection: test and
    // embedded pools may intentionally have a single connection.
    let participant_max_age_ms = channel_participant_retention_ms(pool);
    let conn = pool.get().map_err(|error| error.to_string())?;
    let now_ms = now_unix_ms();
    let history =
        prune_expired_channel_history_at(&conn, now_ms, CHANNEL_HISTORY_RETENTION.max_age_ms)?;
    let participants = match participant_max_age_ms {
        Some(max_age_ms) => {
            prune_expired_channel_participant_observations_at(&conn, now_ms, max_age_ms)?
        }
        None => 0,
    };
    Ok(history.saturating_add(participants))
}

#[derive(Clone, Copy)]
enum ChannelHistoryRetentionScope<'a> {
    Room {
        identity_id: &'a str,
        hub_destination_hash: &'a str,
        room_name: &'a str,
    },
    Identity(&'a str),
    Global,
}

fn channel_history_usage(
    transaction: &rusqlite::Transaction<'_>,
    scope: ChannelHistoryRetentionScope<'_>,
) -> Result<(i64, i64), String> {
    match scope {
        ChannelHistoryRetentionScope::Room {
            identity_id,
            hub_destination_hash,
            room_name,
        } => transaction
            .query_row(
                "SELECT event_count, payload_bytes
                 FROM channel_history_room_usage
                 WHERE identity_id = ?1
                   AND hub_destination_hash = ?2
                   AND room_name = ?3",
                params![identity_id, hub_destination_hash, room_name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map(|usage| usage.unwrap_or((0, 0)))
            .map_err(|error| error.to_string()),
        ChannelHistoryRetentionScope::Identity(identity_id) => transaction
            .query_row(
                "SELECT COALESCE(SUM(event_count), 0),
                        COALESCE(SUM(payload_bytes), 0)
                 FROM channel_history_room_usage
                 WHERE identity_id = ?1",
                params![identity_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| error.to_string()),
        ChannelHistoryRetentionScope::Global => transaction
            .query_row(
                "SELECT COALESCE(SUM(event_count), 0),
                        COALESCE(SUM(payload_bytes), 0)
                 FROM channel_history_room_usage",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| error.to_string()),
    }
}

fn channel_history_prune_query(
    scope_clause: &str,
    excess_count_parameter: usize,
    excess_bytes_parameter: usize,
) -> String {
    format!(
        "DELETE FROM channel_history
         WHERE sequence IN (
            SELECT sequence
            FROM (
                SELECT
                    sequence,
                    payload_bytes,
                    ROW_NUMBER() OVER (ORDER BY sequence ASC) AS removal_count,
                    SUM(payload_bytes) OVER (
                        ORDER BY sequence ASC
                        ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
                    ) AS removed_bytes
                FROM (
                    SELECT
                        sequence,
                        (
                            128
                                + length(CAST(identity_id AS BLOB))
                                + length(CAST(hub_destination_hash AS BLOB))
                                + length(CAST(room_name AS BLOB))
                                + length(CAST(event_id AS BLOB))
                                + length(CAST(kind AS BLOB))
                                + length(CAST(COALESCE(source_hash, '') AS BLOB))
                                + length(CAST(COALESCE(nickname, '') AS BLOB))
                                + length(CAST(text AS BLOB))
                        ) AS payload_bytes
                    FROM channel_history
                    WHERE {scope_clause}
                )
            )
            WHERE removal_count <= ?{excess_count_parameter}
               OR removed_bytes - payload_bytes < ?{excess_bytes_parameter}
         )"
    )
}

/// Delete the smallest oldest prefix needed to satisfy both the row and
/// estimated-payload ceilings for one scope. Usage triggers keep the common
/// under-budget path O(number of rooms), not O(number of transcript rows).
fn prune_channel_history_scope(
    transaction: &rusqlite::Transaction<'_>,
    scope: ChannelHistoryRetentionScope<'_>,
    max_events: usize,
    max_payload_bytes: usize,
) -> Result<usize, String> {
    let max_events = i64::try_from(max_events)
        .map_err(|_| "Channels history event limit is too large".to_string())?;
    let max_payload_bytes = i64::try_from(max_payload_bytes)
        .map_err(|_| "Channels history payload limit is too large".to_string())?;
    let (event_count, payload_bytes) = channel_history_usage(transaction, scope)?;
    let excess_count = event_count.saturating_sub(max_events);
    let excess_bytes = payload_bytes.saturating_sub(max_payload_bytes);
    if excess_count == 0 && excess_bytes == 0 {
        return Ok(0);
    }

    match scope {
        ChannelHistoryRetentionScope::Room {
            identity_id,
            hub_destination_hash,
            room_name,
        } => transaction
            .execute(
                &channel_history_prune_query(
                    "identity_id = ?1 AND hub_destination_hash = ?2 AND room_name = ?3",
                    4,
                    5,
                ),
                params![
                    identity_id,
                    hub_destination_hash,
                    room_name,
                    excess_count,
                    excess_bytes
                ],
            )
            .map_err(|error| error.to_string()),
        ChannelHistoryRetentionScope::Identity(identity_id) => transaction
            .execute(
                &channel_history_prune_query("identity_id = ?1", 2, 3),
                params![identity_id, excess_count, excess_bytes],
            )
            .map_err(|error| error.to_string()),
        ChannelHistoryRetentionScope::Global => transaction
            .execute(
                &channel_history_prune_query("1 = 1", 1, 2),
                params![excess_count, excess_bytes],
            )
            .map_err(|error| error.to_string()),
    }
}

pub fn append_channel_history_events(
    pool: &DbPool,
    identity_id: &str,
    events: &[NewChannelHistoryEvent],
) -> Result<ChannelHistoryAppendOutcome, String> {
    append_channel_history_events_at(
        pool,
        identity_id,
        events,
        now_unix_ms(),
        CHANNEL_HISTORY_RETENTION,
    )
}

fn append_channel_history_events_at(
    pool: &DbPool,
    identity_id: &str,
    events: &[NewChannelHistoryEvent],
    recorded_at_ms: i64,
    retention: ChannelHistoryRetentionPolicy,
) -> Result<ChannelHistoryAppendOutcome, String> {
    if events.len() > CHANNEL_HISTORY_MAX_APPEND_BATCH {
        return Err(format!(
            "Channels history batch exceeds {CHANNEL_HISTORY_MAX_APPEND_BATCH} events"
        ));
    }
    if recorded_at_ms < 0
        || retention.max_age_ms < 0
        || retention.max_events_per_room == 0
        || retention.max_events_per_identity == 0
        || retention.max_events_global == 0
        || retention.max_payload_bytes_per_room == 0
        || retention.max_payload_bytes_per_identity == 0
        || retention.max_payload_bytes_global == 0
    {
        return Err("invalid Channels history retention policy".into());
    }
    if events.is_empty() {
        return Ok(ChannelHistoryAppendOutcome::default());
    }
    for event in events {
        validate_channel_history_event(identity_id, event)?;
    }

    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let mut inserted = 0usize;
    let mut inserted_events = Vec::new();
    let mut touched_rooms = std::collections::BTreeSet::new();
    for (batch_index, event) in events.iter().enumerate() {
        let inserted_row = transaction
            .execute(
                "INSERT INTO channel_history
                    (identity_id, hub_destination_hash, room_name, event_id,
                     kind, timestamp_ms, recorded_at_ms, source_hash, nickname,
                     text, ours, mentioned)
                 VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
                 )
                 ON CONFLICT(
                    identity_id, hub_destination_hash, room_name, event_id
                 ) DO NOTHING",
                params![
                    identity_id,
                    event.hub_destination_hash,
                    event.room_name,
                    event.event_id,
                    event.kind.stored(),
                    event.timestamp_ms as i64,
                    recorded_at_ms,
                    event.source_hash,
                    event.nickname,
                    event.text,
                    event.ours as i64,
                    event.mentioned as i64,
                ],
            )
            .map_err(|error| error.to_string())?;
        inserted = inserted.saturating_add(inserted_row);
        if inserted_row > 0 {
            inserted_events.push(ChannelHistoryInsertedEvent {
                batch_index,
                sequence: transaction.last_insert_rowid().to_string(),
            });
        }
        transaction
            .execute(
                "INSERT INTO channel_room_state (
                    identity_id, hub_destination_hash, room_name,
                    last_read_sequence, notification_level, updated_at_ms
                 ) VALUES (?1, ?2, ?3, 0, 'mentions', ?4)
                 ON CONFLICT (
                    identity_id, hub_destination_hash, room_name
                 ) DO NOTHING",
                params![
                    identity_id,
                    event.hub_destination_hash,
                    event.room_name,
                    recorded_at_ms
                ],
            )
            .map_err(|error| error.to_string())?;
        touched_rooms.insert((
            event.hub_destination_hash.as_str(),
            event.room_name.as_str(),
        ));
    }

    let cutoff = recorded_at_ms.saturating_sub(retention.max_age_ms);
    let mut pruned = transaction
        .execute(
            "DELETE FROM channel_history WHERE recorded_at_ms < ?1",
            params![cutoff],
        )
        .map_err(|error| error.to_string())?;
    for (hub_destination_hash, room_name) in touched_rooms {
        pruned = pruned.saturating_add(prune_channel_history_scope(
            &transaction,
            ChannelHistoryRetentionScope::Room {
                identity_id,
                hub_destination_hash,
                room_name,
            },
            retention.max_events_per_room,
            retention.max_payload_bytes_per_room,
        )?);
    }
    pruned = pruned.saturating_add(prune_channel_history_scope(
        &transaction,
        ChannelHistoryRetentionScope::Identity(identity_id),
        retention.max_events_per_identity,
        retention.max_payload_bytes_per_identity,
    )?);
    pruned = pruned.saturating_add(prune_channel_history_scope(
        &transaction,
        ChannelHistoryRetentionScope::Global,
        retention.max_events_global,
        retention.max_payload_bytes_global,
    )?);
    let latest_sequence = transaction
        .query_row(
            "SELECT MAX(sequence) FROM channel_history WHERE identity_id = ?1",
            params![identity_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(|error| error.to_string())?
        .map(|sequence| sequence.to_string());
    transaction.commit().map_err(|error| error.to_string())?;

    Ok(ChannelHistoryAppendOutcome {
        inserted,
        duplicates: events.len().saturating_sub(inserted),
        pruned,
        latest_sequence,
        inserted_events,
    })
}

/// Remember canonical participant identities independently of transcript
/// events. Initial RRC rosters may contain identities without generating an
/// individual JOIN row, so this bounded projection preserves an avatar the UI
/// has already been able to derive.
pub fn remember_channel_participants(
    pool: &DbPool,
    identity_id: &str,
    observations: &[NewChannelParticipantObservation],
) -> Result<usize, String> {
    remember_channel_participants_at(pool, identity_id, observations, now_unix_ms())
}

fn remember_channel_participants_at(
    pool: &DbPool,
    identity_id: &str,
    observations: &[NewChannelParticipantObservation],
    observed_at_ms: i64,
) -> Result<usize, String> {
    if observations.len() > CHANNEL_PARTICIPANT_MAX_OBSERVATION_BATCH {
        return Err(format!(
            "Channels participant batch exceeds {CHANNEL_PARTICIPANT_MAX_OBSERVATION_BATCH} observations"
        ));
    }
    if observed_at_ms < 0 {
        return Err("invalid Channels participant observation time".into());
    }
    if observations.is_empty() {
        return Ok(0);
    }
    for observation in observations {
        validate_channel_participant_observation(identity_id, observation)?;
    }

    let participant_cutoff_ms = channel_participant_cutoff_ms(pool, observed_at_ms);

    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let mut touched_rooms = std::collections::BTreeSet::new();
    let mut remembered = 0usize;
    for observation in observations {
        remembered = remembered.saturating_add(
            transaction
                .execute(
                    "INSERT INTO channel_participant_observations (
                        identity_id, hub_destination_hash, room_name,
                        participant_identity_hash, nickname, last_observed_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (
                        identity_id, hub_destination_hash, room_name,
                        participant_identity_hash
                     ) DO UPDATE SET
                        nickname = CASE
                            WHEN excluded.last_observed_at_ms >=
                                 channel_participant_observations.last_observed_at_ms
                             AND excluded.nickname IS NOT NULL
                             AND trim(excluded.nickname) <> ''
                            THEN excluded.nickname
                            ELSE channel_participant_observations.nickname
                        END,
                        last_observed_at_ms = MAX(
                            channel_participant_observations.last_observed_at_ms,
                            excluded.last_observed_at_ms
                        )",
                    params![
                        identity_id,
                        observation.hub_destination_hash,
                        observation.room_name,
                        observation.identity_hash,
                        observation.nickname,
                        observed_at_ms,
                    ],
                )
                .map_err(|error| error.to_string())?,
        );
        touched_rooms.insert((
            observation.hub_destination_hash.as_str(),
            observation.room_name.as_str(),
        ));
    }

    if let Some(cutoff) = participant_cutoff_ms {
        transaction
            .execute(
                "DELETE FROM channel_participant_observations
                 WHERE last_observed_at_ms < ?1
                   AND NOT EXISTS (
                       SELECT 1
                       FROM identity_activity
                       WHERE identity_activity.identity_id =
                             channel_participant_observations.identity_id
                         AND identity_activity.identity_hash =
                             channel_participant_observations.participant_identity_hash
                   )",
                params![cutoff],
            )
            .map_err(|error| error.to_string())?;
    }
    let transient_limit = i64::try_from(CHANNEL_PARTICIPANT_MAX_TRANSIENT_PER_ROOM)
        .map_err(|_| "Channels transient participant limit is too large".to_string())?;
    let hard_limit = i64::try_from(CHANNEL_PARTICIPANT_HARD_MAX_PER_ROOM)
        .map_err(|_| "Channels participant hard limit is too large".to_string())?;
    for (hub_destination_hash, room_name) in touched_rooms {
        // Keep a bounded recent tail for channel-only sightings. Identities
        // still present in Ratspeak's normal peer graph are exempt so a saved
        // contact or conversation does not lose its room association merely
        // because a busy hub has supplied 100 newer names.
        transaction
            .execute(
                "DELETE FROM channel_participant_observations
                 WHERE rowid IN (
                    SELECT rowid
                    FROM channel_participant_observations AS candidate
                    WHERE candidate.identity_id = ?1
                      AND candidate.hub_destination_hash = ?2
                      AND candidate.room_name = ?3
                      AND NOT EXISTS (
                          SELECT 1
                          FROM identity_activity
                          WHERE identity_activity.identity_id = candidate.identity_id
                            AND identity_activity.identity_hash =
                                candidate.participant_identity_hash
                      )
                    ORDER BY last_observed_at_ms DESC,
                             participant_identity_hash DESC
                    LIMIT -1 OFFSET ?4
                 )",
                params![
                    identity_id,
                    hub_destination_hash,
                    room_name,
                    transient_limit
                ],
            )
            .map_err(|error| error.to_string())?;
        // Even protected user data needs a defensive per-room ceiling against
        // a hostile or badly behaved hub. This is intentionally far above the
        // transient allowance and only evicts the oldest association.
        transaction
            .execute(
                "DELETE FROM channel_participant_observations
                 WHERE rowid IN (
                    SELECT rowid
                    FROM channel_participant_observations
                    WHERE identity_id = ?1
                      AND hub_destination_hash = ?2
                      AND room_name = ?3
                    ORDER BY last_observed_at_ms DESC,
                             participant_identity_hash DESC
                    LIMIT -1 OFFSET ?4
                 )",
                params![identity_id, hub_destination_hash, room_name, hard_limit],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(remembered)
}

fn channel_history_row(row: &rusqlite::Row<'_>) -> Result<ChannelHistoryEvent, rusqlite::Error> {
    let sequence = row.get::<_, i64>(0)?;
    let kind = row.get::<_, String>(4)?;
    let kind = ChannelHistoryKind::from_stored(&kind).ok_or(rusqlite::Error::InvalidQuery)?;
    let timestamp_ms = u64::try_from(row.get::<_, i64>(5)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })?;
    let recorded_at_ms = u64::try_from(row.get::<_, i64>(6)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })?;
    Ok(ChannelHistoryEvent {
        sequence: sequence.to_string(),
        hub_destination_hash: row.get(1)?,
        room_name: row.get(2)?,
        event_id: row.get(3)?,
        kind,
        timestamp_ms,
        recorded_at_ms,
        source_hash: row.get(7)?,
        source_lxmf_hash: None,
        nickname: row.get(8)?,
        text: row.get(9)?,
        ours: row.get::<_, i64>(10)? != 0,
        mentioned: row.get::<_, i64>(11)? != 0,
    })
}

/// Return one room page in display order (oldest to newest). `before` is an
/// exclusive opaque cursor obtained from a prior page.
pub fn list_channel_history(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    before: Option<&str>,
    limit: usize,
) -> Result<ChannelHistoryPage, String> {
    validate_channel_history_scope(identity_id, hub_destination_hash, room_name)?;
    if limit == 0 || limit > CHANNEL_HISTORY_MAX_PAGE_SIZE {
        return Err(format!(
            "Channels history page size must be between 1 and {CHANNEL_HISTORY_MAX_PAGE_SIZE}"
        ));
    }
    let before = parse_channel_history_cursor(before)?;
    let query_limit = i64::try_from(limit.saturating_add(1))
        .map_err(|_| "Channels history page size is too large".to_string())?;
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT sequence, hub_destination_hash, room_name, event_id, kind,
                    timestamp_ms, recorded_at_ms, source_hash, nickname, text,
                    ours, mentioned
             FROM channel_history
             WHERE identity_id = ?1
               AND hub_destination_hash = ?2
               AND room_name = ?3
               AND (?4 IS NULL OR sequence < ?4)
             ORDER BY sequence DESC
             LIMIT ?5",
        )
        .map_err(|error| error.to_string())?;
    let mut items = statement
        .query_map(
            params![
                identity_id,
                hub_destination_hash,
                room_name,
                before,
                query_limit
            ],
            channel_history_row,
        )
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let has_more = items.len() > limit;
    items.truncate(limit);
    items.reverse();
    let next_before = has_more
        .then(|| items.first().map(|item| item.sequence.clone()))
        .flatten();
    let next_after = items.last().map(|item| item.sequence.clone());
    Ok(ChannelHistoryPage {
        items,
        next_before,
        next_after,
        has_more,
    })
}

/// Return the newest retained observation for each non-local participant in
/// one room. Identified peers group by identity hash across nickname changes;
/// nickname-only RRC observations group conservatively by exact nickname.
pub fn list_channel_participants(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
) -> Result<ChannelParticipantPage, String> {
    list_channel_participants_at(
        pool,
        identity_id,
        hub_destination_hash,
        room_name,
        now_unix_ms(),
    )
}

fn list_channel_participants_at(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    now_ms: i64,
) -> Result<ChannelParticipantPage, String> {
    validate_channel_history_scope(identity_id, hub_destination_hash, room_name)?;
    if now_ms < 0 {
        return Err("invalid Channels participant query time".into());
    }
    let participant_cutoff_ms = channel_participant_cutoff_ms(pool, now_ms);
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "WITH observations AS (
                 SELECT sequence AS observation_order, source_hash, nickname,
                        recorded_at_ms, 0 AS source_rank,
                        CASE
                            WHEN source_hash IS NOT NULL THEN 'identity:' || source_hash
                            ELSE 'nickname:' || nickname
                        END AS participant_key
                 FROM channel_history
                 WHERE identity_id = ?1
                   AND hub_destination_hash = ?2
                   AND room_name = ?3
                   AND ours = 0
                   AND (source_hash IS NULL OR source_hash <> ?1)
                   AND (
                       ?4 IS NULL OR recorded_at_ms >= ?4 OR
                       (
                           source_hash IS NOT NULL AND EXISTS (
                               SELECT 1
                               FROM identity_activity
                               WHERE identity_activity.identity_id = ?1
                                 AND identity_activity.identity_hash =
                                     channel_history.source_hash
                           )
                       )
                   )
                   AND kind IN ('message', 'action', 'join', 'part')
                   AND (
                       source_hash IS NOT NULL OR
                       (nickname IS NOT NULL AND trim(nickname) <> '')
                   )
                 UNION ALL
                 SELECT 0 AS observation_order,
                        participant_identity_hash AS source_hash,
                        nickname,
                        last_observed_at_ms AS recorded_at_ms,
                        1 AS source_rank,
                        'identity:' || participant_identity_hash AS participant_key
                 FROM channel_participant_observations
                 WHERE identity_id = ?1
                   AND hub_destination_hash = ?2
                   AND room_name = ?3
                   AND participant_identity_hash <> ?1
                   AND (
                       ?4 IS NULL OR last_observed_at_ms >= ?4 OR
                       EXISTS (
                           SELECT 1
                           FROM identity_activity
                           WHERE identity_activity.identity_id = ?1
                             AND identity_activity.identity_hash =
                                 channel_participant_observations.participant_identity_hash
                       )
                   )
             ), ranked AS (
                 SELECT observation_order, source_hash, nickname,
                        recorded_at_ms, source_rank, participant_key,
                        ROW_NUMBER() OVER (
                            PARTITION BY participant_key
                            ORDER BY recorded_at_ms DESC, source_rank DESC,
                                     observation_order DESC
                        ) AS participant_rank
                 FROM observations
             )
             SELECT ranked.source_hash,
                    COALESCE(
                        (
                            SELECT named.nickname
                            FROM observations AS named
                            WHERE named.participant_key = ranked.participant_key
                              AND named.nickname IS NOT NULL
                              AND trim(named.nickname) <> ''
                            ORDER BY named.recorded_at_ms DESC,
                                     named.source_rank DESC,
                                     named.observation_order DESC
                            LIMIT 1
                        ),
                        ranked.nickname
                    ) AS nickname,
                    ranked.recorded_at_ms,
                    (
                        SELECT COUNT(*) FROM ranked AS counted
                        WHERE counted.participant_rank = 1
                    ) AS participant_count
             FROM ranked
             WHERE ranked.participant_rank = 1
             ORDER BY ranked.recorded_at_ms DESC, ranked.observation_order DESC,
                      ranked.participant_key ASC
             LIMIT ?5",
        )
        .map_err(|error| error.to_string())?;
    let mut total_count = 0usize;
    let mut participants = statement
        .query_map(
            params![
                identity_id,
                hub_destination_hash,
                room_name,
                participant_cutoff_ms,
                i64::try_from(CHANNEL_PARTICIPANT_MAX_RESULTS)
                    .map_err(|_| "Channels participant limit is too large".to_string())?
            ],
            |row| {
                let last_seen_at_ms = u64::try_from(row.get::<_, i64>(2)?).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Integer,
                        Box::new(error),
                    )
                })?;
                let participant_count =
                    usize::try_from(row.get::<_, i64>(3)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Integer,
                            Box::new(error),
                        )
                    })?;
                Ok((
                    ChannelParticipantSummary {
                        identity_hash: row.get(0)?,
                        lxmf_hash: None,
                        nickname: row.get(1)?,
                        last_seen_at_ms,
                    },
                    participant_count,
                ))
            },
        )
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let participants = participants
        .drain(..)
        .map(|(participant, count)| {
            total_count = count;
            participant
        })
        .collect::<Vec<_>>();
    Ok(ChannelParticipantPage {
        omitted_count: total_count.saturating_sub(participants.len()),
        participants,
    })
}

/// Catch up from an exclusive append-log cursor in receive order. Cursor `0`
/// starts at the identity's first retained row, which lets a client that
/// loaded an empty room avoid a latest-page gap when the first burst arrives.
pub fn list_channel_history_after(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    after: &str,
    limit: usize,
) -> Result<ChannelHistoryPage, String> {
    validate_channel_history_scope(identity_id, hub_destination_hash, room_name)?;
    if limit == 0 || limit > CHANNEL_HISTORY_MAX_PAGE_SIZE {
        return Err(format!(
            "Channels history page size must be between 1 and {CHANNEL_HISTORY_MAX_PAGE_SIZE}"
        ));
    }
    let after = parse_channel_history_after_cursor(after)?;
    let query_limit = i64::try_from(limit.saturating_add(1))
        .map_err(|_| "Channels history page size is too large".to_string())?;
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT sequence, hub_destination_hash, room_name, event_id, kind,
                    timestamp_ms, recorded_at_ms, source_hash, nickname, text,
                    ours, mentioned
             FROM channel_history
             WHERE identity_id = ?1
               AND hub_destination_hash = ?2
               AND room_name = ?3
               AND sequence > ?4
             ORDER BY sequence ASC
             LIMIT ?5",
        )
        .map_err(|error| error.to_string())?;
    let mut items = statement
        .query_map(
            params![
                identity_id,
                hub_destination_hash,
                room_name,
                after,
                query_limit
            ],
            channel_history_row,
        )
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let has_more = items.len() > limit;
    items.truncate(limit);
    let next_after = items.last().map(|item| item.sequence.clone());
    Ok(ChannelHistoryPage {
        items,
        next_before: None,
        next_after,
        has_more,
    })
}

fn channel_room_read_state(
    hub_destination_hash: &str,
    room_name: &str,
    stored: Option<(i64, String)>,
) -> Result<ChannelRoomReadState, String> {
    let (last_read_sequence, notification_level) =
        stored.unwrap_or((0, ChannelRoomNotificationLevel::default().stored().into()));
    let notification_level = ChannelRoomNotificationLevel::from_stored(&notification_level)
        .ok_or_else(|| "invalid stored Channels notification level".to_string())?;
    Ok(ChannelRoomReadState {
        hub_destination_hash: hub_destination_hash.into(),
        room_name: room_name.into(),
        last_read_sequence: last_read_sequence.to_string(),
        notification_level,
    })
}

fn query_channel_room_read_state(
    conn: &Connection,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
) -> Result<Option<(i64, String)>, String> {
    conn.query_row(
        "SELECT last_read_sequence, notification_level
         FROM channel_room_state
         WHERE identity_id = ?1
           AND hub_destination_hash = ?2
           AND room_name = ?3",
        params![identity_id, hub_destination_hash, room_name],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(|error| error.to_string())
}

pub fn get_channel_room_read_state(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
) -> Result<ChannelRoomReadState, String> {
    validate_channel_history_scope(identity_id, hub_destination_hash, room_name)?;
    let conn = pool.get().map_err(|error| error.to_string())?;
    let stored =
        query_channel_room_read_state(&conn, identity_id, hub_destination_hash, room_name)?;
    channel_room_read_state(hub_destination_hash, room_name, stored)
}

/// Advance one room's read position to a sequence proven to belong to that
/// exact identity/hub/room scope. Cursors are monotonic and sequence `0` is an
/// idempotent no-op for an empty room.
pub fn mark_channel_room_read(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    through: &str,
) -> Result<ChannelRoomReadState, String> {
    validate_channel_history_scope(identity_id, hub_destination_hash, room_name)?;
    let through = parse_channel_history_after_cursor(through)?;
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let stored =
        query_channel_room_read_state(&transaction, identity_id, hub_destination_hash, room_name)?;
    let current = stored.as_ref().map_or(0, |(sequence, _)| *sequence);

    if through > current {
        let belongs_to_room = transaction
            .query_row(
                "SELECT 1
                 FROM channel_history
                 WHERE identity_id = ?1
                   AND hub_destination_hash = ?2
                   AND room_name = ?3
                   AND sequence = ?4",
                params![identity_id, hub_destination_hash, room_name, through],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .is_some();
        if !belongs_to_room {
            return Err("Channels read cursor does not belong to this room".into());
        }
        transaction
            .execute(
                "INSERT INTO channel_room_state (
                    identity_id, hub_destination_hash, room_name,
                    last_read_sequence, notification_level, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'mentions', ?5)
                 ON CONFLICT (
                    identity_id, hub_destination_hash, room_name
                 ) DO UPDATE SET
                    last_read_sequence = excluded.last_read_sequence,
                    updated_at_ms = excluded.updated_at_ms
                 WHERE excluded.last_read_sequence >
                    channel_room_state.last_read_sequence",
                params![
                    identity_id,
                    hub_destination_hash,
                    room_name,
                    through,
                    now_unix_ms()
                ],
            )
            .map_err(|error| error.to_string())?;
    }

    let stored =
        query_channel_room_read_state(&transaction, identity_id, hub_destination_hash, room_name)?;
    let state = channel_room_read_state(hub_destination_hash, room_name, stored)?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(state)
}

pub fn set_channel_room_notification_level(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    notification_level: ChannelRoomNotificationLevel,
) -> Result<ChannelRoomReadState, String> {
    validate_channel_history_scope(identity_id, hub_destination_hash, room_name)?;
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "INSERT INTO channel_room_state (
                identity_id, hub_destination_hash, room_name,
                last_read_sequence, notification_level, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3,
                COALESCE((
                    SELECT MAX(sequence)
                    FROM channel_history
                    WHERE identity_id = ?1
                      AND hub_destination_hash = ?2
                      AND room_name = ?3
                ), 0),
                ?4, ?5
             )
             ON CONFLICT (
                identity_id, hub_destination_hash, room_name
             ) DO UPDATE SET
                notification_level = excluded.notification_level,
                updated_at_ms = excluded.updated_at_ms",
            params![
                identity_id,
                hub_destination_hash,
                room_name,
                notification_level.stored(),
                now_unix_ms()
            ],
        )
        .map_err(|error| error.to_string())?;
    let stored =
        query_channel_room_read_state(&transaction, identity_id, hub_destination_hash, room_name)?;
    let state = channel_room_read_state(hub_destination_hash, room_name, stored)?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(state)
}

pub fn get_channel_unread_summary(
    pool: &DbPool,
    identity_id: &str,
) -> Result<ChannelUnreadSummary, String> {
    if !is_canonical_channel_hash(identity_id) {
        return Err("invalid Channels unread identity".into());
    }
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT
                state.hub_destination_hash,
                state.room_name,
                COUNT(history.sequence) AS unread_count,
                COALESCE(SUM(history.mentioned), 0) AS mention_count,
                state.notification_level
             FROM channel_room_state AS state
             LEFT JOIN channel_history AS history
               ON history.identity_id = state.identity_id
              AND history.hub_destination_hash = state.hub_destination_hash
              AND history.room_name = state.room_name
              AND history.ours = 0
              AND history.kind IN ('message', 'notice', 'action')
              AND history.sequence > state.last_read_sequence
             WHERE state.identity_id = ?1
             GROUP BY
                state.hub_destination_hash,
                state.room_name,
                state.notification_level
             ORDER BY
                COALESCE(MAX(history.sequence), MAX(state.last_read_sequence)) DESC",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![identity_id], |row| {
            let unread_count = row.get::<_, i64>(2)?;
            let mention_count = row.get::<_, i64>(3)?;
            let notification_level = row.get::<_, String>(4)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                unread_count,
                mention_count,
                notification_level,
            ))
        })
        .map_err(|error| error.to_string())?;

    let mut summary = ChannelUnreadSummary::default();
    for row in rows {
        let (hub_destination_hash, room_name, unread_count, mention_count, notification_level) =
            row.map_err(|error| error.to_string())?;
        let unread_count = u64::try_from(unread_count)
            .map_err(|_| "invalid stored Channels unread count".to_string())?;
        let mention_count = u64::try_from(mention_count)
            .map_err(|_| "invalid stored Channels mention count".to_string())?;
        let notification_level = ChannelRoomNotificationLevel::from_stored(&notification_level)
            .ok_or_else(|| "invalid stored Channels notification level".to_string())?;
        summary.unread_total = summary.unread_total.saturating_add(unread_count);
        summary.mention_total = summary.mention_total.saturating_add(mention_count);
        summary.attention_total =
            summary
                .attention_total
                .saturating_add(match notification_level {
                    ChannelRoomNotificationLevel::All => unread_count,
                    ChannelRoomNotificationLevel::Mentions => mention_count,
                    ChannelRoomNotificationLevel::Mute => 0,
                });
        summary.rooms.push(ChannelRoomUnread {
            hub_destination_hash,
            room_name,
            unread_count,
            mention_count,
            notification_level,
        });
    }
    Ok(summary)
}

/// Explicit history deletion is separate from bookmark removal.
pub fn clear_channel_room_history(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
) -> Result<usize, String> {
    validate_channel_history_scope(identity_id, hub_destination_hash, room_name)?;
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM channel_participant_observations
             WHERE identity_id = ?1
               AND hub_destination_hash = ?2
               AND room_name = ?3",
            params![identity_id, hub_destination_hash, room_name],
        )
        .map_err(|error| error.to_string())?;
    let deleted = transaction
        .execute(
            "DELETE FROM channel_history
             WHERE identity_id = ?1
               AND hub_destination_hash = ?2
               AND room_name = ?3",
            params![identity_id, hub_destination_hash, room_name],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(deleted)
}

pub fn clear_channel_history_for_identity(
    pool: &DbPool,
    identity_id: &str,
) -> Result<usize, String> {
    if !is_canonical_channel_hash(identity_id) {
        return Err("invalid Channels history identity".into());
    }
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM channel_participant_observations WHERE identity_id = ?1",
            params![identity_id],
        )
        .map_err(|error| error.to_string())?;
    let deleted = transaction
        .execute(
            "DELETE FROM channel_history WHERE identity_id = ?1",
            params![identity_id],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(deleted)
}

#[derive(Clone, PartialEq)]
pub struct StoredChannelRoomSecret {
    pub hub_destination_hash: String,
    pub room_name: String,
    pub seal_scheme: String,
    pub seal_version: u32,
    pub ciphertext: Vec<u8>,
    pub updated_at: f64,
}

impl std::fmt::Debug for StoredChannelRoomSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredChannelRoomSecret")
            .field("hub_destination_hash", &self.hub_destination_hash)
            .field("room_name", &self.room_name)
            .field("seal_scheme", &self.seal_scheme)
            .field("seal_version", &self.seal_version)
            .field("ciphertext", &"<redacted>")
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

pub fn list_saved_channel_hubs(
    pool: &DbPool,
    identity_id: &str,
) -> Result<Vec<SavedChannelHub>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT destination_hash, label, nickname, added_at, last_connected,
                    desired_connected
             FROM channel_hubs
             WHERE identity_id = ?1
             ORDER BY last_connected DESC, label COLLATE NOCASE, destination_hash",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![identity_id], |row| {
            Ok(SavedChannelHub {
                destination_hash: row.get(0)?,
                label: row.get(1)?,
                nickname: row.get(2)?,
                added_at: row.get(3)?,
                last_connected: row.get(4)?,
                desired_connected: row.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

pub fn save_channel_hub(
    pool: &DbPool,
    identity_id: &str,
    destination_hash: &str,
    label: &str,
    nickname: &str,
    connected: bool,
) -> Result<(), String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let now = now_ts();
    conn.execute(
        "INSERT INTO channel_hubs
            (identity_id, destination_hash, label, nickname, added_at, last_connected)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(identity_id, destination_hash) DO UPDATE SET
            label = excluded.label,
            nickname = excluded.nickname,
            last_connected = CASE
                WHEN excluded.last_connected > 0 THEN excluded.last_connected
                ELSE channel_hubs.last_connected
            END",
        params![
            identity_id,
            destination_hash,
            label,
            nickname,
            now,
            if connected { now } else { 0.0 }
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// Persist the one-hub scheduler target without conflating it with an
/// observed connection. Selecting a hub clears the previous winner in the
/// same transaction; the partial unique index is the final concurrency guard.
pub fn set_channel_hub_desired(
    pool: &DbPool,
    identity_id: &str,
    destination_hash: &str,
    nickname: &str,
    desired: bool,
) -> Result<(), String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    if desired {
        tx.execute(
            "UPDATE channel_hubs SET desired_connected = 0
             WHERE identity_id = ?1 AND desired_connected != 0",
            params![identity_id],
        )
        .map_err(|error| error.to_string())?;
    }
    let now = now_ts();
    tx.execute(
        "INSERT INTO channel_hubs
            (identity_id, destination_hash, label, nickname, added_at,
             last_connected, desired_connected)
         VALUES (?1, ?2, '', ?3, ?4, 0, ?5)
         ON CONFLICT(identity_id, destination_hash) DO UPDATE SET
            nickname = excluded.nickname,
            desired_connected = excluded.desired_connected",
        params![identity_id, destination_hash, nickname, now, desired as i64],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

/// Rename an identity and retire the superseded name from its saved hub
/// bookmarks in one transaction.
///
/// Bookmarks record whatever nickname the session connected as, so a rename
/// would otherwise keep offering — and broadcasting — the previous name. Only
/// bookmarks still holding the exact previous name are rewritten; a deliberate
/// per-hub alias differs from it and is left alone.
///
/// The two writes must commit together: if the sweep were to fail after the
/// rename committed, a retry would read the already-updated name as the
/// "previous" one, skip the sweep on the equality guard, and strand the old
/// name in the bookmark permanently.
pub struct IdentityRenameOutcome {
    /// The name this identity carried before the rename ("" if unset).
    pub previous_name: String,
    pub retired_bookmarks: usize,
}

pub fn rename_identity_and_retire_alias(
    pool: &DbPool,
    identity_id: &str,
    new_name: &str,
) -> Result<IdentityRenameOutcome, String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let previous_name: String = transaction
        .query_row(
            "SELECT COALESCE(display_name, '') FROM identities WHERE hash = ?1",
            params![identity_id],
            |row| row.get(0),
        )
        .unwrap_or_default();
    transaction
        .execute(
            "UPDATE identities SET display_name = ?1 WHERE hash = ?2",
            params![new_name, identity_id],
        )
        .map_err(|error| format!("display_name: {error}"))?;
    let retired = if previous_name.is_empty() || previous_name == new_name {
        0
    } else {
        transaction
            .execute(
                "UPDATE channel_hubs SET nickname = ?1 WHERE identity_id = ?2 AND nickname = ?3",
                params![new_name, identity_id, previous_name],
            )
            .map_err(|error| format!("hub_nickname: {error}"))?
    };
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(IdentityRenameOutcome {
        previous_name,
        retired_bookmarks: retired,
    })
}

/// Gives every identity still named with the pre-1.1 default, "!Ratspeak.org-" and the first six
/// hex of its LXMF address, its Verb Animal default, through the rename that retires the old name.
/// Run before the identity loads, so nothing has announced or connected under the old name yet.
pub fn rename_placeholder_identity_names(pool: &DbPool) -> Result<usize, String> {
    let rows: Vec<(String, String, String)> = {
        let conn = pool.get().map_err(|error| error.to_string())?;
        let mut statement = conn
            .prepare(
                "SELECT hash, COALESCE(lxmf_hash, ''), COALESCE(display_name, '') FROM identities",
            )
            .map_err(|error| error.to_string())?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|error| error.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?
    };
    let mut renamed = 0;
    for (hash, lxmf_hash, name) in rows {
        let placeholder = lxmf_hash
            .get(..6)
            .is_some_and(|prefix| name == format!("!Ratspeak.org-{prefix}"));
        if placeholder {
            rename_identity_and_retire_alias(
                pool,
                &hash,
                &ratspeak_common::default_display_name(&lxmf_hash),
            )?;
            renamed += 1;
        }
    }
    Ok(renamed)
}

/// One hosted room's durable policy. Grants ride along so a restore is a
/// single query pair rather than one query per room.
#[derive(Clone, PartialEq)]
pub struct HubRoomRow {
    pub room_name: String,
    pub topic: String,
    pub key_salt: String,
    pub key_mac: String,
    pub key_pepper_id: String,
    pub moderated: bool,
    pub invite_only: bool,
    pub topic_ops_only: bool,
    pub no_outside_msgs: bool,
    pub private: bool,
    pub last_used: f64,
    /// `(kind, subject hex, expires_at)`; kind is `op|voice|ban|invite`.
    pub grants: Vec<(String, String, f64)>,
}

/// Hand-written so a room key digest can never reach a log or a panic message.
impl std::fmt::Debug for HubRoomRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubRoomRow")
            .field("room_name", &self.room_name)
            .field("keyed", &!self.key_mac.is_empty())
            .field("grants", &self.grants.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub enum HubRoomOp {
    Upsert(Box<HubRoomRow>),
    Touched { room_name: String, last_used: f64 },
    Removed { room_name: String },
    ReplaceKlines(Vec<String>),
    GcInvites { before: f64 },
}

pub fn list_hub_rooms(pool: &DbPool, identity_id: &str) -> Result<Vec<HubRoomRow>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut rooms: Vec<HubRoomRow> = conn
        .prepare(
            "SELECT room_name, topic, key_salt, key_mac, key_pepper_id, moderated,
                    invite_only, topic_ops_only, no_outside_msgs, private, last_used
             FROM channel_hub_rooms WHERE identity_id = ?1 ORDER BY room_name",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![identity_id], |row| {
                Ok(HubRoomRow {
                    room_name: row.get(0)?,
                    topic: row.get(1)?,
                    key_salt: row.get(2)?,
                    key_mac: row.get(3)?,
                    key_pepper_id: row.get(4)?,
                    moderated: row.get::<_, i64>(5)? != 0,
                    invite_only: row.get::<_, i64>(6)? != 0,
                    topic_ops_only: row.get::<_, i64>(7)? != 0,
                    no_outside_msgs: row.get::<_, i64>(8)? != 0,
                    private: row.get::<_, i64>(9)? != 0,
                    last_used: row.get(10)?,
                    grants: Vec::new(),
                })
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        })
        .map_err(|error| error.to_string())?;

    let mut grants: std::collections::HashMap<String, Vec<(String, String, f64)>> =
        std::collections::HashMap::new();
    conn.prepare(
        "SELECT room_name, kind, subject, expires_at
         FROM channel_hub_grants WHERE identity_id = ?1",
    )
    .and_then(|mut stmt| {
        stmt.query_map(params![identity_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
    })
    .map_err(|error| error.to_string())?
    .into_iter()
    .for_each(|(room, kind, subject, expires)| {
        grants
            .entry(room)
            .or_default()
            .push((kind, subject, expires));
    });

    for room in &mut rooms {
        if let Some(found) = grants.remove(&room.room_name) {
            room.grants = found;
        }
    }
    Ok(rooms)
}

pub fn list_hub_klines(pool: &DbPool, identity_id: &str) -> Result<Vec<String>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.prepare("SELECT subject FROM channel_hub_klines WHERE identity_id = ?1")
        .and_then(|mut stmt| {
            stmt.query_map(params![identity_id], |row| row.get::<_, String>(0))
                .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        })
        .map_err(|error| error.to_string())
}

/// Apply a batch of registry writes in one transaction, in order. Ordering is
/// load-bearing: two writes to the same room must not reorder, so the caller
/// hands the whole batch over rather than spawning a task per op.
pub fn apply_hub_ops(pool: &DbPool, identity_id: &str, ops: &[HubRoomOp]) -> Result<(), String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let now = now_ts();
    for op in ops {
        match op {
            HubRoomOp::Upsert(room) => {
                tx.execute(
                    "INSERT INTO channel_hub_rooms
                        (identity_id, room_name, topic, key_salt, key_mac, key_pepper_id,
                         moderated, invite_only, topic_ops_only, no_outside_msgs, private,
                         created_at, last_used)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                     ON CONFLICT(identity_id, room_name) DO UPDATE SET
                        topic = excluded.topic,
                        key_salt = excluded.key_salt,
                        key_mac = excluded.key_mac,
                        key_pepper_id = excluded.key_pepper_id,
                        moderated = excluded.moderated,
                        invite_only = excluded.invite_only,
                        topic_ops_only = excluded.topic_ops_only,
                        no_outside_msgs = excluded.no_outside_msgs,
                        private = excluded.private,
                        last_used = excluded.last_used",
                    params![
                        identity_id,
                        room.room_name,
                        room.topic,
                        room.key_salt,
                        room.key_mac,
                        room.key_pepper_id,
                        room.moderated as i64,
                        room.invite_only as i64,
                        room.topic_ops_only as i64,
                        room.no_outside_msgs as i64,
                        room.private as i64,
                        now,
                        room.last_used
                    ],
                )
                .map_err(|error| error.to_string())?;
                // Grants are authoritative per room: replace wholesale so a
                // revoked op or expired invite cannot survive as a stale row.
                tx.execute(
                    "DELETE FROM channel_hub_grants WHERE identity_id = ?1 AND room_name = ?2",
                    params![identity_id, room.room_name],
                )
                .map_err(|error| error.to_string())?;
                for (kind, subject, expires_at) in &room.grants {
                    tx.execute(
                        "INSERT OR REPLACE INTO channel_hub_grants
                            (identity_id, room_name, kind, subject, granted_at, expires_at)
                         VALUES (?1,?2,?3,?4,?5,?6)",
                        params![identity_id, room.room_name, kind, subject, now, expires_at],
                    )
                    .map_err(|error| error.to_string())?;
                }
            }
            HubRoomOp::Touched {
                room_name,
                last_used,
            } => {
                tx.execute(
                    "UPDATE channel_hub_rooms SET last_used = ?1
                     WHERE identity_id = ?2 AND room_name = ?3",
                    params![last_used, identity_id, room_name],
                )
                .map_err(|error| error.to_string())?;
            }
            HubRoomOp::Removed { room_name } => {
                tx.execute(
                    "DELETE FROM channel_hub_rooms WHERE identity_id = ?1 AND room_name = ?2",
                    params![identity_id, room_name],
                )
                .map_err(|error| error.to_string())?;
            }
            HubRoomOp::ReplaceKlines(subjects) => {
                tx.execute(
                    "DELETE FROM channel_hub_klines WHERE identity_id = ?1",
                    params![identity_id],
                )
                .map_err(|error| error.to_string())?;
                for subject in subjects {
                    tx.execute(
                        "INSERT OR REPLACE INTO channel_hub_klines
                            (identity_id, subject, banned_at) VALUES (?1,?2,?3)",
                        params![identity_id, subject, now],
                    )
                    .map_err(|error| error.to_string())?;
                }
            }
            HubRoomOp::GcInvites { before } => {
                tx.execute(
                    "DELETE FROM channel_hub_grants
                     WHERE identity_id = ?1 AND kind = 'invite' AND expires_at <= ?2",
                    params![identity_id, before],
                )
                .map_err(|error| error.to_string())?;
            }
        }
    }
    tx.commit().map_err(|error| error.to_string())
}

pub fn remove_channel_hub(
    pool: &DbPool,
    identity_id: &str,
    destination_hash: &str,
) -> Result<bool, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.execute(
        "DELETE FROM channel_hubs WHERE identity_id = ?1 AND destination_hash = ?2",
        params![identity_id, destination_hash],
    )
    .map(|changed| changed > 0)
    .map_err(|error| error.to_string())
}

pub fn list_saved_channel_rooms(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
) -> Result<Vec<SavedChannelRoom>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT hub_destination_hash, room_name, added_at, last_joined,
                    desired_joined, join_key_required
             FROM channel_rooms
             WHERE identity_id = ?1 AND hub_destination_hash = ?2
             ORDER BY last_joined DESC, room_name COLLATE NOCASE",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![identity_id, hub_destination_hash], |row| {
            Ok(SavedChannelRoom {
                hub_destination_hash: row.get(0)?,
                room_name: row.get(1)?,
                added_at: row.get(2)?,
                last_joined: row.get(3)?,
                desired_joined: row.get::<_, i64>(4)? != 0,
                join_key_required: row.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// Load all remembered rooms for one identity in one query. The service-state
/// snapshot is hub-keyed, so doing one query per saved hub would make startup
/// cost grow quadratically with a user's community list.
pub fn list_saved_channel_rooms_for_identity(
    pool: &DbPool,
    identity_id: &str,
) -> Result<Vec<SavedChannelRoom>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT hub_destination_hash, room_name, added_at, last_joined,
                    desired_joined, join_key_required
             FROM channel_rooms
             WHERE identity_id = ?1
             ORDER BY hub_destination_hash, last_joined DESC,
                      room_name COLLATE NOCASE",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![identity_id], |row| {
            Ok(SavedChannelRoom {
                hub_destination_hash: row.get(0)?,
                room_name: row.get(1)?,
                added_at: row.get(2)?,
                last_joined: row.get(3)?,
                desired_joined: row.get::<_, i64>(4)? != 0,
                join_key_required: row.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// Load the local room browser in one query. Bookmarks and history have
/// intentionally independent lifetimes, so neither side is allowed to hide
/// the other.
pub fn list_channel_room_index(
    pool: &DbPool,
    identity_id: &str,
) -> Result<Vec<ChannelRoomIndexEntry>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "WITH room_index AS (
                SELECT
                    hub_destination_hash,
                    room_name,
                    last_joined,
                    NULL AS latest_recorded_at_ms,
                    1 AS saved,
                    0 AS has_history
                FROM channel_rooms
                WHERE identity_id = ?1

                UNION ALL

                SELECT
                    hub_destination_hash,
                    room_name,
                    0.0 AS last_joined,
                    MAX(recorded_at_ms) AS latest_recorded_at_ms,
                    0 AS saved,
                    1 AS has_history
                FROM channel_history
                WHERE identity_id = ?1
                GROUP BY hub_destination_hash, room_name
            ), grouped_rooms AS (
                SELECT
                    hub_destination_hash,
                    room_name,
                    MAX(last_joined) AS last_joined,
                    MAX(latest_recorded_at_ms) AS latest_recorded_at_ms,
                    MAX(saved) AS saved,
                    MAX(has_history) AS has_history
                FROM room_index
                GROUP BY hub_destination_hash, room_name
            )
            SELECT
                rooms.hub_destination_hash,
                rooms.room_name,
                rooms.last_joined,
                rooms.latest_recorded_at_ms,
                rooms.saved,
                rooms.has_history,
                NULLIF(state.topic, '')
            FROM grouped_rooms AS rooms
            LEFT JOIN channel_room_state AS state
              ON state.identity_id = ?1
             AND state.hub_destination_hash = rooms.hub_destination_hash
             AND state.room_name = rooms.room_name
            ORDER BY
                COALESCE(
                    rooms.latest_recorded_at_ms,
                    CAST(rooms.last_joined * 1000 AS INTEGER),
                    0
                ) DESC,
                rooms.hub_destination_hash,
                rooms.room_name COLLATE NOCASE",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![identity_id], |row| {
            Ok(ChannelRoomIndexEntry {
                hub_destination_hash: row.get(0)?,
                room_name: row.get(1)?,
                last_joined: row.get(2)?,
                latest_recorded_at_ms: row.get(3)?,
                saved: row.get::<_, i64>(4)? != 0,
                has_history: row.get::<_, i64>(5)? != 0,
                topic: row.get(6)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

pub fn save_channel_room(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    joined: bool,
    topic: Option<&str>,
) -> Result<(), String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let now = now_ts();
    transaction
        .execute(
            "INSERT INTO channel_rooms
            (identity_id, hub_destination_hash, room_name, added_at, last_joined)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(identity_id, hub_destination_hash, room_name) DO UPDATE SET
            last_joined = CASE
                WHEN excluded.last_joined > 0 THEN excluded.last_joined
                ELSE channel_rooms.last_joined
            END",
            params![
                identity_id,
                hub_destination_hash,
                room_name,
                now,
                if joined { now } else { 0.0 }
            ],
        )
        .map_err(|error| error.to_string())?;
    if let Some(topic) = topic {
        transaction
            .execute(
                "INSERT INTO channel_room_state (
                    identity_id, hub_destination_hash, room_name,
                    last_read_sequence, notification_level, topic, updated_at_ms
                 ) VALUES (?1, ?2, ?3, 0, 'mentions', ?4, ?5)
                 ON CONFLICT (
                    identity_id, hub_destination_hash, room_name
                 ) DO UPDATE SET
                    topic = excluded.topic,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    identity_id,
                    hub_destination_hash,
                    room_name,
                    topic,
                    now_unix_ms()
                ],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(())
}

/// Persist desired room membership independently from the last JOIN observed.
/// A failed or disconnected session can therefore retain honest user intent
/// without claiming that the hub currently considers the identity a member.
pub fn set_channel_room_desired(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    desired: bool,
) -> Result<(), String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let now = now_ts();
    conn.execute(
        "INSERT INTO channel_rooms
            (identity_id, hub_destination_hash, room_name, added_at,
             last_joined, desired_joined)
         VALUES (?1, ?2, ?3, ?4, 0, ?5)
         ON CONFLICT(identity_id, hub_destination_hash, room_name) DO UPDATE SET
            desired_joined = excluded.desired_joined",
        params![
            identity_id,
            hub_destination_hash,
            room_name,
            now,
            desired as i64
        ],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

pub fn list_channel_room_secrets_for_identity(
    pool: &DbPool,
    identity_id: &str,
) -> Result<Vec<StoredChannelRoomSecret>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT hub_destination_hash, room_name, seal_scheme, seal_version,
                    ciphertext, updated_at
             FROM channel_room_secrets
             WHERE identity_id = ?1
             ORDER BY hub_destination_hash, room_name COLLATE NOCASE",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![identity_id], |row| {
            Ok(StoredChannelRoomSecret {
                hub_destination_hash: row.get(0)?,
                room_name: row.get(1)?,
                seal_scheme: row.get(2)?,
                seal_version: row.get(3)?,
                ciphertext: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// Atomically store identity-sealed ciphertext and the non-secret requirement
/// hint. Callers must do this only after authenticated JOIN confirmation.
pub fn save_channel_room_secret(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    seal_scheme: &str,
    seal_version: u32,
    ciphertext: &[u8],
) -> Result<(), String> {
    if seal_scheme.is_empty() || seal_version == 0 || ciphertext.is_empty() {
        return Err("invalid sealed channel room secret".into());
    }
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let now = now_ts();
    let changed = transaction
        .execute(
            "UPDATE channel_rooms SET join_key_required = 1
             WHERE identity_id = ?1 AND hub_destination_hash = ?2 AND room_name = ?3",
            params![identity_id, hub_destination_hash, room_name],
        )
        .map_err(|error| error.to_string())?;
    if changed != 1 {
        return Err("channel room does not exist".into());
    }
    transaction
        .execute(
            "INSERT INTO channel_room_secrets
                (identity_id, hub_destination_hash, room_name, seal_scheme,
                 seal_version, ciphertext, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(identity_id, hub_destination_hash, room_name) DO UPDATE SET
                seal_scheme = excluded.seal_scheme,
                seal_version = excluded.seal_version,
                ciphertext = excluded.ciphertext,
                updated_at = excluded.updated_at",
            params![
                identity_id,
                hub_destination_hash,
                room_name,
                seal_scheme,
                i64::from(seal_version),
                ciphertext,
                now
            ],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())
}

/// Persist one-way knowledge that this room requires a join key. This never
/// modifies recoverable ciphertext: a mistyped replacement must not destroy a
/// previously confirmed key.
pub fn mark_channel_room_key_required(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
) -> Result<(), String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let changed = conn
        .execute(
            "UPDATE channel_rooms SET join_key_required = 1
             WHERE identity_id = ?1 AND hub_destination_hash = ?2 AND room_name = ?3",
            params![identity_id, hub_destination_hash, room_name],
        )
        .map_err(|error| error.to_string())?;
    if changed == 1 {
        Ok(())
    } else {
        Err("channel room does not exist".into())
    }
}

/// Forget recoverable ciphertext while preserving whether reconnect must wait
/// for a replacement key. Rejection/corruption uses `required = true`.
pub fn remove_channel_room_secret(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
    required: bool,
) -> Result<bool, String> {
    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let removed = transaction
        .execute(
            "DELETE FROM channel_room_secrets
             WHERE identity_id = ?1 AND hub_destination_hash = ?2 AND room_name = ?3",
            params![identity_id, hub_destination_hash, room_name],
        )
        .map_err(|error| error.to_string())?
        > 0;
    transaction
        .execute(
            "UPDATE channel_rooms SET join_key_required = ?1
             WHERE identity_id = ?2 AND hub_destination_hash = ?3 AND room_name = ?4",
            params![
                required as i64,
                identity_id,
                hub_destination_hash,
                room_name
            ],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(removed)
}

pub fn remove_channel_room(
    pool: &DbPool,
    identity_id: &str,
    hub_destination_hash: &str,
    room_name: &str,
) -> Result<bool, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    conn.execute(
        "DELETE FROM channel_rooms
         WHERE identity_id = ?1 AND hub_destination_hash = ?2 AND room_name = ?3",
        params![identity_id, hub_destination_hash, room_name],
    )
    .map(|changed| changed > 0)
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod channel_history_tests {
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    const IDENTITY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const IDENTITY_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HUB_A: &str = "11111111111111111111111111111111";
    const HUB_B: &str = "22222222222222222222222222222222";

    fn test_pool() -> DbPool {
        let manager = SqliteConnectionManager::memory()
            .with_init(|connection| connection.execute_batch("PRAGMA foreign_keys=ON;"));
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        save_identity(&pool, IDENTITY_A, "", "A", "A");
        save_identity(&pool, IDENTITY_B, "", "B", "B");
        pool
    }

    fn event(hub: &str, room: &str, id: &str) -> NewChannelHistoryEvent {
        NewChannelHistoryEvent {
            hub_destination_hash: hub.into(),
            room_name: room.into(),
            event_id: id.into(),
            kind: ChannelHistoryKind::Message,
            timestamp_ms: 1_700_000_000_000,
            source_hash: Some(IDENTITY_B.into()),
            nickname: Some("Field Rat".into()),
            text: format!("message {id}"),
            ours: false,
            mentioned: false,
        }
    }

    fn ids(page: &ChannelHistoryPage) -> Vec<&str> {
        page.items
            .iter()
            .map(|item| item.event_id.as_str())
            .collect()
    }

    fn estimated_payload_bytes(identity_id: &str, event: &NewChannelHistoryEvent) -> usize {
        128 + identity_id.len()
            + event.hub_destination_hash.len()
            + event.room_name.len()
            + event.event_id.len()
            + event.kind.stored().len()
            + event.source_hash.as_deref().map_or(0, str::len)
            + event.nickname.as_deref().map_or(0, str::len)
            + event.text.len()
    }

    #[test]
    fn history_is_deduplicated_identity_scoped_and_cursor_paginated() {
        let pool = test_pool();
        save_channel_hub(&pool, IDENTITY_A, HUB_A, "Relay", "A", false).unwrap();
        save_channel_room(
            &pool,
            IDENTITY_A,
            HUB_A,
            "general",
            false,
            Some("General discussion"),
        )
        .unwrap();

        let events: Vec<_> = (1..=5)
            .map(|index| event(HUB_A, "general", &format!("event-{index}")))
            .collect();
        let recorded_at_ms = now_unix_ms();
        let outcome = append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &events,
            recorded_at_ms,
            CHANNEL_HISTORY_RETENTION,
        )
        .unwrap();
        assert_eq!(outcome.inserted, 5);
        assert_eq!(outcome.duplicates, 0);
        assert_eq!(outcome.pruned, 0);
        assert!(outcome.latest_sequence.is_some());

        let duplicate = event(HUB_A, "general", "event-3");
        let outcome = append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &[duplicate],
            recorded_at_ms.saturating_add(1),
            CHANNEL_HISTORY_RETENTION,
        )
        .unwrap();
        assert_eq!(outcome.inserted, 0);
        assert_eq!(outcome.duplicates, 1);

        let newest = list_channel_history(&pool, IDENTITY_A, HUB_A, "general", None, 2).unwrap();
        assert_eq!(ids(&newest), vec!["event-4", "event-5"]);
        assert!(newest.has_more);
        assert_eq!(
            newest.next_after.as_deref(),
            newest.items.last().map(|item| item.sequence.as_str())
        );
        let cursor = newest.next_before.as_deref().unwrap();
        assert!(cursor.bytes().all(|byte| byte.is_ascii_digit()));

        let middle =
            list_channel_history(&pool, IDENTITY_A, HUB_A, "general", Some(cursor), 2).unwrap();
        assert_eq!(ids(&middle), vec!["event-2", "event-3"]);
        assert!(middle.has_more);
        let oldest = list_channel_history(
            &pool,
            IDENTITY_A,
            HUB_A,
            "general",
            middle.next_before.as_deref(),
            2,
        )
        .unwrap();
        assert_eq!(ids(&oldest), vec!["event-1"]);
        assert!(!oldest.has_more);
        assert!(oldest.next_before.is_none());

        let forward =
            list_channel_history_after(&pool, IDENTITY_A, HUB_A, "general", "0", 2).unwrap();
        assert_eq!(ids(&forward), vec!["event-1", "event-2"]);
        assert!(forward.has_more);
        assert!(forward.next_before.is_none());
        let forward_cursor = forward.next_after.as_deref().unwrap();
        let forward =
            list_channel_history_after(&pool, IDENTITY_A, HUB_A, "general", forward_cursor, 2)
                .unwrap();
        assert_eq!(ids(&forward), vec!["event-3", "event-4"]);
        assert!(forward.has_more);
        let forward = list_channel_history_after(
            &pool,
            IDENTITY_A,
            HUB_A,
            "general",
            forward.next_after.as_deref().unwrap(),
            2,
        )
        .unwrap();
        assert_eq!(ids(&forward), vec!["event-5"]);
        assert!(!forward.has_more);

        // The same event id is independent across identities, hubs, and rooms.
        append_channel_history_events(&pool, IDENTITY_B, &[event(HUB_A, "general", "event-1")])
            .unwrap();
        append_channel_history_events(&pool, IDENTITY_A, &[event(HUB_B, "general", "event-1")])
            .unwrap();
        assert_eq!(
            list_channel_history(&pool, IDENTITY_B, HUB_A, "general", None, 10)
                .unwrap()
                .items
                .len(),
            1
        );
        assert_eq!(
            list_channel_history(&pool, IDENTITY_A, HUB_B, "general", None, 10)
                .unwrap()
                .items
                .len(),
            1
        );

        // History is user data in its own right, not a child of a bookmark.
        let indexed = list_channel_room_index(&pool, IDENTITY_A)
            .unwrap()
            .into_iter()
            .find(|entry| entry.hub_destination_hash == HUB_A && entry.room_name == "general")
            .expect("saved history room is indexed");
        assert!(indexed.saved);
        assert!(indexed.has_history);
        assert_eq!(indexed.topic.as_deref(), Some("General discussion"));
        assert!(remove_channel_hub(&pool, IDENTITY_A, HUB_A).unwrap());
        assert_eq!(
            list_channel_history(&pool, IDENTITY_A, HUB_A, "general", None, 10)
                .unwrap()
                .items
                .len(),
            5
        );
        let index = list_channel_room_index(&pool, IDENTITY_A).unwrap();
        let retained = index
            .iter()
            .find(|entry| entry.hub_destination_hash == HUB_A && entry.room_name == "general")
            .expect("forgotten bookmark history remains discoverable");
        assert!(!retained.saved);
        assert!(retained.has_history);
        assert_eq!(retained.topic.as_deref(), Some("General discussion"));
        assert_eq!(
            retained.latest_recorded_at_ms,
            Some(u64::try_from(recorded_at_ms).unwrap())
        );
    }

    #[test]
    fn participant_summaries_are_room_scoped_durable_and_not_presence_claims() {
        let pool = test_pool();
        let mut identified_join = event(HUB_A, "general", "identified-join");
        identified_join.kind = ChannelHistoryKind::Join;
        identified_join.nickname = Some("Ada".into());

        let mut nickname_join = event(HUB_A, "general", "nickname-join");
        nickname_join.kind = ChannelHistoryKind::Join;
        nickname_join.source_hash = None;
        nickname_join.nickname = Some("Guest".into());

        let mut nickname_part = event(HUB_A, "general", "nickname-part");
        nickname_part.kind = ChannelHistoryKind::Part;
        nickname_part.source_hash = None;
        nickname_part.nickname = Some("Guest".into());

        let mut identified_part = event(HUB_A, "general", "identified-part");
        identified_part.kind = ChannelHistoryKind::Part;
        identified_part.nickname = Some("Ada renamed".into());

        let mut ours = event(HUB_A, "general", "ours");
        ours.source_hash = Some(IDENTITY_A.into());
        ours.nickname = Some("A".into());
        ours.ours = true;

        let mut notice = event(HUB_A, "general", "notice");
        notice.kind = ChannelHistoryKind::Notice;
        notice.nickname = Some("Relay".into());

        append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &[
                identified_join,
                nickname_join,
                nickname_part,
                identified_part,
                ours,
                notice,
            ],
            1_700_000_123_456,
            CHANNEL_HISTORY_RETENTION,
        )
        .unwrap();
        append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &[event(HUB_A, "other", "other-room")],
            1_700_000_123_456,
            CHANNEL_HISTORY_RETENTION,
        )
        .unwrap();

        let page =
            list_channel_participants_at(&pool, IDENTITY_A, HUB_A, "general", 1_700_000_123_456)
                .unwrap();
        assert_eq!(page.omitted_count, 0);
        let participants = page.participants;
        assert_eq!(participants.len(), 2);
        assert_eq!(participants[0].identity_hash.as_deref(), Some(IDENTITY_B));
        assert_eq!(participants[0].nickname.as_deref(), Some("Ada renamed"));
        assert_eq!(participants[0].last_seen_at_ms, 1_700_000_123_456);
        assert_eq!(participants[1].identity_hash, None);
        assert_eq!(participants[1].nickname.as_deref(), Some("Guest"));
        assert!(participants.iter().all(|participant| {
            participant.nickname.as_deref() != Some("A")
                && participant.nickname.as_deref() != Some("Relay")
        }));

        let crowd = (0..=CHANNEL_PARTICIPANT_MAX_RESULTS)
            .map(|index| {
                let mut participant = event(HUB_A, "crowd", &format!("crowd-{index}"));
                participant.source_hash = None;
                participant.nickname = Some(format!("Guest {index}"));
                participant
            })
            .collect::<Vec<_>>();
        append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &crowd,
            1_700_000_123_457,
            CHANNEL_HISTORY_RETENTION,
        )
        .unwrap();
        let crowd_page =
            list_channel_participants_at(&pool, IDENTITY_A, HUB_A, "crowd", 1_700_000_123_457)
                .unwrap();
        assert_eq!(
            crowd_page.participants.len(),
            CHANNEL_PARTICIPANT_MAX_RESULTS
        );
        assert_eq!(crowd_page.omitted_count, 1);
        assert_eq!(
            crowd_page.participants[0].nickname.as_deref(),
            Some("Guest 200")
        );
    }

    #[test]
    fn roster_observations_preserve_identified_participants_without_transcript_rows() {
        let pool = test_pool();
        let observation = NewChannelParticipantObservation {
            hub_destination_hash: HUB_A.into(),
            room_name: "quiet".into(),
            identity_hash: IDENTITY_B.into(),
            nickname: Some("Ada".into()),
        };
        assert_eq!(
            remember_channel_participants_at(
                &pool,
                IDENTITY_A,
                std::slice::from_ref(&observation),
                2_000,
            )
            .unwrap(),
            1
        );
        assert!(
            list_channel_history(&pool, IDENTITY_A, HUB_A, "quiet", None, 10)
                .unwrap()
                .items
                .is_empty()
        );

        // An older identity-only observation must not erase a nickname that
        // was already associated with the canonical identity.
        let mut identity_only = observation.clone();
        identity_only.nickname = None;
        remember_channel_participants_at(&pool, IDENTITY_A, &[identity_only], 1_000).unwrap();
        let page = list_channel_participants_at(&pool, IDENTITY_A, HUB_A, "quiet", 3_000).unwrap();
        assert_eq!(page.participants.len(), 1);
        assert_eq!(
            page.participants[0].identity_hash.as_deref(),
            Some(IDENTITY_B)
        );
        assert_eq!(page.participants[0].nickname.as_deref(), Some("Ada"));
        assert_eq!(page.participants[0].last_seen_at_ms, 2_000);

        // The durable projection keeps a bounded channel-only tail while a
        // peer still known elsewhere is exempt from that transient allowance.
        assert_eq!(
            touch_identity_activity_for_service(
                &pool,
                IDENTITY_A,
                &[(
                    "dddddddddddddddddddddddddddddddd".into(),
                    3.0,
                    Some("Ada".into()),
                    None,
                )],
                Some(IDENTITY_B),
                PEER_SERVICE_LXMF_DELIVERY,
            ),
            1
        );
        let known_peer = NewChannelParticipantObservation {
            hub_destination_hash: HUB_A.into(),
            room_name: "observed-crowd".into(),
            identity_hash: IDENTITY_B.into(),
            nickname: Some("Ada".into()),
        };
        remember_channel_participants_at(&pool, IDENTITY_A, &[known_peer], 2_500).unwrap();
        let crowd = (0..=CHANNEL_PARTICIPANT_MAX_RESULTS)
            .map(|index| NewChannelParticipantObservation {
                hub_destination_hash: HUB_A.into(),
                room_name: "observed-crowd".into(),
                identity_hash: format!("{index:032x}"),
                nickname: Some(format!("Peer {index}")),
            })
            .collect::<Vec<_>>();
        remember_channel_participants_at(&pool, IDENTITY_A, &crowd, 3_000).unwrap();
        let retained: i64 = pool
            .get()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM channel_participant_observations
                 WHERE identity_id = ?1
                   AND hub_destination_hash = ?2
                   AND room_name = 'observed-crowd'",
                params![IDENTITY_A, HUB_A],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            retained,
            i64::try_from(CHANNEL_PARTICIPANT_MAX_TRANSIENT_PER_ROOM + 1).unwrap()
        );

        assert_eq!(
            clear_channel_room_history(&pool, IDENTITY_A, HUB_A, "quiet").unwrap(),
            0
        );
        assert!(
            list_channel_participants_at(&pool, IDENTITY_A, HUB_A, "quiet", 3_000)
                .unwrap()
                .participants
                .is_empty()
        );
    }

    #[test]
    fn participant_summaries_follow_the_known_identity_retention_setting() {
        let pool = test_pool();
        let day_ms = MILLIS_PER_DAY;
        let observed_at_ms = 20 * day_ms;
        let query_at_ms = observed_at_ms + 2 * day_ms;
        let mut historical = event(HUB_A, "retention", "historical-peer");
        historical.nickname = Some("Ada".into());
        append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &[historical],
            observed_at_ms,
            CHANNEL_HISTORY_RETENTION,
        )
        .unwrap();
        let roster_only = NewChannelParticipantObservation {
            hub_destination_hash: HUB_A.into(),
            room_name: "retention".into(),
            identity_hash: "cccccccccccccccccccccccccccccccc".into(),
            nickname: Some("Grace".into()),
        };
        remember_channel_participants_at(&pool, IDENTITY_A, &[roster_only], observed_at_ms)
            .unwrap();

        assert!(
            list_channel_participants_at(&pool, IDENTITY_A, HUB_A, "retention", query_at_ms,)
                .unwrap()
                .participants
                .is_empty(),
            "the default 1-day known-identity lifetime also bounds Seen here"
        );

        assert_eq!(
            touch_identity_activity_for_service(
                &pool,
                IDENTITY_A,
                &[(
                    "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".into(),
                    query_at_ms as f64 / 1_000.0,
                    Some("Ada".into()),
                    None,
                )],
                Some(IDENTITY_B),
                PEER_SERVICE_LXMF_DELIVERY,
            ),
            1
        );
        let protected =
            list_channel_participants_at(&pool, IDENTITY_A, HUB_A, "retention", query_at_ms)
                .unwrap();
        assert_eq!(protected.participants.len(), 1);
        assert_eq!(
            protected.participants[0].identity_hash.as_deref(),
            Some(IDENTITY_B),
            "a peer still known elsewhere keeps its channel association"
        );

        set_setting(&pool, "known_identities_prune_days", "0");
        assert_eq!(
            list_channel_participants_at(&pool, IDENTITY_A, HUB_A, "retention", query_at_ms,)
                .unwrap()
                .participants
                .len(),
            2,
            "disabling identity-age pruning still leaves the per-room cap in force"
        );
    }

    #[test]
    fn unread_mentions_are_sequence_scoped_monotonic_and_policy_aware() {
        let pool = test_pool();
        let plain = event(HUB_A, "general", "plain");
        let mut mention = event(HUB_A, "general", "mention");
        mention.kind = ChannelHistoryKind::Action;
        mention.text = "@A checks the signal".into();
        mention.mentioned = true;
        let mut notice = event(HUB_A, "general", "notice");
        notice.kind = ChannelHistoryKind::Notice;
        let mut presence = event(HUB_A, "general", "join");
        presence.kind = ChannelHistoryKind::Join;
        let mut ours = event(HUB_A, "general", "ours");
        ours.ours = true;
        ours.source_hash = Some(IDENTITY_A.into());

        let outcome = append_channel_history_events(
            &pool,
            IDENTITY_A,
            &[plain, mention, notice, presence, ours],
        )
        .unwrap();
        assert_eq!(outcome.inserted, 5);
        assert_eq!(
            outcome
                .inserted_events
                .iter()
                .map(|inserted| inserted.batch_index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4]
        );

        let summary = get_channel_unread_summary(&pool, IDENTITY_A).unwrap();
        assert_eq!(summary.unread_total, 3);
        assert_eq!(summary.mention_total, 1);
        assert_eq!(
            summary.attention_total, 1,
            "the default mentions policy should not nag for every room message"
        );
        assert_eq!(summary.rooms.len(), 1);
        assert_eq!(
            summary.rooms[0].notification_level,
            ChannelRoomNotificationLevel::Mentions
        );

        let state = set_channel_room_notification_level(
            &pool,
            IDENTITY_A,
            HUB_A,
            "general",
            ChannelRoomNotificationLevel::All,
        )
        .unwrap();
        assert_eq!(state.last_read_sequence, "0");
        assert_eq!(
            get_channel_unread_summary(&pool, IDENTITY_A)
                .unwrap()
                .attention_total,
            3
        );

        let page = list_channel_history(&pool, IDENTITY_A, HUB_A, "general", None, 10).unwrap();
        let mention_sequence = page
            .items
            .iter()
            .find(|item| item.event_id == "mention")
            .unwrap()
            .sequence
            .clone();
        let state =
            mark_channel_room_read(&pool, IDENTITY_A, HUB_A, "general", &mention_sequence).unwrap();
        assert_eq!(state.last_read_sequence, mention_sequence);
        assert_eq!(
            state.notification_level,
            ChannelRoomNotificationLevel::All,
            "advancing read state must preserve delivery policy"
        );
        let summary = get_channel_unread_summary(&pool, IDENTITY_A).unwrap();
        assert_eq!(summary.unread_total, 1);
        assert_eq!(summary.mention_total, 0);

        let wrong_room = mark_channel_room_read(
            &pool,
            IDENTITY_A,
            HUB_A,
            "other",
            &page.items.last().unwrap().sequence,
        );
        assert!(
            wrong_room.is_err(),
            "a global sequence from another room must never mark this room read"
        );

        let tail = page.items.last().unwrap().sequence.clone();
        mark_channel_room_read(&pool, IDENTITY_A, HUB_A, "general", &tail).unwrap();
        let regressed = mark_channel_room_read(&pool, IDENTITY_A, HUB_A, "general", "1").unwrap();
        assert_eq!(
            regressed.last_read_sequence, tail,
            "read cursors are monotonic"
        );
        let cleared = get_channel_unread_summary(&pool, IDENTITY_A).unwrap();
        assert_eq!(cleared.unread_total, 0);
        assert_eq!(cleared.rooms.len(), 1);
        assert_eq!(
            cleared.rooms[0].notification_level,
            ChannelRoomNotificationLevel::All,
            "zero-unread rooms remain addressable for notification controls"
        );

        set_channel_room_notification_level(
            &pool,
            IDENTITY_A,
            HUB_A,
            "general",
            ChannelRoomNotificationLevel::Mute,
        )
        .unwrap();
        let mut later = event(HUB_A, "general", "later");
        later.mentioned = true;
        append_channel_history_events(&pool, IDENTITY_A, &[later]).unwrap();
        let summary = get_channel_unread_summary(&pool, IDENTITY_A).unwrap();
        assert_eq!(summary.unread_total, 1);
        assert_eq!(summary.mention_total, 1);
        assert_eq!(summary.attention_total, 0);
    }

    #[test]
    fn retention_uses_local_time_and_bounds_rooms_and_identities() {
        let pool = test_pool();
        let retention = ChannelHistoryRetentionPolicy {
            max_age_ms: 100,
            max_events_per_room: 3,
            max_events_per_identity: 5,
            max_events_global: 100,
            max_payload_bytes_per_room: 1_000_000,
            max_payload_bytes_per_identity: 1_000_000,
            max_payload_bytes_global: 1_000_000,
        };
        let alpha: Vec<_> = (1..=4)
            .map(|index| event(HUB_A, "alpha", &format!("a-{index}")))
            .collect();
        let outcome =
            append_channel_history_events_at(&pool, IDENTITY_A, &alpha, 1_000, retention).unwrap();
        assert_eq!(outcome.inserted, 4);
        assert_eq!(outcome.pruned, 1);
        assert_eq!(
            ids(&list_channel_history(&pool, IDENTITY_A, HUB_A, "alpha", None, 10).unwrap()),
            vec!["a-2", "a-3", "a-4"]
        );

        let beta: Vec<_> = (1..=3)
            .map(|index| event(HUB_A, "beta", &format!("b-{index}")))
            .collect();
        let outcome =
            append_channel_history_events_at(&pool, IDENTITY_A, &beta, 1_010, retention).unwrap();
        assert_eq!(outcome.pruned, 1, "identity ceiling removes the oldest row");
        assert_eq!(
            ids(&list_channel_history(&pool, IDENTITY_A, HUB_A, "alpha", None, 10).unwrap()),
            vec!["a-3", "a-4"]
        );
        assert_eq!(
            ids(&list_channel_history(&pool, IDENTITY_A, HUB_A, "beta", None, 10).unwrap()),
            vec!["b-1", "b-2", "b-3"]
        );

        // A forged remote timestamp cannot extend retention. Advancing only
        // the local recording clock expires all five prior rows.
        let mut fresh = event(HUB_A, "gamma", "fresh");
        fresh.timestamp_ms = 1;
        let outcome =
            append_channel_history_events_at(&pool, IDENTITY_A, &[fresh], 1_111, retention)
                .unwrap();
        assert_eq!(outcome.pruned, 5);
        assert_eq!(
            ids(&list_channel_history(&pool, IDENTITY_A, HUB_A, "gamma", None, 10).unwrap()),
            vec!["fresh"]
        );
    }

    #[test]
    fn retention_bounds_estimated_payload_per_room_identity_and_install() {
        let pool = test_pool();
        let first = event(HUB_A, "alpha", "same-1");
        let second = event(HUB_A, "alpha", "same-2");
        let one_event_bytes = estimated_payload_bytes(IDENTITY_A, &first);
        assert_eq!(
            one_event_bytes,
            estimated_payload_bytes(IDENTITY_A, &second)
        );
        let room_policy = ChannelHistoryRetentionPolicy {
            max_age_ms: 10_000,
            max_events_per_room: 100,
            max_events_per_identity: 100,
            max_events_global: 100,
            max_payload_bytes_per_room: one_event_bytes,
            max_payload_bytes_per_identity: 1_000_000,
            max_payload_bytes_global: 1_000_000,
        };
        let outcome = append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &[first, second],
            1_000,
            room_policy,
        )
        .unwrap();
        assert_eq!(outcome.pruned, 1);
        assert_eq!(
            ids(&list_channel_history(&pool, IDENTITY_A, HUB_A, "alpha", None, 10).unwrap()),
            vec!["same-2"]
        );

        clear_channel_history_for_identity(&pool, IDENTITY_A).unwrap();
        let alpha = event(HUB_A, "alpha", "one-a");
        let beta = event(HUB_A, "bravo", "one-b");
        let identity_budget = estimated_payload_bytes(IDENTITY_A, &alpha)
            .max(estimated_payload_bytes(IDENTITY_A, &beta));
        let identity_policy = ChannelHistoryRetentionPolicy {
            max_payload_bytes_per_room: 1_000_000,
            max_payload_bytes_per_identity: identity_budget,
            ..room_policy
        };
        let outcome = append_channel_history_events_at(
            &pool,
            IDENTITY_A,
            &[alpha, beta],
            1_100,
            identity_policy,
        )
        .unwrap();
        assert_eq!(outcome.pruned, 1);
        assert!(
            list_channel_history(&pool, IDENTITY_A, HUB_A, "alpha", None, 10)
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(
            ids(&list_channel_history(&pool, IDENTITY_A, HUB_A, "bravo", None, 10).unwrap()),
            vec!["one-b"]
        );

        clear_channel_history_for_identity(&pool, IDENTITY_A).unwrap();
        let old = event(HUB_A, "global", "old-one");
        let new = event(HUB_A, "global", "new-one");
        let global_budget = estimated_payload_bytes(IDENTITY_A, &old)
            .max(estimated_payload_bytes(IDENTITY_B, &new));
        let global_policy = ChannelHistoryRetentionPolicy {
            max_payload_bytes_per_identity: 1_000_000,
            max_payload_bytes_global: global_budget,
            ..identity_policy
        };
        append_channel_history_events_at(&pool, IDENTITY_A, &[old], 1_200, global_policy).unwrap();
        let outcome =
            append_channel_history_events_at(&pool, IDENTITY_B, &[new], 1_201, global_policy)
                .unwrap();
        assert_eq!(outcome.pruned, 1);
        assert!(
            list_channel_history(&pool, IDENTITY_A, HUB_A, "global", None, 10)
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(
            ids(&list_channel_history(&pool, IDENTITY_B, HUB_A, "global", None, 10).unwrap()),
            vec!["new-one"]
        );
    }

    #[test]
    fn explicit_clear_is_scoped_and_identity_delete_cascades() {
        let pool = test_pool();
        append_channel_history_events(
            &pool,
            IDENTITY_A,
            &[
                event(HUB_A, "general", "a-general"),
                event(HUB_A, "other", "a-other"),
            ],
        )
        .unwrap();
        append_channel_history_events(&pool, IDENTITY_B, &[event(HUB_A, "general", "b-general")])
            .unwrap();

        assert_eq!(
            clear_channel_room_history(&pool, IDENTITY_A, HUB_A, "general").unwrap(),
            1
        );
        assert!(
            list_channel_history(&pool, IDENTITY_A, HUB_A, "general", None, 10)
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(
            list_channel_history(&pool, IDENTITY_A, HUB_A, "other", None, 10)
                .unwrap()
                .items
                .len(),
            1
        );
        assert_eq!(
            list_channel_history(&pool, IDENTITY_B, HUB_A, "general", None, 10)
                .unwrap()
                .items
                .len(),
            1
        );

        delete_identity(&pool, IDENTITY_A, true).unwrap();
        let remaining: i64 = pool
            .get()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM channel_history WHERE identity_id = ?1",
                params![IDENTITY_A],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        let remaining_usage: i64 = pool
            .get()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM channel_history_room_usage WHERE identity_id = ?1",
                params![IDENTITY_A],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_usage, 0);
    }

    #[test]
    fn history_rejects_ambiguous_cursors_and_unbounded_inputs() {
        let pool = test_pool();
        let valid = event(HUB_A, "general", "secret-event");
        assert!(!format!("{valid:?}").contains("message secret-event"));
        append_channel_history_events(&pool, IDENTITY_A, &[valid]).unwrap();

        for cursor in ["", "0", "01", "-1", "abc", "9223372036854775808"] {
            assert!(
                list_channel_history(&pool, IDENTITY_A, HUB_A, "general", Some(cursor), 10)
                    .is_err(),
                "cursor `{cursor}` must be rejected"
            );
        }
        assert!(list_channel_history(&pool, IDENTITY_A, HUB_A, "general", None, 0).is_err());
        for cursor in ["", "00", "01", "-1", "abc", "9223372036854775808"] {
            assert!(
                list_channel_history_after(&pool, IDENTITY_A, HUB_A, "general", cursor, 10)
                    .is_err(),
                "forward cursor `{cursor}` must be rejected"
            );
        }
        assert!(
            list_channel_history(
                &pool,
                IDENTITY_A,
                HUB_A,
                "general",
                None,
                CHANNEL_HISTORY_MAX_PAGE_SIZE + 1
            )
            .is_err()
        );

        let mut invalid = event(HUB_A, "General", "bad-room");
        assert!(append_channel_history_events(&pool, IDENTITY_A, &[invalid.clone()]).is_err());
        invalid.room_name = "general".into();
        invalid.hub_destination_hash = "ABCDEFABCDEFABCDEFABCDEFABCDEFAB".into();
        assert!(append_channel_history_events(&pool, IDENTITY_A, &[invalid]).is_err());

        let oversized = vec![event(HUB_A, "general", "same"); CHANNEL_HISTORY_MAX_APPEND_BATCH + 1];
        assert!(append_channel_history_events(&pool, IDENTITY_A, &oversized).is_err());
    }
}

#[cfg(test)]
mod channel_bookmark_tests {
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    fn test_pool() -> DbPool {
        let manager = SqliteConnectionManager::memory()
            .with_init(|connection| connection.execute_batch("PRAGMA foreign_keys=ON;"));
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    #[test]
    fn hubs_and_rooms_are_identity_scoped_and_hub_delete_cascades() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        save_identity(&pool, "identity-b", "lxmf-b", "B", "B");

        save_channel_hub(
            &pool,
            "identity-a",
            "00112233445566778899aabbccddeeff",
            "Mountain relay",
            "Field Rat",
            false,
        )
        .unwrap();
        save_channel_room(
            &pool,
            "identity-a",
            "00112233445566778899aabbccddeeff",
            "field team",
            true,
            None,
        )
        .unwrap();

        let hubs = list_saved_channel_hubs(&pool, "identity-a").unwrap();
        assert_eq!(hubs.len(), 1);
        assert_eq!(hubs[0].label, "Mountain relay");
        assert!(
            list_saved_channel_hubs(&pool, "identity-b")
                .unwrap()
                .is_empty()
        );
        let rooms =
            list_saved_channel_rooms(&pool, "identity-a", "00112233445566778899aabbccddeeff")
                .unwrap();
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].room_name, "field team");
        assert!(rooms[0].last_joined > 0.0);

        assert!(
            remove_channel_hub(&pool, "identity-a", "00112233445566778899aabbccddeeff").unwrap()
        );
        assert!(
            list_saved_channel_rooms(&pool, "identity-a", "00112233445566778899aabbccddeeff")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn desired_channel_state_is_single_hub_scoped_and_independent_of_recency() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        save_identity(&pool, "identity-b", "lxmf-b", "B", "B");

        set_channel_hub_desired(&pool, "identity-a", "aa", "alpha", true).unwrap();
        set_channel_room_desired(&pool, "identity-a", "aa", "general", true).unwrap();
        set_channel_room_desired(&pool, "identity-a", "aa", "quiet", false).unwrap();

        let hubs = list_saved_channel_hubs(&pool, "identity-a").unwrap();
        assert_eq!(hubs.len(), 1);
        assert!(hubs[0].desired_connected);
        let rooms = list_saved_channel_rooms_for_identity(&pool, "identity-a").unwrap();
        assert_eq!(rooms.len(), 2);
        assert!(
            rooms
                .iter()
                .find(|room| room.room_name == "general")
                .unwrap()
                .desired_joined
        );
        assert!(
            !rooms
                .iter()
                .find(|room| room.room_name == "quiet")
                .unwrap()
                .desired_joined
        );

        // Selecting another hub atomically replaces the one scheduler winner
        // but retains the first hub and its room intent for a later switch.
        set_channel_hub_desired(&pool, "identity-a", "bb", "bravo", true).unwrap();
        let hubs = list_saved_channel_hubs(&pool, "identity-a").unwrap();
        assert_eq!(hubs.iter().filter(|hub| hub.desired_connected).count(), 1);
        assert!(
            hubs.iter()
                .find(|hub| hub.destination_hash == "bb")
                .unwrap()
                .desired_connected
        );
        assert!(
            !hubs
                .iter()
                .find(|hub| hub.destination_hash == "aa")
                .unwrap()
                .desired_connected
        );
        assert!(
            list_saved_channel_rooms(&pool, "identity-a", "aa")
                .unwrap()
                .iter()
                .any(|room| room.room_name == "general" && room.desired_joined)
        );

        // Updating recency and labels is orthogonal to scheduler intent.
        save_channel_hub(&pool, "identity-a", "bb", "Relay B", "bravo", true).unwrap();
        save_channel_room(&pool, "identity-a", "bb", "ops", true, None).unwrap();
        assert!(
            list_saved_channel_hubs(&pool, "identity-a")
                .unwrap()
                .iter()
                .find(|hub| hub.destination_hash == "bb")
                .unwrap()
                .desired_connected
        );
        assert!(
            !list_saved_channel_rooms(&pool, "identity-a", "bb")
                .unwrap()
                .iter()
                .find(|room| room.room_name == "ops")
                .unwrap()
                .desired_joined
        );

        set_channel_hub_desired(&pool, "identity-b", "cc", "charlie", true).unwrap();
        assert!(
            list_saved_channel_hubs(&pool, "identity-b").unwrap()[0].desired_connected,
            "the one-hub budget is identity-scoped"
        );
    }

    #[test]
    fn sealed_room_secrets_are_identity_scoped_redacted_and_forgettable() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        save_identity(&pool, "identity-b", "lxmf-b", "B", "B");
        set_channel_hub_desired(&pool, "identity-a", "aa", "alpha", true).unwrap();
        set_channel_room_desired(&pool, "identity-a", "aa", "general", true).unwrap();
        set_channel_hub_desired(&pool, "identity-b", "bb", "bravo", true).unwrap();
        set_channel_room_desired(&pool, "identity-b", "bb", "general", true).unwrap();

        let ciphertext = b"opaque-ciphertext-that-debug-must-hide";
        save_channel_room_secret(
            &pool,
            "identity-a",
            "aa",
            "general",
            "rns_identity",
            1,
            ciphertext,
        )
        .unwrap();

        let secrets = list_channel_room_secrets_for_identity(&pool, "identity-a").unwrap();
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].ciphertext, ciphertext);
        assert_eq!(secrets[0].seal_scheme, "rns_identity");
        assert_eq!(secrets[0].seal_version, 1);
        let debug = format!("{:?}", secrets[0]);
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("opaque-ciphertext"));
        assert!(
            list_channel_room_secrets_for_identity(&pool, "identity-b")
                .unwrap()
                .is_empty()
        );
        assert!(list_saved_channel_rooms(&pool, "identity-a", "aa").unwrap()[0].join_key_required);
        mark_channel_room_key_required(&pool, "identity-a", "aa", "general").unwrap();
        assert_eq!(
            list_channel_room_secrets_for_identity(&pool, "identity-a").unwrap()[0].ciphertext,
            ciphertext,
            "learning that a key is required must not erase confirmed ciphertext"
        );

        set_channel_room_desired(&pool, "identity-a", "aa", "invited", true).unwrap();
        mark_channel_room_key_required(&pool, "identity-a", "aa", "invited").unwrap();
        let invited = list_saved_channel_rooms(&pool, "identity-a", "aa")
            .unwrap()
            .into_iter()
            .find(|room| room.room_name == "invited")
            .unwrap();
        assert!(invited.join_key_required);
        assert_eq!(
            list_channel_room_secrets_for_identity(&pool, "identity-a")
                .unwrap()
                .len(),
            1,
            "key-required knowledge does not invent recoverable key material"
        );

        assert!(remove_channel_room_secret(&pool, "identity-a", "aa", "general", true).unwrap());
        assert!(
            list_channel_room_secrets_for_identity(&pool, "identity-a")
                .unwrap()
                .is_empty()
        );
        let room = &list_saved_channel_rooms(&pool, "identity-a", "aa").unwrap()[0];
        assert!(
            room.desired_joined,
            "forgetting a key preserves room desire"
        );
        assert!(
            room.join_key_required,
            "a rejected key must block keyless reconnect"
        );
    }

    #[test]
    fn removing_a_client_room_cascades_its_sealed_secret() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        set_channel_hub_desired(&pool, "identity-a", "aa", "alpha", true).unwrap();
        set_channel_room_desired(&pool, "identity-a", "aa", "general", true).unwrap();
        save_channel_room_secret(
            &pool,
            "identity-a",
            "aa",
            "general",
            "rns_identity",
            1,
            b"ciphertext",
        )
        .unwrap();

        assert!(remove_channel_room(&pool, "identity-a", "aa", "general").unwrap());
        assert!(
            list_channel_room_secrets_for_identity(&pool, "identity-a")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn placeholder_names_become_verb_animal_and_leave_saved_hubs() {
        let pool = test_pool();
        let lxmf = "0101ffffffffffffffffffffffffffff";
        save_identity(&pool, "identity-a", lxmf, "Default", "!Ratspeak.org-0101ff");
        save_identity(&pool, "identity-b", "abcdef0000000000", "Default", "Mara");
        save_identity(
            &pool,
            "identity-c",
            "1234560000000000",
            "Default",
            "!Ratspeak.org-999999",
        );
        save_channel_hub(
            &pool,
            "identity-a",
            "aa",
            "Relay",
            "!Ratspeak.org-0101ff",
            true,
        )
        .unwrap();
        save_channel_hub(&pool, "identity-a", "bb", "Alias relay", "Radio Rat", true).unwrap();
        assert_eq!(rename_placeholder_identity_names(&pool).unwrap(), 1);
        let name = |id: &str| -> String {
            pool.get()
                .unwrap()
                .query_row(
                    "SELECT display_name FROM identities WHERE hash = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(name("identity-a"), "Running Lion");
        assert_eq!(name("identity-b"), "Mara");
        assert_eq!(name("identity-c"), "!Ratspeak.org-999999");
        let hub = |dest: &str| -> String {
            pool.get()
                .unwrap()
                .query_row(
                    "SELECT nickname FROM channel_hubs WHERE identity_id = 'identity-a' AND destination_hash = ?1",
                    params![dest],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(hub("aa"), "Running Lion");
        assert_eq!(hub("bb"), "Radio Rat");
        assert_eq!(rename_placeholder_identity_names(&pool).unwrap(), 0);
    }

    #[test]
    fn renaming_retires_the_old_name_but_keeps_deliberate_hub_aliases() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "Old Name");
        save_identity(&pool, "identity-b", "lxmf-b", "B", "B");

        // Bookmark carrying a copy of the identity name (auto-prefilled).
        save_channel_hub(&pool, "identity-a", "aa", "Relay", "Old Name", true).unwrap();
        // Bookmark with a deliberate per-hub alias.
        save_channel_hub(&pool, "identity-a", "bb", "Alias relay", "Radio Rat", true).unwrap();
        // Another identity that happens to use the same name.
        save_channel_hub(&pool, "identity-b", "cc", "Other", "Old Name", true).unwrap();

        let updated = rename_identity_and_retire_alias(&pool, "identity-a", "New Name").unwrap();
        assert_eq!(
            updated.retired_bookmarks, 1,
            "only the stale copy is rewritten"
        );
        assert_eq!(updated.previous_name, "Old Name");
        assert_eq!(
            get_identity(&pool, "identity-a")
                .map(|identity| identity.display_name)
                .unwrap_or_default(),
            "New Name",
            "the rename commits with the sweep"
        );

        let hubs = list_saved_channel_hubs(&pool, "identity-a").unwrap();
        let stale = hubs
            .iter()
            .find(|hub| hub.destination_hash == "aa")
            .unwrap();
        let alias = hubs
            .iter()
            .find(|hub| hub.destination_hash == "bb")
            .unwrap();
        assert_eq!(
            stale.nickname, "New Name",
            "superseded name must not survive"
        );
        assert_eq!(
            alias.nickname, "Radio Rat",
            "a deliberate per-hub alias must keep working"
        );

        let other = list_saved_channel_hubs(&pool, "identity-b").unwrap();
        assert_eq!(
            other[0].nickname, "Old Name",
            "another identity's bookmarks are untouched"
        );

        // Renaming to the same name is a no-op sweep.
        assert_eq!(
            rename_identity_and_retire_alias(&pool, "identity-a", "New Name")
                .unwrap()
                .retired_bookmarks,
            0
        );
    }

    fn hub_room(name: &str) -> HubRoomRow {
        HubRoomRow {
            room_name: name.to_string(),
            topic: "field ops".into(),
            key_salt: "aabb".into(),
            key_mac: "ccdd".into(),
            key_pepper_id: "eeff".into(),
            moderated: true,
            invite_only: false,
            topic_ops_only: true,
            no_outside_msgs: true,
            private: true,
            last_used: 1234.0,
            grants: vec![
                ("op".into(), "a".repeat(32), 0.0),
                ("ban".into(), "b".repeat(32), 0.0),
                ("invite".into(), "c".repeat(32), 9_000.0),
            ],
        }
    }

    #[test]
    fn hub_registry_round_trips_rooms_grants_and_klines() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");

        apply_hub_ops(
            &pool,
            "identity-a",
            &[
                HubRoomOp::Upsert(Box::new(hub_room("lobby"))),
                HubRoomOp::ReplaceKlines(vec!["d".repeat(32)]),
            ],
        )
        .unwrap();

        let rooms = list_hub_rooms(&pool, "identity-a").unwrap();
        assert_eq!(rooms.len(), 1);
        let room = &rooms[0];
        assert_eq!(room.room_name, "lobby");
        assert_eq!(room.topic, "field ops");
        assert_eq!(room.key_mac, "ccdd");
        // +p must survive a restart; the reference loses it.
        assert!(room.private && room.moderated && room.topic_ops_only && room.no_outside_msgs);
        assert_eq!(room.last_used, 1234.0);
        let mut kinds: Vec<&str> = room.grants.iter().map(|(k, _, _)| k.as_str()).collect();
        kinds.sort();
        assert_eq!(kinds, vec!["ban", "invite", "op"]);
        assert_eq!(
            list_hub_klines(&pool, "identity-a").unwrap(),
            vec!["d".repeat(32)]
        );
    }

    #[test]
    fn a_room_upsert_replaces_its_grants_wholesale() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        apply_hub_ops(
            &pool,
            "identity-a",
            &[HubRoomOp::Upsert(Box::new(hub_room("lobby")))],
        )
        .unwrap();

        // A revoked op must not survive as a stale row.
        let mut room = hub_room("lobby");
        room.grants = vec![("voice".into(), "e".repeat(32), 0.0)];
        apply_hub_ops(&pool, "identity-a", &[HubRoomOp::Upsert(Box::new(room))]).unwrap();

        let rooms = list_hub_rooms(&pool, "identity-a").unwrap();
        assert_eq!(rooms[0].grants.len(), 1);
        assert_eq!(rooms[0].grants[0].0, "voice");
    }

    #[test]
    fn hub_registry_ops_apply_in_batch_order() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        // Touch-then-remove and remove-then-upsert must not reorder.
        apply_hub_ops(
            &pool,
            "identity-a",
            &[
                HubRoomOp::Upsert(Box::new(hub_room("lobby"))),
                HubRoomOp::Touched {
                    room_name: "lobby".into(),
                    last_used: 4321.0,
                },
                HubRoomOp::Removed {
                    room_name: "lobby".into(),
                },
                HubRoomOp::Upsert(Box::new(hub_room("lobby"))),
            ],
        )
        .unwrap();
        let rooms = list_hub_rooms(&pool, "identity-a").unwrap();
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].last_used, 1234.0, "the final upsert wins");
    }

    #[test]
    fn removing_a_room_cascades_its_grants() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        apply_hub_ops(
            &pool,
            "identity-a",
            &[HubRoomOp::Upsert(Box::new(hub_room("lobby")))],
        )
        .unwrap();
        apply_hub_ops(
            &pool,
            "identity-a",
            &[HubRoomOp::Removed {
                room_name: "lobby".into(),
            }],
        )
        .unwrap();

        assert!(list_hub_rooms(&pool, "identity-a").unwrap().is_empty());
        let orphans: i64 = pool
            .get()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM channel_hub_grants", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(orphans, 0, "grants must not outlive their room");
    }

    #[test]
    fn gc_invites_drops_only_expired_invite_grants() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        apply_hub_ops(
            &pool,
            "identity-a",
            &[HubRoomOp::Upsert(Box::new(hub_room("lobby")))],
        )
        .unwrap();

        apply_hub_ops(
            &pool,
            "identity-a",
            &[HubRoomOp::GcInvites { before: 10_000.0 }],
        )
        .unwrap();
        let rooms = list_hub_rooms(&pool, "identity-a").unwrap();
        let kinds: Vec<&str> = rooms[0].grants.iter().map(|(k, _, _)| k.as_str()).collect();
        assert!(!kinds.contains(&"invite"), "the expired invite is gone");
        assert!(
            kinds.contains(&"op") && kinds.contains(&"ban"),
            "permanent grants (expires_at 0) must never be collected"
        );
    }

    #[test]
    fn hub_registry_is_identity_scoped_and_cascades_with_the_identity() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        save_identity(&pool, "identity-b", "lxmf-b", "B", "B");
        for id in ["identity-a", "identity-b"] {
            apply_hub_ops(
                &pool,
                id,
                &[
                    HubRoomOp::Upsert(Box::new(hub_room("lobby"))),
                    HubRoomOp::ReplaceKlines(vec!["d".repeat(32)]),
                ],
            )
            .unwrap();
        }

        delete_identity(&pool, "identity-a", true).unwrap();
        assert!(list_hub_rooms(&pool, "identity-a").unwrap().is_empty());
        assert!(list_hub_klines(&pool, "identity-a").unwrap().is_empty());
        assert_eq!(list_hub_rooms(&pool, "identity-b").unwrap().len(), 1);
        assert_eq!(list_hub_klines(&pool, "identity-b").unwrap().len(), 1);
    }

    #[test]
    fn a_hub_room_row_never_debug_prints_its_key() {
        let rendered = format!("{:?}", hub_room("lobby"));
        assert!(!rendered.contains("ccdd"), "the key MAC must not be logged");
        assert!(
            !rendered.contains("aabb"),
            "the key salt must not be logged"
        );
        assert!(rendered.contains("keyed: true"));
    }

    #[test]
    fn a_rename_that_fails_leaves_the_old_name_recoverable() {
        // The sweep must not commit ahead of the rename: if it did, a retry
        // would read the new name as the "previous" one, skip the sweep on the
        // equality guard, and strand the superseded name in the bookmark.
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "Old Name");
        save_channel_hub(&pool, "identity-a", "aa", "Relay", "Old Name", true).unwrap();

        // Force the transaction to fail after the identities write by holding a
        // schema-incompatible state: drop the table the sweep targets.
        pool.get()
            .unwrap()
            .execute("DROP TABLE channel_hubs", [])
            .unwrap();
        assert!(rename_identity_and_retire_alias(&pool, "identity-a", "New Name").is_err());

        // The rename rolled back with it, so the retry still sees the old name
        // as "previous" and can still retire it.
        assert_eq!(
            get_identity(&pool, "identity-a")
                .map(|identity| identity.display_name)
                .unwrap_or_default(),
            "Old Name",
            "a failed rename must not leave the new name committed"
        );
    }
}

/// Overridable via `known_identities_prune_days` (0 disables).
pub const DEFAULT_PRUNE_DAYS: u32 = 1;

/// Peers the pruner never evicts: contacts, blocked, message, game and app
/// counterparties, and any identity's Offline Inbox node. Unfiltered message
/// subqueries probe their indexes instead of listing every message per batch.
fn prune_protected_sql(identity: &str) -> String {
    format!("dest_hash NOT IN (SELECT dest_hash FROM contacts WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT dest_hash FROM blocked_contacts WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT source FROM messages WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT destination FROM messages WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT contact_hash FROM games WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT contact_hash FROM app_sessions WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT propagation_node FROM identities WHERE propagation_node != '' AND hash = {identity})")
}

/// `None` disables pruning; `Some(n)` evicts entries older than `n` days.
pub fn get_prune_days(pool: &DbPool) -> Option<u32> {
    let raw = get_setting(pool, "known_identities_prune_days")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_PRUNE_DAYS);
    if raw == 0 { None } else { Some(raw) }
}

/// Upsert one announce per row; `last_seen` + `display_name` + `last_interface`
/// stamped atomically. Empty optionals preserve the existing column.
/// Returns rows touched.
pub fn touch_identity_activity(
    pool: &DbPool,
    identity_id: &str,
    rows: &[(String, f64, Option<String>, Option<String>)],
) -> usize {
    touch_identity_activity_for_service(pool, identity_id, rows, None, PEER_SERVICE_LXMF_DELIVERY)
}

fn normalized_peer_services<'a>(services: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for service in services {
        let service = service.trim();
        if !service.is_empty() && !out.iter().any(|s| s == service) {
            out.push(service.to_string());
        }
    }
    out
}

fn normalized_lxmf_compression_support(value: &str) -> Option<&'static str> {
    match value.trim() {
        LXMF_COMPRESSION_SUPPORT_SUPPORTED => Some(LXMF_COMPRESSION_SUPPORT_SUPPORTED),
        LXMF_COMPRESSION_SUPPORT_UNSUPPORTED => Some(LXMF_COMPRESSION_SUPPORT_UNSUPPORTED),
        _ => None,
    }
}

/// Same as `touch_identity_activity`, but records the service aspect that made
/// the destination actionable for Ratspeak.
pub fn touch_identity_activity_for_service(
    pool: &DbPool,
    identity_id: &str,
    rows: &[(String, f64, Option<String>, Option<String>)],
    identity_hash: Option<&str>,
    service: &str,
) -> usize {
    touch_identity_activity_for_services(pool, identity_id, rows, identity_hash, &[service], false)
}

#[derive(Debug, Clone)]
pub struct IdentityActivityUpdate {
    pub dest_hash: String,
    pub timestamp: f64,
    pub display_name: Option<String>,
    pub status: Option<String>,
    pub last_interface: Option<String>,
    pub identity_hash: Option<String>,
    pub services: Vec<String>,
    pub clear_ratspeak_services: bool,
    pub lxmf_compression_support: Option<String>,
    /// Emission time the announce carried; `None` keeps the stored one.
    pub announce_emitted: Option<u64>,
}

/// Same as `touch_identity_activity_for_service`, but merges multiple service
/// tokens in one row update so one announce increments `announce_count` once.
/// `clear_ratspeak_services` removes stale `ratspeak.*` tokens before adding
/// the provided services, allowing peers to opt out on a later announce.
pub fn touch_identity_activity_for_services(
    pool: &DbPool,
    identity_id: &str,
    rows: &[(String, f64, Option<String>, Option<String>)],
    identity_hash: Option<&str>,
    services: &[&str],
    clear_ratspeak_services: bool,
) -> usize {
    if rows.is_empty() {
        return 0;
    }
    let services = normalized_peer_services(services.iter().copied());
    let updates: Vec<IdentityActivityUpdate> = rows
        .iter()
        .map(|(hash, ts, name, iface)| IdentityActivityUpdate {
            dest_hash: hash.clone(),
            timestamp: *ts,
            display_name: name.clone(),
            status: None,
            last_interface: iface.clone(),
            identity_hash: identity_hash.map(str::to_owned),
            services: services.clone(),
            clear_ratspeak_services,
            lxmf_compression_support: None,
            announce_emitted: None,
        })
        .collect();
    touch_identity_activity_updates(pool, identity_id, &updates)
}

/// Upsert peer activity where each row can carry its own identity hash and
/// service set. Used for announce snapshot backfills from busy hubs. Rows
/// belong to the local `identity_id` that heard them; none is written without one.
pub fn touch_identity_activity_updates(
    pool: &DbPool,
    identity_id: &str,
    updates: &[IdentityActivityUpdate],
) -> usize {
    if updates.is_empty() || identity_id.is_empty() {
        return 0;
    }
    let Some(mut conn) = pool.get().or_report("touch_identity_activity_updates") else {
        return 0;
    };
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("touch_identity_activity_updates")
    else {
        return 0;
    };
    let mut touched = 0usize;
    let mut first_error = None;
    {
        let Some(mut existing_stmt) = tx
            .prepare_cached(
                "SELECT COALESCE(services, '') FROM identity_activity WHERE identity_id = ?1 AND dest_hash = ?2",
            )
            .or_report("touch_identity_activity_updates")
        else {
            return 0;
        };
        let Some(mut stmt) = tx.prepare_cached(
            "INSERT INTO identity_activity(dest_hash, identity_hash, last_seen, first_seen, announce_count, display_name, status, last_interface, services, lxmf_compression_support, announce_emitted, identity_id)
             VALUES (?1, ?2, ?3, ?3, 1, COALESCE(?4, ''), COALESCE(?5, ''), COALESCE(?6, ''), ?7, COALESCE(?8, ''), COALESCE(?9, 0), ?10)
             ON CONFLICT(identity_id, dest_hash) DO UPDATE SET
                 announce_emitted = MAX(announce_emitted, COALESCE(?9, 0)),
                 -- A copy of an announce already heard, or an older one accepted once the
                 -- path lapsed, says nothing about the peer now: only a newer one is a hearing.
                 last_seen = CASE
                     WHEN ?9 IS NULL OR announce_emitted = 0 OR ?9 > announce_emitted
                         THEN MAX(excluded.last_seen, last_seen)
                     ELSE last_seen
                 END,
                 announce_count = CASE
                     WHEN ?9 IS NULL OR announce_emitted = 0 OR ?9 > announce_emitted
                         THEN announce_count + 1
                     ELSE announce_count
                 END,
                 identity_hash = CASE
                     WHEN excluded.identity_hash != '' THEN excluded.identity_hash
                     ELSE identity_hash
                 END,
                 -- An older announce heard late (a hub's held copy, or one accepted once the
                 -- path lapsed) never undoes a newer name or status. Without an emission time,
                 -- only a row that has none yet takes them.
                 display_name = CASE
                     WHEN excluded.display_name != ''
                      AND (?9 >= announce_emitted OR (?9 IS NULL AND announce_emitted = 0))
                         THEN excluded.display_name
                     ELSE display_name
                 END,
                 status = CASE
                     WHEN ?5 IS NOT NULL
                      AND (?9 >= announce_emitted OR (?9 IS NULL AND announce_emitted = 0))
                         THEN excluded.status
                     ELSE status
                 END,
                 last_interface = CASE
                     WHEN excluded.last_interface != '' THEN excluded.last_interface
                     ELSE last_interface
                 END,
                 services = CASE
                     WHEN ?9 IS NULL OR ?9 >= announce_emitted THEN excluded.services
                     ELSE services
                 END,
                 lxmf_compression_support = CASE
                     WHEN ?8 IS NOT NULL AND ?8 != '' AND (?9 IS NULL OR ?9 >= announce_emitted)
                         THEN excluded.lxmf_compression_support
                     ELSE lxmf_compression_support
                 END",
        ).or_report("touch_identity_activity_updates") else {
            return 0;
        };
        for update in updates {
            let services = normalized_peer_services(update.services.iter().map(String::as_str));
            if services.is_empty() {
                continue;
            }
            let n = update.display_name.as_deref().filter(|s| !s.is_empty());
            let i = update.last_interface.as_deref().filter(|s| !s.is_empty());
            let identity_hash = update.identity_hash.as_deref().unwrap_or("").trim();
            let existing_raw = existing_stmt
                .query_row(params![identity_id, update.dest_hash], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap_or_default();
            let mut merged = normalized_peer_services(existing_raw.split(','));
            if update.clear_ratspeak_services {
                merged.retain(|service| !service.starts_with("ratspeak."));
            }
            for service in &services {
                if !merged.iter().any(|existing| existing == service) {
                    merged.push(service.clone());
                }
            }
            let merged_services = merged.join(",");
            let lxmf_compression_support = update
                .lxmf_compression_support
                .as_deref()
                .and_then(normalized_lxmf_compression_support);
            let written = stmt.execute(params![
                update.dest_hash,
                identity_hash,
                update.timestamp,
                n,
                update.status.as_deref(),
                i,
                merged_services,
                lxmf_compression_support,
                update.announce_emitted.map(|emitted| emitted as i64),
                identity_id,
            ]);
            match written {
                Ok(_) => touched += 1,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        report_write_error("touch_identity_activity_updates", error);
    }
    tx.commit().or_report("touch_identity_activity_updates");
    touched
}

/// A path response is a hub's cached announce, not a hearing. Its name,
/// status, and services replace the stored ones only when its announce is
/// newer, so an older cache cannot roll them back; last heard, the announce
/// count, and the interface stay as heard. A destination with no row gets one
/// dated at the announce's emission. Returns whether anything was written.
pub fn apply_path_response_app_data(
    pool: &DbPool,
    identity_id: &str,
    update: &IdentityActivityUpdate,
) -> bool {
    if identity_id.is_empty() {
        return false;
    }
    let Some(emitted) = update.announce_emitted.filter(|emitted| *emitted > 0) else {
        return false;
    };
    let services = normalized_peer_services(update.services.iter().map(String::as_str));
    if services.is_empty() {
        return false;
    }
    let Some(mut conn) = pool.get().or_report("apply_path_response_app_data") else {
        return false;
    };
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("apply_path_response_app_data")
    else {
        return false;
    };
    let existing_raw: String = tx
        .query_row(
            "SELECT COALESCE(services, '') FROM identity_activity
             WHERE identity_id = ?1 AND dest_hash = ?2",
            params![identity_id, update.dest_hash],
            |row| row.get(0),
        )
        .unwrap_or_default();
    let mut merged = normalized_peer_services(existing_raw.split(','));
    if update.clear_ratspeak_services {
        merged.retain(|service| !service.starts_with("ratspeak."));
    }
    for service in services {
        if !merged.contains(&service) {
            merged.push(service);
        }
    }
    let heard_at = (emitted as f64).min(update.timestamp);
    let written = tx
        .execute(
            "INSERT INTO identity_activity(dest_hash, identity_hash, last_seen, first_seen, announce_count, display_name, status, services, lxmf_compression_support, announce_emitted, identity_id)
             VALUES (?1, ?2, ?3, ?3, 0, COALESCE(?4, ''), COALESCE(?5, ''), ?6, COALESCE(?7, ''), ?8, ?9)
             ON CONFLICT(identity_id, dest_hash) DO UPDATE SET
                 announce_emitted = excluded.announce_emitted,
                 identity_hash = CASE
                     WHEN excluded.identity_hash != '' THEN excluded.identity_hash
                     ELSE identity_hash
                 END,
                 display_name = CASE
                     WHEN excluded.display_name != '' THEN excluded.display_name
                     ELSE display_name
                 END,
                 status = CASE
                     WHEN ?5 IS NOT NULL THEN excluded.status
                     ELSE status
                 END,
                 services = excluded.services,
                 lxmf_compression_support = CASE
                     WHEN ?7 IS NOT NULL AND ?7 != '' THEN excluded.lxmf_compression_support
                     ELSE lxmf_compression_support
                 END
             WHERE excluded.announce_emitted > identity_activity.announce_emitted",
            params![
                update.dest_hash,
                update.identity_hash.as_deref().unwrap_or("").trim(),
                heard_at,
                update.display_name.as_deref().filter(|s| !s.is_empty()),
                update.status.as_deref(),
                merged.join(","),
                update
                    .lxmf_compression_support
                    .as_deref()
                    .and_then(normalized_lxmf_compression_support),
                emitted as i64,
                identity_id,
            ],
        )
        .or_report("apply_path_response_app_data")
        .unwrap_or(0);
    tx.commit().or_report("apply_path_response_app_data");
    written > 0
}

/// Whether any announce from `dest_hash` has given this identity its name or app data.
pub fn has_stored_announce(pool: &DbPool, identity_id: &str, dest_hash: &str) -> bool {
    let Some(conn) = pool.get().or_report("has_stored_announce") else {
        return false;
    };
    conn.query_row(
        "SELECT 1 FROM identity_activity
         WHERE identity_id = ?1 AND dest_hash = ?2
           AND (announce_count > 0 OR announce_emitted > 0 OR display_name != '')",
        params![identity_id, dest_hash],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

pub fn get_identity_lxmf_compression_support(
    pool: &DbPool,
    identity_id: &str,
    dest_hash: &str,
) -> Option<String> {
    let conn = pool.get().ok()?;
    let raw: String = conn
        .query_row(
            "SELECT COALESCE(lxmf_compression_support, '') FROM identity_activity
             WHERE identity_id = ?1 AND dest_hash = ?2",
            params![identity_id, dest_hash],
            |row| row.get(0),
        )
        .ok()?;
    normalized_lxmf_compression_support(&raw).map(str::to_owned)
}

pub fn set_identity_lxmf_compression_support(
    pool: &DbPool,
    identity_id: &str,
    dest_hash: &str,
    support: &str,
) -> bool {
    let Some(support) = normalized_lxmf_compression_support(support) else {
        return false;
    };
    let Some(conn) = pool
        .get()
        .or_report("set_identity_lxmf_compression_support")
    else {
        return false;
    };
    conn.execute(
        "UPDATE identity_activity SET lxmf_compression_support = ?1
         WHERE identity_id = ?2 AND dest_hash = ?3",
        params![support, identity_id, dest_hash],
    )
    .map(|rows| rows > 0)
    .or_report("set_identity_lxmf_compression_support")
    .unwrap_or(false)
}

pub fn touch_identity_last_heard(
    pool: &DbPool,
    identity_id: &str,
    dest_hash: &str,
    timestamp: f64,
) -> bool {
    if identity_id.is_empty() {
        return false;
    }
    let Some(conn) = pool.get().or_report("touch_identity_last_heard") else {
        return false;
    };
    conn.execute(
        "INSERT INTO identity_activity(dest_hash, last_seen, first_seen, announce_count, services, identity_id)
         VALUES (?1, ?2, ?2, 0, ?3, ?4)
         ON CONFLICT(identity_id, dest_hash) DO UPDATE SET
             last_seen = MAX(excluded.last_seen, last_seen),
             services = CASE
                 WHEN services = '' THEN excluded.services
                 WHEN instr(',' || services || ',', ',' || excluded.services || ',') > 0 THEN services
                 ELSE services || ',' || excluded.services
             END",
        params![dest_hash, timestamp, PEER_SERVICE_LXMF_DELIVERY, identity_id],
    )
    .map(|n| n > 0)
    .or_report("touch_identity_last_heard")
    .unwrap_or(false)
}

/// The last announce heard from an Offline Inbox node.
#[derive(Debug, Clone, PartialEq)]
pub struct HeardPropagationNode {
    pub dest_hash: String,
    pub app_data: Vec<u8>,
    pub hops: Option<u8>,
    pub last_seen: f64,
}

/// Keep the newest announce per node; an older one never replaces it.
pub fn save_propagation_node(
    pool: &DbPool,
    identity_id: &str,
    node: &HeardPropagationNode,
) -> bool {
    if identity_id.is_empty() {
        return false;
    }
    let Some(conn) = pool.get().or_report("save_propagation_node") else {
        return false;
    };
    conn.execute(
        "INSERT INTO propagation_nodes(dest_hash, app_data, hops, last_seen, identity_id)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(identity_id, dest_hash) DO UPDATE SET
             app_data = excluded.app_data,
             hops = excluded.hops,
             last_seen = excluded.last_seen
         WHERE excluded.last_seen >= propagation_nodes.last_seen",
        params![
            node.dest_hash,
            node.app_data,
            node.hops,
            node.last_seen,
            identity_id
        ],
    )
    .or_report("save_propagation_node")
    .is_some()
}

/// Drops nodes last heard before `since` and all but the `limit` newest, then
/// returns what is left, newest first.
pub fn load_propagation_nodes(
    pool: &DbPool,
    identity_id: &str,
    since: f64,
    limit: usize,
) -> Result<Vec<HeardPropagationNode>, String> {
    if identity_id.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let load = |conn: &mut Connection| -> Result<Vec<HeardPropagationNode>, rusqlite::Error> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM propagation_nodes WHERE identity_id = ?2 AND last_seen < ?1",
            params![since, identity_id],
        )?;
        tx.execute(
            "DELETE FROM propagation_nodes WHERE identity_id = ?2 AND dest_hash NOT IN (
                 SELECT dest_hash FROM propagation_nodes WHERE identity_id = ?2 ORDER BY last_seen DESC, dest_hash LIMIT ?1
             )",
            params![limit, identity_id],
        )?;
        let nodes = tx
            .prepare(
                "SELECT dest_hash, app_data, hops, last_seen FROM propagation_nodes WHERE identity_id = ?1
                 ORDER BY last_seen DESC, dest_hash",
            )?
            .query_map(params![identity_id], |row| {
                Ok(HeardPropagationNode {
                    dest_hash: row.get(0)?,
                    app_data: row.get(1)?,
                    hops: row.get(2)?,
                    last_seen: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        tx.commit()?;
        Ok(nodes)
    };
    load(&mut conn).map_err(|e| e.to_string())
}

pub fn get_identity_activity_first_seen(
    pool: &DbPool,
    identity_id: &str,
    dest_hash: &str,
) -> Option<f64> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT first_seen FROM identity_activity WHERE identity_id = ?1 AND dest_hash = ?2",
        params![identity_id, dest_hash],
        |row| row.get::<_, f64>(0),
    )
    .ok()
}

/// Same JOIN as `get_peers_snapshot`, scoped to an explicit hash list.
pub fn get_peers_by_hashes(pool: &DbPool, hashes: &[String], identity_id: &str) -> Vec<PeerRow> {
    if hashes.is_empty() {
        return vec![];
    }
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    // Chunk to avoid SQLITE_LIMIT_VARIABLE_NUMBER (default 999).
    let mut out = Vec::with_capacity(hashes.len());
    for chunk in hashes.chunks(500) {
        let placeholders: Vec<String> = (0..chunk.len()).map(|i| format!("?{}", i + 2)).collect();
        let service_filter = peer_service_filter_sql("ia.services");
        let sql = format!(
            "SELECT
                ia.dest_hash,
                ia.last_seen,
                ia.first_seen,
                COALESCE(NULLIF(c.display_name, ''), ia.display_name, '') AS display_name,
                COALESCE(ia.status, '') AS profile_status,
                CASE WHEN c.dest_hash IS NOT NULL THEN 1 ELSE 0 END AS is_contact,
                ia.last_interface,
                ia.identity_hash,
                CASE
                    WHEN c.dest_hash IS NOT NULL AND COALESCE(ia.services, '') = '' THEN '{lxmf}'
                    ELSE COALESCE(ia.services, '')
                END AS services
             FROM identity_activity ia
             LEFT JOIN contacts c ON c.dest_hash = ia.dest_hash AND c.identity_id = ?1
             WHERE ia.identity_id = ?1
               AND ia.dest_hash IN ({})
               AND (c.dest_hash IS NOT NULL OR {service_filter})
               AND ia.dest_hash NOT IN (SELECT dest_hash FROM blocked_contacts WHERE identity_id = ?1)",
            placeholders.join(","),
            lxmf = PEER_SERVICE_LXMF_DELIVERY
        );
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(_) => {
                tracing::warn!(
                    reason = "prepare_failed",
                    "get_peers_by_hashes: prepare failed"
                );
                continue;
            }
        };
        let mut params_vec: Vec<&dyn rusqlite::ToSql> =
            Vec::with_capacity(chunk.len().saturating_add(1));
        params_vec.push(&identity_id);
        params_vec.extend(chunk.iter().map(|h| h as &dyn rusqlite::ToSql));
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(params_vec.iter().copied()),
                |row| {
                    Ok(PeerRow {
                        hash: row.get::<_, String>(0)?,
                        identity_hash: row.get::<_, String>(7)?,
                        last_seen: row.get::<_, Option<f64>>(1)?,
                        first_seen: row.get::<_, Option<f64>>(2)?,
                        display_name: row.get::<_, String>(3)?,
                        profile_status: row.get::<_, String>(4)?,
                        is_contact: row.get::<_, i64>(5)? != 0,
                        last_interface: row.get::<_, String>(6)?,
                        services: parse_peer_services(row.get::<_, String>(8)?),
                    })
                },
            )
            .map(|it| it.filter_map(|r| r.ok()).collect::<Vec<_>>())
            .unwrap_or_default();
        out.extend(rows);
    }
    out
}

pub use ratspeak_common::types::PeerRow;

fn parse_peer_services(raw: String) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn peer_service_filter_sql(column: &str) -> String {
    format!(
        "(instr(',' || COALESCE({column}, '') || ',', ',{lxmf},') > 0 \
          OR instr(',' || COALESCE({column}, '') || ',', ',{lxst},') > 0)",
        lxmf = PEER_SERVICE_LXMF_DELIVERY,
        lxst = PEER_SERVICE_LXST_TELEPHONY
    )
}

/// Active peers (within cutoff) UNION every contact. Display-name precedence:
/// `contacts.display_name` over `identity_activity.display_name`.
pub fn get_peers_snapshot(pool: &DbPool, cutoff_unix: f64, identity_id: &str) -> Vec<PeerRow> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let service_filter = peer_service_filter_sql("ia.services");
    let sql = format!(
        "SELECT
            ia.dest_hash,
            ia.last_seen,
            ia.first_seen,
            COALESCE(NULLIF(c.display_name, ''), ia.display_name, '') AS display_name,
            COALESCE(ia.status, '') AS profile_status,
            CASE WHEN c.dest_hash IS NOT NULL THEN 1 ELSE 0 END AS is_contact,
            ia.last_interface,
            ia.identity_hash,
            COALESCE(ia.services, '') AS services
         FROM identity_activity ia
         LEFT JOIN contacts c ON c.dest_hash = ia.dest_hash AND c.identity_id = ?2
         WHERE ia.identity_id = ?2
           AND ia.last_seen >= ?1
           AND c.dest_hash IS NULL
           AND {service_filter}
           AND ia.dest_hash NOT IN (SELECT dest_hash FROM blocked_contacts WHERE identity_id = ?2)
         UNION ALL
         SELECT
            c.dest_hash,
            ia.last_seen,
            ia.first_seen,
            COALESCE(NULLIF(c.display_name, ''), ia.display_name, '') AS display_name,
            COALESCE(ia.status, '') AS profile_status,
            1 AS is_contact,
            COALESCE(ia.last_interface, '') AS last_interface,
            COALESCE(ia.identity_hash, '') AS identity_hash,
            CASE
                WHEN COALESCE(ia.services, '') = '' THEN '{lxmf}'
                ELSE ia.services
            END AS services
         FROM contacts c
         LEFT JOIN identity_activity ia
           ON ia.dest_hash = c.dest_hash AND ia.identity_id = c.identity_id
         WHERE c.identity_id = ?2
           AND c.dest_hash NOT IN (SELECT dest_hash FROM blocked_contacts WHERE identity_id = ?2)",
        lxmf = PEER_SERVICE_LXMF_DELIVERY
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => {
            tracing::warn!(
                reason = "prepare_failed",
                "get_peers_snapshot: prepare failed"
            );
            return vec![];
        }
    };

    stmt.query_map(params![cutoff_unix, identity_id], |row| {
        Ok(PeerRow {
            hash: row.get::<_, String>(0)?,
            identity_hash: row.get::<_, String>(7)?,
            last_seen: row.get::<_, Option<f64>>(1)?,
            first_seen: row.get::<_, Option<f64>>(2)?,
            display_name: row.get::<_, String>(3)?,
            profile_status: row.get::<_, String>(4)?,
            is_contact: row.get::<_, i64>(5)? != 0,
            last_interface: row.get::<_, String>(6)?,
            services: parse_peer_services(row.get::<_, String>(8)?),
        })
    })
    .map(|it| it.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

/// Unprotected peers last heard before `cutoff_unix`. Protected: contacts,
/// blocked, message counterparties, propagation_node, `protected_extra`.
pub fn find_prune_candidates(
    pool: &DbPool,
    identity_id: &str,
    cutoff_unix: f64,
    protected_extra: &std::collections::HashSet<String>,
) -> Vec<String> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let protected = prune_protected_sql("?2");
    let sql = format!(
        "SELECT dest_hash FROM identity_activity
         WHERE identity_id = ?2 AND last_seen < ?1
           AND {protected}"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows: Vec<String> = stmt
        .query_map(params![cutoff_unix, identity_id], |row| {
            row.get::<_, String>(0)
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default();
    if protected_extra.is_empty() {
        rows
    } else {
        rows.into_iter()
            .filter(|h| !protected_extra.contains(h))
            .collect()
    }
}

/// An unprotected peer as the watermark pass ranks it.
#[derive(Debug, Clone, PartialEq)]
pub struct UnprotectedPeer {
    pub dest_hash: String,
    pub last_seen: f64,
    /// Announced a Ratspeak capability (`ratspeak.*` service).
    pub ratspeak: bool,
}

/// Every peer outside the protection set of `find_prune_candidates`.
pub fn find_unprotected_peers(
    pool: &DbPool,
    identity_id: &str,
    protected_extra: &std::collections::HashSet<String>,
) -> Vec<UnprotectedPeer> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let has = |service: &str| format!("instr(',' || services || ',', ',{service},') > 0");
    let protected = prune_protected_sql("?1");
    let sql = format!(
        "SELECT dest_hash, last_seen, ({} OR {} OR {})
         FROM identity_activity
         WHERE identity_id = ?1 AND {protected}",
        has(PEER_SERVICE_RATSPEAK_CLIENT),
        has(PEER_SERVICE_RATSPEAK_GAMES),
        has(PEER_SERVICE_RATSPEAK_CHAT),
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![identity_id], |row| {
        Ok(UnprotectedPeer {
            dest_hash: row.get(0)?,
            last_seen: row.get(1)?,
            ratspeak: row.get(2)?,
        })
    })
    .map(|it| {
        it.filter_map(|r| r.ok())
            .filter(|peer| !protected_extra.contains(&peer.dest_hash))
            .collect()
    })
    .unwrap_or_default()
}

const USED_PROPAGATION_NODES_KEY: &str = "used_propagation_nodes";

fn propagation_node_hash(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

/// Remember an Offline Inbox node used by this identity; used nodes are
/// never pruned. Idempotent, and reads before it writes.
pub fn record_used_propagation_node(pool: &DbPool, identity_id: &str, dest_hash: &str) -> bool {
    if identity_id.is_empty() {
        return false;
    }
    let key = format!("{USED_PROPAGATION_NODES_KEY}:{identity_id}");
    let Some(hash) = propagation_node_hash(dest_hash) else {
        return false;
    };
    let Some(conn) = pool.get().or_report("record_used_propagation_node") else {
        return false;
    };
    let known = conn
        .query_row(
            "SELECT instr(',' || COALESCE(value, '') || ',', ',' || ?2 || ',') > 0
             FROM settings WHERE key = ?1",
            params![key, hash],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false);
    if known {
        return true;
    }
    conn.execute(
        "INSERT INTO settings(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = CASE
             WHEN COALESCE(value, '') = '' THEN excluded.value
             ELSE value || ',' || excluded.value
         END
         WHERE instr(',' || COALESCE(value, '') || ',', ',' || excluded.value || ',') = 0",
        params![key, hash],
    )
    .or_report("record_used_propagation_node")
    .is_some()
}

/// Nodes this identity uses or has used. Legacy unscoped history is retained
/// conservatively as pruning protection only, never projected into an identity UI.
pub fn used_propagation_nodes(
    pool: &DbPool,
    identity_id: &str,
) -> Result<std::collections::HashSet<String>, String> {
    if identity_id.is_empty() {
        return Ok(Default::default());
    }
    let key = format!("{USED_PROPAGATION_NODES_KEY}:{identity_id}");
    let conn = pool.get().map_err(|error| error.to_string())?;
    let recorded = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .flatten()
        .unwrap_or_default();
    let current = conn
        .prepare(
            "SELECT propagation_node FROM identities WHERE propagation_node != '' AND hash = ?1",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![identity_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| error.to_string())?;
    let legacy: String = conn
        .query_row(
            "SELECT COALESCE(value, '') FROM settings WHERE key = ?1",
            params![USED_PROPAGATION_NODES_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    Ok(recorded
        .split(',')
        .chain(legacy.split(','))
        .chain(current.iter().map(String::as_str))
        .filter_map(propagation_node_hash)
        .collect())
}

/// Drop the listed heard nodes still last heard before `heard_before`.
pub fn forget_propagation_nodes(
    pool: &DbPool,
    identity_id: &str,
    hashes: &[String],
    heard_before: f64,
) -> usize {
    if hashes.is_empty() {
        return 0;
    }
    let Some(conn) = pool.get().or_report("forget_propagation_nodes") else {
        return 0;
    };
    let mut forgotten = 0usize;
    for chunk in hashes.chunks(500) {
        let placeholders = (3..chunk.len() + 3)
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "DELETE FROM propagation_nodes WHERE identity_id = ?2 AND last_seen < ?1 AND dest_hash IN ({placeholders})"
        );
        let mut params: Vec<&dyn rusqlite::types::ToSql> = vec![&heard_before, &identity_id];
        params.extend(chunk.iter().map(|hash| hash as &dyn rusqlite::types::ToSql));
        if let Some(n) = conn
            .execute(&sql, params.as_slice())
            .or_report("forget_propagation_nodes")
        {
            forgotten += n;
        }
    }
    forgotten
}

/// Delete only candidates that are still stale and unprotected at the exact
/// deletion transaction. An immediate transaction closes the re-observation
/// race between candidate discovery and deletion. The returned hashes are the
/// exact committed rows; any query/delete/commit failure rolls the batch back.
pub fn delete_prunable_identity_activity(
    pool: &DbPool,
    identity_id: &str,
    hashes: &[String],
    cutoff_unix: f64,
    protected_extra: &std::collections::HashSet<String>,
) -> Result<Vec<String>, String> {
    delete_prunable_identity_activity_after(
        pool,
        identity_id,
        hashes,
        cutoff_unix,
        protected_extra,
        |_| Ok(()),
    )
}

/// Revalidate a prune batch in one immediate transaction, run the caller's
/// durable pre-delete action against the exact eligible hashes, then commit
/// those row deletions. If the action fails, the transaction is rolled back.
pub fn delete_prunable_identity_activity_after<F>(
    pool: &DbPool,
    identity_id: &str,
    hashes: &[String],
    cutoff_unix: f64,
    protected_extra: &std::collections::HashSet<String>,
    before_delete: F,
) -> Result<Vec<String>, String>
where
    F: FnOnce(&[String]) -> Result<(), String>,
{
    let candidates: Vec<&String> = hashes
        .iter()
        .filter(|hash| !protected_extra.contains(*hash))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let mut eligible = Vec::new();
    for chunk in candidates.chunks(500) {
        let placeholders = (1..=chunk.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let cutoff_index = chunk.len() + 1;
        let id = chunk.len() + 2;
        let protected = prune_protected_sql(&format!("?{id}"));
        let sql = format!(
            "SELECT dest_hash FROM identity_activity
             WHERE identity_id = ?{id}
               AND dest_hash IN ({placeholders})
               AND last_seen < ?{cutoff_index}
               AND {protected}"
        );
        let mut params: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|hash| *hash as &dyn rusqlite::types::ToSql)
            .collect();
        params.push(&cutoff_unix);
        params.push(&identity_id);
        let mut selected = {
            let mut statement = tx.prepare(&sql).map_err(|error| error.to_string())?;
            statement
                .query_map(params.as_slice(), |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        eligible.append(&mut selected);
    }

    before_delete(&eligible)?;

    for chunk in eligible.chunks(500) {
        let placeholders = (1..=chunk.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let id = chunk.len() + 1;
        let sql = format!(
            "DELETE FROM identity_activity WHERE identity_id = ?{id} AND dest_hash IN ({placeholders})"
        );
        let mut params: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|hash| hash as &dyn rusqlite::types::ToSql)
            .collect();
        params.push(&identity_id);
        tx.execute(&sql, params.as_slice())
            .map_err(|error| error.to_string())?;
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(eligible)
}

/// What a key-only prune also keeps: a key with a peer row (the peer passes
/// govern it), joined hubs, and this device's identities.
fn key_prune_protected_sql(identity: &str) -> String {
    format!("dest_hash NOT IN (SELECT dest_hash FROM identity_activity WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT destination_hash FROM channel_hubs WHERE identity_id = {identity})
           AND dest_hash NOT IN (SELECT lxmf_hash FROM identities WHERE lxmf_hash != '' AND hash = {identity})")
}

/// Revalidate key-only candidates in one immediate transaction, run the
/// caller's durable removal against the exact unprotected ones, then commit.
/// Nothing is deleted here: the write lock keeps a peer row, contact, or
/// message from landing between the check and the removal.
pub fn confirm_orphan_identity_keys_after<F>(
    pool: &DbPool,
    identity_id: &str,
    hashes: &[String],
    protected_extra: &std::collections::HashSet<String>,
    before_commit: F,
) -> Result<Vec<String>, String>
where
    F: FnOnce(&[String]) -> Result<(), String>,
{
    let candidates: Vec<&String> = hashes
        .iter()
        .filter(|hash| !protected_extra.contains(*hash))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut conn = pool.get().map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let mut eligible = Vec::new();
    for chunk in candidates.chunks(500) {
        let rows = (1..=chunk.len())
            .map(|index| format!("(?{index})"))
            .collect::<Vec<_>>()
            .join(",");
        let id = chunk.len() + 1;
        let protected = prune_protected_sql(&format!("?{id}"));
        let key_protected = key_prune_protected_sql(&format!("?{id}"));
        let sql = format!(
            "SELECT dest_hash FROM (SELECT column1 AS dest_hash FROM (VALUES {rows}))
             WHERE {protected}
               AND {key_protected}"
        );
        let mut params: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|hash| *hash as &dyn rusqlite::types::ToSql)
            .collect();
        params.push(&identity_id);
        let mut selected = {
            let mut statement = tx.prepare(&sql).map_err(|error| error.to_string())?;
            statement
                .query_map(params.as_slice(), |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        eligible.append(&mut selected);
    }

    before_commit(&eligible)?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(eligible)
}

/// Destinations the user chose: every contact, and each identity's selected
/// Offline Inbox node.
pub fn user_pinned_destinations(pool: &DbPool, identity_id: &str) -> Result<Vec<String>, String> {
    let conn = pool.get().map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT dest_hash FROM contacts WHERE identity_id = ?1
             UNION
             SELECT propagation_node FROM identities WHERE propagation_node != '' AND hash = ?1",
        )
        .map_err(|error| error.to_string())?;
    statement
        .query_map(params![identity_id], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// Clear discovered peer activity while preserving rows needed by user data.
///
/// Contacts, blocked identities, message counterparties, and configured
/// propagation nodes are not merely cache; keeping those rows preserves name
/// resolution and conversation affordances after an announce-cache clear.
pub fn clear_discovered_identity_activity(pool: &DbPool) -> usize {
    let Some(mut conn) = pool.get().or_report("clear_discovered_identity_activity") else {
        return 0;
    };
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("clear_discovered_identity_activity")
    else {
        return 0;
    };
    let deleted = tx
        .execute(
            "DELETE FROM identity_activity AS ia
             WHERE NOT EXISTS (
                 SELECT 1 FROM contacts c
                  WHERE c.dest_hash = ia.dest_hash AND c.identity_id = ia.identity_id
             )
               AND NOT EXISTS (
                 SELECT 1 FROM blocked_contacts b
                  WHERE b.dest_hash = ia.dest_hash AND b.identity_id = ia.identity_id
             )
               AND NOT EXISTS (
                 SELECT 1 FROM messages m
                  WHERE m.source = ia.dest_hash AND m.identity_id = ia.identity_id
             )
               AND NOT EXISTS (
                 SELECT 1 FROM messages m
                  WHERE m.destination = ia.dest_hash AND m.identity_id = ia.identity_id
             )
               AND NOT EXISTS (
                 SELECT 1 FROM identities i
                  WHERE COALESCE(i.propagation_node, '') = ia.dest_hash
                    AND i.hash = ia.identity_id
             )",
            [],
        )
        .or_report("clear_discovered_identity_activity")
        .unwrap_or(0);
    if tx
        .commit()
        .or_report("clear_discovered_identity_activity")
        .is_none()
    {
        return 0;
    }
    deleted
}

pub fn save_reaction(
    pool: &DbPool,
    message_id: &str,
    sender: &str,
    emoji: &str,
    identity_id: &str,
) {
    let Some(conn) = pool.get().or_report("save_reaction") else {
        return;
    };
    conn.execute(
        "INSERT OR IGNORE INTO reactions (message_id, sender, emoji, timestamp, identity_id) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![message_id, sender, emoji, now_ts(), identity_id],
    ).or_report("save_reaction");
}

pub fn remove_reaction(
    pool: &DbPool,
    message_id: &str,
    sender: &str,
    emoji: &str,
    identity_id: &str,
) {
    let Some(conn) = pool.get().or_report("remove_reaction") else {
        return;
    };
    conn.execute(
        "DELETE FROM reactions WHERE message_id = ?1 AND sender = ?2 AND emoji = ?3 AND identity_id = ?4",
        params![message_id, sender, emoji, identity_id],
    ).or_report("remove_reaction");
}

fn get_reactions_batch(
    conn: &Connection,
    message_ids: &[String],
    identity_id: &str,
) -> std::collections::HashMap<String, Vec<Reaction>> {
    if message_ids.is_empty() {
        return Default::default();
    }
    let placeholders: String = (0..message_ids.len())
        .map(|i| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT message_id, sender, emoji, timestamp FROM reactions WHERE message_id IN ({placeholders}) AND identity_id = ?{} ORDER BY timestamp ASC",
        message_ids.len() + 1,
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return Default::default(),
    };

    let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = message_ids
        .iter()
        .map(|id| Box::new(id.clone()) as Box<dyn rusqlite::types::ToSql>)
        .collect();
    params_vec.push(Box::new(identity_id.to_string()));

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        params_vec.iter().map(|p| p.as_ref()).collect();

    let mut result: std::collections::HashMap<String, Vec<Reaction>> = Default::default();
    if let Ok(rows) = stmt.query_map(param_refs.as_slice(), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, f64>(3)?,
        ))
    }) {
        for r in rows.flatten() {
            result.entry(r.0).or_default().push(Reaction {
                sender: r.1,
                emoji: r.2,
                timestamp: r.3,
            });
        }
    }
    result
}

pub fn get_reactions_for_message(
    pool: &DbPool,
    message_id: &str,
    identity_id: &str,
) -> Vec<Reaction> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut stmt = match conn.prepare(
        "SELECT sender, emoji, timestamp FROM reactions WHERE message_id = ?1 AND identity_id = ?2 ORDER BY timestamp ASC",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = match stmt.query_map(params![message_id, identity_id], |row| {
        Ok(Reaction {
            sender: row.get(0)?,
            emoji: row.get(1)?,
            timestamp: row.get(2)?,
        })
    }) {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };
    rows.flatten().collect()
}

pub fn get_connection_history(
    pool: &DbPool,
    identity_id: &str,
    limit: i64,
) -> Vec<ratspeak_api::interfaces::ConnectionHistoryEntry> {
    if identity_id.is_empty() {
        return vec![];
    }
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(
        "SELECT id, host, port, name, last_used, times_used FROM connection_history
         WHERE identity_id = ?1 ORDER BY last_used DESC LIMIT ?2",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };

    stmt.query_map(params![identity_id, limit], |row| {
        Ok(ratspeak_api::interfaces::ConnectionHistoryEntry {
            id: row.get(0)?,
            host: row.get(1)?,
            port: row.get(2)?,
            name: row.get::<_, String>(3).unwrap_or_default(),
            last_used: row.get(4)?,
            times_used: row.get::<_, i64>(5).unwrap_or(1),
        })
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

pub fn delete_connection_history(pool: &DbPool, identity_id: &str, history_id: i64) {
    let Some(conn) = pool.get().or_report("delete_connection_history") else {
        return;
    };
    conn.execute(
        "DELETE FROM connection_history WHERE id = ?1 AND identity_id = ?2",
        params![history_id, identity_id],
    )
    .or_report("delete_connection_history");
}

pub fn save_connection_history(
    pool: &DbPool,
    identity_id: &str,
    host: &str,
    port: i64,
    name: &str,
) {
    if identity_id.is_empty() {
        return;
    }
    let Some(conn) = pool.get().or_report("save_connection_history") else {
        return;
    };
    conn.execute(
        "INSERT INTO connection_history (identity_id, host, port, name, last_used, times_used)
         VALUES (?1, ?2, ?3, ?4, ?5, 1)
         ON CONFLICT(identity_id, host, port) DO UPDATE SET
             last_used = excluded.last_used,
             times_used = times_used + 1,
             name = CASE WHEN excluded.name != '' THEN excluded.name ELSE name END",
        params![identity_id, host, port, name, now_ts()],
    )
    .or_report("save_connection_history");
}

/// Hands servers recorded before history was per identity to each identity
/// whose own configuration names them, then drops every unassigned row.
pub fn claim_connection_history(
    pool: &DbPool,
    claims: &[(String, String, i64)],
) -> Result<usize, String> {
    let mut conn = pool.get().map_err(|e| format!("pool: {e}"))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin: {e}"))?;
    let mut claimed = 0usize;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR IGNORE INTO connection_history
                     (identity_id, host, port, name, last_used, times_used)
                 SELECT ?1, host, port, name, last_used, times_used
                 FROM connection_history
                 WHERE identity_id = '' AND host = ?2 AND port = ?3",
            )
            .map_err(|e| format!("prepare: {e}"))?;
        for (identity_id, host, port) in claims {
            if identity_id.is_empty() {
                continue;
            }
            claimed += stmt
                .execute(params![identity_id, host, port])
                .map_err(|e| format!("claim: {e}"))?;
        }
    }
    tx.execute("DELETE FROM connection_history WHERE identity_id = ''", [])
        .map_err(|e| format!("drop unassigned: {e}"))?;
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(claimed)
}

/// Whether any server is still waiting for an identity to claim it.
pub fn has_unassigned_connection_history(pool: &DbPool) -> bool {
    pool.get()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM connection_history WHERE identity_id = '')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .ok()
        })
        .unwrap_or(false)
}

pub fn get_identity_file_refs(pool: &DbPool, identity_id: &str) -> Vec<String> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    if identity_id.is_empty() {
        return vec![];
    }
    query_message_file_refs(
        &conn,
        "SELECT attachment_stored_name, image_stored_name, audio_stored_name FROM messages WHERE identity_id = ?1",
        params![identity_id],
    )
}

pub fn clear_all_contacts(pool: &DbPool, identity_id: &str) {
    if identity_id.is_empty() {
        tracing::warn!(reason = "no_identity", "clear_all_contacts refused");
        return;
    }
    let Some(conn) = pool.get().or_report("clear_all_contacts") else {
        return;
    };
    conn.execute(
        "DELETE FROM contacts WHERE identity_id = ?1",
        params![identity_id],
    )
    .or_report("clear_all_contacts");
}

const IDENTITY_BACKFILL_DONE: &str = "identity_backfill_done";

/// Rows from the single-identity era belong to the first identity loaded after
/// the upgrade. Only once: a stray empty row later must never be claimed by
/// whichever identity happens to load next.
pub fn backfill_identity_id(pool: &DbPool, identity_hash: &str) {
    if identity_hash.is_empty() || get_setting(pool, IDENTITY_BACKFILL_DONE).as_deref() == Some("1")
    {
        return;
    }
    let Ok(mut conn) = pool.get() else {
        return;
    };
    let backfilled = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .and_then(|tx| {
            tx.execute(
                "UPDATE contacts SET identity_id = ?1 WHERE identity_id = ''",
                params![identity_hash],
            )?;
            tx.execute(
                "UPDATE messages SET identity_id = ?1 WHERE identity_id = ''",
                params![identity_hash],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, '1')",
                params![IDENTITY_BACKFILL_DONE],
            )?;
            tx.commit()
        });
    if backfilled.is_ok() {
        tracing::info!("Backfilled identity_id on legacy contacts/messages");
    }
}

pub fn save_game_session(pool: &DbPool, session: &lrgp::session::Session) -> bool {
    let Some(conn) = pool.get().or_report("save_game_session") else {
        return false;
    };
    let metadata_json = serde_json::to_string(&session.metadata).unwrap_or_else(|_| "{}".into());
    let written = conn.execute(
        "INSERT INTO app_sessions
         (session_id, identity_id, app_id, app_version, contact_hash, initiator,
          status, metadata, unread, created_at, updated_at, last_action_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(session_id, identity_id) DO UPDATE SET
           app_id = excluded.app_id,
           app_version = excluded.app_version,
           contact_hash = CASE
             WHEN app_sessions.contact_hash = '' THEN excluded.contact_hash
             ELSE app_sessions.contact_hash
           END,
           initiator = CASE
             WHEN app_sessions.initiator = '' THEN excluded.initiator
             ELSE app_sessions.initiator
           END,
           status = excluded.status,
           metadata = excluded.metadata,
           unread = app_sessions.unread,
           created_at = app_sessions.created_at,
           updated_at = excluded.updated_at,
           last_action_at = excluded.last_action_at
         WHERE app_sessions.app_id = excluded.app_id
           AND app_sessions.app_version = excluded.app_version
           AND (app_sessions.contact_hash = '' OR app_sessions.contact_hash = excluded.contact_hash)
           AND (app_sessions.initiator = '' OR app_sessions.initiator = excluded.initiator)",
        params![
            session.session_id,
            session.identity_id,
            session.app_id,
            session.app_version,
            session.contact_hash,
            session.initiator,
            session.status,
            metadata_json,
            session.unread,
            session.created_at,
            session.updated_at,
            session.last_action_at,
        ],
    );
    match written {
        Ok(1) => true,
        Ok(_) => {
            tracing::warn!(
                reason = "binding_conflict",
                "Refusing to replace an established LRGP session binding"
            );
            false
        }
        Err(error) => {
            report_write_error("save_game_session", error);
            false
        }
    }
}

pub use ratspeak_api::games::{GameSession, GameView};

pub fn get_game_session(pool: &DbPool, session_id: &str, identity_id: &str) -> Option<GameSession> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT * FROM app_sessions WHERE session_id = ?1 AND identity_id = ?2",
        params![session_id, identity_id],
        row_to_app_session,
    )
    .ok()
}

pub fn list_game_sessions(
    pool: &DbPool,
    identity_id: &str,
    contact_hash: Option<&str>,
    status: Option<&str>,
) -> Vec<GameSession> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };

    let mut sql = "SELECT * FROM app_sessions WHERE identity_id = ?1".to_string();
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> =
        vec![Box::new(identity_id.to_string())];

    if let Some(ch) = contact_hash {
        sql.push_str(&format!(" AND contact_hash = ?{}", param_values.len() + 1));
        param_values.push(Box::new(ch.to_string()));
    }
    if let Some(st) = status {
        sql.push_str(&format!(" AND status = ?{}", param_values.len() + 1));
        param_values.push(Box::new(st.to_string()));
    }
    sql.push_str(" ORDER BY last_action_at DESC");

    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(param_refs.as_slice(), row_to_app_session)
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

/// Load the durable LRGP session records exactly as the game engines expect
/// them. Unlike `list_game_sessions`, this intentionally returns the typed
/// storage model instead of the frontend projection so the runtime can
/// hydrate every local identity before accepting game traffic.
pub fn load_game_sessions(pool: &DbPool) -> Vec<lrgp::session::Session> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(
        "SELECT session_id, identity_id, app_id, app_version, contact_hash, initiator,
                status, metadata, unread, created_at, updated_at, last_action_at
         FROM app_sessions",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };

    stmt.query_map([], |row| {
        let metadata_json: String = row.get(7)?;
        let metadata = serde_json::from_str(&metadata_json).unwrap_or_default();
        Ok(lrgp::session::Session {
            session_id: row.get(0)?,
            identity_id: row.get(1)?,
            app_id: row.get(2)?,
            app_version: row.get::<_, i64>(3)?.try_into().unwrap_or(1),
            contact_hash: row.get(4)?,
            initiator: row.get(5)?,
            status: row.get(6)?,
            metadata,
            unread: row.get(8)?,
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
            last_action_at: row.get(11)?,
        })
    })
    .map(|rows| rows.filter_map(Result::ok).collect())
    .unwrap_or_default()
}

pub fn save_game_action(
    pool: &DbPool,
    action: &lrgp::store::Action,
    envelope_mp: Option<&[u8]>,
) -> bool {
    let Some(conn) = pool.get().or_report("save_game_action") else {
        return false;
    };
    conn.execute(
        "INSERT INTO app_actions (session_id, identity_id, action_num, command, payload_json, sender, timestamp, envelope_mp) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            action.session_id, action.identity_id, action.action_num,
            action.command, action.payload_json, action.sender, action.timestamp,
            envelope_mp,
        ],
    ).or_report("save_game_action").is_some()
}

/// Atomically allocate and append the next action number for a session.
///
/// `COUNT(*)` followed by `INSERT OR REPLACE` can make two concurrent actions
/// choose the same number and silently overwrite one another. An immediate
/// transaction plus `MAX(action_num) + 1` serializes allocation and makes a
/// collision fail instead of replacing durable history.
#[allow(clippy::too_many_arguments)]
pub fn append_game_action(
    pool: &DbPool,
    session_id: &str,
    identity_id: &str,
    command: &str,
    payload_json: &str,
    sender: &str,
    timestamp: f64,
    envelope_mp: Option<&[u8]>,
) -> Option<i64> {
    let mut conn = pool.get().or_report("append_game_action")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("append_game_action")?;
    let action_num: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(action_num), -1) + 1
             FROM app_actions WHERE session_id = ?1 AND identity_id = ?2",
            params![session_id, identity_id],
            |row| row.get(0),
        )
        .or_report("append_game_action")?;
    tx.execute(
        "INSERT INTO app_actions
         (session_id, identity_id, action_num, command, payload_json, sender, timestamp, envelope_mp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session_id,
            identity_id,
            action_num,
            command,
            payload_json,
            sender,
            timestamp,
            envelope_mp,
        ],
    )
    .or_report("append_game_action")?;
    tx.commit().or_report("append_game_action")?;
    Some(action_num)
}

/// Atomically persist a locally-applied LRGP state transition together with
/// the exact envelope needed to resume delivery after a process crash.
///
/// This is the durable outbox boundary for games. Persisting the state without
/// the envelope can leave the local board ahead of the peer after a crash;
/// persisting the envelope without the state can make a resend impossible to
/// reconcile locally. Established app, participant, and initiator bindings are
/// immutable here even if a caller bypasses the router checks.
#[allow(clippy::too_many_arguments)]
pub fn persist_outbound_game_action(
    pool: &DbPool,
    session: &lrgp::session::Session,
    command: &str,
    payload_json: &str,
    sender: &str,
    timestamp: f64,
    envelope_mp: &[u8],
) -> Option<i64> {
    let envelope = lrgp::protocol::unpack_from_bytes(envelope_mp).ok()?;
    let validated = lrgp::protocol::validate_envelope(&envelope).ok()?;
    if validated.session_id != session.session_id
        || validated.app_id != session.app_id
        || validated.version != session.app_version
        || validated.command != command
        || sender != session.identity_id
    {
        return None;
    }

    let mut conn = pool.get().or_report("persist_outbound_game_action")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("persist_outbound_game_action")?;
    let existing: Option<(String, u32, String, String)> = tx
        .query_row(
            "SELECT app_id, app_version, contact_hash, initiator
             FROM app_sessions WHERE session_id = ?1 AND identity_id = ?2",
            params![session.session_id, session.identity_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, i64>(1)?.try_into().unwrap_or(0),
                    row.get(2)?,
                    row.get(3)?,
                ))
            },
        )
        .optional()
        .or_report("persist_outbound_game_action")?;
    if existing.is_some_and(|(app_id, version, contact_hash, initiator)| {
        app_id != session.app_id
            || version != session.app_version
            || (!contact_hash.is_empty() && contact_hash != session.contact_hash)
            || (!initiator.is_empty() && initiator != session.initiator)
    }) {
        return None;
    }

    let nonce = validated.nonce;
    let duplicate = {
        let mut statement = tx
            .prepare(
                "SELECT envelope_mp FROM app_actions
                 WHERE session_id = ?1 AND identity_id = ?2 AND envelope_mp IS NOT NULL",
            )
            .or_report("persist_outbound_game_action")?;
        let rows = statement
            .query_map(params![session.session_id, session.identity_id], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .or_report("persist_outbound_game_action")?;
        rows.filter_map(Result::ok)
            .any(|packed| packed_game_nonce(&packed).as_deref() == Some(nonce.as_slice()))
    };
    if duplicate {
        return None;
    }

    let metadata = serde_json::to_string(&session.metadata).ok()?;
    let session_written = tx
        .execute(
            "INSERT INTO app_sessions
             (session_id, identity_id, app_id, app_version, contact_hash, initiator,
              status, metadata, unread, created_at, updated_at, last_action_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(session_id, identity_id) DO UPDATE SET
               contact_hash = CASE
                 WHEN app_sessions.contact_hash = '' THEN excluded.contact_hash
                 ELSE app_sessions.contact_hash
               END,
               initiator = CASE
                 WHEN app_sessions.initiator = '' THEN excluded.initiator
                 ELSE app_sessions.initiator
               END,
               status = excluded.status,
               metadata = excluded.metadata,
               updated_at = excluded.updated_at,
               last_action_at = excluded.last_action_at
             WHERE app_sessions.app_id = excluded.app_id
               AND app_sessions.app_version = excluded.app_version
               AND (app_sessions.contact_hash = '' OR app_sessions.contact_hash = excluded.contact_hash)
               AND (app_sessions.initiator = '' OR app_sessions.initiator = excluded.initiator)",
            params![
                session.session_id,
                session.identity_id,
                session.app_id,
                session.app_version,
                session.contact_hash,
                session.initiator,
                session.status,
                metadata,
                session.unread,
                session.created_at,
                session.updated_at,
                session.last_action_at,
            ],
        )
        .or_report("persist_outbound_game_action")?;
    if session_written != 1 {
        return None;
    }

    let action_num: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(action_num), -1) + 1
             FROM app_actions WHERE session_id = ?1 AND identity_id = ?2",
            params![session.session_id, session.identity_id],
            |row| row.get(0),
        )
        .or_report("persist_outbound_game_action")?;
    tx.execute(
        "INSERT INTO app_actions
         (session_id, identity_id, action_num, command, payload_json, sender, timestamp, envelope_mp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session.session_id,
            session.identity_id,
            action_num,
            command,
            payload_json,
            sender,
            timestamp,
            envelope_mp,
        ],
    )
    .or_report("persist_outbound_game_action")?;
    tx.commit().or_report("persist_outbound_game_action")?;
    Some(action_num)
}

/// Reverse a not-submitted durable outbox entry and restore the matching
/// pre-dispatch session snapshot in one transaction.
pub fn rollback_outbound_game_action(
    pool: &DbPool,
    session_id: &str,
    identity_id: &str,
    action_num: i64,
    snapshot: Option<&lrgp::session::Session>,
) -> bool {
    if snapshot.is_some_and(|session| {
        session.session_id != session_id || session.identity_id != identity_id
    }) {
        return false;
    }
    let Some(mut conn) = pool.get().or_report("rollback_outbound_game_action") else {
        return false;
    };
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("rollback_outbound_game_action")
    else {
        return false;
    };
    if tx
        .execute(
            "DELETE FROM app_actions
             WHERE session_id = ?1 AND identity_id = ?2 AND action_num = ?3",
            params![session_id, identity_id, action_num],
        )
        .or_report("rollback_outbound_game_action")
        != Some(1)
    {
        return false;
    }

    if let Some(session) = snapshot {
        let metadata = match serde_json::to_string(&session.metadata) {
            Ok(metadata) => metadata,
            Err(_) => return false,
        };
        if tx
            .execute(
                "UPDATE app_sessions SET
                   status = ?1, metadata = ?2, unread = ?3,
                   updated_at = ?4, last_action_at = ?5
                 WHERE session_id = ?6 AND identity_id = ?7
                   AND app_id = ?8 AND app_version = ?9
                   AND contact_hash = ?10 AND initiator = ?11",
                params![
                    session.status,
                    metadata,
                    session.unread,
                    session.updated_at,
                    session.last_action_at,
                    session.session_id,
                    session.identity_id,
                    session.app_id,
                    session.app_version,
                    session.contact_hash,
                    session.initiator,
                ],
            )
            .or_report("rollback_outbound_game_action")
            != Some(1)
        {
            return false;
        }
    } else {
        let Some(remaining_actions) = tx
            .query_row(
                "SELECT COUNT(*) FROM app_actions WHERE session_id = ?1 AND identity_id = ?2",
                params![session_id, identity_id],
                |row| row.get::<_, i64>(0),
            )
            .or_report("rollback_outbound_game_action")
        else {
            return false;
        };
        if remaining_actions != 0
            || tx
                .execute(
                    "DELETE FROM app_sessions WHERE session_id = ?1 AND identity_id = ?2",
                    params![session_id, identity_id],
                )
                .or_report("rollback_outbound_game_action")
                != Some(1)
        {
            return false;
        }
    }

    tx.commit()
        .or_report("rollback_outbound_game_action")
        .is_some()
}

/// Persist an accepted inbound action, its session snapshot, and unread
/// transition as one transaction. The established contact is immutable: even
/// if a future caller bypasses LRGP participant authorization, storage refuses
/// to rebind a session to a different peer.
#[allow(clippy::too_many_arguments)]
pub fn persist_inbound_game_action(
    pool: &DbPool,
    session_id: &str,
    identity_id: &str,
    command: &str,
    payload_json: &str,
    sender: &str,
    timestamp: f64,
    envelope_mp: &[u8],
    session: Option<&lrgp::session::Session>,
) -> Option<bool> {
    let mut conn = pool.get().or_report("persist_inbound_game_action")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("persist_inbound_game_action")?;
    let result = persist_inbound_game_action_conn(
        &tx,
        session_id,
        identity_id,
        command,
        payload_json,
        sender,
        timestamp,
        envelope_mp,
        session,
    )?;
    tx.commit().or_report("persist_inbound_game_action")?;
    Some(result)
}

/// Connection form shares the established game-action argument contract so a
/// durable admission can include the effect and its receipt in one transaction.
#[allow(clippy::too_many_arguments)]
pub fn persist_inbound_game_action_conn(
    tx: &Connection,
    session_id: &str,
    identity_id: &str,
    command: &str,
    payload_json: &str,
    sender: &str,
    timestamp: f64,
    envelope_mp: &[u8],
    session: Option<&lrgp::session::Session>,
) -> Option<bool> {
    let envelope = lrgp::protocol::unpack_from_bytes(envelope_mp).ok()?;
    let validated = lrgp::protocol::validate_envelope(&envelope).ok()?;
    if validated.session_id != session_id || validated.command != command {
        return None;
    }
    if session.is_some_and(|next| {
        next.session_id != session_id
            || next.identity_id != identity_id
            || next.app_id != validated.app_id
            || next.app_version != validated.version
            || next.contact_hash != sender
    }) {
        return None;
    }
    let incoming_nonce = validated.nonce;
    let existing: Option<(i64, String, String, u32, String)> = tx
        .query_row(
            "SELECT unread, contact_hash, app_id, app_version, initiator FROM app_sessions
             WHERE session_id = ?1 AND identity_id = ?2",
            params![session_id, identity_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)?.try_into().unwrap_or(0),
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .or_report("persist_inbound_game_action")?;

    match &existing {
        Some((_, contact_hash, app_id, app_version, _)) => {
            if (!contact_hash.is_empty() && contact_hash != sender)
                || app_id != &validated.app_id
                || *app_version != validated.version
            {
                return None;
            }
        }
        None if session.is_none() => return None,
        None => {}
    }

    let attempts_rebind = matches!(
        (&existing, session),
        (
            Some((_, established, established_app, established_version, established_initiator)),
            Some(next),
        ) if (!established.is_empty() && established != &next.contact_hash)
            || established_app != &next.app_id
            || *established_version != next.app_version
            || (!established_initiator.is_empty() && established_initiator != &next.initiator)
    );
    if attempts_rebind {
        tracing::warn!(
            reason = "lrgp_session_rebind",
            "Refusing to rebind an established LRGP session participant or app"
        );
        return None;
    }
    let duplicate = {
        let mut statement = tx
            .prepare(
                "SELECT envelope_mp FROM app_actions
                 WHERE session_id = ?1 AND identity_id = ?2 AND envelope_mp IS NOT NULL",
            )
            .or_report("persist_inbound_game_action")?;
        let packed = statement
            .query_map(params![session_id, identity_id], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .or_report("persist_inbound_game_action")?;
        packed.filter_map(Result::ok).any(|existing| {
            packed_game_nonce(&existing).as_deref() == Some(incoming_nonce.as_slice())
        })
    };
    if duplicate {
        return None;
    }

    let action_num: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(action_num), -1) + 1
             FROM app_actions WHERE session_id = ?1 AND identity_id = ?2",
            params![session_id, identity_id],
            |row| row.get(0),
        )
        .or_report("persist_inbound_game_action")?;
    tx.execute(
        "INSERT INTO app_actions
         (session_id, identity_id, action_num, command, payload_json, sender, timestamp, envelope_mp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session_id,
            identity_id,
            action_num,
            command,
            payload_json,
            sender,
            timestamp,
            envelope_mp,
        ],
    )
    .or_report("persist_inbound_game_action")?;

    let unread = existing
        .as_ref()
        .map(|(value, _, _, _, _)| value + 1)
        .unwrap_or(1);
    if let Some(session) = session {
        let metadata = serde_json::to_string(&session.metadata).unwrap_or_else(|_| "{}".into());
        tx.execute(
            "INSERT INTO app_sessions
             (session_id, identity_id, app_id, app_version, contact_hash, initiator,
              status, metadata, unread, created_at, updated_at, last_action_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(session_id, identity_id) DO UPDATE SET
               contact_hash = CASE
                 WHEN app_sessions.contact_hash = '' THEN excluded.contact_hash
                 ELSE app_sessions.contact_hash
               END,
               initiator = CASE
                 WHEN app_sessions.initiator = '' THEN excluded.initiator
                 ELSE app_sessions.initiator
               END,
               status = excluded.status,
               metadata = excluded.metadata,
               unread = excluded.unread,
               updated_at = excluded.updated_at,
               last_action_at = excluded.last_action_at
             WHERE app_sessions.app_id = excluded.app_id
               AND app_sessions.app_version = excluded.app_version
               AND (app_sessions.contact_hash = '' OR app_sessions.contact_hash = excluded.contact_hash)
               AND (app_sessions.initiator = '' OR app_sessions.initiator = excluded.initiator)",
            params![
                session.session_id,
                session.identity_id,
                session.app_id,
                session.app_version,
                session.contact_hash,
                session.initiator,
                session.status,
                metadata,
                unread,
                session.created_at,
                session.updated_at,
                session.last_action_at,
            ],
        )
        .or_report("persist_inbound_game_action")
        .filter(|written| *written == 1)?;
    } else if existing.is_some() {
        tx.execute(
            "UPDATE app_sessions SET unread = ?1, last_action_at = ?2
             WHERE session_id = ?3 AND identity_id = ?4",
            params![unread, timestamp, session_id, identity_id],
        )
        .or_report("persist_inbound_game_action")?;
    }

    Some(existing.is_some())
}

fn packed_game_nonce(envelope_mp: &[u8]) -> Option<Vec<u8>> {
    lrgp::protocol::unpack_from_bytes(envelope_mp)
        .ok()?
        .get(lrgp::protocol::KEY_NONCE)
        .and_then(|value| match value {
            rmpv::Value::Binary(bytes) => Some(bytes.clone()),
            _ => None,
        })
}

/// Whether this LRGP nonce has already been durably accepted for the local
/// session. Comparing the nonce rather than the full envelope prevents a
/// replay from evading restart protection by changing payload bytes while
/// retaining the same protocol nonce.
pub fn has_game_nonce(pool: &DbPool, session_id: &str, identity_id: &str, nonce: &[u8]) -> bool {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let mut statement = match conn.prepare(
        "SELECT envelope_mp FROM app_actions
         WHERE session_id = ?1 AND identity_id = ?2 AND envelope_mp IS NOT NULL",
    ) {
        Ok(statement) => statement,
        Err(_) => return false,
    };
    let packed = match statement.query_map(params![session_id, identity_id], |row| {
        row.get::<_, Vec<u8>>(0)
    }) {
        Ok(rows) => rows,
        Err(_) => return false,
    };
    packed
        .filter_map(Result::ok)
        .any(|existing| packed_game_nonce(&existing).as_deref() == Some(nonce))
}

/// Returns the packed LRGP envelope for the active identity's most recent
/// outbound action in this session. Used by the manual "Resend last move"
/// path so we re-transmit the same envelope rather than re-dispatching.
pub fn get_last_outbound_envelope_for_session(
    pool: &DbPool,
    session_id: &str,
    identity_id: &str,
) -> Option<Vec<u8>> {
    let conn = pool.get().ok()?;
    conn.query_row(
        "SELECT envelope_mp FROM app_actions
         WHERE session_id = ?1 AND identity_id = ?2 AND sender = ?2 AND envelope_mp IS NOT NULL
         ORDER BY action_num DESC LIMIT 1",
        params![session_id, identity_id],
        |row| row.get::<_, Option<Vec<u8>>>(0),
    )
    .ok()
    .flatten()
}

pub fn get_game_actions(
    pool: &DbPool,
    session_id: &str,
    identity_id: &str,
) -> Vec<serde_json::Value> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut stmt = match conn.prepare(
        "SELECT * FROM app_actions WHERE session_id = ?1 AND identity_id = ?2 ORDER BY action_num ASC"
    ) { Ok(s) => s, Err(_) => return vec![] };

    stmt.query_map(params![session_id, identity_id], |row| {
        let payload_str: String = row.get::<_, String>(4).unwrap_or_else(|_| "{}".into());
        let payload: serde_json::Value =
            serde_json::from_str(&payload_str).unwrap_or(serde_json::json!({}));
        Ok(serde_json::json!({
            "session_id": row.get::<_, String>(0)?,
            "identity_id": row.get::<_, String>(1).unwrap_or_default(),
            "action_num": row.get::<_, i64>(2)?,
            "command": row.get::<_, String>(3)?,
            "payload": payload,
            "sender": row.get::<_, String>(5)?,
            "timestamp": row.get::<_, f64>(6)?,
        }))
    })
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

pub fn get_game_action_count(pool: &DbPool, session_id: &str, identity_id: &str) -> i64 {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return 0,
    };
    conn.query_row(
        "SELECT COUNT(*) FROM app_actions WHERE session_id = ?1 AND identity_id = ?2",
        params![session_id, identity_id],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

pub fn mark_game_read(pool: &DbPool, session_id: &str, identity_id: &str) {
    let Some(conn) = pool.get().or_report("mark_game_read") else {
        return;
    };
    conn.execute(
        "UPDATE app_sessions SET unread = 0 WHERE session_id = ?1 AND identity_id = ?2",
        params![session_id, identity_id],
    )
    .or_report("mark_game_read");
}

pub fn delete_game_session(pool: &DbPool, session_id: &str, identity_id: &str) -> bool {
    let Some(mut conn) = pool.get().or_report("delete_game_session") else {
        return false;
    };
    let Some(tx) = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .or_report("delete_game_session")
    else {
        return false;
    };
    let Some(status) = tx
        .query_row(
            "SELECT status FROM app_sessions WHERE session_id = ?1 AND identity_id = ?2",
            params![session_id, identity_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .or_report("delete_game_session")
    else {
        return false;
    };
    if !status.is_some_and(|status| matches!(status.as_str(), "completed" | "declined" | "expired"))
    {
        return false;
    }
    if tx
        .execute(
            "DELETE FROM app_actions WHERE session_id = ?1 AND identity_id = ?2",
            params![session_id, identity_id],
        )
        .or_report("delete_game_session")
        .is_none()
    {
        return false;
    }
    if tx
        .execute(
            "DELETE FROM app_sessions WHERE session_id = ?1 AND identity_id = ?2",
            params![session_id, identity_id],
        )
        .or_report("delete_game_session")
        .is_none()
    {
        return false;
    }
    tx.commit().or_report("delete_game_session").is_some()
}

fn row_to_identity(row: &rusqlite::Row<'_>) -> rusqlite::Result<IdentityRecord> {
    Ok(IdentityRecord {
        hash: row.get::<_, String>(0)?,
        lxmf_hash: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        nickname: row.get::<_, String>(2).unwrap_or_default(),
        display_name: row.get::<_, String>(3).unwrap_or_default(),
        status: row.get::<_, String>(4).unwrap_or_default(),
        created_at: row.get::<_, f64>(5)?,
        last_used: row.get::<_, Option<f64>>(6)?,
        is_active: row.get::<_, i64>(7).unwrap_or(0) != 0,
        propagation_node: row.get::<_, String>(8).unwrap_or_default(),
        propagation_enabled: row.get::<_, i64>(9).unwrap_or(0) != 0,
        propagation_mode: row
            .get::<_, String>(10)
            .unwrap_or_else(|_| "auto".to_string()),
        propagation_auto_favor_static: row.get::<_, i64>(11).unwrap_or(1) != 0,
    })
}

fn row_to_contact(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContactRow> {
    Ok(ContactRow {
        dest_hash: row.get::<_, String>(0)?,
        identity_id: row.get::<_, String>(1).unwrap_or_default(),
        display_name: row.get::<_, Option<String>>(2)?,
        identity_pubkey: row.get::<_, Option<String>>(3)?,
        first_seen: row.get::<_, Option<f64>>(4)?,
        last_seen: row.get::<_, Option<f64>>(5)?,
        trust: row.get::<_, String>(6).unwrap_or("pending".into()),
        notes: row.get::<_, String>(7).unwrap_or_default(),
        services: parse_peer_services(row.get::<_, String>(8).unwrap_or_default()),
        kind: row
            .get::<_, String>(9)
            .unwrap_or_else(|_| CONTACT_KIND_PERSON.into()),
        caps: parse_contact_caps(&row.get::<_, String>(10).unwrap_or_default()),
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    let attachment_name = row.get::<_, String>(12).unwrap_or_default();
    let attachment_stored_name = row.get::<_, String>(13).unwrap_or_default();
    let image_name = row.get::<_, String>(14).unwrap_or_default();
    let image_stored_name = row.get::<_, String>(15).unwrap_or_default();
    let audio_mode = row
        .get::<_, Option<i64>>(MESSAGE_AUDIO_MODE_COLUMN_INDEX)?
        .and_then(|mode| u8::try_from(mode).ok());
    let audio_stored_name = row
        .get::<_, String>(MESSAGE_AUDIO_STORED_NAME_COLUMN_INDEX)
        .unwrap_or_default();
    // By name: databases an earlier split build migrated order these two apart.
    let renderer = row
        .get::<_, Option<i64>>("renderer")?
        .and_then(|renderer| u8::try_from(renderer).ok());
    let paper_uri = row.get::<_, Option<String>>("paper_uri")?;
    let thread = row.get::<_, String>("thread")?;

    // Reshape flat columns to nested `msg.image` / `msg.attachments`.
    let image =
        (!image_stored_name.is_empty()).then(|| message_file(image_name, image_stored_name));
    let attachments = (!attachment_stored_name.is_empty())
        .then(|| vec![message_file(attachment_name, attachment_stored_name)]);
    let audio = audio_mode.map(|mode| {
        if audio_stored_name.is_empty() || audio_stored_name == ATTACHMENT_UNAVAILABLE_STORED_NAME {
            MessageAudio {
                mode,
                stored_name: None,
                supported: false,
                unavailable: true,
            }
        } else {
            MessageAudio {
                mode,
                stored_name: Some(audio_stored_name),
                supported: mode == 0x10 || mode == 0x03,
                unavailable: false,
            }
        }
    });

    Ok(Message {
        id: row.get::<_, String>(0)?,
        source: row.get::<_, String>(1)?,
        destination: row.get::<_, String>(2)?,
        content: row.get::<_, String>(3).unwrap_or_default(),
        title: row.get::<_, String>(4).unwrap_or_default(),
        timestamp: row.get::<_, f64>(5)?,
        state: row.get::<_, String>(6).unwrap_or("unknown".into()),
        direction: row.get::<_, String>(7).unwrap_or("outbound".into()),
        rtt_ms: row.get::<_, Option<f64>>(8)?,
        hops: row.get::<_, Option<i64>>(9)?,
        path: row.get::<_, Option<String>>(10)?,
        identity_id: row.get::<_, String>(11).unwrap_or_default(),
        image,
        attachments,
        audio,
        reply_to_id: row.get::<_, String>(16).unwrap_or_default(),
        reply_to_preview: row.get::<_, String>(17).unwrap_or_default(),
        game_id: row.get::<_, String>(18).unwrap_or_default(),
        game_action: row.get::<_, String>(19).unwrap_or_default(),
        game_move_san: row.get::<_, String>(20).unwrap_or_default(),
        delivery_method: row.get::<_, Option<String>>(21)?,
        reactions: None,
        client_msg_id: row.get::<_, Option<String>>("client_msg_id")?,
        renderer,
        paper_uri,
        thread,
        results: None,
        copy_sent: row
            .get::<_, Option<bool>>("copy_sent")
            .ok()
            .flatten()
            .unwrap_or(false),
        retryable: row.get::<_, bool>("retryable").unwrap_or(false),
    })
}

fn message_file(filename: String, stored_name: String) -> MessageFile {
    let unavailable = stored_name == ATTACHMENT_UNAVAILABLE_STORED_NAME;
    MessageFile {
        filename,
        stored_name: (!unavailable).then_some(stored_name),
        unavailable,
    }
}

fn row_to_app_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<GameSession> {
    let metadata_str: String = row.get::<_, String>(7).unwrap_or_else(|_| "{}".into());
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_str).unwrap_or(serde_json::json!({}));
    let session_id = row.get::<_, String>(0)?;
    let identity_id = row.get::<_, String>(1).unwrap_or_default();
    let initiator = row.get::<_, String>(5).unwrap_or_default();
    let view = game_view(&metadata);

    Ok(GameSession {
        game_id: session_id.clone(),
        session_id,
        identity_id: identity_id.clone(),
        my_lxmf_hash: identity_id,
        app_id: row.get::<_, String>(2)?,
        app_version: row.get::<_, i64>(3).unwrap_or(1),
        contact_hash: row.get::<_, String>(4)?,
        initiator: initiator.clone(),
        challenger: initiator,
        status: row.get::<_, String>(6).unwrap_or("pending".into()),
        metadata,
        unread: row.get::<_, i64>(8).unwrap_or(0),
        created_at: row.get::<_, f64>(9).unwrap_or(0.0),
        updated_at: row.get::<_, f64>(10).unwrap_or(0.0),
        last_action_at: row.get::<_, f64>(11).unwrap_or(0.0),
        view,
    })
}

/// Lifts the metadata keys the apps read; a non-object lifts nothing.
fn game_view(metadata: &serde_json::Value) -> GameView {
    let Some(meta) = metadata.as_object() else {
        return GameView::default();
    };
    let lift = |key: &str| meta.get(key).cloned();
    GameView {
        state: lift("board"),
        turn: lift("turn"),
        first_turn: lift("first_turn"),
        my_marker: lift("my_marker"),
        winner: lift("winner"),
        terminal: lift("terminal"),
        draw_offered: lift("draw_offered"),
        draw_offered_by: lift("draw_offered_by"),
        move_count: lift("move_count"),
        cancelled_by_initiator: lift("cancelled_by_initiator"),
        delivery_state: lift("delivery_state"),
        fen: lift("fen"),
        legal_moves: lift("legal_moves"),
        last_move: lift("last_move"),
        in_check: lift("in_check"),
        my_color: lift("my_color"),
        terminal_reason: lift("terminal_reason"),
        draw_offer_reason: lift("draw_offer_reason"),
    }
}

/// Rows as the apps receive them, for wire-shape assertions.
#[cfg(test)]
fn wire<T: serde::Serialize>(rows: Vec<T>) -> Vec<serde_json::Value> {
    rows.into_iter()
        .map(|row| serde_json::to_value(row).unwrap())
        .collect()
}

#[cfg(test)]
mod attachment_unavailable_tests {
    use super::*;

    #[test]
    fn unavailable_attachment_sentinel_survives_conversation_round_trip() {
        let manager = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        save_message(
            &pool,
            "unavailable-message",
            "source",
            "destination",
            "file",
            "",
            1.0,
            "delivered",
            "inbound",
            "identity",
            "report.bin",
            ATTACHMENT_UNAVAILABLE_STORED_NAME,
            "",
            "",
            "",
            "",
            Some("direct"),
        );

        let messages = wire(get_conversation(&pool, "source", "identity", 10));
        let attachment = messages[0]["attachments"][0].as_object().unwrap();
        assert_eq!(
            attachment
                .get("unavailable")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert!(attachment.get("stored_name").is_none());
    }
}

#[cfg(test)]
mod conversation_thread_tests {
    use super::*;

    const ME: &str = "identity";
    const PEER: &str = "11111111111111111111111111111111";
    const LOCAL: &str = "22222222222222222222222222222222";

    fn test_pool() -> DbPool {
        let manager = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    fn thread(byte: u8) -> String {
        hex::encode([byte; 32])
    }

    fn inbound(pool: &DbPool, id: &str, ts: f64, thread: &str) {
        try_save_message_with_audio(
            pool, id, PEER, LOCAL, id, "", ts, "received", "inbound", ME, "", "", "", "", "", "",
            None, None, "", None, thread,
        )
        .unwrap();
    }

    fn labels(pool: &DbPool) -> Vec<String> {
        conversation_threads(pool, ME, PEER)
            .unwrap()
            .iter()
            .map(|t| t.label.clone())
            .collect()
    }

    #[test]
    fn numbers_count_up_per_peer_and_are_never_reused() {
        let pool = test_pool();
        assert_eq!(next_conversation_thread_number(&pool, ME, PEER), 2);
        create_conversation_thread(&pool, ME, PEER, &thread(1), None).unwrap();
        create_conversation_thread(&pool, ME, PEER, &thread(2), Some("Trip plan")).unwrap();
        assert_eq!(labels(&pool), ["Main", "Conversation 2", "Trip plan"]);
        pool.get()
            .unwrap()
            .execute(
                "DELETE FROM conversation_threads WHERE thread = ?1",
                params![thread(2)],
            )
            .unwrap();
        assert_eq!(labels(&pool), ["Main", "Conversation 2"]);
        create_conversation_thread(&pool, ME, PEER, &thread(3), None).unwrap();
        assert_eq!(labels(&pool), ["Main", "Conversation 2", "Conversation 4"]);
        assert_eq!(next_conversation_thread_number(&pool, ME, "other"), 2);
    }

    #[test]
    fn a_contact_started_conversation_is_registered_unopened() {
        let pool = test_pool();
        inbound(&pool, "m1", 1.0, &thread(7));
        let threads = conversation_threads(&pool, ME, PEER).unwrap();
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[1].started_by, "contact");
        assert!(!threads[1].opened);
        assert_eq!(threads[1].unread, 1);
        assert_eq!(threads[1].last_message.as_deref(), Some("m1"));
        mark_conversation_thread_opened(&pool, ME, PEER, &thread(7));
        assert!(conversation_threads(&pool, ME, PEER).unwrap()[1].opened);
    }

    #[test]
    fn reads_and_marks_stay_in_their_conversation() {
        let pool = test_pool();
        inbound(&pool, "main", 1.0, "");
        inbound(&pool, "side", 2.0, &thread(9));
        let main = get_conversation_in_thread(&pool, PEER, "", ME, 10);
        assert_eq!(main.len(), 1);
        assert_eq!(main[0].id, "main");
        assert_eq!(get_conversation(&pool, PEER, ME, 10).len(), 2);

        mark_read(&pool, PEER, Some(""), ME);
        let unread: Vec<i64> = conversation_threads(&pool, ME, PEER)
            .unwrap()
            .iter()
            .map(|t| t.unread)
            .collect();
        assert_eq!(unread, [0, 1]);
    }

    #[test]
    fn labels_appear_only_once_a_peer_has_extra_conversations() {
        let pool = test_pool();
        inbound(&pool, "main", 1.0, "");
        assert_eq!(conversation_thread_display_label(&pool, ME, PEER, ""), None);
        create_conversation_thread(&pool, ME, PEER, &thread(4), Some("  Radio  ")).unwrap();
        assert_eq!(
            conversation_thread_display_label(&pool, ME, PEER, "").as_deref(),
            Some("Main")
        );
        assert_eq!(
            conversation_thread_display_label(&pool, ME, PEER, &thread(4)).as_deref(),
            Some("Radio")
        );
        assert!(
            create_conversation_thread(&pool, ME, PEER, &thread(5), Some(&"x".repeat(41))).is_err()
        );
        assert!(create_conversation_thread(&pool, ME, PEER, "XYZ", None).is_err());
    }
}

#[cfg(test)]
mod audio_message_tests {
    use super::*;

    fn test_pool() -> DbPool {
        let manager = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    #[test]
    fn first_class_audio_round_trips_without_becoming_an_attachment() {
        let pool = test_pool();
        save_message_with_audio(
            &pool,
            "audio-message",
            "source",
            "destination",
            "Voice message",
            "",
            1.0,
            "received",
            "inbound",
            "identity",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
            Some(0x10),
            "stored-audio.opus",
            Some(2),
            "",
        );

        let messages = wire(get_conversation(&pool, "source", "identity", 10));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["audio"]["mode"], 0x10);
        assert_eq!(messages[0]["audio"]["stored_name"], "stored-audio.opus");
        assert_eq!(messages[0]["audio"]["supported"], true);
        assert_eq!(messages[0]["renderer"], 2);
        assert!(messages[0]["attachments"].is_null());
        assert!(messages[0]["image"].is_null());
    }

    #[test]
    fn unknown_and_unavailable_audio_remain_visible_but_not_playable() {
        let pool = test_pool();
        for (id, mode, stored_name) in [
            ("unknown-audio", 0xfe, "opaque-audio.bin"),
            (
                "unavailable-audio",
                0x10,
                ATTACHMENT_UNAVAILABLE_STORED_NAME,
            ),
        ] {
            save_message_with_audio(
                &pool,
                id,
                "source",
                "destination",
                "Voice message",
                "",
                1.0,
                "received",
                "inbound",
                "identity",
                "",
                "",
                "",
                "",
                "",
                "",
                None,
                Some(mode),
                stored_name,
                None,
                "",
            );
        }

        let messages = wire(get_conversation(&pool, "source", "identity", 10));
        let unknown = messages
            .iter()
            .find(|message| message["id"] == "unknown-audio")
            .unwrap();
        assert_eq!(unknown["audio"]["mode"], 0xfe);
        assert_eq!(unknown["audio"]["stored_name"], "opaque-audio.bin");
        assert_eq!(unknown["audio"]["supported"], false);
        assert!(unknown["renderer"].is_null());

        let unavailable = messages
            .iter()
            .find(|message| message["id"] == "unavailable-audio")
            .unwrap();
        assert_eq!(unavailable["audio"]["mode"], 0x10);
        assert_eq!(unavailable["audio"]["unavailable"], true);
        assert_eq!(unavailable["audio"]["supported"], false);
        assert!(unavailable["audio"].get("stored_name").is_none());
    }

    #[test]
    fn audio_file_references_participate_in_every_message_cleanup_surface() {
        let pool = test_pool();
        for (id, source, identity, stored_name) in [
            ("one", "peer-a", "identity-a", "one.opus"),
            ("two", "peer-b", "identity-a", "two.opus"),
            ("three", "peer-c", "identity-b", "three.opus"),
        ] {
            save_message_with_audio(
                &pool,
                id,
                source,
                "destination",
                "Voice message",
                "",
                1.0,
                "received",
                "inbound",
                identity,
                "",
                "",
                "",
                "",
                "",
                "",
                None,
                Some(0x10),
                stored_name,
                None,
                "",
            );
        }

        let refs = get_identity_file_refs(&pool, "identity-a");
        assert_eq!(refs.len(), 2);
        assert!(refs.contains(&"one.opus".to_string()));
        assert!(refs.contains(&"two.opus".to_string()));

        assert_eq!(
            delete_conversation(&pool, "peer-a", "identity-a"),
            vec!["one.opus"]
        );
        assert_eq!(
            get_identity_file_refs(&pool, "identity-b"),
            vec!["three.opus"]
        );
    }
}

#[cfg(test)]
mod game_storage_tests {
    use super::*;
    use std::collections::HashMap;

    fn test_pool() -> DbPool {
        let manager = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    fn session() -> lrgp::session::Session {
        lrgp::session::Session {
            session_id: "0123456789abcdef".into(),
            identity_id: "11111111111111111111111111111111".into(),
            app_id: "ttt".into(),
            app_version: 1,
            contact_hash: "22222222222222222222222222222222".into(),
            initiator: "11111111111111111111111111111111".into(),
            status: "active".into(),
            metadata: HashMap::from([("board".into(), serde_json::json!("X________"))]),
            unread: 2,
            created_at: 10.0,
            updated_at: 20.0,
            last_action_at: 20.0,
        }
    }

    fn packed_envelope(nonce: [u8; lrgp::protocol::NONCE_BYTES], command: &str) -> Vec<u8> {
        let mut envelope = lrgp::protocol::Envelope::new();
        envelope.insert(
            lrgp::protocol::KEY_APP.into(),
            rmpv::Value::String("ttt.1".into()),
        );
        envelope.insert(
            lrgp::protocol::KEY_COMMAND.into(),
            rmpv::Value::String(command.into()),
        );
        envelope.insert(
            lrgp::protocol::KEY_SESSION.into(),
            rmpv::Value::String("0123456789abcdef".into()),
        );
        envelope.insert(
            lrgp::protocol::KEY_PAYLOAD.into(),
            rmpv::Value::Map(Vec::new()),
        );
        envelope.insert(
            lrgp::protocol::KEY_NONCE.into(),
            rmpv::Value::Binary(nonce.to_vec()),
        );
        lrgp::protocol::pack_to_bytes(&envelope).unwrap()
    }

    #[test]
    fn typed_sessions_round_trip_for_runtime_hydration() {
        let pool = test_pool();
        let expected = session();
        assert!(save_game_session(&pool, &expected));

        let loaded = load_game_sessions(&pool);
        assert_eq!(loaded.len(), 1);
        let actual = &loaded[0];
        assert_eq!(actual.session_id, expected.session_id);
        assert_eq!(actual.identity_id, expected.identity_id);
        assert_eq!(actual.contact_hash, expected.contact_hash);
        assert_eq!(actual.metadata, expected.metadata);
        assert_eq!(actual.unread, 2);
    }

    #[test]
    fn session_upsert_cannot_rebind_peer_or_initiator() {
        let pool = test_pool();
        let established = session();
        assert!(save_game_session(&pool, &established));

        let mut wrong_peer = established.clone();
        wrong_peer.contact_hash = "33333333333333333333333333333333".into();
        assert!(!save_game_session(&pool, &wrong_peer));

        let mut wrong_initiator = established.clone();
        wrong_initiator.initiator = established.contact_hash.clone();
        assert!(!save_game_session(&pool, &wrong_initiator));

        let stored = get_game_session(&pool, &established.session_id, &established.identity_id)
            .expect("established session remains available");
        assert_eq!(stored.contact_hash, established.contact_hash);
        assert_eq!(stored.initiator, established.initiator);
    }

    #[test]
    fn outbound_state_and_envelope_commit_and_roll_back_together() {
        let pool = test_pool();
        let original = session();
        assert!(save_game_session(&pool, &original));

        let mut advanced = original.clone();
        advanced
            .metadata
            .insert("board".into(), serde_json::json!("XO_______"));
        advanced.updated_at = 30.0;
        advanced.last_action_at = 30.0;
        let envelope = packed_envelope([5; lrgp::protocol::NONCE_BYTES], "move");
        let action_num = persist_outbound_game_action(
            &pool,
            &advanced,
            "move",
            "{}",
            &advanced.identity_id,
            30.0,
            &envelope,
        )
        .expect("durable outbox commit");

        assert_eq!(action_num, 0);
        assert_eq!(
            get_game_action_count(&pool, &advanced.session_id, &advanced.identity_id),
            1
        );
        assert_eq!(
            get_last_outbound_envelope_for_session(
                &pool,
                &advanced.session_id,
                &advanced.identity_id,
            ),
            Some(envelope)
        );
        assert_eq!(
            get_game_session(&pool, &advanced.session_id, &advanced.identity_id)
                .unwrap()
                .view
                .state,
            Some(serde_json::json!("XO_______"))
        );

        assert!(rollback_outbound_game_action(
            &pool,
            &advanced.session_id,
            &advanced.identity_id,
            action_num,
            Some(&original),
        ));
        assert_eq!(
            get_game_action_count(&pool, &advanced.session_id, &advanced.identity_id),
            0
        );
        assert_eq!(
            get_game_session(&pool, &advanced.session_id, &advanced.identity_id)
                .unwrap()
                .view
                .state,
            Some(serde_json::json!("X________"))
        );
    }

    #[test]
    fn failed_new_challenge_removes_its_session_and_outbox_entry() {
        let pool = test_pool();
        let mut challenge = session();
        challenge.status = "pending".into();
        let envelope = packed_envelope([6; lrgp::protocol::NONCE_BYTES], "challenge");
        let action_num = persist_outbound_game_action(
            &pool,
            &challenge,
            "challenge",
            "{}",
            &challenge.identity_id,
            10.0,
            &envelope,
        )
        .expect("durable challenge outbox commit");

        assert!(rollback_outbound_game_action(
            &pool,
            &challenge.session_id,
            &challenge.identity_id,
            action_num,
            None,
        ));
        assert!(get_game_session(&pool, &challenge.session_id, &challenge.identity_id).is_none());
        assert_eq!(
            get_game_action_count(&pool, &challenge.session_id, &challenge.identity_id),
            0
        );
    }

    #[test]
    fn append_allocates_without_replacing_and_tracks_nonces() {
        let pool = test_pool();
        let s = session();
        let envelope_a = packed_envelope([1; lrgp::protocol::NONCE_BYTES], "challenge");
        let envelope_b = packed_envelope([2; lrgp::protocol::NONCE_BYTES], "accept");

        let first = append_game_action(
            &pool,
            &s.session_id,
            &s.identity_id,
            "challenge",
            "{}",
            &s.identity_id,
            1.0,
            Some(&envelope_a),
        );
        let second = append_game_action(
            &pool,
            &s.session_id,
            &s.identity_id,
            "accept",
            "{}",
            &s.contact_hash,
            2.0,
            Some(&envelope_b),
        );

        assert_eq!(first, Some(0));
        assert_eq!(second, Some(1));
        assert_eq!(
            get_game_actions(&pool, &s.session_id, &s.identity_id).len(),
            2
        );
        assert!(has_game_nonce(
            &pool,
            &s.session_id,
            &s.identity_id,
            &[1; lrgp::protocol::NONCE_BYTES]
        ));
        assert!(!has_game_nonce(
            &pool,
            &s.session_id,
            &s.identity_id,
            &[9; lrgp::protocol::NONCE_BYTES]
        ));
    }

    #[test]
    fn inbound_nonce_replay_is_rejected_without_partial_state() {
        let pool = test_pool();
        let s = session();
        save_game_session(&pool, &s);
        let first = packed_envelope([7; lrgp::protocol::NONCE_BYTES], "move");
        let replay = packed_envelope([7; lrgp::protocol::NONCE_BYTES], "resign");

        assert_eq!(
            persist_inbound_game_action(
                &pool,
                &s.session_id,
                &s.identity_id,
                "move",
                "{}",
                &s.contact_hash,
                21.0,
                &first,
                Some(&s),
            ),
            Some(true)
        );
        assert_eq!(
            persist_inbound_game_action(
                &pool,
                &s.session_id,
                &s.identity_id,
                "resign",
                "{}",
                &s.contact_hash,
                22.0,
                &replay,
                Some(&s),
            ),
            None
        );
        assert_eq!(
            get_game_actions(&pool, &s.session_id, &s.identity_id).len(),
            1
        );
    }

    #[test]
    fn inbound_persistence_cannot_rebind_session_peer_or_app() {
        let pool = test_pool();
        let established = session();
        save_game_session(&pool, &established);

        let mut wrong_peer = established.clone();
        wrong_peer.contact_hash = "33333333333333333333333333333333".into();
        let peer_envelope = packed_envelope([3; lrgp::protocol::NONCE_BYTES], "move");
        assert_eq!(
            persist_inbound_game_action(
                &pool,
                &established.session_id,
                &established.identity_id,
                "move",
                "{}",
                &wrong_peer.contact_hash,
                23.0,
                &peer_envelope,
                Some(&wrong_peer),
            ),
            None
        );

        let mut wrong_app = established.clone();
        wrong_app.app_id = "chess".into();
        let app_envelope = packed_envelope([4; lrgp::protocol::NONCE_BYTES], "move");
        assert_eq!(
            persist_inbound_game_action(
                &pool,
                &established.session_id,
                &established.identity_id,
                "move",
                "{}",
                &established.contact_hash,
                24.0,
                &app_envelope,
                Some(&wrong_app),
            ),
            None
        );

        let stored = get_game_session(&pool, &established.session_id, &established.identity_id)
            .expect("established session remains available");
        assert_eq!(stored.app_id, "ttt");
        assert_eq!(stored.contact_hash, established.contact_hash);
        assert!(
            get_game_actions(&pool, &established.session_id, &established.identity_id).is_empty()
        );
    }

    #[test]
    fn inbound_persistence_requires_correlated_envelope_and_session_state() {
        let pool = test_pool();
        let established = session();
        assert!(save_game_session(&pool, &established));
        let move_envelope = packed_envelope([8; lrgp::protocol::NONCE_BYTES], "move");

        // The command supplied to storage must be the command authenticated
        // inside the exact packed envelope; callers cannot relabel an action.
        assert_eq!(
            persist_inbound_game_action(
                &pool,
                &established.session_id,
                &established.identity_id,
                "resign",
                "{}",
                &established.contact_hash,
                25.0,
                &move_envelope,
                Some(&established),
            ),
            None
        );

        // A state-less inbound record (the standard remote-error path) may
        // update only an already established, participant-bound session.
        let unknown_pool = test_pool();
        assert_eq!(
            persist_inbound_game_action(
                &unknown_pool,
                &established.session_id,
                &established.identity_id,
                "move",
                "{}",
                &established.contact_hash,
                25.0,
                &move_envelope,
                None,
            ),
            None
        );
        assert!(
            get_game_actions(
                &unknown_pool,
                &established.session_id,
                &established.identity_id,
            )
            .is_empty()
        );
    }

    #[test]
    fn deleting_a_session_removes_actions_in_the_same_operation() {
        let pool = test_pool();
        let mut s = session();
        s.status = "completed".into();
        save_game_session(&pool, &s);
        append_game_action(
            &pool,
            &s.session_id,
            &s.identity_id,
            "move",
            "{}",
            &s.contact_hash,
            2.0,
            None,
        );

        assert!(delete_game_session(&pool, &s.session_id, &s.identity_id));
        assert!(get_game_session(&pool, &s.session_id, &s.identity_id).is_none());
        assert!(get_game_actions(&pool, &s.session_id, &s.identity_id).is_empty());
    }

    #[test]
    fn active_session_cannot_be_removed_as_history() {
        let pool = test_pool();
        let s = session();
        assert!(save_game_session(&pool, &s));
        assert!(!delete_game_session(&pool, &s.session_id, &s.identity_id));
        assert!(get_game_session(&pool, &s.session_id, &s.identity_id).is_some());
    }
}

#[cfg(test)]
mod unread_breakdown_tests {
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    fn test_pool() -> DbPool {
        let mgr = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    // Test fixture mirrors the subset of message columns under assertion.
    #[allow(clippy::too_many_arguments)]
    fn insert_msg(
        pool: &DbPool,
        id: &str,
        source: &str,
        dest: &str,
        content: &str,
        ts: f64,
        state: &str,
        direction: &str,
        identity_id: &str,
    ) {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO messages (id, source, destination, content, title, timestamp, state, direction, identity_id)
             VALUES (?1, ?2, ?3, ?4, '', ?5, ?6, ?7, ?8)",
            params![id, source, dest, content, ts, state, direction, identity_id],
        )
        .unwrap();
    }

    fn insert_contact(pool: &DbPool, dest_hash: &str, display_name: &str, identity_id: &str) {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO contacts (dest_hash, identity_id, display_name, first_seen, last_seen)
             VALUES (?1, ?2, ?3, 0, 0)",
            params![dest_hash, identity_id, display_name],
        )
        .unwrap();
    }

    #[test]
    fn breakdown_empty_when_no_unread() {
        let pool = test_pool();
        let rows = get_unread_breakdown(&pool, "me");
        assert!(rows.is_empty());
    }

    #[test]
    fn title_only_search_and_fallback_are_identity_scoped() {
        let pool = test_pool();
        for (id, identity) in [("title-a", "meA"), ("title-b", "meB")] {
            insert_msg(
                &pool, id, "sender", identity, "", 1.0, "received", "inbound", identity,
            );
            pool.get()
                .unwrap()
                .execute(
                    "UPDATE messages SET title = 'Important title' WHERE id = ?1",
                    [id],
                )
                .unwrap();
        }
        let fts = wire(search_messages(&pool, "Important", "meA", 10));
        assert_eq!(fts.len(), 1);
        assert_eq!(fts[0]["id"], "title-a");
        // An unavailable FTS index must retain the same title/identity policy.
        pool.get()
            .unwrap()
            .execute("DROP TABLE messages_fts", [])
            .unwrap();
        let fallback = wire(search_messages(&pool, "Important", "meA", 10));
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0]["id"], "title-a");
        assert!(search_messages(&pool, "Important", "meC", 10).is_empty());
        let unread = get_unread_breakdown(&pool, "meA");
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].2, 1);
        assert_eq!(unread[0].3, "Important title");
    }

    #[test]
    fn breakdown_groups_by_sender_and_orders_by_timestamp_desc() {
        let pool = test_pool();
        insert_msg(
            &pool,
            "a1",
            "alice",
            "me",
            "hi1",
            100.0,
            "delivered",
            "inbound",
            "me",
        );
        insert_msg(
            &pool,
            "a2",
            "alice",
            "me",
            "hi2",
            200.0,
            "delivered",
            "inbound",
            "me",
        );
        insert_msg(
            &pool,
            "b1",
            "bob",
            "me",
            "hello",
            150.0,
            "delivered",
            "inbound",
            "me",
        );
        insert_msg(
            &pool, "o1", "me", "bob", "reply", 160.0, "sent", "outbound", "me",
        );
        insert_msg(
            &pool, "a0", "alice", "me", "read_me", 50.0, "read", "inbound", "me",
        );
        insert_contact(&pool, "alice", "Alice Display", "me");

        let rows = get_unread_breakdown(&pool, "me");
        assert_eq!(rows.len(), 2, "expected two unread senders, got {rows:?}");

        assert_eq!(rows[0].0, "alice");
        assert_eq!(rows[0].1, Some("Alice Display".to_string()));
        assert_eq!(rows[0].2, 2, "alice should have 2 unread");
        assert_eq!(rows[0].3, "hi2", "preview should be newest unread content");
        assert!((rows[0].4 - 200.0).abs() < f64::EPSILON);

        assert_eq!(rows[1].0, "bob");
        assert_eq!(rows[1].1, None, "bob has no contact row");
        assert_eq!(rows[1].2, 1);
        assert_eq!(rows[1].3, "hello");
    }

    #[test]
    fn breakdown_isolates_by_identity_id() {
        let pool = test_pool();
        insert_msg(
            &pool,
            "x1",
            "alice",
            "meA",
            "for A",
            100.0,
            "delivered",
            "inbound",
            "meA",
        );
        insert_msg(
            &pool,
            "x2",
            "alice",
            "meB",
            "for B",
            100.0,
            "delivered",
            "inbound",
            "meB",
        );

        let a = get_unread_breakdown(&pool, "meA");
        let b = get_unread_breakdown(&pool, "meB");
        let c = get_unread_breakdown(&pool, "meC");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].3, "for A");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].3, "for B");
        assert!(c.is_empty());
    }

    #[test]
    fn breakdown_excludes_outbound_and_read() {
        let pool = test_pool();
        insert_msg(
            &pool,
            "1",
            "alice",
            "me",
            "unread",
            100.0,
            "delivered",
            "inbound",
            "me",
        );
        insert_msg(
            &pool,
            "2",
            "alice",
            "me",
            "already_read",
            90.0,
            "read",
            "inbound",
            "me",
        );
        insert_msg(
            &pool, "3", "me", "alice", "outbound", 110.0, "sent", "outbound", "me",
        );

        let rows = get_unread_breakdown(&pool, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "alice");
        assert_eq!(rows[0].2, 1, "only the single unread inbound should count");
        assert_eq!(rows[0].3, "unread");
    }

    #[test]
    fn total_matches_sum_of_breakdown() {
        let pool = test_pool();
        insert_msg(
            &pool,
            "1",
            "alice",
            "me",
            "m",
            10.0,
            "delivered",
            "inbound",
            "me",
        );
        insert_msg(
            &pool,
            "2",
            "alice",
            "me",
            "m",
            11.0,
            "delivered",
            "inbound",
            "me",
        );
        insert_msg(
            &pool,
            "3",
            "bob",
            "me",
            "m",
            20.0,
            "delivered",
            "inbound",
            "me",
        );

        let rows = get_unread_breakdown(&pool, "me");
        let legacy_total: i64 = get_all_unread_counts(&pool, "me").values().sum();
        let breakdown_total: i64 = rows.iter().map(|(_, _, c, _, _)| *c).sum();
        assert_eq!(legacy_total, breakdown_total);
        assert_eq!(breakdown_total, 3);
    }

    #[test]
    fn identity_rows_are_never_written_without_an_identity() {
        let pool = test_pool();
        save_contact(&pool, "peer", Some("Peer"), "trusted", "");
        block_contact(&pool, "spammer", "Spammer", "");
        assert!(!enqueue_pending_blackhole(&pool, "spammer", "", None, None));
        hide_conversation(&pool, "peer", "");
        assert!(
            try_save_message(
                &pool, "orphan", "local", "peer", "hi", "", 1.0, "sent", "outbound", "", "", "",
                "", "", "", "", None,
            )
            .is_err()
        );
        let conn = pool.get().unwrap();
        for table in [
            "contacts",
            "blocked_contacts",
            "pending_blackholes",
            "hidden_conversations",
            "messages",
        ] {
            let rows: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE identity_id = ''"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0, "{table}");
        }
    }

    #[test]
    fn legacy_rows_are_backfilled_once_and_later_strays_stay_unclaimed() {
        let pool = test_pool();
        // Single-identity-era rows; current code never writes one.
        let legacy_contact = |dest_hash: &str| {
            pool.get()
                .unwrap()
                .execute(
                    "INSERT INTO contacts (dest_hash, display_name, trust, identity_id)
                     VALUES (?1, ?1, 'unknown', '')",
                    params![dest_hash],
                )
                .unwrap();
        };
        legacy_contact("legacy");
        backfill_identity_id(&pool, "first");
        assert!(get_contact(&pool, "legacy", "first").is_some());

        legacy_contact("stray");
        backfill_identity_id(&pool, "second");
        assert!(get_contact(&pool, "stray", "second").is_none());
    }

    #[test]
    fn clearing_without_an_active_identity_keeps_every_identity() {
        let pool = test_pool();
        save_message(
            &pool,
            "kept",
            "me",
            "peer",
            "content",
            "",
            10.0,
            "sent",
            "outbound",
            "me",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        save_contact(&pool, "peer", Some("Peer"), "unknown", "me");
        block_contact(&pool, "spammer", "Spammer", "other");

        clear_all_contacts(&pool, "");

        assert_eq!(get_conversation(&pool, "peer", "me", 10).len(), 1);
        assert_eq!(get_all_contacts(&pool, "me").len(), 1);
        assert!(is_blocked(&pool, "spammer", "other"));
    }

    #[test]
    fn refuses_a_schema_newer_than_this_build() {
        let pool = test_pool();
        pool.get()
            .unwrap()
            .execute(
                "UPDATE schema_version SET version = ?1",
                params![SCHEMA_VERSION + 1],
            )
            .unwrap();
        let error = init_schema(&pool).unwrap_err().to_string();
        assert!(error.contains("newer than this build"), "{error}");
    }

    #[test]
    fn an_unreadable_schema_version_is_refused_before_anything_is_written() {
        let dir = std::env::temp_dir().join(format!(
            "ratspeak-unreadable-schema-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        {
            let pool = init_pool(&dir).unwrap();
            init_schema(&pool).unwrap();
            pool.get()
                .unwrap()
                .execute_batch("UPDATE schema_version SET version = 'unreadable';")
                .unwrap();
        }
        let observer = Connection::open(dir.join(".ratspeak/ratspeak.db")).unwrap();
        let data_version = || -> i64 {
            observer
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .unwrap()
        };
        let before = data_version();

        let pool = init_pool(&dir).unwrap();
        let result = init_schema(&pool);

        assert_eq!(data_version(), before, "a write was committed");
        assert!(result.is_err(), "an unreadable version was read as fresh");
        drop(pool);
        drop(observer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_newer_database_is_refused_without_opening_it_for_writing() {
        let dir = std::env::temp_dir().join(format!(
            "ratspeak-newer-database-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        assert!(refuse_newer_database(&dir).is_ok(), "no database yet");
        {
            let pool = init_pool(&dir).unwrap();
            init_schema(&pool).unwrap();
        }
        assert!(refuse_newer_database(&dir).is_ok(), "this build's database");
        let path = dir.join(".ratspeak/ratspeak.db");
        {
            // A newer build that left WAL mode: opening it for writing would
            // convert the header back before any version check.
            let conn = Connection::open(&path).unwrap();
            let mode: String = conn
                .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
            conn.execute(
                "UPDATE schema_version SET version = ?1",
                params![SCHEMA_VERSION + 1],
            )
            .unwrap();
        }
        let bytes = std::fs::read(&path).unwrap();

        let error = refuse_newer_database(&dir).unwrap_err();

        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!dir.join(".ratspeak/ratspeak.db-wal").exists());
        let newer = error.downcast_ref::<NewerSchema>().expect("typed refusal");
        assert_eq!(
            (newer.found, newer.supported),
            (SCHEMA_VERSION + 1, SCHEMA_VERSION)
        );

        Connection::open(&path)
            .unwrap()
            .execute("UPDATE schema_version SET version = 'unreadable'", [])
            .unwrap();
        assert!(
            refuse_newer_database(&dir)
                .unwrap_err()
                .downcast_ref::<NewerSchema>()
                .is_none(),
            "an unreadable version is refused, not reported as newer"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_version_check_leaves_no_side_files_beside_a_wal_database() {
        // Characters a URI must escape, in a path the check opens as one.
        let name = if cfg!(windows) {
            "ratspeak side #files% 1"
        } else {
            "ratspeak side #files% ?1"
        };
        let dir =
            std::env::temp_dir().join(format!("{name}-{}-{}", std::process::id(), now_unix_ms()));
        init_schema(&init_pool(&dir).unwrap()).unwrap();
        let ratspeak = dir.join(".ratspeak");
        let path = ratspeak.join("ratspeak.db");
        let side_files = || {
            ["ratspeak.db-wal", "ratspeak.db-shm", "ratspeak.db-journal"]
                .into_iter()
                .filter(|name| ratspeak.join(name).exists())
                .collect::<Vec<_>>()
        };
        assert_eq!(side_files(), Vec::<&str>::new(), "a closed database");
        let bytes = std::fs::read(&path).unwrap();

        refuse_newer_database(&dir).unwrap();

        assert_eq!(side_files(), Vec::<&str>::new());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        // While a newer writer still holds its change in the WAL, the check
        // reads through it rather than the file alone.
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(&format!(
                "PRAGMA wal_autocheckpoint=0;
                 UPDATE schema_version SET version = {};",
                SCHEMA_VERSION + 1
            ))
            .unwrap();
        assert!(ratspeak.join("ratspeak.db-wal").exists());
        let error = refuse_newer_database(&dir).unwrap_err();
        assert!(error.downcast_ref::<NewerSchema>().is_some(), "{error}");
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_interrupted_schema_creation_leaves_no_versionless_database() {
        let dir = std::env::temp_dir().join(format!(
            "ratspeak-interrupted-schema-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let pool = init_pool(&dir).unwrap();
        // Something the creation cannot get past, after the version table.
        pool.get()
            .unwrap()
            .execute_batch("CREATE VIEW channel_history AS SELECT 1 AS sequence;")
            .unwrap();

        assert!(init_schema(&pool).is_err());

        let conn = pool.get().unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let versioned: i64 = if tables > 0 {
            conn.query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
                .unwrap()
        } else {
            1
        };
        assert!(
            tables == 0 || versioned > 0,
            "a schema without its version was left behind"
        );
        drop(conn);
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pool_config_applies_size_and_cache() {
        let dir = std::env::temp_dir().join(format!(
            "ratspeak-pool-config-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let pool = init_pool_with(
            &dir,
            PoolConfig {
                max_size: 2,
                min_idle: Some(1),
                idle_timeout: None,
                cache_kib: Some(512),
            },
        )
        .unwrap();
        let cache: i64 = pool
            .get()
            .unwrap()
            .query_row("PRAGMA cache_size", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cache, -512);
        let wal_limit: i64 = pool
            .get()
            .unwrap()
            .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(wal_limit, WAL_SIZE_LIMIT_BYTES);
        assert_eq!(pool.max_size(), 2);
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_lxmf_message_id_can_exist_for_different_local_identities() {
        let pool = test_pool();
        let shared_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        save_message(
            &pool,
            shared_id,
            "identity-a-lxmf",
            "peer-b",
            "outbound copy",
            "",
            10.0,
            "propagated",
            "outbound",
            "identity-a",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("propagated"),
        );
        save_message(
            &pool,
            shared_id,
            "peer-a",
            "identity-b-lxmf",
            "inbound copy",
            "",
            20.0,
            "received",
            "inbound",
            "identity-b",
            "",
            "",
            "",
            "",
            "",
            "",
            None,
        );

        assert!(message_exists_for_identity(&pool, shared_id, "identity-a"));
        assert!(message_exists_for_identity(&pool, shared_id, "identity-b"));

        let conn = pool.get().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = ?1",
                params![shared_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        drop(conn);

        let identity_a = get_conversation(&pool, "peer-b", "identity-a", 10);
        let identity_b = get_conversation(&pool, "peer-a", "identity-b", 10);
        assert_eq!(identity_a.len(), 1);
        assert_eq!(identity_b.len(), 1);
        assert_eq!(identity_b[0].content, "inbound copy");
    }

    #[test]
    fn update_message_delivery_method_changes_existing_row() {
        let pool = test_pool();
        save_message(
            &pool,
            "msg",
            "me",
            "peer",
            "content",
            "",
            10.0,
            "sending",
            "outbound",
            "me",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );

        update_message_delivery_method(&pool, "msg", "me", "propagated");

        assert_eq!(
            get_message_delivery_method(&pool, "msg", "me").as_deref(),
            Some("propagated")
        );
    }

    #[test]
    fn outbound_state_updates_do_not_touch_inbound_duplicate_ids() {
        let pool = test_pool();
        let shared_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        save_message(
            &pool,
            shared_id,
            "me-a",
            "peer",
            "outbound",
            "",
            10.0,
            "sending",
            "outbound",
            "identity-a",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        save_message(
            &pool,
            shared_id,
            "peer",
            "me-b",
            "inbound",
            "",
            20.0,
            "received",
            "inbound",
            "identity-b",
            "",
            "",
            "",
            "",
            "",
            "",
            None,
        );

        update_message_state(&pool, shared_id, "identity-a", "delivered", Some(12.0));

        let conn = pool.get().unwrap();
        let inbound_state: String = conn
            .query_row(
                "SELECT state FROM messages WHERE id = ?1 AND identity_id = 'identity-b'",
                params![shared_id],
                |row| row.get(0),
            )
            .unwrap();
        let outbound_state: String = conn
            .query_row(
                "SELECT state FROM messages WHERE id = ?1 AND identity_id = 'identity-a'",
                params![shared_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(inbound_state, "received");
        assert_eq!(outbound_state, "delivered");
    }

    /// T1-14: state updates are identity-scoped — a delivery proof, method
    /// change, or cancel handled for identity A must not flip identity B's
    /// row with the same message hash.
    #[test]
    fn message_state_updates_are_identity_scoped() {
        let pool = test_pool();
        let shared_id = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        for identity in ["identity-a", "identity-b"] {
            save_message(
                &pool,
                shared_id,
                "me",
                "peer",
                "content",
                "",
                10.0,
                "sent",
                "outbound",
                identity,
                "",
                "",
                "",
                "",
                "",
                "",
                Some("direct"),
            );
        }

        update_message_state(&pool, shared_id, "identity-a", "delivered", Some(8.0));
        update_message_delivery_method(&pool, shared_id, "identity-a", "propagated");

        // Fresh connection per query: the test pool has max_size 1, so a held
        // checkout would starve the update calls below.
        let state_of = |identity: &str| -> String {
            pool.get()
                .unwrap()
                .query_row(
                    "SELECT state FROM messages WHERE id = ?1 AND identity_id = ?2",
                    params![shared_id, identity],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(state_of("identity-a"), "delivered");
        assert_eq!(state_of("identity-b"), "sent", "B's row must not flip");
        assert_eq!(
            get_message_delivery_method(&pool, shared_id, "identity-a").as_deref(),
            Some("propagated")
        );
        assert_eq!(
            get_message_delivery_method(&pool, shared_id, "identity-b").as_deref(),
            Some("direct")
        );
        let method_b: Option<String> = pool
            .get()
            .unwrap()
            .query_row(
                "SELECT delivery_method FROM messages WHERE id = ?1 AND identity_id = 'identity-b'",
                params![shared_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(method_b.as_deref(), Some("direct"));

        assert!(
            !cancel_outbound_message_state(&pool, shared_id, "identity-a"),
            "A's row is terminal now"
        );
        assert!(cancel_outbound_message_state(
            &pool,
            shared_id,
            "identity-b"
        ));
        assert_eq!(state_of("identity-a"), "delivered");
        assert_eq!(state_of("identity-b"), "cancelled");
    }

    #[test]
    fn cancel_outbound_message_state_only_cancels_non_terminal_outbound_rows() {
        let pool = test_pool();
        save_message(
            &pool,
            "cancel-me",
            "me",
            "peer",
            "pending",
            "",
            10.0,
            "sent",
            "outbound",
            "identity-a",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        save_message(
            &pool,
            "already-done",
            "me",
            "peer",
            "done",
            "",
            11.0,
            "delivered",
            "outbound",
            "identity-a",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        save_message(
            &pool,
            "inbound-row",
            "peer",
            "me",
            "incoming",
            "",
            12.0,
            "received",
            "inbound",
            "identity-a",
            "",
            "",
            "",
            "",
            "",
            "",
            None,
        );

        assert!(cancel_outbound_message_state(
            &pool,
            "cancel-me",
            "identity-a"
        ));
        assert!(!cancel_outbound_message_state(
            &pool,
            "already-done",
            "identity-a"
        ));
        assert!(!cancel_outbound_message_state(
            &pool,
            "inbound-row",
            "identity-a"
        ));

        let conn = pool.get().unwrap();
        let cancel_state: String = conn
            .query_row(
                "SELECT state FROM messages WHERE id = 'cancel-me'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let done_state: String = conn
            .query_row(
                "SELECT state FROM messages WHERE id = 'already-done'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let inbound_state: String = conn
            .query_row(
                "SELECT state FROM messages WHERE id = 'inbound-row'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cancel_state, "cancelled");
        assert_eq!(done_state, "delivered");
        assert_eq!(inbound_state, "received");
    }

    #[test]
    fn cleanup_stale_outbound_covers_every_durable_in_flight_state() {
        let pool = test_pool();
        let in_flight = [
            "pending",
            "outbound",
            "generating",
            "sending",
            "routing",
            "resolving",
            "propagating",
            "resending",
            "link_establishing",
            "sending_via_link",
            "resource_link_ready",
            "resource_advertised",
            "resource_transferring",
            "resource_waiting_for_proof",
            "reusing_direct_link",
            "reusing_backchannel",
            "sent",
        ];
        for (index, state) in in_flight.iter().enumerate() {
            save_message(
                &pool,
                &format!("stale-{index}"),
                "me",
                "peer",
                "stale",
                "",
                index as f64,
                state,
                "outbound",
                "identity-a",
                "",
                "",
                "",
                "",
                "",
                "",
                Some("direct"),
            );
        }
        cleanup_stale_outbound(&pool, "identity-a");
        let conn = pool.get().unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE identity_id = 'identity-a' AND state != 'failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn timeout_takes_a_late_proof_but_not_a_cancel() {
        let pool = test_pool();
        save_message(
            &pool,
            "timed-out",
            "me",
            "peer",
            "possibly left device",
            "",
            10.0,
            "timeout",
            "outbound",
            "identity-a",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        assert!(!cancel_outbound_message_state(
            &pool,
            "timed-out",
            "identity-a"
        ));
        let state: String = pool
            .get()
            .unwrap()
            .query_row(
                "SELECT state FROM messages WHERE id = 'timed-out'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "timeout");
        // A copy that left the device may still be proven.
        assert!(update_message_state(
            &pool,
            "timed-out",
            "identity-a",
            "delivered",
            Some(3.0)
        ));
    }

    #[test]
    fn observed_conversation_timestamp_appends_after_latest_message() {
        let pool = test_pool();
        save_message(
            &pool,
            "sent-first",
            "me",
            "echo",
            "ping",
            "",
            100.0,
            "sent",
            "outbound",
            "me",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("opportunistic"),
        );

        let observed = next_conversation_observed_timestamp(&pool, "echo", "me", 99.0);
        assert!(observed > 100.0);

        save_message(
            &pool,
            "reply-second",
            "echo",
            "me",
            "ping",
            "",
            observed,
            "received",
            "inbound",
            "me",
            "",
            "",
            "",
            "",
            "",
            "",
            None,
        );

        let messages = get_conversation(&pool, "echo", "me", 10);
        let ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["sent-first", "reply-second"]);
    }

    #[test]
    fn get_conversation_returns_latest_limited_messages_in_chronological_order() {
        let pool = test_pool();
        for i in 0..105 {
            let id = format!("msg-{i:03}");
            let content = format!("message {i}");
            save_message(
                &pool,
                &id,
                "me",
                "echo",
                &content,
                "",
                i as f64,
                "sent",
                "outbound",
                "me",
                "",
                "",
                "",
                "",
                "",
                "",
                Some("direct"),
            );
        }

        let messages = get_conversation(&pool, "echo", "me", 10);
        let ids: Vec<String> = messages.iter().map(|m| m.id.clone()).collect();
        let expected: Vec<String> = (95..105).map(|i| format!("msg-{i:03}")).collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn observed_conversation_timestamp_keeps_newer_observation() {
        let pool = test_pool();
        save_message(
            &pool,
            "old",
            "me",
            "peer",
            "old",
            "",
            100.0,
            "sent",
            "outbound",
            "me",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );

        let observed = next_conversation_observed_timestamp(&pool, "peer", "me", 101.0);
        assert!((observed - 101.0).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod migration_tests {
    fn client_outbound<'a>(
        msg_id: &'a str,
        identity_id: &'a str,
        client: Option<&'a str>,
    ) -> OutboundMessage<'a> {
        OutboundMessage {
            msg_id,
            identity_id,
            client_msg_id: client,
            source: "source",
            destination: "destination",
            content: "hello",
            timestamp: 1.0,
            delivery_method: "direct",
            resend: Resend {
                preference: "auto",
                profile: "message",
                message: b"signed parts",
            },
            ..OutboundMessage::default()
        }
    }
    fn identity_outbox_ids(pool: &DbPool, identity_id: &str) -> Vec<String> {
        outbox_rows(pool, identity_id)
            .unwrap()
            .into_iter()
            .map(|row| row.message_id)
            .collect()
    }

    use super::adopting_init_schema as init_schema;
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    fn empty_pool() -> DbPool {
        let mgr = SqliteConnectionManager::memory();
        r2d2::Pool::builder().max_size(1).build(mgr).unwrap()
    }

    fn read_schema_version(pool: &DbPool) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn test_fresh_db_initializes_at_current_schema_version() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);

        let conn = pool.get().unwrap();
        for table in [
            "schema_version",
            "identities",
            "contacts",
            "messages",
            "connection_history",
            "messages_fts",
            "channel_hubs",
            "channel_rooms",
            "channel_room_secrets",
            "channel_history",
            "channel_history_room_usage",
            "channel_room_state",
            "channel_participant_observations",
            "channel_hub_rooms",
            "channel_hub_grants",
            "channel_hub_klines",
            "lxmf_outbox",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists > 0, "expected table `{table}` after init_schema");
        }

        for index in [
            "idx_contacts_dest_identity",
            "idx_messages_identity_state",
            "idx_messages_source_identity",
            "idx_messages_dest_identity",
            "idx_channel_hubs_identity_recent",
            "idx_channel_rooms_identity_hub",
            "idx_channel_history_room_sequence",
            "idx_channel_history_identity_sequence",
            "idx_channel_history_identity_unread",
            "idx_channel_history_recorded_at",
            "idx_channel_participant_observations_room_recent",
            "idx_channel_participant_observations_age",
            "idx_identity_activity_identity_hash",
            "idx_messages_client_msg_id",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [index],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists > 0, "expected index `{index}` after init_schema");
        }

        let activity_cols = get_column_names(&conn, "identity_activity").unwrap();
        assert!(
            activity_cols
                .iter()
                .any(|c| c == "lxmf_compression_support"),
            "fresh schema should include LXMF compression capability metadata"
        );
        let room_state_cols = get_column_names(&conn, "channel_room_state").unwrap();
        assert!(
            room_state_cols.iter().any(|column| column == "topic"),
            "fresh schema should retain authenticated Channels room topics"
        );
        let message_cols = get_column_names(&conn, "messages").unwrap();
        assert_eq!(
            message_cols
                .get(MESSAGE_AUDIO_MODE_COLUMN_INDEX)
                .map(String::as_str),
            Some("audio_mode")
        );
        assert_eq!(
            message_cols
                .get(MESSAGE_AUDIO_STORED_NAME_COLUMN_INDEX)
                .map(String::as_str),
            Some("audio_stored_name")
        );
        assert_eq!(
            message_cols
                .get(MESSAGE_RENDERER_COLUMN_INDEX)
                .map(String::as_str),
            Some("renderer")
        );
        assert_eq!(
            message_cols
                .get(MESSAGE_CLIENT_MSG_ID_COLUMN_INDEX)
                .map(String::as_str),
            Some("client_msg_id")
        );
        assert_eq!(message_cols.len(), MESSAGE_COLUMN_COUNT);
    }

    #[test]
    fn test_init_schema_idempotent() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);

        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO identities (hash, created_at) VALUES ('abc', 0.0)",
                [],
            )
            .unwrap();
        }
        init_schema(&pool).unwrap();
        let count: i64 = pool
            .get()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM identities", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "data survives repeat init_schema calls");
    }

    /// T1-8: every user-data table must be wiped by factory reset, and every
    /// identity-scoped table covered by the delete_identity cascade — new
    /// tables cannot silently drift out of either list.
    #[test]
    fn test_reset_and_cascade_cover_all_user_data_tables() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        let conn = pool.get().unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                 AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        // schema_version survives reset by design; FTS shadow tables follow
        // `messages` via triggers plus the explicit rebuild after the wipe.
        for table in &tables {
            if table == "schema_version" || table.starts_with("messages_fts") {
                continue;
            }
            assert!(
                RESET_TABLES.contains(&table.as_str()),
                "table `{table}` is not wiped by factory reset — add it to RESET_TABLES or exempt it here"
            );
        }

        // identities itself is keyed by hash and deleted separately.
        for table in &tables {
            if table == "identities" || table.starts_with("messages_fts") {
                continue;
            }
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            if cols.iter().any(|c| c == "identity_id") {
                assert!(
                    IDENTITY_CASCADE.iter().any(|(label, _)| label == table),
                    "table `{table}` has identity_id but is missing from the delete_identity cascade"
                );
            }
        }
    }

    #[test]
    fn migration_43_adds_nullable_audio_mode_and_empty_storage_reference() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP INDEX idx_messages_client_msg_id;
                 DROP INDEX idx_messages_thread;
                 ALTER TABLE messages DROP COLUMN thread;
                 ALTER TABLE messages DROP COLUMN paper_uri;
                 ALTER TABLE messages DROP COLUMN client_msg_id;
                 ALTER TABLE messages DROP COLUMN renderer;
                 ALTER TABLE messages DROP COLUMN audio_stored_name;
                 ALTER TABLE messages DROP COLUMN audio_mode;
                 UPDATE schema_version SET version = 42;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        let columns = get_column_names(&conn, "messages").unwrap();
        assert_eq!(
            columns
                .get(MESSAGE_AUDIO_MODE_COLUMN_INDEX)
                .map(String::as_str),
            Some("audio_mode")
        );
        assert_eq!(
            columns
                .get(MESSAGE_AUDIO_STORED_NAME_COLUMN_INDEX)
                .map(String::as_str),
            Some("audio_stored_name")
        );
        assert_eq!(columns.len(), MESSAGE_COLUMN_COUNT);
        conn.execute(
            "INSERT INTO messages (
                id, source, destination, timestamp, identity_id
             ) VALUES ('pre-audio', 'source', 'destination', 1.0, 'identity')",
            [],
        )
        .unwrap();
        let defaults: (Option<i64>, String) = conn
            .query_row(
                "SELECT audio_mode, audio_stored_name FROM messages WHERE id = 'pre-audio'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(defaults, (None, String::new()));
    }

    const FINAL_STATES: [&str; 7] = [
        "delivered",
        "propagated",
        "failed",
        "cancelled",
        "rejected",
        "timeout",
        "paper",
    ];

    const PROOF_FINAL_STATES: [&str; 3] = ["delivered", "rejected", "paper"];

    const ENDED_STATES: [&str; 3] = ["failed", "cancelled", "timeout"];

    const STEP_GUARD_STATES: [&str; 8] = [
        "delivered",
        "propagated",
        "failed",
        "cancelled",
        "rejected",
        "timeout",
        "paper",
        "waiting",
    ];

    const NOT_RESUMED_STATES: [&str; 4] = ["failed", "cancelled", "timeout", "waiting"];

    const STALE_STATES: [&str; 18] = [
        "waiting",
        "pending",
        "outbound",
        "generating",
        "sending",
        "routing",
        "resolving",
        "propagating",
        "resending",
        "link_establishing",
        "sending_via_link",
        "resource_link_ready",
        "resource_advertised",
        "resource_transferring",
        "resource_waiting_for_proof",
        "reusing_direct_link",
        "reusing_backchannel",
        "sent",
    ];

    #[test]
    fn generated_lists_equal_the_shipped_literals() {
        assert_eq!(
            sql_list(OutboundState::is_final),
            "('delivered', 'propagated', 'failed', 'cancelled', 'rejected', 'timeout', 'paper')"
        );
        assert_eq!(
            sql_list(|state| !state.yields_to_proof()),
            "('delivered', 'rejected', 'paper')"
        );
        assert_eq!(outbox_ended_states(), "('failed', 'cancelled', 'timeout')");
        let mut stale = stale_outbound_states().collect::<Vec<_>>();
        stale.sort_unstable();
        let mut shipped = STALE_STATES;
        shipped.sort_unstable();
        assert_eq!(stale, shipped);
    }

    #[test]
    fn every_reader_treats_each_state_as_its_literal_list_does() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        // Without the trigger every state keeps its entry, so each list is tested alone.
        pool.get()
            .unwrap()
            .execute_batch(
                "PRAGMA foreign_keys=ON; DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;",
            )
            .unwrap();
        let mut next = 0;
        let mut in_state = |state: &str| {
            next += 1;
            let id = format!("m{next}");
            outbound(&pool, &id, "auto");
            pool.get()
                .unwrap()
                .execute(
                    "UPDATE messages SET state = ?1 WHERE id = ?2",
                    params![state, id],
                )
                .unwrap();
            id
        };
        let names = OutboundState::ALL
            .map(OutboundState::as_str)
            .into_iter()
            .chain(STALE_STATES)
            .chain(["unknown", "received", "resent"]);
        for name in names {
            let listed = |list: &[&str]| list.contains(&name);

            let id = in_state(name);
            assert_eq!(
                outbound_on_its_way(&pool, "identity", None, None).contains(&id),
                !listed(&FINAL_STATES),
                "{name} on its way"
            );
            assert_eq!(
                outbox_rows(&pool, "identity")
                    .unwrap()
                    .iter()
                    .any(|row| row.message_id == id),
                !listed(&NOT_RESUMED_STATES),
                "{name} resumed"
            );
            assert_eq!(
                retryable_outbox_row(&pool, "identity", &id)
                    .unwrap()
                    .is_some(),
                listed(&ENDED_STATES),
                "{name} retryable"
            );
            assert_eq!(
                update_message_state(&pool, &id, "identity", "routing", None),
                !listed(&STEP_GUARD_STATES),
                "{name} takes a step"
            );
            assert_eq!(
                update_message_state(&pool, &in_state(name), "identity", "failed", None),
                !listed(&FINAL_STATES),
                "{name} takes an ending"
            );
            assert!(
                !update_message_state(&pool, &in_state(name), "identity", "waiting", None),
                "{name}: only the decision parks a message"
            );
            assert_eq!(
                update_message_state(&pool, &in_state(name), "identity", "delivered", None),
                !listed(&PROOF_FINAL_STATES),
                "{name} takes a proof"
            );
            assert_eq!(
                cancel_outbound_message_state(&pool, &in_state(name), "identity"),
                !listed(&FINAL_STATES),
                "{name} cancels"
            );
            assert_eq!(
                restart_outbound_message(&pool, "identity", &in_state(name), "auto", "direct")
                    .unwrap()
                    .is_some(),
                listed(&ENDED_STATES),
                "{name} restarts"
            );

            let id = in_state(name);
            pool.get()
                .unwrap()
                .execute("DELETE FROM lxmf_outbox WHERE message_id = ?1", params![id])
                .unwrap();
            cleanup_stale_outbound(&pool, "identity");
            assert_eq!(
                state_of(&pool, &id) == "failed",
                listed(&STALE_STATES) || name == "failed",
                "{name} failed at start"
            );
        }
    }

    const NOW: f64 = 2_000_000.0;

    fn set_state(pool: &DbPool, id: &str, state: &str) {
        pool.get()
            .unwrap()
            .execute(
                "UPDATE messages SET state = ?1 WHERE id = ?2",
                params![state, id],
            )
            .unwrap();
    }

    fn set_entry(pool: &DbPool, id: &str, queued_at: f64, auto_sends: u32) {
        pool.get()
            .unwrap()
            .execute(
                "UPDATE lxmf_outbox SET queued_at = ?1, auto_sends = ?2 WHERE message_id = ?3",
                params![queued_at, auto_sends, id],
            )
            .unwrap();
    }

    /// `(queued_at, auto_sends, last_auto_at)` of an outbox entry.
    fn entry_of(pool: &DbPool, id: &str) -> (f64, u32, f64) {
        pool.get()
            .unwrap()
            .query_row(
                "SELECT queued_at, auto_sends, last_auto_at FROM lxmf_outbox WHERE message_id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    fn outbox_pool() -> DbPool {
        let mgr = SqliteConnectionManager::memory()
            .with_init(|conn| conn.execute_batch("PRAGMA foreign_keys=ON;"));
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    #[test]
    fn migration_50_adds_the_outbox_to_a_49_database() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        let fresh = get_column_names(&pool.get().unwrap(), "messages").unwrap();
        assert!(fresh.iter().any(|column| column == "client_msg_id"));
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;
                 DROP TABLE lxmf_outbox;
                 DROP INDEX idx_messages_client_msg_id;
                 ALTER TABLE messages DROP COLUMN client_msg_id;
                 INSERT INTO messages (id, source, destination, timestamp, state, direction, identity_id)
                 VALUES ('m1', 'me', 'peer', 1.0, 'failed', 'outbound', 'identity');
                 UPDATE schema_version SET version = 49;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        assert!(table_exists(&conn, "lxmf_outbox").unwrap());
        // SQLite appends an adopted column. Both column orders must read by name.
        let mut migrated = get_column_names(&conn, "messages").unwrap();
        assert_eq!(migrated.last().map(String::as_str), Some("client_msg_id"));
        let mut expected = fresh;
        migrated.sort();
        expected.sort();
        assert_eq!(migrated, expected);
        drop(conn);
        let messages = get_conversation(&pool, "peer", "identity", 10);
        assert_eq!(messages[0].state, "failed");
        assert!(!messages[0].retryable, "nothing stored to send again");
    }

    #[test]
    fn migration_51_adds_heard_propagation_nodes_to_a_50_database() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute_batch(
                "DROP TABLE propagation_nodes;
                 UPDATE schema_version SET version = 50;",
            )
            .unwrap();

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        assert!(save_propagation_node(&pool, "identity", &heard("aa", 1.0)));
        assert_eq!(
            load_propagation_nodes(&pool, "identity", 0.0, 10)
                .unwrap()
                .len(),
            1
        );
    }

    fn heard(hash: &str, last_seen: f64) -> HeardPropagationNode {
        HeardPropagationNode {
            dest_hash: hash.to_string(),
            app_data: last_seen.to_be_bytes().to_vec(),
            hops: Some(2),
            last_seen,
        }
    }

    #[test]
    fn production_and_split_profiles_converge_without_sharing_heard_nodes() {
        for (version, global) in [(51, false), (51, true), (52, true)] {
            let pool = outbox_pool();
            {
                let conn = pool.get().unwrap();
                conn.execute_batch("DROP TABLE propagation_nodes;
                    DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;
                    CREATE TRIGGER lxmf_outbox_settled AFTER UPDATE OF state ON messages
                    WHEN NEW.state IN ('delivered','failed','timeout','cancelled')
                    BEGIN DELETE FROM lxmf_outbox WHERE message_id = NEW.id AND identity_id = NEW.identity_id; END;").unwrap();
                if version == 51 {
                    conn.execute_batch(
                        "ALTER TABLE lxmf_outbox DROP COLUMN auto_sends;
                        ALTER TABLE lxmf_outbox DROP COLUMN last_auto_at;",
                    )
                    .unwrap();
                }
                if global {
                    conn.execute_batch("CREATE TABLE propagation_nodes(dest_hash TEXT PRIMARY KEY, app_data BLOB NOT NULL, hops INTEGER, last_seen REAL NOT NULL);
                        INSERT INTO propagation_nodes VALUES ('legacy',X'01',1,100.0);").unwrap();
                }
                conn.execute("UPDATE schema_version SET version=?1", [version])
                    .unwrap();
            }
            init_schema(&pool).unwrap();
            init_schema(&pool).unwrap();
            assert!(
                load_propagation_nodes(&pool, "a", 0.0, 10)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                load_propagation_nodes(&pool, "", 0.0, 10)
                    .unwrap()
                    .is_empty()
            );
            if global {
                let count: u8 = pool.get().unwrap().query_row(
                    "SELECT count(*) FROM propagation_nodes WHERE identity_id='' AND dest_hash='legacy'", [], |row| row.get(0)
                ).unwrap();
                assert_eq!(count, 1);
            }
            assert!(save_propagation_node(&pool, "a", &heard("same", 10.0)));
            assert!(save_propagation_node(&pool, "b", &heard("same", 100.0)));
            assert!(
                load_propagation_nodes(&pool, "a", 20.0, 10)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                load_propagation_nodes(&pool, "b", 0.0, 10).unwrap(),
                [heard("same", 100.0)]
            );
            outbound(&pool, "retained", "auto");
            set_entry(&pool, "retained", 100.0, 1);
            set_state(&pool, "retained", "failed");
            assert_eq!(entry_of(&pool, "retained").1, 1);
            set_state(&pool, "retained", "delivered");
            assert_eq!(
                pool.get()
                    .unwrap()
                    .query_row(
                        "SELECT count(*) FROM lxmf_outbox WHERE message_id='retained'",
                        [],
                        |r| r.get::<_, u8>(0)
                    )
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn heard_propagation_nodes_keep_the_newest_announce() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        assert!(save_propagation_node(
            &pool,
            "identity",
            &heard("aa", 100.0)
        ));
        save_propagation_node(&pool, "identity", &heard("aa", 50.0));
        assert_eq!(
            load_propagation_nodes(&pool, "identity", 0.0, 10).unwrap(),
            vec![heard("aa", 100.0)],
            "a delayed older announce never replaces a newer one"
        );

        let newer = HeardPropagationNode {
            hops: Some(1),
            ..heard("aa", 200.0)
        };
        save_propagation_node(&pool, "identity", &newer);
        assert_eq!(
            load_propagation_nodes(&pool, "identity", 0.0, 10).unwrap(),
            vec![newer]
        );
    }

    #[test]
    fn loading_heard_propagation_nodes_drops_stale_and_surplus_rows() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        for (hash, last_seen) in [("old", 10.0), ("a", 100.0), ("b", 300.0), ("c", 200.0)] {
            save_propagation_node(&pool, "identity", &heard(hash, last_seen));
        }

        let kept = load_propagation_nodes(&pool, "identity", 50.0, 2).unwrap();
        assert_eq!(kept, vec![heard("b", 300.0), heard("c", 200.0)]);
        assert_eq!(
            load_propagation_nodes(&pool, "identity", 0.0, 10).unwrap(),
            kept,
            "dropped rows are deleted, not just skipped"
        );
    }

    fn outbound(pool: &DbPool, id: &str, preference: &str) {
        save_outbound_message(
            pool,
            &OutboundMessage {
                msg_id: id,
                identity_id: "identity",
                source: "me",
                destination: "peer",
                content: "hi",
                timestamp: 1.0,
                delivery_method: "direct",
                resend: Resend {
                    preference,
                    profile: "message",
                    message: b"parts",
                },
                ..OutboundMessage::default()
            },
        )
        .unwrap();
    }

    fn state_of(pool: &DbPool, id: &str) -> String {
        pool.get()
            .unwrap()
            .query_row(
                "SELECT state FROM messages WHERE id = ?1 AND identity_id = 'identity'",
                params![id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn outbox_ids(pool: &DbPool) -> Vec<String> {
        let conn = pool.get().unwrap();
        let mut stmt = conn
            .prepare("SELECT message_id FROM lxmf_outbox ORDER BY message_id")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// A message sent a minute before `NOW`, in `state`.
    fn sent_a_minute_ago(pool: &DbPool, id: &str, state: &str) {
        outbound(pool, id, "auto");
        set_entry(pool, id, NOW - 60.0, 0);
        set_state(pool, id, state);
    }

    fn settle(
        pool: &DbPool,
        id: &str,
        can_wait: bool,
        keep_trying: bool,
        final_state: OutboundState,
    ) -> Option<(OutboundState, AfterFailure)> {
        settle_failure(
            pool,
            id,
            "identity",
            can_wait,
            keep_trying,
            NOW,
            final_state,
        )
        .map(|settled| (settled.state, settled.verdict))
    }

    #[test]
    fn a_network_failure_waits_and_any_other_fails() {
        use OutboundState::{Failed, Timeout, Waiting};
        let pool = outbox_pool();
        sent_a_minute_ago(&pool, "network", "routing");
        assert_eq!(
            settle_failure(&pool, "network", "identity", true, true, NOW, Failed),
            Some(Settled {
                state: Waiting,
                verdict: AfterFailure::Wait,
                destination: "peer".into(),
            })
        );
        assert_eq!(state_of(&pool, "network"), "waiting");
        assert_eq!(
            outbox_ids(&pool),
            ["network"],
            "what is sent again stays stored"
        );

        sent_a_minute_ago(&pool, "refused", "routing");
        assert_eq!(
            settle(&pool, "refused", false, true, Failed),
            Some((Failed, AfterFailure::Fail))
        );
        assert_eq!(state_of(&pool, "refused"), "failed");

        sent_a_minute_ago(&pool, "orphan", "sent");
        assert_eq!(
            settle(&pool, "orphan", true, true, Timeout),
            Some((Waiting, AfterFailure::Wait))
        );
        sent_a_minute_ago(&pool, "unowned", "sent");
        assert_eq!(
            settle(&pool, "unowned", false, true, Timeout),
            Some((Timeout, AfterFailure::Fail))
        );
        assert_eq!(state_of(&pool, "unowned"), "timeout");

        // Nothing stored to send again, an old send, a send woken too often.
        sent_a_minute_ago(&pool, "no-entry", "routing");
        pool.get()
            .unwrap()
            .execute("DELETE FROM lxmf_outbox WHERE message_id = 'no-entry'", [])
            .unwrap();
        assert_eq!(
            settle(&pool, "no-entry", true, true, Failed),
            Some((Failed, AfterFailure::Fail))
        );
        sent_a_minute_ago(&pool, "old", "routing");
        set_entry(&pool, "old", NOW - policy::WAIT_LIMIT_SECS, 0);
        assert_eq!(
            settle(&pool, "old", true, true, Failed),
            Some((Failed, AfterFailure::FailExpired))
        );
        sent_a_minute_ago(&pool, "spent", "routing");
        set_entry(&pool, "spent", NOW - 60.0, policy::WAKE_CAP);
        assert_eq!(
            settle(&pool, "spent", true, true, Failed),
            Some((Failed, AfterFailure::FailExhausted))
        );

        assert_eq!(settle(&pool, "no such message", true, true, Failed), None);
        assert_eq!(
            settle_failure(
                &pool,
                "network",
                "another identity",
                true,
                true,
                NOW,
                Failed
            ),
            None
        );
    }

    #[test]
    fn with_the_switch_off_every_failure_is_final() {
        use OutboundState::{Failed, Timeout};
        let pool = outbox_pool();
        for (id, can_wait, final_state) in [
            ("a", true, Failed),
            ("b", false, Failed),
            ("c", true, Timeout),
        ] {
            sent_a_minute_ago(&pool, id, "routing");
            assert_eq!(
                settle(&pool, id, can_wait, false, final_state),
                Some((final_state, AfterFailure::Fail))
            );
            assert_eq!(state_of(&pool, id), final_state.as_str());
        }
    }

    #[test]
    fn the_sweep_and_the_decision_agree_at_24_hours() {
        let pool = outbox_pool();
        let limit = policy::WAIT_LIMIT_SECS;
        for (n, (age, ends)) in [
            (limit - 3_600.0, false),
            (limit - 0.5, false),
            (limit, true),
            (limit + 0.5, true),
            (limit + 3_600.0, true),
        ]
        .into_iter()
        .enumerate()
        {
            let (parked, failing) = (format!("parked-{n}"), format!("failing-{n}"));
            for id in [&parked, &failing] {
                outbound(&pool, id, "auto");
                set_entry(&pool, id, NOW - age, 0);
            }
            set_state(&pool, &parked, "waiting");

            let swept = expire_waiting(&pool, "identity", NOW).unwrap();
            assert_eq!(swept.iter().any(|message| message.msg_id == parked), ends);
            assert_eq!(
                state_of(&pool, &parked),
                if ends { "failed" } else { "waiting" }
            );
            let verdict = settle(&pool, &failing, true, true, OutboundState::Failed)
                .unwrap()
                .1;
            assert_eq!(verdict == AfterFailure::FailExpired, ends, "age {age}");
            assert_eq!(verdict == AfterFailure::Wait, !ends, "age {age}");
        }
    }

    #[test]
    fn the_sweep_ends_only_this_identitys_waiting_messages() {
        let pool = outbox_pool();
        for (id, state) in [("parked", "waiting"), ("flying", "routing")] {
            outbound(&pool, id, "direct");
            set_entry(&pool, id, NOW - policy::WAIT_LIMIT_SECS, 3);
            set_state(&pool, id, state);
        }
        assert!(expire_waiting(&pool, "another", NOW).unwrap().is_empty());
        assert_eq!(
            expire_waiting(&pool, "identity", NOW).unwrap(),
            [ExpiredWait {
                msg_id: "parked".into(),
                destination: "peer".into(),
                delivery_method: Some("direct".into()),
            }]
        );
        assert_eq!(state_of(&pool, "parked"), "failed");
        assert_eq!(state_of(&pool, "flying"), "routing");
        assert_eq!(
            outbox_ids(&pool),
            ["flying", "parked"],
            "Retry can still send it"
        );
        assert!(expire_waiting(&pool, "identity", NOW).unwrap().is_empty());
    }

    #[test]
    fn a_parked_message_ignores_stale_steps_and_failure_reports() {
        let pool = outbox_pool();
        sent_a_minute_ago(&pool, "parked", "waiting");
        for state in OutboundState::ALL {
            if state.phase() == Phase::InFlight {
                assert!(
                    !update_message_state(&pool, "parked", "identity", state.as_str(), None),
                    "{}",
                    state.as_str()
                );
            }
        }
        for final_state in [OutboundState::Failed, OutboundState::Timeout] {
            for (can_wait, keep_trying) in [(true, true), (false, true), (true, false)] {
                assert_eq!(
                    settle(&pool, "parked", can_wait, keep_trying, final_state),
                    None
                );
            }
        }
        assert_eq!(state_of(&pool, "parked"), "waiting");
        assert_eq!(entry_of(&pool, "parked"), (NOW - 60.0, 0, 0.0));

        // A failure report does not reopen a message that settled either.
        sent_a_minute_ago(&pool, "done", "propagated");
        assert_eq!(
            settle(&pool, "done", true, true, OutboundState::Failed),
            None
        );
        assert_eq!(state_of(&pool, "done"), "propagated");
    }

    #[test]
    fn a_proof_a_deposit_and_a_cancel_still_replace_waiting() {
        let pool = outbox_pool();
        for outcome in ["delivered", "propagated", "rejected"] {
            sent_a_minute_ago(&pool, outcome, "waiting");
            assert!(
                update_message_state(&pool, outcome, "identity", outcome, None),
                "{outcome}"
            );
            assert_eq!(state_of(&pool, outcome), outcome);
        }
        assert!(
            outbox_ids(&pool).is_empty(),
            "a settled message is not sent again"
        );

        sent_a_minute_ago(&pool, "stopped", "waiting");
        assert!(cancel_outbound_message_state(&pool, "stopped", "identity"));
        assert_eq!(state_of(&pool, "stopped"), "cancelled");
        assert!(
            retryable_outbox_row(&pool, "identity", "stopped")
                .unwrap()
                .is_some()
        );
        assert!(
            outbound_on_its_way(&pool, "identity", None, None).is_empty(),
            "nothing is left to stop"
        );
        sent_a_minute_ago(&pool, "parked", "waiting");
        assert_eq!(
            outbound_on_its_way(&pool, "identity", None, None),
            ["parked"],
            "deleting its conversation stops a waiting message"
        );
    }

    #[test]
    fn retry_restarts_the_24_hours_and_the_wake_count() {
        let pool = outbox_pool();
        outbound(&pool, "m", "auto");
        set_entry(&pool, "m", 1.0, 7);
        pool.get()
            .unwrap()
            .execute("UPDATE lxmf_outbox SET last_auto_at = 99.0", [])
            .unwrap();

        set_state(&pool, "m", "waiting");
        assert_eq!(
            restart_outbound_message(&pool, "identity", "m", "direct", "direct").unwrap(),
            None,
            "Retry is for a message that ended"
        );
        assert_eq!(entry_of(&pool, "m"), (1.0, 7, 99.0));

        set_state(&pool, "m", "failed");
        assert_eq!(
            restart_outbound_message(&pool, "identity", "m", "direct", "direct").unwrap(),
            Some("failed".into())
        );
        let (queued_at, auto_sends, last_auto_at) = entry_of(&pool, "m");
        assert!(queued_at > 1.0, "the time to wait starts again");
        assert_eq!((auto_sends, last_auto_at), (0, 0.0));
    }

    #[test]
    fn migration_52_keeps_failed_rows_failed() {
        let pool = outbox_pool();
        let fresh = get_column_names(&pool.get().unwrap(), "lxmf_outbox").unwrap();
        assert_eq!(
            fresh[fresh.len() - 3..],
            ["auto_sends", "last_auto_at", "copy_sent"].map(String::from)
        );
        let states = [
            "failed",
            "timeout",
            "cancelled",
            "sending",
            "routing",
            "sent",
        ];
        for state in states {
            outbound(&pool, state, "auto");
            set_entry(&pool, state, 1_000.0, 0);
            set_state(&pool, state, state);
        }
        pool.get()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER lxmf_outbox_copy_sent;
                 ALTER TABLE lxmf_outbox DROP COLUMN auto_sends;
                 ALTER TABLE lxmf_outbox DROP COLUMN last_auto_at;
                 ALTER TABLE lxmf_outbox DROP COLUMN copy_sent;
                 UPDATE schema_version SET version = 51;",
            )
            .unwrap();

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        assert_eq!(
            get_column_names(&pool.get().unwrap(), "lxmf_outbox").unwrap(),
            fresh,
            "a migrated outbox orders its columns as a fresh one does"
        );
        for state in states {
            assert_eq!(state_of(&pool, state), state);
            assert_eq!(entry_of(&pool, state), (1_000.0, 0, 0.0));
        }
        let resumed = outbox_rows(&pool, "identity").unwrap();
        assert_eq!(
            resumed
                .iter()
                .map(|row| row.message_id.as_str())
                .collect::<Vec<_>>(),
            ["sending", "routing", "sent"],
            "what was on its way is sent again, as before"
        );
        for ended in ["failed", "timeout", "cancelled"] {
            assert!(
                retryable_outbox_row(&pool, "identity", ended)
                    .unwrap()
                    .is_some(),
                "{ended} keeps Retry"
            );
        }

        // A second start changes nothing.
        init_schema(&pool).unwrap();
        assert_eq!(
            get_column_names(&pool.get().unwrap(), "lxmf_outbox").unwrap(),
            fresh
        );
    }

    #[test]
    fn waiting_rows_are_not_resumed_and_a_wakes_unfinished_send_returns_to_waiting() {
        let pool = outbox_pool();
        // (id, state, wakes, state after the start, resumed)
        let rows = [
            ("parked", "waiting", 1, "waiting", false),
            ("woken", "routing", 2, "waiting", false),
            ("woken-sent", "sent", 1, "waiting", false),
            ("fresh", "routing", 0, "routing", true),
            ("ended", "failed", 3, "failed", false),
        ];
        for (id, state, wakes, _, _) in rows {
            outbound(&pool, id, "auto");
            set_entry(&pool, id, NOW - 60.0, wakes);
            set_state(&pool, id, state);
        }

        assert!(return_woken_to_waiting(&pool, "another").is_empty());
        let mut returned = return_woken_to_waiting(&pool, "identity");
        returned.sort_unstable();
        assert_eq!(returned, ["woken", "woken-sent"]);
        let resumed = outbox_rows(&pool, "identity").unwrap();
        for (id, _, wakes, after, is_resumed) in rows {
            assert_eq!(state_of(&pool, id), after, "{id}");
            assert_eq!(
                resumed.iter().any(|row| row.message_id == id),
                is_resumed,
                "{id}"
            );
            assert_eq!(
                entry_of(&pool, id),
                (NOW - 60.0, wakes, 0.0),
                "{id} keeps its clock"
            );
        }
        assert!(return_woken_to_waiting(&pool, "identity").is_empty());
    }

    /// A message to `peer`, sent by `preference`, of kind `profile`, `age` seconds before `NOW`.
    fn queued(
        pool: &DbPool,
        id: &str,
        peer: &str,
        preference: &str,
        profile: &str,
        age: f64,
        state: &str,
    ) {
        save_outbound_message(
            pool,
            &OutboundMessage {
                msg_id: id,
                identity_id: "identity",
                source: "me",
                destination: peer,
                content: "hi",
                timestamp: 1.0,
                delivery_method: "direct",
                resend: Resend {
                    preference,
                    profile,
                    message: id.as_bytes(),
                },
                ..OutboundMessage::default()
            },
        )
        .unwrap();
        set_entry(pool, id, NOW - age, 0);
        set_state(pool, id, state);
    }

    #[test]
    fn a_new_message_can_be_saved_waiting() {
        let pool = outbox_pool();
        save_outbound_message(
            &pool,
            &OutboundMessage {
                msg_id: "held",
                identity_id: "identity",
                source: "me",
                destination: "peer",
                waiting: true,
                resend: Resend {
                    preference: "auto",
                    profile: "message",
                    message: b"parts",
                },
                ..OutboundMessage::default()
            },
        )
        .unwrap();
        assert_eq!(state_of(&pool, "held"), "waiting");
        assert_eq!(outbox_ids(&pool), ["held"]);
        outbound(&pool, "sent", "auto");
        assert_eq!(state_of(&pool, "sent"), "sending");
    }

    #[test]
    fn waiting_queues_are_per_recipient_method_and_kind_oldest_first() {
        let pool = outbox_pool();
        // (id, recipient, method, kind, age, state)
        for (id, peer, preference, profile, age, state) in [
            ("a1", "alice", "auto", "message", 900.0, "waiting"),
            ("a2", "alice", "auto", "message", 800.0, "waiting"),
            ("a3", "alice", "auto", "message", 700.0, "routing"),
            ("a-file", "alice", "auto", "attachment", 850.0, "waiting"),
            ("a-direct", "alice", "direct", "message", 600.0, "waiting"),
            ("b-flying", "bob", "auto", "message", 950.0, "sent"),
            ("b1", "bob", "auto", "message", 500.0, "waiting"),
            ("c-flying", "carol", "auto", "message", 990.0, "routing"),
            ("c-ended", "carol", "auto", "message", 980.0, "failed"),
        ] {
            queued(&pool, id, peer, preference, profile, age, state);
        }
        set_entry(&pool, "a1", NOW - 900.0, 3);
        pool.get()
            .unwrap()
            .execute(
                "UPDATE lxmf_outbox SET last_auto_at = 77.0 WHERE message_id = 'a1'",
                [],
            )
            .unwrap();

        let queues = waiting_queues(&pool, "identity").unwrap();
        let summary = queues
            .iter()
            .map(|queue| {
                (
                    queue.head.message_id.as_str(),
                    queue.destination.as_str(),
                    queue.preference.as_str(),
                    queue.profile.as_str(),
                    queue.in_flight.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            [
                ("a1", "alice", "auto", "message", vec!["a3".to_string()]),
                ("a-file", "alice", "auto", "attachment", vec![]),
                ("a-direct", "alice", "direct", "message", vec![]),
                ("b1", "bob", "auto", "message", vec!["b-flying".to_string()]),
            ],
            "oldest head first; a queue with nothing waiting is not one"
        );
        let head = &queues[0];
        assert_eq!(
            (head.queued_at, head.auto_sends, head.last_auto_at),
            (NOW - 900.0, 3, 77.0)
        );
        assert_eq!(
            head.head,
            OutboxRow {
                message_id: "a1".into(),
                client_msg_id: None,
                preference: "auto".into(),
                profile: "message".into(),
                message: b"a1".to_vec(),
            }
        );
        assert!(waiting_queues(&pool, "another").unwrap().is_empty());
    }

    #[test]
    fn a_claim_takes_a_waiting_message_once_and_counts_the_wake() {
        let pool = outbox_pool();
        queued(&pool, "m", "alice", "auto", "message", 900.0, "waiting");
        pool.get()
            .unwrap()
            .execute("UPDATE messages SET rtt_ms = 12.0 WHERE id = 'm'", [])
            .unwrap();

        assert!(!claim_waiting(&pool, "another", "m", NOW, "direct"));
        assert!(claim_waiting(&pool, "identity", "m", NOW, "propagated"));
        assert_eq!(state_of(&pool, "m"), "sending");
        assert_eq!(entry_of(&pool, "m"), (NOW - 900.0, 1, NOW));
        let (method, rtt, preference): (String, Option<f64>, String) = pool
            .get()
            .unwrap()
            .query_row(
                "SELECT m.delivery_method, m.rtt_ms, o.preference FROM messages m
                 JOIN lxmf_outbox o ON o.message_id = m.id WHERE m.id = 'm'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (method.as_str(), rtt, preference.as_str()),
            ("propagated", None, "auto"),
            "the method of this attempt, and the method the user chose"
        );

        assert!(
            !claim_waiting(&pool, "identity", "m", NOW + 1.0, "direct"),
            "a second trigger finds it taken"
        );
        assert_eq!(entry_of(&pool, "m"), (NOW - 900.0, 1, NOW));
        for settled in ["failed", "cancelled", "delivered"] {
            set_state(&pool, "m", settled);
            assert!(
                !claim_waiting(&pool, "identity", "m", NOW, "direct"),
                "{settled}"
            );
        }
    }

    #[test]
    fn a_new_message_waits_behind_its_own_queue_only() {
        let pool = outbox_pool();
        let blocks = |peer: &str, preference: &str, profile: &str| {
            queue_blocks_new_send(&pool, "identity", peer, preference, profile)
        };
        assert!(!blocks("alice", "auto", "message"));

        queued(
            &pool, "parked", "alice", "auto", "message", 900.0, "waiting",
        );
        assert!(blocks("alice", "auto", "message"));
        assert!(
            !blocks("alice", "auto", "attachment"),
            "text never holds a file"
        );
        assert!(!blocks("alice", "direct", "message"));
        assert!(!blocks("bob", "auto", "message"));
        assert!(!queue_blocks_new_send(
            &pool, "another", "alice", "auto", "message"
        ));

        // A wake's send on its way holds its queue too; an ordinary send does not.
        queued(&pool, "fresh", "bob", "auto", "message", 800.0, "routing");
        assert!(!blocks("bob", "auto", "message"));
        set_entry(&pool, "fresh", NOW - 800.0, 1);
        assert!(blocks("bob", "auto", "message"));
        set_state(&pool, "fresh", "failed");
        assert!(
            !blocks("bob", "auto", "message"),
            "what ended holds nothing"
        );

        queued(
            &pool,
            "file",
            "carol",
            "auto",
            "attachment",
            700.0,
            "waiting",
        );
        assert!(
            !blocks("carol", "auto", "message"),
            "a file never holds text"
        );
        assert!(blocks("carol", "auto", "attachment"));
    }

    #[test]
    fn a_send_time_in_the_future_is_brought_back_to_now() {
        let pool = outbox_pool();
        for (id, queued_at) in [("ahead", NOW + 864_000.0), ("past", NOW - 60.0)] {
            outbound(&pool, id, "auto");
            set_entry(&pool, id, queued_at, 0);
        }
        outbound(&pool, "woken-ahead", "auto");
        set_entry(&pool, "woken-ahead", NOW - 60.0, 2);
        pool.get()
            .unwrap()
            .execute(
                "UPDATE lxmf_outbox SET last_auto_at = ?1 WHERE message_id = 'woken-ahead'",
                params![NOW + 3_600.0],
            )
            .unwrap();
        assert_eq!(clamp_future_queue_times(&pool, "another", NOW), 0);
        assert_eq!(clamp_future_queue_times(&pool, "identity", NOW), 2);
        assert_eq!(entry_of(&pool, "ahead").0, NOW);
        assert_eq!(entry_of(&pool, "past").0, NOW - 60.0);
        assert_eq!(
            entry_of(&pool, "woken-ahead"),
            (NOW - 60.0, 2, NOW),
            "a wake time ahead of the clock would keep the message from being woken"
        );

        // From here it waits its limit and no longer.
        let later = NOW + policy::WAIT_LIMIT_SECS;
        assert_eq!(
            settle_failure(
                &pool,
                "ahead",
                "identity",
                true,
                true,
                later,
                OutboundState::Failed
            )
            .map(|settled| settled.verdict),
            Some(AfterFailure::FailExpired)
        );
    }

    #[test]
    fn turning_waiting_off_ends_every_identitys_waiting_messages() {
        let pool = outbox_pool();
        save_message(
            &pool,
            "theirs",
            "other-me",
            "peer",
            "hi",
            "",
            2.0,
            "waiting",
            "outbound",
            "another",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        sent_a_minute_ago(&pool, "parked", "waiting");
        sent_a_minute_ago(&pool, "flying", "routing");
        sent_a_minute_ago(&pool, "ended", "cancelled");

        assert_eq!(
            fail_all_waiting(&pool).unwrap(),
            [
                ("identity".to_string(), "parked".to_string()),
                ("another".to_string(), "theirs".to_string())
            ]
        );
        assert_eq!(state_of(&pool, "parked"), "failed");
        assert_eq!(state_of(&pool, "flying"), "routing");
        assert_eq!(state_of(&pool, "ended"), "cancelled");
        assert!(fail_all_waiting(&pool).unwrap().is_empty());
    }

    #[test]
    fn an_incoming_copy_takes_a_waiting_message_out_of_the_wait() {
        let pool = outbox_pool();
        sent_a_minute_ago(&pool, "to-self", "waiting");
        set_entry(&pool, "to-self", NOW - policy::WAIT_LIMIT_SECS, 2);
        // A message to one's own address arrives under the id it was sent with.
        save_message(
            &pool,
            "to-self",
            "me",
            "peer",
            "hi",
            "",
            1.0,
            "received",
            "inbound",
            "identity",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        assert_eq!(state_of(&pool, "to-self"), "received");

        assert!(expire_waiting(&pool, "identity", NOW).unwrap().is_empty());
        assert!(fail_all_waiting(&pool).unwrap().is_empty());
        assert!(return_woken_to_waiting(&pool, "identity").is_empty());
        assert_eq!(state_of(&pool, "to-self"), "received");
    }

    #[test]
    fn the_outbox_trigger_matches_the_table() {
        assert!(OUTBOX_SCHEMA_SQL.contains(&format!(
            "WHEN NEW.state IN {}\nBEGIN",
            sql_list(OutboundState::clears_outbox)
        )));

        let pool = empty_pool();
        init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute_batch("PRAGMA foreign_keys=ON;")
            .unwrap();
        for state in OutboundState::ALL {
            let id = format!("m-{}", state.as_str());
            outbound(&pool, &id, "auto");
            pool.get()
                .unwrap()
                .execute(
                    "UPDATE messages SET state = ?1 WHERE id = ?2",
                    params![state.as_str(), id],
                )
                .unwrap();
            assert_eq!(
                outbox_ids(&pool).contains(&id),
                !state.clears_outbox(),
                "{}",
                state.as_str()
            );
        }
    }

    #[test]
    fn an_outbox_entry_stays_for_retry_until_the_message_settles() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute_batch("PRAGMA foreign_keys=ON;")
            .unwrap();
        let ended = ["cancelled", "failed", "timeout"];
        let settled = ["delivered", "propagated", "rejected"];
        for id in ended.iter().chain(&settled).chain(&["sent"]) {
            outbound(&pool, id, "auto");
            assert!(update_message_state(&pool, id, "identity", id, None));
        }
        assert_eq!(
            outbox_ids(&pool),
            ["cancelled", "failed", "sent", "timeout"]
        );
        let on_its_way = outbox_rows(&pool, "identity").unwrap();
        assert_eq!(
            on_its_way.len(),
            1,
            "a restart resumes only what is on its way"
        );
        assert_eq!(on_its_way[0].message_id, "sent");
        assert_eq!(on_its_way[0].message, b"parts");
        for id in ended {
            assert!(
                retryable_outbox_row(&pool, "identity", id)
                    .unwrap()
                    .is_some(),
                "{id}"
            );
        }
        for id in settled.iter().chain(&["sent"]) {
            assert!(
                retryable_outbox_row(&pool, "identity", id)
                    .unwrap()
                    .is_none(),
                "{id}"
            );
        }
        let conversation = get_conversation(&pool, "peer", "identity", 10);
        assert!(
            conversation
                .iter()
                .all(|message| { message.retryable == outbox_ids(&pool).contains(&message.id) })
        );

        assert_eq!(
            restart_outbound_message(&pool, "identity", "failed", "propagated", "propagated")
                .unwrap()
                .as_deref(),
            Some("failed")
        );
        assert_eq!(
            restart_outbound_message(&pool, "identity", "failed", "direct", "direct").unwrap(),
            None,
            "claimed once"
        );
        assert_eq!(state_of(&pool, "failed"), "sending");
        assert_eq!(
            get_message_delivery_method(&pool, "failed", "identity").as_deref(),
            Some("propagated")
        );
        let resumed = outbox_rows(&pool, "identity").unwrap();
        assert!(
            resumed
                .iter()
                .any(|row| row.message_id == "failed" && row.preference == "propagated")
        );
        assert_eq!(
            restart_outbound_message(&pool, "identity", "delivered", "auto", "direct").unwrap(),
            None,
            "a delivered message is never sent again"
        );

        pool.get()
            .unwrap()
            .execute(
                "DELETE FROM messages WHERE identity_id = ?1 AND id = ?2",
                params!["identity", "cancelled"],
            )
            .unwrap();
        assert!(
            !outbox_ids(&pool).contains(&"cancelled".to_string()),
            "goes with its message"
        );
    }

    #[test]
    fn a_proof_outranks_every_earlier_outcome() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        for prior in ["failed", "timeout", "cancelled", "propagated"] {
            outbound(&pool, prior, "auto");
            assert!(update_message_state(&pool, prior, "identity", prior, None));
            assert!(
                update_message_state(&pool, prior, "identity", "delivered", Some(12.0)),
                "{prior}"
            );
            assert_eq!(state_of(&pool, prior), "delivered");
            assert!(
                retryable_outbox_row(&pool, "identity", prior)
                    .unwrap()
                    .is_none()
            );
        }
        for settled in ["rejected", "paper"] {
            outbound(&pool, settled, "auto");
            assert!(update_message_state(
                &pool, settled, "identity", settled, None
            ));
            assert!(
                !update_message_state(&pool, settled, "identity", "delivered", None),
                "{settled}"
            );
        }
        outbound(&pool, "late", "auto");
        assert!(update_message_state(
            &pool, "late", "identity", "failed", None
        ));
        assert!(
            !update_message_state(&pool, "late", "identity", "sent", None),
            "nothing else leaves a settled state"
        );
        assert!(
            !update_message_state(&pool, "failed", "identity", "failed", None),
            "delivered stays delivered"
        );
    }

    #[test]
    fn startup_cleanup_spares_the_outbox_and_sent_messages() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        outbound(&pool, "queued", "auto");
        for (id, state, method) in [
            ("legacy", "routing", "direct"),
            ("left", "sent", "opportunistic"),
            ("linked", "sent", "direct"),
        ] {
            try_save_message_with_audio(
                &pool,
                id,
                "me",
                "peer",
                "hi",
                "",
                1.0,
                state,
                "outbound",
                "identity",
                "",
                "",
                "",
                "",
                "",
                "",
                Some(method),
                None,
                "",
                None,
                "",
            )
            .unwrap();
        }
        cleanup_stale_outbound(&pool, "identity");
        assert_eq!(
            state_of(&pool, "queued"),
            "sending",
            "the outbox sends it again"
        );
        assert_eq!(state_of(&pool, "legacy"), "failed");
        assert_eq!(
            state_of(&pool, "left"),
            "sent",
            "it left the device; it stays Sent"
        );
        assert_eq!(
            state_of(&pool, "linked"),
            "failed",
            "a Direct send had not been delivered"
        );
    }

    #[test]
    fn migration_49_adds_contact_kind_and_rsnode_tables() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER message_results_ad;
                 DROP TABLE message_results;
                 DROP TABLE rsnode_updates;
                 ALTER TABLE contacts DROP COLUMN caps;
                 ALTER TABLE contacts DROP COLUMN kind;
                 INSERT INTO contacts (dest_hash, identity_id, display_name, first_seen, last_seen)
                 VALUES ('node', 'identity', 'Node', 1.0, 1.0);
                 UPDATE schema_version SET version = 48;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        assert!(table_exists(&conn, "message_results").unwrap());
        assert!(table_exists(&conn, "rsnode_updates").unwrap());
        drop(conn);
        let contact = get_contact(&pool, "node", "identity").unwrap();
        assert_eq!(contact.kind, "person");
        assert!(contact.caps.is_empty());
        assert_eq!(contact.display_name.as_deref(), Some("Node"));
    }

    #[test]
    fn contact_kind_caps_and_rsnode_upgrade() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        assert!(
            !mark_contact_rsnode_device(&pool, "node", "identity"),
            "no contact, no upgrade"
        );
        save_contact(&pool, "node", Some("Node"), "trusted", "identity");
        let caps = vec!["rsnode.update".to_string(), "future".to_string()];
        assert!(set_contact_kind(&pool, "node", "identity", "device", &caps));
        assert!(mark_contact_rsnode_device(&pool, "node", "identity"));
        assert!(
            !mark_contact_rsnode_device(&pool, "node", "identity"),
            "already one"
        );
        let all = get_all_contacts(&pool, "identity");
        assert_eq!(all[0].kind, "device");
        assert_eq!(all[0].caps, ["rsnode.update", "future", "rsnode"]);
        assert!(add_contact_cap(&pool, "node", "identity", "x.y"));
        assert!(!add_contact_cap(&pool, "node", "identity", "x.y"));
        save_contact(&pool, "person", Some("P"), "trusted", "identity");
        assert!(
            !add_contact_cap(&pool, "person", "identity", "x.y"),
            "devices only"
        );
        // A later card is authoritative for kind and caps.
        assert!(set_contact_kind(&pool, "node", "identity", "person", &[]));
        assert_eq!(
            get_contact(&pool, "node", "identity").unwrap().kind,
            "person"
        );
    }

    #[test]
    fn message_results_ride_history_and_leave_with_their_message() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        for id in ["with", "without"] {
            try_save_message(
                &pool, id, "node", "me", "reply", "", 1.0, "received", "inbound", "identity", "",
                "", "", "", "", "", None,
            )
            .unwrap();
        }
        let results = serde_json::json!({"schema": 1, "command": "status"});
        assert!(save_message_results(&pool, "with", "identity", &results));
        let history = get_conversation(&pool, "node", "identity", 10);
        let by_id = |id: &str| history.iter().find(|m| m.id == id).unwrap().clone();
        assert_eq!(by_id("with").results, Some(results.clone()));
        assert!(by_id("without").results.is_none());
        assert_eq!(
            get_message_for_identity(&pool, "with", "identity")
                .unwrap()
                .results,
            Some(results)
        );
        assert!(get_conversation(&pool, "node", "other", 10).is_empty());
        pool.get()
            .unwrap()
            .execute("DELETE FROM messages WHERE id = 'with'", [])
            .unwrap();
        let left: i64 = pool
            .get()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM message_results", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn rsnode_updates_persist_by_contact_and_image() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        let mut row = RsnodeUpdateRow {
            contact: "aa".repeat(16),
            image_sha256: "bb".repeat(32),
            release: "1.0.1".into(),
            stage: "transfer".into(),
            sent: 0,
            total: 1_000,
            baseline: None,
            detail: String::new(),
            updated_at: 1.0,
        };
        assert!(save_rsnode_update(&pool, "identity", &row));
        row.sent = 420;
        row.baseline = Some("0102".into());
        row.updated_at = 2.0;
        assert!(save_rsnode_update(&pool, "identity", &row));
        let other = RsnodeUpdateRow {
            image_sha256: "cc".repeat(32),
            stage: "rolled_back".into(),
            ..row.clone()
        };
        assert!(save_rsnode_update(&pool, "identity", &other));
        assert_eq!(
            get_rsnode_update(&pool, "identity", &row.contact, &row.image_sha256),
            Some(row.clone())
        );
        let open = rsnode_updates_in_stages(&pool, "identity", &["transfer", "verify"]);
        assert_eq!(open, vec![row.clone()]);
        assert!(rsnode_updates_in_stages(&pool, "other", &["transfer"]).is_empty());
        // A bad contact or image hash never lands.
        let bad = RsnodeUpdateRow {
            contact: "short".into(),
            ..row
        };
        assert!(!save_rsnode_update(&pool, "identity", &bad));
    }

    /// A message of "identity", whose address is "me", to `destination`.
    fn sent_to(pool: &DbPool, id: &str, destination: &str, state: &str) {
        save_outbound_message(
            pool,
            &OutboundMessage {
                msg_id: id,
                identity_id: "identity",
                source: "me",
                destination,
                content: id,
                timestamp: 1.0,
                delivery_method: "direct",
                resend: Resend {
                    preference: "auto",
                    profile: "message",
                    message: b"parts",
                },
                ..OutboundMessage::default()
            },
        )
        .unwrap();
        set_state(pool, id, state);
    }

    #[test]
    fn unsettled_messages_to_ones_own_address_are_delivered_and_leave_the_outbox() {
        let pool = outbox_pool();
        // "received" is what a copy back from the Offline Inbox once wrote over the row.
        for state in ["sending", "routing", "sent", "waiting", "received"] {
            sent_to(&pool, state, "me", state);
        }
        for state in ["failed", "cancelled", "timeout"] {
            sent_to(&pool, state, "me", state);
        }
        sent_to(&pool, "to-peer", "peer", "routing");
        sent_to(&pool, "peer-waits", "peer", "waiting");
        save_message(
            &pool,
            "theirs",
            "other-me",
            "other-me",
            "hi",
            "",
            2.0,
            "routing",
            "outbound",
            "another",
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
        save_message(
            &pool, "from-me", "me", "me", "hi", "", 2.0, "received", "inbound", "identity", "", "",
            "", "", "", "", None,
        );

        let mut delivered = deliver_messages_to_self(&pool, "identity", "me");
        delivered.sort();
        assert_eq!(
            delivered,
            ["received", "routing", "sending", "sent", "waiting"]
        );
        for id in &delivered {
            assert_eq!(state_of(&pool, id), "delivered", "{id}");
        }
        assert_eq!(
            outbox_ids(&pool),
            ["cancelled", "failed", "peer-waits", "timeout", "to-peer"],
            "what ended can still be retried; nothing else to itself is sent again"
        );
        for kept in ["failed", "cancelled", "timeout"] {
            assert_eq!(state_of(&pool, kept), kept);
        }
        assert_eq!(state_of(&pool, "to-peer"), "routing");
        assert_eq!(state_of(&pool, "peer-waits"), "waiting");
        let state_in = |identity: &str, id: &str| -> String {
            pool.get()
                .unwrap()
                .query_row(
                    "SELECT state FROM messages WHERE id = ?1 AND identity_id = ?2",
                    params![id, identity],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(state_in("another", "theirs"), "routing");
        assert_eq!(state_in("identity", "from-me"), "received");
        let resumed = outbox_rows(&pool, "identity").unwrap();
        assert_eq!(
            resumed
                .iter()
                .map(|row| row.message_id.as_str())
                .collect::<Vec<_>>(),
            ["to-peer"]
        );
        assert!(deliver_messages_to_self(&pool, "identity", "me").is_empty());
    }

    #[test]
    fn the_conversation_with_ones_own_address_holds_only_its_own_messages() {
        let pool = outbox_pool();
        sent_to(&pool, "to-peer", "peer", "delivered");
        sent_to(&pool, "note", "me", "delivered");
        // The newest rows are the peer's, so one leaking into "me" would show.
        for (id, source, destination, timestamp, direction) in [
            ("from-my-device", "me", "me", 60.0, "inbound"),
            ("later-to-peer", "me", "peer", 70.0, "outbound"),
            ("from-peer", "peer", "me", 80.0, "inbound"),
        ] {
            let state = if direction == "inbound" {
                "received"
            } else {
                "delivered"
            };
            save_message(
                &pool,
                id,
                source,
                destination,
                "hi",
                "",
                timestamp,
                state,
                direction,
                "identity",
                "",
                "",
                "",
                "",
                "",
                "",
                None,
            );
        }
        let ids = |peer: &str| {
            get_conversation(&pool, peer, "identity", 10)
                .iter()
                .map(|message| message.id.clone())
                .collect::<Vec<_>>()
        };
        let newest =
            |peer: &str| conversation_threads(&pool, "identity", peer).unwrap()[0].timestamp;
        let clock =
            |peer: &str| next_conversation_observed_timestamp(&pool, peer, "identity", 10.0);
        assert_eq!(ids("me"), ["note", "from-my-device"]);
        assert_eq!(ids("peer"), ["to-peer", "later-to-peer", "from-peer"]);
        assert_eq!((newest("me"), newest("peer")), (Some(60.0), Some(80.0)));
        assert_eq!((clock("me"), clock("peer")), (60.001, 80.001));
        assert_eq!(clock("nobody"), 10.0);

        delete_conversation(&pool, "me", "identity");
        assert_eq!(ids("peer"), ["to-peer", "later-to-peer", "from-peer"]);
        assert!(ids("me").is_empty());
    }

    #[test]
    fn migration_50_adds_the_outbox_to_a_46_database() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;
                 DROP TABLE lxmf_outbox;
                 DROP INDEX idx_messages_client_msg_id;
                 ALTER TABLE messages DROP COLUMN client_msg_id;
                 UPDATE schema_version SET version = 46;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (id, source, destination, timestamp, identity_id, state, direction, renderer)
                 VALUES ('old', 'source', 'destination', 1.0, 'identity', 'sending', 'outbound', 2)",
                [],
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        let columns = get_column_names(&conn, "messages").unwrap();
        assert!(columns.iter().any(|column| column == "client_msg_id"));
        for name in [
            "lxmf_outbox",
            "idx_messages_client_msg_id",
            "lxmf_outbox_settled",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "`{name}` after migrating from 46");
        }
        drop(conn);
        assert!(outbox_rows(&pool, "identity").unwrap().is_empty());
        let messages = get_conversation(&pool, "destination", "identity", 10);
        assert_eq!(messages[0].renderer, Some(2));
        assert_eq!(messages[0].client_msg_id, None);
    }

    /// An earlier split build's own 46 carried the outbox and no renderer.
    #[test]
    fn migration_50_adds_the_renderer_to_an_early_split_46_database() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "ALTER TABLE messages DROP COLUMN renderer;
                 UPDATE schema_version SET version = 46;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (id, source, destination, timestamp, identity_id, state, direction, client_msg_id)
                 VALUES ('early', 'source', 'destination', 1.0, 'identity', 'sent', 'outbound', 'out_1')",
                [],
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        let columns = get_column_names(&conn, "messages").unwrap();
        assert!(columns.iter().any(|column| column == "renderer"));
        assert_eq!(
            columns
                .iter()
                .filter(|column| *column == "client_msg_id")
                .count(),
            1
        );
        drop(conn);
        let messages = get_conversation(&pool, "destination", "identity", 10);
        assert_eq!(messages[0].client_msg_id.as_deref(), Some("out_1"));
        assert_eq!(messages[0].renderer, None);
        assert_eq!(
            client_sent_message(&pool, "identity", "out_1").unwrap(),
            Some(("early".to_string(), "sent".to_string()))
        );
    }

    fn schema_object_exists(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
            [name],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    }

    fn assert_production_49_schema(conn: &Connection) {
        let messages = get_column_names(conn, "messages").unwrap();
        for column in ["paper_uri", "thread", "client_msg_id", "renderer"] {
            assert_eq!(
                messages.iter().filter(|name| *name == column).count(),
                1,
                "messages.{column}"
            );
        }
        let contacts = get_column_names(conn, "contacts").unwrap();
        assert!(contacts.iter().any(|column| column == "kind"));
        assert!(contacts.iter().any(|column| column == "caps"));
        for name in [
            "conversation_threads",
            "conversation_thread_counters",
            "idx_messages_thread",
            "message_results",
            "message_results_ad",
            "rsnode_updates",
            "lxmf_outbox",
            "lxmf_outbox_settled",
            "idx_messages_client_msg_id",
        ] {
            assert!(schema_object_exists(conn, name), "`{name}`");
        }
    }

    /// A split build's own 47 had the outbox; production's 47-49 came later.
    #[test]
    fn migration_50_brings_a_split_47_database_to_production_49() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP INDEX idx_messages_thread;
                 ALTER TABLE messages DROP COLUMN thread;
                 ALTER TABLE messages DROP COLUMN paper_uri;
                 DROP TABLE conversation_threads;
                 DROP TABLE conversation_thread_counters;
                 DROP TRIGGER message_results_ad;
                 DROP TABLE message_results;
                 DROP TABLE rsnode_updates;
                 ALTER TABLE contacts DROP COLUMN kind;
                 ALTER TABLE contacts DROP COLUMN caps;
                 UPDATE schema_version SET version = 47;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (id, source, destination, timestamp, identity_id, state, direction, client_msg_id)
                 VALUES ('split', 'source', 'destination', 1.0, 'identity', 'sent', 'outbound', 'out_1')",
                [],
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        assert_production_49_schema(&pool.get().unwrap());
        assert_eq!(
            client_sent_message(&pool, "identity", "out_1").unwrap(),
            Some(("split".to_string(), "sent".to_string()))
        );
    }

    /// Production 1.0.41 is at 49 with no outbox.
    #[test]
    fn migration_50_adds_the_outbox_to_a_production_49_database() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;
                 DROP TABLE lxmf_outbox;
                 DROP INDEX idx_messages_client_msg_id;
                 ALTER TABLE messages DROP COLUMN client_msg_id;
                 UPDATE schema_version SET version = 49;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (id, source, destination, timestamp, identity_id, state, direction, paper_uri, thread)
                 VALUES ('paper', 'source', 'destination', 1.0, 'identity', 'paper', 'outbound', 'lxm://abc', 'side')",
                [],
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        assert_production_49_schema(&conn);
        let kept: (Option<String>, String) = conn
            .query_row(
                "SELECT paper_uri, thread FROM messages WHERE id = 'paper'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kept, (Some("lxm://abc".to_string()), "side".to_string()));
    }

    #[test]
    fn a_fresh_database_has_production_49_and_the_outbox() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        assert_production_49_schema(&pool.get().unwrap());
    }

    #[test]
    fn migration_46_adds_nullable_renderer_and_keeps_rows() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;
                 DROP TABLE lxmf_outbox;
                 DROP INDEX idx_messages_client_msg_id;
                 DROP INDEX idx_messages_thread;
                 ALTER TABLE messages DROP COLUMN thread;
                 ALTER TABLE messages DROP COLUMN paper_uri;
                 ALTER TABLE messages DROP COLUMN client_msg_id;
                 ALTER TABLE messages DROP COLUMN renderer;
                 INSERT INTO messages (id, source, destination, content, timestamp, identity_id)
                 VALUES ('pre-renderer', 'source', 'destination', '**kept**', 1.0, 'identity');
                 UPDATE schema_version SET version = 45;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        let columns = get_column_names(&conn, "messages").unwrap();
        assert_eq!(
            columns
                .get(MESSAGE_RENDERER_COLUMN_INDEX)
                .map(String::as_str),
            Some("renderer")
        );
        assert_eq!(columns.len(), MESSAGE_COLUMN_COUNT);
        let kept: (String, Option<i64>) = conn
            .query_row(
                "SELECT content, renderer FROM messages WHERE id = 'pre-renderer'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kept, ("**kept**".to_string(), None));
        assert!(
            conn.execute(
                "UPDATE messages SET renderer = 256 WHERE id = 'pre-renderer'",
                []
            )
            .is_err()
        );
        drop(conn);
        let messages = get_conversation(&pool, "destination", "identity", 10);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].renderer.is_none());
    }

    #[test]
    fn an_outbox_entry_lasts_until_its_message_settles() {
        let pool = outbox_pool();
        save_outbound_message(&pool, &client_outbound("m1", "idA", Some("out_1"))).unwrap();
        let rows = outbox_rows(&pool, "idA").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].client_msg_id.as_deref(), Some("out_1"));
        assert_eq!(rows[0].preference, "auto");
        assert_eq!(rows[0].profile, "message");
        assert_eq!(rows[0].message, b"signed parts");

        assert!(update_message_state(&pool, "m1", "idA", "sent", None));
        assert_eq!(
            identity_outbox_ids(&pool, "idA"),
            ["m1"],
            "sent is not settled"
        );
        for terminal in [
            "delivered",
            "propagated",
            "failed",
            "cancelled",
            "rejected",
            "timeout",
        ] {
            let id = format!("m-{terminal}");
            save_outbound_message(&pool, &client_outbound(&id, "idA", None)).unwrap();
            assert!(update_message_state(&pool, &id, "idA", terminal, None));
            assert!(
                !identity_outbox_ids(&pool, "idA").contains(&id),
                "{terminal} is not resumed at startup"
            );
        }

        delete_conversation(&pool, "destination", "idA");
        assert!(
            identity_outbox_ids(&pool, "idA").is_empty(),
            "a deleted message leaves"
        );
    }

    #[test]
    fn a_client_id_names_one_message_per_identity() {
        let pool = outbox_pool();
        save_outbound_message(&pool, &client_outbound("m1", "idA", Some("out_1"))).unwrap();
        assert!(
            save_outbound_message(&pool, &client_outbound("m2", "idA", Some("out_1"))).is_err()
        );
        assert_eq!(
            identity_outbox_ids(&pool, "idA"),
            ["m1"],
            "nothing of the refused one"
        );
        assert_eq!(
            client_sent_message(&pool, "idA", "out_1").unwrap(),
            Some(("m1".to_string(), "sending".to_string()))
        );
        let rows = get_conversation(&pool, "destination", "idA", 10);
        assert_eq!(
            rows[0].client_msg_id.as_deref(),
            Some("out_1"),
            "apps see it"
        );

        save_outbound_message(&pool, &client_outbound("m3", "idB", Some("out_1"))).unwrap();
        assert_eq!(client_sent_message(&pool, "idC", "out_1").unwrap(), None);
    }

    #[test]
    fn startup_cleanup_spares_what_the_outbox_sends_again() {
        let pool = outbox_pool();
        save_outbound_message(&pool, &client_outbound("kept", "idA", None)).unwrap();
        save_message(
            &pool,
            "legacy",
            "source",
            "destination",
            "",
            "",
            1.0,
            "sending",
            "outbound",
            "idA",
            "",
            "",
            "",
            "",
            "",
            "",
            None,
        );
        cleanup_stale_outbound(&pool, "idA");
        let state = |id: &str| {
            pool.get()
                .unwrap()
                .query_row("SELECT state FROM messages WHERE id = ?1", [id], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap()
        };
        assert_eq!(state("kept"), "sending");
        assert_eq!(state("legacy"), "failed");
    }

    #[test]
    fn migration_48_files_existing_rows_in_main_and_adds_thread_tables() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;
                 DROP TABLE lxmf_outbox;
                 DROP INDEX idx_messages_client_msg_id;
                 ALTER TABLE messages DROP COLUMN client_msg_id;
                 DROP INDEX idx_messages_thread;
                 ALTER TABLE messages DROP COLUMN thread;
                 DROP TABLE conversation_threads;
                 DROP TABLE conversation_thread_counters;
                 INSERT INTO messages (id, source, destination, content, timestamp, identity_id)
                 VALUES ('pre-thread', 'source', 'destination', 'kept', 1.0, 'identity');
                 UPDATE schema_version SET version = 47;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        let columns = get_column_names(&conn, "messages").unwrap();
        assert_eq!(
            columns.iter().filter(|column| *column == "thread").count(),
            1
        );
        assert!(table_exists(&conn, "conversation_threads").unwrap());
        assert!(table_exists(&conn, "conversation_thread_counters").unwrap());
        drop(conn);
        let main = get_conversation_in_thread(&pool, "destination", "", "identity", 10);
        assert_eq!(main.len(), 1);
        assert_eq!(main[0].thread, "");
    }

    #[test]
    fn migration_47_adds_nullable_paper_uri_and_keeps_rows() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER lxmf_outbox_settled;
                 DROP TRIGGER IF EXISTS lxmf_outbox_copy_sent;
                 DROP TABLE lxmf_outbox;
                 DROP INDEX idx_messages_client_msg_id;
                 ALTER TABLE messages DROP COLUMN client_msg_id;
                 DROP INDEX idx_messages_thread;
                 ALTER TABLE messages DROP COLUMN thread;
                 ALTER TABLE messages DROP COLUMN paper_uri;
                 INSERT INTO messages (id, source, destination, content, timestamp, identity_id)
                 VALUES ('pre-paper', 'source', 'destination', 'kept', 1.0, 'identity');
                 UPDATE schema_version SET version = 46;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
        let conn = pool.get().unwrap();
        let columns = get_column_names(&conn, "messages").unwrap();
        assert!(columns.iter().any(|column| column == "paper_uri"));
        assert_eq!(columns.len(), MESSAGE_COLUMN_COUNT);
        drop(conn);
        let messages = get_conversation(&pool, "destination", "identity", 10);
        assert_eq!(messages[0].content, "kept");
        assert!(messages[0].paper_uri.is_none());
    }

    #[test]
    fn paper_rows_keep_their_uri_and_never_leave_the_paper_state() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        try_save_paper_message(
            &pool,
            "paper-id",
            "me",
            "peer",
            "hello",
            "",
            5.0,
            "identity",
            "lxm://abc",
            "",
        )
        .unwrap();
        assert!(
            try_save_paper_message(
                &pool,
                "paper-id",
                "me",
                "peer",
                "hello",
                "",
                5.0,
                "identity",
                "lxm://def",
                "",
            )
            .is_err()
        );
        assert_eq!(
            get_paper_uri(&pool, "paper-id", "identity").as_deref(),
            Some("lxm://abc")
        );
        assert!(get_paper_uri(&pool, "paper-id", "other").is_none());
        assert!(get_paper_uri(&pool, "missing", "identity").is_none());

        assert!(!update_message_state(
            &pool,
            "paper-id",
            "identity",
            "delivered",
            None
        ));
        assert!(!cancel_outbound_message_state(
            &pool, "paper-id", "identity"
        ));
        cleanup_stale_outbound(&pool, "identity");

        let row = get_message_for_identity(&pool, "paper-id", "identity").unwrap();
        assert_eq!(row.state, "paper");
        assert_eq!(row.direction, "outbound");
        assert_eq!(row.delivery_method.as_deref(), Some("paper"));
        assert_eq!(row.paper_uri.as_deref(), Some("lxm://abc"));
        let history = get_conversation(&pool, "peer", "identity", 10);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].paper_uri.as_deref(), Some("lxm://abc"));
        assert_eq!(history[0].state, "paper");
    }

    /// T1-8: blackhole requests queued for an identity do not survive its
    /// deletion.
    #[test]
    fn test_delete_identity_cascades_pending_blackholes() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO identities (hash, created_at) VALUES ('idA', 0.0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pending_blackholes (dest_hash, identity_id, queued_at)
                 VALUES ('peer1', 'idA', 1.0), ('peer2', 'idB', 1.0)",
                [],
            )
            .unwrap();
        }
        set_setting(&pool, &identity_backup_key("idA"), "saved");
        delete_identity(&pool, "idA", true).unwrap();
        assert_eq!(get_setting(&pool, &identity_backup_key("idA")), None);
        let conn = pool.get().unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_blackholes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 1, "only the other identity's row survives");
        let who: String = conn
            .query_row("SELECT identity_id FROM pending_blackholes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(who, "idB");
    }

    /// T1-4: a crash between statements of one migration step must roll the
    /// whole step back (schema + version bump) and re-run cleanly.
    #[test]
    fn test_migration_step_interrupt_rolls_back_and_rerun_succeeds() {
        let pool = empty_pool();
        let conn = pool.get().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version (version) VALUES (1);
             CREATE TABLE t (x INTEGER);
             INSERT INTO t VALUES (1);",
        )
        .unwrap();

        // Step applies one statement, then dies before finishing the batch.
        let result = migration_step(&conn, 2, |conn| {
            conn.execute_batch(
                "ALTER TABLE t RENAME TO t_old;
                 UPDATE schema_version SET version = 2;",
            )?;
            Err(rusqlite::Error::QueryReturnedNoRows)
        });
        assert!(result.is_err());

        // Both the rename and the version bump rolled back.
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1, "version bump must roll back with the step");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1, "schema change must roll back with the step");

        // Re-running the same step (without the injected interrupt) succeeds.
        migration_step(&conn, 2, |conn| {
            conn.execute_batch(
                "ALTER TABLE t RENAME TO t_old;
                 UPDATE schema_version SET version = 2;",
            )
        })
        .unwrap();
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
    }

    #[test]
    fn test_migration_from_v2_to_current_preserves_data() {
        let pool = empty_pool();

        // Minimal v2 schema: contacts/messages without identity_id, no FTS.
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE schema_version (version INTEGER NOT NULL);
                INSERT INTO schema_version (version) VALUES (2);

                CREATE TABLE contacts (
                    dest_hash TEXT PRIMARY KEY,
                    display_name TEXT,
                    identity_pubkey TEXT,
                    first_seen REAL,
                    last_seen REAL,
                    trust TEXT DEFAULT 'pending',
                    notes TEXT DEFAULT ''
                );
                INSERT INTO contacts (dest_hash, display_name, first_seen, last_seen)
                VALUES ('deadbeef', 'Old Friend', 100.0, 200.0);

                CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    source TEXT,
                    destination TEXT,
                    content TEXT,
                    title TEXT,
                    timestamp REAL,
                    state TEXT,
                    direction TEXT
                );
                INSERT INTO messages (id, source, destination, content, title, timestamp, state, direction)
                VALUES ('msg1', 'src', 'dst', 'hello from v2', '', 300.0, 'delivered', 'outbound');

                CREATE TABLE connection_history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    host TEXT NOT NULL,
                    port INTEGER NOT NULL,
                    name TEXT DEFAULT '',
                    last_used REAL NOT NULL,
                    times_used INTEGER DEFAULT 1,
                    UNIQUE(host, port)
                );
                INSERT INTO connection_history (host, port, name, last_used)
                VALUES ('testhub', 4242, 'v2-hub', 400.0);
                "#,
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();

        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);

        let conn = pool.get().unwrap();

        let (dest, display, identity_id): (String, String, String) = conn
            .query_row(
                "SELECT dest_hash, display_name, identity_id FROM contacts WHERE dest_hash = 'deadbeef'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(dest, "deadbeef");
        assert_eq!(display, "Old Friend");
        assert_eq!(
            identity_id, "",
            "identity_id defaults to '' for legacy rows"
        );

        let (msg_id, msg_content, msg_identity, attachment_name): (String, String, String, String) =
            conn.query_row(
                "SELECT id, content, identity_id, attachment_name FROM messages WHERE id = 'msg1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(msg_id, "msg1");
        assert_eq!(msg_content, "hello from v2");
        assert_eq!(msg_identity, "");
        assert_eq!(attachment_name, "", "v4 attachment_name defaults to empty");

        let host: String = conn
            .query_row(
                "SELECT host FROM connection_history WHERE port = 4242",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(host, "testhub");

        for table in ["identities", "messages_fts"] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists > 0, "migration must create `{table}`");
        }
    }

    #[test]
    fn test_re_init_after_migration_is_noop() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO identities (hash, created_at) VALUES ('keep-me', 0.0)",
                [],
            )
            .unwrap();
        }
        init_schema(&pool).unwrap();

        let kept: i64 = pool
            .get()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM identities WHERE hash = 'keep-me'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1);
    }

    #[test]
    fn migration_from_v33_adds_channel_bookmark_tables() {
        let pool = empty_pool();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version (version) VALUES (33);",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        for table in ["channel_hubs", "channel_rooms"] {
            assert!(table_exists(&conn, table).unwrap());
        }
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn migration_from_v34_adds_channel_hub_registry_tables() {
        let pool = empty_pool();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version (version) VALUES (34);",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        for table in [
            "channel_hub_rooms",
            "channel_hub_grants",
            "channel_hub_klines",
        ] {
            assert!(table_exists(&conn, table).unwrap());
        }
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn migration_from_v35_adds_channel_desire_without_reclassifying_recents() {
        let pool = empty_pool();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version (version) VALUES (35);
                 CREATE TABLE identities (
                    hash TEXT PRIMARY KEY,
                    created_at REAL NOT NULL,
                    is_active INTEGER DEFAULT 0
                 );
                 INSERT INTO identities (hash, created_at) VALUES ('identity-a', 0);
                 CREATE TABLE channel_hubs (
                    identity_id TEXT NOT NULL,
                    destination_hash TEXT NOT NULL,
                    label TEXT NOT NULL DEFAULT '',
                    nickname TEXT NOT NULL DEFAULT '',
                    added_at REAL NOT NULL,
                    last_connected REAL NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, destination_hash),
                    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
                 );
                 CREATE TABLE channel_rooms (
                    identity_id TEXT NOT NULL,
                    hub_destination_hash TEXT NOT NULL,
                    room_name TEXT NOT NULL,
                    added_at REAL NOT NULL,
                    last_joined REAL NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
                    FOREIGN KEY (identity_id, hub_destination_hash)
                        REFERENCES channel_hubs(identity_id, destination_hash) ON DELETE CASCADE
                 );
                 INSERT INTO channel_hubs
                    (identity_id, destination_hash, label, nickname, added_at, last_connected)
                    VALUES ('identity-a', 'aa', 'Relay', 'rat', 1, 2);
                 INSERT INTO channel_rooms
                    (identity_id, hub_destination_hash, room_name, added_at, last_joined)
                    VALUES ('identity-a', 'aa', 'general', 1, 2);",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();

        let hubs = list_saved_channel_hubs(&pool, "identity-a").unwrap();
        let rooms = list_saved_channel_rooms(&pool, "identity-a", "aa").unwrap();
        assert_eq!(hubs.len(), 1);
        assert_eq!(rooms.len(), 1);
        assert!(
            !hubs[0].desired_connected && !rooms[0].desired_joined,
            "past recency is not proof of current user intent"
        );
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
    }

    #[test]
    fn migration_from_v36_adds_identity_sealed_room_key_storage() {
        let pool = empty_pool();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version (version) VALUES (36);
                 CREATE TABLE identities (
                    hash TEXT PRIMARY KEY,
                    created_at REAL NOT NULL,
                    is_active INTEGER DEFAULT 0
                 );
                 INSERT INTO identities (hash, created_at) VALUES ('identity-a', 0);
                 CREATE TABLE channel_hubs (
                    identity_id TEXT NOT NULL,
                    destination_hash TEXT NOT NULL,
                    label TEXT NOT NULL DEFAULT '',
                    nickname TEXT NOT NULL DEFAULT '',
                    added_at REAL NOT NULL,
                    last_connected REAL NOT NULL DEFAULT 0,
                    desired_connected INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, destination_hash),
                    FOREIGN KEY (identity_id) REFERENCES identities(hash) ON DELETE CASCADE
                 );
                 CREATE TABLE channel_rooms (
                    identity_id TEXT NOT NULL,
                    hub_destination_hash TEXT NOT NULL,
                    room_name TEXT NOT NULL,
                    added_at REAL NOT NULL,
                    last_joined REAL NOT NULL DEFAULT 0,
                    desired_joined INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, hub_destination_hash, room_name),
                    FOREIGN KEY (identity_id, hub_destination_hash)
                        REFERENCES channel_hubs(identity_id, destination_hash) ON DELETE CASCADE
                 );
                 INSERT INTO channel_hubs
                    (identity_id, destination_hash, added_at, desired_connected)
                    VALUES ('identity-a', 'aa', 1, 1);
                 INSERT INTO channel_rooms
                    (identity_id, hub_destination_hash, room_name, added_at,
                     desired_joined)
                    VALUES ('identity-a', 'aa', 'general', 1, 1);",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        assert!(table_exists(&conn, "channel_room_secrets").unwrap());
        assert!(
            get_column_names(&conn, "channel_rooms")
                .unwrap()
                .iter()
                .any(|column| column == "join_key_required")
        );
        drop(conn);
        let room = &list_saved_channel_rooms(&pool, "identity-a", "aa").unwrap()[0];
        assert!(room.desired_joined);
        assert!(
            !room.join_key_required,
            "migration must not infer key policy from past membership"
        );
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
    }

    #[test]
    fn migration_from_v37_adds_bookmark_independent_channel_history() {
        let migrated = empty_pool();
        {
            let conn = migrated.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version (version) VALUES (37);",
            )
            .unwrap();
        }
        init_schema(&migrated).unwrap();

        let fresh = empty_pool();
        init_schema(&fresh).unwrap();
        assert_eq!(
            get_column_names(&migrated.get().unwrap(), "channel_history").unwrap(),
            get_column_names(&fresh.get().unwrap(), "channel_history").unwrap()
        );

        let conn = migrated.get().unwrap();
        let foreign_tables: Vec<String> = conn
            .prepare("PRAGMA foreign_key_list(channel_history)")
            .unwrap()
            .query_map([], |row| row.get(2))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            foreign_tables,
            vec!["identities"],
            "history must survive removal of channel hub and room bookmarks"
        );
        for index in [
            "idx_channel_history_room_sequence",
            "idx_channel_history_identity_sequence",
            "idx_channel_history_recorded_at",
        ] {
            assert!(
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master
                     WHERE type = 'index' AND name = ?1",
                    [index],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                    > 0,
                "missing migrated history index `{index}`"
            );
        }
        drop(conn);
        assert_eq!(read_schema_version(&migrated), SCHEMA_VERSION);
    }

    #[test]
    fn migration_from_v38_backfills_history_usage_and_installs_triggers() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        save_identity(&pool, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "", "A", "A");
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "DROP TRIGGER channel_history_usage_after_insert;
                 DROP TRIGGER channel_history_usage_after_delete;
                 DROP TABLE channel_history_room_usage;
                 UPDATE schema_version SET version = 38;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO channel_history (
                    identity_id, hub_destination_hash, room_name, event_id,
                    kind, timestamp_ms, recorded_at_ms, source_hash, nickname,
                    text, ours
                 ) VALUES (?1, ?2, 'general', 'old', 'message', 1, 1, NULL, NULL, 'hello', 0)",
                params![
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "11111111111111111111111111111111"
                ],
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        let conn = pool.get().unwrap();
        let (event_count, payload_bytes): (i64, i64) = conn
            .query_row(
                "SELECT event_count, payload_bytes
                 FROM channel_history_room_usage
                 WHERE identity_id = ?1
                   AND hub_destination_hash = ?2
                   AND room_name = 'general'",
                params![
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "11111111111111111111111111111111"
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(event_count, 1);
        assert!(payload_bytes > 5);
        conn.execute("DELETE FROM channel_history WHERE event_id = 'old'", [])
            .unwrap();
        let usage_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM channel_history_room_usage",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(usage_rows, 0, "delete trigger should remove empty usage");
        drop(conn);
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
    }

    #[test]
    fn migration_from_v39_marks_existing_history_read_and_adds_mentions() {
        const IDENTITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const HUB: &str = "11111111111111111111111111111111";
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        save_identity(&pool, IDENTITY, "", "A", "A");
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO channel_history (
                    identity_id, hub_destination_hash, room_name, event_id,
                    kind, timestamp_ms, recorded_at_ms, source_hash, nickname,
                    text, ours
                 ) VALUES (
                    ?1, ?2, 'general', 'old', 'message', 1, 1, NULL, NULL,
                    'hello', 0
                 )",
                params![IDENTITY, HUB],
            )
            .unwrap();
            conn.execute_batch(
                "DROP TABLE channel_room_state;
                 ALTER TABLE channel_history DROP COLUMN mentioned;
                 UPDATE schema_version SET version = 39;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        let columns = get_column_names(&pool.get().unwrap(), "channel_history").unwrap();
        assert!(columns.iter().any(|column| column == "mentioned"));
        let state = get_channel_room_read_state(&pool, IDENTITY, HUB, "general").unwrap();
        assert_ne!(state.last_read_sequence, "0");
        assert_eq!(
            state.notification_level,
            ChannelRoomNotificationLevel::Mentions
        );
        assert_eq!(
            get_channel_unread_summary(&pool, IDENTITY)
                .unwrap()
                .unread_total,
            0,
            "upgrades must not reinterpret old transcript rows as unread"
        );

        append_channel_history_events(
            &pool,
            IDENTITY,
            &[NewChannelHistoryEvent {
                hub_destination_hash: HUB.into(),
                room_name: "general".into(),
                event_id: "new".into(),
                kind: ChannelHistoryKind::Message,
                timestamp_ms: 2,
                source_hash: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
                nickname: Some("B".into()),
                text: "@A hello".into(),
                ours: false,
                mentioned: true,
            }],
        )
        .unwrap();
        let summary = get_channel_unread_summary(&pool, IDENTITY).unwrap();
        assert_eq!(summary.unread_total, 1);
        assert_eq!(summary.mention_total, 1);
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
    }

    #[test]
    fn migration_from_v41_adds_durable_room_topics() {
        let pool = empty_pool();
        init_schema(&pool).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "ALTER TABLE channel_room_state DROP COLUMN topic;
                 UPDATE schema_version SET version = 41;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        let conn = pool.get().unwrap();
        let columns = get_column_names(&conn, "channel_room_state").unwrap();
        assert!(columns.iter().any(|column| column == "topic"));
        let default_topic: String = conn
            .query_row(
                "SELECT dflt_value
                 FROM pragma_table_info('channel_room_state')
                 WHERE name = 'topic'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(default_topic, "''");
        drop(conn);
        assert_eq!(read_schema_version(&pool), SCHEMA_VERSION);
    }

    #[test]
    fn migrated_and_fresh_sealed_room_key_schemas_match() {
        let migrated = empty_pool();
        {
            let conn = migrated.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version (version) VALUES (36);
                 CREATE TABLE channel_rooms (
                    identity_id TEXT NOT NULL,
                    hub_destination_hash TEXT NOT NULL,
                    room_name TEXT NOT NULL,
                    added_at REAL NOT NULL,
                    last_joined REAL NOT NULL DEFAULT 0,
                    desired_joined INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (identity_id, hub_destination_hash, room_name)
                 );",
            )
            .unwrap();
        }
        init_schema(&migrated).unwrap();
        let fresh = empty_pool();
        init_schema(&fresh).unwrap();

        for table in ["channel_rooms", "channel_room_secrets"] {
            let columns = |pool: &DbPool| {
                let conn = pool.get().unwrap();
                get_column_names(&conn, table).unwrap()
            };
            assert_eq!(
                columns(&migrated),
                columns(&fresh),
                "migrated and fresh `{table}` columns diverged"
            );
        }
    }

    /// The migrated schema and the fresh schema must agree; the DDL is
    /// duplicated between them by house convention, so drift is easy.
    #[test]
    fn migrated_and_fresh_hub_registry_schemas_match() {
        let migrated = empty_pool();
        {
            let conn = migrated.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version (version) VALUES (34);",
            )
            .unwrap();
        }
        init_schema(&migrated).unwrap();
        let fresh = empty_pool();
        init_schema(&fresh).unwrap();

        for table in [
            "channel_hub_rooms",
            "channel_hub_grants",
            "channel_hub_klines",
        ] {
            let columns = |pool: &DbPool| -> Vec<String> {
                let conn = pool.get().unwrap();
                get_column_names(&conn, table).unwrap()
            };
            assert_eq!(
                columns(&migrated),
                columns(&fresh),
                "{table} drifted between the migration and the fresh schema"
            );
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    fn test_pool() -> DbPool {
        let mgr = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    #[test]
    fn set_active_identity_rejects_missing_without_clearing_current() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        set_active_identity(&pool, "identity-a").unwrap();

        let err = set_active_identity(&pool, "missing").unwrap_err();
        assert!(err.contains("identity not found"));

        let active = get_active_identity(&pool).unwrap().unwrap();
        assert_eq!(active.hash, "identity-a");
    }

    #[test]
    fn get_identity_returns_requested_row_only() {
        let pool = test_pool();
        save_identity(&pool, "identity-a", "lxmf-a", "A", "A");
        save_identity(&pool, "identity-b", "lxmf-b", "B", "B");

        let found = get_identity(&pool, "identity-b").unwrap();
        assert_eq!(found.hash, "identity-b");
        assert!(get_identity(&pool, "missing").is_none());
    }
}

#[cfg(test)]
mod peers_snapshot_tests {
    use super::adopting_init_schema as init_schema;
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    fn test_pool() -> DbPool {
        let mgr = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    fn touch(pool: &DbPool, hash: &str, ts: f64) {
        touch_identity_activity(pool, "me", &[(hash.to_string(), ts, None, None)]);
    }

    fn set_announce_name(pool: &DbPool, hash: &str, name: &str) {
        let conn = pool.get().unwrap();
        conn.execute(
            "UPDATE identity_activity SET display_name = ?1 WHERE dest_hash = ?2 AND identity_id = 'me'",
            params![name, hash],
        )
        .unwrap();
    }

    fn services_for(pool: &DbPool, hash: &str) -> String {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT services FROM identity_activity WHERE dest_hash = ?1",
            params![hash],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    }

    fn announce_count_for(pool: &DbPool, hash: &str) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT announce_count FROM identity_activity WHERE dest_hash = ?1",
            params![hash],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    }

    fn identity_hash_for(pool: &DbPool, hash: &str) -> String {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT identity_hash FROM identity_activity WHERE dest_hash = ?1",
            params![hash],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    }

    fn lxmf_compression_support_for(pool: &DbPool, hash: &str) -> String {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT lxmf_compression_support FROM identity_activity WHERE dest_hash = ?1",
            params![hash],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    }

    #[test]
    fn touch_identity_activity_merges_multiple_services_once_and_clears_ratspeak() {
        let pool = test_pool();
        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let rows = vec![(hash.to_string(), 100.0, None, None)];

        touch_identity_activity_for_services(
            &pool,
            "me",
            &rows,
            None,
            &[
                PEER_SERVICE_LXMF_DELIVERY,
                PEER_SERVICE_RATSPEAK_CLIENT,
                PEER_SERVICE_RATSPEAK_GAMES,
            ],
            true,
        );
        assert_eq!(announce_count_for(&pool, hash), 1);
        assert_eq!(
            services_for(&pool, hash),
            "lxmf.delivery,ratspeak.client,ratspeak.games"
        );

        touch_identity_activity_for_services(
            &pool,
            "me",
            &rows,
            None,
            &[PEER_SERVICE_LXMF_DELIVERY],
            true,
        );
        assert_eq!(announce_count_for(&pool, hash), 2);
        assert_eq!(services_for(&pool, hash), "lxmf.delivery");
    }

    #[test]
    fn an_older_announce_heard_late_never_undoes_a_newer_name_or_status() {
        let pool = test_pool();
        let hash = "cccccccccccccccccccccccccccccccc";
        let heard = |name: &str, status: &str, emitted: Option<u64>| IdentityActivityUpdate {
            dest_hash: hash.into(),
            timestamp: 100.0,
            display_name: Some(name.into()),
            status: Some(status.into()),
            last_interface: None,
            identity_hash: None,
            services: vec![PEER_SERVICE_LXMF_DELIVERY.into()],
            clear_ratspeak_services: true,
            lxmf_compression_support: None,
            announce_emitted: emitted,
        };
        let profile = |pool: &DbPool| -> (String, String, i64) {
            pool.get()
                .unwrap()
                .query_row(
                    "SELECT display_name, status, announce_emitted FROM identity_activity WHERE dest_hash = ?1",
                    params![hash],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };

        // Before any announce with an emission time, the cache may fill the row in.
        touch_identity_activity_updates(&pool, "me", &[heard("Ada", "", None)]);
        assert_eq!(profile(&pool), ("Ada".into(), "".into(), 0));

        // She sets a status (emitted 2000)...
        touch_identity_activity_updates(&pool, "me", &[heard("Ada L", "On the trail", Some(2000))]);
        // ...then a hub's held copy of her older announce (emitted 1000, no status) arrives.
        touch_identity_activity_updates(&pool, "me", &[heard("Ada", "", Some(1000))]);
        assert_eq!(
            profile(&pool),
            ("Ada L".into(), "On the trail".into(), 2000)
        );
        // A cached copy with no emission time can't undo it either.
        touch_identity_activity_updates(&pool, "me", &[heard("Ada", "", None)]);
        assert_eq!(
            profile(&pool),
            ("Ada L".into(), "On the trail".into(), 2000)
        );

        // Her own newer announce still clears it.
        touch_identity_activity_updates(&pool, "me", &[heard("Ada L", "", Some(3000))]);
        assert_eq!(profile(&pool), ("Ada L".into(), "".into(), 3000));
    }

    /// A powered-off peer's old announce, relayed late from a far transport node,
    /// must not show it as just heard or change what it offers.
    #[test]
    fn an_older_or_repeated_announce_heard_late_is_not_a_hearing() {
        let pool = test_pool();
        let identity = "identity-a";
        let hash = "dddddddddddddddddddddddddddddddd";
        let heard = |at: f64, emitted: Option<u64>, services: &[&str]| IdentityActivityUpdate {
            dest_hash: hash.into(),
            timestamp: at,
            display_name: None,
            status: None,
            last_interface: None,
            identity_hash: None,
            services: services.iter().map(|s| s.to_string()).collect(),
            clear_ratspeak_services: true,
            lxmf_compression_support: None,
            announce_emitted: emitted,
        };
        let row = |pool: &DbPool| -> (f64, i64, String) {
            pool.get()
                .unwrap()
                .query_row(
                    "SELECT last_seen, announce_count, services FROM identity_activity WHERE identity_id = ?1 AND dest_hash = ?2",
                    params![identity, hash],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };
        let lxmf = PEER_SERVICE_LXMF_DELIVERY;
        let with_games = [lxmf, PEER_SERVICE_RATSPEAK_GAMES];

        touch_identity_activity_updates(&pool, identity, &[heard(100.0, Some(2000), &[lxmf])]);
        assert_eq!(row(&pool), (100.0, 1, lxmf.into()));
        // Its older announce (games still on), then a copy of the one already heard.
        touch_identity_activity_updates(&pool, identity, &[heard(500.0, Some(1000), &with_games)]);
        assert_eq!(row(&pool), (100.0, 1, lxmf.into()));
        touch_identity_activity_updates(&pool, identity, &[heard(600.0, Some(2000), &[lxmf])]);
        assert_eq!(row(&pool), (100.0, 1, lxmf.into()));

        touch_identity_activity_updates(&pool, identity, &[heard(700.0, Some(3000), &with_games)]);
        assert_eq!(row(&pool), (700.0, 2, with_games.join(",")));
        // Callers with no emission time keep counting.
        touch_identity_activity_updates(&pool, identity, &[heard(800.0, None, &[lxmf])]);
        assert_eq!(row(&pool).0, 800.0);
        assert_eq!(row(&pool).1, 3);
    }

    #[test]
    fn touch_identity_activity_updates_keeps_per_row_identity_and_services() {
        let pool = test_pool();
        touch_identity_activity_updates(
            &pool,
            "me",
            &[
                IdentityActivityUpdate {
                    dest_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    timestamp: 100.0,
                    display_name: Some("Alice".into()),
                    status: Some("Around".into()),
                    last_interface: None,
                    identity_hash: Some("11111111111111111111111111111111".into()),
                    services: vec![PEER_SERVICE_LXMF_DELIVERY.into()],
                    clear_ratspeak_services: true,
                    lxmf_compression_support: None,
                    announce_emitted: None,
                },
                IdentityActivityUpdate {
                    dest_hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                    timestamp: 200.0,
                    display_name: None,
                    status: None,
                    last_interface: None,
                    identity_hash: Some("22222222222222222222222222222222".into()),
                    services: vec![PEER_SERVICE_LXST_TELEPHONY.into()],
                    clear_ratspeak_services: false,
                    lxmf_compression_support: None,
                    announce_emitted: None,
                },
            ],
        );

        assert_eq!(
            identity_hash_for(&pool, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            "11111111111111111111111111111111"
        );
        assert_eq!(
            identity_hash_for(&pool, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            "22222222222222222222222222222222"
        );
        assert_eq!(
            services_for(&pool, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            PEER_SERVICE_LXST_TELEPHONY
        );
    }

    #[test]
    fn touch_identity_activity_updates_merges_lxmf_compression_support() {
        let pool = test_pool();
        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        touch_identity_activity_updates(
            &pool,
            "me",
            &[IdentityActivityUpdate {
                dest_hash: hash.into(),
                timestamp: 100.0,
                display_name: Some("Alice".into()),
                status: None,
                last_interface: None,
                identity_hash: None,
                services: vec![PEER_SERVICE_LXMF_DELIVERY.into()],
                clear_ratspeak_services: false,
                lxmf_compression_support: Some(LXMF_COMPRESSION_SUPPORT_UNSUPPORTED.into()),
                announce_emitted: None,
            }],
        );
        assert_eq!(
            get_identity_lxmf_compression_support(&pool, "me", hash).as_deref(),
            Some(LXMF_COMPRESSION_SUPPORT_UNSUPPORTED)
        );

        touch_identity_activity_updates(
            &pool,
            "me",
            &[IdentityActivityUpdate {
                dest_hash: hash.into(),
                timestamp: 101.0,
                display_name: None,
                status: None,
                last_interface: None,
                identity_hash: None,
                services: vec![PEER_SERVICE_LXMF_DELIVERY.into()],
                clear_ratspeak_services: false,
                lxmf_compression_support: None,
                announce_emitted: None,
            }],
        );
        assert_eq!(
            lxmf_compression_support_for(&pool, hash),
            LXMF_COMPRESSION_SUPPORT_UNSUPPORTED
        );

        assert!(set_identity_lxmf_compression_support(
            &pool,
            "me",
            hash,
            LXMF_COMPRESSION_SUPPORT_SUPPORTED
        ));
        assert_eq!(
            get_identity_lxmf_compression_support(&pool, "me", hash).as_deref(),
            Some(LXMF_COMPRESSION_SUPPORT_SUPPORTED)
        );
        assert!(!set_identity_lxmf_compression_support(
            &pool, "me", hash, "unknown"
        ));
        assert_eq!(
            lxmf_compression_support_for(&pool, hash),
            LXMF_COMPRESSION_SUPPORT_SUPPORTED
        );
    }

    fn add_contact(pool: &DbPool, hash: &str, display_name: &str) {
        add_contact_for(pool, "me", hash, display_name);
    }

    fn add_contact_for(pool: &DbPool, identity_id: &str, hash: &str, display_name: &str) {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO contacts (dest_hash, identity_id, display_name, first_seen, last_seen)
             VALUES (?1, ?2, ?3, 0, 0)",
            params![hash, identity_id, display_name],
        )
        .unwrap();
    }

    fn block(pool: &DbPool, hash: &str) {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO blocked_contacts (dest_hash, identity_id, blocked_at)
             VALUES (?1, 'me', 0)",
            params![hash],
        )
        .unwrap();
    }

    fn activity_count(pool: &DbPool, hash: &str) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM identity_activity WHERE dest_hash = ?1",
            params![hash],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    }

    #[test]
    fn clear_discovered_identity_activity_preserves_user_owned_rows() {
        let pool = test_pool();
        for hash in [
            "drop-me",
            "contact-peer",
            "blocked-peer",
            "message-source",
            "message-dest",
            "prop-node",
        ] {
            touch(&pool, hash, 100.0);
        }
        add_contact(&pool, "contact-peer", "Contact");
        block(&pool, "blocked-peer");
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO messages (id, source, destination, timestamp, state, direction, identity_id)
                 VALUES ('msg-clear-cache', 'message-source', 'message-dest', 100.0, 'delivered', 'inbound', 'me')",
                [],
            )
            .unwrap();
        }
        save_identity(&pool, "me", "lxmf", "Me", "Me");
        set_identity_propagation_node(&pool, "me", "prop-node").unwrap();
        // Another identity's contact protects only that identity's row.
        add_contact_for(&pool, "other", "drop-me", "Theirs");

        assert_eq!(clear_discovered_identity_activity(&pool), 1);
        assert_eq!(activity_count(&pool, "drop-me"), 0);
        for hash in [
            "contact-peer",
            "blocked-peer",
            "message-source",
            "message-dest",
            "prop-node",
        ] {
            assert_eq!(activity_count(&pool, hash), 1, "{hash} should be preserved");
        }
    }

    #[test]
    fn snapshot_returns_recent_non_contacts_with_announce_name() {
        let pool = test_pool();
        touch(&pool, "alice", 100.0);
        set_announce_name(&pool, "alice", "Alice");
        touch(&pool, "bob", 200.0);
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 2);
        let alice = rows.iter().find(|r| r.hash == "alice").unwrap();
        let bob = rows.iter().find(|r| r.hash == "bob").unwrap();
        assert_eq!(alice.display_name, "Alice");
        assert_eq!(alice.last_seen, Some(100.0));
        assert!(!alice.is_contact);
        assert_eq!(alice.services, vec![PEER_SERVICE_LXMF_DELIVERY]);
        assert_eq!(bob.display_name, "");
        assert!(!bob.is_contact);
    }

    #[test]
    fn snapshot_excludes_non_actionable_service_announces() {
        let pool = test_pool();
        let rows = vec![("node".to_string(), 100.0, Some("Node".to_string()), None)];
        touch_identity_activity_for_service(&pool, "me", &rows, None, "nomadnetwork.node");

        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 0);
    }

    #[test]
    fn snapshot_includes_lxst_telephony_peers() {
        let pool = test_pool();
        let rows = vec![("voice-peer".to_string(), 100.0, None, None)];
        touch_identity_activity_for_service(
            &pool,
            "me",
            &rows,
            Some("identity-peer"),
            PEER_SERVICE_LXST_TELEPHONY,
        );

        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, "voice-peer");
        assert_eq!(rows[0].identity_hash, "identity-peer");
        assert_eq!(rows[0].services, vec![PEER_SERVICE_LXST_TELEPHONY]);
    }

    #[test]
    fn snapshot_filters_by_cutoff() {
        let pool = test_pool();
        touch(&pool, "old", 100.0);
        touch(&pool, "fresh", 300.0);
        let rows = get_peers_snapshot(&pool, 200.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, "fresh");
    }

    #[test]
    fn snapshot_includes_never_seen_contacts() {
        let pool = test_pool();
        add_contact(&pool, "stranger", "Stranger");
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, "stranger");
        assert_eq!(rows[0].display_name, "Stranger");
        assert!(rows[0].is_contact);
        assert!(rows[0].last_seen.is_none());
    }

    #[test]
    fn snapshot_contact_name_overrides_announce_name() {
        let pool = test_pool();
        touch(&pool, "alice", 100.0);
        set_announce_name(&pool, "alice", "alice-from-announce");
        add_contact(&pool, "alice", "Alice The Friend");
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, "alice");
        assert_eq!(rows[0].display_name, "Alice The Friend");
        assert!(rows[0].is_contact);
        assert_eq!(rows[0].last_seen, Some(100.0));
    }

    #[test]
    fn snapshot_falls_back_to_announce_name_when_contact_name_empty() {
        let pool = test_pool();
        touch(&pool, "alice", 100.0);
        set_announce_name(&pool, "alice", "Alice The Mesh");
        add_contact(&pool, "alice", "");
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].display_name, "Alice The Mesh");
        assert!(rows[0].is_contact);
    }

    #[test]
    fn snapshot_excludes_blocked_peers_even_if_seen_recently() {
        let pool = test_pool();
        touch(&pool, "spammer", 100.0);
        block(&pool, "spammer");
        touch(&pool, "alice", 100.0);
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, "alice");
    }

    #[test]
    fn snapshot_excludes_blocked_contacts_too() {
        let pool = test_pool();
        add_contact(&pool, "ex", "Ex Friend");
        block(&pool, "ex");
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 0);
    }

    #[test]
    fn snapshot_uses_announce_name_for_non_contacts() {
        let pool = test_pool();
        touch(&pool, "stranger", 100.0);
        set_announce_name(&pool, "stranger", "Stranger Joe");
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].display_name, "Stranger Joe");
        assert!(!rows[0].is_contact);
    }

    #[test]
    fn snapshot_keeps_old_activity_for_contacts() {
        let pool = test_pool();
        touch(&pool, "alice", 100.0);
        add_contact(&pool, "alice", "Alice");
        let rows = get_peers_snapshot(&pool, 200.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, "alice");
        assert_eq!(rows[0].last_seen, Some(100.0));
        assert!(rows[0].is_contact);
    }

    #[test]
    fn snapshot_scopes_contacts_to_identity() {
        let pool = test_pool();
        touch(&pool, "alice", 100.0);
        add_contact_for(&pool, "other", "alice", "Other Alice");
        let rows = get_peers_snapshot(&pool, 0.0, "me");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, "alice");
        assert!(!rows[0].is_contact);
        assert_ne!(rows[0].display_name, "Other Alice");
    }

    #[test]
    fn peer_by_hashes_scopes_contact_state_to_identity() {
        let pool = test_pool();
        touch(&pool, "alice", 100.0);
        add_contact_for(&pool, "other", "alice", "Other Alice");
        let rows = get_peers_by_hashes(&pool, &["alice".to_string()], "me");
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].is_contact);
        assert_ne!(rows[0].display_name, "Other Alice");
    }

    #[test]
    fn touch_identity_last_heard_does_not_increment_announce_count() {
        let pool = test_pool();
        assert!(touch_identity_last_heard(&pool, "me", "alice", 100.0));
        assert!(touch_identity_last_heard(&pool, "me", "alice", 200.0));
        let conn = pool.get().unwrap();
        let (last_seen, announce_count): (f64, i64) = conn
            .query_row(
                "SELECT last_seen, announce_count FROM identity_activity WHERE dest_hash = 'alice'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_seen, 200.0);
        assert_eq!(announce_count, 0);
    }

    #[test]
    fn identity_activity_first_seen_lookup_preserves_original_timestamp() {
        let pool = test_pool();
        assert_eq!(get_identity_activity_first_seen(&pool, "me", "alice"), None);
        assert!(touch_identity_last_heard(&pool, "me", "alice", 100.0));
        assert!(touch_identity_last_heard(&pool, "me", "alice", 200.0));
        assert_eq!(
            get_identity_activity_first_seen(&pool, "me", "alice"),
            Some(100.0)
        );
    }

    #[test]
    fn migration_51_gives_each_identity_only_the_peers_and_servers_it_names() {
        let pool = test_pool();
        save_identity(&pool, "id-a", "lxmf-a", "A", "A");
        save_identity(&pool, "id-b", "lxmf-b", "B", "B");
        add_contact_for(&pool, "id-a", "a-contact", "Ann");
        add_contact_for(&pool, "id-a", "both", "Bo");
        add_contact_for(&pool, "id-b", "both", "Bo");
        set_identity_propagation_node(&pool, "id-b", "b-inbox").unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "INSERT INTO messages (id, source, destination, timestamp, state, direction, identity_id)
                 VALUES ('m1', 'a-sender', 'lxmf-a', 1.0, 'delivered', 'inbound', 'id-a');
                 INSERT INTO blocked_contacts (dest_hash, identity_id, blocked_at)
                 VALUES ('b-blocked', 'id-b', 1.0);
                 DROP TABLE identity_activity;
                 CREATE TABLE identity_activity (
                     dest_hash TEXT PRIMARY KEY,
                     identity_hash TEXT NOT NULL DEFAULT '',
                     last_seen REAL NOT NULL,
                     first_seen REAL NOT NULL,
                     announce_count INTEGER NOT NULL DEFAULT 1,
                     display_name TEXT NOT NULL DEFAULT '',
                     status TEXT NOT NULL DEFAULT '',
                     last_interface TEXT NOT NULL DEFAULT '',
                     services TEXT NOT NULL DEFAULT '',
                     lxmf_compression_support TEXT NOT NULL DEFAULT ''
                 );
                 INSERT INTO identity_activity (dest_hash, last_seen, first_seen, display_name, services)
                 VALUES ('a-contact', 5.0, 1.0, 'Ann', 'lxmf.delivery'),
                        ('both', 5.0, 1.0, 'Bo', 'lxmf.delivery'),
                        ('a-sender', 5.0, 1.0, '', 'lxmf.delivery'),
                        ('b-inbox', 5.0, 1.0, '', 'lxmf.propagation'),
                        ('b-blocked', 5.0, 1.0, '', 'lxmf.delivery'),
                        ('heard-only', 5.0, 1.0, 'Stranger', 'lxmf.delivery');
                 DROP TABLE connection_history;
                 CREATE TABLE connection_history (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     host TEXT NOT NULL,
                     port INTEGER NOT NULL,
                     name TEXT DEFAULT '',
                     last_used REAL NOT NULL,
                     times_used INTEGER DEFAULT 1,
                     UNIQUE(host, port)
                 );
                 INSERT INTO connection_history (host, port, name, last_used)
                 VALUES ('a.example', 4242, 'A hub', 1.0), ('gone.example', 4242, '', 1.0);
                 INSERT OR REPLACE INTO settings (key, value)
                 VALUES ('trusted_link_hosts', '[\"docs.example\"]');
                 UPDATE schema_version SET version = 50;",
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();
        init_schema(&pool).unwrap();
        let version: i64 = pool
            .get()
            .unwrap()
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let owners = |dest: &str| -> Vec<String> {
            let conn = pool.get().unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT identity_id FROM identity_activity WHERE dest_hash = ?1 ORDER BY identity_id",
                )
                .unwrap();
            stmt.query_map(params![dest], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(owners("a-contact"), ["id-a"]);
        assert_eq!(owners("both"), ["id-a", "id-b"]);
        assert_eq!(owners("a-sender"), ["id-a"]);
        assert_eq!(owners("b-inbox"), ["id-b"]);
        assert_eq!(owners("b-blocked"), ["id-b"]);
        assert!(
            owners("heard-only").is_empty(),
            "a peer no identity names is dropped"
        );
        let names: Vec<String> = get_peers_by_hashes(&pool, &["both".into()], "id-b")
            .into_iter()
            .map(|peer| peer.display_name)
            .collect();
        assert_eq!(names, ["Bo"], "columns survive the rebuild");

        // Servers wait unassigned, read by no identity, until claimed.
        assert!(get_connection_history(&pool, "id-a", 10).is_empty());
        assert!(has_unassigned_connection_history(&pool));
        claim_connection_history(&pool, &[("id-a".into(), "a.example".into(), 4242)]).unwrap();
        let a: Vec<String> = get_connection_history(&pool, "id-a", 10)
            .into_iter()
            .map(|entry| entry.host)
            .collect();
        assert_eq!(a, ["a.example"]);
        assert!(get_connection_history(&pool, "id-b", 10).is_empty());
        assert!(
            !has_unassigned_connection_history(&pool),
            "unclaimed servers are dropped"
        );

        assert_eq!(
            get_setting(&pool, &trusted_link_hosts_key("id-a")).as_deref(),
            Some("[\"docs.example\"]")
        );
        assert_eq!(
            get_setting(&pool, &trusted_link_hosts_key("id-b")).as_deref(),
            Some("[\"docs.example\"]")
        );
        assert_eq!(get_setting(&pool, "trusted_link_hosts"), None);
    }

    #[test]
    fn one_identity_never_reads_another_identitys_peers_or_servers() {
        let pool = test_pool();
        touch_identity_activity_for_service(
            &pool,
            "id-a",
            &[("peer".into(), 5.0, Some("Only A".into()), None)],
            Some("peer-identity"),
            PEER_SERVICE_LXMF_DELIVERY,
        );
        assert_eq!(
            get_peers_by_hashes(&pool, &["peer".into()], "id-a").len(),
            1
        );
        assert!(get_peers_by_hashes(&pool, &["peer".into()], "id-b").is_empty());
        assert!(get_peers_snapshot(&pool, 0.0, "id-b").is_empty());
        assert!(get_identity_activity_first_seen(&pool, "id-b", "peer").is_none());
        assert!(identity_hash_for_dest(&pool, "id-b", "peer").is_none());
        assert_eq!(
            identity_hash_for_dest(&pool, "id-a", "peer").as_deref(),
            Some("peer-identity")
        );
        assert_eq!(
            touch_identity_activity(&pool, "", &[("x".into(), 1.0, None, None)]),
            0
        );

        save_connection_history(&pool, "id-a", "a.example", 4242, "A");
        save_connection_history(&pool, "", "nobody.example", 4242, "");
        assert!(get_connection_history(&pool, "id-b", 10).is_empty());
        let id = get_connection_history(&pool, "id-a", 10)[0].id;
        delete_connection_history(&pool, "id-b", id);
        assert_eq!(
            get_connection_history(&pool, "id-a", 10).len(),
            1,
            "B can't delete A's"
        );
        delete_connection_history(&pool, "id-a", id);
        assert!(get_connection_history(&pool, "id-a", 10).is_empty());
    }
}

#[cfg(test)]
mod pending_blackhole_tests {
    use super::adopting_init_schema as init_schema;
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    fn test_pool() -> DbPool {
        let mgr = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    #[test]
    fn enqueue_then_list_then_clear_round_trip() {
        let pool = test_pool();
        assert!(enqueue_pending_blackhole(
            &pool,
            "deadbeef",
            "me",
            Some("test"),
            Some(3600.0)
        ));
        let by_dest = list_pending_blackholes_by_dest(&pool, "deadbeef");
        assert_eq!(by_dest.len(), 1);
        assert_eq!(by_dest[0].identity_id, "me");
        assert_eq!(by_dest[0].reason_label.as_deref(), Some("test"));
        assert_eq!(by_dest[0].ttl_seconds, Some(3600.0));

        let by_id = list_pending_blackholes_for_identity(&pool, "me");
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].dest_hash, "deadbeef");

        assert!(clear_pending_blackhole(&pool, "deadbeef", "me"));
        assert!(list_pending_blackholes_by_dest(&pool, "deadbeef").is_empty());
        // Idempotent: second clear returns false.
        assert!(!clear_pending_blackhole(&pool, "deadbeef", "me"));
    }

    #[test]
    fn enqueue_replaces_existing_row_for_same_key() {
        let pool = test_pool();
        assert!(enqueue_pending_blackhole(&pool, "abc", "me", None, None));
        assert!(enqueue_pending_blackhole(
            &pool,
            "abc",
            "me",
            Some("rate_limit"),
            Some(60.0)
        ));
        let rows = list_pending_blackholes_by_dest(&pool, "abc");
        assert_eq!(
            rows.len(),
            1,
            "key (dest, identity) is primary so REPLACE collapses"
        );
        assert_eq!(rows[0].reason_label.as_deref(), Some("rate_limit"));
        assert_eq!(rows[0].ttl_seconds, Some(60.0));
    }

    #[test]
    fn list_by_dest_returns_all_local_identities() {
        let pool = test_pool();
        assert!(enqueue_pending_blackhole(
            &pool, "shared", "alice", None, None
        ));
        assert!(enqueue_pending_blackhole(
            &pool, "shared", "bob", None, None
        ));
        let rows = list_pending_blackholes_by_dest(&pool, "shared");
        assert_eq!(rows.len(), 2);
        let ids: std::collections::HashSet<_> =
            rows.iter().map(|r| r.identity_id.clone()).collect();
        assert!(ids.contains("alice"));
        assert!(ids.contains("bob"));
    }

    #[test]
    fn identity_activity_resolves_dest_to_identity_for_blackhole_fallbacks() {
        let pool = test_pool();
        let dest_a = "11111111111111111111111111111111".to_string();
        let dest_b = "22222222222222222222222222222222".to_string();
        let identity_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let identity_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let rows = [
            (dest_a.clone(), 1.0, None, None),
            (dest_b.clone(), 2.0, None, None),
        ];

        assert_eq!(
            touch_identity_activity_for_service(
                &pool,
                "me",
                &rows[..1],
                Some(identity_a),
                "lxmf.delivery"
            ),
            1
        );
        assert_eq!(
            touch_identity_activity_for_service(
                &pool,
                "me",
                &rows[1..],
                Some(identity_b),
                "lxst.telephony"
            ),
            1
        );

        assert_eq!(
            identity_hash_for_dest(&pool, "me", &dest_a).as_deref(),
            Some(identity_a)
        );
        let found = identity_hashes_for_dests(&pool, "me", &[dest_a.clone(), dest_b.clone()]);
        assert_eq!(found.get(&dest_a).map(String::as_str), Some(identity_a));
        assert_eq!(found.get(&dest_b).map(String::as_str), Some(identity_b));
        assert!(identity_hash_for_dest(&pool, "me", "33333333333333333333333333333333").is_none());
    }

    #[test]
    fn migration_from_v27_creates_pending_blackholes_table() {
        // Build a pre-fix DB at version 27, then run init_schema and confirm
        // the migration runs and the table is queryable.
        let mgr = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version (version) VALUES (27);",
        )
        .unwrap();
        drop(conn);

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        let v: i64 = conn
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        // Table is queryable.
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_blackholes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn migration_from_v31_repairs_missing_identity_status_columns() {
        let mgr = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE schema_version (version INTEGER NOT NULL);
                INSERT INTO schema_version (version) VALUES (31);

                CREATE TABLE identities (
                    hash TEXT PRIMARY KEY,
                    lxmf_hash TEXT,
                    nickname TEXT DEFAULT '',
                    display_name TEXT DEFAULT '',
                    created_at REAL NOT NULL,
                    last_used REAL,
                    is_active INTEGER DEFAULT 0,
                    propagation_node TEXT DEFAULT '',
                    propagation_enabled INTEGER DEFAULT 0,
                    propagation_mode TEXT NOT NULL DEFAULT 'auto',
                    propagation_auto_favor_static INTEGER NOT NULL DEFAULT 1
                );
                INSERT INTO identities
                    (hash, lxmf_hash, nickname, display_name, created_at, last_used, is_active)
                VALUES
                    ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                     'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                     'Default',
                     'Default',
                     1.0,
                     2.0,
                     1);

                CREATE TABLE identity_activity (
                    dest_hash TEXT PRIMARY KEY,
                    identity_hash TEXT NOT NULL DEFAULT '',
                    last_seen REAL NOT NULL,
                    first_seen REAL NOT NULL,
                    announce_count INTEGER NOT NULL DEFAULT 1,
                    display_name TEXT NOT NULL DEFAULT '',
                    last_interface TEXT NOT NULL DEFAULT '',
                    services TEXT NOT NULL DEFAULT ''
                );
                "#,
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        let identity_cols = get_column_names(&conn, "identities").unwrap();
        assert!(identity_cols.iter().any(|c| c == "status"));
        let activity_cols = get_column_names(&conn, "identity_activity").unwrap();
        assert!(activity_cols.iter().any(|c| c == "status"));
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        drop(conn);

        let active = get_active_identity(&pool)
            .unwrap()
            .expect("active identity remains readable");
        assert_eq!(active.hash, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(active.status, "");
    }

    #[test]
    fn migration_from_v32_adds_lxmf_compression_support_column() {
        let mgr = SqliteConnectionManager::memory();
        let pool = r2d2::Pool::builder().max_size(1).build(mgr).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE schema_version (version INTEGER NOT NULL);
                INSERT INTO schema_version (version) VALUES (32);

                CREATE TABLE identity_activity (
                    dest_hash TEXT PRIMARY KEY,
                    identity_hash TEXT NOT NULL DEFAULT '',
                    last_seen REAL NOT NULL,
                    first_seen REAL NOT NULL,
                    announce_count INTEGER NOT NULL DEFAULT 1,
                    display_name TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT '',
                    last_interface TEXT NOT NULL DEFAULT '',
                    services TEXT NOT NULL DEFAULT ''
                );
                INSERT INTO identity_activity
                    (dest_hash, identity_hash, last_seen, first_seen, announce_count, display_name, status, last_interface, services)
                VALUES
                    ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                     'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                     10.0,
                     5.0,
                     3,
                     'Peer',
                     'Ready',
                     'RNode',
                     'lxmf.delivery');
                "#,
            )
            .unwrap();
        }

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        let activity_cols = get_column_names(&conn, "identity_activity").unwrap();
        assert!(
            activity_cols
                .iter()
                .any(|c| c == "lxmf_compression_support")
        );
        // No identity names the peer, so the per-identity cache (v51) drops it.
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM identity_activity", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0);
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn conditional_identity_prune_preserves_reobserved_and_runtime_protected_rows() {
        let pool = test_pool();
        let stale = "11111111111111111111111111111111".to_string();
        let reobserved = "22222222222222222222222222222222".to_string();
        let protected = "33333333333333333333333333333333".to_string();
        touch_identity_activity_for_service(
            &pool,
            "me",
            &[
                (stale.clone(), 1.0, None, None),
                (reobserved.clone(), 20.0, None, None),
                (protected.clone(), 1.0, None, None),
            ],
            None,
            PEER_SERVICE_LXMF_DELIVERY,
        );

        let deleted = delete_prunable_identity_activity(
            &pool,
            "me",
            &[stale.clone(), reobserved.clone(), protected.clone()],
            10.0,
            &std::collections::HashSet::from([protected.clone()]),
        )
        .unwrap();
        assert_eq!(deleted, vec![stale.clone()]);

        let conn = pool.get().unwrap();
        let remaining = conn
            .prepare("SELECT dest_hash FROM identity_activity ORDER BY dest_hash")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(remaining, vec![reobserved, protected]);
    }

    #[test]
    fn peers_age_out_after_a_day_unless_a_lifetime_was_stored() {
        let pool = test_pool();
        assert_eq!(DEFAULT_PRUNE_DAYS, 1);
        assert_eq!(get_prune_days(&pool), Some(1));
        set_setting(&pool, "known_identities_prune_days", "30");
        assert_eq!(get_prune_days(&pool), Some(30), "a stored lifetime stays");
        set_setting(&pool, "known_identities_prune_days", "0");
        assert_eq!(get_prune_days(&pool), None);
    }

    #[test]
    fn unprotected_peers_exclude_every_protection_and_flag_ratspeak() {
        let pool = test_pool();
        let hash = |n: u8| format!("{n:02x}").repeat(16);
        let services: &[(u8, &[&str])] = &[
            (1, &[PEER_SERVICE_LXMF_DELIVERY]),
            (
                2,
                &[PEER_SERVICE_LXMF_DELIVERY, PEER_SERVICE_RATSPEAK_CLIENT],
            ),
            (3, &[PEER_SERVICE_LXST_TELEPHONY]),
        ];
        for (n, services) in services {
            touch_identity_activity_for_services(
                &pool,
                "identity",
                &[(hash(*n), 1.0, None, None)],
                None,
                services,
                false,
            );
        }
        for n in 4..=11 {
            touch_identity_activity(&pool, "identity", &[(hash(n), 1.0, None, None)]);
        }
        save_identity(&pool, "identity", "", "Me", "Me");
        set_identity_propagation_node(&pool, "identity", &hash(8)).unwrap();
        pool.get()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO contacts(dest_hash, identity_id) VALUES ('{}', 'identity');
                 INSERT INTO blocked_contacts(dest_hash, identity_id) VALUES ('{}', 'identity');
                 INSERT INTO messages(id, source, destination, timestamp, identity_id)
                     VALUES ('in', '{}', 'me', 1, 'identity'), ('out', 'me', '{}', 1, 'identity');
                 INSERT INTO games(game_id, game, contact_hash, identity_id, challenger, created_at, updated_at)
                     VALUES ('g', 'chess', '{}', 'identity', 'me', 1, 1);
                 INSERT INTO app_sessions(session_id, identity_id, app_id, contact_hash)
                     VALUES ('s', 'identity', 'app', '{}');",
                hash(4),
                hash(5),
                hash(6),
                hash(7),
                hash(10),
                hash(11),
            ))
            .unwrap();

        let mut peers = find_unprotected_peers(
            &pool,
            "identity",
            &std::collections::HashSet::from([hash(9)]),
        );
        peers.sort_by(|a, b| a.dest_hash.cmp(&b.dest_hash));
        let found: Vec<(String, bool)> = peers
            .into_iter()
            .map(|peer| (peer.dest_hash, peer.ratspeak))
            .collect();
        assert_eq!(
            found,
            vec![(hash(1), false), (hash(2), true), (hash(3), false)]
        );
    }

    #[test]
    fn orphan_key_prune_keeps_peer_rows_and_every_protection() {
        let pool = test_pool();
        let hash = |n: u8| format!("{n:02x}").repeat(16);

        touch_identity_activity(&pool, "identity", &[(hash(2), 1.0, None, None)]);
        save_identity(&pool, "identity", &hash(3), "Me", "Me");
        set_identity_propagation_node(&pool, "identity", &hash(4)).unwrap();
        save_channel_hub(&pool, "identity", &hash(5), "Hub", "me", false).unwrap();
        pool.get()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO contacts(dest_hash, identity_id) VALUES ('{}', 'identity');
                 INSERT INTO blocked_contacts(dest_hash, identity_id) VALUES ('{}', 'identity');
                 INSERT INTO messages(id, source, destination, timestamp, identity_id)
                     VALUES ('out', 'me', '{}', 1, 'identity');
                 INSERT INTO games(game_id, game, contact_hash, identity_id, challenger, created_at, updated_at)
                     VALUES ('g', 'chess', '{}', 'identity', 'me', 1, 1);
                 INSERT INTO app_sessions(session_id, identity_id, app_id, contact_hash)
                     VALUES ('s', 'identity', 'app', '{}');",
                hash(6),
                hash(7),
                hash(8),
                hash(9),
                hash(10),
            ))
            .unwrap();
        let candidates: Vec<String> = (1..=11).map(hash).collect();

        let mut seen = Vec::new();
        let confirmed = confirm_orphan_identity_keys_after(
            &pool,
            "identity",
            &candidates,
            &std::collections::HashSet::from([hash(11)]),
            |eligible| {
                seen = eligible.to_vec();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(confirmed, vec![hash(1)]);
        assert_eq!(seen, confirmed);

        let failed = confirm_orphan_identity_keys_after(
            &pool,
            "identity",
            &candidates,
            &Default::default(),
            |_| Err("snapshot failed".into()),
        );
        assert_eq!(failed, Err("snapshot failed".into()));
    }

    #[test]
    fn contacts_and_selected_inbox_nodes_are_the_user_pins() {
        let pool = test_pool();
        let hash = |n: u8| format!("{n:02x}").repeat(16);
        save_identity(&pool, "a", "", "A", "A");
        save_identity(&pool, "b", "", "B", "B");
        set_identity_propagation_node(&pool, "a", &hash(1)).unwrap();
        save_contact(&pool, &hash(2), Some("Friend"), "trusted", "a");
        save_contact(&pool, &hash(3), None, "pending", "b");
        save_contact(&pool, &hash(1), None, "pending", "b");

        touch_identity_activity(&pool, "identity", &[(hash(4), 1.0, None, None)]);

        let mut pins = user_pinned_destinations(&pool, "a").unwrap();
        pins.sort();
        assert_eq!(pins, vec![hash(1), hash(2)]);
        let mut other = user_pinned_destinations(&pool, "b").unwrap();
        other.sort();
        assert_eq!(other, vec![hash(1), hash(3)]);
    }

    #[test]
    fn a_selected_or_replaced_inbox_node_stays_recorded_as_used() {
        let pool = test_pool();
        let first = "aa".repeat(16);
        let second = "bb".repeat(16);
        let synced = "cc".repeat(16);
        save_identity(&pool, "identity", "", "Me", "Me");
        set_identity_propagation_node(&pool, "identity", &first).unwrap();
        set_identity_propagation_node(&pool, "identity", &second).unwrap();
        assert!(record_used_propagation_node(
            &pool,
            "identity",
            &synced.to_uppercase()
        ));
        assert!(record_used_propagation_node(&pool, "identity", &synced));
        assert!(!record_used_propagation_node(
            &pool,
            "identity",
            "not-a-node"
        ));
        set_identity_propagation_node(&pool, "identity", "").unwrap();

        assert_eq!(
            used_propagation_nodes(&pool, "identity").unwrap(),
            std::collections::HashSet::from([first.clone(), second.clone(), synced.clone()])
        );
        assert_eq!(
            get_setting(&pool, "used_propagation_nodes:identity").unwrap(),
            format!("{first},{second},{synced}"),
            "each node is recorded once"
        );
    }

    #[test]
    fn forgetting_heard_inbox_nodes_keeps_one_heard_again() {
        let pool = test_pool();
        for (hash, last_seen) in [("aa", 10.0), ("bb", 30.0), ("cc", 10.0)] {
            save_propagation_node(
                &pool,
                "identity",
                &HeardPropagationNode {
                    dest_hash: hash.repeat(16),
                    app_data: vec![0x90],
                    hops: Some(1),
                    last_seen,
                },
            );
        }
        assert_eq!(
            forget_propagation_nodes(&pool, "identity", &["aa".repeat(16), "bb".repeat(16)], 20.0),
            1
        );
        let left: Vec<String> = load_propagation_nodes(&pool, "identity", 0.0, 10)
            .unwrap()
            .into_iter()
            .map(|node| node.dest_hash)
            .collect();
        assert_eq!(left, vec!["bb".repeat(16), "cc".repeat(16)]);
    }
}

#[cfg(test)]
mod voice_format_tests {
    use super::adopting_init_schema as init_schema;
    use super::*;
    #[test]
    fn explicit_voice_format_is_identity_and_destination_bound_and_migrates() {
        let pool = Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .unwrap();
        init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute_batch(
                "DROP TABLE conversation_voice_formats; UPDATE schema_version SET version=43;",
            )
            .unwrap();
        init_schema(&pool).unwrap();
        let a = "ab".repeat(16);
        let b = "cd".repeat(16);
        assert_eq!(voice_message_format(&pool, "alice", &a).unwrap(), 16);
        set_voice_message_format(&pool, "alice", &a, 3).unwrap();
        assert_eq!(voice_message_format(&pool, "alice", &a).unwrap(), 3);
        assert_eq!(voice_message_format(&pool, "bob", &a).unwrap(), 16);
        assert_eq!(voice_message_format(&pool, "alice", &b).unwrap(), 16);
        assert!(set_voice_message_format(&pool, "alice", &a, 4).is_err());
        assert!(set_voice_message_format(&pool, "alice", "handheld", 3).is_err());
        assert!(set_voice_message_format(&pool, "", &a, 3).is_err());
        set_voice_message_format(&pool, "alice", &a, 16).unwrap();
        assert_eq!(voice_message_format(&pool, "alice", &a).unwrap(), 16);
        delete_identity(&pool, "alice", true).unwrap();
        assert_eq!(
            pool.get()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM conversation_voice_formats", [], |r| r
                    .get::<_, u32>(0))
                .unwrap(),
            0
        );
    }
    #[test]
    fn stored_voice_mode_requires_an_unambiguous_message_in_this_identity() {
        let pool = Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .unwrap();
        init_schema(&pool).unwrap();
        assert!(stored_audio_mode(&pool, "alice", "clip.c2raw").is_err());
        pool.get().unwrap().execute("INSERT INTO messages(id,source,destination,timestamp,identity_id,audio_mode,audio_stored_name) VALUES('a','s','d',1,'alice',3,'clip.c2raw')",[]).unwrap();
        assert_eq!(stored_audio_mode(&pool, "alice", "clip.c2raw").unwrap(), 3);
        assert!(stored_audio_mode(&pool, "bob", "clip.c2raw").is_err());
        pool.get().unwrap().execute("INSERT INTO messages(id,source,destination,timestamp,identity_id,audio_mode,audio_stored_name) VALUES('b','s','d',2,'alice',16,'clip.c2raw')",[]).unwrap();
        assert!(stored_audio_mode(&pool, "alice", "clip.c2raw").is_err());
    }
}

#[cfg(test)]
mod schema54_catchup_tests {
    use super::*;

    // Synthetic schemas only: both historical meanings of version 53 must reach 54.
    #[test]
    fn schema54_reconciles_both_53_lineages_and_preserves_copy_state() {
        for scoped in [false, true] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch("CREATE TABLE schema_version(version INTEGER); INSERT INTO schema_version VALUES(53);
                CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT);
                CREATE TABLE identities(hash TEXT PRIMARY KEY,propagation_node TEXT);
                INSERT INTO identities VALUES('owner','');
                CREATE TABLE contacts(identity_id TEXT,dest_hash TEXT);
                INSERT INTO contacts VALUES('owner','peer');
                CREATE TABLE messages(id TEXT,identity_id TEXT,client_msg_id TEXT,state TEXT,source TEXT,destination TEXT,PRIMARY KEY(id,identity_id));
                INSERT INTO messages VALUES('sent','owner',NULL,'sent','owner','peer');
                INSERT INTO messages VALUES('queued','owner',NULL,'queued','owner','peer');
                CREATE TABLE propagation_nodes(dest_hash TEXT PRIMARY KEY,app_data BLOB,hops INTEGER,last_seen REAL);
                INSERT INTO propagation_nodes VALUES('old-node',X'00',1,1);").unwrap();
            if scoped {
                conn.execute_batch("CREATE TABLE identity_activity(identity_id TEXT,dest_hash TEXT,identity_hash TEXT,last_seen REAL,PRIMARY KEY(identity_id,dest_hash)); INSERT INTO identity_activity VALUES('owner','peer','key',1);").unwrap();
                scope_propagation_nodes(&conn).unwrap();
            } else {
                conn.execute_batch("CREATE TABLE identity_activity(dest_hash TEXT PRIMARY KEY,identity_hash TEXT,last_seen REAL,first_seen REAL); INSERT INTO identity_activity VALUES('peer','key',1,1);").unwrap();
            }
            let legacy =
                OUTBOX_SCHEMA_SQL.replace("    copy_sent   INTEGER NOT NULL DEFAULT 0,\n", "");
            conn.execute_batch(legacy.split("-- A copy of this attempt").next().unwrap())
                .unwrap();
            conn.execute_batch("INSERT INTO lxmf_outbox(identity_id,message_id,preference,profile,message,queued_at) VALUES('owner','sent','auto','default',X'00',1),('owner','queued','auto','default',X'00',1);").unwrap();
            if !scoped {
                ensure_outbox_copy_sent(&conn).unwrap();
            }
            run_migrations(&conn, 53).unwrap();
            assert_eq!(
                conn.query_row("SELECT version FROM schema_version", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                LAST_1X_STEP
            );
            assert_eq!(conn.query_row("SELECT count(*) FROM identity_activity WHERE identity_id='owner' AND dest_hash='peer'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
            assert_eq!(
                conn.query_row(
                    "SELECT identity_id FROM propagation_nodes WHERE dest_hash='old-node'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                ""
            );
            assert_eq!(
                conn.query_row(
                    "SELECT copy_sent FROM lxmf_outbox WHERE message_id='sent'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                1
            );
            assert_eq!(
                conn.query_row(
                    "SELECT copy_sent FROM lxmf_outbox WHERE message_id='queued'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            conn.execute_batch("UPDATE messages SET state='sent' WHERE id='queued';")
                .unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT copy_sent FROM lxmf_outbox WHERE message_id='queued'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                1
            );
            conn.execute_batch("UPDATE messages SET state='delivered' WHERE id='queued';")
                .unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM lxmf_outbox WHERE message_id='queued'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            run_migrations(&conn, 54).unwrap();
        }
    }
}

#[cfg(test)]
mod muted_conversation_tests {
    use super::*;
    use r2d2_sqlite::SqliteConnectionManager;

    const ME: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const LOUD: &str = "11111111111111111111111111111111";
    const QUIET: &str = "22222222222222222222222222222222";

    fn pool_with_unread() -> DbPool {
        let manager = SqliteConnectionManager::memory()
            .with_init(|connection| connection.execute_batch("PRAGMA foreign_keys=ON;"));
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        save_identity(&pool, ME, "", "Me", "Me");
        for (index, source) in [LOUD, QUIET, QUIET].into_iter().enumerate() {
            try_save_message(
                &pool,
                &format!("{index:064x}"),
                source,
                ME,
                "hi",
                "",
                index as f64,
                "received",
                "inbound",
                ME,
                "",
                "",
                "",
                "",
                "",
                "",
                None,
            )
            .unwrap();
        }
        pool
    }

    #[test]
    fn a_muted_conversation_leaves_the_badge_but_keeps_its_own_count() {
        let pool = pool_with_unread();
        assert_eq!(alerting_unread_total(&pool, ME), 3);
        set_conversation_muted(&pool, QUIET, ME, true).unwrap();
        assert!(is_conversation_muted(&pool, QUIET, ME));
        assert!(!is_conversation_muted(&pool, LOUD, ME));
        assert_eq!(alerting_unread_total(&pool, ME), 1);
        assert_eq!(
            get_all_unread_counts(&pool, ME)[QUIET],
            2,
            "the chat still counts its own"
        );
        set_conversation_muted(&pool, QUIET, ME, true).unwrap();
        assert_eq!(muted_conversations_conn(&pool.get().unwrap(), ME).len(), 1);
        set_conversation_muted(&pool, QUIET, ME, false).unwrap();
        assert_eq!(alerting_unread_total(&pool, ME), 3);
        assert!(
            set_conversation_muted(&pool, QUIET, "", true).is_err(),
            "never without an identity"
        );
    }

    #[test]
    fn deleting_a_conversation_or_its_identity_drops_the_mute() {
        let pool = pool_with_unread();
        set_conversation_muted(&pool, QUIET, ME, true).unwrap();
        delete_conversation(&pool, QUIET, ME);
        assert!(!is_conversation_muted(&pool, QUIET, ME));

        set_conversation_muted(&pool, LOUD, ME, true).unwrap();
        hide_conversation(&pool, LOUD, ME);
        assert!(
            is_conversation_muted(&pool, LOUD, ME),
            "Remove from list keeps it muted"
        );
        assert!(
            IDENTITY_CASCADE
                .iter()
                .any(|(table, _)| *table == "muted_conversations")
        );
    }
}

#[cfg(test)]
mod schema55_catchup_tests {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum Lineage {
        Production53,
        Production54,
        Split53,
        Split54,
    }

    /// Synthetic profiles only: each lineage's tables as its builds left them.
    fn profile(lineage: Lineage) -> Connection {
        let production = matches!(lineage, Lineage::Production53 | Lineage::Production54);
        let version = match lineage {
            Lineage::Production53 | Lineage::Split53 => 53,
            Lineage::Production54 | Lineage::Split54 => 54,
        };
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE schema_version(version INTEGER); INSERT INTO schema_version VALUES({version});
             CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE identities(hash TEXT PRIMARY KEY, propagation_node TEXT);
             INSERT INTO identities VALUES('owner', '');
             CREATE TABLE contacts(identity_id TEXT, dest_hash TEXT);
             INSERT INTO contacts VALUES('owner', 'peer');
             CREATE TABLE messages(id TEXT, identity_id TEXT, client_msg_id TEXT, state TEXT,
                 source TEXT, destination TEXT, PRIMARY KEY(id, identity_id));
             INSERT INTO messages VALUES('sent', 'owner', NULL, 'sent', 'owner', 'peer');
             INSERT INTO messages VALUES('queued', 'owner', NULL, 'queued', 'owner', 'peer');"
        ))
        .unwrap();
        if production {
            let emitted = if version == 54 {
                ", announce_emitted INTEGER NOT NULL DEFAULT 0"
            } else {
                ""
            };
            conn.execute_batch(&format!(
                "CREATE TABLE identity_activity(dest_hash TEXT PRIMARY KEY, identity_hash TEXT,
                     last_seen REAL, first_seen REAL, display_name TEXT NOT NULL DEFAULT ''{emitted});
                 INSERT INTO identity_activity(dest_hash, identity_hash, last_seen, first_seen, display_name)
                     VALUES('peer', 'key', 1, 1, 'Ada');
                 CREATE TABLE propagation_nodes(dest_hash TEXT PRIMARY KEY, app_data BLOB, hops INTEGER, last_seen REAL);
                 INSERT INTO propagation_nodes VALUES('old-node', X'00', 1, 1);"
            ))
            .unwrap();
            if version == 54 {
                conn.execute_batch(
                    "UPDATE identity_activity SET announce_emitted = 2000;
                     CREATE TABLE muted_conversations(dest_hash TEXT NOT NULL,
                         identity_id TEXT NOT NULL DEFAULT '', muted_at REAL,
                         PRIMARY KEY (dest_hash, identity_id));
                     INSERT INTO muted_conversations VALUES('peer', 'owner', 1), ('stray', '', 1);",
                )
                .unwrap();
            }
            // Production 53 tracks copies; its outbox has the column and triggers.
            conn.execute_batch(OUTBOX_SCHEMA_SQL).unwrap();
        } else {
            conn.execute_batch(
                "CREATE TABLE identity_activity(identity_id TEXT, dest_hash TEXT, identity_hash TEXT,
                     last_seen REAL, display_name TEXT NOT NULL DEFAULT '',
                     PRIMARY KEY(identity_id, dest_hash));
                 INSERT INTO identity_activity VALUES('owner', 'peer', 'key', 1, 'Ada');",
            )
            .unwrap();
            conn.execute_batch(PROPAGATION_NODES_SCHEMA_SQL).unwrap();
            conn.execute_batch(
                "INSERT INTO propagation_nodes VALUES('', 'old-node', X'00', 1, 1);",
            )
            .unwrap();
            let legacy =
                OUTBOX_SCHEMA_SQL.replace("    copy_sent   INTEGER NOT NULL DEFAULT 0,\n", "");
            conn.execute_batch(legacy.split("-- A copy of this attempt").next().unwrap())
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO lxmf_outbox(identity_id, message_id, preference, profile, message, queued_at)
             VALUES('owner', 'sent', 'auto', 'default', X'00', 1),
                   ('owner', 'queued', 'auto', 'default', X'00', 1);",
        )
        .unwrap();
        if production {
            conn.execute_batch("UPDATE lxmf_outbox SET copy_sent = 1 WHERE message_id = 'sent';")
                .unwrap();
        } else if version == 54 {
            // Split 54 is the lineage reconciliation alone.
            reconcile_lineages(&conn).unwrap();
        }
        conn
    }

    fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Every table's definition and rows, to compare two passes.
    fn dump(conn: &Connection) -> Vec<String> {
        let mut out: Vec<String> = conn
            .prepare("SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master ORDER BY type, name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for table in tables {
            let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = stmt.column_count();
            let rows = stmt
                .query_map([], |row| {
                    Ok((0..columns)
                        .map(|i| format!("{:?}", row.get_ref(i).unwrap()))
                        .collect::<Vec<_>>()
                        .join("|"))
                })
                .unwrap()
                .map(Result::unwrap);
            let mut rows: Vec<String> = rows.collect();
            rows.sort();
            out.extend(rows.into_iter().map(|row| format!("{table}: {row}")));
        }
        out
    }

    #[test]
    fn every_53_and_54_lineage_reaches_55_with_scoped_peers_announce_times_and_mutes() {
        for lineage in [
            Lineage::Production53,
            Lineage::Production54,
            Lineage::Split53,
            Lineage::Split54,
        ] {
            let conn = profile(lineage);
            let from: i64 = one(&conn, "SELECT version FROM schema_version");
            run_migrations(&conn, from).unwrap();
            assert_eq!(
                one::<i64>(&conn, "SELECT version FROM schema_version"),
                LAST_1X_STEP,
                "{lineage:?}"
            );
            let columns = get_column_names(&conn, "identity_activity").unwrap();
            assert!(
                columns.iter().any(|c| c == "identity_id")
                    && columns.iter().any(|c| c == "announce_emitted"),
                "{lineage:?}: {columns:?}"
            );
            assert!(table_exists(&conn, "call_log").unwrap(), "{lineage:?}");
            assert_eq!(
                one::<String>(
                    &conn,
                    "SELECT display_name FROM identity_activity WHERE identity_id = 'owner' AND dest_hash = 'peer'"
                ),
                "Ada",
                "{lineage:?}"
            );
            let emitted: i64 = one(
                &conn,
                "SELECT announce_emitted FROM identity_activity WHERE identity_id = 'owner'",
            );
            let expected = if matches!(lineage, Lineage::Production54) {
                2000
            } else {
                0
            };
            assert_eq!(emitted, expected, "{lineage:?}");
            let muted: Vec<(String, String)> = conn
                .prepare(
                    "SELECT dest_hash, identity_id FROM muted_conversations ORDER BY dest_hash",
                )
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let expected: Vec<(String, String)> = if matches!(lineage, Lineage::Production54) {
                vec![("peer".into(), "owner".into())]
            } else {
                Vec::new()
            };
            assert_eq!(muted, expected, "{lineage:?}: a mute keeps its identity");
            assert_eq!(
                one::<String>(
                    &conn,
                    "SELECT identity_id FROM propagation_nodes WHERE dest_hash = 'old-node'"
                ),
                "",
                "{lineage:?}"
            );
            assert_eq!(
                one::<i64>(
                    &conn,
                    "SELECT copy_sent FROM lxmf_outbox WHERE message_id = 'sent'"
                ),
                1,
                "{lineage:?}"
            );
            assert_eq!(
                one::<i64>(
                    &conn,
                    "SELECT copy_sent FROM lxmf_outbox WHERE message_id = 'queued'"
                ),
                0,
                "{lineage:?}"
            );
            // The current triggers are installed.
            conn.execute_batch("UPDATE messages SET state = 'sent' WHERE id = 'queued';")
                .unwrap();
            assert_eq!(
                one::<i64>(
                    &conn,
                    "SELECT copy_sent FROM lxmf_outbox WHERE message_id = 'queued'"
                ),
                1,
                "{lineage:?}"
            );

            // A second pass over the 55 step changes nothing.
            let before = dump(&conn);
            run_migrations(&conn, 54).unwrap();
            assert_eq!(dump(&conn), before, "{lineage:?}");
        }
    }

    #[test]
    fn a_schema_newer_than_this_build_is_refused() {
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(r2d2_sqlite::SqliteConnectionManager::memory())
            .unwrap();
        init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute(
                "UPDATE schema_version SET version = ?1",
                [SCHEMA_VERSION + 1],
            )
            .unwrap();
        let error = init_schema(&pool).unwrap_err();
        let newer = error.downcast_ref::<NewerSchema>().expect("typed refusal");
        assert_eq!(
            (newer.found, newer.supported),
            (SCHEMA_VERSION + 1, SCHEMA_VERSION)
        );
    }
}

#[cfg(test)]
mod schema56_tests {
    use super::adopting_init_schema as init_schema;
    use super::*;

    fn pool() -> DbPool {
        r2d2::Pool::builder()
            .max_size(1)
            .build(r2d2_sqlite::SqliteConnectionManager::memory())
            .unwrap()
    }

    /// A split profile at 55: today's schema without what 56 adds.
    fn split55() -> DbPool {
        let pool = pool();
        init_schema(&pool).unwrap();
        pool.get()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER message_delivery_sent; DROP TRIGGER message_delivery_arrived;
                 DROP TRIGGER message_delivery_retried; DROP TABLE message_delivery;
                 DROP TABLE call_log; UPDATE schema_version SET version = 55;
                 INSERT INTO messages (id, source, destination, timestamp, state, direction, identity_id)
                 VALUES ('m1', 'me', 'peer', 1.0, 'sending', 'outbound', 'owner'),
                        ('m2', 'peer', 'me', 1.0, 'delivered', 'inbound', 'owner');",
            )
            .unwrap();
        pool
    }

    fn schema(pool: &DbPool) -> Vec<String> {
        let conn = pool.get().unwrap();
        let mut stmt = conn
            .prepare("SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master ORDER BY type, name")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn a_55_profile_gains_the_call_log_and_delivery_times_once() {
        let pool = split55();
        init_schema(&pool).unwrap();
        let version: i64 = pool
            .get()
            .unwrap()
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let first = schema(&pool);
        init_schema(&pool).unwrap();
        assert_eq!(schema(&pool), first, "a second pass changes nothing");

        let exec = |sql: &str| pool.get().unwrap().execute_batch(sql).unwrap();
        exec("UPDATE messages SET state = 'sent' WHERE id = 'm1';");
        let facts = delivery_facts(&pool, "owner", "m1");
        assert!(facts.sent_at.is_some() && facts.delivered_at.is_none());
        exec("UPDATE messages SET state = 'delivered' WHERE id = 'm1';");
        assert!(delivery_facts(&pool, "owner", "m1").delivered_at.is_some());
        exec(
            "UPDATE messages SET state = 'failed' WHERE id = 'm1';
             UPDATE messages SET state = 'sending' WHERE id = 'm1';",
        );
        let retried = delivery_facts(&pool, "owner", "m1");
        assert_eq!((retried.sent_at, retried.delivered_at), (None, None));
        // An inbound message has no delivery of ours.
        exec("UPDATE messages SET state = 'sent' WHERE id = 'm2';");
        assert_eq!(
            delivery_facts(&pool, "owner", "m2"),
            DeliveryFacts::default()
        );
    }

    #[test]
    fn failed_tries_count_and_keep_their_last_error_for_their_identity() {
        let pool = split55();
        init_schema(&pool).unwrap();
        record_delivery_failure(&pool, "owner", "m1", Some("no_path"), 10.0).unwrap();
        record_delivery_failure(&pool, "owner", "m1", Some("no_proof"), 20.0).unwrap();
        record_delivery_failure(&pool, "owner", "m1", None, 25.0).unwrap();
        record_delivery_failure(&pool, "other", "m1", Some("no_path"), 30.0).unwrap();
        let facts = delivery_facts(&pool, "owner", "m1");
        assert_eq!(
            (
                facts.attempts,
                facts.last_try_at,
                facts.last_error.as_deref()
            ),
            (3, Some(25.0), Some("no_proof")),
            "running out of tries keeps the reason before it"
        );
        assert_eq!(
            delivery_facts(&pool, "other", "m1"),
            DeliveryFacts::default()
        );
        assert!(sent_message(&pool, "owner", "m1").is_some());
        assert!(
            sent_message(&pool, "other", "m1").is_none(),
            "another identity's"
        );
        assert!(
            sent_message(&pool, "owner", "m2").is_none(),
            "an inbound message"
        );
    }

    #[test]
    fn the_call_log_is_per_identity_and_counts_missed_calls_until_seen() {
        let pool = pool();
        init_schema(&pool).unwrap();
        record_call(&pool, "owner", "peer-a", "incoming", "missed", 100.0, 0).unwrap();
        record_call(&pool, "owner", "peer-b", "outgoing", "answered", 200.0, 65).unwrap();
        record_call(&pool, "owner", "peer-a", "incoming", "missed", 300.0, 0).unwrap();
        record_call(&pool, "other", "peer-c", "incoming", "missed", 400.0, 0).unwrap();
        assert!(record_call(&pool, "", "peer", "incoming", "missed", 1.0, 0).is_err());

        let calls = call_history(&pool, "owner", 50, None).unwrap();
        assert_eq!(
            calls.iter().map(|call| call.started_at).collect::<Vec<_>>(),
            [300.0, 200.0, 100.0]
        );
        assert_eq!(calls[1].duration_secs, 65);
        assert_eq!(
            call_history(&pool, "owner", 1, Some(300.0)).unwrap()[0].started_at,
            200.0
        );
        assert_eq!(missed_unseen_calls(&pool, "owner"), 2);
        mark_calls_seen(&pool, "owner", 150.0).unwrap();
        assert_eq!(missed_unseen_calls(&pool, "owner"), 1);
        assert_eq!(
            missed_unseen_calls(&pool, "other"),
            1,
            "another identity's stays"
        );
        assert!(call_history(&pool, "owner", 50, None).unwrap()[2].seen);
    }
}
