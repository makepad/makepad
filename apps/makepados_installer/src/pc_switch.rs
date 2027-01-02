//! Chooses what a PC with an in-place MakepadOS starts next, without a keyboard or a screen:
//! one restart into MakepadOS, back to the default, or into the firmware setup.
//!
//! The choice is always for one boot. UEFI takes it from `BootNext` (`bootsequence` in Windows'
//! `{fwbootmgr}`) and GRUB from `next_entry`, and each clears it as it uses it; MakepadOS stays
//! last in the boot order. So a plain reboot, a power cut or a watchdog reset inside MakepadOS
//! comes back to Windows or Linux: its kernel resets the machine and writes no boot variable.
//! Each switch puts that order right where it is not so, and leaves only one choice pending.
//!
//! GRUB keeps that promise only where it can write its environment block at boot. On Btrfs, ZFS,
//! LVM or RAID it cannot, and `next_entry` would start MakepadOS for ever, so the GRUB switcher
//! is refused there and the UEFI one, which works beside any GRUB, is named instead.

#![forbid(unsafe_code)]

use crate::pc_dualboot::{dev_name, efi_num, windows_script, PcHost, Preflight, LABEL};
use crate::uefi_boot::{BootEntry, FirmwareBoot};
use crate::usb_stick::sh_quote;
use std::path::Path;

/// A file of our own in `/etc/grub.d`: `40_custom` is the person's. It sorts behind every OS
/// entry, so a numbered `GRUB_DEFAULT` still means the same entry.
pub const GRUB_SCRIPT: &str = "/etc/grub.d/41_makepados";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Switcher {
    #[default]
    Uefi,
    Grub,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SwitchTo {
    #[default]
    MakepadOs,
    /// Forget a one-time choice: the boot order decides again.
    Default,
    Firmware,
}

/// A Linux PC's GRUB, as found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grub {
    /// `grub`, or `grub2` where the distribution renamed it: the prefix of its folder and tools.
    pub name: &'static str,
    /// The ESP's file system UUID (`1A2B-3C4D`).
    pub esp_uuid: String,
    /// GRUB can clear `next_entry` as it boots.
    pub one_shot: bool,
    /// `GRUB_SCRIPT` is there.
    pub entry: bool,
}

fn fat_uuid(s: &str) -> bool {
    s.len() == 9 && s.bytes().enumerate().all(|(i, b)| if i == 4 { b == b'-' } else { b.is_ascii_hexdigit() })
}

/// Whether GRUB writes files on this file system at boot: a plain partition, no volume manager.
pub fn grub_writes(fstype: &str, source: &str) -> bool {
    matches!(fstype, "ext2" | "ext3" | "ext4" | "xfs" | "vfat") && source.strip_prefix("/dev/").is_some_and(|n| dev_name(n) && !n.starts_with("md") && !n.starts_with("dm"))
}

pub fn probe_grub(esp_mount: &str) -> Option<Grub> {
    let run = |args: &[&str]| crate::uefi_boot::run(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).ok();
    if !Path::new("/etc/grub.d").is_dir() {
        return None;
    }
    let name = ["grub", "grub2"].into_iter().find(|n| Path::new(&format!("/boot/{n}/grub.cfg")).exists())?;
    let esp_uuid = run(&["findmnt", "-rno", "UUID", "--mountpoint", esp_mount])?.trim().to_string();
    let env = run(&["findmnt", "-rno", "FSTYPE,SOURCE", "--target", &format!("/boot/{name}")]).unwrap_or_default();
    let (fstype, source) = env.trim().split_once(' ').unwrap_or_default();
    fat_uuid(&esp_uuid).then(|| Grub { name, esp_uuid, one_shot: grub_writes(fstype, source), entry: Path::new(GRUB_SCRIPT).exists() })
}

/// The preflight's GRUB, if it can start MakepadOS once.
pub fn usable_grub(pre: &Preflight) -> Result<&Grub, String> {
    if pre.host == PcHost::Windows {
        return Err("--switcher grub is for a Linux PC; Windows uses --switcher uefi.".into());
    }
    let grub = pre.grub.as_ref().ok_or("No GRUB found (/etc/grub.d and /boot/grub/grub.cfg): use --switcher uefi.")?;
    if !grub.one_shot {
        return Err(format!("GRUB cannot write /boot/{}/grubenv at boot (Btrfs, ZFS, LVM or RAID), so a one-time start of MakepadOS would repeat for ever: use --switcher uefi.", grub.name));
    }
    if !fat_uuid(&grub.esp_uuid) {
        return Err(format!("unexpected EFI System Partition UUID {:?}", grub.esp_uuid));
    }
    Ok(grub)
}

/// Shell lines that make GRUB's entry for MakepadOS's loader and rebuild its menu.
pub fn grub_install(g: &Grub) -> Vec<String> {
    let cfg = format!("/boot/{}/grub.cfg", g.name);
    vec![
        format!("cat > {GRUB_SCRIPT} <<'MKPEOF'"),
        "#!/bin/sh".into(),
        "exec tail -n +3 $0".into(),
        format!("menuentry \"{LABEL}\" {{"),
        "\tinsmod part_gpt".into(),
        "\tinsmod fat".into(),
        "\tinsmod chain".into(),
        format!("\tsearch --fs-uuid --no-floppy --set=root {}", g.esp_uuid),
        "\tchainloader /EFI/makepados/BOOTX64.EFI".into(),
        "}".into(),
        "MKPEOF".into(),
        format!("chmod 755 {GRUB_SCRIPT}"),
        format!("{}-mkconfig -o {cfg}", g.name),
        format!("grep -q 'menuentry \"{LABEL}\"' {cfg} || {{ echo 'GRUB did not take the {LABEL} entry' >&2; exit 1; }}"),
    ]
}

/// Shell lines that take the entry, and a pending start of it, away again.
pub fn grub_uninstall(g: &Grub) -> Vec<String> {
    vec![grub_forget(g), format!("rm -f -- {GRUB_SCRIPT}"), format!("{n}-mkconfig -o /boot/{n}/grub.cfg", n = g.name)]
}

/// Takes back a pending start of MakepadOS, and no other choice. No environment block means no
/// choice; one that does not read is an error.
pub fn grub_forget(g: &Grub) -> String {
    format!(
        "if [ -e /boot/{n}/grubenv ]; then env=$({n}-editenv /boot/{n}/grubenv list) || {{ echo 'the pending choice in /boot/{n}/grubenv cannot be read' >&2; exit 1; }}; \
         if printf '%s\\n' \"$env\" | grep -qx 'next_entry={LABEL}'; then {n}-editenv /boot/{n}/grubenv unset next_entry; fi; fi",
        n = g.name
    )
}

/// Shell functions that read the firmware's entries as they are when they run: they may have changed
/// while the administrator prompt waited. `starts_ours` is true for an entry of `read_boot`'s listing
/// whose whole path is MakepadOS's loader, whatever it is called. `check_next` takes the choice that
/// the check found, as `seen_next` writes it, and stops at any other that does not start MakepadOS:
/// a number alone may have gone to another system since. `forget_next` takes back a pending start of
/// MakepadOS and leaves any other choice alone; given the choice found, it takes that back too, or
/// stops. `start_once` starts an entry next, if it is still ours and active and no other choice was made.
pub const LINUX_BOOT: &str = r#"read_boot() {
  fw=$(efibootmgr -v) || { echo 'efibootmgr cannot read the firmware boot entries' >&2; exit 1; }
  next=$(printf '%s\n' "$fw" | awk '$1 == "BootNext:" { print toupper($2) }')
}
starts_ours() {
  printf '%s\n' "$fw" | awk -v id="Boot$1" '
    { t = index($0, "\t") }
    t && toupper(substr($0, 1, 8)) == toupper(id) && tolower(substr($0, t + 1)) ~ /(\/file\(\\efi\\makepados\\bootx64\.efi\)|(^|\/)\\efi\\makepados\\bootx64\.efi)[ \t]*$/ { ours = 1 }
    END { exit !ours }'
}
entry() {
  printf '%s\n' "$fw" | LC_ALL=C awk -v id="Boot$1" '
    function trim(s) { gsub(/^[ \t\r]+|[ \t\r]+$/, "", s); return s }
    toupper(substr($0, 1, 8)) == toupper(id) {
      s = substr($0, 9); sub(/^\*/, "", s); t = index(s, "\t")
      print trim(t ? substr(s, 1, t - 1) : s) "\t" trim(t ? substr(s, t + 1) : "")
    }'
}
check_next() {
  read_boot
  if [ -z "$next" ] || starts_ours "$next"; then return 0; fi
  if [ "$next" = "$1" ] && [ "$(entry "$next")" = "$2" ]; then return 0; fi
  echo "Boot$next was chosen for the next start since the check, or starts something else now, and stays: run the check again" >&2; exit 1
}
forget_next() {
  if [ $# -ne 0 ]; then check_next "$@"; else read_boot; starts_ours "$next" || return 0; fi
  if [ -n "$next" ]; then efibootmgr -q --delete-bootnext; fi
}
start_once() {
  check_next "$2" "$3"
  starts_ours "$1" || { echo "Boot$1 no longer starts MakepadOS: run the check again" >&2; exit 1; }
  printf '%s\n' "$fw" | grep -qi "^Boot$1\*" || { echo "Boot$1 (MakepadOS) is inactive: activate it in the firmware setup first" >&2; exit 1; }
  efibootmgr -q --bootnext "$1"
}"#;

/// The one-time choice that the check found, for `check_next`: its number and what `entry` prints
/// for it, which is its name, a tab and its path, each exact but for blanks around it.
fn seen_next(boot: &FirmwareBoot) -> String {
    let Some(id) = &boot.next else { return "none ''".into() };
    let entry = boot.entries.iter().find(|e| e.id == *id).map(|e| format!("{}\t{}", e.label, e.path)).unwrap_or_default();
    format!("{id} {}", sh_quote(&entry))
}

/// Takes back the firmware's one-time choice that the check found. Pending beside GRUB's, each would
/// start something of its own.
pub fn forget_next(boot: &FirmwareBoot) -> String {
    format!("forget_next {}", seen_next(boot))
}

/// Starts entry `id`, which is MakepadOS's, on the next restart only.
pub fn start_once(id: &str, boot: &FirmwareBoot) -> Result<String, String> {
    Ok(format!("start_once {} {}", efi_num(id)?, seen_next(boot)))
}

pub fn grub_once(g: &Grub) -> String {
    format!("{}-reboot {LABEL}", g.name)
}

/// Any entry for MakepadOS, whoever made it: this installer, a USB stick, an older install.
fn is_makepados(e: &BootEntry) -> bool {
    e.label.contains(LABEL) || e.path.to_ascii_lowercase().contains(r"\efi\makepados\")
}

/// The boot order with every MakepadOS entry, and `ours` among them, behind everything else. What
/// starts by default is the first active entry, so there must be one that is not MakepadOS.
pub fn host_first(boot: &FirmwareBoot, ours: &[&str]) -> Result<Vec<String>, String> {
    let entry = |id: &String| boot.entries.iter().find(|e| e.id == *id);
    let (mut out, last): (Vec<String>, Vec<String>) = boot.order.iter().cloned().partition(|o| !ours.contains(&o.as_str()) && !entry(o).is_some_and(is_makepados));
    if !out.iter().any(|o| entry(o).is_some_and(|e| e.active)) {
        return Err("The firmware's boot order names no other system that is active: MakepadOS would start on every restart. Put this PC's own boot entry back first, and activate it (efibootmgr --bootorder, --active).".into());
    }
    out.extend(last);
    out.extend(ours.iter().filter(|id| !boot.order.iter().any(|o| o == *id)).map(|id| id.to_string()));
    Ok(out)
}

/// The line that sets `order`, when the firmware has another one now.
pub fn bootorder_line(now: &[String], order: &[String]) -> Result<Option<String>, String> {
    for id in order {
        efi_num(id)?;
    }
    Ok((now != order).then(|| format!("efibootmgr -q --bootorder {}", order.join(","))))
}

/// Shell lines after which a restart starts this PC's own system, whatever was chosen before: an
/// install runs them, behind `LINUX_BOOT`, before it replaces anything that MakepadOS starts from.
pub fn linux_host_next(pre: &Preflight, boot: &FirmwareBoot) -> Result<Vec<String>, String> {
    let ours: Vec<&str> = pre.installed().iter().map(|e| e.id.as_str()).collect();
    let mut lines: Vec<String> = bootorder_line(&boot.order, &host_first(boot, &ours)?)?.into_iter().collect();
    lines.push("forget_next".into());
    lines.extend(pre.grub.as_ref().filter(|g| g.entry).map(grub_forget));
    Ok(lines)
}

/// PowerShell: `$id` is the firmware entry whose path is MakepadOS's loader.
const WINDOWS_FIND: &str = "\x20 $id = @(OurEntries)[0]\n\
\x20 if (-not $id) { throw 'no boot entry starts \\EFI\\makepados\\BOOTX64.EFI: install MakepadOS first' }\n";

/// PowerShell: `$id`, and any other entry for the same loader, goes behind everything in the
/// firmware's boot order; `$id` may be none yet. Windows Boot Manager must be before them, and
/// first if MakepadOS by another name was. `bcdedit` does not say whether the firmware has an entry
/// switched off.
pub const WINDOWS_HOST_FIRST: &str = "\x20 $ours = @(@(OurEntries) + $id | Where-Object { $_ } | Select-Object -Unique)\n\
\x20 foreach ($o in $ours) {\n\
\x20   bcdedit /set '{fwbootmgr}' displayorder $o /addlast | Out-Null\n\
\x20   if ($LASTEXITCODE -ne 0) { throw 'bcdedit /set displayorder failed' }\n\
\x20 }\n\
\x20 $order = @(FwList 'displayorder')\n\
\x20 if ($order -notcontains '{bootmgr}' -or (Named $order[0])) { bcdedit /set '{fwbootmgr}' displayorder '{bootmgr}' /addfirst | Out-Null }\n\
\x20 $order = @(FwList 'displayorder')\n\
\x20 $first = @($order | Where-Object { $_ -eq '{bootmgr}' -or $ours -contains $_ })[0]\n\
\x20 if (($id -and $order -notcontains $id) -or $first -ne '{bootmgr}' -or (Named $order[0])) { throw \"MakepadOS is not behind Windows in the boot order: $($order -join ' ')\" }\n";

/// PowerShell: takes back a pending start of MakepadOS's own loader, and no other choice: not one that
/// only has MakepadOS in its description or in a longer path.
pub const WINDOWS_FORGET: &str = "\x20 if (@(FwList 'bootsequence' | Where-Object { Ours $_ }).Count) {\n\
\x20   bcdedit /deletevalue '{fwbootmgr}' bootsequence | Out-Null\n\
\x20   if ($LASTEXITCODE -ne 0 -or @(FwList 'bootsequence').Count) { throw 'the pending start of MakepadOS cannot be taken back' }\n\
\x20 }\n";

/// PowerShell: `$id`, and nothing else, starts next.
pub const WINDOWS_ONCE: &str = "\x20 bcdedit /set '{fwbootmgr}' bootsequence $id | Out-Null\n\
\x20 if ($LASTEXITCODE -ne 0 -or (@(FwList 'bootsequence') -join ' ') -ne $id) { throw 'bcdedit /set bootsequence failed' }\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchPlan {
    pub host: PcHost,
    pub to: SwitchTo,
    pub switcher: Switcher,
    pub reboot: bool,
    pub script: String,
    pub steps: Vec<String>,
}

impl SwitchPlan {
    pub fn new(pre: &Preflight, to: SwitchTo, switcher: Switcher, reboot: bool, report: &str) -> Result<Self, String> {
        if !pre.uefi {
            return Err("Legacy BIOS boot mode: this PC has no UEFI boot entries to choose from.".into());
        }
        if to == SwitchTo::Firmware && !reboot {
            return Err("--to firmware needs --reboot: the firmware setup opens on the restart it asks for.".into());
        }
        let grub = if switcher == Switcher::Grub { Some(usable_grub(pre)?) } else { None };
        let mut steps = vec![];
        let script = match pre.host {
            PcHost::Windows => {
                let mut s = String::new();
                match to {
                    SwitchTo::MakepadOs => {
                        s = [WINDOWS_FIND, WINDOWS_HOST_FIRST, WINDOWS_ONCE].concat();
                        steps.push(r"Find the one firmware entry whose path is \EFI\makepados\BOOTX64.EFI (never {bootmgr} or {fwbootmgr})".into());
                        steps.push("bcdedit /set {fwbootmgr} displayorder {guid} /addlast: Windows stays the default".into());
                        steps.push("bcdedit /set {fwbootmgr} bootsequence {guid}: MakepadOS starts once".into());
                    }
                    SwitchTo::Default => {
                        s += "\x20 $id = 'the default'\n\
                              \x20 if (@(FwList 'bootsequence').Count) {\n\
                              \x20   bcdedit /deletevalue '{fwbootmgr}' bootsequence | Out-Null\n\
                              \x20   if ($LASTEXITCODE -ne 0 -or @(FwList 'bootsequence').Count) { throw 'bcdedit /deletevalue bootsequence failed' }\n\
                              \x20 }\n";
                        steps.push("bcdedit /deletevalue {fwbootmgr} bootsequence: the boot order decides again".into());
                    }
                    SwitchTo::Firmware => s += "\x20 $id = 'the firmware setup'\n",
                }
                if reboot {
                    let line = if to == SwitchTo::Firmware { "shutdown /r /fw /t 2" } else { "shutdown /r /t 2" };
                    // Windows can refuse the first /fw request after a boot and take the second.
                    s += &format!("\x20 {line}\n\x20 if ($LASTEXITCODE -ne 0) {{ {line} }}\n\x20 if ($LASTEXITCODE -ne 0) {{ throw 'shutdown refused' }}\n");
                    steps.push(line.into());
                }
                windows_script(report, &s, "next start: $id", "")
            }
            PcHost::Linux => {
                let boot = pre.boot.as_ref().map_err(|e| format!("efibootmgr: {e}"))?;
                let mut l = vec![];
                match (to, grub) {
                    (SwitchTo::MakepadOs, Some(g)) if !g.entry => return Err(format!("GRUB has no MakepadOS entry ({GRUB_SCRIPT}): run pc-install --switcher grub first.")),
                    (SwitchTo::MakepadOs, Some(g)) => {
                        let ours: Vec<&str> = pre.installed().iter().map(|e| e.id.as_str()).collect();
                        l.extend(bootorder_line(&boot.order, &host_first(boot, &ours)?)?);
                        l.push(forget_next(boot));
                        l.push(grub_once(g));
                    }
                    (SwitchTo::MakepadOs, None) => {
                        let installed = pre.installed();
                        let first = installed.first().ok_or(r"No boot entry starts \EFI\makepados\BOOTX64.EFI: install MakepadOS first.")?;
                        let e = installed.iter().find(|e| e.active).unwrap_or(first);
                        if !e.active {
                            return Err(format!("Boot{} (MakepadOS) is inactive: activate it in the firmware setup first.", e.id));
                        }
                        let ours: Vec<&str> = installed.iter().map(|e| e.id.as_str()).collect();
                        l.extend(bootorder_line(&boot.order, &host_first(boot, &ours)?)?);
                        l.extend(pre.grub.as_ref().filter(|g| g.entry).map(grub_forget));
                        l.push(start_once(&e.id, boot)?);
                    }
                    (SwitchTo::Default, _) => {
                        // Also where the check found none: one may have been chosen since.
                        l.push(forget_next(boot));
                        l.extend(pre.grub.as_ref().filter(|g| g.entry).map(grub_forget));
                    }
                    (SwitchTo::Firmware, _) => {}
                }
                if reboot {
                    l.push(if to == SwitchTo::Firmware { "systemctl reboot --firmware-setup" } else { "systemctl reboot" }.into());
                }
                steps.extend(l.iter().map(|line| match line.split(' ').collect::<Vec<_>>()[..] {
                    ["forget_next", seen, ..] => format!("efibootmgr -q --delete-bootnext, if a one-time choice is pending; stop if it is neither MakepadOS nor the one found ({seen})"),
                    ["start_once", id, seen, ..] => format!("efibootmgr -q --bootnext {id}; stop if it no longer starts MakepadOS, or if a one-time choice is pending that is neither MakepadOS nor the one found ({seen})"),
                    _ => line.clone(),
                }));
                let boot = l.iter().any(|line| line.starts_with("forget_next") || line.starts_with("start_once")).then(|| LINUX_BOOT.to_string());
                ["set -eu".to_string()].into_iter().chain(boot).chain(l).collect::<Vec<_>>().join("\n")
            }
        };
        Ok(Self { host: pre.host, to, switcher, reboot, script, steps })
    }

    /// What the plan changes, applied to a simulated PC.
    pub fn apply(&self, pre: &mut Preflight) {
        let ours: Vec<String> = pre.installed().iter().map(|e| e.id.clone()).collect();
        let starts = pre.installed().iter().find(|e| e.active).map(|e| e.id.clone());
        if let Ok(boot) = pre.boot.as_mut() {
            if self.to == SwitchTo::MakepadOs {
                boot.order = host_first(boot, &ours.iter().map(String::as_str).collect::<Vec<_>>()).unwrap_or(std::mem::take(&mut boot.order));
            }
            match self.to {
                SwitchTo::MakepadOs => boot.next = starts.filter(|_| self.switcher == Switcher::Uefi),
                SwitchTo::Default => boot.next = None,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pc_dualboot::simulated;
    use crate::uefi_boot::parse_efibootmgr;

    fn installed() -> Preflight {
        let mut pre = simulated(PcHost::Linux);
        pre.boot = parse_efibootmgr("BootOrder: 0001,0004\nBoot0001* ubuntu\tHD()/File(\\EFI\\ubuntu\\shimx64.efi)\nBoot0002* MakepadOS\tHD()/File(\\EFI\\BOOT\\BOOTX64.EFI)\nBoot0004* MakepadOS\tHD()/File(\\EFI\\makepados\\BOOTX64.EFI)\n");
        pre
    }

    fn plan(pre: &Preflight, to: SwitchTo, switcher: Switcher, reboot: bool) -> Result<SwitchPlan, String> {
        SwitchPlan::new(pre, to, switcher, reboot, r"C:\T\r.txt")
    }

    #[test]
    fn windows_switches_once_to_the_entry_with_our_path() {
        let pre = simulated(PcHost::Windows);
        let s = plan(&pre, SwitchTo::MakepadOs, Switcher::Uefi, true).unwrap().script;
        assert!(s.contains("$id = @(OurEntries)[0]") && s.contains("Where-Object { Ours $_ }") && s.contains("bcdedit /set '{fwbootmgr}' bootsequence $id") && s.contains("shutdown /r /t 2"), "{s}");
        assert!(s.contains("$fixed -notcontains \"$id\".ToLower()"), "never {{bootmgr}} or {{fwbootmgr}}");
        for forbidden in ["default", "/delete ", "/fw"] {
            assert!(!s.contains(forbidden), "{forbidden}: {s}");
        }
        let order: Vec<&str> = s.lines().filter(|l| l.contains("bcdedit /set") && l.contains("displayorder")).map(str::trim).collect();
        assert_eq!(order.len(), 3, "{s}");
        assert!(order[0].starts_with("bcdedit /set '{fwbootmgr}' displayorder $o /addlast") && order[2].contains("displayorder '{bootmgr}' /addfirst"), "Windows stays the default: {s}");
        assert!(s.contains("$first -ne '{bootmgr}' -or (Named $order[0])"), "neither a second entry of ours nor one by its name comes first: {s}");
        // A list that was not read is not an empty one.
        let list = &s[s.find("function FwList").unwrap()..];
        assert!(list.find("$all = Bcd '{fwbootmgr}'").unwrap() < list.find("foreach ($line").unwrap() && s.contains("-notmatch '(?m)^displayorder\\s'"), "{s}");
        let read = &s[s.find("function Bcd").unwrap()..s.find("function Ours").unwrap()];
        assert!(read.contains("if ($LASTEXITCODE -ne 0 -or -not \"$out\".Trim()) { throw") && s.matches("bcdedit /enum").count() == 1, "every read goes through the check: {s}");
        assert!(s.contains(r"(?mi)^\s*path\s+\\EFI\\makepados\\BOOTX64\.EFI\s*$"), "the path line and the whole path: {s}");
        assert!(WINDOWS_FORGET.contains("Where-Object { Ours $_ }") && !WINDOWS_FORGET.contains("Named"), "a description or `.EFI.old` is not ours to forget");
        assert!(s.contains("(@(FwList 'bootsequence') -join ' ') -ne $id"), "the one-time list itself is read back: {s}");
        assert!(!plan(&pre, SwitchTo::MakepadOs, Switcher::Uefi, false).unwrap().script.contains("shutdown"));
        assert!(plan(&pre, SwitchTo::Default, Switcher::Uefi, false).unwrap().script.contains("bcdedit /deletevalue '{fwbootmgr}' bootsequence"));
        assert!(plan(&pre, SwitchTo::Firmware, Switcher::Uefi, true).unwrap().script.contains("shutdown /r /fw /t 2"));
        assert!(plan(&pre, SwitchTo::Firmware, Switcher::Uefi, false).unwrap_err().contains("needs --reboot"));
        assert!(plan(&pre, SwitchTo::MakepadOs, Switcher::Grub, false).unwrap_err().contains("Linux PC"));
    }

    #[test]
    fn linux_switches_once_by_uefi_or_grub() {
        let mut pre = installed();
        let p = plan(&pre, SwitchTo::MakepadOs, Switcher::Uefi, true).unwrap();
        assert_eq!(p.script, format!("set -eu\n{LINUX_BOOT}\nstart_once 0004 none ''\nsystemctl reboot"), "the entry by path, not by label");
        assert!(p.steps[0].starts_with("efibootmgr -q --bootnext 0004; stop if") && p.steps.len() == 2, "{:?}", p.steps);
        // A restart into the default looks for a choice made since, though the check found none.
        assert_eq!(plan(&pre, SwitchTo::Default, Switcher::Uefi, true).unwrap().script, format!("set -eu\n{LINUX_BOOT}\nforget_next none ''\nsystemctl reboot"));
        p.apply(&mut pre);
        assert_eq!(pre.boot.as_ref().unwrap().next.as_deref(), Some("0004"));
        assert_eq!(pre.boot.as_ref().unwrap().order, ["0001", "0004"], "the boot order stays");
        assert_eq!(plan(&pre, SwitchTo::Default, Switcher::Uefi, false).unwrap().script, format!("set -eu\n{LINUX_BOOT}\nforget_next 0004 'MakepadOS\tHD()/File(\\EFI\\makepados\\BOOTX64.EFI)'"));
        assert_eq!(plan(&pre, SwitchTo::Firmware, Switcher::Uefi, true).unwrap().script, "set -eu\nsystemctl reboot --firmware-setup");
        assert!(plan(&simulated(PcHost::Linux), SwitchTo::MakepadOs, Switcher::Uefi, false).unwrap_err().contains("install MakepadOS first"));

        assert!(plan(&pre, SwitchTo::MakepadOs, Switcher::Grub, false).unwrap_err().contains("pc-install --switcher grub"));
        pre.grub.as_mut().unwrap().entry = true;
        // One choice pends at a time: each way takes the other's back first.
        let p = plan(&pre, SwitchTo::MakepadOs, Switcher::Grub, false).unwrap();
        assert_eq!(p.script, format!("set -eu\n{LINUX_BOOT}\nforget_next 0004 'MakepadOS\tHD()/File(\\EFI\\makepados\\BOOTX64.EFI)'\ngrub-reboot MakepadOS"));
        assert!(p.steps[0].starts_with("efibootmgr -q --delete-bootnext, if") && p.steps.len() == 2, "{:?}", p.steps);
        // The shell knows our loader by the same whole path, when it runs.
        let path = crate::pc_dualboot::LOADER_PATH.to_ascii_lowercase().replace('\\', r"\\").replace('.', r"\.");
        assert!(LINUX_BOOT.contains(&format!(r"/(\/file\({path}\)|(^|\/){path})[ \t]*$/")) && LINUX_BOOT.matches("--delete-bootnext").count() == 1);
        assert_eq!(LINUX_BOOT.matches("--bootnext").count(), 1);
        p.apply(&mut pre);
        assert_eq!(pre.boot.as_ref().unwrap().next, None);
        let s = plan(&pre, SwitchTo::MakepadOs, Switcher::Uefi, false).unwrap().script;
        assert!(s.contains("grubenv list) || { echo") && s.contains("grep -qx 'next_entry=MakepadOS'; then") && s.ends_with("\nstart_once 0004 none ''"), "{s}");
        // An order that starts MakepadOS by itself is put right.
        pre.boot.as_mut().unwrap().order = vec!["0004".into(), "0001".into()];
        let p = plan(&pre, SwitchTo::MakepadOs, Switcher::Grub, false).unwrap();
        assert_eq!(p.script, format!("set -eu\n{LINUX_BOOT}\nefibootmgr -q --bootorder 0001,0004\nforget_next none ''\ngrub-reboot MakepadOS"));
        p.apply(&mut pre);
        assert_eq!(pre.boot.as_ref().unwrap().order, ["0001", "0004"]);
        // The default must be an entry the firmware starts, and not MakepadOS under another number.
        let order = |text: &str| host_first(&parse_efibootmgr(text).unwrap(), &["0004"]);
        const OURS: &str = "Boot0002* MakepadOS\tHD()/File(\\EFI\\BOOT\\BOOTX64.EFI)\nBoot0004* MakepadOS\tHD()/File(\\EFI\\makepados\\BOOTX64.EFI)\n";
        for alone in ["0004", "0002,0004", "0001,0004", "0009,0004"] {
            assert!(order(&format!("BootOrder: {alone}\nBoot0001  ubuntu\tHD()/File(\\EFI\\ubuntu\\shimx64.efi)\n{OURS}")).unwrap_err().contains("no other system"), "{alone}");
        }
        assert_eq!(order(&format!("BootOrder: 0002,0001\nBoot0001* ubuntu\tHD()/File(\\EFI\\ubuntu\\shimx64.efi)\n{OURS}")).unwrap(), ["0001", "0002", "0004"]);
        assert!(plan(&pre, SwitchTo::Default, Switcher::Grub, false).unwrap().script.contains("grub-editenv /boot/grub/grubenv unset next_entry"));
        pre.grub.as_mut().unwrap().one_shot = false;
        assert!(plan(&pre, SwitchTo::MakepadOs, Switcher::Grub, false).unwrap_err().contains("repeat for ever"));
        assert!(grub_writes("ext4", "/dev/nvme0n1p2") && !grub_writes("btrfs", "/dev/sda2") && !grub_writes("ext4", "/dev/mapper/vg-root") && !grub_writes("ext4", "/dev/md0"));
    }

    /// The shell functions themselves, against an `efibootmgr` that lists `fw` and says what it is asked.
    #[cfg(unix)]
    #[test]
    fn the_live_boot_state_decides_not_the_checked_one() {
        const OURS: &str = "HD()/File(\\EFI\\makepados\\BOOTX64.EFI)";
        let list = |next: &str, usb: &str, four: &str| format!("{next}BootOrder: 0001,0004\nBoot0001* ubuntu\tHD()/File(\\EFI\\ubuntu\\shimx64.efi)\nBoot0003* {usb}\nBoot0004* MakepadOS\t{four}\n");
        let stick = "It's a \u{e9} stick \tUSB(1,0)";
        let run = |line: &str, live: &str| {
            let script = format!("set -eu\nefibootmgr() {{ if [ \"$1\" = -v ]; then printf '%s' {}; else echo \"$*\"; fi; }}\n{LINUX_BOOT}\n{line}\necho reboot", sh_quote(live));
            let out = std::process::Command::new("/bin/sh").args(["-c", &script]).output().unwrap();
            (out.status.success(), String::from_utf8(out.stdout).unwrap().replace('\n', ";"))
        };
        let stopped = (false, String::new());
        let went = |what: &str| (true, format!("{what}reboot;"));
        let (none, usb) = (list("", stick, OURS), list("BootNext: 0003\n", stick, OURS));
        let (reused, ours) = (list("BootNext: 0003\n", "Windows\tHD()/File(\\EFI\\Microsoft\\Boot\\bootmgfw.efi)", OURS), list("BootNext: 0004\n", stick, OURS));
        for (found, live, start, forget) in [
            (&none, &none, went("-q --bootnext 0004;"), went("")),
            (&none, &ours, went("-q --bootnext 0004;"), went("-q --delete-bootnext;")),
            (&none, &usb, stopped.clone(), stopped.clone()),
            (&usb, &usb, went("-q --bootnext 0004;"), went("-q --delete-bootnext;")),
            (&usb, &none, went("-q --bootnext 0004;"), went("")),
            (&usb, &reused, stopped.clone(), stopped.clone()),
            (&none, &list("", stick, "HD()/File(\\EFI\\other.efi)"), stopped.clone(), went("")),
        ] {
            let boot = parse_efibootmgr(found).unwrap();
            assert_eq!(run(&start_once("0004", &boot).unwrap(), live), start, "{found}{live}");
            assert_eq!(run(&forget_next(&boot), live), forget, "{found}{live}");
        }
        // Another entry under the same number is another choice, though only a blank, a letter outside
        // ASCII or the border between name and path differs.
        let vendor = |usb: &str| list("BootNext: 0003\n", usb, OURS);
        let a = "Vendor\tHD()/File(\\EFI\\Vendor A\\boot.efi)";
        for (found, live) in [(a, "Vendor\tHD()/File(\\EFI\\VendorA\\boot.efi)"), (a, "Ven dor\tHD()/File(\\EFI\\Vendor A\\boot.efi)"), (stick, "It's a \u{e8} stick \tUSB(1,0)"), ("ab\tc", "a\tbc")] {
            let (seen, live) = (vendor(found), vendor(live));
            let boot = parse_efibootmgr(&seen).unwrap();
            assert_eq!(run(&start_once("0004", &boot).unwrap(), &seen), went("-q --bootnext 0004;"), "{seen}");
            assert_eq!(run(&start_once("0004", &boot).unwrap(), &live), stopped, "{seen}{live}");
            assert_eq!(run(&forget_next(&boot), &live), stopped, "{seen}{live}");
        }
        // An entry switched off since the check is not started; a pending start of it is still taken back.
        let off = |text: &str| text.replace("Boot0004* ", "Boot0004  ");
        let boot = parse_efibootmgr(&none).unwrap();
        assert_eq!(run(&start_once("0004", &boot).unwrap(), &off(&none)), stopped);
        assert_eq!(run(&start_once("0004", &boot).unwrap(), &off(&ours)), stopped);
        assert_eq!((run(&forget_next(&boot), &off(&ours)), run("forget_next", &off(&ours))), (went("-q --delete-bootnext;"), went("-q --delete-bootnext;")));
        // An install takes back only a start of MakepadOS.
        assert_eq!((run("forget_next", &none), run("forget_next", &usb), run("forget_next", &ours)), (went(""), went(""), went("-q --delete-bootnext;")));
    }

    #[test]
    fn the_grub_entry_chainloads_from_the_esp_and_uninstalls_alone() {
        let mut g = simulated(PcHost::Linux).grub.unwrap();
        let s = grub_install(&g).join("\n");
        assert!(s.contains("menuentry \"MakepadOS\" {\n") && s.contains("\tsearch --fs-uuid --no-floppy --set=root 1A2B-3C4D\n\tchainloader /EFI/makepados/BOOTX64.EFI\n}"), "{s}");
        let un = grub_uninstall(&g);
        assert_eq!(un[1], "rm -f -- /etc/grub.d/41_makepados", "after the pending start was read");
        assert!(!s.contains("40_custom") && !un.join("\n").contains("40_custom") && !s.contains("set-default"));
        let mut pre = simulated(PcHost::Linux);
        for bad in ["1A2B-3C4D; reboot", "$(id)-123", "", "1A2B3C4D5"] {
            g.esp_uuid = bad.into();
            pre.grub = Some(g.clone());
            assert!(usable_grub(&pre).is_err(), "{bad}");
        }
    }
}
