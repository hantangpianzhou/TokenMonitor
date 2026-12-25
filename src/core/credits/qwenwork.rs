//! QwenWork (千问办公 CN) credit balance parsing and local login discovery.
//!
//! QwenWork is an Electron app. Its desktop UI store (`agents.db`) has no
//! credit balance; the real balance lives on `gateway.qwenwork.cn` and is
//! fetched by the app itself with a per-user OAuth access token stored in
//! `%APPDATA%\QwenWorkCN\auth-v2.dat`:
//!
//! ```text
//! Local State  ->  os_crypt.encrypted_key  --DPAPI-->  32-byte AES key
//! auth-v2.dat  ->  "v10" || nonce(12) || AES-256-GCM(key, JSON)
//! JSON         ->  { "token": "...", "expiresAt": RFC3339, "endpoints": { "apiOrigin": ... } }
//! ```
//!
//! That is the same Chromium `os_crypt` scheme TeleAgent uses, so the token is
//! unwrapped only for the same Windows user on the same machine. TokenMonitor
//! never writes to QwenWork's profile and sends the bearer token only to the
//! `apiOrigin` found in that profile (normally `https://gateway.qwenwork.cn`).
//!
//! Two endpoints expose the balance:
//! - `GET /api/v1/adapter/user/wallets` returns `active_wallets.wallets[]`,
//!   each with `balance` and `valid_to` (the exact expiry model of
//!   [`CreditLot`]).
//! - `GET /api/v1/adapter/user/account-context?include=user,plan,quota`
//!   returns the aggregate `quota.remaining` and `plan.next_due_date`, used as
//!   a fallback when the wallets ledger is unavailable.

use anyhow::{anyhow, bail, Context as _, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde_json::Value;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};

use crate::core::model::{CreditLot, CreditSource, Provider};
use crate::platform::dpapi_unprotect;

/// Web console where the user can log in / view subscription and credits.
pub const WEB_URL: &str = "https://qwenwork.cn/subscribe?scope=personal";
/// Default API origin; overridden by `endpoints.apiOrigin` in `auth-v2.dat`.
pub const DEFAULT_API_ORIGIN: &str = "https://gateway.qwenwork.cn";
/// User-Agent QwenWork itself sends to its gateway.
pub const USER_AGENT: &str = "qoderwork/2.8.0";
/// Wallet ledger path, relative to `apiOrigin`.
pub const WALLETS_PATH: &str = "/api/v1/adapter/user/wallets";
/// Aggregate account context path, relative to `apiOrigin` (fallback).
pub const ACCOUNT_CONTEXT_PATH: &str =
    "/api/v1/adapter/user/account-context?include=user,plan,quota&allow_partial=true";
/// Profile directory name under `%APPDATA%`.
const PROFILE_DIR: &str = "QwenWorkCN";
/// Override the profile root (useful for tests / non-standard installs).
const PROFILE_OVERRIDE: &str = "TOKEN_MONITOR_QWENWORK_PROFILE";
/// Electron safeStorage prefix for DPAPI-wrapped AES-256-GCM blobs.
const V10_PREFIX: &[u8] = b"v10";

/// Access token recovered from QwenWork's own local profile.
#[derive(Debug, Clone)]
pub struct QwenWorkAuth {
    pub token: String,
    pub api_origin: String,
    pub expires_at: Option<DateTime<Utc>>,
}

impl QwenWorkAuth {
    /// Whether the token still looks usable at `now`. QwenWork refreshes
    /// `auth-v2.dat` on its own, so a stale file means the user should log in
    /// again rather than our app trying to drive OAuth.
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|e| e > now)
    }
}

/// Resolve `%APPDATA%\QwenWorkCN` (or the override path).
fn profile_root() -> Result<std::path::PathBuf> {
    if let Ok(p) = std::env::var(PROFILE_OVERRIDE) {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return Ok(std::path::PathBuf::from(trimmed));
        }
    }
    dirs::data_dir()
        .map(|dir| dir.join(PROFILE_DIR))
        .ok_or_else(|| anyhow!("无法定位用户数据目录（%APPDATA%）"))
}

/// Unwrap Chromium's `os_crypt.encrypted_key` from `Local State` via DPAPI.
fn crypto_key(root: &std::path::Path) -> Result<Vec<u8>> {
    let state_path = root.join("Local State");
    let raw = std::fs::read_to_string(&state_path)
        .with_context(|| format!("读取 {} 失败", state_path.display()))?;
    let state: Value = serde_json::from_str(&raw).context("Local State 不是合法 JSON")?;
    let encoded = state["os_crypt"]["encrypted_key"]
        .as_str()
        .ok_or_else(|| anyhow!("Local State 缺少 os_crypt.encrypted_key"))?;
    let blob = B64
        .decode(encoded)
        .context("os_crypt.encrypted_key 不是 base64")?;
    let blob = blob
        .strip_prefix(b"DPAPI")
        .ok_or_else(|| anyhow!("os_crypt.encrypted_key 不是 DPAPI 格式"))?;
    let key =
        dpapi_unprotect(blob).ok_or_else(|| anyhow!("DPAPI 解密失败（需同一 Windows 用户）"))?;
    if key.len() != 32 {
        bail!("解出的 AES key 长度异常：{}", key.len());
    }
    Ok(key)
}

/// Decrypt a raw `v10 || nonce(12) || AES-256-GCM` blob (not base64-encoded).
fn decrypt_v10(key: &[u8], blob: &[u8]) -> Result<String> {
    let payload = blob
        .strip_prefix(V10_PREFIX)
        .ok_or_else(|| anyhow!("auth-v2.dat 不是 v10 格式"))?;
    if payload.len() < 12 + 16 {
        bail!("auth-v2.dat 密文长度不足");
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("AES key 无效"))?;
    let plain = cipher
        .decrypt(Nonce::from_slice(&payload[..12]), &payload[12..])
        .map_err(|_| anyhow!("AES-GCM 解密失败（key 与密文不匹配）"))?;
    String::from_utf8(plain).context("解密结果不是 UTF-8")
}

fn parse_expiry(value: Option<&Value>) -> Option<DateTime<Utc>> {
    match value? {
        Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc)),
        Value::Number(n) => {
            let ms = n.as_i64()?;
            let secs = if ms > 100_000_000_000 { ms / 1000 } else { ms };
            DateTime::from_timestamp(secs, 0)
        }
        _ => None,
    }
}

/// Read QwenWork's live access token from its own profile. No network call.
pub fn read_local_auth() -> Result<QwenWorkAuth> {
    read_local_auth_from(&profile_root()?)
}

/// Same as [`read_local_auth`], for an explicit profile root (testable).
pub fn read_local_auth_from(root: &std::path::Path) -> Result<QwenWorkAuth> {
    let key = crypto_key(root)?;
    let auth_path = root.join("auth-v2.dat");
    let raw =
        std::fs::read(&auth_path).with_context(|| format!("读取 {} 失败", auth_path.display()))?;
    let plain = decrypt_v10(&key, &raw)?;
    let doc: Value = serde_json::from_str(&plain).context("auth-v2.dat 不是合法 JSON")?;
    let token = doc["token"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("auth-v2.dat 缺少 token（QwenWork 未登录）"))?
        .to_string();
    let api_origin = doc["endpoints"]["apiOrigin"]
        .as_str()
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .unwrap_or(DEFAULT_API_ORIGIN)
        .trim_end_matches('/')
        .to_string();
    Ok(QwenWorkAuth {
        token,
        api_origin,
        expires_at: parse_expiry(doc.get("expiresAt")),
    })
}

/// Build the wallets URL for an authenticated profile.
pub fn wallets_url(auth: &QwenWorkAuth) -> String {
    format!("{}{}", auth.api_origin, WALLETS_PATH)
}

/// Build the account-context fallback URL for an authenticated profile.
pub fn account_context_url(auth: &QwenWorkAuth) -> String {
    format!("{}{}", auth.api_origin, ACCOUNT_CONTEXT_PATH)
}

/// Parse `GET /api/v1/adapter/user/wallets` into one [`CreditLot`] per active
/// wallet. Each wallet carries its own `valid_to`, so the dashboard's
/// earliest-expiry display picks the batch actually at risk.
pub fn parse_wallets(body: &str, captured_at: DateTime<Utc>) -> Result<Vec<CreditLot>> {
    let root: Value = serde_json::from_str(body).context("解析 QwenWork wallets JSON 失败")?;
    if let Some(code) = root.get("code").and_then(Value::as_str) {
        let lower = code.to_ascii_lowercase();
        if lower != "ok" && lower != "success" {
            bail!("QwenWork wallets 返回错误码：{code}");
        }
    }
    let wallets = root["data"]["active_wallets"]["wallets"]
        .as_array()
        .ok_or_else(|| anyhow!("QwenWork wallets 缺少 active_wallets.wallets"))?;
    let mut lots = Vec::new();
    for wallet in wallets {
        let Some(balance) = wallet.get("balance").and_then(Value::as_f64) else {
            continue;
        };
        if !balance.is_finite() || balance <= 0.0 {
            continue;
        }
        let Some(valid_to) = parse_expiry(wallet.get("valid_to")) else {
            continue;
        };
        let expiry_key = valid_to.to_rfc3339();
        lots.push(CreditLot {
            provider: Provider::QwenWork,
            label: "QwenWork 积分".to_string(),
            remaining: balance,
            total: balance,
            expires_at: Some(valid_to),
            plan_code: format!("qwenwork-wallet-{expiry_key}"),
            source: CreditSource::Api,
            captured_at,
        });
    }
    Ok(lots)
}

/// Fallback parser for `GET /api/v1/adapter/user/account-context`, which
/// reports only an aggregate `quota.remaining` plus the plan's `next_due_date`.
pub fn parse_account_context(body: &str, captured_at: DateTime<Utc>) -> Result<Vec<CreditLot>> {
    let root: Value =
        serde_json::from_str(body).context("解析 QwenWork account-context JSON 失败")?;
    if let Some(code) = root.get("code").and_then(Value::as_str) {
        let lower = code.to_ascii_lowercase();
        if lower != "ok" && lower != "success" {
            bail!("QwenWork account-context 返回错误码：{code}");
        }
    }
    let data = &root["data"];
    let Some(remaining) = data["quota"]["remaining"].as_f64() else {
        return Ok(Vec::new());
    };
    if !remaining.is_finite() || remaining <= 0.0 {
        return Ok(Vec::new());
    }
    let expires_at = parse_expiry(data["plan"].get("next_due_date"));
    let label = data["plan"]["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("QwenWork 积分")
        .to_string();
    Ok(vec![CreditLot {
        provider: Provider::QwenWork,
        label,
        remaining,
        total: remaining,
        expires_at,
        plan_code: "qwenwork-plan".to_string(),
        source: CreditSource::Api,
        captured_at,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 25, 0, 0, 0).unwrap()
    }

    #[test]
    fn parses_active_wallets_into_expiring_lots() {
        let body = r#"{"code":"ok","data":{"active_wallets":{"wallets":[
            {"balance":500,"valid_to":"2027-01-21T13:18:12+08:00"},
            {"balance":10.9221,"valid_to":"2027-01-21T16:36:10.295+08:00"},
            {"balance":0,"valid_to":"2027-01-21T16:56:24.459+08:00"},
            {"balance":300,"valid_to":"2027-03-21T13:16:25.659+08:00"}
        ],"total":4,"page_size":20,"page_number":1}}}"#;
        let lots = parse_wallets(body, now()).unwrap();
        assert_eq!(lots.len(), 3);
        assert_eq!(lots[0].provider, Provider::QwenWork);
        assert_eq!(lots[0].remaining, 500.0);
        assert_eq!(lots[0].total, 500.0);
        assert_eq!(lots[0].source, CreditSource::Api);
        assert_eq!(
            lots[0].expires_at.unwrap().to_rfc3339(),
            "2027-01-21T05:18:12+00:00"
        );
        assert_eq!(lots[1].remaining, 10.9221);
        assert_eq!(lots[2].remaining, 300.0);
        // Distinct expiry keys keep the credit_key unique across lots.
        assert_ne!(lots[0].plan_code, lots[1].plan_code);
        assert_eq!(CreditLot::active_balance(&lots, now()), 810.9221);
    }

    #[test]
    fn rejects_error_envelope_and_missing_wallets() {
        assert!(parse_wallets(r#"{"code":"unauthorized"}"#, now()).is_err());
        assert!(parse_wallets(r#"{"code":"ok","data":{}}"#, now()).is_err());
        assert!(parse_wallets(
            r#"{"code":"ok","data":{"active_wallets":{"wallets":[]}}}"#,
            now()
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn account_context_fallback_uses_quota_and_plan_due_date() {
        let body = r#"{"code":"ok","data":{"plan":{"name":"个人基础版","next_due_date":"2027-01-21T05:18:12Z"},"quota":{"total":null,"used":null,"remaining":840.9221}}}"#;
        let lots = parse_account_context(body, now()).unwrap();
        assert_eq!(lots.len(), 1);
        assert_eq!(lots[0].label, "个人基础版");
        assert_eq!(lots[0].remaining, 840.9221);
        assert_eq!(
            lots[0].expires_at.unwrap().to_rfc3339(),
            "2027-01-21T05:18:12+00:00"
        );
        assert_eq!(lots[0].plan_code, "qwenwork-plan");
    }

    #[test]
    fn v10_blob_roundtrips_and_rejects_wrong_key() {
        let key = [9u8; 32];
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce_bytes = [4u8; 12];
        let sealed = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), &b"{\"token\":\"x\"}"[..])
            .unwrap();
        let mut blob = V10_PREFIX.to_vec();
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&sealed);
        assert_eq!(decrypt_v10(&key, &blob).unwrap(), r#"{"token":"x"}"#);
        assert!(decrypt_v10(&[8u8; 32], &blob).is_err());
        assert!(decrypt_v10(&key, b"v11garbage").is_err());
    }

    #[test]
    fn parses_expiry_in_rfc3339_and_epoch_millis() {
        let rfc = parse_expiry(Some(&Value::String("2026-12-28T06:11:50.824Z".into()))).unwrap();
        assert_eq!(rfc.timestamp(), 1798438310);
        let epoch = parse_expiry(Some(&Value::Number(1798438310824u64.into()))).unwrap();
        assert_eq!(epoch.timestamp(), rfc.timestamp());
    }

    #[test]
    fn urls_follow_profile_api_origin() {
        let auth = QwenWorkAuth {
            token: "t".into(),
            api_origin: "https://gateway.qwenwork.cn".into(),
            expires_at: None,
        };
        assert_eq!(
            wallets_url(&auth),
            "https://gateway.qwenwork.cn/api/v1/adapter/user/wallets"
        );
        assert!(account_context_url(&auth).contains("include=user,plan,quota"));
    }
}
