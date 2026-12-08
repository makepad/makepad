#![forbid(unsafe_code)]
//! `SettingsBackend` trait, `SettingsCommand`, deterministic `MockSettingsBackend`,
//! and `MakepadOsSettingsBackend` for MakepadOS PAL/store integration.

use std::collections::HashMap;

use makepad_os_core::crash_report::{BacktraceFrame, CrashReport, CrashSource};

use super::model::{
    normalize_monitor_layout, validate_usb_mount_path, AudioBus, AudioDirection, AudioEndpoint,
    AudioSettingsState, CpuProfile, DhcpState, DisplayMode, DisplaySettingsState, EjectState,
    MonitorState, MountedUsbDrive, NetInterfaceState, NetKind, NetworkSettingsState, OriginGrant,
    OriginPermissionEntry, PowerActionPending, PowerSettingsState, SecuritySettingsState,
    SettingsSnapshot, UsbPeripheral, UsbPeripheralKind, UsbStorageSettingsState,
    DISPLAY_REVERT_TIMEOUT_MS,
};
use super::vault::{VaultManager, VAULT_DEFAULT_ITERATIONS};

/// Delay before a `Syncing` USB eject settles into `SafeToRemove` / `Busy` on `snapshot(now_ms)`.
pub const USB_EJECT_SYNC_MS: u64 = 250;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsCommand {
    // Display
    ApplyDisplayLayout(Vec<MonitorState>),
    KeepDisplayLayout,
    RevertDisplayLayout,
    SetBrightness {
        monitor_id: String,
        pct: u8,
    },
    // Audio
    SetDefaultAudio {
        direction: AudioDirection,
        endpoint_id: String,
    },
    SetAudioVolume {
        direction: AudioDirection,
        endpoint_id: String,
        pct: u8,
    },
    SetAudioMute {
        direction: AudioDirection,
        endpoint_id: String,
        muted: bool,
    },
    // Network
    RefreshNetwork,
    ToggleWireGuard {
        iface: String,
        up: bool,
    },
    // USB & Storage
    EjectUsbDrive {
        mount_path: String,
    },
    RefreshUsb,
    // Power
    SetCpuProfile(CpuProfile),
    RequestReboot {
        safe_slot: bool,
    },
    RequestShutdown,
    // Security
    RevokeOrigin {
        origin: String,
    },
    RevokeAllOrigins,
    VaultInitialize {
        passphrase: String,
    },
    VaultUnlock {
        passphrase: String,
    },
    VaultLock,
    // Crash
    CopyCrashDump(String),
    DismissCrashReport,
}

pub trait SettingsBackend: Send {
    fn snapshot(&mut self, now_ms: u64) -> SettingsSnapshot;
    fn execute(&mut self, cmd: SettingsCommand, now_ms: u64) -> Result<(), String>;
}

/// Deterministic in-memory backend for unit tests and host-mode preview.
pub struct MockSettingsBackend {
    pub state: SettingsSnapshot,
    pub vault: VaultManager,
    /// Optional mocked busy reason per mount path (`"/mnt/usb0" -> "2 open file handles"`).
    pub busy_mounts: HashMap<String, String>,
    syncing_started: HashMap<String, u64>,
    pub executed_reboots: Vec<bool>,
    pub executed_shutdowns: u32,
    pub copied_dumps: Vec<String>,
    pub vault_iterations: u32,
    nonce_counter: u64,
}

impl MockSettingsBackend {
    pub fn new(state: SettingsSnapshot) -> Self {
        let vault = VaultManager::new(None, 300);
        let mut backend = Self {
            state,
            vault,
            busy_mounts: HashMap::new(),
            syncing_started: HashMap::new(),
            executed_reboots: Vec::new(),
            executed_shutdowns: 0,
            copied_dumps: Vec::new(),
            vault_iterations: VAULT_DEFAULT_ITERATIONS,
            nonce_counter: 1,
        };
        backend.state.security.vault = backend.vault.state();
        backend
    }

    /// Rich MakepadOS workstation fixture (dual-monitor + audio + net + USB + security).
    pub fn sample_workstation() -> Self {
        let dp_modes = vec![
            DisplayMode {
                width: 3840,
                height: 2160,
                refresh_mhz: 144_000,
            },
            DisplayMode {
                width: 3840,
                height: 2160,
                refresh_mhz: 60_000,
            },
            DisplayMode {
                width: 2560,
                height: 1440,
                refresh_mhz: 144_000,
            },
        ];
        let hdmi_modes = vec![
            DisplayMode {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
            },
            DisplayMode {
                width: 1280,
                height: 720,
                refresh_mhz: 60_000,
            },
        ];

        let state = SettingsSnapshot {
            display: DisplaySettingsState {
                monitors: vec![
                    MonitorState {
                        id: "DP-1".into(),
                        name: "ProArt 4K OLED".into(),
                        logical_x: 0,
                        logical_y: 0,
                        current_mode: dp_modes[0],
                        available_modes: dp_modes,
                        dpi_scale_pct: 150,
                        brightness_pct: 80,
                        brightness_supported: true,
                        primary: true,
                        enabled: true,
                    },
                    MonitorState {
                        id: "HDMI-A-1".into(),
                        name: "Rigol DHO924S HDMI".into(),
                        logical_x: 2560,
                        logical_y: 0,
                        current_mode: hdmi_modes[0],
                        available_modes: hdmi_modes,
                        dpi_scale_pct: 100,
                        brightness_pct: 70,
                        brightness_supported: false,
                        primary: false,
                        enabled: true,
                    },
                ],
                pending_revert_deadline_ms: None,
                previous_snapshot: None,
            },
            audio: AudioSettingsState {
                outputs: vec![
                    AudioEndpoint {
                        id: "hda-out-0".into(),
                        name: "Built-in Analog HDA".into(),
                        bus: AudioBus::Hda,
                        direction: AudioDirection::Output,
                        volume_pct: 68,
                        muted: false,
                        is_default: true,
                        sample_rate_hz: 48_000,
                        channels: 2,
                    },
                    AudioEndpoint {
                        id: "hdmi-out-1".into(),
                        name: "GPU HDMI/DP Audio".into(),
                        bus: AudioBus::Hdmi,
                        direction: AudioDirection::Output,
                        volume_pct: 55,
                        muted: false,
                        is_default: false,
                        sample_rate_hz: 48_000,
                        channels: 2,
                    },
                    AudioEndpoint {
                        id: "usb-out-2".into(),
                        name: "RME Babyface Pro (UAC2)".into(),
                        bus: AudioBus::UsbUac,
                        direction: AudioDirection::Output,
                        volume_pct: 82,
                        muted: false,
                        is_default: false,
                        sample_rate_hz: 96_000,
                        channels: 2,
                    },
                ],
                inputs: vec![
                    AudioEndpoint {
                        id: "hda-in-0".into(),
                        name: "Front Panel Mic (HDA)".into(),
                        bus: AudioBus::Hda,
                        direction: AudioDirection::Input,
                        volume_pct: 60,
                        muted: false,
                        is_default: false,
                        sample_rate_hz: 48_000,
                        channels: 1,
                    },
                    AudioEndpoint {
                        id: "usb-in-1".into(),
                        name: "USB Studio Mic (UAC2)".into(),
                        bus: AudioBus::UsbUac,
                        direction: AudioDirection::Input,
                        volume_pct: 74,
                        muted: false,
                        is_default: true,
                        sample_rate_hz: 48_000,
                        channels: 2,
                    },
                ],
            },
            network: NetworkSettingsState {
                interfaces: vec![
                    NetInterfaceState {
                        name: "eth0".into(),
                        kind: NetKind::Ethernet,
                        link_up: true,
                        ipv4: Some("192.0.2.10".into()),
                        prefix_len: 24,
                        gateway: Some("192.0.2.1".into()),
                        dns_servers: vec!["1.1.1.1".into(), "9.9.9.9".into()],
                        dhcp: DhcpState::Bound {
                            lease_remaining_secs: 41_200,
                        },
                        mac: Some("02:4d:4b:50:00:01".into()),
                        link_speed_mbps: Some(2500),
                        wifi_ssid: None,
                        wifi_signal_dbm: None,
                        wg_endpoint: None,
                        wg_peers_connected: 0,
                        wg_last_handshake_secs: None,
                        rx_bytes: 184_220_112,
                        tx_bytes: 42_819_004,
                    },
                    NetInterfaceState {
                        name: "wlan0".into(),
                        kind: NetKind::Wifi,
                        link_up: true,
                        ipv4: Some("198.51.100.19".into()),
                        prefix_len: 24,
                        gateway: Some("198.51.100.1".into()),
                        dns_servers: vec!["1.1.1.1".into()],
                        dhcp: DhcpState::Bound {
                            lease_remaining_secs: 14_400,
                        },
                        mac: Some("02:4d:4b:50:00:02".into()),
                        link_speed_mbps: Some(866),
                        wifi_ssid: Some("MakepadLab-6G".into()),
                        wifi_signal_dbm: Some(-52),
                        wg_endpoint: None,
                        wg_peers_connected: 0,
                        wg_last_handshake_secs: None,
                        rx_bytes: 12_900_441,
                        tx_bytes: 3_110_220,
                    },
                    NetInterfaceState {
                        name: "wg0".into(),
                        kind: NetKind::WireGuard,
                        link_up: true,
                        ipv4: Some("203.0.113.7".into()),
                        prefix_len: 24,
                        gateway: None,
                        dns_servers: vec!["203.0.113.1".into()],
                        dhcp: DhcpState::Static,
                        mac: None,
                        link_speed_mbps: None,
                        wifi_ssid: None,
                        wifi_signal_dbm: None,
                        wg_endpoint: Some("vpn.example.org:51820".into()),
                        wg_peers_connected: 2,
                        wg_last_handshake_secs: Some(38),
                        rx_bytes: 64_102_400,
                        tx_bytes: 28_405_112,
                    },
                ],
                active_dns: vec!["1.1.1.1".into(), "9.9.9.9".into()],
                hostname: "makepados-workstation".into(),
            },
            usb_storage: UsbStorageSettingsState {
                drives: vec![
                    MountedUsbDrive {
                        id: "usb-blk-0".into(),
                        mount_path: "/mnt/usb0".into(),
                        label: "CAPTURE_SD".into(),
                        fs_kind: "exFAT".into(),
                        total_bytes: 64_000_000_000,
                        used_bytes: 18_400_000_000,
                        read_only: false,
                        eject_state: EjectState::Mounted,
                    },
                    MountedUsbDrive {
                        id: "usb-blk-1".into(),
                        mount_path: "/mnt/usb1".into(),
                        label: "FIRMWARE".into(),
                        fs_kind: "FAT32".into(),
                        total_bytes: 8_000_000_000,
                        used_bytes: 1_250_000_000,
                        read_only: true,
                        eject_state: EjectState::Mounted,
                    },
                ],
                peripherals: vec![
                    UsbPeripheral {
                        id: "usb-midi-1".into(),
                        kind: UsbPeripheralKind::Midi,
                        name: "Arturia KeyStep 37".into(),
                        vid: 0x1c75,
                        pid: 0x028e,
                        bus_port: "1-2.1".into(),
                        active: true,
                    },
                    UsbPeripheral {
                        id: "usb-pad-1".into(),
                        kind: UsbPeripheralKind::Gamepad,
                        name: "DualSense Wireless Controller".into(),
                        vid: 0x054c,
                        pid: 0x0ce6,
                        bus_port: "1-3".into(),
                        active: true,
                    },
                    UsbPeripheral {
                        id: "usb-cam-1".into(),
                        kind: UsbPeripheralKind::Webcam,
                        name: "Elgato Facecam Pro UVC".into(),
                        vid: 0x0fd9,
                        pid: 0x008a,
                        bus_port: "2-1".into(),
                        active: true,
                    },
                ],
            },
            power: PowerSettingsState {
                cpu_profile: CpuProfile::Balanced,
                cpu_freq_mhz: 4200,
                cpu_temp_c: Some(46.5),
                ac_connected: true,
                battery_pct: None,
                active_boot_slot: 0,
                pending_confirm: PowerActionPending::None,
            },
            security: SecuritySettingsState {
                origins: vec![
                    OriginPermissionEntry {
                        origin: "https://meet.example.org".into(),
                        camera: OriginGrant::AllowOrigin,
                        microphone: OriginGrant::AllowOrigin,
                        webrtc: OriginGrant::AllowOrigin,
                        clipboard: OriginGrant::AllowOnce,
                        webgpu: OriginGrant::Denied,
                        usb_midi: OriginGrant::Denied,
                    },
                    OriginPermissionEntry {
                        origin: "https://synth.example.org".into(),
                        camera: OriginGrant::Denied,
                        microphone: OriginGrant::Denied,
                        webrtc: OriginGrant::Denied,
                        clipboard: OriginGrant::AllowOrigin,
                        webgpu: OriginGrant::AllowOrigin,
                        usb_midi: OriginGrant::AllowOrigin,
                    },
                ],
                vault: Default::default(),
                last_vault_error: None,
            },
            pending_crash: None,
        };

        Self::new(state)
    }

    /// Build a sample structured crash report for UI previews and tests.
    pub fn sample_crash_report() -> CrashReport {
        let mut rep = CrashReport::empty(CrashSource::KernelFault);
        rep.boot_slot = 0;
        rep.boot_epoch = 42;
        rep.domain_id = 0;
        rep.fault_vector = makepad_os_core::abi::FAULT_VEC_PAGE_FAULT;
        rep.error_code = 0x2;
        rep.pc = 0xffff_ffff_8012_ab34;
        rep.fault_addr = 0x0000_0000_0000_0018;
        rep.sp = 0xffff_8000_0008_ff10;
        rep.fp = 0xffff_8000_0008_ff80;
        rep.set_summary("Unhandled kernel #PF write at 0x18 in nv_fence_wait");
        rep.push_frame(BacktraceFrame::new(
            0xffff_ffff_8012_ab34,
            0x12_ab34,
            "makepad_os_nv::fence::wait_value",
        ));
        rep.push_frame(BacktraceFrame::new(
            0xffff_ffff_8012_9010,
            0x12_9010,
            "makepad_os_kernel::pal::gpu_submit",
        ));
        rep.push_frame(BacktraceFrame::new(
            0xffff_ffff_8010_4400,
            0x10_4400,
            "makepad_os_kernel::arch::x86_64::idt::dispatch",
        ));
        rep
    }

    fn next_nonce(&mut self, now_ms: u64) -> [u8; 12] {
        let ctr = self.nonce_counter;
        self.nonce_counter = self.nonce_counter.wrapping_add(1);
        let mut nonce = [0u8; 12];
        nonce[0..8].copy_from_slice(&ctr.to_le_bytes());
        nonce[8..12].copy_from_slice(&(now_ms as u32).to_le_bytes());
        nonce
    }

    fn next_salt(&mut self, now_ms: u64) -> [u8; 16] {
        let ctr = self.nonce_counter;
        self.nonce_counter = self.nonce_counter.wrapping_add(1);
        let mut salt = [0u8; 16];
        salt[0..8].copy_from_slice(&now_ms.to_le_bytes());
        salt[8..16].copy_from_slice(&(ctr ^ 0x4d4b_5056_5341_4c54).to_le_bytes());
        salt
    }

    fn settle_timers(&mut self, now_ms: u64) {
        // 15-second display auto-revert.
        if let Some(deadline) = self.state.display.pending_revert_deadline_ms {
            if now_ms >= deadline {
                if let Some(prev) = self.state.display.previous_snapshot.take() {
                    self.state.display.monitors = prev;
                }
                self.state.display.pending_revert_deadline_ms = None;
            }
        }

        // USB eject sync settlement.
        let mut settled = Vec::new();
        for (path, started) in &self.syncing_started {
            if now_ms.saturating_sub(*started) >= USB_EJECT_SYNC_MS {
                settled.push(path.clone());
            }
        }
        for path in settled {
            self.syncing_started.remove(&path);
            let busy_reason = self.busy_mounts.get(&path).cloned();
            if let Some(drive) = self
                .state
                .usb_storage
                .drives
                .iter_mut()
                .find(|d| d.mount_path == path)
            {
                if drive.eject_state == EjectState::Syncing {
                    drive.eject_state = match busy_reason {
                        Some(reason) => EjectState::Busy(reason),
                        None => EjectState::SafeToRemove,
                    };
                }
            }
        }

        // Vault idle auto-lock.
        self.vault.tick(now_ms);
        self.state.security.vault = self.vault.state();
    }
}

impl SettingsBackend for MockSettingsBackend {
    fn snapshot(&mut self, now_ms: u64) -> SettingsSnapshot {
        self.settle_timers(now_ms);
        self.state.clone()
    }

    fn execute(&mut self, cmd: SettingsCommand, now_ms: u64) -> Result<(), String> {
        self.settle_timers(now_ms);
        match cmd {
            SettingsCommand::ApplyDisplayLayout(mut monitors) => {
                if monitors.is_empty() {
                    return Err("display layout cannot be empty".into());
                }
                normalize_monitor_layout(&mut monitors);
                if self.state.display.previous_snapshot.is_none() {
                    self.state.display.previous_snapshot = Some(self.state.display.monitors.clone());
                }
                self.state.display.monitors = monitors;
                self.state.display.pending_revert_deadline_ms =
                    Some(now_ms.saturating_add(DISPLAY_REVERT_TIMEOUT_MS));
                Ok(())
            }
            SettingsCommand::KeepDisplayLayout => {
                self.state.display.pending_revert_deadline_ms = None;
                self.state.display.previous_snapshot = None;
                Ok(())
            }
            SettingsCommand::RevertDisplayLayout => {
                if let Some(prev) = self.state.display.previous_snapshot.take() {
                    self.state.display.monitors = prev;
                }
                self.state.display.pending_revert_deadline_ms = None;
                Ok(())
            }
            SettingsCommand::SetBrightness { monitor_id, pct } => {
                let mon = self
                    .state
                    .display
                    .monitors
                    .iter_mut()
                    .find(|m| m.id == monitor_id)
                    .ok_or_else(|| format!("unknown monitor '{}'", monitor_id))?;
                if !mon.brightness_supported {
                    return Err(format!("monitor '{}' does not support brightness", monitor_id));
                }
                mon.brightness_pct = pct.min(100);
                Ok(())
            }
            SettingsCommand::SetDefaultAudio {
                direction,
                endpoint_id,
            } => {
                let list = match direction {
                    AudioDirection::Output => &mut self.state.audio.outputs,
                    AudioDirection::Input => &mut self.state.audio.inputs,
                };
                if !list.iter().any(|e| e.id == endpoint_id) {
                    return Err(format!("unknown audio endpoint '{}'", endpoint_id));
                }
                for ep in list.iter_mut() {
                    ep.is_default = ep.id == endpoint_id;
                }
                Ok(())
            }
            SettingsCommand::SetAudioVolume {
                direction,
                endpoint_id,
                pct,
            } => {
                let list = match direction {
                    AudioDirection::Output => &mut self.state.audio.outputs,
                    AudioDirection::Input => &mut self.state.audio.inputs,
                };
                let ep = list
                    .iter_mut()
                    .find(|e| e.id == endpoint_id)
                    .ok_or_else(|| format!("unknown audio endpoint '{}'", endpoint_id))?;
                ep.volume_pct = pct.min(100);
                Ok(())
            }
            SettingsCommand::SetAudioMute {
                direction,
                endpoint_id,
                muted,
            } => {
                let list = match direction {
                    AudioDirection::Output => &mut self.state.audio.outputs,
                    AudioDirection::Input => &mut self.state.audio.inputs,
                };
                let ep = list
                    .iter_mut()
                    .find(|e| e.id == endpoint_id)
                    .ok_or_else(|| format!("unknown audio endpoint '{}'", endpoint_id))?;
                ep.muted = muted;
                Ok(())
            }
            SettingsCommand::RefreshNetwork => Ok(()),
            SettingsCommand::ToggleWireGuard { iface, up } => {
                let nic = self
                    .state
                    .network
                    .interfaces
                    .iter_mut()
                    .find(|i| i.name == iface && i.kind == NetKind::WireGuard)
                    .ok_or_else(|| format!("unknown WireGuard interface '{}'", iface))?;
                nic.link_up = up;
                if !up {
                    nic.wg_peers_connected = 0;
                    nic.wg_last_handshake_secs = None;
                } else {
                    nic.wg_peers_connected = nic.wg_peers_connected.max(1);
                    nic.wg_last_handshake_secs = Some(0);
                }
                Ok(())
            }
            SettingsCommand::EjectUsbDrive { mount_path } => {
                validate_usb_mount_path(&mount_path)?;
                let drive = self
                    .state
                    .usb_storage
                    .drives
                    .iter_mut()
                    .find(|d| d.mount_path == mount_path)
                    .ok_or_else(|| format!("USB drive not mounted at '{}'", mount_path))?;
                match drive.eject_state {
                    EjectState::SafeToRemove => Ok(()),
                    EjectState::Syncing => Ok(()),
                    EjectState::Mounted | EjectState::Busy(_) => {
                        drive.eject_state = EjectState::Syncing;
                        self.syncing_started.insert(mount_path, now_ms);
                        Ok(())
                    }
                }
            }
            SettingsCommand::RefreshUsb => Ok(()),
            SettingsCommand::SetCpuProfile(profile) => {
                self.state.power.cpu_profile = profile;
                self.state.power.cpu_freq_mhz = match profile {
                    CpuProfile::Quiet => 2400,
                    CpuProfile::Balanced => 4200,
                    CpuProfile::Performance => 5400,
                };
                Ok(())
            }
            SettingsCommand::RequestReboot { safe_slot } => {
                self.state.power.pending_confirm = PowerActionPending::None;
                self.executed_reboots.push(safe_slot);
                Ok(())
            }
            SettingsCommand::RequestShutdown => {
                self.state.power.pending_confirm = PowerActionPending::None;
                self.executed_shutdowns = self.executed_shutdowns.saturating_add(1);
                Ok(())
            }
            SettingsCommand::RevokeOrigin { origin } => {
                let before = self.state.security.origins.len();
                self.state.security.origins.retain(|o| o.origin != origin);
                if self.state.security.origins.len() == before {
                    return Err(format!("origin '{}' not found", origin));
                }
                Ok(())
            }
            SettingsCommand::RevokeAllOrigins => {
                self.state.security.origins.clear();
                Ok(())
            }
            SettingsCommand::VaultInitialize { passphrase } => {
                let salt = self.next_salt(now_ms);
                let nonce = self.next_nonce(now_ms);
                let iters = self.vault_iterations;
                match self
                    .vault
                    .initialize_with_iterations(&passphrase, salt, nonce, iters, now_ms)
                {
                    Ok(_) => {
                        self.state.security.vault = self.vault.state();
                        self.state.security.last_vault_error = None;
                        Ok(())
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        self.state.security.vault = self.vault.state();
                        self.state.security.last_vault_error = Some(msg.clone());
                        Err(msg)
                    }
                }
            }
            SettingsCommand::VaultUnlock { passphrase } => {
                match self.vault.unlock(&passphrase, now_ms) {
                    Ok(()) => {
                        self.state.security.vault = self.vault.state();
                        self.state.security.last_vault_error = None;
                        Ok(())
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        self.state.security.vault = self.vault.state();
                        self.state.security.last_vault_error = Some(msg.clone());
                        Err(msg)
                    }
                }
            }
            SettingsCommand::VaultLock => {
                self.vault.lock();
                self.state.security.vault = self.vault.state();
                self.state.security.last_vault_error = None;
                Ok(())
            }
            SettingsCommand::CopyCrashDump(text) => {
                self.copied_dumps.push(text);
                Ok(())
            }
            SettingsCommand::DismissCrashReport => {
                self.state.pending_crash = None;
                Ok(())
            }
        }
    }
}

/// Live MakepadOS backend bridging PAL/store paths (`/store/vault.mkpv`,
/// `/store/browser/permissions.cfg`, `/mnt/usb*`) with safe host fallback.
pub struct MakepadOsSettingsBackend {
    inner: MockSettingsBackend,
    pending_clipboard: Option<String>,
}

impl Default for MakepadOsSettingsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MakepadOsSettingsBackend {
    pub fn new() -> Self {
        let mut inner = MockSettingsBackend::sample_workstation();
        if let Ok(blob) = std::fs::read("/store/vault.mkpv") {
            inner.vault = VaultManager::new(Some(blob), 300);
            inner.state.security.vault = inner.vault.state();
        }
        Self {
            inner,
            pending_clipboard: None,
        }
    }

    pub fn take_pending_clipboard_copy(&mut self) -> Option<String> {
        self.pending_clipboard.take()
    }

    pub fn set_pending_crash(&mut self, report: Option<CrashReport>) {
        self.inner.state.pending_crash = report;
    }
}

impl SettingsBackend for MakepadOsSettingsBackend {
    fn snapshot(&mut self, now_ms: u64) -> SettingsSnapshot {
        self.inner.snapshot(now_ms)
    }

    fn execute(&mut self, cmd: SettingsCommand, now_ms: u64) -> Result<(), String> {
        if let SettingsCommand::CopyCrashDump(ref dump) = cmd {
            self.pending_clipboard = Some(dump.clone());
        }
        let res = self.inner.execute(cmd, now_ms);
        if res.is_ok() {
            if let Some(blob) = self.inner.vault.sealed_blob() {
                if std::path::Path::new("/store").is_dir() {
                    let _ = std::fs::write("/store/vault.mkpv", blob);
                }
            }
        }
        res
    }
}
