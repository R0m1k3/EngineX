-- Le choix est figé à la création. Les anciens fils conservent leur protocole Codex.
ALTER TABLE chat_sessions ADD COLUMN harness TEXT NOT NULL DEFAULT 'codex'
    CHECK (harness IN ('codex', 'mini-swe-agent', 'openhands') AND (harness = 'codex' OR approval = 'auto'));
