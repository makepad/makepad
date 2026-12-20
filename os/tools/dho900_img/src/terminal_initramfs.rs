//! Build a deterministic Linux newc archive using a locally supplied static BusyBox.
use crate::Result;

const INIT: &[u8] = b"#!/bin/sh
export PATH=/bin HOME=/root TERM=xterm-256color
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
cd /root
echo 'MakepadOS Linux console'
uname -srmo
exec setsid cttyhack /bin/sh -i
";

pub fn build(busybox: &[u8]) -> Result<Vec<u8>> {
    if !busybox.starts_with(b"\x7fELF\x02\x01") || busybox.len() < 64 || busybox.len() > u32::MAX as usize {
        return Err("Supply a static 64-bit little-endian BusyBox ELF".into());
    }
    let mut out = Vec::new();
    let mut inode = 0u32;
    let mut entry = |name: &str, mode: u32, data: &[u8], major: u32, minor: u32| {
        inode += 1;
        out.extend_from_slice(b"070701");
        for field in [inode, mode, 0, 0, 1, 0, data.len() as u32, 0, 0, major, minor, name.len() as u32 + 1, 0] {
            out.extend_from_slice(format!("{field:08x}").as_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    };
    for dir in ["bin", "dev", "etc", "proc", "sys", "tmp", "root"] {
        entry(dir, 0o40755, &[], 0, 0);
    }
    entry("dev/console", 0o20600, &[], 5, 1);
    entry("dev/null", 0o20666, &[], 1, 3);
    entry("bin/busybox", 0o100755, busybox, 0, 0);
    entry("bin/sh", 0o120777, b"busybox", 0, 0);
    entry("etc/passwd", 0o100644, b"root:x:0:0:root:/root:/bin/sh\n", 0, 0);
    entry("init", 0o100755, INIT, 0, 0);
    entry("TRAILER!!!", 0, &[], 0, 0);
    out.resize(out.len().next_multiple_of(512), 0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newc_contains_shell_and_executable_init() {
        assert!(build(b"").is_err());
        let mut elf = [0; 65];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        let archive = build(&elf).unwrap();
        assert_eq!(archive.len() % 512, 0);
        let mut rest = archive.as_slice();
        let mut files = std::collections::BTreeMap::new();
        loop {
            assert_eq!(&rest[..6], b"070701");
            let field = |i: usize| {
                let start = 6 + i * 8;
                usize::from_str_radix(std::str::from_utf8(&rest[start..start + 8]).unwrap(), 16).unwrap()
            };
            let name = std::str::from_utf8(&rest[110..109 + field(11)]).unwrap();
            if name == "TRAILER!!!" { break; }
            let start = (110 + field(11)).next_multiple_of(4);
            let end = start + field(6);
            files.insert(name, (field(1), &rest[start..end]));
            rest = &rest[end.next_multiple_of(4)..];
        }
        assert_eq!(files["bin/sh"], (0o120777, b"busybox".as_slice()));
        assert_eq!(files["bin/busybox"], (0o100755, elf.as_slice()));
        assert_eq!(files["init"], (0o100755, INIT));
    }
}
