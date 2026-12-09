#![forbid(unsafe_code)]
//! Data model and pure layout/validation helpers for the MakepadOS System Settings Panel.

use makepad_os_core::crash_report::CrashReport;

/// Default 15-second Try / Keep / Revert timeout for display layout/mode changes.
pub const DISPLAY_REVERT_TIMEOUT_MS: u64 = 15_000;
/// Edge-to-edge magnetic snap radius on the 2D monitor arrangement canvas.
pub const DISPLAY_SNAP_THRESHOLD_PX: i32 = 24;
/// Supported DPI scale percentages (100%..=300% in 25% steps).
pub const DPI_SCALE_STEPS: [u16; 9] = [100, 125, 150, 175, 200, 225, 250, 275, 300];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    Display,
    Audio,
    Network,
    UsbStorage,
    Power,
    Security,
}

impl SettingsTab {
    pub const ALL: [Self; 6] = [
        Self::Display,
        Self::Audio,
        Self::Network,
        Self::UsbStorage,
        Self::Power,
        Self::Security,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Display => "Display",
            Self::Audio => "Audio",
            Self::Network => "Network",
            Self::UsbStorage => "USB & Storage",
            Self::Power => "Power",
            Self::Security => "Security",
        }
    }
}

// --- 1. Display ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    /// Refresh rate in millihertz (e.g., `60_000`, `144_000`, `240_000`).
    pub refresh_mhz: u32,
}

impl DisplayMode {
    pub fn format_label(&self) -> String {
        let hz_whole = self.refresh_mhz / 1000;
        let hz_frac = (self.refresh_mhz % 1000) / 10;
        if hz_frac == 0 {
            format!("{}x{} @ {} Hz", self.width, self.height, hz_whole)
        } else {
            format!("{}x{} @ {}.{:02} Hz", self.width, self.height, hz_whole, hz_frac)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorState {
    pub id: String,
    pub name: String,
    pub logical_x: i32,
    pub logical_y: i32,
    pub current_mode: DisplayMode,
    pub available_modes: Vec<DisplayMode>,
    /// `100..=300` in 25% steps.
    pub dpi_scale_pct: u16,
    /// `0..=100` (DDC/CI or backlight PWM).
    pub brightness_pct: u8,
    pub brightness_supported: bool,
    pub primary: bool,
    pub enabled: bool,
}

impl MonitorState {
    pub fn logical_width(&self) -> i32 {
        let scale = (self.dpi_scale_pct.clamp(100, 300) as i64).max(100);
        (((self.current_mode.width as i64) * 100) / scale).max(320) as i32
    }

    pub fn logical_height(&self) -> i32 {
        let scale = (self.dpi_scale_pct.clamp(100, 300) as i64).max(100);
        (((self.current_mode.height as i64) * 100) / scale).max(200) as i32
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplaySettingsState {
    pub monitors: Vec<MonitorState>,
    /// Active 15-second Try/Keep/Revert countdown deadline after mode/arrangement apply.
    pub pending_revert_deadline_ms: Option<u64>,
    pub previous_snapshot: Option<Vec<MonitorState>>,
}

/// Snap monitor `dragged_idx` at `(raw_x, raw_y)` to the nearest non-overlapping edge
/// of any other enabled monitor within `snap_px` (default `24` px).
pub fn snap_monitor_position(
    monitors: &[MonitorState],
    dragged_idx: usize,
    raw_x: i32,
    raw_y: i32,
    snap_px: i32,
) -> (i32, i32) {
    let Some(dragged) = monitors.get(dragged_idx) else {
        return (raw_x, raw_y);
    };
    let dw = dragged.logical_width();
    let dh = dragged.logical_height();
    let mut x = raw_x;
    let mut y = raw_y;

    let mut best_dx = snap_px + 1;
    let mut snapped_x = x;
    let mut best_dy = snap_px + 1;
    let mut snapped_y = y;

    for (i, other) in monitors.iter().enumerate() {
        if i == dragged_idx || !other.enabled {
            continue;
        }
        let ow = other.logical_width();
        let oh = other.logical_height();

        // Horizontal edge alignments: right-of-other, left-of-other, flush-left, flush-right.
        for candidate_x in [
            other.logical_x + ow,
            other.logical_x - dw,
            other.logical_x,
            other.logical_x + ow - dw,
        ] {
            let d = (x - candidate_x).abs();
            if d < best_dx {
                best_dx = d;
                snapped_x = candidate_x;
            }
        }
        // Vertical edge alignments: below-other, above-other, flush-top, flush-bottom.
        for candidate_y in [
            other.logical_y + oh,
            other.logical_y - dh,
            other.logical_y,
            other.logical_y + oh - dh,
        ] {
            let d = (y - candidate_y).abs();
            if d < best_dy {
                best_dy = d;
                snapped_y = candidate_y;
            }
        }
    }

    if best_dx <= snap_px {
        x = snapped_x;
    }
    if best_dy <= snap_px {
        y = snapped_y;
    }

    // Resolve any overlap with enabled peers by pushing out along the minimal-translation edge.
    for (i, other) in monitors.iter().enumerate() {
        if i == dragged_idx || !other.enabled {
            continue;
        }
        let ow = other.logical_width();
        let oh = other.logical_height();
        if rects_overlap(x, y, dw, dh, other.logical_x, other.logical_y, ow, oh) {
            let candidates = [
                (other.logical_x + ow, y),
                (other.logical_x - dw, y),
                (x, other.logical_y + oh),
                (x, other.logical_y - dh),
            ];
            let mut best = (x, y);
            let mut best_dist = i64::MAX;
            for (cx, cy) in candidates {
                let dist = ((cx - raw_x) as i64).abs() + ((cy - raw_y) as i64).abs();
                if dist < best_dist {
                    best_dist = dist;
                    best = (cx, cy);
                }
            }
            x = best.0;
            y = best.1;
        }
    }

    (x, y)
}

/// Normalize monitor coordinates so the enabled bounding box starts at `(0, 0)`,
/// resolve overlaps, clamp DPI scale/brightness, and ensure exactly one enabled primary monitor.
pub fn normalize_monitor_layout(monitors: &mut [MonitorState]) {
    for m in monitors.iter_mut() {
        let clamped_dpi = m.dpi_scale_pct.clamp(100, 300);
        m.dpi_scale_pct = ((clamped_dpi + 12) / 25) * 25;
        m.brightness_pct = m.brightness_pct.min(100);
    }

    // Ensure no two enabled monitors overlap.
    let len = monitors.len();
    for i in 1..len {
        if !monitors[i].enabled {
            continue;
        }
        let (iw, ih) = (monitors[i].logical_width(), monitors[i].logical_height());
        for j in 0..i {
            if !monitors[j].enabled {
                continue;
            }
            let (jx, jy, jw, jh) = (
                monitors[j].logical_x,
                monitors[j].logical_y,
                monitors[j].logical_width(),
                monitors[j].logical_height(),
            );
            if rects_overlap(monitors[i].logical_x, monitors[i].logical_y, iw, ih, jx, jy, jw, jh) {
                monitors[i].logical_x = jx + jw;
            }
        }
    }

    // Shift bounding box origin to (0, 0).
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    for m in monitors.iter() {
        if m.enabled {
            min_x = min_x.min(m.logical_x);
            min_y = min_y.min(m.logical_y);
        }
    }
    if min_x != i32::MAX && min_y != i32::MAX {
        for m in monitors.iter_mut() {
            if m.enabled {
                m.logical_x -= min_x;
                m.logical_y -= min_y;
            }
        }
    }

    // Ensure exactly one enabled monitor is primary.
    let mut seen_primary = false;
    for m in monitors.iter_mut() {
        if !m.enabled {
            m.primary = false;
        } else if m.primary && !seen_primary {
            seen_primary = true;
        } else {
            m.primary = false;
        }
    }
    if !seen_primary {
        if let Some(first) = monitors.iter_mut().find(|m| m.enabled) {
            first.primary = true;
        }
    }
}

fn rects_overlap(ax: i32, ay: i32, aw: i32, ah: i32, bx: i32, by: i32, bw: i32, bh: i32) -> bool {
    ax < bx + bw && ax + aw > bx && ay < by + bh && ay + ah > by
}

// --- 2. Audio (HDA / HDMI / USB UAC) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioBus {
    Hda,
    Hdmi,
    UsbUac,
    Bluetooth,
    Virtual,
}

impl AudioBus {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Hda => "HDA",
            Self::Hdmi => "HDMI",
            Self::UsbUac => "USB UAC",
            Self::Bluetooth => "BT",
            Self::Virtual => "VIRT",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioDirection {
    Output,
    Input,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioEndpoint {
    pub id: String,
    pub name: String,
    pub bus: AudioBus,
    pub direction: AudioDirection,
    /// `0..=100`.
    pub volume_pct: u8,
    pub muted: bool,
    pub is_default: bool,
    pub sample_rate_hz: u32,
    pub channels: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioSettingsState {
    pub outputs: Vec<AudioEndpoint>,
    pub inputs: Vec<AudioEndpoint>,
}

// --- 3. Network (Ethernet / Wi-Fi / WireGuard / DHCP / DNS) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetKind {
    Ethernet,
    Wifi,
    WireGuard,
}

impl NetKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ethernet => "Ethernet",
            Self::Wifi => "Wi-Fi",
            Self::WireGuard => "WireGuard",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpState {
    Disabled,
    Discovering,
    Bound { lease_remaining_secs: u32 },
    Static,
}

impl DhcpState {
    pub fn describe(self) -> String {
        match self {
            Self::Disabled => "Disabled".into(),
            Self::Discovering => "Discovering...".into(),
            Self::Bound { lease_remaining_secs } => {
                let mins = lease_remaining_secs / 60;
                if mins >= 60 {
                    format!("DHCP ({}h {}m)", mins / 60, mins % 60)
                } else {
                    format!("DHCP ({}m)", mins.max(1))
                }
            }
            Self::Static => "Static".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetInterfaceState {
    pub name: String,
    pub kind: NetKind,
    pub link_up: bool,
    pub ipv4: Option<String>,
    pub prefix_len: u8,
    pub gateway: Option<String>,
    pub dns_servers: Vec<String>,
    pub dhcp: DhcpState,
    pub mac: Option<String>,
    pub link_speed_mbps: Option<u32>,
    pub wifi_ssid: Option<String>,
    pub wifi_signal_dbm: Option<i16>,
    pub wg_endpoint: Option<String>,
    pub wg_peers_connected: u16,
    pub wg_last_handshake_secs: Option<u32>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetworkSettingsState {
    pub interfaces: Vec<NetInterfaceState>,
    pub active_dns: Vec<String>,
    pub hostname: String,
}

// --- 4. USB & Storage (/mnt/usb* + live MIDI / Gamepad / Webcam) ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EjectState {
    Mounted,
    Syncing,
    SafeToRemove,
    Busy(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedUsbDrive {
    pub id: String,
    /// Strictly validated to start with `"/mnt/usb"`.
    pub mount_path: String,
    pub label: String,
    pub fs_kind: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub read_only: bool,
    pub eject_state: EjectState,
}

/// Reject any eject target outside `/mnt/usb*` or containing path traversal segments.
pub fn validate_usb_mount_path(path: &str) -> Result<(), String> {
    if !path.starts_with("/mnt/usb") {
        return Err(format!("refused eject: path '{}' is outside /mnt/usb*", path));
    }
    if path.contains("..") || path.contains('\0') || path.contains('\\') || path.contains("//") {
        return Err(format!("refused eject: invalid path traversal in '{}'", path));
    }
    let tail = &path["/mnt/".len()..];
    if tail.is_empty() || tail.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return Err(format!("refused eject: malformed USB mount path '{}'", path));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbPeripheralKind {
    Midi,
    Gamepad,
    Webcam,
    Audio,
    Hid,
}

impl UsbPeripheralKind {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Midi => "MIDI",
            Self::Gamepad => "GAMEPAD",
            Self::Webcam => "WEBCAM",
            Self::Audio => "AUDIO",
            Self::Hid => "HID",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbPeripheral {
    pub id: String,
    pub kind: UsbPeripheralKind,
    pub name: String,
    pub vid: u16,
    pub pid: u16,
    pub bus_port: String,
    pub active: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsbStorageSettingsState {
    pub drives: Vec<MountedUsbDrive>,
    pub peripherals: Vec<UsbPeripheral>,
}

// --- 5. Power ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuProfile {
    Quiet,
    Balanced,
    Performance,
}

impl CpuProfile {
    pub const ALL: [Self; 3] = [Self::Quiet, Self::Balanced, Self::Performance];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Quiet => "Quiet",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PowerActionPending {
    #[default]
    None,
    ConfirmReboot,
    ConfirmShutdown,
    ConfirmSafeSlotReboot,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PowerSettingsState {
    pub cpu_profile: CpuProfile,
    pub cpu_freq_mhz: u32,
    pub cpu_temp_c: Option<f32>,
    pub ac_connected: bool,
    pub battery_pct: Option<u8>,
    /// `0 = A`, `1 = B` (`BootSlotConfig`).
    pub active_boot_slot: u8,
    pub pending_confirm: PowerActionPending,
}

impl Default for PowerSettingsState {
    fn default() -> Self {
        Self {
            cpu_profile: CpuProfile::Balanced,
            cpu_freq_mhz: 3800,
            cpu_temp_c: None,
            ac_connected: true,
            battery_pct: None,
            active_boot_slot: 0,
            pending_confirm: PowerActionPending::None,
        }
    }
}

// --- 6. Security (Browser Opt-In Origins + Encrypted Vault) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginGrant {
    Denied,
    AllowOnce,
    AllowOrigin,
}

impl OriginGrant {
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Denied => "-",
            Self::AllowOnce => "Once",
            Self::AllowOrigin => "Allow",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginPermissionEntry {
    pub origin: String,
    pub camera: OriginGrant,
    pub microphone: OriginGrant,
    pub webrtc: OriginGrant,
    pub clipboard: OriginGrant,
    pub webgpu: OriginGrant,
    pub usb_midi: OriginGrant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultLockState {
    Uninitialized,
    Locked {
        failed_attempts: u32,
        lockout_until_ms: u64,
    },
    Unlocked {
        unlocked_at_ms: u64,
        auto_lock_secs: u32,
        entry_count: u32,
    },
}

impl Default for VaultLockState {
    fn default() -> Self {
        Self::Uninitialized
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecuritySettingsState {
    pub origins: Vec<OriginPermissionEntry>,
    pub vault: VaultLockState,
    pub last_vault_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SettingsSnapshot {
    pub display: DisplaySettingsState,
    pub audio: AudioSettingsState,
    pub network: NetworkSettingsState,
    pub usb_storage: UsbStorageSettingsState,
    pub power: PowerSettingsState,
    pub security: SecuritySettingsState,
    pub pending_crash: Option<CrashReport>,
}

impl Default for SettingsSnapshot {
    fn default() -> Self {
        Self {
            display: DisplaySettingsState::default(),
            audio: AudioSettingsState::default(),
            network: NetworkSettingsState::default(),
            usb_storage: UsbStorageSettingsState::default(),
            power: PowerSettingsState::default(),
            security: SecuritySettingsState::default(),
            pending_crash: None,
        }
    }
}
