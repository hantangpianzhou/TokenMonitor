//! End-to-end check for the automatic TeleAgent credential path.
//!
//! Reads the login TeleAgent already stored in its own Electron profile on this
//! machine (DPAPI + AES-GCM), prints only non-sensitive metadata, then calls the
//! live `points/detail` API with it. No environment variables, no manual paste.
//!
//! ```bash
//! cargo run --example teleagent_local_credits
//! ```

use anyhow::{Context, Result};
use chrono::Utc;

use tokenmonitor::collector::teleagent_local;
use tokenmonitor::core::credits::teleagent::{parse_points_detail, POINTS_DETAIL_URL, REFERER};
use tokenmonitor::core::model::CreditLot;

fn main() -> Result<()> {
    let cred = teleagent_local::discover().context("读取本机 TeleAgent 凭据失败")?;
    println!(
        "本地凭据读取成功：user_id={} token_len={} 过期={}",
        cred.user_id,
        cred.token.len(),
        cred.expires_at
            .map(|e| e.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "未提供".to_string())
    );
    if !cred.is_live(Utc::now()) {
        println!("注意：该 token 已过期，接口可能返回未授权。");
    }

    let cookie = format!("operationToken={}", cred.token);
    let body = ureq::get(POINTS_DETAIL_URL)
        .set("accept", "application/json, text/plain, */*")
        .set("content-type", "application/json")
        .set("referer", REFERER)
        .set("userid", &cred.user_id)
        .set("x-token", &cred.token)
        .set("Cookie", &cookie)
        .set("User-Agent", "Mozilla/5.0 TokenMonitor-credit-check")
        .call()
        .context("调用 TeleAgent points/detail 失败")?
        .into_string()
        .context("读取响应失败")?;

    let now = Utc::now();
    let lots: Vec<CreditLot> = parse_points_detail(&body, now)?;
    println!("解析到 {} 个积分批次", lots.len());

    match CreditLot::earliest_active(&lots, now) {
        Some(earliest) => println!(
            "最早到期：{} · 剩余 {:.2} · {}（还有 {} 天）",
            earliest.label,
            earliest.remaining,
            earliest.expires_at.unwrap().format("%Y-%m-%d %H:%M UTC"),
            (earliest.expires_at.unwrap() - now).num_days()
        ),
        None => println!("没有有效的积分批次"),
    }

    Ok(())
}
