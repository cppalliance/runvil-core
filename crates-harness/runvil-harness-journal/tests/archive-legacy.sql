/* Apply to archive-baseline.sql to reproduce the pre-archive schema. */
DROP TABLE run_outputs;
DROP TABLE run_snapshots;
DROP TABLE run_sources;
DROP TABLE run_manifests;
ALTER TABLE runs DROP COLUMN wall_started_at;
