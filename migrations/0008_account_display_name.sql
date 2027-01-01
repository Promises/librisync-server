-- The name the user gave an account. NULL: show the one it signed in with
-- (core.Accounts.account_name, which signing in again overwrites).
ALTER TABLE account_state ADD COLUMN display_name TEXT;
