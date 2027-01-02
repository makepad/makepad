//! The PC installer without a window: `pc-probe`, `pc-install`, `pc-switch` and `pc-uninstall`,
//! for a machine reached over SSH. The same plans and scripts as the window's.
//!
//! A change needs root or an administrator already, since nobody answers a prompt over SSH.
//! `--dry-run` reads this PC, prints every step and the exact script and runs nothing;
//! `--simulate windows|linux` does the same for a made-up PC, and on a Mac is the default.

#![forbid(unsafe_code)]

use crate::pc_dualboot::{self, run_elevated, DualPlan, InstallOptions, PcHost, Preflight};
use crate::pc_partitions::{BitLocker, OsDisk, PartKind, PartRequest};
use crate::pc_store_seed::SeedFile;
use crate::pc_switch::{SwitchPlan, SwitchTo, Switcher};
use crate::x86_esp_image::{sha256_file, stage_files};
use std::fmt::Write;
use std::path::PathBuf;

pub const USAGE: &str = "MakepadOS on this PC, beside Windows or Linux:
  pc-probe [--json]
  pc-install --payload <folder|image> [--store-gb <N> [--home-gb <N> [--shared-home]] [--adopt]]
             [--switcher uefi|grub] [--boot-next] [--dry-run]
  pc-switch [--to makepados|default|firmware] [--switcher uefi|grub] [--reboot] [--dry-run]
  pc-switch --reboot-firmware [--dry-run]
  pc-uninstall [--keep-partitions] [--dry-run]
pc-uninstall deletes MKPSTORE and MKPHOMEF with everything in them unless --keep-partitions is given.
--store-gb needs an NVMe disk: MakepadOS mounts its store from no other.
--adopt installs into the MakepadOS partitions already there and keeps the files in them.
Every command takes --simulate windows|linux: a made-up PC, nothing read or written.
Sizes are whole GiB.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PcCommand {
    Probe { json: bool },
    Install { payload: PathBuf, options: InstallOptions },
    Switch { to: SwitchTo, switcher: Switcher, reboot: bool },
    Uninstall { keep_partitions: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcCli {
    pub command: PcCommand,
    pub dry_run: bool,
    pub simulate: Option<PcHost>,
}

/// Each flag at most once; whatever is left over at the end is refused.
struct Flags(Vec<String>);

impl Flags {
    fn has(&mut self, flag: &str) -> bool {
        self.0.iter().position(|a| a == flag).map(|i| self.0.remove(i)).is_some()
    }

    fn value(&mut self, flag: &str) -> Result<Option<String>, String> {
        let Some(i) = self.0.iter().position(|a| a == flag) else { return Ok(None) };
        if self.0.get(i + 1).is_none_or(|v| v.starts_with("--")) {
            return Err(format!("{flag} needs a value"));
        }
        self.0.remove(i);
        Ok(Some(self.0.remove(i)))
    }

    fn gb(&mut self, flag: &str) -> Result<Option<u64>, String> {
        self.value(flag)?.map(|v| parse_gb(flag, &v)).transpose()
    }

    fn switcher(&mut self) -> Result<Switcher, String> {
        match self.value("--switcher")?.as_deref() {
            None | Some("uefi") => Ok(Switcher::Uefi),
            Some("grub") => Ok(Switcher::Grub),
            Some(v) => Err(format!("--switcher {v}: uefi or grub")),
        }
    }
}

/// A size in whole GiB.
pub fn parse_gb(what: &str, text: &str) -> Result<u64, String> {
    match text.parse::<u64>() {
        Ok(n) if n > 0 && text.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
        _ => Err(format!("{what} {text}: a whole number of GiB, 1 or more")),
    }
}

/// `args` start at the subcommand; `None` when it is not one of these.
pub fn parse(args: &[String]) -> Option<Result<PcCli, String>> {
    let name = args.first()?.as_str();
    if !matches!(name, "pc-probe" | "pc-install" | "pc-switch" | "pc-uninstall") {
        return None;
    }
    let mut f = Flags(args[1..].to_vec());
    Some((|| {
        let simulate = match f.value("--simulate")?.as_deref() {
            None => None,
            Some("windows") => Some(PcHost::Windows),
            Some("linux") => Some(PcHost::Linux),
            Some(v) => return Err(format!("--simulate {v}: windows or linux")),
        };
        let command = match name {
            "pc-probe" => PcCommand::Probe { json: f.has("--json") },
            "pc-install" => {
                let payload = f.value("--payload")?.ok_or("pc-install needs --payload: the folder or image that holds BOOTX64.EFI and makepados.elf.lz4")?;
                let (store, home, shared_home, adopt) = (f.gb("--store-gb")?, f.gb("--home-gb")?, f.has("--shared-home"), f.has("--adopt"));
                let partitions = match store {
                    Some(store_gb) => Some(PartRequest { store_gb, home_gb: home, shared_home, adopt }),
                    None if home.is_some() || shared_home || adopt => return Err("--home-gb, --shared-home and --adopt need --store-gb: MakepadOS uses a home partition only beside its store".into()),
                    None => None,
                };
                PcCommand::Install { payload: payload.into(), options: InstallOptions { partitions, switcher: f.switcher()?, boot_next: f.has("--boot-next") } }
            }
            "pc-switch" => {
                let to = match f.value("--to")?.as_deref() {
                    None => None,
                    Some("makepados") => Some(SwitchTo::MakepadOs),
                    Some("default") => Some(SwitchTo::Default),
                    Some("firmware") => Some(SwitchTo::Firmware),
                    Some(v) => return Err(format!("--to {v}: makepados, default or firmware")),
                };
                let firmware = f.has("--reboot-firmware");
                if firmware && to.is_some_and(|t| t != SwitchTo::Firmware) {
                    return Err("--reboot-firmware goes to the firmware setup: leave --to out".into());
                }
                let to = if firmware { SwitchTo::Firmware } else { to.unwrap_or_default() };
                PcCommand::Switch { to, switcher: f.switcher()?, reboot: f.has("--reboot") || firmware }
            }
            _ => PcCommand::Uninstall { keep_partitions: f.has("--keep-partitions") },
        };
        let dry_run = f.has("--dry-run");
        match f.0.first() {
            Some(rest) => Err(format!("{name}: unexpected {rest}")),
            None => Ok(PcCli { command, dry_run, simulate }),
        }
    })())
}

// ---- pc-probe -------------------------------------------------------------------------------

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => { let _ = write!(out, "\\u{:04x}", c as u32); }
            c => out.push(c),
        }
    }
    out + "\""
}

fn json_opt<T: ToString>(v: Option<T>) -> String {
    v.map_or("null".into(), |v| v.to_string())
}

fn json_disk(d: &OsDisk) -> String {
    let parts = d.parts.iter().map(|p| format!("{{\"number\":{},\"offset\":{},\"bytes\":{},\"kind\":{},\"os\":{}}}", p.number, p.offset, p.bytes, json_str(p.kind.label()), Some(p.offset) == d.os));
    let bitlocker = match &d.bitlocker {
        BitLocker::Off => "\"off\"".into(),
        BitLocker::Active(state) => json_str(state),
        BitLocker::Unknown => "null".into(),
    };
    format!(
        "{{\"id\":{},\"bytes\":{},\"sector\":{},\"bus\":{},\"gpt\":{},\"os_free\":{},\"shrinkable\":{},\"bitlocker\":{bitlocker},\"makepados_partitions_elsewhere\":{},\"unread_partitions\":[{}],\"partitions\":[{}]}}",
        json_str(&d.id), d.bytes, d.sector, json_str(&d.bus), d.gpt, json_opt(d.os_free), json_opt(d.shrinkable), d.elsewhere, d.unread.iter().map(|p| json_str(p)).collect::<Vec<_>>().join(","), parts.collect::<Vec<_>>().join(",")
    )
}

/// The probe as one JSON object; what only an administrator may read is `null`.
pub fn probe_json(p: &Preflight) -> String {
    let boot = p.boot.as_ref().map_or("null".into(), |b| {
        let entries = b.entries.iter().map(|e| format!("{{\"id\":{},\"label\":{},\"active\":{},\"path\":{},\"makepados\":{}}}", json_str(&e.id), json_str(&e.label), e.active, json_str(&e.path), pc_dualboot::is_dualboot_entry(e)));
        let order = b.order.iter().map(|o| json_str(o)).collect::<Vec<_>>().join(",");
        format!("{{\"order\":[{order}],\"next\":{},\"entries\":[{}]}}", json_opt(b.next.as_deref().map(json_str)), entries.collect::<Vec<_>>().join(","))
    });
    let grub = p.grub.as_ref().map_or("null".into(), |g| format!("{{\"name\":{},\"one_shot\":{},\"entry\":{}}}", json_str(g.name), g.one_shot, g.entry));
    format!(
        "{{\"host\":{},\"simulated\":{},\"admin\":{},\"uefi\":{},\"secure_boot\":{},\"esp\":{{\"found\":{},\"bytes\":{},\"free\":{}}},\"disk\":{},\"boot\":{boot},\"grub\":{grub},\"installed\":{}}}",
        json_str(p.host.label()), p.simulated, p.admin, p.uefi, json_opt(p.secure_boot), p.esp_found, json_opt(p.esp_bytes), json_opt(p.esp_free),
        p.disk.as_ref().map_or("null".into(), json_disk), !p.installed().is_empty()
    )
}

/// The probe for a person: the findings, then the disk and the boot entries.
pub fn probe_text(p: &Preflight) -> String {
    let mut t = format!("{}\n", p.summary());
    for c in p.checks(None) {
        let _ = writeln!(t, "  [{}] {}", format!("{:?}", c.level).to_lowercase(), c.text);
    }
    if let Ok(d) = &p.disk {
        let state = match &d.bitlocker {
            BitLocker::Off => "off",
            BitLocker::Active(state) => state,
            BitLocker::Unknown => "unknown (administrators only)",
        };
        if p.host == PcHost::Windows {
            let _ = writeln!(t, "  BitLocker on the Windows partition: {state}");
        }
        for part in &d.parts {
            let name = if Some(part.offset) == d.os { p.host.label() } else { part.kind.label() };
            let _ = writeln!(t, "  partition {:>2}  {:>12} MiB  at {:>10} MiB  {name}", part.number, part.bytes >> 20, part.offset >> 20);
        }
    }
    if let Ok(b) = &p.boot {
        let _ = writeln!(t, "  boot: {}", b.summary());
    }
    t
}

// ---- Running --------------------------------------------------------------------------------

struct Run<'a> {
    pre: Preflight,
    dry: bool,
    say: &'a mut dyn FnMut(&str),
}

impl Run<'_> {
    /// Prints what runs; true when it may run now.
    fn go(&mut self, steps: &[String], script: &str) -> Result<bool, String> {
        for (i, step) in steps.iter().enumerate() {
            (self.say)(&format!("{}. {step}", i + 1));
        }
        if self.dry {
            (self.say)(&format!("--- the script, not run ---\n{}\n---", script.trim_end()));
            return Ok(false);
        }
        if !self.pre.admin {
            return Err(match self.pre.host {
                PcHost::Windows => "run this from an administrator's terminal (an administrator's SSH session is one)",
                PcHost::Linux => "run this as root (sudo)",
            }.into());
        }
        Ok(true)
    }

    fn after(&mut self) {
        let text = probe_text(&self.pre);
        (self.say)(&format!("Afterwards:\n{}", text.trim_end()));
    }

    fn dual(&mut self, plan: &DualPlan) -> Result<String, String> {
        if self.go(&plan.steps, &plan.script)? {
            return pc_dualboot::run_live(plan, &self.pre, &pc_dualboot::report_path());
        }
        plan.apply(&mut self.pre);
        self.after();
        Ok("Dry run finished: nothing was written.".into())
    }

    fn command(&mut self, command: &PcCommand) -> Result<String, String> {
        match command {
            PcCommand::Probe { json } => Ok(if *json { probe_json(&self.pre) } else { probe_text(&self.pre).trim_end().into() }),
            PcCommand::Install { payload, options } => {
                (self.say)(&format!("Checking {}…", payload.display()));
                let staged = stage_files(payload)?;
                let result = (|| {
                    let plan = DualPlan::install(&self.pre, &staged, *options, &pc_dualboot::report_path())?;
                    if let Some((parts, seed)) = &plan.partitions {
                        // Nothing on the disk changes for a payload the store writer would refuse.
                        for SeedFile { path, sha256 } in [&seed.store, &seed.resident].into_iter().flatten() {
                            if sha256_file(path, &mut |_, _| {})? != *sha256 {
                                return Err(format!("{} changed while it was checked", path.display()));
                            }
                        }
                        (self.say)(&format!("The store gets {}.", seed.inspect()?));
                        if parts.create.iter().any(|p| p.role == crate::pc_partitions::Role::Home) {
                            (self.say)("MKPHOMEF is exFAT: MakepadOS mounts it at /home, without symbolic links; files already in an older store's /home stay there.");
                        }
                    }
                    self.dual(&plan)
                })();
                let _ = std::fs::remove_dir_all(&staged.dir);
                result
            }
            PcCommand::Switch { to, switcher, reboot } => {
                let report = pc_dualboot::report_path();
                let plan = SwitchPlan::new(&self.pre, *to, *switcher, *reboot, report.to_str().ok_or("the temp folder's path is not UTF-8")?)?;
                if *to == SwitchTo::MakepadOs && self.pre.secure_boot == Some(true) {
                    (self.say)("Secure Boot is on: the firmware will refuse MakepadOS and start the default OS. Turn it off once in the firmware setup (pc-switch --reboot-firmware).");
                }
                if self.go(&plan.steps, &plan.script)? {
                    return run_elevated(plan.host, &plan.script, true, &report, "done".into());
                }
                plan.apply(&mut self.pre);
                self.after();
                Ok("Dry run finished: nothing was written.".into())
            }
            PcCommand::Uninstall { keep_partitions } => {
                let has = self.pre.disk.as_ref().is_ok_and(|d| d.of_kind(PartKind::Store).chain(d.of_kind(PartKind::Home)).next().is_some());
                let plan = DualPlan::uninstall(&self.pre, !keep_partitions && (has || self.pre.disk.is_err()), &pc_dualboot::report_path())?;
                self.dual(&plan)
            }
        }
    }
}

/// Runs one command, telling `say` line by line; the last line is the result.
pub fn run(cli: &PcCli, say: &mut dyn FnMut(&str)) -> Result<String, String> {
    let on_pc = cfg!(any(target_os = "windows", target_os = "linux"));
    let simulate = cli.simulate.or((cli.dry_run && !on_pc).then_some(PcHost::Windows));
    let pre = pc_dualboot::probe(simulate.is_some(), simulate.unwrap_or_default())?;
    Run { dry: cli.dry_run || simulate.is_some(), pre, say }.command(&cli.command)
}

/// The exit code of a `pc-*` command line, or `None` when it is not one.
pub fn command_line(args: &[String]) -> Option<i32> {
    let cli = match parse(args)? {
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}");
            return Some(2);
        }
    };
    Some(match run(&cli, &mut |line| println!("{line}")) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) => {
            eprintln!("MakepadOS Installer: {e}");
            1
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pc_store_seed::tests::test_store;
    use crate::x86_esp_image::tests::test_payload_dir;

    fn args(line: &str) -> Vec<String> {
        line.split(' ').map(String::from).collect()
    }

    fn cli(line: &str) -> Result<PcCli, String> {
        parse(&args(line)).expect("a pc- command")
    }

    /// Runs a command line and returns everything it said, the result last.
    fn said(line: &str) -> Result<String, String> {
        let mut out = String::new();
        let last = run(&cli(line)?, &mut |l| out += &format!("{l}\n"))?;
        Ok(out + &last)
    }

    #[test]
    fn command_lines_parse_and_refuse_what_they_do_not_know() {
        assert_eq!(parse(&args("--simulate")), None, "the window's own arguments");
        let c = cli("pc-install --payload /p --store-gb 512 --home-gb 1536 --shared-home --switcher grub --boot-next --dry-run").unwrap();
        let partitions = Some(PartRequest { store_gb: 512, home_gb: Some(1536), shared_home: true, adopt: false });
        assert_eq!(c, PcCli { command: PcCommand::Install { payload: "/p".into(), options: InstallOptions { partitions, switcher: Switcher::Grub, boot_next: true } }, dry_run: true, simulate: None });
        let switch = |to, reboot| PcCommand::Switch { to, switcher: Switcher::Uefi, reboot };
        assert_eq!(cli("pc-switch").unwrap().command, switch(SwitchTo::MakepadOs, false));
        assert_eq!(cli("pc-switch --to default --reboot").unwrap().command, switch(SwitchTo::Default, true));
        assert_eq!(cli("pc-switch --reboot-firmware").unwrap().command, switch(SwitchTo::Firmware, true));
        assert_eq!(cli("pc-uninstall --keep-partitions").unwrap().command, PcCommand::Uninstall { keep_partitions: true });
        for (line, want) in [
            ("pc-install --store-gb 8", "needs --payload"),
            ("pc-install --payload /p --store-gb 1.5", "whole number"),
            ("pc-install --payload /p --store-gb 0", "1 or more"),
            ("pc-install --payload /p --store-gb +9", "whole number"),
            ("pc-install --payload /p --home-gb 9", "need --store-gb"),
            ("pc-install --payload /p --store-gb --home-gb 9", "needs a value"),
            ("pc-switch --to windows", "makepados, default or firmware"),
            ("pc-switch --to default --reboot-firmware", "leave --to out"),
            ("pc-switch --switcher lilo", "uefi or grub"),
            ("pc-uninstall --force", "unexpected --force"),
            ("pc-probe --json --json", "unexpected --json"),
        ] {
            let err = cli(line).unwrap_err();
            assert!(err.contains(want), "{line}: {err}");
        }
    }

    #[test]
    fn a_dry_run_shows_the_whole_install_and_writes_nothing() {
        let dir = test_payload_dir("cli");
        std::fs::write(dir.join("store.img"), test_store(&[(b"/apps/a", b"a")])).unwrap();
        let p = dir.display();
        let text = said(&format!("pc-install --payload {p} --store-gb 64 --home-gb 1024 --boot-next --simulate windows")).unwrap();
        for want in [
            "The store gets 1 files and 1 packs and the resident.",
            "shrink the Windows partition online",
            "Resize-Partition -DriveLetter C",
            "Copy-Item -LiteralPath",
            "bootsequence $id",
            "MKPSTORE",
            "Dry run finished: nothing was written.",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        assert!(!text.contains(r"-Destination 'S:\EFI\makepados\store.img'") && !text.contains(r"-Destination 'S:\EFI\makepados\makepad-jit.lz4'"), "the ESP gets neither the store nor the resident");
        let text = said(&format!("pc-install --payload {p} --store-gb 64 --switcher grub --boot-next --simulate linux")).unwrap();
        assert!(text.contains("grub-reboot MakepadOS") && !text.contains("start_once 0") && text.contains("sfdisk --no-reread --append"), "{text}");
        assert!(said(&format!("pc-install --payload {p} --store-gb 64 --home-gb 1200 --simulate windows")).unwrap_err().contains("Ask for less"));
        assert!(said(&format!("pc-install --payload {p} --switcher grub --simulate windows")).unwrap_err().contains("Linux PC"));
        assert!(said("pc-switch --reboot-firmware --simulate windows").unwrap().contains("shutdown /r /fw /t 2"));
        assert!(said("pc-uninstall --simulate windows").unwrap().contains(r"Remove S:\EFI\makepados\"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_probe_prints_text_and_json() {
        let text = said("pc-probe --simulate windows").unwrap();
        assert!(text.contains("BitLocker on the Windows partition: off") && text.contains("Windows Recovery") && text.contains("boot: "), "{text}");
        let json = said("pc-probe --json --simulate linux").unwrap();
        assert!(json.starts_with("{\"host\":\"Linux\",\"simulated\":true,\"admin\":false,\"uefi\":true,\"secure_boot\":false,"), "{json}");
        assert!(json.contains("\"grub\":{\"name\":\"grub\"") && json.contains("\"kind\":\"EFI System Partition\"") && !json.contains('\n'), "{json}");
        assert_eq!(json_str("a\"\\\n"), "\"a\\\"\\\\\\u000a\"");
    }
}
