//! GPU identity and the pure router that places a workload on an adapter.

use std::collections::BTreeMap;
use std::fmt;

pub const MAX_GPUS: usize = 8;

/// Stable index of an adapter for the lifetime of one boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GpuId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PciAddr {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl fmt::Display for PciAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:02x}:{:02x}.{:x}", self.segment, self.bus, self.device, self.function)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuKind {
    Integrated,
    Discrete,
    Virtual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuVendor {
    Intel,
    Amd,
    Nvidia,
    Apple,
    Arm,
    Virtual,
    Other(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPowerState {
    D0Active,
    D0Idle,
    D3Hot,
    D3Cold,
    /// Lost or hung. Never chosen.
    Faulted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodecCaps {
    pub h264_enc: bool,
    pub hevc_enc: bool,
    pub av1_enc: bool,
    pub h264_dec: bool,
    pub hevc_dec: bool,
    pub av1_dec: bool,
    pub zero_copy_surface_enc: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuIdentity {
    pub id: GpuId,
    /// Survives bus renumbering: see [`pci_persistent_key`] and [`soc_persistent_key`].
    pub persistent_key: String,
    pub pci_addr: Option<PciAddr>,
    pub pci_index: Option<u32>,
    pub parent_bridge_index: Option<u32>,
    pub vendor: GpuVendor,
    pub vendor_id: u16,
    pub device_id: u16,
    pub kind: GpuKind,
    /// The shader dialect id of the host's HAL.
    pub dialect: u32,
    pub name: String,
    /// Dedicated memory, 0 for a unified-memory adapter.
    pub vram_bytes: u64,
    /// System memory the adapter may use.
    pub shared_mem_budget_bytes: u64,
    pub rebar_bytes: u64,
    pub acs_p2p_capable: bool,
    pub display_heads: u8,
    pub owns_builtin_panel: bool,
    /// The boot framebuffer lives on this adapter.
    pub owns_gop_fb: bool,
    pub connected_outputs: u8,
    pub codecs: CodecCaps,
    /// Relative compute tier; higher is faster.
    pub compute_score: u32,
    pub supports_fp16_ai: bool,
    pub supports_fp8_ai: bool,
    pub power_state: GpuPowerState,
}

impl GpuIdentity {
    fn healthy(&self) -> bool {
        self.power_state != GpuPowerState::Faulted
    }

    fn awake(&self) -> bool {
        matches!(self.power_state, GpuPowerState::D0Active | GpuPowerState::D0Idle)
    }

    /// The memory a model can live in: dedicated, or the shared budget without any.
    fn compute_mem_bytes(&self) -> u64 {
        if self.vram_bytes != 0 { self.vram_bytes } else { self.shared_mem_budget_bytes }
    }

    fn drives_display(&self) -> bool {
        self.owns_builtin_panel || self.owns_gop_fb || self.connected_outputs != 0
    }
}

/// `"<bdf> <vid>:<did>"`, the identity line a saved GPU choice names.
pub fn pci_persistent_key(addr: PciAddr, vendor_id: u16, device_id: u16) -> String {
    format!("{addr} {vendor_id:04x}:{device_id:04x}")
}

/// `"soc:<name>"` for an adapter that is not on PCI.
pub fn soc_persistent_key(name: &str) -> String {
    format!("soc:{name}")
}

/// The healthy adapter a saved identity names, if it is present.
pub fn gpu_identity_available(gpus: &[GpuIdentity], persistent_key: &str) -> Option<GpuId> {
    gpus.iter().find(|g| g.healthy() && g.persistent_key == persistent_key).map(|g| g.id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkloadRole {
    Compositor,
    DesktopApp,
    Pro3dApp,
    AiHubCompute,
    GuestVm,
    MediaCodec,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GpuPreference {
    #[default]
    Auto,
    IntegratedOnly,
    PreferDiscrete,
    /// A persistent key.
    Pinned(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PowerProfile {
    Performance,
    #[default]
    Balanced,
    BatterySaver,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuPlacementPolicy {
    pub compositor_gpu: GpuPreference,
    pub ai_gpu: GpuPreference,
    pub vm_gpu: GpuPreference,
    pub role_gpu: BTreeMap<WorkloadRole, GpuPreference>,
    pub per_app_gpu: BTreeMap<String, GpuPreference>,
}

impl GpuPlacementPolicy {
    /// The most specific override: the app's, then the role's, then the global one. An app or
    /// role entry of `Auto` asks for the automatic choice over the less specific ones.
    fn preference(&self, role: WorkloadRole, app_id: Option<&str>) -> &GpuPreference {
        if let Some(pref) = app_id.and_then(|app| self.per_app_gpu.get(app)) {
            return pref;
        }
        if let Some(pref) = self.role_gpu.get(&role) {
            return pref;
        }
        match role {
            WorkloadRole::Compositor => &self.compositor_gpu,
            WorkloadRole::AiHubCompute => &self.ai_gpu,
            WorkloadRole::GuestVm => &self.vm_gpu,
            WorkloadRole::DesktopApp | WorkloadRole::Pro3dApp | WorkloadRole::MediaCodec => &GpuPreference::Auto,
        }
    }
}

/// Why an override was not followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementFallback {
    PinnedAbsent,
    PinnedFaulted,
    NoIntegrated,
    NoDiscrete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuPlacement {
    pub gpu: GpuId,
    pub fallback: Option<PlacementFallback>,
}

/// What a placement is decided from, apart from the role and the app.
#[derive(Clone, Copy)]
struct Machine<'a> {
    gpus: &'a [GpuIdentity],
    policy: &'a GpuPlacementPolicy,
    on_battery: bool,
    power_profile: PowerProfile,
    min_vram_bytes: u64,
}

/// The adapter for a workload, or `None` when no healthy adapter can take it.
#[allow(clippy::too_many_arguments)]
pub fn resolve_gpu(
    role: WorkloadRole,
    app_id: Option<&str>,
    gpus: &[GpuIdentity],
    policy: &GpuPlacementPolicy,
    on_battery: bool,
    power_profile: PowerProfile,
    min_vram_bytes: u64,
) -> Option<GpuId> {
    let machine = Machine { gpus, policy, on_battery, power_profile, min_vram_bytes };
    machine.place(role, app_id).map(|p| p.gpu)
}

/// [`resolve_gpu`], also saying why an override was passed over.
#[allow(clippy::too_many_arguments)]
pub fn resolve_gpu_with_notice(
    role: WorkloadRole,
    app_id: Option<&str>,
    gpus: &[GpuIdentity],
    policy: &GpuPlacementPolicy,
    on_battery: bool,
    power_profile: PowerProfile,
    min_vram_bytes: u64,
) -> Option<GpuPlacement> {
    Machine { gpus, policy, on_battery, power_profile, min_vram_bytes }.place(role, app_id)
}

/// The adapter for a video encode or decode. A sleeping discrete adapter is woken only for a
/// high-bitrate stream; `None` then means no adapter is worth using.
pub fn resolve_media_gpu(
    gpus: &[GpuIdentity],
    source_gpu: Option<GpuId>,
    require_codec: fn(&CodecCaps) -> bool,
    high_bitrate: bool,
) -> Option<GpuId> {
    best(
        gpus.iter().filter(|g| {
            require_codec(&g.codecs) && (high_bitrate || g.awake() || g.kind != GpuKind::Discrete)
        }),
        |g| (g.awake(), Some(g.id) == source_gpu, g.codecs.zero_copy_surface_enc, g.compute_score),
    )
}

/// The healthy adapter with the greatest key; the lowest id wins a tie.
fn best<'a, K: Ord>(
    gpus: impl Iterator<Item = &'a GpuIdentity>,
    key: impl Fn(&GpuIdentity) -> K,
) -> Option<GpuId> {
    gpus.filter(|g| g.healthy())
        .max_by_key(|g| (key(g), std::cmp::Reverse(g.id)))
        .map(|g| g.id)
}

fn any_codec(c: &CodecCaps) -> bool {
    c.h264_enc || c.hevc_enc || c.av1_enc || c.h264_dec || c.hevc_dec || c.av1_dec
}

impl Machine<'_> {
    fn place(&self, role: WorkloadRole, app_id: Option<&str>) -> Option<GpuPlacement> {
        let of_kind = |kind| {
            best(self.gpus.iter().filter(|g| g.kind == kind), |g| {
                (g.drives_display(), g.compute_score, g.compute_mem_bytes())
            })
        };
        let (chosen, missed) = match self.policy.preference(role, app_id) {
            GpuPreference::Auto => (None, None),
            GpuPreference::IntegratedOnly => (of_kind(GpuKind::Integrated), Some(PlacementFallback::NoIntegrated)),
            GpuPreference::PreferDiscrete => (of_kind(GpuKind::Discrete), Some(PlacementFallback::NoDiscrete)),
            GpuPreference::Pinned(key) => {
                let present = self.gpus.iter().any(|g| &g.persistent_key == key);
                let why = if present { PlacementFallback::PinnedFaulted } else { PlacementFallback::PinnedAbsent };
                (gpu_identity_available(self.gpus, key), Some(why))
            }
        };
        match chosen {
            Some(gpu) => Some(GpuPlacement { gpu, fallback: None }),
            None => self.auto(role).map(|gpu| GpuPlacement { gpu, fallback: missed }),
        }
    }

    fn auto(&self, role: WorkloadRole) -> Option<GpuId> {
        let gpus = self.gpus.iter();
        match role {
            WorkloadRole::Compositor | WorkloadRole::DesktopApp => self.display_gpu(),
            WorkloadRole::Pro3dApp => {
                let wanted = if self.power_profile == PowerProfile::BatterySaver {
                    GpuKind::Integrated
                } else {
                    GpuKind::Discrete
                };
                best(gpus, |g| (g.kind == wanted, g.compute_score, g.compute_mem_bytes()))
            }
            WorkloadRole::AiHubCompute => {
                let compositor = self.compositor_gpu();
                best(gpus, |g| {
                    let fits = g.compute_mem_bytes() >= self.min_vram_bytes;
                    (fits, Some(g.id) != compositor, g.supports_fp16_ai, g.supports_fp8_ai,
                        g.compute_score, g.compute_mem_bytes())
                })
            }
            WorkloadRole::GuestVm => {
                let compositor = self.compositor_gpu();
                best(gpus, |g| {
                    (Some(g.id) != compositor, g.kind == GpuKind::Discrete, g.compute_score,
                        g.compute_mem_bytes())
                })
            }
            WorkloadRole::MediaCodec => resolve_media_gpu(self.gpus, self.compositor_gpu(), any_codec, false),
        }
    }

    /// Where the compositor runs, its own override included.
    fn compositor_gpu(&self) -> Option<GpuId> {
        self.place(WorkloadRole::Compositor, None).map(|p| p.gpu)
    }

    fn display_gpu(&self) -> Option<GpuId> {
        let hybrid = self.on_battery
            || self.gpus.iter().any(|g| g.healthy() && g.kind == GpuKind::Integrated && g.owns_builtin_panel);
        if hybrid {
            let integrated = best(
                self.gpus.iter().filter(|g| g.kind == GpuKind::Integrated && g.drives_display()),
                |g| (g.owns_builtin_panel, g.connected_outputs != 0, g.compute_score),
            );
            if integrated.is_some() {
                return integrated;
            }
        }
        best(self.gpus.iter(), |g| {
            let display = if g.connected_outputs != 0 { 2 } else { u8::from(g.owns_gop_fb) };
            let kind = match g.kind {
                GpuKind::Discrete => 2,
                GpuKind::Integrated => 1,
                GpuKind::Virtual => 0,
            };
            (display, kind, g.compute_mem_bytes(), g.compute_score)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(id: u16, kind: GpuKind, score: u32) -> GpuIdentity {
        let addr = PciAddr { segment: 0, bus: id as u8, device: 0, function: 0 };
        GpuIdentity {
            id: GpuId(id),
            persistent_key: pci_persistent_key(addr, 0x10de, 0x2b85),
            pci_addr: Some(addr),
            pci_index: Some(id.into()),
            parent_bridge_index: None,
            vendor: GpuVendor::Other(0),
            vendor_id: 0x10de,
            device_id: 0x2b85,
            kind,
            dialect: 0,
            name: String::new(),
            vram_bytes: if kind == GpuKind::Discrete { 16 << 30 } else { 0 },
            shared_mem_budget_bytes: 8 << 30,
            rebar_bytes: 0,
            acs_p2p_capable: false,
            display_heads: 4,
            owns_builtin_panel: false,
            owns_gop_fb: false,
            connected_outputs: 0,
            codecs: CodecCaps { h264_enc: true, zero_copy_surface_enc: true, ..Default::default() },
            compute_score: score,
            supports_fp16_ai: true,
            supports_fp8_ai: false,
            power_state: GpuPowerState::D0Active,
        }
    }

    fn laptop() -> [GpuIdentity; 2] {
        let mut igpu = gpu(0, GpuKind::Integrated, 10);
        igpu.owns_builtin_panel = true;
        igpu.connected_outputs = 1;
        [igpu, gpu(1, GpuKind::Discrete, 100)]
    }

    fn auto(role: WorkloadRole, gpus: &[GpuIdentity], profile: PowerProfile) -> Option<GpuId> {
        resolve_gpu(role, None, gpus, &GpuPlacementPolicy::default(), false, profile, 4 << 30)
    }

    #[test]
    fn identity_keys_are_canonical_and_skip_faulted_adapters() {
        let addr = PciAddr { segment: 0, bus: 0x1a, device: 2, function: 1 };
        assert_eq!(pci_persistent_key(addr, 0x10de, 0x2b85), "0000:1a:02.1 10de:2b85");
        assert_eq!(soc_persistent_key("agx0"), "soc:agx0");
        let mut gpus = laptop();
        let key = gpus[1].persistent_key.clone();
        assert_eq!(gpu_identity_available(&gpus, &key), Some(GpuId(1)));
        gpus[1].power_state = GpuPowerState::Faulted;
        assert_eq!(gpu_identity_available(&gpus, &key), None);
    }

    #[test]
    fn hybrid_laptop_routes_compositor_to_igpu_and_ai_3d_to_dgpu() {
        let gpus = laptop();
        use WorkloadRole::*;
        for role in [Compositor, DesktopApp] {
            assert_eq!(auto(role, &gpus, PowerProfile::Balanced), Some(GpuId(0)));
        }
        for role in [Pro3dApp, AiHubCompute, GuestVm] {
            assert_eq!(auto(role, &gpus, PowerProfile::Balanced), Some(GpuId(1)));
        }
        assert_eq!(auto(Pro3dApp, &gpus, PowerProfile::BatterySaver), Some(GpuId(0)));
    }

    #[test]
    fn workstation_dgpu_primary_and_missing_pin_fall_back_to_auto() {
        let mut gpus = [gpu(0, GpuKind::Integrated, 10), gpu(1, GpuKind::Discrete, 100)];
        gpus[1].connected_outputs = 2;
        gpus[1].owns_gop_fb = true;
        assert_eq!(auto(WorkloadRole::Compositor, &gpus, PowerProfile::Balanced), Some(GpuId(1)));
        assert_eq!(auto(WorkloadRole::AiHubCompute, &gpus, PowerProfile::Balanced), Some(GpuId(0)));
        // The only adapter that holds the model wins over isolation.
        let policy = GpuPlacementPolicy::default();
        let big = resolve_gpu(WorkloadRole::AiHubCompute, None, &gpus, &policy, false, PowerProfile::Balanced, 12 << 30);
        assert_eq!(big, Some(GpuId(1)));

        let mut policy = GpuPlacementPolicy {
            compositor_gpu: GpuPreference::Pinned("0000:09:00.0 1002:744c".into()),
            ..Default::default()
        };
        let place = |policy: &GpuPlacementPolicy, gpus: &[GpuIdentity], app| {
            resolve_gpu_with_notice(WorkloadRole::Compositor, app, gpus, policy, false, PowerProfile::Balanced, 0)
        };
        assert_eq!(place(&policy, &gpus, None),
            Some(GpuPlacement { gpu: GpuId(1), fallback: Some(PlacementFallback::PinnedAbsent) }));
        // App beats role, role beats global.
        policy.role_gpu.insert(WorkloadRole::Compositor, GpuPreference::IntegratedOnly);
        policy.per_app_gpu.insert("app".into(), GpuPreference::PreferDiscrete);
        assert_eq!(place(&policy, &gpus, None).map(|p| p.gpu), Some(GpuId(0)));
        assert_eq!(place(&policy, &gpus, Some("app")).map(|p| p.gpu), Some(GpuId(1)));
        gpus[1].power_state = GpuPowerState::Faulted;
        assert_eq!(place(&policy, &gpus, Some("app")),
            Some(GpuPlacement { gpu: GpuId(0), fallback: Some(PlacementFallback::NoDiscrete) }));
        gpus[0].power_state = GpuPowerState::Faulted;
        assert_eq!(place(&policy, &gpus, None), None);
    }

    #[test]
    fn media_stays_awake_unless_the_bitrate_needs_the_sleeping_adapter() {
        let mut gpus = laptop();
        let h264: fn(&CodecCaps) -> bool = |c| c.h264_enc;
        assert_eq!(resolve_media_gpu(&gpus, Some(GpuId(1)), h264, false), Some(GpuId(1)));
        gpus[1].power_state = GpuPowerState::D3Cold;
        assert_eq!(resolve_media_gpu(&gpus, Some(GpuId(1)), h264, true), Some(GpuId(0)));
        gpus[0].codecs = CodecCaps::default();
        assert_eq!(resolve_media_gpu(&gpus, None, h264, false), None);
        assert_eq!(resolve_media_gpu(&gpus, None, h264, true), Some(GpuId(1)));
    }
}
