//! Read TeleAgent's own login token straight from its Electron profile.
//!
//! TeleAgent is an Electron app; on login it writes
//! `users/<id>/app-auth/token.json` with `"scheme": "safe_storage"`. The token
//! is `base64("v10" || nonce || AES-256-GCM(key, token))`, and the key is
//! `os_crypt.encrypted_key` from `Local State`, itself wrapped by DPAPI.
//!
//! Both layers unwrap only as the same Windows user on the same machine — the
//! exact guarantee our own locally-stored credentials already rely on. Nothing
//! leaves the computer, and the result never touches the network here; the
//! caller sends it only to `agent.teleai.com.cn`.
//!
//! The token decrypts to a bearer-style string plus a metadata JSON holding
//! `tokenExpiresAt` / `absoluteExpiresAt`; those are surfaced so the caller can
//! fall back to manual credentials (or ask the user to sign in again) instead of
//! hammering the API with a dead token.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};

/// A credential recovered from TeleAgent's own profile.
#[derive(Debug, Clone)]
pub struct LocalCredential {
    /// Raw `x-token` value (already trimmed of the JSON string decoration).
    pub token: String,
    /// Numeric user id, taken from the profile directory name (`v1_public_<id>`).
    pub user_id: String,
    /// Expiry advertised by the token metadata, when present.
    pub expires_at: Option<DateTime<Utc>>,
}

impl LocalCredential {
    /// Whether the token still looks usable at `now`.
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|e| e > now)
    }
}

/// Locate the Electron profile root for TeleAgent.
fn profile_root() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let root = home.join(".local").join("share").join("TeleAgent");
    root.is_dir().then_some(root)
}

/// Unwrap the profile's Chromium `os_crypt` key through DPAPI.
fn crypto_key(root: &Path) -> Result<Vec<u8>> {
    let state_path = root.join("Local State");
    let raw = std::fs::read_to_string(&state_path)
        .with_context(|| format!("读取 {} 失败", state_path.display()))?;
    let state: Value = serde_json::from_str(&raw).context("Local State 不是合法 JSON")?;
    let encoded = state["os_crypt"]["encrypted_key"]
        .as_str()
        .ok_or_else(|| anyhow!("Local State 缺少 os_crypt.encrypted_key"))?;
    let blob = B64
        .decode(encoded)
        .context("os_crypt.encrypted_key 不是 base64")?;
    let blob = blob
        .strip_prefix(b"DPAPI")
        .ok_or_else(|| anyhow!("os_crypt.encrypted_key 不是 DPAPI 格式"))?;
    let key = dpapi_unprotect(blob)
        .ok_or_else(|| anyhow!("DPAPI 解密失败（需同一 Windows 用户，可能凭据已损坏）"))?;
    if key.len() != 32 {
        bail!("解出的 AES key 长度异常：{}", key.len());
    }
    Ok(key)
}

/// Newest `users/*/app-auth/token.json`, yielding the user id from the folder.
fn newest_token_file(root: &Path) -> Result<(String, PathBuf)> {
    let users_dir = root.join("users");
    let entries = std::fs::read_dir(&users_dir)
        .with_context(|| format!("读取 {} 失败", users_dir.display()))?;
    let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let token = dir.join("app-auth").join("token.json");
        if !token.is_file() {
            continue;
        }
        let Ok(meta) = token.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        // Folder name is `v1_public_<numeric id>`; keep the id part.
        let user_id = name.strip_prefix("v1_public_").unwrap_or(&name).to_string();
        if best.as_ref().is_none_or(|(t, _, _)| modified > *t) {
            best = Some((modified, user_id, token));
        }
    }
    let (_, user_id, path) =
        best.ok_or_else(|| anyhow!("TeleAgent 未登录（找不到 token.json）"))?;
    Ok((user_id, path))
}

/// Decrypt one `v10`/`v11` safeStorage blob into its plaintext string.
fn decrypt_v10(key: &[u8], encoded: &str) -> Result<String> {
    let blob = B64.decode(encoded).context("密文字段不是 base64")?;
    let payload = blob
        .strip_prefix(b"v10")
        .or_else(|| blob.strip_prefix(b"v11"))
        .ok_or_else(|| anyhow!("密文不是 v10/v11 格式"))?;
    if payload.len() < 12 + 16 {
        bail!("密文长度不足（{} 字节）", payload.len());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("AES key 无效"))?;
    let nonce = Nonce::from_slice(&payload[..12]);
    let plain = cipher
        .decrypt(nonce, &payload[12..])
        .map_err(|_| anyhow!("AES-GCM 解密失败（key 与密文不匹配）"))?;
    String::from_utf8(plain).context("解密结果不是 UTF-8")
}

/// Read the newest logged-in TeleAgent credential from this machine.
pub fn discover() -> Result<LocalCredential> {
    let root = profile_root().ok_or_else(|| anyhow!("未找到 TeleAgent 数据目录"))?;
    let key = crypto_key(&root)?;
    let (user_id, token_path) = newest_token_file(&root)?;

    let raw = std::fs::read_to_string(&token_path)
        .with_context(|| format!("读取 {} 失败", token_path.display()))?;
    let doc: Value = serde_json::from_str(&raw).context("token.json 不是合法 JSON")?;

    let encrypted = doc["encrypted"].as_bool().unwrap_or(true);
    let token = if encrypted {
        decrypt_v10(
            &key,
            doc["encryptedToken"]
                .as_str()
                .ok_or_else(|| anyhow!("token.json 缺少 encryptedToken"))?,
        )?
    } else {
        doc["token"]
            .as_str()
            .ok_or_else(|| anyhow!("token.json 既无 encryptedToken 也无 token"))?
            .to_string()
    };

    let expires_at = match doc.get("encryptedMeta").and_then(Value::as_str) {
        Some(blob) => {
            let text = decrypt_v10(&key, blob)?;
            let meta: Value = serde_json::from_str(&text).context("token 元数据不是合法 JSON")?;
            parse_time(&meta["absoluteExpiresAt"]).or_else(|| parse_time(&meta["tokenExpiresAt"]))
        }
        None => None,
    };

    Ok(LocalCredential {
        token: token.trim().trim_matches('"').to_string(),
        user_id,
        expires_at,
    })
}

/// Convert an epoch (seconds or milliseconds) or an RFC 3339 string to UTC.
fn parse_time(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(n) = value.as_i64() {
        return epoch_to_utc(n);
    }
    if let Some(text) = value.as_str() {
        if let Ok(n) = text.parse::<i64>() {
            return epoch_to_utc(n);
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    None
}

fn epoch_to_utc(n: i64) -> Option<DateTime<Utc>> {
    // Anything past ~1973 in milliseconds exceeds 1e11 seconds; treat larger
    // values as milliseconds so both encodings land on the right date.
    let secs = if n > 100_000_000_000 { n / 1000 } else { n };
    Utc.timestamp_opt(secs, 0).single()
}

/// Thin wrapper over the Windows DPAPI: both directions share one `DataBlob`
/// layout and one set of FFI declarations.
#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            descr: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            descr: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    /// Copy the API's LocalAlloc'd output blob, free it, and return the bytes.
    fn take_output(output: DataBlob) -> Option<Vec<u8>> {
        if output.pb_data.is_null() {
            return None;
        }
        // SAFETY: on success the API hands back a LocalAlloc'd buffer of
        // `cb_data` bytes, which we copy before freeing it.
        let bytes = unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) };
        let result = bytes.to_vec();
        unsafe { LocalFree(output.pb_data as *mut c_void) };
        Some(result)
    }

    /// DPAPI-encrypt `plaintext` for the current Windows user.
    pub(super) fn protect(plaintext: &[u8]) -> Option<Vec<u8>> {
        if plaintext.is_empty() {
            return None;
        }
        let input = DataBlob {
            cb_data: plaintext.len() as u32,
            pb_data: plaintext.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        // SAFETY: `input` points at a live buffer; the API fills `output` with
        // a LocalAlloc'd buffer we copy then free.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &mut output,
            )
        };
        if ok == 0 {
            return None;
        }
        take_output(output)
    }

    /// DPAPI-decrypt a blob produced by [`protect`] as the same user.
    pub(super) fn unprotect(blob: &[u8]) -> Option<Vec<u8>> {
        if blob.is_empty() {
            return None;
        }
        let input = DataBlob {
            cb_data: blob.len() as u32,
            pb_data: blob.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        // SAFETY: see `protect`.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &mut output,
            )
        };
        if ok == 0 {
            return None;
        }
        take_output(output)
    }
}

#[cfg(windows)]
fn dpapi_unprotect(blob: &[u8]) -> Option<Vec<u8>> {
    dpapi::unprotect(blob)
}

/// DPAPI only exists on Windows; elsewhere the feature simply reports "absent".
#[cfg(not(windows))]
fn dpapi_unprotect(_blob: &[u8]) -> Option<Vec<u8>> {
    None
}

/// Storage marker distinguishing a DPAPI-wrapped token (`TM1` || blob) from a
/// legacy plaintext value.
const TOKEN_MARKER: &[u8] = b"TM1";

/// Wrap `plaintext` for storage in local settings: `TM1` || DPAPI blob.
/// Returns `None` on non-Windows or DPAPI failure; callers fall back to
/// plaintext storage so the credential still works.
#[cfg(windows)]
pub(crate) fn dpapi_protect(plaintext: &[u8]) -> Option<Vec<u8>> {
    if plaintext.is_empty() {
        return None;
    }
    let blob = dpapi::protect(plaintext)?;
    let mut result = Vec::with_capacity(blob.len() + TOKEN_MARKER.len());
    result.extend_from_slice(TOKEN_MARKER);
    result.extend_from_slice(&blob);
    Some(result)
}

/// DPAPI protect on non-Windows is unavailable; return `None`.
#[cfg(not(windows))]
pub(crate) fn dpapi_protect(_plaintext: &[u8]) -> Option<Vec<u8>> {
    None
}

/// How a stored token blob (already base64-decoded by the caller) should be
/// interpreted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoredToken {
    /// No `TM1` marker: a legacy plaintext token written before encryption.
    Plaintext,
    /// `TM1`-prefixed and successfully DPAPI-unwrapped.
    Decrypted(Vec<u8>),
    /// `TM1`-prefixed but unwrapping failed (wrong Windows user, copied
    /// profile, corrupt value). Callers must not treat the ciphertext as a
    /// usable token.
    Unreadable,
}

/// Classify and unwrap a stored token blob: only `TM1`-prefixed blobs are
/// DPAPI ciphertext; anything else is legacy plaintext.
pub(crate) fn unwrap_stored_blob(bytes: &[u8]) -> StoredToken {
    match bytes.strip_prefix(TOKEN_MARKER) {
        Some(blob) => match dpapi_unprotect(blob) {
            Some(plain) => StoredToken::Decrypted(plain),
            None => StoredToken::Unreadable,
        },
        None => StoredToken::Plaintext,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_handles_seconds_and_milliseconds() {
        let secs = 1_798_000_000i64;
        let as_ms = secs * 1000;
        assert_eq!(epoch_to_utc(secs), epoch_to_utc(as_ms));
        assert_eq!(epoch_to_utc(secs).unwrap().timestamp(), secs);
    }

    #[test]
    fn parse_time_accepts_rfc3339() {
        let v = Value::String("2026-12-11T03:00:00Z".into());
        assert_eq!(parse_time(&v).unwrap().timestamp(), 1_796_958_000);
    }

    #[test]
    fn v10_blob_roundtrips_through_aes_gcm() {
        let key = [7u8; 32];
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce_bytes = [3u8; 12];
        let nonce = Nonce::from_slice(&nonce_bytes);
        let sealed = cipher.encrypt(nonce, &b"hello-token"[..]).unwrap();
        let mut blob = b"v10".to_vec();
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&sealed);
        let encoded = B64.encode(&blob);
        assert_eq!(decrypt_v10(&key, &encoded).unwrap(), "hello-token");
    }

    #[test]
    fn wrong_key_is_rejected() {
        let key = [7u8; 32];
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce_bytes = [3u8; 12];
        let sealed = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), &b"x"[..])
            .unwrap();
        let mut blob = b"v10".to_vec();
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&sealed);
        let encoded = B64.encode(&blob);
        assert!(decrypt_v10(&[8u8; 32], &encoded).is_err());
    }

    #[test]
    fn plaintext_tokens_are_rejected_as_v10() {
        let key = [0u8; 32];
        let encoded = B64.encode(b"raw-token-not-encrypted");
        assert!(decrypt_v10(&key, &encoded).is_err());
    }

    #[test]
    fn tm1_marker_separates_ciphertext_from_legacy_plaintext() {
        assert_eq!(unwrap_stored_blob(b"raw-token"), StoredToken::Plaintext);
        assert_eq!(unwrap_stored_blob(b"TM1garbage"), StoredToken::Unreadable);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_protect_roundtrips_through_unwrap() {
        let wrapped = dpapi_protect(b"hello-token").unwrap();
        assert!(wrapped.starts_with(b"TM1"));
        assert_eq!(
            unwrap_stored_blob(&wrapped),
            StoredToken::Decrypted(b"hello-token".to_vec())
        );
    }
}
