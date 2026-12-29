//! Overlapped Windows Named Pipe IPC server running on dedicated non-audio threads.
//!
//! Design invariants:
//! - Never contends with the real-time audio callback (telemetry is read from lock-free atomics).
//! - Uses `FILE_FLAG_OVERLAPPED` + a shared `stop_event` so `IpcServer::stop()` cancels pending
//!   I/O and joins every listener/client thread immediately before DLL unload.
//! - Supports multiple concurrent clients and live 30 Hz `SubscribeTelemetry` streaming.

use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use drypath_common::ipc::MAX_IPC_FRAME_BYTES;
use drypath_common::{
    DriverConfig, DriverStatus, EndpointInfo, IpcRequest, IpcResponse, PIPE_NAME, TelemetrySample,
};
use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows_core::PCWSTR;

use crate::wasapi::OwnedHandle;

const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
const TELEMETRY_PUSH_INTERVAL_MS: u32 = 33; // ~30 Hz

/// Callback interface implemented by the driver to serve IPC requests.
pub trait IpcHandler: Send + Sync + 'static {
    fn get_status(&self) -> DriverStatus;
    fn get_config(&self) -> DriverConfig;
    fn list_devices(&self) -> Result<Vec<EndpointInfo>, String>;
    fn apply_config(&self, config: DriverConfig) -> Result<(), String>;
    fn telemetry_sample(&self) -> TelemetrySample;
    fn reset_xruns(&self);
}

/// Running Named Pipe IPC server that cleanly shuts down on `stop()` or `Drop`.
pub struct IpcServer {
    stop_event: Arc<OwnedHandle>,
    accept_thread: Option<JoinHandle<()>>,
}

impl IpcServer {
    /// Starts the IPC server listening on the default DryPath Audio pipe (`PIPE_NAME`).
    pub fn start(handler: Arc<dyn IpcHandler>) -> Result<Self, String> {
        Self::start_on(PIPE_NAME, handler)
    }

    /// Starts the IPC server listening on a custom Windows Named Pipe path.
    pub fn start_on(pipe_name: &str, handler: Arc<dyn IpcHandler>) -> Result<Self, String> {
        let stop_event = Arc::new(OwnedHandle::new_event(true)?);
        let pipe_name_owned = pipe_name.to_string();

        // Create the first pipe instance synchronously so callers/clients can connect immediately
        // after `start_on()` returns without racing thread startup.
        let initial_pipe = create_pipe_instance(&pipe_name_owned)?;

        let listener_stop = Arc::clone(&stop_event);
        let accept_thread = thread::Builder::new()
            .name("drypath-ipc-server".to_string())
            .spawn(move || {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                    accept_loop(pipe_name_owned, initial_pipe, listener_stop, handler);
                }));
            })
            .map_err(|e| format!("Failed to spawn IPC accept thread: {e}"))?;

        Ok(Self {
            stop_event,
            accept_thread: Some(accept_thread),
        })
    }

    /// Signals shutdown, cancels all pending overlapped pipe I/O, and joins all IPC threads.
    pub fn stop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event.raw());
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[inline]
fn win32_code(err: &windows_core::Error) -> u32 {
    (err.code().0 as u32) & 0xFFFF
}

fn create_pipe_instance(pipe_name: &str) -> Result<OwnedHandle, String> {
    let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            None,
        )
    };
    if handle.is_invalid() {
        return Err(format!(
            "CreateNamedPipeW('{pipe_name}') failed: {}",
            windows_core::Error::from_thread()
        ));
    }
    Ok(OwnedHandle(handle))
}

fn wait_connect(pipe: HANDLE, stop_event: &OwnedHandle, connect_event: &OwnedHandle) -> bool {
    let _ = unsafe { ResetEvent(connect_event.raw()) };
    let mut ov = OVERLAPPED {
        hEvent: connect_event.raw(),
        ..Default::default()
    };

    match unsafe { ConnectNamedPipe(pipe, Some(&mut ov)) } {
        Ok(()) => true,
        Err(err) => {
            let code = win32_code(&err);
            if code == ERROR_PIPE_CONNECTED.0 {
                return true;
            }
            if code != ERROR_IO_PENDING.0 {
                return false;
            }
            let handles = [stop_event.raw(), connect_event.raw()];
            let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                // Cancel pending connect and wait for kernel acknowledgement before `ov` drops.
                unsafe {
                    let _ = CancelIoEx(pipe, Some(&ov));
                    let mut transferred = 0u32;
                    let _ = GetOverlappedResult(pipe, &ov, &mut transferred, true);
                }
                return false;
            }
            if wait.0 == WAIT_OBJECT_0.0 + 1 {
                let mut transferred = 0u32;
                return unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, false) }.is_ok();
            }
            false
        }
    }
}

fn accept_loop(
    pipe_name: String,
    initial_pipe: OwnedHandle,
    stop_event: Arc<OwnedHandle>,
    handler: Arc<dyn IpcHandler>,
) {
    let Ok(connect_event) = OwnedHandle::new_event(true) else {
        return;
    };

    let mut client_threads: Vec<JoinHandle<()>> = Vec::new();
    let mut next_pipe = Some(initial_pipe);

    loop {
        // Reap finished client threads so long-lived sessions don't accumulate handles.
        client_threads.retain(|h| !h.is_finished());

        let pipe = match next_pipe.take() {
            Some(p) => p,
            None => match create_pipe_instance(&pipe_name) {
                Ok(p) => p,
                Err(_) => break,
            },
        };

        if !wait_connect(pipe.raw(), &stop_event, &connect_event) {
            break;
        }

        // Pre-create the next pipe instance immediately so another client can connect without delay.
        next_pipe = create_pipe_instance(&pipe_name).ok();

        let client_stop = Arc::clone(&stop_event);
        let client_handler = Arc::clone(&handler);
        if let Ok(join) = thread::Builder::new()
            .name("drypath-ipc-client".to_string())
            .spawn(move || {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                    handle_client(pipe, client_stop, client_handler);
                }));
            })
        {
            client_threads.push(join);
        }
    }

    // Join all active client threads before exit so DLL unload is 100% safe.
    for handle in client_threads {
        let _ = handle.join();
    }
}

/// Writes `data` completely over an overlapped pipe, aborting cleanly if `stop_event` is signaled.
fn overlapped_write_all(
    pipe: HANDLE,
    stop_event: &OwnedHandle,
    write_event: &OwnedHandle,
    mut data: &[u8],
) -> bool {
    while !data.is_empty() {
        let _ = unsafe { ResetEvent(write_event.raw()) };
        let mut ov = OVERLAPPED {
            hEvent: write_event.raw(),
            ..Default::default()
        };

        let mut written = 0u32;
        match unsafe { WriteFile(pipe, Some(data), None, Some(&mut ov)) } {
            Ok(()) => {
                if unsafe { GetOverlappedResult(pipe, &ov, &mut written, false) }.is_err() {
                    return false;
                }
            }
            Err(err) if win32_code(&err) == ERROR_IO_PENDING.0 => {
                let handles = [stop_event.raw(), write_event.raw()];
                let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    unsafe {
                        let _ = CancelIoEx(pipe, Some(&ov));
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(pipe, &ov, &mut dummy, true);
                    }
                    return false;
                }
                if wait.0 != WAIT_OBJECT_0.0 + 1 {
                    return false;
                }
                if unsafe { GetOverlappedResult(pipe, &ov, &mut written, false) }.is_err() {
                    return false;
                }
            }
            Err(_) => return false,
        }

        if written == 0 {
            return false;
        }
        data = &data[written as usize..];
    }
    true
}

/// Reads `buf.len()` exact bytes over an overlapped pipe, aborting cleanly on `stop_event`.
fn overlapped_read_exact(
    pipe: HANDLE,
    stop_event: &OwnedHandle,
    read_event: &OwnedHandle,
    mut buf: &mut [u8],
) -> bool {
    while !buf.is_empty() {
        let _ = unsafe { ResetEvent(read_event.raw()) };
        let mut ov = OVERLAPPED {
            hEvent: read_event.raw(),
            ..Default::default()
        };

        let mut read = 0u32;
        match unsafe { ReadFile(pipe, Some(buf), None, Some(&mut ov)) } {
            Ok(()) => {
                if unsafe { GetOverlappedResult(pipe, &ov, &mut read, false) }.is_err() {
                    return false;
                }
            }
            Err(err) if win32_code(&err) == ERROR_IO_PENDING.0 => {
                let handles = [stop_event.raw(), read_event.raw()];
                let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    unsafe {
                        let _ = CancelIoEx(pipe, Some(&ov));
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(pipe, &ov, &mut dummy, true);
                    }
                    return false;
                }
                if wait.0 != WAIT_OBJECT_0.0 + 1 {
                    return false;
                }
                if unsafe { GetOverlappedResult(pipe, &ov, &mut read, false) }.is_err() {
                    return false;
                }
            }
            Err(_) => return false,
        }

        if read == 0 {
            return false;
        }
        buf = &mut buf[read as usize..];
    }
    true
}

fn write_response(
    pipe: HANDLE,
    stop_event: &OwnedHandle,
    write_event: &OwnedHandle,
    response: &IpcResponse,
) -> bool {
    let Ok(payload) = serde_json::to_vec(response) else {
        return false;
    };
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return false;
    }
    let len_bytes = (payload.len() as u32).to_le_bytes();
    overlapped_write_all(pipe, stop_event, write_event, &len_bytes)
        && overlapped_write_all(pipe, stop_event, write_event, &payload)
}

/// Reads the 4-byte length prefix while pushing periodic `Telemetry` frames whenever
/// `subscribed_telemetry` is enabled.
fn read_header_with_telemetry(
    pipe: HANDLE,
    stop_event: &OwnedHandle,
    read_event: &OwnedHandle,
    write_event: &OwnedHandle,
    subscribed_telemetry: bool,
    handler: &Arc<dyn IpcHandler>,
) -> Option<[u8; 4]> {
    let mut header = [0u8; 4];
    let mut filled = 0usize;

    while filled < 4 {
        let _ = unsafe { ResetEvent(read_event.raw()) };
        let mut ov = OVERLAPPED {
            hEvent: read_event.raw(),
            ..Default::default()
        };

        let mut read = 0u32;
        match unsafe { ReadFile(pipe, Some(&mut header[filled..]), None, Some(&mut ov)) } {
            Ok(()) => {
                if unsafe { GetOverlappedResult(pipe, &ov, &mut read, false) }.is_err() {
                    return None;
                }
            }
            Err(err) if win32_code(&err) == ERROR_IO_PENDING.0 => {
                let handles = [stop_event.raw(), read_event.raw()];
                loop {
                    let timeout = if subscribed_telemetry {
                        TELEMETRY_PUSH_INTERVAL_MS
                    } else {
                        INFINITE
                    };
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout) };
                    if wait == WAIT_OBJECT_0 {
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&ov));
                            let mut dummy = 0u32;
                            let _ = GetOverlappedResult(pipe, &ov, &mut dummy, true);
                        }
                        return None;
                    }
                    if wait == WAIT_TIMEOUT && subscribed_telemetry {
                        let sample = handler.telemetry_sample();
                        if !write_response(
                            pipe,
                            stop_event,
                            write_event,
                            &IpcResponse::Telemetry(sample),
                        ) {
                            unsafe {
                                let _ = CancelIoEx(pipe, Some(&ov));
                                let mut dummy = 0u32;
                                let _ = GetOverlappedResult(pipe, &ov, &mut dummy, true);
                            }
                            return None;
                        }
                        continue;
                    }
                    if wait.0 == WAIT_OBJECT_0.0 + 1 {
                        if unsafe { GetOverlappedResult(pipe, &ov, &mut read, false) }.is_err() {
                            return None;
                        }
                        break;
                    }
                    unsafe {
                        let _ = CancelIoEx(pipe, Some(&ov));
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(pipe, &ov, &mut dummy, true);
                    }
                    return None;
                }
            }
            Err(_) => return None,
        }

        if read == 0 {
            return None;
        }
        filled += read as usize;
    }

    Some(header)
}

fn handle_client(
    pipe: OwnedHandle,
    stop_event: Arc<OwnedHandle>,
    handler: Arc<dyn IpcHandler>,
) {
    let Ok(read_event) = OwnedHandle::new_event(true) else {
        return;
    };
    let Ok(write_event) = OwnedHandle::new_event(true) else {
        return;
    };

    let mut subscribed_telemetry = false;

    while let Some(header) = read_header_with_telemetry(
        pipe.raw(),
        &stop_event,
        &read_event,
        &write_event,
        subscribed_telemetry,
        &handler,
    ) {

        let payload_len = u32::from_le_bytes(header) as usize;
        if payload_len > MAX_IPC_FRAME_BYTES {
            let _ = write_response(
                pipe.raw(),
                &stop_event,
                &write_event,
                &IpcResponse::Error("IPC frame exceeds maximum allowed size".to_string()),
            );
            break;
        }

        let mut payload = vec![0u8; payload_len];
        if !overlapped_read_exact(pipe.raw(), &stop_event, &read_event, &mut payload) {
            break;
        }

        let request: IpcRequest = match serde_json::from_slice(&payload) {
            Ok(req) => req,
            Err(err) => {
                if !write_response(
                    pipe.raw(),
                    &stop_event,
                    &write_event,
                    &IpcResponse::Error(format!("Invalid IPC request: {err}")),
                ) {
                    break;
                }
                continue;
            }
        };

        let response = match request {
            IpcRequest::GetStatus => IpcResponse::Status(handler.get_status()),
            IpcRequest::GetConfig => IpcResponse::Config(handler.get_config()),
            IpcRequest::ListDevices => match handler.list_devices() {
                Ok(list) => IpcResponse::DeviceList(list),
                Err(err) => IpcResponse::Error(err),
            },
            IpcRequest::ApplyConfig(cfg) => match handler.apply_config(cfg) {
                Ok(()) => IpcResponse::Ack,
                Err(err) => IpcResponse::Error(err),
            },
            IpcRequest::SubscribeTelemetry(enable) => {
                subscribed_telemetry = enable;
                IpcResponse::Ack
            }
            IpcRequest::ResetXruns => {
                handler.reset_xruns();
                IpcResponse::Ack
            }
        };

        if !write_response(pipe.raw(), &stop_event, &write_event, &response) {
            break;
        }
    }

    unsafe {
        let _ = FlushFileBuffers(pipe.raw());
        let _ = DisconnectNamedPipe(pipe.raw());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use drypath_common::{AudioMode, EndpointDirection, IpcClient};

    use super::*;

    static TEST_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

    fn unique_test_pipe() -> String {
        let pid = std::process::id();
        let seq = TEST_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        format!(r"\\.\pipe\drypath-audio-ipc-test-{pid}-{seq}")
    }

    struct MockHandler {
        config: Mutex<DriverConfig>,
        applied_count: AtomicU64,
        xruns: AtomicU64,
    }

    impl MockHandler {
        fn new() -> Self {
            Self {
                config: Mutex::new(DriverConfig::default()),
                applied_count: AtomicU64::new(0),
                xruns: AtomicU64::new(3),
            }
        }
    }

    impl IpcHandler for MockHandler {
        fn get_status(&self) -> DriverStatus {
            let cfg = self.config.lock().unwrap();
            DriverStatus {
                active_host: Some("TestHost.exe".to_string()),
                streaming: true,
                negotiated_mode: cfg.mode,
                sample_rate: cfg.sample_rate,
                actual_period_frames: cfg.buffer_frames,
                input_latency_ms: 2.5,
                output_latency_ms: 4.0,
                xruns: self.xruns.load(Ordering::Relaxed),
                exclusive_released_for_idle: false,
                fallback_reason: None,
                active_profile: None,
                output_engine_latency_ms: 1.33,
                output_buffer_latency_ms: 2.67,
                input_engine_latency_ms: 1.0,
                input_buffer_latency_ms: 1.5,
                drift_ring_latency_ms: 0.0,
                drift_compensation_active: false,
            }
        }

        fn get_config(&self) -> DriverConfig {
            self.config.lock().unwrap().clone()
        }

        fn list_devices(&self) -> Result<Vec<EndpointInfo>, String> {
            Ok(vec![EndpointInfo {
                id: "dev-1".to_string(),
                name: "Mock DAC".to_string(),
                direction: EndpointDirection::Output,
                is_default: true,
                channels: 2,
                sample_rate: Some(48_000),
                min_period_frames: Some(128),
                default_period_frames: Some(480),
                max_period_frames: Some(480),
            }])
        }

        fn apply_config(&self, config: DriverConfig) -> Result<(), String> {
            *self.config.lock().unwrap() = config;
            self.applied_count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn telemetry_sample(&self) -> TelemetrySample {
            TelemetrySample {
                peak_in: 0.25,
                peak_out: 0.75,
                ring_fill_ratio: 0.5,
                drift_ppm: -12.5,
                ring_target_ratio: 0.25,
            }
        }

        fn reset_xruns(&self) {
            self.xruns.store(0, Ordering::Relaxed);
        }
    }

    #[test]
    fn rpc_round_trip_and_concurrent_clients() {
        let pipe_name = unique_test_pipe();
        let handler = Arc::new(MockHandler::new());
        let mut server =
            IpcServer::start_on(&pipe_name, Arc::clone(&handler) as Arc<dyn IpcHandler>)
                .expect("start server");

        let mut c1 = IpcClient::connect_to(&pipe_name, 1000).expect("connect c1");
        let mut c2 = IpcClient::connect_to(&pipe_name, 1000).expect("connect c2");

        let status = c1.get_status().expect("get_status");
        assert_eq!(status.active_host.as_deref(), Some("TestHost.exe"));
        assert!(status.streaming);
        assert_eq!(status.actual_period_frames, 128);

        let devices = c2.list_devices().expect("list_devices");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "Mock DAC");

        let mut new_cfg = c1.get_config().expect("get_config");
        new_cfg.mode = AudioMode::Exclusive;
        new_cfg.buffer_frames = 64;
        c1.apply_config(new_cfg.clone()).expect("apply_config");
        assert_eq!(handler.applied_count.load(Ordering::Relaxed), 1);

        let updated = c2.get_config().expect("get_config after apply");
        assert_eq!(updated, new_cfg);

        drop(c1);
        drop(c2);
        server.stop();
    }

    #[test]
    fn telemetry_subscription_streams_and_unsubscribes_cleanly() {
        let pipe_name = unique_test_pipe();
        let handler = Arc::new(MockHandler::new());
        let mut server =
            IpcServer::start_on(&pipe_name, Arc::clone(&handler) as Arc<dyn IpcHandler>)
                .expect("start server");

        let mut client = IpcClient::connect_to(&pipe_name, 1000).expect("connect");
        client.subscribe_telemetry(true).expect("subscribe");

        let frame = client.read_response().expect("read telemetry frame");
        match frame {
            IpcResponse::Telemetry(sample) => {
                assert!((sample.peak_in - 0.25).abs() < 1e-6);
                assert!((sample.peak_out - 0.75).abs() < 1e-6);
                assert!((sample.ring_fill_ratio - 0.5).abs() < 1e-6);
            }
            other => panic!("expected Telemetry frame, got {other:?}"),
        }

        // Unsubscribe and confirm a subsequent RPC still works on the same connection
        client
            .send_request(&IpcRequest::SubscribeTelemetry(false))
            .expect("send unsubscribe");
        loop {
            match client.read_response().expect("drain until ack") {
                IpcResponse::Telemetry(_) => continue,
                IpcResponse::Ack => break,
                other => panic!("unexpected response while unsubscribing: {other:?}"),
            }
        }

        let status = client.get_status().expect("get_status after unsubscribe");
        assert_eq!(status.xruns, 3);

        client.reset_xruns().expect("reset_xruns");
        let status_after = client.get_status().expect("get_status after reset_xruns");
        assert_eq!(status_after.xruns, 0);

        // Leave client open while stopping server to verify clean overlapped cancellation!
        server.stop();
        drop(client);
    }
}
