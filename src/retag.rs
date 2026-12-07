//! Keep downloaded books' identity tags current (System → Tasks → Update tags).
//!
//! Books downloaded before the identity tags (`rust_core::tags`) existed, or before a
//! newer tag format, are brought up to date in place by `pipeline::retag_book`: the
//! `metadata.opf` is rewritten, and only the tags of the audio files change (M4B: a
//! crash-safe `moov` rewrite; MP3: a stream-copy remux swapped in atomically). Files
//! already current are only read, so the task is cheap once a library is done; it also
//! picks up each new download once, which costs a read.

use rust_core::pipeline::{retag_book, MediaTools};
use rust_core::tags::TAG_FORMAT_VERSION;

use crate::books;
use crate::files;
use crate::state::App;

/// One pass over every download whose files haven't been checked against the current
/// tag format. A book with a download in the queue is left for the next run (the download
/// writes its folder), as is a book whose folder is gone or whose files couldn't all be
/// updated: it keeps its old version and is tried again. One book's error doesn't stop
/// the others.
pub async fn run_once(app: &App) -> anyhow::Result<()> {
    if !app.settings().media.update_existing_tags {
        tracing::debug!("Update tags: turned off in Settings → Media");
        return Ok(());
    }
    let version = TAG_FORMAT_VERSION as i64;
    let due: Vec<(String, String)> = sqlx::query_as(
        "SELECT book_id, downloaded_at FROM downloads WHERE tags_version < ? ORDER BY downloaded_at",
    )
    .bind(version)
    .fetch_all(&app.db)
    .await?;
    if due.is_empty() {
        return Ok(());
    }
    let tools = MediaTools { ffmpeg: app.cfg.ffmpeg.clone(), ffprobe: app.cfg.ffprobe.clone() };
    let (mut books_done, mut files_updated, mut left) = (0usize, 0usize, 0usize);

    for (book_id, downloaded_at) in &due {
        // Turned off mid-run: stop between books.
        let settings = app.settings();
        if !settings.media.update_existing_tags {
            break;
        }
        match retag_one(app, &tools, book_id, downloaded_at, version, settings.media.write_sidecars).await {
            Ok(Some(updated)) => {
                books_done += 1;
                files_updated += updated;
            }
            Ok(None) => left += 1,
            Err(e) => {
                left += 1;
                tracing::warn!("Tags of {book_id} not updated: {e:#}");
            }
        }
    }
    tracing::info!(
        "Update tags: {books_done} of {} book(s) checked, {files_updated} file(s) updated, {left} left for the next run",
        due.len()
    );
    Ok(())
}

/// Retag one book. `Ok(Some(files updated))` when it is done, `Ok(None)` when it is left
/// for the next run.
async fn retag_one(
    app: &App,
    tools: &MediaTools,
    book_id: &str,
    downloaded_at: &str,
    version: i64,
    write_sidecars: bool,
) -> anyhow::Result<Option<usize>> {
    if crate::queue::slot_for_book(&app.db, book_id).await?.is_some() {
        return Ok(None);
    }
    let Some(folder) = files::book_folder(app, book_id).await.map_err(|e| anyhow::anyhow!("{}", e.message))? else {
        return Ok(None);
    };
    let Some((meta, _)) = books::meta(&app.db, book_id).await? else { return Ok(None) };
    let report = retag_book(tools, &folder.dir, &meta, write_sidecars).await;
    if !report.failed.is_empty() {
        tracing::warn!("Tags of {book_id} not fully updated: {}", report.failed.join("; "));
        return Ok(None);
    }
    // Only if the download is still the one that was checked: a download that finished
    // meanwhile reset the version and must be checked again.
    sqlx::query("UPDATE downloads SET tags_version = ? WHERE book_id = ? AND downloaded_at = ?")
        .bind(version)
        .bind(book_id)
        .bind(downloaded_at)
        .execute(&app.db)
        .await?;
    Ok(Some(report.updated))
}

#[cfg(test)]
mod tests {
    use crate::test_support::{add_account, add_book, test_app};

    /// A real M4B in the library, as an older version left it (no identity tags).
    fn old_book(path: &std::path::Path) -> bool {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:a", "aac", "-f", "ipod"])
            .arg(path)
            .status()
            .is_ok_and(|s| s.success())
    }

    #[tokio::test]
    async fn nothing_is_rewritten_when_the_setting_is_off() {
        let (app, dir) = test_app().await;
        let mut settings = app.settings();
        settings.media.update_existing_tags = false;
        app.set_settings(settings);
        add_account(&app, "chirp:1", "chirp").await;
        add_book(&app, "chirp:1", "chirp", "chirp_42", "The Book").await;
        let file = dir.path().join("library/Ann Author/The Book/The Book.m4b");
        if !old_book(&file) {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        let before = std::fs::read(&file).unwrap();
        sqlx::query(
            "INSERT INTO downloads (book_id, account_id, provider, output_path, format, downloaded_at)
             VALUES ('chirp_42', 'chirp:1', 'chirp', 'Ann Author/The Book', 'm4b', '2026-11-30T00:00:00.000Z')",
        )
        .execute(&app.db)
        .await
        .unwrap();

        super::run_once(&app).await.unwrap();

        assert_eq!(std::fs::read(&file).unwrap(), before, "file untouched");
        assert!(!dir.path().join("library/Ann Author/The Book/metadata.opf").exists());
    }

    #[tokio::test]
    async fn a_book_with_a_download_in_the_queue_is_left_for_the_next_run() {
        let (app, dir) = test_app().await;
        add_account(&app, "chirp:1", "chirp").await;
        add_book(&app, "chirp:1", "chirp", "chirp_42", "The Book").await;
        let file = dir.path().join("library/Ann Author/The Book/The Book.m4b");
        if !old_book(&file) {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        let before = std::fs::read(&file).unwrap();
        sqlx::query(
            "INSERT INTO downloads (book_id, account_id, provider, output_path, format, downloaded_at)
             VALUES ('chirp_42', 'chirp:1', 'chirp', 'Ann Author/The Book', 'm4b', '2026-11-30T00:00:00.000Z')",
        )
        .execute(&app.db)
        .await
        .unwrap();
        crate::queue::enqueue(&app, "chirp_42", crate::queue::Priority::Manual, true).await.unwrap();

        super::run_once(&app).await.unwrap();

        assert_eq!(std::fs::read(&file).unwrap(), before, "untouched while a download is queued");
        let version: i64 = sqlx::query_scalar("SELECT tags_version FROM downloads WHERE book_id = 'chirp_42'")
            .fetch_one(&app.db)
            .await
            .unwrap();
        assert_eq!(version, 0, "left for the next run");
    }

    #[tokio::test]
    async fn old_downloads_get_the_current_tags_once() {
        let (app, dir) = test_app().await;
        add_account(&app, "chirp:1", "chirp").await;
        add_book(&app, "chirp:1", "chirp", "chirp_42", "The Book").await;
        let file = dir.path().join("library/Ann Author/The Book/The Book.m4b");
        if !old_book(&file) {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        sqlx::query(
            "INSERT INTO downloads (book_id, account_id, provider, output_path, format, downloaded_at)
             VALUES ('chirp_42', 'chirp:1', 'chirp', 'Ann Author/The Book', 'm4b', '2026-11-30T00:00:00.000Z')",
        )
        .execute(&app.db)
        .await
        .unwrap();

        super::run_once(&app).await.unwrap();

        let id = rust_core::tags::read_identity(&mut std::fs::File::open(&file).unwrap()).unwrap();
        assert_eq!(id.source.as_deref(), Some("chirp"));
        assert_eq!(id.id.as_deref(), Some("chirp_42"));
        let version: i64 = sqlx::query_scalar("SELECT tags_version FROM downloads WHERE book_id = 'chirp_42'")
            .fetch_one(&app.db)
            .await
            .unwrap();
        assert_eq!(version, rust_core::tags::TAG_FORMAT_VERSION as i64);
        assert!(dir.path().join("library/Ann Author/The Book/metadata.opf").exists(), "sidecar written");

        // Done: the next run has nothing to do and leaves the file alone.
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        super::run_once(&app).await.unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), modified);
    }
}
