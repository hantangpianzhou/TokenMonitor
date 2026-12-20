//! Print what the CDP bridge sees, without leaking cookie values.
//!
//! Requires WorkBuddy to be running with `--remote-debugging-port=9222`.
//!
//! ```bash
//! cargo run --example wb_cdp
//! ```

use tokenmonitor::collector::workbuddy_cdp::{discover, DEFAULT_PORT};

fn main() {
    match discover(DEFAULT_PORT) {
        Ok(session) => {
            let names: Vec<&str> = session
                .cookie
                .split("; ")
                .filter_map(|pair| pair.split('=').next())
                .collect();
            println!("client User-Agent: {}", session.user_agent);
            println!("cookie bytes: {}", session.cookie.len());
            println!("cookie names: {names:?}");
        }
        Err(err) => println!("unavailable: {err:#}"),
    }
}
