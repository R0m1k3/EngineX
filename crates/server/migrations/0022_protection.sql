ALTER TABLE verifications ADD COLUMN verified_sha TEXT;
ALTER TABLE memory_revisions ADD COLUMN pending INTEGER NOT NULL DEFAULT 0;
