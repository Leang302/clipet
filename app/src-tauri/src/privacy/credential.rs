//! Where the password verifier lives: `privacy-credential.bin` in the app data
//! directory. On Windows the bytes are sealed with DPAPI (`CryptProtectData`,
//! current-user scope), so the file is useless when copied to another account
//! or machine. Elsewhere the feature is unavailable, and the file holds the
//! verifier JSON as-is (still only a salted Argon2id hash, never a password).
//!
//! Writes go to a temp file and are renamed into place, so a crash mid-write
//! never leaves a half-written verifier behind.

use super::auth::Verifier;
use std::fs;
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "privacy-credential.bin";
/// Extra DPAPI entropy: a file sealed by another app for this user won't open.
#[cfg(windows)]
const ENTROPY: &[u8] = b"com.clipflow.app/screen-privacy/v1";

pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    pub fn new(data_dir: &Path) -> Self {
        CredentialStore { path: data_dir.join(FILE_NAME) }
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// `Ok(None)` when no password was ever set. A file that exists but can't
    /// be opened is an error, never "no password" (which would allow setting
    /// a fresh one over it).
    pub fn load(&self) -> Result<Option<Verifier>, String> {
        let sealed = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("couldn't read the password record: {e}")),
        };
        let plain = unseal(&sealed)?;
        serde_json::from_slice(&plain)
            .map(Some)
            .map_err(|_| "the password record is damaged".to_string())
    }

    pub fn save(&self, verifier: &Verifier) -> Result<(), String> {
        let plain = serde_json::to_vec(verifier).map_err(|e| e.to_string())?;
        let sealed = seal(&plain)?;
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, &sealed).map_err(|e| format!("couldn't save the password record: {e}"))?;
        fs::rename(&tmp, &self.path).map_err(|e| format!("couldn't save the password record: {e}"))
    }

    pub fn delete(&self) -> Result<(), String> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(windows))]
fn seal(plain: &[u8]) -> Result<Vec<u8>, String> {
    Ok(plain.to_vec())
}

#[cfg(not(windows))]
fn unseal(sealed: &[u8]) -> Result<Vec<u8>, String> {
    Ok(sealed.to_vec())
}

#[cfg(windows)]
fn seal(plain: &[u8]) -> Result<Vec<u8>, String> {
    dpapi(plain, true)
}

#[cfg(windows)]
fn unseal(sealed: &[u8]) -> Result<Vec<u8>, String> {
    dpapi(sealed, false)
}

#[cfg(windows)]
fn dpapi(input: &[u8], protect: bool) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    let data_in = CRYPT_INTEGER_BLOB { cbData: input.len() as u32, pbData: input.as_ptr() as *mut u8 };
    let entropy = CRYPT_INTEGER_BLOB { cbData: ENTROPY.len() as u32, pbData: ENTROPY.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the input blobs point at live slices for the duration of the
    // call; the output buffer is allocated by DPAPI, copied, then LocalFree'd.
    unsafe {
        let r = if protect {
            CryptProtectData(
                &data_in,
                windows::core::w!("Clipet screen privacy"),
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(&data_in, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        r.map_err(|_| {
            if protect {
                "Windows couldn't protect the password record.".to_string()
            } else {
                "Windows couldn't open the password record (it belongs to another user or is damaged).".to_string()
            }
        })?;
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::auth::{Cost, derive, matches};

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipet-privacy-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_and_delete() {
        let dir = temp_dir("cred");
        let store = CredentialStore::new(&dir);
        assert!(store.load().unwrap().is_none());
        let v = derive("password1", Cost::TEST).unwrap();
        store.save(&v).unwrap();
        let back = CredentialStore::new(&dir).load().unwrap().unwrap();
        assert!(matches(&back, "password1"));
        let raw = fs::read(dir.join(FILE_NAME)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("password1"));
        store.delete().unwrap();
        assert!(store.load().unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_record_is_an_error_not_absent() {
        let dir = temp_dir("damaged");
        fs::write(dir.join(FILE_NAME), b"garbage").unwrap();
        assert!(CredentialStore::new(&dir).load().is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
