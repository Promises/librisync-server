use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use rust_core::api::auth::Locale;
use rust_core::api::marketplaces::{MarketplaceProbeOutcome, MarketplaceProbeResult};
use rust_core::providers::{AnyProvider, ProviderId};
use rust_core::LibationError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::no_content;
use crate::accounts::{self, AccountView};
use crate::auth::Principal;
use crate::error::{ApiError, ApiResult, JsonBody, QueryParams};
use crate::history::{self, NewEvent};
use crate::login::{self, DeviceCodeSession};
use crate::queue;
use crate::state::AppState;

#[derive(Serialize)]
pub struct LocaleInfo {
    code: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    id: &'static str,
    name: &'static str,
    login_methods: Vec<&'static str>,
    locales: Vec<LocaleInfo>,
    formats: Vec<&'static str>,
}

pub async fn providers() -> Json<Vec<ProviderInfo>> {
    let locales = Locale::all()
        .into_iter()
        .map(|l| LocaleInfo { code: l.country_code, name: l.name })
        .collect();
    Json(vec![
        ProviderInfo {
            id: "audible",
            name: "Audible",
            login_methods: vec!["deviceCode", "externalBrowser"],
            locales,
            formats: vec!["m4b", "mp3"],
        },
        ProviderInfo {
            id: "librofm",
            name: "Libro.fm",
            login_methods: vec!["credentials"],
            locales: Vec::new(),
            formats: vec!["m4b", "mp3"],
        },
        ProviderInfo {
            id: "chirp",
            name: "Chirp",
            login_methods: vec!["credentials"],
            locales: Vec::new(),
            formats: vec!["m4b", "mp3"],
        },
        ProviderInfo {
            id: "audiobooksdotcom",
            name: "Audiobooks.com",
            login_methods: vec!["credentials"],
            locales: Vec::new(),
            formats: vec!["mp3"],
        },
        ProviderInfo {
            id: "librivox",
            name: "LibriVox",
            login_methods: vec!["none"],
            locales: Vec::new(),
            formats: vec!["m4b", "mp3"],
        },
    ])
}

/// `POST /login/librivox`: add the LibriVox shelf. No sign-in; idempotent.
pub async fn librivox(State(app): State<AppState>) -> ApiResult<Json<AccountView>> {
    Ok(Json(crate::librivox::ensure_account(&app).await?))
}

pub async fn list(State(app): State<AppState>) -> ApiResult<Json<Vec<AccountView>>> {
    Ok(Json(accounts::list(&app).await?))
}

async fn view_or_404(app: &AppState, id: &str) -> ApiResult<AccountView> {
    accounts::get(app, id).await?.ok_or_else(|| ApiError::not_found("Account not found"))
}

/// The account, if the caller may manage it: its owner or an admin. Everyone can *see*
/// every account (and its health); only these two can change it.
async fn manageable(app: &AppState, principal: &Principal, id: &str) -> ApiResult<AccountView> {
    let view = view_or_404(app, id).await?;
    if !principal.actor().may_manage(view.owner.as_ref().map(|o| o.id)) {
        let whose = view.owner.as_ref().map(|o| format!("{}'s", o.name)).unwrap_or_else(|| "a shared".into());
        return Err(ApiError::forbidden(format!("This is {whose} account; only they or an admin can change it")));
    }
    Ok(view)
}

pub async fn get(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<AccountView>> {
    Ok(Json(view_or_404(&app, &id).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPatch {
    enabled: Option<bool>,
    auto_download_new: Option<bool>,
    backfill: Option<bool>,
}

pub async fn patch(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    JsonBody(p): JsonBody<AccountPatch>,
) -> ApiResult<Json<AccountView>> {
    manageable(&app, &principal, &id).await?;
    accounts::ensure_state(&app, &id).await?;
    sqlx::query(
        "UPDATE account_state SET enabled = COALESCE(?, enabled), auto_download_new = COALESCE(?, auto_download_new),
                backfill = COALESCE(?, backfill) WHERE account_id = ?",
    )
    .bind(p.enabled)
    .bind(p.auto_download_new)
    .bind(p.backfill)
    .bind(&id)
    .execute(&app.db)
    .await?;
    if p.backfill == Some(false) || p.enabled == Some(false) {
        // Turning back-fill off takes the account's not-yet-started back-fill items out.
        let removed: Vec<i64> = sqlx::query_scalar(
            "DELETE FROM queue WHERE account_id = ? AND priority = ? AND state IN ('queued','waiting') RETURNING id",
        )
        .bind(&id)
        .bind(queue::Priority::Backfill.as_i64())
        .fetch_all(&app.db)
        .await?;
        for qid in removed {
            app.hub.publish("queueRemoved", &json!({ "id": qid.to_string() }));
        }
    }
    let view = view_or_404(&app, &id).await?;
    app.hub.publish("account", &view);
    app.queue.wake();
    Ok(Json(view))
}

#[derive(Deserialize)]
pub struct DeleteQuery {
    deregister: Option<bool>,
}

pub async fn delete(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    QueryParams(q): QueryParams<DeleteQuery>,
) -> ApiResult<Response> {
    manageable(&app, &principal, &id).await?;
    let account = accounts::load_json(&app, &id).await?.ok_or_else(|| ApiError::not_found("Account not found"))?;
    let provider = accounts::provider_of(&account)?;
    let name = account.get("account_name").and_then(Value::as_str).unwrap_or(&id).to_string();

    if q.deregister.unwrap_or(false) && provider == ProviderId::Audible {
        let parsed: rust_core::api::auth::Account = serde_json::from_value(account.clone())
            .map_err(|e| ApiError::internal(format!("Stored account is unreadable: {e}")))?;
        rust_core::api::auth::deregister_device(&parsed)
            .await
            .map_err(|e| ApiError::provider(format!("Could not deregister the device: {e}")))?;
    }

    // Stop its work: running items are cancelled, queued ones dropped.
    let running: Vec<i64> = sqlx::query_scalar("SELECT id FROM queue WHERE account_id = ? AND state IN ('planning','running')")
        .bind(&id)
        .fetch_all(&app.db)
        .await?;
    for qid in running {
        app.queue.cancel(qid);
    }
    let removed: Vec<i64> =
        sqlx::query_scalar("DELETE FROM queue WHERE account_id = ? AND state IN ('queued','waiting','failed') RETURNING id")
            .bind(&id)
            .fetch_all(&app.db)
            .await?;
    for qid in removed {
        app.hub.publish("queueRemoved", &json!({ "id": qid.to_string() }));
    }

    rust_core::storage::accounts::delete_account(app.core.pool(), &id).await?;
    // Licence pacing (cooldown, request log) is kept: it belongs to the Amazon customer,
    // so removing and re-adding the account must not forget a throttle.
    sqlx::query("DELETE FROM account_state WHERE account_id = ?").bind(&id).execute(&app.db).await?;
    // Disconnecting drops ownership; downloaded books stay in the pool and keep their
    // contributor (downloads.contributor_*).
    sqlx::query("DELETE FROM account_owners WHERE account_id = ?").bind(&id).execute(&app.db).await?;
    // Like the account's own baseline (account_state), its stores' baselines start over.
    sqlx::query("DELETE FROM store_baseline WHERE account_id = ?").bind(&id).execute(&app.db).await?;
    history::record(
        &app,
        NewEvent::new("accountRemoved", format!("Removed {} account {name}", provider.as_str())).account(&id).actor(principal.user_id()),
    )
    .await;
    Ok(no_content())
}

pub async fn sync(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    manageable(&app, &principal, &id).await?;
    crate::sync::spawn(app.clone(), id);
    Ok(StatusCode::ACCEPTED.into_response())
}

pub async fn clear_cooldown(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<Json<AccountView>> {
    manageable(&app, &principal, &id).await?;
    accounts::clear_cooldown(&app, &id).await?;
    let view = view_or_404(&app, &id).await?;
    app.hub.publish("account", &view);
    Ok(Json(view))
}

/// One marketplace in `POST /accounts/{id}/marketplaces/probe` (`MarketplaceProbe` in API.md).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketplaceProbeView {
    country_code: String,
    name: String,
    outcome: MarketplaceProbeOutcome,
    title_count: Option<i64>,
    claimed_by: Option<String>,
    error: Option<String>,
    can_add: bool,
}

impl From<MarketplaceProbeResult> for MarketplaceProbeView {
    fn from(r: MarketplaceProbeResult) -> Self {
        Self {
            can_add: r.can_add(),
            country_code: r.country_code.to_ascii_lowercase(),
            name: r.name,
            outcome: r.outcome,
            title_count: r.title_count,
            claimed_by: r.claimed_by,
            error: r.error,
        }
    }
}

async fn audible_or_400(app: &AppState, id: &str) -> ApiResult<AccountView> {
    let view = view_or_404(app, id).await?;
    if view.provider != ProviderId::Audible.as_str() {
        return Err(ApiError::invalid("Only Audible accounts have marketplaces"));
    }
    Ok(view)
}

/// `POST /accounts/{id}/marketplaces/probe`: ask every other Audible marketplace whether
/// this account holds titles there (one library request each, spaced). Only on request:
/// nothing is saved, and nothing calls it on a schedule.
///
/// A probe is a burst of a dozen library requests, so it is guarded: refused while the
/// customer is in a licence cooldown or "Audible unavailable" hold (more requests only
/// add to a throttle), at most one per account every [`accounts::PROBE_INTERVAL`]
/// (counted from the attempt, whatever its outcome), and never alongside the account's
/// sync: it holds the account's sync slot, so a sync started meanwhile is skipped (the
/// scheduler starts it again on its next pass) and a second probe is refused.
pub async fn probe_marketplaces(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Vec<MarketplaceProbeView>>> {
    let view = audible_or_400(&app, &id).await?;
    if let Some(until) = &view.cooldown_until {
        // As the app does: while Audible throttles the customer, more requests only add to it.
        return Err(ApiError::account_cooldown(format!(
            "Audible is limiting requests from this account, so marketplaces can't be checked until the cooldown ends ({until})"
        )));
    }
    let now = crate::time::now();
    let key = accounts::ensure_state(&app, &id).await?;
    let pacing = accounts::pacing(&app.db, &key, now).await?;
    if let Some(until) = pacing.hold_until.filter(|u| *u > now) {
        return Err(ApiError::account_cooldown(format!(
            "Audible was unavailable for this account just now, so marketplaces can't be checked until {}",
            crate::time::local_label(until)
        )));
    }
    let Some(sync_slot) = app.syncs.try_start(&id) else {
        return Err(ApiError::conflict(
            "This account is syncing (or its marketplaces are being checked); try again when it has finished",
        ));
    };
    if let Err(wait) = app.probes.try_claim(&id, std::time::Instant::now()) {
        return Err(ApiError::too_soon(
            format!(
                "Marketplaces of this account were checked less than {} minutes ago; try again in {} minute(s)",
                accounts::PROBE_INTERVAL.as_secs() / 60,
                wait.as_secs().div_ceil(60).max(1)
            ),
            wait.as_secs().max(1),
        ));
    }
    accounts::publish(&app, &id).await;
    let results = probe_now(&app, &id).await;
    drop(sync_slot);
    accounts::publish(&app, &id).await;
    Ok(Json(results?))
}

async fn probe_now(app: &AppState, id: &str) -> ApiResult<Vec<MarketplaceProbeView>> {
    // Refresh under the account's token lock; the probe's own check then finds it fresh.
    let creds = match accounts::fresh_credentials(app, id).await {
        Ok(Some(creds)) => creds,
        Ok(None) => return Err(ApiError::not_found("Account not found")),
        Err(accounts::CredentialError::Refresh(e)) => {
            return Err(ApiError::provider(format!("Could not refresh this account's sign-in: {e}")))
        }
        Err(accounts::CredentialError::Db(e)) => return Err(e.into()),
    };
    let account: rust_core::api::auth::Account = serde_json::from_value(creds)
        .map_err(|e| ApiError::internal(format!("Stored account is unreadable: {e}")))?;
    let results = rust_core::api::marketplaces::probe(&app.core, &account)
        .await
        .map_err(|e| ApiError::provider(format!("Marketplaces could not be checked: {e}")))?;
    Ok(results.into_iter().map(MarketplaceProbeView::from).collect())
}

#[derive(Deserialize)]
pub struct MarketplacesBody {
    marketplaces: Vec<String>,
}

/// `PUT /accounts/{id}/marketplaces`: replace the extra marketplaces the account syncs.
/// The next sync reads them; one that is dropped makes its books unavailable after the
/// next complete sync.
pub async fn set_marketplaces(
    State(app): State<AppState>,
    Path(id): Path<String>,
    JsonBody(b): JsonBody<MarketplacesBody>,
) -> ApiResult<Json<AccountView>> {
    audible_or_400(&app, &id).await?;
    rust_core::storage::accounts::set_additional_marketplaces(app.core.pool(), &id, &b.marketplaces)
        .await
        .map_err(|e| match e {
            LibationError::InvalidInput(m) => ApiError::invalid_field("marketplaces", m),
            other => other.into(),
        })?;
    let view = view_or_404(&app, &id).await?;
    // A store that is no longer synced loses its baseline: ticked again later, its first
    // complete scan sets a new one, so what it gained meanwhile is back-filled, not "new".
    let kept = serde_json::to_string(&view.additional_marketplaces).map_err(|e| ApiError::internal(e.to_string()))?;
    sqlx::query("DELETE FROM store_baseline WHERE account_id = ? AND store NOT IN (SELECT value FROM json_each(?))")
        .bind(&id)
        .bind(&kept)
        .execute(&app.db)
        .await?;
    tracing::info!(
        "Account {} now syncs {} extra marketplace(s)",
        crate::logging::mask_id(&id),
        view.additional_marketplaces.len()
    );
    app.hub.publish("account", &view);
    Ok(Json(view))
}

#[derive(Deserialize)]
pub struct LocaleBody {
    locale: String,
}

pub async fn device_code_start(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    JsonBody(b): JsonBody<LocaleBody>,
) -> ApiResult<Json<DeviceCodeSession>> {
    Ok(Json(login::start_device_code(&app, &b.locale, principal.actor()).await?))
}

pub async fn device_code_get(State(app): State<AppState>, Path(session): Path<String>) -> ApiResult<Json<DeviceCodeSession>> {
    app.logins
        .device_view(&session)
        .map(Json)
        .ok_or_else(|| ApiError::not_found("Sign-in session not found or expired"))
}

pub async fn device_code_cancel(State(app): State<AppState>, Path(session): Path<String>) -> ApiResult<Response> {
    if app.logins.cancel_device(&session) {
        Ok(no_content())
    } else {
        Err(ApiError::not_found("Sign-in session not found or expired"))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalStart {
    session_id: String,
    url: String,
}

pub async fn external_start(State(app): State<AppState>, JsonBody(b): JsonBody<LocaleBody>) -> ApiResult<Json<ExternalStart>> {
    let (session_id, url) = login::start_external(&app, &b.locale)?;
    Ok(Json(ExternalStart { session_id, url }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalComplete {
    response_url: String,
}

pub async fn external_complete(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(session): Path<String>,
    JsonBody(b): JsonBody<ExternalComplete>,
) -> ApiResult<Json<AccountView>> {
    Ok(Json(login::complete_external(&app, &session, &b.response_url, &principal.actor()).await?))
}

#[derive(Deserialize)]
pub struct CredentialLogin {
    provider: String,
    email: String,
    password: String,
}

/// Email + password sign-in for DRM-free stores — the server's `CredentialLoginScreen`.
pub async fn credentials(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    JsonBody(b): JsonBody<CredentialLogin>,
) -> ApiResult<Json<AccountView>> {
    let provider = match b.provider.as_str() {
        "librofm" => ProviderId::Librofm,
        "chirp" => ProviderId::Chirp,
        "audiobooksdotcom" => ProviderId::Audiobooksdotcom,
        _ => return Err(ApiError::invalid_field("provider", "must be librofm, chirp, or audiobooksdotcom")),
    };
    let email = b.email.trim().to_string();
    if email.is_empty() {
        return Err(ApiError::invalid_field("email", "must not be empty"));
    }
    if b.password.is_empty() {
        return Err(ApiError::invalid_field("password", "must not be empty"));
    }
    let p = AnyProvider::get(provider)?;
    let creds = p
        .as_provider()
        .login(json!({ "username": email, "password": b.password }))
        .await
        // From a login call, `auth_expired` means the store refused these credentials.
        .map_err(|e| match e {
            LibationError::AuthenticationFailed { message, .. } => ApiError::provider_rejected(message),
            other if other.error_code() == "auth_expired" => ApiError::provider_rejected(other.to_string()),
            other => ApiError::provider(format!("Sign-in failed: {other}")),
        })?;
    // A provider may namespace its account id (Chirp: `chirp:<user id>`) so the same
    // email at two stores can't collide; otherwise the email is the id.
    let account_id = creds
        .get("account_id")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| email.clone());
    let account = json!({
        "account_id": account_id,
        "account_name": email,
        "provider": provider.as_str(),
        "identity": creds,
    });
    Ok(Json(accounts::add(&app, &account_id, &account, &principal.actor()).await?))
}
