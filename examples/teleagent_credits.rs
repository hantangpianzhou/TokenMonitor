//! End-to-end smoke test for the TeleAgent credit balance feature.
//!
//! Reads credentials from the environment (never from a file or argv, so they
//! cannot leak into shell history / process listings):
//!
//! ```bash
//! TELEAGENT_TOKEN='<x-token value>' \
//! TELEAGENT_USERID='<numeric user id>' \
//! cargo run --example teleagent_credits
//! ```
//!
//! Fetches the live `points/detail` API, parses it into individual credit
//! lots, stores a snapshot in a temporary SQLite DB, then prints every lot and
//! the earliest-expiring active one. The DB is thrown away on exit.

use anyhow::{Context, Result};
use chrono::Utc;

use tokenmonitor::core::credits::teleagent::{parse_points_detail, POINTS_DETAIL_URL, REFERER};
use tokenmonitor::core::model::{credit_key, CreditLot, Provider};
use tokenmonitor::storage::repository::CreditRepo;
use tokenmonitor::storage::sqlite;

fn main() -> Result<()> {
    let token = std::env::var("TELEAGENT_TOKEN").context(
        "set TELEAGENT_TOKEN to the x-token / operationToken value from the dashboard request",
    )?;
    let user_id = std::env::var("TELEAGENT_USERID")
        .context("set TELEAGENT_USERID to the numeric userid header")?;

    // Same shape as the browser's request: x-token + userid headers, plus the
    // operationToken cookie. The endpoint is same-origin with the dashboard.
    let cookie = format!("operationToken={token}");
    let body = ureq::get(POINTS_DETAIL_URL)
        .set("accept", "application/json, text/plain, */*")
        .set("content-type", "application/json")
        .set("referer", REFERER)
        .set("userid", &user_id)
        .set("x-token", &token)
        .set("Cookie", &cookie)
        .set("User-Agent", "Mozilla/5.0 TokenMonitor-credit-check")
        .call()
        .context("call TeleAgent points/detail")?
        .into_string()
        .context("read response body")?;

    let now = Utc::now();
    let lots: Vec<CreditLot> = parse_points_detail(&body, now)?;
    println!("parsed {} credit lots\n", lots.len());

    // Round-trip through the real SQLite schema to verify the storage layer.
    let dir = tempfile::tempdir().context("create temp dir")?;
    let db_path = dir.path().join("credits.db");
    let conn = sqlite::open(&db_path)?;
    let repo = CreditRepo::new(&conn);
    repo.replace_provider(Provider::TeleAgent, &lots)?;
    let stored = repo.list_provider(Provider::TeleAgent)?;
    println!(
        "stored & reloaded {} lots (keys unique: {})\n",
        stored.len(),
        {
            let mut keys: Vec<_> = stored.iter().map(credit_key).collect();
            keys.sort();
            keys.dedup();
            keys.len() == stored.len()
        }
    );

    for lot in &stored {
        let expiry = lot
            .expires_at
            .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "永久".into());
        let state = if lot.remaining <= 0.0 {
            "已用尽"
        } else if lot.expires_at.is_some_and(|e| e <= now) {
            "已过期"
        } else {
            "有效"
        };
        println!(
            "  [{state}] {:<16} {:>9.2}/{:<8.2} 到期 {}  ({})",
            lot.label, lot.remaining, lot.total, expiry, lot.plan_code
        );
    }

    println!();
    match CreditLot::earliest_active(&stored, now) {
        Some(earliest) => {
            let days = (earliest.expires_at.unwrap() - now).num_days();
            println!(
                "最早到期: {} · 剩余 {:.2} · {} · 还有 {} 天",
                earliest.label,
                earliest.remaining,
                earliest.expires_at.unwrap().format("%Y-%m-%d %H:%M UTC"),
                days
            );
        }
        None => println!("没有有效的积分批次"),
    }

    Ok(())
}
