//! Windows WASAPI endpoint enumeration shared by both `ferric-driver` (over IPC)
//! and `ferric-panel` (for offline device selection when no ASIO host is active).

use std::ffi::c_void;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioClient, IAudioClient3, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows_core::{HRESULT, Interface, PWSTR};

use crate::ipc::{EndpointDirection, EndpointInfo};

const RPC_E_CHANGED_MODE_HR: HRESULT = HRESULT(0x8001_0106_u32 as i32);

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn new_mta() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE_HR {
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

struct CoTaskMemBox<T>(*mut T);

impl<T> Drop for CoTaskMemBox<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0.cast::<c_void>()));
            }
        }
    }
}

fn pwstr_to_string_and_free(pwstr: PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    let s = unsafe { pwstr.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(pwstr.0.cast::<c_void>())) };
    s
}

fn get_device_id(device: &IMMDevice) -> Result<String, String> {
    let id = unsafe { device.GetId() }.map_err(|e| format!("IMMDevice::GetId failed: {e}"))?;
    Ok(pwstr_to_string_and_free(id))
}

fn get_device_friendly_name(device: &IMMDevice) -> String {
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

/// Enumerates all active Windows WASAPI playback and capture endpoints along with
/// their channel count and `IAudioClient3` shared-mode period bounds (when supported).
pub fn enumerate_endpoints() -> Result<Vec<EndpointInfo>, String> {
    let _com = ComGuard::new_mta()?;
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("Failed to create MMDeviceEnumerator: {e}"))?;

    let mut results = Vec::new();

    for (flow, dir) in [
        (eRender, EndpointDirection::Output),
        (eCapture, EndpointDirection::Input),
    ] {
        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
            .ok()
            .and_then(|d| get_device_id(&d).ok());

        let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
        else {
            continue;
        };
        let count = unsafe { collection.GetCount() }.unwrap_or(0);
        for idx in 0..count {
            let Ok(device) = (unsafe { collection.Item(idx) }) else {
                continue;
            };
            let Ok(id) = get_device_id(&device) else {
                continue;
            };
            let name = get_device_friendly_name(&device);
            let is_default = default_id.as_deref() == Some(id.as_str());

            let (channels, min_p, def_p, max_p) =
                unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
                    .ok()
                    .and_then(|client| {
                        let mix_raw: *mut WAVEFORMATEX = unsafe { client.GetMixFormat() }.ok()?;
                        let _g = CoTaskMemBox(mix_raw);
                        if mix_raw.is_null() {
                            return None;
                        }
                        let ch = unsafe { mix_raw.read_unaligned() }.nChannels;
                        let ac3_periods = client.cast::<IAudioClient3>().ok().and_then(|ac3| {
                            let (mut def_f, mut fund_f, mut min_f, mut max_f) = (0, 0, 0, 0);
                            unsafe {
                                ac3.GetSharedModeEnginePeriod(
                                    mix_raw,
                                    &mut def_f,
                                    &mut fund_f,
                                    &mut min_f,
                                    &mut max_f,
                                )
                                .ok()?;
                            }
                            Some((Some(min_f), Some(def_f), Some(max_f)))
                        });
                        let (min_p, def_p, max_p) = ac3_periods.unwrap_or((None, None, None));
                        Some((ch, min_p, def_p, max_p))
                    })
                    .unwrap_or((2, None, None, None));

            results.push(EndpointInfo {
                id,
                name,
                direction: dir,
                is_default,
                channels,
                min_period_frames: min_p,
                default_period_frames: def_p,
                max_period_frames: max_p,
            });
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_windows_endpoints_smoke() {
        let list = enumerate_endpoints().expect("enumerate WASAPI endpoints");
        for ep in &list {
            assert!(!ep.id.is_empty());
            assert!(!ep.name.is_empty());
        }
    }
}
