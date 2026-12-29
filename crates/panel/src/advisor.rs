//! Inline Latency Advisor and Windows Sound Settings launcher for `DryPathPanel`.
//!
//! Only produces guidance when Shared Mode periods are capped/suboptimal or when
//! Exclusive Mode fell back to Shared Mode — staying silent when latency is healthy.

use std::os::windows::process::CommandExt;
use std::process::Command;

use drypath_common::{
    AudioMode, DriverConfig, DriverStatus, EndpointDirection, EndpointInfo,
    ExclusiveFallbackReason, InputSource, parse_input_source,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Minimum Shared Mode period (ms) considered suboptimal (e.g. Windows default 10 ms APO floor).
const SUBOPTIMAL_SHARED_MIN_MS: f32 = 9.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdviceSeverity {
    Info,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatencyAdvice {
    pub severity: AdviceSeverity,
    pub title: String,
    pub message: String,
    pub suggest_exclusive: bool,
    pub open_classic_sound_cpl: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackHint {
    pub severity: AdviceSeverity,
    pub title: String,
    pub message: String,
    pub same_device: bool,
    pub suggest_shared: bool,
}

fn resolve_output_endpoint_id<'a>(
    output_device_id: Option<&'a str>,
    devices: &'a [EndpointInfo],
) -> Option<&'a str> {
    match output_device_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) if !id.eq_ignore_ascii_case("default") => Some(id),
        _ => devices
            .iter()
            .find(|d| d.direction == EndpointDirection::Output && d.is_default)
            .map(|d| d.id.as_str()),
    }
}

/// Evaluates contextual feedback-monitoring and Shared-mode guidance when a WASAPI loopback
/// input is selected. Returns `None` whenever input is disabled or a normal capture device.
pub fn evaluate_loopback_hint(
    config: &DriverConfig,
    devices: &[EndpointInfo],
) -> Option<LoopbackHint> {
    let source = parse_input_source(config.input_device_id.as_deref());
    let loopback_target = source.loopback_target_id()?;

    let out_id = resolve_output_endpoint_id(config.output_device_id.as_deref(), devices);
    let lb_id = match loopback_target {
        None => resolve_output_endpoint_id(None, devices),
        Some(id) => Some(id),
    };

    let same_device = match (out_id, lb_id) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => {
            config.output_device_id.is_none() && source == InputSource::LoopbackDefault
        }
        _ => false,
    };

    if same_device {
        let is_excl = config.mode == AudioMode::Exclusive;
        let message = if is_excl {
            "Loopback and Output use the same playback device. Turn off track input monitoring in your DAW to prevent an audio feedback loop. Windows requires Shared Mode for same-device loopback, so DryPath Audio will run in Shared Mode automatically."
        } else {
            "Loopback and Output use the same playback device. Turn off track input monitoring in your DAW to prevent an audio feedback loop."
        };
        Some(LoopbackHint {
            severity: AdviceSeverity::Warning,
            title: "Desktop Audio Loopback (Same Device)".to_string(),
            message: message.to_string(),
            same_device: true,
            suggest_shared: is_excl,
        })
    } else if config.mode == AudioMode::Exclusive {
        Some(LoopbackHint {
            severity: AdviceSeverity::Info,
            title: "Hybrid Mode (Exclusive Out + Shared Loopback)".to_string(),
            message: "Your Output runs in Exclusive Mode while Desktop Audio records in Shared Mode (resampling automatically if sample rates differ). Mute track input monitoring if both devices play through the same speakers.".to_string(),
            same_device: false,
            suggest_shared: false,
        })
    } else {
        Some(LoopbackHint {
            severity: AdviceSeverity::Info,
            title: "Desktop Audio Loopback (Shared Mode)".to_string(),
            message: "Records Windows audio playing through the selected output device — no virtual audio cable needed. Mute track input monitoring in your DAW if you can already hear that device directly.".to_string(),
            same_device: false,
            suggest_shared: false,
        })
    }
}

/// Evaluates current configuration, live driver status, and selected output endpoint capabilities.
/// Returns `None` when latency is healthy so the panel stays completely uncluttered.
pub fn evaluate_latency_advice(
    config: &DriverConfig,
    status: Option<&DriverStatus>,
    output_ep: Option<&EndpointInfo>,
) -> Option<LatencyAdvice> {
    // 1. Live Exclusive -> Shared fallback takes highest priority.
    if let Some(st) = status
        && let Some(reason) = st.fallback_reason
    {
        return Some(match reason {
            ExclusiveFallbackReason::DeviceInUse => LatencyAdvice {
                severity: AdviceSeverity::Warning,
                title: "Using Shared Mode (device is busy)".to_string(),
                message: "Another app is currently holding Exclusive access to this output device. Close that app and click Apply & Save to retry Exclusive Mode, or keep using Shared Mode.".to_string(),
                suggest_exclusive: false,
                open_classic_sound_cpl: false,
            },
            ExclusiveFallbackReason::ExclusiveNotAllowed => LatencyAdvice {
                severity: AdviceSeverity::Warning,
                title: "Using Shared Mode (Exclusive disabled in Windows)".to_string(),
                message: "Windows blocked Exclusive Mode for this device. Open Classic Sound Control Panel -> device Properties -> Advanced and check \"Allow applications to take exclusive control of this device\".".to_string(),
                suggest_exclusive: false,
                open_classic_sound_cpl: true,
            },
            ExclusiveFallbackReason::LoopbackRequiresShared => LatencyAdvice {
                severity: AdviceSeverity::Warning,
                title: "Using Shared Mode (same-device Loopback active)".to_string(),
                message: "Windows requires Shared Mode when Loopback records the same playback device as your Output. Turn off DAW track input monitoring to avoid feedback, or choose a different playback device for Loopback to use Exclusive Output.".to_string(),
                suggest_exclusive: false,
                open_classic_sound_cpl: false,
            },
        });
    }

    // 2. If running/configured in Exclusive Mode without fallback, no Shared advisor needed.
    let effective_mode = status.map(|s| s.negotiated_mode).unwrap_or(config.mode);
    if effective_mode != AudioMode::Shared {
        return None;
    }

    let rate = status
        .map(|s| s.sample_rate)
        .or_else(|| output_ep.and_then(|e| e.sample_rate))
        .unwrap_or(config.sample_rate)
        .max(1);

    let frames_to_ms = |frames: u32| (frames as f32) * 1000.0 / (rate as f32);

    // 3. Connected and driver negotiated a larger Shared period than requested.
    if let Some(st) = status
        && st.actual_period_frames > config.buffer_frames
    {
        let actual_ms = frames_to_ms(st.actual_period_frames);
        return Some(LatencyAdvice {
            severity: AdviceSeverity::Info,
            title: format!(
                "Using {} frames ({actual_ms:.1} ms) instead of {} frames",
                st.actual_period_frames, config.buffer_frames
            ),
            message: format!(
                "In Shared Mode, Windows raised your buffer from {} frames to this device's minimum of {} frames. Switch to Exclusive Mode for lower latency, or try turning off Audio Enhancements and Spatial Sound in Windows Sound Settings (some drivers stay locked at 10 ms in Shared Mode).",
                config.buffer_frames, st.actual_period_frames
            ),
            suggest_exclusive: true,
            open_classic_sound_cpl: false,
        });
    }

    let ep = output_ep?;

    // 4. Device does not report IAudioClient3 low-latency Shared periods.
    let Some(min_p) = ep.min_period_frames else {
        return Some(LatencyAdvice {
            severity: AdviceSeverity::Info,
            title: "Low-latency Shared Mode isn't supported on this device".to_string(),
            message: "This device's Windows audio driver doesn't support small Shared Mode buffers. Switch to Exclusive Mode for lower latency, or check for updated audio drivers.".to_string(),
            suggest_exclusive: true,
            open_classic_sound_cpl: false,
        });
    };

    let min_ms = frames_to_ms(min_p);

    // 5. Requested buffer size is smaller than the endpoint's minimum Shared period.
    if min_p > config.buffer_frames {
        return Some(LatencyAdvice {
            severity: AdviceSeverity::Info,
            title: format!(
                "Will use {min_p} frames ({min_ms:.1} ms) instead of {} frames",
                config.buffer_frames
            ),
            message: format!(
                "In Shared Mode, this device cannot go below {min_p} frames. Switch to Exclusive Mode for lower latency, or try turning off Audio Enhancements and Spatial Sound in Windows Sound Settings (some drivers stay locked at 10 ms in Shared Mode)."
            ),
            suggest_exclusive: true,
            open_classic_sound_cpl: false,
        });
    }

    // 6. Device's minimum Shared period is stuck at the ~10 ms Windows default floor.
    if min_ms >= SUBOPTIMAL_SHARED_MIN_MS {
        return Some(LatencyAdvice {
            severity: AdviceSeverity::Info,
            title: format!("Shared Mode minimum is high ({min_p} frames / {min_ms:.1} ms)"),
            message: "Switch to Exclusive Mode to lower latency (often down to 2–3 ms), or try turning off Audio Enhancements and Spatial Sound in Windows Sound Settings (some drivers stay locked at 10 ms in Shared Mode).".to_string(),
            suggest_exclusive: true,
            open_classic_sound_cpl: false,
        });
    }

    None
}

/// Opens Windows Sound Settings (`ms-settings:sound`) or the classic Sound Control Panel (`mmsys.cpl`)
/// without spawning a visible console window.
pub fn open_windows_sound_settings(classic_cpl: bool) -> Result<(), String> {
    let res = if classic_cpl {
        Command::new("rundll32.exe")
            .args(["shell32.dll,Control_RunDLL", "mmsys.cpl,,0"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    } else {
        Command::new("explorer.exe")
            .arg("ms-settings:sound")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    };
    res.map(|_| ())
        .map_err(|e| format!("Failed to open Windows Sound Settings: {e}"))
}

/// Opens Windows Explorer to the configuration directory (selecting the config file if it exists).
pub fn open_config_folder(config_file: &std::path::Path) -> Result<(), String> {
    let mut cmd = Command::new("explorer.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    if config_file.exists() {
        cmd.arg(format!("/select,{}", config_file.display()));
    } else if let Some(parent) = config_file.parent() {
        let _ = std::fs::create_dir_all(parent);
        cmd.arg(parent);
    } else {
        cmd.arg(config_file);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to open settings folder: {e}"))
}

#[cfg(test)]
mod tests {
    use drypath_common::EndpointDirection;

    use super::*;

    fn mock_endpoint(min_p: Option<u32>, max_p: Option<u32>) -> EndpointInfo {
        EndpointInfo {
            id: "dev-1".to_string(),
            name: "Speakers".to_string(),
            direction: EndpointDirection::Output,
            is_default: true,
            channels: 2,
            sample_rate: Some(48_000),
            min_period_frames: min_p,
            default_period_frames: max_p,
            max_period_frames: max_p,
        }
    }

    #[test]
    fn healthy_low_latency_shared_shows_no_advice() {
        let cfg = DriverConfig {
            mode: AudioMode::Shared,
            buffer_frames: 128,
            ..Default::default()
        };
        let ep = mock_endpoint(Some(128), Some(480));
        assert!(evaluate_latency_advice(&cfg, None, Some(&ep)).is_none());
    }

    #[test]
    fn capped_shared_period_produces_actionable_advice() {
        let cfg = DriverConfig {
            mode: AudioMode::Shared,
            buffer_frames: 128,
            ..Default::default()
        };
        let ep = mock_endpoint(Some(480), Some(480));
        let advice = evaluate_latency_advice(&cfg, None, Some(&ep)).expect("expected advice");
        assert_eq!(advice.severity, AdviceSeverity::Info);
        assert!(advice.suggest_exclusive);
        assert!(advice.title.contains("480 frames"));
        assert!(advice.title.contains("128 frames"));
        assert!(!advice.title.contains("capped"));
    }

    #[test]
    fn exclusive_mode_without_fallback_stays_silent() {
        let cfg = DriverConfig {
            mode: AudioMode::Exclusive,
            buffer_frames: 128,
            ..Default::default()
        };
        let ep = mock_endpoint(Some(480), Some(480));
        assert!(evaluate_latency_advice(&cfg, None, Some(&ep)).is_none());
    }

    #[test]
    fn exclusive_fallback_not_allowed_points_to_classic_sound_cpl() {
        let cfg = DriverConfig {
            mode: AudioMode::Exclusive,
            exclusive_fallback_to_shared: true,
            ..Default::default()
        };
        let status = DriverStatus {
            active_host: Some("Melodics.exe".to_string()),
            streaming: true,
            negotiated_mode: AudioMode::Shared,
            sample_rate: 48_000,
            actual_period_frames: 480,
            input_latency_ms: 0.0,
            output_latency_ms: 12.0,
            xruns: 0,
            exclusive_released_for_idle: false,
            fallback_reason: Some(ExclusiveFallbackReason::ExclusiveNotAllowed),
            active_profile: None,
            output_engine_latency_ms: 2.0,
            output_buffer_latency_ms: 10.0,
            input_engine_latency_ms: 0.0,
            input_buffer_latency_ms: 0.0,
            drift_ring_latency_ms: 0.0,
            drift_compensation_active: false,
        };
        let advice =
            evaluate_latency_advice(&cfg, Some(&status), None).expect("expected fallback advice");
        assert_eq!(advice.severity, AdviceSeverity::Warning);
        assert!(advice.open_classic_sound_cpl);
        assert!(!advice.suggest_exclusive);
    }

    #[test]
    fn high_shared_floor_warns_even_when_requested_matches_floor() {
        let cfg = DriverConfig {
            mode: AudioMode::Shared,
            buffer_frames: 480,
            ..Default::default()
        };
        let ep = mock_endpoint(Some(480), Some(480));
        let advice = evaluate_latency_advice(&cfg, None, Some(&ep)).expect("expected floor advice");
        assert!(advice.title.contains("480 frames"));
        assert!(advice.suggest_exclusive);
    }

    #[test]
    fn loopback_hint_hidden_for_disabled_and_mic_and_warns_on_same_device() {
        let ep_default = mock_endpoint(Some(128), Some(480));
        let mut ep_other = mock_endpoint(Some(128), Some(480));
        ep_other.id = "dev-2".to_string();
        ep_other.name = "HDMI Monitor".to_string();
        ep_other.is_default = false;
        let devices = vec![ep_default, ep_other];

        // Disabled input -> no hint
        let cfg_off = DriverConfig::default();
        assert!(evaluate_loopback_hint(&cfg_off, &devices).is_none());

        // Normal mic capture -> no hint
        let cfg_mic = DriverConfig {
            input_device_id: Some("mic-1".to_string()),
            ..Default::default()
        };
        assert!(evaluate_loopback_hint(&cfg_mic, &devices).is_none());

        // Same device (default output + loopback:default) in Exclusive -> Warning + suggest_shared
        let cfg_same = DriverConfig {
            mode: AudioMode::Exclusive,
            output_device_id: None,
            input_device_id: Some("loopback:default".to_string()),
            ..Default::default()
        };
        let hint_same = evaluate_loopback_hint(&cfg_same, &devices).expect("same device hint");
        assert_eq!(hint_same.severity, AdviceSeverity::Warning);
        assert!(hint_same.same_device);
        assert!(hint_same.suggest_shared);

        // Different playback device in Exclusive -> Hybrid Info
        let cfg_hybrid = DriverConfig {
            mode: AudioMode::Exclusive,
            output_device_id: Some("dev-1".to_string()),
            input_device_id: Some("loopback:dev-2".to_string()),
            ..Default::default()
        };
        let hint_hybrid = evaluate_loopback_hint(&cfg_hybrid, &devices).expect("hybrid hint");
        assert_eq!(hint_hybrid.severity, AdviceSeverity::Info);
        assert!(!hint_hybrid.same_device);
        assert!(!hint_hybrid.suggest_shared);
        assert!(hint_hybrid.title.contains("Hybrid"));
    }
}
