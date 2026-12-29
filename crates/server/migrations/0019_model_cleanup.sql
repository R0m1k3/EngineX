CREATE TABLE model_cleanup (
    id INTEGER PRIMARY KEY,
    repo TEXT NOT NULL, store TEXT, file TEXT NOT NULL,
    last_error TEXT
);
CREATE INDEX cleanup_repo ON model_cleanup(repo);
