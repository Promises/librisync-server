//! Account endpoints: extra Audible marketplaces and renaming.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use super::router;
use crate::state::AppState;
use crate::test_support::{add_account, test_app};

async fn call(app: &AppState, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = Request::builder().method(method).uri(uri).header("x-api-key", app.api_key());
    let req = match body {
        Some(j) => b.header("content-type", "application/json").body(Body::from(j.to_string())).unwrap(),
        None => b.header("content-length", "0").body(Body::empty()).unwrap(),
    };
    let resp = router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn an_account_can_be_renamed_and_goes_back_to_its_sign_in_name() {
    let (app, _dir) = test_app().await;
    add_account(&app, "chirp:1", "chirp").await;
    let uri = "/api/v1/accounts/chirp%3A1";
    let (_, before) = call(&app, "GET", uri, None).await;
    let original = before["name"].clone();

    let (s, view) = call(&app, "PATCH", uri, Some(json!({ "name": "  Audible 2  " }))).await;
    assert_eq!(s, StatusCode::OK, "{view}");
    assert_eq!((&view["name"], &view["signInName"]), (&json!("Audible 2"), &original));
    // Another setting's patch leaves the name alone.
    let (_, view) = call(&app, "PATCH", uri, Some(json!({ "backfill": false }))).await;
    assert_eq!(view["name"], "Audible 2");

    let (s, _) = call(&app, "PATCH", uri, Some(json!({ "name": "x".repeat(61) }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (_, view) = call(&app, "PATCH", uri, Some(json!({ "name": " " }))).await;
    assert_eq!(view["name"], original);
}

#[tokio::test]
async fn extra_marketplaces_are_saved_canonically_and_never_twice() {
    let (app, _dir) = test_app().await;
    add_account(&app, "amzn1.account.X:us", "audible").await;
    // The older way to hold a second store: a second account of the same login.
    add_account(&app, "amzn1.account.X:uk", "audible").await;
    add_account(&app, "chirp:1", "chirp").await;
    let us = "/api/v1/accounts/amzn1.account.X%3Aus/marketplaces";

    let (s, body) = call(&app, "PUT", us, Some(json!({ "marketplaces": ["UK", "de"] }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "conflict");
    assert!(body["message"].as_str().unwrap().contains("amzn1.account.X:uk"), "{body}");

    // Home store, unknown codes and repeats are dropped; codes are stored lowercase.
    let (s, view) = call(&app, "PUT", us, Some(json!({ "marketplaces": ["DE", "us", "zz", "de"] }))).await;
    assert_eq!(s, StatusCode::OK, "{view}");
    assert_eq!(view["additionalMarketplaces"], json!(["de"]));
    let (_, list) = call(&app, "GET", "/api/v1/accounts", None).await;
    let listed = list.as_array().unwrap().iter().find(|a| a["id"] == "amzn1.account.X:us").unwrap();
    assert_eq!(listed["additionalMarketplaces"], json!(["de"]));

    let (s, view) = call(&app, "PUT", us, Some(json!({ "marketplaces": [] }))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(view["additionalMarketplaces"], json!([]));

    let (s, body) = call(&app, "PUT", "/api/v1/accounts/chirp%3A1/marketplaces", Some(json!({ "marketplaces": [] }))).await;
    assert_eq!((s, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_input")));
    let (s, _) = call(&app, "POST", "/api/v1/accounts/chirp%3A1/marketplaces/probe", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(&app, "PUT", "/api/v1/accounts/missing/marketplaces", Some(json!({ "marketplaces": [] }))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn marketplaces_are_not_probed_during_a_licence_cooldown() {
    let (app, _dir) = test_app().await;
    add_account(&app, "amzn:us", "audible").await;
    crate::accounts::ensure_pacing(&app.db, "amzn").await.unwrap();
    sqlx::query("UPDATE licence_pacing SET cooldown_until = ?, cooldown_level = 1 WHERE pacing_key = 'amzn'")
        .bind(crate::time::fmt(crate::time::now() + chrono::Duration::hours(5)))
        .execute(&app.db)
        .await
        .unwrap();
    let (s, body) = call(&app, "POST", "/api/v1/accounts/amzn%3Aus/marketplaces/probe", None).await;
    assert_eq!((s, body["error"].as_str()), (StatusCode::CONFLICT, Some("account_cooldown")), "{body}");
}

/// A probe is a burst of library requests: refused during an "Audible unavailable" hold,
/// alongside the account's sync (or another probe), and within minutes of the last one.
#[tokio::test]
async fn marketplace_probes_are_guarded() {
    let (app, _dir) = test_app().await;
    add_account(&app, "amzn:us", "audible").await;
    let probe = "/api/v1/accounts/amzn%3Aus/marketplaces/probe";

    crate::accounts::ensure_pacing(&app.db, "amzn").await.unwrap();
    sqlx::query("UPDATE licence_pacing SET hold_until = ? WHERE pacing_key = 'amzn'")
        .bind(crate::time::fmt(crate::time::now() + chrono::Duration::minutes(20)))
        .execute(&app.db)
        .await
        .unwrap();
    let (s, body) = call(&app, "POST", probe, None).await;
    assert_eq!((s, body["error"].as_str()), (StatusCode::CONFLICT, Some("account_cooldown")), "{body}");
    sqlx::query("UPDATE licence_pacing SET hold_until = NULL").execute(&app.db).await.unwrap();

    {
        let _syncing = app.syncs.try_start("amzn:us").unwrap();
        let (s, body) = call(&app, "POST", probe, None).await;
        assert_eq!((s, body["error"].as_str()), (StatusCode::CONFLICT, Some("conflict")), "{body}");
    }

    // A probe a moment ago (whatever its outcome).
    app.probes.try_claim("amzn:us", std::time::Instant::now()).unwrap();
    let (s, body) = call(&app, "POST", probe, None).await;
    assert_eq!((s, body["error"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")), "{body}");
    assert!(!app.syncs.is_running("amzn:us"), "a refused probe leaves the sync slot free");
}

#[test]
fn one_probe_per_account_every_few_minutes() {
    let probes = crate::accounts::ProbeTimes::default();
    let t0 = std::time::Instant::now();
    assert!(probes.try_claim("a", t0).is_ok());
    assert!(probes.try_claim("b", t0).is_ok(), "per account");
    let left = probes.try_claim("a", t0 + std::time::Duration::from_secs(60)).unwrap_err();
    assert_eq!(left, crate::accounts::PROBE_INTERVAL - std::time::Duration::from_secs(60));
    assert!(probes.try_claim("a", t0 + crate::accounts::PROBE_INTERVAL).is_ok());
}

/// A sign-in under another spelling resolves to the stored account of the same provider
/// only: another store's account with that spelling is never taken for it.
#[tokio::test]
async fn account_spellings_resolve_within_one_provider() {
    let (app, _dir) = test_app().await;
    add_account(&app, "me@example.com", "librofm").await;
    add_account(&app, "Me@Example.com", "audiobooksdotcom").await;
    let spelling = |id: &'static str, provider: &'static str| {
        let app = app.clone();
        async move { crate::accounts::stored_spelling(&app.db, id, provider).await.unwrap() }
    };
    assert_eq!(spelling("ME@EXAMPLE.COM", "librofm").await.as_deref(), Some("me@example.com"));
    assert_eq!(spelling("me@example.com", "audiobooksdotcom").await.as_deref(), Some("Me@Example.com"));
    assert_eq!(spelling("me@example.com", "chirp").await, None);
}
