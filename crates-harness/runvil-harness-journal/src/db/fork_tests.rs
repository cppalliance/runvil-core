use std::sync::{Arc, Mutex};
use std::time::Duration;

use runvil_context::OfflineBroker;
use runvil_harness::event::Event;
use runvil_harness::harness::{PromptSet, Record, RunId, RunMeta, Timer};
use runvil_harness::{Harness, Host};
use runvil_types::BoxFuture;
use rusqlite::Connection;

use super::TempDir;
use crate::db::history::{
    DIAGNOSTIC_RECORDS, LAST_STOP, RANGE_STOPS, RECORDS, SECTION_EVENTS, VISITS, Visits,
};
use crate::{ForkPoint, Journal, RecordObserver};

struct Clock;

impl Timer for Clock {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        unreachable!()
    }
}

#[derive(Default)]
struct AtBegin(Mutex<Option<Visits>>);

impl RecordObserver for AtBegin {
    fn on_run_start(&self, _: RunId, _: &RunMeta) {
        *self.0.lock().unwrap() = Some(VISITS.take());
    }

    fn on_record(&self, _: RunId, _: u64, _: &Record, _: Option<&Event>, _: bool) {}
}

// Run 2 inherits the first ten rows of run 1. Grow only the discarded suffix.
fn fixture(dir: &TempDir, length: usize) -> Connection {
    let db = Connection::open(dir.db_path()).unwrap();
    db.execute_batch(include_str!("../../tests/archive-baseline.sql"))
        .unwrap();
    db.execute_batch(&format!(
        "WITH RECURSIVE tail(n) AS (
            VALUES(17) UNION ALL SELECT n+1 FROM tail WHERE n+1 < {length}
         )
         INSERT INTO records SELECT 2,n,'0',n,'event',NULL,'{{\"kind\":\"sample\"}}',NULL FROM tail;
         UPDATE records SET kind='answer', effect_id=100, payload='\"Dropped\"',
              answer=json_object('padding',hex(zeroblob(65536))) WHERE run_id=2 AND seq={length}-1;
         UPDATE run_snapshots SET record_count={length}, unread=json_array(hex(zeroblob(65536))),
              vfs_unavailable=json_array(hex(zeroblob(65536))) WHERE run_id=2;"
    ))
    .unwrap();
    db
}

#[test]
fn selection_queries_seek_to_the_requested_run_without_sorting() {
    let dir = TempDir::new("fork_queries");
    let conn = fixture(&dir, 100);
    for sql in [
        RECORDS,
        DIAGNOSTIC_RECORDS,
        RANGE_STOPS,
        SECTION_EVENTS,
        LAST_STOP,
        crate::db::SELECT_ONE_RUN_INFO,
    ] {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let args = vec![1_i64; stmt.parameter_count()];
        let plan = stmt
            .query_map(rusqlite::params_from_iter(args), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("; ");
        eprintln!("{plan}");
        assert!(plan.contains("SEARCH"), "{plan}");
        assert!(
            !plan.contains("SCAN ") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }
}

#[tokio::test]
async fn early_fork_reads_only_the_selected_records() {
    for (length, open) in [(100_000, false), (100, false), (100_000, true)] {
        let dir = TempDir::new("early_fork");
        let db = fixture(&dir, length);
        if open {
            db.execute_batch(
                "DELETE FROM run_outputs WHERE run_id=2;
                 DELETE FROM run_snapshots WHERE run_id=2;
                 UPDATE runs SET ended_at=NULL, status=NULL, result=NULL WHERE run_id=2;
                 INSERT INTO stops VALUES(2,100000,1,'waiting',0);",
            )
            .unwrap();
        }
        let prefix_bytes: i64 = db.query_row(
            "SELECT sum(length(payload) + ifnull(length(answer),0)) FROM records WHERE run_id=1 AND seq<10",
            [], |row| row.get(0),
        ).unwrap();
        drop(db);
        let journal = Journal::open_existing(&dir.db_path())
            .await
            .unwrap()
            .unwrap();
        for cut in [10, 0] {
            VISITS.take();
            let fork = journal
                .prepare_fork(RunId::from_raw(2), ForkPoint::Record(cut))
                .await
                .unwrap();
            let selected = VISITS.take();
            assert_eq!(fork.parent().record_count, length);
            let (entry, graph) = fork.sources().unwrap();
            let mut sources = PromptSet::new();
            for (name, source) in graph {
                sources.insert(name, source);
            }
            let host = Host::builder(Arc::new(sources)).build();
            let prompt = host.parse(&entry).unwrap();
            let session = fork.session(None);
            let observer = Arc::new(AtBegin::default());
            session.set_observer(observer.clone());
            let setup = session.setup(Arc::new(OfflineBroker), Arc::new(Clock));
            VISITS.take();
            let result = Harness::new(host, prompt, setup).run().await.unwrap();
            assert_eq!(result.result.unwrap(), "done");
            let begin = observer.0.lock().unwrap().unwrap();
            eprintln!(
                "parent={length} open={open} cut={cut}: selection={selected:?} begin={begin:?}"
            );
            assert_eq!(selected.records, cut);
            assert_eq!(selected.ancestors, if cut == 0 { 0 } else { 2 });
            assert_eq!(selected.stops, 0);
            assert_eq!(selected.final_bytes, 0);
            assert_eq!(selected.boundary_probes, 0);
            assert_eq!(selected.diagnostic_rows, 0);
            assert!(selected.metadata_bytes > 0);
            assert_eq!(
                selected.bytes,
                if cut == 0 {
                    0
                } else {
                    usize::try_from(prefix_bytes).unwrap()
                }
            );
            assert_eq!(
                begin,
                Visits {
                    freshness_checks: usize::from(open),
                    ..Visits::default()
                }
            );
        }
    }
}

#[tokio::test]
async fn named_cuts_and_unsafe_write_diagnostics_stop_at_the_relevant_position() {
    for length in [100, 100_000] {
        let dir = TempDir::new("early_boundary");
        let db = fixture(&dir, length);
        db.execute_batch(
            "UPDATE records SET payload=json_set(payload,'$.section','Save')
             WHERE run_id=2 AND seq=15;",
        )
        .unwrap();
        drop(db);
        let journal = Journal::open_existing(&dir.db_path())
            .await
            .unwrap()
            .unwrap();
        let parent = RunId::from_raw(2);
        for (occurrence, expected) in [(1, 10), (2, 16)] {
            VISITS.take();
            let point = ForkPoint::AfterSection {
                section: "Save".into(),
                task_id: Some("0".into()),
                occurrence,
            };
            let fork = journal.prepare_fork(parent, point).await.unwrap();
            let reads = VISITS.take();
            assert_eq!(fork.session(None).replayed_prefix_len(), expected);
            assert_eq!(reads.section_events, expected - 2);
            assert_eq!(reads.records, expected);
            assert_eq!(reads.final_bytes, 0);
        }
        VISITS.take();
        let error = journal
            .prepare_fork(parent, ForkPoint::Record(4))
            .await
            .unwrap_err();
        let diagnostic = VISITS.take();
        eprintln!("parent={length} cut=4: {error}; {diagnostic:?}");
        assert!(
            error
                .to_string()
                .contains("nearest safe positions: 3 and 5")
        );
        assert_eq!(diagnostic.records, 4);
        assert_eq!(diagnostic.diagnostic_rows, 1);
        assert_eq!(diagnostic.final_bytes, 0);

        VISITS.take();
        let missing = ForkPoint::BeforeSection {
            section: "unknown".into(),
            task_id: None,
            occurrence: 1,
        };
        assert!(journal.prepare_fork(parent, missing).await.is_err());
        let search = VISITS.take();
        assert_eq!(search.section_events, length - 3);
        assert_eq!(search.records, 0);
        assert_eq!(search.bytes, 0);
    }
}

#[tokio::test]
async fn diagnostics_ignore_unreached_stops_and_stop_at_permanent_errors() {
    let dir = TempDir::new("bounded_diagnostic");
    let conn = fixture(&dir, 100_000);
    // The inherited write ends at 5. A malformed stop far beyond that
    // point must not replace the useful error for a cut at 4.
    conn.execute_batch(
        "INSERT INTO stops VALUES(1, 9, 1, 'invalid', 0);
         INSERT INTO stops VALUES(2, 99990, 1, 'invalid', 0);
         UPDATE run_snapshots SET stop_count=2 WHERE run_id=2;",
    )
    .unwrap();
    let journal = Journal::open_existing(&dir.db_path())
        .await
        .unwrap()
        .unwrap();
    let parent = RunId::from_raw(2);
    VISITS.take();
    let reason = journal
        .prepare_fork(parent, ForkPoint::Record(4))
        .await
        .unwrap_err();
    assert!(
        reason
            .to_string()
            .contains("nearest safe positions: 3 and 5"),
        "{reason}"
    );
    assert_eq!(VISITS.take().diagnostic_rows, 1);

    // A dropped nested write is uncertain forever. Searching the remainder
    // of the recording cannot make that write safe to repeat.
    conn.execute_batch(
        "DELETE FROM stops WHERE run_id=1;
         UPDATE records SET kind='effect', effect_id=1, payload='{\"ToolCall\":{}}'
             WHERE run_id=1 AND seq=9;
         UPDATE records SET kind='effect', effect_id=2,
             payload='{\"Vfs\":{\"call\":1,\"op\":{\"Append\":{\"path\":\"x\",\"contents\":\"!\"}}}}'
             WHERE run_id=2 AND seq=10;
         UPDATE records SET kind='answer', effect_id=2, task_seq=9, payload='\"Dropped\"'
             WHERE run_id=2 AND seq=11;"
    ).unwrap();
    for (cut, extra) in [(10, 2), (11, 1), (12, 0)] {
        VISITS.take();
        let error = journal
            .prepare_fork(parent, ForkPoint::Record(cut))
            .await
            .unwrap_err();
        assert!(
            error.to_string().ends_with("nearest safe position: 9"),
            "{error}"
        );
        if cut == 12 {
            assert!(
                error.to_string().contains("uncertain file mutation"),
                "{error}"
            );
        }
        let visits = VISITS.take();
        assert_eq!(visits.records, cut);
        assert_eq!(visits.diagnostic_rows, extra);
    }
}

#[tokio::test]
async fn drop_boundary_probe_crosses_from_inherited_to_local_rows() {
    let dir = TempDir::new("drop_boundary");
    let conn = fixture(&dir, 100);
    // An unmarked pair of drops straddles the two owners. A stop at the
    // boundary separates the groups but is not inherited by the new fork.
    conn.execute_batch(
        "UPDATE records SET kind='effect', effect_id=1, task_seq=6,
             payload='{\"Timer\":{\"seconds\":1.0}}', answer='{\"Timer\":{\"secs\":1,\"nanos\":0}}'
             WHERE run_id=1 AND seq=7;
         UPDATE records SET kind='effect', effect_id=2, task_seq=7,
             payload='{\"Timer\":{\"seconds\":1.0}}', answer='{\"Timer\":{\"secs\":1,\"nanos\":0}}'
             WHERE run_id=1 AND seq=8;
         UPDATE records SET kind='answer', effect_id=1, task_seq=6, payload='\"Dropped\"'
             WHERE run_id=1 AND seq=9;
         UPDATE records SET kind='answer', effect_id=2, task_seq=7, payload=' \"Dropped\" '
             WHERE run_id=2 AND seq=10;",
    )
    .unwrap();
    let journal = Journal::open_existing(&dir.db_path())
        .await
        .unwrap()
        .unwrap();
    let parent = RunId::from_raw(2);
    // A lookahead after the final drop needs only the next record's kind.
    // Its receipt belongs to the unselected tail.
    conn.execute_batch(
        "UPDATE records SET kind='answer', payload='{\"VfsReceipt\":{\"Ok\":\"Done\"}}',
             answer='not json' WHERE run_id=2 AND seq=11;",
    )
    .unwrap();
    VISITS.take();
    let error = journal
        .prepare_fork(parent, ForkPoint::Record(10))
        .await
        .unwrap_err();
    let visits = VISITS.take();
    assert!(
        error
            .to_string()
            .contains("nearest safe positions: 9 and 11"),
        "{error}"
    );
    assert_eq!(visits.boundary_probes, 1);
    assert_eq!(visits.records, 10);
    assert_eq!(visits.diagnostic_rows, 2);
    conn.execute_batch(
        "INSERT INTO stops VALUES(2,10,1,'waiting',1);
         UPDATE run_snapshots SET stop_count=1 WHERE run_id=2;",
    )
    .unwrap();
    VISITS.take();
    let fork = journal
        .prepare_fork(parent, ForkPoint::Record(10))
        .await
        .unwrap();
    let visits = VISITS.take();
    assert_eq!(visits.boundary_probes, 1);
    assert_eq!(visits.diagnostic_rows, 0);
    assert_eq!(visits.stops, 0);
    assert_eq!(fork.session(None).replayed_prefix_len(), 10);
}
