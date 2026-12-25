//! Pure parser for Trae CN's account-side entitlement endpoint.
//!
//! The web dashboard exchanges its session cookie for a short-lived
//! `Cloud-IDE-JWT`, then lists the user's credit packs:
//!
//! ```text
//! POST https://api.trae.cn/cloudide/api/v3/common/GetUserToken       {}
//!   -> Result.Token
//! POST https://api.trae.cn/trae/api/v2/pay/user_current_entitlement_list
//!   {"require_usage":true,"full_data":true}
//!   Authorization: Cloud-IDE-JWT <token>
//! ```
//!
//! Verified against a live web-dashboard request captured 2026-12-08:
//! 31 packs produced 27 usable lots totalling 3071.55 credits, matching the
//! endpoint's own `total_balance`. Field shapes below come from that response:
//!
//! ```text
//! expireAt = pack.expire_time || pack.entitlement_base_info.end_time  // unix seconds
//! limit    = pack.entitlement_base_info.quota.credits_limit
//! used     = pack.usage.credits_amount
//! remain   = limit - used
//! ```
//!
//! The web JWT is short-lived (`exp - iat` = 8h), but the session cookie that
//! mints it lasts ~60d, so a single cookie entry keeps this working for weeks:
//! each refresh exchanges it for a fresh JWT automatically.
//!
//! Only the first 72h matters to the userscript this was modelled on; here we
//! parse *every* pack so the dashboard can rank the soonest-expiring lots.
//! The parser stays tolerant of response envelopes (top-level / `data` /
//! `Result`), numeric or string timestamps (seconds or millis), and several
//! aliases for the batch name and id.

use std::collections::HashSet;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};

use crate::core::model::credit::credit_key;
use crate::core::model::{CreditLot, CreditSource, Provider};

/// Exchange the browser session cookie for a short-lived API JWT.
pub const GET_TOKEN_URL: &str = "https://api.trae.cn/cloudide/api/v3/common/GetUserToken";
/// Per-pack entitlements, including each pack's own expiry.
pub const ENTITLEMENT_URL: &str =
    "https://api.trae.cn/trae/api/v2/pay/user_current_entitlement_list";
pub const ORIGIN: &str = "https://www.trae.cn";
pub const REFERER: &str = "https://www.trae.cn/";
/// Usage dashboard the user logs into to view credit packs and copy the
/// session cookie ("头像 → 用量管理").
pub const WEB_URL: &str = "https://www.trae.cn/dashboard#usage";
/// Trae's gateway (like WorkBuddy's) is picky about non-browser clients.
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";

/// What the user pasted into the settings form. The web client normally
/// exchanges a browser cookie for a JWT, but DevTools users often copy the
/// already-built `Authorization` header instead — accept both so neither
/// capture route dead-ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraeCredential<'a> {
    /// Full browser cookie (`session=...; ...`): exchange via GetUserToken.
    Cookie(&'a str),
    /// An `Authorization` value already prefixed with `Cloud-IDE-JWT` / `Bearer`.
    Authorization(&'a str),
}

pub fn classify_credential(raw: &str) -> TraeCredential<'_> {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("cloud-ide-jwt ") || lower.starts_with("bearer ") {
        TraeCredential::Authorization(s)
    } else {
        TraeCredential::Cookie(s)
    }
}

pub fn token_request_body() -> String {
    "{}".to_string()
}

/// `full_data: true` is what makes the backend include the pack list; without
/// it only the aggregate `usage_summary` comes back (no per-batch expiries).
pub fn entitlement_request_body() -> String {
    json!({ "require_usage": true, "full_data": true }).to_string()
}

fn number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
}

/// Trae returns unix **seconds**, but some fields have been observed as
/// millis. Values above ~1e12 seconds are unambiguously millis (year 33658),
/// so normalise defensively. String timestamps are accepted too.
fn parse_unix(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = number(value)?;
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let secs = if raw > 1e12 { raw / 1000.0 } else { raw };
    Utc.timestamp_opt(secs as i64, 0).single()
}

/// The entitlement list may sit at the root or be wrapped in `data` / `Result`
/// depending on the gateway version. Try all three before giving up.
fn find_pack_list<'a>(root: &'a Value) -> Option<&'a Vec<Value>> {
    const KEY: &str = "user_entitlement_pack_list";
    root.get(KEY)
        .and_then(Value::as_array)
        .or_else(|| {
            root.get("data")
                .and_then(|d| d.get(KEY))
                .and_then(Value::as_array)
        })
        .or_else(|| {
            root.get("Result")
                .and_then(|d| d.get(KEY))
                .and_then(Value::as_array)
        })
}

fn first_string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = value.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.trim());
            }
        }
    }
    None
}

fn label_for(pack: &Value, base: Option<&Value>, expires_at: Option<DateTime<Utc>>) -> String {
    const NAME_KEYS: &[&str] = &[
        "display_desc",
        "name",
        "title",
        "display_name",
        "entitlement_name",
        "activity_name",
        "pack_name",
        "product_name",
        "group_name",
    ];
    if let Some(s) = first_string(pack, NAME_KEYS) {
        return s.to_string();
    }
    if let Some(base) = base {
        if let Some(s) = first_string(base, NAME_KEYS) {
            return s.to_string();
        }
    }
    // No name in the payload: keep rows distinguishable by their expiry date
    // (Beijing time) instead of labelling every pack identically.
    match expires_at {
        Some(exp) => format!(
            "Trae 积分 · {}",
            exp.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
                .format("%m-%d")
        ),
        None => "Trae 积分".to_string(),
    }
}

fn plan_code_for(pack: &Value, base: Option<&Value>, index: usize) -> String {
    const ID_KEYS: &[&str] = &[
        "id",
        "entitlement_id",
        "pack_id",
        "entitlement_pack_id",
        "product_code",
        "plan_code",
        "quota_id",
    ];
    for container in [Some(pack), base].into_iter().flatten() {
        for key in ID_KEYS {
            if let Some(v) = container.get(key) {
                if let Some(s) = v.as_str() {
                    if !s.trim().is_empty() {
                        return s.trim().to_string();
                    }
                }
                if let Some(n) = v.as_i64() {
                    return n.to_string();
                }
            }
        }
    }
    // Fall back to a positional key so two identically-shaped packs never
    // collapse into one row. Snapshots are replaced wholesale each refresh,
    // so a positional id does not need to be stable across refreshes.
    format!("idx:{index}")
}

fn lot_from_pack(pack: &Value, index: usize, captured_at: DateTime<Utc>) -> Option<CreditLot> {
    let base = pack.get("entitlement_base_info");
    let total = number(
        base.and_then(|b| b.get("quota"))
            .and_then(|q| q.get("credits_limit")),
    )
    .or_else(|| number(pack.get("credits_limit")))
    .unwrap_or(0.0);
    let used = number(pack.get("usage").and_then(|u| u.get("credits_amount")))
        .or_else(|| number(pack.get("credits_amount")))
        .unwrap_or(0.0);
    let remaining = total - used;
    if remaining <= 0.0 {
        return None;
    }

    let expires_at = parse_unix(pack.get("expire_time"))
        .or_else(|| parse_unix(base.and_then(|b| b.get("end_time"))));

    // Packs with no usable expiry are permanent entitlements; keep them out
    // of the "earliest expiring" ranking entirely (CreditLot::earliest_active
    // already ignores None, but they would otherwise pad the snapshot).
    if expires_at.is_none() {
        return None;
    }

    Some(CreditLot {
        provider: Provider::Trae,
        label: label_for(pack, base, expires_at),
        remaining,
        total,
        expires_at,
        plan_code: plan_code_for(pack, base, index),
        source: CreditSource::Api,
        captured_at,
    })
}

/// Extract the short-lived JWT from `GetUserToken`. Also accepts already-built
/// `Authorization` values so the caller can skip the exchange step.
pub fn parse_cloud_ide_token(body: &str) -> Result<String> {
    let root: Value = serde_json::from_str(body).context("parse Trae GetUserToken JSON")?;
    if let Some(code) = root.get("code").and_then(Value::as_i64) {
        if code != 0 && code != 200 {
            let msg = root
                .get("message")
                .or_else(|| root.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            anyhow::bail!("Trae GetUserToken returned code {code}: {msg}");
        }
    }
    let token = root
        .get("Result")
        .and_then(|r| r.get("Token").or_else(|| r.get("token")))
        .and_then(Value::as_str)
        .or_else(|| {
            root.get("data")
                .and_then(|d| d.get("Token"))
                .and_then(Value::as_str)
        })
        .or_else(|| root.get("Token").and_then(Value::as_str))
        .or_else(|| root.get("token").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("missing Result.Token in Trae GetUserToken response — cookie may be stale")?;
    Ok(token.to_string())
}

/// Parse the entitlement response into credit lots. Expired packs are kept
/// (they are filtered by `CreditLot::earliest_active`), but packs with no
/// remaining credits or no usable expiry are dropped.
pub fn parse_entitlements(body: &str, captured_at: DateTime<Utc>) -> Result<Vec<CreditLot>> {
    let root: Value = serde_json::from_str(body).context("parse Trae entitlement JSON")?;
    if let Some(code) = root.get("code").and_then(Value::as_i64) {
        if code != 0 && code != 200 {
            let msg = root
                .get("message")
                .or_else(|| root.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            anyhow::bail!("Trae entitlement returned code {code}: {msg}");
        }
    }
    let packs = find_pack_list(&root).context(
        "missing user_entitlement_pack_list in Trae response — cookie/JWT may be stale or full_data was ignored",
    )?;

    let mut seen = HashSet::new();
    let mut lots = Vec::new();
    for (index, pack) in packs.iter().enumerate() {
        if let Some(lot) = lot_from_pack(pack, index, captured_at) {
            if seen.insert(credit_key(&lot)) {
                lots.push(lot);
            }
        }
    }
    Ok(lots)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-07 03:00 UTC (11:00 Beijing). Fixture timestamps below are
    /// deliberately relative to this instant — use a real "now" baseline or
    /// every pack looks expired and `earliest_active` returns None.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 7, 3, 0, 0).unwrap()
    }

    /// Shape mirrors the real `user_current_entitlement_list` response:
    /// pack list at root, `display_desc` for names, unix-second expiries.
    fn fixture() -> &'static str {
        r#"{
          "code": 0,
          "user_entitlement_pack_list": [
            {
              "display_desc": "签到奖励",
              "id": 91001,
              "expire_time": 1796809080,
              "entitlement_base_info": {
                "end_time": 1796809080,
                "quota": { "credits_limit": 100 }
              },
              "usage": { "credits_amount": 36.68 }
            },
            {
              "display_desc": "每月登录赠送",
              "entitlement_base_info": {
                "end_time": "1796895480",
                "quota": { "credits_limit": "200" }
              },
              "usage": { "credits_amount": 0 }
            },
            {
              "id": 91003,
              "expire_time": 1796981880,
              "entitlement_base_info": {
                "quota": { "credits_limit": 2900 }
              },
              "usage": { "credits_amount": 400 }
            },
            {
              "id": 91004,
              "expire_time": 1796549880,
              "entitlement_base_info": {
                "name": "已用完批次",
                "quota": { "credits_limit": 50 }
              },
              "usage": { "credits_amount": 50 }
            },
            {
              "id": 91005,
              "entitlement_base_info": {
                "name": "永久权益",
                "quota": { "credits_limit": 9999 }
              },
              "usage": { "credits_amount": 0 }
            }
          ]
        }"#
    }

    #[test]
    fn parses_remaining_and_expiry_from_unix_seconds() {
        let lots = parse_entitlements(fixture(), now()).unwrap();
        // "已用完批次" (remaining=0) and "永久权益" (no expiry) are excluded.
        assert_eq!(lots.len(), 3);
        let first = &lots[0];
        assert_eq!(first.provider, Provider::Trae);
        assert_eq!(first.label, "签到奖励");
        assert!((first.remaining - 63.32).abs() < 0.001);
        assert_eq!(first.total, 100.0);
        assert_eq!(first.plan_code, "91001");
        assert_eq!(
            first.expires_at.unwrap().to_rfc3339(),
            Utc.timestamp_opt(1796809080, 0)
                .single()
                .unwrap()
                .to_rfc3339()
        );
    }

    #[test]
    fn supports_string_numbers_and_fallback_label() {
        let lots = parse_entitlements(fixture(), now()).unwrap();
        let second = lots.iter().find(|l| l.plan_code == "idx:1").unwrap();
        assert_eq!(second.label, "每月登录赠送");
        assert_eq!(second.remaining, 200.0);
        assert!(second.expires_at.is_some());

        // No name field -> expiry-derived fallback label, still distinguishable.
        let third = lots.iter().find(|l| l.plan_code == "91003").unwrap();
        assert!(third.label.starts_with("Trae 积分 ·"));
        assert_eq!(third.remaining, 2500.0);
    }

    #[test]
    fn earliest_active_picks_the_soonest_pack() {
        let lots = parse_entitlements(fixture(), now()).unwrap();
        let earliest = CreditLot::earliest_active(&lots, now()).unwrap();
        assert_eq!(earliest.plan_code, "91001");
    }

    #[test]
    fn accepts_data_wrapped_response_and_millis() {
        let body = r#"{
          "data": {
            "user_entitlement_pack_list": [{
              "id": "p1",
              "expire_time": 1796809080000,
              "entitlement_base_info": { "quota": { "credits_limit": 10 } },
              "usage": { "credits_amount": 2 }
            }]
          }
        }"#;
        let lots = parse_entitlements(body, now()).unwrap();
        assert_eq!(lots.len(), 1);
        assert_eq!(lots[0].remaining, 8.0);
        assert_eq!(lots[0].plan_code, "p1");
    }

    #[test]
    fn deduplicates_identical_packs() {
        let body = r#"{
          "user_entitlement_pack_list": [
            { "id": 1, "expire_time": 1796809080,
              "entitlement_base_info": { "quota": { "credits_limit": 10 } },
              "usage": { "credits_amount": 0 } },
            { "id": 1, "expire_time": 1796809080,
              "entitlement_base_info": { "quota": { "credits_limit": 10 } },
              "usage": { "credits_amount": 0 } }
          ]
        }"#;
        assert_eq!(parse_entitlements(body, now()).unwrap().len(), 1);
    }

    /// Shape copied from the live 2026-12-08 web-dashboard response (ids/user
    /// redacted). The real payload had 31 packs; these five cover every branch
    /// that mattered: used-up, no-quota, string-free, partial usage, full.
    fn live_shape_fixture() -> &'static str {
        r#"{
          "balance_summary": [{ "source": 1, "total_balance": 671.55 }],
          "is_credits_billing": true,
          "total_balance": 671.55,
          "usage_summary": { "consumed_amount": 228.45, "total_amount": 900 },
          "user_entitlement_pack_list": [
            {
              "display_desc": "手机给电脑发消息成功奖励",
              "expire_time": 1796983065,
              "entitlement_base_info": {
                "entitlement_id": "400770191618",
                "end_time": 1796983065,
                "quota": { "credits_limit": 200 },
                "user_id": "<redacted>"
              },
              "usage": { "credits_amount": 200 }
            },
            {
              "display_desc": "免费",
              "expire_time": 1798732799,
              "entitlement_base_info": {
                "entitlement_id": "free_utc202612_<redacted>",
                "end_time": 1798732799,
                "quota": { "no_bonus_quota": 0 },
                "user_id": "<redacted>"
              },
              "status": 1,
              "usage": {}
            },
            {
              "display_desc": "每月登录赠送",
              "expire_time": 1798732799,
              "entitlement_base_info": {
                "end_time": 1798732799,
                "quota": { "credits_limit": 500 }
              }
            },
            {
              "display_desc": "签到奖励",
              "expire_time": 1797037115,
              "entitlement_base_info": {
                "quota": { "credits_limit": 100 }
              },
              "usage": { "credits_amount": 28.4508 }
            },
            {
              "display_desc": "签到奖励",
              "expire_time": 1797123560,
              "entitlement_base_info": {
                "quota": { "credits_limit": 100 }
              }
            }
          ]
        }"#
    }

    #[test]
    fn parses_live_web_dashboard_response_shape() {
        let lots = parse_entitlements(live_shape_fixture(), now()).unwrap();
        // 5 packs -> used-up and quota-free packs dropped, 3 lots remain.
        assert_eq!(lots.len(), 3);
        let sum: f64 = lots.iter().map(|l| l.remaining).sum();
        assert!((sum - 671.5492).abs() < 0.001, "sum={sum}");

        let monthly = lots.iter().find(|l| l.label == "每月登录赠送").unwrap();
        assert_eq!(monthly.total, 500.0);
        assert_eq!(monthly.remaining, 500.0);
        assert_eq!(monthly.plan_code, "idx:2");

        let partial = lots.iter().find(|l| l.plan_code == "idx:3").unwrap();
        assert_eq!(partial.label, "签到奖励");
        assert!((partial.remaining - 71.5492).abs() < 0.001);

        // A quota-free subscription pack must not become a bogus zero lot.
        assert!(lots.iter().all(|l| l.plan_code != "idx:1"));
    }

    #[test]
    fn parses_token_from_result_envelope() {
        assert_eq!(
            parse_cloud_ide_token(r#"{"code":0,"Result":{"Token":" jwt-abc "}}"#).unwrap(),
            "jwt-abc"
        );
        assert_eq!(
            parse_cloud_ide_token(r#"{"data":{"Token":"jwt-xyz"}}"#).unwrap(),
            "jwt-xyz"
        );
    }

    #[test]
    fn rejects_api_errors_and_missing_fields() {
        assert!(parse_cloud_ide_token(r#"{"code":401,"message":"invalid"}"#).is_err());
        assert!(parse_cloud_ide_token(r#"{"code":0,"Result":{}}"#).is_err());
        assert!(parse_entitlements(r#"{"code":401,"msg":"expired"}"#, now()).is_err());
        assert!(parse_entitlements(r#"{"code":0}"#, now()).is_err());
    }

    #[test]
    fn classifies_cookie_vs_authorization() {
        assert_eq!(
            classify_credential("  session=abc; other=1  "),
            TraeCredential::Cookie("session=abc; other=1")
        );
        assert_eq!(
            classify_credential("Cloud-IDE-JWT eyJhbGciOi..."),
            TraeCredential::Authorization("Cloud-IDE-JWT eyJhbGciOi...")
        );
        assert_eq!(
            classify_credential("  bearer abc.def "),
            TraeCredential::Authorization("bearer abc.def")
        );
        assert_eq!(classify_credential("   "), TraeCredential::Cookie(""));
    }

    #[test]
    fn request_bodies_are_well_formed() {
        assert_eq!(token_request_body(), "{}");
        let body: Value = serde_json::from_str(&entitlement_request_body()).unwrap();
        assert_eq!(body["full_data"], true);
        assert_eq!(body["require_usage"], true);
    }
}
