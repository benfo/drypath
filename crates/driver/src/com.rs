//! COM class factory, module handle storage, and DLL reference tracking.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use drypath_common::DRIVER_CLSID_PARTS;
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_POINTER, HMODULE,
    S_FALSE, S_OK,
};
use windows_core::{BOOL, GUID, HRESULT};

use crate::driver::DryPathAsioDriver;
use crate::ffi_guard;

pub const CLSID_DRYPATH_AUDIO: GUID = GUID::from_values(
    DRIVER_CLSID_PARTS.0,
    DRIVER_CLSID_PARTS.1,
    DRIVER_CLSID_PARTS.2,
    DRIVER_CLSID_PARTS.3,
);

pub const IID_IUNKNOWN: GUID = GUID::from_values(
    0x0000_0000,
    0x0000,
    0x0000,
    [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
);

pub const IID_ICLASS_FACTORY: GUID = GUID::from_values(
    0x0000_0001,
    0x0000,
    0x0000,
    [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
);

static MODULE_HANDLE: AtomicUsize = AtomicUsize::new(0);
static DLL_OBJECT_COUNT: AtomicU32 = AtomicU32::new(0);
static DLL_LOCK_COUNT: AtomicU32 = AtomicU32::new(0);

pub fn set_module_handle(handle: HMODULE) {
    MODULE_HANDLE.store(handle.0 as usize, Ordering::Release);
}

pub fn module_handle() -> HMODULE {
    HMODULE(MODULE_HANDLE.load(Ordering::Acquire) as *mut c_void)
}

pub fn increment_object_count() {
    DLL_OBJECT_COUNT.fetch_add(1, Ordering::AcqRel);
}

pub fn decrement_object_count() {
    DLL_OBJECT_COUNT.fetch_sub(1, Ordering::AcqRel);
}

pub fn dll_can_unload_now() -> HRESULT {
    let objects = DLL_OBJECT_COUNT.load(Ordering::Acquire);
    let locks = DLL_LOCK_COUNT.load(Ordering::Acquire);
    if objects == 0 && locks == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

pub unsafe fn dll_get_class_object(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = std::ptr::null_mut();
    }
    if rclsid.is_null() || riid.is_null() {
        return E_POINTER;
    }

    let clsid = unsafe { *rclsid };
    if clsid != CLSID_DRYPATH_AUDIO {
        return CLASS_E_CLASSNOTAVAILABLE;
    }

    let factory = ClassFactory::new_raw();
    let hr = unsafe { cf_query_interface(factory.cast(), riid, ppv) };
    // Release the creator's initial reference; on QI success refcount stays 1, on failure it frees.
    unsafe {
        cf_release(factory.cast());
    }
    hr
}

#[repr(C)]
pub struct IClassFactoryVtbl {
    pub query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv_object: *mut *mut c_void,
    ) -> HRESULT,
    pub add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    pub release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    pub create_instance: unsafe extern "system" fn(
        this: *mut c_void,
        p_unk_outer: *mut c_void,
        riid: *const GUID,
        ppv_object: *mut *mut c_void,
    ) -> HRESULT,
    pub lock_server: unsafe extern "system" fn(this: *mut c_void, f_lock: BOOL) -> HRESULT,
}

#[repr(C)]
struct ClassFactory {
    lp_vtbl: *const IClassFactoryVtbl,
    ref_count: AtomicU32,
}

static CLASS_FACTORY_VTBL: IClassFactoryVtbl = IClassFactoryVtbl {
    query_interface: cf_query_interface,
    add_ref: cf_add_ref,
    release: cf_release,
    create_instance: cf_create_instance,
    lock_server: cf_lock_server,
};

impl ClassFactory {
    fn new_raw() -> *mut Self {
        increment_object_count();
        Box::into_raw(Box::new(Self {
            lp_vtbl: &CLASS_FACTORY_VTBL,
            ref_count: AtomicU32::new(1),
        }))
    }
}

unsafe extern "system" fn cf_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv_object: *mut *mut c_void,
) -> HRESULT {
    ffi_guard(E_FAIL, || {
        if ppv_object.is_null() {
            return E_POINTER;
        }
        unsafe {
            *ppv_object = std::ptr::null_mut();
        }
        if this.is_null() || riid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_ICLASS_FACTORY {
            unsafe {
                cf_add_ref(this);
                *ppv_object = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    })
}

unsafe extern "system" fn cf_add_ref(this: *mut c_void) -> u32 {
    ffi_guard(0, || {
        if this.is_null() {
            return 0;
        }
        let factory = unsafe { &*(this as *const ClassFactory) };
        factory.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    })
}

unsafe extern "system" fn cf_release(this: *mut c_void) -> u32 {
    ffi_guard(0, || {
        if this.is_null() {
            return 0;
        }
        let factory = unsafe { &*(this as *const ClassFactory) };
        let prev = factory.ref_count.fetch_sub(1, Ordering::Release);
        let remaining = prev.saturating_sub(1);
        if remaining == 0 {
            std::sync::atomic::fence(Ordering::Acquire);
            unsafe {
                drop(Box::from_raw(this as *mut ClassFactory));
            }
            decrement_object_count();
        }
        remaining
    })
}

unsafe extern "system" fn cf_create_instance(
    _this: *mut c_void,
    p_unk_outer: *mut c_void,
    riid: *const GUID,
    ppv_object: *mut *mut c_void,
) -> HRESULT {
    ffi_guard(E_FAIL, || {
        if ppv_object.is_null() {
            return E_POINTER;
        }
        unsafe {
            *ppv_object = std::ptr::null_mut();
        }
        if !p_unk_outer.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        if riid.is_null() {
            return E_POINTER;
        }

        let driver = DryPathAsioDriver::new_raw();
        let vtbl = unsafe { &*(*driver).lp_vtbl };
        let hr = unsafe { (vtbl.query_interface)(driver.cast(), riid, ppv_object) };
        unsafe {
            (vtbl.release)(driver.cast());
        }
        hr
    })
}

unsafe extern "system" fn cf_lock_server(_this: *mut c_void, f_lock: BOOL) -> HRESULT {
    ffi_guard(E_FAIL, || {
        if f_lock.as_bool() {
            DLL_LOCK_COUNT.fetch_add(1, Ordering::AcqRel);
        } else {
            let _ = DLL_LOCK_COUNT.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                Some(v.saturating_sub(1))
            });
        }
        S_OK
    })
}
