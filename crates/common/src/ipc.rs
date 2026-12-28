use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::config::{AudioMode, DriverConfig};

/// Maximum allowed IPC message payload size (1 MiB).
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndpointDirection {
    Input,
    Output,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExclusiveFallbackReason {
    /// Device was already in use exclusively by another app (`AUDCLNT_E_DEVICE_IN_USE`).
    DeviceInUse,
    /// Exclusive mode is disabled for this endpoint in Windows Sound Settings (`AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`).
    ExclusiveNotAllowed,
    /// Loopback capture targets the same playback endpoint as output, which Windows requires to run in Shared Mode.
    LoopbackRequiresShared,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointInfo {
    pub id: String,
    pub name: String,
    pub direction: EndpointDirection,
    pub is_default: bool,
    pub channels: u16,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    pub min_period_frames: Option<u32>,
    pub default_period_frames: Option<u32>,
    pub max_period_frames: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverStatus {
    pub active_host: Option<String>,
    pub streaming: bool,
    pub negotiated_mode: AudioMode,
    pub sample_rate: u32,
    pub actual_period_frames: u32,
    pub input_latency_ms: f32,
    pub output_latency_ms: f32,
    pub xruns: u64,
    pub exclusive_released_for_idle: bool,
    #[serde(default)]
    pub fallback_reason: Option<ExclusiveFallbackReason>,
    #[serde(default)]
    pub active_profile: Option<String>,
    #[serde(default)]
    pub output_engine_latency_ms: f32,
    #[serde(default)]
    pub output_buffer_latency_ms: f32,
    #[serde(default)]
    pub input_engine_latency_ms: f32,
    #[serde(default)]
    pub input_buffer_latency_ms: f32,
    #[serde(default)]
    pub drift_ring_latency_ms: f32,
    #[serde(default)]
    pub drift_compensation_active: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySample {
    pub peak_in: f32,
    pub peak_out: f32,
    pub ring_fill_ratio: f32,
    #[serde(default)]
    pub drift_ppm: f32,
    #[serde(default)]
    pub ring_target_ratio: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IpcRequest {
    GetStatus,
    GetConfig,
    ListDevices,
    ApplyConfig(DriverConfig),
    SubscribeTelemetry(bool),
    ResetXruns,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IpcResponse {
    Status(DriverStatus),
    Config(DriverConfig),
    DeviceList(Vec<EndpointInfo>),
    Telemetry(TelemetrySample),
    Ack,
    Error(String),
}

/// Writes a length-prefixed (u32 little-endian) JSON frame to any writer.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, message: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(message)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC frame exceeds maximum allowed size",
        ));
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

/// Reads a length-prefixed (u32 little-endian) JSON frame from any reader.
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC frame exceeds maximum allowed size",
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn ipc_frame_round_trip() {
        let req = IpcRequest::ApplyConfig(DriverConfig::default());
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).expect("write frame");

        let mut cursor = Cursor::new(buf);
        let decoded: IpcRequest = read_frame(&mut cursor).expect("read frame");
        assert_eq!(req, decoded);
    }
}
