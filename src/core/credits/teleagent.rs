//! Pure parser for TeleAgent's `points/detail` response.
//!
//! API: `https://agent.teleai.com.cn/meter/super-agent/user/portal/points/detail`
//!
//! Response shape (confirmed from a live 200 response):
//! ```text
//! data.pointsBalance : f64
//! data.groups[]      : { type, typeName, active[], invalid[] }
//!   active[]/invalid[] item:
//!     name, balance, totalQuota, usedQuota, effectiveStart, effectiveEnd,
//!     status, isExpired, planCode, subItems[]
//! ```
//!
//! The `active[]` top-level item is an **aggregate** (`isAggregated: true`)
//! whose `subItems[]` hold the real per-batch expiries. To avoid double
//! counting we only emit leaf lots: an item with children is skipped and its
//! children are emitted instead.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;

use crate::core::model::{CreditLot, CreditSource, Provider};

/// Account-side credit detail endpoint on TeleAgent's backend.
pub const POINTS_DETAIL_URL: &str =
    "https://agent.teleai.com.cn/meter/super-agent/user/portal/points/detail";
/// Web dashboard that originates the request; sent as `Referer`. Also the
/// page the user opens to log in and inspect their credits.
pub const REFERER: &str = "https://agent.teleai.com.cn/meter/teleagent/user/portal/star-bill";
/// Login/portal URL offered in the credential form.
pub const WEB_URL: &str = REFERER;

/// Beijing time (UTC+8), which TeleAgent's `effectiveEnd` strings use.
const CN_OFFSET_SECONDS: i32 = 8 * 3600;

/// Parse a `YYYY-MM-DD HH:MM:SS` timestamp in Beijing time into UTC.
fn parse_cn_datetime(s: &str) -> Option<DateTime<Utc>> {
    let naive = NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    let beijing = chrono::FixedOffset::east_opt(CN_OFFSET_SECONDS)?
        .from_local_datetime(&naive)
        .single()?;
    Some(beijing.with_timezone(&Utc))
}

/// Extract one leaf lot from an item, if it has a usable non-zero expiry.
fn lot_from_item(item: &Value, captured_at: DateTime<Utc>) -> Option<CreditLot> {
    let remaining = item.get("balance")?.as_f64()?;
    let total = item
        .get("totalQuota")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let label = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("积分")
        .to_string();
    let plan_code = item
        .get("planCode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_at = item
        .get("effectiveEnd")
        .and_then(Value::as_str)
        .and_then(parse_cn_datetime);

    Some(CreditLot {
        provider: Provider::TeleAgent,
        label,
        remaining,
        total,
        expires_at,
        plan_code,
        source: CreditSource::Api,
        captured_at,
    })
}

/// Flatten a batch item into leaf lots. An item with `subItems` is treated as
/// an aggregate: its own numbers are discarded and only children are emitted.
fn flatten_item(item: &Value, captured_at: DateTime<Utc>, out: &mut Vec<CreditLot>) {
    if let Some(children) = item.get("subItems").and_then(Value::as_array) {
        if !children.is_empty() {
            for child in children {
                if let Some(lot) = lot_from_item(child, captured_at) {
                    out.push(lot);
                }
            }
            return;
        }
    }
    if let Some(lot) = lot_from_item(item, captured_at) {
        out.push(lot);
    }
}

/// Parse the full `points/detail` JSON body into individual credit lots.
///
/// Only batches with a positive balance and a valid (or absent) expiry are
/// kept — zero/expired leaves are recorded too, so callers can display them as
/// "已过期", but `CreditLot::earliest_active` will exclude them.
pub fn parse_points_detail(body: &str, captured_at: DateTime<Utc>) -> Result<Vec<CreditLot>> {
    let root: Value = serde_json::from_str(body).context("parse points/detail JSON")?;
    let code = root.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 200 {
        let msg = root
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        anyhow::bail!("TeleAgent points/detail returned code {code}: {msg}");
    }

    let groups = root
        .get("data")
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)
        .context("missing data.groups")?;

    let mut lots = Vec::new();
    for group in groups {
        for key in ["active", "invalid"] {
            if let Some(items) = group.get(key).and_then(Value::as_array) {
                for item in items {
                    flatten_item(item, captured_at, &mut lots);
                }
            }
        }
    }
    Ok(lots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        // 2026-12-07: after the expired leaf (12-06) and before the active leaves.
        Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap()
    }

    /// Realistic fixture matching the live response shape: an aggregate with
    /// two leaf subItems of different expiries, plus one expired leaf.
    fn fixture() -> &'static str {
        r#"{
          "code": 200,
          "data": {
            "pointsBalance": 245.18,
            "userRole": "INDIVIDUAL",
            "groups": [{
              "type": "campaign",
              "typeName": "积分福利社",
              "active": [{
                "name": "积分福利社",
                "balance": 245.18,
                "totalQuota": 300,
                "isAggregated": true,
                "effectiveEnd": "2026-12-29 23:59:59",
                "subItems": [
                  {"name": "每日登录积分", "balance": 45.18, "totalQuota": 100,
                   "effectiveStart": "2026-11-30 08:34:59", "effectiveEnd": "2026-12-29 23:59:59",
                   "isExpired": false, "planCode": "bp_sys_daily_login"},
                  {"name": "月度积分赠礼", "balance": 200.0, "totalQuota": 200,
                   "effectiveStart": "2026-12-01 00:00:00", "effectiveEnd": "2026-12-31 23:59:59",
                   "isExpired": false, "planCode": "bp_sys_monthly_basic"}
                ]
              }],
              "invalid": [{
                "name": "每日登录积分", "balance": 100.0, "totalQuota": 100,
                "effectiveEnd": "2026-12-06 23:59:59", "isExpired": true,
                "planCode": "bp_sys_daily_login"
              }]
            }]
          },
          "message": "success"
        }"#
    }

    #[test]
    fn parses_leaf_lots_and_skips_aggregate_parent() {
        let lots = parse_points_detail(fixture(), now()).unwrap();
        // 2 active leaves + 1 invalid leaf; the aggregate itself is NOT emitted.
        assert_eq!(lots.len(), 3);
        assert!(lots.iter().all(|l| l.label != "积分福利社"));
    }

    #[test]
    fn expiry_is_converted_from_beijing_to_utc() {
        let lots = parse_points_detail(fixture(), now()).unwrap();
        let daily = lots
            .iter()
            .find(|l| l.plan_code == "bp_sys_daily_login" && l.remaining == 45.18)
            .unwrap();
        let expected = parse_cn_datetime("2026-12-29 23:59:59").unwrap();
        assert_eq!(daily.expires_at, Some(expected));
        // 23:59:59 Beijing on 12-29 is 15:59:59 UTC the same day.
        assert_eq!(expected.to_rfc3339(), "2026-12-29T15:59:59+00:00");
    }

    #[test]
    fn earliest_active_is_the_soonest_non_expired_leaf() {
        let lots = parse_points_detail(fixture(), now()).unwrap();
        let earliest = CreditLot::earliest_active(&lots, now()).unwrap();
        assert_eq!(earliest.plan_code, "bp_sys_daily_login");
        assert_eq!(earliest.remaining, 45.18);
    }

    #[test]
    fn rejects_non_200_response() {
        let body = r#"{"code":401,"message":"unauthorized","data":{}}"#;
        assert!(parse_points_detail(body, now()).is_err());
    }
}
