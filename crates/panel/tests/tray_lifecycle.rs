//! Native smoke test, run explicitly on an interactive Windows desktop:
//! cargo test -p drypath-panel --test tray_lifecycle -- --ignored --test-threads=1

#![cfg(windows)]

use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use drypath_common::PANEL_WINDOW_TITLE;
use drypath_common::tray::{TRAY_WINDOW_CLASS, TrayHost, host_is_alive, wide};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, WM_APP, WM_CLOSE, WM_LBUTTONUP,
};
use windows_core::PCWSTR;

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "tray lifecycle timed out");
        thread::sleep(Duration::from_millis(25));
    }
}

fn tray_present() -> bool {
    let class = wide(TRAY_WINDOW_CLASS);
    unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) }.is_ok()
}

fn panel_window() -> Option<HWND> {
    let title = wide(PANEL_WINDOW_TITLE);
    unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }.ok()
}

struct PanelWindow(HWND);

impl Drop for PanelWindow {
    fn drop(&mut self) {
        let _ = unsafe { PostMessageW(Some(self.0), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

fn click_tray() {
    let class = wide(TRAY_WINDOW_CLASS);
    let hwnd = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) }.unwrap();
    unsafe {
        PostMessageW(
            Some(hwnd),
            WM_APP + 2,
            WPARAM(1),
            LPARAM(WM_LBUTTONUP as isize),
        )
        .unwrap();
    }
}

fn helper(pid: u32) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_DryPathPanel"))
            .args(["--tray-host", &pid.to_string()])
            .spawn()
            .expect("launch tray helper"),
    )
}

#[test]
#[ignore = "subprocess fixture for the native tray smoke test"]
fn marker_owner() {
    if std::env::var_os("DRYPATH_TEST_MARKER_OWNER").is_none() {
        return;
    }
    let _marker = TrayHost::new().expect("host marker");
    loop {
        thread::park();
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop with no DryPath tray already running"]
fn native_tray_tracks_hosts_and_cleans_up_after_crashes() {
    assert!(
        !tray_present(),
        "close existing DryPath hosts before this test"
    );
    assert!(
        panel_window().is_none(),
        "close the control panel before this test"
    );

    // Merely launching tray mode without an initialized driver does nothing.
    let mut inactive = helper(std::process::id());
    eventually(|| inactive.0.try_wait().unwrap().is_some());
    assert!(!tray_present());

    let marker = TrayHost::new().expect("first host");
    let mut first = helper(std::process::id());
    eventually(tray_present);
    assert!(first.0.try_wait().unwrap().is_none());

    let mut other_host = Process(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "marker_owner"])
            .env("DRYPATH_TEST_MARKER_OWNER", "1")
            .stdout(Stdio::null())
            .spawn()
            .expect("second host process"),
    );
    eventually(|| host_is_alive(other_host.0.id()));

    // Concurrent helper launches share the existing tray process.
    let mut second = helper(other_host.0.id());
    let mut duplicate = helper(other_host.0.id());
    eventually(|| second.0.try_wait().unwrap().is_some());
    eventually(|| duplicate.0.try_wait().unwrap().is_some());
    assert!(first.0.try_wait().unwrap().is_none());

    // Releasing one host leaves the other host's icon running.
    drop(marker);
    thread::sleep(Duration::from_millis(1100));
    assert!(tray_present());
    assert!(first.0.try_wait().unwrap().is_none());

    // Clicking opens the normal panel, and closing it leaves the tray running.
    click_tray();
    eventually(|| panel_window().is_some());
    let panel = PanelWindow(panel_window().unwrap());
    click_tray();
    thread::sleep(Duration::from_millis(200));
    assert_eq!(panel_window(), Some(panel.0));
    drop(panel);
    eventually(|| panel_window().is_none());
    assert!(tray_present());

    // A manually visible panel also survives the last driver's release.
    click_tray();
    eventually(|| panel_window().is_some());
    let panel = PanelWindow(panel_window().unwrap());

    // No unload callback is required when the final host crashes.
    other_host.0.kill().expect("simulate host crash");
    other_host.0.wait().unwrap();
    eventually(|| first.0.try_wait().unwrap().is_some());
    assert!(!tray_present());
    assert_eq!(panel_window(), Some(panel.0));
    drop(panel);
    eventually(|| panel_window().is_none());

    // A new session can start after the previous helper has shut down.
    let marker = TrayHost::new().expect("new host session");
    let mut restarted = helper(std::process::id());
    eventually(tray_present);
    drop(marker);
    eventually(|| restarted.0.try_wait().unwrap().is_some());
    assert!(!tray_present());
}
