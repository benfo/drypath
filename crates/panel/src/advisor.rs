//! Inline Latency Advisor and Windows Sound Settings launcher for `ferric-panel`.
//!
//! Only produces guidance when Shared Mode periods are capped/suboptimal or when
//! Exclusive Mode fell back to Shared Mode — staying silent when latency is healthy.

use std::os::windows::process::CommandExt;
use std::process::Command;

use ferric_common::{
    AudioMode, DriverConfig, DriverStatus, EndpointInfo, ExclusiveFallbackReason,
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
                title: "Fell back to Shared Mode (device busy)".to_string(),
                message: "Another app is holding exclusive access to this output device. Close that app and click Apply to retry Exclusive Mode, or continue in Shared Mode.".to_string(),
                suggest_exclusive: false,
                open_classic_sound_cpl: false,
            },
            ExclusiveFallbackReason::ExclusiveNotAllowed => LatencyAdvice {
                severity: AdviceSeverity::Warning,
                title: "Fell back to Shared Mode (Exclusive disabled in Windows)".to_string(),
                message: "Windows blocked Exclusive Mode for this device. Open Sound Control Panel -> device Properties -> Advanced and enable \"Allow applications to take exclusive control of this device\".".to_string(),
                suggest_exclusive: false,
                open_classic_sound_cpl: true,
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
                "Shared buffer capped at {} frames ({actual_ms:.1} ms)",
                st.actual_period_frames
            ),
            message: format!(
                "This device's Windows driver clamped your requested {}f buffer up to {}f. Disabling Audio Enhancements in Windows Sound Settings often unlocks smaller Shared buffers, or try Exclusive Mode.",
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
            title: "Low-latency Shared Mode unavailable on this device".to_string(),
            message: "This audio driver does not advertise small IAudioClient3 Shared buffers. Switch to Exclusive Mode for lower latency, or check for updated OEM audio drivers.".to_string(),
            suggest_exclusive: true,
            open_classic_sound_cpl: false,
        });
    };

    let min_ms = frames_to_ms(min_p);

    // 5. Requested buffer size is smaller than the endpoint's minimum Shared period.
    if min_p > config.buffer_frames {
        return Some(LatencyAdvice {
            severity: AdviceSeverity::Info,
            title: format!("Shared buffer capped at {min_p} frames ({min_ms:.1} ms)"),
            message: format!(
                "Your requested {}f buffer is below this device's Shared Mode minimum ({min_p}f). Disabling Audio Enhancements or Spatial Sound in Windows Sound Settings often lowers the minimum, or switch to Exclusive Mode.",
                config.buffer_frames
            ),
            suggest_exclusive: true,
            open_classic_sound_cpl: false,
        });
    }

    // 6. Device's minimum Shared period is stuck at the ~10 ms Windows default floor.
    if min_ms >= SUBOPTIMAL_SHARED_MIN_MS {
        return Some(LatencyAdvice {
            severity: AdviceSeverity::Info,
            title: format!("High Shared Mode floor ({min_p} frames / {min_ms:.1} ms)"),
            message: "Windows Audio Enhancements or Spatial Sound may be locking this device to a 10 ms Shared period. Disabling enhancements in Sound Settings or switching to Exclusive Mode typically reduces latency to 2–3 ms.".to_string(),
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

#[cfg(test)]
mod tests {
    use ferric_common::EndpointDirection;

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
}
