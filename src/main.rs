#![windows_subsystem = "windows"]

mod audio;
mod automation;
mod config;
mod tray;
mod ui_bridge;

use audio::{AudioCommand, AudioController};
use automation::AutomationEngine;
use config::{load_config, resolve_config_path};
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tray::{
    is_startup_enabled, set_startup_enabled, start_tray_thread, trim_working_set, TrayEvent,
    TRAY_HOST_CLASS, WM_APP_SHOW_MIXER,
};
use ui_bridge::{SharedAppState, UiManager};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

const SINGLE_INSTANCE_MUTEX: &str = "Local\\SmartAudioManager_SingleInstance_v1";

thread_local! {
    static UI_MGR: std::cell::RefCell<Option<Rc<UiManager>>> = const { std::cell::RefCell::new(None) };
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // Single-instance guard: if already running, bring up the existing instance's mixer popup!
    let mutex_name: Vec<u16> = SINGLE_INSTANCE_MUTEX
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mutex = unsafe { CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr())).ok() };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if let Some(m) = mutex {
            unsafe {
                let _ = CloseHandle(m);
            }
        }
        unsafe {
            let cls: Vec<u16> = TRAY_HOST_CLASS
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            if let Ok(existing) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
                if !existing.0.is_null() {
                    let _ = PostMessageW(existing, WM_APP_SHOW_MIXER, WPARAM(0), LPARAM(0));
                }
            }
        }
        return;
    }

    // Load config and synchronize Windows Startup checkbox with actual registry state
    let config_path = resolve_config_path();
    let mut cfg = load_config(&config_path);
    cfg.start_with_windows = is_startup_enabled();
    let initial_hotkeys = cfg.hotkeys.clone();
    let wheel_enabled = cfg.tray_wheel_enabled;

    // 1. Start Core Audio / WASAPI event-driven COM thread
    let (audio, audio_evt_rx, audio_join) = AudioController::start();

    // 2. Start Native Win32 System Tray + Hotkeys + Mouse-Wheel thread
    let (tray_evt_tx, tray_evt_rx) = mpsc::channel::<TrayEvent>();
    let (tray_handle, tray_join) = start_tray_thread(tray_evt_tx, initial_hotkeys, wheel_enabled);

    let shared = Arc::new(SharedAppState {
        config_path,
        config: Mutex::new(cfg),
        automation: Mutex::new(AutomationEngine::new()),
        audio: audio.clone(),
        tray: tray_handle.clone(),
    });
    shared.sync_tray();

    // Initialize lazy UI manager on main thread (ZERO Slint windows created at startup!)
    let ui_mgr = Rc::new(UiManager::new(Arc::clone(&shared)));
    UI_MGR.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&ui_mgr));
    });

    // 3. Coordinator thread: handles Core Audio events, Tray/Hotkey events & lightweight schedule ticks
    let coord_state = Arc::clone(&shared);
    let coord_join = thread::Builder::new()
        .name("event-coordinator".to_string())
        .spawn(move || {
            run_coordinator_loop(coord_state, audio_evt_rx, tray_evt_rx);
        })
        .expect("Failed to spawn coordinator thread");

    // Trim working set right after initialization for minimal background RAM footprint
    trim_working_set();

    // Main thread blocks quietly inside Slint's event loop until Exit is chosen from tray
    let _ = slint::run_event_loop_until_quit();

    // Clean shutdown
    UI_MGR.with(|cell| {
        if let Some(mgr) = cell.borrow_mut().take() {
            mgr.close();
        }
    });
    tray_handle.shutdown();
    audio.send(AudioCommand::Shutdown);
    let _ = coord_join.join();
    let _ = tray_join.join();
    let _ = audio_join.join();

    if let Some(m) = mutex {
        unsafe {
            let _ = ReleaseMutex(m);
            let _ = CloseHandle(m);
        }
    }
}

fn run_coordinator_loop(
    state: Arc<SharedAppState>,
    audio_evt_rx: mpsc::Receiver<audio::AudioEvent>,
    tray_evt_rx: mpsc::Receiver<TrayEvent>,
) {
    let mut tick_counter = 0u32;
    loop {
        // 1. Drain Core Audio events
        while let Ok(aev) = audio_evt_rx.try_recv() {
            if let (Ok(cfg), Ok(mut auto)) = (state.config.lock(), state.automation.lock()) {
                auto.on_audio_event(&aev, &cfg, &state.audio);
            }
            state.sync_tray();
            let _ = slint::invoke_from_event_loop(|| {
                UI_MGR.with(|cell| {
                    if let Some(mgr) = cell.borrow().as_ref() {
                        mgr.refresh_if_open();
                    }
                });
            });
        }

        // 2. Wait briefly on Tray / Hotkey events (200ms idle sleep = ~0.0% CPU!)
        match tray_evt_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(tev) => {
                if !handle_tray_event(&state, tev) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tick_counter = tick_counter.wrapping_add(1);
                // Every ~2 seconds check time-of-day / process rules (no-op unless enabled!)
                if tick_counter.is_multiple_of(10) {
                    if let (Ok(cfg), Ok(mut auto)) = (state.config.lock(), state.automation.lock())
                    {
                        auto.tick_schedules_and_processes(&cfg, &state.audio);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn handle_tray_event(state: &SharedAppState, ev: TrayEvent) -> bool {
    match ev {
        TrayEvent::ToggleMixer => {
            let _ = slint::invoke_from_event_loop(|| {
                UI_MGR.with(|cell| {
                    if let Some(mgr) = cell.borrow().as_ref() {
                        mgr.toggle(Some(0));
                    }
                });
            });
        }
        TrayEvent::OpenSettings => {
            let _ = slint::invoke_from_event_loop(|| {
                UI_MGR.with(|cell| {
                    if let Some(mgr) = cell.borrow().as_ref() {
                        mgr.open(3);
                    }
                });
            });
        }
        TrayEvent::WheelVolumeDelta(dir) => {
            let step = state
                .config
                .lock()
                .map(|c| c.tray_wheel_step)
                .unwrap_or(0.04);
            if let (Ok(cfg), Ok(mut auto)) = (state.config.lock(), state.automation.lock()) {
                auto.note_manual_override(&cfg);
            }
            state
                .audio
                .send(AudioCommand::AdjustMasterVolume(step * dir as f32));
        }
        TrayEvent::ToggleMasterMute => {
            state.audio.send(AudioCommand::ToggleMasterMute);
        }
        TrayEvent::ToggleMicMute => {
            state.audio.send(AudioCommand::ToggleMicMute);
        }
        TrayEvent::ApplyProfile(profile_id) => {
            let snap = state.audio.snapshot();
            let prof = state
                .config
                .lock()
                .ok()
                .and_then(|c| c.profile_by_id(&profile_id).cloned());
            if let Some(p) = prof {
                if let Ok(mut auto) = state.automation.lock() {
                    auto.apply_profile(&p, &state.audio, &snap, true);
                }
                if let Ok(mut cfg) = state.config.lock() {
                    cfg.active_profile_id = Some(profile_id);
                }
                state.persist_config();
                state.sync_tray();
            }
        }
        TrayEvent::ToggleStartup => {
            let next = !is_startup_enabled();
            set_startup_enabled(next);
            if let Ok(mut cfg) = state.config.lock() {
                cfg.start_with_windows = next;
            }
            state.persist_config();
            state.sync_tray();
        }
        TrayEvent::HotkeyTriggered(hk_id) => match hk_id.as_str() {
            "toggle_mixer" => {
                let _ = slint::invoke_from_event_loop(|| {
                    UI_MGR.with(|cell| {
                        if let Some(mgr) = cell.borrow().as_ref() {
                            mgr.toggle(Some(0));
                        }
                    });
                });
            }
            "toggle_master_mute" => state.audio.send(AudioCommand::ToggleMasterMute),
            "toggle_mic_mute" => state.audio.send(AudioCommand::ToggleMicMute),
            "volume_up" => {
                let step = state
                    .config
                    .lock()
                    .map(|c| c.tray_wheel_step)
                    .unwrap_or(0.04);
                state.audio.send(AudioCommand::AdjustMasterVolume(step));
            }
            "volume_down" => {
                let step = state
                    .config
                    .lock()
                    .map(|c| c.tray_wheel_step)
                    .unwrap_or(0.04);
                state.audio.send(AudioCommand::AdjustMasterVolume(-step));
            }
            "cycle_output" => state.audio.send(AudioCommand::CycleDefaultOutput),
            _ => {}
        },
        TrayEvent::Exit => {
            let _ = slint::quit_event_loop();
            return false;
        }
    }
    true
}
