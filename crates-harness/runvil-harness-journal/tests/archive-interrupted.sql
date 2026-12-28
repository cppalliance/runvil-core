/* Stop after the first section commits, before the breakpoint and finalization. */
DELETE FROM run_outputs;
DELETE FROM run_snapshots;
DELETE FROM run_sources WHERE run_id <> 1;
DELETE FROM run_manifests WHERE run_id <> 1;
DELETE FROM records WHERE run_id <> 1 OR seq >= 10;
DELETE FROM runs WHERE run_id <> 1;
UPDATE runs SET ended_at=NULL, status=NULL, result=NULL, paused_at_seq=NULL;
