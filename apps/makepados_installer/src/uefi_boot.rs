//! The boot selector of an x86-64 PC: its firmware boot entries, read from
//! `efibootmgr` (Linux) or `bcdedit /enum firmware` (Windows), and the one
//! elevated command line that starts MakepadOS or the host OS once (UEFI
//! BootNext, `{fwbootmgr}` bootsequence) or by default (BootOrder,
//! displayorder), optionally followed by a clean reboot.
//!
//! Only validated entry ids (four hex digits, or a braced GUID) and fixed
//! words reach a command line. Dry Run reads a simulated PC.

use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareTool {
    Efibootmgr,
    Bcdedit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootEntry {
    /// `0003` (efibootmgr) or `{…}` (bcdedit).
    pub id: String,
    pub label: String,
    pub active: bool,
    /// What it starts: efibootmgr's device path (`HD(…)/File(\EFI\…)`) or bcdedit's `path`.
    pub path: String,
}

/// The firmware boot manager's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareBoot {
    pub tool: FirmwareTool,
    pub entries: Vec<BootEntry>,
    /// The entry that started the running OS.
    pub current: Option<String>,
    /// The one-time choice for the next boot.
    pub next: Option<String>,
    pub order: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PcOs {
    #[default]
    MakepadOs,
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootAction {
    /// First in the boot order; no reboot.
    SetDefault,
    /// The next boot only, then a clean reboot.
    RestartOnce,
    /// First in the boot order, then a clean reboot.
    RestartAsDefault,
}

impl BootAction {
    pub fn new(reboot: bool, next_only: bool) -> Self {
        match (reboot, next_only) {
            (false, _) => Self::SetDefault,
            (true, true) => Self::RestartOnce,
            (true, false) => Self::RestartAsDefault,
        }
    }
}

const MAKEPADOS: &str = "MakepadOS";

fn efi_id(s: &str) -> Result<String, String> {
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s.to_ascii_uppercase())
    } else {
        Err(format!("unexpected boot entry number {s:?}"))
    }
}

fn bcd_id(s: &str) -> Option<String> {
    let inner = s.strip_prefix('{')?.strip_suffix('}')?;
    let guid = inner.len() == 36
        && inner.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() });
    (guid || matches!(inner, "bootmgr" | "fwbootmgr")).then(|| s.to_ascii_lowercase())
}

/// `efibootmgr`'s listing: BootCurrent, BootNext, BootOrder and the `BootXXXX[*] label` lines.
pub fn parse_efibootmgr(text: &str) -> Result<FirmwareBoot, String> {
    let mut b = FirmwareBoot { tool: FirmwareTool::Efibootmgr, entries: vec![], current: None, next: None, order: vec![] };
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("BootCurrent:") {
            b.current = Some(efi_id(v.trim())?);
        } else if let Some(v) = line.strip_prefix("BootNext:") {
            b.next = Some(efi_id(v.trim())?);
        } else if let Some(v) = line.strip_prefix("BootOrder:") {
            b.order = v.trim().split(',').filter(|s| !s.is_empty()).map(|s| efi_id(s.trim())).collect::<Result<_, _>>()?;
        } else if let Some((id, rest)) = line.strip_prefix("Boot").and_then(|r| r.split_at_checked(4)) {
            let Ok(id) = efi_id(id) else { continue };
            let (active, rest) = match rest.strip_prefix('*') {
                Some(rest) => (true, rest),
                None => (false, rest),
            };
            let (label, path) = rest.split_once('\t').unwrap_or((rest, ""));
            b.entries.push(BootEntry { id, label: label.trim().to_string(), active, path: path.trim().to_string() });
        }
    }
    if b.entries.is_empty() {
        return Err("efibootmgr listed no boot entries".into());
    }
    Ok(b)
}

/// `bcdedit /enum firmware` (English output): the `{fwbootmgr}` block's displayorder and
/// bootsequence, and each firmware application's identifier and description.
pub fn parse_bcdedit_firmware(text: &str) -> Result<FirmwareBoot, String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks: Vec<Vec<(String, Vec<String>)>> = vec![];
    for (i, line) in lines.iter().enumerate() {
        // A block starts with its title over a line of dashes.
        if lines.get(i + 1).is_some_and(|n| n.starts_with("---")) {
            blocks.push(vec![]);
            continue;
        }
        let Some(block) = blocks.last_mut() else { continue };
        if line.trim().is_empty() || line.starts_with("---") {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            if let Some((_, values)) = block.last_mut() {
                values.push(line.trim().to_string());
            }
        } else {
            let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            block.push((key.to_string(), vec![value.trim().to_string()]));
        }
    }
    let get = |block: &[(String, Vec<String>)], key: &str| block.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    let ids = |values: Option<Vec<String>>| values.unwrap_or_default().iter().filter_map(|v| bcd_id(v)).collect::<Vec<_>>();
    let mut b = FirmwareBoot { tool: FirmwareTool::Bcdedit, entries: vec![], current: None, next: None, order: vec![] };
    for block in &blocks {
        let Some(id) = get(block, "identifier").and_then(|v| bcd_id(v.first()?)) else { continue };
        if id == "{fwbootmgr}" {
            b.order = ids(get(block, "displayorder"));
            b.next = ids(get(block, "bootsequence")).into_iter().next();
        } else {
            let first = |key: &str| get(block, key).and_then(|v| v.first().cloned()).unwrap_or_default();
            b.entries.push(BootEntry { id, label: first("description"), active: true, path: first("path") });
        }
    }
    if b.entries.is_empty() {
        return Err("bcdedit listed no firmware boot entries (run it as administrator, English output)".into());
    }
    // Windows is running: its boot manager started it.
    b.current = b.entries.iter().find(|e| e.id == "{bootmgr}").map(|e| e.id.clone());
    Ok(b)
}

/// An argument as the PC's own shell reads it: POSIX quotes on Linux, double quotes on Windows.
fn quote(tool: FirmwareTool, arg: &str) -> String {
    if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./,{}".contains(&b)) {
        return arg.into();
    }
    match tool {
        FirmwareTool::Efibootmgr => format!("'{}'", arg.replace('\'', r"'\''")),
        FirmwareTool::Bcdedit => format!("\"{arg}\""),
    }
}

impl FirmwareBoot {
    pub fn makepados(&self) -> Option<&BootEntry> {
        self.entries.iter().find(|e| e.label.contains(MAKEPADOS))
    }

    /// The OS this PC runs now (the entry that booted it), else the first non-MakepadOS entry
    /// in the boot order.
    pub fn host(&self) -> Option<&BootEntry> {
        let find = |id: &String| self.entries.iter().find(|e| &e.id == id && !e.label.contains(MAKEPADOS));
        self.current.iter().chain(&self.order).find_map(find)
    }

    pub fn entry(&self, os: PcOs) -> Result<&BootEntry, String> {
        let e = match os {
            PcOs::MakepadOs => self.makepados().ok_or("No MakepadOS boot entry on this PC: install MakepadOS on its EFI System Partition first.")?,
            PcOs::Host => self.host().ok_or("Cannot tell which boot entry starts the host OS.")?,
        };
        if !e.active {
            return Err(format!("Boot{} ({}) is inactive: activate it in the firmware setup first.", e.id, e.label));
        }
        Ok(e)
    }

    /// Which OS starts when nothing else is chosen.
    pub fn default_os(&self) -> Option<PcOs> {
        let first = self.order.first()?;
        Some(if self.makepados().is_some_and(|m| &m.id == first) { PcOs::MakepadOs } else { PcOs::Host })
    }

    /// The entry count, what starts by default and what starts on the next boot only.
    pub fn summary(&self) -> String {
        let label = |id: &String| self.entries.iter().find(|e| &e.id == id).map_or_else(|| format!("Boot{id}"), |e| e.label.clone());
        let mut line = format!("{} entries", self.entries.len());
        if let Some(first) = self.order.first() {
            line += &format!(" · {} starts by default", label(first));
        }
        if let Some(next) = &self.next {
            line += &format!(" · {} on the next boot only", label(next));
        }
        line
    }

    /// The commands, in order, that one elevation runs.
    pub fn commands(&self, os: PcOs, action: BootAction) -> Result<Vec<Vec<String>>, String> {
        let id = self.entry(os)?.id.clone();
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut cmds = vec![match (self.tool, action) {
            (FirmwareTool::Efibootmgr, BootAction::RestartOnce) => words(&["efibootmgr", "--bootnext", &id]),
            (FirmwareTool::Efibootmgr, _) => {
                let order: Vec<&str> = std::iter::once(id.as_str()).chain(self.order.iter().map(String::as_str).filter(|o| *o != id)).collect();
                words(&["efibootmgr", "--bootorder", &order.join(",")])
            }
            (FirmwareTool::Bcdedit, BootAction::RestartOnce) => words(&["bcdedit", "/set", "{fwbootmgr}", "bootsequence", &id]),
            (FirmwareTool::Bcdedit, _) => words(&["bcdedit", "/set", "{fwbootmgr}", "displayorder", &id, "/addfirst"]),
        }];
        if action != BootAction::SetDefault {
            cmds.push(match self.tool {
                FirmwareTool::Efibootmgr => words(&["systemctl", "reboot"]),
                FirmwareTool::Bcdedit => words(&["shutdown", "/r", "/t", "0"]),
            });
        }
        Ok(cmds)
    }

    /// One administrator prompt (`pkexec`, or a UAC prompt) runs every command.
    pub fn elevated(&self, os: PcOs, action: BootAction) -> Result<Vec<String>, String> {
        let cmds = self.commands(os, action)?;
        let joined = cmds.iter().map(|c| c.join(" ")).collect::<Vec<_>>().join(" && ");
        Ok(match self.tool {
            FirmwareTool::Efibootmgr => vec!["pkexec".into(), "/bin/sh".into(), "-c".into(), joined],
            FirmwareTool::Bcdedit => vec![
                "powershell.exe".into(),
                "-NoProfile".into(),
                "-Command".into(),
                format!("Start-Process -Verb RunAs -Wait -FilePath cmd.exe -ArgumentList '/c {joined}'"),
            ],
        })
    }

    /// The exact command line the button runs.
    pub fn preview(&self, os: PcOs, action: BootAction) -> Result<String, String> {
        Ok(self.elevated(os, action)?.iter().map(|a| quote(self.tool, a)).collect::<Vec<_>>().join(" "))
    }

    /// What a switch changes, applied to this copy (Dry Run's simulated PC).
    pub fn apply(&mut self, os: PcOs, action: BootAction) -> Result<(), String> {
        let id = self.entry(os)?.id.clone();
        if action == BootAction::RestartOnce {
            self.next = Some(id);
        } else {
            self.order.retain(|o| *o != id);
            self.order.insert(0, id);
        }
        Ok(())
    }
}

/// A PC with Linux and MakepadOS, for Dry Run.
pub fn simulated_pc() -> FirmwareBoot {
    parse_efibootmgr(
        "BootCurrent: 0001\nTimeout: 1 seconds\nBootOrder: 0001,0003,0000\n\
         Boot0000* UEFI: Built-in EFI Shell\nBoot0001* Linux\tHD(1,GPT,…)/File(\\EFI\\linux\\grubx64.efi)\n\
         Boot0003* MakepadOS\tHD(1,GPT,…)/File(\\EFI\\BOOT\\BOOTX64.EFI)\n",
    )
    .expect("the simulated PC parses")
}

pub(crate) fn run(argv: &[String]) -> Result<String, String> {
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let out = Command::new(program).args(args).output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("{program} exited with {}", out.status) } else { err })
    }
}

/// Reads this PC's firmware boot entries (read-only, no elevation on Linux).
pub fn scan_this_pc() -> Result<FirmwareBoot, String> {
    if cfg!(target_os = "linux") {
        parse_efibootmgr(&run(&["efibootmgr".into(), "-v".into()])?)
    } else if cfg!(target_os = "windows") {
        parse_bcdedit_firmware(&run(&["bcdedit".into(), "/enum".into(), "firmware".into()])?)
    } else {
        Err("Run the installer on the PC itself (Linux or Windows) to read its boot entries, or turn Dry Run on.".into())
    }
}

/// Runs the reviewed switch through one administrator prompt.
pub fn switch_this_pc(boot: &FirmwareBoot, os: PcOs, action: BootAction) -> Result<String, String> {
    let fresh = scan_this_pc()?;
    if fresh.entry(os)? != boot.entry(os)? || fresh.order != boot.order {
        return Err("The boot entries changed since the scan: scan again.".into());
    }
    run(&boot.elevated(os, action)?)?;
    Ok(format!("{} starts {}", boot.entry(os)?.label, if action == BootAction::RestartOnce { "next" } else { "by default" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn efibootmgr_parser_and_bootnext_bootorder_builders() {
        let pc = simulated_pc();
        assert_eq!((pc.current.as_deref(), pc.next.as_deref()), (Some("0001"), None));
        assert_eq!(pc.order, ["0001", "0003", "0000"]);
        assert_eq!(pc.makepados().map(|e| (e.id.as_str(), e.path.as_str())), Some(("0003", r"HD(1,GPT,…)/File(\EFI\BOOT\BOOTX64.EFI)")));
        assert_eq!(pc.host().map(|e| e.label.as_str()), Some("Linux"));
        assert_eq!(pc.default_os(), Some(PcOs::Host));
        let once = BootAction::new(true, true);
        assert_eq!(pc.preview(PcOs::MakepadOs, once).unwrap(), "pkexec /bin/sh -c 'efibootmgr --bootnext 0003 && systemctl reboot'");
        assert_eq!(
            pc.preview(PcOs::MakepadOs, BootAction::new(false, true)).unwrap(),
            "pkexec /bin/sh -c 'efibootmgr --bootorder 0003,0001,0000'",
            "Set Default OS ignores Next boot only and never reboots"
        );
        assert_eq!(pc.commands(PcOs::Host, BootAction::new(true, false)).unwrap()[0].join(" "), "efibootmgr --bootorder 0001,0003,0000");
        let mut sim = pc.clone();
        sim.apply(PcOs::MakepadOs, once).unwrap();
        assert_eq!((sim.next.as_deref(), sim.order.clone()), (Some("0003"), pc.order.clone()));
        sim.apply(PcOs::MakepadOs, BootAction::SetDefault).unwrap();
        assert_eq!(sim.default_os(), Some(PcOs::MakepadOs));
        let parsed = parse_efibootmgr("BootCurrent: 0003\nBootNext: 0001\nBootOrder: 0003,0001\nBoot0001* Linux\nBoot0003  MakepadOS v2\n").unwrap();
        assert_eq!(parsed.summary(), "2 entries · MakepadOS v2 starts by default · Linux on the next boot only");
        assert_eq!(parsed.host().map(|e| e.id.as_str()), Some("0001"), "MakepadOS running: the host is the next in order");
        assert!(parsed.entry(PcOs::MakepadOs).unwrap_err().contains("inactive"));
        for bad in ["BootOrder: 0001,zz\nBoot0001* A\n", "BootCurrent: 12345\nBoot0001* A\n", "Timeout: 1 seconds\n"] {
            assert!(parse_efibootmgr(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn bcdedit_parser_and_bootsequence_displayorder_builders() {
        let guid = "{7c8e2b1a-1111-4222-8333-444455556666}";
        let text = format!(
            "Firmware Boot Manager\n---------------------\nidentifier              {{fwbootmgr}}\ndisplayorder            {{bootmgr}}\n                        {guid}\ntimeout                 0\n\n\
             Windows Boot Manager\n--------------------\nidentifier              {{bootmgr}}\ndescription             Windows Boot Manager\n\n\
             Firmware Application (101fffff)\n-------------------------------\nidentifier              {}\npath                    \\EFI\\makepados\\BOOTX64.EFI\ndescription             MakepadOS\n",
            guid.to_uppercase()
        );
        let pc = parse_bcdedit_firmware(&text).unwrap();
        assert_eq!(pc.order, ["{bootmgr}", guid]);
        assert_eq!(pc.current.as_deref(), Some("{bootmgr}"));
        assert_eq!(pc.makepados().map(|e| (e.id.as_str(), e.path.as_str())), Some((guid, r"\EFI\makepados\BOOTX64.EFI")));
        assert_eq!(pc.default_os(), Some(PcOs::Host));
        let once = pc.commands(PcOs::MakepadOs, BootAction::RestartOnce).unwrap();
        assert_eq!(once[0].join(" "), format!("bcdedit /set {{fwbootmgr}} bootsequence {guid}"));
        assert_eq!(once[1].join(" "), "shutdown /r /t 0");
        let set = pc.commands(PcOs::MakepadOs, BootAction::SetDefault).unwrap();
        assert_eq!(set, [["bcdedit", "/set", "{fwbootmgr}", "displayorder", guid, "/addfirst"].map(String::from).to_vec()]);
        let elevated = pc.elevated(PcOs::MakepadOs, BootAction::RestartOnce).unwrap();
        assert_eq!(elevated[0], "powershell.exe");
        assert!(elevated[3].starts_with("Start-Process -Verb RunAs -Wait") && elevated[3].ends_with(&format!("bootsequence {guid} && shutdown /r /t 0'")));
        let preview = pc.preview(PcOs::MakepadOs, BootAction::SetDefault).unwrap();
        assert!(preview.starts_with("powershell.exe -NoProfile -Command \"Start-Process") && preview.ends_with("/addfirst'\""), "{preview}");
        let mut forged = text.replace("MakepadOS", "MakepadOS & del").replace(&guid.to_uppercase(), "{x & calc}");
        assert!(parse_bcdedit_firmware(&forged).unwrap().makepados().is_none(), "only braced GUIDs reach a command");
        forged = text.replace("identifier", "Bezeichner");
        assert!(parse_bcdedit_firmware(&forged).is_err());
    }
}
