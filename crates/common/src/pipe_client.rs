//! Windows Named Pipe IPC client for communicating with `ferric_audio.dll`.

use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
    OPEN_EXISTING,
};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows_core::PCWSTR;

use crate::config::DriverConfig;
use crate::constants::PIPE_NAME;
use crate::ipc::{
    DriverStatus, EndpointInfo, IpcRequest, IpcResponse, read_frame, write_frame,
};

/// Synchronous Named Pipe client communicating via length-prefixed JSON frames.
pub struct IpcClient {
    pipe: File,
}

impl IpcClient {
    /// Connects to the default Ferric Audio driver Named Pipe (`PIPE_NAME`).
    pub fn connect(timeout_ms: u32) -> io::Result<Self> {
        Self::connect_to(PIPE_NAME, timeout_ms)
    }

    /// Connects to an arbitrary Windows Named Pipe path, retrying briefly on `ERROR_PIPE_BUSY`.
    pub fn connect_to(pipe_name: &str, timeout_ms: u32) -> io::Result<Self> {
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);

        loop {
            let res = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            };

            match res {
                Ok(handle) => {
                    let pipe = unsafe { File::from_raw_handle(handle.0) };
                    return Ok(Self { pipe });
                }
                Err(err) => {
                    let win32_code = (err.code().0 as u32) & 0xFFFF;
                    if win32_code == ERROR_FILE_NOT_FOUND.0 {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("Driver IPC pipe '{pipe_name}' is not active"),
                        ));
                    }
                    if win32_code == ERROR_PIPE_BUSY.0 {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                format!("Timed out waiting for busy IPC pipe '{pipe_name}'"),
                            ));
                        }
                        let rem_ms = deadline
                            .saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, u32::MAX as u128) as u32;
                        let waited = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), rem_ms) };
                        if waited.as_bool() {
                            continue;
                        }
                    }
                    return Err(io::Error::other(format!(
                        "Failed to open IPC pipe '{pipe_name}': {err}"
                    )));
                }
            }
        }
    }

    /// Sends one framed request without waiting for a response.
    pub fn send_request(&mut self, request: &IpcRequest) -> io::Result<()> {
        write_frame(&mut self.pipe, request)
    }

    /// Reads the next framed response from the server.
    pub fn read_response(&mut self) -> io::Result<IpcResponse> {
        read_frame(&mut self.pipe)
    }

    /// Sends a request and returns the immediate response frame.
    pub fn request(&mut self, request: &IpcRequest) -> io::Result<IpcResponse> {
        self.send_request(request)?;
        self.read_response()
    }

    pub fn get_status(&mut self) -> io::Result<DriverStatus> {
        match self.request(&IpcRequest::GetStatus)? {
            IpcResponse::Status(status) => Ok(status),
            IpcResponse::Error(msg) => Err(io::Error::other(msg)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected response to GetStatus: {other:?}"),
            )),
        }
    }

    pub fn get_config(&mut self) -> io::Result<DriverConfig> {
        match self.request(&IpcRequest::GetConfig)? {
            IpcResponse::Config(cfg) => Ok(cfg),
            IpcResponse::Error(msg) => Err(io::Error::other(msg)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected response to GetConfig: {other:?}"),
            )),
        }
    }

    pub fn list_devices(&mut self) -> io::Result<Vec<EndpointInfo>> {
        match self.request(&IpcRequest::ListDevices)? {
            IpcResponse::DeviceList(list) => Ok(list),
            IpcResponse::Error(msg) => Err(io::Error::other(msg)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected response to ListDevices: {other:?}"),
            )),
        }
    }

    pub fn apply_config(&mut self, config: DriverConfig) -> io::Result<()> {
        match self.request(&IpcRequest::ApplyConfig(config))? {
            IpcResponse::Ack => Ok(()),
            IpcResponse::Error(msg) => Err(io::Error::other(msg)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected response to ApplyConfig: {other:?}"),
            )),
        }
    }

    pub fn subscribe_telemetry(&mut self, enable: bool) -> io::Result<()> {
        match self.request(&IpcRequest::SubscribeTelemetry(enable))? {
            IpcResponse::Ack => Ok(()),
            IpcResponse::Error(msg) => Err(io::Error::other(msg)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected response to SubscribeTelemetry: {other:?}"),
            )),
        }
    }

    pub fn reset_xruns(&mut self) -> io::Result<()> {
        match self.request(&IpcRequest::ResetXruns)? {
            IpcResponse::Ack => Ok(()),
            IpcResponse::Error(msg) => Err(io::Error::other(msg)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected response to ResetXruns: {other:?}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_nonexistent_pipe_returns_not_found() {
        let err = IpcClient::connect_to(r"\\.\pipe\ferric-audio-does-not-exist-test", 50)
            .err()
            .expect("expected error for missing pipe");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
