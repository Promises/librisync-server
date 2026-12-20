//! PDF supplements end to end, with the scripted executor: saved with a download from
//! the same licence, recorded per book, and back-filled for books already downloaded.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use rust_core::pipeline::{FailureKind, SupplementOutcome};
use rust_core::providers::{DownloadPart, DownloadPlan};

use super::dispatch::dispatch_once;
use super::*;
use crate::executor::{PlanFailure, PlanFailureKind};
use crate::state::AppState;
use crate::test_support::{add_account, add_book, supplement_plan, test_app_with, FakeExecutor};

async fn settle(app: &AppState) {
    dispatch_once(app).await.unwrap();
    for _ in 0..200 {
        if app.queue.running_count() == 0 {
            return;
        }
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
    panic!("workers did not finish");
}

fn set_pdfs(app: &AppState, download: bool, backfill: bool) {
    let mut s = app.settings();
    s.media.download_supplements = download;
    s.backfill.supplements = backfill;
    app.set_settings(s);
}

/// The library listing names a PDF for `book`.
async fn give_pdf(app: &AppState, book: &str) {
    sqlx::query("UPDATE core.Books SET pdf_url = 'https://www.audible.com/companion-file/x' WHERE audible_product_id = ?")
        .bind(book)
        .execute(&app.db)
        .await
        .unwrap();
}

/// Record `book` as downloaded into a folder that exists.
async fn downloaded(app: &AppState, account: &str, book: &str) -> std::path::PathBuf {
    let rel = format!("Ann Author/{book}");
    let dir = app.cfg.library_dir.join(&rel);
    std::fs::create_dir_all(&dir).unwrap();
    sqlx::query(
        "INSERT INTO downloads (book_id, account_id, provider, output_path, format, downloaded_at)
         VALUES (?, ?, 'audible', ?, 'm4b', ?)",
    )
    .bind(book)
    .bind(account)
    .bind(&rel)
    .bind(crate::time::now_str())
    .execute(&app.db)
    .await
    .unwrap();
    dir
}

async fn pdf_row(app: &AppState, book: &str) -> (Option<String>, i64, Option<String>) {
    sqlx::query_as("SELECT pdf_status, pdf_attempts, pdf_error FROM downloads WHERE book_id = ?")
        .bind(book)
        .fetch_one(&app.db)
        .await
        .unwrap()
}

async fn last_row(app: &AppState, book: &str) -> Option<QueueRow> {
    sqlx::query_as::<_, QueueRow>(&format!("SELECT {COLUMNS} FROM queue WHERE book_id = ? ORDER BY id DESC LIMIT 1"))
        .bind(book)
        .fetch_optional(&app.db)
        .await
        .unwrap()
}

async fn licence_requests(app: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM licence_requests").fetch_one(&app.db).await.unwrap()
}

async fn events(app: &AppState, event: &str) -> Vec<crate::history::HistoryItem> {
    crate::history::list(&app.db, &[event.to_string()], None, None, 1, 100).await.unwrap().1
}

async fn with_baseline(app: &AppState) {
    sqlx::query("UPDATE account_state SET baseline_at = ?").bind(crate::time::now_str()).execute(&app.db).await.unwrap();
}

/// With PDFs on, a download of a book whose listing names a PDF asks the pipeline for it
/// (one licence: the plan's), and the result is recorded with the download. Off, or for
/// a book without one, nothing is asked.
#[tokio::test]
async fn a_download_saves_its_pdf_from_the_same_licence_when_pdfs_are_on() {
    let exec = Arc::new(FakeExecutor::default());
    exec.plans.lock().unwrap().extend([Ok(supplement_plan()), Ok(supplement_plan()), Ok(supplement_plan())]);
    let (app, _dir) = test_app_with(exec.clone()).await;
    add_account(&app, "amzn:us", "audible").await;
    for b in ["BPDF", "BNOPDF", "BOFF"] {
        add_book(&app, "amzn:us", "audible", b, b).await;
    }
    give_pdf(&app, "BPDF").await;
    give_pdf(&app, "BOFF").await;

    set_pdfs(&app, true, false);
    for b in ["BPDF", "BNOPDF"] {
        enqueue(&app, b, Priority::Manual, false).await.unwrap();
        settle(&app).await;
    }
    set_pdfs(&app, false, false);
    enqueue(&app, "BOFF", Priority::Manual, false).await.unwrap();
    settle(&app).await;

    let asked: Vec<bool> = exec.run_supplement.lock().unwrap().iter().map(|o| o.fetch).collect();
    assert_eq!(asked, vec![true, false, false]);
    assert!(exec.run_supplement.lock().unwrap().iter().all(|o| !o.overwrite), "a PDF already there is kept");
    assert_eq!(licence_requests(&app).await, 3, "one licence per book, the PDF included");
    assert_eq!(pdf_row(&app, "BPDF").await, (Some("saved".into()), 0, None));
    assert_eq!(pdf_row(&app, "BNOPDF").await.0, None);
    assert_eq!(pdf_row(&app, "BOFF").await.0, None);
    let book = crate::books::get(&app.db, "BPDF", false).await.unwrap().unwrap();
    assert_eq!((book.status.as_str(), book.pdf_status.as_deref()), ("downloaded", Some("saved")));
    let imported = events(&app, "download").await;
    let bpdf = imported.iter().find(|e| e.book_id.as_deref() == Some("BPDF")).unwrap();
    assert_eq!(bpdf.data.as_ref().unwrap()["pdf"], "saved");
}

/// A licence without a PDF link is Audible saying there is none ('none', never asked
/// again); a failed fetch fails only the PDF; the AAX fallback (no licence) says nothing.
#[tokio::test]
async fn what_becomes_of_the_pdf_is_recorded_and_never_fails_the_book() {
    let exec = Arc::new(FakeExecutor::default());
    let aax = DownloadPlan {
        parts: vec![DownloadPart::Aax {
            url: "https://x/a.aax".into(),
            headers: Default::default(),
            activation_bytes: "01020304".into(),
            filename: "a.aax".into(),
        }],
        ..DownloadPlan::default()
    };
    exec.plans.lock().unwrap().extend([Ok(DownloadPlan::default()), Ok(supplement_plan()), Ok(aax)]);
    exec.supplements.lock().unwrap().extend([
        SupplementOutcome::NotOffered,
        SupplementOutcome::Failed { kind: FailureKind::Network, message: "the PDF supplement download stalled".into() },
        SupplementOutcome::NoLicence,
    ]);
    let (app, _dir) = test_app_with(exec.clone()).await;
    add_account(&app, "amzn:us", "audible").await;
    set_pdfs(&app, true, false);
    for b in ["BNONE", "BFAIL", "BAAX"] {
        add_book(&app, "amzn:us", "audible", b, b).await;
        give_pdf(&app, b).await;
        enqueue(&app, b, Priority::Manual, false).await.unwrap();
        settle(&app).await;
        assert_eq!(last_row(&app, b).await.unwrap().state(), QueueState::Completed, "{b}");
    }
    assert_eq!(pdf_row(&app, "BNONE").await, (Some("none".into()), 0, None));
    assert_eq!(
        pdf_row(&app, "BFAIL").await,
        (Some("failed".into()), 1, Some("the PDF supplement download stalled".into()))
    );
    assert_eq!(pdf_row(&app, "BAAX").await.0, None, "the AAX fallback can't tell");
}

/// Back-fill (Libation 870b596d): once an Audible account has no books left, its one
/// back-fill slot fetches a missing PDF through a supplement-only plan (one licence
/// request, paced like any other), into the folder the book was saved to.
#[tokio::test]
async fn backfill_fetches_missing_pdfs_one_at_a_time_after_the_books() {
    let exec = Arc::new(FakeExecutor::default());
    exec.plans.lock().unwrap().extend([Ok(DownloadPlan::default()), Ok(supplement_plan())]);
    let (app, _dir) = test_app_with(exec.clone()).await;
    add_account(&app, "amzn:us", "audible").await;
    for b in ["BWANTED", "BOLD1", "BOLD2", "BPLAIN"] {
        add_book(&app, "amzn:us", "audible", b, b).await;
    }
    for b in ["BOLD1", "BOLD2"] {
        give_pdf(&app, b).await;
    }
    let folder = downloaded(&app, "amzn:us", "BOLD1").await;
    downloaded(&app, "amzn:us", "BOLD2").await;
    downloaded(&app, "amzn:us", "BPLAIN").await;
    with_baseline(&app).await;

    // Off by default: nothing.
    set_pdfs(&app, true, false);
    crate::backfill::run_once(&app).await;
    let pending = list_pending(&app.db).await.unwrap();
    assert_eq!(pending.iter().map(|r| (r.book_id.as_str(), r.kind())).collect::<Vec<_>>(), vec![("BWANTED", ItemKind::Book)]);

    // On: the book first, then PDFs.
    set_pdfs(&app, true, true);
    settle(&app).await;
    crate::backfill::run_once(&app).await;
    let pending = list_pending(&app.db).await.unwrap();
    assert_eq!(pending.len(), 1, "one back-fill item per Audible account");
    let pdf_item = &pending[0];
    assert_eq!((pdf_item.kind(), pdf_item.priority()), (ItemKind::Supplement, Priority::Backfill));
    assert_eq!(to_item(pdf_item, &app.queue).kind, ItemKind::Supplement);
    let first = pdf_item.book_id.clone();
    let second = if first == "BOLD1" { "BOLD2" } else { "BOLD1" };
    assert!(["BOLD1", "BOLD2"].contains(&first.as_str()), "{first}");

    // Back-fill spacing applies to it like to a book.
    sqlx::query("UPDATE licence_pacing SET next_licence_at = NULL").execute(&app.db).await.unwrap();
    settle(&app).await;
    assert_eq!(licence_requests(&app).await, 2, "the book's licence, then the PDF's");
    let options = exec.plan_options.lock().unwrap().clone();
    assert_eq!(options[1], serde_json::json!({ "supplement_only": true }));
    assert_eq!(*exec.supplement_calls.lock().unwrap(), vec![app.cfg.library_dir.join(format!("Ann Author/{first}"))]);
    assert_eq!(pdf_row(&app, &first).await.0.as_deref(), Some("saved"));
    assert_eq!(last_row(&app, &first).await.unwrap().state(), QueueState::Completed);
    let saved = events(&app, "supplement").await;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].data.as_ref().unwrap()["status"], "saved");

    // The next one waits for the spacing a licence request set.
    crate::backfill::run_once(&app).await;
    let next = last_row(&app, second).await.unwrap();
    assert_eq!(next.kind(), ItemKind::Supplement);
    dispatch_once(&app).await.unwrap();
    let next = last_row(&app, second).await.unwrap();
    assert_eq!(next.state(), QueueState::Waiting, "{:?}", next.waiting_reason);
    assert!(folder.is_dir());
}

#[tokio::test]
async fn backfill_leaves_pdfs_audible_has_none_of_refused_titles_and_recent_failures_alone() {
    let (app, _dir) = test_app_with(Arc::new(FakeExecutor::default())).await;
    add_account(&app, "amzn:us", "audible").await;
    set_pdfs(&app, true, true);
    for b in ["BNONE", "BREFUSED", "BRECENT", "BGIVENUP", "BRETRY"] {
        add_book(&app, "amzn:us", "audible", b, b).await;
        give_pdf(&app, b).await;
        downloaded(&app, "amzn:us", b).await;
    }
    let long_ago = crate::time::fmt(crate::time::now() - chrono::Duration::days(2));
    let set = |b: &'static str, status: &'static str, attempts: i64, at: String| {
        let app = app.clone();
        async move {
            sqlx::query("UPDATE downloads SET pdf_status = ?, pdf_attempts = ?, pdf_checked_at = ? WHERE book_id = ?")
                .bind(status)
                .bind(attempts)
                .bind(at)
                .bind(b)
                .execute(&app.db)
                .await
                .unwrap();
        }
    };
    set("BNONE", "none", 0, long_ago.clone()).await;
    set("BRECENT", "failed", 1, crate::time::now_str()).await;
    set("BGIVENUP", "failed", crate::backfill::MAX_PDF_ATTEMPTS, long_ago.clone()).await;
    set("BRETRY", "failed", 1, long_ago).await;
    with_baseline(&app).await;
    // Audible refused this title: its PDF is not asked for either (Libation 8fd3b918).
    sqlx::query("INSERT INTO title_backoff (book_id, account_id, level, until) VALUES ('BREFUSED', 'amzn:us', 1, ?)")
        .bind(crate::time::fmt(crate::time::now() + chrono::Duration::days(1)))
        .execute(&app.db)
        .await
        .unwrap();
    assert!(matches!(enqueue_supplement(&app, "BREFUSED", "amzn:us").await, Err(EnqueueError::Backoff(_))));

    let missing = crate::backfill::missing_supplements(&app.db, "amzn:us", false, 10).await.unwrap();
    assert_eq!(missing, vec!["BRETRY".to_string()]);
    let summary = crate::backfill::supplement_summary(&app).await.unwrap();
    assert_eq!(
        summary,
        crate::backfill::SupplementSummary { with_pdf: 5, saved: 0, none: 1, failed: 3, missing: 1 }
    );
}

/// A refusal of a PDF-only licence is a refusal like any other: the title backs off.
#[tokio::test]
async fn a_refused_pdf_licence_backs_the_title_off() {
    let exec = Arc::new(FakeExecutor::default());
    exec.plans
        .lock()
        .unwrap()
        .push_back(Err(PlanFailure { kind: PlanFailureKind::Denied, message: "RequesterEligibility".into() }));
    let (app, _dir) = test_app_with(exec.clone()).await;
    add_account(&app, "amzn:us", "audible").await;
    add_book(&app, "amzn:us", "audible", "B1", "B1").await;
    give_pdf(&app, "B1").await;
    downloaded(&app, "amzn:us", "B1").await;
    set_pdfs(&app, true, true);

    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    settle(&app).await;
    assert!(last_row(&app, "B1").await.is_none(), "the item left the queue");
    let backoff: Option<String> =
        sqlx::query_scalar("SELECT until FROM title_backoff WHERE book_id = 'B1'").fetch_optional(&app.db).await.unwrap();
    assert!(backoff.is_some());
    assert!(exec.supplement_calls.lock().unwrap().is_empty());
    assert_eq!(pdf_row(&app, "B1").await.0, None, "nothing learned about the PDF");
}

/// A PDF-only item whose book folder is gone fails without spending a licence; one for
/// a book that isn't a downloaded Audible title with a PDF isn't queued at all.
#[tokio::test]
async fn a_pdf_item_needs_its_book_folder_and_a_pdf() {
    let exec = Arc::new(FakeExecutor::default());
    let (app, _dir) = test_app_with(exec.clone()).await;
    add_account(&app, "amzn:us", "audible").await;
    add_account(&app, "chirp:1", "chirp").await;
    add_book(&app, "amzn:us", "audible", "B1", "B1").await;
    add_book(&app, "amzn:us", "audible", "B2", "B2").await;
    add_book(&app, "chirp:1", "chirp", "c1", "c1").await;
    give_pdf(&app, "B1").await;
    set_pdfs(&app, true, true);
    assert!(matches!(enqueue_supplement(&app, "B1", "amzn:us").await, Err(EnqueueError::NoSupplement)), "not downloaded");
    assert!(matches!(enqueue_supplement(&app, "B2", "amzn:us").await, Err(EnqueueError::NoSupplement)), "no PDF");
    assert!(matches!(enqueue_supplement(&app, "c1", "chirp:1").await, Err(EnqueueError::NoSupplement)), "not Audible");

    let folder = downloaded(&app, "amzn:us", "B1").await;
    std::fs::remove_dir_all(&folder).unwrap();
    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    settle(&app).await;
    assert!(exec.plan_calls.lock().unwrap().is_empty(), "no licence spent");
    assert_eq!(licence_requests(&app).await, 0);
    let (status, attempts, error) = pdf_row(&app, "B1").await;
    assert_eq!((status.as_deref(), attempts), (Some("failed"), 1));
    assert!(error.unwrap().contains("not in the library"));
    assert!(last_row(&app, "B1").await.is_none());
}

/// Asking for the book while only its PDF is queued turns the row into the book's.
#[tokio::test]
async fn a_book_asked_for_while_its_pdf_is_queued_takes_the_row_over() {
    let (app, _dir) = test_app_with(Arc::new(FakeExecutor::default())).await;
    add_account(&app, "amzn:us", "audible").await;
    add_book(&app, "amzn:us", "audible", "B1", "B1").await;
    give_pdf(&app, "B1").await;
    downloaded(&app, "amzn:us", "B1").await;
    set_pdfs(&app, true, true);
    let pdf = enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    assert!(matches!(enqueue_supplement(&app, "B1", "amzn:us").await, Err(EnqueueError::Busy)));

    let book = enqueue(&app, "B1", Priority::Manual, false).await.unwrap();
    assert_eq!((book.id, book.kind(), book.priority()), (pdf.id, ItemKind::Book, Priority::Manual));
}

// ---------------------------------------------------------------- review fixes

async fn api(app: &AppState, method: &str, uri: &str, body: Option<serde_json::Value>) -> (u16, serde_json::Value) {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let b = Request::builder().method(method).uri(uri).header("x-api-key", app.api_key());
    let req = match body {
        Some(j) => b.header("content-type", "application/json").body(Body::from(j.to_string())).unwrap(),
        None => b.header("content-length", "0").body(Body::empty()).unwrap(),
    };
    let resp = crate::api::router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

/// One Audible account, one downloaded book `B1` whose listing names a PDF, PDFs on.
async fn one_downloaded_pdf_book(exec: Arc<FakeExecutor>) -> (AppState, tempfile::TempDir, std::path::PathBuf) {
    let (app, dir) = test_app_with(exec).await;
    add_account(&app, "amzn:us", "audible").await;
    add_book(&app, "amzn:us", "audible", "B1", "B1").await;
    give_pdf(&app, "B1").await;
    let folder = downloaded(&app, "amzn:us", "B1").await;
    set_pdfs(&app, true, true);
    (app, dir, folder)
}

/// A PDF-only item's plan failing for any reason other than a throttle, a refusal or an
/// expired sign-in is a failed PDF (one attempt, the row gone), never the book ladder:
/// no `downloadFailed`, no `failed` row, no retry wait.
#[tokio::test]
async fn a_pdf_item_whose_licence_errors_is_a_failed_pdf_not_a_failed_download() {
    for kind in [PlanFailureKind::Other, PlanFailureKind::Unavailable] {
        let exec = Arc::new(FakeExecutor::default());
        exec.plans.lock().unwrap().push_back(Err(PlanFailure { kind, message: "HTTP 503 from licenserequest".into() }));
        let (app, _dir, _) = one_downloaded_pdf_book(exec.clone()).await;
        enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
        settle(&app).await;

        assert!(last_row(&app, "B1").await.is_none(), "{kind:?}: the item left the queue");
        let (status, attempts, error) = pdf_row(&app, "B1").await;
        assert_eq!((status.as_deref(), attempts), (Some("failed"), 1), "{kind:?}");
        assert!(error.unwrap().contains("503"), "{kind:?}");
        assert!(events(&app, "downloadFailed").await.is_empty(), "{kind:?}");
        assert_eq!(events(&app, "supplement").await.len(), 1, "{kind:?}");
        assert_eq!(licence_requests(&app).await, 1, "{kind:?}: one licence per attempt");
    }
}

/// A body that isn't a PDF won't become one: back-fill doesn't ask again.
#[tokio::test]
async fn a_supplement_that_is_not_a_pdf_is_not_retried() {
    let exec = Arc::new(FakeExecutor::default());
    exec.plans.lock().unwrap().push_back(Ok(supplement_plan()));
    exec.supplements.lock().unwrap().push_back(SupplementOutcome::Failed {
        kind: FailureKind::NotPdf,
        message: "the store returned a ZIP archive instead of the PDF supplement".into(),
    });
    let (app, _dir, _) = one_downloaded_pdf_book(exec.clone()).await;
    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    settle(&app).await;
    let (status, attempts, _) = pdf_row(&app, "B1").await;
    assert_eq!((status.as_deref(), attempts), (Some("failed"), crate::backfill::MAX_PDF_ATTEMPTS));

    // Even long after, it is not a candidate.
    let long_ago = crate::time::fmt(crate::time::now() - chrono::Duration::days(30));
    sqlx::query("UPDATE downloads SET pdf_checked_at = ?").bind(long_ago).execute(&app.db).await.unwrap();
    assert!(crate::backfill::missing_supplements(&app.db, "amzn:us", false, 10).await.unwrap().is_empty());
}

/// A book download over a PDF fetch: in every state the fetch hasn't started, the row
/// becomes the book's (kind and priority together); while it is under way, `Busy`.
#[tokio::test]
async fn a_book_download_takes_over_a_pdf_row_in_every_state_or_waits_for_a_running_one() {
    let (app, _dir, _) = one_downloaded_pdf_book(Arc::new(FakeExecutor::default())).await;
    let pdf = enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    for state in ["waiting", "failed"] {
        sqlx::query("UPDATE queue SET kind = 'supplement', priority = ?, state = ?, error = 'x', attempts = 2 WHERE id = ?")
            .bind(Priority::Backfill.as_i64())
            .bind(state)
            .bind(pdf.id)
            .execute(&app.db)
            .await
            .unwrap();
        let book = enqueue(&app, "B1", Priority::Manual, false).await.unwrap();
        assert_eq!(
            (book.id, book.kind(), book.priority(), book.state(), book.attempts, book.error.clone()),
            (pdf.id, ItemKind::Book, Priority::Manual, QueueState::Queued, 0, None),
            "{state}"
        );
    }
    for state in ["planning", "running"] {
        sqlx::query("UPDATE queue SET kind = 'supplement', priority = ?, state = ? WHERE id = ?")
            .bind(Priority::Backfill.as_i64())
            .bind(state)
            .bind(pdf.id)
            .execute(&app.db)
            .await
            .unwrap();
        assert!(matches!(enqueue(&app, "B1", Priority::Manual, false).await, Err(EnqueueError::Busy)), "{state}");
        let row = last_row(&app, "B1").await.unwrap();
        assert_eq!((row.kind(), row.state().as_str()), (ItemKind::Supplement, state), "left alone");
    }
    let (code, body) = api(&app, "POST", "/api/v1/books/B1/download", None).await;
    assert_eq!(code, 409, "{body}");
    assert!(body["message"].as_str().unwrap().contains("PDF is being fetched"), "{body}");
}

/// The PDF item goes under the account whose back-fill asks for it, never another owner
/// (which may have opted out), and one account's slot holds one item.
#[tokio::test]
async fn pdf_backfill_queues_under_the_backfilling_account_only() {
    let exec = Arc::new(FakeExecutor::default());
    let (app, _dir) = test_app_with(exec.clone()).await;
    // "amzn:au" sorts first, so `pick_owner` would have chosen it.
    add_account(&app, "amzn:au", "audible").await;
    add_account(&app, "amzn:us", "audible").await;
    for acct in ["amzn:au", "amzn:us"] {
        add_book(&app, acct, "audible", "B1", "B1").await;
        add_book(&app, acct, "audible", "B2", "B2").await;
    }
    for b in ["B1", "B2"] {
        give_pdf(&app, b).await;
        downloaded(&app, "amzn:us", b).await;
    }
    with_baseline(&app).await;
    set_pdfs(&app, true, true);
    sqlx::query("UPDATE account_state SET backfill = 0 WHERE account_id = 'amzn:au'").execute(&app.db).await.unwrap();
    assert!(matches!(enqueue_supplement(&app, "B1", "amzn:au").await, Err(EnqueueError::NoAccount)), "opted out");

    crate::backfill::run_once(&app).await;
    crate::backfill::run_once(&app).await;
    let pending = list_pending(&app.db).await.unwrap();
    assert_eq!(pending.len(), 1, "one PDF item per back-filling account: {pending:?}");
    assert_eq!((pending[0].kind(), pending[0].account_id.as_str()), (ItemKind::Supplement, "amzn:us"));
}

/// Turning PDFs off takes queued PDF items out; one that slipped through is dropped by
/// the worker before its licence request.
#[tokio::test]
async fn turning_pdfs_off_drops_queued_pdf_items_and_spends_no_licence() {
    let exec = Arc::new(FakeExecutor::default());
    let (app, _dir, _) = one_downloaded_pdf_book(exec.clone()).await;

    // Through the settings API.
    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    let (code, mut settings) = api(&app, "GET", "/api/v1/settings", None).await;
    assert_eq!(code, 200);
    settings["backfill"]["supplements"] = false.into();
    let (code, body) = api(&app, "PUT", "/api/v1/settings", Some(settings.clone())).await;
    assert_eq!(code, 200, "{body}");
    assert!(last_row(&app, "B1").await.is_none(), "the queued PDF item is gone");
    assert!(matches!(enqueue_supplement(&app, "B1", "amzn:us").await, Err(EnqueueError::SupplementsOff)));

    // Queued while on, settings changed behind the queue's back: the worker re-checks.
    set_pdfs(&app, true, true);
    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    set_pdfs(&app, false, true);
    settle(&app).await;
    assert!(exec.plan_calls.lock().unwrap().is_empty(), "no licence spent");
    assert_eq!(licence_requests(&app).await, 0);
    assert!(last_row(&app, "B1").await.is_none());
    assert_eq!(pdf_row(&app, "B1").await.0, None, "nothing learned, nothing recorded");
}

/// A re-download starts the PDF record afresh: a stale 'saved' or 'none' doesn't stick.
#[tokio::test]
async fn a_redownload_resets_the_pdf_record() {
    let exec = Arc::new(FakeExecutor::default());
    let (app, _dir, _) = one_downloaded_pdf_book(exec.clone()).await;
    sqlx::query("UPDATE downloads SET pdf_status = 'saved', pdf_attempts = 2, pdf_error = 'old'")
        .execute(&app.db)
        .await
        .unwrap();
    set_pdfs(&app, false, false);
    enqueue(&app, "B1", Priority::Manual, false).await.unwrap();
    settle(&app).await;
    assert_eq!(last_row(&app, "B1").await.unwrap().state(), QueueState::Completed);
    assert_eq!(pdf_row(&app, "B1").await, (None, 0, None));
}

/// The PDF is named after the audio actually on disk (a title renamed since keeps its
/// old file name), and a PDF already there is recorded without a licence request (and
/// without an Audiobookshelf rescan or a default notification).
#[tokio::test]
async fn a_pdf_item_uses_the_stem_on_disk_and_needs_no_licence_when_the_pdf_is_there() {
    let exec = Arc::new(FakeExecutor::default());
    exec.plans.lock().unwrap().push_back(Ok(supplement_plan()));
    let (app, _dir, folder) = one_downloaded_pdf_book(exec.clone()).await;
    std::fs::write(folder.join("Old Title.m4b"), b"audio").unwrap();
    std::fs::write(folder.join("cover.jpg"), b"jpg").unwrap();

    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    settle(&app).await;
    assert_eq!(licence_requests(&app).await, 1);
    assert_eq!(*exec.supplement_stems.lock().unwrap(), vec!["Old Title".to_string()], "not the title's stem (B1)");
    assert_eq!(pdf_row(&app, "B1").await.0.as_deref(), Some("saved"));
    let saved = events(&app, "supplement").await;
    assert_eq!(saved[0].data.as_ref().unwrap()["keptExisting"], false);

    // The PDF is there now (the fake doesn't write one; the core would have). A queued
    // item finds it before its licence request.
    std::fs::write(folder.join("Old Title.pdf"), b"%PDF-1.7\n%%EOF\n").unwrap();
    let forget = || async {
        sqlx::query("UPDATE downloads SET pdf_status = NULL").execute(&app.db).await.unwrap();
        sqlx::query("UPDATE licence_pacing SET next_licence_at = NULL").execute(&app.db).await.unwrap();
    };
    forget().await;
    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    settle(&app).await;
    assert_eq!(licence_requests(&app).await, 1, "no second licence");
    assert_eq!(exec.plan_calls.lock().unwrap().len(), 1);
    assert_eq!(pdf_row(&app, "B1").await.0.as_deref(), Some("saved"));
    assert_eq!(last_row(&app, "B1").await.unwrap().state(), QueueState::Completed);
    let kept = events(&app, "supplement").await;
    assert_eq!(kept.len(), 2);
    let newest = kept.iter().find(|e| e.data.as_ref().unwrap()["keptExisting"] == true).expect("a kept event");
    assert!(newest.message.contains("already in its folder"), "{}", newest.message);

    // Back-fill doesn't even queue it.
    forget().await;
    with_baseline(&app).await;
    crate::backfill::run_once(&app).await;
    assert!(list_pending(&app.db).await.unwrap().is_empty());
    assert_eq!(pdf_row(&app, "B1").await.0.as_deref(), Some("saved"));
    assert_eq!(licence_requests(&app).await, 1);
}

#[tokio::test]
async fn the_stem_on_disk_is_the_one_pdf_or_the_one_single_file_book() {
    use super::worker::stem_on_disk;
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    assert_eq!(stem_on_disk(d).await, None);
    std::fs::write(d.join("01 - Opening.mp3"), b"").unwrap();
    std::fs::write(d.join("02 - One.mp3"), b"").unwrap();
    std::fs::write(d.join(".librisync-tmp.x.Book.pdf"), b"").unwrap();
    assert_eq!(stem_on_disk(d).await, None, "MP3 per chapter names no stem");
    std::fs::write(d.join("Saga 2 - The Book.m4b"), b"").unwrap();
    assert_eq!(stem_on_disk(d).await.as_deref(), Some("Saga 2 - The Book"));
    std::fs::write(d.join("Companion.pdf"), b"%PDF").unwrap();
    assert_eq!(stem_on_disk(d).await.as_deref(), Some("Companion"), "an existing PDF's name wins");
}

/// The system status counts book downloads and PDF fetches apart; `/supplements` only
/// counts what back-fill would fetch (accounts it serves).
#[tokio::test]
async fn pdf_items_are_counted_apart_and_only_for_accounts_backfill_serves() {
    let (app, _dir, _) = one_downloaded_pdf_book(Arc::new(FakeExecutor::default())).await;
    with_baseline(&app).await;
    let (_, summary) = api(&app, "GET", "/api/v1/supplements", None).await;
    assert_eq!(summary["missing"], 1, "{summary}");
    enqueue_supplement(&app, "B1", "amzn:us").await.unwrap();
    let (code, status) = api(&app, "GET", "/api/v1/system/status", None).await;
    assert_eq!(code, 200, "{status}");
    assert_eq!((status["queued"].as_i64(), status["queuedSupplements"].as_i64()), (Some(0), Some(1)), "{status}");

    sqlx::query("DELETE FROM queue").execute(&app.db).await.unwrap();
    for off in ["enabled = 0", "backfill = 0", "auth_status = 'expired'", "baseline_at = NULL"] {
        sqlx::query(&format!("UPDATE account_state SET {off}")).execute(&app.db).await.unwrap();
        let (_, summary) = api(&app, "GET", "/api/v1/supplements", None).await;
        assert_eq!(summary["missing"], 0, "{off}: {summary}");
        sqlx::query("UPDATE account_state SET enabled = 1, backfill = 1, auth_status = 'ok'").execute(&app.db).await.unwrap();
        with_baseline(&app).await;
    }
}
