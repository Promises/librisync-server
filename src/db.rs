//! The server's own database (`server.db`), with the core DB attached as `core`.
//!
//! Attaching lets the books listing join the core's `Books`/`BookAccounts` with the
//! server's queue, download and backoff tables in one SQL statement, which keeps
//! filtering, sorting and paging in SQLite for large libraries. Writes to core tables
//! still go through rust-core's own functions and pool; this pool only reads them.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;

pub async fn open(server_db: &Path, core_db: &Path) -> Result<SqlitePool> {
    let pool = connect(server_db, core_db).await?;
    let migrator = sqlx::migrate!("./migrations");
    renumber_fork_migrations(&pool, &migrator).await.context("renumbering the multi-user migration")?;
    migrator.run(&pool).await.context("running server.db migrations")?;
    // Not worth refusing to start over: until it succeeds, the merged-away spellings'
    // history, downloads and settings are only orphaned (invisible), not lost. The
    // transaction rolled back and its mark wasn't written, so the next start tries again.
    if let Err(e) = repoint_merged_accounts(&pool).await {
        tracing::warn!(
            "Could not re-point server state at the core's merged account ids (will retry at the next start): {e:#}"
        );
    }
    Ok(pool)
}

/// Version of `0008_multi_user.sql`, and the version the multi-user fork first shipped
/// it as (`0006_multi_user.sql`, before upstream took 0006 and 0007).
const MULTI_USER_VERSION: i64 = 8;
const MULTI_USER_FORK_VERSION: i64 = 6;

/// Before sqlx's migrator runs: a database migrated by the multi-user fork recorded its
/// `multi_user` migration as version 6. Left so, sqlx would refuse to start (version 6's
/// checksum differs from `0006_store_baseline.sql`), and renaming the row back is all
/// that is needed: the file is byte-identical, so its checksum still matches.
///
/// Moves the `_sqlx_migrations` row of version 6 to version 8, keeping its checksum,
/// description and timestamps, when that row is the multi-user migration (its description,
/// or its checksum, is `0008_multi_user.sql`'s) and version 8 isn't recorded yet. sqlx
/// then applies upstream's 6 and 7 and doesn't run multi_user again. Idempotent: a fresh
/// database (no table), an upstream one (6 is the store baseline) and one already
/// renumbered are left alone. Returns whether it renumbered.
pub async fn renumber_fork_migrations(pool: &SqlitePool, migrator: &sqlx::migrate::Migrator) -> Result<bool> {
    let Some(multi_user) = migrator.iter().find(|m| m.version == MULTI_USER_VERSION) else {
        return Ok(false);
    };
    let mut tx = pool.begin().await?;
    let table: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'")
            .fetch_optional(&mut *tx)
            .await?;
    if table.is_none() {
        return Ok(false);
    }
    let recorded: Option<(String, Vec<u8>)> =
        sqlx::query_as("SELECT description, checksum FROM main._sqlx_migrations WHERE version = ?")
            .bind(MULTI_USER_FORK_VERSION)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((description, checksum)) = recorded else { return Ok(false) };
    if description != multi_user.description && checksum != *multi_user.checksum {
        return Ok(false);
    }
    let taken: Option<i64> = sqlx::query_scalar("SELECT 1 FROM main._sqlx_migrations WHERE version = ?")
        .bind(MULTI_USER_VERSION)
        .fetch_optional(&mut *tx)
        .await?;
    if taken.is_some() {
        // Both recorded: not a state this code produces. Leave it to sqlx to report.
        return Ok(false);
    }
    sqlx::query("UPDATE main._sqlx_migrations SET version = ? WHERE version = ?")
        .bind(MULTI_USER_VERSION)
        .bind(MULTI_USER_FORK_VERSION)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(
        "Renumbered the multi-user migration from {MULTI_USER_FORK_VERSION} to {MULTI_USER_VERSION} (upstream now uses {MULTI_USER_FORK_VERSION})"
    );
    Ok(true)
}

/// The `settings` key recording that [`repoint_merged_accounts`] has run.
const MERGED_ACCOUNTS_MARK: &str = "core_migration_13_repointed";

/// Follow the core's migration 13 (`merge_case_variant_accounts`) into server.db.
///
/// Account ids match regardless of case since that migration: rows of one provider whose
/// ids differ only in case (a Libro.fm email typed differently) were merged into the most
/// recently updated one, and the other spellings deleted from `core.Accounts`. The
/// server's own tables keep exact ids, so rows under a merged-away spelling would be
/// orphaned: an account's history, downloads, queue items, licence log and title backoff
/// would vanish from it, and its `account_state` (baseline, switches) would be lost.
///
/// An id is re-pointed only when it is in no `core.Accounts` row exactly, exactly one row
/// matches it ignoring case, and that row's provider agrees with whatever the server
/// recorded for the id (`queue.provider`, `downloads.provider`). When both spellings had
/// `account_state`, the kept one's settings win, its baseline becomes the earlier of the
/// two, and the variant's licence pacing merges into the kept one's, stricter state
/// winning (as migration 0002 merged marketplaces).
///
/// Runs once, on the first start after the core has applied migration 13 (the core DB is
/// opened, and migrated, before server.db), in one transaction with its mark. A database
/// without case-variants changes nothing but the mark. Returns the ids re-pointed.
pub async fn repoint_merged_accounts(pool: &SqlitePool) -> Result<usize> {
    let mut tx = pool.begin().await?;
    let done: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(MERGED_ACCOUNTS_MARK)
        .fetch_optional(&mut *tx)
        .await?;
    if done.is_some() {
        return Ok(0);
    }
    let core_merged: Option<i64> = sqlx::query_scalar("SELECT id FROM core._migrations WHERE id = 13")
        .fetch_optional(&mut *tx)
        .await?;
    if core_merged.is_none() {
        // The core hasn't merged yet; nothing can be orphaned. Look again next start.
        return Ok(0);
    }

    let orphans: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM (
             SELECT account_id AS id FROM account_state
             UNION SELECT account_id FROM queue
             UNION SELECT account_id FROM downloads WHERE account_id IS NOT NULL
             UNION SELECT account_id FROM licence_requests
             UNION SELECT account_id FROM title_backoff
             UNION SELECT account_id FROM history WHERE account_id IS NOT NULL
             UNION SELECT account_id FROM account_owners
         ) WHERE id NOT IN (SELECT account_id FROM core.Accounts)
         ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?;

    let mut repointed = 0;
    for variant in orphans {
        let candidates: Vec<(String, String)> = sqlx::query_as(
            "SELECT account_id, COALESCE(provider, 'audible') FROM core.Accounts
             WHERE account_id = ? COLLATE NOCASE",
        )
        .bind(&variant)
        .fetch_all(&mut *tx)
        .await?;
        let known: Vec<String> = sqlx::query_scalar(
            "SELECT provider FROM queue WHERE account_id = ?1
             UNION SELECT provider FROM downloads WHERE account_id = ?1",
        )
        .bind(&variant)
        .fetch_all(&mut *tx)
        .await?;
        let matching: Vec<&String> = candidates
            .iter()
            .filter(|(_, provider)| known.is_empty() || known.iter().all(|k| k == provider))
            .map(|(id, _)| id)
            .collect();
        let [keep] = matching.as_slice() else {
            if !candidates.is_empty() {
                tracing::warn!(
                    "Server state of account {} not re-pointed: no single merged account matches it",
                    crate::logging::mask_id(&variant)
                );
            }
            continue;
        };
        repoint_account(&mut tx, &variant, keep).await?;
        tracing::info!(
            "Re-pointed server state of account {} at {} (core migration 13 merged them)",
            crate::logging::mask_id(&variant),
            crate::logging::mask_id(keep)
        );
        repointed += 1;
    }

    sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?)")
        .bind(MERGED_ACCOUNTS_MARK)
        .bind(repointed.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(repointed)
}

/// Move every server row of `variant` to `keep` (see [`repoint_merged_accounts`]).
async fn repoint_account(tx: &mut sqlx::SqliteConnection, variant: &str, keep: &str) -> Result<()> {
    let state = |id: &str| {
        sqlx::query_scalar::<_, Option<String>>("SELECT pacing_key FROM account_state WHERE account_id = ?").bind(id.to_string())
    };
    let variant_state = state(variant).fetch_optional(&mut *tx).await?;
    let keep_state = state(keep).fetch_optional(&mut *tx).await?;

    match (variant_state, keep_state) {
        (Some(variant_key), None) => {
            // The variant's state simply becomes the kept account's, and so does its
            // pacing key (see `adopt_pacing_key`).
            sqlx::query("UPDATE account_state SET account_id = ? WHERE account_id = ?")
                .bind(keep)
                .bind(variant)
                .execute(&mut *tx)
                .await?;
            if let Some(vk) = variant_key {
                adopt_pacing_key(tx, variant, &vk, keep).await?;
            }
        }
        (Some(variant_key), Some(keep_key)) => {
            sqlx::query(
                "UPDATE account_state SET baseline_at = COALESCE(
                     MIN(baseline_at, (SELECT v.baseline_at FROM account_state v WHERE v.account_id = ?2)),
                     baseline_at,
                     (SELECT v.baseline_at FROM account_state v WHERE v.account_id = ?2))
                 WHERE account_id = ?1",
            )
            .bind(keep)
            .bind(variant)
            .execute(&mut *tx)
            .await?;
            let shared: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM account_state WHERE pacing_key = ? AND account_id <> ?",
            )
            .bind(&variant_key)
            .bind(variant)
            .fetch_one(&mut *tx)
            .await?;
            match (variant_key, keep_key) {
                // Two keys: fold the variant's into the kept one's, unless another
                // account (a second marketplace of the same Audible customer) still uses it.
                (Some(vk), Some(kk)) if vk != kk && shared == 0 => merge_pacing(tx, &vk, &kk).await?,
                // The kept row has no key yet (written before keys existed and never
                // touched since): it takes the variant's.
                (Some(vk), None) => adopt_pacing_key(tx, variant, &vk, keep).await?,
                // The same key (one customer), a key still shared with another account,
                // or no key on the variant (nothing to carry over): the kept row's stands.
                _ => {}
            }
            sqlx::query("DELETE FROM account_state WHERE account_id = ?")
                .bind(variant)
                .execute(&mut *tx)
                .await?;
        }
        (None, _) => {}
    }

    for table in ["queue", "downloads", "licence_requests", "title_backoff", "history"] {
        sqlx::query(&format!("UPDATE {table} SET account_id = ? WHERE account_id = ?"))
            .bind(keep)
            .bind(variant)
            .execute(&mut *tx)
            .await?;
    }
    // Per-store baselines: the kept account's own win where both have one.
    sqlx::query("UPDATE OR IGNORE store_baseline SET account_id = ? WHERE account_id = ?")
        .bind(keep)
        .bind(variant)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM store_baseline WHERE account_id = ?").bind(variant).execute(&mut *tx).await?;
    // Ownership (multi-user): the kept account's owner wins; an unowned kept row takes
    // the variant's.
    sqlx::query(
        "UPDATE account_owners SET user_id = (SELECT v.user_id FROM account_owners v WHERE v.account_id = ?2)
         WHERE account_id = ?1 AND user_id IS NULL",
    )
    .bind(keep)
    .bind(variant)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE OR IGNORE account_owners SET account_id = ? WHERE account_id = ?")
        .bind(keep)
        .bind(variant)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM account_owners WHERE account_id = ?").bind(variant).execute(&mut *tx).await?;
    Ok(())
}

/// The kept account takes over the variant's pacing key `vk`. A per-account key (every
/// provider but Audible keys pacing by the account id, so `vk` is the variant's own
/// spelling) is renamed to the kept spelling — merged into it if that key already has
/// state — so the key keeps matching the account id, as `accounts::ensure_state` would
/// write it. A customer key (Audible) is kept as it is: it isn't derived from the id.
async fn adopt_pacing_key(tx: &mut sqlx::SqliteConnection, variant: &str, vk: &str, keep: &str) -> Result<()> {
    let shared: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM account_state WHERE pacing_key = ? AND account_id NOT IN (?, ?)")
            .bind(vk)
            .bind(variant)
            .bind(keep)
            .fetch_one(&mut *tx)
            .await?;
    let key = if vk == variant && shared == 0 {
        merge_pacing(tx, vk, keep).await?;
        keep
    } else {
        vk
    };
    sqlx::query("UPDATE account_state SET pacing_key = ? WHERE account_id = ?")
        .bind(key)
        .bind(keep)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Fold pacing key `from` into `into`: the stricter cooldown, spacing and hold win, and
/// the request log (the daily cap) moves along.
async fn merge_pacing(tx: &mut sqlx::SqliteConnection, from: &str, into: &str) -> Result<()> {
    sqlx::query("INSERT INTO licence_pacing (pacing_key) VALUES (?) ON CONFLICT(pacing_key) DO NOTHING")
        .bind(into)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE licence_pacing SET
             cooldown_until = MAX(COALESCE(licence_pacing.cooldown_until, ''), COALESCE(f.cooldown_until, '')),
             cooldown_reason = CASE WHEN COALESCE(f.cooldown_until, '') > COALESCE(licence_pacing.cooldown_until, '')
                                    THEN f.cooldown_reason ELSE licence_pacing.cooldown_reason END,
             cooldown_level = MAX(licence_pacing.cooldown_level, f.cooldown_level),
             next_licence_at = MAX(COALESCE(licence_pacing.next_licence_at, ''), COALESCE(f.next_licence_at, '')),
             hold_until = MAX(COALESCE(licence_pacing.hold_until, ''), COALESCE(f.hold_until, '')),
             hold_reason = CASE WHEN COALESCE(f.hold_until, '') > COALESCE(licence_pacing.hold_until, '')
                                THEN f.hold_reason ELSE licence_pacing.hold_reason END
         FROM (SELECT * FROM licence_pacing WHERE pacing_key = ?2) AS f
         WHERE licence_pacing.pacing_key = ?1",
    )
    .bind(into)
    .bind(from)
    .execute(&mut *tx)
    .await?;
    // MAX over '' stands in for NULL above; put the NULLs back.
    sqlx::query(
        "UPDATE licence_pacing SET cooldown_until = NULLIF(cooldown_until, ''),
             next_licence_at = NULLIF(next_licence_at, ''), hold_until = NULLIF(hold_until, '')
         WHERE pacing_key = ?",
    )
    .bind(into)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM licence_pacing WHERE pacing_key = ?").bind(from).execute(&mut *tx).await?;
    sqlx::query("UPDATE licence_requests SET pacing_key = ? WHERE pacing_key = ?")
        .bind(into)
        .bind(from)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// The pool, without running migrations.
async fn connect(server_db: &Path, core_db: &Path) -> Result<SqlitePool> {
    let core_path = core_db
        .to_str()
        .context("core database path is not valid UTF-8")?
        .to_string();
    let opts = SqliteConnectOptions::from_str("sqlite://")?
        .filename(server_db)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(30))
        .foreign_keys(true);

    SqlitePoolOptions::new()
        .max_connections(8)
        .after_connect(move |conn, _meta| {
            let core_path = core_path.clone();
            Box::pin(async move {
                sqlx::query("ATTACH DATABASE ? AS core")
                    .bind(core_path)
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(opts)
        .await
        .with_context(|| format!("opening {}", server_db.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Executor;

    /// The migrations every lineage shares (1-5).
    const SHARED: [(&str, &str); 5] = [
        ("0001_initial.sql", include_str!("../migrations/0001_initial.sql")),
        ("0002_customer_pacing.sql", include_str!("../migrations/0002_customer_pacing.sql")),
        ("0003_queue_validation_failures.sql", include_str!("../migrations/0003_queue_validation_failures.sql")),
        ("0004_devices.sql", include_str!("../migrations/0004_devices.sql")),
        ("0005_downloads_tags_version.sql", include_str!("../migrations/0005_downloads_tags_version.sql")),
    ];
    /// The multi-user fork shipped this file, byte for byte, as `0006_multi_user.sql`.
    const FORK_MULTI_USER: (&str, &str) = ("0006_multi_user.sql", include_str!("../migrations/0008_multi_user.sql"));
    const UPSTREAM: [(&str, &str); 2] = [
        ("0006_store_baseline.sql", include_str!("../migrations/0006_store_baseline.sql")),
        ("0007_supplements.sql", include_str!("../migrations/0007_supplements.sql")),
    ];

    /// Run `files` as an older build's migrator would (versions and checksums from the
    /// file names and contents, as `sqlx::migrate!` records them).
    async fn migrate_as(pool: &SqlitePool, dir: &Path, files: &[(&str, &str)]) {
        for (name, sql) in files {
            std::fs::write(dir.join(name), sql).unwrap();
        }
        sqlx::migrate::Migrator::new(dir).await.unwrap().run(pool).await.unwrap();
    }

    /// A core DB with one Libro.fm account, and a server.db with a user, that account's
    /// state and a download, as an install has them before multi-user.
    async fn seeded(dir: &Path) -> (SqlitePool, std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let core_path = dir.join("core.db");
        let core = rust_core::storage::Database::new(&core_path).await.unwrap();
        let json = serde_json::json!({ "account_id": "me@example.com", "account_name": "me", "provider": "librofm" });
        rust_core::storage::accounts::save_account(core.pool(), "me@example.com", &json.to_string()).await.unwrap();
        let server_path = dir.join("server.db");
        let pool = connect(&server_path, &core_path).await.unwrap();
        let migrations = dir.join("migrations");
        std::fs::create_dir(&migrations).unwrap();
        migrate_as(&pool, &migrations, &SHARED).await;
        pool.execute(
            "INSERT INTO users (username, password_hash, created_at) VALUES ('kai', 'x', 't');
             INSERT INTO account_state (account_id, enabled, pacing_key) VALUES ('me@example.com', 1, 'me@example.com');
             INSERT INTO downloads (book_id, account_id, provider, output_path, format, downloaded_at) VALUES
               ('B1', 'me@example.com', 'librofm', '/books/b1', 'm4b', 't');",
        )
        .await
        .unwrap();
        (pool, core_path, server_path, migrations)
    }

    /// Every table's columns (sorted by name: an upgraded database adds the fork's and
    /// upstream's columns in a different order, which nothing reads by position), indexes
    /// and foreign keys.
    async fn schema(pool: &SqlitePool) -> Vec<String> {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM main.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let mut out = Vec::new();
        for t in tables {
            let mut cols: Vec<String> = sqlx::query_as::<_, (String, String, i64, Option<String>, i64)>(
                "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?)",
            )
            .bind(&t)
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|c| format!("{t} column {c:?}"))
            .collect();
            cols.sort();
            out.extend(cols);
            let mut fks: Vec<String> = sqlx::query_as::<_, (String, String, Option<String>, String)>(
                "SELECT \"table\", \"from\", \"to\", on_delete FROM pragma_foreign_key_list(?)",
            )
            .bind(&t)
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|f| format!("{t} fk {f:?}"))
            .collect();
            fks.sort();
            out.extend(fks);
        }
        let indexes: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT name, sql FROM main.sqlite_master WHERE type = 'index' ORDER BY name",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        out.extend(indexes.into_iter().map(|i| format!("index {i:?}")));
        out
    }

    async fn fresh_schema() -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let core_path = dir.path().join("core.db");
        rust_core::storage::Database::new(&core_path).await.unwrap();
        let pool = open(&dir.path().join("server.db"), &core_path).await.unwrap();
        schema(&pool).await
    }

    async fn versions(pool: &SqlitePool) -> Vec<(i64, String, bool)> {
        sqlx::query_as("SELECT version, description, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    fn all_versions() -> Vec<(i64, String, bool)> {
        sqlx::migrate!("./migrations").iter().map(|m| (m.version, m.description.to_string(), true)).collect()
    }

    /// A database migrated by the multi-user fork (its migration recorded as version 6)
    /// starts: the record moves to 8 with its checksum, upstream's 6 and 7 are applied,
    /// multi_user isn't run again, and the schema is a fresh install's.
    #[tokio::test]
    async fn a_multi_user_fork_database_is_renumbered_and_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, core_path, server_path, migrations) = seeded(dir.path()).await;
        migrate_as(&pool, &migrations, &[FORK_MULTI_USER]).await;
        let fork_checksum: Vec<u8> = sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 6")
            .fetch_one(&pool)
            .await
            .unwrap();
        // Something the fork wrote that a re-run of multi_user would fail on or reset.
        pool.execute(
            "INSERT INTO users (username, password_hash, created_at, role) VALUES ('mom', 'x', 't', 'member');
             UPDATE account_owners SET user_id = 2;",
        )
        .await
        .unwrap();
        // Without the renumbering, sqlx refuses: its version 6 is another file.
        let err = sqlx::migrate!("./migrations").run(&pool).await.unwrap_err();
        assert!(matches!(err, sqlx::migrate::MigrateError::VersionMismatch(6)), "{err}");
        pool.close().await;

        let pool = open(&server_path, &core_path).await.expect("the merged build starts on a fork database");
        assert_eq!(versions(&pool).await, all_versions());
        let checksum: Vec<u8> = sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 8")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(checksum, fork_checksum, "the record keeps its checksum");
        let owner: i64 = sqlx::query_scalar("SELECT user_id FROM account_owners WHERE account_id = 'me@example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(owner, 2, "multi_user didn't run again");
        let roles: Vec<String> = sqlx::query_scalar("SELECT role FROM users ORDER BY id").fetch_all(&pool).await.unwrap();
        assert_eq!(roles, vec!["admin", "member"]);
        assert_eq!(schema(&pool).await, fresh_schema().await);
        pool.close().await;

        // And again: nothing left to do.
        let pool = open(&server_path, &core_path).await.unwrap();
        assert!(!renumber_fork_migrations(&pool, &sqlx::migrate!("./migrations")).await.unwrap());
        assert_eq!(versions(&pool).await, all_versions());
    }

    /// A database of upstream's main (6 and 7 are store baselines and supplements) gets
    /// multi_user as 8: the existing user becomes the admin and owns the accounts.
    #[tokio::test]
    async fn an_upstream_database_gets_multi_user_as_8() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, core_path, server_path, migrations) = seeded(dir.path()).await;
        migrate_as(&pool, &migrations, &UPSTREAM).await;
        pool.close().await;

        let pool = open(&server_path, &core_path).await.unwrap();
        assert_eq!(versions(&pool).await, all_versions());
        let owner: Option<(i64, String)> = sqlx::query_as(
            "SELECT o.user_id, u.role FROM account_owners o JOIN users u ON u.id = o.user_id WHERE o.account_id = 'me@example.com'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(owner, Some((1, "admin".into())));
        let contributor: Option<String> = sqlx::query_scalar("SELECT contributor_name FROM downloads WHERE book_id = 'B1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(contributor.as_deref(), Some("kai"));
        assert_eq!(schema(&pool).await, fresh_schema().await);
    }

    /// A fresh database: nothing to renumber, every migration applied in order.
    #[tokio::test]
    async fn a_fresh_database_needs_no_renumbering() {
        let dir = tempfile::tempdir().unwrap();
        let core_path = dir.path().join("core.db");
        rust_core::storage::Database::new(&core_path).await.unwrap();
        let pool = connect(&dir.path().join("server.db"), &core_path).await.unwrap();
        let migrator = sqlx::migrate!("./migrations");
        assert!(!renumber_fork_migrations(&pool, &migrator).await.unwrap());
        migrator.run(&pool).await.unwrap();
        assert!(!renumber_fork_migrations(&pool, &migrator).await.unwrap());
        assert_eq!(versions(&pool).await, all_versions());
    }

    /// Core migration 13's merge reaches the multi-user ownership table too.
    #[tokio::test]
    async fn ownership_follows_merged_account_ids() {
        let dir = tempfile::tempdir().unwrap();
        let core_path = dir.path().join("core.db");
        let core = rust_core::storage::Database::new(&core_path).await.unwrap();
        for id in ["me@example.com", "you@example.com"] {
            let json = serde_json::json!({ "account_id": id, "account_name": id, "provider": "librofm" });
            rust_core::storage::accounts::save_account(core.pool(), id, &json.to_string()).await.unwrap();
        }
        let pool = connect(&dir.path().join("server.db"), &core_path).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool.execute(
            "INSERT INTO users (username, password_hash, created_at) VALUES ('kai', 'x', 't'), ('mom', 'x', 't');
             INSERT INTO account_owners (account_id, user_id, created_at) VALUES
               ('Me@Example.com', 2, 't'),
               ('YOU@example.com', 2, 't'), ('you@example.com', 1, 't');",
        )
        .await
        .unwrap();
        assert_eq!(repoint_merged_accounts(&pool).await.unwrap(), 2);
        let owners: Vec<(String, i64)> = sqlx::query_as("SELECT account_id, user_id FROM account_owners ORDER BY account_id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(
            owners,
            vec![("me@example.com".into(), 2), ("you@example.com".into(), 1)],
            "the variant's owner moves over; where both had one, the kept account's wins"
        );
    }

    /// Core migration 13 merged "Me@Example.com" into "me@example.com" (the newer row):
    /// the server's rows under the old spelling follow it, once.
    #[tokio::test]
    async fn server_state_follows_merged_account_ids() {
        let dir = tempfile::tempdir().unwrap();
        let core_path = dir.path().join("core.db");
        let core = rust_core::storage::Database::new(&core_path).await.unwrap();
        for (id, provider) in [("me@example.com", "librofm"), ("Other@example.com", "chirp")] {
            let json = serde_json::json!({ "account_id": id, "account_name": id, "provider": provider });
            rust_core::storage::accounts::save_account(core.pool(), id, &json.to_string()).await.unwrap();
        }
        let server_path = dir.path().join("server.db");
        let pool = connect(&server_path, &core_path).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool.execute(
            "INSERT INTO account_state (account_id, baseline_at, enabled, pacing_key) VALUES
               ('Me@Example.com', '2026-01-01T00:00:00.000Z', 1, 'Me@Example.com'),
               ('me@example.com', NULL, 0, 'me@example.com');
             INSERT INTO licence_pacing (pacing_key, cooldown_until, cooldown_level, cooldown_reason) VALUES
               ('Me@Example.com', '2026-12-01T00:00:00.000Z', 2, 'old throttle'),
               ('me@example.com', NULL, 0, NULL);
             INSERT INTO licence_requests (account_id, book_id, time, pacing_key) VALUES
               ('Me@Example.com', 'B1', '2026-11-25T09:00:00.000Z', 'Me@Example.com');
             INSERT INTO downloads (book_id, account_id, provider, output_path, format, downloaded_at) VALUES
               ('B1', 'Me@Example.com', 'librofm', '/books/b1', 'm4b', '2026-11-25T09:00:00.000Z');
             INSERT INTO title_backoff (book_id, account_id, level, until) VALUES
               ('B2', 'Me@Example.com', 1, '2026-12-01T00:00:00.000Z');
             INSERT INTO history (time, event, account_id, message) VALUES
               ('2026-11-25T09:00:00.000Z', 'bookAdded', 'Me@Example.com', 'x'),
               ('2026-11-25T09:00:00.000Z', 'bookAdded', 'OTHER@example.com', 'chirp, but the provider is not on record'),
               ('2026-11-25T09:00:00.000Z', 'accountRemoved', 'gone@example.com', 'no match: left alone');
             INSERT INTO queue (book_id, account_id, provider, title, priority, state, created_at) VALUES
               ('B3', 'OTHER@example.com', 'librofm', 'T', 1, 'completed', '2026-11-25T09:00:00.000Z');",
        )
        .await
        .unwrap();

        assert_eq!(repoint_merged_accounts(&pool).await.unwrap(), 1, "only the Libro.fm spelling is re-pointed");

        let state: Vec<(String, Option<String>, bool, Option<String>)> =
            sqlx::query_as("SELECT account_id, baseline_at, enabled, pacing_key FROM account_state")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            state,
            vec![("me@example.com".into(), Some("2026-01-01T00:00:00.000Z".into()), false, Some("me@example.com".into()))],
            "the kept row's switches win, the earlier baseline is kept"
        );
        let pacing: Vec<(String, Option<String>, i64, Option<String>)> =
            sqlx::query_as("SELECT pacing_key, cooldown_until, cooldown_level, cooldown_reason FROM licence_pacing")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            pacing,
            vec![("me@example.com".into(), Some("2026-12-01T00:00:00.000Z".into()), 2, Some("old throttle".into()))]
        );
        for table in ["licence_requests", "downloads", "title_backoff"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!("SELECT account_id FROM {table}")).fetch_all(&pool).await.unwrap();
            assert_eq!(ids, vec!["me@example.com".to_string()], "{table}");
        }
        let key: String = sqlx::query_scalar("SELECT pacing_key FROM licence_requests").fetch_one(&pool).await.unwrap();
        assert_eq!(key, "me@example.com");
        let history: Vec<String> = sqlx::query_scalar("SELECT account_id FROM history ORDER BY id").fetch_all(&pool).await.unwrap();
        assert_eq!(history, vec!["me@example.com", "OTHER@example.com", "gone@example.com"]);

        // Once only: a later orphan (say, history of an account removed and re-added
        // under another spelling) is not touched by a second run.
        pool.execute("INSERT INTO history (time, event, account_id, message) VALUES ('t', 'e', 'ME@example.com', 'm')")
            .await
            .unwrap();
        assert_eq!(repoint_merged_accounts(&pool).await.unwrap(), 0);
    }

    /// A variant whose state is the only one takes its per-account pacing key along,
    /// renamed to the kept spelling, so the key keeps matching the account id.
    #[tokio::test]
    async fn a_per_account_pacing_key_follows_the_kept_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let core_path = dir.path().join("core.db");
        let core = rust_core::storage::Database::new(&core_path).await.unwrap();
        let json = serde_json::json!({ "account_id": "me@example.com", "account_name": "me", "provider": "librofm" });
        rust_core::storage::accounts::save_account(core.pool(), "me@example.com", &json.to_string()).await.unwrap();
        let pool = connect(&dir.path().join("server.db"), &core_path).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool.execute(
            "INSERT INTO account_state (account_id, enabled, pacing_key) VALUES ('Me@Example.com', 1, 'Me@Example.com');
             INSERT INTO licence_pacing (pacing_key, cooldown_level) VALUES ('Me@Example.com', 1);
             INSERT INTO licence_requests (account_id, book_id, time, pacing_key) VALUES
               ('Me@Example.com', 'B1', '2026-11-25T09:00:00.000Z', 'Me@Example.com');
             INSERT INTO store_baseline (account_id, store, baseline_at) VALUES ('Me@Example.com', 'uk', 't');",
        )
        .await
        .unwrap();
        assert_eq!(repoint_merged_accounts(&pool).await.unwrap(), 1);
        let state: (String, String) = sqlx::query_as("SELECT account_id, pacing_key FROM account_state").fetch_one(&pool).await.unwrap();
        assert_eq!(state, ("me@example.com".into(), "me@example.com".into()));
        let pacing: Vec<(String, i64)> = sqlx::query_as("SELECT pacing_key, cooldown_level FROM licence_pacing").fetch_all(&pool).await.unwrap();
        assert_eq!(pacing, vec![("me@example.com".into(), 1)]);
        let request: (String, String) = sqlx::query_as("SELECT account_id, pacing_key FROM licence_requests").fetch_one(&pool).await.unwrap();
        assert_eq!(request, ("me@example.com".into(), "me@example.com".into()));
        let baseline: String = sqlx::query_scalar("SELECT account_id FROM store_baseline").fetch_one(&pool).await.unwrap();
        assert_eq!(baseline, "me@example.com");
    }

    /// A re-pointing that fails doesn't stop the server from starting; it is tried again
    /// at the next start.
    #[tokio::test]
    async fn a_failed_repoint_does_not_block_startup() {
        let dir = tempfile::tempdir().unwrap();
        let core_path = dir.path().join("core.db");
        rust_core::storage::Database::new(&core_path).await.unwrap();
        let server_path = dir.path().join("server.db");
        let pool = open(&server_path, &core_path).await.unwrap();
        // Undo the first start's mark and break a table the re-pointing reads.
        pool.execute(&*format!(
            "DELETE FROM settings WHERE key = '{MERGED_ACCOUNTS_MARK}';
             ALTER TABLE title_backoff RENAME TO title_backoff_away;"
        ))
        .await
        .unwrap();
        pool.close().await;

        let pool = open(&server_path, &core_path).await.expect("starts anyway");
        let mark: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
            .bind(MERGED_ACCOUNTS_MARK)
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(mark, None, "not marked done, so the next start tries again");
        pool.execute("ALTER TABLE title_backoff_away RENAME TO title_backoff").await.unwrap();
        pool.close().await;

        let pool = open(&server_path, &core_path).await.unwrap();
        let mark: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
            .bind(MERGED_ACCOUNTS_MARK)
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(mark.as_deref(), Some("0"));
    }

    /// A server.db written by the first release migrates to per-customer pacing: the two
    /// marketplaces of one customer merge into the stricter state, and Chirp's `chirp:…`
    /// ids (which contain a colon too) stay per account.
    #[tokio::test]
    async fn existing_pacing_state_moves_to_the_customer() {
        let dir = tempfile::tempdir().unwrap();
        let core_path = dir.path().join("core.db");
        let core = rust_core::storage::Database::new(&core_path).await.unwrap();
        for (id, provider) in [("amzn1.account.X:us", "audible"), ("chirp:7", "chirp")] {
            let json = serde_json::json!({ "account_id": id, "account_name": id, "provider": provider });
            rust_core::storage::accounts::save_account(core.pool(), id, &json.to_string()).await.unwrap();
        }
        let pool = connect(&dir.path().join("server.db"), &core_path).await.unwrap();
        pool.execute(include_str!("../migrations/0001_initial.sql")).await.unwrap();
        pool.execute(
            "INSERT INTO account_state (account_id, cooldown_until, cooldown_level, cooldown_reason, next_licence_at) VALUES
               ('amzn1.account.X:us', '2026-11-26T10:00:00.000Z', 1, 'throttle #1', '2026-11-25T10:00:00.000Z'),
               ('amzn1.account.X:uk', '2026-11-27T10:00:00.000Z', 2, 'throttle #2', NULL),
               ('chirp:7', NULL, 0, NULL, NULL);
             INSERT INTO licence_requests (account_id, book_id, time, outcome) VALUES
               ('amzn1.account.X:us', 'B1', '2026-11-25T09:00:00.000Z', 'granted'),
               ('amzn1.account.X:uk', 'B2', '2026-11-25T09:30:00.000Z', 'throttled');",
        )
        .await
        .unwrap();

        pool.execute(include_str!("../migrations/0002_customer_pacing.sql")).await.unwrap();

        let keys: Vec<(String, String)> =
            sqlx::query_as("SELECT account_id, pacing_key FROM account_state ORDER BY account_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            keys,
            vec![
                // The UK account is no longer in the core DB; its id still names the customer.
                ("amzn1.account.X:uk".into(), "amzn1.account.X".into()),
                ("amzn1.account.X:us".into(), "amzn1.account.X".into()),
                ("chirp:7".into(), "chirp:7".into()),
            ]
        );
        let pacing: Vec<(String, Option<String>, i64)> =
            sqlx::query_as("SELECT pacing_key, cooldown_until, cooldown_level FROM licence_pacing ORDER BY pacing_key")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            pacing,
            vec![
                ("amzn1.account.X".into(), Some("2026-11-27T10:00:00.000Z".into()), 2),
                ("chirp:7".into(), None, 0),
            ]
        );
        let requests: Vec<String> = sqlx::query_scalar("SELECT pacing_key FROM licence_requests ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(requests, vec!["amzn1.account.X", "amzn1.account.X"]);
    }
}
