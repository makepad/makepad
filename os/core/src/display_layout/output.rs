//! Which output is which, across every GPU, and what its monitor can do.

use super::ConnectorKind;
use crate::edid::{DisplayMode, ModeFilter, ParsedEdid, MAX_EDID_MODES};
pub use crate::edid::edid_fingerprint;

/// Connected outputs a [`super::DisplayTopology`] holds, over all GPUs.
pub const MAX_OUTPUTS: usize = 16;
/// The topology stores MAX_OUTPUTS inventories by value. Keep its existing
/// stack budget independently of the full driver catalog.
pub const MAX_OUTPUT_MODES: usize = 32;

/// One output of one GPU. The connector is `(gpu_id, display_id)`; `head` is the pipe
/// driving it, which the [`super::HeadAllocator`] may change, so everything that is
/// remembered about an output is looked up by connector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OutputId {
    pub gpu_id: u16,
    pub head: u8,
    /// GPU-specific output bit/id, as `DisplayHead::display_id`.
    pub display_id: u32,
}

pub type GpuOutputKey = OutputId;

impl OutputId {
    pub const fn connector(&self) -> (u16, u32) {
        (self.gpu_id, self.display_id)
    }

    pub const fn same_connector(&self, o: &OutputId) -> bool {
        self.gpu_id == o.gpu_id && self.display_id == o.display_id
    }
}

impl ConnectorKind {
    /// Primary preference, lowest first: built-in panels, then monitors, then virtual heads.
    pub const fn connector_rank(self) -> u8 {
        match self {
            Self::Edp | Self::MipiDsi => 0,
            Self::Virtual => 2,
            _ => 1,
        }
    }
}

/// A mode as the policy sees it; the driver keeps the full timing.
#[derive(Clone, Copy, Debug, Default)]
pub struct OutputMode {
    pub width: u32,
    pub height: u32,
    /// Millihertz. In a requested mode 0 means the fastest at that size.
    pub refresh_mhz: u32,
    /// The monitor's own preferred timing; not part of the mode's identity.
    pub preferred: bool,
}

impl OutputMode {
    /// The last resort when nothing the monitor lists works.
    pub const SAFE: OutputMode = OutputMode::new(1024, 768, 60_000);

    pub const fn new(width: u32, height: u32, refresh_mhz: u32) -> Self {
        Self { width, height, refresh_mhz, preferred: false }
    }

    pub(super) const fn area(&self) -> u64 {
        self.width as u64 * self.height as u64
    }
}

impl PartialEq for OutputMode {
    fn eq(&self, o: &Self) -> bool {
        (self.width, self.height, self.refresh_mhz) == (o.width, o.height, o.refresh_mhz)
    }
}

impl Eq for OutputMode {}

impl From<&DisplayMode> for OutputMode {
    fn from(m: &DisplayMode) -> Self {
        Self { width: m.hactive, height: m.vactive, refresh_mhz: m.refresh_mhz(), preferred: m.preferred }
    }
}

/// One connected output and its monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputDescriptor {
    pub id: OutputId,
    pub connector: ConnectorKind,
    pub fingerprint: u64,
    pub manufacturer_id: [u8; 3],
    pub scdc_present: bool,
    pub name: [u8; 13],
    pub name_len: u8,
    /// The monitor's recommended HiDPI scale, `100..=400`.
    pub scale_pct: u16,
    /// The firmware's boot framebuffer scans out here.
    pub owns_gop_fb: bool,
    modes: [OutputMode; MAX_OUTPUT_MODES],
    mode_count: usize,
}

impl OutputDescriptor {
    /// A descriptor with no modes yet (`push_mode`).
    pub fn new(id: OutputId, connector: ConnectorKind, fingerprint: u64) -> Self {
        Self {
            id, connector, fingerprint, manufacturer_id: [0; 3], scdc_present: false,
            name: [0; 13], name_len: 0, scale_pct: 100, owns_gop_fb: false,
            modes: [OutputMode::default(); MAX_OUTPUT_MODES], mode_count: 0,
        }
    }

    /// Progressive RGB modes. The caller supplies a fallback identity for
    /// fixed panels without EDID bytes.
    pub fn from_edid(id: OutputId, connector: ConnectorKind, edid: &ParsedEdid, fingerprint: u64) -> Self {
        let mut d = Self::new(id, connector, if edid.edid_fingerprint == 0 { fingerprint } else { edid.edid_fingerprint });
        d.manufacturer_id = edid.manufacturer_id();
        d.scdc_present = edid.hdmi_scdc_present;
        d.name = edid.name;
        d.name_len = edid.display_name().len() as u8;
        d.scale_pct = edid.recommended_scale_pct();
        let mut order = [0usize; MAX_EDID_MODES];
        let mut n = 0;
        for (i, (m, info)) in edid.modes_with_info().enumerate() {
            if ModeFilter::default().allows(m, info) {
                order[n] = i;
                n += 1;
            }
        }
        if n > MAX_OUTPUT_MODES {
            order[..n].sort_unstable_by_key(|&i| {
                let m = &edid.modes[i];
                core::cmp::Reverse((m.same_timing(&edid.preferred_mode), edid.mode_info[i].priority(m)))
            });
        }
        for &i in &order[..n.min(MAX_OUTPUT_MODES)] {
            let m = &edid.modes[i];
            d.push_mode(OutputMode { preferred: m.same_timing(&edid.preferred_mode), ..OutputMode::from(m) });
        }
        d
    }

    /// Adds a mode once. A full list gives up its smallest, slowest non-preferred mode for
    /// a larger one.
    pub fn push_mode(&mut self, mode: OutputMode) {
        if mode.width == 0 || mode.height == 0 || mode.refresh_mhz == 0 {
            return;
        }
        if let Some(m) = self.modes[..self.mode_count].iter_mut().find(|m| **m == mode) {
            m.preferred |= mode.preferred;
            return;
        }
        if self.mode_count < MAX_OUTPUT_MODES {
            self.modes[self.mode_count] = mode;
            self.mode_count += 1;
            return;
        }
        let rank = |m: &OutputMode| (m.preferred, m.area(), m.refresh_mhz);
        if let Some(least) = self.modes.iter_mut().min_by_key(|m| rank(m)).filter(|m| rank(m) < rank(&mode)) {
            *least = mode;
        }
    }

    pub fn modes(&self) -> &[OutputMode] {
        &self.modes[..self.mode_count]
    }

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..usize::from(self.name_len.min(13))]).unwrap_or("")
    }

    /// The fastest mode at the preferred resolution, else the largest, fastest one (what
    /// Linux drives with no mode asked for).
    pub fn preferred_mode(&self) -> Option<OutputMode> {
        let native = self.modes().iter().find(|m| m.preferred).map(|m| (m.width, m.height));
        self.modes().iter().copied().max_by_key(|m| (Some((m.width, m.height)) == native, m.area(), m.refresh_mhz))
    }

    /// The listed mode `requested` names.
    pub fn find_mode(&self, requested: OutputMode) -> Option<OutputMode> {
        self.modes()
            .iter()
            .copied()
            .filter(|m| m.width == requested.width && m.height == requested.height && (requested.refresh_mhz == 0 || m.refresh_mhz == requested.refresh_mhz))
            .max_by_key(|m| m.refresh_mhz)
    }
}
