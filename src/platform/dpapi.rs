//! Windows DPAPI protect/unprotect, shared by every provider that reads an
//! Electron `os_crypt` key or decrypts locally stored credentials.
//!
//! Both `collector::teleagent_local` (TeleAgent's token) and
//! `core::credits::qwenwork` (QwenWork's `auth-v2.dat` / `Local State`) rely on
//! the exact same guarantee: the data was encrypted for the current Windows
//! user on this machine, so only that user can unwrap it. Nothing is sent over
//! the network from this module.

#[cfg(windows)]
mod sys {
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

/// Wrap `plaintext` for local storage. Returns `None` on non-Windows or on
/// DPAPI failure.
pub fn dpapi_protect(plaintext: &[u8]) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        sys::protect(plaintext)
    }
    #[cfg(not(windows))]
    {
        let _ = plaintext;
        None
    }
}

/// Unwrap a DPAPI blob produced by [`dpapi_protect`] or by Chromium's
/// `os_crypt.encrypted_key`. Returns `None` on non-Windows or on failure.
pub fn dpapi_unprotect(blob: &[u8]) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        sys::unprotect(blob)
    }
    #[cfg(not(windows))]
    {
        let _ = blob;
        None
    }
}
