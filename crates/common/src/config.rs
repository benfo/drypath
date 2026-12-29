use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::constants::{CONFIG_DIR_NAME, CONFIG_FILE_NAME};

/// Sentinel value in [`HostProfileOverride::input_device_id`] to explicitly disable input for a host.
pub const OVERRIDE_NONE_SENTINEL: &str = "none";
/// Sentinel value in [`HostProfileOverride::output_device_id`] to explicitly select the Windows default output.
pub const OVERRIDE_DEFAULT_SENTINEL: &str = "default";
/// Prefix for WASAPI loopback inputs stored in [`DriverConfig::input_device_id`].
pub const LOOPBACK_PREFIX: &str = "loopback:";
/// Sentinel [`DriverConfig::input_device_id`] for capturing the Windows default playback endpoint.
pub const LOOPBACK_DEFAULT_ID: &str = "loopback:default";

/// Parsed interpretation of [`DriverConfig::input_device_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSource<'a> {
    Disabled,
    /// Standard WASAPI capture (`eCapture`) endpoint ID.
    Capture(&'a str),
    /// WASAPI loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`) on the Windows default render (`eRender`) endpoint.
    LoopbackDefault,
    /// WASAPI loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`) on a specific render (`eRender`) endpoint ID.
    LoopbackDevice(&'a str),
}

impl<'a> InputSource<'a> {
    pub const fn is_enabled(self) -> bool {
        !matches!(self, InputSource::Disabled)
    }

    pub const fn is_loopback(self) -> bool {
        matches!(
            self,
            InputSource::LoopbackDefault | InputSource::LoopbackDevice(_)
        )
    }

    /// Returns `Some(None)` for default loopback, `Some(Some(id))` for a specific playback
    /// endpoint loopback, or `None` if this source is not loopback.
    pub const fn loopback_target_id(self) -> Option<Option<&'a str>> {
        match self {
            InputSource::LoopbackDefault => Some(None),
            InputSource::LoopbackDevice(id) => Some(Some(id)),
            InputSource::Disabled | InputSource::Capture(_) => None,
        }
    }

    /// Returns the underlying concrete Windows endpoint ID when pinned (stripping any
    /// `"loopback:"` prefix), or `None` when disabled or following the default endpoint.
    pub const fn raw_endpoint_id(self) -> Option<&'a str> {
        match self {
            InputSource::Capture(id) | InputSource::LoopbackDevice(id) => Some(id),
            InputSource::Disabled | InputSource::LoopbackDefault => None,
        }
    }
}

/// Parses an optional [`DriverConfig::input_device_id`] into a structured [`InputSource`].
pub fn parse_input_source(input_device_id: Option<&str>) -> InputSource<'_> {
    let Some(trimmed) = input_device_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return InputSource::Disabled;
    };
    if trimmed.len() >= LOOPBACK_PREFIX.len()
        && trimmed[..LOOPBACK_PREFIX.len()].eq_ignore_ascii_case(LOOPBACK_PREFIX)
    {
        let rest = trimmed[LOOPBACK_PREFIX.len()..].trim();
        if rest.is_empty() || rest.eq_ignore_ascii_case(OVERRIDE_DEFAULT_SENTINEL) {
            InputSource::LoopbackDefault
        } else {
            InputSource::LoopbackDevice(rest)
        }
    } else {
        InputSource::Capture(trimmed)
    }
}

/// Formats a loopback [`DriverConfig::input_device_id`] for either the Windows default playback
/// endpoint (`None`) or a specific playback endpoint ID (`Some(id)`).
pub fn format_loopback_input_id(endpoint_id: Option<&str>) -> String {
    match endpoint_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => LOOPBACK_DEFAULT_ID.to_string(),
        Some(id) if id.eq_ignore_ascii_case(OVERRIDE_DEFAULT_SENTINEL) => {
            LOOPBACK_DEFAULT_ID.to_string()
        }
        Some(id) => format!("{LOOPBACK_PREFIX}{id}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AudioMode {
    /// Low-latency Windows Shared Mode via `IAudioClient3`.
    #[default]
    Shared,
    /// Bit-perfect WASAPI Exclusive Mode (`AUDCLNT_SHAREMODE_EXCLUSIVE`).
    Exclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SampleType {
    #[default]
    Float32,
    Int24,
    Int16,
}

impl SampleType {
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            SampleType::Float32 => 4,
            SampleType::Int24 => 3,
            SampleType::Int16 => 2,
        }
    }
}

/// Optional per-host executable overrides stored under `[host_profiles."AppName.exe"]` in `config.toml`.
/// Any omitted (`None`) field inherits from the global top-level [`DriverConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostProfileOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<AudioMode>,
    /// Override capture endpoint ID. Use `"none"` (or `""`) to explicitly disable input for this host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_device_id: Option<String>,
    /// Override playback endpoint ID. Use `"default"` (or `""`) to explicitly select System Default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buffer_frames: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_type: Option<SampleType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drift_compensation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_release_exclusive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_release_idle_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive_fallback_to_shared: Option<bool>,
}

impl HostProfileOverride {
    /// Creates an initial profile override capturing the core performance settings (mode, buffer,
    /// and input setup) while inheriting output device and advanced defaults from global config.
    pub fn from_core_settings(effective: &DriverConfig) -> Self {
        Self {
            mode: Some(effective.mode),
            input_device_id: Some(encode_input_override(effective.input_device_id.as_deref())),
            buffer_frames: Some(effective.buffer_frames),
            ..Self::default()
        }
    }

    /// Applies any present (`Some`) override fields onto `target`.
    pub fn apply_to(&self, target: &mut DriverConfig) {
        if let Some(mode) = self.mode {
            target.mode = mode;
        }
        if let Some(ref input_id) = self.input_device_id {
            target.input_device_id = decode_input_override(input_id);
        }
        if let Some(ref output_id) = self.output_device_id {
            target.output_device_id = decode_output_override(output_id);
        }
        if let Some(rate) = self.sample_rate {
            target.sample_rate = rate;
        }
        if let Some(frames) = self.buffer_frames {
            target.buffer_frames = frames;
        }
        if let Some(sample_type) = self.sample_type {
            target.sample_type = sample_type;
        }
        if let Some(drift) = self.drift_compensation {
            target.drift_compensation = drift;
        }
        if let Some(auto_release) = self.auto_release_exclusive {
            target.auto_release_exclusive = auto_release;
        }
        if let Some(idle_ms) = self.auto_release_idle_ms {
            target.auto_release_idle_ms = idle_ms;
        }
        if let Some(fallback) = self.exclusive_fallback_to_shared {
            target.exclusive_fallback_to_shared = fallback;
        }
    }

    /// Updates an override from a full effective configuration compared against `global`.
    /// Fields that differ from `global` are overridden; fields already pinned in `existing`
    /// remain pinned at their new effective value; unpinned fields matching `global` continue
    /// to inherit dynamically.
    pub fn from_effective(
        global: &DriverConfig,
        existing: Option<&Self>,
        effective: &DriverConfig,
    ) -> Self {
        let prev = existing.cloned().unwrap_or_default();

        let pick = |was_set: bool, differs: bool| was_set || differs;

        Self {
            mode: pick(prev.mode.is_some(), effective.mode != global.mode).then_some(effective.mode),
            input_device_id: pick(
                prev.input_device_id.is_some(),
                effective.input_device_id != global.input_device_id,
            )
            .then(|| encode_input_override(effective.input_device_id.as_deref())),
            output_device_id: pick(
                prev.output_device_id.is_some(),
                effective.output_device_id != global.output_device_id,
            )
            .then(|| encode_output_override(effective.output_device_id.as_deref())),
            sample_rate: pick(
                prev.sample_rate.is_some(),
                effective.sample_rate != global.sample_rate,
            )
            .then_some(effective.sample_rate),
            buffer_frames: pick(
                prev.buffer_frames.is_some(),
                effective.buffer_frames != global.buffer_frames,
            )
            .then_some(effective.buffer_frames),
            sample_type: pick(
                prev.sample_type.is_some(),
                effective.sample_type != global.sample_type,
            )
            .then_some(effective.sample_type),
            drift_compensation: pick(
                prev.drift_compensation.is_some(),
                effective.drift_compensation != global.drift_compensation,
            )
            .then_some(effective.drift_compensation),
            auto_release_exclusive: pick(
                prev.auto_release_exclusive.is_some(),
                effective.auto_release_exclusive != global.auto_release_exclusive,
            )
            .then_some(effective.auto_release_exclusive),
            auto_release_idle_ms: pick(
                prev.auto_release_idle_ms.is_some(),
                effective.auto_release_idle_ms != global.auto_release_idle_ms,
            )
            .then_some(effective.auto_release_idle_ms),
            exclusive_fallback_to_shared: pick(
                prev.exclusive_fallback_to_shared.is_some(),
                effective.exclusive_fallback_to_shared != global.exclusive_fallback_to_shared,
            )
            .then_some(effective.exclusive_fallback_to_shared),
        }
    }
}

fn encode_input_override(id: Option<&str>) -> String {
    match id {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => OVERRIDE_NONE_SENTINEL.to_string(),
    }
}

fn decode_input_override(val: &str) -> Option<String> {
    let trimmed = val.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(OVERRIDE_NONE_SENTINEL)
        || trimmed.eq_ignore_ascii_case("disabled")
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn encode_output_override(id: Option<&str>) -> String {
    match id {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => OVERRIDE_DEFAULT_SENTINEL.to_string(),
    }
}

fn decode_output_override(val: &str) -> Option<String> {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(OVERRIDE_DEFAULT_SENTINEL) {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverConfig {
    pub mode: AudioMode,
    /// Windows WASAPI endpoint ID for capture. `None` disables input channels.
    pub input_device_id: Option<String>,
    /// Windows WASAPI endpoint ID for playback. `None` uses the default render endpoint.
    pub output_device_id: Option<String>,
    pub sample_rate: u32,
    pub buffer_frames: u32,
    pub sample_type: SampleType,
    /// Enable adaptive drift compensation when capture and render devices differ.
    pub drift_compensation: bool,
    /// Release WASAPI Exclusive Mode lock when the host stops/idles so other apps can play audio.
    pub auto_release_exclusive: bool,
    /// Idle grace period (ms) before releasing an inactive Exclusive Mode stream.
    pub auto_release_idle_ms: u32,
    /// Opt-in graceful fallback from Exclusive Mode to Shared Mode when the device is in use
    /// (`AUDCLNT_E_DEVICE_IN_USE`) or Exclusive Mode is disabled in Windows Sound Settings
    /// (`AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`).
    pub exclusive_fallback_to_shared: bool,
    /// Optional per-host executable overrides keyed by process filename (e.g., `"Melodics.exe"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_profiles: BTreeMap<String, HostProfileOverride>,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            mode: AudioMode::Shared,
            input_device_id: None,
            output_device_id: None,
            sample_rate: 48_000,
            buffer_frames: 128,
            sample_type: SampleType::Float32,
            drift_compensation: true,
            auto_release_exclusive: true,
            auto_release_idle_ms: 15_000,
            exclusive_fallback_to_shared: false,
            host_profiles: BTreeMap::new(),
        }
    }
}

impl DriverConfig {
    /// Finds a matching host profile key case-insensitively (e.g., `"Melodics.exe"`).
    pub fn find_host_profile(&self, host_exe: &str) -> Option<(&str, &HostProfileOverride)> {
        let needle = host_exe.trim();
        if needle.is_empty() {
            return None;
        }
        self.host_profiles
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(needle))
            .map(|(k, v)| (k.as_str(), v))
    }

    /// Resolves the effective configuration for `host_exe` by applying any matching per-host
    /// overrides onto a clone of the global settings. Returns `(effective_config, matched_key)`.
    pub fn resolve_for_host(&self, host_exe: Option<&str>) -> (DriverConfig, Option<String>) {
        let mut effective = self.global_only();
        let Some(host) = host_exe.map(str::trim).filter(|h| !h.is_empty()) else {
            return (effective, None);
        };
        let Some((matched_key, ov)) = self.find_host_profile(host) else {
            return (effective, None);
        };
        ov.apply_to(&mut effective);
        (effective, Some(matched_key.to_string()))
    }

    /// Returns a copy of the global settings with `host_profiles` cleared.
    pub fn global_only(&self) -> DriverConfig {
        let mut copy = self.clone();
        copy.host_profiles.clear();
        copy
    }

    /// Updates only the global settings fields while preserving `self.host_profiles`.
    pub fn apply_global_settings(&mut self, settings: &DriverConfig) {
        self.mode = settings.mode;
        self.input_device_id = settings.input_device_id.clone();
        self.output_device_id = settings.output_device_id.clone();
        self.sample_rate = settings.sample_rate;
        self.buffer_frames = settings.buffer_frames;
        self.sample_type = settings.sample_type;
        self.drift_compensation = settings.drift_compensation;
        self.auto_release_exclusive = settings.auto_release_exclusive;
        self.auto_release_idle_ms = settings.auto_release_idle_ms;
        self.exclusive_fallback_to_shared = settings.exclusive_fallback_to_shared;
    }

    /// Removes a host profile matching `host_exe` (case-insensitively). Returns `true` if removed.
    pub fn remove_host_profile(&mut self, host_exe: &str) -> bool {
        let key = self
            .find_host_profile(host_exe)
            .map(|(k, _)| k.to_string());
        if let Some(k) = key {
            self.host_profiles.remove(&k).is_some()
        } else {
            false
        }
    }
}

/// Resolves the per-user configuration file path.
/// Prefers `%APPDATA%\drypath-audio\config.toml`, falling back to `%USERPROFILE%\.config\drypath-audio\config.toml`.
pub fn config_path() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata)
            .join(CONFIG_DIR_NAME)
            .join(CONFIG_FILE_NAME);
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(home)
            .join(".config")
            .join(CONFIG_DIR_NAME)
            .join(CONFIG_FILE_NAME);
    }
    PathBuf::from(CONFIG_FILE_NAME)
}

/// Loads config from the default path, returning defaults on missing or invalid file.
pub fn load_config() -> DriverConfig {
    load_config_from(&config_path()).unwrap_or_default()
}

pub fn load_config_from(path: &Path) -> io::Result<DriverConfig> {
    let contents = fs::read_to_string(path)?;
    toml::from_str(&contents).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Saves config to the default path, creating parent directories if needed.
pub fn save_config(config: &DriverConfig) -> io::Result<()> {
    save_config_to(&config_path(), config)
}

pub fn save_config_to(path: &Path, config: &DriverConfig) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let serialized = toml::to_string_pretty(config)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    fs::write(path, serialized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trip_toml() {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "Melodics.exe".to_string(),
            HostProfileOverride {
                mode: Some(AudioMode::Exclusive),
                input_device_id: Some("none".to_string()),
                buffer_frames: Some(128),
                exclusive_fallback_to_shared: Some(true),
                ..Default::default()
            },
        );
        let cfg = DriverConfig {
            mode: AudioMode::Exclusive,
            input_device_id: Some("endpoint-in-1".to_string()),
            output_device_id: Some("endpoint-out-1".to_string()),
            sample_rate: 44_100,
            buffer_frames: 64,
            sample_type: SampleType::Int24,
            drift_compensation: false,
            auto_release_exclusive: true,
            auto_release_idle_ms: 1_500,
            exclusive_fallback_to_shared: true,
            host_profiles: profiles,
        };

        let text = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: DriverConfig = toml::from_str(&text).expect("deserialize");
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn partial_toml_fills_defaults() {
        let parsed: DriverConfig = toml::from_str("sample_rate = 96000\n").expect("parse");
        assert_eq!(parsed.sample_rate, 96_000);
        assert_eq!(parsed.mode, AudioMode::Shared);
        assert!(parsed.auto_release_exclusive);
        assert!(!parsed.exclusive_fallback_to_shared);
        assert_eq!(parsed.buffer_frames, 128);
        assert!(parsed.host_profiles.is_empty());
    }

    #[test]
    fn resolve_for_host_merges_case_insensitively_and_handles_sentinels() {
        let mut cfg = DriverConfig {
            mode: AudioMode::Shared,
            input_device_id: Some("{0.0.1}.mic".to_string()),
            output_device_id: Some("{0.0.0}.dac".to_string()),
            buffer_frames: 256,
            ..Default::default()
        };
        cfg.host_profiles.insert(
            "Melodics.exe".to_string(),
            HostProfileOverride {
                mode: Some(AudioMode::Exclusive),
                input_device_id: Some("none".to_string()),
                output_device_id: Some("default".to_string()),
                buffer_frames: Some(64),
                exclusive_fallback_to_shared: Some(true),
                ..Default::default()
            },
        );

        let (resolved, matched) = cfg.resolve_for_host(Some("melodics.exe"));
        assert_eq!(matched.as_deref(), Some("Melodics.exe"));
        assert_eq!(resolved.mode, AudioMode::Exclusive);
        assert_eq!(resolved.input_device_id, None);
        assert_eq!(resolved.output_device_id, None);
        assert_eq!(resolved.buffer_frames, 64);
        assert!(resolved.exclusive_fallback_to_shared);
        // Unspecified fields inherit from global.
        assert_eq!(resolved.sample_rate, cfg.sample_rate);
        assert!(resolved.host_profiles.is_empty());

        let (unmatched, key) = cfg.resolve_for_host(Some("REAPER.exe"));
        assert!(key.is_none());
        assert_eq!(unmatched.mode, AudioMode::Shared);
        assert_eq!(unmatched.input_device_id.as_deref(), Some("{0.0.1}.mic"));
        assert_eq!(unmatched.output_device_id.as_deref(), Some("{0.0.0}.dac"));
        assert_eq!(unmatched.buffer_frames, 256);
    }

    #[test]
    fn host_profile_override_from_effective_preserves_pinned_and_diffs_changes() {
        let global = DriverConfig {
            mode: AudioMode::Shared,
            buffer_frames: 256,
            input_device_id: Some("mic-1".to_string()),
            ..Default::default()
        };
        let existing = HostProfileOverride::from_core_settings(&global);
        let mut edited = global.global_only();
        edited.mode = AudioMode::Exclusive;
        edited.input_device_id = None;
        edited.exclusive_fallback_to_shared = true;

        let updated = HostProfileOverride::from_effective(&global, Some(&existing), &edited);
        assert_eq!(updated.mode, Some(AudioMode::Exclusive));
        assert_eq!(updated.input_device_id.as_deref(), Some("none"));
        assert_eq!(updated.buffer_frames, Some(256)); // stayed pinned
        assert_eq!(updated.exclusive_fallback_to_shared, Some(true));
        assert_eq!(updated.output_device_id, None); // still inherits global
    }

    #[test]
    fn loopback_input_id_parsing_formatting_and_profile_roundtrip() {
        assert_eq!(parse_input_source(None), InputSource::Disabled);
        assert_eq!(parse_input_source(Some("  ")), InputSource::Disabled);
        assert_eq!(
            parse_input_source(Some("{0.0.1}.mic")),
            InputSource::Capture("{0.0.1}.mic")
        );
        assert_eq!(
            parse_input_source(Some("loopback:default")),
            InputSource::LoopbackDefault
        );
        assert_eq!(
            parse_input_source(Some("LOOPBACK:")),
            InputSource::LoopbackDefault
        );
        assert_eq!(
            parse_input_source(Some("loopback:{0.0.0}.speakers")),
            InputSource::LoopbackDevice("{0.0.0}.speakers")
        );
        assert!(parse_input_source(Some("loopback:default")).is_loopback());
        assert_eq!(
            parse_input_source(Some("loopback:{0.0.0}.speakers")).raw_endpoint_id(),
            Some("{0.0.0}.speakers")
        );
        assert_eq!(format_loopback_input_id(None), "loopback:default");
        assert_eq!(
            format_loopback_input_id(Some("{0.0.0}.speakers")),
            "loopback:{0.0.0}.speakers"
        );

        let mut cfg = DriverConfig::default();
        cfg.host_profiles.insert(
            "reaper.exe".to_string(),
            HostProfileOverride {
                input_device_id: Some(LOOPBACK_DEFAULT_ID.to_string()),
                ..Default::default()
            },
        );
        let serialized = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: DriverConfig = toml::from_str(&serialized).expect("deserialize");
        let (resolved, matched) = parsed.resolve_for_host(Some("REAPER.EXE"));
        assert_eq!(matched.as_deref(), Some("reaper.exe"));
        assert_eq!(
            parse_input_source(resolved.input_device_id.as_deref()),
            InputSource::LoopbackDefault
        );
    }
}
