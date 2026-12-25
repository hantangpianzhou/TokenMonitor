//! End-to-end check for the automatic QwenWork credit path.
//!
//! Reads the login QwenWork already stored in its own Electron profile on this
//! machine (`Local State` + `auth-v2.dat`, DPAPI + AES-256-GCM), prints only
//! non-sensitive metadata, then calls the live `wallets` API with it.
//!
//! ```bash
//! cargo run --example qwenwork_local_credits
//! ```

use anyhow::{Context, Result};
use chrono::Utc;

use tokenmonitor::core::credits::qwenwork::{
    parse_wallets, read_local_auth, wallets_url, USER_AGENT,
};
use tokenmonitor::core::model::CreditLot;

fn main() -> Result<()> {
    let auth = read_local_auth().context("读取本机 QwenWork 凭据失败")?;
    println!(
        "本地凭据读取成功：api_origin={} token_len={} 过期={}",
        auth.api_origin,
        auth.token.len(),
        auth.expires_at
            .map(|e| e.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "未提供".to_string())
    );
    if !auth.is_live(Utc::now()) {
        println!("注意：该 token 已过期，接口可能返回未授权。");
    }

    let body = ureq::get(&wallets_url(&auth))
        .set("accept", "application/json")
        .set("authorization", &format!("Bearer {}", auth.token))
        .set("User-Agent", USER_AGENT)
        .call()
        .context("调用 QwenWork wallets 接口失败")?
        .into_string()
        .context("读取响应失败")?;
    let captured_at = Utc::now();
    let lots = parse_wallets(&body, captured_at).context("解析 QwenWork 积分钱包失败")?;
    println!(
        "活跃钱包 {} 笔，合计 {:.4}，最早到期 {}",
        lots.len(),
        CreditLot::active_balance(&lots, captured_at),
        CreditLot::earliest_active(&lots, captured_at)
            .map(|l| l.expires_at.unwrap().format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "无".to_string())
    );
    for lot in &lots {
        println!(
            "  - {:.4} 积分，到期 {}",
            lot.remaining,
            lot.expires_at
                .map(|e| e.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "永久".to_string())
        );
    }
    Ok(())
}
