//! A damaged plain database rebuilt from the rows that still read. SQLite
//! refuses a whole statement over one bad page, so each table is copied in
//! ranges, halved around whatever does not read.

use std::collections::VecDeque;
use std::path::Path;

use rusqlite::{Connection, ErrorCode};
use serde::{Deserialize, Serialize};

use crate::{adoption, cipher, db};

/// Ranges tried in one damaged table. The largest go first, so running out
/// costs only rows beside a damaged page whose ids are far apart.
const MAX_RANGES: usize = 100_000;
/// Added to a database's name for what rebuilding it lost.
const NOTE: &str = ".rebuilt.json";

/// What a rebuilt database lost: `None` when too much was damaged to count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rebuilt {
    pub lost_messages: Option<u64>,
    pub lost_contacts: Option<u64>,
}

/// `error` says the database file itself is damaged, not that a disk is full.
pub fn is_damage(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => {
            failure.code == ErrorCode::DatabaseCorrupt
                || matches!(
                    failure.extended_code,
                    rusqlite::ffi::SQLITE_IOERR_READ
                        | rusqlite::ffi::SQLITE_IOERR_SHORT_READ
                        | rusqlite::ffi::SQLITE_IOERR_CORRUPTFS
                )
        }
        _ => false,
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Write everything readable in `conn`'s database to a new one at `target`,
/// whole and with its indexes, triggers and search index rebuilt. `conn`'s
/// database is only read.
pub fn rebuild(conn: &Connection, target: &Path) -> rusqlite::Result<Rebuilt> {
    let path = target
        .to_str()
        .ok_or_else(|| rusqlite::Error::InvalidPath(target.into()))?;
    let enforced: bool = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    // Tables fill in any order, and a lost row may leave others without it.
    conn.pragma_update(None, "foreign_keys", false)?;
    conn.execute("ATTACH DATABASE ?1 AS salvage KEY ''", [path])?;
    let filled = fill(conn);
    conn.flush_prepared_statement_cache();
    let detached = conn.execute_batch("DETACH DATABASE salvage");
    conn.pragma_update(None, "foreign_keys", enforced)?;
    filled?;
    detached?;

    let rebuilt = cipher::open(target)?;
    if !db::integrity_ok(&rebuilt)? {
        return Err(damage("the rebuilt database is not whole"));
    }
    // The damaged one counts through an index where it can, which may be whole.
    let count = |conn: &Connection, table: &str| {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get::<_, i64>(0)
        })
        .ok()
    };
    let lost = |table: &str| {
        let (had, kept) = (count(conn, table)?, count(&rebuilt, table)?);
        Some(u64::try_from(had - kept).unwrap_or(0))
    };
    let rebuilt = Rebuilt {
        lost_messages: lost("messages"),
        lost_contacts: lost("contacts"),
    };
    tracing::warn!(
        reason = "database_damaged",
        lost_messages = ?rebuilt.lost_messages,
        lost_contacts = ?rebuilt.lost_contacts,
        "rebuilt a damaged database from what still reads"
    );
    Ok(rebuilt)
}

/// [`rebuild`] the plain database at `path` and open the result there. What
/// it lost is left beside it for [`take_note`].
pub fn rebuild_in_place(path: &Path) -> rusqlite::Result<Connection> {
    let io = |error: std::io::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(error));
    let beside = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        std::path::PathBuf::from(name)
    };
    if cipher::is_encrypted(path).map_err(io)? != Some(false) {
        return Err(damage("an encrypted database cannot be rebuilt"));
    }
    let staged = beside(".rebuilt");
    let remove = |file: &Path| match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(io(error)),
        _ => Ok(()),
    };
    remove(&staged)?;
    let conn = Connection::open(path)?;
    let rebuilt = rebuild(&conn, &staged)?;
    drop(conn);
    for side in ["-wal", "-shm"] {
        remove(&beside(side))?;
    }
    adoption::sync_file(&staged).map_err(io)?;
    if let Ok(note) = serde_json::to_vec(&rebuilt) {
        std::fs::write(beside(NOTE), note).map_err(io)?;
    }
    std::fs::rename(&staged, path).map_err(io)?;
    cipher::open(path)
}

/// What [`rebuild_in_place`] lost in the database at `path`, once.
pub fn take_note(path: &Path) -> Option<Rebuilt> {
    let mut note = path.as_os_str().to_owned();
    note.push(NOTE);
    let bytes = std::fs::read(&note).ok()?;
    let _ = std::fs::remove_file(&note);
    serde_json::from_slice(&bytes).ok()
}

fn damage(message: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        Some(message.into()),
    )
}

struct Object {
    kind: String,
    name: String,
    sql: String,
}

fn fill(conn: &Connection) -> rusqlite::Result<()> {
    let objects = conn
        .prepare(
            "SELECT type, name, sql FROM main.sqlite_schema
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid",
        )?
        .query_map([], |row| {
            Ok(Object {
                kind: row.get(0)?,
                name: row.get(1)?,
                sql: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let searches: Vec<&str> = objects
        .iter()
        .filter(|object| {
            object
                .sql
                .to_ascii_uppercase()
                .starts_with("CREATE VIRTUAL")
        })
        .map(|object| object.name.as_str())
        .collect();
    // A search index's own tables come with it.
    let part_of_search = |name: &str| {
        searches.iter().any(|search| {
            name.strip_prefix(search)
                .is_some_and(|rest| rest.starts_with('_'))
        })
    };
    let (tables, rest): (Vec<_>, Vec<_>) = objects
        .iter()
        .filter(|object| !part_of_search(&object.name) && !searches.contains(&object.name.as_str()))
        .partition(|object| object.kind == "table");

    conn.execute_batch("PRAGMA salvage.synchronous=OFF;")?;
    for table in &tables {
        create(conn, &table.sql)?;
    }
    // Unique indexes first: a row a damaged page repeats goes in once.
    for index in rest.iter().filter(|object| object.kind == "index") {
        create(conn, &index.sql)?;
    }
    for table in &tables {
        copy_table(conn, &table.name)?;
    }
    if db::table_exists(conn, "sqlite_sequence")? {
        // Ids already given out are never given again, even when their rows are lost.
        let kept = conn.execute(
            "INSERT INTO salvage.sqlite_sequence (name, seq)
             SELECT name, seq FROM main.sqlite_sequence AS old
             WHERE NOT EXISTS (SELECT 1 FROM salvage.sqlite_sequence AS new WHERE new.name = old.name)",
            [],
        );
        let raised = conn.execute(
            "UPDATE salvage.sqlite_sequence SET seq = max(seq, coalesce(
                 (SELECT old.seq FROM main.sqlite_sequence AS old
                  WHERE old.name = salvage.sqlite_sequence.name), 0))",
            [],
        );
        for done in [kept, raised] {
            match done {
                Err(error) if !is_damage(&error) => return Err(error),
                _ => {}
            }
        }
    }
    for object in objects
        .iter()
        .filter(|object| searches.contains(&object.name.as_str()))
    {
        create(conn, &object.sql)?;
        let name = quoted(&object.name);
        conn.execute_batch(&format!(
            "INSERT INTO salvage.{name}({name}) VALUES('rebuild')"
        ))?;
    }
    for object in rest.iter().filter(|object| object.kind != "index") {
        create(conn, &object.sql)?;
    }
    Ok(())
}

/// Run a stored `CREATE` in the new database. SQLite stores each as
/// `CREATE [UNIQUE|VIRTUAL] <KIND> <name>…`, without a schema or `IF NOT EXISTS`.
fn create(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    let upper = sql.to_ascii_uppercase();
    let at = [" TABLE ", " INDEX ", " TRIGGER ", " VIEW "]
        .iter()
        .filter_map(|kind| upper.find(kind).map(|at| at + kind.len()))
        .min()
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let name = sql[at..].trim_start();
    conn.execute_batch(&format!("{}salvage.{name}", &sql[..at]))
}

fn copy_table(conn: &Connection, table: &str) -> rusqlite::Result<()> {
    let name = quoted(table);
    let columns = conn
        .prepare(&format!("PRAGMA main.table_info({name})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .map(|column| quoted(column))
        .collect::<Vec<_>>()
        .join(", ");
    let copy = Copy {
        conn,
        all: format!(
            "INSERT OR IGNORE INTO salvage.{name} (_rowid_, {columns})
             SELECT _rowid_, {columns} FROM main.{name} NOT INDEXED"
        ),
        next: format!(
            "SELECT _rowid_ FROM main.{name} NOT INDEXED WHERE _rowid_ >= ?1 ORDER BY _rowid_ LIMIT 1"
        ),
    };
    match conn.execute(&copy.all, []) {
        Err(error) if is_damage(&error) => {}
        done => return done.map(drop),
    }
    let kept = match copy.last()? {
        Some(last) => copy.range(0, last)?,
        None => 0,
    };
    tracing::warn!(
        reason = "table_rebuilt",
        table,
        kept,
        "rebuilt a damaged table from its readable rows"
    );
    Ok(())
}

struct Copy<'a> {
    conn: &'a Connection,
    all: String,
    next: String,
}

impl Copy<'_> {
    /// The first row at or after `id`: `Err(())` when the page there is damaged.
    fn seek(&self, id: i64) -> rusqlite::Result<Result<Option<i64>, ()>> {
        let found = self
            .conn
            .prepare_cached(&self.next)?
            .query_row([id], |row| row.get(0));
        match found {
            Ok(id) => Ok(Ok(Some(id))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Ok(None)),
            Err(error) if is_damage(&error) => Ok(Err(())),
            Err(error) => Err(error),
        }
    }

    /// An id at or past the last row that can be reached.
    fn last(&self) -> rusqlite::Result<Option<i64>> {
        if self.seek(i64::MAX)?.is_ok() {
            // The end reads, so it is known: halve down to it.
            let (mut low, mut high) = (0i64, i64::MAX);
            while low < high {
                let middle = low + (high - low) / 2;
                if matches!(self.seek(middle)?, Ok(None)) {
                    high = middle;
                } else {
                    low = middle + 1;
                }
            }
            return Ok(Some(low));
        }
        // The last page does not read: the highest id that does, found from
        // the highest power of two that does.
        let mut reached = None;
        for power in 0..63 {
            let id = 1i64 << power;
            if matches!(self.seek(id)?, Ok(Some(_))) {
                reached = Some(id);
            }
        }
        let mut low = match reached {
            Some(id) => id,
            None if matches!(self.seek(0)?, Ok(Some(_))) => 0,
            None => return Ok(None),
        };
        let mut high = low.saturating_mul(2).max(1);
        while low + 1 < high {
            let middle = low + (high - low) / 2;
            if matches!(self.seek(middle)?, Ok(Some(_))) {
                low = middle;
            } else {
                high = middle;
            }
        }
        Ok(Some(low))
    }

    /// Copy the readable rows whose ids are in `low..=high`.
    fn range(&self, low: i64, high: i64) -> rusqlite::Result<usize> {
        let sql = format!("{} WHERE _rowid_ BETWEEN ?1 AND ?2", self.all);
        let mut statement = self.conn.prepare(&sql)?;
        let mut kept = 0;
        let mut ranges = VecDeque::from([(low, high)]);
        for _ in 0..MAX_RANGES {
            let Some((low, high)) = ranges.pop_front() else {
                break;
            };
            match statement.execute([low, high]) {
                Ok(copied) => kept += copied,
                Err(error) if is_damage(&error) => {
                    if low < high {
                        let middle = low + (high - low) / 2;
                        ranges.extend([(low, middle), (middle + 1, high)]);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(kept)
    }
}

#[cfg(test)]
mod tests;
