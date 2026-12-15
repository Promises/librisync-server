use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{self, Principal};
use crate::authlimit::{loggable_username, Kind};
use crate::error::{ApiError, ApiResult, JsonBody};
use crate::net::Client;
use crate::state::AppState;
use crate::users;

#[derive(Deserialize)]
pub struct Credentials {
    username: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Setup {
    username: String,
    password: String,
    /// The one-time code printed to the server log at start-up.
    #[serde(default)]
    setup_code: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasswordChange {
    current_password: String,
    new_password: String,
}

pub async fn state(
    State(app): State<AppState>,
    client: Client,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult<Json<serde_json::Value>> {
    let setup_required = auth::user_count(&app.db).await? == 0;
    let principal = auth::authenticate(&app, &headers, &uri, &client).await.principal();
    // The user only to a signed-in user: not to the API key (on a demo server, handed to
    // reviewers) nor to a phone.
    let user = match &principal {
        Some(Principal { user: Some((id, _)), .. }) => users::get(&app.db, *id).await?,
        _ => None,
    };
    Ok(Json(json!({
        "setupRequired": setup_required,
        "authenticated": principal.is_some(),
        "username": user.as_ref().map(|u| u.username.clone()),
        "userId": user.as_ref().map(|u| u.id),
        "displayName": user.as_ref().and_then(|u| u.display_name.clone()),
        "role": principal.as_ref().map(|p| p.role.as_str()),
    })))
}

fn with_session(app: &AppState, client: &Client, token: &str) -> Response {
    let cookie = auth::session_cookie(token, &app.cfg.url_base, client.https);
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
}

/// `POST /auth/setup`: create the admin user, once, with the setup code from the log.
/// Anyone who can reach a fresh server could otherwise claim it.
pub async fn setup(State(app): State<AppState>, client: Client, JsonBody(c): JsonBody<Setup>) -> ApiResult<Response> {
    app.auth_limiter.check(Kind::SetupCode, client.ip).map_err(|l| ApiError::rate_limited(&l))?;
    if auth::user_count(&app.db).await? > 0 {
        return Err(ApiError::conflict("Setup is already complete"));
    }
    if !auth::is_setup_code(&app, &c.setup_code) {
        tracing::warn!("Invalid setup code from {}", client.ip_str());
        app.auth_limiter.fail(Kind::SetupCode, client.ip);
        return Err(ApiError::invalid_field("setupCode", "is not the setup code shown in the server log"));
    }
    let username = c.username.trim();
    if username.is_empty() || username.chars().count() > 64 {
        return Err(ApiError::invalid_field("username", "must be 1–64 characters"));
    }
    auth::check_new_password(&c.password)?;
    let Some(user_id) = auth::create_first_user(&app.db, username, &c.password).await? else {
        return Err(ApiError::conflict("Setup is already complete"));
    };
    app.clear_setup_code();
    tracing::info!("Created the admin user");
    let token = auth::create_session(&app.db, user_id).await?;
    Ok(with_session(&app, &client, &token))
}

pub async fn login(State(app): State<AppState>, client: Client, JsonBody(c): JsonBody<Credentials>) -> ApiResult<Response> {
    if auth::user_count(&app.db).await? == 0 {
        return Err(ApiError::setup_required());
    }
    let username = c.username.trim();
    app.auth_limiter.check_login(client.ip, username).map_err(|l| ApiError::rate_limited(&l))?;
    let user = auth::find_user(&app.db, username).await?;
    let ok = match &user {
        Some((_, _, hash)) => auth::verify_password_limited(&c.password, hash).await,
        // Hash anyway so an unknown username takes as long as a wrong password.
        None => {
            let _ = auth::hash_password_limited(&c.password).await;
            false
        }
    };
    match (ok, user) {
        (true, Some((id, _, _))) => {
            app.auth_limiter.succeed_login(client.ip, username);
            let token = auth::create_session(&app.db, id).await?;
            Ok(with_session(&app, &client, &token))
        }
        _ => {
            // fail2ban matches this line (README).
            tracing::warn!("Failed login for user '{}' from {}", loggable_username(username), client.ip_str());
            if app.auth_limiter.fail_login(client.ip, username) {
                tracing::warn!("Sign-in from {} locked out for a while after repeated failures", client.ip_str());
            }
            Err(ApiError::bad_credentials())
        }
    }
}

pub async fn logout(State(app): State<AppState>, client: Client, headers: HeaderMap) -> ApiResult<Response> {
    if let Some(token) = auth::cookie_token(&headers) {
        auth::delete_session(&app.db, &token).await?;
    }
    let cookie = auth::clear_cookie(&app.cfg.url_base, client.https);
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

pub async fn password(
    State(app): State<AppState>,
    client: Client,
    Extension(principal): Extension<Principal>,
    JsonBody(body): JsonBody<PasswordChange>,
) -> ApiResult<Response> {
    // Multi-user: only a signed-in user changes their own password (the API key has no
    // user to change).
    let user = match principal.user {
        Some((id, _)) => sqlx::query_as::<_, (i64, String, String)>("SELECT id, username, password_hash FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&app.db)
            .await?,
        None => return Err(ApiError::forbidden("Sign in to the web interface to change a password")),
    };
    let Some((id, username, hash)) = user else { return Err(ApiError::setup_required()) };
    // A stolen session must not become a way to guess the password.
    app.auth_limiter.check_login(client.ip, &username).map_err(|l| ApiError::rate_limited(&l))?;
    if !auth::verify_password_limited(&body.current_password, &hash).await {
        tracing::warn!("Failed login for user '{}' from {}", loggable_username(&username), client.ip_str());
        app.auth_limiter.fail_login(client.ip, &username);
        return Err(ApiError::invalid_field("currentPassword", "is not correct"));
    }
    auth::check_new_password(&body.new_password).map_err(|_| {
        ApiError::invalid_field("newPassword", format!("must be at least {} characters", auth::MIN_PASSWORD))
    })?;
    auth::set_password(&app.db, id, &body.new_password).await?;
    // The caller's own session ended with the others; start a fresh one.
    let token = auth::create_session(&app.db, id).await?;
    Ok(with_session(&app, &client, &token))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilePatch {
    display_name: Option<String>,
}

/// `PATCH /auth/profile`: the signed-in user's own display name.
pub async fn profile(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    JsonBody(p): JsonBody<ProfilePatch>,
) -> ApiResult<Json<users::UserView>> {
    let Some((id, _)) = principal.user else {
        return Err(ApiError::forbidden("Sign in to the web interface to change a profile"));
    };
    let name = users::clean_display_name(p.display_name.as_deref()).map_err(|m| ApiError::invalid_field("displayName", m))?;
    sqlx::query("UPDATE users SET display_name = ? WHERE id = ?").bind(name).bind(id).execute(&app.db).await?;
    let view = users::get(&app.db, id).await?.ok_or_else(|| ApiError::not_found("No such user"))?;
    app.hub.publish("user", &view);
    Ok(Json(view))
}

#[derive(Deserialize)]
pub struct TokenBody {
    token: String,
}

/// `POST /auth/invite/check` (anonymous): what an invite or reset link is for.
pub async fn invite_check(
    State(app): State<AppState>,
    client: Client,
    JsonBody(b): JsonBody<TokenBody>,
) -> ApiResult<Json<serde_json::Value>> {
    app.auth_limiter.check(Kind::SetupCode, client.ip).map_err(|l| ApiError::rate_limited(&l))?;
    let Some(link) = users::find_open_link(&app.db, &b.token).await? else {
        tracing::warn!("Invalid invite code from {}", client.ip_str());
        app.auth_limiter.fail(Kind::SetupCode, client.ip);
        return Err(ApiError::not_found("This link is invalid, used or expired. Ask for a new one."));
    };
    Ok(Json(json!({
        "purpose": link.purpose,
        "role": link.role,
        "displayName": link.display_name,
        "username": link.username,
        "expiresAt": link.expires_at,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteAccept {
    token: String,
    /// For an invite: the new user's name. Ignored for a reset.
    #[serde(default)]
    username: String,
    #[serde(default)]
    display_name: Option<String>,
    password: String,
}

/// `POST /auth/invite/accept` (anonymous): create the invited user, or set the new
/// password of a reset link; signs in either way.
pub async fn invite_accept(
    State(app): State<AppState>,
    client: Client,
    JsonBody(b): JsonBody<InviteAccept>,
) -> ApiResult<Response> {
    app.auth_limiter.check(Kind::SetupCode, client.ip).map_err(|l| ApiError::rate_limited(&l))?;
    let Some(link) = users::find_open_link(&app.db, &b.token).await? else {
        tracing::warn!("Invalid invite code from {}", client.ip_str());
        app.auth_limiter.fail(Kind::SetupCode, client.ip);
        return Err(ApiError::not_found("This link is invalid, used or expired. Ask for a new one."));
    };
    auth::check_new_password(&b.password)?;
    let user_id = if link.purpose == "reset" {
        let Some(uid) = link.user_id else { return Err(ApiError::not_found("This link's user no longer exists")) };
        if !users::spend_link(&app.db, link.id, uid).await? {
            return Err(ApiError::conflict("This link was just used"));
        }
        auth::set_password(&app.db, uid, &b.password).await?;
        tracing::info!("Password reset with a reset link for user {uid}");
        uid
    } else {
        let username = users::clean_username(&b.username).map_err(|m| ApiError::invalid_field("username", m))?;
        let display = users::clean_display_name(b.display_name.as_deref().or(link.display_name.as_deref()))
            .map_err(|m| ApiError::invalid_field("displayName", m))?;
        let role = auth::Role::parse(&link.role);
        let Some(uid) = users::create(&app.db, &username, &b.password, role, display.as_deref()).await? else {
            return Err(ApiError::invalid_field("username", "is already taken"));
        };
        if !users::spend_link(&app.db, link.id, uid).await? {
            // Lost a race for the same link: undo the user.
            sqlx::query("DELETE FROM users WHERE id = ?").bind(uid).execute(&app.db).await?;
            return Err(ApiError::conflict("This link was just used"));
        }
        tracing::info!("Invited user '{}' joined as {}", loggable_username(&username), role.as_str());
        if let Some(view) = users::get(&app.db, uid).await? {
            app.hub.publish("user", &view);
        }
        uid
    };
    let token = auth::create_session(&app.db, user_id).await?;
    Ok(with_session(&app, &client, &token))
}
