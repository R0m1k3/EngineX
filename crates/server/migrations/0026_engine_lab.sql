-- Seuls les profils déclarés par le banc peuvent recevoir un essai.
CREATE TABLE engine_lab_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    worker TEXT NOT NULL,
    preset_id INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    engine TEXT NOT NULL,
    action TEXT NOT NULL CHECK(action IN ('check','install','test')),
    status TEXT NOT NULL CHECK(status IN ('queued','running','cancelling','cancelled','done','failed','unknown')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    result TEXT
);
CREATE UNIQUE INDEX one_lab_job ON engine_lab_jobs((1)) WHERE status IN ('queued','running','cancelling','unknown');
