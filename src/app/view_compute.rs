//! Pure view-snapshot computation, shared by the aggregate worker thread.
//!
//! These functions take a `rusqlite` connection (read-only) and the requested
//! time windows and produce a [`ViewSnapshot`] without touching any app state,
//! so the main UI thread is never blocked. Moved out of `app.rs` to keep the
//! root entity focused on lifecycle and event handling.

use std::collections::BTreeMap;
use std::sync::Arc;

use rusqlite::Connection;

use crate::core::aggregation::SumStats;
use crate::core::model::{Provider, TimeWindow};
use crate::storage::repository::UsageRepo;

use super::state::{ChartApp, ChartsSnapshot, ReportSnapshot, TimeTab, ViewSnapshot};

/// Compute the full [`ViewSnapshot`] for one aggregate request: the time-tab
/// summary, per-provider / per-model / per-project / per-day aggregates, the
/// latest-request map, and (optionally) the charts and report raw series.
///
/// Keeps the old partial-success semantics: a failing query sets the error but
/// does not discard the other aggregates.
pub(super) fn compute_view_snapshot(
    conn: &Connection,
    seq: u64,
    time_tab: TimeTab,
    _db_path: &std::path::Path,
    window: TimeWindow,
    charts: Option<(TimeWindow, ChartApp)>,
    report: Option<TimeWindow>,
) -> ViewSnapshot {
    let mut snap = ViewSnapshot {
        seq,
        time_tab,
        ..ViewSnapshot::default()
    };
    let repo = UsageRepo::new(conn);

    match repo.aggregate_window(&window) {
        Ok(s) => snap.summary = Some(s),
        Err(e) => snap.error = Some(format!("query failed: {e}")),
    }
    match repo.aggregate_by_provider(&window) {
        Ok(v) => snap.by_provider = v,
        Err(e) => snap.error = Some(format!("query failed: {e}")),
    }
    match repo.aggregate_by_provider_model(&window) {
        Ok(m) => snap.by_provider_model = m,
        Err(e) => snap.error = Some(format!("query failed: {e}")),
    }
    match repo.latest_by_provider() {
        Ok(m) => snap.latest_by_provider = m,
        Err(e) => snap.error = Some(format!("query failed: {e}")),
    }
    match repo.aggregate_by_project(&window) {
        Ok(v) => snap.by_project = v,
        Err(e) => snap.error = Some(format!("query failed: {e}")),
    }
    match repo.aggregate_by_day(&window) {
        Ok(v) => snap.by_day = v,
        Err(e) => snap.error = Some(format!("query failed: {e}")),
    }
    if let Some((chart_window, app)) = charts {
        snap.charts = Some(compute_chart_snapshot(&repo, chart_window, app));
    }
    if let Some(report_window) = report {
        snap.report = Some(compute_report_snapshot(conn, report_window));
    }
    snap
}

/// Compute the report page's raw daily series (last 365 East-8 calendar days),
/// reusing the headless `report::data` loader shared with the TUI frontend.
pub(super) fn compute_report_snapshot(conn: &Connection, window: TimeWindow) -> ReportSnapshot {
    let mut snap = ReportSnapshot::default();
    if let Ok(days) = crate::report::data::load_report_days(conn, &window) {
        snap.days = Arc::new(days);
    }
    snap
}

/// Compute the charts page's raw per-day series.
pub(super) fn compute_chart_snapshot(
    repo: &UsageRepo<'_>,
    window: TimeWindow,
    app: ChartApp,
) -> ChartsSnapshot {
    let mut snap = ChartsSnapshot::default();
    for &p in &Provider::ALL {
        if let Ok(series) = repo.daily_series_by_provider(p, &window) {
            snap.provider_series.push((p, series));
        }
    }
    snap.model_series = match app {
        ChartApp::All => {
            let mut merged: BTreeMap<String, Vec<(String, SumStats)>> = BTreeMap::new();
            for &p in &Provider::ALL {
                if let Ok(models) = repo.daily_series_by_provider_model(p, &window) {
                    merge_model_series(&mut merged, models);
                }
            }
            merged
        }
        ChartApp::One(provider) => repo
            .daily_series_by_provider_model(provider, &window)
            .unwrap_or_default(),
    };
    snap
}

/// Merge per-model daily series from one provider into the cross-app map,
/// summing `SumStats` for matching (model, day) keys.
fn merge_model_series(
    dst: &mut BTreeMap<String, Vec<(String, SumStats)>>,
    src: BTreeMap<String, Vec<(String, SumStats)>>,
) {
    for (model, series) in src {
        let entry = dst.entry(model).or_default();
        for (day, stats) in series {
            match entry.iter_mut().find(|(d, _)| *d == day) {
                Some((_, acc)) => acc.add(&stats),
                None => entry.push((day, stats)),
            }
        }
    }
}
