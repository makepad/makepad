//! MakepadOS Apple Silicon installer: inspects the Mac, stages the stage-1 image on a dedicated
//! volume and prints the one-time 1TR `go.sh` command.
//!
//! Safety rules, checked in code and tested:
//! - only Apple's own tools run (`diskutil`, `sysctl`, `bless`, `sw_vers`), by absolute path, and
//!   only read-only verbs; the one exception is `prepare --create-stub-guide --apply-volume`,
//!   which adds a new APFS volume after the volume name is typed back;
//! - the booted volume group, `Macintosh HD`, `Preboot`, `Recovery`, `VM`, `Update`, `xART` and
//!   `Hardware` are never a target, by name, by role or by volume group;
//! - nothing here deletes anything: `uninstall` prints the removal steps.
use crate::install_script::{go_cmd, kmutil_macho, kmutil_raw, manifest, readme, script, v17_script, ScriptIdentity, SCRIPT, V17_SCRIPT};
use crate::{input, output, Result};
use makepad_os_apple_core::apple_macho::{identify_stage1, pack_stage1_with_kernel, validate_stage1, Stage1Format, STAGE1_HEADER_PAD};
use makepad_os_apple_core::apple_silicon::{AppleGen, AppleTier, APPLE_SOC_TABLE};
use makepad_os_core::ota::Sha256;
use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_VOLUME: &str = "MakepadOS-Boot";
pub const STAGE1_BIN: &str = "makepad-stage1.bin";
pub const STAGE1_MACHO: &str = "makepad-stage1.macho";
pub const MANIFEST: &str = "makepad-install-manifest.txt";
pub const README: &str = "README-1TR.txt";
/// A minimal macOS stub install, which `kmutil` needs for the volume's LocalPolicy.
pub const STUB_MIN_GIB: u64 = 20;

const PROTECTED_NAMES: &[&str] =
    &["macintosh hd", "macintosh hd - data", "preboot", "recovery", "vm", "update", "xart", "iscpreboot", "hardware"];
const PROTECTED_ROLES: &[&str] = &["Preboot", "Recovery", "VM", "Update", "xART", "Hardware"];
const TOOLS: &[&str] = &["/usr/sbin/diskutil", "/usr/sbin/sysctl", "/usr/sbin/bless", "/usr/bin/sw_vers"];

macro_rules! say {
    ($out:expr) => { writeln!($out).map_err(|e| e.to_string())? };
    ($out:expr, $($t:tt)*) => { writeln!($out, $($t)*).map_err(|e| e.to_string())? };
}

// ---------------------------------------------------------------------------------------------
// XML property lists (the `-plist` output of diskutil)

#[derive(Clone, Debug, PartialEq)]
pub enum Plist {
    Dict(Vec<(String, Plist)>),
    Array(Vec<Plist>),
    Str(String),
    Int(i128),
    Bool(bool),
    /// `<real>`, `<date>`, `<data>`: kept as their text.
    Other(String),
}

impl Plist {
    pub fn get(&self, key: &str) -> Option<&Plist> {
        let Plist::Dict(entries) = self else { return None };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    pub fn str(&self, key: &str) -> Option<&str> {
        if let Some(Plist::Str(s)) = self.get(key) { Some(s) } else { None }
    }
    pub fn u64(&self, key: &str) -> Option<u64> {
        if let Some(Plist::Int(v)) = self.get(key) { u64::try_from(*v).ok() } else { None }
    }
    pub fn array(&self, key: &str) -> &[Plist] {
        if let Some(Plist::Array(items)) = self.get(key) { items } else { &[] }
    }
}

/// Plists from diskutil nest five levels; the bound only protects the stack from hostile input.
const PLIST_MAX_DEPTH: usize = 64;

struct XmlCursor<'a> {
    s: &'a str,
    at: usize,
}

impl<'a> XmlCursor<'a> {
    /// The next tag: `(name, closing, self_closing)`, skipping `<?...?>`, `<!...>` and comments.
    fn tag(&mut self) -> Result<(&'a str, bool, bool)> {
        loop {
            let rest = self.s[self.at..].trim_start();
            self.at = self.s.len() - rest.len();
            if !rest.starts_with('<') {
                return Err(format!("plist: expected a tag at byte {}", self.at));
            }
            if rest.starts_with("<!--") {
                self.at += rest.find("-->").ok_or("plist: unterminated comment")? + 3;
                continue;
            }
            let end = rest.find('>').ok_or("plist: unterminated tag")?;
            self.at += end + 1;
            let inner = &rest[1..end];
            if inner.starts_with('?') || inner.starts_with('!') {
                continue;
            }
            let (closing, self_closing) = (inner.starts_with('/'), inner.ends_with('/'));
            let name = inner.trim_matches('/').split_whitespace().next().unwrap_or("");
            return Ok((name, closing, self_closing));
        }
    }

    /// Text up to `</name>`, with entities decoded.
    fn text(&mut self, name: &str) -> Result<String> {
        let close = format!("</{name}>");
        let rest = &self.s[self.at..];
        let end = rest.find(&close).ok_or_else(|| format!("plist: missing {close}"))?;
        self.at += end + close.len();
        decode_entities(&rest[..end])
    }

    fn value(&mut self, depth: usize) -> Result<Plist> {
        if depth > PLIST_MAX_DEPTH {
            return Err("plist: nested too deeply".into());
        }
        let (name, closing, empty) = self.tag()?;
        if closing {
            return Err(format!("plist: unexpected </{name}>"));
        }
        Ok(match (name, empty) {
            ("true", true) => Plist::Bool(true),
            ("false", true) => Plist::Bool(false),
            ("dict", true) => Plist::Dict(Vec::new()),
            ("array", true) => Plist::Array(Vec::new()),
            ("string" | "real" | "date" | "data" | "integer", true) => Plist::Str(String::new()),
            ("string", false) => Plist::Str(self.text("string")?),
            ("integer", false) => {
                let t = self.text("integer")?;
                Plist::Int(t.trim().parse().map_err(|_| format!("plist: bad integer {t:?}"))?)
            }
            ("real" | "date" | "data", false) => Plist::Other(self.text(name)?),
            ("array", false) => {
                let mut items = Vec::new();
                loop {
                    let save = self.at;
                    if let (n, true, _) = self.tag()? {
                        if n == "array" {
                            break Plist::Array(items);
                        }
                    }
                    self.at = save;
                    items.push(self.value(depth + 1)?);
                }
            }
            ("dict", false) => {
                let mut entries = Vec::new();
                loop {
                    match self.tag()? {
                        ("dict", true, _) => break Plist::Dict(entries),
                        ("key", false, false) => {
                            let key = self.text("key")?;
                            entries.push((key, self.value(depth + 1)?));
                        }
                        (n, ..) => return Err(format!("plist: expected <key> in <dict>, found <{n}>")),
                    }
                }
            }
            _ => return Err(format!("plist: unsupported <{name}>")),
        })
    }
}

fn decode_entities(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let end = rest[i..].find(';').ok_or("plist: unterminated entity")? + i;
        let code = match &rest[i + 1..end] {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        out.push(code.ok_or("plist: bad entity")?);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

pub fn parse_plist(xml: &str) -> Result<Plist> {
    let mut c = XmlCursor { s: xml, at: 0 };
    if c.tag()? != ("plist", false, false) {
        return Err("plist: expected <plist>".into());
    }
    let value = c.value(0)?;
    match c.tag()? {
        ("plist", true, _) => Ok(value),
        _ => Err("plist: expected </plist>".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// APFS inventory

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApfsVolume {
    pub device: String,
    pub name: String,
    pub uuid: String,
    pub roles: Vec<String>,
    pub used: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApfsContainer {
    pub reference: String,
    pub store: String,
    pub ceiling: u64,
    pub free: u64,
    pub volumes: Vec<ApfsVolume>,
}

fn parse_volume(v: &Plist) -> Result<ApfsVolume> {
    Ok(ApfsVolume {
        device: v.str("DeviceIdentifier").ok_or("apfs list: volume without DeviceIdentifier")?.into(),
        name: v.str("Name").unwrap_or("").into(),
        uuid: v.str("APFSVolumeUUID").unwrap_or("").into(),
        roles: v.array("Roles").iter().filter_map(|r| if let Plist::Str(s) = r { Some(s.clone()) } else { None }).collect(),
        used: v.u64("CapacityInUse").unwrap_or(0),
    })
}

/// `diskutil apfs list -plist`.
pub fn parse_apfs_list(xml: &str) -> Result<Vec<ApfsContainer>> {
    let root = parse_plist(xml)?;
    let Some(Plist::Array(list)) = root.get("Containers") else { return Err("apfs list: no Containers array".into()) };
    list.iter()
        .map(|c| {
            Ok(ApfsContainer {
                reference: c.str("ContainerReference").ok_or("apfs list: container without ContainerReference")?.into(),
                store: c.str("DesignatedPhysicalStore").unwrap_or("").into(),
                ceiling: c.u64("CapacityCeiling").unwrap_or(0),
                free: c.u64("CapacityFree").unwrap_or(0),
                volumes: c.array("Volumes").iter().map(parse_volume).collect::<Result<_>>()?,
            })
        })
        .collect()
}

/// The fields of `diskutil info -plist <volume>` the installer uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeInfo {
    pub device: String,
    pub name: String,
    pub container: String,
    pub group: String,
    pub uuid: String,
    pub mount_point: String,
    pub internal: bool,
}

pub fn parse_volume_info(xml: &str) -> Result<VolumeInfo> {
    let p = parse_plist(xml)?;
    let s = |k: &str| p.str(k).unwrap_or("").to_string();
    Ok(VolumeInfo {
        device: p.str("DeviceIdentifier").ok_or("diskutil info: no DeviceIdentifier")?.into(),
        name: s("VolumeName"),
        container: s("APFSContainerReference"),
        group: s("APFSVolumeGroupID"),
        uuid: s("VolumeUUID"),
        mount_point: s("MountPoint"),
        internal: p.get("Internal") == Some(&Plist::Bool(true)),
    })
}

fn is_protected_name(name: &str) -> bool {
    PROTECTED_NAMES.contains(&name.trim().to_lowercase().as_str())
}

/// Why `vol` must never be touched, if it must not. `boot` is `diskutil info -plist /`.
pub fn protected_reason(vol: &ApfsVolume, boot: Option<&VolumeInfo>) -> Option<&'static str> {
    if is_protected_name(&vol.name) {
        return Some("system volume name");
    }
    if vol.roles.iter().any(|r| PROTECTED_ROLES.contains(&r.as_str())) {
        return Some("system role");
    }
    let boot = boot?;
    // The booted system is a snapshot of its System volume (`disk3s1s1` of `disk3s1`).
    if boot.device == vol.device || boot.device.starts_with(&format!("{}s", vol.device)) {
        return Some("booted system");
    }
    // A volume group's id is its Data volume's UUID.
    let data_name = format!("{} - Data", boot.name);
    if vol.uuid == boot.uuid || (!boot.group.is_empty() && vol.uuid == boot.group) || vol.name.eq_ignore_ascii_case(&data_name) {
        return Some("booted volume group");
    }
    None
}

/// A volume name that is safe to put in a path, a shell command and a script.
pub fn check_volume_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > 255 || name.starts_with('.') || name != name.trim() {
        return Err(format!("unusable volume name {name:?}"));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.')) {
        return Err(format!("volume name {name:?}: use letters, digits, space, '-', '_' or '.'"));
    }
    if is_protected_name(name) {
        return Err(format!("refusing {name:?}: a macOS system volume is never a MakepadOS target"));
    }
    Ok(())
}

/// A `--target-volume` path: exactly `/Volumes/<name>`, never `/` or a system volume.
pub fn check_target_path(path: &str) -> Result<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("refusing the root volume /: MakepadOS never targets the booted system".into());
    }
    if trimmed.split('/').any(|c| c == ".." || c == ".") {
        return Err(format!("refusing {path:?}: relative components"));
    }
    let name = trimmed
        .strip_prefix("/Volumes/")
        .filter(|n| !n.contains('/'))
        .ok_or_else(|| format!("refusing {path:?}: the target must be a mounted volume, /Volumes/<name>"))?;
    check_volume_name(name)?;
    Ok(name.to_string())
}

// ---------------------------------------------------------------------------------------------
// Host inspection

fn tool(path: &str, args: &[&str]) -> Result<String> {
    if !TOOLS.contains(&path) {
        return Err(format!("{path} is not an allowed tool"));
    }
    let out = Command::new(path).args(args).output().map_err(|e| format!("{path}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{path} {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    String::from_utf8(out.stdout).map_err(|_| format!("{path}: output is not UTF-8"))
}

fn tool_line(path: &str, args: &[&str]) -> String {
    tool(path, args).map(|s| s.trim().to_string()).unwrap_or_else(|_| "unavailable".into())
}

/// The CPU brand string ("Apple", the generation, then an optional tier) -> (generation, tier).
pub fn soc_from_brand(brand: &str) -> Option<(AppleGen, AppleTier)> {
    let mut words = brand.split_whitespace().skip_while(|w| *w != "Apple").skip(1);
    let gen = match words.next()? {
        "M1" => AppleGen::M1,
        "M2" => AppleGen::M2,
        "M3" => AppleGen::M3,
        "M4" => AppleGen::M4,
        "M5" => AppleGen::M5,
        _ => return None,
    };
    let tier = match words.next() {
        None => AppleTier::Base,
        Some("Pro") => AppleTier::Pro,
        Some("Max") => AppleTier::Max,
        Some("Ultra") => AppleTier::Ultra,
        Some(_) => return None,
    };
    Some((gen, tier))
}

/// One line: model, board target, CPU, macOS, and the SoC table entries the CPU names.
fn host_line() -> String {
    let brand = tool_line("/usr/sbin/sysctl", &["-n", "machdep.cpu.brand_string"]);
    let soc = match soc_from_brand(&brand) {
        None => "unrecognised CPU brand".to_string(),
        Some((gen, tier)) => {
            let hits: Vec<_> = APPLE_SOC_TABLE.iter().filter(|s| s.gen == gen && s.tier == tier).map(|s| s.compatible).collect();
            if hits.is_empty() { format!("{gen:?} {tier:?}, not in APPLE_SOC_TABLE") } else { format!("{gen:?} {tier:?} = {}", hits.join(", ")) }
        }
    };
    format!(
        "{} ({}), {brand}, macOS {} ({}); SoC {soc}",
        tool_line("/usr/sbin/sysctl", &["-n", "hw.model"]),
        tool_line("/usr/sbin/sysctl", &["-n", "hw.target"]),
        tool_line("/usr/bin/sw_vers", &["-productVersion"]),
        tool_line("/usr/bin/sw_vers", &["-buildVersion"]),
    )
}

fn boot_volume() -> Result<VolumeInfo> {
    parse_volume_info(&tool("/usr/sbin/diskutil", &["info", "-plist", "/"])?)
}

fn apfs_list() -> Result<Vec<ApfsContainer>> {
    parse_apfs_list(&tool("/usr/sbin/diskutil", &["apfs", "list", "-plist"])?)
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

pub fn status(out: &mut impl Write) -> Result<()> {
    say!(out, "Mac: {}", host_line());
    let boot = boot_volume()?;
    say!(out, "Booted: {} ({}), group {} -- PROTECTED, NEVER MODIFIED", boot.name, boot.device, boot.group);
    if let Ok(b) = tool("/usr/sbin/bless", &["--getBoot"]) {
        say!(out, "Default startup device: {}", b.trim());
    }
    let mut makepad = Vec::new();
    for c in &apfs_list()? {
        let booted = if c.reference == boot.container { ", booted container" } else { "" };
        say!(out, "\nContainer {} on {}: {:.1} GiB, {:.1} GiB free{booted}", c.reference, c.store, gib(c.ceiling), gib(c.free));
        for v in &c.volumes {
            let tag = match protected_reason(v, Some(&boot)) {
                Some(why) => format!("PROTECTED ({why})"),
                None if v.name.to_lowercase().contains("makepad") => {
                    makepad.push(v.name.clone());
                    "MakepadOS".into()
                }
                None => String::new(),
            };
            let roles = if v.roles.is_empty() { "-".into() } else { v.roles.join(",") };
            say!(out, "  {:12} {:28} roles {:16} {:7.2} GiB  {tag}", v.device, v.name, roles, gib(v.used));
        }
    }
    say!(out);
    if makepad.is_empty() {
        say!(out, "No {DEFAULT_VOLUME} volume yet: `apple-img prepare --create-stub-guide` shows how to add one.");
    }
    for name in &makepad {
        let dir = Path::new("/Volumes").join(name);
        let staged = |f: &str| if dir.join(f).is_file() { "staged" } else { "absent" };
        say!(out, "{name}: {STAGE1_BIN} {}, {STAGE1_MACHO} {}", staged(STAGE1_BIN), staged(STAGE1_MACHO));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// prepare / uninstall

#[derive(Default)]
struct PrepareArgs {
    stage1: Option<PathBuf>,
    macho: Option<PathBuf>,
    volume: Option<String>,
    target: Option<String>,
    out_dir: Option<PathBuf>,
    into_store: Option<PathBuf>,
    brcm_source: Option<PathBuf>,
    bt_xml_dir: Option<PathBuf>,
    fleet_dir: Option<PathBuf>,
    hostname: Option<String>,
    no_bt_fw: bool,
    no_bt_keys: bool,
    no_fleet_keys: bool,
    reverse_link_key: bool,
    dry_run: bool,
    stub_guide: bool,
    apply_volume: bool,
    size_gib: u64,
}

fn parse_prepare(args: &[OsString]) -> Result<PrepareArgs> {
    let mut p = PrepareArgs { size_gib: STUB_MIN_GIB, ..Default::default() };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let flag = flag.to_str().ok_or("arguments must be UTF-8")?;
        let mut value = || it.next().and_then(|v| v.to_str()).map(str::to_string).ok_or(format!("{flag} needs a value"));
        match flag {
            "--stage1" => p.stage1 = Some(value()?.into()),
            "--macho" => p.macho = Some(value()?.into()),
            "--volume" => p.volume = Some(value()?),
            "--target-volume" => p.target = Some(value()?),
            "--out-dir" => p.out_dir = Some(value()?.into()),
            "--into-store" => p.into_store = Some(value()?.into()),
            "--brcm-source" => p.brcm_source = Some(value()?.into()),
            "--bt-xml-dir" => p.bt_xml_dir = Some(value()?.into()),
            "--fleet-dir" => p.fleet_dir = Some(value()?.into()),
            "--hostname" => p.hostname = Some(value()?),
            "--keep-fleet-keys" => p.no_fleet_keys = false,
            "--no-fleet-keys" => p.no_fleet_keys = true,
            "--no-bt-fw" => p.no_bt_fw = true,
            "--no-bt-keys" => p.no_bt_keys = true,
            "--reverse-link-key" => p.reverse_link_key = true,
            "--size-gb" => p.size_gib = value()?.parse().map_err(|_| "--size-gb takes a whole number")?,
            "--dry-run" => p.dry_run = true,
            "--create-stub-guide" => p.stub_guide = true,
            "--apply-volume" => p.apply_volume = true,
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(p)
}

/// A checked stage-1 file: its bytes and SHA-256.
struct Staged {
    path: PathBuf,
    bytes: Vec<u8>,
    sha256: [u8; 32],
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn load_stage1(path: &Path, want: Stage1Format) -> Result<Staged> {
    let (path, bytes) = input(path)?;
    if bytes.len() < STAGE1_HEADER_PAD as usize {
        return Err(format!("{}: shorter than the header pad", path.display()));
    }
    match identify_stage1(&bytes) {
        Ok(f) if f == want => {}
        Ok(f) => return Err(format!("{}: a {f:?} image, expected {want:?}", path.display())),
        Err(e) => return Err(format!("{}: not a packed stage-1 image ({e:?}); run `apple-img stage1` first", path.display())),
    }
    let sha256 = Sha256::digest(&bytes);
    Ok(Staged { path, bytes, sha256 })
}

/// Path A checks on a mounted target: not the booted group, on the booted (internal) container,
/// and with a `Preboot/<UUID>` LocalPolicy home, which `kmutil configure-boot` requires.
fn check_target_volume(path: &str, name: &str) -> Result<(VolumeInfo, VolumeInfo)> {
    let info = parse_volume_info(&tool("/usr/sbin/diskutil", &["info", "-plist", path])?)?;
    let boot = boot_volume()?;
    let vol = ApfsVolume { device: info.device.clone(), name: info.name.clone(), uuid: info.uuid.clone(), roles: Vec::new(), used: 0 };
    if let Some(why) = protected_reason(&vol, Some(&boot)) {
        return Err(format!("refusing {path}: {why}"));
    }
    if !info.group.is_empty() && info.group.eq_ignore_ascii_case(&boot.group) {
        return Err(format!("refusing {path}: it belongs to the booted volume group"));
    }
    if info.name != name || info.mount_point.trim_end_matches('/') != path.trim_end_matches('/') {
        return Err(format!("{path} is not the mount point of volume {name:?}"));
    }
    if !info.internal || info.container != boot.container {
        return Err(format!("{path}: custom boot objects need a volume in the internal container {}", boot.container));
    }
    let preboot = Path::new("/System/Volumes/Preboot");
    if ![&info.group, &info.uuid].iter().any(|id| !id.is_empty() && preboot.join(id).is_dir()) {
        return Err(format!(
            "{path} has no Preboot/<UUID> LocalPolicy yet: install a minimal macOS onto it once \
             (see `apple-img prepare --create-stub-guide`); kmutil refuses an empty APFS volume"
        ));
    }
    Ok((info, boot))
}

fn stub_guide(p: &PrepareArgs, volume: &str, out: &mut impl Write) -> Result<()> {
    let boot = boot_volume()?;
    let containers = apfs_list()?;
    let c = containers.iter().find(|c| c.reference == boot.container).ok_or("booted container not in apfs list")?;
    let need = p.size_gib.checked_mul(1 << 30).ok_or("--size-gb is too large")?;
    say!(out, "Container {} (booted, internal): {:.1} GiB free, {} GiB wanted", c.reference, gib(c.free), p.size_gib);
    if c.volumes.iter().any(|v| v.name.eq_ignore_ascii_case(volume)) {
        return Err(format!("a volume named {volume:?} already exists in {}", c.reference));
    }
    if c.free < need {
        return Err(format!("only {:.1} GiB free; a macOS stub needs about {} GiB (--size-gb)", gib(c.free), p.size_gib));
    }
    say!(
        out,
        "\nPath B: a dedicated volume beside Macintosh HD (same container, shared free space):\n\
         1. diskutil apfs addVolume {} APFS \"{volume}\"\n\
         2. Install macOS onto \"{volume}\" once (macOS installer, choose that volume). This creates its\n   \
            Preboot/<UUID> LocalPolicy, which kmutil configure-boot needs.\n\
         3. Back in your normal macOS: apple-img prepare --stage1 <makepad-stage1.bin> --target-volume \"/Volumes/{volume}\"\n\
         Macintosh HD is not touched by any step.",
        c.reference
    );
    if !p.apply_volume || p.dry_run {
        return Ok(());
    }
    write!(out, "\nType the volume name ({volume}) to create it now: ").and_then(|()| out.flush()).map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    if line.trim_end_matches(['\n', '\r']) != volume {
        return Err("not confirmed; nothing was changed".into());
    }
    let add = ["apfs", "addVolume", c.reference.as_str(), "APFS", volume];
    if !Command::new("/usr/sbin/diskutil").args(add).status().map_err(|e| e.to_string())?.success() {
        return Err("diskutil apfs addVolume failed".into());
    }
    say!(out, "Created \"{volume}\" in {}.", c.reference);
    Ok(())
}

pub fn prepare(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let p = parse_prepare(args)?;
    let mut volume = p.volume.clone().unwrap_or_else(|| DEFAULT_VOLUME.into());
    if let Some(target) = &p.target {
        let name = check_target_path(target)?;
        if p.volume.as_ref().is_some_and(|v| *v != name) {
            return Err(format!("--volume {volume:?} disagrees with --target-volume {target}"));
        }
        volume = name;
    }
    check_volume_name(&volume)?;
    if p.stub_guide {
        return stub_guide(&p, &volume, out);
    }

    let raw = load_stage1(p.stage1.as_deref().ok_or("prepare needs --stage1 <makepad-stage1.bin>")?, Stage1Format::Raw)?;
    let macho = p.macho.as_deref().map(|m| load_stage1(m, Stage1Format::Macho)).transpose()?;
    for s in std::iter::once(&raw).chain(&macho) {
        say!(out, "{}: {} bytes, sha256 {}", s.path.display(), s.bytes.len(), hex(&s.sha256));
    }
    if let Some(m) = &macho {
        let at = STAGE1_HEADER_PAD as usize;
        if m.bytes.len() != raw.bytes.len() || m.bytes[at..] != raw.bytes[at..] {
            return Err("the raw and Mach-O images were not packed from the same stage-1 ELF".into());
        }
    }

    let target = p.target.as_ref().map(|path| check_target_volume(path, &volume)).transpose()?;
    let identity = target.as_ref().map(|(info, boot)| ScriptIdentity {
        system_uuid: &info.uuid,
        target_vg_uuid: if info.group.is_empty() { &info.uuid } else { &info.group },
        host_vg_uuid: &boot.group,
    });
    if identity.is_some_and(|id| !id.valid()) {
        return Err("refusing an invalid or protected target identity".into());
    }
    if let Some((info, _)) = &target {
        say!(out, "Target {}: {} in {}, group {} (Preboot LocalPolicy present)", info.mount_point, info.device, info.container, info.group);
    }
    let dest = p.out_dir.as_deref().or_else(|| p.target.as_deref().map(Path::new))
        .ok_or("prepare needs --target-volume /Volumes/<name> or --out-dir <dir>")?;
    if dest.canonicalize().is_ok_and(|path| path == Path::new("/")) || dest == Path::new("/") {
        return Err("refusing to stage into /".into());
    }

    let digests = macho.as_ref().map(|m| (m.sha256, m.bytes.len()));
    let mut files = vec![
        (STAGE1_BIN, raw.bytes.clone()),
        (MANIFEST, manifest(&volume, &raw.sha256, raw.bytes.len(), digests, &host_line()).into_bytes()),
        (README, readme(&volume, macho.is_some()).into_bytes()),
    ];
    files.extend(macho.as_ref().map(|m| (STAGE1_MACHO, m.bytes.clone())));
    files.push((SCRIPT, script(&volume, &raw.sha256, macho.as_ref().map(|m| &m.sha256), identity).into_bytes()));
    let inputs: Vec<PathBuf> = std::iter::once(&raw).chain(&macho).map(|s| s.path.clone()).collect();
    for (name, bytes) in &files {
        let path = dest.join(name);
        if p.dry_run {
            say!(out, "would write {} ({} bytes)", path.display(), bytes.len());
            continue;
        }
        output(&path, &inputs, bytes)?;
        #[cfg(unix)]
        if *name == SCRIPT {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        say!(out, "wrote {}", path.display());
    }
    // Stage host companion assets (Broadcom BT firmware, macOS BT paired keys, and DeskLink fleet
    // identity) automatically for `--target-volume`, or when explicitly requested alongside `--out-dir`.
    let explicit_assets =
        p.into_store.is_some() || p.brcm_source.is_some() || p.bt_xml_dir.is_some() || p.fleet_dir.is_some();
    if p.target.is_some() || explicit_assets {
        let companion_root: PathBuf = if p.target.is_some() && p.out_dir.is_none() {
            // Prefer the companion writable Data volume (`/Volumes/<vol>-Data` or `/Volumes/<vol> - Data`)
            // when mounted alongside a System stub volume.
            [format!("/Volumes/{volume}-Data"), format!("/Volumes/{volume} - Data")]
                .into_iter()
                .find(|cand| check_target_path(cand).is_ok() && Path::new(cand).is_dir())
                .map(PathBuf::from)
                .unwrap_or_else(|| dest.to_path_buf())
        } else {
            dest.to_path_buf()
        };
        if p.dry_run {
            say!(
                out,
                "would stage host companion assets into {} (bt_fw={}, bt_keys={}, fleet_keys={})",
                companion_root.display(),
                !p.no_bt_fw,
                !p.no_bt_keys,
                !p.no_fleet_keys
            );
        } else {
            let opts = makepad_os_apple_installer::host_assets::HostCompanionOptions {
                stage_brcm_fw: !p.no_bt_fw && (p.target.is_some() || p.brcm_source.is_some()),
                stage_bt_keys: !p.no_bt_keys && (p.target.is_some() || p.bt_xml_dir.is_some()),
                stage_fleet_keys: !p.no_fleet_keys && (p.target.is_some() || p.fleet_dir.is_some()),
                reverse_link_key: p.reverse_link_key,
                brcm_source_dir: p.brcm_source.clone(),
                bt_xml_dir: p.bt_xml_dir.clone(),
                fleet_dir: p.fleet_dir.clone(),
                hostname_override: p.hostname.clone(),
                into_store: p.into_store.clone(),
                ..Default::default()
            };
            match makepad_os_apple_installer::host_assets::stage_host_companion_assets(Some(&companion_root), &opts) {
                Ok(summary) => {
                    say!(out, "host assets ({}): {}", companion_root.display(), summary.summary_line());
                    for note in [&summary.brcm_note, &summary.bt_note, &summary.fleet_note] {
                        if !note.is_empty() {
                            say!(out, "  - {note}");
                        }
                    }
                    for warn in &summary.warnings {
                        say!(out, "  warning: {warn}");
                    }
                }
                Err(e) if p.hostname.is_some() => return Err(e.to_string()),
                Err(e) => say!(out, "warning: host companion asset staging skipped: {e}"),
            }
        }
    }
    if p.out_dir.is_some() {
        say!(out, "\nCopy these files to the root of \"/Volumes/{volume}\" before booting 1TR.");
    }
    say!(out, "\nIn 1TR Terminal run:\n  {}", go_cmd(&volume, false));
    if macho.is_some() {
        say!(out, "Mach-O fallback (Outcome B):\n  {}", go_cmd(&volume, true));
    }
    say!(out, "kmutil reference (run by go.sh):\n  {}", kmutil_raw(&volume));
    if macho.is_some() {
        say!(out, "  {}", kmutil_macho(&volume));
    }
    Ok(())
}

pub fn uninstall(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let mut volume = DEFAULT_VOLUME.to_string();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--dry-run") => {}
            Some("--volume") => volume = it.next().and_then(|v| v.to_str()).ok_or("--volume needs a name")?.into(),
            _ => return Err(format!("unknown option {}", a.to_string_lossy())),
        }
    }
    check_volume_name(&volume)?;
    let boot = boot_volume()?;
    let containers = apfs_list()?;
    let Some(v) = containers.iter().flat_map(|c| &c.volumes).find(|v| v.name.eq_ignore_ascii_case(&volume)) else {
        say!(out, "No volume named {volume:?}: nothing to remove.");
        return Ok(());
    };
    if let Some(why) = protected_reason(v, Some(&boot)) {
        return Err(format!("refusing {volume:?} ({}): {why}", v.device));
    }
    say!(
        out,
        "apple-img never deletes volumes. To remove {volume:?} ({}), with Macintosh HD untouched:\n\
         1. Make Macintosh HD the startup disk (System Settings > General > Startup Disk).\n\
         2. diskutil apfs deleteVolume {}\n   \
            (for a macOS stub volume group: diskutil apfs deleteVolumeGroup <APFSVolumeGroupID>)\n\
         The volume's custom boot policy goes with it; Macintosh HD's policy is separate and unchanged.",
        v.device,
        v.device
    );
    Ok(())
}

/// `install`: the status report, then `prepare` with the same options.
pub fn install(args: &[OsString], out: &mut impl Write) -> Result<()> {
    status(out)?;
    say!(out);
    prepare(args, out)
}

/// Packs Stage-1 v17 (`--raw` + `--macho`) with an embedded Stage-2 `Image` (`MKPKRN01`), verifies
/// the companion store image, and writes a self-contained staging directory containing `v17.sh`,
/// `go.sh`, `makepad-stage1.bin`, `makepad-stage1.macho`, `makepad-stage2.Image`, and manifest.
pub fn stage_v17(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let mut stage1_elf: Option<PathBuf> = None;
    let mut kernel_path: Option<PathBuf> = None;
    let mut store_path: Option<PathBuf> = None;
    let mut volume = String::from("MakepadOS-Data");
    let mut hostname = String::from("mini");
    let mut desklink_port: u16 = 8790;
    let mut out_dir: Option<PathBuf> = None;
    let mut dry_run = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let next_val = |flag: &str, it: &mut std::slice::Iter<'_, OsString>| -> Result<OsString> {
            it.next().cloned().ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.to_str() {
            Some("--stage1-elf") => stage1_elf = Some(PathBuf::from(next_val("--stage1-elf", &mut it)?)),
            Some("--kernel") => kernel_path = Some(PathBuf::from(next_val("--kernel", &mut it)?)),
            Some("--store") => store_path = Some(PathBuf::from(next_val("--store", &mut it)?)),
            Some("--volume") => {
                volume = next_val("--volume", &mut it)?.to_str().ok_or("invalid --volume")?.to_string();
            }
            Some("--hostname") => {
                hostname = next_val("--hostname", &mut it)?.to_str().ok_or("invalid --hostname")?.to_string();
            }
            Some("--desklink-port") => {
                let s = next_val("--desklink-port", &mut it)?;
                desklink_port = s.to_str().and_then(|v| v.parse().ok()).ok_or("invalid --desklink-port")?;
            }
            Some("--out-dir") => out_dir = Some(PathBuf::from(next_val("--out-dir", &mut it)?)),
            Some("--dry-run") => dry_run = true,
            _ => return Err(format!("unknown stage-v17 option {}", arg.to_string_lossy())),
        }
    }

    check_volume_name(&volume)?;
    let elf_path = stage1_elf.ok_or("stage-v17 needs --stage1-elf <apple-stage1.elf>")?;
    let kern_path = kernel_path.ok_or("stage-v17 needs --kernel <Image>")?;
    let store_path = store_path.ok_or("stage-v17 needs --store <store.img[.lz4]>")?;
    let dest = out_dir.ok_or("stage-v17 needs --out-dir <dir>")?;
    if dest == Path::new("/") || dest.canonicalize().is_ok_and(|p| p == Path::new("/")) {
        return Err("refusing to stage into /".into());
    }

    let (elf_canon, elf_bytes) = input(&elf_path)?;
    let (kern_canon, kern_bytes) = input(&kern_path)?;
    let (store_canon, _store_bytes) = input(&store_path)?;
    let store_filename = store_canon
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid --store filename")?
        .to_string();

    let layout = validate_stage1(&elf_bytes).map_err(|e| format!("stage-1 ELF rejected: {e:?}"))?;
    let total = layout
        .total_bytes_with_kernel(kern_bytes.len())
        .ok_or("embedded Stage-2 kernel size overflow")?;
    let mut raw_bin = vec![0u8; total];
    let mut macho_bin = vec![0u8; total];
    pack_stage1_with_kernel(&elf_bytes, Stage1Format::Raw, Some(&kern_bytes), &mut raw_bin)
        .map_err(|e| format!("pack raw stage-1 v17 failed: {e:?}"))?;
    pack_stage1_with_kernel(&elf_bytes, Stage1Format::Macho, Some(&kern_bytes), &mut macho_bin)
        .map_err(|e| format!("pack Mach-O stage-1 v17 failed: {e:?}"))?;
    identify_stage1(&raw_bin).map_err(|e| format!("raw stage-1 v17 check failed: {e:?}"))?;
    identify_stage1(&macho_bin).map_err(|e| format!("Mach-O stage-1 v17 check failed: {e:?}"))?;

    let raw_sha = Sha256::digest(&raw_bin);
    let macho_sha = Sha256::digest(&macho_bin);
    let kern_sha = Sha256::digest(&kern_bytes);
    let go_sh = script(&volume, &raw_sha, Some(&macho_sha), None);
    let v17_sh = v17_script(&volume, &hostname, desklink_port, &raw_sha, &macho_sha, &kern_sha, &store_filename);
    let man = manifest(&volume, &raw_sha, raw_bin.len(), Some((macho_sha, macho_bin.len())), &host_line());
    let rd = readme(&volume, true);

    say!(out, "Stage-1 v17 raw:   {} bytes, sha256 {}", raw_bin.len(), hex(&raw_sha));
    say!(out, "Stage-1 v17 MachO: {} bytes, sha256 {}", macho_bin.len(), hex(&macho_sha));
    say!(out, "Stage-2 embedded:  {} bytes, sha256 {}", kern_bytes.len(), hex(&kern_sha));

    if !dry_run {
        std::fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    }
    let inputs = [elf_canon, kern_canon, store_canon.clone()];
    let files: [(&str, &[u8], bool); 7] = [
        (STAGE1_BIN, &raw_bin, false),
        (STAGE1_MACHO, &macho_bin, false),
        ("makepad-stage2.Image", &kern_bytes, false),
        (MANIFEST, man.as_bytes(), false),
        (README, rd.as_bytes(), false),
        (SCRIPT, go_sh.as_bytes(), true),
        (V17_SCRIPT, v17_sh.as_bytes(), true),
    ];
    for (name, bytes, exec) in files {
        let p = dest.join(name);
        if dry_run {
            say!(out, "would write {} ({} bytes)", p.display(), bytes.len());
            continue;
        }
        output(&p, &inputs, bytes)?;
        #[cfg(unix)]
        if exec {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        say!(out, "wrote {}", p.display());
    }
    let dst_store = dest.join(&store_filename);
    if !dry_run && dst_store.canonicalize().ok().as_ref() != Some(&store_canon) {
        std::fs::copy(&store_canon, &dst_store).map_err(|e| format!("copy store: {e}"))?;
        say!(out, "copied {}", dst_store.display());
    }
    say!(out, "\nOn the target Mac in macOS run:\n  sh \"{}/{V17_SCRIPT}\"", dest.display());
    say!(out, "Then in 1TR Terminal run:\n  {}", go_cmd(&volume, false));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(device: &str, name: &str, roles: &[&str]) -> ApfsVolume {
        let roles = roles.iter().map(|r| r.to_string()).collect();
        ApfsVolume { device: device.into(), name: name.into(), uuid: format!("UUID-{device}"), roles, used: 0 }
    }

    #[test]
    fn installer_refuses_root_and_system_volumes() {
        for path in [
            "/", "", "//", "/Volumes/Macintosh HD", "/Volumes/macintosh hd/", "/Volumes/Macintosh HD - Data",
            "/System/Volumes/Preboot", "/Volumes/Preboot", "/Volumes/Recovery", "/System/Volumes/VM", "/Volumes/VM",
            "/System/Volumes/Update", "/Volumes/Update", "/Volumes/MakepadOS-Boot/../..", "/Volumes/X/../Macintosh HD",
            "/Volumes/a/b", "Macintosh HD", "/Volumes/bad\"name", "/Volumes/$(reboot)",
        ] {
            assert!(check_target_path(path).is_err(), "target path {path:?} must be refused");
        }
        for name in ["Macintosh HD", "MACINTOSH HD", "Preboot", "Recovery", "VM", "Update", "xART", "", " x", "a`b", "a;b", "a\nb"] {
            assert!(check_volume_name(name).is_err(), "volume name {name:?} must be refused");
        }
        assert_eq!(check_target_path("/Volumes/MakepadOS-Boot/").unwrap(), "MakepadOS-Boot");
        assert!(check_volume_name("MakepadOS Boot 2").is_ok());

        let boot = VolumeInfo {
            device: "disk3s1s1".into(), name: "Renamed HD".into(), container: "disk3".into(),
            group: "GROUP-1".into(), uuid: "UUID-disk3s1".into(), mount_point: "/".into(), internal: true,
        };
        for (v, why) in [
            (volume("disk3s1", "Renamed HD", &["System"]), "booted system"),
            (volume("disk3s5", "Macintosh HD - Data", &["Data"]), "system volume name"),
            (volume("disk3s5", "Renamed HD - Data", &["Data"]), "booted volume group"),
            (ApfsVolume { uuid: "GROUP-1".into(), ..volume("disk3s5", "Data", &["Data"]) }, "booted volume group"),
            (volume("disk3s2", "Preboot", &["Preboot"]), "system volume name"),
            (volume("disk3s3", "Recovery", &["Recovery"]), "system volume name"),
            (volume("disk3s6", "Swap", &["VM"]), "system role"),
            (volume("disk3s4", "Update", &["Update"]), "system volume name"),
            (volume("disk1s2", "Keys", &["xART"]), "system role"),
        ] {
            assert_eq!(protected_reason(&v, Some(&boot)), Some(why), "{v:?}");
        }
        assert_eq!(protected_reason(&volume("disk3s10", "MakepadOS-Boot", &["System"]), Some(&boot)), None, "disk3s10 is not disk3s1");
        assert_eq!(protected_reason(&volume("disk3s7", "MakepadOS-Boot", &[]), None), None);
    }

    #[test]
    fn installer_generates_exact_kmutil_raw_and_macho_commands() {
        let (raw, macho) = (kmutil_raw("MakepadOS-Boot"), kmutil_macho("MakepadOS-Boot"));
        assert_eq!(raw, "kmutil configure-boot -v \"/Volumes/MakepadOS-Boot\" -c \"/Volumes/MakepadOS-Boot/makepad-stage1.bin\" --raw --entry-point 2048 --lowest-virtual-address 0");
        assert_eq!(macho, "kmutil configure-boot -v \"/Volumes/MakepadOS-Boot\" -c \"/Volumes/MakepadOS-Boot/makepad-stage1.macho\"");
        let sha = [0xab; 32];
        let m = manifest("MakepadOS-Boot", &sha, 0x1c000, Some(([0xcd; 32], 0x1c000)), "Mac16,10 (J773gAP), Apple M4");
        assert!(m.contains(&format!("sha256 {}", "ab".repeat(32))), "raw digest in manifest");
        assert!(m.contains(&format!("sha256 {}", "cd".repeat(32))), "Mach-O digest in manifest");
        assert!(m.contains("entry offset: 2048 (0x800, b _start)") && m.contains(&raw) && m.contains(&macho));
        assert!(m.contains("diskutil apfs deleteVolume \"MakepadOS-Boot\""), "rollback step");
        let s = script("MakepadOS-Boot", &sha, None, None);
        assert!(s.starts_with("#!/bin/sh\n") && s.contains(&raw) && s.contains(&"ab".repeat(32)));
        assert!(!s.contains("macho) IMG"), "no Mach-O case without a Mach-O image");
        let gens = [(AppleGen::M1, "1"), (AppleGen::M2, "2"), (AppleGen::M3, "3"), (AppleGen::M4, "4"), (AppleGen::M5, "5")];
        let tiers = [(AppleTier::Base, ""), (AppleTier::Pro, " Pro"), (AppleTier::Max, " Max"), (AppleTier::Ultra, " Ultra")];
        for ((gen, g), (tier, t)) in gens.iter().flat_map(|g| tiers.iter().map(move |t| (*g, *t))) {
            assert_eq!(soc_from_brand(&format!("Apple M{g}{t}")), Some((gen, tier)), "brand M{g}{t}");
        }
        assert_eq!(soc_from_brand("Intel(R) Core(TM)"), None);
        assert_eq!(soc_from_brand("Apple M9"), None);
    }

    #[test]
    #[cfg(unix)]
    fn installer_prepare_out_dir_writes_executable_go_sh_not_install_1tr() {
        use std::{fs, os::unix::fs::PermissionsExt};

        // Small file-backed Stage-1 PIE: read-only header, code, boot page and data.
        let mut elf = vec![0; 0x18000];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16..18].copy_from_slice(&3u16.to_le_bytes());
        elf[18..20].copy_from_slice(&crate::EM_AARCH64.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&0x8000u64.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&4u16.to_le_bytes());
        for (i, (flags, va)) in [(4u32, 0u64), (5, 0x4000), (5, 0x8000), (6, 0x10000)].into_iter().enumerate() {
            let ph = &mut elf[64 + 56 * i..][..56];
            ph[..4].copy_from_slice(&1u32.to_le_bytes());
            ph[4..8].copy_from_slice(&flags.to_le_bytes());
            for (at, value) in [(8, 0x4000 + va), (16, va), (24, va), (32, 0x4000), (40, 0x4000), (48, 0x4000)] {
                ph[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
        }
        let raw = crate::stage1(&elf, Stage1Format::Raw, None, &mut Vec::new()).unwrap();
        let macho = crate::stage1(&elf, Stage1Format::Macho, None, &mut Vec::new()).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }
        let path = std::env::temp_dir().join(format!("apple-img-prepare-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let temp = Temp(path);
        let (raw_path, macho_path, dest) = (temp.0.join("raw"), temp.0.join("macho"), temp.0.join("out"));
        fs::write(&raw_path, &raw).unwrap();
        fs::write(&macho_path, &macho).unwrap();
        fs::create_dir(&dest).unwrap();
        let args = ["--stage1".into(), raw_path.clone().into(), "--macho".into(), macho_path.into(),
            "--out-dir".into(), dest.clone().into()];
        let mut out = Vec::new();
        prepare(&args, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        let (_, instructions) = printed.split_once("In 1TR Terminal run:\n  ").unwrap();
        assert!(instructions.starts_with(&go_cmd(DEFAULT_VOLUME, false)) && instructions.contains(&kmutil_raw(DEFAULT_VOLUME)));
        assert_eq!(fs::read(dest.join(STAGE1_BIN)).unwrap(), raw);
        assert_eq!(fs::read(dest.join(STAGE1_MACHO)).unwrap(), macho);
        assert!(dest.join(MANIFEST).is_file() && dest.join(README).is_file());
        assert_eq!(fs::metadata(dest.join("go.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!dest.join("install-1tr.sh").exists());

        // Staging with explicit BT keys + fleet identity + store image writes /etc/bt/*, /etc/fleet/*, /etc/hostname.
        let (xml_dir, fleet_dir, dest2, store_path) = (
            temp.0.join("bt-xml"),
            temp.0.join("fleet"),
            temp.0.join("out-companion"),
            temp.0.join("store.img"),
        );
        for d in [&xml_dir, &fleet_dir, &dest2] {
            fs::create_dir(d).unwrap();
        }
        fs::write(
            xml_dir.join("AA:BB:CC:DD:EE:FF.plist"),
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>LinkKey</key><string>0102030405060708090a0b0c0d0e0f10</string></dict></plist>"#,
        )
        .unwrap();
        fs::write(fleet_dir.join("root.pub"), "root-pub-fixture\n").unwrap();
        fs::write(fleet_dir.join("id.key"), "id-key-fixture\n").unwrap();
        fs::write(fleet_dir.join("id.cred"), "mkid1.test-node.fixture\n").unwrap();
        fs::write(&store_path, crate::store_patch::format_empty_store_for_test(64)).unwrap();

        let args2 = [
            "--stage1".into(), raw_path.into(),
            "--out-dir".into(), dest2.clone().into(),
            "--bt-xml-dir".into(), xml_dir.into(),
            "--fleet-dir".into(), fleet_dir.into(),
            "--hostname".into(), "test-node".into(),
            "--into-store".into(), store_path.clone().into(),
        ];
        let mut out2 = Vec::new();
        prepare(&args2, &mut out2).unwrap();
        assert!(dest2.join("etc/bt/paired.bin").is_file());
        assert_eq!(fs::read_to_string(dest2.join("etc/fleet/id.cred")).unwrap(), "mkid1.test-node.fixture\n");
        assert_eq!(fs::read_to_string(dest2.join("etc/hostname")).unwrap(), "test-node\n");
        let raw_store = fs::read(&store_path).unwrap();
        assert!(crate::store_patch::read_kv_from_raw_store_for_test(raw_store.clone(), "/etc/bt/paired.bin").starts_with(b"MKPBT001"));
        assert_eq!(crate::store_patch::read_kv_from_raw_store_for_test(raw_store, "/etc/hostname"), b"test-node\n");
    }

    const APFS_LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Containers</key><array>
  <dict><key>CapacityCeiling</key><integer>494384795648</integer><key>CapacityFree</key><integer>107374182400</integer>
    <key>ContainerReference</key><string>disk3</string><key>DesignatedPhysicalStore</key><string>disk0s2</string>
    <key>PhysicalStores</key><array><dict><key>DeviceIdentifier</key><string>disk0s2</string></dict></array>
    <key>Volumes</key><array>
      <dict><key>APFSVolumeUUID</key><string>UUID-disk3s1</string><key>CapacityInUse</key><integer>11000000000</integer>
        <key>DeviceIdentifier</key><string>disk3s1</string><key>Encryption</key><false/>
        <key>Name</key><string>Macintosh HD</string><key>Roles</key><array><string>System</string></array></dict>
      <dict><key>DeviceIdentifier</key><string>disk3s5</string><key>Name</key><string>Macintosh HD - Data</string>
        <key>Roles</key><array><string>Data</string></array></dict>
      <dict><key>DeviceIdentifier</key><string>disk3s2</string><key>Name</key><string>Preboot</string>
        <key>Roles</key><array><string>Preboot</string></array></dict>
      <dict><key>DeviceIdentifier</key><string>disk3s6</string><key>Name</key><string>VM</string>
        <key>Roles</key><array><string>VM</string></array></dict>
      <!-- a candidate volume -->
      <dict><key>DeviceIdentifier</key><string>disk3s7</string><key>Name</key><string>MakepadOS-Boot</string>
        <key>Roles</key><array/><key>Note</key><string>a &amp; b &lt;c&gt; &#x41;</string><key>Ratio</key><real>0.5</real></dict>
    </array></dict>
  <dict><key>ContainerReference</key><string>disk1</string><key>Volumes</key><array/></dict>
</array></dict></plist>
"#;

    #[test]
    fn installer_parses_diskutil_apfs_listing_safely() {
        let list = parse_apfs_list(APFS_LIST).unwrap();
        assert_eq!(list.len(), 2, "two containers");
        let c = &list[0];
        assert_eq!((c.reference.as_str(), c.store.as_str(), c.ceiling, c.free), ("disk3", "disk0s2", 494384795648, 107374182400));
        let names: Vec<_> = c.volumes.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["Macintosh HD", "Macintosh HD - Data", "Preboot", "VM", "MakepadOS-Boot"]);
        assert_eq!((c.volumes[0].roles.as_slice(), c.volumes[0].used), (&["System".to_string()][..], 11000000000));
        assert!(list[1].volumes.is_empty(), "empty <array/>");
        let flags: Vec<_> = c.volumes.iter().map(|v| protected_reason(v, None).is_some()).collect();
        assert_eq!(flags, [true, true, true, true, false], "only MakepadOS-Boot is a candidate");
        let root = parse_plist(APFS_LIST).unwrap();
        assert_eq!(root.array("Containers")[0].array("Volumes")[4].str("Note"), Some("a & b <c> A"), "entities decoded");

        let info = parse_volume_info(
            "<plist><dict><key>DeviceIdentifier</key><string>disk3s1s1</string><key>VolumeName</key><string>Macintosh HD</string>\
             <key>APFSContainerReference</key><string>disk3</string><key>APFSVolumeGroupID</key><string>G</string>\
             <key>MountPoint</key><string>/</string><key>Internal</key><true/></dict></plist>",
        )
        .unwrap();
        assert_eq!((info.device.as_str(), info.container.as_str(), info.group.as_str(), info.internal), ("disk3s1s1", "disk3", "G", true));

        for bad in [
            "",
            "not xml",
            &APFS_LIST[..APFS_LIST.len() / 2],
            "<plist><dict><key>Containers</key><string>x</string></dict></plist>",
            "<plist><dict><string>no key</string></dict></plist>",
            "<plist><dict><key>Containers</key><array><dict><key>Volumes</key><array/></dict></array></dict></plist>",
            "<plist><integer>12x</integer></plist>",
            "<plist><string>&bogus;</string></plist>",
        ] {
            assert!(parse_apfs_list(bad).is_err(), "{bad:?} must be an error, not a panic");
        }
        let deep = format!("<plist>{}{}</plist>", "<array>".repeat(200), "</array>".repeat(200));
        assert!(parse_plist(&deep).is_err(), "deep nesting refused without overflowing the stack");
    }
}
