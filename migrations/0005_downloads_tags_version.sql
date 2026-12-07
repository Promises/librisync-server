-- The identity-tag format (rust_core::tags::TAG_FORMAT_VERSION) a download's files were
-- last checked against. The 'retag' task brings rows below the current version up to
-- date; 0 means not checked yet (every download from before this column, and every new
-- or repeated download until the task has looked at it).
ALTER TABLE downloads ADD COLUMN tags_version INTEGER NOT NULL DEFAULT 0;
