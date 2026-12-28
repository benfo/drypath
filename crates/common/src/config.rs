use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::constants::{CONFIG_DIR_NAME, CONFIG_FILE_NAME};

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
        }
    }
}

/// Resolves the per-user configuration file path.
/// Prefers `%APPDATA%\ferric-audio\config.toml`, falling back to `%USERPROFILE%\.config\ferric-audio\config.toml`.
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
        assert_eq!(parsed.buffer_frames, 128);
    }
}
