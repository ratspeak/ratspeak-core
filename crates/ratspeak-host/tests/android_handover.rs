//! Android's hand-over checks over real profiles: Ratspeak Core reads its
//! pulled copy, its host adopts and serves it, and Ratspeak's copy may go only
//! once the served profile keeps everything the copy had.

use std::path::Path;

use ratspeak_host::handover_check::{self, CheckError};
use ratspeak_host::host::{Host, HostOptions};

/// Ratspeak 1.0.36's profile (schema 46), in WAL mode as 1.0.36 leaves it,
/// with an identity's key as a pull brings it.
fn production_profile(root: &Path) {
    let dir = root.join(".ratspeak");
    std::fs::create_dir_all(&dir).unwrap();
    let conn = ratspeak_host::db::cipher::open(dir.join("ratspeak.db")).unwrap();
    conn.execute_batch(include_str!(
        "../../ratspeak-db/tests/fixtures/production-1.0.36.sql"
    ))
    .unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
}

async fn serve(root: &Path) -> Host {
    Host::start_with_options(
        root.to_path_buf(),
        "test",
        ratspeak_host::HostLimits::desktop(),
        HostOptions {
            adopt_legacy: true,
            ..HostOptions::at(ratspeak_ipc::Endpoint::for_data_root(root))
        },
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pulled_1x_copy_is_kept_whole_once_served() {
    let root = tempfile::tempdir().unwrap();
    production_profile(root.path());
    let copy = handover_check::summarize(root.path(), true).unwrap();
    assert_eq!(copy.schema, 46);
    assert!(copy.messages > 0 && copy.contacts > 0, "{copy:?}");

    let host = serve(root.path()).await;
    let served = handover_check::summarize(root.path(), false).unwrap();
    assert!(
        handover_check::kept(&copy, &served, root.path()),
        "{copy:?} {served:?}"
    );
    assert!(ratspeak_host::db::adoption::record(root.path()).is_some());

    // One message lost on the way, and Ratspeak's copy must stay.
    host.state
        .db
        .get()
        .unwrap()
        .execute(
            "DELETE FROM messages WHERE rowid = (SELECT MIN(rowid) FROM messages)",
            [],
        )
        .unwrap();
    let short = handover_check::summarize(root.path(), false).unwrap();
    assert!(!handover_check::kept(&copy, &short, root.path()));
    host.stop().await;
}

#[test]
fn a_copy_from_a_newer_ratspeak_is_refused_unopened() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(".ratspeak");
    std::fs::create_dir_all(&dir).unwrap();
    let conn = ratspeak_host::db::cipher::open(dir.join("ratspeak.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_version (version INTEGER NOT NULL); INSERT INTO schema_version VALUES (9999);",
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        handover_check::summarize(root.path(), true),
        Err(CheckError::Newer)
    );
}

#[test]
fn a_copy_with_a_damaged_index_or_table_is_rebuilt_from_what_reads() {
    let root = tempfile::tempdir().unwrap();
    production_profile(root.path());
    let db = root.path().join(".ratspeak/ratspeak.db");
    // An index that misses rows: it leaves the schema while rows go in, then comes back.
    let conn = ratspeak_host::db::cipher::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE torn (a INTEGER); CREATE INDEX torn_a ON torn(a);")
        .unwrap();
    let (sql, page): (String, i64) = conn
        .query_row(
            "SELECT sql, rootpage FROM sqlite_master WHERE name = 'torn_a'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    conn.execute_batch(
        "PRAGMA writable_schema = ON; DELETE FROM sqlite_master WHERE name = 'torn_a';",
    )
    .unwrap();
    drop(conn);
    let conn = ratspeak_host::db::cipher::open(&db).unwrap();
    conn.execute_batch("INSERT INTO torn VALUES (1), (2), (3);")
        .unwrap();
    conn.execute_batch("PRAGMA writable_schema = ON;").unwrap();
    conn.execute(
        "INSERT INTO sqlite_master (type, name, tbl_name, rootpage, sql) VALUES ('index', 'torn_a', 'torn', ?1, ?2)",
        rusqlite::params![page, sql],
    )
    .unwrap();
    drop(conn);
    // The served check reads counts only.
    assert!(handover_check::summarize(root.path(), false).is_ok());
    // The pulled copy is this host's: only its indexes are rebuilt, and it is taken.
    assert!(handover_check::summarize(root.path(), true).is_ok());
    let conn = ratspeak_host::db::cipher::open(&db).unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    let (table, size): (i64, i64) = (
        conn.query_row(
            "SELECT rootpage FROM sqlite_master WHERE name = 'torn'",
            [],
            |row| row.get(0),
        )
        .unwrap(),
        conn.query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap(),
    );
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);
    let before = handover_check::summarize(root.path(), false).unwrap();
    // A table's own page torn: only what was on it is lost.
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new().write(true).open(&db).unwrap();
    file.seek(SeekFrom::Start(((table - 1) * size) as u64))
        .unwrap();
    file.write_all(&vec![0xa5; size as usize]).unwrap();
    drop(file);
    assert_eq!(
        handover_check::summarize(root.path(), true),
        Ok(before.clone())
    );
    let lost = ratspeak_host::db::adoption::adopt(root.path(), &mut |_| {})
        .unwrap()
        .and_then(|record| record.rebuilt)
        .expect("the record says it was rebuilt");
    assert_eq!((lost.lost_messages, lost.lost_contacts), (Some(0), Some(0)));
    // Nothing a database could be read from.
    std::fs::write(&db, vec![0xa5; 8192]).unwrap();
    assert!(handover_check::summarize(root.path(), true).is_err());
}
