//! Direct Windows WASAPI integration (`IMMDeviceEnumerator`, `IAudioClient3`, `IAudioClient`,
//! `IAudioRenderClient`, `IAudioCaptureClient`) with no intermediary audio libraries.

use std::ffi::c_void;

use ferric_common::{AudioMode, DriverConfig, EndpointDirection, EndpointInfo, SampleType};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    DEVICE_STATE_ACTIVE, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioClock,
    IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::CreateEventW;
use windows_core::{GUID, HRESULT, Interface, PCWSTR, PWSTR};

use crate::convert::WasapiSampleFormat;

const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_values(
    0x0000_0001,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_values(
    0x0000_0003,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

const RPC_E_CHANGED_MODE_HR: HRESULT = HRESULT(0x8001_0106_u32 as i32);
const AUDCLNT_E_DEVICE_INVALIDATED_HR: HRESULT = HRESULT(0x8889_0004_u32 as i32);
const AUDCLNT_E_DEVICE_IN_USE_HR: HRESULT = HRESULT(0x8889_000A_u32 as i32);
const AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED_HR: HRESULT = HRESULT(0x8889_000E_u32 as i32);
const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_HR: HRESULT = HRESULT(0x8889_0019_u32 as i32);

fn format_wasapi_error(context: &str, err: &windows_core::Error) -> String {
    let code = err.code();
    let detail = if code == AUDCLNT_E_DEVICE_IN_USE_HR {
        "Audio device is in use by another application (AUDCLNT_E_DEVICE_IN_USE)"
    } else if code == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED_HR {
        "Exclusive mode is disabled for this audio device in Windows Sound Settings (AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED)"
    } else if code == AUDCLNT_E_DEVICE_INVALIDATED_HR {
        "Audio device was disconnected or invalidated (AUDCLNT_E_DEVICE_INVALIDATED)"
    } else {
        return format!("{context}: {err}");
    };
    format!("{context}: {detail}")
}

/// RAII guard for COM initialization that safely handles threads already initialized in STA.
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
        } else if hr == RPC_E_CHANGED_MODE_HR {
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

/// RAII wrapper around a Win32 event `HANDLE`.
pub struct OwnedHandle(pub HANDLE);

// Win32 event handles are thread-safe kernel objects.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub fn new_event(manual_reset: bool) -> Result<Self, String> {
        let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        Ok(Self(h))
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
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

/// Probed hardware & WASAPI capabilities for an audio endpoint.
#[derive(Debug, Clone)]
pub struct DeviceProfile {
    pub device_id: String,
    pub device_name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub min_period_frames: u32,
    pub max_period_frames: u32,
    pub default_period_frames: u32,
    pub fundamental_period_frames: u32,
    pub preferred_period_frames: u32,
    pub wasapi_format: WasapiSampleFormat,
    pub supports_audioclient3: bool,
    pub negotiated_mode: AudioMode,
    pub stream_latency_frames: u32,
}

/// Active initialized WASAPI render stream ready for `Start()` and event-driven rendering.
pub struct ActiveRenderStream {
    pub audio_client: IAudioClient,
    pub render_client: IAudioRenderClient,
    pub audio_clock: Option<IAudioClock>,
    pub clock_frequency: u64,
    pub event: OwnedHandle,
    pub format: WasapiSampleFormat,
    pub channels: u16,
    pub sample_rate: u32,
    pub buffer_frames: u32,
    pub period_frames: u32,
    pub stream_latency_frames: u32,
    pub mode: AudioMode,
}

impl ActiveRenderStream {
    /// Returns the hardware playhead position in frames via `IAudioClock::GetPosition()`, if available.
    #[inline]
    pub fn played_frames(&self) -> Option<u64> {
        let clock = self.audio_clock.as_ref()?;
        if self.clock_frequency == 0 {
            return None;
        }
        let mut pos = 0u64;
        unsafe { clock.GetPosition(&mut pos, None) }.ok()?;
        Some(((pos as u128) * (self.sample_rate as u128) / (self.clock_frequency as u128)) as u64)
    }
}

/// Active initialized WASAPI capture stream ready for `Start()` and event-driven capture.
pub struct ActiveCaptureStream {
    pub audio_client: IAudioClient,
    pub capture_client: IAudioCaptureClient,
    pub event: OwnedHandle,
    pub format: WasapiSampleFormat,
    pub channels: u16,
    pub sample_rate: u32,
    pub buffer_frames: u32,
    pub period_frames: u32,
    pub stream_latency_frames: u32,
    pub mode: AudioMode,
}

pub fn hns_to_frames(hns: i64, sample_rate: u32) -> u32 {
    if hns <= 0 || sample_rate == 0 {
        return 0;
    }
    (((hns as u128) * (sample_rate as u128) + 5_000_000) / 10_000_000) as u32
}

pub fn frames_to_hns(frames: u32, sample_rate: u32) -> i64 {
    if frames == 0 || sample_rate == 0 {
        return 0;
    }
    (((frames as u128) * 10_000_000 + (sample_rate as u128 - 1)) / (sample_rate as u128)) as i64
}

/// Aligns `desired` frames to a valid multiple of `fundamental` clamped to `[min, max]`.
pub fn align_period_frames(desired: u32, min: u32, max: u32, fundamental: u32) -> u32 {
    let min = min.max(1);
    let max = max.max(min);
    let clamped = desired.clamp(min, max);
    let step = fundamental.max(1);
    let rounded = ((clamped + step / 2) / step) * step;
    let aligned = rounded.clamp(min, max);
    if aligned < min {
        min
    } else if aligned > max {
        max
    } else {
        aligned
    }
}

fn create_enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| format!("Failed to create MMDeviceEnumerator: {e}"))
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

fn resolve_device(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    device_id: Option<&str>,
) -> Result<IMMDevice, String> {
    match device_id {
        Some(id) if !id.is_empty() && !id.eq_ignore_ascii_case("default") => {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
                .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) })
                .map_err(|e| format!("Failed to open WASAPI endpoint '{id}': {e}"))
        }
        _ => unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
            .map_err(|e| format!("Failed to get default WASAPI endpoint: {e}")),
    }
}

fn parse_wave_format(wfx: *const WAVEFORMATEX) -> Result<(WasapiSampleFormat, u16, u32), String> {
    if wfx.is_null() {
        return Err("Null WAVEFORMATEX pointer".to_string());
    }
    let base = unsafe { wfx.read_unaligned() };
    let tag = base.wFormatTag;
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let bits = base.wBitsPerSample;

    let fmt = match tag {
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits == 32 => WasapiSampleFormat::Float32,
        WAVE_FORMAT_PCM_TAG => match bits {
            16 => WasapiSampleFormat::Int16,
            24 => WasapiSampleFormat::Int24Packed,
            32 => WasapiSampleFormat::Int32,
            other => return Err(format!("Unsupported PCM bit depth: {other}")),
        },
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            let ext = unsafe { (wfx as *const WAVEFORMATEXTENSIBLE).read_unaligned() };
            let sub = ext.SubFormat;
            let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                WasapiSampleFormat::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                match (bits, valid_bits) {
                    (16, _) => WasapiSampleFormat::Int16,
                    (24, _) => WasapiSampleFormat::Int24Packed,
                    (32, 24) => WasapiSampleFormat::Int24In32,
                    (32, _) => WasapiSampleFormat::Int32,
                    other => {
                        return Err(format!(
                            "Unsupported extensible PCM format: container={} valid={}",
                            other.0, other.1
                        ));
                    }
                }
            } else {
                return Err("Unsupported WAVEFORMATEXTENSIBLE SubFormat".to_string());
            }
        }
        other => return Err(format!("Unsupported WAVEFORMATEX tag: 0x{other:04X}")),
    };

    Ok((fmt, channels, sample_rate))
}

fn default_channel_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x0000_0004, // SPEAKER_FRONT_CENTER
        2 => 0x0000_0003, // FRONT_LEFT | FRONT_RIGHT
        4 => 0x0000_0033, // Quad
        6 => 0x0000_003F, // 5.1
        8 => 0x0000_063F, // 7.1
        _ => (1u32.checked_shl(channels as u32).unwrap_or(0)).wrapping_sub(1),
    }
}

fn build_extensible_format(
    sample_rate: u32,
    channels: u16,
    fmt: WasapiSampleFormat,
) -> WAVEFORMATEXTENSIBLE {
    let (bits, valid_bits, subformat) = match fmt {
        WasapiSampleFormat::Float32 => (32u16, 32u16, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
        WasapiSampleFormat::Int32 => (32, 32, KSDATAFORMAT_SUBTYPE_PCM),
        WasapiSampleFormat::Int24In32 => (32, 24, KSDATAFORMAT_SUBTYPE_PCM),
        WasapiSampleFormat::Int24Packed => (24, 24, KSDATAFORMAT_SUBTYPE_PCM),
        WasapiSampleFormat::Int16 => (16, 16, KSDATAFORMAT_SUBTYPE_PCM),
    };
    let block_align = channels * (bits / 8);
    let avg_bytes_per_sec = sample_rate * (block_align as u32);

    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits,
        },
        dwChannelMask: default_channel_mask(channels),
        SubFormat: subformat,
    }
}

fn exclusive_format_candidates(preferred: SampleType) -> [WasapiSampleFormat; 5] {
    match preferred {
        SampleType::Float32 => [
            WasapiSampleFormat::Float32,
            WasapiSampleFormat::Int24In32,
            WasapiSampleFormat::Int32,
            WasapiSampleFormat::Int24Packed,
            WasapiSampleFormat::Int16,
        ],
        SampleType::Int24 => [
            WasapiSampleFormat::Int24In32,
            WasapiSampleFormat::Int24Packed,
            WasapiSampleFormat::Int32,
            WasapiSampleFormat::Float32,
            WasapiSampleFormat::Int16,
        ],
        SampleType::Int16 => [
            WasapiSampleFormat::Int16,
            WasapiSampleFormat::Int24In32,
            WasapiSampleFormat::Int32,
            WasapiSampleFormat::Float32,
            WasapiSampleFormat::Int24Packed,
        ],
    }
}

fn negotiate_exclusive_format(
    client: &IAudioClient,
    sample_rate: u32,
    channels: u16,
    preferred: SampleType,
) -> Option<(WAVEFORMATEXTENSIBLE, WasapiSampleFormat)> {
    for candidate in exclusive_format_candidates(preferred) {
        let wfx = build_extensible_format(sample_rate, channels, candidate);
        let hr = unsafe {
            client.IsFormatSupported(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                &wfx.Format as *const WAVEFORMATEX,
                None,
            )
        };
        if hr == S_OK {
            return Some((wfx, candidate));
        }
    }
    None
}

fn activate_audio_client(device: &IMMDevice) -> Result<IAudioClient, String> {
    unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
        .map_err(|e| format!("IMMDevice::Activate(IAudioClient) failed: {e}"))
}

fn probe_device(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    device_id: Option<&str>,
    config: &DriverConfig,
) -> Result<DeviceProfile, String> {
    let device = resolve_device(enumerator, flow, device_id)?;
    let id = get_device_id(&device)?;
    let name = get_device_friendly_name(&device);
    let client = activate_audio_client(&device)?;

    let mix_raw = unsafe { client.GetMixFormat() }
        .map_err(|e| format!("IAudioClient::GetMixFormat failed: {e}"))?;
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw)?;

    let mut default_hns = 0i64;
    let mut min_hns = 0i64;
    unsafe { client.GetDevicePeriod(Some(&mut default_hns), Some(&mut min_hns)) }
        .map_err(|e| format!("IAudioClient::GetDevicePeriod failed: {e}"))?;

    if config.mode == AudioMode::Exclusive {
        // Prefer configured sample rate if supported in Exclusive mode, otherwise fall back to mix rate.
        let (rate, wasapi_fmt) = if let Some((_, fmt)) =
            negotiate_exclusive_format(&client, config.sample_rate, channels, config.sample_type)
        {
            (config.sample_rate, fmt)
        } else if let Some((_, fmt)) =
            negotiate_exclusive_format(&client, mix_rate, channels, config.sample_type)
        {
            (mix_rate, fmt)
        } else {
            return Err(format!(
                "No supported Exclusive Mode PCM/Float format found for '{name}'"
            ));
        };

        let min_frames = hns_to_frames(min_hns, rate).max(32);
        let default_frames = hns_to_frames(default_hns, rate).max(min_frames);
        let max_frames = (default_frames * 8).max(2048);
        let preferred = config.buffer_frames.clamp(min_frames, max_frames);

        return Ok(DeviceProfile {
            device_id: id,
            device_name: name,
            channels,
            sample_rate: rate,
            min_period_frames: min_frames,
            max_period_frames: max_frames,
            default_period_frames: default_frames,
            fundamental_period_frames: 16,
            preferred_period_frames: preferred,
            wasapi_format: wasapi_fmt,
            supports_audioclient3: false,
            negotiated_mode: AudioMode::Exclusive,
            stream_latency_frames: min_frames,
        });
    }

    // Shared Mode: try `IAudioClient3::GetSharedModeEnginePeriod` first.
    let mut supports_ac3 = false;
    let (default_p, fundamental_p, min_p, max_p) = if let Ok(ac3) = client.cast::<IAudioClient3>() {
        let mut def_f = 0u32;
        let mut fund_f = 0u32;
        let mut min_f = 0u32;
        let mut max_f = 0u32;
        if unsafe {
            ac3.GetSharedModeEnginePeriod(mix_raw, &mut def_f, &mut fund_f, &mut min_f, &mut max_f)
        }
        .is_ok()
            && min_f > 0
            && max_f >= min_f
        {
            supports_ac3 = true;
            (def_f, fund_f.max(1), min_f, max_f)
        } else {
            let def = hns_to_frames(default_hns, mix_rate).max(64);
            (def, def, def, def)
        }
    } else {
        let def = hns_to_frames(default_hns, mix_rate).max(64);
        (def, def, def, def)
    };

    let preferred = align_period_frames(config.buffer_frames, min_p, max_p, fundamental_p);

    Ok(DeviceProfile {
        device_id: id,
        device_name: name,
        channels,
        sample_rate: mix_rate,
        min_period_frames: min_p,
        max_period_frames: max_p,
        default_period_frames: default_p,
        fundamental_period_frames: fundamental_p,
        preferred_period_frames: preferred,
        wasapi_format: mix_fmt,
        supports_audioclient3: supports_ac3,
        negotiated_mode: AudioMode::Shared,
        stream_latency_frames: preferred,
    })
}

/// Probes the configured playback (render) endpoint.
pub fn probe_render_device(config: &DriverConfig) -> Result<DeviceProfile, String> {
    let _com = ComGuard::new_mta()?;
    let enumerator = create_enumerator()?;
    probe_device(
        &enumerator,
        eRender,
        config.output_device_id.as_deref(),
        config,
    )
}

/// Probes the configured capture (input) endpoint, returning `Ok(None)` if input is disabled.
pub fn probe_capture_device(config: &DriverConfig) -> Result<Option<DeviceProfile>, String> {
    let Some(input_id) = config.input_device_id.as_deref() else {
        return Ok(None);
    };
    let _com = ComGuard::new_mta()?;
    let enumerator = create_enumerator()?;
    probe_device(&enumerator, eCapture, Some(input_id), config).map(Some)
}

/// Checks whether the render endpoint can run at `sample_rate` under `config.mode`.
pub fn can_support_sample_rate(config: &DriverConfig, device_id: &str, sample_rate: u32) -> bool {
    let Ok(_com) = ComGuard::new_mta() else {
        return false;
    };
    let Ok(enumerator) = create_enumerator() else {
        return false;
    };
    let Ok(device) = resolve_device(&enumerator, eRender, Some(device_id)) else {
        return false;
    };
    let Ok(client) = activate_audio_client(&device) else {
        return false;
    };
    let Ok(mix_raw) = (unsafe { client.GetMixFormat() }) else {
        return false;
    };
    let _mix_guard = CoTaskMemBox(mix_raw);
    let Ok((_, channels, mix_rate)) = parse_wave_format(mix_raw) else {
        return false;
    };

    match config.mode {
        AudioMode::Shared => sample_rate == mix_rate,
        AudioMode::Exclusive => {
            negotiate_exclusive_format(&client, sample_rate, channels, config.sample_type).is_some()
        }
    }
}

/// Enumerates all active Windows playback and capture endpoints (for Milestone 3 UI/IPC).
pub fn enumerate_endpoints() -> Result<Vec<EndpointInfo>, String> {
    let _com = ComGuard::new_mta()?;
    let enumerator = create_enumerator()?;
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

            let (channels, min_p, def_p, max_p) = activate_audio_client(&device)
                .ok()
                .and_then(|client| {
                    let mix_raw = unsafe { client.GetMixFormat() }.ok()?;
                    let _g = CoTaskMemBox(mix_raw);
                    let (_, ch, _) = parse_wave_format(mix_raw).ok()?;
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

fn initialize_client_common(
    device: &IMMDevice,
    mode: AudioMode,
    requested_sample_rate: u32,
    desired_period_frames: u32,
    preferred_sample_type: SampleType,
) -> Result<(IAudioClient, OwnedHandle, WasapiSampleFormat, u16, u32, u32, u32, u32), String> {
    let mut client = activate_audio_client(device)?;
    let mix_raw = unsafe { client.GetMixFormat() }
        .map_err(|e| format!("IAudioClient::GetMixFormat failed: {e}"))?;
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw)?;

    let (actual_format, actual_rate, period_frames) = match mode {
        AudioMode::Shared => {
            let mut initialized_ac3 = false;
            let mut chosen_period = desired_period_frames;

            if let Ok(ac3) = client.cast::<IAudioClient3>() {
                let (mut def_f, mut fund_f, mut min_f, mut max_f) = (0, 0, 0, 0);
                if unsafe {
                    ac3.GetSharedModeEnginePeriod(
                        mix_raw,
                        &mut def_f,
                        &mut fund_f,
                        &mut min_f,
                        &mut max_f,
                    )
                }
                .is_ok()
                    && min_f > 0
                {
                    chosen_period =
                        align_period_frames(desired_period_frames, min_f, max_f, fund_f.max(1));
                    if unsafe {
                        ac3.InitializeSharedAudioStream(
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            chosen_period,
                            mix_raw,
                            None,
                        )
                    }
                    .is_ok()
                    {
                        initialized_ac3 = true;
                    }
                }
            }

            if !initialized_ac3 {
                // Re-activate fresh client in case InitializeSharedAudioStream failed partially.
                client = activate_audio_client(device)?;
                let mut def_hns = 0i64;
                let _ = unsafe { client.GetDevicePeriod(Some(&mut def_hns), None) };
                chosen_period = hns_to_frames(def_hns, mix_rate).max(64);
                unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        0,
                        0,
                        mix_raw,
                        None,
                    )
                }
                .map_err(|e| format_wasapi_error("IAudioClient::Initialize(Shared) failed", &e))?;
            }

            (mix_fmt, mix_rate, chosen_period)
        }
        AudioMode::Exclusive => {
            let (wfx, wasapi_fmt) = negotiate_exclusive_format(
                &client,
                requested_sample_rate,
                channels,
                preferred_sample_type,
            )
            .ok_or_else(|| {
                format!(
                    "Exclusive mode does not support {requested_sample_rate} Hz / {channels} ch"
                )
            })?;

            let mut min_hns = 0i64;
            unsafe { client.GetDevicePeriod(None, Some(&mut min_hns)) }
                .map_err(|e| format!("GetDevicePeriod failed: {e}"))?;
            let req_hns = frames_to_hns(desired_period_frames, requested_sample_rate).max(min_hns);

            let init_res = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    req_hns,
                    req_hns,
                    &wfx.Format as *const WAVEFORMATEX,
                    None,
                )
            };

            let actual_period = match init_res {
                Ok(()) => unsafe { client.GetBufferSize() }
                    .map_err(|e| format!("GetBufferSize failed: {e}"))?,
                Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_HR => {
                    let aligned_frames = unsafe { client.GetBufferSize() }
                        .map_err(|e| format!("GetBufferSize after alignment error failed: {e}"))?;
                    let aligned_hns = frames_to_hns(aligned_frames, requested_sample_rate);
                    // Microsoft WASAPI spec requires re-activating a fresh IAudioClient before retry.
                    client = activate_audio_client(device)?;
                    unsafe {
                        client.Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            aligned_hns,
                            aligned_hns,
                            &wfx.Format as *const WAVEFORMATEX,
                            None,
                        )
                    }
                    .map_err(|e2| {
                        format_wasapi_error(
                            &format!("IAudioClient::Initialize(Exclusive, aligned={aligned_frames}) failed"),
                            &e2,
                        )
                    })?;
                    aligned_frames
                }
                Err(e) => {
                    return Err(format_wasapi_error(
                        "IAudioClient::Initialize(Exclusive) failed",
                        &e,
                    ));
                }
            };

            (wasapi_fmt, requested_sample_rate, actual_period)
        }
    };

    let event = OwnedHandle::new_event(false)?;
    unsafe { client.SetEventHandle(event.raw()) }
        .map_err(|e| format!("IAudioClient::SetEventHandle failed: {e}"))?;

    let buffer_frames =
        unsafe { client.GetBufferSize() }.map_err(|e| format!("GetBufferSize failed: {e}"))?;
    let latency_hns = unsafe { client.GetStreamLatency() }.unwrap_or(0);
    let stream_latency_frames = hns_to_frames(latency_hns, actual_rate);

    Ok((
        client,
        event,
        actual_format,
        channels,
        actual_rate,
        buffer_frames,
        period_frames,
        stream_latency_frames,
    ))
}

/// Opens and initializes a WASAPI render stream on the current COM-initialized thread.
pub fn open_render_stream(
    device_id: Option<&str>,
    mode: AudioMode,
    requested_sample_rate: u32,
    desired_period_frames: u32,
    preferred_sample_type: SampleType,
) -> Result<ActiveRenderStream, String> {
    let enumerator = create_enumerator()?;
    let device = resolve_device(&enumerator, eRender, device_id)?;
    let (
        audio_client,
        event,
        format,
        channels,
        sample_rate,
        buffer_frames,
        period_frames,
        stream_latency_frames,
    ) = initialize_client_common(
        &device,
        mode,
        requested_sample_rate,
        desired_period_frames,
        preferred_sample_type,
    )?;

    let render_client: IAudioRenderClient = unsafe { audio_client.GetService() }
        .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;

    let (audio_clock, clock_frequency) =
        match unsafe { audio_client.GetService::<IAudioClock>() } {
            Ok(clock) => {
                let freq = unsafe { clock.GetFrequency() }.unwrap_or(0);
                (Some(clock), freq)
            }
            Err(_) => (None, 0),
        };

    Ok(ActiveRenderStream {
        audio_client,
        render_client,
        audio_clock,
        clock_frequency,
        event,
        format,
        channels,
        sample_rate,
        buffer_frames,
        period_frames,
        stream_latency_frames,
        mode,
    })
}

/// Opens and initializes a WASAPI capture stream on the current COM-initialized thread.
pub fn open_capture_stream(
    device_id: Option<&str>,
    mode: AudioMode,
    requested_sample_rate: u32,
    desired_period_frames: u32,
    preferred_sample_type: SampleType,
) -> Result<ActiveCaptureStream, String> {
    let enumerator = create_enumerator()?;
    let device = resolve_device(&enumerator, eCapture, device_id)?;
    let (
        audio_client,
        event,
        format,
        channels,
        sample_rate,
        buffer_frames,
        period_frames,
        stream_latency_frames,
    ) = initialize_client_common(
        &device,
        mode,
        requested_sample_rate,
        desired_period_frames,
        preferred_sample_type,
    )?;

    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"))?;

    Ok(ActiveCaptureStream {
        audio_client,
        capture_client,
        event,
        format,
        channels,
        sample_rate,
        buffer_frames,
        period_frames,
        stream_latency_frames,
        mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn period_alignment_respects_bounds_and_fundamental() {
        assert_eq!(align_period_frames(128, 128, 480, 128), 128);
        assert_eq!(align_period_frames(100, 128, 480, 16), 128);
        assert_eq!(align_period_frames(200, 128, 480, 48), 192);
        assert_eq!(align_period_frames(9999, 128, 480, 48), 480);
    }

    #[test]
    fn hns_frame_conversions() {
        assert_eq!(frames_to_hns(480, 48_000), 100_000);
        assert_eq!(hns_to_frames(100_000, 48_000), 480);
    }

    #[test]
    fn enumerate_windows_endpoints_smoke() {
        let list = enumerate_endpoints().expect("enumerate WASAPI endpoints");
        for ep in &list {
            assert!(!ep.id.is_empty());
            assert!(!ep.name.is_empty());
        }
    }
}
