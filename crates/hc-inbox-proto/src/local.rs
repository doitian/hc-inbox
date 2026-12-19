//! The server's local socket: a Unix socket, or on Windows a named pipe.

use std::io;
use std::path::Path;

#[cfg(unix)]
pub type LocalStream = tokio::net::UnixStream;
#[cfg(windows)]
pub type LocalStream = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
pub async fn connect(path: &Path) -> io::Result<LocalStream> {
    tokio::net::UnixStream::connect(path).await
}

/// Opens the pipe, waiting while each of its instances is busy, and refuses it unless this user
/// serves it: pipe names are shared by every user, so another one could have taken it first.
#[cfg(windows)]
pub async fn connect(path: &Path) -> io::Result<LocalStream> {
    use std::time::{Duration, Instant};

    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

    const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

    if !crate::endpoint::is_pipe_path(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a named pipe, {}<name>",
                path.display(),
                crate::endpoint::PIPE_PREFIX
            ),
        ));
    }
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let client = loop {
        match ClientOptions::new().open(path) {
            Ok(client) => break client,
            Err(err)
                if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline => {}
            Err(err) => return Err(err),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    windows::check_served_by_this_user(&client)?;
    Ok(client)
}

#[cfg(windows)]
pub use windows::current_user_sid;

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::LocalStream;

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle is open and owned by this value.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The string SID (`S-1-5-21-…`) of the user this process runs as.
    pub fn current_user_sid() -> io::Result<String> {
        // SAFETY: the pseudo-handle of the current process needs no closing.
        process_user_sid(unsafe { GetCurrentProcess() })
    }

    pub fn check_served_by_this_user(client: &LocalStream) -> io::Result<()> {
        let mut pid = 0;
        // SAFETY: the client's handle is an open pipe for the call's duration.
        if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcess returns a handle we own, or null.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = Handle(process);
        let server = process_user_sid(process.0)?;
        if server != current_user_sid()? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("the pipe is served by another user ({server})"),
            ));
        }
        Ok(())
    }

    fn process_user_sid(process: HANDLE) -> io::Result<String> {
        let mut token = std::ptr::null_mut();
        // SAFETY: `process` is a valid process handle, and the token comes back owned.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        let mut len = 0;
        // SAFETY: a null buffer of length 0 only asks for the needed length.
        unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
        let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: the buffer holds `len` bytes, aligned for TOKEN_USER.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                len,
                &mut len,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetTokenInformation filled the buffer with a TOKEN_USER.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut text = std::ptr::null_mut();
        // SAFETY: `sid` points into `buffer`, which outlives the call; `text` comes back owned.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `text` is a NUL-terminated UTF-16 string, freed once with LocalFree.
        unsafe {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text as HLOCAL);
            Ok(sid)
        }
    }
}
