CREATE TABLE turn_requests (
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    client_id TEXT NOT NULL, item_id TEXT NOT NULL, fingerprint BLOB NOT NULL,
    preset_id INTEGER NOT NULL, origin TEXT NOT NULL, created_at INTEGER NOT NULL,
    phase TEXT NOT NULL DEFAULT 'queued', turn_id TEXT,
    PRIMARY KEY(session_id,client_id), UNIQUE(session_id,item_id)
);
CREATE INDEX request_turn ON turn_requests(session_id,turn_id);
CREATE INDEX verification_green ON verifications(session_id,status,id);
CREATE TRIGGER request_bind AFTER UPDATE OF turn_id ON chat_items WHEN NEW.kind='userMessage'
BEGIN
    UPDATE turn_requests SET turn_id=NEW.turn_id,phase=COALESCE(
      (SELECT status FROM chat_turns WHERE session_id=NEW.session_id AND id=NEW.turn_id),'inProgress')
    WHERE session_id=NEW.session_id AND item_id=NEW.item_id;
END;
CREATE TRIGGER request_finish AFTER UPDATE OF status ON chat_turns
BEGIN
    UPDATE turn_requests SET phase=NEW.status WHERE session_id=NEW.session_id AND turn_id=NEW.id;
END;
