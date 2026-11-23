//! Secrets of external MCP servers in the OS keychain.
//!
//! Windows: Credential Manager, generic credentials with the target name
//! `driver/mcp/<NAME>` (visible under "Windows Credentials"). Other platforms are not
//! supported yet: every operation fails with a clear error.
//!
//! Values are write-only from the outside: the RPC sets, deletes and reports whether a
//! secret exists; only the connection code reads values, to substitute `${secret:NAME}`
//! placeholders in env and header values. Values are never logged or put in events.
//!
//! `DRIVER_SECRET_STORE=memory` keeps secrets in process memory instead (tests; the
//! integration tests set it so they never touch the real keychain).

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

/// Environment switch for the in-memory store.
pub const STORE_ENV: &str = "DRIVER_SECRET_STORE";
/// Keychain target name prefix.
pub const TARGET_PREFIX: &str = "driver/mcp/";

pub trait SecretStore: Send + Sync {
    fn set(&self, name: &str, value: &str) -> Result<(), String>;
    fn get(&self, name: &str) -> Result<Option<String>, String>;
    /// Deleting a secret that does not exist is not an error.
    fn delete(&self, name: &str) -> Result<(), String>;
    fn exists(&self, name: &str) -> Result<bool, String> {
        Ok(self.get(name)?.is_some())
    }
}

/// The process's store: the keychain, or memory with `DRIVER_SECRET_STORE=memory`.
pub fn store() -> &'static dyn SecretStore {
    static STORE: OnceLock<Box<dyn SecretStore>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            if std::env::var(STORE_ENV).ok().as_deref() == Some("memory") {
                Box::new(MemoryStore::default())
            } else {
                Box::new(Keychain)
            }
        })
        .as_ref()
}

/// Letters, digits, `_`, `-`, `.`; 1 to 64 characters.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

pub fn target_name(name: &str) -> String {
    format!("{TARGET_PREFIX}{name}")
}

const OPEN: &str = "${secret:";

/// Every `${secret:NAME}` in `text`, in order, without duplicates.
pub fn references(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(OPEN) {
        let after = &rest[i + OPEN.len()..];
        let Some(end) = after.find('}') else { break };
        let name = &after[..end];
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
        rest = &after[end + 1..];
    }
    out
}

/// Replace every `${secret:NAME}` in `text` with the secret's value. Fails naming the
/// secrets that are not set (or not valid names); never includes a value in the error.
pub fn resolve(
    text: &str,
    lookup: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut missing: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(OPEN) {
        out.push_str(&rest[..i]);
        let after = &rest[i + OPEN.len()..];
        let Some(end) = after.find('}') else {
            return Err("unterminated ${secret:...} placeholder".into());
        };
        let name = &after[..end];
        if !valid_name(name) {
            return Err(format!("invalid secret name {name:?}"));
        }
        match lookup(name)? {
            Some(v) => out.push_str(&v),
            None => {
                if !missing.iter().any(|m| m == name) {
                    missing.push(name.to_string());
                }
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    if missing.is_empty() {
        Ok(out)
    } else {
        Err(format!(
            "secret{} not set: {} (set {} in Connections)",
            if missing.len() == 1 { "" } else { "s" },
            missing.join(", "),
            if missing.len() == 1 { "it" } else { "them" }
        ))
    }
}

/// Secrets in process memory.
#[derive(Default)]
pub struct MemoryStore {
    map: Mutex<BTreeMap<String, String>>,
}

impl SecretStore for MemoryStore {
    fn set(&self, name: &str, value: &str) -> Result<(), String> {
        self.map
            .lock()
            .unwrap()
            .insert(name.to_string(), value.to_string());
        Ok(())
    }
    fn get(&self, name: &str) -> Result<Option<String>, String> {
        Ok(self.map.lock().unwrap().get(name).cloned())
    }
    fn delete(&self, name: &str) -> Result<(), String> {
        self.map.lock().unwrap().remove(name);
        Ok(())
    }
}

/// The OS keychain.
pub struct Keychain;

#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND};
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn write(target: &str, value: &str) -> Result<(), String> {
        let mut t = wide(target);
        let mut user = wide("driver");
        let blob = value.as_bytes();
        if blob.len() > 5 * 512 {
            return Err("secret too long (at most 2560 bytes)".into());
        }
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: t.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_ptr() as *mut u8,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: user.as_mut_ptr(),
            ..Default::default()
        };
        // SAFETY: every pointer in `cred` outlives the call; CredWriteW copies them.
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            return Err(format!("Credential Manager refused the secret (error {e})"));
        }
        Ok(())
    }

    pub fn read(target: &str) -> Result<Option<String>, String> {
        let t = wide(target);
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `t` is NUL-terminated; on success `p` points to a buffer we free.
        let ok = unsafe { CredReadW(t.as_ptr(), CRED_TYPE_GENERIC, 0, &mut p) };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            if e == ERROR_NOT_FOUND {
                return Ok(None);
            }
            return Err(format!("cannot read from Credential Manager (error {e})"));
        }
        // SAFETY: `p` is valid until CredFree; the blob has CredentialBlobSize bytes.
        let value = unsafe {
            let c = &*p;
            let bytes = if c.CredentialBlob.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
            };
            let v = String::from_utf8_lossy(bytes).into_owned();
            CredFree(p as *const _);
            v
        };
        Ok(Some(value))
    }

    pub fn delete(target: &str) -> Result<(), String> {
        let t = wide(target);
        // SAFETY: `t` is NUL-terminated.
        let ok = unsafe { CredDeleteW(t.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            if e == ERROR_NOT_FOUND {
                return Ok(());
            }
            return Err(format!("cannot delete from Credential Manager (error {e})"));
        }
        Ok(())
    }
}

#[cfg(windows)]
impl SecretStore for Keychain {
    fn set(&self, name: &str, value: &str) -> Result<(), String> {
        win::write(&target_name(name), value)
    }
    fn get(&self, name: &str) -> Result<Option<String>, String> {
        win::read(&target_name(name))
    }
    fn delete(&self, name: &str) -> Result<(), String> {
        win::delete(&target_name(name))
    }
}

#[cfg(not(windows))]
const UNSUPPORTED: &str =
    "secrets need the OS keychain, which is only supported on Windows so far";

#[cfg(not(windows))]
impl SecretStore for Keychain {
    fn set(&self, _name: &str, _value: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    fn get(&self, _name: &str) -> Result<Option<String>, String> {
        Err(UNSUPPORTED.into())
    }
    fn delete(&self, _name: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_resolve_from_the_store() {
        let s = MemoryStore::default();
        s.set("TOKEN", "abc").unwrap();
        let lookup = |n: &str| s.get(n);
        assert_eq!(
            resolve("Bearer ${secret:TOKEN}", &lookup).unwrap(),
            "Bearer abc"
        );
        assert_eq!(resolve("plain", &lookup).unwrap(), "plain");
        assert_eq!(
            resolve("${secret:TOKEN}-${secret:TOKEN}", &lookup).unwrap(),
            "abc-abc"
        );
        let e = resolve("x ${secret:MISSING} ${secret:OTHER}", &lookup).unwrap_err();
        assert!(e.contains("MISSING, OTHER"), "{e}");
        assert!(resolve("${secret:TOKEN", &lookup).is_err());
        assert!(resolve("${secret:bad name}", &lookup).is_err());
        assert_eq!(
            references("a ${secret:A} b ${secret:B} ${secret:A}"),
            vec!["A".to_string(), "B".to_string()]
        );
    }

    #[test]
    fn errors_never_carry_values() {
        let s = MemoryStore::default();
        s.set("A", "s3cret-value").unwrap();
        let lookup = |n: &str| s.get(n);
        let e = resolve("${secret:A} ${secret:B}", &lookup).unwrap_err();
        assert!(!e.contains("s3cret"), "{e}");
    }

    #[test]
    fn names() {
        assert!(valid_name("GITHUB_TOKEN"));
        assert!(valid_name("a.b-c"));
        assert!(!valid_name(""));
        assert!(!valid_name("a b"));
        assert!(!valid_name(&"x".repeat(65)));
        assert_eq!(target_name("X"), "driver/mcp/X");
    }

    /// Round trip through the real Credential Manager with a unique name, removed
    /// again.
    #[cfg(windows)]
    #[test]
    fn credential_manager_round_trip() {
        let name = format!("driver-core-test-{}", std::process::id());
        let k = Keychain;
        k.set(&name, "value-1").unwrap();
        assert_eq!(k.get(&name).unwrap().as_deref(), Some("value-1"));
        k.set(&name, "value-2").unwrap();
        assert_eq!(k.get(&name).unwrap().as_deref(), Some("value-2"));
        k.delete(&name).unwrap();
        assert_eq!(k.get(&name).unwrap(), None);
        k.delete(&name).unwrap();
    }
}
