//! Lightweight tray mode: no egui renderer, audio device, or driver IPC client.
//! A single hidden window tracks initialized hosts across processes.

use std::collections::BTreeSet;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::process::Command;

use drypath_common::tray::{TRAY_REGISTER_HOST, TRAY_WINDOW_CLASS, TrayGate, host_is_alive, wide};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{Error, PCWSTR, Result};

const TRAY_CALLBACK: u32 = WM_APP + 2;
const OPEN_PANEL: usize = 1;

struct TrayState {
    hosts: BTreeSet<u32>,
    icon: NOTIFYICONDATAW,
    taskbar_created: u32,
    /// Held during startup and final cleanup so a replacement cannot race us.
    gate: Option<TrayGate>,
}

fn open_panel() {
    if !crate::focus_existing_instance()
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = Command::new(exe).creation_flags(CREATE_NO_WINDOW.0).spawn();
    }
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let label = wide("Open DryPath Control Panel");
        let _ = AppendMenuW(menu, MF_STRING, OPEN_PANEL, PCWSTR(label.as_ptr()));
        let mut pos = POINT::default();
        let _ = GetCursorPos(&mut pos);
        let _ = SetForegroundWindow(hwnd);
        let selected = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pos.x,
            pos.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        if selected.0 as usize == OPEN_PANEL {
            open_panel();
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Keep Rust panics from unwinding through a Windows callback.
    std::panic::catch_unwind(|| unsafe { handle_message(hwnd, msg, wparam, lparam) })
        .unwrap_or(LRESULT(0))
}

unsafe fn handle_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayState;
    if !state.is_null() {
        // The Box in run() outlives the window and its message loop. Do not hold
        // a reference across calls that can reenter this window procedure.
        if msg == TRAY_REGISTER_HOST {
            let pid = wparam.0 as u32;
            if host_is_alive(pid) {
                unsafe { (*state).hosts.insert(pid) };
                return LRESULT(1);
            }
            return LRESULT(0);
        }
        if msg == WM_TIMER {
            // Registration holds this gate until its synchronous message has
            // completed. Never wait here: SendMessage could otherwise deadlock.
            if let Ok(Some(gate)) = TrayGate::acquire(0) {
                unsafe { (*state).hosts.retain(|pid| host_is_alive(*pid)) };
                if unsafe { (*state).hosts.is_empty() } {
                    unsafe { (*state).gate = Some(gate) };
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
            }
            return LRESULT(0);
        }
        if msg == TRAY_CALLBACK {
            match lparam.0 as u32 {
                WM_LBUTTONUP => open_panel(),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        if msg == unsafe { (*state).taskbar_created } {
            // Explorer discards notification icons when it restarts.
            let _ = unsafe { Shell_NotifyIconW(NIM_ADD, &(*state).icon) };
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub fn run(pid: u32) -> Result<()> {
    let Some(gate) = TrayGate::acquire(5000)? else {
        return Err(Error::new(
            windows::Win32::Foundation::E_FAIL,
            "Timed out waiting for the tray startup gate",
        ));
    };
    if !host_is_alive(pid) {
        return Ok(());
    }
    let class = wide(TRAY_WINDOW_CLASS);
    if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) } {
        let mut accepted = 0;
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                TRAY_REGISTER_HOST,
                WPARAM(pid as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                2000,
                Some(&mut accepted),
            )
        };
        return if sent.0 != 0 && accepted == 1 {
            Ok(())
        } else {
            Err(Error::new(
                windows::Win32::Foundation::E_FAIL,
                "The existing tray helper did not accept the host",
            ))
        };
    }

    let instance = unsafe { GetModuleHandleW(None)? }.into();
    // Win32 encodes integer resource IDs in the low word of a pointer.
    let resource_id = PCWSTR(std::ptr::without_provenance(1));
    let icon = unsafe { LoadIconW(Some(instance), resource_id)? };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        return Err(Error::from_thread());
    }
    // A hidden top-level window receives TaskbarCreated broadcasts; a
    // message-only window would miss Explorer restart notifications.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class.as_ptr()),
            PCWSTR(class.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?
    };
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    let tip = wide("DryPath is in use - click to open control panel");
    data.szTip[..tip.len()].copy_from_slice(&tip);
    let taskbar = wide("TaskbarCreated");
    let mut state = Box::new(TrayState {
        hosts: BTreeSet::from([pid]),
        icon: data,
        taskbar_created: unsafe { RegisterWindowMessageW(PCWSTR(taskbar.as_ptr())) },
        gate: Some(gate),
    });
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&mut *state as *mut TrayState) as isize,
        )
    };
    let result = (|| {
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &state.icon) }.as_bool() {
            return Err(Error::new(
                windows::Win32::Foundation::E_FAIL,
                "Windows could not add the DryPath notification icon",
            ));
        }
        if unsafe { SetTimer(Some(hwnd), 1, 500, None) } == 0 {
            return Err(Error::from_thread());
        }
        // Publish a fully initialized helper before another host can find it.
        drop(state.gate.take());
        let mut msg = MSG::default();
        loop {
            match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
                -1 => return Err(Error::from_thread()),
                0 => return Ok(()),
                _ => unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                },
            }
        }
    })();
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &state.icon);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
        let _ = UnregisterClassW(PCWSTR(class.as_ptr()), Some(instance));
    }
    result
}
