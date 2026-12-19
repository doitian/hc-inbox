//! The local socket on Windows: a named pipe that only this user, SYSTEM and Administrators can
//! open, and only from this machine.

use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use hc_inbox_proto::endpoint;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, HLOCAL, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

/// Accepts connections on the pipe, keeping one instance waiting for the next client.
pub struct PipeListener {
    path: PathBuf,
    security: SecurityDescriptor,
    next: NamedPipeServer,
}

impl PipeListener {
    /// Creates the pipe's first instance, which fails when another process has the name.
    pub fn bind(path: &Path) -> Result<Self> {
        if !endpoint::is_pipe_path(path) {
            bail!(
                "on Windows the socket must be a named pipe, {}<name>: {}",
                endpoint::PIPE_PREFIX,
                path.display()
            );
        }
        let security = SecurityDescriptor::for_this_user()?;
        let next = create(path, &security, true).map_err(|err| {
            if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                anyhow::anyhow!("another server is listening on {}", path.display())
            } else {
                anyhow::Error::new(err).context(format!("listen on {}", path.display()))
            }
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            security,
            next,
        })
    }
}

impl axum::serve::Listener for PipeListener {
    type Io = NamedPipeServer;
    type Addr = ();

    /// Cancel-safe: the waiting instance is only replaced once a client is connected to it.
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            if let Err(err) = self.next.connect().await {
                tracing::warn!("accept on {}: {err}", self.path.display());
                let _ = self.next.disconnect();
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            match create(&self.path, &self.security, false) {
                Ok(next) => return (std::mem::replace(&mut self.next, next), ()),
                Err(err) => {
                    tracing::warn!("create the next instance of {}: {err}", self.path.display());
                    let _ = self.next.disconnect();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(())
    }
}

fn create(path: &Path, security: &SecurityDescriptor, first: bool) -> io::Result<NamedPipeServer> {
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    };
    // SAFETY: the attributes and the descriptor they point to outlive the call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(path, (&raw mut attributes).cast::<c_void>())
    }
}

struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is immutable once built and freed only on drop.
unsafe impl Send for SecurityDescriptor {}
// SAFETY: as for Send; it is only read.
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    /// Full access for SYSTEM, Administrators and this user, and none for anyone else.
    fn for_this_user() -> Result<Self> {
        let sid = hc_inbox_proto::local::current_user_sid().context("find this user's SID")?;
        let sddl: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; the descriptor comes back owned, freed with LocalFree.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error()).context("build the pipe's security descriptor");
        }
        Ok(Self(descriptor))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0 as HLOCAL) };
    }
}
