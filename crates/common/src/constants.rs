/// Human-readable driver name shown in DAW/host ASIO device lists (max 31 ASCII bytes).
pub const DRIVER_NAME: &str = "DryPath Audio";

/// Numeric driver version reported by `IASIO::getDriverVersion`.
pub const DRIVER_VERSION: i32 = 1;

/// Fresh COM CLSID for DryPath Audio (`{B739A8BE-E19B-41D2-8935-8644125B2209}`).
pub const DRIVER_CLSID_STR: &str = "{B739A8BE-E19B-41D2-8935-8644125B2209}";

/// Raw GUID fields matching `DRIVER_CLSID_STR`.
pub const DRIVER_CLSID_PARTS: (u32, u16, u16, [u8; 8]) = (
    0xB739_A8BE,
    0xE19B,
    0x41D2,
    [0x89, 0x35, 0x86, 0x44, 0x12, 0x5B, 0x22, 0x09],
);

/// Windows Named Pipe path used for IPC between `DryPath.dll` and `DryPathPanel.exe`.
pub const PIPE_NAME: &str = r"\\.\pipe\drypath-audio";

/// Named Win32 event signaled by `DryPath.dll` on `init()`/`start()` so `DryPathPanel.exe`
/// immediately stops any active direct-WASAPI Test Tone and releases Exclusive mode before the
/// ASIO host opens the output device.
pub const TEST_TONE_STOP_EVENT_NAME: &str = r"Local\drypath-audio-stop-test-tone";

/// Named Win32 event signaled by `DryPathPanel.exe` right after the Test Tone's WASAPI client
/// has been stopped and dropped.
pub const TEST_TONE_RELEASED_EVENT_NAME: &str = r"Local\drypath-audio-test-tone-released";

/// Subdirectory under `%APPDATA%` (or `%USERPROFILE%\.config`) storing `config.toml`.
pub const CONFIG_DIR_NAME: &str = "drypath-audio";

/// Configuration filename.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Standalone control panel binary name.
pub const PANEL_EXE_NAME: &str = "DryPathPanel.exe";

/// Exact window title of the standalone control panel (used to focus an existing window).
pub const PANEL_WINDOW_TITLE: &str = "DryPath Audio Control Panel";

/// Supported sample rates advertised by the driver.
pub const SUPPORTED_SAMPLE_RATES: &[u32] = &[44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
