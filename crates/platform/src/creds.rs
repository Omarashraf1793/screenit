//! Windows Credential Manager storage for API keys so they are never kept in plaintext
//! inside `settings.json`.

#![allow(unsafe_code)]

use screenit_engine::settings::SecretStore;
use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
use windows_sys::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};

const TARGET_PREFIX: &str = "screenIt/";
const MAX_SECRET_BYTES: usize = 16_384;

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn target_name(key: &str) -> Vec<u16> {
    wide_nul(&format!("{TARGET_PREFIX}{key}"))
}

pub struct WinCredStore;

impl SecretStore for WinCredStore {
    fn get(&self, key: &str) -> Option<String> {
        let target = target_name(key);
        let mut ptr: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `target` is NUL-terminated UTF-16 and `ptr` is a valid out-pointer.
        let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) };
        if ok == 0 || ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` was populated by CredReadW and is freed with CredFree before return.
        let value = unsafe {
            let cred = &*ptr;
            let len = cred.CredentialBlobSize as usize;
            let res = if !cred.CredentialBlob.is_null()
                && len > 0
                && len <= MAX_SECRET_BYTES
                && len % 2 == 0
            {
                let bytes = std::slice::from_raw_parts(cred.CredentialBlob, len);
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .collect();
                Some(String::from_utf16_lossy(&units))
            } else {
                None
            };
            CredFree(ptr.cast());
            res
        };
        value.filter(|s| !s.is_empty())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        if value.is_empty() {
            return self.delete(key);
        }
        let mut target = target_name(key);
        let mut user = wide_nul("screenIt");
        let mut blob: Vec<u8> = value
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        if blob.len() > MAX_SECRET_BYTES {
            return Err("credential exceeds maximum length".into());
        }
        let Ok(blob_len) = u32::try_from(blob.len()) else {
            return Err("credential length overflow".into());
        };
        // SAFETY: all pointers reference live vectors that outlive CredWriteW; FILETIME zero is valid.
        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: unsafe { std::mem::zeroed() },
            CredentialBlobSize: blob_len,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };
        // SAFETY: `cred` and its pointed buffers remain valid for the duration of the call.
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok == 0 {
            // SAFETY: reads thread-local last error immediately after CredWriteW failed.
            let code = unsafe { GetLastError() };
            return Err(format!("CredWriteW failed (error {code})"));
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        let target = target_name(key);
        // SAFETY: `target` is NUL-terminated UTF-16.
        let ok = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            // SAFETY: reads thread-local last error immediately after CredDeleteW failed.
            let code = unsafe { GetLastError() };
            if code != ERROR_NOT_FOUND {
                return Err(format!("CredDeleteW failed (error {code})"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_credential_round_trip() {
        let store = WinCredStore;
        let key = format!("test.key.{}", std::process::id());
        let _ = store.delete(&key);
        assert_eq!(store.get(&key), None);
        store.set(&key, "sk-test-secret-12345").expect("set");
        assert_eq!(store.get(&key).as_deref(), Some("sk-test-secret-12345"));
        store.set(&key, "").expect("clear");
        assert_eq!(store.get(&key), None);
        store.delete(&key).expect("delete missing");
    }
}
