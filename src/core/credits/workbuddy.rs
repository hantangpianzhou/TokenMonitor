//! Pure parser for WorkBuddy's account-side resource-package endpoints.
//!
//! The browser page `https://www.workbuddy.cn/profile/plans-usage` fetches a
//! summary plus two package ledgers. The summary only has aggregate totals, so
//! the per-batch expiries come from the package endpoints:
//!
//! ```text
//! POST /billing/meter/get-user-resource-summary       {}
//! POST /billing/meter/get-user-resource-paid-packages { PageNumber, PageSize, Status, PackageCodes }
//! POST /billing/meter/get-user-resource-free-packages { PageNumber, PageSize, Status, SlicePeriod*, PackageCodes }
//! ```
//!
//! Only the paid/free ledgers are parsed here. A package row carries both
//! precise (string) and rounded (integer) capacity fields, and its expiry is
//! either a Beijing-time string (`CycleEndTime`) or an epoch-millis number
//! (`DeductionEndTime` / `ExpiredTime`). Refunded and expired rows are ignored;
//! rows with no remaining credits are kept out as they can never win the
//! "earliest expiring" comparison.

use std::collections::HashSet;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::{json, Value};

use crate::core::model::{CreditLot, CreditSource, Provider};

/// Aggregate totals; also a cheap auth probe before the detail calls.
pub const SUMMARY_URL: &str = "https://www.workbuddy.cn/billing/meter/get-user-resource-summary";
/// Packages bought with real money (top-ups).
pub const PAID_PACKAGES_URL: &str =
    "https://www.workbuddy.cn/billing/meter/get-user-resource-paid-packages";
/// Free grants: daily check-in, activity rewards, newcomer bonuses, etc.
pub const FREE_PACKAGES_URL: &str =
    "https://www.workbuddy.cn/billing/meter/get-user-resource-free-packages";
/// Page the user opens (and logs into) to view credits and copy the cookie.
pub const WEB_URL: &str = "https://www.workbuddy.cn/profile/plans-usage";
/// Page that originates the browser requests.
pub const REFERER: &str = WEB_URL;

/// Beijing time (UTC+8), used by WorkBuddy's string timestamps.
const CN_OFFSET_SECONDS: i32 = 8 * 3600;

fn cn_offset() -> FixedOffset {
    FixedOffset::east_opt(CN_OFFSET_SECONDS).expect("UTC+8 is valid")
}

/// Body for the cheap auth probe.
pub fn summary_body() -> String {
    "{}".to_string()
}

/// Body for the paid-package ledger, mirroring the web app's "top-up" query.
pub fn paid_packages_body() -> String {
    json!({
        "PageNumber": 1,
        "PageSize": 200,
        "Status": [0],
        "PackageCodes": [
            "TCACA_code_009_0XmEQc2xOf",
            "TCACA_code_038_OhvqZtiPKr",
            "TCACA_code_044_JRZ9sYCgua",
            "TCACA_code_045_JuyAXGlovx",
            "TCACA_code_046_LfNpbzEa5X"
        ]
    })
    .to_string()
}

/// Body for the free-package ledger. The web app restricts daily grants to
/// the current Beijing calendar day; without that window the endpoint returns
/// the same rows but the shape is deliberately kept identical.
pub fn free_packages_body(now: DateTime<Utc>) -> String {
    let today = now.with_timezone(&cn_offset());
    json!({
        "PageNumber": 1,
        "PageSize": 200,
        "Status": [0],
        "SlicePeriodStartTime": today.format("%Y-%m-%d 00:00:00").to_string(),
        "SlicePeriodEndTime": today.format("%Y-%m-%d 23:59:59").to_string(),
        "PackageCodes": [
            "TCACA_code_008_cfWoLwvjU4",
            "TCACA_code_007_nzdH5h4Nl0",
            "TCACA_code_028_NtpWi0jzXs",
            "TCACA_code_029_6wCGEWquYy",
            "TCACA_code_030_BjSt89qTvr"
        ]
    })
    .to_string()
}

/// Parse a `YYYY-MM-DD HH:MM:SS` Beijing timestamp into UTC.
fn parse_cn_datetime(s: &str) -> Option<DateTime<Utc>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return cn_offset()
            .from_local_datetime(&naive)
            .single()
            .map(|dt| dt.with_timezone(&Utc));
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// WorkBuddy mixes epoch-millis numbers and local-time strings in the same
/// response. Try both, preferring the exact numeric form when present.
fn parse_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(millis) = value.as_i64() {
        return Utc.timestamp_millis_opt(millis).single();
    }
    let s = value.as_str()?;
    if let Ok(millis) = s.trim().parse::<i64>() {
        return Utc.timestamp_millis_opt(millis).single();
    }
    parse_cn_datetime(s)
}

fn parse_number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
}

/// Prefer the human-readable grant reason ("Buddy 加油站签到") over the
/// package name, which is the same for dozens of campaign rows.
fn label_for(account: &Value) -> String {
    if let Some(attrs) = account.get("AccountAttributes").and_then(Value::as_array) {
        for attr in attrs {
            if attr.get("Key").and_then(Value::as_str) == Some("grantReason") {
                let reason = attr.get("Value").and_then(Value::as_str).unwrap_or("");
                if !reason.trim().is_empty() {
                    return reason.trim().to_string();
                }
            }
        }
    }
    account
        .get("PackageName")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("积分")
        .to_string()
}

fn plan_code_for(account: &Value) -> String {
    let code = account
        .get("PackageCode")
        .and_then(Value::as_str)
        .unwrap_or("");
    match account.get("AccountId").and_then(Value::as_u64) {
        Some(id) => format!("{code}#{id}"),
        None => code.to_string(),
    }
}

fn lot_from_account(account: &Value, captured_at: DateTime<Utc>) -> Option<CreditLot> {
    // Status: 0=valid, 1=refunded, 2=expired, 3=used up.
    let status = account.get("Status").and_then(Value::as_i64).unwrap_or(0);
    if status == 1 || status == 2 {
        return None;
    }

    let remaining = parse_number(account.get("CycleCapacityRemainPrecise"))
        .or_else(|| parse_number(account.get("CycleCapacityRemain")))
        .unwrap_or(0.0);
    if remaining <= 0.0 {
        return None;
    }
    let total = parse_number(account.get("CycleCapacitySizePrecise"))
        .or_else(|| parse_number(account.get("CycleCapacitySize")))
        .unwrap_or(0.0);

    // Match the web app's expiry precedence: CycleEndTime first, then the
    // deduction/expired timestamps.
    let expires_at = parse_time(account.get("CycleEndTime"))
        .or_else(|| parse_time(account.get("DeductionEndTime")))
        .or_else(|| parse_time(account.get("ExpiredTime")));

    Some(CreditLot {
        provider: Provider::Workbuddy,
        label: label_for(account),
        remaining,
        total,
        expires_at,
        plan_code: plan_code_for(account),
        source: CreditSource::Api,
        captured_at,
    })
}

/// Validate the summary response. It has no expiry data, but a non-zero code
/// is the fastest way to detect an invalid/stale cookie before detail calls.
pub fn check_summary(body: &str) -> Result<()> {
    let root: Value = serde_json::from_str(body).context("parse WorkBuddy summary JSON")?;
    let code = root.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let msg = root
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        anyhow::bail!("WorkBuddy summary returned code {code}: {msg}");
    }
    Ok(())
}

/// Parse one package-ledger response into credit lots. Duplicate account ids
/// (should not happen across ledgers) are dropped so the UI never shows the
/// same batch twice.
pub fn parse_accounts(body: &str, captured_at: DateTime<Utc>) -> Result<Vec<CreditLot>> {
    let root: Value = serde_json::from_str(body).context("parse WorkBuddy package JSON")?;
    let code = root.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let msg = root
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        anyhow::bail!("WorkBuddy packages returned code {code}: {msg}");
    }
    let accounts = root
        .get("data")
        .and_then(|d| d.get("Accounts"))
        .and_then(Value::as_array)
        .context("missing data.Accounts")?;

    let mut seen = HashSet::new();
    let mut lots = Vec::new();
    for account in accounts {
        let key = plan_code_for(account);
        if !seen.insert(key.clone()) {
            continue;
        }
        if let Some(lot) = lot_from_account(account, captured_at) {
            lots.push(lot);
        }
    }
    Ok(lots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 7, 3, 0, 0).unwrap()
    }

    fn fixture() -> &'static str {
        r#"{
          "code": 0,
          "data": {
            "TotalCount": 4,
            "Accounts": [
              {
                "AccountId": 4491622752669386000,
                "PackageCode": "TCACA_code_007_nzdH5h4Nl0",
                "PackageName": "CodeBuddy个人版国内运营裂变包",
                "Status": 0,
                "CycleEndTime": "2026-12-10 09:37:37",
                "DeductionEndTime": 1796866657000,
                "CycleCapacitySizePrecise": "100",
                "CycleCapacityRemainPrecise": "55.17000087",
                "AccountAttributes": [{"Key": "grantReason", "Value": "Buddy 加油站签到"}]
              },
              {
                "AccountId": 4491622752669386001,
                "PackageCode": "TCACA_code_030_BjSt89qTvr",
                "PackageName": "新人礼包",
                "Status": 0,
                "CycleEndTime": "",
                "DeductionEndTime": 1796953000000,
                "CycleCapacitySize": 100,
                "CycleCapacityRemain": 7,
                "AccountAttributes": [{"Key": "grantReason", "Value": "成长计划奖励"}]
              },
              {
                "AccountId": 4491622752669386002,
                "PackageCode": "TCACA_code_007_nzdH5h4Nl0",
                "PackageName": "CodeBuddy个人版国内运营裂变包",
                "Status": 2,
                "CycleEndTime": "2026-12-01 00:00:00",
                "CycleCapacityRemain": 50
              },
              {
                "AccountId": 4491622752669386003,
                "PackageCode": "TCACA_code_007_nzdH5h4Nl0",
                "PackageName": "CodeBuddy个人版国内运营裂变包",
                "Status": 0,
                "CycleEndTime": "2026-12-31 00:00:00",
                "CycleCapacityRemain": 0
              }
            ]
          }
        }"#
    }

    #[test]
    fn parses_precise_amounts_and_local_expiry() {
        let lots = parse_accounts(fixture(), now()).unwrap();
        assert_eq!(lots.len(), 2);
        let first = &lots[0];
        assert_eq!(first.label, "Buddy 加油站签到");
        assert_eq!(first.provider, Provider::Workbuddy);
        assert!((first.remaining - 55.17).abs() < 0.001);
        assert_eq!(
            first.expires_at,
            Some(parse_cn_datetime("2026-12-10 09:37:37").unwrap())
        );
        assert_eq!(
            first.expires_at.unwrap().to_rfc3339(),
            "2026-12-10T01:37:37+00:00"
        );
    }

    #[test]
    fn epoch_expiry_and_grant_label_are_supported() {
        let lots = parse_accounts(fixture(), now()).unwrap();
        let bonus = lots
            .iter()
            .find(|l| l.label == "成长计划奖励")
            .expect("second lot");
        assert_eq!(bonus.remaining, 7.0);
        assert!(bonus.expires_at.is_some());
    }

    #[test]
    fn earliest_active_prefers_the_local_string_batch() {
        let lots = parse_accounts(fixture(), now()).unwrap();
        let earliest = CreditLot::earliest_active(&lots, now()).unwrap();
        assert_eq!(earliest.label, "Buddy 加油站签到");
    }

    #[test]
    fn rejects_non_zero_code() {
        assert!(check_summary(r#"{"code":401,"msg":"invalid_token"}"#).is_err());
        assert!(parse_accounts(r#"{"code":401,"msg":"invalid_token"}"#, now()).is_err());
    }
}
