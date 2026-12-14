use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::ptr::null_mut;

use anyhow::{Context, Result};
use stream_idle_core::ipc;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorA, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

pub struct Listener {
    _state_lock: File,
    name: String,
    acl: CString,
    pending: NamedPipeServer,
}

fn instance(name: &str, acl: &CString, first: bool) -> io::Result<NamedPipeServer> {
    // The DACL grants access only to this user's SID. The OS copies the
    // descriptor during pipe creation, then its LocalAlloc buffer can be freed.
    unsafe {
        let mut descriptor = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorA(
            acl.as_ptr().cast(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let pipe = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut attrs).cast());
        LocalFree(descriptor);
        pipe
    }
}

pub fn bind() -> Result<Listener> {
    // Keep exclusive ownership of points.csv and its rotation for this state directory.
    // Closing the file releases the lock, including after a crash.
    let path = stream_idle_core::config::state_dir()?.join("daemon.lock");
    let state_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(&path)
        .with_context(|| {
            format!(
                "cannot lock {} (is another stream-idled running?)",
                path.display()
            )
        })?;
    let sid = ipc::user_sid()?;
    let name = ipc::pipe_name(&sid);
    let acl = CString::new(format!("D:P(A;;GA;;;{sid})"))?;
    let pending = instance(&name, &acl, true)
        .context("cannot create the control pipe (is another stream-idled running?)")?;
    Ok(Listener {
        _state_lock: state_lock,
        name,
        acl,
        pending,
    })
}

impl Listener {
    pub async fn accept(&mut self) -> Result<NamedPipeServer> {
        self.pending.connect().await?;
        let next = instance(&self.name, &self.acl, false)?;
        Ok(std::mem::replace(&mut self.pending, next))
    }
}
