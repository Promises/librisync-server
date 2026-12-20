-- Per-store baseline of an account that syncs more than one store (Audible's extra
-- marketplaces). The account's own baseline (account_state.baseline_at) covers its home
-- store; a marketplace ticked later gets its own here, set by its first complete scan
-- (or after a few scans that reached the end but skipped something). Until then its books
-- are existing library (back-fill), never "new purchases": a newly ticked store's whole
-- library would otherwise arrive as new in one sync.
CREATE TABLE store_baseline (
    account_id TEXT NOT NULL,
    -- Lowercase country code, as BookAccounts.marketplace (compared lowercased).
    store TEXT NOT NULL,
    baseline_at TEXT,
    -- Scans of the store that reached its end (counted until the baseline is set).
    attempts INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, store)
);
