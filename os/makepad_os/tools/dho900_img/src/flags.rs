//! Strict command-line parsing shared by the `dho900-img` subcommands: unknown or repeated
//! options are refused before any output is created.

use crate::Result;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

pub struct Flags<'a>(std::collections::BTreeMap<&'a str, &'a str>);

impl<'a> Flags<'a> {
    pub fn parse(args: &'a [String], values: &[&str], switches: &[&str]) -> Result<Self> {
        let mut flags = std::collections::BTreeMap::new();
        let mut iter = args.iter().map(String::as_str);
        while let Some(flag) = iter.next() {
            let value = if switches.contains(&flag) {
                ""
            } else if values.contains(&flag) {
                iter.next().filter(|v| !v.starts_with("--")).ok_or_else(|| format!("{flag} requires a value"))?
            } else {
                return Err(format!("unknown option {flag}"));
            };
            if flags.insert(flag, value).is_some() {
                return Err(format!("duplicate option {flag}"));
            }
        }
        Ok(Self(flags))
    }

    pub fn get(&self, key: &str) -> Option<&'a str> {
        self.0.get(key).copied()
    }

    pub fn require(&self, key: &str) -> Result<&'a str> {
        self.get(key).ok_or_else(|| format!("{key} is required"))
    }

    pub fn mib(&self, key: &str, min: u64) -> Result<u64> {
        self.get(key)
            .unwrap_or("2048")
            .parse::<u64>()
            .ok()
            .filter(|&n| n >= min)
            .ok_or_else(|| format!("{key} must be a whole number of at least {min} MiB"))
    }

    /// `--max-strikes`, 2..=5, default 3.
    pub fn max_strikes(&self) -> Result<u8> {
        self.get("--max-strikes")
            .unwrap_or("3")
            .parse::<u8>()
            .ok()
            .filter(|n| (2..=5).contains(n))
            .ok_or_else(|| "--max-strikes must be in 2..=5".to_string())
    }

    /// `--internal-store-mib`, 0 (none) or at least 1024.
    pub fn internal_store_mib(&self) -> Result<u32> {
        self.get("--internal-store-mib")
            .unwrap_or("0")
            .parse::<u32>()
            .ok()
            .filter(|&n| n == 0 || n >= 1024)
            .ok_or_else(|| "--internal-store-mib must be 0 or >= 1024".to_string())
    }
}

/// The scope's ADB-over-TCP address: an IPv4 address and `--port` (default 55555).
pub fn adb_addr(ip: &str, port: Option<&str>) -> Result<SocketAddr> {
    let port: u16 = port
        .unwrap_or("55555")
        .parse()
        .map_err(|_| "--port must be a valid TCP port (default 55555)".to_string())?;
    let ip: Ipv4Addr = ip.parse().map_err(|_| format!("invalid IPv4 address {ip:?}"))?;
    Ok(SocketAddr::V4(SocketAddrV4::new(ip, port)))
}
