//! Data-collection pipeline: scans, watches, and schedules provider data sync.

pub mod scanner;
pub mod scheduler;
pub mod teleagent_local;
pub mod watcher;
pub mod workbuddy_cdp;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use async_channel::{unbounded, Receiver, Sender};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use rusqlite::Connection;

use crate::core::model::{Provider, ScreenOrientation, ThemeColor};
use crate::core::pricing::{Pricer, PRICING_VERSION, PRICING_VERSION_KEY};
use crate::providers::{build_sources, default_configs, ProviderSource};
use crate::storage::repository::{SettingsRepo, UsageRepo};
use crate::storage::sqlite;

use scanner::{scan_all, scan_one, ScanSummary};

/// Settings keys for the auto-update preferences.
const CHECK_UPDATES_ON_STARTUP_KEY: &str = "update.check_on_startup";
const SKIPPED_UPDATE_VERSION_KEY: &str = "update.skipped_version";

/// Settings key holding the periodic rescan interval, in seconds.
const SCAN_INTERVAL_KEY: &str = "scan.interval_seconds";

/// Settings key holding the app accent theme color (a `ThemeColor` key).
const THEME_COLOR_KEY: &str = "theme.color";

/// Settings key for whether the floating usage ball is shown on launch.
const FLOATING_WINDOW_KEY: &str = "floating.window.visible";

/// Settings key for whether the Turing 3.5" screen push is enabled on scans.
const SCREEN_PUSH_KEY: &str = "screen.push.enabled";

/// Settings key for the last observed agent activity, as Unix epoch millis.
/// The floating ball judges busy/idle from an in-process `Instant`; the small
/// screen process is separate and instead reads this persisted stamp on each
/// DB load, so an agent that stops writing falls back to green without any
/// cross-process timer. Shared 60s deadline lives on both consumers.
const AGENT_ACTIVITY_KEY: &str = "agent.last_activity";

/// Settings key for the small screen's orientation (a `ScreenOrientation` key).
const SCREEN_ORIENTATION_KEY: &str = "screen.orientation";

/// Settings key for whether the small screen picture is turned 180°.
const SCREEN_FLIP_KEY: &str = "screen.flip180";

/// Settings keys for the TeleAgent credit-balance credentials.
///
/// The token is wrapped with DPAPI before storage (base64 of `TM1` || DPAPI
/// blob, see `teleagent_local::dpapi_protect`); values written by older builds
/// without the marker still read back as plaintext. The userid is not a secret
/// and stays plaintext.
const TELEAGENT_TOKEN_KEY: &str = "credits.teleagent.token";
const TELEAGENT_USERID_KEY: &str = "credits.teleagent.userid";

/// Settings key for the WorkBuddy web-session cookie. Stored as plain text by
/// the same explicit local-only decision as the TeleAgent token; the cookie is
/// sent only to `www.workbuddy.cn` from this machine.
const WORKBUDDY_COOKIE_KEY: &str = "credits.workbuddy.cookie";

/// Settings key for the Trae CN web-session cookie. Same local-plaintext
/// decision; the cookie is sent only to `api.trae.cn` from this machine.
const TRAE_COOKIE_KEY: &str = "credits.trae.cookie";

/// Settings key + current value for the CodeBuddy fingerprint scheme. Bumping
/// the value triggers a one-time rebuild of CodeBuddy rows so they land with the
/// stable, request-id-based dedup keys instead of the old line-number keys.
const CODEBUDDY_FINGERPRINT_VERSION_KEY: &str = "codebuddy.fingerprint.version";
const CODEBUDDY_FINGERPRINT_VERSION: &str = "2";

/// Settings key + current value for the QwenWork data-source scheme. Bumping
/// the value triggers a one-time rebuild of QwenWork rows: the old adapter
/// estimated tokens from `agents.db` visible text (0 input/cache, heavily
/// undercounted, and turns locked at 0 while streaming); the new adapter reads
/// real per-call usage from the harness `qwenwork.db`.
const QWENWORK_SOURCE_VERSION_KEY: &str = "qwenwork.source.version";
const QWENWORK_SOURCE_VERSION: &str = "2";

/// Default periodic rescan interval (5 minutes).
pub const DEFAULT_SCAN_INTERVAL_SECS: u64 = 300;

/// Events the collector emits to the app.
#[derive(Debug, Clone)]
pub enum CollectorEvent {
    ScanStarted {
        provider: Provider,
    },
    ScanCompleted {
        summary: ScanSummary,
    },
    ScanFailed {
        provider: Provider,
        error: String,
    },
    /// A usage data-file write: lights the lamp and requests a scan.
    Watch(watcher::WatchEvent),
    /// An activity-only write (e.g. Trae's encrypted DB): lights the lamp but
    /// never requests a scan — these files are not usage data.
    Activity(watcher::WatchEvent),
}

/// Owns the SQLite connection and the provider sources; coordinates scans.
pub struct Collector {
    db_path: PathBuf,
    db: Arc<Mutex<Connection>>,
    /// Read-only connection for settings getters. WAL lets readers proceed
    /// while a scan holds the write lock, so these getters never block the
    /// collector's writers (or each other).
    read_db: Arc<Mutex<Connection>>,
    tx: Sender<CollectorEvent>,
    rx: Receiver<CollectorEvent>,
    sources: RwLock<Arc<Vec<Box<dyn ProviderSource>>>>,
    /// Guards against concurrent scans piling up: the scheduler and the file
    /// watcher can both trigger a scan, and running them back-to-back wastes
    /// work. While a scan is in flight, later triggers are skipped and instead
    /// record a pending rescan (see `rescan`).
    scanning: Arc<AtomicBool>,
    /// A trigger arrived while a scan held `scanning`; the holder checks this
    /// between passes and runs once more instead of letting the write wait for
    /// the scheduler's next tick.
    rescan: Arc<AtomicBool>,
}

/// Holds the "a scan is in flight" slot for the lifetime of one scan (or one
/// background scan thread). Releasing on drop covers early returns, errors,
/// panics and a failed thread spawn — a manual `store(false)` at the end of a
/// closure would leak the slot and silently disable every later scan.
struct ScanGuard(Arc<AtomicBool>);

impl ScanGuard {
    /// Claim the slot; `None` means another scan already holds it.
    fn acquire(slot: &Arc<AtomicBool>) -> Option<Self> {
        slot.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ScanGuard(slot.clone()))
    }
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Collector {
    pub fn open(db_path: &Path) -> Result<Self> {
        crate::storage::migrate_legacy_db(db_path);
        let conn = sqlite::open(db_path)?;
        // One-time backfill: adapters leave `cost_micros` unset until the scan
        // pipeline stamps it, so rows written before this feature are all 0.
        // Re-cost everything whenever the embedded pricing data version bumps.
        {
            let settings = SettingsRepo::new(&conn);
            if settings.get(PRICING_VERSION_KEY)? != Some(PRICING_VERSION.to_string()) {
                let updated = UsageRepo::new(&conn).recompute_all_costs(Pricer::global())?;
                settings.set(PRICING_VERSION_KEY, PRICING_VERSION)?;
                eprintln!(
                    "TokenMonitor: backfilled cost for {updated} usage rows (pricing v{PRICING_VERSION})"
                );
            }
        }
        // CodeBuddy fingerprint migration: the dedup key moved from a line index
        // to the provider's stable request id, so stale rows must be rebuilt.
        {
            let settings = SettingsRepo::new(&conn);
            if settings.get(CODEBUDDY_FINGERPRINT_VERSION_KEY)?
                != Some(CODEBUDDY_FINGERPRINT_VERSION.to_string())
            {
                let deleted = UsageRepo::new(&conn).delete_by_provider(Provider::Codebuddy)?;
                // Drop the source fingerprint + per-file state so the next scan
                // re-reads and re-inserts with the new dedup keys.
                settings.remove(&format!("scan.fingerprint.{}", Provider::Codebuddy.id()))?;
                settings.remove(&format!("scan.files.{}", Provider::Codebuddy.id()))?;
                settings.set(
                    CODEBUDDY_FINGERPRINT_VERSION_KEY,
                    CODEBUDDY_FINGERPRINT_VERSION,
                )?;
                eprintln!(
                    "TokenMonitor: rebuilt {deleted} CodeBuddy rows (fingerprint v{CODEBUDDY_FINGERPRINT_VERSION})"
                );
            }
        }
        // QwenWork source migration: drop rows produced by the old text-estimate
        // adapter (agents.db) so the next scan rebuilds them from the harness
        // store's real token counts. Clear the source fingerprint too, or the
        // unchanged-store fast path would skip the rescan.
        {
            let settings = SettingsRepo::new(&conn);
            if settings.get(QWENWORK_SOURCE_VERSION_KEY)?
                != Some(QWENWORK_SOURCE_VERSION.to_string())
            {
                let deleted = UsageRepo::new(&conn).delete_by_provider(Provider::QwenWork)?;
                settings.remove(&format!("scan.fingerprint.{}", Provider::QwenWork.id()))?;
                settings.remove(&format!("scan.files.{}", Provider::QwenWork.id()))?;
                settings.set(QWENWORK_SOURCE_VERSION_KEY, QWENWORK_SOURCE_VERSION)?;
                eprintln!(
                    "TokenMonitor: rebuilt {deleted} QwenWork rows (source v{QWENWORK_SOURCE_VERSION})"
                );
            }
        }
        let (tx, rx) = unbounded();
        let sources = Arc::new(build_sources(&default_configs()));
        // Open a dedicated read-only connection for settings getters so they
        // never contend with the collector's writers for the DB lock.
        let read_db = sqlite::open_read(db_path)?;
        Ok(Collector {
            db_path: db_path.to_path_buf(),
            db: Arc::new(Mutex::new(conn)),
            read_db: Arc::new(Mutex::new(read_db)),
            tx,
            rx,
            sources: RwLock::new(sources),
            scanning: Arc::new(AtomicBool::new(false)),
            rescan: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Synchronous full scan (blocking); returns per-provider summaries.
    ///
    /// Skipped when a scan is already in flight: the scheduler and the file
    /// watcher can both trigger one, and running them back-to-back piles up
    /// work on the DB lock. Returns an empty summary so the caller can tell
    /// the scan was suppressed rather than failed; a suppressed call leaves a
    /// rescan request that the in-flight scan honours before it finishes.
    pub fn run_scan(&self) -> Result<Vec<ScanSummary>> {
        let Some(_guard) = ScanGuard::acquire(&self.scanning) else {
            self.rescan.store(true, Ordering::Release);
            return Ok(Vec::new());
        };
        let conn = self.db.lock().expect("db lock poisoned");
        let sources = self.sources.read().expect("sources lock poisoned").clone();
        let mut summaries = Vec::new();
        loop {
            // Clear before scanning so a trigger that lands mid-pass survives
            // and gets its own round below.
            self.rescan.store(false, Ordering::Release);
            summaries.extend(scan_all(&conn, &sources)?);
            if !self.rescan.load(Ordering::Acquire) {
                break;
            }
        }
        Ok(summaries)
    }

    /// Kick off a scan on a background thread; results arrive as events.
    ///
    /// Skipped when a scan is already in flight (see [`run_scan`]); the call
    /// records a rescan request so the in-flight scan runs another pass when
    /// it finishes, instead of waiting for the scheduler's next tick.
    pub fn scan_async(&self) -> Result<()> {
        let Some(guard) = ScanGuard::acquire(&self.scanning) else {
            self.rescan.store(true, Ordering::Release);
            return Ok(());
        };
        let db = self.db.clone();
        let sources = self.sources.read().expect("sources lock poisoned").clone();
        let tx = self.tx.clone();
        let rescan = self.rescan.clone();
        std::thread::Builder::new()
            .name("tokenmonitor-scan".into())
            .spawn(move || {
                // Moving the guard into the thread means a failed spawn (closure
                // dropped) or a panic mid-scan still releases the slot.
                let _guard = guard;
                loop {
                    rescan.store(false, Ordering::Release);
                    for source in sources.iter() {
                        let provider = source.provider();
                        let _ = tx.send_blocking(CollectorEvent::ScanStarted { provider });
                        let result = {
                            let conn = db.lock().expect("db lock poisoned");
                            scan_one(&conn, source.as_ref())
                        };
                        match result {
                            Ok(summary) => {
                                let _ = tx.send_blocking(CollectorEvent::ScanCompleted { summary });
                            }
                            Err(e) => {
                                let _ = tx.send_blocking(CollectorEvent::ScanFailed {
                                    provider,
                                    error: e.to_string(),
                                });
                            }
                        }
                    }
                    if !rescan.load(Ordering::Acquire) {
                        break;
                    }
                }
            })?;
        Ok(())
    }

    pub fn events(&self) -> Receiver<CollectorEvent> {
        self.rx.clone()
    }

    /// Data roots reported by every provider, for the file watcher. Provider
    /// errors are ignored here — a provider with no data directory simply has
    /// nothing to watch.
    pub fn watch_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        for source in self.sources().iter() {
            if let Ok(paths) = source.data_dirs() {
                for path in paths {
                    if !roots.contains(&path) {
                        roots.push(path);
                    }
                }
            }
        }
        roots
    }

    /// Start watching every provider data root for writes. Changes arrive on
    /// the collector's event channel as [`CollectorEvent::Watch`]. The caller
    /// must keep the returned guard alive; dropping it stops watching.
    pub fn start_watcher(&self) -> Result<watcher::FileWatcher> {
        Ok(watcher::FileWatcher::spawn(
            &self.watch_roots(),
            self.tx.clone(),
        )?)
    }

    /// Activity-only roots reported by every provider (see
    /// [`ProviderSource::activity_dirs`]): writes there prove an agent is
    /// running without being usage data. Roots already covered by
    /// [`watch_roots`](Self::watch_roots) are dropped so a write is never
    /// reported twice.
    pub fn activity_watch_roots(&self) -> Vec<PathBuf> {
        let usage = self.watch_roots();
        let mut roots: Vec<PathBuf> = Vec::new();
        for source in self.sources().iter() {
            for path in source.activity_dirs() {
                if !usage.contains(&path) && !roots.contains(&path) {
                    roots.push(path);
                }
            }
        }
        roots
    }

    /// Start watching the activity-only roots. Writes arrive as
    /// [`CollectorEvent::Activity`] — the lamp turns red but no scan runs.
    /// The caller must keep the returned guard alive.
    pub fn start_activity_watcher(&self) -> Result<watcher::FileWatcher> {
        Ok(watcher::FileWatcher::spawn_activity(
            &self.activity_watch_roots(),
            self.tx.clone(),
        )?)
    }

    pub fn db(&self) -> Arc<Mutex<Connection>> {
        self.db.clone()
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn sources(&self) -> Arc<Vec<Box<dyn ProviderSource>>> {
        self.sources.read().expect("sources lock poisoned").clone()
    }

    /// Whether to check for updates on startup (defaults to `true`).
    pub fn check_updates_on_startup(&self) -> bool {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(CHECK_UPDATES_ON_STARTUP_KEY)
            .ok()
            .flatten()
            .map(|value| value == "true")
            .unwrap_or(true)
    }

    pub fn set_check_updates_on_startup(&self, enabled: bool) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(
            CHECK_UPDATES_ON_STARTUP_KEY,
            if enabled { "true" } else { "false" },
        )
    }

    /// The periodic rescan interval in seconds (defaults to 5 minutes).
    pub fn scan_interval_seconds(&self) -> u64 {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(SCAN_INTERVAL_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(DEFAULT_SCAN_INTERVAL_SECS)
    }

    pub fn set_scan_interval_seconds(&self, secs: u64) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(SCAN_INTERVAL_KEY, &secs.to_string())
    }

    /// The app accent theme color (defaults to ocean blue).
    pub fn theme_color(&self) -> ThemeColor {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(THEME_COLOR_KEY)
            .ok()
            .flatten()
            .map(|value| ThemeColor::from_key(&value))
            .unwrap_or_default()
    }

    pub fn set_theme_color(&self, color: ThemeColor) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(THEME_COLOR_KEY, color.key())
    }

    /// Stamp "an agent just wrote usage data" as Unix epoch millis.
    ///
    /// The small-screen pusher is a separate process; it reads this key on each
    /// `load_from_db` and judges busy/idle from a 60 s deadline, so no timer or
    /// cross-process channel beyond the refresh trigger is needed. `now` is
    /// passed in by the caller (which already grabbed an `Instant`) to keep the
    /// wall-clock stamp and the ball's in-process stamp from one moment.
    pub fn note_agent_activity(&self) -> Result<()> {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(AGENT_ACTIVITY_KEY, &millis.to_string())
    }

    /// Whether the floating usage ball should be shown (defaults to `true`).
    pub fn floating_window_visible(&self) -> bool {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(FLOATING_WINDOW_KEY)
            .ok()
            .flatten()
            .map(|value| value == "true")
            .unwrap_or(true)
    }

    pub fn set_floating_window_visible(&self, visible: bool) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(FLOATING_WINDOW_KEY, if visible { "true" } else { "false" })
    }

    /// Whether pushing token usage to the Turing 3.5" screen after each scan is
    /// enabled (defaults to `false` — the screen is optional hardware).
    pub fn screen_push_enabled(&self) -> bool {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(SCREEN_PUSH_KEY)
            .ok()
            .flatten()
            .map(|value| value == "true")
            .unwrap_or(false)
    }

    pub fn set_screen_push_enabled(&self, enabled: bool) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(SCREEN_PUSH_KEY, if enabled { "true" } else { "false" })
    }

    /// How the Turing 3.5" screen is mounted (defaults to landscape, which is
    /// both the pusher's own default and the layout the screen was tuned for).
    pub fn screen_orientation(&self) -> ScreenOrientation {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(SCREEN_ORIENTATION_KEY)
            .ok()
            .flatten()
            .map(|value| ScreenOrientation::from_key(&value))
            .unwrap_or_default()
    }

    pub fn set_screen_orientation(&self, orientation: ScreenOrientation) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(SCREEN_ORIENTATION_KEY, orientation.key())
    }

    /// Whether the small screen picture is turned 180° (defaults to off).
    pub fn screen_flip(&self) -> bool {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(SCREEN_FLIP_KEY)
            .ok()
            .flatten()
            .map(|value| value == "true")
            .unwrap_or(false)
    }

    pub fn set_screen_flip(&self, flip: bool) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set(SCREEN_FLIP_KEY, if flip { "true" } else { "false" })
    }

    /// Persist the desktop window size (logical px) so the next launch can
    /// reopen at it. Written from the window-size writer thread.
    pub fn set_window_size(&self, width: f32, height: f32) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        SettingsRepo::new(&conn).set_window_size(width, height)
    }

    /// The update version the user last chose to skip, if any.
    pub fn skipped_update_version(&self) -> Option<String> {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(SKIPPED_UPDATE_VERSION_KEY)
            .ok()
            .flatten()
    }

    pub fn set_skipped_update_version(&self, version: Option<&str>) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        let repo = SettingsRepo::new(&conn);
        match version {
            Some(version) => repo.set(SKIPPED_UPDATE_VERSION_KEY, version),
            None => repo.remove(SKIPPED_UPDATE_VERSION_KEY),
        }
    }

    /// TeleAgent credentials (x-token + numeric userid) as last entered by the
    /// user. Empty strings mean "not configured". The token is unwrapped from
    /// its DPAPI-encrypted form; values written before encryption (no `TM1`
    /// marker) read back as plaintext for backward compatibility.
    pub fn teleagent_credentials(&self) -> (String, String) {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        let repo = SettingsRepo::new(&conn);
        let token = repo
            .get(TELEAGENT_TOKEN_KEY)
            .ok()
            .flatten()
            .unwrap_or_default();
        let token = unwrap_stored_token(&token);
        let userid = repo
            .get(TELEAGENT_USERID_KEY)
            .ok()
            .flatten()
            .unwrap_or_default();
        (token, userid)
    }

    /// Persist TeleAgent credentials. Empty strings clear the stored values.
    /// The token is wrapped with DPAPI when available, falling back to
    /// plaintext storage on platforms without it.
    pub fn set_teleagent_credentials(&self, token: &str, userid: &str) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        let repo = SettingsRepo::new(&conn);
        if token.trim().is_empty() {
            repo.remove(TELEAGENT_TOKEN_KEY)?;
        } else {
            let trimmed = token.trim();
            match teleagent_local::dpapi_protect(trimmed.as_bytes()) {
                Some(blob) => repo.set(TELEAGENT_TOKEN_KEY, &B64.encode(blob))?,
                // DPAPI unavailable (non-Windows or failure): store plaintext so
                // the credential still works, but say so instead of hiding the
                // downgrade.
                None => {
                    eprintln!(
                        "TokenMonitor: DPAPI unavailable; storing TeleAgent token as plaintext"
                    );
                    repo.set(TELEAGENT_TOKEN_KEY, trimmed)?;
                }
            }
        }
        if userid.trim().is_empty() {
            repo.remove(TELEAGENT_USERID_KEY)?;
        } else {
            repo.set(TELEAGENT_USERID_KEY, userid.trim())?;
        }
        Ok(())
    }

    /// Return the locally stored WorkBuddy cookie (empty when not configured).
    pub fn workbuddy_cookie(&self) -> String {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(WORKBUDDY_COOKIE_KEY)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Persist the WorkBuddy cookie. An empty value clears the stored key.
    pub fn set_workbuddy_cookie(&self, cookie: &str) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        let repo = SettingsRepo::new(&conn);
        let value = cookie.trim();
        if value.is_empty() {
            repo.remove(WORKBUDDY_COOKIE_KEY)?;
        } else {
            repo.set(WORKBUDDY_COOKIE_KEY, value)?;
        }
        Ok(())
    }

    /// Return the locally stored Trae CN cookie (empty when not configured).
    pub fn trae_cookie(&self) -> String {
        let conn = self.read_db.lock().expect("read db lock poisoned");
        SettingsRepo::new(&conn)
            .get(TRAE_COOKIE_KEY)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Persist the Trae CN cookie. An empty value clears the stored key.
    pub fn set_trae_cookie(&self, cookie: &str) -> Result<()> {
        let conn = self.db.lock().expect("db lock poisoned");
        let repo = SettingsRepo::new(&conn);
        let value = cookie.trim();
        if value.is_empty() {
            repo.remove(TRAE_COOKIE_KEY)?;
        } else {
            repo.set(TRAE_COOKIE_KEY, value)?;
        }
        Ok(())
    }
}

/// Unwrap a stored TeleAgent token. Encrypted values are stored as
/// base64(`TM1` || DPAPI-blob); those are decoded and DPAPI-unwrapped. A
/// `TM1`-prefixed value that fails to unwrap (other Windows user, copied
/// profile, corrupt) yields an empty token (treated as "not configured")
/// instead of leaking ciphertext as if it were the token. Values without the
/// marker are legacy plaintext and returned unchanged.
fn unwrap_stored_token(stored: &str) -> String {
    if stored.is_empty() {
        return String::new();
    }
    if let Ok(bytes) = B64.decode(stored) {
        match teleagent_local::unwrap_stored_blob(&bytes) {
            teleagent_local::StoredToken::Decrypted(plain) => {
                return String::from_utf8_lossy(&plain).into_owned();
            }
            teleagent_local::StoredToken::Unreadable => {
                eprintln!(
                    "TokenMonitor: stored TeleAgent token could not be decrypted (DPAPI); treating it as not configured"
                );
                return String::new();
            }
            teleagent_local::StoredToken::Plaintext => {}
        }
    }
    stored.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collector() -> Collector {
        let dir = tempfile::tempdir().unwrap();
        // Keep the tempdir alive for the test's lifetime by leaking it; the
        // Collector opens its DB inside it and must outlive the directory path.
        let path = dir.keep();
        Collector::open(&path.join("test.db")).unwrap()
    }

    #[test]
    fn teleagent_credentials_round_trip_and_clear() {
        let c = collector();
        assert_eq!(c.teleagent_credentials(), ("".into(), "".into()));

        c.set_teleagent_credentials("  token-value  ", "  12345  ")
            .unwrap();
        assert_eq!(
            c.teleagent_credentials(),
            ("token-value".into(), "12345".into())
        );

        // Empty values remove the keys rather than storing blank strings.
        c.set_teleagent_credentials("", "").unwrap();
        assert_eq!(c.teleagent_credentials(), ("".into(), "".into()));
    }

    #[test]
    fn workbuddy_cookie_round_trip_and_clear() {
        let c = collector();
        assert_eq!(c.workbuddy_cookie(), "");

        c.set_workbuddy_cookie("  session=abc; other=1  ").unwrap();
        assert_eq!(c.workbuddy_cookie(), "session=abc; other=1");

        c.set_workbuddy_cookie("").unwrap();
        assert_eq!(c.workbuddy_cookie(), "");
    }

    #[test]
    fn trae_cookie_round_trip_and_clear() {
        let c = collector();
        assert_eq!(c.trae_cookie(), "");

        c.set_trae_cookie("  session=abc; other=1  ").unwrap();
        assert_eq!(c.trae_cookie(), "session=abc; other=1");

        c.set_trae_cookie("").unwrap();
        assert_eq!(c.trae_cookie(), "");
    }

    fn raw_setting(c: &Collector, key: &str) -> Option<String> {
        let conn = c.db();
        let conn = conn.lock().unwrap();
        SettingsRepo::new(&conn).get(key).unwrap()
    }

    fn raw_set(c: &Collector, key: &str, value: &str) {
        let conn = c.db();
        let conn = conn.lock().unwrap();
        SettingsRepo::new(&conn).set(key, value).unwrap();
    }

    /// The token must not land in settings as the raw secret on Windows: it is
    /// stored as base64(`TM1` || DPAPI blob).
    #[test]
    fn teleagent_token_is_not_stored_in_plaintext() {
        let c = collector();
        c.set_teleagent_credentials("token-value", "12345").unwrap();
        let stored = raw_setting(&c, TELEAGENT_TOKEN_KEY).unwrap();
        #[cfg(windows)]
        {
            assert_ne!(stored, "token-value");
            let blob = B64.decode(&stored).unwrap();
            assert!(blob.starts_with(b"TM1"));
        }
        #[cfg(not(windows))]
        assert_eq!(stored, "token-value");
    }

    /// A token written by a build before DPAPI encryption still reads back.
    #[test]
    fn legacy_plaintext_token_still_reads_back() {
        let c = collector();
        raw_set(&c, TELEAGENT_TOKEN_KEY, "legacy-token");
        assert_eq!(
            c.teleagent_credentials(),
            ("legacy-token".into(), "".into())
        );
    }

    /// Ciphertext that cannot be unwrapped (other Windows user / corrupt) must
    /// read as "not configured", never surface as if it were the token.
    #[test]
    fn unreadable_ciphertext_reads_as_not_configured() {
        let c = collector();
        let stored = B64.encode(b"TM1not-a-real-dpapi-blob");
        raw_set(&c, TELEAGENT_TOKEN_KEY, &stored);
        assert_eq!(c.teleagent_credentials(), ("".into(), "".into()));
    }

    /// The in-flight slot is exclusive: a trigger arriving mid-scan is skipped
    /// and recorded as a pending rescan without stealing the slot, and the
    /// guard releases the slot when dropped.
    #[test]
    fn scan_slot_is_exclusive_and_released_by_its_guard() {
        let c = collector();

        c.scanning.store(true, Ordering::Release);
        assert!(c.run_scan().unwrap().is_empty());
        assert!(c.scanning.load(Ordering::Acquire));
        assert!(c.rescan.load(Ordering::Acquire));
        assert!(c.scan_async().is_ok());
        c.scanning.store(false, Ordering::Release);
        c.rescan.store(false, Ordering::Release);

        let guard = ScanGuard::acquire(&c.scanning).expect("slot is free");
        assert!(c.scanning.load(Ordering::Acquire));
        assert!(ScanGuard::acquire(&c.scanning).is_none());
        drop(guard);
        assert!(!c.scanning.load(Ordering::Acquire));
    }
}
