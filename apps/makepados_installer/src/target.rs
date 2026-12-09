//! The installer's hardware targets (the switcher at the top of the window)
//! and the Rigol sub-modes. Each target says what it installs from and how.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InstallerTarget {
    #[default]
    AppleSilicon,
    RigolDho,
    X86Nvidia,
}

impl InstallerTarget {
    /// In the switcher's order.
    pub const ALL: [InstallerTarget; 3] = [InstallerTarget::AppleSilicon, InstallerTarget::RigolDho, InstallerTarget::X86Nvidia];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            InstallerTarget::AppleSilicon => "Apple Silicon Mac",
            InstallerTarget::RigolDho => "Rigol DHO800/900",
            InstallerTarget::X86Nvidia => "x86-64 / NVIDIA",
        }
    }

    /// The header line under "Install MakepadOS" for targets other than this Mac.
    pub fn subtitle(self) -> &'static str {
        match self {
            InstallerTarget::AppleSilicon => "This Mac",
            InstallerTarget::RigolDho => "Rigol DHO800 / DHO900 oscilloscope · signed .mkp-dho900 package · stock firmware kept",
            InstallerTarget::X86Nvidia => "x86-64 PC with an NVIDIA GPU · UEFI USB stick or ESP · signed .mkp-* bundle",
        }
    }

    /// The signed release package this target installs from (`None`: this Mac's stage-1 folder).
    pub fn package_extension(self) -> Option<&'static str> {
        match self {
            InstallerTarget::AppleSilicon => None,
            InstallerTarget::RigolDho => Some(dho900_pkg::pkg::EXTENSION),
            InstallerTarget::X86Nvidia => Some("mkp-x86"),
        }
    }
}

/// The Rigol panel's three ways in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RigolMode {
    #[default]
    UsbStick,
    Ethernet,
    LiveHotReload,
}

impl RigolMode {
    pub const ALL: [RigolMode; 3] = [RigolMode::UsbStick, RigolMode::Ethernet, RigolMode::LiveHotReload];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            RigolMode::UsbStick => "USB Stick",
            RigolMode::Ethernet => "Ethernet Install",
            RigolMode::LiveHotReload => "Live Hot-Reload & AI",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_and_modes_round_trip_their_switcher_index() {
        for (i, t) in InstallerTarget::ALL.into_iter().enumerate() {
            assert_eq!(t.index(), i);
            assert_eq!(InstallerTarget::from_index(i), t);
        }
        assert_eq!(InstallerTarget::from_index(9), InstallerTarget::AppleSilicon, "out of range falls back to this Mac");
        assert_eq!(InstallerTarget::RigolDho.package_extension(), Some("mkp-dho900"));
        assert_eq!(InstallerTarget::AppleSilicon.package_extension(), None);
        let labels: Vec<_> = InstallerTarget::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(labels, ["Apple Silicon Mac", "Rigol DHO800/900", "x86-64 / NVIDIA"]);
        for (i, m) in RigolMode::ALL.into_iter().enumerate() {
            assert_eq!((m.index(), RigolMode::from_index(i)), (i, m));
        }
        assert_eq!(RigolMode::ALL.map(RigolMode::label), ["USB Stick", "Ethernet Install", "Live Hot-Reload & AI"]);
    }
}
