//! System keyring entries for the signed-in session and saved accounts.
//! Legacy publishing-key entries remain accessible for older clients.

use crate::{Error, Result};

#[cfg(not(any(target_os = "ios", target_os = "android")))]
const SERVICE: &str = "rustudio";
const API_KEY_USER: &str = "roblox-open-cloud-api-key";
/// Left behind by OAuth sign-in before the cookie session; removed on sight.
const OLD_OAUTH_USER: &str = "roblox-oauth-tokens";

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn entry(user: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, user)
        .map_err(|e| Error(format!("system keyring unavailable: {e}")))
}

#[cfg(all(any(target_os = "ios", target_os = "android"), not(test)))]
fn mobile_secret_path(user: &str) -> std::path::PathBuf {
    let base = std::env::var_os("HOME")
        .map(|h| {
            let p = std::path::PathBuf::from(h);
            if cfg!(target_os = "ios") {
                p.join("Library/Application Support")
            } else {
                p.join("data")
            }
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let safe: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    base.join("rustudio").join("secrets").join(safe)
}

/// The secret stored for `user` under service `rustudio`, if any. Raw
/// bytes, so Windows (which stores a password as UTF-16) fits twice as much.
#[cfg(all(not(test), not(any(target_os = "ios", target_os = "android"))))]
pub(crate) fn load(user: &str) -> Result<Option<Vec<u8>>> {
    match entry(user)?.get_secret() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(not(test), not(any(target_os = "ios", target_os = "android"))))]
pub(crate) fn save(user: &str, secret: &[u8]) -> Result<()> {
    entry(user)?.set_secret(secret)?;
    Ok(())
}

#[cfg(all(not(test), not(any(target_os = "ios", target_os = "android"))))]
pub(crate) fn delete(user: &str) -> Result<()> {
    match entry(user)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(not(test), any(target_os = "ios", target_os = "android")))]
pub(crate) fn load(user: &str) -> Result<Option<Vec<u8>>> {
    let p = mobile_secret_path(user);
    match std::fs::read(&p) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(not(test), any(target_os = "ios", target_os = "android")))]
pub(crate) fn save(user: &str, secret: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let p = mobile_secret_path(user);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&p, secret)?;
    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

#[cfg(all(not(test), any(target_os = "ios", target_os = "android")))]
pub(crate) fn delete(user: &str) -> Result<()> {
    let p = mobile_secret_path(user);
    match std::fs::remove_file(&p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
thread_local! {
    /// Tests keep the entries in memory (per test thread) instead of the
    /// person's keyring.
    static MEMORY: std::cell::RefCell<std::collections::HashMap<String, Vec<u8>>> =
        Default::default();
}

#[cfg(test)]
pub(crate) fn load(user: &str) -> Result<Option<Vec<u8>>> {
    Ok(MEMORY.with(|m| m.borrow().get(user).cloned()))
}

#[cfg(test)]
pub(crate) fn save(user: &str, secret: &[u8]) -> Result<()> {
    MEMORY.with(|m| m.borrow_mut().insert(user.to_string(), secret.to_vec()));
    Ok(())
}

#[cfg(test)]
pub(crate) fn delete(user: &str) -> Result<()> {
    MEMORY.with(|m| m.borrow_mut().remove(user));
    Ok(())
}

pub struct PublishKeyStore;

#[cfg(not(any(target_os = "ios", target_os = "android")))]
impl PublishKeyStore {
    fn entry(user: &str) -> Result<keyring::Entry> {
        entry(user)
    }

    pub fn save(key: &str) -> Result<()> {
        Self::entry(API_KEY_USER)?.set_password(key.trim())?;
        Ok(())
    }

    /// The saved publishing key, if any.
    pub fn load() -> Result<Option<String>> {
        match Self::entry(API_KEY_USER)?.get_password() {
            Ok(s) => Ok(Some(s).filter(|k| !k.trim().is_empty())),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn clear() -> Result<()> {
        match Self::entry(API_KEY_USER)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Deletes the OAuth tokens an older rustudio saved.
    pub fn forget_oauth_tokens() {
        if let Ok(e) = Self::entry(OLD_OAUTH_USER) {
            let _ = e.delete_credential();
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "android"))]
impl PublishKeyStore {
    pub fn save(key: &str) -> Result<()> {
        save(API_KEY_USER, key.trim().as_bytes())
    }

    /// The saved publishing key, if any.
    pub fn load() -> Result<Option<String>> {
        let Some(bytes) = load(API_KEY_USER)? else {
            return Ok(None);
        };
        let s = String::from_utf8_lossy(&bytes).into_owned();
        Ok(Some(s).filter(|k| !k.trim().is_empty()))
    }

    pub fn clear() -> Result<()> {
        delete(API_KEY_USER)
    }

    /// Deletes the OAuth tokens an older rustudio saved.
    pub fn forget_oauth_tokens() {
        let _ = delete(OLD_OAUTH_USER);
    }
}
