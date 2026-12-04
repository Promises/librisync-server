//! Tailscale detection: when the official `tailscale/tailscale` container runs next to
//! LibriSync and shares its socket, phones pair over the node's Tailscale HTTPS address
//! without anyone typing it in (README "Away from home with Tailscale").
//!
//! tailscaled's LocalAPI is plain HTTP over its unix socket. We read two endpoints,
//! both of which any local user may read (writes need root or the operator, which this
//! process never is):
//!
//! - `GET /localapi/v0/status?peers=false` — `BackendState`, `Self.DNSName`
//!   (`librisync.tail1234.ts.net.`), `CurrentTailnet.{MagicDNSSuffix,MagicDNSEnabled}`
//!   and `CertDomains` (empty until HTTPS certificates are enabled for the tailnet).
//! - `GET /localapi/v0/serve-config` — whether `tailscale serve` terminates HTTPS on
//!   port 443 for that name.
//!
//! Only an HTTPS serve counts: the phone's token then travels encrypted end to end (the
//! tailnet is WireGuard anyway, but the app expects https for anything that isn't a LAN
//! address), and the address is stable. Everything else is reported in health, never
//! acted on. The state is polled in the background ([`run`]) and cached on the app;
//! requests only ever read the cache.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::state::AppState;

/// Where the official container puts tailscaled's socket (`TS_SOCKET`).
pub const DEFAULT_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
/// Polling interval once things are settled (no socket, or HTTPS serve working).
const POLL_SETTLED: Duration = Duration::from_secs(60);
/// Polling interval while Tailscale is there but not usable yet (starting, waiting for
/// its login, no HTTPS): picks up the fix soon after the user makes it.
const POLL_UNSETTLED: Duration = Duration::from_secs(10);
/// One LocalAPI request, connect to last byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Responses larger than this are refused (status without peers is a few kB).
const MAX_RESPONSE: usize = 1024 * 1024;
/// The Host header tailscaled requires on LocalAPI requests.
const LOCALAPI_HOST: &str = "local-tailscaled.sock";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    /// No socket: Tailscale isn't set up for this server.
    #[default]
    Off,
    /// tailscaled is starting (`NoState` / `Starting`).
    Starting,
    /// Connected to the tailnet.
    Running,
    /// Waiting for its login link to be opened, or for the machine to be approved.
    NeedsLogin,
    /// The socket is there but tailscaled can't be read, or it is stopped.
    Error,
}

/// What `GET /system/status` reports as `tailscale`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleStatus {
    pub state: State,
    /// The node's MagicDNS name, without the trailing dot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns_name: Option<String>,
    /// `https://<dnsName><url base>`: the address phones pair with. Only when Tailscale is
    /// running, HTTPS certificates are enabled and `tailscale serve` serves HTTPS on 443.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `tailscale serve` terminates HTTPS on port 443 for [`Self::dns_name`].
    pub https_serve: bool,
    /// What is wrong, when something is (also the health item's message).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The health item's type (`notice` / `warning`), when there is one.
    #[serde(skip)]
    severity: Option<&'static str>,
}

impl TailscaleStatus {
    pub(crate) fn problem(state: State, severity: &'static str, message: impl Into<String>) -> Self {
        Self { state, severity: Some(severity), message: Some(message.into()), ..Default::default() }
    }

    /// `(type, message)` for `GET /health`, when Tailscale is set up but not usable.
    pub fn health(&self) -> Option<(&'static str, &str)> {
        Some((self.severity?, self.message.as_deref()?))
    }

    /// Settled states are polled less often.
    fn settled(&self) -> bool {
        self.state == State::Off || self.url.is_some()
    }
}

// ---- LocalAPI JSON ---------------------------------------------------------------

/// The parts of `ipnstate.Status` we use. Every field is optional: tailscaled leaves
/// most of them null or empty until it is logged in.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawStatus {
    backend_state: String,
    #[serde(rename = "Self")]
    self_: Option<RawSelf>,
    current_tailnet: Option<RawTailnet>,
    cert_domains: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawSelf {
    #[serde(rename = "DNSName")]
    dns_name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawTailnet {
    #[serde(rename = "MagicDNSSuffix")]
    magic_dns_suffix: String,
    #[serde(rename = "MagicDNSEnabled")]
    magic_dns_enabled: bool,
}

/// The parts of `ipn.ServeConfig` we use. `tailscale serve` without `--bg` keeps its
/// config under `Foreground`, keyed by session.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawServe {
    #[serde(rename = "TCP")]
    tcp: std::collections::HashMap<String, RawTcp>,
    #[serde(rename = "Web")]
    web: std::collections::HashMap<String, RawWeb>,
    #[serde(rename = "Foreground")]
    foreground: std::collections::HashMap<String, RawServe>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawTcp {
    #[serde(rename = "HTTPS")]
    https: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawWeb {
    #[serde(rename = "Handlers")]
    handlers: std::collections::HashMap<String, serde_json::Value>,
}

impl RawServe {
    /// Is HTTPS on 443 served for `dns_name`, here or in a foreground session?
    fn serves_https(&self, dns_name: &str) -> bool {
        let here = self.tcp.get("443").is_some_and(|t| t.https)
            && self
                .web
                .iter()
                .any(|(host_port, web)| host_port.eq_ignore_ascii_case(&format!("{dns_name}:443")) && !web.handlers.is_empty());
        here || self.foreground.values().any(|f| f.serves_https(dns_name))
    }
}

fn parse_status(body: &[u8]) -> Result<RawStatus, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected status response: {e}"))
}

/// `null` (nothing served) is a valid serve config.
fn parse_serve(body: &[u8]) -> Result<RawServe, String> {
    serde_json::from_slice::<Option<RawServe>>(body)
        .map(Option::unwrap_or_default)
        .map_err(|e| format!("unexpected serve-config response: {e}"))
}

/// What a status (and, when running, the serve config) means for pairing.
fn evaluate(status: &RawStatus, serve: Option<Result<RawServe, String>>, url_base: &str) -> TailscaleStatus {
    const LOGS: &str = "\"docker compose logs tailscale\"";
    match status.backend_state.as_str() {
        "Running" => {}
        "NeedsLogin" => {
            return TailscaleStatus::problem(
                State::NeedsLogin,
                "warning",
                format!("Tailscale isn't signed in yet: open the login link shown by {LOGS} (or give the container a TS_AUTHKEY)."),
            )
        }
        "NeedsMachineAuth" => {
            return TailscaleStatus::problem(
                State::NeedsLogin,
                "warning",
                "Tailscale is waiting for this machine to be approved in the Tailscale admin console (Machines).",
            )
        }
        "" | "NoState" | "Starting" => return TailscaleStatus::problem(State::Starting, "notice", "Tailscale is starting."),
        "Stopped" => {
            return TailscaleStatus::problem(State::Error, "warning", format!("Tailscale is stopped. Check {LOGS}."))
        }
        other => {
            return TailscaleStatus::problem(State::Error, "warning", format!("Tailscale reports an unknown state ({other})."))
        }
    }

    let dns_name = status.self_.as_ref().map(|s| s.dns_name.trim().trim_end_matches('.').to_ascii_lowercase()).unwrap_or_default();
    if dns_name.is_empty() {
        return TailscaleStatus::problem(State::Running, "warning", "Tailscale is connected but this machine has no MagicDNS name yet.");
    }
    let magic_dns = status.current_tailnet.as_ref().is_none_or(|t| t.magic_dns_enabled);
    let certs = status.cert_domains.as_deref().unwrap_or_default().iter().any(|d| d.eq_ignore_ascii_case(&dns_name));
    let serve = match serve {
        Some(Ok(s)) => Ok(s.serves_https(&dns_name)),
        Some(Err(e)) => Err(e),
        None => Ok(false),
    };
    let https_serve = serve.as_ref().is_ok_and(|https| *https);
    let fallback = "Phones pair with the External URL or the browser's address instead.";
    let problem = match serve {
        Err(e) => Some(format!("Could not read Tailscale's serve settings: {e}. {fallback}")),
        Ok(_) if !magic_dns => {
            let suffix = status.current_tailnet.as_ref().map(|t| t.magic_dns_suffix.as_str()).unwrap_or_default();
            let tailnet = if suffix.is_empty() { String::new() } else { format!(" ({suffix})") };
            Some(format!(
                "MagicDNS is off for your tailnet{tailnet}: turn it on in the Tailscale admin console (DNS), then enable HTTPS certificates there. {fallback}"
            ))
        }
        Ok(_) if !certs => Some(format!(
            "HTTPS certificates are off for your tailnet: enable them in the Tailscale admin console (DNS → HTTPS Certificates). {fallback}"
        )),
        Ok(false) => Some(format!(
            "Tailscale is connected, but Tailscale Serve isn't serving HTTPS for {dns_name}: give the container the serve.json from the example (TS_SERVE_CONFIG). {fallback}"
        )),
        Ok(true) => None,
    };
    TailscaleStatus {
        state: State::Running,
        url: problem.is_none().then(|| format!("https://{dns_name}{url_base}")),
        dns_name: Some(dns_name),
        https_serve,
        severity: problem.is_some().then_some("warning"),
        message: problem,
    }
}

// ---- Minimal HTTP/1 over the unix socket -------------------------------------------

/// The body of a `200` response, or why there isn't one. Handles `Content-Length`,
/// chunked and read-to-close bodies.
fn parse_response(raw: &[u8]) -> Result<Vec<u8>, String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("incomplete HTTP response")?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| "malformed HTTP response")?;
    let body = &raw[split + 4..];
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let code: u16 = status_line
        .strip_prefix("HTTP/1.")
        .and_then(|r| r.get(2..5))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("malformed HTTP status line {status_line:?}"))?;
    let header = |name: &str| {
        lines
            .clone()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_string())
    };
    let body = if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        dechunk(body)?
    } else if let Some(len) = header("content-length") {
        let len: usize = len.parse().map_err(|_| "malformed Content-Length")?;
        body.get(..len).ok_or("truncated HTTP response")?.to_vec()
    } else {
        body.to_vec()
    };
    if code != 200 {
        let text = String::from_utf8_lossy(&body);
        let text: String = text.trim().chars().take(200).collect();
        return Err(if text.is_empty() { format!("HTTP {code}") } else { format!("HTTP {code}: {text}") });
    }
    Ok(body)
}

fn dechunk(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let eol = data.windows(2).position(|w| w == b"\r\n").ok_or("truncated chunked body")?;
        let size_str = std::str::from_utf8(&data[..eol]).map_err(|_| "malformed chunk size")?;
        let size_hex = size_str.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| "malformed chunk size")?;
        data = &data[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        let chunk = data.get(..size).ok_or("truncated chunked body")?;
        out.extend_from_slice(chunk);
        data = data.get(size + 2..).ok_or("truncated chunked body")?;
    }
}

#[cfg(unix)]
async fn localapi_get(socket: &Path, path: &str) -> Result<Vec<u8>, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let request = async {
        let mut stream = tokio::net::UnixStream::connect(socket).await.map_err(|e| e.to_string())?;
        // HTTP/1.0: tailscaled (Go's net/http) then answers without chunking and closes.
        let req = format!("GET {path} HTTP/1.0\r\nHost: {LOCALAPI_HOST}\r\nAccept: application/json\r\n\r\n");
        stream.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        stream.take(MAX_RESPONSE as u64 + 1).read_to_end(&mut raw).await.map_err(|e| e.to_string())?;
        if raw.len() > MAX_RESPONSE {
            return Err("response too large".to_string());
        }
        parse_response(&raw)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, request).await.map_err(|_| "no answer within 5 seconds".to_string())?
}

#[cfg(not(unix))]
async fn localapi_get(_socket: &Path, _path: &str) -> Result<Vec<u8>, String> {
    Err("unix sockets aren't supported on this platform".into())
}

/// Ask tailscaled at `socket` what it is doing. No socket file: [`State::Off`], silently.
pub async fn detect(socket: &Path, url_base: &str) -> TailscaleStatus {
    if !tokio::fs::try_exists(socket).await.unwrap_or(false) {
        return TailscaleStatus::default();
    }
    let unreadable = |e: String| {
        TailscaleStatus::problem(State::Error, "warning", format!("Could not read Tailscale's status from {}: {e}. Is the Tailscale container running?", socket.display()))
    };
    let status = match localapi_get(socket, "/localapi/v0/status?peers=false").await.and_then(|b| parse_status(&b)) {
        Ok(s) => s,
        Err(e) => return unreadable(e),
    };
    let serve = if status.backend_state == "Running" {
        Some(localapi_get(socket, "/localapi/v0/serve-config").await.and_then(|b| parse_serve(&b)))
    } else {
        None
    };
    evaluate(&status, serve, url_base)
}

/// Re-read Tailscale's state and store it. Logs changes and has health re-checked.
pub async fn refresh(app: &AppState) -> TailscaleStatus {
    let status = detect(&app.cfg.tailscale_socket, &app.cfg.url_base).await;
    let previous = app.set_tailscale(status.clone());
    if previous != status {
        match (&status.url, status.health()) {
            (Some(url), _) => tracing::info!("Tailscale is connected: phones pair over {url}"),
            (None, Some(("warning", m))) => tracing::warn!("{m}"),
            (None, Some((_, m))) => tracing::info!("{m}"),
            (None, None) if previous.state != State::Off => tracing::info!("Tailscale is no longer detected"),
            (None, None) => {}
        }
        app.queue.health_changed.notify_one();
    }
    status
}

/// Poll in the background until shutdown. The first read happens in `main` before the
/// health monitor starts, so start-up doesn't announce a problem that isn't one.
pub async fn run(app: AppState) {
    let mut wait = if app.tailscale().settled() { POLL_SETTLED } else { POLL_UNSETTLED };
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        wait = if refresh(&app).await.settled() { POLL_SETTLED } else { POLL_UNSETTLED };
    }
}

/// `LIBRISYNC_TAILSCALE_SOCKET`, or the official container's default.
pub fn socket_from_env(value: Option<String>) -> PathBuf {
    PathBuf::from(value.unwrap_or_else(|| DEFAULT_SOCKET.into()))
}

#[cfg(test)]
pub(crate) fn running_for_tests(url: &str) -> TailscaleStatus {
    let dns_name = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string));
    TailscaleStatus { state: State::Running, dns_name, url: Some(url.into()), https_serve: true, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tailscale").join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn running() -> RawStatus {
        parse_status(&fixture("status-running.json")).unwrap()
    }

    #[test]
    fn a_running_node_with_https_serve_gives_the_pairing_address() {
        let serve = parse_serve(&fixture("serve-https.json"));
        let s = evaluate(&running(), Some(serve), "");
        assert_eq!(s.state, State::Running);
        assert_eq!(s.dns_name.as_deref(), Some("librisync.tail1234.ts.net"), "trailing dot stripped");
        assert_eq!(s.url.as_deref(), Some("https://librisync.tail1234.ts.net"));
        assert!(s.https_serve && s.health().is_none() && s.message.is_none());

        let s = evaluate(&running(), Some(parse_serve(&fixture("serve-https.json"))), "/librisync");
        assert_eq!(s.url.as_deref(), Some("https://librisync.tail1234.ts.net/librisync"), "the URL base passes through");

        let s = evaluate(&running(), Some(parse_serve(&fixture("serve-foreground.json"))), "");
        assert_eq!(s.url.as_deref(), Some("https://librisync.tail1234.ts.net"), "a foreground `tailscale serve` counts");
    }

    #[test]
    fn without_https_serve_or_certificates_there_is_no_address_and_a_warning() {
        for serve in ["serve-tcp-only.json", "null.json"] {
            let body = if serve == "null.json" { b"null".to_vec() } else { fixture(serve) };
            let s = evaluate(&running(), Some(parse_serve(&body)), "");
            assert_eq!((s.state, s.url.as_deref(), s.https_serve), (State::Running, None, false), "{serve}");
            let (kind, msg) = s.health().unwrap();
            assert_eq!(kind, "warning");
            assert!(msg.contains("isn't serving HTTPS for librisync.tail1234.ts.net"), "{msg}");
        }

        // Serve for another name doesn't count.
        let other = br#"{"TCP":{"443":{"HTTPS":true}},"Web":{"other.tail1234.ts.net:443":{"Handlers":{"/":{"Proxy":"http://x"}}}}}"#;
        assert_eq!(evaluate(&running(), Some(parse_serve(other)), "").url, None);

        let mut no_certs = running();
        no_certs.cert_domains = None;
        let s = evaluate(&no_certs, Some(parse_serve(&fixture("serve-https.json"))), "");
        assert_eq!(s.url, None);
        assert!(s.https_serve);
        assert!(s.health().unwrap().1.contains("HTTPS certificates are off"), "{:?}", s.message);

        let mut no_magic = running();
        no_magic.current_tailnet.as_mut().unwrap().magic_dns_enabled = false;
        let s = evaluate(&no_magic, Some(parse_serve(&fixture("serve-https.json"))), "");
        assert_eq!(s.url, None);
        assert!(s.health().unwrap().1.starts_with("MagicDNS is off for your tailnet (tail1234.ts.net)"), "{:?}", s.message);

        let s = evaluate(&running(), Some(Err("HTTP 403: serve config denied".into())), "");
        assert_eq!(s.url, None);
        assert!(s.health().unwrap().1.contains("HTTP 403"));
    }

    #[test]
    fn states_before_running_are_reported() {
        let s = evaluate(&parse_status(&fixture("status-needs-login.json")).unwrap(), None, "");
        assert_eq!((s.state, s.dns_name.as_deref(), s.url.as_deref()), (State::NeedsLogin, None, None));
        let (kind, msg) = s.health().unwrap();
        assert_eq!(kind, "warning");
        assert!(msg.contains("docker compose logs tailscale"), "{msg}");

        let state = |backend: &str| {
            let raw = RawStatus { backend_state: backend.into(), ..Default::default() };
            let s = evaluate(&raw, None, "");
            (s.state, s.health().map(|h| h.0))
        };
        assert_eq!(state("NeedsMachineAuth"), (State::NeedsLogin, Some("warning")));
        assert_eq!(state("Starting"), (State::Starting, Some("notice")));
        assert_eq!(state("NoState"), (State::Starting, Some("notice")));
        assert_eq!(state("Stopped"), (State::Error, Some("warning")));
        assert_eq!(state("Bogus"), (State::Error, Some("warning")));
    }

    #[test]
    fn the_status_serialises_as_the_api_documents() {
        let s = evaluate(&running(), Some(parse_serve(&fixture("serve-https.json"))), "");
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({
                "state": "running",
                "dnsName": "librisync.tail1234.ts.net",
                "url": "https://librisync.tail1234.ts.net",
                "httpsServe": true,
            })
        );
        assert_eq!(serde_json::to_value(TailscaleStatus::default()).unwrap(), serde_json::json!({ "state": "off", "httpsServe": false }));
        let s = evaluate(&parse_status(&fixture("status-needs-login.json")).unwrap(), None, "");
        assert_eq!(serde_json::to_value(&s).unwrap()["state"], "needsLogin");
    }

    #[test]
    fn http_responses_are_parsed() {
        let ok = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        assert_eq!(parse_response(ok).unwrap(), b"{\"a\":1}");
        let sized = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}trailing";
        assert_eq!(parse_response(sized).unwrap(), b"{}");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3;x=y\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), b"{\"a\":1}");
        let denied = b"HTTP/1.0 403 Forbidden\r\nContent-Type: text/plain\r\n\r\ninvalid localapi request\n";
        assert_eq!(parse_response(denied).unwrap_err(), "HTTP 403: invalid localapi request");
        for bad in [&b"HTTP/1.0 200 OK\r\n"[..], b"garbage\r\n\r\n", b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{}", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{"] {
            assert!(parse_response(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    /// A fake tailscaled on a real unix socket: the request we send, and the whole
    /// detection path, without Tailscale or a network.
    #[cfg(unix)]
    #[tokio::test]
    async fn detection_talks_to_tailscaled_over_its_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ts.sock");

        assert_eq!(detect(&socket, "").await, TailscaleStatus::default(), "no socket: off, silently");

        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let status = fixture("status-running.json");
        let serve = fixture("serve-https.json");
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = conn.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = if req.starts_with("GET /localapi/v0/status?peers=false ") { &status } else { &serve };
                let head = format!("HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
                conn.write_all(head.as_bytes()).await.unwrap();
                conn.write_all(body).await.unwrap();
                seen.push(req);
            }
            seen
        });
        let s = detect(&socket, "/librisync").await;
        assert_eq!(s.url.as_deref(), Some("https://librisync.tail1234.ts.net/librisync"));
        let seen = server.await.unwrap();
        assert!(seen[0].contains("\r\nHost: local-tailscaled.sock\r\n"), "{}", seen[0]);
        assert!(seen[1].starts_with("GET /localapi/v0/serve-config HTTP/1.0\r\n"), "{}", seen[1]);

        // Something that isn't tailscaled answers garbage: an error, not a hang.
        let listener = {
            std::fs::remove_file(&socket).unwrap();
            tokio::net::UnixListener::bind(&socket).unwrap()
        };
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let _ = conn.write_all(b"SSH-2.0-nope\r\n").await;
        });
        let s = detect(&socket, "").await;
        assert_eq!(s.state, State::Error);
        assert!(s.health().unwrap().1.starts_with("Could not read Tailscale's status from"), "{:?}", s.message);
    }
}
