use std::collections::BTreeMap;

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::core::aggregation::SumStats;
use crate::core::model::{Provider, TimeWindow, Usage};
use crate::core::pricing::Pricer;
use crate::core::usage::UsageRecord;

/// Outcome of a dedup batch insert.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchInsertStats {
    pub inserted: u64,
    pub skipped_duplicates: u64,
}

pub struct UsageRepo<'a> {
    conn: &'a Connection,
}

impl<'a> UsageRepo<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        UsageRepo { conn }
    }

    pub fn insert(&self, r: &UsageRecord) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO usage_records
             (provider, project, session_id, model, started_at,
              input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
              cost_micros, raw_bytes, fingerprint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                r.provider.id(),
                r.project,
                r.session_id,
                r.usage.model,
                r.usage.started_at.to_rfc3339(),
                r.usage.input_tokens as i64,
                r.usage.output_tokens as i64,
                r.usage.cache_read_tokens as i64,
                r.usage.cache_write_tokens as i64,
                r.usage.cost_micros as i64,
                r.raw_bytes as i64,
                r.fingerprint,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Batch insert, ignoring rows whose fingerprint already exists.
    pub fn batch_insert_dedup(&self, records: &[UsageRecord]) -> Result<BatchInsertStats> {
        let mut stats = BatchInsertStats::default();
        if records.is_empty() {
            return Ok(stats);
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO usage_records
                 (provider, project, session_id, model, started_at,
                  input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                  cost_micros, raw_bytes, fingerprint)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for r in records {
                let affected = stmt.execute(params![
                    r.provider.id(),
                    r.project,
                    r.session_id,
                    r.usage.model,
                    r.usage.started_at.to_rfc3339(),
                    r.usage.input_tokens as i64,
                    r.usage.output_tokens as i64,
                    r.usage.cache_read_tokens as i64,
                    r.usage.cache_write_tokens as i64,
                    r.usage.cost_micros as i64,
                    r.raw_bytes as i64,
                    r.fingerprint,
                ])?;
                if affected > 0 {
                    stats.inserted += 1;
                } else {
                    stats.skipped_duplicates += 1;
                }
            }
        }
        tx.commit()?;
        Ok(stats)
    }

    /// Recompute `cost_micros` for every row against the current price table.
    /// Returns the number of rows updated. One-time backfill: reads and
    /// writes in `BATCH`-sized rounds (never holding the whole table in
    /// memory), each round committed independently so a crash mid-pass is
    /// safely re-run next start.
    pub fn recompute_all_costs(&self, pricer: &Pricer) -> Result<u64> {
        const BATCH: usize = 2000;

        let mut updated = 0u64;
        let mut last_id = 0i64;
        loop {
            // Read one batch of (id, cost) pairs, starting after the last id
            // processed. The SELECT cursor is closed (stmt dropped) before the
            // UPDATE runs, since rusqlite forbids a connection from having a
            // read cursor and a write statement alive at the same time.
            let mut batch: Vec<(i64, u64)> = Vec::with_capacity(BATCH);
            {
                let mut stmt = self.conn.prepare(
                    "SELECT id, provider, model, input_tokens, output_tokens,
                            cache_read_tokens, cache_write_tokens
                     FROM usage_records
                     WHERE id > ?1
                     ORDER BY id
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![last_id, BATCH as i64], |row| {
                    let provider_id: String = row.get("provider")?;
                    let provider = Provider::from_id(&provider_id)
                        .ok_or_else(|| sqlite_error(&provider_id))?;
                    let model: String = row.get("model")?;
                    let cost = pricer.cost_micros(
                        provider,
                        &model,
                        row.get::<_, i64>("input_tokens")? as u64,
                        row.get::<_, i64>("output_tokens")? as u64,
                        row.get::<_, i64>("cache_read_tokens")? as u64,
                        row.get::<_, i64>("cache_write_tokens")? as u64,
                    );
                    Ok((row.get::<_, i64>("id")?, cost))
                })?;
                for row in rows {
                    batch.push(row?);
                }
            }

            if batch.is_empty() {
                break;
            }

            let tx = self.conn.unchecked_transaction()?;
            {
                let mut stmt =
                    tx.prepare("UPDATE usage_records SET cost_micros = ?1 WHERE id = ?2")?;
                for (id, cost) in &batch {
                    updated += stmt.execute(params![*cost as i64, *id])? as u64;
                }
            }
            tx.commit()?;

            last_id = batch.last().expect("non-empty batch").0;
        }
        Ok(updated)
    }

    pub fn find_by_fingerprint(&self, fingerprint: &str) -> Result<Option<UsageRecord>> {
        self.conn
            .query_row(
                "SELECT * FROM usage_records WHERE fingerprint = ?1",
                params![fingerprint],
                record_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Delete every row for one provider. Used by the CodeBuddy fingerprint
    /// migration, where the dedup key scheme changes and stale rows must be
    /// re-inserted with the new, stable ids.
    pub fn delete_by_provider(&self, provider: Provider) -> Result<u64> {
        let changed = self.conn.execute(
            "DELETE FROM usage_records WHERE provider = ?1",
            params![provider.id()],
        )?;
        Ok(changed as u64)
    }

    pub fn query_by_window(&self, w: &TimeWindow) -> Result<Vec<UsageRecord>> {
        self.query_where(
            "started_at >= ?1 AND started_at < ?2",
            params![w.start.to_rfc3339(), w.end.to_rfc3339()],
        )
    }

    pub fn query_by_provider(&self, p: Provider, w: &TimeWindow) -> Result<Vec<UsageRecord>> {
        self.query_where(
            "provider = ?1 AND started_at >= ?2 AND started_at < ?3",
            params![p.id(), w.start.to_rfc3339(), w.end.to_rfc3339()],
        )
    }

    pub fn query_by_project(&self, project: &str, w: &TimeWindow) -> Result<Vec<UsageRecord>> {
        self.query_where(
            "project = ?1 AND started_at >= ?2 AND started_at < ?3",
            params![project, w.start.to_rfc3339(), w.end.to_rfc3339()],
        )
    }

    /// Aggregate token/cost totals over a time window.
    pub fn aggregate_window(&self, w: &TimeWindow) -> Result<SumStats> {
        self.conn
            .query_row(
                "SELECT COUNT(*),
                    COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0),
                    COALESCE(SUM(cache_write_tokens), 0),
                    COALESCE(SUM(cost_micros), 0)
             FROM usage_records
             WHERE started_at >= ?1 AND started_at < ?2",
                params![w.start.to_rfc3339(), w.end.to_rfc3339()],
                |row| {
                    Ok(SumStats {
                        records: row.get::<_, i64>(0)? as u64,
                        input_tokens: row.get::<_, i64>(1)? as u64,
                        output_tokens: row.get::<_, i64>(2)? as u64,
                        cache_read_tokens: row.get::<_, i64>(3)? as u64,
                        cache_write_tokens: row.get::<_, i64>(4)? as u64,
                        cost_micros: row.get::<_, i64>(5)? as u64,
                    })
                },
            )
            .map_err(Into::into)
    }

    /// Per-provider ("agent") aggregates over a window, sorted by total token
    /// usage descending. The dashboard's "Agent 用量" cards keep this order;
    /// `report::data::load_report_by_provider` re-sorts by the same key, so
    /// both frontends agree.
    pub fn aggregate_by_provider(&self, w: &TimeWindow) -> Result<Vec<(Provider, SumStats)>> {
        let mut v = self
            .aggregate_grouped("provider", w)?
            .into_iter()
            .map(|(id, s)| {
                let provider = Provider::from_id(&id).ok_or_else(|| sqlite_error(&id))?;
                Ok((provider, s))
            })
            .collect::<Result<Vec<_>>>()?;
        v.sort_by(|a, b| b.1.total_tokens().cmp(&a.1.total_tokens()));
        Ok(v)
    }

    /// Most recent request time per provider, across **all** history.
    ///
    /// Unlike the windowed aggregates, this deliberately has no time window:
    /// the dashboard badge uses it to show how fresh each agent's data is
    /// (e.g. Trae's WAL checkpoint lag). A window would reset that signal to
    /// zero whenever the selected tab has no rows for a provider, hiding the
    /// very staleness the badge is meant to expose.
    ///
    /// `started_at` is stored as RFC3339 UTC text, so `MAX` is a correct
    /// lexicographic maximum, and `idx_usage_provider_started` covers it.
    pub fn latest_by_provider(&self) -> Result<BTreeMap<Provider, DateTime<Utc>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT provider, MAX(started_at) FROM usage_records GROUP BY provider")?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let provider = Provider::from_id(&id).ok_or_else(|| sqlite_error(&id))?;
            let latest = parse_rfc3339(&row.get::<_, String>(1)?)?;
            Ok((provider, latest))
        })?;
        let mut map = BTreeMap::new();
        for r in rows {
            let (provider, latest) = r?;
            map.insert(provider, latest);
        }
        Ok(map)
    }

    /// Per-provider per-model aggregates over a window; each provider's models
    /// sorted by cost descending.
    pub fn aggregate_by_provider_model(
        &self,
        w: &TimeWindow,
    ) -> Result<BTreeMap<Provider, Vec<(String, SumStats)>>> {
        // SAFETY: no user input reaches this SQL — `provider` and `model` are
        // literal column names, only the time bounds are bound as params.
        let sql = format!(
            "SELECT provider, model,
                COUNT(*),
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(cache_read_tokens), 0),
                COALESCE(SUM(cache_write_tokens), 0),
                COALESCE(SUM(cost_micros), 0)
             FROM usage_records
             WHERE started_at >= ?1 AND started_at < ?2
             GROUP BY provider, model"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![w.start.to_rfc3339(), w.end.to_rfc3339()], |row| {
            let provider_id: String = row.get(0)?;
            let model: String = row.get(1)?;
            let stats = sum_stats_from_row_at(row, 2)?;
            Ok((provider_id, model, stats))
        })?;
        let mut map: BTreeMap<Provider, Vec<(String, SumStats)>> = BTreeMap::new();
        for r in rows {
            let (provider_id, model, stats) = r?;
            let provider =
                Provider::from_id(&provider_id).ok_or_else(|| sqlite_error(&provider_id))?;
            map.entry(provider).or_default().push((model, stats));
        }
        for models in map.values_mut() {
            models.sort_by(|a, b| b.1.cost_micros.cmp(&a.1.cost_micros));
        }
        Ok(map)
    }

    /// Per-project aggregates over a window, sorted by cost descending.
    pub fn aggregate_by_project(&self, w: &TimeWindow) -> Result<Vec<(String, SumStats)>> {
        self.aggregate_grouped("project", w)
    }

    /// Per-calendar-day aggregates (East-8 wall-clock day, `YYYY-MM-DD`),
    /// sorted by cost descending. `date(started_at, '+8 hours')` reproduces
    /// `core::aggregation::window::day_key`.
    pub fn aggregate_by_day(&self, w: &TimeWindow) -> Result<Vec<(String, SumStats)>> {
        self.aggregate_grouped("date(started_at, '+8 hours')", w)
    }

    /// Per-hour aggregates for a single day (`YYYY-MM-DD`), keyed by East-8
    /// wall-clock hour `00..24`, only hours with recorded usage present.
    /// `strftime('%H', started_at, '+8 hours')` reproduces the same shift as
    /// `aggregate_by_day`.
    pub fn stats_by_hour(&self, day: &str) -> Result<Vec<(u32, SumStats)>> {
        let mut stmt = self.conn.prepare(
            "SELECT CAST(strftime('%H', started_at, '+8 hours') AS INTEGER),
                    COUNT(*),
                    COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0),
                    COALESCE(SUM(cache_write_tokens), 0),
                    COALESCE(SUM(cost_micros), 0)
             FROM usage_records
             WHERE date(started_at, '+8 hours') = ?1
             GROUP BY 1
             ORDER BY 1",
        )?;
        let rows = stmt.query_map(params![day], |row| {
            let hour = row.get::<_, i64>(0)? as u32;
            let stats = sum_stats_from_row_at(row, 1)?;
            Ok((hour, stats))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Daily series over `w` (East-8 `YYYY-MM-DD` day key), in chronological
    /// ascending order — the shape consumed by time-series charts.
    pub fn daily_series(&self, w: &TimeWindow) -> Result<Vec<(String, SumStats)>> {
        self.daily_series_where(None, w)
    }

    /// Per-provider daily series over `w`, chronological ascending.
    pub fn daily_series_by_provider(
        &self,
        p: Provider,
        w: &TimeWindow,
    ) -> Result<Vec<(String, SumStats)>> {
        self.daily_series_where(Some(("provider", p.id())), w)
    }

    /// Per-model per-day series for one provider, chronological ascending,
    /// keyed by model id.
    pub fn daily_series_by_provider_model(
        &self,
        p: Provider,
        w: &TimeWindow,
    ) -> Result<BTreeMap<String, Vec<(String, SumStats)>>> {
        let sql = "SELECT model, date(started_at, '+8 hours'),
                        COUNT(*),
                        COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(cache_read_tokens), 0),
                        COALESCE(SUM(cache_write_tokens), 0),
                        COALESCE(SUM(cost_micros), 0)
                   FROM usage_records
                   WHERE provider = ?1 AND started_at >= ?2 AND started_at < ?3
                   GROUP BY model, date(started_at, '+8 hours')
                   ORDER BY model, date(started_at, '+8 hours')";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(
            params![p.id(), w.start.to_rfc3339(), w.end.to_rfc3339()],
            |row| {
                let model: String = row.get(0)?;
                let day: String = row.get(1)?;
                let stats = sum_stats_from_row_at(row, 2)?;
                Ok((model, day, stats))
            },
        )?;
        let mut map: BTreeMap<String, Vec<(String, SumStats)>> = BTreeMap::new();
        for r in rows {
            let (model, day, stats) = r?;
            map.entry(model).or_default().push((day, stats));
        }
        Ok(map)
    }

    /// Shared chronological daily-series aggregate, optionally filtered by one
    /// equality column (e.g. `("provider", "claude")`).
    fn daily_series_where(
        &self,
        filter: Option<(&str, &str)>,
        w: &TimeWindow,
    ) -> Result<Vec<(String, SumStats)>> {
        let (where_sql, params): (String, Vec<String>) = match filter {
            Some((col, val)) => (
                format!("{col} = ? AND started_at >= ? AND started_at < ?"),
                vec![val.to_string(), w.start.to_rfc3339(), w.end.to_rfc3339()],
            ),
            None => (
                "started_at >= ? AND started_at < ?".to_string(),
                vec![w.start.to_rfc3339(), w.end.to_rfc3339()],
            ),
        };
        // SAFETY: `where_sql` is built above from constant column names only;
        // the time bounds are bound as params, never interpolated.
        let sql = format!(
            "SELECT date(started_at, '+8 hours'),
                    COUNT(*),
                    COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0),
                    COALESCE(SUM(cache_write_tokens), 0),
                    COALESCE(SUM(cost_micros), 0)
             FROM usage_records
             WHERE {where_sql}
             GROUP BY date(started_at, '+8 hours')
             ORDER BY date(started_at, '+8 hours')"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            let key: String = row.get(0)?;
            Ok((key, sum_stats_from_row(row)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Shared `GROUP BY <group_sql>` aggregate; returns keys + stats sorted by
    /// cost descending. Column 0 is the group key, columns 1..=6 are SumStats.
    fn aggregate_grouped(
        &self,
        group_sql: &str,
        w: &TimeWindow,
    ) -> Result<Vec<(String, SumStats)>> {
        // SAFETY: `group_sql` is a constant column expression passed by callers
        // (e.g. "provider", "project", "date(...)"); no user input is interpolated.
        let sql = format!(
            "SELECT {group_sql},
                COUNT(*),
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(cache_read_tokens), 0),
                COALESCE(SUM(cache_write_tokens), 0),
                COALESCE(SUM(cost_micros), 0)
             FROM usage_records
             WHERE started_at >= ?1 AND started_at < ?2
             GROUP BY {group_sql}"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![w.start.to_rfc3339(), w.end.to_rfc3339()], |row| {
            let key: String = row.get(0)?;
            let stats = sum_stats_from_row(row)?;
            Ok((key, stats))
        })?;
        let mut v: Vec<_> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        v.sort_by(|a, b| b.1.cost_micros.cmp(&a.1.cost_micros));
        Ok(v)
    }

    pub fn distinct_projects(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT project FROM usage_records ORDER BY project")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn query_where(
        &self,
        where_sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<UsageRecord>> {
        // SAFETY: `where_sql` is a constant column expression from callers
        // (e.g. "provider = ?1 AND ..."); only bound params carry values.
        let sql = format!("SELECT * FROM usage_records WHERE {where_sql} ORDER BY started_at");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params, record_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}

/// Read a SumStats from a GROUP BY row whose columns `start..start+6` hold the
/// six stats (COUNT, input, output, cache_read, cache_write, cost).
fn sum_stats_from_row_at(row: &Row<'_>, start: usize) -> rusqlite::Result<SumStats> {
    Ok(SumStats {
        records: row.get::<_, i64>(start)? as u64,
        input_tokens: row.get::<_, i64>(start + 1)? as u64,
        output_tokens: row.get::<_, i64>(start + 2)? as u64,
        cache_read_tokens: row.get::<_, i64>(start + 3)? as u64,
        cache_write_tokens: row.get::<_, i64>(start + 4)? as u64,
        cost_micros: row.get::<_, i64>(start + 5)? as u64,
    })
}

/// Read a SumStats from a GROUP BY row whose columns 1..=6 hold the six stats
/// (column 0 is the group key).
fn sum_stats_from_row(row: &Row<'_>) -> rusqlite::Result<SumStats> {
    sum_stats_from_row_at(row, 1)
}

fn record_from_row(row: &Row<'_>) -> rusqlite::Result<UsageRecord> {
    let provider_id: String = row.get("provider")?;
    let provider = Provider::from_id(&provider_id).ok_or_else(|| sqlite_error(&provider_id))?;
    let started_at: String = row.get("started_at")?;
    let started_at = parse_rfc3339(&started_at)?;
    Ok(UsageRecord {
        provider,
        project: row.get("project")?,
        session_id: row.get("session_id")?,
        usage: Usage {
            model: row.get("model")?,
            started_at,
            input_tokens: row.get::<_, i64>("input_tokens")? as u64,
            output_tokens: row.get::<_, i64>("output_tokens")? as u64,
            cache_read_tokens: row.get::<_, i64>("cache_read_tokens")? as u64,
            cache_write_tokens: row.get::<_, i64>("cache_write_tokens")? as u64,
            cost_micros: row.get::<_, i64>("cost_micros")? as u64,
        },
        raw_bytes: row.get::<_, i64>("raw_bytes")? as u64,
        fingerprint: row.get("fingerprint")?,
    })
}

/// Error raised when a `usage_records` row references a provider id that is
/// no longer in the [`Provider`] enum (e.g. a row written by an older build
/// after a provider was removed). The message marks it as a data-integrity
/// issue so it is not misread as a type-conversion failure.
fn sqlite_error(provider_id: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        format!("data integrity: unknown provider id {provider_id:?}").into(),
    )
}

fn parse_rfc3339(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::Period;
    use crate::storage::sqlite;
    use chrono::TimeZone;

    /// A record at 02:00 UTC on 2026-10-23 with the given token/cost totals;
    /// `seq` keeps fingerprints unique so records are not deduped away.
    fn record(provider: Provider, tokens: u64, cost: u64, seq: u32) -> UsageRecord {
        UsageRecord::new(
            provider,
            "proj".to_string(),
            "s".to_string(),
            Usage {
                model: "test".to_string(),
                started_at: Utc.with_ymd_and_hms(2026, 10, 23, 2, 0, seq).unwrap(),
                input_tokens: tokens,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_micros: cost,
            },
            0,
            format!("fp-{provider:?}-{seq}"),
        )
    }

    /// The Agent 用量 card order is total-token descending: a provider with
    /// far more tokens but less cost must outrank the expensive one.
    #[test]
    fn aggregate_by_provider_sorts_by_total_tokens_desc() {
        let conn = Connection::open_in_memory().unwrap();
        sqlite::init_schema(&conn).unwrap();
        let repo = UsageRepo::new(&conn);
        repo.batch_insert_dedup(&[
            record(Provider::Claude, 1_000, 900, 1), // expensive, few tokens
            record(Provider::Codex, 5_000, 100, 2),  // cheap, many tokens
        ])
        .unwrap();

        let window = TimeWindow {
            start: Utc.with_ymd_and_hms(2026, 10, 23, 0, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 10, 24, 0, 0, 0).unwrap(),
            period: Period::Day,
        };
        let v = repo.aggregate_by_provider(&window).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].0, Provider::Codex);
        assert_eq!(v[0].1.total_tokens(), 5_000);
        assert_eq!(v[1].0, Provider::Claude);
        assert_eq!(v[1].1.cost_micros, 900);
    }

    /// latest_by_provider spans all history: a provider whose newest row is
    /// outside the current window must still report it, so the badge keeps
    /// exposing staleness instead of blanking out.
    #[test]
    fn latest_by_provider_ignores_window_and_returns_max() {
        let conn = Connection::open_in_memory().unwrap();
        sqlite::init_schema(&conn).unwrap();
        let repo = UsageRepo::new(&conn);
        let mut older = record(Provider::Trae, 100, 0, 1);
        let mut newer = record(Provider::Trae, 100, 0, 2);
        older.usage.started_at = Utc.with_ymd_and_hms(2026, 10, 1, 2, 0, 0).unwrap();
        newer.usage.started_at = Utc.with_ymd_and_hms(2026, 11, 17, 7, 16, 12).unwrap();
        older.fingerprint = "fp-trae-old".to_string();
        newer.fingerprint = "fp-trae-new".to_string();
        repo.batch_insert_dedup(&[older, newer]).unwrap();

        let map = repo.latest_by_provider().unwrap();
        assert_eq!(
            map.get(&Provider::Trae),
            Some(&Utc.with_ymd_and_hms(2026, 11, 17, 7, 16, 12).unwrap())
        );
        assert!(!map.contains_key(&Provider::Claude));
    }

    /// Backfill reads/writes in keyset batches; exceeding one batch must still
    /// visit every row exactly once.
    #[test]
    fn recompute_all_costs_spans_multiple_batches() {
        const ROWS: u32 = 2_500;
        let conn = Connection::open_in_memory().unwrap();
        sqlite::init_schema(&conn).unwrap();
        let repo = UsageRepo::new(&conn);
        let rows: Vec<UsageRecord> = (0..ROWS)
            .map(|i| {
                let mut r = record(Provider::Claude, 1_000, 0, 1);
                r.fingerprint = format!("fp-batch-{i}");
                r
            })
            .collect();
        repo.batch_insert_dedup(&rows).unwrap();

        let updated = repo.recompute_all_costs(Pricer::global()).unwrap();
        assert_eq!(updated, u64::from(ROWS));
        let stale: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM usage_records WHERE cost_micros = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale, 0);
    }
}
