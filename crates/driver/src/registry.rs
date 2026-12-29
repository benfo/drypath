//! `DllRegisterServer` / `DllUnregisterServer` Windows registry management.

use drypath_common::{DRIVER_CLSID_STR, DRIVER_NAME};
use windows::Win32::Foundation::{E_ACCESSDENIED, ERROR_FILE_NOT_FOUND, S_OK, WIN32_ERROR};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows_core::{HRESULT, PCWSTR};

use crate::com::module_handle;

const SELFREG_E_CLASS: HRESULT = HRESULT(0x8004_0201_u32 as i32);

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn current_dll_path() -> Result<String, HRESULT> {
    let hmod = module_handle();
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(Some(hmod), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return Err(SELFREG_E_CLASS);
    }
    Ok(String::from_utf16_lossy(&buf[..len]))
}

fn map_reg_error(err: WIN32_ERROR) -> HRESULT {
    if err.0 == 5 {
        E_ACCESSDENIED
    } else {
        SELFREG_E_CLASS
    }
}

fn set_reg_sz(root: HKEY, subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), HRESULT> {
    let subkey_w = to_wide_nul(subkey);
    let mut hkey = HKEY::default();

    let status = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if status.is_err() {
        return Err(map_reg_error(status));
    }

    let name_w = value_name.map(to_wide_nul);
    let name_ptr = match &name_w {
        Some(v) => PCWSTR(v.as_ptr()),
        None => PCWSTR::null(),
    };
    let data_w = to_wide_nul(data);
    let data_bytes =
        unsafe { std::slice::from_raw_parts(data_w.as_ptr() as *const u8, data_w.len() * 2) };

    let set_status = unsafe { RegSetValueExW(hkey, name_ptr, Some(0), REG_SZ, Some(data_bytes)) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }

    if set_status.is_err() {
        return Err(map_reg_error(set_status));
    }
    Ok(())
}

fn delete_reg_tree(root: HKEY, subkey: &str) -> Result<(), HRESULT> {
    let subkey_w = to_wide_nul(subkey);
    let status = unsafe { RegDeleteTreeW(root, PCWSTR(subkey_w.as_ptr())) };
    if status.is_ok() || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(map_reg_error(status))
    }
}

pub fn register_server() -> HRESULT {
    let dll_path = match current_dll_path() {
        Ok(p) => p,
        Err(hr) => return hr,
    };

    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{DRIVER_CLSID_STR}");
    let inproc_key = format!(r"{clsid_key}\InprocServer32");
    let asio_key = format!(r"SOFTWARE\ASIO\{DRIVER_NAME}");

    if let Err(hr) = set_reg_sz(HKEY_LOCAL_MACHINE, &clsid_key, None, DRIVER_NAME) {
        return hr;
    }
    if let Err(hr) = set_reg_sz(HKEY_LOCAL_MACHINE, &inproc_key, None, &dll_path) {
        return hr;
    }
    if let Err(hr) = set_reg_sz(
        HKEY_LOCAL_MACHINE,
        &inproc_key,
        Some("ThreadingModel"),
        "Both",
    ) {
        return hr;
    }
    if let Err(hr) = set_reg_sz(HKEY_LOCAL_MACHINE, &asio_key, Some("CLSID"), DRIVER_CLSID_STR) {
        return hr;
    }
    if let Err(hr) = set_reg_sz(
        HKEY_LOCAL_MACHINE,
        &asio_key,
        Some("Description"),
        DRIVER_NAME,
    ) {
        return hr;
    }

    S_OK
}

pub fn unregister_server() -> HRESULT {
    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{DRIVER_CLSID_STR}");
    let asio_key = format!(r"SOFTWARE\ASIO\{DRIVER_NAME}");

    let mut result = S_OK;
    if let Err(hr) = delete_reg_tree(HKEY_LOCAL_MACHINE, &asio_key) {
        result = hr;
    }
    if let Err(hr) = delete_reg_tree(HKEY_LOCAL_MACHINE, &clsid_key) && result == S_OK {
        result = hr;
    }
    result
}
