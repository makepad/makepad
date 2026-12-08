//! Source drivers: what a driver crate in the store says about itself, which hardware it is
//! for, and whether this machine may compile and run it.
//!
//! A driver ships as Rust source under `/drivers/<name>/` in makepad-store, with a manifest
//! `driver.toml` beside it. At boot, and whenever a device appears, the driver manager reads
//! the manifests, keeps only the drivers whose match rules name hardware that is present
//! (`DriverManifest::matches_inventory`), checks each against the trust policy
//! (`verify_driver_trust`) and the safe-Rust sandbox gate (`verify_driver_safety`), and only
//! then hands the source to the compiler. By default every boot, hotplug, and USB driver runs
//! in safe Rust sandbox mode (`#![forbid(unsafe_code)]`, zero `unsafe` blocks/fns/impls, bounded
//! capability handles only).
//!
//! The manifest is a small TOML subset, one `key = value` per line, `#` comments, an optional
//! `[driver]` header; a value is a quoted string, `true`/`false`, or a one-line array of
//! quoted strings:
//!
//! ```toml
//! name = "host_bridge_probe"
//! version = "1.0.0"
//! root = "src/lib.rs"          # relative to the driver's folder
//! probe = "driver_probe"
//! remove = "driver_remove"     # optional
//! deps = ["makepados_driver_api"]
//! pci = ["8086:29c0", "10ee:*"]  # vendor:device, `*` any device of the vendor
//! pci_class = "06:00"          # class:subclass
//! usb = ["046d:c52b", "046d:*"]  # vendor:product, `*` any product of the vendor
//! usb_class = "03:01:01"       # class:subclass:protocol (`*` wildcard per field)
//! dtb = "rockchip,rk3399-pcie" # Device Tree compatible
//! role = "boot_diag"           # platform role (framebuffer, net, pci_bus, boot_diag, always)
//! allow_unsafe = false
//! caps = ["pci", "mmio"]
//! stage = "boot"               # boot | hotplug | both
//! signer = "makepad-dev-1"     # optional, with signature
//! signature = "<hex>"          # over the canonical tree digest
//! ```
//!
//! The canonical tree digest (`compute_driver_tree_digest`) is SHA-256 over the manifest
//! without its `signature` line and every file of the driver in path order, each framed by
//! its length, so moving a byte between files or names changes it.
#![forbid(unsafe_code)]

use crate::ota::Sha256;
use crate::pci::PciDeviceDesc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// A device a driver is for, or a device that appeared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HardwareMatch {
    /// Exact PCI vendor:device, or any device of the vendor (`device == PCI_ANY_DEVICE`).
    PciId { vendor: u16, device: u16 },
    PciClass { class: u8, subclass: u8 },
    /// Exact USB vendor:product, or any product of the vendor (`product == USB_ANY_PRODUCT`).
    UsbId { vendor: u16, product: u16 },
    /// USB interface/device class:subclass:protocol (`USB_ANY_CLASS` matches any value).
    UsbClass { class: u8, subclass: u8, protocol: u8 },
    /// Device Tree compatible string (e.g. "rockchip,rk3399-pcie").
    DtbCompatible(String),
    /// Virtual or system hardware presence (e.g. "framebuffer", "net", "always").
    PlatformRole(String),
    /// On-demand filesystem kind (e.g. "fat12", "fat16", "fat32", "exfat", "ext4", "ntfs", "iso9660").
    FsKind(String),
}

/// `HardwareMatch::PciId::device` for any device of a vendor (`pci = "10ee:*"`).
pub const PCI_ANY_DEVICE: u16 = 0xFFFF;
/// `HardwareMatch::UsbId::product` for any product of a vendor (`usb = "046d:*"`).
pub const USB_ANY_PRODUCT: u16 = 0xFFFF;
/// Wildcard for any field of `HardwareMatch::UsbClass` (`usb_class = "03:01:*"`).
pub const USB_ANY_CLASS: u8 = 0xFF;

/// Identity of an enumerated USB device for driver matching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsbDeviceIdent {
    pub vendor: u16,
    pub product: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

/// What a driver asks of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverCap {
    UnsafeCode,
    Pci,
    Mmio,
    Dma,
    Irq,
    Storage,
    Network,
    Display,
    Input,
    Fpga,
    Usb,
}

/// When a driver is loaded: matched at boot, on a device that appears later, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadStage {
    Boot,
    Hotplug,
    Both,
}

impl LoadStage {
    pub fn at_boot(self) -> bool {
        matches!(self, LoadStage::Boot | LoadStage::Both)
    }

    pub fn on_hotplug(self) -> bool {
        matches!(self, LoadStage::Hotplug | LoadStage::Both)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverManifest {
    pub name: String,
    pub version: String,
    /// The crate root, e.g. "/drivers/pci_probe/src/lib.rs".
    pub root_src: String,
    /// The probe function at the crate root, e.g. "driver_probe".
    pub entry_probe: String,
    pub entry_remove: Option<String>,
    /// Crates of the running program the driver depends on, e.g. ["makepados_driver_api"].
    pub deps: Vec<String>,
    pub matches: Vec<HardwareMatch>,
    pub allow_unsafe: bool,
    pub capabilities: Vec<DriverCap>,
    pub load_stage: LoadStage,
    pub signer_key_id: Option<String>,
    /// The signature over the canonical tree digest, in hex.
    pub signature_hex: Option<String>,
}

/// What is present on this machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HardwareInventory {
    pub pci: Vec<PciDeviceDesc>,
    pub usb: Vec<UsbDeviceIdent>,
    pub dtb_compatibles: Vec<String>,
    pub roles: Vec<String>,
}

fn usb_class_matches(rule: (u8, u8, u8), dev: (u8, u8, u8)) -> bool {
    (rule.0 == USB_ANY_CLASS || rule.0 == dev.0)
        && (rule.1 == USB_ANY_CLASS || rule.1 == dev.1)
        && (rule.2 == USB_ANY_CLASS || rule.2 == dev.2)
}

impl HardwareInventory {
    /// Whether `m` names something present.
    pub fn has(&self, m: &HardwareMatch) -> bool {
        match m {
            HardwareMatch::PciId { vendor, device } => self.pci.iter().any(|d| d.vendor_id == *vendor && (*device == PCI_ANY_DEVICE || d.device_id == *device)),
            HardwareMatch::PciClass { class, subclass } => self.pci.iter().any(|d| d.class == *class && d.subclass == *subclass),
            HardwareMatch::UsbId { vendor, product } => self.usb.iter().any(|d| d.vendor == *vendor && (*product == USB_ANY_PRODUCT || d.product == *product)),
            HardwareMatch::UsbClass { class, subclass, protocol } => self.usb.iter().any(|d| usb_class_matches((*class, *subclass, *protocol), (d.class, d.subclass, d.protocol))),
            HardwareMatch::DtbCompatible(c) => self.dtb_compatibles.iter().any(|have| have == c),
            HardwareMatch::PlatformRole(r) => r == "always" || self.roles.iter().any(|have| have == r),
            HardwareMatch::FsKind(_) => false,
        }
    }
}

impl DriverManifest {
    /// Whether any of the driver's rules names hardware in `inventory`.
    pub fn matches_inventory(&self, inventory: &HardwareInventory) -> bool {
        self.matches.iter().any(|m| inventory.has(m))
    }

    /// Whether the driver is for the device `device` that just appeared: one of its rules is
    /// that device (a vendor-wide or class-wildcard rule covers matching devices).
    pub fn matches_device(&self, device: &HardwareMatch) -> bool {
        self.matches.iter().any(|rule| match (rule, device) {
            (HardwareMatch::PciId { vendor: rv, device: rd }, HardwareMatch::PciId { vendor, device }) => rv == vendor && (*rd == PCI_ANY_DEVICE || rd == device),
            (HardwareMatch::UsbId { vendor: rv, product: rp }, HardwareMatch::UsbId { vendor, product }) => rv == vendor && (*rp == USB_ANY_PRODUCT || rp == product),
            (HardwareMatch::UsbClass { class: rc, subclass: rs, protocol: rpr }, HardwareMatch::UsbClass { class, subclass, protocol }) => {
                usb_class_matches((*rc, *rs, *rpr), (*class, *subclass, *protocol))
            }
            (rule, device) => rule == device,
        })
    }

    pub fn has_cap(&self, cap: DriverCap) -> bool {
        self.capabilities.contains(&cap)
    }

    /// Whether this manifest declares a USB driver (either matching USB hardware or requesting
    /// the `usb` capability). USB drivers are ALWAYS strictly sandboxed in safe Rust.
    pub fn is_usb_driver(&self) -> bool {
        self.has_cap(DriverCap::Usb) || self.matches.iter().any(|m| matches!(m, HardwareMatch::UsbId { .. } | HardwareMatch::UsbClass { .. }))
    }

    /// Whether this manifest declares an on-demand filesystem driver (`fs = [...]`).
    /// Filesystem drivers parse untrusted removable media and are ALWAYS strictly sandboxed
    /// in 100% safe Rust.
    pub fn is_fs_driver(&self) -> bool {
        self.matches.iter().any(|m| matches!(m, HardwareMatch::FsKind(_)))
    }
}

/// Why a manifest was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError {
    pub line: usize,
    pub what: String,
}

impl core::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.line == 0 {
            write!(f, "driver.toml: {}", self.what)
        } else {
            write!(f, "driver.toml:{}: {}", self.line, self.what)
        }
    }
}

enum Value {
    Str(String),
    Bool(bool),
    List(Vec<String>),
}

fn err(line: usize, what: impl Into<String>) -> ManifestError {
    ManifestError { line, what: what.into() }
}

/// One quoted string at the start of `s`: its text and what follows it.
fn quoted(s: &str, line: usize) -> Result<(String, &str), ManifestError> {
    let rest = s.strip_prefix('"').ok_or_else(|| err(line, "a value must be a quoted string, true, false or [ ... ]"))?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &rest[i + 1..])),
            '\\' => match chars.next() {
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                _ => return Err(err(line, "only \\\" and \\\\ escapes are allowed")),
            },
            c => out.push(c),
        }
    }
    Err(err(line, "unterminated string"))
}

/// `s` without a trailing `# comment` (a `#` inside a string stays).
fn strip_comment(s: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        match c {
            '\\' if in_str => {
                escaped = !escaped;
                continue;
            }
            '"' if !escaped => in_str = !in_str,
            '#' if !in_str => return &s[..i],
            _ => {}
        }
        escaped = false;
    }
    s
}

fn parse_value(s: &str, line: usize) -> Result<Value, ManifestError> {
    let s = s.trim();
    match s {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if let Some(mut rest) = s.strip_prefix('[') {
        let mut items = Vec::new();
        loop {
            rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix(']') {
                if !after.trim().is_empty() {
                    return Err(err(line, "text after the array"));
                }
                return Ok(Value::List(items));
            }
            let (item, after) = quoted(rest, line)?;
            items.push(item);
            rest = after.trim_start();
            if let Some(after) = rest.strip_prefix(',') {
                rest = after;
            } else if !rest.starts_with(']') {
                return Err(err(line, "array items are separated by commas"));
            }
        }
    }
    let (text, after) = quoted(s, line)?;
    if !after.trim().is_empty() {
        return Err(err(line, "text after the string"));
    }
    Ok(Value::Str(text))
}

fn hex_u16(s: &str, line: usize, what: &str) -> Result<u16, ManifestError> {
    if s.is_empty() || s.len() > 4 {
        return Err(err(line, alloc::format!("{what} `{s}` is not 1 to 4 hex digits")));
    }
    u16::from_str_radix(s, 16).map_err(|_| err(line, alloc::format!("{what} `{s}` is not hex")))
}

fn hex_u8(s: &str, line: usize, what: &str) -> Result<u8, ManifestError> {
    if s.is_empty() || s.len() > 2 {
        return Err(err(line, alloc::format!("{what} `{s}` is not 1 or 2 hex digits")));
    }
    u8::from_str_radix(s, 16).map_err(|_| err(line, alloc::format!("{what} `{s}` is not hex")))
}

fn parse_pci_id(s: &str, line: usize) -> Result<HardwareMatch, ManifestError> {
    let (v, d) = s.split_once(':').ok_or_else(|| err(line, alloc::format!("pci `{s}` is not vendor:device")))?;
    let vendor = hex_u16(v, line, "PCI vendor")?;
    let device = if d == "*" { PCI_ANY_DEVICE } else { hex_u16(d, line, "PCI device")? };
    Ok(HardwareMatch::PciId { vendor, device })
}

fn parse_pci_class(s: &str, line: usize) -> Result<HardwareMatch, ManifestError> {
    let (c, sc) = s.split_once(':').ok_or_else(|| err(line, alloc::format!("pci_class `{s}` is not class:subclass")))?;
    Ok(HardwareMatch::PciClass { class: hex_u8(c, line, "PCI class")?, subclass: hex_u8(sc, line, "PCI subclass")? })
}

fn parse_usb_id(s: &str, line: usize) -> Result<HardwareMatch, ManifestError> {
    let (v, p) = s.split_once(':').ok_or_else(|| err(line, alloc::format!("usb `{s}` is not vendor:product")))?;
    let vendor = hex_u16(v, line, "USB vendor")?;
    let product = if p == "*" { USB_ANY_PRODUCT } else { hex_u16(p, line, "USB product")? };
    Ok(HardwareMatch::UsbId { vendor, product })
}

fn parse_usb_class(s: &str, line: usize) -> Result<HardwareMatch, ManifestError> {
    let mut parts = s.split(':');
    let (Some(c), Some(sc), Some(pr), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(err(line, alloc::format!("usb_class `{s}` is not class:subclass:protocol")));
    };
    let field = |raw: &str, what: &str| if raw == "*" { Ok(USB_ANY_CLASS) } else { hex_u8(raw, line, what) };
    Ok(HardwareMatch::UsbClass {
        class: field(c, "USB class")?,
        subclass: field(sc, "USB subclass")?,
        protocol: field(pr, "USB protocol")?,
    })
}

fn parse_cap(s: &str, line: usize) -> Result<DriverCap, ManifestError> {
    Ok(match s {
        "unsafe" => DriverCap::UnsafeCode,
        "pci" => DriverCap::Pci,
        "mmio" => DriverCap::Mmio,
        "dma" => DriverCap::Dma,
        "irq" => DriverCap::Irq,
        "storage" => DriverCap::Storage,
        "network" => DriverCap::Network,
        "display" => DriverCap::Display,
        "input" => DriverCap::Input,
        "fpga" => DriverCap::Fpga,
        "usb" => DriverCap::Usb,
        _ => return Err(err(line, alloc::format!("unknown capability `{s}`"))),
    })
}

/// A Rust identifier (what the probe and remove entries and crate names must be).
fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic()) && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Parses `driver.toml` of the driver in folder `dir` (e.g. "/drivers/pci_probe"): a relative
/// `root` is taken from there.
pub fn parse_driver_manifest(text: &str, dir: &str) -> Result<DriverManifest, ManifestError> {
    let mut name = None;
    let mut version = None;
    let mut root = None;
    let mut probe = None;
    let mut remove = None;
    let mut deps = Vec::new();
    let mut matches = Vec::new();
    let mut allow_unsafe = false;
    let mut caps = Vec::new();
    let mut stage = None;
    let mut signer = None;
    let mut signature = None;
    let mut seen: Vec<String> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let s = strip_comment(raw).trim();
        if s.is_empty() || s == "[driver]" {
            continue;
        }
        if s.starts_with('[') {
            return Err(err(line, alloc::format!("unknown section {s}")));
        }
        let (key, value) = s.split_once('=').ok_or_else(|| err(line, "expected key = value"))?;
        let key = key.trim();
        let value = parse_value(value, line)?;
        if seen.iter().any(|k| k == key) {
            return Err(err(line, alloc::format!("`{key}` is given twice")));
        }
        seen.push(key.to_string());
        let strings = |v: Value| -> Result<Vec<String>, ManifestError> {
            match v {
                Value::Str(s) => Ok(alloc::vec![s]),
                Value::List(l) => Ok(l),
                Value::Bool(_) => Err(err(line, alloc::format!("`{key}` takes a string or an array of strings"))),
            }
        };
        let string = |v: Value| -> Result<String, ManifestError> {
            match v {
                Value::Str(s) => Ok(s),
                _ => Err(err(line, alloc::format!("`{key}` takes a string"))),
            }
        };
        match key {
            "name" => name = Some(string(value)?),
            "version" => version = Some(string(value)?),
            "root" => root = Some(string(value)?),
            "probe" => probe = Some(string(value)?),
            "remove" => remove = Some(string(value)?),
            "deps" => deps = strings(value)?,
            "pci" => {
                for s in strings(value)? {
                    matches.push(parse_pci_id(&s, line)?);
                }
            }
            "pci_class" => {
                for s in strings(value)? {
                    matches.push(parse_pci_class(&s, line)?);
                }
            }
            "usb" => {
                for s in strings(value)? {
                    matches.push(parse_usb_id(&s, line)?);
                }
            }
            "usb_class" => {
                for s in strings(value)? {
                    matches.push(parse_usb_class(&s, line)?);
                }
            }
            "dtb" => {
                for s in strings(value)? {
                    if s.is_empty() {
                        return Err(err(line, "an empty Device Tree compatible"));
                    }
                    matches.push(HardwareMatch::DtbCompatible(s));
                }
            }
            "role" => {
                for s in strings(value)? {
                    if s.is_empty() {
                        return Err(err(line, "an empty role"));
                    }
                    matches.push(HardwareMatch::PlatformRole(s));
                }
            }
            "fs" => {
                for s in strings(value)? {
                    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
                        return Err(err(line, alloc::format!("fs `{s}` must be a non-empty lowercase ASCII identifier")));
                    }
                    matches.push(HardwareMatch::FsKind(s));
                }
            }
            "allow_unsafe" => match value {
                Value::Bool(b) => allow_unsafe = b,
                _ => return Err(err(line, "`allow_unsafe` takes true or false")),
            },
            "caps" => {
                for s in strings(value)? {
                    caps.push(parse_cap(&s, line)?);
                }
            }
            "stage" => {
                stage = Some(match string(value)?.as_str() {
                    "boot" => LoadStage::Boot,
                    "hotplug" => LoadStage::Hotplug,
                    "both" => LoadStage::Both,
                    other => return Err(err(line, alloc::format!("stage `{other}` is not boot, hotplug or both"))),
                })
            }
            "signer" => signer = Some(string(value)?),
            "signature" => signature = Some(string(value)?),
            _ => return Err(err(line, alloc::format!("unknown key `{key}`"))),
        }
    }
    let name = name.ok_or_else(|| err(0, "no `name`"))?;
    if !is_ident(&name) {
        return Err(err(0, alloc::format!("name `{name}` is not a crate name")));
    }
    let root = root.ok_or_else(|| err(0, "no `root`"))?;
    if root.split('/').any(|part| part == "..") {
        return Err(err(0, "`root` leaves the driver's folder"));
    }
    let probe = probe.ok_or_else(|| err(0, "no `probe`"))?;
    for entry in core::iter::once(&probe).chain(remove.iter()) {
        if !is_ident(entry) {
            return Err(err(0, alloc::format!("entry `{entry}` is not a function name")));
        }
    }
    for dep in &deps {
        if !is_ident(dep) {
            return Err(err(0, alloc::format!("dependency `{dep}` is not a crate name")));
        }
    }
    if matches.is_empty() {
        return Err(err(0, "no match rule (pci, pci_class, usb, usb_class, dtb, role or fs)"));
    }
    if caps.contains(&DriverCap::UnsafeCode) && !allow_unsafe {
        return Err(err(0, "capability `unsafe` without `allow_unsafe = true`"));
    }
    if signature.is_some() != signer.is_some() {
        return Err(err(0, "`signature` and `signer` come together"));
    }
    let root_src = if root.starts_with('/') {
        root
    } else {
        let mut s = String::from(dir.trim_end_matches('/'));
        s.push('/');
        s.push_str(&root);
        s
    };
    Ok(DriverManifest {
        name,
        version: version.unwrap_or_else(|| "0.0.0".to_string()),
        root_src,
        entry_probe: probe,
        entry_remove: remove,
        deps,
        matches,
        allow_unsafe,
        capabilities: caps,
        load_stage: stage.unwrap_or(LoadStage::Boot),
        signer_key_id: signer,
        signature_hex: signature,
    })
}

/// The manifest as it is signed: without its `signature` line.
pub fn canonical_manifest(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let key = line.iter().position(|&b| b == b'=').map(|at| &line[..at]);
        let is_signature = key.is_some_and(|k| k.trim_ascii() == b"signature");
        if !is_signature {
            out.extend_from_slice(line);
        }
    }
    out
}

/// SHA-256 over the canonical manifest and the driver's files (path, bytes), in path order
/// whatever order they come in, each framed by its length.
pub fn compute_driver_tree_digest(manifest_raw: &[u8], files: &[(&str, &[u8])]) -> [u8; 32] {
    let mut sorted: Vec<&(&str, &[u8])> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let manifest = canonical_manifest(manifest_raw);
    let mut h = Sha256::new();
    h.update(b"MKPDRV1\0");
    h.update(&(manifest.len() as u64).to_le_bytes());
    h.update(&manifest);
    h.update(&(sorted.len() as u64).to_le_bytes());
    for (path, bytes) in sorted {
        h.update(&(path.len() as u64).to_le_bytes());
        h.update(path.as_bytes());
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }
    h.finalize()
}

/// Which drivers this machine compiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustPolicy {
    /// Development: unsigned drivers load with an audit line; a signature that is there must
    /// still verify.
    DevAllowUnsigned,
    /// Production: every driver carries a valid signature by a trusted key.
    RequireSigned,
}

/// Why a driver may run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustVerdict {
    /// Its signature by `key_id` verified over the tree digest.
    Signed { key_id: String },
    /// Unsigned, allowed by `TrustPolicy::DevAllowUnsigned`.
    UnsignedDevAllowed,
}

/// Why a driver may not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustError {
    /// No signature, and the policy requires one.
    UnsignedDriverRefused,
    /// The signature is not hex.
    MalformedSignature,
    /// The signature does not verify under `key_id` (a tampered tree, a wrong or unknown key).
    BadSignature { key_id: String },
}

impl core::fmt::Display for TrustError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            TrustError::UnsignedDriverRefused => write!(f, "unsigned driver refused: the policy requires a signature"),
            TrustError::MalformedSignature => write!(f, "the signature is not hex"),
            TrustError::BadSignature { key_id } => write!(f, "the signature does not verify under key `{key_id}`"),
        }
    }
}

pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Checks `manifest` (whose tree hashes to `tree_digest`) against `policy`. `verify(key_id,
/// digest, signature)` says whether the signature is that key's over the digest; it is asked
/// only for a signed driver. A signature that is there must verify under every policy; an
/// unsigned driver passes only `DevAllowUnsigned`.
pub fn verify_driver_trust(policy: TrustPolicy, manifest: &DriverManifest, tree_digest: &[u8; 32], verify: &dyn Fn(&str, &[u8; 32], &[u8]) -> bool) -> Result<TrustVerdict, TrustError> {
    match (&manifest.signer_key_id, &manifest.signature_hex) {
        (Some(key_id), Some(hex)) => {
            let sig = decode_hex(hex).ok_or(TrustError::MalformedSignature)?;
            if verify(key_id, tree_digest, &sig) {
                Ok(TrustVerdict::Signed { key_id: key_id.clone() })
            } else {
                Err(TrustError::BadSignature { key_id: key_id.clone() })
            }
        }
        _ => match policy {
            TrustPolicy::DevAllowUnsigned => Ok(TrustVerdict::UnsignedDevAllowed),
            TrustPolicy::RequireSigned => Err(TrustError::UnsignedDriverRefused),
        },
    }
}

// -------------------------------------------------------------------------------------------------
// Safe-Rust sandbox gate for source-compiled kernel and hotplugged USB drivers
// -------------------------------------------------------------------------------------------------

/// Explicit privileged-test marker that allows non-USB test fixtures to opt out of safe-Rust
/// sandboxing when the host explicitly enables `SandboxPolicy::AllowPrivilegedTestOptOut`.
/// USB drivers are NEVER permitted to opt out.
pub const PRIVILEGED_UNSAFE_TEST_MARKER: &str = "makepados:privileged-unsafe-test";

/// Safety policy governing whether source drivers compile in safe-Rust sandbox mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SandboxPolicy {
    /// Default for all MakepadOS boots, hotplug events, and USB devices: every driver must be
    /// 100% safe Rust (`forbid(unsafe_code)`). Any `unsafe` construct or `allow_unsafe = true`
    /// opt-out is refused before a token reaches the compiler.
    #[default]
    EnforceSafe,
    /// Privileged test harness only: allows non-USB drivers whose manifest explicitly requests
    /// `allow_unsafe = true` and `caps = ["unsafe", ...]` (and, when `require_source_marker` is
    /// true, whose source contains [`PRIVILEGED_UNSAFE_TEST_MARKER`]). USB drivers STILL remain
    /// unconditionally sandboxed.
    AllowPrivilegedTestOptOut { require_source_marker: bool },
}

/// Execution mode chosen by [`verify_driver_safety`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverExecutionMode {
    /// Safe Rust sandbox mode (`forbid(unsafe_code)` + Relax compile-time sandbox at O3 AOT).
    SandboxedSafe,
    /// Privileged non-USB test harness opt-out.
    PrivilegedUnsafeOptOut,
}

/// Why a source driver was refused by the safe-Rust sandbox gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceSafetyError {
    /// A USB driver tried to claim `allow_unsafe = true` or capability `unsafe`.
    UsbUnsafeForbidden,
    /// A filesystem driver tried to claim `allow_unsafe = true` or capability `unsafe`.
    FsUnsafeForbidden,
    /// A driver manifest requested `allow_unsafe = true` without privileged test opt-out.
    UnsafeManifestNotPermitted,
    /// A `.rs` source file was not valid UTF-8.
    InvalidUtf8 { file: String },
    /// Forbidden unsafe or sandbox-escaping Rust syntax was found in driver source.
    ForbiddenSyntax { file: String, line: usize, construct: String },
}

impl core::fmt::Display for SourceSafetyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SourceSafetyError::UsbUnsafeForbidden => {
                write!(f, "USB drivers must be 100% safe Rust: `allow_unsafe` / `unsafe` capability is forbidden")
            }
            SourceSafetyError::FsUnsafeForbidden => {
                write!(f, "filesystem drivers must be 100% safe Rust: `allow_unsafe` / `unsafe` capability is forbidden")
            }
            SourceSafetyError::UnsafeManifestNotPermitted => {
                write!(f, "driver manifest asks for `allow_unsafe = true`, refused under safe-sandbox policy")
            }
            SourceSafetyError::InvalidUtf8 { file } => write!(f, "{file}: source file is not valid UTF-8"),
            SourceSafetyError::ForbiddenSyntax { file, line, construct } => {
                write!(f, "{file}:{line}: `{construct}` is forbidden in safe-sandboxed drivers")
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Tok<'a> {
    Ident(&'a str),
    ColonColon,
    Dot,
    Star,
    Bang,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Hash,
    Other,
}

/// Tokenizes Rust source `src` while properly skipping comments, string literals, raw strings,
/// and character/byte literals. Yields `(line, token)`.
fn lex_rust_tokens(src: &str) -> Vec<(usize, Tok<'_>)> {
    let b = src.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut out = Vec::new();

    while i < n {
        let c = b[i];
        // Whitespace
        if c == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if c == b'/' && i + 1 < n && b[i + 1] == b'/' {
            i += 2;
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if b[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if b[i] == b'/' && i + 1 < n && b[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && i + 1 < n && b[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        let raw_prefix = if c == b'r' {
            Some(1usize)
        } else if (c == b'b' || c == b'c') && i + 1 < n && b[i + 1] == b'r' {
            Some(2usize)
        } else {
            None
        };
        if let Some(plen) = raw_prefix {
            let mut j = i + plen;
            let mut hashes = 0usize;
            while j < n && b[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < n && b[j] == b'"' {
                j += 1;
                while j < n {
                    if b[j] == b'\n' {
                        line += 1;
                        j += 1;
                    } else if b[j] == b'"' {
                        j += 1;
                        let mut matched = 0usize;
                        while matched < hashes && j + matched < n && b[j + matched] == b'#' {
                            matched += 1;
                        }
                        if matched == hashes {
                            j += hashes;
                            break;
                        }
                    } else {
                        j += 1;
                    }
                }
                out.push((line, Tok::Other));
                i = j;
                continue;
            }
        }
        // Regular string literal: "...", b"...", c"..."
        let str_start = if c == b'"' {
            Some(i + 1)
        } else if (c == b'b' || c == b'c') && i + 1 < n && b[i + 1] == b'"' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = str_start {
            let start_line = line;
            while j < n {
                if b[j] == b'\\' {
                    if j + 1 < n && b[j + 1] == b'\n' {
                        line += 1;
                    }
                    j = (j + 2).min(n);
                } else if b[j] == b'"' {
                    j += 1;
                    break;
                } else {
                    if b[j] == b'\n' {
                        line += 1;
                    }
                    j += 1;
                }
            }
            out.push((start_line, Tok::Other));
            i = j;
            continue;
        }
        // Char or byte literal vs lifetime (`'a` / `'static`)
        let char_start = if c == b'\'' {
            Some(i + 1)
        } else if c == b'b' && i + 1 < n && b[i + 1] == b'\'' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(j) = char_start {
            if j < n && b[j] == b'\\' {
                let mut k = j + 1;
                if k < n {
                    k += 1;
                }
                while k < n && b[k] != b'\'' && b[k] != b'\n' {
                    k += 1;
                }
                if k < n && b[k] == b'\'' {
                    k += 1;
                }
                out.push((line, Tok::Other));
                i = k;
                continue;
            } else if let Some(ch) = src[j..].chars().next() {
                let after = j + ch.len_utf8();
                if ch != '\n' && after < n && b[after] == b'\'' {
                    out.push((line, Tok::Other));
                    i = after + 1;
                    continue;
                }
            }
            // Lifetime tick: skip the `'` and let the identifier lex normally.
            if c == b'\'' {
                i += 1;
                continue;
            }
        }
        // Identifier or keyword (including raw identifier `r#ident`)
        if c == b'r' && i + 1 < n && b[i + 1] == b'#' {
            let start = i + 2;
            if start < n && (b[start] == b'_' || b[start].is_ascii_alphabetic()) {
                let mut j = start + 1;
                while j < n && (b[j] == b'_' || b[j].is_ascii_alphanumeric()) {
                    j += 1;
                }
                out.push((line, Tok::Ident(&src[start..j])));
                i = j;
                continue;
            }
        }
        if c == b'_' || c.is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < n && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            out.push((line, Tok::Ident(&src[start..i])));
            continue;
        }
        // Punctuation
        if c == b':' && i + 1 < n && b[i + 1] == b':' {
            out.push((line, Tok::ColonColon));
            i += 2;
        } else {
            let tok = match c {
                b'.' => Tok::Dot,
                b'*' => Tok::Star,
                b'!' => Tok::Bang,
                b'(' => Tok::LParen,
                b')' => Tok::RParen,
                b'[' => Tok::LBracket,
                b']' => Tok::RBracket,
                b'#' => Tok::Hash,
                _ => Tok::Other,
            };
            out.push((line, tok));
            i += 1;
        }
    }
    out
}

/// Pre-parse safe-Rust source scanner enforcing `#![forbid(unsafe_code)]` and sandbox boundaries
/// on every `.rs` file of a source driver before the compiler sees a token.
pub fn scan_safe_rust_source(file: &str, src: &str) -> Result<(), SourceSafetyError> {
    let toks = lex_rust_tokens(src);
    let len = toks.len();
    let fail = |line: usize, construct: &str| {
        Err(SourceSafetyError::ForbiddenSyntax { file: file.to_string(), line, construct: construct.to_string() })
    };

    let mut i = 0usize;
    while i < len {
        let (line, ref tok) = toks[i];
        match tok {
            // Attributes: `#[...]` and `#![...]`
            Tok::Hash => {
                let mut j = i + 1;
                if j < len && toks[j].1 == Tok::Bang {
                    j += 1;
                }
                if j < len && toks[j].1 == Tok::LBracket {
                    let start = j + 1;
                    let mut depth = 1usize;
                    let mut k = start;
                    while k < len && depth > 0 {
                        match toks[k].1 {
                            Tok::LBracket => depth += 1,
                            Tok::RBracket => depth -= 1,
                            _ => {}
                        }
                        k += 1;
                    }
                    let inner = &toks[start..k.saturating_sub(1)];
                    if let Some((attr_line, Tok::Ident(attr))) = inner.first() {
                        if matches!(*attr, "no_mangle" | "export_name" | "link" | "link_section" | "link_name" | "naked" | "used") {
                            return fail(*attr_line, &alloc::format!("#[{attr}]"));
                        }
                        // Forbid weakening the unsafe_code lint via allow/warn/expect.
                        if matches!(*attr, "allow" | "warn" | "expect")
                            && inner.iter().any(|(_, t)| matches!(t, Tok::Ident("unsafe_code")))
                        {
                            return fail(*attr_line, &alloc::format!("#[{attr}(unsafe_code)]"));
                        }
                    }
                    i = k;
                    continue;
                }
            }
            Tok::Ident("unsafe") => {
                return fail(line, "unsafe");
            }
            Tok::Ident("extern") => {
                // Allow only `extern crate alloc;` and `extern crate core;`.
                let allowed_extern_crate = i + 2 < len
                    && toks[i + 1].1 == Tok::Ident("crate")
                    && matches!(toks[i + 2].1, Tok::Ident("alloc" | "core"));
                if !allowed_extern_crate {
                    return fail(line, "extern");
                }
            }
            Tok::Ident("static") => {
                if i + 1 < len && toks[i + 1].1 == Tok::Ident("mut") {
                    return fail(line, "static mut");
                }
            }
            Tok::Ident("union") => {
                // Weak keyword: only reject item declarations `union Name` (not `.union(` or `fn union(`).
                let preceded_by_member_or_fn = i > 0 && matches!(toks[i - 1].1, Tok::Dot | Tok::ColonColon | Tok::Ident("fn"));
                let followed_by_ident = i + 1 < len && matches!(toks[i + 1].1, Tok::Ident(_));
                if !preceded_by_member_or_fn && followed_by_ident {
                    return fail(line, "union");
                }
            }
            Tok::Star => {
                if i + 1 < len {
                    match toks[i + 1].1 {
                        Tok::Ident("const") => return fail(line, "*const"),
                        Tok::Ident("mut") => return fail(line, "*mut"),
                        _ => {}
                    }
                }
            }
            Tok::Ident(name) => {
                // Forbidden macros that reach assembly or host environment/files.
                if i + 1 < len
                    && toks[i + 1].1 == Tok::Bang
                    && matches!(*name, "asm" | "global_asm" | "naked_asm" | "include" | "include_str" | "include_bytes" | "env" | "option_env")
                {
                    return fail(line, &alloc::format!("{name}!"));
                }
                // Forbidden interior-mutability raw escape.
                if *name == "UnsafeCell" {
                    return fail(line, "UnsafeCell");
                }
                // Forbidden qualified std/core raw-access paths.
                if i >= 2 && toks[i - 1].1 == Tok::ColonColon {
                    if let Tok::Ident(parent) = toks[i - 2].1 {
                        let bad_pair = matches!(
                            (parent, *name),
                            ("std", "fs" | "net" | "process" | "os" | "ffi" | "ptr" | "arch" | "alloc" | "relax")
                                | ("core", "ptr" | "arch" | "intrinsics")
                                | ("alloc", "alloc")
                                | ("mem", "transmute" | "transmute_copy")
                        );
                        if bad_pair {
                            return fail(line, &alloc::format!("{parent}::{name}"));
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// Verifies a source driver against `policy` before the compiler parses a token.
///
/// Rules:
/// - USB drivers (`manifest.is_usb_driver()`) are ALWAYS sandboxed in 100% safe Rust, regardless
///   of `policy`, `allow_unsafe`, or privileged test markers.
/// - Under [`SandboxPolicy::EnforceSafe`] (the default), every driver must be 100% safe Rust and
///   must not claim `allow_unsafe = true`.
/// - Under [`SandboxPolicy::AllowPrivilegedTestOptOut`], a non-USB driver with
///   `allow_unsafe = true` and `caps = ["unsafe", ...]` (and, when required, the source marker
///   [`PRIVILEGED_UNSAFE_TEST_MARKER`]) returns [`DriverExecutionMode::PrivilegedUnsafeOptOut`].
pub fn verify_driver_safety(
    policy: SandboxPolicy,
    manifest: &DriverManifest,
    files: &[(&str, &[u8])],
) -> Result<DriverExecutionMode, SourceSafetyError> {
    let mut rs_sources: Vec<(&str, &str)> = Vec::new();
    for &(path, bytes) in files {
        if path.ends_with(".rs") {
            let text = core::str::from_utf8(bytes).map_err(|_| SourceSafetyError::InvalidUtf8 { file: path.to_string() })?;
            rs_sources.push((path, text));
        }
    }

    // USB drivers can NEVER opt out of safe Rust sandboxing.
    if manifest.is_usb_driver() {
        if manifest.allow_unsafe || manifest.has_cap(DriverCap::UnsafeCode) {
            return Err(SourceSafetyError::UsbUnsafeForbidden);
        }
        for (path, text) in &rs_sources {
            scan_safe_rust_source(path, text)?;
        }
        return Ok(DriverExecutionMode::SandboxedSafe);
    }

    // Filesystem drivers can NEVER opt out of safe Rust sandboxing.
    if manifest.is_fs_driver() {
        if manifest.allow_unsafe || manifest.has_cap(DriverCap::UnsafeCode) {
            return Err(SourceSafetyError::FsUnsafeForbidden);
        }
        for (path, text) in &rs_sources {
            scan_safe_rust_source(path, text)?;
        }
        return Ok(DriverExecutionMode::SandboxedSafe);
    }

    // Non-USB drivers: check whether privileged test opt-out applies.
    match policy {
        SandboxPolicy::EnforceSafe => {
            // Scan source first so concrete `unsafe` violations report the exact line.
            for (path, text) in &rs_sources {
                scan_safe_rust_source(path, text)?;
            }
            if manifest.allow_unsafe || manifest.has_cap(DriverCap::UnsafeCode) {
                return Err(SourceSafetyError::UnsafeManifestNotPermitted);
            }
            Ok(DriverExecutionMode::SandboxedSafe)
        }
        SandboxPolicy::AllowPrivilegedTestOptOut { require_source_marker } => {
            if manifest.allow_unsafe && manifest.has_cap(DriverCap::UnsafeCode) {
                let has_marker = !require_source_marker
                    || rs_sources.iter().any(|(_, text)| text.contains(PRIVILEGED_UNSAFE_TEST_MARKER));
                if has_marker {
                    return Ok(DriverExecutionMode::PrivilegedUnsafeOptOut);
                }
                return Err(SourceSafetyError::UnsafeManifestNotPermitted);
            }
            for (path, text) in &rs_sources {
                scan_safe_rust_source(path, text)?;
            }
            if manifest.allow_unsafe {
                return Err(SourceSafetyError::UnsafeManifestNotPermitted);
            }
            Ok(DriverExecutionMode::SandboxedSafe)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn pci(vendor: u16, device: u16, class: u8, subclass: u8) -> PciDeviceDesc {
        PciDeviceDesc { vendor_id: vendor, device_id: device, class, subclass, ..Default::default() }
    }

    #[test]
    fn driver_manifest_parse_pci_dtb_roles_and_caps() {
        let text = r#"
# a driver for two kinds of bridge
[driver]
name = "pci_probe"
version = "1.2.0"
root = "src/lib.rs"
probe = "driver_probe"
remove = "driver_remove"   # optional
deps = ["makepados_driver_api"]
pci = ["8086:29c0", "10ee:*"]
pci_class = "06:04"
dtb = "rockchip,rk3399-pcie"
role = ["boot_diag", "pci_bus"]
allow_unsafe = true
caps = ["unsafe", "pci", "mmio", "dma", "irq", "fpga"]
stage = "both"
signer = "makepad-dev-1"
signature = "00ff"
"#;
        let m = parse_driver_manifest(text, "/drivers/pci_probe/").unwrap();
        assert_eq!(m.name, "pci_probe");
        assert_eq!(m.version, "1.2.0");
        assert_eq!(m.root_src, "/drivers/pci_probe/src/lib.rs", "a relative root is taken from the driver's folder");
        assert_eq!((m.entry_probe.as_str(), m.entry_remove.as_deref()), ("driver_probe", Some("driver_remove")));
        assert_eq!(m.deps, ["makepados_driver_api"]);
        assert_eq!(
            m.matches,
            [
                HardwareMatch::PciId { vendor: 0x8086, device: 0x29c0 },
                HardwareMatch::PciId { vendor: 0x10ee, device: PCI_ANY_DEVICE },
                HardwareMatch::PciClass { class: 0x06, subclass: 0x04 },
                HardwareMatch::DtbCompatible("rockchip,rk3399-pcie".into()),
                HardwareMatch::PlatformRole("boot_diag".into()),
                HardwareMatch::PlatformRole("pci_bus".into()),
            ],
            "match rules in manifest order"
        );
        assert!(m.allow_unsafe);
        assert_eq!(m.capabilities, [DriverCap::UnsafeCode, DriverCap::Pci, DriverCap::Mmio, DriverCap::Dma, DriverCap::Irq, DriverCap::Fpga]);
        assert_eq!(m.load_stage, LoadStage::Both);
        assert!(m.load_stage.at_boot() && m.load_stage.on_hotplug());
        assert_eq!((m.signer_key_id.as_deref(), m.signature_hex.as_deref()), (Some("makepad-dev-1"), Some("00ff")));

        // defaults: boot stage, no unsafe, unsigned; an absolute root stays as it is
        let m = parse_driver_manifest("name = \"a\"\nroot = \"/x/lib.rs\"\nprobe = \"p\"\nrole = \"always\"\n", "/drivers/a").unwrap();
        assert_eq!((m.load_stage, m.allow_unsafe, m.signature_hex.is_none(), m.root_src.as_str()), (LoadStage::Boot, false, true, "/x/lib.rs"));

        // refusals, each with the line or the field that is wrong
        let bad = [
            ("name = \"a\"\nroot = \"l.rs\"\nprobe = \"p\"\n", "no match rule"),
            ("name = \"a\"\nroot = \"l.rs\"\nprobe = \"p\"\npci = \"10ee\"\n", "not vendor:device"),
            ("name = \"a\"\nroot = \"l.rs\"\nprobe = \"p\"\npci = \"10eeg:1\"\n", "PCI vendor"),
            ("name = \"a\"\nroot = \"l.rs\"\nprobe = \"p\"\nrole = \"x\"\ncaps = [\"unsafe\"]\n", "without `allow_unsafe"),
            ("name = \"a\"\nroot = \"../l.rs\"\nprobe = \"p\"\nrole = \"x\"\n", "leaves the driver's folder"),
            ("name = \"a\"\nroot = \"l.rs\"\nprobe = \"p q\"\nrole = \"x\"\n", "not a function name"),
            ("name = \"a\"\nroot = \"l.rs\"\nprobe = \"p\"\nrole = \"x\"\nstage = \"later\"\n", "stage `later`"),
            ("name = \"a\"\nroot = \"l.rs\"\nprobe = \"p\"\nrole = \"x\"\nsignature = \"00\"\n", "come together"),
            ("name = \"a\"\nname = \"b\"\n", "given twice"),
            ("name = \"a\"\nflavour = \"b\"\n", "unknown key"),
            ("name = a\n", "quoted string"),
        ];
        for (text, want) in bad {
            let e = parse_driver_manifest(text, "/drivers/a").unwrap_err();
            assert!(format!("{e}").contains(want), "{text:?} gave {e}, expected it to say {want:?}");
        }
    }

    #[test]
    fn driver_matcher_selects_only_present_hardware() {
        let manifest = |name: &str, rules: &str| parse_driver_manifest(&format!("name = \"{name}\"\nroot = \"src/lib.rs\"\nprobe = \"driver_probe\"\n{rules}\n"), "/drivers/x").unwrap();
        let catalog = [
            manifest("virtio_host_bridge", "pci = \"1af4:*\"\npci_class = \"06:00\""),
            manifest("xilinx_xdma", "pci = \"10ee:7022\""),
            manifest("rk3399_pcie", "dtb = \"rockchip,rk3399-pcie\""),
            manifest("absent_dummy", "pci = \"dead:beef\""),
            manifest("boot_diag", "role = \"boot_diag\""),
        ];
        // a KVM x86 machine: a host bridge, a VirtIO block device, no DTB, the boot_diag role
        let kvm = HardwareInventory { pci: alloc::vec![pci(0x8086, 0x29c0, 0x06, 0x00), pci(0x1af4, 0x1042, 0x01, 0x00)], usb: Vec::new(), dtb_compatibles: Vec::new(), roles: alloc::vec!["boot_diag".into()] };
        let picked: Vec<&str> = catalog.iter().filter(|m| m.matches_inventory(&kvm)).map(|m| m.name.as_str()).collect();
        assert_eq!(picked, ["virtio_host_bridge", "boot_diag"], "only drivers for present hardware on the KVM machine");

        // an RK3399 board with the Xilinx endpoint up: the DTB driver and the XDMA driver
        let rk = HardwareInventory { pci: alloc::vec![pci(0x10ee, 0x7022, 0x05, 0x80)], usb: Vec::new(), dtb_compatibles: alloc::vec!["rockchip,rk3399-pcie".into()], roles: Vec::new() };
        let picked: Vec<&str> = catalog.iter().filter(|m| m.matches_inventory(&rk)).map(|m| m.name.as_str()).collect();
        assert_eq!(picked, ["xilinx_xdma", "rk3399_pcie"], "only drivers for present hardware on the RK3399 board");

        // nothing present: nothing picked, `always` excepted
        let empty = HardwareInventory::default();
        assert!(catalog.iter().all(|m| !m.matches_inventory(&empty)), "no driver matches an empty machine");
        assert!(manifest("any", "role = \"always\"").matches_inventory(&empty), "role `always` matches every machine");

        // a device that appears: an exact rule and a vendor-wide rule match it, others do not
        let fpga = HardwareMatch::PciId { vendor: 0x10ee, device: 0x7022 };
        assert!(catalog[1].matches_device(&fpga), "the exact rule matches the appearing device");
        assert!(manifest("xilinx_any", "pci = \"10ee:*\"").matches_device(&fpga), "a vendor-wide rule matches the appearing device");
        assert!(!catalog[3].matches_device(&fpga) && !catalog[2].matches_device(&fpga), "other drivers ignore the appearing device");
    }

    #[test]
    fn driver_trust_gate_enforces_signing_policy() {
        // the test's stand-in for a signature scheme: SHA-256 over a per-key secret and the
        // digest (the gate only asks the hook)
        let secret = |key: &str| -> Option<&'static [u8]> { (key == "makepad-dev-1").then_some(b"dev-key-1-secret") };
        let sign = |key: &str, digest: &[u8; 32]| {
            let mut h = Sha256::new();
            h.update(secret(key).unwrap());
            h.update(digest);
            h.finalize()
        };
        let verify = move |key: &str, digest: &[u8; 32], sig: &[u8]| {
            secret(key).is_some_and(|s| {
                let mut h = Sha256::new();
                h.update(s);
                h.update(digest);
                h.finalize()[..] == *sig
            })
        };
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let lib = b"pub unsafe fn driver_probe() -> u64 { 1 }\n".to_vec();
        let unsigned_raw = "name = \"d\"\nroot = \"src/lib.rs\"\nprobe = \"driver_probe\"\nrole = \"always\"\nallow_unsafe = true\n".to_string();
        let unsigned = parse_driver_manifest(&unsigned_raw, "/drivers/d").unwrap();
        let digest = compute_driver_tree_digest(unsigned_raw.as_bytes(), &[("src/lib.rs", &lib)]);

        // unsigned: allowed in development, refused when signatures are required
        assert_eq!(verify_driver_trust(TrustPolicy::DevAllowUnsigned, &unsigned, &digest, &verify), Ok(TrustVerdict::UnsignedDevAllowed));
        assert_eq!(verify_driver_trust(TrustPolicy::RequireSigned, &unsigned, &digest, &verify), Err(TrustError::UnsignedDriverRefused));

        // signed: the digest covers the manifest without its signature line, so signing does not
        // change what is signed
        let signed_base = format!("{unsigned_raw}signer = \"makepad-dev-1\"\n");
        let tree = compute_driver_tree_digest(signed_base.as_bytes(), &[("src/lib.rs", &lib)]);
        let signed_raw = format!("{signed_base}signature = \"{}\"\n", hex(&sign("makepad-dev-1", &tree)));
        assert_eq!(compute_driver_tree_digest(signed_raw.as_bytes(), &[("src/lib.rs", &lib)]), tree, "the signature line is not part of the digest");
        let signed = parse_driver_manifest(&signed_raw, "/drivers/d").unwrap();
        for policy in [TrustPolicy::RequireSigned, TrustPolicy::DevAllowUnsigned] {
            assert_eq!(verify_driver_trust(policy, &signed, &tree, &verify), Ok(TrustVerdict::Signed { key_id: "makepad-dev-1".into() }), "{policy:?} accepts the valid signature");
        }

        // one byte of source changed: the digest changes and the signature fails, in both modes
        let mut tampered_lib = lib.clone();
        tampered_lib[38] = b'2';
        let tampered = compute_driver_tree_digest(signed_raw.as_bytes(), &[("src/lib.rs", &tampered_lib)]);
        assert_ne!(tampered, tree, "a 1-byte source edit changes the digest");
        for policy in [TrustPolicy::RequireSigned, TrustPolicy::DevAllowUnsigned] {
            assert_eq!(verify_driver_trust(policy, &signed, &tampered, &verify), Err(TrustError::BadSignature { key_id: "makepad-dev-1".into() }), "{policy:?} refuses the tampered tree");
        }
        // a manifest edit, a renamed file, a file added: all change the digest
        let manifest_edit = signed_raw.replace("always", "boot_diag");
        assert_ne!(compute_driver_tree_digest(manifest_edit.as_bytes(), &[("src/lib.rs", &lib)]), tree, "a manifest edit changes the digest");
        assert_ne!(compute_driver_tree_digest(signed_raw.as_bytes(), &[("src/main.rs", &lib)]), tree, "a renamed file changes the digest");
        assert_ne!(compute_driver_tree_digest(signed_raw.as_bytes(), &[("src/lib.rs", &lib), ("src/x.rs", b"")]), tree, "an added file changes the digest");
        // file order does not matter
        let two = compute_driver_tree_digest(b"m", &[("a", b"1"), ("b", b"2")]);
        assert_eq!(compute_driver_tree_digest(b"m", &[("b", b"2"), ("a", b"1")]), two, "the digest takes files in path order");

        // an unknown key and a malformed signature are refused in development too
        let wrong_key = parse_driver_manifest(&signed_raw.replace("makepad-dev-1", "someone-else"), "/drivers/d").unwrap();
        assert_eq!(verify_driver_trust(TrustPolicy::DevAllowUnsigned, &wrong_key, &tree, &verify), Err(TrustError::BadSignature { key_id: "someone-else".into() }));
        let mut malformed = signed.clone();
        malformed.signature_hex = Some("zz".into());
        assert_eq!(verify_driver_trust(TrustPolicy::DevAllowUnsigned, &malformed, &tree, &verify), Err(TrustError::MalformedSignature));
    }

    #[test]
    fn usb_manifest_matching_and_sandbox_safety_gate() {
        let usb_manifest = parse_driver_manifest(
            r#"
name = "usb_hid_kbd"
version = "0.1.0"
root = "src/lib.rs"
probe = "driver_probe"
remove = "driver_remove"
deps = ["makepados_driver_api"]
usb = ["046d:c52b", "1234:*"]
usb_class = "03:01:*"
caps = ["usb", "input"]
stage = "hotplug"
"#,
            "/drivers/usb_hid_kbd",
        )
        .unwrap();
        assert!(usb_manifest.is_usb_driver());
        assert!(!usb_manifest.allow_unsafe);
        assert!(usb_manifest.has_cap(DriverCap::Usb));
        assert!(usb_manifest.matches_device(&HardwareMatch::UsbId { vendor: 0x046d, product: 0xc52b }));
        assert!(usb_manifest.matches_device(&HardwareMatch::UsbId { vendor: 0x1234, product: 0x9999 }));
        assert!(usb_manifest.matches_device(&HardwareMatch::UsbClass { class: 3, subclass: 1, protocol: 2 }));
        assert!(!usb_manifest.matches_device(&HardwareMatch::UsbClass { class: 8, subclass: 6, protocol: 0x50 }));

        let mut inv = HardwareInventory::default();
        inv.usb.push(UsbDeviceIdent { vendor: 0x046d, product: 0xc52b, class: 3, subclass: 1, protocol: 1 });
        assert!(usb_manifest.matches_inventory(&inv));

        // Clean safe-Rust driver (including `#![forbid(unsafe_code)]`, comments and raw strings
        // mentioning `unsafe`, `.union()` method call, `extern crate alloc;`) is ACCEPTED.
        let clean_safe_src = br##"
#![forbid(unsafe_code)]
extern crate alloc;
// Note: unsafe { *ptr } inside a comment is ignored.
/* nested /* unsafe fn fake() {} */ comment */
pub fn driver_probe() -> u64 {
    let note = "unsafe { core::ptr::null() }";
    let raw = r#"unsafe impl Foo for Bar {}"#;
    let ch = 'u';
    let flags = 0u32;
    let _ = (note.len(), raw.len(), ch, flags);
    fn union_demo(x: u32) -> u32 { x }
    let _ = union_demo(1);
    0x1
}
"##;
        assert_eq!(
            verify_driver_safety(SandboxPolicy::EnforceSafe, &usb_manifest, &[("src/lib.rs", clean_safe_src)]),
            Ok(DriverExecutionMode::SandboxedSafe),
            "clean safe USB driver passes sandbox gate"
        );

        // Untrusted / USB driver with any forbidden unsafe construct is REJECTED.
        let hostile_cases: [(&[u8], &str); 16] = [
            (b"pub fn driver_probe() -> u64 { unsafe { 1 } }", "unsafe"),
            (b"pub unsafe fn driver_probe() -> u64 { 1 }", "unsafe"),
            (b"unsafe impl Send for Foo {}", "unsafe"),
            (b"extern \"C\" { fn evil(); }", "extern"),
            (b"static mut GLOBAL: u32 = 0;", "static mut"),
            (b"pub union Pun { a: u64, b: *const u8 }", "union"),
            (b"fn f(p: *const u8) -> usize { p as usize }", "*const"),
            (b"fn f(p: *mut u32) -> usize { p as usize }", "*mut"),
            (b"fn f() { core::arch::asm!(\"nop\"); }", "core::arch"),
            (b"fn f() { asm!(\"nop\"); }", "asm!"),
            (b"#[no_mangle] pub fn driver_probe() -> u64 { 0 }", "#[no_mangle]"),
            (b"#[allow(unsafe_code)] pub fn driver_probe() -> u64 { 0 }", "#[allow(unsafe_code)]"),
            (b"#[warn(unsafe_code)] pub fn driver_probe() -> u64 { 0 }", "#[warn(unsafe_code)]"),
            (b"fn f() { let _ = core::mem::transmute::<u32, f32>; }", "mem::transmute"),
            (b"fn f() { let _ = std::fs::read(\"/etc/passwd\"); }", "std::fs"),
            (b"fn f() { let _ = include_bytes!(\"/secret\"); }", "include_bytes!"),
        ];
        for (src, want) in hostile_cases {
            let err = verify_driver_safety(SandboxPolicy::EnforceSafe, &usb_manifest, &[("src/lib.rs", src)])
                .expect_err("hostile driver must be refused");
            assert!(
                format!("{err}").contains(want),
                "source {:?} gave `{err}`, expected `{want}`",
                core::str::from_utf8(src).unwrap()
            );
        }

        // USB driver declaring `allow_unsafe = true` is ALWAYS rejected, even under privileged test policy.
        let usb_unsafe_manifest = parse_driver_manifest(
            "name = \"usb_bad\"\nroot = \"src/lib.rs\"\nprobe = \"p\"\nusb = \"046d:c52b\"\nallow_unsafe = true\ncaps = [\"unsafe\", \"usb\"]\n",
            "/drivers/usb_bad",
        )
        .unwrap();
        let marked_unsafe = format!("// {PRIVILEGED_UNSAFE_TEST_MARKER}\npub fn p() -> u64 {{ unsafe {{ 1 }} }}\n");
        assert_eq!(
            verify_driver_safety(
                SandboxPolicy::AllowPrivilegedTestOptOut { require_source_marker: true },
                &usb_unsafe_manifest,
                &[("src/lib.rs", marked_unsafe.as_bytes())],
            ),
            Err(SourceSafetyError::UsbUnsafeForbidden),
            "USB drivers can never opt out of safe Rust sandboxing"
        );

        // Non-USB driver with `unsafe` + `allow_unsafe = true` + `caps = ["unsafe"]`:
        // - refused under default EnforceSafe,
        // - refused under AllowPrivilegedTestOptOut(require_source_marker: true) without marker,
        // - allowed ONLY with the explicit privileged test marker when host opts in.
        let pci_unsafe_manifest = parse_driver_manifest(
            "name = \"pci_test\"\nroot = \"src/lib.rs\"\nprobe = \"p\"\npci = \"10ee:7022\"\nallow_unsafe = true\ncaps = [\"unsafe\", \"pci\"]\n",
            "/drivers/pci_test",
        )
        .unwrap();
        let unmarked_unsafe = b"pub fn p() -> u64 { unsafe { 1 } }\n";
        assert!(verify_driver_safety(SandboxPolicy::EnforceSafe, &pci_unsafe_manifest, &[("src/lib.rs", unmarked_unsafe)]).is_err());
        assert_eq!(
            verify_driver_safety(
                SandboxPolicy::AllowPrivilegedTestOptOut { require_source_marker: true },
                &pci_unsafe_manifest,
                &[("src/lib.rs", unmarked_unsafe)],
            ),
            Err(SourceSafetyError::UnsafeManifestNotPermitted)
        );
        assert_eq!(
            verify_driver_safety(
                SandboxPolicy::AllowPrivilegedTestOptOut { require_source_marker: true },
                &pci_unsafe_manifest,
                &[("src/lib.rs", marked_unsafe.as_bytes())],
            ),
            Ok(DriverExecutionMode::PrivilegedUnsafeOptOut)
        );
    }

    #[test]
    fn fs_manifest_matching_and_unconditional_sandbox_ok() {
        let fs_manifest = parse_driver_manifest(
            r#"
[driver]
name = "fs_fat"
version = "0.1.0"
root = "src/driver_entry.rs"
probe = "driver_probe"
remove = "driver_remove"
deps = ["makepados_driver_api", "fs_common", "makepados_fs_api"]
fs = ["fat12", "fat16", "fat32"]
allow_unsafe = false
caps = ["storage"]
stage = "hotplug"
"#,
            "/drivers/fs_fat",
        )
        .unwrap();
        assert!(fs_manifest.is_fs_driver());
        assert!(!fs_manifest.is_usb_driver());
        assert!(fs_manifest.load_stage.on_hotplug() && !fs_manifest.load_stage.at_boot());
        assert!(fs_manifest.matches_device(&HardwareMatch::FsKind("fat12".into())));
        assert!(fs_manifest.matches_device(&HardwareMatch::FsKind("fat16".into())));
        assert!(fs_manifest.matches_device(&HardwareMatch::FsKind("fat32".into())));
        assert!(!fs_manifest.matches_device(&HardwareMatch::FsKind("ntfs".into())));
        assert!(!fs_manifest.matches_inventory(&HardwareInventory::default()));

        // Invalid `fs` values are rejected cleanly.
        assert!(parse_driver_manifest("name = \"f\"\nroot = \"l.rs\"\nprobe = \"p\"\nfs = \"\"\n", "/drivers/f").is_err());
        assert!(parse_driver_manifest("name = \"f\"\nroot = \"l.rs\"\nprobe = \"p\"\nfs = \"FAT32\"\n", "/drivers/f").is_err());

        // Safe FS driver source passes.
        let safe_src = b"#![forbid(unsafe_code)]\nextern crate alloc;\npub fn driver_probe() -> u64 { 1 }\n";
        assert_eq!(
            verify_driver_safety(SandboxPolicy::EnforceSafe, &fs_manifest, &[("src/driver_entry.rs", safe_src)]),
            Ok(DriverExecutionMode::SandboxedSafe)
        );

        // FS driver declaring `allow_unsafe = true` is ALWAYS rejected with FsUnsafeForbidden,
        // even under AllowPrivilegedTestOptOut with the privileged test marker!
        let fs_unsafe = parse_driver_manifest(
            "name = \"fs_bad\"\nroot = \"src/driver_entry.rs\"\nprobe = \"p\"\nfs = \"ext4\"\nallow_unsafe = true\ncaps = [\"unsafe\", \"storage\"]\n",
            "/drivers/fs_bad",
        )
        .unwrap();
        let marked_unsafe = format!("// {PRIVILEGED_UNSAFE_TEST_MARKER}\npub fn p() -> u64 {{ unsafe {{ 1 }} }}\n");
        assert_eq!(
            verify_driver_safety(
                SandboxPolicy::AllowPrivilegedTestOptOut { require_source_marker: false },
                &fs_unsafe,
                &[("src/driver_entry.rs", marked_unsafe.as_bytes())],
            ),
            Err(SourceSafetyError::FsUnsafeForbidden)
        );
        assert_eq!(
            verify_driver_safety(
                SandboxPolicy::AllowPrivilegedTestOptOut { require_source_marker: true },
                &fs_unsafe,
                &[("src/driver_entry.rs", marked_unsafe.as_bytes())],
            ),
            Err(SourceSafetyError::FsUnsafeForbidden)
        );

        // FS driver with `allow_unsafe = false` but sneaking `unsafe` in source is rejected.
        let sneaky = b"pub fn driver_probe() -> u64 { unsafe { 1 } }\n";
        assert!(matches!(
            verify_driver_safety(SandboxPolicy::EnforceSafe, &fs_manifest, &[("src/driver_entry.rs", sneaky)]),
            Err(SourceSafetyError::ForbiddenSyntax { .. })
        ));
    }
}
