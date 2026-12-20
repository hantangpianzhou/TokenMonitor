//! AtomCode CodingPlan subscription parser.
//!
//! AtomCode is a subscription-based service (包月), not a credit-wallet service.
//! The `/coding-plan/status-v2` endpoint returns the active plan's expiry date,
//! remaining days, and token-window usage. This module turns that response
//! into a [`CreditLot`] whose `remaining` / `total` are day counts (not credits),
//! so the existing "earliest expiry" UI can render the deadline on the card.
//!
//! Auth flow: `~/.atomcode/auth.toml` holds an `access_token` + `refresh_token`.
//! The access token expires after 7 days; when the coding-plan API returns null
//! expiry fields (token stale), the caller refreshes via `/oauth/refresh` and
//! retries. The refreshed token is used in-memory only — auth.toml is never
//! modified by TokenMonitor.

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::Value;

use crate::core::model::{CreditLot, CreditSource, Provider};

/// CodingPlan status endpoint on AtomCode's API base.
pub const STATUS_URL: &str = "https://api.gitcode.com/api/v5/coding-plan/status-v2";
/// Token refresh endpoint on the platform server.
pub const REFRESH_URL: &str = "https://acs.atomgit.com/oauth/refresh";

// ---------------------------------------------------------------------------
// auth.toml reader
// ---------------------------------------------------------------------------

/// AtomCode login credentials recovered from `~/.atomcode/auth.toml`.
#[derive(Debug, Clone)]
pub struct AtomCodeAuth {
    pub access_token: String,
    pub refresh_token: String,
}

/// Read `access_token` and `refresh_token` from `~/.atomcode/auth.toml`.
///
/// The file is a simple TOML document; no `toml` crate dependency is needed —
/// the two keys sit at the top level before any `[section]` header.
pub fn read_auth_toml() -> Result<AtomCodeAuth> {
    let home = crate::platform::home_dir().context("resolve home directory")?;
    let path = home.join(".atomcode").join("auth.toml");
    let content =
        std::fs::read_to_string(&path).with_context(|| format!("读取 {} 失败", path.display()))?;

    let access_token = extract_toml_string(&content, "access_token")
        .ok_or_else(|| anyhow!("auth.toml 缺少 access_token"))?;
    let refresh_token = extract_toml_string(&content, "refresh_token")
        .ok_or_else(|| anyhow!("auth.toml 缺少 refresh_token"))?;

    Ok(AtomCodeAuth {
        access_token,
        refresh_token,
    })
}

/// Extract `key = "value"` from a TOML document (top-level only, before any
/// `[section]` header). Returns the unquoted string value.
fn extract_toml_string(content: &str, key: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            break; // past top-level keys
        }
        if let Some(rest) = trimmed.strip_prefix(key) {
            let rest = rest.trim_start().strip_prefix('=')?.trim();
            if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
                return Some(rest[1..rest.len() - 1].to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Status-v2 parser
// ---------------------------------------------------------------------------

/// Parse the `/coding-plan/status-v2` JSON body into a [`CreditLot`].
///
/// Returns `Ok(vec![])` when the subscription is not active (null expiry /
/// null remaining_days) — the caller treats an empty vec as "no lot to show".
pub fn parse_status_v2(body: &str, captured_at: DateTime<Utc>) -> Result<Vec<CreditLot>> {
    let root: Value = serde_json::from_str(body).context("parse status-v2 JSON")?;

    // The plan info lives under `codingplan_free` (or a future
    // `codingplan_paid`); fall back to top-level `expires_at` for robustness.
    let plan = root
        .get("codingplan_free")
        .or_else(|| root.get("codingplan_paid"))
        .or_else(|| root.get("codingplan_pro"))
        .or_else(|| root.get("codingplan_max"));

    let Some(plan) = plan else {
        return Ok(Vec::new());
    };

    let expires_at = plan
        .get("expires_at")
        .and_then(parse_date_value)
        .or_else(|| root.get("expires_at").and_then(parse_date_value));

    let remaining_days = plan.get("remaining_days").and_then(Value::as_i64);

    // No expiry or no remaining days → subscription not active / not claimed.
    let Some(expires_at) = expires_at else {
        return Ok(Vec::new());
    };
    let Some(remaining) = remaining_days else {
        return Ok(Vec::new());
    };

    if remaining <= 0 {
        return Ok(Vec::new());
    }

    let label = plan
        .get("plan_name")
        .and_then(Value::as_str)
        .unwrap_or("AtomCode 包月")
        .to_string();

    let plan_code = plan
        .get("plan_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let total_days = plan
        .get("total_days")
        .and_then(Value::as_i64)
        .unwrap_or(remaining);

    Ok(vec![CreditLot {
        provider: Provider::AtomCode,
        label,
        remaining: remaining as f64,
        total: total_days as f64,
        expires_at: Some(expires_at),
        plan_code,
        source: CreditSource::Api,
        captured_at,
    }])
}

/// Parse an `expires_at` value that may be a date string ("2026-12-15"),
/// epoch seconds (1796...), epoch milliseconds, or an RFC 3339 string.
fn parse_date_value(v: &Value) -> Option<DateTime<Utc>> {
    if let Some(s) = v.as_str() {
        return parse_date_str(s);
    }
    if let Some(n) = v.as_i64() {
        return epoch_to_utc(n);
    }
    None
}

/// Parse "2026-12-15" (YYYY-MM-DD) or an RFC 3339 string into UTC.
fn parse_date_str(s: &str) -> Option<DateTime<Utc>> {
    // Try YYYY-MM-DD first (the format AtomCode actually returns).
    if let Ok(d) = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(
            d.and_hms_opt(0, 0, 0)?,
            Utc,
        ));
    }
    // Fall back to RFC 3339.
    DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Convert an epoch value (seconds or milliseconds) to UTC.
fn epoch_to_utc(n: i64) -> Option<DateTime<Utc>> {
    let secs = if n > 100_000_000_000 { n / 1000 } else { n };
    Utc.timestamp_opt(secs, 0).single()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 8, 0, 0, 0).unwrap()
    }

    /// Realistic response matching the live AtomCode API output.
    fn fixture() -> &'static str {
        r#"{
  "codingplan_free": {
    "plan_name": "CodingPlan Lite-体验版",
    "plan_type": "Lite-beta",
    "status": 1,
    "claimed_at": "2026-12-08",
    "expires_at": "2026-12-15",
    "remaining_days": 7,
    "total_days": 7,
    "apply_id": 116758
  },
  "current_usage": {
    "placeholder": false,
    "window_token_limit": 300,
    "window_tokens_used": 0,
    "usage_percent": 0,
    "window_hours": 5
  },
  "audit_status": 1,
  "plan_type": "Lite-beta",
  "expires_at": "2026-12-15"
}"#
    }

    #[test]
    fn parses_plan_expiry_from_date_string() {
        let lots = parse_status_v2(fixture(), now()).unwrap();
        assert_eq!(lots.len(), 1);
        let lot = &lots[0];
        assert_eq!(lot.provider, Provider::AtomCode);
        assert_eq!(lot.label, "CodingPlan Lite-体验版");
        assert_eq!(lot.remaining, 7.0);
        assert_eq!(lot.total, 7.0);
        assert_eq!(lot.plan_code, "Lite-beta");
        // "2026-12-15" parsed as midnight UTC.
        assert_eq!(
            lot.expires_at.unwrap().to_rfc3339(),
            "2026-12-15T00:00:00+00:00"
        );
    }

    /// A stale token returns null expiry fields — the parser yields an empty
    /// vec so the card shows nothing instead of a fake deadline.
    #[test]
    fn null_expiry_yields_no_lot() {
        let body = r#"{
  "codingplan_free": {
    "plan_name": "CodingPlan Lite",
    "plan_type": null,
    "status": -1,
    "claimed_at": null,
    "expires_at": null,
    "remaining_days": null,
    "total_days": 30
  }
}"#;
        assert!(parse_status_v2(body, now()).unwrap().is_empty());
    }

    #[test]
    fn zero_remaining_days_yields_no_lot() {
        let body = r#"{
  "codingplan_free": {
    "plan_name": "CodingPlan Lite",
    "expires_at": "2026-12-15",
    "remaining_days": 0,
    "total_days": 7
  }
}"#;
        assert!(parse_status_v2(body, now()).unwrap().is_empty());
    }

    #[test]
    fn extract_toml_string_finds_top_level_keys() {
        let toml = r#"access_token = "abc123"
refresh_token = "def456"
token_type = "Bearer"

[user]
id = "xyz"
"#;
        assert_eq!(extract_toml_string(toml, "access_token").unwrap(), "abc123");
        assert_eq!(
            extract_toml_string(toml, "refresh_token").unwrap(),
            "def456"
        );
        // Section values are not top-level keys.
        assert_eq!(extract_toml_string(toml, "id"), None);
    }

    #[test]
    fn epoch_handles_seconds_and_milliseconds() {
        let secs = 1_796_700_000i64; // ~2026-12-08 in seconds
        let as_ms = secs * 1000; // same instant in milliseconds
        assert_eq!(epoch_to_utc(secs), epoch_to_utc(as_ms));
    }
}
