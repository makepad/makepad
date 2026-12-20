use crate::{ColorMode, DuplexMode, PaperSize, PrintError, PrinterInfo, Result, Transport};
use makepad_network::tls::{from_hex, to_hex, KnownHosts};
use makepad_toml_parser::{parse_toml, Toml, TomlTable};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub fn config_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("MAKEPAD_HOME") {
        return PathBuf::from(home);
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    PathBuf::from(home.unwrap_or_else(|| "/home".into())).join(".config/makepados")
}

fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".tmp.{}.{}", std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed)));
    let tmp = PathBuf::from(name);
    let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
    let saved = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if saved.is_err() {
        let _ = fs::remove_file(tmp);
    }
    saved
}

fn field<'a>(table: &'a TomlTable, key: &str) -> Result<Option<&'a str>> {
    table.get(key).map(|v| v.as_str().ok_or_else(||
        PrintError::Invalid(format!("Expected string for {key}")))).transpose()
}

fn line(out: &mut String, key: &str, value: &str) {
    let _ = write!(out, "{key} = \"");
    for ch in value.chars() {
        match ch {
            '"' | '\\' => { out.push('\\'); out.push(ch); }
            c if c.is_control() => { let _ = write!(out, "\\u{:04x}", c as u32); }
            c => out.push(c),
        }
    }
    out.push_str("\"\n");
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrinterRegistry {
    pub default_printer: Option<String>,
    pub printers: Vec<PrinterInfo>,
}

impl PrinterRegistry {
    pub fn load(dir: &Path) -> Result<Self> {
        match fs::read_to_string(dir.join("printers.toml")) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        let doc = parse_toml(text).map_err(|e| PrintError::Invalid(e.to_string()))?;
        let mut registry = Self {
            default_printer: field(&doc.root, "default_printer")?.map(String::from),
            printers: Vec::new(),
        };
        let rows = match doc.root.get("printer") {
            Some(Toml::ArrayOfTables(rows)) => rows.as_slice(),
            None => &[],
            _ => return Err(PrintError::Invalid("Expected [[printer]] tables".into())),
        };
        for row in rows {
            let invalid = |key: &str| PrintError::Invalid(format!("Invalid printer {key}"));
            let required = |key: &str| field(row, key)?.filter(|s| !s.is_empty())
                .map(String::from).ok_or_else(|| invalid(key));
            let id = required("id")?;
            if registry.printers.iter().any(|p| p.id == id) {
                return Err(invalid("duplicate id"));
            }
            let uri = required("uri")?;
            let transport = match field(row, "transport")?.unwrap_or("ipp") {
                "ipp" => Transport::Ipp,
                "usb" => Transport::Usb,
                "raw9100" => Transport::Raw9100,
                _ => return Err(invalid("transport")),
            };
            let endpoint = crate::transport::Endpoint::parse(&uri)?;
            if endpoint.raw != (transport == Transport::Raw9100) {
                return Err(invalid("transport for URI"));
            }
            let pinned_cert_sha256 = field(row, "pinned_cert_sha256")?.map(|s| {
                from_hex::<32>(s).map(|v| to_hex(&v)).ok_or_else(|| invalid("certificate pin"))
            }).transpose()?;
            registry.printers.push(PrinterInfo {
                id, name: required("name")?, uri, transport, pinned_cert_sha256,
                fallback_uri: field(row, "fallback_uri")?.map(String::from),
                default_paper: PaperSize::from_keyword(field(row, "default_paper")?.unwrap_or("A4"))
                    .ok_or_else(|| invalid("paper size"))?,
                default_duplex: match field(row, "default_duplex")?.unwrap_or("one-sided") {
                    "one-sided" => DuplexMode::OneSided,
                    "long-edge" | "two-sided-long-edge" => DuplexMode::LongEdge,
                    "short-edge" | "two-sided-short-edge" => DuplexMode::ShortEdge,
                    _ => return Err(invalid("duplex mode")),
                },
                default_color: match field(row, "default_color")?.unwrap_or("auto") {
                    "auto" => ColorMode::Auto,
                    "color" => ColorMode::Color,
                    "monochrome" => ColorMode::Monochrome,
                    _ => return Err(invalid("color mode")),
                },
                ..PrinterInfo::default()
            });
        }
        if registry.default_printer.as_ref().is_some_and(|id| !registry.printers.iter().any(|p| &p.id == id)) {
            return Err(PrintError::Invalid("Unknown default printer".into()));
        }
        Ok(registry)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let mut out = String::new();
        if let Some(id) = &self.default_printer {
            line(&mut out, "default_printer", id);
        }
        for p in &self.printers {
            out.push_str("\n[[printer]]\n");
            line(&mut out, "id", &p.id);
            line(&mut out, "name", &p.name);
            line(&mut out, "uri", &p.uri);
            if let Some(uri) = &p.fallback_uri { line(&mut out, "fallback_uri", uri); }
            line(&mut out, "transport", match p.transport {
                Transport::Ipp => "ipp", Transport::Raw9100 => "raw9100", Transport::Usb => "usb",
            });
            line(&mut out, "default_paper", &p.default_paper.keyword());
            line(&mut out, "default_duplex", p.default_duplex.keyword());
            line(&mut out, "default_color", p.default_color.keyword());
            if let Some(pin) = &p.pinned_cert_sha256 { line(&mut out, "pinned_cert_sha256", pin); }
        }
        Self::parse(&out)?;
        atomic_write(&dir.join("printers.toml"), out.as_bytes())?;
        Ok(())
    }
}

// Serialize pin updates with first-use observations on worker threads.
static PINS: Mutex<()> = Mutex::new(());

pub(crate) fn check_pin(dir: &Path, key: &str, pin: &[u8; 32], expected: Option<&str>) -> Result<()> {
    let _guard = PINS.lock().unwrap_or_else(|e| e.into_inner());
    let hosts = KnownHosts::new(dir.join("printer_known_hosts"));
    let new_hex = to_hex(pin);
    // A restored registry may arrive before its known-hosts file. Seed it
    // with the saved pin so a mismatch still has an explicit re-trust path.
    let stored = match (hosts.get(key)?, expected) {
        (None, Some(hex)) => {
            let saved = from_hex::<32>(hex).ok_or_else(|| PrintError::Invalid("Invalid certificate pin".into()))?;
            hosts.observe(key, &saved)?;
            Some(saved)
        }
        (pin, _) => pin,
    };
    if let Some(old) = stored {
        if &old != pin {
            return Err(PrintError::CertChanged { host_port: key.into(), old_hex: to_hex(&old), new_hex });
        }
        return Ok(());
    }
    hosts.observe(key, pin)?;
    Ok(())
}

/// Approve only the exact replacement displayed to the user. A stale
/// confirmation must never forget the pin or accept the next connection blindly.
pub fn trust_change(dir: &Path, change: &PrintError) -> Result<()> {
    let PrintError::CertChanged { host_port, old_hex, new_hex } = change else {
        return Err(PrintError::Invalid("Expected a certificate change".into()));
    };
    let _guard = PINS.lock().unwrap_or_else(|e| e.into_inner());
    let hosts = KnownHosts::new(dir.join("printer_known_hosts"));
    let old = hosts.get(host_port)?.ok_or_else(|| PrintError::Invalid("No existing pin".into()))?;
    if &to_hex(&old) != old_hex || from_hex::<32>(new_hex).is_none() {
        return Err(PrintError::Invalid("Certificate confirmation expired or invalid".into()));
    }
    let mut out = String::new();
    for row in fs::read_to_string(hosts.path())?.lines() {
        if row.split_whitespace().next().is_some_and(|s| s.eq_ignore_ascii_case(host_port)) {
            continue;
        }
        out.push_str(row);
        out.push('\n');
    }
    let _ = writeln!(out, "{} {new_hex}", host_port.to_ascii_lowercase());
    atomic_write(hosts.path(), out.as_bytes())?;
    Ok(())
}
