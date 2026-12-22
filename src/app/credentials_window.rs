//! Standalone "凭据" window: paste each agent's token/cookie in one place.
//!
//! The settings-page form owns `InputState`s bound to the main window, so it
//! cannot be reused from a second top-level window (an `InputState` must be
//! created with the window it lives in). This view owns fresh inputs, pre-
//! filled from the same `Collector` the main app reads. Saving delegates to
//! `TokenMonitorApp`'s existing `save_*` methods through `APP_WEAK`, so the
//! write + credit refresh follow exactly the settings page's path.
//!
//! Layout: a `Select` picks one agent at a time; only that agent's fields are
//! rendered, so the window stays small and there is no wall of four inputs.

use std::time::Duration;

use gpui::{
    div, AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, WeakEntity, Window,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{h_flex, v_flex, ActiveTheme as _, IndexPath, StyledExt as _};

use super::app::{APP_WEAK, COLLECTOR};

const AGENTS: [&str; 3] = ["TeleAgent", "WorkBuddy", "Trae CN"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveAgent {
    TeleAgent,
    WorkBuddy,
    Trae,
}

impl ActiveAgent {
    fn from_row(row: usize) -> Self {
        match row {
            1 => Self::WorkBuddy,
            2 => Self::Trae,
            _ => Self::TeleAgent,
        }
    }

    /// Row in the agent dropdown (`AGENTS` order).
    fn row(self) -> usize {
        match self {
            Self::TeleAgent => 0,
            Self::WorkBuddy => 1,
            Self::Trae => 2,
        }
    }

    /// Map a credit provider with a form in this window to its agent tab.
    /// AtomCode (and providers without local credentials) return `None`.
    pub(crate) fn from_provider(provider: crate::core::model::Provider) -> Option<Self> {
        use crate::core::model::Provider;
        match provider {
            Provider::TeleAgent => Some(Self::TeleAgent),
            Provider::Workbuddy => Some(Self::WorkBuddy),
            Provider::Trae => Some(Self::Trae),
            _ => None,
        }
    }
}

struct CredField {
    label: &'static str,
    input: Entity<InputState>,
}

/// Transient save feedback. Kept in the window itself because the main app's
/// `last_error` is shared with the settings page and has no success state.
struct SaveNotice {
    text: SharedString,
    ok: bool,
    /// Monotonic id; a stale timer only clears the notice it was created for.
    generation: u64,
}

pub struct CredentialsView {
    weak_self: WeakEntity<Self>,
    agent_select: Entity<SelectState<Vec<SharedString>>>,
    active: ActiveAgent,
    notice: Option<SaveNotice>,
    notice_generation: u64,
    teleagent_token: CredField,
    teleagent_userid: CredField,
    workbuddy_cookie: CredField,
    trae_cookie: CredField,
}

impl CredentialsView {
    /// Settings-page form: always starts on the first agent.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_agent(None, window, cx)
    }

    /// Standalone window factory. A one-click reminder passes the affected
    /// agent so the popup opens already on the right tab.
    pub(crate) fn new_with_agent(
        initial: Option<ActiveAgent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Same read path as `TokenMonitorApp::new`. No collector (test context)
        // leaves fields empty instead of panicking.
        let (saved_token, saved_userid, saved_workbuddy, saved_trae) = COLLECTOR
            .get()
            .map(|c| {
                let (t, u) = c.teleagent_credentials();
                (t, u, c.workbuddy_cookie(), c.trae_cookie())
            })
            .unwrap_or_default();

        fn field(
            label: &'static str,
            placeholder: &'static str,
            saved: String,
            window: &mut Window,
            cx: &mut App,
        ) -> CredField {
            let input = cx.new(|cx| {
                let mut state = InputState::new(window, cx).placeholder(placeholder);
                if !saved.is_empty() {
                    state.set_value(saved, window, cx);
                }
                state
            });
            CredField { label, input }
        }

        let active = initial.unwrap_or(ActiveAgent::TeleAgent);
        let agents: Vec<SharedString> = AGENTS.iter().map(|s| SharedString::from(*s)).collect();
        let agent_select =
            cx.new(|cx| SelectState::new(agents, Some(IndexPath::new(active.row())), window, cx));
        cx.subscribe(&agent_select, Self::on_agent_selected)
            .detach();

        Self {
            weak_self: cx.entity().downgrade(),
            agent_select,
            active,
            notice: None,
            notice_generation: 0,
            teleagent_token: field(
                "x-token",
                "粘贴 x-token（可选 operationToken 前缀）",
                saved_token,
                window,
                cx,
            ),
            teleagent_userid: field(
                "userid",
                "数字 userid（留空则自动提取）",
                saved_userid,
                window,
                cx,
            ),
            workbuddy_cookie: field(
                "Cookie",
                "从浏览器复制整段 Cookie（session=...）",
                saved_workbuddy,
                window,
                cx,
            ),
            trae_cookie: field(
                "Cookie / Authorization",
                "整段 Cookie、Cloud-IDE-JWT ... 或 X-Cloudide-Session=...",
                saved_trae,
                window,
                cx,
            ),
        }
    }

    /// Show a save result and clear it after 3 s. The generation guard stops a
    /// timer from an earlier save wiping a newer notice.
    fn set_notice(&mut self, text: impl Into<SharedString>, ok: bool, cx: &mut Context<Self>) {
        self.notice_generation = self.notice_generation.wrapping_add(1);
        let generation = self.notice_generation;
        self.notice = Some(SaveNotice {
            text: text.into(),
            ok,
            generation,
        });
        cx.notify();

        let weak = self.weak_self.clone();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let _ = weak.update(cx, |this, cx| {
                if this
                    .notice
                    .as_ref()
                    .is_some_and(|n| n.generation == generation)
                {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Switch the form to `agent` (used when a reminder's one-click button
    /// focuses an already-open window). Keeps the dropdown in sync.
    pub(crate) fn select_agent(
        &mut self,
        agent: ActiveAgent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active = agent;
        let value = SharedString::from(AGENTS[agent.row()]);
        self.agent_select.update(cx, |select, cx| {
            select.set_selected_value(&value, window, cx)
        });
        cx.notify();
    }

    fn on_agent_selected(
        &mut self,
        _select: Entity<SelectState<Vec<SharedString>>>,
        event: &SelectEvent<Vec<SharedString>>,
        cx: &mut Context<Self>,
    ) {
        // Derive the index from the confirmed value, so the row mapping stays
        // tied to `AGENTS` rather than to a popup-only IndexPath.
        if let SelectEvent::Confirm(Some(value)) = event {
            let row = AGENTS
                .iter()
                .position(|name| *name == value.as_str())
                .unwrap_or(0);
            self.active = ActiveAgent::from_row(row);
            cx.notify();
        }
    }
}

impl Render for CredentialsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = crate::ui::palette(cx);

        fn field_row(field: &CredField, foreground: gpui::Hsla) -> AnyElement {
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .text_color(foreground)
                        .child(field.label.to_string()),
                )
                .child(Input::new(&field.input).w_full())
                .into_any_element()
        }

        // Save buttons all go through the main app's `save_*`, identical to the
        // settings page. Only the active agent's button is built each frame.
        let app = APP_WEAK.get().and_then(|w| w.upgrade());
        let (body, hint): (AnyElement, &'static str) = match self.active {
            ActiveAgent::TeleAgent => {
                let save_app = app.clone();
                let save_self = self.weak_self.clone();
                let token = self.teleagent_token.input.clone();
                let userid = self.teleagent_userid.input.clone();
                (
                    v_flex()
                        .gap_3()
                        .child(field_row(&self.teleagent_token, p.foreground))
                        .child(field_row(&self.teleagent_userid, p.foreground))
                        .child(
                            Button::new("cred-win-save-teleagent")
                                .label("保存 TeleAgent")
                                .primary()
                                .on_click(move |_, _, cx: &mut App| {
                                    let t = token.read(cx).value().to_string();
                                    let u = userid.read(cx).value().to_string();
                                    let err = save_app.as_ref().and_then(|a| {
                                        a.update(cx, |app, cx| {
                                            app.save_teleagent_credentials(t, u, cx);
                                            app.state.last_error.clone()
                                        })
                                    });
                                    let _ = save_self.update(cx, |this, cx| match err {
                                        Some(e) => this.set_notice(e, false, cx),
                                        None => this.set_notice("TeleAgent 凭据已保存", true, cx),
                                    });
                                }),
                        )
                        .into_any_element(),
                    "TeleAgent：本机已登录时自动读取，token/userid 通常无需填写。",
                )
            }
            ActiveAgent::WorkBuddy => {
                let save_app = app.clone();
                let save_self = self.weak_self.clone();
                let cookie = self.workbuddy_cookie.input.clone();
                (
                    v_flex()
                        .gap_3()
                        .child(field_row(&self.workbuddy_cookie, p.foreground))
                        .child(
                            Button::new("cred-win-save-workbuddy")
                                .label("保存 WorkBuddy")
                                .primary()
                                .on_click(move |_, _, cx: &mut App| {
                                    let c = cookie.read(cx).value().to_string();
                                    let err = save_app.as_ref().and_then(|a| {
                                        a.update(cx, |app, cx| {
                                            app.save_workbuddy_cookie(c, cx);
                                            app.state.last_error.clone()
                                        })
                                    });
                                    let _ = save_self.update(cx, |this, cx| match err {
                                        Some(e) => this.set_notice(e, false, cx),
                                        None => this.set_notice("WorkBuddy Cookie 已保存", true, cx),
                                    });
                                }),
                        )
                        .into_any_element(),
                    "WorkBuddy：带 --remote-debugging-port=9222 启动时可自动读取；否则贴整段 Cookie。",
                )
            }
            ActiveAgent::Trae => {
                let save_app = app;
                let save_self = self.weak_self.clone();
                let cookie = self.trae_cookie.input.clone();
                (
                    v_flex()
                        .gap_3()
                        .child(field_row(&self.trae_cookie, p.foreground))
                        .child(
                            Button::new("cred-win-save-trae")
                                .label("保存 Trae")
                                .primary()
                                .on_click(move |_, _, cx: &mut App| {
                                    let c = cookie.read(cx).value().to_string();
                                    let err = save_app.as_ref().and_then(|a| {
                                        a.update(cx, |app, cx| {
                                            app.save_trae_cookie(c, cx);
                                            app.state.last_error.clone()
                                        })
                                    });
                                    let _ = save_self.update(cx, |this, cx| match err {
                                        Some(e) => this.set_notice(e, false, cx),
                                        None => this.set_notice("Trae Cookie 已保存", true, cx),
                                    });
                                }),
                        )
                        .into_any_element(),
                    "Trae：贴整段 Cookie、Cloud-IDE-JWT ... 或 X-Cloudide-Session=... 均可，贴一次约管 60 天。",
                )
            }
        };

        v_flex()
            .gap_3()
            .p_4()
            .w_full()
            .h_full()
            .child(
                h_flex().justify_between().child(
                    div()
                        .text_lg()
                        .font_semibold()
                        .text_color(p.foreground)
                        .child("积分账户凭据"),
                ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.foreground)
                            .child("选择要配置的 Agent"),
                    )
                    .child(Select::new(&self.agent_select).w_full()),
            )
            .child(div().h_px().w_full().bg(p.border))
            .child(body)
            .children(self.notice.as_ref().map(|n| {
                let (color, icon) = if n.ok {
                    (cx.theme().success, "✓")
                } else {
                    (cx.theme().danger, "✗")
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .text_color(color)
                    .child(icon.to_string())
                    .child(n.text.clone())
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .child(SharedString::from(format!(
                        "凭据只保存在本机，仅用于向各家官方接口查询积分。保存后立即刷新。\n{hint}"
                    ))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::ActiveAgent;
    use crate::core::model::Provider;

    #[test]
    fn provider_maps_to_its_credentials_tab() {
        assert_eq!(
            ActiveAgent::from_provider(Provider::TeleAgent),
            Some(ActiveAgent::TeleAgent)
        );
        assert_eq!(
            ActiveAgent::from_provider(Provider::Workbuddy),
            Some(ActiveAgent::WorkBuddy)
        );
        assert_eq!(
            ActiveAgent::from_provider(Provider::Trae),
            Some(ActiveAgent::Trae)
        );
        assert_eq!(ActiveAgent::from_provider(Provider::AtomCode), None);
        assert_eq!(ActiveAgent::from_provider(Provider::Claude), None);
    }
}
