//! Wires account-side credit snapshots into the desktop app.
//!
//! The pure parsing/aggregation lives in `core::credits`; this module only
//! fetches with GPUI's HTTP client (like `update_check.rs`) and persists the
//! result via `CreditRepo`. Credentials are read from local `settings` and sent
//! only to each provider's own backend from this machine.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use chrono::Utc;
use gpui::Context;
use http_client::{AsyncBody, HttpClient, Method, Request, Response};

use crate::core::credits::atomcode::{parse_status_v2, read_auth_toml, REFRESH_URL, STATUS_URL};
use crate::core::credits::qwenwork::{
    account_context_url, parse_account_context, parse_wallets, read_local_auth, wallets_url,
    QwenWorkAuth, USER_AGENT as QWENWORK_USER_AGENT,
};
use crate::core::credits::teleagent::{parse_points_detail, POINTS_DETAIL_URL, REFERER};
use crate::core::credits::trae::{
    classify_credential, entitlement_request_body, parse_cloud_ide_token, parse_entitlements,
    token_request_body, TraeCredential, ENTITLEMENT_URL, GET_TOKEN_URL, ORIGIN as TRAE_ORIGIN,
    REFERER as TRAE_REFERER, USER_AGENT as TRAE_USER_AGENT,
};
use crate::core::credits::workbuddy::{
    check_summary, free_packages_body, paid_packages_body, parse_accounts, summary_body,
    FREE_PACKAGES_URL, PAID_PACKAGES_URL, REFERER as WORKBUDDY_REFERER, SUMMARY_URL,
};
use crate::core::model::{CreditLot, Provider};
use crate::storage::repository::CreditRepo;
use crate::storage::sqlite;

use super::app::TokenMonitorApp;
use super::state::{CreditAlert, CreditFetchState};

/// Last-resort User-Agent for WorkBuddy when no installed browser version can
/// be detected. WorkBuddy binds a browser session to the exact UA that created
/// it: a cookie from Edge 159 is rejected with 401 `invalid_token` when sent
/// with Edge 158 (verified against the live billing endpoint), and the browser
/// auto-updates, so a single hard-coded UA goes stale. The real candidates are
/// derived per refresh by [`workbuddy_user_agents`].
const WORKBUDDY_FALLBACK_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36 Edg/159.0.0.0";

/// Last UA that authenticated a manually pasted WorkBuddy cookie; tried first
/// on later refreshes so the rejected probes cost nothing after the first hit.
static WORKBUDDY_UA: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn edge_ua(major: u32) -> String {
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36 Edg/{major}.0.0.0"
    )
}

fn chrome_ua(major: u32) -> String {
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

/// Candidate User-Agents for a manually pasted browser cookie, most likely
/// first: cached winner, installed Edge, installed Chrome, then the fallback.
/// `fetch_workbuddy` tries them until the gateway accepts one.
fn workbuddy_user_agents() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(cached) = WORKBUDDY_UA.lock().ok().and_then(|slot| slot.clone()) {
        out.push(cached);
    }
    let (edge_major, chrome_major) = installed_browser_majors();
    for ua in [
        edge_major.map(edge_ua),
        chrome_major.map(chrome_ua),
        Some(WORKBUDDY_FALLBACK_UA.to_string()),
    ]
    .into_iter()
    .flatten()
    {
        if !out.contains(&ua) {
            out.push(ua);
        }
    }
    out
}

/// Highest installed Edge / Chrome major version for this machine. Both
/// browsers keep versioned folders (`159.0.3689.59`) under their
/// `Application` directory, and the UA only carries the major version.
#[cfg(target_os = "windows")]
fn installed_browser_majors() -> (Option<u32>, Option<u32>) {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn version_dir_major(app_dir: &Path) -> Option<u32> {
        std::fs::read_dir(app_dir)
            .ok()?
            .flatten()
            .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let major = name.split('.').next()?.parse::<u32>().ok()?;
                // Skip stray directories such as "Application" or "SetupMetrics".
                (80..=999).contains(&major).then_some(major)
            })
            .max()
    }

    fn env_value(name: &str) -> Option<OsString> {
        std::env::vars_os()
            .find(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    fn best_major(roots: &[&str], suffix: &str) -> Option<u32> {
        roots
            .iter()
            .filter_map(|root| {
                let base = env_value(root)?;
                version_dir_major(&PathBuf::from(base).join(suffix))
            })
            .max()
    }

    let edge = best_major(
        &["ProgramFiles(x86)", "ProgramFiles", "LocalAppData"],
        r"Microsoft\Edge\Application",
    );
    let chrome = best_major(
        &["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"],
        r"Google\Chrome\Application",
    );
    (edge, chrome)
}

#[cfg(not(target_os = "windows"))]
fn installed_browser_majors() -> (Option<u32>, Option<u32>) {
    (None, None)
}

/// How often the account-side credit snapshot is refreshed while the app runs.
/// The first fetch happens at startup; this low-frequency timer only covers
/// later updates. Deliberately hourly: balances change on human timescales and
/// every refresh hits several third-party endpoints.
const CREDIT_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Non-2xx HTTP status from a credit endpoint, kept as a typed error so the
/// refresh can tell an auth failure (401/403 → the stored credential is no
/// longer valid and needs replacing) apart from transient server problems
/// without parsing display strings.
#[derive(Debug)]
struct HttpStatusError {
    code: u16,
    status: String,
}

impl HttpStatusError {
    fn is_auth(&self) -> bool {
        matches!(self.code, 401 | 403)
    }
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "http status {}", self.status)
    }
}

impl std::error::Error for HttpStatusError {}

/// Whether `err` means the stored credential is expired or rejected — the
/// cases that deserve a prominent reminder and can be fixed by replacing the
/// credential. Transient HTTP/network/parse failures return `false`.
fn is_credential_error(err: &anyhow::Error) -> bool {
    if let Some(http) = err.downcast_ref::<HttpStatusError>() {
        return http.is_auth();
    }
    // Some gateways answer HTTP 200 with an auth failure in the JSON envelope
    // (WorkBuddy/Trae/TeleAgent business codes, AtomCode's post-refresh
    // rejection). Those errors only carry a message, so match the known
    // credential signals.
    let text = format!("{err:#}").to_ascii_lowercase();
    const HINTS: [&str; 8] = [
        "invalid_token",
        "token expired",
        "unauthorized",
        "未登录",
        "code 401",
        "code 403",
        "still rejects the token",
        "access denied",
    ];
    HINTS.iter().any(|hint| text.contains(hint))
}

/// Record a provider's fetch failure as a plain warning, and — when the
/// failure is a credential rejection — also as a structured alert for the
/// main-window reminder.
fn push_fetch_failure(
    provider: Provider,
    err: &anyhow::Error,
    warnings: &mut Vec<String>,
    alerts: &mut Vec<CreditAlert>,
) {
    warnings.push(format!("{} 获取失败：{err:#}", provider.display_name()));
    if is_credential_error(err) {
        alerts.push(CreditAlert {
            provider,
            message: format!("{} 凭据已失效（{err:#}）", provider.display_name()),
        });
    }
}

/// Drain a response body into a string, erroring on non-2xx status.
async fn response_text(response: Response<AsyncBody>) -> anyhow::Result<String> {
    if !response.status().is_success() {
        let status = response.status();
        return Err(anyhow::Error::new(HttpStatusError {
            code: status.as_u16(),
            status: status.to_string(),
        }));
    }
    let (_parts, mut body) = response.into_parts();
    let mut bytes = Vec::new();
    futures::io::AsyncReadExt::read_to_end(&mut body, &mut bytes).await?;
    Ok(String::from_utf8(bytes)?)
}

/// Fetch the live TeleAgent `points/detail` JSON.
///
/// Mirrors the browser request: `x-token` + `userid` headers and the
/// `operationToken` cookie (the token doubles as the cookie value).
async fn fetch_teleagent(
    client: &Arc<dyn HttpClient>,
    token: &str,
    user_id: &str,
) -> anyhow::Result<String> {
    let cookie = format!("operationToken={token}");
    let request = Request::builder()
        .uri(POINTS_DETAIL_URL)
        .method(Method::GET)
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("referer", REFERER)
        .header("userid", user_id)
        .header("x-token", token)
        .header("Cookie", cookie)
        .header("User-Agent", "Mozilla/5.0 TokenMonitor-credit-check")
        .body(AsyncBody::from(()))
        .context("build TeleAgent points/detail request")?;
    let response = client.send(request).await?;
    response_text(response).await
}

/// POST a JSON body to a WorkBuddy billing endpoint.
///
/// `user_agent` must match the session's origin *including the browser
/// version*: WorkBuddy binds a session to the exact UA that created it (a
/// cookie from Edge 159 sent with Edge 158 returns 401 `invalid_token` even
/// though the cookie is valid, verified against the live billing endpoint).
/// That is why callers probe candidate UAs instead of a shared constant.
async fn post_workbuddy(
    client: &Arc<dyn HttpClient>,
    url: &str,
    cookie: &str,
    user_agent: &str,
    body: String,
) -> anyhow::Result<String> {
    let request = Request::builder()
        .uri(url)
        .method(Method::POST)
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("origin", "https://www.workbuddy.cn")
        .header("referer", WORKBUDDY_REFERER)
        .header("x-client-platform", "web")
        .header("Cookie", cookie)
        .header("User-Agent", user_agent)
        .body(AsyncBody::from(body))
        .context("build WorkBuddy billing request")?;
    let response = client.send(request).await?;
    response_text(response).await
}

/// Fetch WorkBuddy credit lots: one cheap auth probe, then the two ledgers.
///
/// `user_agents` is tried in order because the gateway binds a browser session
/// to the exact UA that created it (any other UA gets 401). CDP callers pass
/// the single UA reported by the DevTools endpoint; manual cookies pass the
/// candidates from [`workbuddy_user_agents`]. The winning manual UA is cached
/// so later refreshes try it first.
async fn fetch_workbuddy(
    client: &Arc<dyn HttpClient>,
    cookie: &str,
    user_agents: &[String],
) -> anyhow::Result<Vec<CreditLot>> {
    let mut last_auth_err = None;
    for user_agent in user_agents {
        match fetch_workbuddy_with_ua(client, cookie, user_agent).await {
            Ok(lots) => {
                if user_agents.len() > 1 {
                    *WORKBUDDY_UA.lock().expect("WorkBuddy UA cache poisoned") =
                        Some(user_agent.clone());
                }
                return Ok(lots);
            }
            Err(err) if is_credential_error(&err) => last_auth_err = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last_auth_err.unwrap_or_else(|| anyhow::anyhow!("no WorkBuddy User-Agent candidate")))
}

/// One WorkBuddy fetch attempt with a fixed User-Agent.
async fn fetch_workbuddy_with_ua(
    client: &Arc<dyn HttpClient>,
    cookie: &str,
    user_agent: &str,
) -> anyhow::Result<Vec<CreditLot>> {
    let captured_at = Utc::now();
    let summary = post_workbuddy(client, SUMMARY_URL, cookie, user_agent, summary_body()).await?;
    check_summary(&summary)?;

    let mut lots = Vec::new();
    let calls = [
        (FREE_PACKAGES_URL, free_packages_body(captured_at)),
        (PAID_PACKAGES_URL, paid_packages_body()),
    ];
    for (url, body) in calls {
        let text = post_workbuddy(client, url, cookie, user_agent, body).await?;
        lots.extend(parse_accounts(&text, captured_at)?);
    }

    // The two ledgers use disjoint package codes, but dedup anyway so a future
    // backend change cannot make one batch appear twice in the UI.
    let mut seen = HashSet::new();
    lots.retain(|lot| seen.insert(lot.plan_code.clone()));
    Ok(lots)
}

/// POST a JSON body to a Trae endpoint. `authorization` is only set on the
/// entitlement call; the token exchange itself is cookie-authenticated.
async fn post_trae(
    client: &Arc<dyn HttpClient>,
    url: &str,
    cookie: &str,
    body: String,
    authorization: Option<&str>,
) -> anyhow::Result<String> {
    let mut builder = Request::builder()
        .uri(url)
        .method(Method::POST)
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("origin", TRAE_ORIGIN)
        .header("referer", TRAE_REFERER)
        .header("User-Agent", TRAE_USER_AGENT);
    // An already-built Authorization needs no cookie; skip the empty header
    // (some gateways reject a blank Cookie outright).
    if !cookie.trim().is_empty() {
        builder = builder.header("Cookie", cookie);
    }
    if let Some(auth) = authorization {
        builder = builder.header("Authorization", auth);
    }
    let request = builder
        .body(AsyncBody::from(body))
        .context("build Trae request")?;
    let response = client.send(request).await?;
    response_text(response).await
}

/// Fetch Trae credit lots. Two credential routes are supported: a full browser
/// cookie is exchanged for a short-lived `Cloud-IDE-JWT` first, while a pasted
/// `Authorization` value is used directly (that is what the page actually
/// sends). The exchanged JWT is never persisted.
async fn fetch_trae(
    client: &Arc<dyn HttpClient>,
    credential: &str,
) -> anyhow::Result<Vec<CreditLot>> {
    let captured_at = Utc::now();
    let (cookie, authorization) = match classify_credential(credential) {
        TraeCredential::Cookie(cookie) => {
            let token_body =
                post_trae(client, GET_TOKEN_URL, cookie, token_request_body(), None).await?;
            let token = parse_cloud_ide_token(&token_body)?;
            (cookie, format!("Cloud-IDE-JWT {token}"))
        }
        TraeCredential::Authorization(auth) => ("", auth.to_string()),
    };
    let body = post_trae(
        client,
        ENTITLEMENT_URL,
        cookie,
        entitlement_request_body(),
        Some(&authorization),
    )
    .await?;
    parse_entitlements(&body, captured_at)
}

/// Outcome of a `status-v2` probe. Auth failures are kept distinct from an
/// ordinary response so `fetch_atomcode` can refresh and retry: a 401/403 used
/// to be folded into a generic `http status 401` error by [`response_text`],
/// which short-circuited before the refresh branch was ever reached.
enum AtomStatus {
    Body(String),
    Unauthorized,
}

/// A stale/revoked AtomCode access token is reported as 401 or 403. Any other
/// status is a transport/server problem that a token refresh cannot fix.
fn needs_token_refresh(status: u16) -> bool {
    matches!(status, 401 | 403)
}

/// Fetch AtomCode CodingPlan subscription info as a credit lot.
///
/// AtomCode is subscription-based (包月), not credit-wallet. The flow:
/// 1. Read `access_token` + `refresh_token` from `~/.atomcode/auth.toml`.
/// 2. GET `/coding-plan/status-v2` with the access token.
/// 3. If the response has null expiry (token stale), refresh via
///    `/oauth/refresh` and retry once.
async fn fetch_atomcode(client: &Arc<dyn HttpClient>) -> anyhow::Result<Vec<CreditLot>> {
    let auth = read_auth_toml()?;
    let captured_at = Utc::now();

    // First attempt with the stored access token. Two distinct signals mean
    // the token is stale: an explicit 401/403, or a 200 whose expiry fields
    // are null. Both must trigger the same refresh + retry path.
    match get_status_v2(client, &auth.access_token).await? {
        AtomStatus::Body(body) => {
            let lots = parse_status_v2(&body, captured_at)?;
            if !lots.is_empty() {
                return Ok(lots);
            }
        }
        AtomStatus::Unauthorized => {}
    }
    // Both a 401/403 and a 200 with null expiry converge on the refresh below.

    // Stale token: refresh once and retry with the new access token.
    let new_token = refresh_atomcode_token(client, &auth.refresh_token).await?;
    let body = match get_status_v2(client, &new_token).await? {
        AtomStatus::Body(body) => body,
        AtomStatus::Unauthorized => {
            anyhow::bail!("AtomCode still rejects the token after refresh")
        }
    };
    parse_status_v2(&body, captured_at)
}

/// GET `/coding-plan/status-v2` with a Bearer token.
///
/// 401/403 are surfaced as [`AtomStatus::Unauthorized`] instead of a generic
/// error so the caller can refresh the token; other non-2xx statuses still
/// fail here (refreshing cannot fix a server/transport error).
async fn get_status_v2(client: &Arc<dyn HttpClient>, token: &str) -> anyhow::Result<AtomStatus> {
    let request = Request::builder()
        .uri(STATUS_URL)
        .method(Method::GET)
        .header("accept", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("User-Agent", "Mozilla/5.0 TokenMonitor-credit-check")
        .body(AsyncBody::from(()))
        .context("build AtomCode status-v2 request")?;
    let response = client.send(request).await?;
    if needs_token_refresh(response.status().as_u16()) {
        return Ok(AtomStatus::Unauthorized);
    }
    Ok(AtomStatus::Body(response_text(response).await?))
}

/// POST `/oauth/refresh` to exchange a refresh token for a new access token.
async fn refresh_atomcode_token(
    client: &Arc<dyn HttpClient>,
    refresh_token: &str,
) -> anyhow::Result<String> {
    let body = serde_json::json!({ "refresh_token": refresh_token }).to_string();
    let request = Request::builder()
        .uri(REFRESH_URL)
        .method(Method::POST)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .body(AsyncBody::from(body))
        .context("build AtomCode refresh request")?;
    let response = client.send(request).await?;
    let text = response_text(response).await?;
    let parsed: serde_json::Value =
        serde_json::from_str(&text).context("parse refresh response")?;
    parsed
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow::anyhow!("refresh response missing access_token"))
}

/// GET a QwenWork gateway endpoint with the bearer token from its own profile.
async fn get_qwenwork(
    client: &Arc<dyn HttpClient>,
    url: String,
    token: &str,
) -> anyhow::Result<String> {
    let request = Request::builder()
        .uri(url)
        .method(Method::GET)
        .header("accept", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("User-Agent", QWENWORK_USER_AGENT)
        .body(AsyncBody::from(()))
        .context("build QwenWork credit request")?;
    let response = client.send(request).await?;
    response_text(response).await
}

/// Fetch QwenWork credit lots. The wallets ledger gives one lot per expiry
/// (`active_wallets.wallets[]`); `account-context` is the fallback when the
/// ledger returns nothing or is unavailable. Auth failures (401/403) are
/// returned as-is so the caller can raise a credential-expired alert.
async fn fetch_qwenwork(
    client: &Arc<dyn HttpClient>,
    auth: &QwenWorkAuth,
) -> anyhow::Result<Vec<CreditLot>> {
    let captured_at = Utc::now();
    match get_qwenwork(client, wallets_url(auth), &auth.token).await {
        Ok(body) => match parse_wallets(&body, captured_at) {
            Ok(lots) if !lots.is_empty() => return Ok(lots),
            Ok(_) => {}
            Err(err) => eprintln!("TokenMonitor: QwenWork wallets parse failed: {err:#}"),
        },
        Err(err) if is_credential_error(&err) => return Err(err),
        Err(err) => eprintln!("TokenMonitor: QwenWork wallets request failed: {err:#}"),
    }
    let body = get_qwenwork(client, account_context_url(auth), &auth.token).await?;
    parse_account_context(&body, captured_at)
}

impl TokenMonitorApp {
    /// Start the hourly credit refresh for the app's lifetime. The startup
    /// fetch already covers the first snapshot, so the first timer tick is one
    /// full interval away. `refresh_credits` itself is a no-op while a fetch
    /// is in flight and skips providers without credentials.
    pub fn start_periodic_credit_refresh(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(CREDIT_REFRESH_INTERVAL)
                .await;
            // The app entity is gone (shutdown): let the loop end.
            if this
                .update(cx, |this, cx| this.refresh_credits(cx))
                .is_err()
            {
                break;
            }
        })
        .detach();
    }

    /// Refresh every configured credit provider. A fetch already in flight is
    /// a no-op. Providers with missing credentials are simply skipped; a
    /// failure for one provider keeps the other provider's fresh snapshot.
    pub fn refresh_credits(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state.credit_state, CreditFetchState::Fetching) {
            return;
        }
        let (manual_token, manual_user_id) = self.collector.teleagent_credentials();
        // TeleAgent's own Electron profile already holds a live login on this
        // machine; reading it means the token is always current and the user
        // never pastes it. Anything saved in settings is the fallback.
        let now = Utc::now();
        let mut stale_alerts: Vec<CreditAlert> = Vec::new();
        let (token, user_id) = match crate::collector::teleagent_local::discover() {
            Ok(cred) if cred.is_live(now) => (cred.token, cred.user_id),
            Ok(cred) => {
                let has_manual =
                    !manual_token.trim().is_empty() && !manual_user_id.trim().is_empty();
                if !has_manual {
                    stale_alerts.push(CreditAlert {
                        provider: Provider::TeleAgent,
                        message: format!(
                            "本机 TeleAgent 登录已于 {} 过期，请重新登录或手填 token",
                            cred.expires_at
                                .map(|e| e.format("%m-%d %H:%M").to_string())
                                .unwrap_or_else(|| "未知时间".to_string())
                        ),
                    });
                }
                (manual_token, manual_user_id)
            }
            // No profile / unreadable profile: stay silent, the user may
            // not have TeleAgent installed at all.
            Err(_) => (manual_token, manual_user_id),
        };
        let manual_workbuddy = self.collector.workbuddy_cookie();
        let trae_cookie = self.collector.trae_cookie();
        // AtomCode credentials are auto-discovered from ~/.atomcode/auth.toml
        // — no manual entry needed (like TeleAgent's Electron profile).
        let has_atomcode = crate::core::credits::atomcode::read_auth_toml().is_ok();
        // QwenWork's Electron profile holds a live OAuth token that we read
        // through the same DPAPI + AES-256-GCM scheme as TeleAgent; no manual
        // credential entry is needed.
        let qwenwork_auth = match read_local_auth() {
            Ok(auth) if auth.is_live(now) => Some(auth),
            Ok(auth) => {
                stale_alerts.push(CreditAlert {
                    provider: Provider::QwenWork,
                    message: format!(
                        "本机 QwenWork 登录已于 {} 过期，请在 QwenWork 中重新登录",
                        auth.expires_at
                            .map(|e| e.format("%m-%d %H:%M").to_string())
                            .unwrap_or_else(|| "未知时间".to_string())
                    ),
                });
                None
            }
            Err(_) => None,
        };
        // Prefer WorkBuddy's own devtools endpoint when the client is running
        // with `--remote-debugging-port`: it hands over a live cookie with no
        // decryption and without quitting the client (whose cookie DB is
        // exclusively locked). The pasted browser cookie is the fallback.
        let cdp_port = crate::collector::workbuddy_cdp::DEFAULT_PORT;
        let cdp_available = crate::collector::workbuddy_cdp::is_available(cdp_port);
        let has_teleagent = !token.trim().is_empty() && !user_id.trim().is_empty();
        let has_workbuddy = cdp_available || !manual_workbuddy.trim().is_empty();
        let has_trae = !trae_cookie.trim().is_empty();

        if !has_teleagent && !has_workbuddy && !has_trae && !has_atomcode && qwenwork_auth.is_none()
        {
            if let Some(alert) = stale_alerts.into_iter().next() {
                self.state.credit_state = CreditFetchState::Failed(alert.message.clone());
                self.state.credit_alerts = vec![alert];
            } else {
                self.state.credit_state = CreditFetchState::Idle;
                self.state.credit_alerts.clear();
            }
            cx.notify();
            return;
        }

        self.state.credit_state = CreditFetchState::Fetching;
        cx.notify();

        let client = cx.http_client();
        let db_path = self.collector.db_path().to_path_buf();

        cx.spawn(async move |this, cx| {
            let mut fetched: Vec<(Provider, Vec<CreditLot>)> = Vec::new();
            let mut warnings: Vec<String> = Vec::new();
            let mut alerts: Vec<CreditAlert> = Vec::new();
            for alert in stale_alerts {
                warnings.push(alert.message.clone());
                alerts.push(alert);
            }

            if has_teleagent {
                match fetch_teleagent(&client, &token, &user_id)
                    .await
                    .and_then(|body| parse_points_detail(&body, Utc::now()))
                {
                    Ok(lots) => fetched.push((Provider::TeleAgent, lots)),
                    Err(err) => {
                        push_fetch_failure(Provider::TeleAgent, &err, &mut warnings, &mut alerts)
                    }
                }
            }
            if has_workbuddy {
                // The CDP probe is a localhost round-trip (~10ms); doing it in
                // the async task keeps the UI thread free. When the debug port
                // is closed, skip discover() entirely: it would still burn its
                // 2s connect timeout on every refresh before the cookie fallback.
                let cdp_session = if cdp_available {
                    crate::collector::workbuddy_cdp::discover(cdp_port).ok()
                } else {
                    None
                };
                if cdp_session.is_some() {
                    eprintln!("TokenMonitor: WorkBuddy cookie from local DevTools (CDP)");
                }
                let (cookie, user_agents) = match cdp_session.as_ref() {
                    // DevTools reports the exact UA its session uses; no probing needed.
                    Some(session) => (session.cookie.as_str(), vec![session.user_agent.clone()]),
                    None => (manual_workbuddy.as_str(), workbuddy_user_agents()),
                };
                match fetch_workbuddy(&client, cookie, &user_agents).await {
                    Ok(lots) => fetched.push((Provider::Workbuddy, lots)),
                    Err(err) => {
                        push_fetch_failure(Provider::Workbuddy, &err, &mut warnings, &mut alerts)
                    }
                }
            }
            if has_trae {
                match fetch_trae(&client, &trae_cookie).await {
                    Ok(lots) => fetched.push((Provider::Trae, lots)),
                    Err(err) => {
                        push_fetch_failure(Provider::Trae, &err, &mut warnings, &mut alerts)
                    }
                }
            }
            if has_atomcode {
                match fetch_atomcode(&client).await {
                    Ok(lots) => fetched.push((Provider::AtomCode, lots)),
                    Err(err) => {
                        push_fetch_failure(Provider::AtomCode, &err, &mut warnings, &mut alerts)
                    }
                }
            }
            if let Some(auth) = qwenwork_auth {
                match fetch_qwenwork(&client, &auth).await {
                    Ok(lots) => fetched.push((Provider::QwenWork, lots)),
                    Err(err) => {
                        push_fetch_failure(Provider::QwenWork, &err, &mut warnings, &mut alerts)
                    }
                }
            }

            // Persist before publishing so a later restart shows the same
            // numbers. A DB failure is reported but does not hide fresh data.
            match sqlite::open(&db_path) {
                Ok(conn) => {
                    let repo = CreditRepo::new(&conn);
                    for (provider, lots) in &fetched {
                        if let Err(err) = repo.replace_provider(*provider, lots) {
                            warnings
                                .push(format!("{} 快照保存失败：{err:#}", provider.display_name()));
                        }
                    }
                }
                Err(err) => warnings.push(format!("积分快照数据库打开失败：{err:#}")),
            }

            let updated_any = !fetched.is_empty();
            if !warnings.is_empty() {
                eprintln!(
                    "TokenMonitor: credit refresh warning: {}",
                    warnings.join("; ")
                );
            }
            let _ = this.update(cx, |this, cx| {
                for (provider, lots) in fetched {
                    this.state.credits.retain(|lot| lot.provider != provider);
                    this.state.credits.extend(lots);
                }
                this.state.credits.sort_by(|a, b| {
                    a.expires_at
                        .cmp(&b.expires_at)
                        .then_with(|| a.label.cmp(&b.label))
                });
                this.state.credit_alerts = alerts;
                this.state.credit_state = if updated_any {
                    let count = this.state.credits.len();
                    CreditFetchState::Fetched {
                        at: Utc::now(),
                        count,
                        warnings,
                    }
                } else {
                    CreditFetchState::Failed(warnings.join("；"))
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Persist the TeleAgent credential form values and immediately refresh.
    pub fn save_teleagent_credentials(
        &mut self,
        token: String,
        user_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = self.collector.set_teleagent_credentials(&token, &user_id) {
            self.state.last_error = Some(format!("保存 TeleAgent 凭据失败：{err:#}"));
            cx.notify();
            return;
        }
        self.state.last_error = None;
        self.refresh_credits(cx);
    }

    /// Persist the WorkBuddy session cookie and immediately refresh.
    pub fn save_workbuddy_cookie(&mut self, cookie: String, cx: &mut Context<Self>) {
        if let Err(err) = self.collector.set_workbuddy_cookie(&cookie) {
            self.state.last_error = Some(format!("保存 WorkBuddy Cookie 失败：{err:#}"));
            cx.notify();
            return;
        }
        self.state.last_error = None;
        self.refresh_credits(cx);
    }

    /// Persist the Trae CN session cookie and immediately refresh.
    pub fn save_trae_cookie(&mut self, cookie: String, cx: &mut Context<Self>) {
        if let Err(err) = self.collector.set_trae_cookie(&cookie) {
            self.state.last_error = Some(format!("保存 Trae Cookie 失败：{err:#}"));
            cx.notify();
            return;
        }
        self.state.last_error = None;
        self.refresh_credits(cx);
    }

    /// Load the persisted credit snapshot into memory without a network call.
    pub fn load_credits(&mut self, cx: &mut Context<Self>) {
        let db_path = self.collector.db_path().to_path_buf();
        let loaded: anyhow::Result<Vec<CreditLot>> = (|| {
            let conn = sqlite::open_read(&db_path)?;
            let repo = CreditRepo::new(&conn);
            let mut lots = repo.list_provider(Provider::TeleAgent)?;
            lots.extend(repo.list_provider(Provider::Workbuddy)?);
            lots.extend(repo.list_provider(Provider::Trae)?);
            lots.extend(repo.list_provider(Provider::AtomCode)?);
            lots.extend(repo.list_provider(Provider::QwenWork)?);
            Ok(lots)
        })();
        match loaded {
            Ok(lots) if !lots.is_empty() => {
                self.state.credits.retain(|lot| {
                    !matches!(
                        lot.provider,
                        Provider::TeleAgent
                            | Provider::Workbuddy
                            | Provider::Trae
                            | Provider::AtomCode
                            | Provider::QwenWork
                    )
                });
                self.state.credits.extend(lots);
                self.state.credits.sort_by(|a, b| {
                    a.expires_at
                        .cmp(&b.expires_at)
                        .then_with(|| a.label.cmp(&b.label))
                });
                self.state.credit_state = CreditFetchState::Fetched {
                    at: Utc::now(),
                    count: self.state.credits.len(),
                    warnings: Vec::new(),
                };
            }
            _ => {}
        }
        let _ = cx;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        chrome_ua, edge_ua, is_credential_error, needs_token_refresh, push_fetch_failure,
        workbuddy_user_agents, HttpStatusError, WORKBUDDY_FALLBACK_UA,
    };
    use crate::app::state::CreditAlert;
    use crate::core::model::Provider;

    fn http_status(code: u16, text: &str) -> anyhow::Error {
        anyhow::Error::new(HttpStatusError {
            code,
            status: text.to_string(),
        })
    }

    #[test]
    fn auth_failures_trigger_token_refresh() {
        assert!(needs_token_refresh(401));
        assert!(needs_token_refresh(403));
    }

    #[test]
    fn other_statuses_do_not_trigger_refresh() {
        assert!(!needs_token_refresh(200));
        assert!(!needs_token_refresh(429));
        assert!(!needs_token_refresh(500));
        assert!(!needs_token_refresh(302));
    }

    #[test]
    fn http_auth_statuses_are_credential_errors() {
        assert!(is_credential_error(&http_status(401, "401 Unauthorized")));
        assert!(is_credential_error(&http_status(403, "403 Forbidden")));
        assert!(!is_credential_error(&http_status(
            500,
            "500 Internal Server Error"
        )));
        assert!(!is_credential_error(&http_status(
            429,
            "429 Too Many Requests"
        )));
    }

    #[test]
    fn envelope_auth_messages_are_credential_errors() {
        assert!(is_credential_error(&anyhow::anyhow!(
            "WorkBuddy summary returned code 401: invalid_token"
        )));
        assert!(is_credential_error(&anyhow::anyhow!(
            "Trae entitlement returned code 401: expired"
        )));
        assert!(is_credential_error(&anyhow::anyhow!(
            "AtomCode still rejects the token after refresh"
        )));
        assert!(!is_credential_error(&anyhow::anyhow!(
            "parse WorkBuddy summary JSON"
        )));
        assert!(!is_credential_error(&anyhow::anyhow!(
            "error sending request for url"
        )));
    }

    #[test]
    fn credential_failures_become_alerts() {
        let err = http_status(401, "401 Unauthorized");
        let mut warnings = Vec::new();
        let mut alerts: Vec<CreditAlert> = Vec::new();
        push_fetch_failure(Provider::Workbuddy, &err, &mut warnings, &mut alerts);
        assert_eq!(
            warnings,
            vec!["WorkBuddy 获取失败：http status 401 Unauthorized"]
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].provider, Provider::Workbuddy);
        assert!(alerts[0].message.contains("WorkBuddy 凭据已失效"));

        // Transient failures stay warnings only; no reminder banner.
        let mut warnings = Vec::new();
        let mut alerts = Vec::new();
        push_fetch_failure(
            Provider::Trae,
            &http_status(500, "500 Internal Server Error"),
            &mut warnings,
            &mut alerts,
        );
        assert_eq!(warnings.len(), 1);
        assert!(alerts.is_empty());
    }

    #[test]
    fn browser_ua_builders_zero_the_minor_segments() {
        assert!(edge_ua(159).ends_with("Chrome/159.0.0.0 Safari/537.36 Edg/159.0.0.0"));
        assert!(chrome_ua(159).ends_with("Chrome/159.0.0.0 Safari/537.36"));
        assert!(!chrome_ua(159).contains("Edg/"));
    }

    #[test]
    fn workbuddy_user_agents_always_has_a_fallback() {
        let candidates = workbuddy_user_agents();
        assert!(candidates.iter().any(|ua| ua == WORKBUDDY_FALLBACK_UA));
        // Deduplicated: a detected Edge 159 must not duplicate the fallback.
        let mut unique = candidates.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), candidates.len());
    }
}
