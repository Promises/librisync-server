-- Multi-user (fork): roles, invites, store-account ownership, contributor attribution.
-- Everything stays in server.db; the core schema is untouched.

ALTER TABLE users ADD COLUMN role TEXT NOT NULL DEFAULT 'member'; -- 'admin' | 'member'
ALTER TABLE users ADD COLUMN display_name TEXT;
ALTER TABLE users ADD COLUMN disabled INTEGER NOT NULL DEFAULT 0;
UPDATE users SET role = 'admin' WHERE id = (SELECT MIN(id) FROM users);

-- Single-use links: an invitation to create a user, or a password reset for one.
-- Only the SHA-256 of the token is stored.
CREATE TABLE invites (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    token_hash TEXT NOT NULL UNIQUE,
    purpose TEXT NOT NULL DEFAULT 'invite', -- 'invite' | 'reset'
    role TEXT NOT NULL DEFAULT 'member',
    display_name TEXT,
    -- For a reset: whose password it resets.
    user_id INTEGER REFERENCES users(id) ON DELETE CASCADE,
    created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    used_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    used_at TEXT,
    revoked INTEGER NOT NULL DEFAULT 0
);

-- Which person connected which store account (core.Accounts.account_id).
-- No row / NULL user = communal, managed by admins (e.g. the LibriVox shelf).
CREATE TABLE account_owners (
    account_id TEXT PRIMARY KEY,
    user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL
);
INSERT INTO account_owners (account_id, user_id, created_at)
SELECT a.account_id, (SELECT MIN(id) FROM users), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
FROM core.Accounts a
WHERE (SELECT MIN(id) FROM users) IS NOT NULL AND COALESCE(a.provider, 'audible') != 'librivox';

-- Who contributed a downloaded book, snapshotted at import so it survives the account
-- (or the user) going away.
ALTER TABLE downloads ADD COLUMN contributor_user_id INTEGER REFERENCES users(id) ON DELETE SET NULL;
ALTER TABLE downloads ADD COLUMN contributor_name TEXT;
UPDATE downloads SET
    contributor_user_id = (SELECT o.user_id FROM account_owners o WHERE o.account_id = downloads.account_id),
    contributor_name = (SELECT COALESCE(u.display_name, u.username) FROM account_owners o
                        JOIN users u ON u.id = o.user_id WHERE o.account_id = downloads.account_id);

-- Paired devices belong to the user who issued the pairing code.
ALTER TABLE devices ADD COLUMN user_id INTEGER REFERENCES users(id) ON DELETE SET NULL;
ALTER TABLE pairing_codes ADD COLUMN user_id INTEGER REFERENCES users(id) ON DELETE SET NULL;
UPDATE devices SET user_id = (SELECT MIN(id) FROM users);

-- Who asked for a queue item (manual downloads), and who did a history event.
ALTER TABLE queue ADD COLUMN requested_by INTEGER REFERENCES users(id) ON DELETE SET NULL;
ALTER TABLE history ADD COLUMN actor_user_id INTEGER REFERENCES users(id) ON DELETE SET NULL;
