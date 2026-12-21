//! GPUI application shell: bootstrap, root entity, state, actions.

pub mod actions;
pub mod app;
pub mod credentials_window;
pub mod credit_check;
pub mod screen_push;
pub mod state;
pub mod trae_ingest;
pub mod update_check;
mod view_compute;
pub mod window_state;

pub use actions::Quit;
pub use app::TokenMonitorApp;
pub use state::{
    ActivePage, AppState, ChartApp, ChartMetric, ChartRange, ChartsSnapshot, ChartsState,
    ReportSnapshot, ReportState, ScanStatus, TimeTab, ViewSnapshot,
};

use std::{borrow::Cow, sync::Arc};

use async_channel::unbounded;
use gpui::{px, size, App, AppContext, SharedString, WindowBounds, WindowOptions};
use gpui_component::Root;

use crate::app::actions::ToggleFloatingWindow;

/// App asset source: gpui-component's built-in icons plus our own SVGs.
///
/// `SettingPage::icon` takes an `Icon`, which resolves its path through the
/// GPUI asset source. Our credits icon therefore has to live here rather than
/// being rendered via `Svg::data` (which only works for arbitrary elements).
struct AppAssets;

impl gpui::AssetSource for AppAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if path == "icons/credits.svg" {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../../assets/icons/credits.svg"
            ))));
        }
        gpui_component_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        let mut paths = gpui_component_assets::Assets.list(path)?;
        if path.is_empty() || path == "icons" {
            paths.push(SharedString::from("icons/credits.svg"));
        }
        Ok(paths)
    }
}

/// GPUI bootstrap: init components, open the main window, run the app.
pub fn run() -> anyhow::Result<()> {
    // Single-instance: a second launch (double-clicked shortcut, auto-start
    // entry, taskbar pin) hands off to the copy that is already running and
    // exits, so there is only ever one window and one tray icon.
    if !crate::platform::acquire_single_instance() {
        crate::platform::activate_running_instance();
        return Ok(());
    }
    let application = gpui_platform::application().with_assets(AppAssets);
    application.run(move |cx: &mut App| {
        gpui_component::init(cx);
        // The settings/search/select widgets pull their placeholder and tooltip
        // text from gpui_component's rust_i18n bundles. Default to the zh-CN
        // locale so the settings sidebar search box reads "搜索..." instead of
        // the English "Search...".
        gpui_component::set_locale("zh-CN");
        cx.on_action(|_: &Quit, cx| cx.quit());

        // Windows: wire the system-tray icon's menu to the app. The tray
        // forwards `TrayCommand`s over an async channel; here `Floating` becomes
        // the `ToggleFloatingWindow` action the app handles by showing / hiding /
        // creating the ball window, `Quit` quits the application outright, and
        // `Refresh` triggers an on-demand re-scan of every provider —
        // the ball is a second top-level window, so closing just the main one
        // would leave the process (and the ball) running. The spawned `Task` is
        // handed to the app entity so the listener survives for the app's life.
        #[cfg(target_os = "windows")]
        let tray_task;
        #[cfg(target_os = "windows")]
        {
            let (tray_tx, tray_rx) = unbounded();
            crate::platform::init_tray_commands(tray_tx.clone());
            cx.on_action(|_: &ToggleFloatingWindow, cx| {
                crate::app::app::ensure_floating_window(cx);
            });
            tray_task = cx.spawn(async move |cx| {
                while let Ok(cmd) = tray_rx.recv().await {
                    match cmd {
                        crate::platform::TrayCommand::Floating => {
                            cx.update(|app| app.dispatch_action(&ToggleFloatingWindow))
                        }
                        // Refresh: re-scan every provider from its source files
                        // and fetch the credit snapshot right now, instead of
                        // waiting for the next periodic / hourly tick. Works
                        // even when the main window is hidden — the scan runs in
                        // the app's collector thread and the result flows back
                        // through the same collector-event path that refreshes
                        // the dashboard and the floating ball. Repeated clicks
                        // are de-duped by `refresh_credits` while a fetch is in
                        // flight.
                        crate::platform::TrayCommand::Refresh => {
                            if let Some(app) =
                                crate::app::app::APP_WEAK.get().and_then(|w| w.upgrade())
                            {
                                let _ = app.update(cx, |app, cx| app.manual_refresh(cx));
                            }
                        }
                        // The ball was dropped: `Some(edge)` = it landed against
                        // a screen edge (the Win32 side has already snapped the
                        // window there), `None` = it landed free. Either way
                        // GPUI only has to morph the ball between its circle and
                        // square forms.
                        crate::platform::TrayCommand::Dock(edge) => {
                            cx.update(|app| crate::app::app::set_floating_docked(edge, app))
                        }
                        // Quit the application, not just the main window. The
                        // floating ball is a second top-level window, so GPUI's
                        // "last window closed" auto-quit never fires while it is
                        // up — the ball would stay on screen (and the process
                        // alive, with its tray icon already removed) after 退出.
                        // Open the standalone credentials window. Same target
                        // as the top-bar 凭据 button; `ensure` reuses the
                        // existing window instead of stacking a second one.
                        crate::platform::TrayCommand::Credentials => {
                            cx.update(|cx| crate::app::app::ensure_credentials_window(cx))
                        }
                        crate::platform::TrayCommand::Quit => cx.update(|app| app.quit()),
                    }
                }
            });
        }
        // GitHub release check + installer download go through this client.
        let http_client = reqwest_client::ReqwestClient::user_agent(concat!(
            "TokenMonitor/",
            env!("CARGO_PKG_VERSION")
        ))
        .expect("failed to initialize TokenMonitor HTTP client");
        cx.set_http_client(Arc::new(http_client));
        // Reopen at the size the window had when the app was last closed.
        let bounds = window_state::initial_bounds(cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // Frameless window: the native title bar / control bar is
                // removed, and the app's own top bar supplies the draggable
                // region (see `WindowControlArea::Drag` in the top bar).
                titlebar: None,
                // The comfort floor is roughly two-thirds of the originally
                // measured 836px width (scale factor 1.0). The report heatmap
                // scales its cells to the card width, so this is a comfort
                // floor, not a hard requirement. Shared with the remembered
                // window size, which is never restored below it.
                window_min_size: Some(size(
                    px(window_state::MIN_SIZE.0),
                    px(window_state::MIN_SIZE.1),
                )),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| TokenMonitorApp::new(window, cx));
                view.update(cx, |app, cx| app.maybe_check_for_updates_on_startup(cx));
                // Remember every resize so the next launch reopens at this
                // size. Writes are coalesced off the UI thread.
                view.update(cx, |app, cx| {
                    let writer = window_state::start_writer(app.collector.clone());
                    let mut watcher = window_state::SizeWatcher::new(writer);
                    cx.observe_window_bounds(window, move |_app, window, _cx| {
                        watcher.observe(window);
                    })
                    .detach();
                });
                // Windows system-tray icon: left-click shows the window,
                // right-click opens a menu (打开 / 退出), and the title-bar X
                // hides it to tray (quit via the tray menu). The window exists
                // here, so we grab its native HWND and attach the icon.
                #[cfg(target_os = "windows")]
                if let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(&*window) {
                    if let raw_window_handle::RawWindowHandle::Win32(win) = handle.as_raw() {
                        crate::platform::start_tray(win.hwnd.get());
                    }
                }
                cx.new(|cx| Root::new(view, window, cx).bordered(false))
            },
        )
        .expect("failed to open TokenMonitor window");
        // Keep the tray-command listener alive for the app's lifetime.
        #[cfg(target_os = "windows")]
        if let Some(app) = crate::app::app::APP_WEAK.get().and_then(|w| w.upgrade()) {
            app.update(cx, |app, _| app.tray_task = Some(tray_task));
        }
        // On launch, restore the floating ball if the user left it visible.
        #[cfg(target_os = "windows")]
        if crate::app::app::COLLECTOR
            .get()
            .map(|c| c.floating_window_visible())
            .unwrap_or(false)
        {
            crate::app::app::ensure_floating_window(cx);
        }
        // Keep the native titlebar dark to match the dark panels, independent
        // of the OS light/dark theme. No-op on non-Windows platforms.
        crate::platform::apply_dark_titlebar();
        cx.activate(true);
    });
    Ok(())
}
