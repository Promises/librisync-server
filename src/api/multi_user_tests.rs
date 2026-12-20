//! Multi-user (fork): invites, roles, account ownership, the shared pool's attribution.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use super::router;
use crate::state::AppState;
use crate::test_support::{add_account, add_book, test_app};

struct Resp {
    status: StatusCode,
    cookie: Option<String>,
    body: Value,
}

async fn call(app: &AppState, method: &str, uri: &str, cookie: Option<&str>, body: Option<Value>) -> Resp {
    let mut b = Request::builder().method(method).uri(uri).header("host", "librisync.local").header("sec-fetch-site", "same-origin");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    let req = match body {
        Some(j) => b.header("content-type", "application/json").body(Body::from(j.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Resp { status, cookie, body: serde_json::from_slice(&bytes).unwrap_or(Value::Null) }
}

async fn setup_admin(app: &AppState) -> String {
    let code = app.setup_code().unwrap();
    let r = call(app, "POST", "/api/v1/auth/setup", None, Some(json!({"username": "kai", "password": "long enough", "setupCode": code}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    r.cookie.unwrap()
}

/// Invite and accept a member; returns `(user id, cookie)`.
async fn invite_member(app: &AppState, admin: &str, username: &str, display: &str) -> (i64, String) {
    let r = call(app, "POST", "/api/v1/invites", Some(admin), Some(json!({"displayName": display}))).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let token = r.body["token"].as_str().unwrap().to_string();
    let r = call(app, "POST", "/api/v1/auth/invite/check", None, Some(json!({"token": token}))).await;
    assert_eq!((r.status, r.body["purpose"].as_str()), (StatusCode::OK, Some("invite")));
    assert_eq!(r.body["displayName"], display);
    let r = call(app, "POST", "/api/v1/auth/invite/accept", None, Some(json!({"token": token, "username": username, "password": "member pass"}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    let cookie = r.cookie.unwrap();
    // Single use.
    let again = call(app, "POST", "/api/v1/auth/invite/accept", None, Some(json!({"token": token, "username": "other", "password": "member pass"}))).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    let me = call(app, "GET", "/api/v1/auth/state", Some(&cookie), None).await;
    assert_eq!(me.body["role"], "member");
    assert_eq!(me.body["displayName"], display);
    (me.body["userId"].as_i64().unwrap(), cookie)
}

async fn own(app: &AppState, account: &str, user: i64) {
    sqlx::query("INSERT INTO account_owners (account_id, user_id, created_at) VALUES (?, ?, 'x')
                 ON CONFLICT(account_id) DO UPDATE SET user_id = excluded.user_id")
        .bind(account)
        .bind(user)
        .execute(&app.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_first_user_is_admin_and_members_are_invited() {
    let (app, _dir) = test_app().await;
    let admin = setup_admin(&app).await;
    let me = call(&app, "GET", "/api/v1/auth/state", Some(&admin), None).await;
    assert_eq!(me.body["role"], "admin");

    let (_, member) = invite_member(&app, &admin, "mom", "Mom").await;

    // Members browse the pool but stay out of the admin areas.
    for (m, uri) in [("GET", "/api/v1/books"), ("GET", "/api/v1/accounts"), ("GET", "/api/v1/queue"), ("GET", "/api/v1/users")] {
        assert_eq!(call(&app, m, uri, Some(&member), None).await.status, StatusCode::OK, "{m} {uri}");
    }
    for (m, uri) in [
        ("GET", "/api/v1/log"),
        ("GET", "/api/v1/invites"),
        ("POST", "/api/v1/invites"),
        ("GET", "/api/v1/notifications"),
        ("POST", "/api/v1/settings/api-key/regenerate"),
        ("POST", "/api/v1/system/tasks/sync/run"),
        ("PATCH", "/api/v1/users/1"),
        // Upstream's admin-only routes.
        ("GET", "/api/v1/supplements"),
        ("PUT", "/api/v1/accounts/a1/marketplaces"),
        ("POST", "/api/v1/accounts/a1/marketplaces/probe"),
    ] {
        assert_eq!(call(&app, m, uri, Some(&member), Some(json!({}))).await.status, StatusCode::FORBIDDEN, "{m} {uri}");
    }
    // Settings are readable (the UI needs them) but without the API key.
    let s = call(&app, "GET", "/api/v1/settings", Some(&member), None).await;
    assert_eq!(s.body["general"]["apiKey"], crate::api::settings::MASK);
    let s = call(&app, "PUT", "/api/v1/settings", Some(&member), Some(s.body)).await;
    assert_eq!(s.status, StatusCode::FORBIDDEN);

    // Members see names only.
    let users = call(&app, "GET", "/api/v1/users", Some(&member), None).await;
    assert!(users.body[0].get("role").is_none());
    // Username taken.
    let r = call(&app, "POST", "/api/v1/invites", Some(&admin), None).await;
    let token = r.body["token"].as_str().unwrap();
    let r = call(&app, "POST", "/api/v1/auth/invite/accept", None, Some(json!({"token": token, "username": "MOM", "password": "member pass"}))).await;
    assert_eq!((r.status, r.body["field"].as_str()), (StatusCode::BAD_REQUEST, Some("username")));
}

#[tokio::test]
async fn members_manage_only_their_own_accounts() {
    let (app, _dir) = test_app().await;
    let admin = setup_admin(&app).await;
    let (mom, member) = invite_member(&app, &admin, "mom", "Mom").await;
    add_account(&app, "kai-acct", "librofm").await;
    add_account(&app, "mom-acct", "librofm").await;
    own(&app, "kai-acct", 1).await;
    own(&app, "mom-acct", mom).await;

    let list = call(&app, "GET", "/api/v1/accounts", Some(&member), None).await;
    let owners: Vec<(String, String)> = list.body.as_array().unwrap().iter()
        .map(|a| (a["id"].as_str().unwrap().into(), a["owner"]["name"].as_str().unwrap().into()))
        .collect();
    assert!(owners.contains(&("kai-acct".into(), "kai".into())));
    assert!(owners.contains(&("mom-acct".into(), "Mom".into())));

    let r = call(&app, "PATCH", "/api/v1/accounts/kai-acct", Some(&member), Some(json!({"enabled": false}))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(call(&app, "DELETE", "/api/v1/accounts/kai-acct", Some(&member), None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(call(&app, "POST", "/api/v1/accounts/kai-acct/clear-cooldown", Some(&member), None).await.status, StatusCode::FORBIDDEN);
    let r = call(&app, "PATCH", "/api/v1/accounts/mom-acct", Some(&member), Some(json!({"backfill": false}))).await;
    assert_eq!(r.status, StatusCode::OK);
    // The admin manages everyone's.
    let r = call(&app, "PATCH", "/api/v1/accounts/mom-acct", Some(&admin), Some(json!({"backfill": true}))).await;
    assert_eq!(r.status, StatusCode::OK);

    // Signing in to someone else's store account is refused, not a takeover.
    let mom_actor = crate::auth::Actor { user_id: Some(mom), admin: false };
    let err = crate::accounts::check_claim(&app, "kai-acct", &mom_actor).await.unwrap_err();
    assert!(err.downcast_ref::<crate::accounts::ClaimRefused>().is_some());
    crate::accounts::check_claim(&app, "mom-acct", &mom_actor).await.unwrap();
    crate::accounts::check_claim(&app, "brand-new", &mom_actor).await.unwrap();
    let admin_actor = crate::auth::Actor { user_id: Some(1), admin: true };
    crate::accounts::check_claim(&app, "mom-acct", &admin_actor).await.unwrap();

    // Disconnecting her account: gone, ownership dropped.
    assert_eq!(call(&app, "DELETE", "/api/v1/accounts/mom-acct", Some(&member), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(crate::accounts::owner_of(&app.db, "mom-acct").await.unwrap(), None);
}

#[tokio::test]
async fn a_shared_book_is_downloaded_with_the_requesters_account_and_attributed() {
    let (app, _dir) = test_app().await;
    let admin = setup_admin(&app).await;
    let (mom, member) = invite_member(&app, &admin, "mom", "Mom").await;
    add_account(&app, "a-kai", "librofm").await;
    add_account(&app, "b-mom", "librofm").await;
    own(&app, "a-kai", 1).await;
    own(&app, "b-mom", mom).await;
    add_book(&app, "a-kai", "librofm", "B1", "Shared Book").await;
    add_book(&app, "b-mom", "librofm", "B1", "Shared Book").await;

    let book = call(&app, "GET", "/api/v1/books/B1", Some(&member), None).await;
    let names: Vec<&str> = book.body["owners"].as_array().unwrap().iter().map(|o| o["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["kai", "Mom"]);

    // Without a requester the first owner is picked; Mom's request uses her account.
    let r = call(&app, "POST", "/api/v1/books/B1/download", Some(&member), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let (account, requested): (String, Option<i64>) =
        sqlx::query_as("SELECT account_id, requested_by FROM queue WHERE book_id = 'B1'").fetch_one(&app.db).await.unwrap();
    assert_eq!((account.as_str(), requested), ("b-mom", Some(mom)));

    // "Mine" filter.
    let mine = call(&app, "GET", "/api/v1/books?owner=me", Some(&member), None).await;
    assert_eq!(mine.body["total"], 1);
    add_book(&app, "a-kai", "librofm", "B2", "Kai Only").await;
    let mine = call(&app, "GET", "/api/v1/books?owner=me", Some(&member), None).await;
    assert_eq!(mine.body["total"], 1);
    let all = call(&app, "GET", "/api/v1/books", Some(&member), None).await;
    assert_eq!(all.body["total"], 2);
}

#[tokio::test]
async fn disabling_signs_out_and_the_last_admin_is_kept() {
    let (app, _dir) = test_app().await;
    let admin = setup_admin(&app).await;
    let (mom, member) = invite_member(&app, &admin, "mom", "Mom").await;
    add_account(&app, "mom-acct", "librofm").await;
    own(&app, "mom-acct", mom).await;

    let r = call(&app, "PATCH", "/api/v1/users/1", Some(&admin), Some(json!({"role": "member"}))).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "last admin");
    let r = call(&app, "PATCH", &format!("/api/v1/users/{mom}"), Some(&admin), Some(json!({"disabled": true}))).await;
    assert_eq!((r.status, r.body["disabled"].as_bool()), (StatusCode::OK, Some(true)));
    assert_eq!(call(&app, "GET", "/api/v1/books", Some(&member), None).await.status, StatusCode::UNAUTHORIZED);
    let acct = call(&app, "GET", "/api/v1/accounts/mom-acct", Some(&admin), None).await;
    assert_eq!(acct.body["enabled"], false, "her accounts pause");
    let r = call(&app, "POST", "/api/v1/auth/login", None, Some(json!({"username": "mom", "password": "member pass"}))).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // Reset link, then re-enable.
    let r = call(&app, "POST", &format!("/api/v1/users/{mom}/reset-link"), Some(&admin), None).await;
    let token = r.body["token"].as_str().unwrap().to_string();
    call(&app, "PATCH", &format!("/api/v1/users/{mom}"), Some(&admin), Some(json!({"disabled": false}))).await;
    let r = call(&app, "POST", "/api/v1/auth/invite/accept", None, Some(json!({"token": token, "password": "a new password"}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = call(&app, "POST", "/api/v1/auth/login", None, Some(json!({"username": "mom", "password": "a new password"}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);

    // Deleting her hands her accounts to the admin.
    assert_eq!(call(&app, "DELETE", &format!("/api/v1/users/{mom}"), Some(&admin), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(crate::accounts::owner_of(&app.db, "mom-acct").await.unwrap(), Some(1));
}
