/// Human-readable driver name shown in DAW/host ASIO device lists (max 31 ASCII bytes).
pub const DRIVER_NAME: &str = "Ferric Audio";

/// Numeric driver version reported by `IASIO::getDriverVersion`.
pub const DRIVER_VERSION: i32 = 1;

/// Fresh COM CLSID for Ferric Audio (`{A97689F8-E57F-4313-88F2-257C9E27D8E9}`).
pub const DRIVER_CLSID_STR: &str = "{A97689F8-E57F-4313-88F2-257C9E27D8E9}";

/// Raw GUID fields matching `DRIVER_CLSID_STR`.
pub const DRIVER_CLSID_PARTS: (u32, u16, u16, [u8; 8]) = (
    0xA976_89F8,
    0xE57F,
    0x4313,
    [0x88, 0xF2, 0x25, 0x7C, 0x9E, 0x27, 0xD8, 0xE9],
);

/// Windows Named Pipe path used for IPC between `ferric_audio.dll` and `ferric-panel.exe`.
pub const PIPE_NAME: &str = r"\\.\pipe\ferric-audio-driver";

/// Named Win32 event signaled by `ferric_audio.dll` on `init()`/`start()` so `ferric-panel.exe`
/// immediately stops any active direct-WASAPI Test Tone and releases Exclusive mode before the
/// ASIO host opens the output device.
pub const TEST_TONE_STOP_EVENT_NAME: &str = r"Local\ferric-audio-stop-test-tone";

/// Named Win32 event signaled by `ferric-panel.exe` right after the Test Tone's WASAPI client
/// has been stopped and dropped.
pub const TEST_TONE_RELEASED_EVENT_NAME: &str = r"Local\ferric-audio-test-tone-released";

/// Subdirectory under `%APPDATA%` (or `%USERPROFILE%\.config`) storing `config.toml`.
pub const CONFIG_DIR_NAME: &str = "ferric-audio";

/// Configuration filename.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Standalone control panel binary name.
pub const PANEL_EXE_NAME: &str = "ferric-panel.exe";

/// Exact window title of the standalone control panel (used by `IASIO::controlPanel` to focus an existing window).
pub const PANEL_WINDOW_TITLE: &str = "Ferric Audio Control Panel";

/// Supported sample rates advertised by the driver.
pub const SUPPORTED_SAMPLE_RATES: &[u32] = &[44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
