//! Process-local driver lifetime markers used by the out-of-process tray helper.
//!
//! Each initialized driver owns a handle to its host's named event. The last
//! release (or a process crash) destroys the event without depending on IPC or
//! code running during DLL unload. The helper only opens markers briefly.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE,
    WaitForSingleObject,
};
use windows_core::{PCWSTR, Result};

pub const TRAY_WINDOW_CLASS: &str = "DryPath.Tray.v1";
pub const TRAY_REGISTER_HOST: u32 = 0x8001; // WM_APP + 1

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn host_event_name(pid: u32) -> Vec<u16> {
    wide(&format!("Local\\DryPath.Tray.Host.v1.{pid}"))
}

pub struct TrayHost {
    _event: OwnedHandle,
}

impl TrayHost {
    pub fn new() -> Result<Self> {
        let name = host_event_name(std::process::id());
        let event = unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr()))? };
        Ok(Self {
            _event: unsafe { OwnedHandle::from_raw_handle(event.0) },
        })
    }
}

pub fn host_is_alive(pid: u32) -> bool {
    let name = host_event_name(pid);
    match unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
        Ok(event) => {
            // Never retain this handle: doing so would keep a released host alive.
            drop(unsafe { OwnedHandle::from_raw_handle(event.0) });
            true
        }
        Err(_) => false,
    }
}

/// Serializes tray startup and shutdown across helpers, never the audio thread.
pub struct TrayGate(OwnedHandle);

impl TrayGate {
    pub fn acquire(timeout_ms: u32) -> Result<Option<Self>> {
        let name = wide("Local\\DryPath.Tray.Gate.v1");
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr()))? };
        let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Some(Self(owned)))
        } else {
            Ok(None)
        }
    }
}

impl Drop for TrayGate {
    fn drop(&mut self) {
        let _ = unsafe { ReleaseMutex(HANDLE(self.0.as_raw_handle())) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_marker_lives_until_last_driver_release() {
        let pid = std::process::id();
        assert!(!host_is_alive(pid));
        let first = TrayHost::new().expect("first driver marker");
        let second = TrayHost::new().expect("second driver marker");
        assert!(host_is_alive(pid));
        drop(first);
        assert!(host_is_alive(pid));
        drop(second);
        assert!(!host_is_alive(pid));
    }
}
