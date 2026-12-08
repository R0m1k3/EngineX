-- Serveurs MCP ajoutés par Michael, écrits dans le config.toml de Codex de
-- chaque nouvelle sandbox. Un serveur a soit une URL (HTTP), soit une
-- commande (stdio, lancée dans la sandbox). Les jetons restent au coffre :
-- seuls leurs noms sont gardés ici.
CREATE TABLE mcp_servers (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    url         TEXT,
    command     TEXT,
    args        TEXT NOT NULL DEFAULT '[]',   -- JSON : liste de chaînes
    token_env   TEXT,                        -- secret du coffre envoyé en Bearer (URL)
    env_vars    TEXT NOT NULL DEFAULT '[]',  -- JSON : secrets transmis à la commande
    enabled     INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
