-- Messages écrits pendant que le modèle travaille, pas encore lus par lui.
-- `held` : pourquoi le message attend un geste au lieu de partir tout seul.
CREATE TABLE outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    client_id TEXT NOT NULL,
    text TEXT NOT NULL,
    attachments TEXT NOT NULL,
    held TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE(session_id, client_id)
);
