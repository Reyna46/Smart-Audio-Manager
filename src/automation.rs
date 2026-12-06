//! Event-driven Smart Automation Engine, Device Priority Auto-Switcher,
//! Per-Application Preference Memory, Conflict Resolution, and Previous-State Restoration.

use crate::audio::{AudioCommand, AudioController, AudioEvent, AudioSnapshot, DeviceFlow};
use crate::config::{
    normalize_app_key, AppConfig, AppVolumePref, AudioProfile, AutomationRule, RuleAction,
    RuleTrigger,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, MAX_PATH};
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone)]
pub struct SavedAudioState {
    pub master_volume: f32,
    pub master_muted: bool,
    pub mic_volume: f32,
    pub mic_muted: bool,
    pub output_device_id: Option<String>,
    pub input_device_id: Option<String>,
    pub app_volumes: HashMap<String, (f32, bool)>,
}

pub struct AutomationEngine {
    last_fired: HashMap<String, Instant>,
    last_time_minute: Option<(u8, u8)>,
    manual_override_until: Option<Instant>,
    previous_states: Vec<SavedAudioState>,
    known_processes: HashSet<String>,
    last_process_check: Instant,
    pub recent_log: Vec<String>,
}

impl AutomationEngine {
    pub fn new() -> Self {
        Self {
            last_fired: HashMap::new(),
            last_time_minute: None,
            manual_override_until: None,
            previous_states: Vec::new(),
            known_processes: HashSet::new(),
            last_process_check: Instant::now() - Duration::from_secs(10),
            recent_log: Vec::new(),
        }
    }

    pub fn note_manual_override(&mut self, cfg: &AppConfig) {
        if cfg.manual_override_cooldown_secs > 0 {
            self.manual_override_until =
                Some(Instant::now() + Duration::from_secs(cfg.manual_override_cooldown_secs));
        }
    }

    fn is_manual_override_active(&self) -> bool {
        self.manual_override_until
            .map(|until| Instant::now() < until)
            .unwrap_or(false)
    }

    fn push_log(&mut self, msg: String) {
        self.recent_log.insert(0, msg);
        self.recent_log.truncate(20);
    }

    pub fn capture_state(snap: &AudioSnapshot) -> SavedAudioState {
        let mut app_volumes = HashMap::new();
        for s in &snap.sessions {
            app_volumes.insert(s.key.clone(), (s.volume, s.muted));
        }
        SavedAudioState {
            master_volume: snap.master_volume,
            master_muted: snap.master_muted,
            mic_volume: snap.mic_volume,
            mic_muted: snap.mic_muted,
            output_device_id: snap.default_output_id.clone(),
            input_device_id: snap.default_input_id.clone(),
            app_volumes,
        }
    }

    pub fn apply_profile(
        &mut self,
        profile: &AudioProfile,
        audio: &AudioController,
        snap: &AudioSnapshot,
        save_previous: bool,
    ) {
        if save_previous {
            self.previous_states.push(Self::capture_state(snap));
            if self.previous_states.len() > 8 {
                self.previous_states.remove(0);
            }
        }
        if let Some(dev_id) = &profile.output_device_id {
            if snap.output_devices.iter().any(|d| d.id == *dev_id) {
                audio.send(AudioCommand::SetDefaultDevice {
                    device_id: dev_id.clone(),
                    flow: DeviceFlow::Render,
                });
            }
        }
        if let Some(dev_id) = &profile.input_device_id {
            if snap.input_devices.iter().any(|d| d.id == *dev_id) {
                audio.send(AudioCommand::SetDefaultDevice {
                    device_id: dev_id.clone(),
                    flow: DeviceFlow::Capture,
                });
            }
        }
        if let Some(v) = profile.master_volume {
            audio.send(AudioCommand::SetMasterVolume(v));
        }
        if let Some(m) = profile.master_muted {
            audio.send(AudioCommand::SetMasterMute(m));
        }
        if let Some(v) = profile.mic_volume {
            audio.send(AudioCommand::SetMicVolume(v));
        }
        if let Some(m) = profile.mic_muted {
            audio.send(AudioCommand::SetMicMute(m));
        }
        for (app_key, v) in &profile.app_volumes {
            audio.send(AudioCommand::SetAppVolume {
                app_key: app_key.clone(),
                volume: *v,
            });
        }
        for (app_key, m) in &profile.app_mutes {
            audio.send(AudioCommand::SetAppMute {
                app_key: app_key.clone(),
                muted: *m,
            });
        }
        self.push_log(format!("Applied profile '{}'", profile.name));
    }

    pub fn restore_previous(&mut self, audio: &AudioController) -> bool {
        let Some(prev) = self.previous_states.pop() else {
            return false;
        };
        if let Some(dev_id) = prev.output_device_id {
            audio.send(AudioCommand::SetDefaultDevice {
                device_id: dev_id,
                flow: DeviceFlow::Render,
            });
        }
        if let Some(dev_id) = prev.input_device_id {
            audio.send(AudioCommand::SetDefaultDevice {
                device_id: dev_id,
                flow: DeviceFlow::Capture,
            });
        }
        audio.send(AudioCommand::SetMasterVolume(prev.master_volume));
        audio.send(AudioCommand::SetMasterMute(prev.master_muted));
        audio.send(AudioCommand::SetMicVolume(prev.mic_volume));
        audio.send(AudioCommand::SetMicMute(prev.mic_muted));
        for (app_key, (v, m)) in prev.app_volumes {
            audio.send(AudioCommand::SetAppVolume {
                app_key: app_key.clone(),
                volume: v,
            });
            audio.send(AudioCommand::SetAppMute { app_key, muted: m });
        }
        self.push_log("Restored previous audio state".to_string());
        true
    }

    /// Evaluates incoming Core Audio events: app volume restoration, device priority, and rules.
    pub fn on_audio_event(&mut self, event: &AudioEvent, cfg: &AppConfig, audio: &AudioController) {
        let snap = audio.snapshot();
        match event {
            AudioEvent::SessionCreated {
                app_key,
                process_name,
                ..
            } => {
                // 1. Restore remembered per-app volume/mute/balance preference
                if cfg.remember_app_volumes {
                    if let Some(pref) = cfg.app_preferences.get(app_key) {
                        apply_app_pref(audio, app_key, pref);
                    }
                }
                // 2. Evaluate AudioSessionCreated rules
                self.evaluate_matching_rules(cfg, audio, &snap, |tr| match tr {
                    RuleTrigger::AudioSessionCreated {
                        process_name: needle,
                    } => matches_name(process_name, needle) || matches_name(app_key, needle),
                    _ => false,
                });
            }
            AudioEvent::DeviceConnected {
                device_id,
                name,
                flow,
            } => {
                if cfg.auto_device_priority_enabled && !self.is_manual_override_active() {
                    self.apply_device_priority(cfg, audio, &snap, *flow);
                }
                self.evaluate_matching_rules(cfg, audio, &snap, |tr| match tr {
                    RuleTrigger::DeviceConnected { device_match } => {
                        matches_name(name, device_match) || matches_name(device_id, device_match)
                    }
                    _ => false,
                });
            }
            AudioEvent::DeviceDisconnected { device_id } => {
                if cfg.auto_device_priority_enabled && !self.is_manual_override_active() {
                    self.apply_device_priority(cfg, audio, &snap, DeviceFlow::Render);
                    self.apply_device_priority(cfg, audio, &snap, DeviceFlow::Capture);
                }
                self.evaluate_matching_rules(cfg, audio, &snap, |tr| match tr {
                    RuleTrigger::DeviceDisconnected { device_match } => {
                        matches_name(device_id, device_match)
                    }
                    _ => false,
                });
            }
            AudioEvent::CommunicationChanged { active } => {
                self.evaluate_matching_rules(cfg, audio, &snap, |tr| match tr {
                    RuleTrigger::CommunicationStarted => *active,
                    RuleTrigger::CommunicationEnded => !*active,
                    _ => false,
                });
            }
            _ => {}
        }
    }

    /// Low-frequency scheduler tick: only performs work when TimeOfDay or Process rules are enabled.
    pub fn tick_schedules_and_processes(&mut self, cfg: &AppConfig, audio: &AudioController) {
        let has_time_rules = cfg
            .rules
            .iter()
            .any(|r| r.enabled && matches!(r.trigger, RuleTrigger::TimeOfDay { .. }));
        if has_time_rules {
            let (hour, minute) = current_local_hm();
            if self.last_time_minute != Some((hour, minute)) {
                self.last_time_minute = Some((hour, minute));
                let snap = audio.snapshot();
                self.evaluate_matching_rules(cfg, audio, &snap, |tr| {
                    matches!(tr, RuleTrigger::TimeOfDay { hour: h, minute: m } if *h == hour && *m == minute)
                });
            }
        }

        let has_proc_rules = cfg.rules.iter().any(|r| {
            r.enabled
                && matches!(
                    r.trigger,
                    RuleTrigger::AppLaunched { .. } | RuleTrigger::AppClosed { .. }
                )
        });
        if has_proc_rules && self.last_process_check.elapsed() >= Duration::from_secs(3) {
            self.last_process_check = Instant::now();
            let current = snapshot_running_process_names();
            if self.known_processes.is_empty() {
                self.known_processes = current;
                return;
            }
            let launched: Vec<String> =
                current.difference(&self.known_processes).cloned().collect();
            let closed: Vec<String> = self.known_processes.difference(&current).cloned().collect();
            self.known_processes = current;

            if !launched.is_empty() || !closed.is_empty() {
                let snap = audio.snapshot();
                for proc_name in &launched {
                    self.evaluate_matching_rules(cfg, audio, &snap, |tr| match tr {
                        RuleTrigger::AppLaunched { process_name } => {
                            matches_name(proc_name, process_name)
                        }
                        _ => false,
                    });
                }
                for proc_name in &closed {
                    self.evaluate_matching_rules(cfg, audio, &snap, |tr| match tr {
                        RuleTrigger::AppClosed { process_name } => {
                            matches_name(proc_name, process_name)
                        }
                        _ => false,
                    });
                }
            }
        }
    }

    fn apply_device_priority(
        &mut self,
        cfg: &AppConfig,
        audio: &AudioController,
        snap: &AudioSnapshot,
        flow: DeviceFlow,
    ) {
        let (prio_list, devices, current_def) = match flow {
            DeviceFlow::Render => (
                &cfg.output_device_priority,
                &snap.output_devices,
                snap.default_output_id.as_deref(),
            ),
            DeviceFlow::Capture => (
                &cfg.input_device_priority,
                &snap.input_devices,
                snap.default_input_id.as_deref(),
            ),
        };
        if prio_list.is_empty() || devices.is_empty() {
            return;
        }
        for wanted in prio_list {
            if let Some(found) = devices
                .iter()
                .find(|d| d.id == *wanted || matches_name(&d.name, wanted))
            {
                if current_def != Some(found.id.as_str()) {
                    audio.send(AudioCommand::SetDefaultDevice {
                        device_id: found.id.clone(),
                        flow,
                    });
                    self.push_log(format!("Auto-switched to priority device '{}'", found.name));
                }
                break;
            }
        }
    }

    /// Evaluates rules with conflict resolution (highest priority wins per target) and cooldown guards.
    pub fn evaluate_matching_rules<F>(
        &mut self,
        cfg: &AppConfig,
        audio: &AudioController,
        snap: &AudioSnapshot,
        predicate: F,
    ) where
        F: Fn(&RuleTrigger) -> bool,
    {
        if self.is_manual_override_active() {
            return;
        }

        let now = Instant::now();
        let mut matched: Vec<&AutomationRule> = cfg
            .rules
            .iter()
            .filter(|r| r.enabled && predicate(&r.trigger))
            .filter(|r| {
                self.last_fired
                    .get(&r.id)
                    .map(|t| now.duration_since(*t).as_secs() >= r.cooldown_secs)
                    .unwrap_or(true)
            })
            .collect();

        if matched.is_empty() {
            return;
        }

        // Highest priority executes first; prevent conflicting actions on the same target in one pass
        matched.sort_by_key(|a| std::cmp::Reverse(a.priority));

        let mut claimed_targets: HashSet<&'static str> = HashSet::new();
        for rule in matched {
            let target_key = action_conflict_domain(&rule.action);
            if !claimed_targets.insert(target_key) {
                continue; // Lower-priority conflicting rule skipped
            }
            self.last_fired.insert(rule.id.clone(), now);
            self.execute_action(rule, cfg, audio, snap);
        }
    }

    fn execute_action(
        &mut self,
        rule: &AutomationRule,
        cfg: &AppConfig,
        audio: &AudioController,
        snap: &AudioSnapshot,
    ) {
        match &rule.action {
            RuleAction::SetMasterVolume { volume } => {
                self.previous_states.push(Self::capture_state(snap));
                audio.send(AudioCommand::SetMasterVolume(*volume));
            }
            RuleAction::MuteApp {
                process_name,
                muted,
            } => {
                let key = normalize_app_key(process_name);
                audio.send(AudioCommand::SetAppMute {
                    app_key: key,
                    muted: *muted,
                });
            }
            RuleAction::SetAppVolume {
                process_name,
                volume,
            } => {
                let key = normalize_app_key(process_name);
                audio.send(AudioCommand::SetAppVolume {
                    app_key: key,
                    volume: *volume,
                });
            }
            RuleAction::SwitchOutputDevice { device_match } => {
                if let Some(d) = snap
                    .output_devices
                    .iter()
                    .find(|d| d.id == *device_match || matches_name(&d.name, device_match))
                {
                    self.previous_states.push(Self::capture_state(snap));
                    audio.send(AudioCommand::SetDefaultDevice {
                        device_id: d.id.clone(),
                        flow: DeviceFlow::Render,
                    });
                }
            }
            RuleAction::SwitchInputDevice { device_match } => {
                if let Some(d) = snap
                    .input_devices
                    .iter()
                    .find(|d| d.id == *device_match || matches_name(&d.name, device_match))
                {
                    self.previous_states.push(Self::capture_state(snap));
                    audio.send(AudioCommand::SetDefaultDevice {
                        device_id: d.id.clone(),
                        flow: DeviceFlow::Capture,
                    });
                }
            }
            RuleAction::ApplyProfile { profile_id } => {
                if let Some(prof) = cfg.profile_by_id(profile_id) {
                    self.apply_profile(prof, audio, snap, true);
                    return;
                }
            }
            RuleAction::RestorePrevious => {
                let _ = self.restore_previous(audio);
                return;
            }
        }
        self.push_log(format!("Rule fired: '{}'", rule.name));
    }
}

fn action_conflict_domain(action: &RuleAction) -> &'static str {
    match action {
        RuleAction::SetMasterVolume { .. } => "master_volume",
        RuleAction::MuteApp { .. } => "app_mute",
        RuleAction::SetAppVolume { .. } => "app_volume",
        RuleAction::SwitchOutputDevice { .. } => "output_device",
        RuleAction::SwitchInputDevice { .. } => "input_device",
        RuleAction::ApplyProfile { .. } | RuleAction::RestorePrevious => "profile_or_restore",
    }
}

fn apply_app_pref(audio: &AudioController, app_key: &str, pref: &AppVolumePref) {
    audio.send(AudioCommand::SetAppVolume {
        app_key: app_key.to_string(),
        volume: pref.volume,
    });
    audio.send(AudioCommand::SetAppMute {
        app_key: app_key.to_string(),
        muted: pref.muted,
    });
    if pref.balance.abs() > 0.01 {
        audio.send(AudioCommand::SetAppBalance {
            app_key: app_key.to_string(),
            balance: pref.balance,
        });
    }
    if let Some(dev) = &pref.preferred_device_id {
        audio.send(AudioCommand::RouteAppToDevice {
            app_key: app_key.to_string(),
            device_id: Some(dev.clone()),
        });
    }
}

pub fn matches_name(haystack: &str, needle: &str) -> bool {
    let n = needle.trim().to_lowercase();
    if n.is_empty() {
        return false;
    }
    haystack.to_lowercase().contains(&n)
}

fn current_local_hm() -> (u8, u8) {
    unsafe {
        let st = GetLocalTime();
        (st.wHour as u8, st.wMinute as u8)
    }
}

fn snapshot_running_process_names() -> HashSet<String> {
    let mut names = HashSet::new();
    let mut pids = [0u32; 1024];
    let mut needed = 0u32;
    unsafe {
        if EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * std::mem::size_of::<u32>()) as u32,
            &mut needed,
        )
        .is_err()
        {
            return names;
        }
        let count = (needed as usize / std::mem::size_of::<u32>()).min(pids.len());
        let mut buf = [0u16; MAX_PATH as usize];
        for &pid in &pids[..count] {
            if pid == 0 {
                continue;
            }
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut len = buf.len() as u32;
                if QueryFullProcessImageNameW(
                    h,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                )
                .is_ok()
                    && len > 0
                {
                    let full = String::from_utf16_lossy(&buf[..len as usize]);
                    names.insert(normalize_app_key(&full));
                }
                let _ = CloseHandle(h);
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_conflict_domains_and_name_match() {
        assert!(matches_name("Headphones (Sony WH-1000XM5)", "sony"));
        assert!(!matches_name("Speakers", ""));
        assert_eq!(
            action_conflict_domain(&RuleAction::SetMasterVolume { volume: 0.5 }),
            "master_volume"
        );
        assert_eq!(
            action_conflict_domain(&RuleAction::ApplyProfile {
                profile_id: "gaming".into()
            }),
            action_conflict_domain(&RuleAction::RestorePrevious)
        );
    }

    #[test]
    fn test_manual_override_guard() {
        let mut engine = AutomationEngine::new();
        let cfg = AppConfig {
            manual_override_cooldown_secs: 30,
            ..Default::default()
        };
        assert!(!engine.is_manual_override_active());
        engine.note_manual_override(&cfg);
        assert!(engine.is_manual_override_active());
    }
}
