//! Stable provenance for session snapshots. A boot ID changes on restart;
//! this key identifies the machine, user and canonical server socket instead.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub server_key: String,
}

impl Source {
    pub fn current(socket: &str) -> Result<Self, String> {
        let socket = Path::new(socket)
            .canonicalize()
            .map_err(|error| format!("resolving snapshot server socket: {error}"))?;
        let machine = machine_id()?;
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        use std::os::unix::ffi::OsStrExt;
        Ok(Self::from_parts(
            &machine,
            uid,
            socket.as_os_str().as_bytes(),
        ))
    }

    fn from_parts(machine: &[u8], uid: u32, socket: &[u8]) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"masil-session-source-v1\0");
        hash.update((machine.len() as u64).to_be_bytes());
        hash.update(machine);
        hash.update(uid.to_be_bytes());
        hash.update(socket);
        Self {
            server_key: format!("{:x}", hash.finalize()),
        }
    }

    pub fn valid(&self) -> bool {
        self.server_key.len() == 64
            && self
                .server_key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

#[cfg(target_os = "macos")]
fn machine_id() -> Result<Vec<u8>, String> {
    unsafe extern "C" {
        fn gethostuuid(id: *mut u8, wait: *const libc::timespec) -> libc::c_int;
    }
    let mut id = [0u8; 16];
    let wait = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: id is a writable uuid_t (16 bytes), and wait points to a valid
    // timespec for the duration of this call.
    let result = unsafe { gethostuuid(id.as_mut_ptr(), &wait) };
    if result != 0 || id == [0; 16] {
        return Err("cannot identify this machine for session storage".into());
    }
    Ok(id.to_vec())
}

#[cfg(target_os = "linux")]
fn machine_id() -> Result<Vec<u8>, String> {
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            let id = text.trim();
            if id.len() == 32
                && id.bytes().all(|b| b.is_ascii_hexdigit())
                && id.bytes().any(|b| b != b'0')
            {
                return Ok(id.to_ascii_lowercase().into_bytes());
            }
        }
    }
    Err("cannot identify this machine for session storage: missing machine-id".into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn machine_id() -> Result<Vec<u8>, String> {
    Err("automatic session storage identity is unsupported on this platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_survives_boots_but_separates_machines_users_and_sockets() {
        let key = Source::from_parts(b"host-a", 501, b"/tmp/socket-a");
        assert!(key.valid());
        assert_eq!(key, Source::from_parts(b"host-a", 501, b"/tmp/socket-a"));
        assert_ne!(key, Source::from_parts(b"host-b", 501, b"/tmp/socket-a"));
        assert_ne!(key, Source::from_parts(b"host-a", 502, b"/tmp/socket-a"));
        assert_ne!(key, Source::from_parts(b"host-a", 501, b"/tmp/socket-b"));
        assert!(
            !Source {
                server_key: "../other".into()
            }
            .valid()
        );
    }
}
