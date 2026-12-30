/* Unmarked three-table database for incompatible-open tests. */
PRAGMA application_id = 0;
PRAGMA user_version = 0;
DROP TABLE run_outputs;
DROP TABLE run_snapshots;
DROP TABLE run_sources;
DROP TABLE run_manifests;
ALTER TABLE runs DROP COLUMN wall_started_at;
