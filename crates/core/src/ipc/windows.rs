use std::ffi::CStr;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ClientOptions;
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidA;
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Use the account SID so different users and domains get distinct pipe names.
pub fn user_sid() -> io::Result<String> {
    #[repr(C)]
    struct UserInfo {
        user: TOKEN_USER,
        sid_storage: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut handle = null_mut();
    // The token is owned here. GetTokenInformation writes a TOKEN_USER and
    // points its SID into the trailing space of the same aligned buffer.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(handle);
        let mut info = std::mem::MaybeUninit::<UserInfo>::uninit();
        let mut size = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            info.as_mut_ptr().cast(),
            size_of::<UserInfo>() as u32,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut text = null_mut();
        if ConvertSidToStringSidA((*info.as_ptr()).user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let sid = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub(super) fn exchange(line: &str) -> Result<String> {
    let name = super::pipe_name(&user_sid()?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut pipe = loop {
                    match ClientOptions::new().open(&name) {
                        Ok(pipe) => break pipe,
                        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        Err(e) => return Err(e).context("cannot connect to the daemon"),
                    }
                };
                pipe.write_all(line.as_bytes()).await?;
                let mut reply = String::new();
                BufReader::new(pipe).read_line(&mut reply).await?;
                Ok(reply)
            })
            .await
            .context("daemon request timed out")?
        })
}
