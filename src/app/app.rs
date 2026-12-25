use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use async_channel::{bounded, Receiver, Sender};
use chrono::{NaiveDate, Utc};
use gpui::{
    px, size, App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, Styled, Task, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
};
use gpui_component::calendar::Date;
use gpui_component::date_picker::{DatePickerEvent, DatePickerState};
use gpui_component::input::InputState;
use gpui_component::select::{SelectEvent, SelectState};
use gpui_component::{v_flex, Colorize, IndexPath};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::collector::{scheduler, Collector, CollectorEvent};
use crate::core::model::{Provider, ScreenOrientation, ThemeColor, TimeWindow};
use crate::platform::{
    get_floating_hwnd, install_ball_drag, is_floating_visible, register_floating_hwnd,
    set_always_on_top, set_floating_visible, show_window,
};
use crate::storage::default_db_path;
use crate::storage::sqlite;
use crate::ui;
#[cfg(target_os = "windows")]
use crate::ui::floating::FloatingView;

use super::state::{
    ActivePage, AppState, ChartApp, ChartMetric, ChartRange, ChartRangeItem, ScanInterval,
    ScanStatus, TimeTab, ViewSnapshot,
};
use super::update_check::UpdateCheckUiState;
use super::view_compute::compute_view_snapshot;

/// One aggregate request: everything the background worker needs to compute
/// a `ViewSnapshot` without touching app state (so the main thread is never
/// blocked). Produced on the main thread, consumed on the worker thread.
struct AggRequest {
    seq: u64,
    time_tab: TimeTab,
    db_path: std::path::PathBuf,
    window: TimeWindow,
    charts: Option<(TimeWindow, ChartApp)>,
    report: Option<TimeWindow>,
}

/// Root application entity: owns app state, the collector, and the window focus.
pub struct TokenMonitorApp {
    pub state: AppState,
    pub collector: Arc<Collector>,
    pub focus_handle: FocusHandle,
    pub weak_self: WeakEntity<TokenMonitorApp>,
    /// Keeps the periodic auto-rescan thread alive for the app's lifetime.
    _scheduler: std::thread::JoinHandle<()>,
    /// Keeps the provider-directory watcher alive; dropping it stops
    /// `CollectorEvent::Watch` (usage writes: lamp + scan).
    _watcher: Option<crate::collector::watcher::FileWatcher>,
    /// Keeps the activity-only watcher alive (Trae's encrypted DB etc.).
    /// Dropping it stops `CollectorEvent::Activity`, the lamp's signal for
    /// providers whose live writes are not usage data.
    _activity_watcher: Option<crate::collector::watcher::FileWatcher>,
    _view_tx: Sender<ViewSnapshot>,
    view_rx: Receiver<ViewSnapshot>,
    view_seq: u64,
    /// Highest snapshot seq applied so far; snapshots older than this are stale.
    applied_seq: u64,
    /// Aggregate-worker control channel: bounded(1), latest-wins. The worker
    /// stays alive for the app's lifetime, reusing a single read-only SQLite
    /// connection instead of spawning a fresh thread + open per refresh.
    agg_req_tx: Sender<AggRequest>,
    _agg_worker: std::thread::JoinHandle<()>,
    /// Text inputs for the TeleAgent credential form on the settings page.
    /// Held on the app so typing is not lost when the page re-renders.
    pub teleagent_token_input: Entity<InputState>,
    pub teleagent_userid_input: Entity<InputState>,
    /// Text input for the WorkBuddy session cookie on the settings page.
    pub workbuddy_cookie_input: Entity<InputState>,
    /// Text input for the Trae CN session cookie on the settings page.
    pub trae_cookie_input: Entity<InputState>,
    /// The dropdown credential form, embedded directly in the settings page.
    /// Held on the app so its input state and select survive page re-renders.
    pub credentials_view: Entity<super::credentials_window::CredentialsView>,
    /// Stateful dropdown / date-picker entities for the charts page controls.
    pub chart_metric_select: Entity<SelectState<Vec<ChartMetric>>>,
    pub chart_app_select: Entity<SelectState<Vec<ChartApp>>>,
    pub chart_range_select: Entity<SelectState<Vec<ChartRangeItem>>>,
    pub chart_range_picker: Entity<DatePickerState>,
    /// Auto-update state and preferences.
    pub update_check: UpdateCheckUiState,
    pub check_updates_on_startup: bool,
    pub skipped_update_version: Option<String>,
    /// Periodic rescan interval (seconds), read live by the scheduler thread.
    pub scan_interval: Arc<AtomicU64>,
    /// App accent theme color, applied to dashboard highlights and chart colors.
    pub theme_color: ThemeColor,
    /// Whether the app is registered to launch at login (OS auto-start).
    pub autostart_enabled: bool,
    /// Whether to push token usage to the Turing 3.5" screen after each scan.
    pub screen_push_enabled: bool,
    /// How that screen is mounted (landscape / portrait). Persisted; the push
    /// process takes it as a spawn-time argument, so changing it restarts it.
    pub screen_orientation: ScreenOrientation,
    /// Whether the small screen picture is turned 180° on top of the
    /// orientation. Same spawn-time semantics as `screen_orientation`.
    pub screen_flip: bool,
    /// Owns the resident screen-push child process (full frame once, then local
    /// region updates driven by scan notifications + per-minute clock).
    screen_push: crate::app::screen_push::ScreenPush,
    /// Owns the short-lived Trae auto-ingest child process (spawned on scan
    /// complete; writes Trae local-DB usage into our SQLite).
    trae_ingest: crate::app::trae_ingest::TraeIngest,
    /// Receives "ingest finished" pings so the view can refresh without waiting
    /// for the next 5-minute scan (the same-cycle refresh may precede the write).
    trae_done_rx: async_channel::Receiver<bool>,
    /// Bumped on every auto-start write; a background result whose sequence is
    /// stale lost the race to a newer toggle and is discarded.
    autostart_seq: Arc<AtomicU64>,
    /// Wakes the scheduler thread when the interval changes so the new value
    /// takes effect immediately instead of after the old cycle elapses.
    scheduler_wake: std::sync::mpsc::Sender<()>,
    /// Last observed agent write (`CollectorEvent::Watch` or `Activity`).
    /// This is the app-side truth for the floating ball's activity lamp; the
    /// ball only receives the instant and judges busy/idle itself in `render`
    /// against a 60 s deadline, so an agent that stops writing falls back to
    /// green on the ball's existing heartbeat without any timer here.
    last_agent_activity: Option<Instant>,
    /// Weak handle to the floating usage-ball window, if it has been opened.
    /// Windows-only: the ball is a separate always-on-top GPUI window.
    #[cfg(target_os = "windows")]
    pub floating: Option<WeakEntity<FloatingView>>,
    /// Keeps the tray-command listener alive for the app's lifetime. Windows-only.
    #[cfg(target_os = "windows")]
    pub tray_task: Option<Task<()>>,
}

impl TokenMonitorApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let db_path = default_db_path().expect("resolve app data dir");
        let collector = Arc::new(Collector::open(&db_path).expect("open collector"));
        // Share the collector with the floating ball (which has no window of
        // its own to open a DB connection) so it can persist its visibility
        // preference on close.
        COLLECTOR.set(collector.clone()).ok();
        // Watch every provider data root so a file write from a running agent
        // reaches the collector's event channel as `CollectorEvent::Watch` —
        // that event drives the lamp, the persisted activity stamp and the
        // screen push. The guard is stored on the app for its lifetime.
        let watcher = match collector.start_watcher() {
            Ok(w) => Some(w),
            Err(e) => {
                eprintln!("[TokenMonitor] file watcher start failed: {e}");
                None
            }
        };
        // Activity-only roots (e.g. Trae's encrypted DB) light the lamp
        // without requesting a scan.
        let activity_watcher = match collector.start_activity_watcher() {
            Ok(w) => Some(w),
            Err(e) => {
                eprintln!("[TokenMonitor] activity watcher start failed: {e}");
                None
            }
        };
        let scan_interval_secs = collector.scan_interval_seconds();
        let scan_interval = Arc::new(AtomicU64::new(scan_interval_secs));
        let (scheduler_wake, scheduler_wake_rx) = std::sync::mpsc::channel();
        let scheduler =
            scheduler::start_scheduler(collector.clone(), scan_interval.clone(), scheduler_wake_rx);
        let (view_tx, view_rx) = bounded(1);

        // Long-lived aggregate worker: one background thread owns a single
        // read-only SQLite connection and drains an `AggRequest` queue bounded
        // to 1 (latest-wins). This replaces the old scheme where every
        // `refresh_view` spawned a fresh thread + opened a new connection,
        // which could fire 14+ times during one full scan cycle.
        let (agg_req_tx, agg_req_rx) = async_channel::bounded::<AggRequest>(1);
        let agg_db_path = db_path.clone();
        let agg_view_tx = view_tx.clone();
        let _agg_worker = std::thread::Builder::new()
            .name("tokenmonitor-aggregate".into())
            .spawn(move || {
                let conn = match sqlite::open_read(&agg_db_path) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("[TokenMonitor] aggregate worker: open db failed: {e}");
                        return;
                    }
                };
                while let Ok(req) = agg_req_rx.recv_blocking() {
                    let snapshot = compute_view_snapshot(
                        &conn,
                        req.seq,
                        req.time_tab,
                        &req.db_path,
                        req.window,
                        req.charts,
                        req.report,
                    );
                    // bounded(1): if the UI is busy, the latest snapshot
                    // displaces the stale one in the channel.
                    let _ = agg_view_tx.try_send(snapshot);
                }
            })
            .expect("spawn aggregate worker");

        let check_updates_on_startup = collector.check_updates_on_startup();
        let skipped_update_version = collector.skipped_update_version();
        let theme_color = collector.theme_color();
        let screen_push_enabled = collector.screen_push_enabled();
        let screen_orientation = collector.screen_orientation();
        let screen_flip = collector.screen_flip();

        // Stateful dropdown / date-picker entities live for the app's lifetime;
        // recreating them each render would reset open state on every notify.
        // TeleAgent credential inputs, pre-filled with the locally stored
        // values so the form reflects what is configured on first render.
        let (saved_token, saved_userid) = collector.teleagent_credentials();
        let teleagent_token_input = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder("粘贴 x-token（可选 operationToken 前缀）");
            if !saved_token.is_empty() {
                input.set_value(saved_token.clone(), window, cx);
            }
            input
        });
        let teleagent_userid_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("数字 userid");
            if !saved_userid.is_empty() {
                input.set_value(saved_userid.clone(), window, cx);
            }
            input
        });
        let saved_workbuddy_cookie = collector.workbuddy_cookie();
        let workbuddy_cookie_input = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder("从浏览器复制整段 Cookie（session=...）");
            if !saved_workbuddy_cookie.is_empty() {
                input.set_value(saved_workbuddy_cookie.clone(), window, cx);
            }
            input
        });
        let saved_trae_cookie = collector.trae_cookie();
        let trae_cookie_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("粘贴整段 Cookie，或 Cloud-IDE-JWT 开头的 Authorization");
            if !saved_trae_cookie.is_empty() {
                input.set_value(saved_trae_cookie.clone(), window, cx);
            }
            input
        });
        // The settings page embeds the same dropdown credential form the
        // standalone window uses; creating it on the main window keeps its
        // InputStates valid and its state alive across re-renders.
        let credentials_view =
            cx.new(|cx| super::credentials_window::CredentialsView::new(window, cx));
        let chart_metric_select = cx.new(|cx| {
            SelectState::new(
                ChartMetric::ALL.to_vec(),
                Some(IndexPath::default()),
                window,
                cx,
            )
        });
        let mut chart_app_options = vec![ChartApp::All];
        chart_app_options.extend(Provider::ALL.into_iter().map(ChartApp::One));
        let chart_app_select = cx
            .new(|cx| SelectState::new(chart_app_options, Some(IndexPath::default()), window, cx));
        let chart_range_select = cx.new(|cx| {
            SelectState::new(
                ChartRangeItem::all(),
                Some(IndexPath::default()),
                window,
                cx,
            )
        });
        let chart_range_picker = cx.new(|cx| DatePickerState::range(window, cx));

        // Trae auto-ingest: its completion ping lets us refresh the view once
        // the local DB has been written, without waiting for the next scan tick.
        let (trae_done_tx, trae_done_rx) = async_channel::unbounded();

        let mut app = TokenMonitorApp {
            state: AppState::default(),
            collector,
            focus_handle,
            weak_self: cx.weak_entity(),
            _scheduler: scheduler,
            _watcher: watcher,
            _activity_watcher: activity_watcher,
            _view_tx: view_tx,
            view_rx,
            view_seq: 0,
            applied_seq: 0,
            agg_req_tx,
            _agg_worker,
            teleagent_token_input,
            teleagent_userid_input,
            workbuddy_cookie_input,
            trae_cookie_input,
            credentials_view,
            chart_metric_select,
            chart_app_select,
            chart_range_select,
            chart_range_picker,
            update_check: UpdateCheckUiState::default(),
            check_updates_on_startup,
            skipped_update_version,
            scan_interval,
            scheduler_wake,
            theme_color,
            #[cfg(target_os = "windows")]
            floating: None,
            #[cfg(target_os = "windows")]
            tray_task: None,
            // Filled in by `refresh_autostart_enabled` right after construction:
            // reading the registration spawns `reg.exe` on Windows, which must
            // not run on the UI thread.
            autostart_enabled: false,
            autostart_seq: Arc::new(AtomicU64::new(0)),
            screen_push_enabled,
            screen_orientation,
            screen_flip,
            last_agent_activity: None,
            screen_push: crate::app::screen_push::ScreenPush::new(),
            trae_ingest: crate::app::trae_ingest::TraeIngest::new(trae_done_tx),
            trae_done_rx,
        };
        // Expose a weak handle to this app so the floating ball can link
        // itself back onto the app when it is opened from the tray menu.
        APP_WEAK.set(app.weak_self.clone()).ok();
        app.sync_chart_app_select(window, cx);

        // 常驻数显推送：若开关已持久化打开，启动时立即拉起常驻进程
        // （首次 RESET + 全帧建基准，之后每分钟局部刷时钟）。短命进程模型
        // 做不到时钟即时刷新，故改为常驻。关闭/退出由 ScreenPush::drop 兜底。
        if app.screen_push_enabled {
            if let Err(e) = app
                .screen_push
                .ensure_running(app.screen_orientation, app.screen_flip)
            {
                eprintln!("[TokenMonitor] screen push start: {e}");
            }
        }

        // Trae 自动采集：启动时先拉一次。新装/换机时 key 缓存不存在，
        // 采集器 --auto 会在冷静期内尝试从内存提 key 并缓存；若此时提不到
        // （Trae 未运行或无近期 agent 任务），写 30 分钟冷却静默跳过，
        // 后续每轮扫描结束仍会再试。这样开机即可尽快自愈，不必等首轮扫描。
        if let Err(e) = app.trae_ingest.ingest_once() {
            eprintln!("[TokenMonitor] trae ingest (startup): {e}");
        }

        // Dispatch dropdown / date-picker events back into app handlers.
        {
            let metric = app.chart_metric_select.clone();
            cx.subscribe_in(
                &metric,
                window,
                |this, _, ev: &SelectEvent<Vec<ChartMetric>>, _, cx| {
                    if let SelectEvent::Confirm(Some(m)) = ev {
                        this.select_chart_metric(*m, cx);
                    }
                },
            )
            .detach();
        }
        {
            let app_select = app.chart_app_select.clone();
            cx.subscribe_in(
                &app_select,
                window,
                |this, _, ev: &SelectEvent<Vec<ChartApp>>, _, cx| {
                    if let SelectEvent::Confirm(Some(app)) = ev {
                        this.select_chart_app(*app, cx);
                    }
                },
            )
            .detach();
        }
        {
            let range_select = app.chart_range_select.clone();
            cx.subscribe_in(
                &range_select,
                window,
                |this, _, ev: &SelectEvent<Vec<ChartRangeItem>>, window, cx| {
                    if let SelectEvent::Confirm(Some(range)) = ev {
                        this.select_chart_range(*range, window, cx);
                    }
                },
            )
            .detach();
        }
        {
            let picker = app.chart_range_picker.clone();
            cx.subscribe_in(
                &picker,
                window,
                |this, _, ev: &DatePickerEvent, window, cx| match ev {
                    DatePickerEvent::Change(Date::Range(Some(start), Some(end))) => {
                        this.select_chart_custom_range(*start, *end, window, cx);
                    }
                    DatePickerEvent::Change(Date::Range(_, _)) => {
                        // Cleared: no custom dates picked yet; the placeholder
                        // window takes over until a new range is chosen.
                        this.state.charts.custom_range = None;
                        this.sync_chart_range_select(window, cx);
                        this.refresh_view(cx);
                        cx.notify();
                    }
                    _ => {}
                },
            )
            .detach();
        }

        // Credit snapshot: show the last-known values immediately from SQLite,
        // then refresh every configured provider (the refresh is a no-op when
        // no credentials are set, so no need to check here).
        app.load_credits(cx);
        app.spawn_event_loop(cx);
        // Install the accent before the first frame, so the very first paint is
        // already correct instead of flashing gpui_component's Light default.
        TokenMonitorApp::apply_theme(app.theme_color, cx);
        app.refresh_autostart_enabled(cx);
        app.trigger_scan(cx); // initial auto-scan so data shows without manual action
        app.refresh_view(cx); // async: returns immediately, fills state in background
        app.refresh_credits(cx); // async network fetch of the account-side balance
        app.start_periodic_credit_refresh(cx); // hourly low-frequency refresh afterwards
        app
    }

    /// Kick off a background scan of every provider.
    pub fn trigger_scan(&mut self, cx: &mut Context<Self>) {
        match self.collector.scan_async() {
            Ok(()) => {
                self.state.scan_status = ScanStatus::Scanning {
                    completed: 0,
                    total: self.collector.sources().len() as u32,
                };
                self.state.last_error = None;
            }
            Err(e) => self.state.last_error = Some(format!("failed to start scan: {e}")),
        }
        cx.notify();
    }

    /// Manual refresh from the top bar / tray / floating ball: re-scan usage
    /// sources and fetch the credit snapshot on demand. `refresh_credits`
    /// de-dupes via `CreditFetchState::Fetching`, so repeated clicks while a
    /// fetch is in flight issue only one round of HTTP requests.
    pub fn manual_refresh(&mut self, cx: &mut Context<Self>) {
        self.trigger_scan(cx);
        self.refresh_credits(cx);
    }

    /// Update the periodic rescan interval: persist it, wake the scheduler so
    /// the new value takes effect immediately, and kick off a scan now so the
    /// change shows without waiting for the next tick.
    pub fn select_scan_interval(&mut self, interval: ScanInterval, cx: &mut Context<Self>) {
        let secs = interval.seconds();
        let changed = self.scan_interval.load(Ordering::Relaxed) != secs;
        self.scan_interval.store(secs, Ordering::Relaxed);
        if let Err(e) = self.collector.set_scan_interval_seconds(secs) {
            self.state.last_error = Some(format!("save scan interval: {e}"));
        }
        if changed {
            let _ = self.scheduler_wake.send(());
            self.trigger_scan(cx);
        }
        cx.notify();
    }

    /// Update the app accent theme color: persist it, push it into the global
    /// theme, and repaint every window so the change is visible at once.
    pub fn select_theme_color(&mut self, color: ThemeColor, cx: &mut Context<Self>) {
        if self.theme_color == color {
            return;
        }
        self.theme_color = color;
        if let Err(e) = self.collector.set_theme_color(color) {
            self.state.last_error = Some(format!("save theme color: {e}"));
        }
        TokenMonitorApp::apply_theme(color, cx);
        // A global mutation repaints nothing on its own. Notifying this root only
        // dirties it and its ancestors, so the widget *views* nested inside it —
        // the settings Select and friends, each an entity with its own cached
        // prepaint — keep replaying their cached output in the old accent. That
        // is why the change used to appear only after navigating away and back,
        // which re-created them. Refreshing all windows forces one full
        // re-render of every view in every window; the ball is a window of its
        // own, so it is covered too.
        cx.refresh_windows();
        cx.notify();

        // 小屏配色跟着换：写一个触发文件让常驻推送进程立刻推一帧。颜色仍由
        // Python 侧重新读 settings 表得到，不跨语言传色 —— 这里只负责"喊一声"，
        // 否则要等时钟每分钟变化或下一次数据变化才上屏。
        // 必须挂在开关上：notify() 发现进程没跑会顺手拉起它，关着开关换主题
        // 不该把推送进程叫醒。失败只记 stderr，与扫描完成时的 notify 一致。
        if self.screen_push_enabled {
            if let Err(e) = self.screen_push.notify() {
                eprintln!("[TokenMonitor] screen push notify (theme): {e}");
            }
        }
    }

    /// Toggle OS auto-start registration (Run key / XDG entry / LaunchAgent).
    ///
    /// On Windows the write shells out to `reg.exe`, which costs tens of
    /// milliseconds — blocking the UI thread for that long is what made every
    /// click on the switch hitch. The switch is updated up front and the OS
    /// write is handed to the background executor; a failure reverts the
    /// switch and reports the error instead.
    pub fn set_autostart(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.autostart_enabled = enabled;
        cx.notify();

        let seq = self.autostart_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let pending = self.autostart_seq.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { crate::platform::set_autostart(enabled) })
                .await;
            let _ = this.update(cx, |this, cx| {
                // A toggle that landed while this write ran owns the switch now.
                if pending.load(Ordering::SeqCst) != seq {
                    return;
                }
                if let Err(e) = result {
                    this.autostart_enabled = !enabled;
                    this.state.last_error = Some(format!("set auto-start: {e}"));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Toggle pushing token usage to the Turing 3.5" screen after each scan.
    /// The preference is persisted; the actual push happens on the next scan.
    pub fn set_screen_push(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.screen_push_enabled = enabled;
        if let Err(e) = self.collector.set_screen_push_enabled(enabled) {
            self.state.last_error = Some(format!("保存数显开关: {e}"));
        }
        // 打开：拉起常驻进程（首次 RESET + 全帧，之后它自己每分钟局部刷时钟、
        // 数据变化即时推局部）；关闭：kill 常驻进程释放 COM3，并发 SCREEN_OFF
        // 熄屏（显存靠 USB 维持，不主动关屏会一直亮着旧画面）。
        if enabled {
            if let Err(e) = self
                .screen_push
                .ensure_running(self.screen_orientation, self.screen_flip)
            {
                eprintln!("[TokenMonitor] screen push start: {e}");
            }
        } else {
            self.screen_push.stop(true);
        }
        cx.notify();
    }

    /// Change how the small screen is mounted (landscape / portrait).
    ///
    /// `--orient` is fixed when the push process spawns, so a live switch means
    /// restarting it (kill → RESET + full frame in the new layout). With the
    /// push switch off this only stores the preference — the next start picks
    /// it up, and waking the process just to re-lay-out an unused screen would
    /// be wrong.
    pub fn select_screen_orientation(
        &mut self,
        orientation: ScreenOrientation,
        cx: &mut Context<Self>,
    ) {
        if self.screen_orientation == orientation {
            return;
        }
        self.screen_orientation = orientation;
        if let Err(e) = self.collector.set_screen_orientation(orientation) {
            self.state.last_error = Some(format!("保存数显方向: {e}"));
        }
        if self.screen_push_enabled {
            if let Err(e) = self.screen_push.restart(orientation, self.screen_flip) {
                self.state.last_error = Some(format!("切换数显方向: {e}"));
            }
        }
        cx.notify();
    }

    /// Turn the small screen picture 180° on top of its orientation (covers a
    /// screen that is mounted upside down). Same restart semantics: the flag is
    /// a spawn-time argument, and with the push switched off this only stores
    /// the preference.
    pub fn select_screen_flip(&mut self, flip: bool, cx: &mut Context<Self>) {
        if self.screen_flip == flip {
            return;
        }
        self.screen_flip = flip;
        if let Err(e) = self.collector.set_screen_flip(flip) {
            self.state.last_error = Some(format!("保存数显翻转: {e}"));
        }
        if self.screen_push_enabled {
            if let Err(e) = self.screen_push.restart(self.screen_orientation, flip) {
                self.state.last_error = Some(format!("切换数显翻转: {e}"));
            }
        }
        cx.notify();
    }

    /// Read the OS auto-start registration on the background executor and sync
    /// the switch to whatever it finds.
    fn refresh_autostart_enabled(&self, cx: &mut Context<Self>) {
        let seq = self.autostart_seq.load(Ordering::SeqCst);
        let pending = self.autostart_seq.clone();
        cx.spawn(async move |this, cx| {
            let enabled = cx
                .background_spawn(async move { crate::platform::autostart_enabled() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if pending.load(Ordering::SeqCst) != seq {
                    return; // superseded by a toggle; that one knows the truth
                }
                this.autostart_enabled = enabled;
                cx.notify();
            });
        })
        .detach();
    }

    /// Switch the dashboard time-range tab and re-query the window.
    pub fn select_time_tab(&mut self, tab: TimeTab, cx: &mut Context<Self>) {
        self.state.time_tab = tab;
        self.state.expanded_provider = None; // collapse expansion; data window changed
        self.refresh_view(cx);
        cx.notify();
    }

    /// Switch the active page; entering the charts page triggers a load.
    pub fn select_page(&mut self, page: ActivePage, cx: &mut Context<Self>) {
        self.state.active_page = page;
        self.state.report_hover = None;
        if page == ActivePage::Charts {
            self.refresh_view(cx);
        }
        cx.notify();
    }

    /// Charts control handlers. Range/provider changes re-query; metric/kind
    /// changes are pure render-time transforms.
    pub fn select_chart_range(
        &mut self,
        range: ChartRange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.charts.range = range;
        self.state.charts.custom_range = None;
        if range != ChartRange::Custom {
            // Preset: clear the picker and re-query immediately. Selecting
            // "自定义" only reveals the picker; the chart keeps its current
            // data until a range is actually chosen.
            self.chart_range_picker.update(cx, |picker, cx| {
                picker.set_date(Date::Range(None, None), window, cx);
            });
            self.refresh_view(cx);
        }
        self.sync_chart_range_select(window, cx);
        cx.notify();
    }

    /// Set a custom (East-8, inclusive) date range, overriding the preset.
    pub fn select_chart_custom_range(
        &mut self,
        start: NaiveDate,
        end: NaiveDate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        self.state.charts.custom_range = Some((start, end));
        self.sync_chart_range_select(window, cx);
        self.refresh_view(cx);
        cx.notify();
    }

    pub fn select_chart_metric(&mut self, metric: ChartMetric, cx: &mut Context<Self>) {
        self.state.charts.metric = metric;
        cx.notify();
    }

    pub fn select_chart_app(&mut self, app: ChartApp, cx: &mut Context<Self>) {
        self.state.charts.app = app;
        self.refresh_view(cx);
        cx.notify();
    }

    /// Expand/collapse a provider card's per-model breakdown.
    pub fn toggle_provider_expanded(&mut self, provider: Provider, cx: &mut Context<Self>) {
        self.state.expanded_provider = if self.state.expanded_provider == Some(provider) {
            None
        } else {
            Some(provider)
        };
        cx.notify();
    }

    /// Rebuild the charts app dropdown ("全部" + every provider) and re-select
    /// the active app filter.
    fn sync_chart_app_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut options = vec![ChartApp::All];
        options.extend(Provider::ALL.into_iter().map(ChartApp::One));
        let selected = self.state.charts.app;
        self.chart_app_select.update(cx, |select, cx| {
            select.set_items(options, window, cx);
            select.set_selected_value(&selected, window, cx);
        });
    }

    /// Rebuild the charts time-range dropdown from the current selection,
    /// refreshing the "自定义" item's title to show the chosen dates.
    fn sync_chart_range_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options = self.state.charts.range_options();
        let selected = self.state.charts.range;
        self.chart_range_select.update(cx, |select, cx| {
            select.set_items(options, window, cx);
            select.set_selected_value(&selected, window, cx);
        });
    }

    /// Forward collector events into app state, refreshing the view after each scan.
    fn spawn_event_loop(&self, cx: &mut Context<Self>) {
        let receiver = self.collector.events();
        cx.spawn(async move |this, cx| {
            while let Ok(event) = receiver.recv().await {
                let _ = this.update(cx, |app, cx| app.handle_collector_event(event, cx));
            }
        })
        .detach();

        let view_rx = self.view_rx.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(snapshot) = view_rx.recv().await {
                let _ = this.update(cx, |app, cx| app.apply_snapshot(snapshot, cx));
            }
        })
        .detach();

        // Trae ingest finished: re-query so newly written rows show this cycle
        // instead of only after the next 5-minute scan.
        let trae_done_rx = self.trae_done_rx.clone();
        cx.spawn(async move |this, cx| {
            while trae_done_rx.recv().await.is_ok() {
                let _ = this.update(cx, |app, cx| app.refresh_view(cx));
            }
        })
        .detach();
    }

    fn handle_collector_event(&mut self, event: CollectorEvent, cx: &mut Context<Self>) {
        match event {
            CollectorEvent::ScanStarted { .. } => {
                // Each provider reports its own ScanStarted; keep the running
                // completed count instead of resetting it on every provider.
                let total = self.collector.sources().len() as u32;
                let completed = match self.state.scan_status {
                    ScanStatus::Scanning { completed, .. } => completed,
                    _ => 0,
                };
                self.state.scan_status = ScanStatus::Scanning { completed, total };
            }
            CollectorEvent::ScanCompleted { summary } => {
                let total = self.collector.sources().len() as u32;
                let completed = match self.state.scan_status {
                    ScanStatus::Scanning { completed, .. } => completed + 1,
                    _ => 1,
                };
                // One full scan emits ScanCompleted once per provider. Push the
                // screen only on the final one, so a single scan = one frame.
                let all_done = completed >= total;
                self.state.scan_status = if all_done {
                    ScanStatus::Done {
                        records: summary.records,
                        at: Utc::now(),
                    }
                } else {
                    ScanStatus::Scanning { completed, total }
                };
                // Unchanged scans (fingerprint matched) have no new data; skip
                // the re-query + re-render so idle polls stay near-free.
                if !summary.unchanged {
                    self.refresh_view(cx);
                }
                // 常驻推送：扫描完成后写触发文件通知常驻进程推一帧局部刷新。
                // 时钟刷新已由常驻进程自己每分钟驱动，不再依赖扫描周期。
                if all_done && self.screen_push_enabled {
                    match self.screen_push.notify() {
                        Ok(_) => {}
                        Err(e) => eprintln!("[TokenMonitor] screen push notify: {e}"),
                    }
                }
                // Trae 自动采集：每轮完整扫描（含手动刷新）拉起一次。--auto 只走
                // 缓存 key，失效静默跳过；写库后通过 trae_done 通道触发一次刷新。
                if all_done {
                    match self.trae_ingest.ingest_once() {
                        Ok(_) => {}
                        Err(e) => eprintln!("[TokenMonitor] trae ingest: {e}"),
                    }
                }
            }
            CollectorEvent::ScanFailed { provider, error } => {
                self.state.last_error = Some(format!("{}: {error}", provider.display_name()));
                self.state.scan_status = ScanStatus::Failed { error };
            }
            CollectorEvent::Watch(_) => {
                // A provider data-file write is our signal that an agent is
                // running (TokenMonitor observes usage files, it does not
                // hook agent processes). Stamp it, then request a scan so the
                // new usage lands.
                self.note_agent_running(cx);
                let _ = self.collector.scan_async();
            }
            CollectorEvent::Activity(_) => {
                // An activity-only write (e.g. Trae's encrypted DB) proves an
                // agent is running but is not usage data a scan could parse —
                // light the lamp without requesting a scan.
                self.note_agent_running(cx);
            }
        }
        #[cfg(target_os = "windows")]
        {
            // Light the floating ball's refresh spinner while a scan runs and
            // clear it once `scan_status` leaves `Scanning` (Done / Failed).
            // `total == 0` guards against a stuck spinner if a scan emits no
            // provider events at all.
            let refreshing = match self.state.scan_status {
                ScanStatus::Scanning { total, .. } => total > 0,
                _ => false,
            };
            self.set_floating_refreshing(refreshing, cx);
        }
        cx.notify();
    }

    /// Kick off a background aggregation. Runs on the **long-lived aggregate
    /// worker** (a single background thread owning one read-only SQLite
    /// connection opened at startup), then posts the result back through
    /// `view_tx` (bounded(1), latest-wins) for the event loop to apply.
    ///
    /// Multiple rapid triggers (e.g. one per provider during a full scan)
    /// collapse: the request channel is bounded to 1, so only the latest
    /// pending request survives — intermediate stale requests are
    /// overwritten before the worker picks them up.
    /// Mirror the floating ball's refresh state so its refresh icon shows a
    /// spinner while a scan is in flight. Driven from `handle_collector_event`
    /// via `state.scan_status`, so every scan entry — the ball's own refresh
    /// button, the top-bar button, the periodic tick, and file-watch — lights
    /// the spinner consistently.
    #[cfg(target_os = "windows")]
    fn set_floating_refreshing(&mut self, refreshing: bool, cx: &mut Context<Self>) {
        if let Some(f) = &self.floating {
            if let Some(f) = f.upgrade() {
                f.update(cx, |view, cx| {
                    view.set_refreshing(refreshing);
                    cx.notify();
                });
            }
        }
    }

    /// Stamp an observed agent write and fan it out to every busy/idle
    /// consumer: the app-side instant (seeds the ball if it opens later), the
    /// floating ball's lamp, and the cross-process screen stamp.
    ///
    /// Fed by both [`CollectorEvent::Watch`] (usage data write) and
    /// [`CollectorEvent::Activity`] (activity-only write). The ball's render
    /// judges red vs green against a 60 s deadline; the screen process reads
    /// the persisted stamp with the same deadline.
    fn note_agent_running(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.last_agent_activity = Some(now);
        self.note_floating_agent_activity(now, cx);
        // 小屏状态灯：把同一时刻的墙钟时间戳落库，供另一个进程的屏幕
        // 程序读库判忙闲；再写触发文件让它立刻推一帧，不等下次 15s 轮询。
        // 挂在开关上：notify() 发现进程没跑会顺手拉起它，关着开关不该唤醒。
        if self.screen_push_enabled {
            if let Err(e) = self.collector.note_agent_activity() {
                eprintln!("[TokenMonitor] save agent activity: {e}");
            }
            if let Err(e) = self.screen_push.notify() {
                eprintln!("[TokenMonitor] screen push notify (activity): {e}");
            }
        }
    }

    /// Forward a fresh agent-activity stamp to the floating ball's lamp.
    /// `#[cfg(windows)]` because the ball itself is Windows-only; on other
    /// targets the app still records `last_agent_activity` but has no ball to
    /// push to.
    #[cfg(target_os = "windows")]
    fn note_floating_agent_activity(&self, at: Instant, cx: &mut Context<Self>) {
        if let Some(f) = &self.floating {
            if let Some(f) = f.upgrade() {
                f.update(cx, |view, cx| {
                    view.note_agent_activity(at);
                    // Repaint the ball now so the lamp turns red on this event
                    // instead of waiting for the next heartbeat tick.
                    cx.notify();
                });
            }
        }
    }

    /// Non-Windows stub: the field is still stamped in `handle_collector_event`
    /// but there is no floating ball to light.
    #[cfg(not(target_os = "windows"))]
    fn note_floating_agent_activity(&self, _at: Instant, _cx: &mut Context<Self>) {}

    /// Mirror the floating ball's docked state so it animates between its
    /// circle and square forms. Called from the tray-command loop when the
    /// ball's own Win32 drag subclass reports where it was dropped; the window
    /// has already been snapped, so this carries the *shape* decision — plus
    /// which edge it was docked against, which the view needs to keep the
    /// shrinking square's outer edge where the snap left it.
    #[cfg(target_os = "windows")]
    fn set_floating_docked(
        &mut self,
        edge: Option<crate::platform::DockEdge>,
        cx: &mut Context<Self>,
    ) {
        match self.floating.clone().and_then(|f| f.upgrade()) {
            Some(f) => f.update(cx, |view, cx| view.set_docked(edge, cx)),
            // The ball's window is gone (e.g. the app closed it while the drop
            // was in flight): drop the stale handle instead of leaving one that
            // can never be upgraded again.
            None => self.floating = None,
        }
    }

    fn refresh_view(&mut self, _cx: &mut Context<Self>) {
        let seq = self.view_seq.wrapping_add(1);
        self.view_seq = seq;

        let db_path = self.collector.db_path().to_path_buf();
        let now = Utc::now();
        let time_tab = self.state.time_tab;
        let window = time_tab.window(now);
        let charts = if self.state.active_page == ActivePage::Charts {
            Some((self.state.charts.window(now), self.state.charts.app))
        } else {
            None
        };
        // The report section is embedded in the dashboard, so its 365-day
        // snapshot is always loaded alongside the window aggregates.
        let report = Some(TimeWindow::last_n_days(365, now));

        let req = AggRequest {
            seq,
            time_tab,
            db_path,
            window,
            charts,
            report,
        };
        // bounded(1): if a previous request is still queued, this `try_send`
        // fails and we silently drop the older one — the worker will pick up
        // this newer request next. If the worker is idle, this succeeds.
        let _ = self.agg_req_tx.try_send(req);
    }

    fn apply_snapshot(&mut self, snap: ViewSnapshot, cx: &mut Context<Self>) {
        // Apply monotonically: skip only snapshots older than one already
        // applied. This lets intermediate per-provider refreshes stream into the
        // UI during a scan, instead of every result being dropped in favor of
        // the single latest request.
        if snap.seq < self.applied_seq {
            return; // stale: superseded by a newer applied snapshot
        }
        self.applied_seq = snap.seq;
        self.state.summary = snap.summary;
        self.state.by_provider = snap.by_provider;
        self.state.by_provider_model = snap.by_provider_model;
        self.state.latest_by_provider = snap.latest_by_provider;
        self.state.by_project = snap.by_project;
        self.state.by_day = snap.by_day;
        if let Some(charts) = snap.charts {
            self.state.charts.data = Some(charts);
        }
        if let Some(report) = snap.report {
            self.state.report.data = Some(report);
        }
        if let Some(error) = snap.error {
            self.state.last_error = Some(error);
        }
        // Keep the floating usage ball in sync with the dashboard summary.
        // The ball is labelled with the period the total was aggregated over —
        // taken from `snap.time_tab`, the tab this snapshot was *computed* for,
        // not the live `state.time_tab`, which may already have changed while
        // the request was in flight. Pairing them in one call is what keeps the
        // label from ever describing a different period than the number.
        #[cfg(target_os = "windows")]
        if let Some(f) = &self.floating {
            if let Some(f) = f.upgrade() {
                if let Some(s) = &snap.summary {
                    let total = s.input_tokens
                        + s.output_tokens
                        + s.cache_read_tokens
                        + s.cache_write_tokens;
                    let time_tab = snap.time_tab;
                    f.update(cx, |view, cx| {
                        view.set_usage(total, time_tab);
                        cx.notify();
                    });
                }
            } else {
                self.floating = None;
            }
        }
        cx.notify();
    }
}

/// Compute the aggregate view snapshot on the calling (background) thread.
/// Reuses the worker's long-lived read-only connection instead of opening a
/// new one per call.
impl Focusable for TokenMonitorApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TokenMonitorApp {
    /// Push the app's accent `color` — and the dark surfaces it sits on — into
    /// gpui_component's global `Theme`.
    ///
    /// Called at bootstrap and again whenever the accent changes, but
    /// deliberately **not** as part of `render`:
    ///
    /// * `Theme::global_mut` queues a global-observer notification on every call,
    ///   so writing the theme each frame is a standing request to repaint.
    /// * Render is also too late for the views that own their own state. GPUI
    ///   replays a child view's *cached* prepaint unless that view itself was
    ///   notified or the whole window is refreshing (`ViewElement`'s cache in
    ///   `crates/gpui/src/view.rs`), and `Window::mark_view_dirty` only dirties
    ///   the ancestors of a notified view — never its descendants. Re-rendering
    ///   this root alone therefore leaves every embedded widget view (the
    ///   settings Select, the dropdowns) and the floating ball on the old hue.
    ///
    /// An associated function rather than a `&self` method so it can be exercised
    /// without building the whole app, which owns a live database connection.
    fn apply_theme(color: ThemeColor, cx: &mut App) {
        use gpui_component::{Theme, ThemeMode};
        if Theme::global(cx).mode != ThemeMode::Dark {
            Theme::change(ThemeMode::Dark, None, cx);
        }
        // The default dark theme's surfaces are near-black (#0a0a0a). Lift the
        // main panels to a lighter slate so the app reads as dark-gray rather
        // than pure black.
        let theme = Theme::global_mut(cx);
        theme.background = ui::hsla_from_hex(0x1b1e24);
        theme.secondary = ui::hsla_from_hex(0x262b33);
        theme.muted = ui::hsla_from_hex(0x2a2f38);
        theme.border = ui::hsla_from_hex(0x343a44);
        // Floating popovers (Select dropdown, DatePicker) default to near-black
        // too; lift them to the card surface so they sit above the panel without
        // reading as a black void.
        theme.tokens.popover = ui::hsla_from_hex(0x262b33).into();
        // Segmented tab bars (dashboard time range, report filter) render their
        // track and active pill from these tokens; both default to near-black,
        // so lift them to the card/main background.
        theme.tokens.tab_bar_segmented = ui::hsla_from_hex(0x262b33).into();
        theme.tokens.background = ui::hsla_from_hex(0x1b1e24).into();
        // Switch (开机自启) tokens: the unchecked track and the thumb are
        // pulled straight from the stale gpui-component defaults otherwise,
        // which look off against the lifted slate panel. Keep them in the
        // palette; the checked track is set from the accent below.
        theme.tokens.switch = ui::hsla_from_hex(0x2f3540).into();
        theme.tokens.switch_thumb = ui::hsla_from_hex(0xd8dbe0).into();

        // Apply the user's accent theme color to the primary/button/chart
        // surfaces so the dashboard highlights, primary buttons, and chart
        // series follow the selection. This must come *after* `Theme::change`,
        // which re-applies the registry's default theme and would otherwise
        // overwrite every one of these.
        let accent = ui::accent_color(color);
        let [c1, c2, c3, c4, c5] = ui::accent_palette(color);
        theme.primary = accent;
        theme.primary_hover = accent.lighten(0.08);
        theme.primary_active = accent.darken(0.08);
        theme.button_primary = accent;
        theme.button_primary_hover = accent.lighten(0.08);
        theme.button_primary_active = accent.darken(0.08);
        theme.ring = accent;
        theme.blue = accent;
        theme.blue_light = accent.lighten(0.2);
        theme.tokens.primary = accent.into();
        theme.chart_1 = c1;
        theme.chart_2 = c2;
        theme.chart_3 = c3;
        theme.chart_4 = c4;
        theme.chart_5 = c5;

        // Selected / highlighted surfaces read from these tokens: the
        // top-bar nav icon (ghost button `selected`), the settings sidebar
        // item, dropdown rows and checkmarked menu entries. Their dark
        // defaults are near-black (#212121/#262626), which is darker than
        // the panel they sit on, so a selected control looked like a black
        // hole. Point them all at the shared lifted slate instead.
        let selected = ui::selected_surface();
        theme.accent = selected;
        theme.tokens.accent = selected.into();
        theme.sidebar_accent = selected;
        theme.tokens.sidebar_accent = selected.into();
        theme.secondary_active = selected;
        theme.tokens.secondary_active = selected.into();
        theme.list_active = selected;
        theme.tokens.list_active = selected.into();
        // The list/table "active" outline is drawn over the selected row;
        // the stock dark blue belongs to no app color, so follow the accent.
        theme.list_active_border = accent;
    }
}

impl Render for TokenMonitorApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The theme is pushed by `apply_theme` — at bootstrap and on every accent
        // change — rather than here; see its doc comment for why.
        //
        // What remains is a read-only staleness guard. Something can still reset
        // the global behind our back: `gpui_component` boots at `ThemeMode::Light`
        // and rewrites the entire theme whenever its registry changes. Comparing
        // costs one global read, and the write only happens when the accent was
        // actually lost, so this cannot become a per-frame mutation.
        let theme_was_clobbered = {
            use gpui_component::{Theme, ThemeMode};
            let theme = Theme::global(cx);
            theme.mode != ThemeMode::Dark || theme.primary != ui::accent_color(self.theme_color)
        };
        if theme_was_clobbered {
            Self::apply_theme(self.theme_color, cx);
        }

        let p = crate::ui::palette(cx);
        v_flex()
            .id("tokenmonitor-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(p.background)
            .text_color(p.foreground)
            .child(ui::topbar::render_topbar(self, window, cx))
            .child(ui::router(self, window, cx))
    }
}

/// Edge length the floating window is **opened** at (px), matching `WINDOW_SIZE`
/// in `ui::floating` (280 — the derivation of that bound lives on the
/// `WINDOW_SIZE` doc). It is also the size the window *stays* at for its whole
/// life: the view never resizes it — every form the ball takes is drawn inside
/// this one fixed rectangle (see the module note in `ui::floating`).
const FLOAT_WIN: f32 = 280.0;

/// Shared so the floating ball can persist its visibility preference on close
/// without holding its own `Collector` reference.
pub(crate) static COLLECTOR: OnceLock<Arc<Collector>> = OnceLock::new();

/// Weak handle to the main app, used to stash the floating window's entity.
pub(crate) static APP_WEAK: OnceLock<WeakEntity<TokenMonitorApp>> = OnceLock::new();

/// Show, hide, or create the floating usage ball. Once the window exists, the
/// toggle is a pure Win32 show/hide; the first call opens it through GPUI.
///
/// **Creation is guarded against re-entry.** The hwnd global is only written
/// from `cx.open_window`'s constructor callback, so a second `ensure` arriving
/// before the first callback ran still sees `0` and would open a *second*
/// floating window — two stacked balls, the lower one orphaned (no usage
/// updates, no hover, nothing that ever re-renders it) and frozen with
/// whatever region it had when it was covered. The in-flight flag makes the
/// second call a no-op instead; it clears once the creation returned, at which
/// point the registered hwnd answers the alive-check.
#[cfg(target_os = "windows")]
pub fn ensure_floating_window(cx: &mut App) {
    static OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let hwnd = get_floating_hwnd();
    if hwnd != 0 && crate::platform::is_window_alive(hwnd) {
        let visible = !is_floating_visible();
        show_window(hwnd, visible);
        set_floating_visible(visible);
        persist_floating_visible(visible);
        return;
    }
    if OPENING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        // A creation is already in flight; its callback will register the
        // hwnd this call wanted to create.
        return;
    }
    let bounds = Bounds::centered(None, size(px(FLOAT_WIN), px(FLOAT_WIN)), cx);
    let handle = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            kind: WindowKind::PopUp,
            focus: false,
            show: true,
            window_background: WindowBackgroundAppearance::Transparent,
            window_decorations: None,
            ..Default::default()
        },
        |window, cx| {
            if let Ok(h) = HasWindowHandle::window_handle(&*window) {
                if let RawWindowHandle::Win32(win) = h.as_raw() {
                    let hwnd = win.hwnd.get();
                    register_floating_hwnd(hwnd);
                    set_always_on_top(hwnd, true);
                    // Drag the ball with our own Win32 subclass (not GPUI's
                    // `WindowControlArea::Drag`, which routes the move through
                    // the OS caption loop and flashes a black square). Also
                    // strips the PopUp chrome gpui leaves on: without it DWM
                    // paints a caption strip and a frame base around the ball.
                    install_ball_drag(hwnd, FLOAT_WIN);
                }
            }
            cx.new(|cx| FloatingView::new(window, cx))
        },
    );
    if let Ok(handle) = handle {
        set_floating_visible(true);
        persist_floating_visible(true);
        if let Ok(entity) = handle.entity(cx) {
            if let Some(app) = APP_WEAK.get().and_then(|w| w.upgrade()) {
                app.update(cx, |app, cx| {
                    app.floating = Some(entity.downgrade());
                    // The ball may be opened long after an agent started
                    // writing. Seed its lamp with the last observed activity
                    // so it opens red rather than waiting for the next write.
                    if let Some(at) = app.last_agent_activity {
                        app.note_floating_agent_activity(at, cx);
                    }
                });
            }
        }
    }
    OPENING.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// Native handle of the standalone credentials window. `0` means it has never
/// been opened. Kept here (rather than in the view) so both entry points —
/// the tray menu and the top-bar button — can reuse the same singleton.
#[cfg(target_os = "windows")]
static CREDENTIALS_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// GPUI handle to the credentials window, used to switch its active agent tab
/// when a one-click credit reminder targets an already-open window.
#[cfg(target_os = "windows")]
static CREDENTIALS_WINDOW: std::sync::Mutex<Option<gpui::AnyWindowHandle>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "windows")]
fn credentials_hwnd() -> isize {
    CREDENTIALS_HWND.load(Ordering::SeqCst)
}

/// Open (or focus) the standalone credentials window. Both entry points call
/// this: the tray's `凭据` item via `TrayCommand`, and the top-bar button
/// directly. Re-entry is guarded the same way as the floating ball — the hwnd
/// is only written inside `open_window`'s constructor, so two calls arriving
/// before that callback would otherwise create two windows.
pub fn ensure_credentials_window(cx: &mut App) {
    ensure_credentials_window_for(None, cx);
}

/// Open (or focus) the standalone credentials window, optionally pre-selecting
/// the agent tab for `provider`. The credit reminder's one-click buttons pass
/// `Some(provider)` so the popup opens on the affected agent instead of the
/// default TeleAgent tab; the tray entry passes `None`.
pub fn ensure_credentials_window_for(provider: Option<Provider>, cx: &mut App) {
    #[cfg(target_os = "windows")]
    {
        static OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let target = provider.and_then(super::credentials_window::ActiveAgent::from_provider);
        let hwnd = credentials_hwnd();
        if hwnd != 0 && crate::platform::is_window_alive(hwnd) {
            // Already open: bring it to the front (ShowWindow(SW_SHOW) alone
            // leaves it behind the main window) and switch to the target tab.
            crate::platform::activate_window(hwnd);
            if let Some(agent) = target {
                focus_credentials_agent(agent, cx);
            }
            return;
        }
        if OPENING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let bounds = Bounds::centered(None, size(px(480.0), px(400.0)), cx);
        let handle = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(400.0), px(420.0))),
                ..Default::default()
            },
            move |window, cx| {
                #[cfg(target_os = "windows")]
                {
                    if let Ok(h) = HasWindowHandle::window_handle(&*window) {
                        if let RawWindowHandle::Win32(win) = h.as_raw() {
                            CREDENTIALS_HWND.store(win.hwnd.get() as isize, Ordering::SeqCst);
                        }
                    }
                    *CREDENTIALS_WINDOW
                        .lock()
                        .expect("credentials window lock poisoned") =
                        Some(gpui::Window::window_handle(&*window));
                }
                let view = cx.new(|cx| {
                    super::credentials_window::CredentialsView::new_with_agent(target, window, cx)
                });
                cx.new(|cx| gpui_component::Root::new(view, window, cx).bordered(false))
            },
        );
        if handle.is_err() {
            CREDENTIALS_HWND.store(0, Ordering::SeqCst);
            *CREDENTIALS_WINDOW
                .lock()
                .expect("credentials window lock poisoned") = None;
        }
        OPENING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (provider, cx);
}

/// Switch an already-open credentials window to `agent` (the reminder reuses
/// the singleton window instead of stacking another one).
#[cfg(target_os = "windows")]
fn focus_credentials_agent(agent: super::credentials_window::ActiveAgent, cx: &mut App) {
    let handle = CREDENTIALS_WINDOW.lock().ok().and_then(|slot| *slot);
    let Some(handle) = handle else {
        return;
    };
    let _ = handle.update(cx, |root_view, window, cx| {
        let Ok(root) = root_view.downcast::<gpui_component::Root>() else {
            return;
        };
        let view = root
            .read(cx)
            .view()
            .clone()
            .downcast::<super::credentials_window::CredentialsView>()
            .ok();
        if let Some(view) = view {
            view.update(cx, |view, cx| view.select_agent(agent, window, cx));
        }
    });
}

/// Mirror the floating ball's visibility into the settings table, so the next
/// launch restores what the user last chose.
///
/// The preference was read at startup (`Collector::floating_window_visible`,
/// which must stay the default `true`) but never written back, so hiding the
/// ball from the tray did not survive a restart.
#[cfg(target_os = "windows")]
fn persist_floating_visible(visible: bool) {
    if let Some(collector) = COLLECTOR.get() {
        if let Err(err) = collector.set_floating_window_visible(visible) {
            eprintln!("TokenMonitor: save floating window visibility: {err:#}");
        }
    }
}

/// Route a drop report from the ball's Win32 drag subclass into the ball view
/// (see [`TokenMonitorApp::set_floating_docked`]).
///
/// A free function rather than a method because the tray-command loop that
/// receives the report only holds the `App`; the ball entity is reached through
/// the same `APP_WEAK` handle the tray's other commands use.
#[cfg(target_os = "windows")]
pub fn set_floating_docked(edge: Option<crate::platform::DockEdge>, cx: &mut App) {
    let Some(app) = APP_WEAK.get().and_then(|w| w.upgrade()) else {
        return;
    };
    app.update(cx, |app, cx| app.set_floating_docked(edge, cx));
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use gpui_component::{Theme, ThemeMode};

    /// The accent has to reach the **global** theme, because that is what every
    /// widget paints from — setting `self.theme_color` alone changes nothing on
    /// screen.
    ///
    /// This also pins the ordering inside `apply_theme`: `Theme::change`
    /// re-applies the registry's default theme, which rewrites `primary`, the
    /// button colours and all five chart colours, so the app's overrides are
    /// only effective while they come *after* it. Moving that call down would
    /// silently hand the whole app gpui_component's default blue.
    #[gpui::test]
    fn apply_theme_installs_the_accent_into_the_global_theme(cx: &mut TestAppContext) {
        cx.update(|cx| gpui_component::init(cx));

        for color in ThemeColor::ALL {
            cx.update(|cx| TokenMonitorApp::apply_theme(color, cx));
            cx.update(|cx| {
                let theme = Theme::global(cx);
                let accent = ui::accent_color(color);
                assert_eq!(theme.mode, ThemeMode::Dark, "the app always forces dark");
                assert_eq!(theme.primary, accent, "{color:?}");
                assert_eq!(theme.button_primary, accent, "{color:?}");
                assert_eq!(theme.ring, accent, "{color:?}");
                assert_eq!(theme.blue, accent, "{color:?}");
                assert_eq!(
                    [
                        theme.chart_1,
                        theme.chart_2,
                        theme.chart_3,
                        theme.chart_4,
                        theme.chart_5
                    ],
                    ui::accent_palette(color),
                    "{color:?}"
                );
                // The dark surface overrides have to survive too — they are what
                // lifts the panels off gpui_component's near-black default.
                assert_eq!(theme.background, ui::hsla_from_hex(0x1b1e24));
                assert_eq!(theme.secondary, ui::hsla_from_hex(0x262b33));
            });
        }
    }
}
