//! QwenWork (千问办公 CN) data source: reads the OpenCode-compatible harness
//! store at
//! `~/.qwenworkcn/.harness/<harness>/qwenwork/qwenwork.db`
//! (currently `flash-cli`), the same SQLite schema OpenCode uses.
//!
//! Why this store and not `%APPDATA%\QwenWorkCN\data\agents.db`:
//! QwenWork's desktop UI store only keeps the final visible text of each user
//! turn, so token counts are absent there (the encrypted `agent_trajectory_log`
//! only carries references, not usage). All real model calls go through its
//! bundled OpenCode harness, whose `message` table records the provider's
//! reported usage for every assistant call: `data.tokens` with
//! `input` / `output` / `reasoning` / `cache.{read,write}`. One user turn can
//! be dozens of tool-loop API calls, so this adapter emits one `UsageRecord`
//! per completed assistant message, matching the per-request granularity of
//! the Claude/Codex adapters.
//!
//! Only messages with `time.completed` set and a non-zero token sum are
//! emitted: streaming placeholders (`time.completed` absent) and zero-token
//! rows would otherwise be inserted first and locked by the dedup key.
//! Reasoning tokens are folded into `input_tokens`, the same convention the
//! OpenCode adapter uses, so `total_tokens()` matches the store's own totals.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use crate::core::model::{Provider, Usage};
use crate::core::usage::UsageRecord;

use super::source::{
    fingerprint, ProviderConfig, ProviderError, ProviderSource, ScanOutput, ScanRoot,
};

/// SQLite store file name inside each harness data root.
const DB_FILE: &str = "qwenwork.db";
/// Subdirectory of `~/.qwenworkcn/.harness/<harness>/` holding the store.
const HARNESS_SUBDIR: &str = "qwenwork";

/// Environment variable override for the QwenWork harness store path (either
/// the store file itself or the directory containing `qwenwork.db`).
const QWENWORK_DB_OVERRIDE: &str = "TOKEN_MONITOR_QWENWORK_DB_PATH";

/// Minimal view of a `message` row's `data` JSON. Only the fields aggregated
/// here are named; everything else (tool payloads, system prompts) is skipped
/// by serde without being allocated.
#[derive(Deserialize)]
struct MessageData {
    role: Option<String>,
    path: Option<PathData>,
    tokens: Option<Tokens>,
    #[serde(rename = "modelID")]
    model_id: Option<String>,
    time: Option<TimeData>,
}

#[derive(Deserialize)]
struct PathData {
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct Tokens {
    input: Option<i64>,
    output: Option<i64>,
    /// Reasoning tokens reported separately from input; folded into input to
    /// match the OpenCode adapter and keep `total_tokens()` aligned with the
    /// store's own totals.
    reasoning: Option<i64>,
    cache: Option<Cache>,
}

#[derive(Deserialize)]
struct Cache {
    read: Option<i64>,
    write: Option<i64>,
}

#[derive(Deserialize)]
struct TimeData {
    created: Option<i64>,
    /// Present only once the assistant message finished; absent while streaming.
    completed: Option<i64>,
}

pub struct QwenWorkSource {
    config: ProviderConfig,
    /// Discovered harness roots, computed lazily on the first scan so filesystem
    /// probing never blocks UI startup.
    roots: OnceLock<Vec<ScanRoot>>,
}

impl QwenWorkSource {
    pub fn new(config: ProviderConfig) -> Self {
        QwenWorkSource {
            config,
            roots: OnceLock::new(),
        }
    }

    fn roots(&self) -> &[ScanRoot] {
        self.roots.get_or_init(|| resolve_roots(&self.config))
    }

    fn existing_roots(&self) -> Vec<ScanRoot> {
        self.roots()
            .iter()
            .filter(|r| r.dir.join(DB_FILE).is_file())
            .cloned()
            .collect()
    }

    /// Open the store without writing to it. Prefers a genuinely read-only
    /// connection so TokenMonitor never contends with QwenWork's live database;
    /// when that fails (e.g. a WAL file whose `-shm` is missing, which
    /// read-only SQLite refuses), falls back to a `query_only` connection.
    fn open_db(path: &Path) -> Result<Connection, String> {
        let conn = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(c) => c,
            Err(_) => {
                let c = Connection::open(path).map_err(|e| format!("open {:?}: {e}", path))?;
                c.pragma_update(None, "query_only", "ON")
                    .map_err(|e| format!("query_only {:?}: {e}", path))?;
                c
            }
        };
        conn.busy_timeout(Duration::from_secs(2))
            .map_err(|e| format!("busy_timeout {:?}: {e}", path))?;
        Ok(conn)
    }

    /// Stream one record per completed assistant message with a non-zero token
    /// count.
    fn scan_db(conn: &Connection, emit: &mut dyn FnMut(UsageRecord)) -> Result<(), String> {
        let mut stmt = conn
            .prepare("SELECT id, session_id, time_created, data FROM message ORDER BY id")
            .map_err(|e| format!("prepare message query: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| format!("query message: {e}"))?;
        for row in rows {
            let (id, session_id, created_ms, data) = row.map_err(|e| format!("row: {e}"))?;
            if let Some(r) = Self::record_from_message(&id, &session_id, created_ms, &data) {
                emit(r);
            }
        }
        Ok(())
    }

    fn record_from_message(
        id: &str,
        session_id: &str,
        created_ms: i64,
        data: &str,
    ) -> Option<UsageRecord> {
        let d: MessageData = serde_json::from_str(data).ok()?;
        if d.role.as_deref() != Some("assistant") {
            return None;
        }
        // Streaming placeholders have no `completed`; they may already carry
        // partial tokens, which would otherwise be locked in by the dedup key.
        if d.time.as_ref().and_then(|t| t.completed).is_none() {
            return None;
        }
        let tokens = d.tokens?;
        let cache = tokens.cache.as_ref();
        let input = tokens.input.unwrap_or(0).max(0) + tokens.reasoning.unwrap_or(0).max(0);
        let output = tokens.output.unwrap_or(0).max(0);
        let cache_read = cache.and_then(|c| c.read).unwrap_or(0).max(0);
        let cache_write = cache.and_then(|c| c.write).unwrap_or(0).max(0);
        if input + output + cache_read + cache_write == 0 {
            return None;
        }

        let started_at = d
            .time
            .and_then(|t| t.created)
            .or(Some(created_ms))
            .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
            .unwrap_or_else(Utc::now);
        let project = d
            .path
            .and_then(|p| p.cwd)
            .and_then(|cwd| {
                Path::new(&cwd)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "qwenwork".to_string());
        let model = d.model_id.unwrap_or_default();

        Some(UsageRecord::new(
            Provider::QwenWork,
            project,
            session_id.to_string(),
            Usage {
                model,
                started_at,
                input_tokens: input as u64,
                output_tokens: output as u64,
                cache_read_tokens: cache_read as u64,
                cache_write_tokens: cache_write as u64,
                cost_micros: 0, // pricing applied in a later pipeline stage
            },
            data.len() as u64,
            format!("{DB_FILE}:{id}"),
        ))
    }

    /// Change-detection stats over one root's store file plus its WAL sidecars.
    fn store_stats(root: &ScanRoot) -> (u64, i64, u64) {
        let db = root.dir.join(DB_FILE);
        let mut found = 0u64;
        let mut max_mtime = 0i64;
        let mut total_bytes = 0u64;
        for f in [
            db.clone(),
            db.with_extension("db-wal"),
            db.with_extension("db-shm"),
        ] {
            let Ok(meta) = std::fs::metadata(&f) else {
                continue;
            };
            found += 1;
            total_bytes += meta.len();
            if let Ok(modified) = meta.modified() {
                if let Ok(unix) = modified.duration_since(std::time::UNIX_EPOCH) {
                    max_mtime = max_mtime.max(unix.as_secs() as i64);
                }
            }
        }
        (found, max_mtime, total_bytes)
    }
}

/// Turn an override path (store file or containing directory) into a scan root.
fn root_from_override(path: PathBuf) -> ScanRoot {
    let dir = if path.is_dir() {
        path
    } else if path.is_file() {
        path.parent().map(Path::to_path_buf).unwrap_or(path)
    } else if path.extension().is_some() {
        // Non-existent file path: treat it as the store file itself.
        path.parent().map(Path::to_path_buf).unwrap_or(path)
    } else {
        path
    };
    ScanRoot { dir, label: None }
}

/// Discover `~/.qwenworkcn/.harness/<harness>/qwenwork/qwenwork.db` stores.
fn discover_roots() -> Vec<ScanRoot> {
    let Ok(home) = crate::platform::home_dir() else {
        return Vec::new();
    };
    let harness = home.join(".qwenworkcn").join(".harness");
    let Ok(entries) = std::fs::read_dir(&harness) else {
        return Vec::new();
    };
    let mut roots: Vec<ScanRoot> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path().join(HARNESS_SUBDIR))
        .filter(|dir| dir.join(DB_FILE).is_file())
        .map(|dir| ScanRoot { dir, label: None })
        .collect();
    roots.sort_by(|a, b| a.dir.cmp(&b.dir));
    roots
}

fn resolve_roots(config: &ProviderConfig) -> Vec<ScanRoot> {
    if let Ok(p) = std::env::var(QWENWORK_DB_OVERRIDE) {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return vec![root_from_override(PathBuf::from(trimmed))];
        }
    }
    if let Some(dir) = &config.data_dir_override {
        return vec![root_from_override(dir.clone())];
    }
    discover_roots()
}

impl ProviderSource for QwenWorkSource {
    fn provider(&self) -> Provider {
        Provider::QwenWork
    }

    fn data_dirs(&self) -> Result<Vec<PathBuf>, ProviderError> {
        let dirs: Vec<PathBuf> = self.existing_roots().into_iter().map(|r| r.dir).collect();
        if dirs.is_empty() {
            Err(ProviderError::DataDirNotFound(Provider::QwenWork))
        } else {
            Ok(dirs)
        }
    }

    fn scan(&self, emit: &mut dyn FnMut(UsageRecord)) -> Result<ScanOutput, ProviderError> {
        let roots = self.existing_roots();
        if roots.is_empty() {
            return Err(ProviderError::DataDirNotFound(Provider::QwenWork));
        }
        let mut errors = Vec::new();
        let mut found_files = 0u64;
        let mut max_mtime = 0i64;
        let mut total_bytes = 0u64;
        for root in &roots {
            let (found, mtime, bytes) = Self::store_stats(root);
            found_files += found;
            max_mtime = max_mtime.max(mtime);
            total_bytes += bytes;
            let db = root.dir.join(DB_FILE);
            let conn = match Self::open_db(&db) {
                Ok(c) => c,
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            };
            if let Err(e) = Self::scan_db(&conn, emit) {
                errors.push(e);
            }
        }
        Ok(ScanOutput {
            found_files,
            fingerprint: fingerprint(found_files, max_mtime, total_bytes),
            errors,
            ..Default::default()
        })
    }

    fn scan_fingerprint(&self) -> Result<String, ProviderError> {
        let roots = self.existing_roots();
        if roots.is_empty() {
            return Err(ProviderError::DataDirNotFound(Provider::QwenWork));
        }
        let mut found = 0u64;
        let mut max_mtime = 0i64;
        let mut total_bytes = 0u64;
        for root in &roots {
            let (f, m, b) = Self::store_stats(root);
            found += f;
            max_mtime = max_mtime.max(m);
            total_bytes += b;
        }
        Ok(fingerprint(found, max_mtime, total_bytes))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use rusqlite::{params, Connection};
    use tempfile::tempdir;

    use super::*;

    /// A completed assistant message matching QwenWork's harness `data` JSON:
    /// tokens with a separate reasoning bucket, model, cwd and timestamps.
    fn assistant_data(cwd: &str, input: i64, reasoning: i64, output: i64) -> String {
        format!(
            r#"{{"role":"assistant","path":{{"cwd":"{cwd}"}},"tokens":{{"total":{total},"input":{input},"output":{output},"reasoning":{reasoning},"cache":{{"read":0,"write":0}}}},"modelID":"flash","time":{{"created":1798091080059,"completed":1798091094036}}}}"#,
            total = input + reasoning + output,
        )
    }

    /// Create `qwenwork.db` under `dir` with the given `(id, session_id, data)`
    /// message rows.
    fn write_store(dir: &Path, messages: &[(&str, &str, &str)]) {
        let conn = Connection::open(dir.join(DB_FILE)).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER,
                data TEXT NOT NULL
            );",
        )
        .unwrap();
        for (id, session_id, data) in messages {
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, data)
                 VALUES (?1, ?2, 1798091080059, ?3)",
                params![id, session_id, data],
            )
            .unwrap();
        }
    }

    fn source_for(dir: &Path) -> QwenWorkSource {
        QwenWorkSource::new(ProviderConfig {
            provider: Provider::QwenWork,
            data_dir_override: Some(dir.to_path_buf()),
            ..ProviderConfig::default()
        })
    }

    fn scan_collect(src: &QwenWorkSource) -> (ScanOutput, Vec<UsageRecord>) {
        let mut records = Vec::new();
        let out = src.scan(&mut |r| records.push(r)).unwrap();
        (out, records)
    }

    #[test]
    fn parses_completed_assistant_messages_into_records() {
        let dir = tempdir().unwrap();
        write_store(
            dir.path(),
            &[
                (
                    "msg_1",
                    "ses_1",
                    &assistant_data("/home/u/proj", 100, 5, 20),
                ),
                ("msg_2", "ses_1", &assistant_data("/home/u/proj", 10, 0, 3)),
            ],
        );

        let (out, records) = scan_collect(&source_for(dir.path()));
        assert_eq!(out.found_files, 1, "one store file per root");
        assert!(out.errors.is_empty());
        assert_eq!(records.len(), 2);

        let first = &records[0];
        assert_eq!(first.provider, Provider::QwenWork);
        assert_eq!(first.project, "proj");
        assert_eq!(first.session_id, "ses_1");
        assert_eq!(first.usage.model, "flash");
        // Reasoning is folded into input, matching the OpenCode adapter.
        assert_eq!(first.usage.input_tokens, 105);
        assert_eq!(first.usage.output_tokens, 20);
        assert_eq!(first.usage.cache_read_tokens, 0);
        assert_eq!(first.usage.cache_write_tokens, 0);
        assert_eq!(first.usage.total_tokens(), 125);
        assert_eq!(first.fingerprint, "qwenwork.db:msg_1");
    }

    #[test]
    fn skips_user_zero_and_incomplete_messages() {
        let dir = tempdir().unwrap();
        write_store(
            dir.path(),
            &[
                (
                    "msg_u",
                    "ses_1",
                    r#"{"role":"user","path":{"cwd":"/p"},"time":{"created":1}}"#,
                ),
                // Zero-token assistant placeholder.
                (
                    "msg_0",
                    "ses_1",
                    r#"{"role":"assistant","tokens":{"input":0,"output":0,"reasoning":0},"time":{"created":2,"completed":3}}"#,
                ),
                // Still streaming: tokens present but no `completed`.
                (
                    "msg_s",
                    "ses_1",
                    r#"{"role":"assistant","path":{"cwd":"/p"},"tokens":{"input":50,"output":0,"reasoning":0},"modelID":"flash","time":{"created":4}}"#,
                ),
                ("msg_1", "ses_1", &assistant_data("/p", 50, 0, 10)),
            ],
        );

        let (out, records) = scan_collect(&source_for(dir.path()));
        assert!(out.errors.is_empty());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].fingerprint, "qwenwork.db:msg_1");
    }

    #[test]
    fn maps_cache_buckets() {
        let dir = tempdir().unwrap();
        let data = r#"{"role":"assistant","path":{"cwd":"/p"},"tokens":{"total":106,"input":10,"output":1,"reasoning":0,"cache":{"read":90,"write":5}},"modelID":"minimax-m4","time":{"created":1,"completed":2}}"#;
        write_store(dir.path(), &[("msg_c", "ses_c", data)]);

        let (_, records) = scan_collect(&source_for(dir.path()));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].usage.model, "minimax-m4");
        assert_eq!(records[0].usage.cache_read_tokens, 90);
        assert_eq!(records[0].usage.cache_write_tokens, 5);
        assert_eq!(records[0].usage.total_tokens(), 106);
    }

    #[test]
    fn data_dir_missing_is_data_dir_not_found() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("no-such-dir");
        let err = source_for(&missing).data_dirs().unwrap_err();
        assert!(matches!(
            err,
            ProviderError::DataDirNotFound(Provider::QwenWork)
        ));
    }

    #[test]
    fn fingerprint_changes_when_store_rewritten() {
        let dir = tempdir().unwrap();
        let src = source_for(dir.path());
        write_store(
            dir.path(),
            &[("msg_1", "ses_1", &assistant_data("/p", 1, 0, 0))],
        );

        let fp1 = src.scan_fingerprint().unwrap();
        assert_eq!(fp1, src.scan_fingerprint().unwrap());

        std::thread::sleep(Duration::from_secs(2));
        fs::remove_file(dir.path().join(DB_FILE)).unwrap();
        write_store(
            dir.path(),
            &[
                ("msg_1", "ses_1", &assistant_data("/p", 1, 0, 0)),
                ("msg_2", "ses_1", &assistant_data("/p", 2, 0, 0)),
            ],
        );
        assert_ne!(fp1, src.scan_fingerprint().unwrap());
    }
}
