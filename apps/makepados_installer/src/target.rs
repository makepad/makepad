//! The installer's hardware targets (the switcher at the top of the window)
//! and what a USB stick is made for. Each target says what it installs from and how.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InstallerTarget {
    #[default]
    AppleSilicon,
    /// Bootable removable media made on this computer.
    UsbStick,
    X86Pc,
    RigolDho,
    VmImage,
    RaspberryPi5,
}

impl InstallerTarget {
    /// In the switcher's order.
    pub const ALL: [InstallerTarget; 6] =
        [Self::AppleSilicon, Self::UsbStick, Self::X86Pc, Self::RigolDho, Self::VmImage, Self::RaspberryPi5];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            InstallerTarget::AppleSilicon => "Apple Silicon Mac",
            InstallerTarget::UsbStick => "USB Stick",
            InstallerTarget::X86Pc => "x86-64 PC",
            InstallerTarget::RigolDho => "Rigol DHO",
            InstallerTarget::VmImage => "MakepadOS VM / USB Image",
            InstallerTarget::RaspberryPi5 => "Raspberry Pi 5",
        }
    }

    /// The header line under "Install MakepadOS" for targets other than this Mac.
    pub fn subtitle(self) -> &'static str {
        match self {
            InstallerTarget::AppleSilicon => "This Mac",
            InstallerTarget::UsbStick => "Make a bootable USB stick",
            InstallerTarget::X86Pc => "This PC, beside Windows or Linux",
            InstallerTarget::RigolDho => "Rigol DHO800 / DHO900 oscilloscope",
            InstallerTarget::VmImage => "MakepadOS VM / USB Image",
            InstallerTarget::RaspberryPi5 => "Raspberry Pi 5 SD card or tryboot kit",
        }
    }

    /// The signed release package this target installs from (`None`: this Mac's stage-1
    /// folder, or the stick's own choice of device).
    pub fn package_extension(self) -> Option<&'static str> {
        match self {
            InstallerTarget::AppleSilicon | InstallerTarget::UsbStick | InstallerTarget::VmImage | InstallerTarget::RaspberryPi5 => None,
            InstallerTarget::RigolDho => Some(dho900_pkg::pkg::EXTENSION),
            InstallerTarget::X86Pc => Some("mkp-x86"),
        }
    }
}

/// What a USB stick is made for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsbKind {
    #[default]
    X86Pc,
    RigolDho,
    RaspberryPi5,
}

impl UsbKind {
    pub const ALL: [UsbKind; 3] = [Self::X86Pc, Self::RigolDho, Self::RaspberryPi5];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|k| *k == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            UsbKind::X86Pc => "x86-64 PC",
            UsbKind::RigolDho => "Rigol DHO800/900",
            UsbKind::RaspberryPi5 => "Raspberry Pi 5 SD",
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
        assert_eq!(labels, ["Apple Silicon Mac", "USB Stick", "x86-64 PC", "Rigol DHO", "MakepadOS VM / USB Image", "Raspberry Pi 5"]);
        assert_eq!(InstallerTarget::RaspberryPi5.subtitle(), "Raspberry Pi 5 SD card or tryboot kit");
        assert_eq!(InstallerTarget::RaspberryPi5.package_extension(), None);
        assert_eq!(InstallerTarget::UsbStick.package_extension(), None, "a stick takes its device's own files");
        for (i, k) in UsbKind::ALL.into_iter().enumerate() {
            assert_eq!((k.index(), UsbKind::from_index(i)), (i, k));
        }
        assert_eq!(UsbKind::ALL.map(UsbKind::label), ["x86-64 PC", "Rigol DHO800/900", "Raspberry Pi 5 SD"]);
    }
}
