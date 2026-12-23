//! SQLite connection, transactions and the schema check (`adapters/storage/db.py`, ADR 0002, ADR 0049).
//!
//! Python owns the schema. Rust never creates a database and never migrates one: it refuses to run when the file is
//! not at exactly the version this binary was written for.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::{Error, Result};

/// The last migration in `src/jobpipe/adapters/storage/migrations/` this code was checked against.
pub const SCHEMA_VERSION: i64 = 8;

/// Same as Python: a writer may wait this long for another writer.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Opens an existing database with the settings Python uses, then checks its schema.
pub fn open(path: &Path) -> Result<Connection> {
    // No CREATE flag: a wrong JOBPIPE_HOME must be an error, not a new empty database.
    let conn = open_any_schema(path)?;
    check_schema(&conn)?;
    Ok(conn)
}

/// For the self-check, which reports a wrong schema instead of failing on it.
pub fn open_any_schema(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| Error::Schema(format!("{}: {e}", path.display())))?;
    configure(&conn)?;
    Ok(conn)
}

/// Read-only, for checks that must not touch the database.
pub fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| Error::Schema(format!("{}: {e}", path.display())))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    check_schema(&conn)?;
    Ok(conn)
}

fn configure(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?; // first: the statements below may meet a lock
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
    conn.query_row("PRAGMA journal_size_limit=67108864", [], |_| Ok(()))?;
    Ok(())
}

pub fn check_schema(conn: &Connection) -> Result<()> {
    let have: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )
        .map_err(|e| Error::Schema(format!("cannot read schema_migrations: {e}")))?;
    match have {
        SCHEMA_VERSION => Ok(()),
        v if v < SCHEMA_VERSION => Err(Error::Schema(format!(
            "the database is at version {v}, this binary needs {SCHEMA_VERSION}: run `jobpipe migrate`"
        ))),
        v => Err(Error::Schema(format!(
            "the database is at version {v}, newer than this binary ({SCHEMA_VERSION}): build a newer one"
        ))),
    }
}

/// `BEGIN IMMEDIATE ... COMMIT`; any error, a failed COMMIT included, rolls back. Not reentrant. Keep the closure
/// short: no scans and no network inside, every other writer gives up after 30 s (ADR 0048).
pub fn tx<T>(conn: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let t = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let out = f(&t)?;
    t.commit()?;
    Ok(out)
}

/// The Python migrations, embedded for tests.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    macro_rules! migration {
        ($name:literal) => {
            (
                $name,
                include_str!(concat!(
                    "../../../../src/jobpipe/adapters/storage/migrations/",
                    $name
                )),
            )
        };
    }

    pub const MIGRATIONS: &[(&str, &str)] = &[
        migration!("0001_init.sql"),
        migration!("0002_collect.sql"),
        migration!("0003_workers.sql"),
        migration!("0004_inbox.sql"),
        migration!("0005_questions.sql"),
        migration!("0006_questions_auto.sql"),
        migration!("0007_question_llm_fails.sql"),
        migration!("0008_held_messages.sql"),
    ];

    pub fn migrate(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL)",
        )?;
        for (i, (name, sql)) in MIGRATIONS.iter().enumerate() {
            conn.execute_batch(sql)?;
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?, ?, '')",
                (i as i64 + 1, name),
            )?;
        }
        Ok(())
    }

    pub fn memory_db() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory database");
        migrate(&conn).expect("migrations apply");
        conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_the_newest_python_migration() {
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../src/jobpipe/adapters/storage/migrations"
        );
        let files = std::fs::read_dir(dir)
            .unwrap()
            .filter(|f| f.as_ref().unwrap().path().extension().is_some_and(|e| e == "sql"));
        assert_eq!(
            files.count() as i64,
            SCHEMA_VERSION,
            "a new migration: check the Rust code, then raise the version"
        );
        assert_eq!(testing::MIGRATIONS.len() as i64, SCHEMA_VERSION);
    }

    #[test]
    fn another_schema_version_is_refused() {
        let conn = testing::memory_db();
        check_schema(&conn).unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE version = 8", [])
            .unwrap();
        assert!(
            check_schema(&conn)
                .unwrap_err()
                .to_string()
                .contains("jobpipe migrate")
        );
        conn.execute("INSERT INTO schema_migrations VALUES (9, 'x', '')", [])
            .unwrap();
        assert!(
            check_schema(&conn)
                .unwrap_err()
                .to_string()
                .contains("newer than this binary")
        );
    }

    #[test]
    fn a_missing_database_is_not_created() {
        let path = std::env::temp_dir().join(format!("jobpipe-missing-{}.db", std::process::id()));
        assert!(open(&path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn an_error_rolls_back_and_leaves_no_open_transaction() {
        let conn = testing::memory_db();
        let r: Result<()> = tx(&conn, |c| {
            c.execute("INSERT INTO control VALUES ('k', 'v', '')", [])?;
            Err(Error::Invalid("stop".into()))
        });
        assert!(r.is_err());
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM control", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        tx(&conn, |_| Ok(())).unwrap();
    }
}
