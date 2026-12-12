//! Checks the S077 linked runtime and local WAL prerequisites.

use rusqlite::{Connection, config::DbConfig};
use std::error::Error;

#[test]
fn pinned_sqlite_runtime_supports_the_local_wal_profile() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let connection = Connection::open(directory.path().join("index.sqlite3"))?;
    let (version, source_id, threadsafe, wal_omitted) = connection.query_row(
        "SELECT sqlite_version(), sqlite_source_id(),
                sqlite_compileoption_used('THREADSAFE=1'),
                sqlite_compileoption_used('OMIT_WAL')",
        [],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, bool>(3)?,
            ))
        },
    )?;
    assert_eq!(version, "3.55.0");
    assert_eq!(
        source_id,
        "2026-12-07 14:18:39 c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985"
    );
    assert!(threadsafe);
    assert!(!wal_omitted);

    let mode: String = connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    assert_eq!(mode, "wal");
    connection.execute_batch(
        "PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA wal_autocheckpoint = 0;",
    )?;
    assert!(connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?);
    for (setting, expected) in [
        ("synchronous", 2),
        ("foreign_keys", 1),
        ("wal_autocheckpoint", 0),
    ] {
        let actual: i64 = connection.pragma_query_value(None, setting, |row| row.get(0))?;
        assert_eq!(actual, expected, "{setting}");
    }
    if cfg!(target_os = "macos") {
        connection.pragma_update(None, "fullfsync", true)?;
        let full_sync: bool = connection.pragma_query_value(None, "fullfsync", |row| row.get(0))?;
        assert!(full_sync);
    }
    Ok(())
}
