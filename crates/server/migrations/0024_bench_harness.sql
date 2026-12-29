ALTER TABLE presets ADD COLUMN bench_harness TEXT NOT NULL DEFAULT 'codex'
    CHECK (bench_harness IN ('codex', 'mini-swe-agent', 'openhands'));
