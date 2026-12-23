use std::io::{Seek, SeekFrom, Write};

use super::*;

const ROWS: i64 = 4000;

/// Every kind of thing a profile's database has, with rows on many pages.
fn database(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;
         CREATE TABLE people (hash TEXT PRIMARY KEY, name TEXT);
         CREATE TABLE messages (id TEXT NOT NULL, person TEXT, content TEXT, UNIQUE(id),
             FOREIGN KEY (person) REFERENCES people(hash));
         CREATE INDEX by_person ON messages(person, id);
         CREATE TABLE log (id INTEGER PRIMARY KEY AUTOINCREMENT, line TEXT);
         CREATE TABLE inserts (n INTEGER);
         CREATE VIRTUAL TABLE messages_fts USING fts5(content, content='messages', content_rowid='rowid');
         INSERT INTO people VALUES ('a', 'Ada'), ('b', 'Bea');
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {ROWS})
         INSERT INTO messages SELECT 'm' || i, iif(i % 2, 'a', 'b'), 'word' || i || ' ' || hex(randomblob(60)) FROM n;
         INSERT INTO messages_fts(messages_fts) VALUES ('rebuild');
         INSERT INTO log (line) SELECT id FROM messages;
         DELETE FROM log WHERE id > 10;
         CREATE TRIGGER count_messages AFTER INSERT ON messages
             BEGIN INSERT INTO inserts VALUES (1); INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content); END;
         PRAGMA wal_checkpoint(TRUNCATE);"
    ))
    .unwrap();
    conn
}

/// The leaf pages of `table`, in order.
fn leaves(conn: &Connection, table: &str) -> Vec<u64> {
    conn.prepare("SELECT pageno FROM dbstat WHERE name = ?1 AND pagetype = 'leaf' ORDER BY path")
        .unwrap()
        .query_map([table], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|page| page.unwrap() as u64)
        .collect()
}

fn tear(path: &Path, page: u64) {
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start((page - 1) * 4096)).unwrap();
    file.write_all(&[0xa5; 4096]).unwrap();
    file.sync_all().unwrap();
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// Tear the messages' leaves `pick` chooses; the rebuilt database, and how
/// many leaves there were.
fn torn(pick: impl Fn(&[u64]) -> Vec<u64>) -> (tempfile::TempDir, Connection, usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("damaged.db");
    let conn = database(&path);
    let pages = leaves(&conn, "messages");
    drop(conn);
    let bad = pick(&pages);
    for page in &bad {
        tear(&path, *page);
    }
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    let error = conn
        .execute(
            "VACUUM INTO ?1",
            [dir.path().join("plain.db").to_str().unwrap()],
        )
        .unwrap_err();
    assert!(is_damage(&error), "{error}");
    let bytes = std::fs::read(&path).unwrap();
    let target = dir.path().join("rebuilt.db");
    rebuild(&conn, &target).unwrap();
    assert_eq!(count(&conn, "PRAGMA foreign_keys"), 1, "put back");
    drop(conn);
    assert!(
        std::fs::read(&path).unwrap() == bytes,
        "the damaged one is only read"
    );
    let rebuilt = Connection::open(&target).unwrap();
    (dir, rebuilt, pages.len(), bad.len())
}

#[test]
fn torn_pages_cost_only_their_own_rows() {
    for (name, pick) in [
        (
            "first",
            (|pages: &[u64]| vec![pages[0]]) as fn(&[u64]) -> Vec<u64>,
        ),
        ("middle", |pages| vec![pages[pages.len() / 2]]),
        ("last", |pages| vec![pages[pages.len() - 1]]),
        ("several", |pages| {
            vec![
                pages[2],
                pages[4],
                pages[pages.len() / 2],
                pages[pages.len() - 1],
            ]
        }),
    ] {
        let (_dir, conn, pages, bad) = torn(pick);
        let kept = count(&conn, "SELECT count(*) FROM messages");
        let page = ROWS / pages as i64 + 2;
        assert!(
            kept < ROWS && kept >= ROWS - page * bad as i64,
            "{name}: {kept}"
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM people"), 2, "{name}");
        assert_eq!(count(&conn, "SELECT count(*) FROM log"), 10, "{name}");
        // The search index, the triggers and the ids already given out.
        let found =
            "SELECT count(*) FROM messages_fts JOIN messages ON messages.rowid = messages_fts.rowid
                     WHERE messages_fts MATCH 'word1000' AND messages.id = 'm1000'";
        assert_eq!(count(&conn, found), 1, "{name}");
        assert_eq!(count(&conn, "SELECT count(*) FROM inserts"), 0, "{name}");
        conn.execute_batch("INSERT INTO messages VALUES ('new', 'a', 'fresh'); INSERT INTO log (line) VALUES ('x');")
            .unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM inserts"), 1, "{name}");
        assert_eq!(count(&conn, "SELECT max(id) FROM log"), ROWS + 1, "{name}");
    }
}

#[test]
fn a_table_with_nothing_left_costs_no_other() {
    let (_dir, conn, _, _) = torn(<[u64]>::to_vec);
    assert_eq!(count(&conn, "SELECT count(*) FROM messages"), 0);
    assert_eq!(count(&conn, "SELECT count(*) FROM people"), 2);
}

#[test]
fn ids_far_apart_end_in_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("damaged.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sparse (id INTEGER PRIMARY KEY, line TEXT);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
         INSERT INTO sparse SELECT i * 1000000007, hex(randomblob(50)) FROM n;",
    )
    .unwrap();
    let pages = leaves(&conn, "sparse");
    drop(conn);
    tear(&path, pages[pages.len() / 2]);
    let target = dir.path().join("rebuilt.db");
    rebuild(&Connection::open(&path).unwrap(), &target).unwrap();
    let kept = count(
        &Connection::open(&target).unwrap(),
        "SELECT count(*) FROM sparse",
    );
    assert!(kept > 1800, "{kept}");
}
