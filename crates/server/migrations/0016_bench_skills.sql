-- Série du Tester avec ou sans compétences (les séries existantes : avec).
ALTER TABLE bench_runs ADD COLUMN skills INTEGER NOT NULL DEFAULT 1;
