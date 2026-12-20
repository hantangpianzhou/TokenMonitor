//! Credit balance domain model: a credit lot with its own expiry.
//!
//! This is a separate data domain from [`super::Quota`]: `Quota` tracks local
//! token/cost usage against a self-set limit, while a `CreditLot` is one
//! account-side credit batch with a real remaining amount and expiry date.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::provider::Provider;

/// Where a credit entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CreditSource {
    /// Fetched from the provider's account API.
    Api,
    /// Entered by the user from the provider's web dashboard.
    Manual,
}

impl CreditSource {
    pub fn id(self) -> &'static str {
        match self {
            CreditSource::Api => "api",
            CreditSource::Manual => "manual",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "api" => Some(CreditSource::Api),
            "manual" => Some(CreditSource::Manual),
            _ => None,
        }
    }
}

/// One batch of credits with a single expiry date.
///
/// A provider usually holds many lots at once (daily login rewards, monthly
/// grants, promotion packages). "Earliest expiry" means the soonest-expiring
/// lot that still has a positive balance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreditLot {
    pub provider: Provider,
    /// Human-readable batch name, e.g. "每日登录积分".
    pub label: String,
    /// Credits still available in this batch.
    pub remaining: f64,
    /// Original batch size.
    pub total: f64,
    /// Expiry as UTC; `None` means the batch never expires.
    pub expires_at: Option<DateTime<Utc>>,
    /// Provider-side plan code when available (used as a stable dedup key).
    pub plan_code: String,
    pub source: CreditSource,
    /// When this snapshot was captured.
    pub captured_at: DateTime<Utc>,
}

/// Stable identity for an entry: provider + plan + expiry.
///
/// The same plan grants a new lot each day, so expiry must be part of the key.
/// UTC RFC3339 text keeps it lexicographically sortable, matching the rest of
/// the SQLite schema.
pub fn credit_key(lot: &CreditLot) -> String {
    let expiry = lot
        .expires_at
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| "never".to_string());
    // Historical/invalid entries often carry an empty `planCode` (e.g. expired
    // daily-login rows), so include the label and total to keep keys unique
    // even when two such batches share an expiry date.
    format!(
        "{}|{}|{}|{}|{}",
        lot.provider.id(),
        lot.plan_code,
        expiry,
        lot.label,
        lot.total as i64
    )
}

impl CreditLot {
    /// The soonest-expiring lot that still has credits and has not expired.
    ///
    /// Lots without an expiry (`None`) never win — they are "permanent" and
    /// should not hide a real deadline.
    pub fn earliest_active<'a>(lots: &'a [CreditLot], now: DateTime<Utc>) -> Option<&'a CreditLot> {
        lots.iter()
            .filter(|lot| lot.remaining > 0.0)
            .filter(|lot| lot.expires_at.is_some_and(|exp| exp > now))
            .min_by_key(|lot| lot.expires_at.expect("filtered above"))
    }

    /// Sum of all non-expired lots with a positive balance.
    pub fn active_balance(lots: &[CreditLot], now: DateTime<Utc>) -> f64 {
        lots.iter()
            .filter(|lot| lot.remaining > 0.0)
            .filter(|lot| lot.expires_at.is_none_or(|exp| exp > now))
            .map(|lot| lot.remaining)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn lot(label: &str, remaining: f64, expires: Option<DateTime<Utc>>) -> CreditLot {
        CreditLot {
            provider: Provider::TeleAgent,
            label: label.into(),
            remaining,
            total: 100.0,
            expires_at: expires,
            plan_code: label.into(),
            source: CreditSource::Api,
            captured_at: Utc.timestamp_opt(0, 0).unwrap(),
        }
    }

    #[test]
    fn earliest_active_picks_soonest_non_expired_with_balance() {
        let now = Utc.timestamp_opt(1_764_200_000, 0).unwrap();
        let lots = vec![
            lot("later", 100.0, Some(now + chrono::Duration::days(10))),
            lot("soonest", 45.0, Some(now + chrono::Duration::days(2))),
            lot("empty", 0.0, Some(now + chrono::Duration::hours(1))),
            lot("expired", 30.0, Some(now - chrono::Duration::days(1))),
            lot("permanent", 500.0, None),
        ];
        let earliest = CreditLot::earliest_active(&lots, now).expect("one active lot");
        assert_eq!(earliest.label, "soonest");
    }

    #[test]
    fn earliest_active_ignores_permanent_lots() {
        let now = Utc.timestamp_opt(1_764_200_000, 0).unwrap();
        let lots = vec![
            lot("permanent", 500.0, None),
            lot("soonest", 45.0, Some(now + chrono::Duration::days(2))),
        ];
        assert_eq!(
            CreditLot::earliest_active(&lots, now).unwrap().label,
            "soonest"
        );
    }

    #[test]
    fn active_balance_includes_permanent_but_skips_expired() {
        let now = Utc.timestamp_opt(1_764_200_000, 0).unwrap();
        let lots = vec![
            lot("a", 100.0, Some(now + chrono::Duration::days(2))),
            lot("expired", 30.0, Some(now - chrono::Duration::days(1))),
            lot("permanent", 500.0, None),
            lot("empty", 7.0, Some(now + chrono::Duration::days(3))),
        ];
        assert_eq!(CreditLot::active_balance(&lots, now), 607.0);
    }
}
