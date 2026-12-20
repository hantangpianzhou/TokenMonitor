//! Credit display for the dashboard: each provider's soonest-expiring lot,
//! rendered as a single line inside that provider's own usage card.
//!
//! History: a full-width banner of three rows sat above the agent cards. That
//! read as a heavy slab, then three in-card rows still looked cluttered, so a
//! card now shows just the single earliest expiry: `最早到期 12-11 · 4 天 93.49`.

use chrono::{DateTime, Utc};
use gpui::{div, AnyElement, Hsla, IntoElement, ParentElement as _, Styled as _};
use gpui_component::h_flex;

use crate::core::model::{CreditLot, Provider};
use crate::ui::{hsla_from_hex, Palette};

/// Colour for an expiry `days` away: <=3 red, <=7 amber, else the normal
/// foreground. Kept as a pure function so the thresholds are unit-testable.
pub(crate) fn urgency_color(days: i64, p: &Palette) -> Hsla {
    if days <= 3 {
        hsla_from_hex(0xf05a5a)
    } else if days <= 7 {
        hsla_from_hex(0xe0a840)
    } else {
        p.foreground
    }
}

/// `MM-DD` of an expiry in Beijing time (expiries are stored in UTC).
fn format_day(exp: DateTime<Utc>) -> String {
    exp.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%m-%d")
        .to_string()
}

/// Whole days until `exp` from `now`, floored. Negative for past dates.
fn days_until(exp: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
    (exp - now).num_days()
}

/// Format a credit amount with a thousands separator and two decimals
/// (`6745.18` -> `6,745.18`), since Rust's format macro has no `,` grouping.
pub(crate) fn format_amount(value: f64) -> String {
    let neg = value < 0.0;
    let abs = value.abs();
    let whole = abs.trunc() as u64;
    let frac = ((abs - abs.trunc()) * 100.0).round() as u64;
    let digits = whole.to_string();
    let mut grouped = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{}{}.{:02}", if neg { "-" } else { "" }, grouped, frac)
}

/// The soonest-expiring lot of one provider that still has a balance. Pure so
/// the selection rule is unit-testable.
pub(crate) fn earliest_for_provider<'a>(
    lots: &'a [CreditLot],
    provider: Provider,
    now: DateTime<Utc>,
) -> Option<&'a CreditLot> {
    lots.iter()
        .filter(|l| {
            l.provider == provider && l.remaining > 0.0 && l.expires_at.is_some_and(|e| e > now)
        })
        .min_by_key(|l| l.expires_at)
}

/// Summary of lots expiring in the rolling window `(now, now + window_days]`.
/// Pure so the counting rule is unit-testable; `with_balance` is kept separate
/// from `lots` because zero-balance expiries (e.g. daily-login leaves already
/// spent) are real rows but cost the user nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ExpiringSummary {
    pub lots: usize,
    pub with_balance: usize,
}

pub(crate) fn expiring_summary(
    lots: &[CreditLot],
    now: DateTime<Utc>,
    window_days: i64,
) -> ExpiringSummary {
    let end = now + chrono::Duration::days(window_days);
    let mut sum = ExpiringSummary::default();
    for lot in lots {
        if !lot.expires_at.is_some_and(|exp| exp > now && exp <= end) {
            continue;
        }
        sum.lots += 1;
        if lot.remaining > 0.0 {
            sum.with_balance += 1;
        }
    }
    sum
}

/// Wording of the settings-page summary strip: `到期 0 笔`. Only the count of
/// expiring lots that still carry a balance is shown — zero-balance rows cost
/// the user nothing, and the window is implied by the collector's cadence.
/// Pure so the wording is unit-testable.
pub(crate) fn expiring_summary_text(sum: ExpiringSummary) -> String {
    format!("到期 {} 笔", sum.with_balance)
}

/// Settings-page summary strip. Red only when actual balance is at risk;
/// otherwise quiet like the status line.
pub(crate) fn expiring_summary_line(
    lots: &[CreditLot],
    now: DateTime<Utc>,
    window_days: i64,
    p: &Palette,
) -> AnyElement {
    let sum = expiring_summary(lots, now, window_days);
    let text = expiring_summary_text(sum);
    let color = if sum.with_balance > 0 {
        hsla_from_hex(0xf05a5a)
    } else {
        p.muted_foreground
    };
    div()
        .text_xs()
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// One line for a card's empty right-hand area.
///
/// Credit-wallet providers (TeleAgent, WorkBuddy, Trae) show:
/// `最早到期 12-11 · 4 天 93.49`.
///
/// AtomCode is subscription-based (包月), so it shows just the deadline:
/// `到期 12-15 · 7 天` — no credit amount (the "remaining" is days, which
/// the countdown already conveys).
pub(crate) fn provider_credits_line(
    lot: &CreditLot,
    now: DateTime<Utc>,
    p: &Palette,
) -> AnyElement {
    let exp = lot.expires_at.expect("earliest_for_provider filters None");
    let days = days_until(exp, now);
    let countdown = if days <= 0 {
        "今日".to_string()
    } else {
        format!("{days} 天")
    };
    // AtomCode is a subscription, not a credit wallet: show "到期" and
    // skip the amount (remaining is days, redundant with the countdown).
    let is_subscription = lot.provider == Provider::AtomCode;
    let label_text = if is_subscription {
        "到期"
    } else {
        "最早到期"
    };
    let urgency = urgency_color(days, p);

    let mut line = h_flex()
        .flex_shrink_0()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(label_text.to_string()),
        )
        .child(
            div()
                .text_xs()
                .text_color(urgency)
                .child(format!("{} · {countdown}", format_day(exp))),
        );

    if !is_subscription {
        line = line.child(
            div()
                .text_xs()
                .text_color(p.foreground)
                .child(format_amount(lot.remaining)),
        );
    }

    line.into_any_element()
}

#[cfg(test)]
mod amount_tests {
    use super::format_amount;

    #[test]
    fn groups_thousands_and_keeps_two_decimals() {
        assert_eq!(format_amount(6745.18), "6,745.18");
        assert_eq!(format_amount(45.1), "45.10");
        assert_eq!(format_amount(0.0), "0.00");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use gpui::px;

    fn palette() -> Palette {
        Palette {
            background: Hsla::default(),
            foreground: Hsla::default(),
            border: Hsla::default(),
            muted: Hsla::default(),
            muted_foreground: Hsla::default(),
            card: Hsla::default(),
            selected: Hsla::default(),
            radius: px(4.0),
        }
    }

    fn lot(
        provider: Provider,
        label: &str,
        remaining: f64,
        expires: Option<DateTime<Utc>>,
    ) -> CreditLot {
        CreditLot {
            provider,
            label: label.into(),
            remaining,
            total: 100.0,
            expires_at: expires,
            plan_code: label.into(),
            source: crate::core::model::CreditSource::Api,
            captured_at: Utc.timestamp_opt(0, 0).unwrap(),
        }
    }

    #[test]
    fn urgency_thresholds() {
        let p = palette();
        assert_eq!(urgency_color(3, &p), hsla_from_hex(0xf05a5a));
        assert_eq!(urgency_color(7, &p), hsla_from_hex(0xe0a840));
        assert_eq!(urgency_color(8, &p), p.foreground);
    }

    #[test]
    fn days_until_uses_whole_days() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap();
        let exp = Utc.with_ymd_and_hms(2026, 12, 29, 0, 0, 0).unwrap();
        assert_eq!(days_until(exp, now), 22);
    }

    #[test]
    fn earliest_for_provider_picks_the_soonest_active_lot_of_that_provider() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap();
        let wb = Provider::Workbuddy;
        let lots = vec![
            lot(wb, "d30", 10.0, Some(now + chrono::Duration::days(30))),
            lot(wb, "d3", 10.0, Some(now + chrono::Duration::days(3))),
            lot(wb, "d1", 10.0, Some(now + chrono::Duration::days(1))),
            // Out-of-provider credentials must never leak into this card.
            lot(
                Provider::TeleAgent,
                "other",
                10.0,
                Some(now + chrono::Duration::hours(2)),
            ),
            lot(wb, "expired", 10.0, Some(now - chrono::Duration::days(1))),
            lot(wb, "empty", 0.0, Some(now + chrono::Duration::hours(1))),
        ];
        let picked = earliest_for_provider(&lots, wb, now).unwrap();
        assert_eq!(picked.label, "d1");
    }

    #[test]
    fn no_active_lot_yields_nothing() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap();
        let lots = vec![lot(
            Provider::Workbuddy,
            "expired",
            10.0,
            Some(now - chrono::Duration::days(1)),
        )];
        assert!(earliest_for_provider(&lots, Provider::Workbuddy, now).is_none());
    }

    /// AtomCode subscription lots (remaining = remaining_days) must be picked
    /// up by `earliest_for_provider` just like credit-wallet lots.
    #[test]
    fn atomcode_subscription_is_picked_up() {
        let now = Utc.with_ymd_and_hms(2026, 12, 8, 0, 0, 0).unwrap();
        let ac = Provider::AtomCode;
        let lots = vec![lot(
            ac,
            "CodingPlan Lite-体验版",
            7.0, // remaining_days
            Some(now + chrono::Duration::days(7)),
        )];
        let picked = earliest_for_provider(&lots, ac, now).unwrap();
        assert_eq!(picked.label, "CodingPlan Lite-体验版");
        assert_eq!(picked.remaining, 7.0);
    }

    #[test]
    fn expiring_summary_counts_only_the_window_and_flags_balances() {
        let now = Utc.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();
        let lots = vec![
            lot(
                Provider::TeleAgent,
                "d2",
                10.0,
                Some(now + chrono::Duration::days(2)),
            ),
            lot(
                Provider::TeleAgent,
                "d3-empty",
                0.0,
                Some(now + chrono::Duration::days(3)),
            ),
            lot(
                Provider::Workbuddy,
                "d1",
                5.0,
                Some(now + chrono::Duration::hours(1)),
            ),
            lot(
                Provider::Workbuddy,
                "d4",
                20.0,
                Some(now + chrono::Duration::days(4)),
            ),
            lot(
                Provider::Workbuddy,
                "expired",
                20.0,
                Some(now - chrono::Duration::days(1)),
            ),
            lot(Provider::Workbuddy, "permanent", 20.0, None),
        ];
        let sum = expiring_summary(&lots, now, 3);
        assert_eq!(sum.lots, 3);
        assert_eq!(sum.with_balance, 2);
    }

    #[test]
    fn summary_text_shows_only_the_balanced_expiring_count() {
        assert_eq!(
            expiring_summary_text(ExpiringSummary {
                lots: 3,
                with_balance: 0
            }),
            "到期 0 笔"
        );
        assert_eq!(
            expiring_summary_text(ExpiringSummary {
                lots: 2,
                with_balance: 1
            }),
            "到期 1 笔"
        );
        assert_eq!(
            expiring_summary_text(ExpiringSummary::default()),
            "到期 0 笔"
        );
    }

    #[test]
    fn expiring_summary_is_empty_when_nothing_expires_soon() {
        let now = Utc.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();
        let lots = vec![lot(
            Provider::AtomCode,
            "later",
            7.0,
            Some(now + chrono::Duration::days(7)),
        )];
        assert_eq!(expiring_summary(&lots, now, 3), ExpiringSummary::default());
    }

    #[test]
    fn days_are_shown_in_beijing_time() {
        let exp = Utc.with_ymd_and_hms(2026, 12, 10, 16, 30, 0).unwrap();
        // UTC 12-10 16:30 is Beijing 12-11 00:30.
        assert_eq!(format_day(exp), "12-11");
    }
}
