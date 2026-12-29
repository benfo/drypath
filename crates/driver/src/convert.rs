//! Allocation-free, lock-free real-time audio sample format conversion between planar ASIO
//! buffers and interleaved WASAPI device buffers.

use drypath_common::SampleType;

/// Concrete interleaved PCM/Float wire format negotiated with WASAPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasapiSampleFormat {
    Float32,
    Int32,
    /// 24-bit signed PCM left-justified inside a 32-bit container (MSB-aligned, LSB zeroed).
    Int24In32,
    /// 24-bit packed signed PCM (3 bytes per sample, little-endian).
    Int24Packed,
    Int16,
}

impl WasapiSampleFormat {
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            WasapiSampleFormat::Float32
            | WasapiSampleFormat::Int32
            | WasapiSampleFormat::Int24In32 => 4,
            WasapiSampleFormat::Int24Packed => 3,
            WasapiSampleFormat::Int16 => 2,
        }
    }
}

/// Result of converting one output block from ASIO planar channels into WASAPI interleaved output.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutputBlockStats {
    pub peak: f32,
    pub is_silent: bool,
}

/// Threshold below which output is treated as digital silence (~ -120 dBFS).
const SILENCE_THRESHOLD: f32 = 1e-6;

/// Reads one normalized `f32` sample (`[-1.0, 1.0]`) from a planar ASIO buffer at `frame`.
#[inline(always)]
pub unsafe fn read_asio_sample(buf: *const u8, sample_type: SampleType, frame: usize) -> f32 {
    match sample_type {
        SampleType::Float32 => {
            let ptr = unsafe { buf.add(frame * 4) };
            let bytes = unsafe { std::ptr::read_unaligned(ptr as *const [u8; 4]) };
            f32::from_le_bytes(bytes)
        }
        SampleType::Int24 => {
            let ptr = unsafe { buf.add(frame * 3) };
            let b0 = unsafe { *ptr } as i32;
            let b1 = unsafe { *ptr.add(1) } as i32;
            let b2 = unsafe { *ptr.add(2) as i8 } as i32; // sign-extended
            let val = b0 | (b1 << 8) | (b2 << 16);
            (val as f32) * (1.0 / 8_388_608.0)
        }
        SampleType::Int16 => {
            let ptr = unsafe { buf.add(frame * 2) };
            let bytes = unsafe { std::ptr::read_unaligned(ptr as *const [u8; 2]) };
            let val = i16::from_le_bytes(bytes);
            (val as f32) * (1.0 / 32_768.0)
        }
    }
}

/// Writes one normalized `f32` sample (`[-1.0, 1.0]`) into a planar ASIO buffer at `frame`.
#[inline(always)]
pub unsafe fn write_asio_sample(
    buf: *mut u8,
    sample_type: SampleType,
    frame: usize,
    sample: f32,
) {
    let clamped = sample.clamp(-1.0, 1.0);
    match sample_type {
        SampleType::Float32 => {
            let ptr = unsafe { buf.add(frame * 4) };
            unsafe { std::ptr::write_unaligned(ptr as *mut [u8; 4], clamped.to_le_bytes()) };
        }
        SampleType::Int24 => {
            let v = (clamped * 8_388_607.0).round() as i32;
            let ptr = unsafe { buf.add(frame * 3) };
            unsafe {
                *ptr = v as u8;
                *ptr.add(1) = (v >> 8) as u8;
                *ptr.add(2) = (v >> 16) as u8;
            }
        }
        SampleType::Int16 => {
            let v = (clamped * 32_767.0).round() as i16;
            let ptr = unsafe { buf.add(frame * 2) };
            unsafe { std::ptr::write_unaligned(ptr as *mut [u8; 2], v.to_le_bytes()) };
        }
    }
}

/// Writes one normalized `f32` sample into an interleaved WASAPI buffer at byte offset `dst`.
#[inline(always)]
pub unsafe fn write_wasapi_sample(dst: *mut u8, format: WasapiSampleFormat, sample: f32) {
    let clamped = sample.clamp(-1.0, 1.0);
    match format {
        WasapiSampleFormat::Float32 => {
            unsafe { std::ptr::write_unaligned(dst as *mut [u8; 4], clamped.to_le_bytes()) };
        }
        WasapiSampleFormat::Int32 => {
            let v = ((clamped as f64) * 2_147_483_647.0).round() as i32;
            unsafe { std::ptr::write_unaligned(dst as *mut [u8; 4], v.to_le_bytes()) };
        }
        WasapiSampleFormat::Int24In32 => {
            let v = ((clamped * 8_388_607.0).round() as i32) << 8;
            unsafe { std::ptr::write_unaligned(dst as *mut [u8; 4], v.to_le_bytes()) };
        }
        WasapiSampleFormat::Int24Packed => {
            let v = (clamped * 8_388_607.0).round() as i32;
            unsafe {
                *dst = v as u8;
                *dst.add(1) = (v >> 8) as u8;
                *dst.add(2) = (v >> 16) as u8;
            }
        }
        WasapiSampleFormat::Int16 => {
            let v = (clamped * 32_767.0).round() as i16;
            unsafe { std::ptr::write_unaligned(dst as *mut [u8; 2], v.to_le_bytes()) };
        }
    }
}

/// Reads one normalized `f32` sample from an interleaved WASAPI capture buffer at byte offset `src`.
#[inline(always)]
pub unsafe fn read_wasapi_sample(src: *const u8, format: WasapiSampleFormat) -> f32 {
    match format {
        WasapiSampleFormat::Float32 => {
            let bytes = unsafe { std::ptr::read_unaligned(src as *const [u8; 4]) };
            f32::from_le_bytes(bytes)
        }
        WasapiSampleFormat::Int32 => {
            let bytes = unsafe { std::ptr::read_unaligned(src as *const [u8; 4]) };
            let v = i32::from_le_bytes(bytes);
            ((v as f64) * (1.0 / 2_147_483_648.0)) as f32
        }
        WasapiSampleFormat::Int24In32 => {
            let bytes = unsafe { std::ptr::read_unaligned(src as *const [u8; 4]) };
            let v = i32::from_le_bytes(bytes) >> 8;
            (v as f32) * (1.0 / 8_388_608.0)
        }
        WasapiSampleFormat::Int24Packed => {
            let b0 = unsafe { *src } as i32;
            let b1 = unsafe { *src.add(1) } as i32;
            let b2 = unsafe { *src.add(2) as i8 } as i32;
            let v = b0 | (b1 << 8) | (b2 << 16);
            (v as f32) * (1.0 / 8_388_608.0)
        }
        WasapiSampleFormat::Int16 => {
            let bytes = unsafe { std::ptr::read_unaligned(src as *const [u8; 2]) };
            let v = i16::from_le_bytes(bytes);
            (v as f32) * (1.0 / 32_768.0)
        }
    }
}

/// Converts planar ASIO output buffers (`channel_ptrs[ch]` = pointer for device channel `ch`, or null
/// if inactive) into an interleaved WASAPI render buffer, returning peak level and silence flag.
///
/// Strictly allocation-free and lock-free.
pub unsafe fn planar_asio_to_interleaved_wasapi(
    channel_ptrs: &[*const u8],
    asio_sample_type: SampleType,
    wasapi_dst: *mut u8,
    wasapi_format: WasapiSampleFormat,
    wasapi_channels: usize,
    frames: usize,
) -> OutputBlockStats {
    let bps = wasapi_format.bytes_per_sample();
    let mut peak: f32 = 0.0;

    for frame in 0..frames {
        let frame_base = frame * wasapi_channels;
        for ch in 0..wasapi_channels {
            let sample = match channel_ptrs.get(ch).copied() {
                Some(ptr) if !ptr.is_null() => {
                    let s = unsafe { read_asio_sample(ptr, asio_sample_type, frame) };
                    let abs = s.abs();
                    if abs > peak {
                        peak = abs;
                    }
                    s
                }
                _ => 0.0,
            };
            let dst_ptr = unsafe { wasapi_dst.add((frame_base + ch) * bps) };
            unsafe { write_wasapi_sample(dst_ptr, wasapi_format, sample) };
        }
    }

    OutputBlockStats {
        peak,
        is_silent: peak < SILENCE_THRESHOLD,
    }
}

/// Inspects planar ASIO output buffers for peak amplitude without writing to a WASAPI buffer
/// (used in Exclusive auto-release standby mode to detect audio wake-up).
pub unsafe fn scan_asio_output_peak(
    channel_ptrs: &[*const u8],
    asio_sample_type: SampleType,
    frames: usize,
) -> OutputBlockStats {
    let mut peak: f32 = 0.0;
    for &ptr in channel_ptrs {
        if ptr.is_null() {
            continue;
        }
        for frame in 0..frames {
            let abs = unsafe { read_asio_sample(ptr, asio_sample_type, frame) }.abs();
            if abs > peak {
                peak = abs;
            }
        }
    }
    OutputBlockStats {
        peak,
        is_silent: peak < SILENCE_THRESHOLD,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_all_wasapi_formats() {
        let samples = [-1.0_f32, -0.5, 0.0, 0.25, 0.75, 0.999];
        let formats = [
            (WasapiSampleFormat::Float32, 1e-6),
            (WasapiSampleFormat::Int32, 1e-6),
            (WasapiSampleFormat::Int24In32, 1e-5),
            (WasapiSampleFormat::Int24Packed, 1e-5),
            (WasapiSampleFormat::Int16, 1e-3),
        ];

        for (fmt, tol) in formats {
            let mut buf = [0u8; 4];
            for &s in &samples {
                unsafe {
                    write_wasapi_sample(buf.as_mut_ptr(), fmt, s);
                    let out = read_wasapi_sample(buf.as_ptr(), fmt);
                    assert!(
                        (out - s).abs() <= tol,
                        "fmt={fmt:?} in={s} out={out} diff={}",
                        (out - s).abs()
                    );
                }
            }
        }
    }

    #[test]
    fn planar_float32_to_interleaved_int16_and_silence_detection() {
        let left: [f32; 4] = [0.0, 0.5, -0.5, 1.0];
        let right: [f32; 4] = [0.0, -0.25, 0.25, -1.0];
        let ptrs = [left.as_ptr() as *const u8, right.as_ptr() as *const u8];
        let mut out = vec![0u8; 4 * 2 * 2];

        let stats = unsafe {
            planar_asio_to_interleaved_wasapi(
                &ptrs,
                SampleType::Float32,
                out.as_mut_ptr(),
                WasapiSampleFormat::Int16,
                2,
                4,
            )
        };
        assert!(!stats.is_silent);
        assert!((stats.peak - 1.0).abs() < 1e-6);

        let decoded: Vec<i16> = out
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c))
            .collect();
        assert_eq!(decoded[0], 0);
        assert_eq!(decoded[1], 0);
        assert_eq!(decoded[2], 16384);
        assert_eq!(decoded[3], -8192);
        assert_eq!(decoded[6], 32767);
        assert_eq!(decoded[7], -32767);

        // Silent buffer check
        let zeros = [0.0_f32; 4];
        let silent_ptrs = [zeros.as_ptr() as *const u8, zeros.as_ptr() as *const u8];
        let silent_stats = unsafe { scan_asio_output_peak(&silent_ptrs, SampleType::Float32, 4) };
        assert!(silent_stats.is_silent);
        assert_eq!(silent_stats.peak, 0.0);
    }
}
