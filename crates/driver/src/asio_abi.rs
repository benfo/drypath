//! Binary-compatible Windows x64 ABI definitions for Steinberg's `IASIO` interface and
//! associated structures (`asio.h` / `iasiodrv.h` under MSVC `#pragma pack(push, 4)`).

use std::ffi::{c_char, c_void};

use windows_core::{GUID, HRESULT};

pub type AsioBool = i32;
pub type AsioError = i32;
pub type AsioSampleRate = f64;
pub type AsioSampleType = i32;

pub const ASIO_FALSE: AsioBool = 0;
pub const ASIO_TRUE: AsioBool = 1;

// ASIOError codes (`asio.h`)
pub const ASE_OK: AsioError = 0;
pub const ASE_SUCCESS: AsioError = 0x3f48_47a0;
pub const ASE_NOT_PRESENT: AsioError = -1000;
pub const ASE_HW_MALFUNCTION: AsioError = -999;
pub const ASE_INVALID_PARAMETER: AsioError = -998;
pub const ASE_INVALID_MODE: AsioError = -997;
pub const ASE_SP_NOT_ADVANCING: AsioError = -996;
pub const ASE_NO_CLOCK: AsioError = -995;
pub const ASE_NO_MEMORY: AsioError = -994;

// Little-endian ASIOSampleType constants (`asio.h`)
pub const ASIOST_INT16_LSB: AsioSampleType = 16;
pub const ASIOST_INT24_LSB: AsioSampleType = 17;
pub const ASIOST_INT32_LSB: AsioSampleType = 18;
pub const ASIOST_FLOAT32_LSB: AsioSampleType = 19;
pub const ASIOST_FLOAT64_LSB: AsioSampleType = 20;

// ASIOMessageSelector constants (`asio.h`)
pub const K_ASIO_SELECTOR_SUPPORTED: i32 = 1;
pub const K_ASIO_ENGINE_VERSION: i32 = 2;
pub const K_ASIO_RESET_REQUEST: i32 = 3;
pub const K_ASIO_BUFFER_SIZE_CHANGE: i32 = 4;
pub const K_ASIO_RESYNC_REQUEST: i32 = 5;
pub const K_ASIO_LATENCIES_CHANGED: i32 = 6;
pub const K_ASIO_SUPPORTS_TIME_INFO: i32 = 7;
pub const K_ASIO_SUPPORTS_TIME_CODE: i32 = 8;

/// Steinberg `ASIO64Bit` (`ASIOSamples` / `ASIOTimeStamp`) when `NATIVE_INT64 == 0` on Windows.
/// Note that `hi` precedes `lo` in memory.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Asio64Bit {
    pub hi: u32,
    pub lo: u32,
}

impl Asio64Bit {
    pub const fn from_u64(value: u64) -> Self {
        Self {
            hi: (value >> 32) as u32,
            lo: value as u32,
        }
    }

    pub const fn to_u64(self) -> u64 {
        ((self.hi as u64) << 32) | (self.lo as u64)
    }
}

pub type AsioSamples = Asio64Bit;
pub type AsioTimeStamp = Asio64Bit;

#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioClockSource {
    pub index: i32,
    pub associated_channel: i32,
    pub associated_group: i32,
    pub is_current_source: AsioBool,
    pub name: [c_char; 32],
}

#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioChannelInfo {
    pub channel: i32,
    pub is_input: AsioBool,
    pub is_active: AsioBool,
    pub channel_group: i32,
    pub sample_type: AsioSampleType,
    pub name: [c_char; 32],
}

#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioBufferInfo {
    pub is_input: AsioBool,
    pub channel_num: i32,
    pub buffers: [*mut c_void; 2],
}

#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioTimeInfo {
    pub speed: f64,
    pub system_time: AsioTimeStamp,
    pub sample_position: AsioSamples,
    pub sample_rate: AsioSampleRate,
    pub flags: u32,
    pub reserved: [c_char; 12],
}

#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioTimeCode {
    pub speed: f64,
    pub time_code_samples: AsioSamples,
    pub flags: u32,
    pub future: [c_char; 64],
}

#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioTime {
    pub reserved: [i32; 4],
    pub time_info: AsioTimeInfo,
    pub time_code: AsioTimeCode,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
pub struct AsioCallbacks {
    pub buffer_switch: Option<unsafe extern "C" fn(double_buffer_index: i32, direct_process: AsioBool)>,
    pub sample_rate_did_change: Option<unsafe extern "C" fn(s_rate: AsioSampleRate)>,
    pub asio_message: Option<
        unsafe extern "C" fn(
            selector: i32,
            value: i32,
            message: *mut c_void,
            opt: *mut f64,
        ) -> i32,
    >,
    pub buffer_switch_time_info: Option<
        unsafe extern "C" fn(
            params: *mut AsioTime,
            double_buffer_index: i32,
            direct_process: AsioBool,
        ) -> *mut AsioTime,
    >,
}

/// Complete COM vtable for `interface IASIO : public IUnknown` on 64-bit Windows (`x86_64`).
/// Exact slot ordering matches Steinberg's `iasiodrv.h` (3 `IUnknown` + 21 `IASIO` methods).
#[repr(C)]
pub struct IAsioVtbl {
    // IUnknown (slots 0..=2)
    pub query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv_object: *mut *mut c_void,
    ) -> HRESULT,
    pub add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    pub release: unsafe extern "system" fn(this: *mut c_void) -> u32,

    // IASIO (slots 3..=23)
    pub init: unsafe extern "system" fn(this: *mut c_void, sys_handle: *mut c_void) -> AsioBool,
    pub get_driver_name: unsafe extern "system" fn(this: *mut c_void, name: *mut c_char),
    pub get_driver_version: unsafe extern "system" fn(this: *mut c_void) -> i32,
    pub get_error_message: unsafe extern "system" fn(this: *mut c_void, string: *mut c_char),
    pub start: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub stop: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub get_channels: unsafe extern "system" fn(
        this: *mut c_void,
        num_input_channels: *mut i32,
        num_output_channels: *mut i32,
    ) -> AsioError,
    pub get_latencies: unsafe extern "system" fn(
        this: *mut c_void,
        input_latency: *mut i32,
        output_latency: *mut i32,
    ) -> AsioError,
    pub get_buffer_size: unsafe extern "system" fn(
        this: *mut c_void,
        min_size: *mut i32,
        max_size: *mut i32,
        preferred_size: *mut i32,
        granularity: *mut i32,
    ) -> AsioError,
    pub can_sample_rate:
        unsafe extern "system" fn(this: *mut c_void, sample_rate: AsioSampleRate) -> AsioError,
    pub get_sample_rate: unsafe extern "system" fn(
        this: *mut c_void,
        sample_rate: *mut AsioSampleRate,
    ) -> AsioError,
    pub set_sample_rate:
        unsafe extern "system" fn(this: *mut c_void, sample_rate: AsioSampleRate) -> AsioError,
    pub get_clock_sources: unsafe extern "system" fn(
        this: *mut c_void,
        clocks: *mut AsioClockSource,
        num_sources: *mut i32,
    ) -> AsioError,
    pub set_clock_source:
        unsafe extern "system" fn(this: *mut c_void, reference: i32) -> AsioError,
    pub get_sample_position: unsafe extern "system" fn(
        this: *mut c_void,
        s_pos: *mut AsioSamples,
        t_stamp: *mut AsioTimeStamp,
    ) -> AsioError,
    pub get_channel_info:
        unsafe extern "system" fn(this: *mut c_void, info: *mut AsioChannelInfo) -> AsioError,
    pub create_buffers: unsafe extern "system" fn(
        this: *mut c_void,
        buffer_infos: *mut AsioBufferInfo,
        num_channels: i32,
        buffer_size: i32,
        callbacks: *mut AsioCallbacks,
    ) -> AsioError,
    pub dispose_buffers: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub control_panel: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub future: unsafe extern "system" fn(
        this: *mut c_void,
        selector: i32,
        opt: *mut c_void,
    ) -> AsioError,
    pub output_ready: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
}

/// Copies a Rust UTF-8 string into a fixed-size NUL-terminated C buffer, truncating safely.
pub fn write_c_string(dst: &mut [c_char], text: &str) {
    if dst.is_empty() {
        return;
    }
    dst.fill(0);
    let max_bytes = dst.len() - 1;
    let bytes = text.as_bytes();
    let copy_len = bytes.len().min(max_bytes);
    for (slot, &b) in dst.iter_mut().take(copy_len).zip(bytes.iter()) {
        *slot = b as c_char;
    }
    dst[copy_len] = 0;
}

/// Converts a `drypath_common::SampleType` to the corresponding ASIO little-endian sample type.
pub const fn to_asio_sample_type(sample_type: drypath_common::SampleType) -> AsioSampleType {
    match sample_type {
        drypath_common::SampleType::Float32 => ASIOST_FLOAT32_LSB,
        drypath_common::SampleType::Int24 => ASIOST_INT24_LSB,
        drypath_common::SampleType::Int16 => ASIOST_INT16_LSB,
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, offset_of, size_of};

    use super::*;

    #[test]
    fn verify_asio_struct_layouts_pack4_x64() {
        assert_eq!(size_of::<Asio64Bit>(), 8);
        assert_eq!(offset_of!(Asio64Bit, hi), 0);
        assert_eq!(offset_of!(Asio64Bit, lo), 4);

        assert_eq!(size_of::<AsioClockSource>(), 48);
        assert_eq!(offset_of!(AsioClockSource, name), 16);

        assert_eq!(size_of::<AsioChannelInfo>(), 52);
        assert_eq!(offset_of!(AsioChannelInfo, sample_type), 16);
        assert_eq!(offset_of!(AsioChannelInfo, name), 20);

        assert_eq!(size_of::<AsioBufferInfo>(), 24);
        assert_eq!(offset_of!(AsioBufferInfo, is_input), 0);
        assert_eq!(offset_of!(AsioBufferInfo, channel_num), 4);
        assert_eq!(offset_of!(AsioBufferInfo, buffers), 8);

        assert_eq!(size_of::<AsioCallbacks>(), 32);
        assert_eq!(align_of::<AsioCallbacks>(), 4);

        assert_eq!(size_of::<AsioTimeInfo>(), 48);
        assert_eq!(size_of::<AsioTimeCode>(), 84);
        assert_eq!(size_of::<AsioTime>(), 148);
        assert_eq!(offset_of!(AsioTime, time_info), 16);
        assert_eq!(offset_of!(AsioTime, time_code), 64);

        // 3 IUnknown + 21 IASIO = 24 pointers on x64
        assert_eq!(size_of::<IAsioVtbl>(), 24 * size_of::<usize>());
    }

    #[test]
    fn verify_asio_64bit_hi_lo_order() {
        let v = Asio64Bit::from_u64(0x1122_3344_5566_7788);
        let hi = v.hi;
        let lo = v.lo;
        assert_eq!(hi, 0x1122_3344);
        assert_eq!(lo, 0x5566_7788);
        assert_eq!(v.to_u64(), 0x1122_3344_5566_7788);
    }
}
