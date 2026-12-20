//! Settings page for account-side credit credentials.
//!
//! The page embeds the very same dropdown credential form the standalone
//! window shows (`CredentialsView`), held on the app so its input/select state
//! survives re-renders. No duplicate form, no "open another window" detour:
//! what you see here is exactly what the tray's 凭据 window shows.

use chrono::Utc;
use gpui::{
    div, px, App, IntoElement, ParentElement as _, SharedString, Styled as _, WeakEntity, Window,
};
use gpui_component::setting::{SettingGroup, SettingItem, SettingPage};

use crate::app::app::TokenMonitorApp;
use crate::app::state::CreditFetchState;
use crate::format::format_recent_time;
use crate::ui::dashboard::credit_section::expiring_summary_line;

/// Rolling window for the "expiring soon" summary strip on this page.
const EXPIRY_WINDOW_DAYS: i64 = 3;

/// Custom sidebar icon for this page. The SVG is served by `app::AppAssets`;
/// `IconNamed` is gpui-component's extension point for non-builtin icons.
struct CreditsIcon;

impl gpui_component::IconNamed for CreditsIcon {
    fn path(self) -> SharedString {
        SharedString::from("icons/credits.svg")
    }
}

/// "积分账户" settings page: the dropdown credential form + fetch status.
pub fn credit_page(weak: &WeakEntity<TokenMonitorApp>) -> SettingPage {
    SettingPage::new("积分账户").icon(CreditsIcon).group(
        SettingGroup::new()
            .item(status_line(weak))
            .item(expiry_item(weak))
            .item(form_item(weak)),
    )
}

/// One quiet line of status above the form. Keeps the snapshot info without
/// turning the page into a card stack.
fn status_line(weak: &WeakEntity<TokenMonitorApp>) -> SettingItem {
    let weak = weak.clone();
    SettingItem::render(move |_, _window: &mut Window, cx: &mut App| {
        let p = crate::ui::palette(cx);
        let (state, lot_count) = weak
            .read_with(cx, |this, _| {
                (this.state.credit_state.clone(), this.state.credits.len())
            })
            .unwrap_or((CreditFetchState::Idle, 0));

        let text = match state {
            CreditFetchState::Fetched {
                at,
                count,
                warnings,
            } => {
                let mut s = format!(
                    "{count} 笔额度 · 快照 {} · 库中 {lot_count} 条",
                    format_recent_time(&at)
                );
                if !warnings.is_empty() {
                    s.push_str(" · ");
                    s.push_str(&warnings.join("；"));
                }
                s
            }
            CreditFetchState::Fetching => "正在获取积分…".to_string(),
            CreditFetchState::Failed(err) => format!("获取失败：{err}"),
            CreditFetchState::Idle => "暂无积分快照".to_string(),
        };

        div()
            .text_xs()
            .text_color(p.muted_foreground)
            .child(SharedString::from(text))
            .into_any_element()
    })
    .keywords(["积分", "快照", "状态", "credits"])
}

/// One-line summary of credit lots expiring in the next three days. Sits
/// between the snapshot status and the credential form so the risk is visible
/// without scrolling into the dashboard cards.
fn expiry_item(weak: &WeakEntity<TokenMonitorApp>) -> SettingItem {
    let weak = weak.clone();
    SettingItem::render(move |_, _window: &mut Window, cx: &mut App| {
        let p = crate::ui::palette(cx);
        let credits = weak
            .read_with(cx, |this, _| this.state.credits.clone())
            .unwrap_or_default();
        expiring_summary_line(&credits, Utc::now(), EXPIRY_WINDOW_DAYS, &p)
    })
    .keywords(["到期", "过期", "积分", "expiring"])
}

/// The dropdown credential form itself — the exact entity the standalone
/// window renders, so both paths stay in sync with zero duplicated logic.
fn form_item(weak: &WeakEntity<TokenMonitorApp>) -> SettingItem {
    let weak = weak.clone();
    SettingItem::render(move |_, _window: &mut Window, cx: &mut App| {
        let view = weak
            .read_with(cx, |this, _| this.credentials_view.clone())
            .ok();
        // Keep the exact popup form entity, but cap it to the popup's width in
        // the settings page; otherwise `w_full()` stretches it across the
        // whole settings pane and the inputs become uncomfortably long.
        match view {
            Some(view) => div()
                .w_full()
                .max_w(px(480.))
                .child(view)
                .into_any_element(),
            None => div().into_any_element(),
        }
    })
    .keywords([
        "凭据",
        "token",
        "cookie",
        "credentials",
        "TeleAgent",
        "WorkBuddy",
        "Trae",
    ])
}
