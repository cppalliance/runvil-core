//! Unit tests for file-backed SQLite connection pragmas in `db`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use super::Db;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "runvil-journal-db-{label}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).expect("temp dir creates");
        Self(dir)
    }

    fn db_path(&self) -> PathBuf {
        self.0.join("journal.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // lint-allow(drop-call-result): best-effort cleanup of test directory
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn connection_pragmas(db: &Db) -> (i64, String, i64) {
    let conn = db.lock_conn();
    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .expect("PRAGMA synchronous returns a row");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("PRAGMA journal_mode returns a row");
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("PRAGMA foreign_keys returns a row");
    (synchronous, journal_mode, foreign_keys)
}

#[test]
fn file_connections_use_wal_mode_and_normal_synchronous() {
    let dir = TempDir::new("pragmas");
    let path = dir.db_path();

    {
        let reader = Db::open(&path).expect("file-backed db opens");
        let writer = reader.connect().expect("writer connection opens");

        assert_eq!(connection_pragmas(&reader), (1, String::from("wal"), 1));
        assert_eq!(connection_pragmas(&writer), (1, String::from("wal"), 1));
    }

    {
        let reader = Db::open_existing(&path)
            .expect("existing file-backed db opens")
            .expect("journal schema exists");
        let writer = reader
            .connect()
            .expect("writer connection opens on existing db");

        assert_eq!(connection_pragmas(&reader), (1, String::from("wal"), 1));
        assert_eq!(connection_pragmas(&writer), (1, String::from("wal"), 1));
    }
}
