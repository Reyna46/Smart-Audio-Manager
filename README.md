# Smart Audio Manager — Native Windows 11 Audio Mixer & Automation Engine

**Smart Audio Manager** is a lightweight, offline, production-grade Windows 11 audio mixer, device manager, and smart automation utility built in **Rust** + **Slint** + **windows-rs** (Core Audio / WASAPI) + **native Win32 System Tray**.

Zero Electron. Zero Tauri. Zero WebView2. Zero telemetry. Zero administrator privileges required.

---

## Screenshots

| Audio Mixer (Dark) | Audio Mixer (Light) |
| :---: | :---: |
| <img src="docs/screenshots/mixer_dark.png" width="360" alt="Smart Audio Manager Mixer Dark" /> | <img src="docs/screenshots/mixer_light.png" width="360" alt="Smart Audio Manager Mixer Light" /> |

| Devices & Priority Auto-Switch | Profiles & Automation Rules |
| :---: | :---: |
| <img src="docs/screenshots/devices_dark.png" width="360" alt="Devices & Priority" /> | <img src="docs/screenshots/rules_dark.png" width="360" alt="Profiles & Rules" /> |

---

## Key Features

### Core Audio & Mixer
- **Master Output & Microphone Control**: Smooth Fluent volume sliders, quick mute/unmute, stereo **L/R Balance** (automatically hidden on mono hardware), and live audio peak level bars (`IAudioMeterInformation`).
- **Per-Application Audio Mixer**: Real extracted Windows application icons (`SHGetFileInfoW`), multi-session grouping (Chrome/Edge/Discord), individual app volume, mute, L/R balance (`IChannelAudioVolume`), and active audio status dots.
- **Audio Device Management**: Lists active playback and recording endpoints (`IMMDeviceEnumerator`), default endpoint switching (`IPolicyConfig`), per-device volume/mute, and ordered **Device Priority** auto-switching.
- **Per-Application Audio Routing**: Routes individual running apps to specific playback devices via the isolated Windows Audio Policy compatibility layer (`Windows.Media.Internal.AudioPolicyConfig`) where supported by the OS build, with graceful fallback diagnostics if unsupported.
- **Remember App Preferences**: Automatically restores saved per-application volume, mute, balance, and routing preferences whenever the application opens a new audio session.

### Smart Automation & Profiles
- **Built-in & Custom Audio Profiles**: Instant one-click switching for **Gaming**, **Work**, **Night**, **Music**, plus unlimited **Custom Profiles** (snapshot current devices, master/mic levels, and app levels) and **Undo / Restore Previous Settings**.
- **Condition-Action Rule Engine**:
  - **Triggers**: App Launched, App Closed, Device Connected, Device Disconnected, Time of Day (`HH:MM`), Audio Session Created, Communication Call Started / Ended (`IAudioVolumeDuckNotification`).
  - **Actions**: Apply Profile, Set Master Volume, Mute/Unmute App, Set App Volume, Switch Output/Input Device, Restore Previous State.
- **Conflict Prevention & Manual Override**: Rules are evaluated by priority with target-domain locking, per-rule cooldowns, and automatic manual override suppression (`20s` default) whenever you manually adjust a slider or switch devices.

### Windows 11 Native Integration
- **System Tray & Mouse Wheel Volume**: Native `Shell_NotifyIconW` (v4) dynamic volume-level icon, right-click quick menu (Profiles, Mute, Startup, Settings), and mouse-wheel volume scrolling directly over the tray icon.
- **Customizable Global Hotkeys**: Configurable `RegisterHotKey` shortcuts (Toggle Mixer `Ctrl+Alt+A`, Mute Master `Ctrl+Alt+M`, Mute Mic `Ctrl+Alt+K`, Volume Up/Down `Ctrl+Alt+Up/Down`, Cycle Output `Ctrl+Alt+S`).
- **Themes, Multi-Monitor & DPI**: Follows Windows Dark/Light mode (with Dark/Light manual overrides), Per-Monitor DPI v2 scaling, multi-monitor tray-anchored positioning, and `Esc` keyboard dismissal.
- **Import / Export & Startup**: Atomic Serde JSON settings (`%LOCALAPPDATA%\SmartAudioManager\config.json` or portable `smart_audio_config.json`), native file picker import/export, and per-user Windows Startup (`HKCU\...\Run`).

---

## Verified Quality & Performance Highlights

- `cargo fmt --check`: **PASS**
- `cargo clippy --all-targets -- -D warnings`: **0 warnings, 0 errors**
- `cargo test`: **9 / 9 passed** (including live Core Audio enumeration & policy interface probing)
- **Background RAM (Tray Only)**: `28.66 MB` WS on launch (`5.25 MB` Private Bytes); drops to **`4.62 MB` WS** (`9.45 MB` Private) after closing the lazy UI window
- **Background Idle CPU**: **`0.0000%`** (`0.000 ms` over 5s tray-only idle; `0.0260%` after open/close cycles)

See [PERFORMANCE_REPORT.md](PERFORMANCE_REPORT.md) and [ARCHITECTURE.md](ARCHITECTURE.md) for complete measured metrics and COM architecture details.

---

## Build & Package from Source

```powershell
# Format, lint, and test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# Build optimized Release executable
cargo build --release

# Package per-user Windows NSIS installer
makensis installer\smart_audio_manager.nsi
```

### Deliverables
- Release executable: `dist\SmartAudioManager.exe`
- Windows installer: `dist\SmartAudioManager-Setup-1.0.0.exe`
- Architecture guide: `ARCHITECTURE.md`
- Benchmark report: `PERFORMANCE_REPORT.md`
