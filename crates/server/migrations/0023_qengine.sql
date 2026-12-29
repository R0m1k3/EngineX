-- Le CHECK de 0021 est immuable. Les deux colonnes de sélection sont exclusives.
-- L'ancien serveur peut encore désérialiser driver_options après un retour arrière.
ALTER TABLE presets ADD COLUMN external_engine TEXT
    CHECK(external_engine IS NULL OR (engine IS NULL AND external_engine='qengine'));
ALTER TABLE presets ADD COLUMN qengine_options TEXT NOT NULL DEFAULT '{}';
