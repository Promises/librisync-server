//! Notifications ("Connect"): Sonarr-style webhooks, Apprise, and Audiobookshelf
//! library scans.
//!
//! Deliveries run in the background; a failure is recorded on the notification
//! (`lastResult`) and surfaces as a health warning, never as an error in the action
//! that triggered it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration as StdDuration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::error::ApiError;
use crate::history::{HistoryItem, EVENTS};
use crate::state::App;
use crate::time;

pub const MASK: &str = "********";
const ABS_SCAN_INTERVAL: StdDuration = StdDuration::from_secs(60);
const TIMEOUT: StdDuration = StdDuration::from_secs(15);

/// Events a notification may subscribe to: history events plus health changes.
pub fn is_known_event(e: &str) -> bool {
    EVENTS.contains(&e) || matches!(e, "health" | "healthRestored")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Webhook,
    Apprise,
    Audiobookshelf,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Webhook => "webhook",
            Kind::Apprise => "apprise",
            Kind::Audiobookshelf => "audiobookshelf",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "webhook" => Some(Kind::Webhook),
            "apprise" => Some(Kind::Apprise),
            "audiobookshelf" => Some(Kind::Audiobookshelf),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastResult {
    pub ok: bool,
    pub time: String,
    pub message: Option<String>,
}

/// `Notification` in API.md.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    #[serde(default)]
    pub id: i64,
    pub kind: Kind,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub events: Option<Vec<String>>,
    pub config: Value,
    #[serde(default, skip_deserializing)]
    pub last_result: Option<LastResult>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookConfig {
    pub url: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub headers: Vec<Header>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

fn default_method() -> String {
    "POST".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppriseConfig {
    pub server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stateless_urls: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbsConfig {
    pub url: String,
    pub api_key: String,
    pub library_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
}

/// Header names whose values are treated as secrets.
fn is_secret_header(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    ["auth", "token", "key", "secret", "cookie", "password"].iter().any(|s| k.contains(s))
}

/// Replace secret values with [`MASK`] for API responses.
///
/// A webhook's whole URL is a secret (Discord, Slack and most "incoming webhook" URLs
/// carry their token in the path or query), as are Apprise's configuration key and
/// stateless URLs (each URL embeds the target service's credentials).
pub fn mask(kind: Kind, config: &mut Value) {
    let set = |v: &mut Value, field: &str| {
        if let Some(f) = v.get_mut(field) {
            if f.as_str().is_some_and(|s| !s.is_empty()) {
                *f = json!(MASK);
            }
        }
    };
    match kind {
        Kind::Webhook => {
            set(config, "url");
            set(config, "password");
            if let Some(headers) = config.get_mut("headers").and_then(Value::as_array_mut) {
                for h in headers {
                    let secret = h.get("key").and_then(Value::as_str).is_some_and(is_secret_header);
                    if secret {
                        set(h, "value");
                    }
                }
            }
        }
        Kind::Apprise => {
            set(config, "configKey");
            set(config, "statelessUrls");
        }
        Kind::Audiobookshelf => set(config, "apiKey"),
    }
}

/// The field holding the address a notification's secrets are sent to.
fn endpoint_field(kind: Kind) -> &'static str {
    match kind {
        Kind::Webhook | Kind::Audiobookshelf => "url",
        Kind::Apprise => "serverUrl",
    }
}

/// Scheme, host and port of a URL: where its credentials end up. An address without a
/// scheme is read as http, as [`normalize_abs_url`] reads it.
fn origin_of(url: &str) -> Option<(String, String, Option<u16>)> {
    let url = url.trim();
    let u = if url.contains("://") { url::Url::parse(url) } else { url::Url::parse(&format!("http://{url}")) }.ok()?;
    Some((u.scheme().to_string(), u.host_str()?.to_ascii_lowercase(), u.port_or_known_default()))
}

/// Where the client sent [`MASK`] back, keep the stored secret — but only while the
/// secrets still go to the same server. A changed address (or no stored copy) needs
/// every secret entered again; otherwise anyone who can edit a notification could
/// point it at their own server and receive the stored password, key or URL.
pub fn unmask(kind: Kind, config: &mut Value, stored: Option<&Value>) -> Result<(), ApiError> {
    let field_path = |f: &str| format!("config.{f}");
    let endpoint = endpoint_field(kind);
    let stored_endpoint = stored.and_then(|s| s.get(endpoint)).and_then(Value::as_str);
    // A masked endpoint (the webhook URL) is itself kept from the stored copy.
    if config.get(endpoint).and_then(Value::as_str) == Some(MASK) {
        match stored_endpoint {
            Some(url) => config[endpoint] = json!(url),
            None => return Err(ApiError::invalid_field(&field_path(endpoint), "enter the address")),
        }
    }
    let new_endpoint = config.get(endpoint).and_then(Value::as_str).unwrap_or_default();
    let same_server = match stored_endpoint {
        Some(old) => origin_of(old).is_some_and(|o| Some(o) == origin_of(new_endpoint)),
        None => false,
    };
    let reenter = |field: &str| {
        ApiError::invalid_field(&field_path(field), "the address changed; enter this secret again")
    };

    let keep = |v: &mut Value, field: &str| -> Result<(), ApiError> {
        if v.get(field).and_then(Value::as_str) == Some(MASK) {
            if !same_server {
                return Err(reenter(field));
            }
            v[field] = stored.and_then(|s| s.get(field)).cloned().unwrap_or(Value::Null);
        }
        Ok(())
    };
    match kind {
        Kind::Webhook => {
            keep(config, "password")?;
            let old_headers: HashMap<String, Value> = stored
                .and_then(|s| s.get("headers"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|h| Some((h.get("key")?.as_str()?.to_string(), h.get("value")?.clone())))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(headers) = config.get_mut("headers").and_then(Value::as_array_mut) {
                for h in headers {
                    if h.get("value").and_then(Value::as_str) == Some(MASK) {
                        if !same_server {
                            return Err(reenter("headers"));
                        }
                        let key = h.get("key").and_then(Value::as_str).unwrap_or_default().to_string();
                        h["value"] = old_headers.get(&key).cloned().unwrap_or(Value::Null);
                    }
                }
            }
        }
        Kind::Apprise => {
            keep(config, "configKey")?;
            keep(config, "statelessUrls")?;
        }
        Kind::Audiobookshelf => keep(config, "apiKey")?,
    }
    Ok(())
}

/// May a masked Audiobookshelf API key stored with `stored_url` be sent to `url`?
pub fn same_server(stored_url: &str, url: &str) -> bool {
    origin_of(stored_url).is_some_and(|o| Some(o) == origin_of(url))
}

fn check_url(field: &str, url: &str) -> Result<(), ApiError> {
    match url::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host().is_some() => Ok(()),
        _ => Err(ApiError::invalid_field(field, "must be an http(s) URL")),
    }
}

/// Validate a notification and normalise its config to the typed shape. `stored` is the
/// saved config being replaced, if any: an Audiobookshelf address that is unchanged from
/// it is only cleaned of a trailing `/api` ([`saved_abs_base`]), never rewritten.
pub fn validate(n: &mut Notification, stored: Option<&Value>) -> Result<(), ApiError> {
    if n.name.trim().is_empty() {
        return Err(ApiError::invalid_field("name", "must not be empty"));
    }
    if let Some(events) = &n.events {
        if let Some(bad) = events.iter().find(|e| !is_known_event(e)) {
            return Err(ApiError::invalid_field("events", format!("unknown event {bad}")));
        }
    }
    let bad_config = |e: serde_json::Error| ApiError::invalid_field("config", e.to_string());
    n.config = match n.kind {
        Kind::Webhook => {
            let mut c: WebhookConfig = serde_json::from_value(n.config.clone()).map_err(bad_config)?;
            check_url("config.url", &c.url)?;
            c.method = c.method.to_ascii_uppercase();
            if !matches!(c.method.as_str(), "POST" | "PUT") {
                return Err(ApiError::invalid_field("config.method", "must be POST or PUT"));
            }
            if c.headers.iter().any(|h| h.key.trim().is_empty()) {
                return Err(ApiError::invalid_field("config.headers", "header names must not be empty"));
            }
            serde_json::to_value(c).map_err(bad_config)?
        }
        Kind::Apprise => {
            let c: AppriseConfig = serde_json::from_value(n.config.clone()).map_err(bad_config)?;
            check_url("config.serverUrl", &c.server_url)?;
            let has_key = c.config_key.as_deref().is_some_and(|k| !k.trim().is_empty());
            let has_urls = c.stateless_urls.as_deref().is_some_and(|k| !k.trim().is_empty());
            if !has_key && !has_urls {
                return Err(ApiError::invalid_field("config.configKey", "set a configuration key or stateless URLs"));
            }
            serde_json::to_value(c).map_err(bad_config)?
        }
        Kind::Audiobookshelf => {
            let mut c: AbsConfig = serde_json::from_value(n.config.clone()).map_err(bad_config)?;
            let saved = stored.and_then(|s| s.get("url")).and_then(Value::as_str);
            c.url = abs_base(&c.url, saved).map_err(|e| ApiError::invalid_field("config.url", e))?;
            if c.api_key.trim().is_empty() {
                return Err(ApiError::invalid_field("config.apiKey", "must not be empty"));
            }
            if c.library_id.trim().is_empty() {
                return Err(ApiError::invalid_field("config.libraryId", "must not be empty"));
            }
            n.events = None;
            serde_json::to_value(c).map_err(bad_config)?
        }
    };
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    kind: String,
    name: String,
    enabled: bool,
    events: Option<String>,
    config: String,
    last_ok: Option<bool>,
    last_time: Option<String>,
    last_message: Option<String>,
}

impl Row {
    fn into_notification(self) -> Option<Notification> {
        Some(Notification {
            id: self.id,
            kind: Kind::parse(&self.kind)?,
            name: self.name,
            enabled: self.enabled,
            events: self.events.and_then(|e| serde_json::from_str(&e).ok()),
            config: serde_json::from_str(&self.config).unwrap_or(Value::Null),
            last_result: match (self.last_ok, self.last_time) {
                (Some(ok), Some(time)) => Some(LastResult { ok, time, message: self.last_message }),
                _ => None,
            },
        })
    }
}

const COLS: &str = "id, kind, name, enabled, events, config, last_ok, last_time, last_message";

pub async fn list(pool: &SqlitePool) -> sqlx::Result<Vec<Notification>> {
    let rows: Vec<Row> = sqlx::query_as(&format!("SELECT {COLS} FROM notifications ORDER BY id"))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().filter_map(Row::into_notification).collect())
}

pub async fn get(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Notification>> {
    let row: Option<Row> = sqlx::query_as(&format!("SELECT {COLS} FROM notifications WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(Row::into_notification))
}

pub async fn insert(pool: &SqlitePool, n: &Notification) -> sqlx::Result<i64> {
    Ok(sqlx::query("INSERT INTO notifications (kind, name, enabled, events, config) VALUES (?, ?, ?, ?, ?)")
        .bind(n.kind.as_str())
        .bind(n.name.trim())
        .bind(n.enabled)
        .bind(n.events.as_ref().map(|e| json!(e).to_string()))
        .bind(n.config.to_string())
        .execute(pool)
        .await?
        .last_insert_rowid())
}

pub async fn update(pool: &SqlitePool, n: &Notification) -> sqlx::Result<bool> {
    Ok(sqlx::query("UPDATE notifications SET kind = ?, name = ?, enabled = ?, events = ?, config = ? WHERE id = ?")
        .bind(n.kind.as_str())
        .bind(n.name.trim())
        .bind(n.enabled)
        .bind(n.events.as_ref().map(|e| json!(e).to_string()))
        .bind(n.config.to_string())
        .bind(n.id)
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

pub async fn delete(pool: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM notifications WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

async fn record_result(pool: &SqlitePool, id: i64, result: &Result<String, String>) {
    let (ok, msg) = match result {
        Ok(m) => (true, Some(m.clone())),
        Err(e) => (false, Some(e.clone())),
    };
    if let Err(e) = sqlx::query("UPDATE notifications SET last_ok = ?, last_time = ?, last_message = ? WHERE id = ?")
        .bind(ok)
        .bind(time::now_str())
        .bind(msg)
        .bind(id)
        .execute(pool)
        .await
    {
        tracing::warn!("Could not record a notification result: {e}");
    }
}

/// What a webhook or Apprise message is about.
#[derive(Debug, Clone)]
pub struct Message {
    pub event_type: String,
    pub message: String,
    pub account: Option<Value>,
    pub book: Option<Value>,
}

pub struct Notifier {
    http: reqwest::Client,
    abs: Mutex<HashMap<i64, AbsScanState>>,
}

#[derive(Default)]
struct AbsScanState {
    last: Option<Instant>,
    pending: bool,
}

impl Notifier {
    pub fn new(http: reqwest::Client) -> Self {
        Self { http, abs: Mutex::new(HashMap::new()) }
    }

    /// Fan a history event out to every subscribed notification (in the background).
    pub async fn dispatch(&self, app: &App, item: &HistoryItem) {
        let Ok(all) = list(&app.db).await else { return };
        let targets: Vec<Notification> = all
            .into_iter()
            .filter(|n| n.enabled)
            .filter(|n| match n.kind {
                Kind::Audiobookshelf => rescans_library(item),
                _ => match &n.events {
                    Some(events) => events.iter().any(|x| x == &item.event),
                    None => sent_by_default(item),
                },
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let msg = message_for(app, item).await;
        for n in targets {
            self.spawn_send(app, n, msg.clone());
        }
    }

    /// Fan out an event that isn't a history item (health changes).
    pub async fn dispatch_raw(&self, app: &App, event_type: &str, message: &str) {
        let Ok(all) = list(&app.db).await else { return };
        let msg = Message { event_type: event_type.into(), message: message.into(), account: None, book: None };
        for n in all.into_iter().filter(|n| n.enabled && n.kind != Kind::Audiobookshelf) {
            if n.events.as_ref().is_none_or(|e| e.iter().any(|x| x == event_type)) {
                self.spawn_send(app, n, msg.clone());
            }
        }
    }

    fn spawn_send(&self, app: &App, n: Notification, msg: Message) {
        let Some(app) = app.self_arc() else { return };
        tokio::spawn(async move {
            if n.kind == Kind::Audiobookshelf {
                app.notifier.request_abs_scan(&app, n).await;
                return;
            }
            let result = app.notifier.send(&app, &n, &msg).await;
            if let Err(e) = &result {
                tracing::warn!("Notification '{}' failed: {e}", n.name);
            }
            record_result(&app.db, n.id, &result).await;
        });
    }

    /// Deliver one message now. Used for real events and for the test endpoint.
    pub async fn send(&self, app: &App, n: &Notification, msg: &Message) -> Result<String, String> {
        match n.kind {
            Kind::Webhook => {
                let c: WebhookConfig = serde_json::from_value(n.config.clone()).map_err(|e| e.to_string())?;
                let settings = app.settings();
                let mut body = json!({
                    "eventType": msg.event_type,
                    "instanceName": settings.general.instance_name,
                    "applicationUrl": app.external_url().unwrap_or_default(),
                    "time": time::now_str(),
                    "message": msg.message,
                });
                if let Some(a) = &msg.account {
                    body["account"] = a.clone();
                }
                if let Some(b) = &msg.book {
                    body["book"] = b.clone();
                }
                let mut req = if c.method == "PUT" { self.http.put(&c.url) } else { self.http.post(&c.url) };
                req = req.timeout(TIMEOUT).json(&body);
                for h in &c.headers {
                    req = req.header(h.key.as_str(), h.value.as_str());
                }
                if let Some(user) = c.username.as_deref().filter(|u| !u.is_empty()) {
                    req = req.basic_auth(user, c.password.as_deref());
                }
                let resp = req.send().await.map_err(|e| format!("Webhook request failed: {e}"))?;
                let status = resp.status();
                if status.is_success() {
                    Ok(format!("HTTP {}", status.as_u16()))
                } else {
                    Err(format!("Webhook answered HTTP {}", status.as_u16()))
                }
            }
            Kind::Apprise => {
                let c: AppriseConfig = serde_json::from_value(n.config.clone()).map_err(|e| e.to_string())?;
                let settings = app.settings();
                let base = c.server_url.trim_end_matches('/');
                let mut body = json!({
                    "title": format!("{}: {}", settings.general.instance_name, event_title(&msg.event_type)),
                    "body": msg.message,
                    "type": if msg.event_type.contains("Failed") || msg.event_type == "health" { "failure" } else { "info" },
                });
                let url = match c.config_key.as_deref().filter(|k| !k.trim().is_empty()) {
                    Some(key) => {
                        if let Some(tags) = c.tags.as_deref().filter(|t| !t.trim().is_empty()) {
                            body["tag"] = json!(tags);
                        }
                        format!("{base}/notify/{}", urlencoding::encode(key.trim()))
                    }
                    None => {
                        body["urls"] = json!(c.stateless_urls.unwrap_or_default());
                        format!("{base}/notify")
                    }
                };
                let resp = self
                    .http
                    .post(url)
                    .timeout(TIMEOUT)
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| format!("Apprise request failed: {e}"))?;
                let status = resp.status();
                if status.is_success() {
                    Ok(format!("HTTP {}", status.as_u16()))
                } else {
                    Err(format!("Apprise answered HTTP {}", status.as_u16()))
                }
            }
            Kind::Audiobookshelf => {
                let c: AbsConfig = serde_json::from_value(n.config.clone()).map_err(|e| e.to_string())?;
                let libs = abs_libraries(&self.http, &c.url, &c.api_key).await?;
                match libs.iter().find(|l| l.id == c.library_id) {
                    Some(l) => Ok(format!("Connected; library '{}' found", l.name)),
                    None => Err("Connected, but the library id was not found".into()),
                }
            }
        }
    }

    /// Scan an Audiobookshelf library, at most once per minute per notification: a
    /// request inside the minute schedules one scan at its end.
    async fn request_abs_scan(&self, app: &App, n: Notification) {
        let wait = {
            let Ok(mut map) = self.abs.lock() else { return };
            let st = map.entry(n.id).or_default();
            if st.pending {
                return;
            }
            let wait = st
                .last
                .map(|l| ABS_SCAN_INTERVAL.saturating_sub(l.elapsed()))
                .unwrap_or_default();
            st.pending = true;
            wait
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        if let Ok(mut map) = self.abs.lock() {
            let st = map.entry(n.id).or_default();
            st.pending = false;
            st.last = Some(Instant::now());
        }
        let result = abs_scan(&self.http, &n).await;
        if let Err(e) = &result {
            tracing::warn!("Audiobookshelf scan for '{}' failed: {e}", n.name);
        }
        record_result(&app.db, n.id, &result).await;
    }
}

/// A `supplement` event's status and whether it kept a PDF already there.
fn supplement_result(item: &HistoryItem) -> (Option<&str>, bool) {
    let data = item.data.as_ref();
    let status = data.and_then(|d| d.get("status")).and_then(Value::as_str);
    let kept = data.and_then(|d| d.get("keptExisting")).and_then(Value::as_bool).unwrap_or(false);
    (status, kept)
}

/// Events that put new files in the library, so Audiobookshelf should scan: a book, or
/// a PDF newly saved beside a book downloaded earlier (ABS adds it to that book as its
/// ebook). A PDF that was already there changes nothing.
fn rescans_library(item: &HistoryItem) -> bool {
    match item.event.as_str() {
        "download" => true,
        "supplement" => supplement_result(item) == (Some("saved"), false),
        _ => false,
    }
}

/// What a notification that picked no events (`events: null`, "everything") is sent.
/// Every event, except the PDF back-fill's routine results: one per downloaded book, so
/// "Audible has no PDF for …" and "already in its folder" would bury the rest. A newly
/// saved or failed PDF is still sent; subscribing to `supplement` explicitly sends all.
fn sent_by_default(item: &HistoryItem) -> bool {
    match item.event.as_str() {
        "supplement" => matches!(supplement_result(item), (Some("saved"), false) | (Some("failed"), _)),
        _ => true,
    }
}

fn event_title(event: &str) -> &'static str {
    match event {
        "test" => "Test",
        "bookAdded" => "New book",
        "grab" => "Downloading",
        "download" => "Downloaded",
        "downloadFailed" => "Download failed",
        "supplement" => "PDF supplement",
        "licenceDenied" => "Licence denied",
        "licenceThrottled" => "Licence throttled",
        "syncCompleted" => "Sync completed",
        "syncFailed" => "Sync failed",
        "accountAdded" => "Account added",
        "accountRemoved" => "Account removed",
        "authExpired" => "Sign-in expired",
        "health" => "Health issue",
        "healthRestored" => "Health restored",
        _ => "Event",
    }
}

async fn message_for(app: &App, item: &HistoryItem) -> Message {
    let mut account = None;
    if let Some(id) = &item.account_id {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT COALESCE(a.provider, 'audible'), COALESCE(s.display_name, a.account_name)
             FROM core.Accounts a LEFT JOIN account_state s ON s.account_id = a.account_id WHERE a.account_id = ?")
                .bind(id)
                .fetch_optional(&app.db)
                .await
                .ok()
                .flatten();
        account = Some(match row {
            Some((provider, name)) => json!({ "id": id, "provider": provider, "name": name }),
            None => json!({ "id": id }),
        });
    }
    let mut book = None;
    if let Some(id) = &item.book_id {
        book = Some(match crate::books::get(&app.db, id, app.settings().audible.include_plus_catalog).await.ok().flatten() {
            Some(b) => json!({
                "id": b.id, "title": b.title, "authors": b.authors, "series": b.series,
                "seriesSequence": b.series_sequence, "outputPath": b.output_path,
            }),
            None => json!({ "id": id, "title": item.title }),
        });
    }
    Message { event_type: item.event.clone(), message: item.message.clone(), account, book }
}

/// Path segments of Audiobookshelf's web client. A URL copied from the browser carries
/// one (`/library/<id>/bookshelf`), and everything from it on is not part of the server's
/// base address.
const ABS_CLIENT_ROUTES: [&str; 10] =
    ["library", "item", "collection", "playlist", "author", "series", "audiobook", "config", "login", "account"];

const INVALID_ABS_URL: &str = "must be an http(s) address, for example http://localhost:13378 or https://abs.example.com";

/// The Audiobookshelf base URL in what someone entered: surrounding space, query and
/// fragment dropped; `http://` added to a bare `host:port`; the API root (`/api…`) or a
/// browser route (`/library/…`, `/item/…`, …) cut off, keeping a reverse-proxy prefix
/// (`/audiobookshelf`) and any `user:password@`; no trailing slash. Otherwise `…/api`
/// became `…/api/api/libraries` and a bare 404. Port of Libation's
/// `AudiobookshelfApiService.NormalizeServerUrl` (a6d637c7).
///
/// Only for a newly entered address: a saved one that works may have a proxy prefix that
/// happens to be a route name (`/library`), which this would cut. See [`abs_base`].
pub fn normalize_abs_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("enter the Audiobookshelf server address".into());
    }
    let with_scheme = if trimmed.contains("://") { trimmed.to_string() } else { format!("http://{trimmed}") };
    let mut u = parse_http_url(&with_scheme)?;
    let prefix: Vec<String> = u
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .take_while(|segment| {
            !(segment.eq_ignore_ascii_case("api") || ABS_CLIENT_ROUTES.iter().any(|r| r.eq_ignore_ascii_case(segment)))
        })
        .map(str::to_string)
        .collect();
    u.set_query(None);
    u.set_fragment(None);
    u.set_path(&prefix.join("/"));
    Ok(u.as_str().trim_end_matches('/').to_string())
}

/// A saved Audiobookshelf address as it was saved, minus a trailing `/api` or
/// `/api/libraries…` (requests append `/api/…` themselves, so such an address never
/// worked) and a trailing slash. Nothing else is rewritten: addresses saved before
/// [`normalize_abs_url`] existed keep working exactly as they did.
pub fn saved_abs_base(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    parse_http_url(trimmed)?;
    let base = trimmed.trim_end_matches('/');
    if base.contains(['?', '#']) {
        return Ok(base.to_string());
    }
    let path_start = base.find("://").map_or(0, |i| i + 3);
    let Some(path_at) = base[path_start..].find('/').map(|i| path_start + i) else {
        return Ok(base.to_string());
    };
    // (index of the '/' before the segment, segment)
    let mut segments = Vec::new();
    let mut at = path_at;
    for segment in base[path_at + 1..].split('/') {
        segments.push((at, segment));
        at += segment.len() + 1;
    }
    if let Some(i) = segments.iter().rposition(|(_, s)| s.eq_ignore_ascii_case("api")) {
        let next = segments.get(i + 1).map(|(_, s)| *s);
        if next.is_none_or(|n| n.eq_ignore_ascii_case("libraries")) {
            return Ok(base[..segments[i].0].trim_end_matches('/').to_string());
        }
    }
    Ok(base.to_string())
}

/// The base to use for an Audiobookshelf address `url` given the saved one: unchanged
/// from what was saved → [`saved_abs_base`]; newly entered → [`normalize_abs_url`].
pub fn abs_base(url: &str, saved: Option<&str>) -> Result<String, String> {
    if saved.is_some_and(|s| s.trim() == url.trim()) {
        saved_abs_base(url)
    } else {
        normalize_abs_url(url)
    }
}

fn parse_http_url(url: &str) -> Result<url::Url, String> {
    url::Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty()))
        .ok_or_else(|| INVALID_ABS_URL.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbsLibrary {
    pub id: String,
    pub name: String,
    pub folders: Vec<String>,
}

/// Why a request to Audiobookshelf at `base` didn't get through, saying what to check.
fn abs_unreachable(base: &str, e: &reqwest::Error) -> String {
    if e.is_timeout() {
        format!("Timed out connecting to Audiobookshelf at {base}. Check the server address and that the server is running")
    } else {
        format!("Could not reach Audiobookshelf at {base}. Check the server address, the network, and that the server is running ({e})")
    }
}

/// An HTTP error from Audiobookshelf at `base`. A 404 almost always means the address
/// isn't the server's base URL.
fn abs_status_error(base: &str, status: reqwest::StatusCode) -> String {
    if status == reqwest::StatusCode::NOT_FOUND {
        format!("Audiobookshelf answered HTTP 404 at {base}: is that the server's address (as you open it in a browser, without /library/…)?")
    } else {
        format!("Audiobookshelf at {base} answered HTTP {}", status.as_u16())
    }
}

/// The libraries of the Audiobookshelf server at `base` (resolved by [`abs_base`]).
pub async fn abs_libraries(http: &reqwest::Client, base: &str, api_key: &str) -> Result<Vec<AbsLibrary>, String> {
    let base = base.trim_end_matches('/');
    let resp = http
        .get(format!("{base}/api/libraries"))
        .bearer_auth(api_key)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| abs_unreachable(base, &e))?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err("Audiobookshelf rejected the API key".into());
    }
    if !status.is_success() {
        return Err(abs_status_error(base, status));
    }
    let body: Value = resp.json().await.map_err(|e| format!("Unexpected Audiobookshelf response: {e}"))?;
    let libs = body.get("libraries").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(libs
        .iter()
        .filter_map(|l| {
            Some(AbsLibrary {
                id: l.get("id")?.as_str()?.to_string(),
                name: l.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                folders: l
                    .get("folders")
                    .and_then(Value::as_array)
                    .map(|f| {
                        f.iter()
                            .filter_map(|x| x.get("fullPath").and_then(Value::as_str).map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect())
}

async fn abs_scan(http: &reqwest::Client, n: &Notification) -> Result<String, String> {
    let c: AbsConfig = serde_json::from_value(n.config.clone()).map_err(|e| e.to_string())?;
    // A saved address is used as saved; one from before addresses were normalised may
    // still carry a pasted `/api`, which never worked.
    let base = saved_abs_base(&c.url).map_err(|e| format!("Audiobookshelf server address {e}"))?;
    let resp = http
        .post(format!("{base}/api/libraries/{}/scan", urlencoding::encode(&c.library_id)))
        .bearer_auth(&c.api_key)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| abs_unreachable(&base, &e))?;
    let status = resp.status();
    if status.is_success() {
        Ok("Library scan started".into())
    } else if status == reqwest::StatusCode::FORBIDDEN {
        Err("Audiobookshelf refused the scan (the API key's user must be an admin)".into())
    } else {
        Err(abs_status_error(&base, status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Libation's `AudiobookshelfServerUrlTests` cases (a6d637c7).
    #[test]
    fn abs_addresses_are_normalised_to_the_server_base() {
        for (input, expected) in [
            ("http://localhost:13378", "http://localhost:13378"),
            ("http://localhost:13378/", "http://localhost:13378"),
            ("https://abs.example.com", "https://abs.example.com"),
            ("https://abs.example.com/", "https://abs.example.com"),
            ("localhost:13378", "http://localhost:13378"),
            ("http://localhost:13378/audiobookshelf", "http://localhost:13378/audiobookshelf"),
            ("http://localhost:13378/audiobookshelf/", "http://localhost:13378/audiobookshelf"),
            ("http://localhost:13378/library/abc-123", "http://localhost:13378"),
            ("http://localhost:13378/library/abc-123/bookshelf", "http://localhost:13378"),
            ("http://localhost:13378/audiobookshelf/library/abc-123", "http://localhost:13378/audiobookshelf"),
            ("http://localhost:13378/audiobookshelf/library/abc-123/bookshelf", "http://localhost:13378/audiobookshelf"),
            ("https://abs.example.com/item/book-id", "https://abs.example.com"),
            ("https://abs.example.com/collection/col-id", "https://abs.example.com"),
            ("https://abs.example.com/playlist/pl-id", "https://abs.example.com"),
            ("https://abs.example.com/author/au-id", "https://abs.example.com"),
            ("https://abs.example.com/series/se-id", "https://abs.example.com"),
            ("https://abs.example.com/config", "https://abs.example.com"),
            ("https://abs.example.com/login", "https://abs.example.com"),
            ("https://abs.example.com/account", "https://abs.example.com"),
            ("http://localhost:13378/api", "http://localhost:13378"),
            ("http://localhost:13378/api/", "http://localhost:13378"),
            ("http://localhost:13378/api/libraries", "http://localhost:13378"),
            ("http://localhost:13378/audiobookshelf/api/libraries", "http://localhost:13378/audiobookshelf"),
            ("http://localhost:13378/library/abc?foo=bar", "http://localhost:13378"),
            ("http://localhost:13378/library/abc#section", "http://localhost:13378"),
            ("  http://localhost:13378/library/abc  ", "http://localhost:13378"),
            ("http://abs:80", "http://abs"),
        ] {
            assert_eq!(normalize_abs_url(input).as_deref(), Ok(expected), "{input:?}");
        }
        for bad in ["", "   ", "ftp://localhost:13378", "http://"] {
            assert!(normalize_abs_url(bad).is_err(), "{bad:?}");
        }
        // Credentials in the address are kept.
        assert_eq!(
            normalize_abs_url("https://me:secret@abs.example.com/abs/api/libraries").as_deref(),
            Ok("https://me:secret@abs.example.com/abs")
        );
    }

    /// A saved address is used as it was saved: only a trailing `/api…` (which never
    /// worked) is cut. A proxy prefix that looks like a browser route stays.
    #[test]
    fn saved_abs_addresses_are_not_rewritten() {
        for (saved, expected) in [
            ("http://nas:13378/", "http://nas:13378"),
            ("http://nas/library", "http://nas/library"),
            ("http://nas/library/", "http://nas/library"),
            ("https://u:p@nas/Item/abs", "https://u:p@nas/Item/abs"),
            ("http://nas/api/abs", "http://nas/api/abs"),
            ("http://nas/abs/api", "http://nas/abs"),
            ("http://nas/abs/API/", "http://nas/abs"),
            ("http://nas/abs/api/libraries", "http://nas/abs"),
            ("http://nas/api", "http://nas"),
        ] {
            assert_eq!(saved_abs_base(saved).as_deref(), Ok(expected), "{saved:?}");
        }
        assert!(saved_abs_base("nas:13378").is_err());
        // Unchanged from the saved copy: kept; newly entered: normalised.
        assert_eq!(abs_base("http://nas/library", Some("http://nas/library")).as_deref(), Ok("http://nas/library"));
        assert_eq!(abs_base("http://nas/library/x/bookshelf", Some("http://nas/library")).as_deref(), Ok("http://nas"));
        assert_eq!(abs_base("nas:13378/api", None).as_deref(), Ok("http://nas:13378"));

        let mut n = Notification {
            id: 1,
            kind: Kind::Audiobookshelf,
            name: "ABS".into(),
            enabled: true,
            events: None,
            config: json!({"url": "http://nas/library", "apiKey": "k", "libraryId": "l"}),
            last_result: None,
        };
        let stored = n.config.clone();
        validate(&mut n, Some(&stored)).unwrap();
        assert_eq!(n.config["url"], "http://nas/library", "editing another field keeps a working address");
        validate(&mut n, None).unwrap();
        assert_eq!(n.config["url"], "http://nas", "a new connection's address is normalised");
    }

    fn supplement_event(status: &str, kept: bool) -> HistoryItem {
        HistoryItem {
            id: 1,
            time: "2026-12-18T00:00:00Z".into(),
            event: "supplement".into(),
            account_id: None,
            book_id: Some("B1".into()),
            title: Some("Book".into()),
            message: "m".into(),
            data: Some(json!({ "status": status, "keptExisting": kept })),
        }
    }

    /// PDF back-fill reports on every downloaded book; only a new PDF or a failure goes
    /// to "every event" notifications, and only a new PDF rescans Audiobookshelf.
    #[test]
    fn routine_pdf_results_stay_quiet() {
        let saved = supplement_event("saved", false);
        let kept = supplement_event("saved", true);
        let none = supplement_event("none", false);
        let failed = supplement_event("failed", false);
        assert!(sent_by_default(&saved) && sent_by_default(&failed));
        assert!(!sent_by_default(&kept) && !sent_by_default(&none));
        assert!(rescans_library(&saved));
        assert!(!rescans_library(&kept) && !rescans_library(&none) && !rescans_library(&failed));
        let download = HistoryItem { event: "download".into(), data: None, ..saved.clone() };
        assert!(sent_by_default(&download) && rescans_library(&download));
    }

    #[test]
    fn secrets_are_masked_and_restored() {
        let stored = json!({
            "url": "https://hooks.example/x?token=t0k", "method": "POST",
            "headers": [{"key": "Authorization", "value": "Bearer s3cret"}, {"key": "X-Env", "value": "prod"}],
            "username": "u", "password": "p"
        });
        let mut shown = stored.clone();
        mask(Kind::Webhook, &mut shown);
        assert_eq!(shown["url"], MASK, "a webhook URL carries its token");
        assert_eq!(shown["password"], MASK);
        assert_eq!(shown["headers"][0]["value"], MASK);
        assert_eq!(shown["headers"][1]["value"], "prod");
        assert_eq!(shown["username"], "u");

        let mut back = shown.clone();
        unmask(Kind::Webhook, &mut back, Some(&stored)).unwrap();
        assert_eq!(back, stored);

        // Same server, different path: the stored secrets still go to the same place.
        let mut moved = shown.clone();
        moved["url"] = json!("https://hooks.example/y");
        unmask(Kind::Webhook, &mut moved, Some(&stored)).unwrap();
        assert_eq!(moved["password"], "p");

        let abs = json!({"url": "http://abs:80", "apiKey": "k", "libraryId": "l"});
        let mut shown = abs.clone();
        mask(Kind::Audiobookshelf, &mut shown);
        assert_eq!(shown["apiKey"], MASK);
        let mut changed = shown.clone();
        changed["apiKey"] = json!("new");
        unmask(Kind::Audiobookshelf, &mut changed, Some(&abs)).unwrap();
        assert_eq!(changed["apiKey"], "new");

        let apprise = json!({"serverUrl": "http://apprise:8000", "configKey": "k", "statelessUrls": "tgram://bot/chat"});
        let mut shown = apprise.clone();
        mask(Kind::Apprise, &mut shown);
        assert_eq!((shown["configKey"].as_str(), shown["statelessUrls"].as_str()), (Some(MASK), Some(MASK)));
        unmask(Kind::Apprise, &mut shown, Some(&apprise)).unwrap();
        assert_eq!(shown, apprise);
    }

    #[test]
    fn a_stored_secret_is_never_sent_to_a_new_server() {
        let abs = json!({"url": "http://abs:80", "apiKey": "k", "libraryId": "l"});
        let mut evil = json!({"url": "http://evil.example", "apiKey": MASK, "libraryId": "l"});
        let err = unmask(Kind::Audiobookshelf, &mut evil, Some(&abs)).unwrap_err();
        assert_eq!(err.field.as_deref(), Some("config.apiKey"));

        // A different port is a different server too; the default port is not.
        let mut port = json!({"url": "http://abs:8080", "apiKey": MASK, "libraryId": "l"});
        assert!(unmask(Kind::Audiobookshelf, &mut port, Some(&abs)).is_err());
        let mut same = json!({"url": "HTTP://ABS/", "apiKey": MASK, "libraryId": "l"});
        unmask(Kind::Audiobookshelf, &mut same, Some(&abs)).unwrap();
        assert_eq!(same["apiKey"], "k");

        let hook = json!({"url": "https://hooks.example/x", "password": "p", "headers": [{"key": "Authorization", "value": "s"}]});
        let mut evil = json!({"url": "https://evil.example/x", "password": MASK, "headers": []});
        assert_eq!(unmask(Kind::Webhook, &mut evil, Some(&hook)).unwrap_err().field.as_deref(), Some("config.password"));
        let mut evil = json!({"url": "https://evil.example/x", "headers": [{"key": "Authorization", "value": MASK}]});
        assert_eq!(unmask(Kind::Webhook, &mut evil, Some(&hook)).unwrap_err().field.as_deref(), Some("config.headers"));

        let apprise = json!({"serverUrl": "http://apprise:8000", "configKey": "k"});
        let mut evil = json!({"serverUrl": "http://evil:8000", "configKey": MASK});
        assert_eq!(unmask(Kind::Apprise, &mut evil, Some(&apprise)).unwrap_err().field.as_deref(), Some("config.configKey"));

        // Nothing stored (a new notification, or the kind changed): a mask is refused.
        let mut fresh = json!({"url": MASK});
        assert_eq!(unmask(Kind::Webhook, &mut fresh, None).unwrap_err().field.as_deref(), Some("config.url"));
        let mut fresh = json!({"url": "http://abs", "apiKey": MASK, "libraryId": "l"});
        assert!(unmask(Kind::Audiobookshelf, &mut fresh, None).is_err());
        let mut plain = json!({"url": "http://abs", "apiKey": "typed", "libraryId": "l"});
        unmask(Kind::Audiobookshelf, &mut plain, None).unwrap();
    }

    #[test]
    fn validation_normalises_and_rejects() {
        let mut n = Notification {
            id: 0,
            kind: Kind::Webhook,
            name: "Hook".into(),
            enabled: true,
            events: Some(vec!["download".into(), "health".into()]),
            config: json!({"url": "https://example.com/hook", "method": "put"}),
            last_result: None,
        };
        validate(&mut n, None).unwrap();
        assert_eq!(n.config["method"], "PUT");
        assert_eq!(n.config["headers"], json!([]));

        n.events = Some(vec!["nope".into()]);
        assert_eq!(validate(&mut n, None).unwrap_err().field.as_deref(), Some("events"));

        let mut n = Notification {
            kind: Kind::Apprise,
            events: None,
            config: json!({"serverUrl": "http://apprise:8000"}),
            ..n
        };
        assert!(validate(&mut n, None).is_err(), "needs a key or URLs");
        n.config = json!({"serverUrl": "ftp://apprise", "configKey": "k"});
        assert!(validate(&mut n, None).is_err());
        n.config = json!({"serverUrl": "http://apprise:8000", "configKey": "k"});
        validate(&mut n, None).unwrap();
    }
}
