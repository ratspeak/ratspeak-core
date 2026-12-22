use std::path::PathBuf;

use ratspeak_vault::opened::{KeystoreChoice, forget, key_or_new};

use super::*;
use crate::db::{init_pool, init_schema, open_untouched};

const SECRET: &str = "the heron stands in the marsh";

fn key(root: &Path) -> DbKey {
    let app_dir = root.join(".ratspeak");
    std::fs::create_dir_all(&app_dir).unwrap();
    DbKey::of(&key_or_new(&app_dir, KeystoreChoice::File).unwrap())
}

fn database(root: &Path) -> PathBuf {
    root.join(".ratspeak/ratspeak.db")
}

fn save(conn: &Connection, id: usize, content: &str) {
    conn.execute(
        "INSERT INTO messages (id, source, destination, content, title, timestamp, identity_id)
         VALUES (?1, 'aa', 'bb', ?2, '', 1.0, 'me')",
        rusqlite::params![format!("m{id}"), content],
    )
    .unwrap();
}

fn found(conn: &Connection, word: &str) -> Vec<String> {
    conn.prepare(
        "SELECT m.id FROM messages_fts f JOIN messages m ON m.rowid = f.rowid
         WHERE messages_fts MATCH ?1 ORDER BY m.id",
    )
    .unwrap()
    .query_map([word], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// A plain profile with gaps in its row numbers and pages still in its log.
fn plain_profile() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let pool = init_pool(root.path()).unwrap();
    init_schema(&pool).unwrap();
    let conn = pool.get().unwrap();
    for id in 0..400 {
        save(&conn, id, &format!("{SECRET} number{id}"));
    }
    conn.execute("DELETE FROM messages WHERE rowid % 3 = 0", [])
        .unwrap();
    root
}

fn holds(root: &Path, text: &str) -> bool {
    std::fs::read_dir(root.join(".ratspeak"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .any(|path| {
            let bytes = std::fs::read(path).unwrap();
            bytes
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        })
}

#[test]
fn an_existing_database_is_encrypted_whole() {
    let root = plain_profile();
    assert!(holds(root.path(), SECRET));
    assert_eq!(profile_encrypted(root.path()).unwrap(), Some(false));
    let before = shape(&open(database(root.path())).unwrap()).unwrap();

    assert!(encrypt(root.path(), &key(root.path())).unwrap());
    assert!(
        !encrypt(root.path(), &key(root.path())).unwrap(),
        "only once"
    );
    assert_eq!(profile_encrypted(root.path()).unwrap(), Some(true));
    assert!(!holds(root.path(), SECRET));
    assert!(!holds(root.path(), "CREATE TABLE"));

    let conn = open(database(root.path())).unwrap();
    assert_eq!(shape(&conn).unwrap(), before);
    assert_eq!(found(&conn, "number100"), ["m100"]);
    assert_eq!(found(&conn, "number101").len(), 0, "a deleted message");
    drop(conn);

    let pool = init_pool(root.path()).unwrap();
    init_schema(&pool).unwrap();
    let conn = pool.get().unwrap();
    save(&conn, 1000, &format!("{SECRET} afterwards"));
    assert_eq!(found(&conn, "afterwards"), ["m1000"]);
    assert!(!holds(root.path(), SECRET), "the write-ahead log too");
}

#[test]
fn a_new_profile_is_encrypted_from_its_first_byte() {
    let root = tempfile::tempdir().unwrap();
    key(root.path());
    let pool = init_pool(root.path()).unwrap();
    init_schema(&pool).unwrap();
    save(&pool.get().unwrap(), 1, SECRET);
    assert_eq!(profile_encrypted(root.path()).unwrap(), Some(true));
    assert!(!holds(root.path(), SECRET));
}

#[test]
fn without_its_key_an_encrypted_database_is_refused_untouched() {
    let root = plain_profile();
    encrypt(root.path(), &key(root.path())).unwrap();
    let bytes = std::fs::read(database(root.path())).unwrap();
    let app_dir = root.path().join(".ratspeak");
    let refused = || {
        forget(&app_dir);
        let read = open_untouched(root.path()).unwrap_err();
        let pool = init_pool(root.path()).unwrap_err();
        assert!(key_error(pool.as_ref()).is_some(), "{pool}");
        let wrapped = io::Error::other(read);
        format!("{:?}", key_error(&wrapped).expect("a key error"))
    };
    let device = app_dir.join("device.key");
    let secret = std::fs::read(&device).unwrap();

    std::fs::remove_file(&device).unwrap();
    assert_eq!(refused(), "NotOnThisDevice");
    std::fs::write(&device, [0; 32]).unwrap();
    assert_eq!(refused(), "NotOnThisDevice");
    std::fs::write(&device, secret).unwrap();
    forget(&app_dir);
    assert!(open_untouched(root.path()).is_ok());

    // Another profile's key is a database that does not read, not a crash.
    let conn = Connection::open(database(root.path())).unwrap();
    key(plain_profile().path()).apply(&conn).unwrap();
    assert!(crate::db::stored_version(&conn).is_err());
    drop(conn);
    assert_eq!(std::fs::read(database(root.path())).unwrap(), bytes);
}

#[test]
fn a_database_attaches_with_its_own_key_or_none() {
    let main = plain_profile();
    encrypt(main.path(), &key(main.path())).unwrap();
    let (plain, sealed) = (plain_profile(), plain_profile());
    encrypt(sealed.path(), &key(sealed.path())).unwrap();
    let conn = open(database(main.path())).unwrap();
    for other in [&plain, &sealed] {
        attach(&conn, &database(other.path()), "staged").unwrap();
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM staged.messages", [], |row| row.get(0))
            .unwrap();
        assert!(rows > 200);
        conn.execute_batch("DETACH DATABASE staged").unwrap();
    }
}

#[test]
fn an_older_build_cannot_read_or_change_it() {
    let root = plain_profile();
    encrypt(root.path(), &key(root.path())).unwrap();
    let bytes = std::fs::read(database(root.path())).unwrap();
    let conn = Connection::open(database(root.path())).unwrap();
    assert!(conn.execute_batch("PRAGMA journal_mode=WAL;").is_err());
    assert!(
        conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
            .is_err()
    );
    drop(conn);
    assert_eq!(std::fs::read(database(root.path())).unwrap(), bytes);
}

#[test]
fn an_interrupted_copy_is_made_again() {
    let root = plain_profile();
    let staged = root.path().join(".ratspeak").join(STAGED);
    std::fs::write(&staged, b"half a copy").unwrap();
    assert!(encrypt(root.path(), &key(root.path())).unwrap());
    assert!(!staged.exists());
}

#[test]
fn a_failed_copy_leaves_the_plain_database_working() {
    let root = plain_profile();
    let staged = root.path().join(".ratspeak").join(STAGED);
    // SQLite cannot write a database where a folder is.
    std::fs::create_dir(&staged).unwrap();
    std::fs::write(staged.join("in the way"), b"").unwrap();
    assert!(encrypt(root.path(), &key(root.path())).is_err());
    let pool = init_pool(root.path()).unwrap();
    assert_eq!(found(&pool.get().unwrap(), "number100"), ["m100"]);
}

#[test]
fn a_damaged_page_is_an_error_not_text() {
    let root = plain_profile();
    encrypt(root.path(), &key(root.path())).unwrap();
    let mut bytes = std::fs::read(database(root.path())).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(database(root.path()), bytes).unwrap();
    let conn = open(database(root.path())).unwrap();
    assert!(!matches!(crate::db::integrity_ok(&conn), Ok(true)));
}
