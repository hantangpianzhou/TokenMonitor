//! Read WorkBuddy's live session cookies from its own DevTools endpoint.
//!
//! WorkBuddy is an Electron app; started with `--remote-debugging-port=9222` it
//! exposes a standard Chrome DevTools Protocol endpoint on localhost. Asking
//! its renderer for `Network.getAllCookies` returns the session cookie **in
//! plain text** — no DPAPI, no AES-GCM, no file locks, and no need to quit the
//! client (its cookie DB is exclusively locked while running).
//!
//! ## The User-Agent matters as much as the cookie
//!
//! The billing gateway binds a session to the UA that created it. Measured on
//! this machine with the very same cookies:
//!
//! | UA | result |
//! |---|---|
//! | `... Edg/158.0.0.0` (browser) | `401 invalid_token` |
//! | `Mozilla/5.0 ... WorkBuddy/5.12.3 Chrome/138 ... Electron/37.10.3` | `200 code:0` |
//!
//! So the session carries its own UA and the caller must replay it verbatim.
//! (Conversely, a cookie pasted from the browser must be sent with the browser
//! UA — which is what the manual path keeps doing.)

use std::io::{Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::Value;

/// Cookies + UA recovered from the client's own devtools endpoint.
#[derive(Debug, Clone)]
pub struct WorkBuddySession {
    /// `name=value; name2=value2` for every `workbuddy.cn` cookie.
    pub cookie: String,
    /// The client's own User-Agent; must be replayed with `cookie`.
    pub user_agent: String,
}

/// Default port asked for in the launch shortcut.
pub const DEFAULT_PORT: u16 = 9222;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(6);

/// Cheap check used by the UI thread before deciding whether WorkBuddy has any
/// credential source at all (a full `discover` would block it longer).
pub fn is_available(port: u16) -> bool {
    ("127.0.0.1", port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .map(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok())
        .unwrap_or(false)
}

/// Discover a live session, or fail with a reason the caller can fall back on.
pub fn discover(port: u16) -> Result<WorkBuddySession> {
    let version_raw = http_get(port, "/json/version")
        .with_context(|| format!("端口 {port} 上没有 DevTools 服务"))?;
    let version: Value =
        serde_json::from_str(&version_raw).context("/json/version 不是合法 JSON")?;
    let user_agent = version["User-Agent"]
        .as_str()
        .ok_or_else(|| anyhow!("/json/version 缺少 User-Agent"))?
        .to_string();

    let list_raw = http_get(port, "/json/list").context("读取 /json/list 失败")?;
    let list: Value = serde_json::from_str(&list_raw).context("/json/list 不是合法 JSON")?;
    let page = list
        .as_array()
        .and_then(|targets| targets.iter().find(|t| t["type"] == "page"))
        .ok_or_else(|| anyhow!("DevTools 没有可用于取 cookie 的页面目标"))?;
    let ws_url = page["webSocketDebuggerUrl"]
        .as_str()
        .ok_or_else(|| anyhow!("页面目标缺少 webSocketDebuggerUrl"))?;

    let cookie = cookies_via_cdp(ws_url)?;
    Ok(WorkBuddySession { cookie, user_agent })
}

/// One blocking HTTP/1.1 GET against localhost, returning the body.
fn http_get(port: u16, path: &str) -> Result<String> {
    let mut stream = connect(port)?;
    // `write!` can emit a partial request and leave the server waiting; a
    // whole-buffer write is required here.
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .context("发送 HTTP 请求失败")?;
    let mut raw = Vec::new();
    let mut buf = vec![0u8; 8192];
    // DevTools replies with Content-Length but may keep the socket open, which
    // makes `read_to_end` block until the timeout. Read exactly the framed body.
    loop {
        let read = stream.read(&mut buf).context("读取 HTTP 响应失败")?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..read]);
        let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let header_end = pos + 4;
        let head = String::from_utf8_lossy(&raw[..header_end]);
        let content_length = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        });
        match content_length {
            Some(len) if raw.len() >= header_end + len => break,
            Some(_) => continue,
            // No framing header: assume one read carried everything.
            None => break,
        }
    }
    let raw = raw;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("响应缺少头部/正文分隔"))?;
    let status_ok = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .is_some_and(|code| code.starts_with('2'));
    if !status_ok {
        bail!("HTTP 状态异常：{}", head.lines().next().unwrap_or(""));
    }
    // DevTools answers with Content-Length; chunked is not used there.
    Ok(body.to_string())
}

fn connect(port: u16) -> Result<TcpStream> {
    let addr = ("127.0.0.1", port)
        .to_socket_addrs()
        .context("解析本地地址失败")?
        .next()
        .ok_or_else(|| anyhow!("无法解析 127.0.0.1:{port}"))?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .with_context(|| format!("连接 127.0.0.1:{port} 失败"))?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(stream)
}

/// Ask the renderer for all cookies and keep the `workbuddy.cn` ones.
fn cookies_via_cdp(ws_url: &str) -> Result<String> {
    let (mut socket, _response) =
        tungstenite::connect(ws_url).context("连接 DevTools WebSocket 失败")?;
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_mut() {
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
    }
    socket
        .send(tungstenite::Message::Text(
            r#"{"id":1,"method":"Network.getAllCookies","params":{}}"#.into(),
        ))
        .context("发送 CDP 命令失败")?;

    let deadline = Instant::now() + IO_TIMEOUT;
    let mut cookies: Option<Vec<Value>> = None;
    while cookies.is_none() && Instant::now() < deadline {
        let message = socket.read().context("读取 CDP 响应失败")?;
        let text = match message {
            tungstenite::Message::Text(text) => text,
            // Events (Network.* etc.) arrive interleaved; ignore them.
            _ => continue,
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if parsed["id"] != 1 {
            continue;
        }
        if let Some(err) = parsed.get("error") {
            bail!("CDP 返回错误：{err}");
        }
        let list = parsed["result"]["cookies"]
            .as_array()
            .ok_or_else(|| anyhow!("CDP 响应缺少 cookies"))?;
        cookies = Some(list.clone());
    }
    let _ = socket.close(None);

    let cookies = cookies.ok_or_else(|| anyhow!("CDP 未在超时前返回 cookie"))?;
    let mut pairs = Vec::new();
    for cookie in cookies {
        let domain = cookie["domain"].as_str().unwrap_or_default();
        // `workbuddy.link` is a different site and its session is unrelated.
        if !domain.contains("workbuddy.cn") {
            continue;
        }
        let name = cookie["name"].as_str().unwrap_or_default();
        let value = cookie["value"].as_str().unwrap_or_default();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        pairs.push(format!("{name}={value}"));
    }
    if pairs.is_empty() {
        bail!("DevTools 里没有 workbuddy.cn 的 cookie（客户端可能未登录）");
    }
    Ok(pairs.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_port_is_an_error_not_a_panic() {
        // Port 1 is never a DevTools endpoint on this machine.
        assert!(discover(1).is_err());
    }
}
