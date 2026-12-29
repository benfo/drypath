#![cfg(windows)]
// Crate name `DryPath` uses PascalCase so Cargo emits `DryPath.dll` directly on Windows.
#![allow(non_snake_case, clippy::missing_safety_doc)]

pub mod asio_abi;
pub mod com;
pub mod convert;
pub mod drift;
pub mod driver;
pub mod engine;
pub mod hotplug;
pub mod ipc_server;
pub mod registry;
pub mod wasapi;

use std::ffi::c_void;
use std::panic::{self, AssertUnwindSafe};

use windows::Win32::Foundation::{E_FAIL, HMODULE, TRUE};
use windows::Win32::System::LibraryLoader::DisableThreadLibraryCalls;
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows_core::{BOOL, GUID, HRESULT};

/// Executes a closure across an FFI/COM boundary, preventing any Rust panic from unwinding
/// into the host DAW or Windows loader.
pub(crate) fn ffi_guard<T, F>(fallback: T, f: F) -> T
where
    F: FnOnce() -> T,
{
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => fallback,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
    hinst_dll: HMODULE,
    fdw_reason: u32,
    _lpv_reserved: *mut c_void,
) -> BOOL {
    ffi_guard(BOOL(0), || {
        if fdw_reason == DLL_PROCESS_ATTACH {
            com::set_module_handle(hinst_dll);
            unsafe {
                let _ = DisableThreadLibraryCalls(hinst_dll);
            }
        }
        TRUE
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    ffi_guard(E_FAIL, || unsafe {
        com::dll_get_class_object(rclsid, riid, ppv)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    ffi_guard(windows::Win32::Foundation::S_FALSE, com::dll_can_unload_now)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllRegisterServer() -> HRESULT {
    ffi_guard(E_FAIL, registry::register_server)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllUnregisterServer() -> HRESULT {
    ffi_guard(E_FAIL, registry::unregister_server)
}
