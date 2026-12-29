ALTER TABLE presets ADD COLUMN engine TEXT CHECK(engine IN ('llama.cpp','maxwell','strata','ik_llama.cpp'));
ALTER TABLE presets ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;
ALTER TABLE presets ADD COLUMN driver_options TEXT NOT NULL DEFAULT '{}';
ALTER TABLE bench_runs ADD COLUMN configuration TEXT;
CREATE TABLE engine_trials (
 id INTEGER PRIMARY KEY, created_at INTEGER NOT NULL, finished_at INTEGER,
 configuration TEXT NOT NULL, initial_id INTEGER, epoch INTEGER NOT NULL,
 status TEXT NOT NULL, result TEXT, error TEXT
);
