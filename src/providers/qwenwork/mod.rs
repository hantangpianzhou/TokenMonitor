//! QwenWork CN data source: reads the app's local SQLite store at
//! `%APPDATA%\QwenWorkCN\data\agents.db` (Windows) or
//! `~/Library/Application Support/QwenWorkCN/data/agents.db` (macOS)
//! or `~/.config/QwenWorkCN/data/agents.db` (Linux).
//!
//! QwenWork is an Electron desktop agent (qoder-agent-sdk based). Its main
//! store `agents.db` has a `messages` table whose `metadata` JSON carries
//! `modelId` / `sessionId` for assistant messages. Token counts are not
//! stored in plaintext locally — they live in the encrypted
//! `agent_trajectory_log` payloads — so this adapter estimates tokens from
//! the text content in the `parts` column. The estimate uses a simple
//! heuristic: CJK characters count as 1 token each, non-CJK characters
//! count as 0.25 tokens each (4 chars ≈ 1 token). This gives a reasonable
//! approximation of actual API token usage without needing the encrypted
//! trajectory payloads.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use crate::core::model::{Provider, Usage};
use crate::core::usage::UsageRecord;

use super::source::{fingerprint, ProviderConfig, ProviderError, ProviderSource, ScanOutput};

/// Environment variable override for the QwenWork agents.db path.
const QWENWORK_DB_OVERRIDE: &str = "TOKEN_MONITOR_QWENWORK_DB_PATH";

/// Minimal view of a `messages` row's `metadata` JSON. Only the fields
/// aggregated here are named; everything else is skipped by serde.
#[derive(Deserialize)]
struct MessageMeta {
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

/// Estimate token count from text: CJK chars = 1 token each,
/// non-CJK non-space chars = 0.25 tokens each (4 chars ≈ 1 token).
fn estimate_tokens(text: &str) -> u64 {
    let mut cjk = 0u64;
    let mut other = 0u64;
    for ch in text.chars() {
        let code = ch as u32;
        if (0x4E00..=0x9FFF).contains(&code)
            || (0x3400..=0x4DBF).contains(&code)
            || (0xF900..=0xFAFF).contains(&code)
        {
            cjk += 1;
        } else if !ch.is_whitespace() {
            other += 1;
        }
    }
    cjk + other / 4 + if other % 4 > 0 { 1 } else { 0 }
}

pub struct QwenWorkSource {
    db: OnceLock<Option<PathBuf>>,
}

impl QwenWorkSource {
    pub fn new(_config: ProviderConfig) -> Self {
        QwenWorkSource {
            db: OnceLock::new(),
        }
    }

    fn db(&self) -> Option<PathBuf> {
        self.db.get_or_init(|| Some(resolve_db_path())).clone()
    }

    fn open_db(path: &std::path::Path) -> Result<Connection, String> {
        let conn = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(c) => c,
            Err(_) => {
                let c = Connection::open(path).map_err(|e| format!("open {path:?}: {e}"))?;
                c.pragma_update(None, "query_only", "ON")
                    .map_err(|e| format!("query_only {path:?}: {e}"))?;
                c
            }
        };
        conn.busy_timeout(Duration::from_secs(2))
            .map_err(|e| format!("busy_timeout {path:?}: {e}"))?;
        Ok(conn)
    }

    fn scan_db(
        conn: &Connection,
        emit: &mut dyn std::ops::FnMut(UsageRecord),
    ) -> Result<(), String> {
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, role, metadata, parts, created_at FROM messages ORDER BY created_at",
        ) else {
            return Ok(());
        };
        let rows = match stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        }) {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        for row in rows {
            let (id, role, meta_str, parts_str, created_raw) = match row {
                Ok(r) => r,
                Err(_) => continue,
            };
            if role != "assistant" {
                continue;
            }
            if let Some(r) =
                Self::record_from_message(&id, &role, &meta_str, &parts_str, created_raw)
            {
                emit(r);
            }
        }
        Ok(())
    }

    fn record_from_message(
        id: &str,
        _role: &str,
        meta_str: &str,
        parts_str: &str,
        created_raw: i64,
    ) -> Option<UsageRecord> {
        let meta: MessageMeta = serde_json::from_str(meta_str).ok()?;
        let model = meta.model_id.unwrap_or_default();
        let session_id = meta.session_id.unwrap_or_default();

        // Extract text from parts (type="text" entries) to estimate tokens.
        let output_tokens = extract_text_tokens(parts_str);

        // QwenWork stores `created_at` as unix seconds; convert to ms
        // so chrono can parse it. Values ≥ 10^12 are already ms.
        let created_ms = if created_raw > 1_000_000_000_000 {
            created_raw
        } else {
            created_raw.saturating_mul(1000)
        };
        let started_at = Utc
            .timestamp_millis_opt(created_ms)
            .single()
            .unwrap_or_else(Utc::now);

        Some(UsageRecord::new(
            Provider::QwenWork,
            "qwenwork".to_string(),
            session_id,
            Usage {
                model,
                started_at,
                input_tokens: 0,
                output_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_micros: 0,
            },
            meta_str.len() as u64 + parts_str.len() as u64,
            format!("agents.db:{id}"),
        ))
    }
}

/// Parse the `parts` JSON array and estimate output tokens from text entries.
fn extract_text_tokens(parts_str: &str) -> u64 {
    let Ok(parts) = serde_json::from_str::<Vec<PartEntry>>(parts_str) else {
        return 0;
    };
    let mut text = String::new();
    for part in &parts {
        if part.type_.as_deref() == Some("text") {
            if let Some(t) = &part.text {
                text.push_str(t);
            }
        }
    }
    if text.is_empty() {
        return 0;
    }
    // Use the same estimation as the method above
    estimate_tokens(&text)
}

#[derive(Deserialize)]
struct PartEntry {
    #[serde(rename = "type")]
    type_: Option<String>,
    text: Option<String>,
}

#[cfg(target_os = "windows")]
fn platform_db_dir() -> std::path::PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        std::path::PathBuf::from(appdata)
            .join("QwenWorkCN")
            .join("data")
    } else {
        std::path::PathBuf::from(".")
    }
}

#[cfg(target_os = "macos")]
fn platform_db_dir() -> PathBuf {
    crate::platform::home_dir()
        .map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("QwenWorkCN")
                .join("data")
        })
        .unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_db_dir() -> std::path::PathBuf {
    crate::platform::home_dir()
        .map(|h| h.join(".config").join("QwenWorkCN").join("data"))
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
}

fn resolve_db_path() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var(QWENWORK_DB_OVERRIDE) {
        if !dir.trim().is_empty() {
            return std::path::PathBuf::from(dir);
        }
    }
    platform_db_dir().join("agents.db")
}

impl ProviderSource for QwenWorkSource {
    fn provider(&self) -> Provider {
        Provider::QwenWork
    }

    fn data_dirs(&self) -> Result<Vec<std::path::PathBuf>, ProviderError> {
        let db = self
            .db()
            .ok_or(ProviderError::DataDirNotFound(Provider::QwenWork))?;
        let dir = db
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| db.clone());
        if dir.is_dir() {
            Ok(vec![dir])
        } else {
            Err(ProviderError::DataDirNotFound(Provider::QwenWork))
        }
    }

    fn scan(
        &self,
        emit: &mut dyn std::ops::FnMut(UsageRecord),
    ) -> Result<ScanOutput, ProviderError> {
        let db = self
            .db()
            .ok_or(ProviderError::DataDirNotFound(Provider::QwenWork))?;
        if !db.is_file() {
            return Err(ProviderError::DataDirNotFound(Provider::QwenWork));
        }
        let mut errors = Vec::new();
        let (found, max_mtime, total_bytes) = file_stats(&db);
        match Self::open_db(&db) {
            Ok(conn) => {
                if let Err(e) = Self::scan_db(&conn, emit) {
                    errors.push(e);
                }
            }
            Err(e) => errors.push(e),
        }
        Ok(ScanOutput {
            found_files: found,
            fingerprint: fingerprint(found, max_mtime, total_bytes),
            errors,
            ..Default::default()
        })
    }

    fn scan_fingerprint(&self) -> Result<String, ProviderError> {
        let db = self
            .db()
            .ok_or(ProviderError::DataDirNotFound(Provider::QwenWork))?;
        if !db.is_file() {
            return Err(ProviderError::DataDirNotFound(Provider::QwenWork));
        }
        let (found, max_mtime, total_bytes) = file_stats(&db);
        Ok(fingerprint(found, max_mtime, total_bytes))
    }
}

fn file_stats(path: &std::path::Path) -> (u64, i64, u64) {
    let mut found = 0u64;
    let mut max_mtime = 0i64;
    let mut total_bytes = 0u64;
    for f in [
        path,
        &path.with_extension("db-wal"),
        &path.with_extension("db-shm"),
    ] {
        let Ok(meta) = std::fs::metadata(f) else {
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
