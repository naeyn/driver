//! Caller roles on the socket (defence in depth, not containment).
//!
//! * At start the core writes a fresh random **caller token** to
//!   `<data_dir>/core.token` with user-only permissions (an owner-only, non-inherited
//!   ACL on Windows, mode 0600 on unix). A connection that sends it in `initialize`
//!   is a **user** client (shell, `driverctl`).
//! * Each backend process gets a per-session **bridge secret** in the environment of
//!   its `mcp-bridge` (via the MCP config). A connection that sends it is a **bridge**
//!   and may call only `bridge.*` for that session.
//! * Anything else may call only `initialize`.
//!
//! This keeps the agent's tools from driving the core through the socket with
//! guessable or ambient access (review outcome and permission answers belong to the
//! user). It does not contain a process that runs as the same OS user and can read
//! the user's files: the working agreement denies the agent's tools the token file,
//! but an allowed shell command can still read anything the user can.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use driver_proto::methods::{CallerRole, InitializeAuth};
use driver_proto::transport::token_file;
use driver_proto::SessionId;

/// What a connection may do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Role {
    #[default]
    Unauthenticated,
    User,
    Bridge(SessionId),
}

impl Role {
    pub fn proto(&self) -> CallerRole {
        match self {
            Role::Unauthenticated => CallerRole::Unauthenticated,
            Role::User => CallerRole::User,
            Role::Bridge(_) => CallerRole::Bridge,
        }
    }

    /// For logs.
    pub fn name(&self) -> &'static str {
        match self {
            Role::Unauthenticated => "unauthenticated",
            Role::User => "user",
            Role::Bridge(_) => "bridge",
        }
    }
}

/// A secret value whose `Debug` output is redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }
    pub fn generate() -> Secret {
        // Two v4 UUIDs: 244 random bits from the OS generator.
        Secret(format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Credentials of a running core.
pub struct Auth {
    token: Secret,
    bridges: Mutex<HashMap<SessionId, Secret>>,
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Auth").finish_non_exhaustive()
    }
}

impl Auth {
    pub fn new(token: Secret) -> Auth {
        Auth {
            token,
            bridges: Mutex::new(HashMap::new()),
        }
    }

    pub fn generate() -> Auth {
        Auth::new(Secret::generate())
    }

    pub fn token(&self) -> &Secret {
        &self.token
    }

    /// A new bridge secret for `session` (replaces the previous one).
    pub fn register_bridge(&self, session: &SessionId) -> Secret {
        let s = Secret::generate();
        self.bridges
            .lock()
            .unwrap()
            .insert(session.clone(), s.clone());
        s
    }

    pub fn forget_bridge(&self, session: &SessionId) {
        self.bridges.lock().unwrap().remove(session);
    }

    /// The role the credentials of an `initialize` call grant.
    pub fn role(&self, cred: &InitializeAuth) -> Role {
        if let Some(t) = cred.token.as_deref() {
            if ct_eq(t, self.token.expose()) {
                return Role::User;
            }
        }
        if let Some(b) = cred.bridge_secret.as_deref() {
            let bridges = self.bridges.lock().unwrap();
            let mut found = None;
            for (sid, s) in bridges.iter() {
                if ct_eq(b, s.expose()) {
                    found = Some(sid.clone());
                }
            }
            if let Some(sid) = found {
                return Role::Bridge(sid);
            }
        }
        Role::Unauthenticated
    }

    /// Write the token to `<root>/core.token` (user-only).
    pub fn write_token_file(&self, root: &Path) -> io::Result<PathBuf> {
        let path = token_file(root);
        write_private(&path, self.token.expose())?;
        Ok(path)
    }
}

/// Compare without an early exit.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Read the caller token from an app-data root.
pub fn read_token(root: &Path) -> Option<String> {
    let t = std::fs::read_to_string(token_file(root)).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Write `text` to `path` so that only the current user can read it: the file is
/// created and restricted under a temporary name, filled, then renamed into place.
/// When the file system cannot hold the restriction (e.g. no ACL support) the file is
/// still written and a warning is logged.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", &crate::util::uuid()[..8]));
    let result = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&tmp)?;
        drop(file);
        if let Err(e) = restrict_to_user(&tmp) {
            tracing::warn!(
                "cannot restrict {} to the current user: {e}",
                path.display()
            );
        }
        let mut file = std::fs::OpenOptions::new().write(true).open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Make a file readable and writable by the current user only.
#[cfg(unix)]
pub fn restrict_to_user(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// Make a file accessible by the current user only: a protected (non-inherited) DACL
/// with one full-access entry for the user of this process.
#[cfg(windows)]
pub fn restrict_to_user(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, GENERIC_ALL, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE,
        SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: plain Win32 calls; every buffer outlives the call that uses it, the token
    // handle is closed and the ACL freed on every path.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        // u64 elements keep the buffer aligned for TOKEN_USER.
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut len,
        );
        let err = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(err);
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL,
            grfAccessMode: SET_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: user.User.Sid as *mut u16,
            },
        };
        let mut acl: *mut ACL = std::ptr::null_mut();
        let rc = SetEntriesInAclW(1, &entry, std::ptr::null(), &mut acl);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let rc = SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null(),
        );
        LocalFree(acl.cast());
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn restrict_to_user(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles() {
        let a = Auth::new(Secret::new("t0k"));
        let sid = SessionId::new("s1");
        let b = a.register_bridge(&sid);
        let cred = |t: Option<&str>, s: Option<&str>| InitializeAuth {
            token: t.map(str::to_string),
            bridge_secret: s.map(str::to_string),
        };
        assert_eq!(a.role(&cred(Some("t0k"), None)), Role::User);
        assert_eq!(a.role(&cred(Some("t0x"), None)), Role::Unauthenticated);
        assert_eq!(a.role(&cred(None, None)), Role::Unauthenticated);
        assert_eq!(
            a.role(&cred(None, Some(b.expose()))),
            Role::Bridge(sid.clone())
        );
        // A new secret replaces the old one.
        let b2 = a.register_bridge(&sid);
        assert_eq!(a.role(&cred(None, Some(b.expose()))), Role::Unauthenticated);
        assert_eq!(
            a.role(&cred(None, Some(b2.expose()))),
            Role::Bridge(sid.clone())
        );
        a.forget_bridge(&sid);
        assert_eq!(
            a.role(&cred(None, Some(b2.expose()))),
            Role::Unauthenticated
        );
        assert_eq!(format!("{b2:?}"), "Secret(***)");
    }

    #[test]
    fn token_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let a = Auth::generate();
        let p = a.write_token_file(dir.path()).unwrap();
        assert_eq!(read_token(dir.path()).as_deref(), Some(a.token().expose()));
        assert_eq!(a.token().expose().len(), 64);
        // Rewriting replaces it.
        let b = Auth::generate();
        b.write_token_file(dir.path()).unwrap();
        assert_eq!(read_token(dir.path()).as_deref(), Some(b.token().expose()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            // icacls lists exactly one entry: the current user with full access.
            let out = std::process::Command::new("icacls")
                .arg(&p)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            let entries: Vec<&str> = text.lines().filter(|l| l.contains(":(")).collect();
            assert_eq!(entries.len(), 1, "{text}");
            assert!(entries[0].contains("(F)"), "{text}");
            assert!(!text.contains("(I)"), "inherited entries left: {text}");
        }
        let _ = p;
    }
}
