//! Which Relax domain is the desktop (the window manager). As the boot app the WM runs on the
//! resident unit's own static block; beside a resident app (a scope on its panel) it is a
//! launched domain with a block of its own. The host calls only the desktop may make (screen
//! encoding, O3 pre-warming, remote input, launching domains as their parent) check their
//! caller against this one registration.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};

/// The WM is the boot app.
pub const BOOT: u64 = 0;
/// `hwenc_bridge`'s owner number for a root thread of the boot WM (no domain block of its own).
pub const ROOT_OWNER: u64 = 1;
const NONE: u64 = u64::MAX;

static WM_DOMAIN_BASE: AtomicU64 = AtomicU64::new(NONE);

/// The registered desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    /// No WM runs (a scope alone).
    Unset,
    /// The WM is the boot app.
    Boot,
    /// The WM is the launched domain with this block.
    Launched(u64),
}

impl Desktop {
    /// Whether a thread in domain block `base` belongs to the WM. `boot_base` is the resident
    /// unit's own block, which the boot app's threads run in; a thread no domain was assigned
    /// to reports 0.
    pub fn is_caller(self, base: u64, boot_base: u64) -> bool {
        match self {
            Self::Unset => false,
            Self::Boot => base == 0 || base == boot_base,
            Self::Launched(wm) => base == wm,
        }
    }

    /// Whether `hwenc_bridge` owner number `owner` is the WM's.
    pub fn is_owner(self, owner: u64, boot_base: u64) -> bool {
        match self {
            Self::Unset => false,
            Self::Boot => owner == ROOT_OWNER || (owner != 0 && owner == boot_base),
            Self::Launched(wm) => owner == wm,
        }
    }
}

/// Registers the WM: [`BOOT`], or the Relax domain base of a launched WM.
pub fn register(base: u64) {
    WM_DOMAIN_BASE.store(base, Ordering::Release);
}

/// Withdraws the registration while `base` still holds it.
pub fn retire(base: u64) {
    let _ = WM_DOMAIN_BASE.compare_exchange(base, NONE, Ordering::AcqRel, Ordering::Acquire);
}

pub fn desktop() -> Desktop {
    match WM_DOMAIN_BASE.load(Ordering::Acquire) {
        NONE => Desktop::Unset,
        BOOT => Desktop::Boot,
        base => Desktop::Launched(base),
    }
}

/// The WM is the boot app.
pub fn is_boot() -> bool {
    desktop() == Desktop::Boot
}

/// The WM runs as a launched domain, beside the boot app.
pub fn launched() -> bool {
    matches!(desktop(), Desktop::Launched(_))
}

/// The launched WM's block.
pub fn launched_base() -> Option<u64> {
    match desktop() {
        Desktop::Launched(base) => Some(base),
        _ => None,
    }
}

pub fn is_caller(base: u64, boot_base: u64) -> bool {
    desktop().is_caller(base, boot_base)
}

pub fn is_owner(owner: u64, boot_base: u64) -> bool {
    desktop().is_owner(owner, boot_base)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIT: u64 = 0x4000_0000;
    const WM: u64 = 0x5000_0000;

    #[test]
    fn only_the_wm_calls_and_owns_as_the_desktop() {
        // A scope alone: nobody is the desktop.
        assert!(!Desktop::Unset.is_caller(0, UNIT) && !Desktop::Unset.is_caller(UNIT, UNIT));
        assert!(!Desktop::Unset.is_owner(ROOT_OWNER, UNIT) && !Desktop::Unset.is_owner(UNIT, UNIT));
        // The boot WM: its root threads and the unit's block, nothing else.
        assert!(Desktop::Boot.is_caller(0, UNIT) && Desktop::Boot.is_caller(UNIT, UNIT));
        assert!(!Desktop::Boot.is_caller(WM, UNIT));
        assert!(Desktop::Boot.is_owner(ROOT_OWNER, UNIT) && Desktop::Boot.is_owner(UNIT, UNIT));
        assert!(!Desktop::Boot.is_owner(0, 0) && !Desktop::Boot.is_owner(WM, UNIT));
        // A launched WM: its own block alone, never the boot app (the scope) or a root thread.
        let launched = Desktop::Launched(WM);
        assert!(launched.is_caller(WM, UNIT));
        assert!(!launched.is_caller(0, UNIT) && !launched.is_caller(UNIT, UNIT));
        assert!(launched.is_owner(WM, UNIT));
        assert!(!launched.is_owner(ROOT_OWNER, UNIT) && !launched.is_owner(UNIT, UNIT));
    }
}
