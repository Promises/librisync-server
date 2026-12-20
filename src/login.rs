//! Sign-in flows that need server-side state between requests: Audible device code
//! ("code pair") and Audible external browser (PKCE). Sessions live in memory for 15
//! minutes; nothing secret about them is ever logged or returned.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration as StdDuration, Instant};

use chrono::Duration;
use rust_core::api::auth::{
    exchange_authorization_code, generate_authorization_url, generate_device_serial, parse_authorization_callback,
    Locale, OAuthState, PkceChallenge,
};
use rust_core::api::device_code::{self, CodePair, CodePairPoll};
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::auth::Actor;
use crate::accounts::{self, AccountView};
use crate::error::ApiError;
use crate::state::AppState;
use crate::time;

pub const SESSION_TTL: StdDuration = StdDuration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceStatus {
    Pending,
    Registered,
    Expired,
    Error,
}

/// `DeviceCodeSession` in API.md.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCodeSession {
    pub session_id: String,
    pub status: DeviceStatus,
    pub public_code: String,
    pub verification_url: String,
    pub expires_at: String,
    pub account: Option<AccountView>,
    pub message: Option<String>,
}

struct DeviceState {
    view: DeviceCodeSession,
    cancel: CancellationToken,
    created: Instant,
}

struct ExternalState {
    locale: Locale,
    serial: String,
    verifier: String,
    created: Instant,
}

#[derive(Default)]
pub struct Sessions {
    device: Mutex<HashMap<String, DeviceState>>,
    external: Mutex<HashMap<String, ExternalState>>,
}

impl Sessions {
    fn prune(&self) {
        if let Ok(mut m) = self.device.lock() {
            m.retain(|_, s| {
                let keep = s.created.elapsed() < SESSION_TTL;
                if !keep {
                    s.cancel.cancel();
                }
                keep
            });
        }
        if let Ok(mut m) = self.external.lock() {
            m.retain(|_, s| s.created.elapsed() < SESSION_TTL);
        }
    }

    pub fn device_view(&self, id: &str) -> Option<DeviceCodeSession> {
        self.prune();
        self.device.lock().ok()?.get(id).map(|s| s.view.clone())
    }

    fn update_device(&self, id: &str, f: impl FnOnce(&mut DeviceCodeSession)) {
        if let Ok(mut m) = self.device.lock() {
            if let Some(s) = m.get_mut(id) {
                f(&mut s.view);
            }
        }
    }

    pub fn cancel_device(&self, id: &str) -> bool {
        let Ok(mut m) = self.device.lock() else { return false };
        match m.remove(id) {
            Some(s) => {
                s.cancel.cancel();
                true
            }
            None => false,
        }
    }

    pub fn cancel_all(&self) {
        if let Ok(mut m) = self.device.lock() {
            for s in m.values() {
                s.cancel.cancel();
            }
            m.clear();
        }
    }
}

pub fn locale(code: &str) -> Result<Locale, ApiError> {
    Locale::from_country_code(code).ok_or_else(|| ApiError::invalid_field("locale", format!("unknown Audible locale '{code}'")))
}

/// Run `fut` on its own task so a panic inside rust-core becomes an error here.
async fn isolate<T: Send + 'static>(fut: impl Future<Output = T> + Send + 'static) -> Result<T, String> {
    tokio::spawn(fut).await.map_err(|e| {
        if e.is_panic() {
            "sign-in is not available in this build (internal error)".to_string()
        } else {
            "cancelled".to_string()
        }
    })
}

/// The stored-account JSON for an Audible registration, built by rust-core.
async fn account_json(
    reg: rust_core::api::auth::RegistrationResponse,
    locale: Locale,
    serial: String,
) -> Result<(String, Value), String> {
    let account = isolate(async move { device_code::account_from_registration(&reg, &locale, &serial) }).await?;
    let id = account.account_id.clone();
    let mut json = serde_json::to_value(&account).map_err(|e| e.to_string())?;
    json["provider"] = Value::from("audible");
    Ok((id, json))
}

/// Save a signed-in Audible account.
///
/// When it replaces an existing registration of the same account with a new device
/// (signing in again: the stored account exists and its device serial differs), the
/// refusals the old registration earned are forgotten ([`accounts::forget_licence_refusals`],
/// recorded in history) and the old device is deregistered afterwards, best effort: it
/// would otherwise linger in the customer's Amazon device list. A first sign-in, or one
/// after the account was removed, forgets nothing: removing and re-adding an account must
/// not clear a throttle.
///
/// Signing in to an account someone else connected (multi-user) is refused before any of
/// this, so only its owner (or an admin) can make a re-registration forget refusals.
async fn save_audible_account(app: &AppState, account_id: &str, json: &Value, actor: &Actor) -> anyhow::Result<AccountView> {
    let audible = rust_core::providers::ProviderId::Audible.as_str();
    let stored = accounts::stored_spelling(&app.db, account_id, audible).await?;
    // Someone else's account: refuse, and take back the registration Amazon just made.
    if let Err(e) = accounts::check_claim(app, stored.as_deref().unwrap_or(account_id), actor).await {
        if let Ok(fresh) = serde_json::from_value::<rust_core::api::auth::Account>(json.clone()) {
            tokio::spawn(async move {
                if let Err(e) = rust_core::api::auth::deregister_device(&fresh).await {
                    tracing::warn!("Could not deregister a refused Audible registration: {e}");
                }
            });
        }
        return Err(e);
    }
    let previous = match stored {
        Some(stored) => accounts::load_json(app, &stored).await.ok().flatten(),
        None => None,
    };
    let reregistered = previous.as_ref().is_some_and(|p| replaces_registration(p, json));
    let mut view = accounts::add(app, account_id, json, actor).await?;
    if reregistered {
        match accounts::forget_licence_refusals(app, &view.id).await {
            Ok(forgot) => {
                let mut message = format!("Signed in again to Audible account {} with a new device registration", view.name);
                if forgot.backoffs > 0 || forgot.cooldown_lifted {
                    let mut cleared = Vec::new();
                    if forgot.backoffs > 0 {
                        cleared.push(format!("{} title licence denial(s)", forgot.backoffs));
                    }
                    if forgot.cooldown_lifted {
                        cleared.push("the licence cooldown (the next request is a single probe)".to_string());
                    }
                    message.push_str(&format!("; cleared {}", cleared.join(" and ")));
                }
                tracing::info!(
                    "Account {}: new Audible registration; cleared {} title backoff(s), cooldown lifted: {}",
                    crate::logging::mask_id(&view.id),
                    forgot.backoffs,
                    forgot.cooldown_lifted
                );
                crate::history::record(
                    app,
                    crate::history::NewEvent::new("accountAdded", message)
                        .account(&view.id)
                        .data(serde_json::json!({
                            "reregistered": true,
                            "backoffsCleared": forgot.backoffs,
                            "cooldownLifted": forgot.cooldown_lifted,
                        }))
                        .actor(actor.user_id),
                )
                .await;
            }
            Err(e) => tracing::warn!("Could not clear licence refusals after a new Audible registration: {e:#}"),
        }
        // The view was read before the cooldown was lifted.
        view = accounts::get(app, &view.id).await?.unwrap_or(view);
        app.hub.publish("account", &view);
    }
    if let Some(old) = previous.as_ref().and_then(|p| device_to_deregister(p, json)) {
        tokio::spawn(async move {
            match rust_core::api::auth::deregister_device(&old).await {
                Ok(()) => tracing::info!("Deregistered the previous device of a re-signed-in Audible account"),
                Err(e) => tracing::warn!("Could not deregister the previous device of a re-signed-in Audible account: {e}"),
            }
        });
    }
    Ok(view)
}

/// The previous registration to deregister, when `new` replaces it.
fn device_to_deregister(previous: &Value, new: &Value) -> Option<rust_core::api::auth::Account> {
    replaces_registration(previous, new)
        .then(|| serde_json::from_value(previous.clone()).ok())
        .flatten()
}

/// Whether `new` replaces `previous`'s device registration: `previous` is an Audible
/// account with a device serial, and the new one's differs. (The same serial is the same
/// registration; deregistering it would deregister the new device.)
fn replaces_registration(previous: &Value, new: &Value) -> bool {
    if accounts::provider_of(previous).ok() != Some(rust_core::providers::ProviderId::Audible) {
        return false;
    }
    let serial = |v: &Value| {
        v.pointer("/identity/device_serial_number")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    match serial(previous) {
        Some(old) => serial(new).as_ref() != Some(&old),
        None => false,
    }
}

pub async fn start_device_code(app: &AppState, locale_code: &str, actor: Actor) -> Result<DeviceCodeSession, ApiError> {
    let locale = locale(locale_code)?;
    let serial = generate_device_serial();
    // The pair's lifetime counts from when Amazon issued it, so measure from just
    // before asking: never later than Amazon's own deadline.
    let requested = Instant::now();
    let requested_at = time::now();
    let pair: CodePair = {
        let (l, s) = (locale.clone(), serial.clone());
        isolate(async move { device_code::create_code_pair(&l, &s).await })
            .await
            .map_err(ApiError::provider)?
            .map_err(|e| ApiError::provider(format!("Amazon refused to issue a sign-in code: {e}")))?
    };

    let id = uuid::Uuid::new_v4().to_string();
    let view = DeviceCodeSession {
        session_id: id.clone(),
        status: DeviceStatus::Pending,
        public_code: pair.public_code.clone(),
        verification_url: pair.verification_url.clone(),
        expires_at: time::fmt(requested_at + Duration::seconds(pair.expires_in as i64)),
        account: None,
        message: None,
    };
    let cancel = app.shutdown.child_token();
    app.logins.prune();
    if let Ok(mut m) = app.logins.device.lock() {
        m.insert(id.clone(), DeviceState { view: view.clone(), cancel: cancel.clone(), created: Instant::now() });
    }
    let deadline = requested + StdDuration::from_secs(pair.expires_in);
    tokio::spawn(poll_device_code(app.clone(), id, locale, serial, pair, deadline, cancel, actor));
    Ok(view)
}

/// Poll Amazon until the user confirms the code, the pair expires, or the session is
/// cancelled. Honours Amazon's polling interval and its backoff requests.
#[allow(clippy::too_many_arguments)]
async fn poll_device_code(
    app: AppState,
    id: String,
    locale: Locale,
    serial: String,
    pair: CodePair,
    deadline: Instant,
    cancel: CancellationToken,
    actor: Actor,
) {
    let interval = StdDuration::from_secs(pair.polling_interval.max(1));
    let mut wait = interval;
    let mut backoffs: u32 = 0;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        if Instant::now() >= deadline {
            app.logins.update_device(&id, |v| {
                v.status = DeviceStatus::Expired;
                v.message = Some("The code expired before it was confirmed".into());
            });
            return;
        }
        let poll = {
            let (l, s, p) = (locale.clone(), serial.clone(), pair.clone());
            isolate(async move { device_code::poll_code_pair_registration(&l, &s, &p, backoffs).await }).await
        };
        // Cancelled while the poll was in flight: never add the account. If Amazon
        // registered the device in that moment, undo the registration (best effort).
        if cancel.is_cancelled() {
            if let Ok(Ok(CodePairPoll::Registered(reg))) = poll {
                if let Ok((_, json)) = account_json(*reg, locale.clone(), serial.clone()).await {
                    if let Ok(account) = serde_json::from_value::<rust_core::api::auth::Account>(json) {
                        if let Err(e) = rust_core::api::auth::deregister_device(&account).await {
                            tracing::warn!("Could not deregister a device registered after its sign-in was cancelled: {e}");
                        }
                    }
                }
            }
            return;
        }
        match poll {
            Ok(Ok(CodePairPoll::Pending)) => {
                backoffs = 0;
                wait = interval;
            }
            Ok(Ok(CodePairPoll::Backoff(secs))) => {
                backoffs += 1;
                wait = StdDuration::from_secs(secs.max(1));
            }
            Ok(Ok(CodePairPoll::Registered(reg))) => {
                let result = match account_json(*reg, locale.clone(), serial.clone()).await {
                    Ok((account_id, json)) => {
                        save_audible_account(&app, &account_id, &json, &actor).await.map_err(|e| format!("{e:#}"))
                    }
                    Err(e) => Err(e),
                };
                app.logins.update_device(&id, |v| match result {
                    Ok(view) => {
                        v.status = DeviceStatus::Registered;
                        v.account = Some(view);
                    }
                    Err(e) => {
                        v.status = DeviceStatus::Error;
                        v.message = Some(format!("Signed in, but saving the account failed: {e}"));
                    }
                });
                return;
            }
            Ok(Err(e)) => {
                tracing::warn!("Device-code sign-in failed: {e}");
                app.logins.update_device(&id, |v| {
                    v.status = DeviceStatus::Error;
                    v.message = Some(e.to_string());
                });
                return;
            }
            Err(e) => {
                app.logins.update_device(&id, |v| {
                    v.status = DeviceStatus::Error;
                    v.message = Some(e);
                });
                return;
            }
        }
    }
}

pub fn start_external(app: &AppState, locale_code: &str) -> Result<(String, String), ApiError> {
    let locale = locale(locale_code)?;
    let serial = generate_device_serial();
    let pkce = PkceChallenge::generate().map_err(|e| ApiError::internal(e.to_string()))?;
    let url = generate_authorization_url(&locale, &serial, &pkce, &OAuthState::generate())
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let id = uuid::Uuid::new_v4().to_string();
    app.logins.prune();
    if let Ok(mut m) = app.logins.external.lock() {
        m.insert(id.clone(), ExternalState { locale, serial, verifier: pkce.verifier, created: Instant::now() });
    }
    Ok((id, url))
}

/// The Amazon domain a locale signs in on (mirrors `generate_authorization_url`).
fn amazon_domain(country: &str) -> &'static str {
    match country {
        "uk" => "amazon.co.uk",
        "de" => "amazon.de",
        "fr" => "amazon.fr",
        "ca" => "amazon.ca",
        "au" => "amazon.com.au",
        "it" => "amazon.it",
        "es" => "amazon.es",
        "in" => "amazon.in",
        "jp" => "amazon.co.jp",
        "br" => "amazon.com.br",
        _ => "amazon.com",
    }
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// The pasted URL must be the `/ap/maplanding` page Amazon redirected to, over https,
/// on the locale's Amazon (or Audible) domain — never an arbitrary URL.
pub fn validate_maplanding(url: &str, locale: &Locale) -> Result<(), ApiError> {
    let bad = || {
        ApiError::invalid_field(
            "responseUrl",
            "paste the full address of the page Amazon showed after signing in (it contains /ap/maplanding)",
        )
    };
    let parsed = url::Url::parse(url.trim()).map_err(|_| bad())?;
    if parsed.scheme() != "https" {
        return Err(bad());
    }
    let host = parsed.host_str().ok_or_else(bad)?.to_ascii_lowercase();
    let ok_host = host_matches(&host, amazon_domain(&locale.country_code)) || host_matches(&host, &locale.domain);
    if !ok_host || parsed.path() != "/ap/maplanding" {
        return Err(bad());
    }
    Ok(())
}

pub async fn complete_external(app: &AppState, id: &str, response_url: &str, actor: &Actor) -> Result<AccountView, ApiError> {
    app.logins.prune();
    let (locale, serial, verifier) = {
        let m = app.logins.external.lock().map_err(|_| ApiError::internal("login sessions unavailable"))?;
        let s = m.get(id).ok_or_else(|| ApiError::not_found("Sign-in session not found or expired"))?;
        (s.locale.clone(), s.serial.clone(), s.verifier.clone())
    };
    validate_maplanding(response_url, &locale)?;
    let code = parse_authorization_callback(response_url.trim())
        .map_err(|e| ApiError::provider_rejected(format!("Could not read the sign-in response: {e}")))?;
    let pkce = PkceChallenge { verifier, challenge: String::new(), method: "S256".into() };
    let reg = exchange_authorization_code(&locale, &code, &serial, &pkce)
        .await
        .map_err(|e| ApiError::provider(format!("Amazon refused the sign-in: {e}")))?;
    let (account_id, json) = account_json(reg, locale, serial).await.map_err(ApiError::internal)?;
    let view = save_audible_account(app, &account_id, &json, actor).await?;
    if let Ok(mut m) = app.logins.external.lock() {
        m.remove(id);
    }
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The API key: admin, no person.
    const ADMIN: Actor = Actor { user_id: None, admin: true };

    /// An Audible account's JSON as a sign-in saves it, registered as device `serial`.
    fn account(serial: &str, provider: &str) -> Value {
        use rust_core::api::auth::{AccessToken, Account, Identity};
        let mut a = Account::new("amzn1.account.X:us".into()).unwrap();
        // Valid for a day, so the sync a save starts doesn't try to refresh it.
        let token = AccessToken { token: "t".into(), expires_at: chrono::Utc::now() + Duration::days(1) };
        let locale = Locale::from_country_code("us").unwrap();
        let mut identity = Identity::new(token, "r".into(), "k".into(), "adp".into(), locale);
        identity.device_serial_number = serial.into();
        a.identity = Some(identity);
        let mut v = serde_json::to_value(&a).unwrap();
        v["provider"] = Value::from(provider);
        v
    }

    /// Only a sign-in that replaces an existing account's registration with a new device
    /// forgets its licence refusals; a first sign-in (also after removing the account) or
    /// the same device again forgets nothing.
    #[tokio::test]
    async fn only_a_new_registration_of_an_existing_account_forgets_licence_refusals() {
        let (app, _dir) = crate::test_support::test_app().await;
        let id = "amzn1.account.X:us";
        let refuse = || async {
            let until = time::fmt(time::now() + Duration::days(3));
            sqlx::query("INSERT OR REPLACE INTO title_backoff (book_id, account_id, level, until) VALUES ('B1', ?, 2, ?)")
                .bind(id)
                .bind(&until)
                .execute(&app.db)
                .await
                .unwrap();
            accounts::ensure_pacing(&app.db, "amzn1.account.X").await.unwrap();
            sqlx::query("UPDATE licence_pacing SET cooldown_until = ?, cooldown_level = 2 WHERE pacing_key = 'amzn1.account.X'")
                .bind(&until)
                .execute(&app.db)
                .await
                .unwrap();
        };
        let refusals = || async {
            let backoffs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM title_backoff").fetch_one(&app.db).await.unwrap();
            let (cooldown, level): (Option<String>, i64) =
                sqlx::query_as("SELECT cooldown_until, cooldown_level FROM licence_pacing WHERE pacing_key = 'amzn1.account.X'")
                    .fetch_one(&app.db)
                    .await
                    .unwrap();
            (backoffs, cooldown.is_some(), level)
        };
        let reregistrations = || async {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history WHERE event = 'accountAdded' AND data LIKE '%reregistered%'")
                .fetch_one(&app.db)
                .await
                .unwrap();
            n
        };

        refuse().await;
        save_audible_account(&app, id, &account("A", "audible"), &ADMIN).await.unwrap();
        assert_eq!(refusals().await, (1, true, 2), "a first sign-in replaces nothing");
        save_audible_account(&app, id, &account("A", "audible"), &ADMIN).await.unwrap();
        assert_eq!(refusals().await, (1, true, 2), "the same device");
        assert_eq!(reregistrations().await, 0);

        save_audible_account(&app, id, &account("B", "audible"), &ADMIN).await.unwrap();
        assert_eq!(refusals().await, (0, false, 2), "a new device: backoffs and cooldown go, the level stays");
        assert_eq!(reregistrations().await, 1);

        // Removed and added again: a throttle must not be forgotten.
        refuse().await;
        rust_core::storage::accounts::delete_account(app.core.pool(), id).await.unwrap();
        sqlx::query("DELETE FROM account_state").execute(&app.db).await.unwrap();
        save_audible_account(&app, id, &account("C", "audible"), &ADMIN).await.unwrap();
        assert_eq!(refusals().await, (1, true, 2));
        assert_eq!(reregistrations().await, 1);
    }

    /// Multi-user: someone else's sign-in to an account is refused before it can replace
    /// the registration, so it forgets none of the account's licence refusals.
    #[tokio::test]
    async fn another_users_new_registration_forgets_nothing() {
        let (app, _dir) = crate::test_support::test_app().await;
        let id = "amzn1.account.X:us";
        save_audible_account(&app, id, &account("A", "audible"), &ADMIN).await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, role) VALUES (1, 'kai', 'x', 't', 'admin'), (2, 'mom', 'x', 't', 'member');
             INSERT OR REPLACE INTO account_owners (account_id, user_id, created_at) VALUES ('amzn1.account.X:us', 1, 't');
             INSERT INTO title_backoff (book_id, account_id, level, until) VALUES ('B1', 'amzn1.account.X:us', 1, '2999-01-01T00:00:00.000Z');",
        )
        .execute(&app.db)
        .await
        .unwrap();

        // Unreadable as an account, so the refusal's clean-up has no device to deregister
        // (the test stays offline).
        let mut theirs = account("B", "audible");
        theirs.as_object_mut().unwrap().remove("account_id");
        let mom = Actor { user_id: Some(2), admin: false };
        let err = save_audible_account(&app, id, &theirs, &mom).await.unwrap_err();
        assert!(err.downcast_ref::<accounts::ClaimRefused>().is_some(), "{err:#}");
        let backoffs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM title_backoff").fetch_one(&app.db).await.unwrap();
        assert_eq!(backoffs, 1);
        let stored = accounts::load_json(&app, id).await.unwrap().unwrap();
        assert_eq!(
            stored.pointer("/identity/device_serial_number").and_then(Value::as_str),
            Some("A"),
            "the owner's registration stays"
        );
    }

    #[test]
    fn only_a_replaced_audible_device_is_deregistered() {
        let old = device_to_deregister(&account("A", "audible"), &account("B", "audible")).expect("a replaced device");
        assert_eq!(old.identity.unwrap().device_serial_number, "A", "the old device, not the new one");
        // The same serial is the device just registered: never deregister it.
        assert!(device_to_deregister(&account("A", "audible"), &account("A", "audible")).is_none());
        assert!(device_to_deregister(&account("A", "chirp"), &account("B", "chirp")).is_none());
        assert!(device_to_deregister(&account("", "audible"), &account("B", "audible")).is_none());
    }

    #[test]
    fn maplanding_urls_are_checked_strictly() {
        let us = Locale::from_country_code("us").unwrap();
        let de = Locale::from_country_code("de").unwrap();
        let ok = "https://www.amazon.com/ap/maplanding?openid.oa2.authorization_code=abc";
        assert!(validate_maplanding(ok, &us).is_ok());
        assert!(validate_maplanding("https://www.amazon.de/ap/maplanding?x=1", &de).is_ok());

        for bad in [
            "http://www.amazon.com/ap/maplanding?x=1",
            "https://www.amazon.com.evil.example/ap/maplanding?x=1",
            "https://evilamazon.com/ap/maplanding?x=1",
            "https://www.amazon.com/ap/signin?x=1",
            "https://www.amazon.de/ap/maplanding?x=1",
            "not a url",
        ] {
            assert!(validate_maplanding(bad, &us).is_err(), "{bad}");
        }
    }
}
