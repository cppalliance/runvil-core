/* Fixed seed and normalized wall times. Run 2 inherits records 0 through 9. */
PRAGMA application_id = 0x5256484A;
PRAGMA user_version = 1;
CREATE TABLE runs (
    run_id           INTEGER PRIMARY KEY,
    prompt           TEXT    NOT NULL,
    args             TEXT    NOT NULL,
    model            TEXT,
    seed             TEXT    NOT NULL,
    started_at       INTEGER NOT NULL,
    wall_started_at  INTEGER NOT NULL,
    ended_at         INTEGER,
    status           TEXT    CHECK (status IN ('completed', 'failed', 'canceled', 'paused')),
    result           TEXT,
    parent_run_id    INTEGER REFERENCES runs (run_id),
    replayed_records INTEGER NOT NULL DEFAULT 0,
    paused_at_seq    INTEGER
);
INSERT INTO "runs" VALUES(1,'entry.md','{}',NULL,'0404040404040404040404040404040404040404040404040404040404040404',1700000000000,1700000000000,1700000000100,'paused','paused before section "Finish" on task 0 (at record 10)',NULL,0,10);
INSERT INTO "runs" VALUES(2,'entry.md','{}',NULL,'0404040404040404040404040404040404040404040404040404040404040404',1700000000000,1700000000000,1700000000100,'completed','done',1,10,NULL);
INSERT INTO "runs" VALUES(3,'entry.md','{}',NULL,'0404040404040404040404040404040404040404040404040404040404040404',1700000000000,1700000000000,1700000000100,'failed','model binding required for section Finish (at entry.md:16)',NULL,0,NULL);
CREATE TABLE stops (
    run_id   INTEGER NOT NULL REFERENCES runs (run_id),
    position INTEGER NOT NULL,
    ordinal  INTEGER NOT NULL,
    place    TEXT    NOT NULL,
    dropped  INTEGER NOT NULL,
    PRIMARY KEY (run_id, position, ordinal)
);
CREATE TABLE records (
    run_id    INTEGER NOT NULL REFERENCES runs (run_id),
    seq       INTEGER NOT NULL,
    task_id   TEXT    NOT NULL,
    task_seq  INTEGER NOT NULL,
    kind      TEXT    NOT NULL CHECK (kind IN ('effect', 'answer', 'event')),
    effect_id INTEGER,
    payload   TEXT    NOT NULL,
    answer    TEXT,
    PRIMARY KEY (run_id, seq)
);
INSERT INTO "records" VALUES(1,0,'0',0,'event',NULL,'{"kind":"run_started","provenance":{"seq":0,"task":"0"},"section":"sample"}',NULL);
INSERT INTO "records" VALUES(1,1,'0',1,'event',NULL,'{"kind":"section_started","provenance":{"seq":1,"task":"0"},"section":"Save"}',NULL);
INSERT INTO "records" VALUES(1,2,'0',2,'event',NULL,'{"kind":"lua_chunk_started","provenance":{"seq":2,"task":"0"},"section":"Save"}',NULL);
INSERT INTO "records" VALUES(1,3,'0',3,'effect',0,'{"Vfs":{"op":{"Write":{"contents":"memo","path":"note.md"}},"store":"0"}}','{"Vfs":"lua"}');
INSERT INTO "records" VALUES(1,4,'0',3,'answer',0,'{"Vfs":{"Ok":"Unit"}}',NULL);
INSERT INTO "records" VALUES(1,5,'0',4,'event',NULL,'{"kind":"vfs_write_succeeded","provenance":{"seq":4,"task":"0"},"section":"Save"}',NULL);
INSERT INTO "records" VALUES(1,6,'0',5,'event',NULL,'{"kind":"lua_chunk_succeeded","provenance":{"seq":5,"task":"0"},"section":"Save"}',NULL);
INSERT INTO "records" VALUES(1,7,'0',6,'event',NULL,'{"kind":"lua_teardown_started","provenance":{"seq":6,"task":"0"},"section":"Save"}',NULL);
INSERT INTO "records" VALUES(1,8,'0',7,'event',NULL,'{"kind":"lua_teardown_succeeded","provenance":{"seq":7,"task":"0"},"section":"Save"}',NULL);
INSERT INTO "records" VALUES(1,9,'0',8,'event',NULL,'{"kind":"section_finished","provenance":{"seq":8,"task":"0"},"section":"Save"}',NULL);
INSERT INTO "records" VALUES(1,10,'0',9,'event',NULL,'{"kind":"section_started","provenance":{"seq":9,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(1,11,'0',10,'event',NULL,'{"kind":"lua_chunk_started","provenance":{"seq":10,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(1,12,'0',11,'event',NULL,'{"kind":"lua_chunk_succeeded","provenance":{"seq":11,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(1,13,'0',12,'event',NULL,'{"kind":"lua_teardown_started","provenance":{"seq":12,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(1,14,'0',13,'event',NULL,'{"kind":"lua_teardown_succeeded","provenance":{"seq":13,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(1,15,'0',14,'event',NULL,'{"kind":"section_finished","provenance":{"seq":14,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(1,16,'0',15,'event',NULL,'{"kind":"run_succeeded","provenance":{"seq":15,"task":"0"},"section":"sample"}',NULL);
INSERT INTO "records" VALUES(3,12,'0',11,'event',NULL,'{"kind":"lua_chunk_failed","provenance":{"seq":11,"task":"0"},"section":"Finish"}','{"model_decisions":[{"input":{"details":"5aa762ae383fbb727af3c7a36d4940a5b8c40a989452d2304fc958ff3f354e7a","minimum_context":null,"operation":"infer","requested":{"effort":null,"max_tokens":null,"temperature":null,"thinking":null,"thinking_budget":null},"required_thinking":null,"role":"default"},"outcome":{"Err":{"code":"model_required","facts":{"Section":"Finish"},"message":"model binding required for section Finish","prose":"The round has no model. Configure a model for the run (such as a default binding), or pass a configured model handle."}}}]}');
INSERT INTO "records" VALUES(3,13,'0',12,'event',NULL,'{"kind":"lua_teardown_started","provenance":{"seq":12,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(3,14,'0',13,'event',NULL,'{"kind":"lua_teardown_succeeded","provenance":{"seq":13,"task":"0"},"section":"Finish"}',NULL);
INSERT INTO "records" VALUES(3,15,'0',14,'event',NULL,'{"kind":"run_failed","provenance":{"seq":14,"task":"0"},"section":"sample"}',NULL);
CREATE TABLE run_manifests (
    run_id INTEGER PRIMARY KEY REFERENCES runs (run_id),
    metadata TEXT NOT NULL,
    source_count INTEGER NOT NULL
);
INSERT INTO "run_manifests" VALUES(1,'{"agent":null,"config":{"has_user":false,"journal_version":"0.3.0","limits":{"lua_memory_bytes":67108864,"max_concurrency":8,"max_idle_tasks":8,"max_tool_iterations":24,"tool_iterations_ceiling":1000},"max_tool_calls_in_flight":10,"resource_override":false,"vfs":"memory"},"entry":"entry.md","packs":{"metadata":{},"plugins":[],"preludes":[],"roster":[{"available":true,"fqn":"runvil/subagents","id":"subagents","kind":"builtin","plugin_slot":null,"reason":null},{"available":false,"fqn":"runvil/user","id":"user","kind":"builtin","plugin_slot":null,"reason":"no_user"}],"tools":[]},"ready":true,"version":1}',1);
INSERT INTO "run_manifests" VALUES(2,'{"actual_cutoff":10,"agent":null,"config":{"has_user":false,"journal_version":"0.3.0","limits":{"lua_memory_bytes":67108864,"max_concurrency":8,"max_idle_tasks":8,"max_tool_iterations":24,"tool_iterations_ceiling":1000},"max_tool_calls_in_flight":10,"resource_override":false,"vfs":"memory"},"entry":"entry.md","packs":{"metadata":{},"plugins":[],"preludes":[],"roster":[{"available":true,"fqn":"runvil/subagents","id":"subagents","kind":"builtin","plugin_slot":null,"reason":null},{"available":false,"fqn":"runvil/user","id":"user","kind":"builtin","plugin_slot":null,"reason":"no_user"}],"tools":[]},"ready":true,"requested_cutoff":{"kind":"pause_or_end"},"version":1}',1);
INSERT INTO "run_manifests" VALUES(3,'{"agent":null,"config":{"has_user":false,"journal_version":"0.3.0","limits":{"lua_memory_bytes":67108864,"max_concurrency":8,"max_idle_tasks":8,"max_tool_iterations":24,"tool_iterations_ceiling":1000},"max_tool_calls_in_flight":10,"resource_override":false,"vfs":"memory"},"entry":"entry.md","packs":{"metadata":{},"plugins":[],"preludes":[],"roster":[{"available":true,"fqn":"runvil/subagents","id":"subagents","kind":"builtin","plugin_slot":null,"reason":null},{"available":false,"fqn":"runvil/user","id":"user","kind":"builtin","plugin_slot":null,"reason":"no_user"}],"tools":[]},"ready":true,"version":1}',1);
CREATE TABLE run_sources (
    run_id INTEGER NOT NULL REFERENCES run_manifests (run_id),
    name TEXT NOT NULL,
    source TEXT NOT NULL,
    PRIMARY KEY (run_id, name)
) WITHOUT ROWID;
INSERT INTO "run_sources" VALUES(1,'entry.md','---'||char(10)||'name: sample'||char(10)||'description: Archive sample'||char(10)||'runvil: 0'||char(10)||'---'||char(10)||''||char(10)||'## Save'||char(10)||''||char(10)||'```lua'||char(10)||'store.write(''note.md'', ''memo'')'||char(10)||'```'||char(10)||''||char(10)||'## Finish'||char(10)||''||char(10)||'```lua'||char(10)||'return ''done'''||char(10)||'```'||char(10)||'');
INSERT INTO "run_sources" VALUES(3,'entry.md','---'||char(10)||'name: sample'||char(10)||'description: Archive sample'||char(10)||'runvil: 0'||char(10)||'---'||char(10)||''||char(10)||'## Save'||char(10)||''||char(10)||'```lua'||char(10)||'store.write(''note.md'', ''memo'')'||char(10)||'```'||char(10)||''||char(10)||'## Finish'||char(10)||''||char(10)||'```lua'||char(10)||'return models.infer(''hello'')'||char(10)||'```'||char(10)||'');
CREATE TABLE run_snapshots (
    run_id INTEGER PRIMARY KEY REFERENCES runs (run_id),
    unread TEXT NOT NULL,
    failure TEXT,
    vfs_unavailable TEXT NOT NULL,
    file_count INTEGER NOT NULL,
    record_count INTEGER NOT NULL,
    stop_count INTEGER NOT NULL
);
INSERT INTO "run_snapshots" VALUES(1,'[]',NULL,'[]',1,17,0);
INSERT INTO "run_snapshots" VALUES(2,'[]',NULL,'[]',1,17,0);
INSERT INTO "run_snapshots" VALUES(3,'[]','{"at":{"end_column":1,"end_line":17,"file":"entry.md","start_column":1,"start_line":16},"code":"model_required","facts":{"Section":"Finish"},"message":"model binding required for section Finish","prose":"The round has no model. Configure a model for the run (such as a default binding), or pass a configured model handle."}','[]',1,16,0);
CREATE TABLE run_outputs (
    run_id INTEGER NOT NULL REFERENCES run_snapshots (run_id),
    chain TEXT NOT NULL,
    path TEXT NOT NULL,
    contents BLOB NOT NULL,
    PRIMARY KEY (run_id, chain, path)
) WITHOUT ROWID;
INSERT INTO "run_outputs" VALUES(1,'0','note.md',X'6D656D6F');
INSERT INTO "run_outputs" VALUES(2,'0','note.md',X'6D656D6F');
INSERT INTO "run_outputs" VALUES(3,'0','note.md',X'6D656D6F');
INSERT INTO records SELECT 2,seq,task_id,task_seq,kind,effect_id,payload,answer FROM records WHERE run_id=1 AND seq>=10;
INSERT INTO records SELECT 3,seq,task_id,task_seq,kind,effect_id,payload,answer FROM records WHERE run_id=1 AND seq<12;
INSERT INTO run_sources SELECT 2,name,source FROM run_sources WHERE run_id=1;
