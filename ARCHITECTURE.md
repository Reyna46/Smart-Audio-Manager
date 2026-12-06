# Smart Audio Manager — System Architecture

## Design Philosophy
**Smart Audio Manager** is engineered around two core goals:
1. **Zero-bloat native Windows integration** (Rust stable + Slint software renderer + `windows-rs` Core Audio/WASAPI + Win32 tray).
2. **Ultra-low idle footprint** (target: `< 30 MB` background RAM, `< 0.5%` idle CPU) achieved through lazy UI creation, pure event-driven COM notifications, and strict peak-meter suspension when hidden.

---

## Threading & Lifecycle Model

```
┌─────────────────────────────────────────────────────────────────────┐
│ Thread 1: Main Thread (Slint Event Loop)                            │
│  - Runs `slint::run_event_loop_until_quit()`                        │
│  - ZERO `MainWindow` exists at startup or when hidden               │
│  - Lazily constructs `MainWindow` on Tray click / Hotkey            │
│  - Runs 20 Hz peak timer ONLY while visible; drops window + trims   │
│    working set immediately upon hide/close                          │
├─────────────────────────────────────────────────────────────────────┤
│ Thread 2: Core Audio / WASAPI COM Worker (`audio-core-worker`)      │
│  - Initialized with `COINIT_MULTITHREADED`                          │
│  - Registers `IMMNotificationClient`, `IAudioEndpointVolumeCallback`│
│    (render + capture), `IAudioSessionNotification`,                 │
│    `IAudioSessionEvents`, and `IAudioVolumeDuckNotification`        │
│  - Queries `IAudioMeterInformation` ONLY when `meters_active=true`  │
│  - Recovers cleanly from Bluetooth switches, device removal, and    │
│    `DisconnectReasonServerShutdown` (Windows AudioSrv restart)      │
├─────────────────────────────────────────────────────────────────────┤
│ Thread 3: Native Win32 Tray & Hotkey Host (`win32-tray-host`)       │
│  - `Shell_NotifyIconW` (v4) with dynamic volume-level ARGB icon     │
│  - `WH_MOUSE_LL` fast-path filter: ignores everything except        │
│    `WM_MOUSEWHEEL` within `Shell_NotifyIconGetRect`                 │
│  - `RegisterHotKey` for user-customizable global shortcuts          │
│  - `TaskbarCreated` recovery & per-user `HKCU\...\Run` startup      │
├─────────────────────────────────────────────────────────────────────┤
│ Thread 4: Event Coordinator & Automation (`event-coordinator`)      │
│  - Consumes `AudioEvent` and `TrayEvent`                            │
│  - Runs `AutomationEngine` (rules, device priorities, app memory)   │
│  - Pushes updates to Tray and (only if open) to Slint via           │
│    `slint::invoke_from_event_loop`                                  │
└─────────────────────────────────────────────────────────────────────┘
```

---

## Module Breakdown

| Module | Responsibility |
|---|---|
| `src/main.rs` | Per-Monitor DPI v2 init, single-instance mutex (`Local\SmartAudioManager_SingleInstance_v1`), thread wiring, clean COM/tray teardown |
| `src/audio/mod.rs` | Thread-safe `AudioController` handle, immutable `AudioSnapshot`, `AudioCommand`, and `AudioEvent` |
| `src/audio/backend.rs` | Documented Windows Core Audio / WASAPI interfaces, multi-session app grouping, L/R channel balance, AudioSrv restart recovery |
| `src/audio/policy_compat.rs` | **Strictly isolated undocumented COM/WinRT compatibility layer** for `IPolicyConfig::SetDefaultEndpoint` and `Windows.Media.Internal.AudioPolicyConfig::SetPersistedDefaultAudioEndpoint`, with runtime probing and graceful fallback |
| `src/audio/icons.rs` | Extracts 32×32 RGBA app icons via `SHGetFileInfoW` + `DrawIconEx` with an in-memory path cache |
| `src/automation.rs` | Condition-action rule engine, built-in + custom profiles, conflict prevention (priority + target domain locking + cooldown + manual override guard), previous-state snapshot stack, device priority auto-switcher |
| `src/config.rs` | Serde JSON configuration schema, atomic temp-file save, integrity validation, JSON import/export |
| `src/tray.rs` | Native Win32 tray icon, context menu, mouse wheel hook, hotkey parser/registrar, system dark/light detection, native file dialogs |
| `src/ui_bridge.rs` | Lazy `MainWindow` lifecycle, multi-monitor tray-anchored positioning, DWM dark titlebar sync, model binding |
| `ui/app.slint` | Declarative Fluent-styled Slint UI (`Mixer`, `Devices`, `Rules`, `Settings`) compiled to native Rust via `slint-build` |

---

## Undocumented Windows Audio Policy Isolation
Windows does not provide public SDK methods for changing the system default audio endpoint or persisting per-application audio routing. Those two capabilities are confined exclusively to `src/audio/policy_compat.rs`:
- **Default Device Switching**: Probes `CLSID_PolicyConfigClient` (`{870AF99C-171D-4F9E-AF0D-E63DF40C2BC9}`) with `IID_IPolicyConfig` (`{F8679F50-850A-41CF-9C72-430F290290C8}`), calling vtable slot 13 (`SetDefaultEndpoint`) for `eConsole`, `eMultimedia`, and `eCommunications`.
- **Per-Application Routing**: Probes WinRT `Windows.Media.Internal.AudioPolicyConfig` against Win11 (`{AB3D4648-E242-459F-B02F-541C70306324}`) and Win10 (`{2A59116D-6C4F-45E0-A74F-707E3FEF9258}`) IIDs, invoking `SetPersistedDefaultAudioEndpoint` with `SWD#MMDEVAPI#{device_id}#{devinterface}` `HSTRING` paths.
- **Graceful Degradation**: If either interface fails to activate on a future Windows build, `AudioCapabilities` records the exact HRESULT/reason, disables the unsupported UI control, and displays an honest compatibility notice inside **Settings → Windows Audio Compatibility**.
