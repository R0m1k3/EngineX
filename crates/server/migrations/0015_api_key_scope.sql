-- Clés d'administration (`exa_`) : portée de la clé, 'v1' ou 'admin'.
ALTER TABLE api_keys ADD COLUMN scope TEXT NOT NULL DEFAULT 'v1';
