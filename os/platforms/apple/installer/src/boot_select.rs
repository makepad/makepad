//! Startup OS selection between the running macOS and the dedicated MakepadOS
//! boot stub: read which System volume starts by default, then switch once or
//! permanently through `bless`, optionally followed by a clean restart, all in
//! one administrator authorization. Startup Security policy is never touched.
#![forbid(unsafe_code)]
use crate::{
    apfs::valid_uuid,
    dedicated_stub::{booted_system, refused, stub_info},
    elevated::PrivilegedOpRequest,
    host::HostInfo,
    ExistingBlessedStub, Result,
};
use std::{ffi::OsString, path::{Path, PathBuf}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupOs {
    MacOs,
    MakepadOs,
}

impl StartupOs {
    pub fn label(self) -> &'static str {
        match self {
            Self::MacOs => "macOS",
            Self::MakepadOs => "MakepadOS",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupAction {
    /// Make the volume the default startup disk; no restart.
    SetDefault,
    /// Restart into the volume once; the default startup disk stays.
    RestartOnce,
    /// Make the volume the default startup disk and restart into it.
    RestartAsDefault,
}

impl StartupAction {
    const ALL: [Self; 3] = [Self::SetDefault, Self::RestartOnce, Self::RestartAsDefault];

    pub fn op(self) -> &'static str {
        match self {
            Self::SetDefault => "SetStartupDisk",
            Self::RestartOnce => "SetNextStartupDiskAndRestart",
            Self::RestartAsDefault => "SetStartupDiskAndRestart",
        }
    }
    pub fn next_only(self) -> bool {
        self == Self::RestartOnce
    }
    /// Apple's --nextonly option is for EFI startup disks.
    pub fn live_restriction(self) -> Option<&'static str> {
        (self.next_only() && cfg!(all(target_os = "macos", target_arch = "aarch64"))).then_some(
            "For one boot, shut down and hold the power button for startup options. Clear Next boot only to change the default and restart."
        )
    }
    pub fn restarts(self) -> bool {
        self != Self::SetDefault
    }
    pub(crate) fn from_op(op: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.op() == op)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupChoice {
    pub os: StartupOs,
    pub action: StartupAction,
}

/// A System volume `bless` can select.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupVolume {
    pub os: StartupOs,
    pub name: String,
    /// The System volume device, e.g. `disk3s1`.
    pub device: String,
    /// The volume group UUID: the identity a request names.
    pub group: String,
    /// What `bless --mount` receives.
    pub mount: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupDisks {
    pub macos: StartupVolume,
    pub makepados: Option<StartupVolume>,
    /// The stub's LocalPolicy carries the custom boot image (the Recovery step is done).
    pub makepados_ready: bool,
    /// The default startup device from `bless --getBoot`, without `/dev/`.
    pub default_device: Option<String>,
}

impl StartupDisks {
    /// The running macOS and at most one dedicated stub, from a host scan.
    /// `activated` is the stub whose custom boot policy was verified.
    pub fn inspect(h: &HostInfo, activated: Option<&ExistingBlessedStub>) -> Result<Self> {
        let sys = booted_system(h)?;
        let macos = StartupVolume {
            os: StartupOs::MacOs,
            name: sys.name.clone(),
            device: sys.device.clone(),
            group: h.boot_volume.group.clone(),
            mount: PathBuf::from("/"),
        };
        let mut stubs = h
            .containers
            .iter()
            .filter(|c| c.reference != h.boot_volume.container)
            .filter_map(|c| stub_info(c, &h.boot_volume).ok());
        let stub = stubs.next();
        if stubs.next().is_some() {
            return Err(refused("more than one MakepadOS boot stub"));
        }
        let makepados = stub.map(|s| StartupVolume {
            os: StartupOs::MakepadOs,
            name: s.system_name,
            device: s.system_device,
            group: s.stub_vg_uuid,
            mount: s.system_mount,
        });
        let makepados_ready = match (&makepados, activated) {
            (Some(m), Some(a)) => a.stub_vg_uuid.eq_ignore_ascii_case(&m.group) && a.system_device == m.device,
            _ => false,
        };
        let default_device = h.default_boot_device.as_deref().and_then(parse_get_boot).map(str::to_owned);
        Ok(Self { macos, makepados, makepados_ready, default_device })
    }

    pub fn volume(&self, os: StartupOs) -> Option<&StartupVolume> {
        match os {
            StartupOs::MacOs => Some(&self.macos),
            StartupOs::MakepadOs => self.makepados.as_ref(),
        }
    }

    /// Which OS starts by default, when `bless --getBoot` names one of the two.
    pub fn default_os(&self) -> Option<StartupOs> {
        let device = self.default_device.as_deref()?;
        [Some(&self.macos), self.makepados.as_ref()]
            .into_iter()
            .flatten()
            .find(|v| same_volume(device, &v.device))
            .map(|v| v.os)
    }

    /// The volume a choice selects, or why it cannot be selected.
    pub fn check(&self, choice: StartupChoice) -> Result<&StartupVolume> {
        if self.makepados.is_none() {
            return Err(refused("no MakepadOS boot stub on this Mac"));
        }
        if choice.os == StartupOs::MakepadOs && !self.makepados_ready {
            return Err(refused("MakepadOS is not activated yet: finish the Recovery step first"));
        }
        self.volume(choice.os).ok_or_else(|| refused("no MakepadOS boot stub on this Mac"))
    }

    /// The exact root commands one authorization runs. The password reaches
    /// `bless` on stdin, never in argv.
    pub fn command_preview(&self, choice: StartupChoice, admin: &str) -> Result<String> {
        let v = self.check(choice)?;
        let mut args = bless_args(&v.mount, choice.action.next_only(), admin);
        args.push("--stdinpass".into());
        let bless = args.iter().map(|a| quoted(&a.to_string_lossy())).collect::<Vec<_>>().join(" ");
        let mut lines = vec![format!("/usr/sbin/bless {bless}")];
        if choice.action.restarts() {
            lines.push(RESTART.join(" "));
        }
        Ok(lines.join("\n"))
    }

    /// What the switch does, in one line.
    pub fn summary(&self, choice: StartupChoice) -> Result<String> {
        let v = self.check(choice)?;
        Ok(match choice.action {
            StartupAction::SetDefault => format!("{} is now the startup disk", v.name),
            StartupAction::RestartOnce => {
                let back = self.default_os().map_or("the default startup disk", StartupOs::label);
                format!("Restarting into {} once; the next restart returns to {back}", v.name)
            }
            StartupAction::RestartAsDefault => format!("{} is now the startup disk; restarting", v.name),
        })
    }

    /// The reviewed request: the stub's name pins the inventory, the target
    /// group names the System volume to bless.
    pub fn request(&self, host: &HostInfo, choice: StartupChoice) -> Result<PrivilegedOpRequest> {
        let v = self.check(choice)?;
        let stub = self.makepados.as_ref().ok_or_else(|| refused("no MakepadOS boot stub on this Mac"))?;
        PrivilegedOpRequest::new(host, choice.action.op(), &stub.name, &v.group)
    }
}

const RESTART: [&str; 3] = ["/sbin/shutdown", "-r", "now"];

/// The device `bless --getBoot` printed, without `/dev/`.
pub fn parse_get_boot(text: &str) -> Option<&str> {
    let device = text.trim().strip_prefix("/dev/")?;
    let mut parts = device.strip_prefix("disk")?.split('s');
    parts.all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(device)
}

/// The device is the System volume itself or its sealed snapshot.
fn same_volume(device: &str, system: &str) -> bool {
    device == system
        || device
            .strip_prefix(system)
            .and_then(|s| s.strip_prefix('s'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn quoted(arg: &str) -> String {
    if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)) {
        arg.into()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// `bless` arguments for Machine Owner authorization; the caller adds how the
/// password arrives.
pub(crate) fn bless_args(mount: &Path, next_only: bool, admin: &str) -> Vec<OsString> {
    let mut args = vec!["--mount".into(), mount.as_os_str().to_owned(), "--setBoot".into()];
    if next_only {
        args.push("--nextonly".into());
    }
    args.extend(["--verbose", "--user", admin].map(OsString::from));
    args
}

/// Pure check of a startup request against a fresh scan; runs before and
/// after authorization.
pub(crate) fn validate_op(req: &PrivilegedOpRequest, h: &HostInfo) -> Result<()> {
    if !h.simulated {
        if let Some(reason) = StartupAction::from_op(&req.op).and_then(StartupAction::live_restriction) {
            return Err(refused(reason));
        }
    }
    let disks = StartupDisks::inspect(h, None)?;
    let stub = disks
        .makepados
        .as_ref()
        .filter(|s| s.name == req.volume_name)
        .ok_or_else(|| refused("reviewed MakepadOS boot stub changed"))?;
    let target = &req.target_uuid_or_group;
    if !valid_uuid(target)
        || !(target.eq_ignore_ascii_case(&h.boot_volume.group) || target.eq_ignore_ascii_case(&stub.group))
    {
        return Err(refused("startup target must be the running macOS or the MakepadOS boot stub"));
    }
    Ok(())
}

/// Switches the startup disk on this Mac after one administrator prompt; the
/// owner password lets `bless` update the Machine Owner boot selection.
pub fn set_startup_os(
    host: &HostInfo,
    reviewed: &StartupDisks,
    choice: StartupChoice,
    password: Option<&mut [u8]>,
) -> Result<String> {
    if host.simulated {
        return Err(refused("switch the simulated disk that owns the stub"));
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(reason) = choice.action.live_restriction() {
            return Err(refused(reason));
        }
        let Some(password) = password.filter(|p| !p.is_empty()) else {
            return Err(refused("enter the Mac password: bless needs it for the startup disk"));
        };
        let password = crate::elevated::OwnerPassword::new(Some(password));
        let fresh = crate::host::inspect_host(false)?;
        let now = StartupDisks::inspect(&fresh, crate::inspect_blessed_dedicated_stub(&fresh).as_ref())?;
        if (&now.macos, &now.makepados, now.makepados_ready)
            != (&reviewed.macos, &reviewed.makepados, reviewed.makepados_ready)
        {
            return Err(refused("startup disks changed since review"));
        }
        let summary = now.summary(choice)?;
        let req = now.request(&fresh, choice)?;
        let group = crate::elevated::invoke_owner(&req, password)?;
        if !group.eq_ignore_ascii_case(&req.target_uuid_or_group) {
            return Err(refused("unexpected startup disk result"));
        }
        Ok(summary)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (reviewed, choice, crate::elevated::OwnerPassword::new(password));
        Err(refused("live startup disk changes require macOS"))
    }
}

#[cfg(target_os = "macos")]
pub(crate) use darwin::{execute_live, restart};

#[cfg(target_os = "macos")]
mod darwin {
    use super::*;
    use crate::{elevated::bless_stub_as_startup_disk, host::{disk_info, inspect_host}};
    use std::process::Command;

    /// Root side: re-check the request, bless, and verify a permanent switch.
    pub(crate) fn execute_live(req: &PrivilegedOpRequest, admin: &str) -> Result<String> {
        let action = StartupAction::from_op(&req.op).ok_or_else(|| refused("unknown startup operation"))?;
        let h = inspect_host(false)?;
        validate_op(req, &h)?;
        let disks = StartupDisks::inspect(&h, crate::inspect_blessed_dedicated_stub(&h).as_ref())?;
        let os = if req.target_uuid_or_group.eq_ignore_ascii_case(&h.boot_volume.group) {
            StartupOs::MacOs
        } else {
            StartupOs::MakepadOs
        };
        let v = disks.check(StartupChoice { os, action })?;
        if os == StartupOs::MakepadOs {
            let info = disk_info(&v.device)?;
            if Path::new(&info.mount_point) != v.mount || !info.group.eq_ignore_ascii_case(&v.group) {
                return Err(refused("MakepadOS System mount changed"));
            }
        }
        bless_stub_as_startup_disk(&v.mount, admin, action.next_only())?;
        if !action.next_only() {
            let now = inspect_host(false)?;
            let current = now.default_boot_device.as_deref().and_then(parse_get_boot);
            if !current.is_some_and(|d| same_volume(d, &v.device)) {
                return Err(refused("startup disk verification failed"));
            }
        }
        Ok(v.group.clone())
    }

    /// A clean restart: launchd stops every process and the volumes unmount.
    pub(crate) fn restart() -> Result<()> {
        let [tool, args @ ..] = RESTART;
        if Command::new(tool).args(args).env_clear().status()?.success() {
            Ok(())
        } else {
            Err(refused("the startup disk is set, but the restart failed: restart from the Apple menu"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::DedicatedDisk;

    fn installed() -> DedicatedDisk {
        let mut disk = DedicatedDisk::new().unwrap();
        let req = crate::dedicated_stub::tests::request(&disk, 0);
        let plan = crate::plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &req).unwrap();
        disk.install(&plan, &crate::CancelFlag::default(), |_| {}).unwrap();
        disk
    }

    #[test]
    fn get_boot_parser_accepts_devices_and_matches_snapshots() {
        assert_eq!(parse_get_boot("/dev/disk3s1\n"), Some("disk3s1"));
        assert_eq!(parse_get_boot("  /dev/disk4s1s1 "), Some("disk4s1s1"));
        for bad in ["", "disk3s1", "/dev/disk", "/dev/disk3s", "/dev/disks1", "/dev/disk3s1;rm", "/dev/rdisk3s1"] {
            assert_eq!(parse_get_boot(bad), None, "{bad:?}");
        }
        assert!(same_volume("disk3s1", "disk3s1") && same_volume("disk3s1s1", "disk3s1"));
        assert!(!same_volume("disk3s11", "disk3s1") && !same_volume("disk3s1s", "disk3s1"));
    }

    #[test]
    fn one_time_boot_never_falls_through_to_an_apple_silicon_default_change() {
        assert_eq!(StartupAction::RestartOnce.live_restriction().is_some(),
            cfg!(all(target_os = "macos", target_arch = "aarch64")));
        assert!(StartupAction::SetDefault.live_restriction().is_none());
        assert!(StartupAction::RestartAsDefault.live_restriction().is_none());
    }

    #[test]
    fn bless_preview_is_one_prompt_with_nextonly_only_for_restart_once() {
        let mut disk = installed();
        disk.blessed_coih = true;
        let disks = disk.startup_disks().unwrap();
        let mount = format!("/Volumes/{}", crate::DEFAULT_STUB_NAME);
        let once = StartupChoice { os: StartupOs::MakepadOs, action: StartupAction::RestartOnce };
        assert_eq!(
            disks.command_preview(once, "alice").unwrap(),
            format!("/usr/sbin/bless --mount {mount} --setBoot --nextonly --verbose --user alice --stdinpass\n/sbin/shutdown -r now")
        );
        let keep = StartupChoice { action: StartupAction::RestartAsDefault, ..once };
        assert_eq!(
            disks.command_preview(keep, "alice").unwrap(),
            format!("/usr/sbin/bless --mount {mount} --setBoot --verbose --user alice --stdinpass\n/sbin/shutdown -r now")
        );
        let set = StartupChoice { os: StartupOs::MacOs, action: StartupAction::SetDefault };
        assert_eq!(
            disks.command_preview(set, "o'neil").unwrap(),
            "/usr/sbin/bless --mount / --setBoot --verbose --user 'o'\\''neil' --stdinpass"
        );
        for action in StartupAction::ALL {
            assert_eq!(StartupAction::from_op(action.op()), Some(action));
        }
        assert_eq!(StartupAction::from_op("SetNextStartupDisk"), None);
    }

    #[test]
    fn startup_requests_validate_only_the_stub_or_running_macos() {
        let mut disk = installed();
        let disks = disk.startup_disks().unwrap();
        assert_eq!(disks.default_os(), Some(StartupOs::MakepadOs));
        assert!(!disks.makepados_ready);
        let to_makepad = StartupChoice { os: StartupOs::MakepadOs, action: StartupAction::RestartOnce };
        assert!(disks.check(to_makepad).unwrap_err().to_string().contains("Recovery step"));
        let to_mac = StartupChoice { os: StartupOs::MacOs, action: StartupAction::RestartAsDefault };
        let req = disks.request(&disk.host, to_mac).unwrap();
        let req = PrivilegedOpRequest::from_json(req.to_json().as_bytes()).unwrap();
        crate::elevated::validate(&req, &disk.host).unwrap();
        disk.blessed_coih = true;
        let disks = disk.startup_disks().unwrap();
        let stub = disks.request(&disk.host, to_makepad).unwrap();
        crate::elevated::validate(&stub, &disk.host).unwrap();
        for (name, target) in [
            (req.volume_name.as_str(), crate::sim::TARGET_GROUP),
            ("Macintosh HD", req.target_uuid_or_group.as_str()),
            ("MakepadOS-Other", req.target_uuid_or_group.as_str()),
            (req.volume_name.as_str(), ""),
        ] {
            let mut bad = req.clone();
            bad.volume_name = name.into();
            bad.target_uuid_or_group = target.into();
            assert!(crate::elevated::validate(&bad, &disk.host).is_err(), "{name} {target}");
        }
        let mut digest = req.clone();
        digest.review_digest = Some("a".repeat(64));
        assert!(crate::elevated::validate(&digest, &disk.host).is_err());
        let plain = DedicatedDisk::new().unwrap();
        let none = StartupDisks::inspect(&plain.host, None).unwrap();
        assert!(none.makepados.is_none() && none.default_os() == Some(StartupOs::MacOs));
        assert!(none.check(to_mac).is_err());
    }

    #[test]
    fn simulated_switch_moves_default_only_when_permanent() {
        let mut disk = installed();
        disk.blessed_coih = true;
        let stub_dev = format!("/dev/{}", disk.startup_disks().unwrap().makepados.unwrap().device);
        let mac = StartupChoice { os: StartupOs::MacOs, action: StartupAction::SetDefault };
        assert_eq!(disk.set_startup(mac, "alice").unwrap(), "Simulation: Macintosh HD is now the startup disk");
        assert_eq!(disk.host.default_boot_device.as_deref(), Some("/dev/disk3s1"));
        let once = StartupChoice { os: StartupOs::MakepadOs, action: StartupAction::RestartOnce };
        let text = disk.set_startup(once, "alice").unwrap();
        assert!(text.contains("once") && text.contains("returns to macOS"), "{text}");
        assert_eq!(disk.host.default_boot_device.as_deref(), Some("/dev/disk3s1"));
        let keep = StartupChoice { action: StartupAction::RestartAsDefault, ..once };
        disk.set_startup(keep, "alice").unwrap();
        assert_eq!(disk.host.default_boot_device.as_deref(), Some(stub_dev.as_str()));
        let ops = &disk.operations[disk.operations.len() - 5..];
        assert!(ops[0].starts_with("bless --mount / --setBoot --verbose"));
        assert!(ops[1].contains("--setBoot --nextonly") && ops[2] == "shutdown -r now");
        assert!(!ops[3].contains("--nextonly") && ops[4] == "shutdown -r now");
        assert!(set_startup_os(&disk.host, &disk.startup_disks().unwrap(), mac, None).is_err());
    }
}
