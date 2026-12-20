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
use super::state::CreditFetchState;

/// WorkBuddy's gateway rejects non-browser user agents with 401
/// `invalid_token` even when the session cookie is valid. Verified by
/// probing the same cookie with a custom UA (401) and this UA (200).
const WORKBUDDY_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";

/// How often the account-side credit snapshot is refreshed while the app runs.
/// The first fetch happens at startup; this low-frequency timer only covers
/// later updates. Deliberately hourly: balances change on human timescales and
/// every refresh hits several third-party endpoints.
const CREDIT_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Drain a response body into a string, erroring on non-2xx status.
async fn response_text(response: Response<AsyncBody>) -> anyhow::Result<String> {
    if !response.status().is_success() {
        anyhow::bail!("http status {}", response.status());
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
/// `user_agent` must match the session's origin: a cookie harvested from the
/// Electron client only validates with the client's own UA, a cookie pasted
/// from the browser only with the browser UA. Sending the wrong one returns
/// `401 invalid_token` even though the cookie is fine.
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
async fn fetch_workbuddy(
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
        let (token, user_id, stale_note) = match crate::collector::teleagent_local::discover() {
            Ok(cred) if cred.is_live(now) => (cred.token, cred.user_id, None),
            Ok(cred) => {
                let has_manual =
                    !manual_token.trim().is_empty() && !manual_user_id.trim().is_empty();
                let note = (!has_manual).then(|| {
                    format!(
                        "本机 TeleAgent 登录已于 {} 过期，请重新登录或手填 token",
                        cred.expires_at
                            .map(|e| e.format("%m-%d %H:%M").to_string())
                            .unwrap_or_else(|| "未知时间".to_string())
                    )
                });
                (manual_token, manual_user_id, note)
            }
            // No profile / unreadable profile: stay silent, the user may
            // not have TeleAgent installed at all.
            Err(_) => (manual_token, manual_user_id, None),
        };
        let manual_workbuddy = self.collector.workbuddy_cookie();
        let trae_cookie = self.collector.trae_cookie();
        // AtomCode credentials are auto-discovered from ~/.atomcode/auth.toml
        // — no manual entry needed (like TeleAgent's Electron profile).
        let has_atomcode = crate::core::credits::atomcode::read_auth_toml().is_ok();
        // Prefer WorkBuddy's own devtools endpoint when the client is running
        // with `--remote-debugging-port`: it hands over a live cookie with no
        // decryption and without quitting the client (whose cookie DB is
        // exclusively locked). The pasted browser cookie is the fallback.
        let cdp_port = crate::collector::workbuddy_cdp::DEFAULT_PORT;
        let cdp_available = crate::collector::workbuddy_cdp::is_available(cdp_port);
        let has_teleagent = !token.trim().is_empty() && !user_id.trim().is_empty();
        let has_workbuddy = cdp_available || !manual_workbuddy.trim().is_empty();
        let has_trae = !trae_cookie.trim().is_empty();

        if !has_teleagent && !has_workbuddy && !has_trae && !has_atomcode {
            self.state.credit_state = match stale_note {
                Some(note) => CreditFetchState::Failed(note),
                None => CreditFetchState::Idle,
            };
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
            if let Some(note) = stale_note {
                warnings.push(note);
            }

            if has_teleagent {
                match fetch_teleagent(&client, &token, &user_id)
                    .await
                    .and_then(|body| parse_points_detail(&body, Utc::now()))
                {
                    Ok(lots) => fetched.push((Provider::TeleAgent, lots)),
                    Err(err) => warnings.push(format!(
                        "{} 获取失败：{err:#}",
                        Provider::TeleAgent.display_name()
                    )),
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
                let (cookie, user_agent) = match cdp_session.as_ref() {
                    Some(session) => (session.cookie.as_str(), session.user_agent.as_str()),
                    None => (manual_workbuddy.as_str(), WORKBUDDY_USER_AGENT),
                };
                match fetch_workbuddy(&client, cookie, user_agent).await {
                    Ok(lots) => fetched.push((Provider::Workbuddy, lots)),
                    Err(err) => warnings.push(format!(
                        "{} 获取失败：{err:#}",
                        Provider::Workbuddy.display_name()
                    )),
                }
            }
            if has_trae {
                match fetch_trae(&client, &trae_cookie).await {
                    Ok(lots) => fetched.push((Provider::Trae, lots)),
                    Err(err) => warnings.push(format!(
                        "{} 获取失败：{err:#}",
                        Provider::Trae.display_name()
                    )),
                }
            }
            if has_atomcode {
                match fetch_atomcode(&client).await {
                    Ok(lots) => fetched.push((Provider::AtomCode, lots)),
                    Err(err) => warnings.push(format!(
                        "{} 获取失败：{err:#}",
                        Provider::AtomCode.display_name()
                    )),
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
    use super::needs_token_refresh;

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
}
