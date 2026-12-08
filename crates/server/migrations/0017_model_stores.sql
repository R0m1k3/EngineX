-- Emplacements des modèles : NULL = dossier historique (ENGINEX_MODELS),
-- sinon le chemin d'un dossier de ENGINEX_STORES (ex. /stores/ssd).
ALTER TABLE models ADD COLUMN store TEXT;
ALTER TABLE downloads ADD COLUMN store TEXT;
-- Dernière mesure de vitesse de chaque emplacement.
CREATE TABLE stores (
    path        TEXT PRIMARY KEY,
    read_mbps   REAL NOT NULL,
    write_mbps  REAL NOT NULL,
    direct      INTEGER NOT NULL,   -- 1 : lecture O_DIRECT (sans cache)
    measured_at INTEGER NOT NULL
);
