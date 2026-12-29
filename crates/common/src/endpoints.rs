//! Windows WASAPI endpoint enumeration shared by both `drypath-driver` (over IPC)
//! and `drypath-panel` (for offline device selection when no ASIO host is active).

use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioClient, IAudioClient3, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows_core::Interface;

use crate::ipc::{EndpointDirection, EndpointInfo};
use crate::win_com::{
    CoTaskMemBox, ComGuard, create_device_enumerator, get_device_friendly_name, get_device_id,
    try_enable_raw_stream_properties,
};

/// Enumerates all active Windows WASAPI playback and capture endpoints along with
/// their channel count and `IAudioClient3` shared-mode period bounds (when supported).
pub fn enumerate_endpoints() -> Result<Vec<EndpointInfo>, String> {
    let _com = ComGuard::new_mta()?;
    let enumerator = create_device_enumerator()?;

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

            let (channels, sample_rate, min_p, def_p, max_p) =
                unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
                    .ok()
                    .and_then(|client| {
                        // Match the driver's Shared Mode RAW stream probing so reported periods
                        // reflect APO-bypassed capabilities when the endpoint supports Raw Mode.
                        let _ = try_enable_raw_stream_properties(&client);
                        let mix_raw: *mut WAVEFORMATEX = unsafe { client.GetMixFormat() }.ok()?;
                        let _g = CoTaskMemBox(mix_raw);
                        if mix_raw.is_null() {
                            return None;
                        }
                        let mix = unsafe { mix_raw.read_unaligned() };
                        let ch = mix.nChannels;
                        let rate = (mix.nSamplesPerSec > 0).then_some(mix.nSamplesPerSec);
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
                        Some((ch, rate, min_p, def_p, max_p))
                    })
                    .unwrap_or((2, None, None, None, None));

            results.push(EndpointInfo {
                id,
                name,
                direction: dir,
                is_default,
                channels,
                sample_rate,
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
