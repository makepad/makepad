//! Shared synthetic images for the packer and the two staging clients.
//! Inputs exercise the loaders' file formats. No guest code is executed.
use makepad_os_vm_img::{build, Arch, Build};
use std::{fs, path::{Path, PathBuf}};

pub fn elf(arch: Arch) -> Vec<u8> {
    let mut bytes = vec![0; 128];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16] = 2;
    bytes[18] = match arch { Arch::X86_64 => 62, Arch::Aarch64 => 183 };
    bytes[20] = 1;
    bytes[24..32].copy_from_slice(&0x20_0078u64.to_le_bytes());
    bytes[32] = 64;
    bytes[52] = 64;
    bytes[54] = 56;
    bytes[56] = 1;
    bytes[64] = 1;
    bytes[68] = 5;
    bytes[80..88].copy_from_slice(&0x20_0000u64.to_le_bytes());
    bytes[88..96].copy_from_slice(&0x20_0000u64.to_le_bytes());
    bytes[96] = 128;
    bytes[104] = 128;
    bytes[112..120].copy_from_slice(&4096u64.to_le_bytes());
    bytes
}

pub fn inputs(base: &Path, arch: Arch, with_initrd: bool) -> Build {
    let rootfs = base.join("rootfs");
    let init = base.join("agent-init");
    let kernel = base.join("kernel");
    fs::create_dir(&rootfs).unwrap();
    fs::write(&init, elf(arch)).unwrap();
    let bytes = match arch {
        Arch::X86_64 => elf(arch),
        Arch::Aarch64 => {
            let mut image = vec![0; 128];
            image[16..24].copy_from_slice(&4096u64.to_le_bytes());
            image[24] = 0xa;
            image[56..60].copy_from_slice(b"ARM\x64");
            image
        }
    };
    fs::write(&kernel, bytes).unwrap();
    let initrd = with_initrd.then(|| {
        let path = base.join("ramdisk");
        fs::write(&path, b"initrd fixture").unwrap();
        path
    });
    Build { arch, rootfs, init, kernel, initrd, cargo_cache: None, target_mib: 1 }
}

pub fn guest(base: &Path, arch: Arch, with_initrd: bool) -> PathBuf {
    let out = base.join("guest");
    build(&inputs(base, arch, with_initrd), &out).unwrap();
    out
}
