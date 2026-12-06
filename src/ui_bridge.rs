//! Lazy Slint UI Lifecycle Controller.
//!
//! Creates `MainWindow` ONLY when requested by the user (tray click / hotkey), starts live peak
//! meter updates strictly while the window is open, positions the window near the tray on the
//! active monitor (multi-monitor & DPI aware), and destroys the window + trims working set on hide.

use crate::audio::icons::IconRgba;
use crate::audio::{AudioCommand, AudioController, AudioSnapshot, DeviceFlow};
use crate::automation::AutomationEngine;
use crate::config::{
    export_config_to_file, import_config_from_file, normalize_app_key, save_config, AppConfig,
    AppVolumePref, AudioProfile, AutomationRule, RuleAction, RuleTrigger, ThemeMode,
};
use crate::tray::{
    get_tray_icon_rect, resolve_is_dark, set_startup_enabled, show_open_json_dialog,
    show_save_json_dialog, trim_working_set, TrayHandle,
};
use slint::{
    ComponentHandle, Image, ModelRc, PhysicalPosition, Rgba8Pixel, SharedPixelBuffer, SharedString,
    Timer, TimerMode, VecModel,
};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};

slint::include_modules!();

pub struct SharedAppState {
    pub config_path: PathBuf,
    pub config: Mutex<AppConfig>,
    pub automation: Mutex<AutomationEngine>,
    pub audio: AudioController,
    pub tray: TrayHandle,
}

impl SharedAppState {
    pub fn persist_config(&self) {
        if let Ok(cfg) = self.config.lock() {
            let _ = save_config(&self.config_path, &cfg);
        }
    }

    pub fn sync_tray(&self) {
        let snap = self.audio.snapshot();
        let dev_name = snap
            .output_devices
            .iter()
            .find(|d| d.is_default)
            .map(|d| d.name.as_str())
            .unwrap_or("No Output Device");
        if let Ok(cfg) = self.config.lock() {
            let dark = resolve_is_dark(cfg.theme);
            self.tray.update_status(
                snap.master_volume,
                snap.master_muted,
                dev_name,
                cfg.start_with_windows,
                dark,
            );
            self.tray
                .update_profiles(&cfg.profiles, cfg.active_profile_id.as_deref());
        }
    }
}

struct ActiveUi {
    window: MainWindow,
    peak_timer: Timer,
}

pub struct UiManager {
    state: Arc<SharedAppState>,
    active: Rc<RefCell<Option<ActiveUi>>>,
}

impl UiManager {
    pub fn new(state: Arc<SharedAppState>) -> Self {
        Self {
            state,
            active: Rc::new(RefCell::new(None)),
        }
    }

    pub fn is_open(&self) -> bool {
        self.active.borrow().is_some()
    }

    pub fn toggle(&self, tab: Option<i32>) {
        if self.is_open() {
            if let Some(target_tab) = tab {
                if let Some(ui) = self.active.borrow().as_ref() {
                    if ui.window.get_active_tab() != target_tab {
                        ui.window.set_active_tab(target_tab);
                        return;
                    }
                }
            }
            self.close();
        } else {
            self.open(tab.unwrap_or(0));
        }
    }

    pub fn close(&self) {
        if let Some(ui) = self.active.borrow_mut().take() {
            ui.peak_timer.stop();
            let _ = ui.window.hide();
            drop(ui.window);
        }
        self.state.audio.send(AudioCommand::SetMetersActive(false));
        trim_working_set();
    }

    pub fn open(&self, initial_tab: i32) {
        if self.is_open() {
            if let Some(ui) = self.active.borrow().as_ref() {
                ui.window.set_active_tab(initial_tab);
            }
            return;
        }

        let Ok(win) = MainWindow::new() else {
            return;
        };
        win.set_active_tab(initial_tab);

        self.bind_callbacks(&win);
        self.state.audio.send(AudioCommand::SetMetersActive(true));
        self.state.audio.send(AudioCommand::RefreshAll);
        populate_window(&win, &self.state);

        // Smart multi-monitor positioning near system tray icon or cursor
        position_window_near_tray(&win);
        let _ = win.show();

        // Apply Windows 11 dark/light titlebar attribute cleanly
        let dark = self
            .state
            .config
            .lock()
            .map(|c| resolve_is_dark(c.theme))
            .unwrap_or(true);
        apply_foreground_dwm_theme(dark);

        // Close button destroys the window (lazy resource release) instead of exiting app
        let active_for_close = Rc::clone(&self.active);
        let state_for_close = Arc::clone(&self.state);
        win.window().on_close_requested(move || {
            if let Some(ui) = active_for_close.borrow_mut().take() {
                ui.peak_timer.stop();
            }
            state_for_close
                .audio
                .send(AudioCommand::SetMetersActive(false));
            trim_working_set();
            slint::CloseRequestResponse::HideWindow
        });

        // 20 Hz peak-meter refresh strictly while window is visible
        let peak_timer = Timer::default();
        let weak_win = win.as_weak();
        let state_for_timer = Arc::clone(&self.state);
        peak_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            if let Some(w) = weak_win.upgrade() {
                let snap = state_for_timer.audio.snapshot();
                update_peaks_on_window(&w, &snap);
            }
        });

        *self.active.borrow_mut() = Some(ActiveUi {
            window: win,
            peak_timer,
        });
    }

    pub fn refresh_if_open(&self) {
        if let Some(ui) = self.active.borrow().as_ref() {
            populate_window(&ui.window, &self.state);
        }
    }

    fn bind_callbacks(&self, win: &MainWindow) {
        let active_ref = Rc::clone(&self.active);
        let st = Arc::clone(&self.state);
        win.on_hide_requested(move || {
            if let Some(ui) = active_ref.borrow_mut().take() {
                ui.peak_timer.stop();
                let _ = ui.window.hide();
            }
            st.audio.send(AudioCommand::SetMetersActive(false));
            trim_working_set();
        });

        // Master volume / mute / balance / output device
        {
            let st = Arc::clone(&self.state);
            win.on_master_volume_changed(move |v| {
                note_manual(&st);
                st.audio.send(AudioCommand::SetMasterVolume(v));
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_master_mute_toggled(move || {
                note_manual(&st);
                st.audio.send(AudioCommand::ToggleMasterMute);
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_master_balance_changed(move |b| {
                note_manual(&st);
                st.audio.send(AudioCommand::SetMasterBalance(b));
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_select_output_by_index(move |idx| {
                note_manual(&st);
                let snap = st.audio.snapshot();
                if let Some(dev) = snap.output_devices.get(idx as usize) {
                    st.audio.send(AudioCommand::SetDefaultDevice {
                        device_id: dev.id.clone(),
                        flow: DeviceFlow::Render,
                    });
                }
            });
        }

        // Mic
        {
            let st = Arc::clone(&self.state);
            win.on_mic_volume_changed(move |v| {
                note_manual(&st);
                st.audio.send(AudioCommand::SetMicVolume(v));
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_mic_mute_toggled(move || {
                note_manual(&st);
                st.audio.send(AudioCommand::ToggleMicMute);
            });
        }

        // Per-App controls & preference memory
        {
            let st = Arc::clone(&self.state);
            win.on_app_volume_changed(move |key, vol| {
                note_manual(&st);
                let k = key.to_string();
                st.audio.send(AudioCommand::SetAppVolume {
                    app_key: k.clone(),
                    volume: vol,
                });
                if let Ok(mut cfg) = st.config.lock() {
                    if cfg.remember_app_volumes {
                        let entry = cfg.app_preferences.entry(k).or_insert(AppVolumePref {
                            volume: vol,
                            muted: false,
                            balance: 0.0,
                            preferred_device_id: None,
                        });
                        entry.volume = vol;
                    }
                }
                st.persist_config();
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_app_mute_toggled(move |key, muted| {
                note_manual(&st);
                let k = key.to_string();
                st.audio.send(AudioCommand::SetAppMute {
                    app_key: k.clone(),
                    muted,
                });
                if let Ok(mut cfg) = st.config.lock() {
                    if cfg.remember_app_volumes {
                        let entry = cfg.app_preferences.entry(k).or_insert(AppVolumePref {
                            volume: 1.0,
                            muted,
                            balance: 0.0,
                            preferred_device_id: None,
                        });
                        entry.muted = muted;
                    }
                }
                st.persist_config();
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_app_balance_changed(move |key, balance| {
                let k = key.to_string();
                st.audio.send(AudioCommand::SetAppBalance {
                    app_key: k.clone(),
                    balance,
                });
                if let Ok(mut cfg) = st.config.lock() {
                    if cfg.remember_app_volumes {
                        let entry = cfg.app_preferences.entry(k).or_insert(AppVolumePref {
                            volume: 1.0,
                            muted: false,
                            balance,
                            preferred_device_id: None,
                        });
                        entry.balance = balance;
                    }
                }
                st.persist_config();
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_app_route_changed(move |key, dev_idx| {
                let k = key.to_string();
                let snap = st.audio.snapshot();
                if let Some(dev) = snap.output_devices.get(dev_idx as usize) {
                    st.audio.send(AudioCommand::RouteAppToDevice {
                        app_key: k.clone(),
                        device_id: Some(dev.id.clone()),
                    });
                    if let Ok(mut cfg) = st.config.lock() {
                        if cfg.remember_app_volumes {
                            let entry = cfg.app_preferences.entry(k).or_insert(AppVolumePref {
                                volume: 1.0,
                                muted: false,
                                balance: 0.0,
                                preferred_device_id: Some(dev.id.clone()),
                            });
                            entry.preferred_device_id = Some(dev.id.clone());
                        }
                    }
                    st.persist_config();
                }
            });
        }

        // Devices & Priority
        {
            let st = Arc::clone(&self.state);
            win.on_set_default_output(move |id| {
                note_manual(&st);
                st.audio.send(AudioCommand::SetDefaultDevice {
                    device_id: id.to_string(),
                    flow: DeviceFlow::Render,
                });
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_set_default_input(move |id| {
                note_manual(&st);
                st.audio.send(AudioCommand::SetDefaultDevice {
                    device_id: id.to_string(),
                    flow: DeviceFlow::Capture,
                });
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_device_volume_changed(move |id, volume| {
                note_manual(&st);
                st.audio.send(AudioCommand::SetDeviceVolume {
                    device_id: id.to_string(),
                    volume,
                });
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_device_mute_toggled(move |id, muted| {
                note_manual(&st);
                st.audio.send(AudioCommand::SetDeviceMute {
                    device_id: id.to_string(),
                    muted,
                });
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_move_device_priority(move |id, is_output, delta| {
                let snap = st.audio.snapshot();
                if let Ok(mut cfg) = st.config.lock() {
                    let list = if is_output {
                        &mut cfg.output_device_priority
                    } else {
                        &mut cfg.input_device_priority
                    };
                    let devs = if is_output {
                        &snap.output_devices
                    } else {
                        &snap.input_devices
                    };
                    for d in devs {
                        if !list.contains(&d.id) {
                            list.push(d.id.clone());
                        }
                    }
                    let id_s = id.to_string();
                    if let Some(pos) = list.iter().position(|x| x == &id_s) {
                        let target = (pos as isize + delta as isize)
                            .clamp(0, (list.len().saturating_sub(1)) as isize)
                            as usize;
                        if target != pos {
                            let item = list.remove(pos);
                            list.insert(target, item);
                        }
                    }
                }
                st.persist_config();
                if let Some(w) = weak.upgrade() {
                    populate_window(&w, &st);
                }
            });
        }

        // Profiles & Restore
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_apply_profile(move |id| {
                let id_s = id.to_string();
                let snap = st.audio.snapshot();
                let prof = st
                    .config
                    .lock()
                    .ok()
                    .and_then(|c| c.profile_by_id(&id_s).cloned());
                if let Some(p) = prof {
                    if let Ok(mut auto) = st.automation.lock() {
                        auto.apply_profile(&p, &st.audio, &snap, true);
                    }
                    if let Ok(mut cfg) = st.config.lock() {
                        cfg.active_profile_id = Some(id_s);
                    }
                    st.persist_config();
                    st.sync_tray();
                    if let Some(w) = weak.upgrade() {
                        populate_window(&w, &st);
                    }
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_restore_previous_state(move || {
                let ok = st
                    .automation
                    .lock()
                    .map(|mut a| a.restore_previous(&st.audio))
                    .unwrap_or(false);
                if let Some(w) = weak.upgrade() {
                    w.set_status_banner(if ok {
                        "Restored previous audio settings.".into()
                    } else {
                        "No previous snapshot saved yet.".into()
                    });
                    populate_window(&w, &st);
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_save_custom_profile(move |name| {
                let clean = name.trim().to_string();
                if clean.is_empty() {
                    return;
                }
                let snap = st.audio.snapshot();
                let mut app_vols = std::collections::HashMap::new();
                let mut app_mutes = std::collections::HashMap::new();
                for s in &snap.sessions {
                    app_vols.insert(s.key.clone(), s.volume);
                    app_mutes.insert(s.key.clone(), s.muted);
                }
                let id = format!("custom_{}", clean.to_lowercase().replace(' ', "_"));
                let prof = AudioProfile {
                    id: id.clone(),
                    name: clean,
                    built_in: false,
                    master_volume: Some(snap.master_volume),
                    master_muted: Some(snap.master_muted),
                    mic_volume: Some(snap.mic_volume),
                    mic_muted: Some(snap.mic_muted),
                    output_device_id: snap.default_output_id.clone(),
                    input_device_id: snap.default_input_id.clone(),
                    app_volumes: app_vols,
                    app_mutes,
                };
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.profiles.retain(|p| p.id != id);
                    cfg.profiles.push(prof);
                    cfg.active_profile_id = Some(id);
                }
                st.persist_config();
                st.sync_tray();
                if let Some(w) = weak.upgrade() {
                    populate_window(&w, &st);
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_delete_custom_profile(move |id| {
                let id_s = id.to_string();
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.profiles.retain(|p| p.built_in || p.id != id_s);
                    if cfg.active_profile_id.as_deref() == Some(&id_s) {
                        cfg.active_profile_id = None;
                    }
                }
                st.persist_config();
                st.sync_tray();
                if let Some(w) = weak.upgrade() {
                    populate_window(&w, &st);
                }
            });
        }

        // Automation Rules
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_toggle_rule(move |id, enabled| {
                let id_s = id.to_string();
                if let Ok(mut cfg) = st.config.lock() {
                    if let Some(r) = cfg.rules.iter_mut().find(|r| r.id == id_s) {
                        r.enabled = enabled;
                    }
                }
                st.persist_config();
                if let Some(w) = weak.upgrade() {
                    populate_window(&w, &st);
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_delete_rule(move |id| {
                let id_s = id.to_string();
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.rules.retain(|r| r.id != id_s);
                }
                st.persist_config();
                if let Some(w) = weak.upgrade() {
                    populate_window(&w, &st);
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_add_rule(move |name, trig_idx, trig_param, act_idx, act_param| {
                let trigger = build_trigger_from_ui(trig_idx, trig_param.as_str());
                let action = build_action_from_ui(act_idx, act_param.as_str());
                let clean_name = if name.trim().is_empty() {
                    format!("{} -> {}", trigger.label(), action.label())
                } else {
                    name.trim().to_string()
                };
                if let Ok(mut cfg) = st.config.lock() {
                    let id = format!("rule_{}", cfg.rules.len() + 10);
                    cfg.rules.push(AutomationRule {
                        id,
                        name: clean_name,
                        enabled: true,
                        priority: 15,
                        cooldown_secs: 5,
                        trigger,
                        action,
                    });
                }
                st.persist_config();
                if let Some(w) = weak.upgrade() {
                    w.set_status_banner("Automation rule added and active.".into());
                    populate_window(&w, &st);
                }
            });
        }

        // Settings, Hotkeys, Import & Export
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_theme_mode_changed(move |idx| {
                let mode = match idx {
                    1 => ThemeMode::Dark,
                    2 => ThemeMode::Light,
                    _ => ThemeMode::System,
                };
                let dark = resolve_is_dark(mode);
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.theme = mode;
                }
                st.persist_config();
                st.sync_tray();
                apply_foreground_dwm_theme(dark);
                if let Some(w) = weak.upgrade() {
                    w.set_dark_mode(dark);
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_startup_toggled(move |enabled| {
                set_startup_enabled(enabled);
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.start_with_windows = enabled;
                }
                st.persist_config();
                st.sync_tray();
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_remember_volumes_toggled(move |enabled| {
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.remember_app_volumes = enabled;
                }
                st.persist_config();
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_tray_wheel_toggled(move |enabled| {
                let hks = if let Ok(mut cfg) = st.config.lock() {
                    cfg.tray_wheel_enabled = enabled;
                    cfg.hotkeys.clone()
                } else {
                    Vec::new()
                };
                st.tray.update_hotkeys(hks, enabled);
                st.persist_config();
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_tray_wheel_step_changed(move |pct| {
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.tray_wheel_step = (pct as f32 / 100.0).clamp(0.01, 0.25);
                }
                st.persist_config();
            });
        }
        {
            let st = Arc::clone(&self.state);
            win.on_auto_priority_toggled(move |enabled| {
                if let Ok(mut cfg) = st.config.lock() {
                    cfg.auto_device_priority_enabled = enabled;
                }
                st.persist_config();
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_update_hotkey(move |id, combo, enabled| {
                let id_s = id.to_string();
                let combo_s = combo.trim().to_string();
                let (hks, wheel) = if let Ok(mut cfg) = st.config.lock() {
                    if let Some(hk) = cfg.hotkeys.iter_mut().find(|h| h.id == id_s) {
                        hk.combo = combo_s;
                        hk.enabled = enabled;
                    }
                    (cfg.hotkeys.clone(), cfg.tray_wheel_enabled)
                } else {
                    (Vec::new(), true)
                };
                st.tray.update_hotkeys(hks, wheel);
                st.persist_config();
                if let Some(w) = weak.upgrade() {
                    w.set_status_banner("Global shortcuts updated.".into());
                    populate_window(&w, &st);
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_export_settings(move || {
                if let Some(path) = show_save_json_dialog("smart_audio_settings.json") {
                    let res = st
                        .config
                        .lock()
                        .map(|c| export_config_to_file(&path, &c))
                        .unwrap_or_else(|_| Err("Lock error".to_string()));
                    if let Some(w) = weak.upgrade() {
                        w.set_status_banner(match res {
                            Ok(()) => "Settings exported successfully.".into(),
                            Err(e) => e.into(),
                        });
                    }
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            let weak = win.as_weak();
            win.on_import_settings(move || {
                if let Some(path) = show_open_json_dialog() {
                    match import_config_from_file(&path) {
                        Ok(imported) => {
                            let hks = imported.hotkeys.clone();
                            let wheel = imported.tray_wheel_enabled;
                            if let Ok(mut cfg) = st.config.lock() {
                                *cfg = imported;
                            }
                            st.persist_config();
                            st.tray.update_hotkeys(hks, wheel);
                            st.sync_tray();
                            if let Some(w) = weak.upgrade() {
                                w.set_status_banner("Settings imported successfully.".into());
                                populate_window(&w, &st);
                            }
                        }
                        Err(e) => {
                            if let Some(w) = weak.upgrade() {
                                w.set_status_banner(e.into());
                            }
                        }
                    }
                }
            });
        }
    }
}

fn note_manual(st: &SharedAppState) {
    if let (Ok(cfg), Ok(mut auto)) = (st.config.lock(), st.automation.lock()) {
        auto.note_manual_override(&cfg);
    }
}

fn build_trigger_from_ui(idx: i32, param: &str) -> RuleTrigger {
    let p = param.trim().to_string();
    match idx {
        0 => RuleTrigger::AppLaunched { process_name: p },
        1 => RuleTrigger::AppClosed { process_name: p },
        2 => RuleTrigger::DeviceConnected { device_match: p },
        3 => RuleTrigger::DeviceDisconnected { device_match: p },
        4 => {
            let parts: Vec<&str> = p.split(':').collect();
            let hour = parts
                .first()
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(22)
                .min(23);
            let minute = parts
                .get(1)
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(0)
                .min(59);
            RuleTrigger::TimeOfDay { hour, minute }
        }
        5 => RuleTrigger::AudioSessionCreated { process_name: p },
        6 => RuleTrigger::CommunicationStarted,
        _ => RuleTrigger::CommunicationEnded,
    }
}

fn build_action_from_ui(idx: i32, param: &str) -> RuleAction {
    let p = param.trim();
    match idx {
        0 => RuleAction::ApplyProfile {
            profile_id: p.to_lowercase(),
        },
        1 => {
            let pct = p.parse::<f32>().unwrap_or(50.0).clamp(0.0, 100.0);
            RuleAction::SetMasterVolume {
                volume: pct / 100.0,
            }
        }
        2 => RuleAction::MuteApp {
            process_name: normalize_app_key(p),
            muted: true,
        },
        3 => RuleAction::SwitchOutputDevice {
            device_match: p.to_string(),
        },
        _ => RuleAction::RestorePrevious,
    }
}

fn populate_window(win: &MainWindow, state: &SharedAppState) {
    let snap = state.audio.snapshot();
    let cfg = state.config.lock().map(|c| c.clone()).unwrap_or_default();
    let log = state
        .automation
        .lock()
        .map(|a| a.recent_log.clone())
        .unwrap_or_default();

    win.set_dark_mode(resolve_is_dark(cfg.theme));
    win.set_theme_mode_index(match cfg.theme {
        ThemeMode::System => 0,
        ThemeMode::Dark => 1,
        ThemeMode::Light => 2,
    });
    win.set_start_with_windows(cfg.start_with_windows);
    win.set_remember_app_volumes(cfg.remember_app_volumes);
    win.set_tray_wheel_enabled(cfg.tray_wheel_enabled);
    win.set_tray_wheel_step_pct((cfg.tray_wheel_step * 100.0).round() as i32);
    win.set_auto_device_priority(cfg.auto_device_priority_enabled);

    // Master & Mic
    let out_names: Vec<SharedString> = snap
        .output_devices
        .iter()
        .map(|d| SharedString::from(d.name.as_str()))
        .collect();
    let sel_out = snap
        .output_devices
        .iter()
        .position(|d| d.is_default)
        .unwrap_or(0) as i32;
    win.set_output_device_names(ModelRc::new(VecModel::from(out_names)));
    win.set_selected_output_index(sel_out);
    win.set_master_volume(snap.master_volume);
    win.set_master_muted(snap.master_muted);
    win.set_master_balance(snap.master_balance);
    win.set_master_balance_supported(snap.master_balance_supported);
    win.set_master_peak(snap.master_peak);

    let mic_name = snap
        .input_devices
        .iter()
        .find(|d| d.is_default)
        .map(|d| d.name.as_str())
        .unwrap_or("No Microphone");
    win.set_active_mic_name(SharedString::from(mic_name));
    win.set_mic_volume(snap.mic_volume);
    win.set_mic_muted(snap.mic_muted);
    win.set_mic_peak(snap.mic_peak);
    win.set_communication_active(snap.communication_active);

    // Capabilities
    win.set_default_switching_supported(snap.capabilities.default_switching_supported);
    win.set_default_switching_note(SharedString::from(
        snap.capabilities.default_switching_note.as_str(),
    ));
    win.set_per_app_routing_supported(snap.capabilities.per_app_routing_supported);
    win.set_per_app_routing_note(SharedString::from(
        snap.capabilities.per_app_routing_note.as_str(),
    ));
    win.set_audio_service_connected(snap.capabilities.audio_service_connected);

    // Output & Input Devices
    let out_devs: Vec<UiDevice> = snap
        .output_devices
        .iter()
        .enumerate()
        .map(|(i, d)| UiDevice {
            id: SharedString::from(d.id.as_str()),
            name: SharedString::from(d.name.as_str()),
            is_default: d.is_default,
            volume: d.volume,
            muted: d.muted,
            peak: d.peak,
            priority_rank: cfg
                .output_device_priority
                .iter()
                .position(|x| x == &d.id)
                .unwrap_or(i) as i32,
        })
        .collect();
    win.set_output_devices(ModelRc::new(VecModel::from(out_devs)));

    let in_devs: Vec<UiDevice> = snap
        .input_devices
        .iter()
        .enumerate()
        .map(|(i, d)| UiDevice {
            id: SharedString::from(d.id.as_str()),
            name: SharedString::from(d.name.as_str()),
            is_default: d.is_default,
            volume: d.volume,
            muted: d.muted,
            peak: d.peak,
            priority_rank: cfg
                .input_device_priority
                .iter()
                .position(|x| x == &d.id)
                .unwrap_or(i) as i32,
        })
        .collect();
    win.set_input_devices(ModelRc::new(VecModel::from(in_devs)));

    // Sessions
    let ui_sessions: Vec<UiSession> = snap
        .sessions
        .iter()
        .map(|s| {
            let dev_idx = snap
                .output_devices
                .iter()
                .position(|d| d.id == s.device_id)
                .unwrap_or(0) as i32;
            let (has_icon, icon) = match &s.icon_rgba {
                Some(rgba) => (true, rgba_to_slint_image(rgba)),
                None => (false, Image::default()),
            };
            UiSession {
                key: SharedString::from(s.key.as_str()),
                display_name: SharedString::from(s.display_name.as_str()),
                process_name: SharedString::from(s.process_name.as_str()),
                volume: s.volume,
                muted: s.muted,
                balance: s.balance,
                balance_supported: s.balance_supported,
                peak: s.peak,
                is_active: s.is_active,
                has_icon,
                icon,
                device_id: SharedString::from(s.device_id.as_str()),
                device_index: dev_idx,
            }
        })
        .collect();
    win.set_sessions(ModelRc::new(VecModel::from(ui_sessions)));

    // Profiles
    let ui_profiles: Vec<UiProfile> = cfg
        .profiles
        .iter()
        .map(|p| UiProfile {
            id: SharedString::from(p.id.as_str()),
            name: SharedString::from(p.name.as_str()),
            built_in: p.built_in,
            active: cfg.active_profile_id.as_deref() == Some(p.id.as_str()),
        })
        .collect();
    win.set_profiles(ModelRc::new(VecModel::from(ui_profiles)));

    // Rules
    let ui_rules: Vec<UiRule> = cfg
        .rules
        .iter()
        .map(|r| UiRule {
            id: SharedString::from(r.id.as_str()),
            name: SharedString::from(r.name.as_str()),
            enabled: r.enabled,
            priority: r.priority,
            summary: SharedString::from(format!("{} → {}", r.trigger.label(), r.action.label())),
        })
        .collect();
    win.set_rules(ModelRc::new(VecModel::from(ui_rules)));

    // Hotkeys
    let ui_hotkeys: Vec<UiHotkey> = cfg
        .hotkeys
        .iter()
        .map(|h| UiHotkey {
            id: SharedString::from(h.id.as_str()),
            label: SharedString::from(h.label.as_str()),
            combo: SharedString::from(h.combo.as_str()),
            enabled: h.enabled,
        })
        .collect();
    win.set_hotkeys(ModelRc::new(VecModel::from(ui_hotkeys)));

    // Automation activity log
    let ui_log: Vec<SharedString> = log.into_iter().map(SharedString::from).collect();
    win.set_automation_log(ModelRc::new(VecModel::from(ui_log)));
}

fn update_peaks_on_window(win: &MainWindow, snap: &AudioSnapshot) {
    use slint::Model;
    win.set_master_peak(snap.master_peak);
    win.set_mic_peak(snap.mic_peak);
    let model = win.get_sessions();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<UiSession>>() {
        let count = vec_model.row_count();
        for i in 0..count {
            if let Some(mut row) = vec_model.row_data(i) {
                if let Some(live) = snap.sessions.iter().find(|s| s.key == row.key.as_str()) {
                    if (row.peak - live.peak).abs() > 0.015 {
                        row.peak = live.peak;
                        vec_model.set_row_data(i, row);
                    }
                }
            }
        }
    }
}

fn rgba_to_slint_image(rgba: &IconRgba) -> Image {
    let buf =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba.data, rgba.width, rgba.height);
    Image::from_rgba8(buf)
}

fn position_window_near_tray(win: &MainWindow) {
    unsafe {
        let tray_rc = get_tray_icon_rect()
            .filter(|rc| rc.right > rc.left && rc.bottom > rc.top && (rc.left != 0 || rc.top != 0));
        let anchor = if let Some(rc) = tray_rc {
            POINT {
                x: (rc.left + rc.right) / 2,
                y: rc.top,
            }
        } else {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            pt
        };

        let hmon = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let work = mi.rcWork;
            let scale = win.window().scale_factor().max(1.0);
            let win_w = (468.0 * scale) as i32;
            let win_h = (620.0 * scale) as i32;
            let margin = (12.0 * scale) as i32;

            let x = if tray_rc.is_some() {
                (anchor.x - win_w / 2).clamp(
                    work.left + margin,
                    (work.right - win_w - margin).max(work.left),
                )
            } else {
                (work.right - win_w - margin).max(work.left + margin)
            };
            let y = (work.bottom - win_h - margin).max(work.top + margin);
            win.window().set_position(PhysicalPosition::new(x, y));
        }
    }
}

fn apply_foreground_dwm_theme(dark: bool) {
    unsafe {
        let hwnd = GetForegroundWindow();
        if !hwnd.0.is_null() {
            let val: i32 = if dark { 1 } else { 0 };
            let _ = DwmSetWindowAttribute(
                hwnd,
                windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE,
                &val as *const i32 as *const std::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
}
