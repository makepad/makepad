//! `makepad-kvm`: boots the MakepadOS kernel on Linux KVM the way the UEFI loader does on real
//! hardware (same `BootInfo`, same ELF loader, same page tables), with a serial port, a
//! framebuffer, an exit port and three VirtIO-MMIO devices: a block device on a disk image,
//! a network device on an unprivileged bridge (UDP and TCP over ordinary host sockets), and an
//! input device fed from a UDP port. No firmware, no emulator.
//!
//! ```text
//! makepad-kvm --kernel <elf> [--initrd <elf>] [--kexec-elf <elf>] [--cpus N] [--mem-mb N]
//!           [--timeout SECS] [--dump-fb <file.ppm>] [--disk <image>]
//!           [--udp-fwd <host port>:<guest port>]...
//!           [--tcp-fwd [<bind address>:]<host port>:<guest port>]... [--tcp-out <port>]...
//!           [--input-udp <port>] [--mock-nv | --mock-pci-gpu] [--mock-r8125] [--mock-r8125-link-ms <ms>]
//!           [--mock-nvme <image>] [--mock-xhci] [--baremetal-sim] [--no-serial]
//!           [--ram-store <image>] [--smt-off]
//! makepad-kvm run-image <file.mkpos.img> [--arch x86_64|aarch64] [--cpus N] [--mem-mb N]
//!           [--jit-cache <pack>] [--timeout SECS] [--serial-log <file>] [--headless]
//!           [--expect-boot-secs SECS] [--expect-warm | --expect-zero-misses]
//! makepad-kvm make-image --arch x86_64|aarch64 --kernel FILE --out FILE.mkpos.img
//!           [--owner-key FILE] [--jit-cache PACK] [other installer make-image options]
//! makepad-kvm owner-pk --owner-key FILE                  print the trusted loader build pin
//! makepad-kvm disk create|format|show|get|put|pack-std|boot-slot|esp|lz4-pack|lz4-verify ...
//!                                                         prepare and inspect a disk image
//! makepad-kvm ota --to <host:port> <request>              talk to a running kernel over UDP
//! ```
//! Exit status of a run: 0 the kernel reported PASS, 1 it reported FAIL or crashed, 2 timeout.
//!
//! `--initrd` puts a file in guest RAM and names it in `BootInfo` (`initrd_phys`,
//! `initrd_len`): the image the kernel starts after its own boot, the JIT host.
//!
//! With `--disk` the monitor is also the loader for the A/B boot-slot record in the image's
//! blocks 2 and 3: it picks the slot, spends a trial, and tells the kernel through `BootInfo`.
//! `--udp-fwd` binds `127.0.0.1:<host port>`; what arrives there reaches the guest's UDP port
//! from the gateway (`NET_HOST_IP`), and the guest's answers go back to the sender.
//! `--tcp-fwd` listens on `<bind address>:<host port>` (127.0.0.1 unless given) and connects
//! every client to the guest's TCP port. `--tcp-out <port>` lets the guest connect to
//! `NET_HOST_IP:<port>`, which reaches `127.0.0.1:<port>` on the host; any other port of the
//! gateway refuses. `--input-udp <port>` binds `127.0.0.1:<port>`: every datagram there is
//! whole 8-byte input events (`u16` type, `u16` code, `i32` value, little-endian), handed to
//! the guest's VirtIO input device in order. `--mock-nv` adds a PCIe bus (ACPI `MCFG`, ECAM at
//! `0xB000_0000`) with the Mock-Blackwell GPU at 00:01.0: its BAR0 registers, VRAM behind BAR1,
//! and real MSI-X through `KVM_SIGNAL_MSI` (`mock_nv`). `--mock-r8125` puts the mock 2.5 GbE NIC
//! (`10ec:8125`) at 00:02.0 of that bus (alone on it without `--mock-nv`), registers behind
//! BAR2 at `0xC800_0000` and its MSI-X table behind BAR4; it replaces the VirtIO network device,
//! so the bridge's UDP and TCP go through the kernel's driver for that NIC (`mock_r8125`);
//! with `--mock-r8125-link-ms` its PHY takes that long to negotiate the link, which the chip
//! then reports by its link interrupt. `--mock-nvme <image>` puts a mock NVMe SSD on a disk
//! image at 00:03.0 (BAR0 at `0xC802_0000`): it refuses, counts and reports every write outside
//! the image's MakepadOS partition and every command a shared SSD must never get (`mock_nvme`).
//! `--mock-xhci` puts a mock xHCI controller at 00:04.0 (BAR0 at `0xC803_0000`) with an
//! external hub, a keyboard and a mouse that play the bare-metal gate's script (`mock_xhci`).
//! `--mock-pci-gpu` adds a 3D controller behind its own root port and a dedicated legacy
//! VT-d unit. The monitor walks the kernel's DMA and interrupt remapping tables.
//! A mock device that saw what a driver must never do turns the exit status 0 into 1.
//!
//! `--baremetal-sim` boots the kernel as the UEFI loader does on a desktop: no
//! `BOOT_FLAG_KVM`, no VirtIO devices (so no `--disk`, `--input-udp` or VirtIO network), the
//! low pages handed back as RAM, and an even `--cpus` as cores of two threads, of which the
//! kernel parks the Hard-RT core's sibling. `--no-serial` (with `--baremetal-sim`) leaves COM1
//! out: such a run is judged by its exit status, the framebuffer and the mock devices' lines.
//! `--ram-store <image>` places a store image (`disk create`, `disk format`) in RAM and names
//! it in `BootInfo` as the loader names `\store.img`: what the kernel mounts when it has no
//! disk it may write. `--smt-off` sets `BOOT_FLAG_DISABLE_SMT` (`smt=off`): the kernel starts
//! one logical CPU per physical core. The `disk` and `ota` subcommands work on any host.

use makepad_os_kvm::{esp_image, ImageRun};

mod disk;
mod gpt_image;
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
mod mock_assignment;
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
mod mock_nvme;
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
mod mock_r8125;
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
mod mock_xhci;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod net_bridge;
mod ota_client;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod virtio_mmio;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod kvm_abi;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod mock_nv;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vm;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn parse_args() -> Result<vm::Config, String> {
    let mut config = vm::Config { kernel: String::new(), initrd: None, kexec_elf: None, cpus: 4, mem_mb: 256, timeout_secs: 15, dump_fb: None, disk: None, udp_fwd: Vec::new(), tcp_fwd: Vec::new(), tcp_out: Vec::new(), input_udp: None, mock_nv: false, mock_pci_gpu: false, display_case: mock_nv::DisplayCase::Normal, mock_r8125: false, mock_r8125_link_ms: 0, mock_nvme: None, mock_xhci: false, baremetal_sim: false, no_serial: false, ram_store: None, smt_off: false, net_cfg: None, watchdog_secs: 0, expect_reboot: false };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        let number = |text: String| text.parse::<u64>().map_err(|_| format!("{flag}: `{text}` is not a number"));
        match flag.as_str() {
            "--kernel" => config.kernel = value()?,
            "--initrd" => config.initrd = Some(value()?),
            "--kexec-elf" => config.kexec_elf = Some(value()?),
            "--cpus" => config.cpus = number(value()?)? as usize,
            "--mem-mb" => config.mem_mb = number(value()?)?,
            "--timeout" => config.timeout_secs = number(value()?)?,
            "--dump-fb" => config.dump_fb = Some(value()?),
            "--disk" => config.disk = Some(value()?),
            "--udp-fwd" => {
                let text = value()?;
                let ports = text.split_once(':').and_then(|(host, guest)| Some((host.parse::<u16>().ok()?, guest.parse::<u16>().ok()?)));
                config.udp_fwd.push(ports.filter(|&(host, guest)| host != 0 && guest != 0).ok_or_else(|| format!("--udp-fwd: `{text}` is not <host port>:<guest port>"))?);
            }
            "--tcp-fwd" => {
                let text = value()?;
                // The last two fields are the ports; what stands before them is the address.
                let mut fields = text.rsplitn(3, ':');
                let guest = fields.next().and_then(|p| p.parse::<u16>().ok()).filter(|&p| p != 0);
                let host = fields.next().and_then(|p| p.parse::<u16>().ok()).filter(|&p| p != 0);
                let bind = fields.next().map_or(Some(std::net::Ipv4Addr::LOCALHOST), |ip| ip.parse().ok());
                match (bind, host, guest) {
                    (Some(bind), Some(host), Some(guest)) => config.tcp_fwd.push((bind, host, guest)),
                    _ => return Err(format!("--tcp-fwd: `{text}` is not [<bind address>:]<host port>:<guest port>")),
                }
            }
            "--tcp-out" => {
                let text = value()?;
                config.tcp_out.push(text.parse::<u16>().ok().filter(|&port| port != 0).ok_or_else(|| format!("--tcp-out: `{text}` is not a port"))?);
            }
            "--mock-nv" => config.mock_nv = true,
            "--mock-pci-gpu" => config.mock_pci_gpu = true,
            "--mock-nv-display" => {
                config.mock_nv = true;
                config.display_case = match value()?.as_str() {
                    "normal" => mock_nv::DisplayCase::Normal,
                    "no-class" => mock_nv::DisplayCase::NoClass,
                    "refuse-window" => mock_nv::DisplayCase::RefuseWindow,
                    "no-latch" => mock_nv::DisplayCase::NoLatch,
                    other => return Err(format!("unknown mock display configuration {other}")),
                };
            }
            "--mock-r8125" => config.mock_r8125 = true,
            "--mock-r8125-link-ms" => config.mock_r8125_link_ms = number(value()?)?,
            "--mock-nvme" => config.mock_nvme = Some(value()?),
            "--mock-xhci" => config.mock_xhci = true,
            "--baremetal-sim" => config.baremetal_sim = true,
            "--no-serial" => config.no_serial = true,
            "--smt-off" => config.smt_off = true,
            "--ram-store" => config.ram_store = Some(value()?),
            "--net" => config.net_cfg = Some(value()?),
            "--watchdog-secs" => {
                let s = number(value()?)?;
                if s > u64::from(makepad_os_core::abi::NetBootCfg::MAX_WATCHDOG_SECS) {
                    return Err(format!("--watchdog-secs {s}: exceeds {}", makepad_os_core::abi::NetBootCfg::MAX_WATCHDOG_SECS));
                }
                config.watchdog_secs = s as u16;
            }
            "--expect-reboot" => config.expect_reboot = true,
            "--input-udp" => {
                let text = value()?;
                config.input_udp = Some(text.parse::<u16>().ok().filter(|&port| port != 0).ok_or_else(|| format!("--input-udp: `{text}` is not a port"))?);
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if config.kernel.is_empty() {
        return Err("--kernel <elf> is required".into());
    }
    if !(1..=64).contains(&config.cpus) {
        return Err("--cpus must be 1..=64".into());
    }
    if config.mock_pci_gpu && (config.mock_nv || config.baremetal_sim) {
        return Err("--mock-pci-gpu requires KVM boot without --mock-nv or --baremetal-sim".into());
    }
    if config.baremetal_sim && (config.disk.is_some() || config.input_udp.is_some()) {
        return Err("--baremetal-sim has no VirtIO devices: --disk and --input-udp do not go with it".into());
    }
    if config.no_serial && !config.baremetal_sim {
        return Err("--no-serial needs --baremetal-sim: the monitor's own machine has a serial port".into());
    }
    if config.no_serial && config.kexec_elf.is_some() {
        return Err("--kexec-elf pushes the kernel over the serial line: it does not go with --no-serial".into());
    }
    config.mem_mb = config.mem_mb.max(64);
    Ok(config)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn run_vm() -> Result<i32, String> {
    parse_args().and_then(|config| vm::run(&config))
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn run_vm() -> Result<i32, String> {
    Err("--kernel needs Linux x86_64 with /dev/kvm. Use run-image for native KVM or Apple Silicon.".into())
}

fn run_image(args: &[String]) -> Result<i32, String> {
    let mut options = Vec::new();
    let mut cache = None;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--jit-cache" {
            if cache.is_some() { return Err("duplicate --jit-cache".into()); }
            cache = Some(words.next().filter(|s| !s.is_empty() && !s.starts_with("--")).ok_or("--jit-cache needs a pack")?);
        } else {
            options.push(word.clone());
        }
    }
    let run = ImageRun::parse(&options)?;
    if let Some(pack) = cache {
        disk::inject_image_cache(&run.config, pack)?;
    }
    run.headless()?;
    Ok(0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("make-image") if args.get(1).is_some_and(|s| s == "--help") => {
            println!("{}", disk::MAKE_USAGE);
            Ok(0)
        }
        Some("make-image") => disk::make_image(&args[1..]),
        Some("owner-pk") => disk::owner_pk(&args[1..]),
        Some("run-image") => run_image(&args[1..]),
        Some("disk") => match args.get(1).map(String::as_str) {
            Some("lz4-pack") => esp_image::lz4_pack_command(&args[2..]),
            Some("lz4-verify") => esp_image::lz4_verify_command(&args[2..]),
            _ => disk::command(&args[1..]),
        },
        Some("ota") => ota_client::command(&args[1..]),
        _ => run_vm(),
    };
    let code = match result {
        Ok(code) => code,
        Err(why) => {
            eprintln!("makepad-kvm: {why}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_image_validates_all_options_before_opening_a_cache_pack() {
        for (options, error) in [
            ("--jit-cache --headless", "needs a pack"),
            ("--jit-cache a --jit-cache b", "duplicate"),
            ("--jit-cache a --mem-mb 0", "--mem-mb"),
            ("--cpus many --jit-cache a", "--cpus"),
        ] {
            let args = std::iter::once("test.mkpos.img").chain(options.split_whitespace()).map(String::from).collect::<Vec<_>>();
            assert!(run_image(&args).unwrap_err().contains(error));
        }
    }
}
