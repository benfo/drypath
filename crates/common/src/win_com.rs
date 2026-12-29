//! Shared Windows COM / MMDevice RAII helpers used by both `drypath-common` and `drypath-driver`.

use std::ffi::c_void;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    AUDCLNT_STREAMOPTIONS_RAW, AudioCategory_Media, AudioClientProperties, IAudioClient,
    IAudioClient2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows_core::{Interface, PWSTR};

/// RAII guard for MTA COM initialization that safely handles threads already initialized in STA.
pub struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub fn new_mta() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Caller thread already initialized COM (typically STA in DAW/host threads).
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(format!("CoInitializeEx failed: 0x{:08X}", hr.0 as u32))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII wrapper that frees a `CoTaskMemAlloc`-allocated pointer on drop.
pub struct CoTaskMemBox<T>(pub *mut T);

impl<T> Drop for CoTaskMemBox<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0.cast::<c_void>()));
            }
        }
    }
}

/// Converts a COM-allocated `PWSTR` to a `String` and frees it via `CoTaskMemFree`.
pub fn pwstr_to_string_and_free(pwstr: PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    let s = unsafe { pwstr.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(pwstr.0.cast::<c_void>())) };
    s
}

/// Creates a new Windows `IMMDeviceEnumerator` instance on the current COM-initialized thread.
pub fn create_device_enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| format!("Failed to create MMDeviceEnumerator: {e}"))
}

/// Returns the Windows MMDevice endpoint ID string for `device`.
pub fn get_device_id(device: &IMMDevice) -> Result<String, String> {
    let id = unsafe { device.GetId() }.map_err(|e| format!("IMMDevice::GetId failed: {e}"))?;
    Ok(pwstr_to_string_and_free(id))
}

/// Returns the user-facing friendly name (`PKEY_Device_FriendlyName`) for `device`.
pub fn get_device_friendly_name(device: &IMMDevice) -> String {
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return "Unknown Audio Device".to_string();
    };
    let Ok(mut prop) = (unsafe { store.GetValue(&PKEY_Device_FriendlyName) }) else {
        return "Unknown Audio Device".to_string();
    };
    let name = prop.to_string();
    unsafe {
        let _ = PropVariantClear(&mut prop);
    }
    if name.is_empty() {
        "Unknown Audio Device".to_string()
    } else {
        name
    }
}

/// Requests WASAPI Raw Mode (`AUDCLNT_STREAMOPTIONS_RAW`) via `IAudioClient2::SetClientProperties`
/// before `GetMixFormat` / `GetSharedModeEnginePeriod` / `Initialize*` so Windows bypasses
/// third-party audio enhancement APOs (e.g., Nahimic/Realtek effects) in Shared Mode.
///
/// Returns `true` if the endpoint accepted Raw Mode, or `false` if unsupported (leaving the
/// client untouched so callers can proceed with normal Shared Mode).
pub fn try_enable_raw_stream_properties(client: &IAudioClient) -> bool {
    let Ok(ac2) = client.cast::<IAudioClient2>() else {
        return false;
    };
    let props = AudioClientProperties {
        cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
        bIsOffload: false.into(),
        eCategory: AudioCategory_Media,
        Options: AUDCLNT_STREAMOPTIONS_RAW,
    };
    unsafe { ac2.SetClientProperties(&props) }.is_ok()
}
