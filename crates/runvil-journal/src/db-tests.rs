//! Unit tests for SQLite journal timing and connection pragmas.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use super::Db;

#[test]
fn inspection_times_a_fork_separately_from_its_replay_clock() {
    let mut db = Db::open(std::path::Path::new(":memory:")).unwrap();
    let launch = super::Launch {
        prompt: "clock.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    };
    let seed = super::RunSeed::from_bytes([0; 32]);
    let logical = super::Timestamp::from_unix_millis(1_000);
    let parent = db.begin(&launch, seed, logical, None, 0).unwrap();
    let before = super::now_ms();
    let child = db.begin(&launch, seed, logical, Some(parent), 1).unwrap();
    let after = super::now_ms();
    let wall = db.run_info(child).unwrap().started_at;
    assert!((before..=after).contains(&wall.unix_millis()), "{wall:?}");
    assert_eq!(db.list_runs().unwrap().last().unwrap().started_at, wall);
    assert_eq!(db.run(child).unwrap().started_at, logical);
    assert_eq!(db.latest().unwrap().unwrap().started_at, logical);
}

struct TempDir(PathBuf);

#[test]
fn existing_rows_keep_their_logical_start_when_wall_time_is_added() {
    let dir = TempDir::new("wall_start");
    let path = dir.db_path();
    let logical = super::Timestamp::from_unix_millis(1_000);
    let launch = super::Launch {
        prompt: "old.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    };
    let seed = super::RunSeed::from_bytes([0; 32]);
    let parent = {
        let mut db = Db::open(&path).unwrap();
        let id = db.begin(&launch, seed, logical, None, 0).unwrap();
        db.lock_conn()
            .execute_batch("ALTER TABLE runs DROP COLUMN wall_started_at")
            .unwrap();
        id
    };
    let mut db = Db::open_existing(&path).unwrap().unwrap();
    assert_eq!(db.run_info(parent).unwrap().started_at, logical);
    let child = db.begin(&launch, seed, logical, Some(parent), 1).unwrap();
    assert_ne!(db.run_info(child).unwrap().started_at, logical);
    assert_eq!(db.run(child).unwrap().started_at, logical);
}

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
