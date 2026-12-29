//! Windows WASAPI device hot-plug monitoring (`IMMNotificationClient`) and debounced
//! `kAsioResetRequest` dispatcher.
//!
//! Threading & safety invariants:
//! - `IMMNotificationClient` COM callbacks run on Windows' MMDevApi thread pool and MUST NEVER
//!   block, call back into `IMMDeviceEnumerator`, or invoke ASIO host callbacks directly.
//! - Audio threads (`render_thread_main` / `capture_thread_main`) MUST NEVER invoke
//!   `asioMessage(kAsioResetRequest)` synchronously (a host calling `IASIO::stop()` would deadlock
//!   joining the audio thread).
//! - Instead, both paths signal a lock-free [`ResetTrigger`]. A dedicated background dispatcher
//!   thread debounces rapid notification bursts (e.g., USB unplug firing state + default + removal
//!   events within milliseconds) and invokes `asioMessage(kAsioResetRequest)` outside all locks.

use std::ffi::c_void;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use drypath_common::win_com::create_device_enumerator;
use drypath_common::{InputSource, parse_input_source};
use windows::Win32::Foundation::{PROPERTYKEY, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMNotificationClient,
    IMMNotificationClient_Impl, PKEY_AudioEngine_DeviceFormat, eCapture, eConsole, eRender,
};
use windows::Win32::System::Threading::{SetEvent, WaitForMultipleObjects, WaitForSingleObject};
use windows_core::{PCWSTR, implement};

use crate::asio_abi::{K_ASIO_RESET_REQUEST, K_ASIO_SELECTOR_SUPPORTED};
use crate::ffi_guard;
use crate::wasapi::{ComGuard, OwnedHandle};

/// Signature of Steinberg's `AsioCallbacks::asio_message` host callback.
pub type AsioMessageFn = unsafe extern "C" fn(i32, i32, *mut c_void, *mut f64) -> i32;

/// Coalesces bursts of OS hot-plug notifications into a single `kAsioResetRequest`.
const DEFAULT_DEBOUNCE_MS: u32 = 75;

/// Snapshot of configured vs. currently active endpoint IDs monitored by the hot-plug watcher.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchedEndpoints {
    /// Configured playback endpoint ID (`None` tracks Windows' default `eConsole` render device).
    pub config_output_id: Option<String>,
    /// Configured capture endpoint ID (`None` disables capture).
    pub config_input_id: Option<String>,
    /// Concrete WASAPI endpoint ID currently opened for playback.
    pub active_output_id: Option<String>,
    /// Concrete WASAPI endpoint ID currently opened for capture.
    pub active_input_id: Option<String>,
}

/// Normalized audio endpoint event evaluated against [`WatchedEndpoints`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent<'a> {
    StateChanged { device_id: &'a str, active: bool },
    Added { device_id: &'a str },
    Removed { device_id: &'a str },
    DefaultRenderChanged { new_default_id: Option<&'a str> },
    DefaultCaptureChanged { new_default_id: Option<&'a str> },
    FormatChanged { device_id: &'a str },
}

#[inline]
fn opt_id_eq(a: Option<&str>, b: &str) -> bool {
    a.is_some_and(|x| x.eq_ignore_ascii_case(b))
}

#[inline]
fn opt_opt_id_eq(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        (None, None) => true,
        _ => false,
    }
}

/// Pure decision predicate determining whether an OS endpoint event affects our active or
/// configured devices and therefore warrants a host `kAsioResetRequest`.
pub fn should_trigger_reset(event: &DeviceEvent<'_>, watched: &WatchedEndpoints) -> bool {
    let input_source = parse_input_source(watched.config_input_id.as_deref());
    let configured_input_raw_id = input_source.raw_endpoint_id();

    match *event {
        DeviceEvent::StateChanged { device_id, active } => {
            if !active {
                // Active endpoint was unplugged, disabled, or removed.
                opt_id_eq(watched.active_output_id.as_deref(), device_id)
                    || opt_id_eq(watched.active_input_id.as_deref(), device_id)
            } else {
                // Explicitly configured device came back online while we weren't using it.
                let preferred_out_returned = opt_id_eq(watched.config_output_id.as_deref(), device_id)
                    && !opt_id_eq(watched.active_output_id.as_deref(), device_id);
                let preferred_in_returned = opt_id_eq(configured_input_raw_id, device_id)
                    && !opt_id_eq(watched.active_input_id.as_deref(), device_id);
                preferred_out_returned || preferred_in_returned
            }
        }
        DeviceEvent::Removed { device_id } => {
            opt_id_eq(watched.active_output_id.as_deref(), device_id)
                || opt_id_eq(watched.active_input_id.as_deref(), device_id)
        }
        DeviceEvent::Added { device_id } => {
            let preferred_out_added = opt_id_eq(watched.config_output_id.as_deref(), device_id)
                && !opt_id_eq(watched.active_output_id.as_deref(), device_id);
            let preferred_in_added = opt_id_eq(configured_input_raw_id, device_id)
                && !opt_id_eq(watched.active_input_id.as_deref(), device_id);
            preferred_out_added || preferred_in_added
        }
        DeviceEvent::DefaultRenderChanged { new_default_id } => {
            // Follow Windows default playback changes when output follows default OR loopback
            // input is set to `loopback:default`.
            let output_follows_default = watched.config_output_id.is_none()
                && !opt_opt_id_eq(watched.active_output_id.as_deref(), new_default_id);
            let loopback_follows_default = input_source == InputSource::LoopbackDefault
                && !opt_opt_id_eq(watched.active_input_id.as_deref(), new_default_id);
            output_follows_default || loopback_follows_default
        }
        DeviceEvent::DefaultCaptureChanged { .. } => {
            // Capture is either disabled (`None`), pinned to an explicit endpoint ID, or loopback.
            false
        }
        DeviceEvent::FormatChanged { device_id } => {
            opt_id_eq(watched.active_output_id.as_deref(), device_id)
                || opt_id_eq(watched.active_input_id.as_deref(), device_id)
        }
    }
}

/// Sends `kAsioResetRequest` to the host DAW if it advertises support.
///
/// Must NEVER be called while holding driver locks, from MMCSS audio threads, or from inside an
/// `IMMNotificationClient` COM callback.
pub fn send_host_reset_request(msg_cb: AsioMessageFn) {
    unsafe {
        let supported = msg_cb(
            K_ASIO_SELECTOR_SUPPORTED,
            K_ASIO_RESET_REQUEST,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if supported == 1 {
            let _ = msg_cb(
                K_ASIO_RESET_REQUEST,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
    }
}

/// Non-blocking, cloneable handle for signaling a debounced `kAsioResetRequest`.
/// Safe to invoke from real-time audio threads and COM notification callbacks.
#[derive(Clone)]
pub struct ResetTrigger {
    reset_event: Arc<OwnedHandle>,
    reset_pending: Arc<AtomicBool>,
}

impl ResetTrigger {
    pub fn notify(&self) {
        if !self.reset_pending.swap(true, Ordering::AcqRel) {
            unsafe {
                let _ = SetEvent(self.reset_event.raw());
            }
        }
    }
}

struct WatcherState {
    endpoints: WatchedEndpoints,
    asio_message_cb: Option<AsioMessageFn>,
}

struct HotplugShared {
    state: Mutex<WatcherState>,
    trigger: ResetTrigger,
}

impl HotplugShared {
    fn handle_event(&self, event: DeviceEvent<'_>) {
        let should_reset = self
            .state
            .lock()
            .map(|s| should_trigger_reset(&event, &s.endpoints))
            .unwrap_or(false);
        if should_reset {
            self.trigger.notify();
        }
    }
}

fn pcwstr_to_opt_string(ptr: &PCWSTR) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { ptr.to_string() }.ok().filter(|s| !s.is_empty())
}

#[implement(IMMNotificationClient)]
struct DryPathNotificationClient {
    shared: Arc<HotplugShared>,
}

impl IMMNotificationClient_Impl for DryPathNotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        ffi_guard(Ok(()), || {
            if let Some(id) = pcwstr_to_opt_string(pwstrdeviceid) {
                self.shared.handle_event(DeviceEvent::StateChanged {
                    device_id: &id,
                    active: dwnewstate == DEVICE_STATE_ACTIVE,
                });
            }
            Ok(())
        })
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        ffi_guard(Ok(()), || {
            if let Some(id) = pcwstr_to_opt_string(pwstrdeviceid) {
                self.shared
                    .handle_event(DeviceEvent::Added { device_id: &id });
            }
            Ok(())
        })
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        ffi_guard(Ok(()), || {
            if let Some(id) = pcwstr_to_opt_string(pwstrdeviceid) {
                self.shared
                    .handle_event(DeviceEvent::Removed { device_id: &id });
            }
            Ok(())
        })
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows_core::Result<()> {
        ffi_guard(Ok(()), || {
            // DryPath opens default endpoints with `eConsole`; ignore duplicate `eMultimedia` /
            // `eCommunications` notifications Windows emits alongside it.
            if role != eConsole {
                return Ok(());
            }
            let new_id = pcwstr_to_opt_string(pwstrdefaultdeviceid);
            if flow == eRender {
                self.shared
                    .handle_event(DeviceEvent::DefaultRenderChanged {
                        new_default_id: new_id.as_deref(),
                    });
            } else if flow == eCapture {
                self.shared
                    .handle_event(DeviceEvent::DefaultCaptureChanged {
                        new_default_id: new_id.as_deref(),
                    });
            }
            Ok(())
        })
    }

    fn OnPropertyValueChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        key: &PROPERTYKEY,
    ) -> windows_core::Result<()> {
        ffi_guard(Ok(()), || {
            if key.fmtid == PKEY_AudioEngine_DeviceFormat.fmtid
                && key.pid == PKEY_AudioEngine_DeviceFormat.pid
                && let Some(id) = pcwstr_to_opt_string(pwstrdeviceid)
            {
                self.shared
                    .handle_event(DeviceEvent::FormatChanged { device_id: &id });
            }
            Ok(())
        })
    }
}

/// Owns the background `IMMNotificationClient` registration and debounced reset dispatcher thread.
pub struct HotplugWatcher {
    stop_event: Arc<OwnedHandle>,
    shared: Arc<HotplugShared>,
    thread: Option<JoinHandle<()>>,
}

impl HotplugWatcher {
    /// Starts the background hot-plug watcher and registers `IMMNotificationClient` synchronously
    /// before returning.
    pub fn start(
        endpoints: WatchedEndpoints,
        asio_message_cb: Option<AsioMessageFn>,
    ) -> Result<Self, String> {
        Self::start_with_debounce(endpoints, asio_message_cb, DEFAULT_DEBOUNCE_MS)
    }

    fn start_with_debounce(
        endpoints: WatchedEndpoints,
        asio_message_cb: Option<AsioMessageFn>,
        debounce_ms: u32,
    ) -> Result<Self, String> {
        let stop_event = Arc::new(OwnedHandle::new_event(true)?);
        let reset_event = Arc::new(OwnedHandle::new_event(false)?);
        let reset_pending = Arc::new(AtomicBool::new(false));

        let shared = Arc::new(HotplugShared {
            state: Mutex::new(WatcherState {
                endpoints,
                asio_message_cb,
            }),
            trigger: ResetTrigger {
                reset_event: Arc::clone(&reset_event),
                reset_pending: Arc::clone(&reset_pending),
            },
        });

        let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let thread_stop = Arc::clone(&stop_event);
        let thread_reset = Arc::clone(&reset_event);
        let thread_pending = Arc::clone(&reset_pending);
        let thread_shared = Arc::clone(&shared);

        let handle = thread::Builder::new()
            .name("drypath-hotplug-watcher".to_string())
            .spawn(move || {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                    hotplug_thread_main(
                        thread_stop,
                        thread_reset,
                        thread_pending,
                        thread_shared,
                        debounce_ms,
                        startup_tx,
                    );
                }));
            })
            .map_err(|e| format!("Failed to spawn hotplug watcher thread: {e}"))?;

        match startup_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_event,
                shared,
                thread: Some(handle),
            }),
            Ok(Err(err)) => {
                unsafe {
                    let _ = SetEvent(stop_event.raw());
                }
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                unsafe {
                    let _ = SetEvent(stop_event.raw());
                }
                let _ = handle.join();
                Err("Hotplug watcher thread exited unexpectedly during startup".to_string())
            }
        }
    }

    /// Returns a lock-free trigger handle that audio threads can invoke on stream invalidation.
    pub fn reset_trigger(&self) -> ResetTrigger {
        self.shared.trigger.clone()
    }

    /// Updates the watched configured/active endpoint IDs (e.g., after `init` or `apply_config`).
    pub fn update_endpoints(&self, endpoints: WatchedEndpoints) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.endpoints = endpoints;
        }
    }

    /// Updates the host's `asioMessage` callback pointer (set in `createBuffers`, cleared in
    /// `disposeBuffers`).
    pub fn set_asio_message_cb(&self, cb: Option<AsioMessageFn>) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.asio_message_cb = cb;
        }
    }

    /// Unregisters `IMMNotificationClient` and joins the background watcher thread cleanly.
    pub fn stop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event.raw());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HotplugWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn hotplug_thread_main(
    stop_event: Arc<OwnedHandle>,
    reset_event: Arc<OwnedHandle>,
    reset_pending: Arc<AtomicBool>,
    shared: Arc<HotplugShared>,
    debounce_ms: u32,
    startup_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let Ok(_com) = ComGuard::new_mta() else {
        let _ = startup_tx.send(Err("Hotplug thread CoInitializeEx failed".to_string()));
        return;
    };

    let enumerator = match create_device_enumerator() {
        Ok(e) => e,
        Err(e) => {
            let _ = startup_tx.send(Err(format!("Hotplug {e}")));
            return;
        }
    };

    let client: IMMNotificationClient = DryPathNotificationClient {
        shared: Arc::clone(&shared),
    }
    .into();

    if let Err(e) = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
        let _ = startup_tx.send(Err(format!(
            "RegisterEndpointNotificationCallback failed: {e}"
        )));
        return;
    }

    let _ = startup_tx.send(Ok(()));

    let handles = [stop_event.raw(), reset_event.raw()];
    loop {
        let wait = unsafe { WaitForMultipleObjects(&handles, false, 500) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if wait == WAIT_TIMEOUT {
            continue;
        }
        if wait.0 != WAIT_OBJECT_0.0 + 1 {
            break;
        }

        // Debounce burst notifications; wake immediately if shutting down.
        if debounce_ms > 0 {
            let stop_wait = unsafe { WaitForSingleObject(stop_event.raw(), debounce_ms) };
            if stop_wait == WAIT_OBJECT_0 {
                break;
            }
        }

        // Clear pending flag BEFORE invoking host callback so subsequent hot-plug events aren't missed.
        if !reset_pending.swap(false, Ordering::AcqRel) {
            continue;
        }

        let cb = shared
            .state
            .lock()
            .ok()
            .and_then(|s| s.asio_message_cb);

        if let Some(msg_cb) = cb {
            send_host_reset_request(msg_cb);
        }
    }

    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) };
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn should_trigger_reset_matrix() {
        let following_default = WatchedEndpoints {
            config_output_id: None,
            config_input_id: Some("cap-1".to_string()),
            active_output_id: Some("out-default-A".to_string()),
            active_input_id: Some("cap-1".to_string()),
        };

        // Active output or input unplugged / disabled / removed -> reset (case-insensitive)
        assert!(should_trigger_reset(
            &DeviceEvent::StateChanged {
                device_id: "OUT-DEFAULT-A",
                active: false,
            },
            &following_default,
        ));
        assert!(should_trigger_reset(
            &DeviceEvent::Removed { device_id: "cap-1" },
            &following_default,
        ));
        // Unrelated device unplugged -> ignore
        assert!(!should_trigger_reset(
            &DeviceEvent::StateChanged {
                device_id: "some-other-dac",
                active: false,
            },
            &following_default,
        ));
        // Default render switched while following default -> reset
        assert!(should_trigger_reset(
            &DeviceEvent::DefaultRenderChanged {
                new_default_id: Some("out-default-B"),
            },
            &following_default,
        ));
        // Default render notified with same active device -> ignore
        assert!(!should_trigger_reset(
            &DeviceEvent::DefaultRenderChanged {
                new_default_id: Some("out-default-a"),
            },
            &following_default,
        ));
        // Default capture change -> ignored (capture is either disabled or pinned)
        assert!(!should_trigger_reset(
            &DeviceEvent::DefaultCaptureChanged {
                new_default_id: Some("cap-2"),
            },
            &following_default,
        ));
        // Format change on active endpoint -> reset; unrelated -> ignore
        assert!(should_trigger_reset(
            &DeviceEvent::FormatChanged {
                device_id: "out-default-A",
            },
            &following_default,
        ));
        assert!(!should_trigger_reset(
            &DeviceEvent::FormatChanged {
                device_id: "other-device",
            },
            &following_default,
        ));

        // Pinned output ignores Windows default render switch, but reacts when pinned device returns
        let pinned_fallback = WatchedEndpoints {
            config_output_id: Some("usb-dac".to_string()),
            config_input_id: Some("usb-mic".to_string()),
            active_output_id: Some("fallback-speakers".to_string()),
            active_input_id: None,
        };
        assert!(!should_trigger_reset(
            &DeviceEvent::DefaultRenderChanged {
                new_default_id: Some("hdmi-monitor"),
            },
            &pinned_fallback,
        ));
        assert!(should_trigger_reset(
            &DeviceEvent::StateChanged {
                device_id: "USB-DAC",
                active: true,
            },
            &pinned_fallback,
        ));
        assert!(should_trigger_reset(
            &DeviceEvent::Added {
                device_id: "usb-mic",
            },
            &pinned_fallback,
        ));

        // Loopback default follows Windows default render changes even if output is pinned
        let loopback_default_watched = WatchedEndpoints {
            config_output_id: Some("usb-dac".to_string()),
            config_input_id: Some("loopback:default".to_string()),
            active_output_id: Some("usb-dac".to_string()),
            active_input_id: Some("speakers-A".to_string()),
        };
        assert!(should_trigger_reset(
            &DeviceEvent::DefaultRenderChanged {
                new_default_id: Some("speakers-B"),
            },
            &loopback_default_watched,
        ));
        assert!(!should_trigger_reset(
            &DeviceEvent::DefaultRenderChanged {
                new_default_id: Some("speakers-A"),
            },
            &loopback_default_watched,
        ));

        // Explicit loopback endpoint triggers reset when stripped raw ID reconnects
        let loopback_pinned_watched = WatchedEndpoints {
            config_output_id: Some("usb-dac".to_string()),
            config_input_id: Some("loopback:hdmi-tv".to_string()),
            active_output_id: Some("usb-dac".to_string()),
            active_input_id: None,
        };
        assert!(should_trigger_reset(
            &DeviceEvent::StateChanged {
                device_id: "HDMI-TV",
                active: true,
            },
            &loopback_pinned_watched,
        ));
    }

    static HOTPLUG_RESET_COUNT: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn mock_asio_message(
        selector: i32,
        value: i32,
        _message: *mut c_void,
        _opt: *mut f64,
    ) -> i32 {
        if selector == K_ASIO_SELECTOR_SUPPORTED && value == K_ASIO_RESET_REQUEST {
            return 1;
        }
        if selector == K_ASIO_RESET_REQUEST {
            HOTPLUG_RESET_COUNT.fetch_add(1, Ordering::AcqRel);
            return 1;
        }
        0
    }

    #[test]
    fn hotplug_watcher_registers_debounces_and_dispatches_reset_cleanly() {
        HOTPLUG_RESET_COUNT.store(0, Ordering::Release);

        let mut watcher = HotplugWatcher::start_with_debounce(
            WatchedEndpoints {
                config_output_id: None,
                config_input_id: None,
                active_output_id: Some("dummy-out".to_string()),
                active_input_id: None,
            },
            Some(mock_asio_message),
            30,
        )
        .expect("HotplugWatcher::start should register IMMNotificationClient");

        // Fire a burst of 5 triggers; debounce must coalesce them into 1 kAsioResetRequest.
        let trigger = watcher.reset_trigger();
        for _ in 0..5 {
            trigger.notify();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while HOTPLUG_RESET_COUNT.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Wait an extra beat to confirm no duplicate reset fires.
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(HOTPLUG_RESET_COUNT.load(Ordering::Acquire), 1);

        watcher.stop();
    }
}
