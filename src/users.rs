//! Multi-user (fork): web UI users beyond the first admin, invite and password-reset
//! links, and who owns which store account.
//!
//! Members are trusted family, not tenants: the library, queue and history stay one
//! shared pool. What a user owns is their store accounts (and their paired phones), so
//! nobody else can remove, re-sign-in or force downloads against them.

use chrono::Duration;
use rand::RngCore;
use serde::Serialize;
use sqlx::SqlitePool;

use crate::auth::{self, Role};
use crate::devices::sha256_hex;
use crate::state::App;
use crate::time;

/// How long an invite link stays valid.
pub const INVITE_DAYS: i64 = 7;
/// How long a password-reset link stays valid.
pub const RESET_DAYS: i64 = 1;
pub const USERNAME_MAX: usize = 64;
pub const DISPLAY_NAME_MAX: usize = 64;

/// `UserView` in the API.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub id: i64,
    pub username: String,
    pub display_name: Option<String>,
    pub role: String,
    pub disabled: bool,
    pub created_at: String,
    /// Store accounts this user connected.
    pub account_count: i64,
}

const USER_SQL: &str = "SELECT u.id, u.username, u.display_name, u.role, u.disabled = 1 AS disabled, u.created_at,
       (SELECT COUNT(*) FROM account_owners o JOIN core.Accounts a ON a.account_id = o.account_id
         WHERE o.user_id = u.id) AS account_count
FROM users u";

pub async fn list(pool: &SqlitePool) -> sqlx::Result<Vec<UserView>> {
    sqlx::query_as(&format!("{USER_SQL} ORDER BY u.role = 'admin' DESC, u.id")).fetch_all(pool).await
}

pub async fn get(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<UserView>> {
    sqlx::query_as(&format!("{USER_SQL} WHERE u.id = ?")).bind(id).fetch_optional(pool).await
}

/// The name shown for a user: their display name, else their username.
pub async fn shown_name(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT COALESCE(NULLIF(TRIM(display_name), ''), username) FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn active_admins(pool: &SqlitePool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled = 0").fetch_one(pool).await
}

/// Give every store account without an owner (except the communal LibriVox shelf) to `user_id`.
pub async fn claim_unowned_accounts(pool: &SqlitePool, user_id: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO account_owners (account_id, user_id, created_at)
         SELECT a.account_id, ?, ? FROM core.Accounts a
         WHERE COALESCE(a.provider, 'audible') != 'librivox'
         ON CONFLICT(account_id) DO UPDATE SET user_id = excluded.user_id WHERE account_owners.user_id IS NULL",
    )
    .bind(user_id)
    .bind(time::now_str())
    .execute(pool)
    .await?;
    Ok(())
}

pub fn clean_username(s: &str) -> Result<String, &'static str> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > USERNAME_MAX {
        return Err("must be 1–64 characters");
    }
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("must not contain spaces or control characters");
    }
    Ok(s.to_string())
}

pub fn clean_display_name(s: Option<&str>) -> Result<Option<String>, &'static str> {
    let Some(s) = s.map(str::trim).filter(|s| !s.is_empty()) else { return Ok(None) };
    if s.chars().count() > DISPLAY_NAME_MAX {
        return Err("must be at most 64 characters");
    }
    if s.chars().any(char::is_control) {
        return Err("must not contain control characters");
    }
    Ok(Some(s.to_string()))
}

/// Create a user; `None` if the username is taken.
pub async fn create(
    pool: &SqlitePool,
    username: &str,
    password: &str,
    role: Role,
    display_name: Option<&str>,
) -> anyhow::Result<Option<i64>> {
    let hash = auth::hash_password_limited(password).await?;
    let done = sqlx::query(
        "INSERT INTO users (username, password_hash, created_at, role, display_name) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(username) DO NOTHING",
    )
    .bind(username)
    .bind(hash)
    .bind(time::now_str())
    .bind(role.as_str())
    .bind(display_name)
    .execute(pool)
    .await?;
    Ok((done.rows_affected() == 1).then(|| done.last_insert_rowid()))
}

// ---- Invite and reset links ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Purpose {
    Invite,
    Reset,
}

impl Purpose {
    fn as_str(self) -> &'static str {
        match self {
            Purpose::Invite => "invite",
            Purpose::Reset => "reset",
        }
    }
}

/// `InviteView` in the API. The token itself is only ever returned once, on creation.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct InviteView {
    pub id: i64,
    pub purpose: String,
    pub role: String,
    pub display_name: Option<String>,
    /// For a reset: whose password.
    pub user_id: Option<i64>,
    pub username: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub used_at: Option<String>,
    pub revoked: bool,
}

const INVITE_SQL: &str = "SELECT i.id, i.purpose, i.role, i.display_name, i.user_id, u.username, i.created_at,
       i.expires_at, i.used_at, i.revoked = 1 AS revoked
FROM invites i LEFT JOIN users u ON u.id = i.user_id";

/// Links that can still be used (not used, revoked or expired), newest first.
pub async fn list_open_links(pool: &SqlitePool) -> sqlx::Result<Vec<InviteView>> {
    sqlx::query_as(&format!(
        "{INVITE_SQL} WHERE i.used_at IS NULL AND i.revoked = 0 AND i.expires_at > ? ORDER BY i.created_at DESC"
    ))
    .bind(time::now_str())
    .fetch_all(pool)
    .await
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Issue a link; returns the token (shown once) and its view.
pub async fn create_link(
    pool: &SqlitePool,
    purpose: Purpose,
    role: Role,
    display_name: Option<&str>,
    user_id: Option<i64>,
    created_by: Option<i64>,
) -> sqlx::Result<(String, InviteView)> {
    let now = time::now();
    let days = if purpose == Purpose::Reset { RESET_DAYS } else { INVITE_DAYS };
    // A new reset link replaces any older one for the same user.
    if purpose == Purpose::Reset {
        sqlx::query("UPDATE invites SET revoked = 1 WHERE purpose = 'reset' AND user_id = ? AND used_at IS NULL")
            .bind(user_id)
            .execute(pool)
            .await?;
    }
    let token = new_token();
    let id = sqlx::query(
        "INSERT INTO invites (token_hash, purpose, role, display_name, user_id, created_by, created_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(sha256_hex(&token))
    .bind(purpose.as_str())
    .bind(role.as_str())
    .bind(display_name)
    .bind(user_id)
    .bind(created_by)
    .bind(time::fmt(now))
    .bind(time::fmt(now + Duration::days(days)))
    .execute(pool)
    .await?
    .last_insert_rowid();
    let view = sqlx::query_as(&format!("{INVITE_SQL} WHERE i.id = ?")).bind(id).fetch_one(pool).await?;
    Ok((token, view))
}

/// The usable link a token belongs to.
pub async fn find_open_link(pool: &SqlitePool, token: &str) -> sqlx::Result<Option<InviteView>> {
    let token = token.trim();
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    sqlx::query_as(&format!(
        "{INVITE_SQL} WHERE i.token_hash = ? AND i.used_at IS NULL AND i.revoked = 0 AND i.expires_at > ?"
    ))
    .bind(sha256_hex(&token.to_ascii_lowercase()))
    .bind(time::now_str())
    .fetch_optional(pool)
    .await
}

/// Spend a link. True once; the update is the check, so a link can't be used twice.
pub async fn spend_link(pool: &SqlitePool, id: i64, used_by: i64) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE invites SET used_at = ?, used_by = ? WHERE id = ? AND used_at IS NULL AND revoked = 0 AND expires_at > ?",
    )
    .bind(time::now_str())
    .bind(used_by)
    .bind(id)
    .bind(time::now_str())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub async fn revoke_link(pool: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    let done = sqlx::query("UPDATE invites SET revoked = 1 WHERE id = ? AND used_at IS NULL AND revoked = 0")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

// ---- Disabling and removing users ---------------------------------------------------

/// Pause or resume every store account a user owns (sync and downloads).
async fn set_accounts_enabled(app: &App, user_id: i64, enabled: bool) -> anyhow::Result<()> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT o.account_id FROM account_owners o JOIN core.Accounts a ON a.account_id = o.account_id WHERE o.user_id = ?",
    )
    .bind(user_id)
    .fetch_all(&app.db)
    .await?;
    for id in ids {
        crate::accounts::ensure_state(app, &id).await?;
        sqlx::query("UPDATE account_state SET enabled = ? WHERE account_id = ?")
            .bind(enabled)
            .bind(&id)
            .execute(&app.db)
            .await?;
        if !enabled {
            sqlx::query("DELETE FROM queue WHERE account_id = ? AND state IN ('queued','waiting')")
                .bind(&id)
                .execute(&app.db)
                .await?;
        }
        crate::accounts::publish(app, &id).await;
    }
    app.queue.wake();
    Ok(())
}

/// Disable (sign out everywhere, pause their accounts, block their phones) or re-enable a user.
pub async fn set_disabled(app: &App, user_id: i64, disabled: bool) -> anyhow::Result<()> {
    sqlx::query("UPDATE users SET disabled = ? WHERE id = ?")
        .bind(disabled)
        .bind(user_id)
        .execute(&app.db)
        .await?;
    if disabled {
        sqlx::query("DELETE FROM sessions WHERE user_id = ?").bind(user_id).execute(&app.db).await?;
    }
    set_accounts_enabled(app, user_id, !disabled).await
}

/// Delete a user. Their store accounts go to `heir` (an admin) and keep syncing; their
/// paired phones are revoked; books they contributed stay in the pool with their name.
pub async fn delete(app: &App, user_id: i64, heir: Option<i64>) -> anyhow::Result<()> {
    let mut tx = app.db.begin().await?;
    sqlx::query("UPDATE account_owners SET user_id = ? WHERE user_id = ?")
        .bind(heir)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let devices: Vec<String> = sqlx::query_scalar("SELECT id FROM devices WHERE user_id = ? AND revoked = 0")
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
    sqlx::query("UPDATE devices SET revoked = 1 WHERE user_id = ?").bind(user_id).execute(&mut *tx).await?;
    // contributor_name is kept: the book still says whose library it came from.
    sqlx::query("DELETE FROM users WHERE id = ?").bind(user_id).execute(&mut *tx).await?;
    tx.commit().await?;
    for id in devices {
        app.hub.publish("deviceRemoved", &serde_json::json!({ "id": id }));
    }
    Ok(())
}
