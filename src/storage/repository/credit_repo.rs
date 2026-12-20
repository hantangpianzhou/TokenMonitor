use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::core::model::{credit_key, CreditLot, CreditSource, Provider};

/// Repository for account-side credit snapshots.
///
/// Rows are snapshots, not an append-only ledger: each fetch overwrites the
/// previous value for the same (provider, plan, expiry) key. This keeps the
/// table bounded while preserving each distinct expiry batch.
pub struct CreditRepo<'a> {
    conn: &'a Connection,
}

impl<'a> CreditRepo<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        CreditRepo { conn }
    }

    /// Replace all stored lots for `provider` with a fresh snapshot.
    ///
    /// Deleting first is deliberate: a batch may have been consumed or dropped
    /// from the account response between fetches, and stale rows would make
    /// "earliest expiry" wrong.
    pub fn replace_provider(&self, provider: Provider, lots: &[CreditLot]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM credit_entries WHERE provider = ?1",
            params![provider.id()],
        )?;
        for lot in lots.iter().filter(|l| l.provider == provider) {
            tx.execute(
                "INSERT INTO credit_entries
                 (key, provider, label, remaining, total, expires_at, plan_code, source, captured_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    credit_key(lot),
                    lot.provider.id(),
                    lot.label,
                    lot.remaining,
                    lot.total,
                    lot.expires_at.map(|dt| dt.to_rfc3339()),
                    lot.plan_code,
                    lot.source.id(),
                    lot.captured_at.to_rfc3339(),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert(&self, lot: &CreditLot) -> Result<()> {
        self.conn.execute(
            "INSERT INTO credit_entries
             (key, provider, label, remaining, total, expires_at, plan_code, source, captured_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(key) DO UPDATE SET
               label = excluded.label,
               remaining = excluded.remaining,
               total = excluded.total,
               expires_at = excluded.expires_at,
               source = excluded.source,
               captured_at = excluded.captured_at",
            params![
                credit_key(lot),
                lot.provider.id(),
                lot.label,
                lot.remaining,
                lot.total,
                lot.expires_at.map(|dt| dt.to_rfc3339()),
                lot.plan_code,
                lot.source.id(),
                lot.captured_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<CreditLot>> {
        let mut stmt = self.conn.prepare(
            "SELECT provider, label, remaining, total, expires_at, plan_code, source, captured_at
             FROM credit_entries ORDER BY provider, expires_at",
        )?;
        let rows = stmt.query_map([], credit_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn list_provider(&self, provider: Provider) -> Result<Vec<CreditLot>> {
        let mut stmt = self.conn.prepare(
            "SELECT provider, label, remaining, total, expires_at, plan_code, source, captured_at
             FROM credit_entries WHERE provider = ?1 ORDER BY expires_at",
        )?;
        let rows = stmt.query_map(params![provider.id()], credit_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Last successful fetch time for a provider, if any.
    pub fn last_captured(
        &self,
        provider: Provider,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        self.conn
            .query_row(
                "SELECT captured_at FROM credit_entries
                 WHERE provider = ?1 ORDER BY captured_at DESC LIMIT 1",
                params![provider.id()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|s| {
                chrono::DateTime::parse_from_rfc3339(&s)
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .map_err(anyhow::Error::from)
            })
            .transpose()
    }
}

fn credit_from_row(row: &Row<'_>) -> rusqlite::Result<CreditLot> {
    let provider_id: String = row.get("provider")?;
    let provider = Provider::from_id(&provider_id).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown provider id {provider_id:?}").into(),
        )
    })?;
    let source_id: String = row.get("source")?;
    let source = CreditSource::from_id(&source_id).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown credit source {source_id:?}").into(),
        )
    })?;
    let expires_at: Option<String> = row.get("expires_at")?;
    let expires_at = expires_at
        .map(|s| {
            chrono::DateTime::parse_from_rfc3339(&s)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })
        })
        .transpose()?;
    let captured_at: String = row.get("captured_at")?;
    let captured_at = chrono::DateTime::parse_from_rfc3339(&captured_at)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
        })?;

    Ok(CreditLot {
        provider,
        label: row.get("label")?,
        remaining: row.get("remaining")?,
        total: row.get("total")?,
        expires_at,
        plan_code: row.get("plan_code")?,
        source,
        captured_at,
    })
}
