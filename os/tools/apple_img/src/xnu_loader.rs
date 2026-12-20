//! Clean-room offline XNU Mach-O `MH_FILESET` bundler & locked-M4 binary patcher.
//!
//! Reads a decompressed Apple Silicon arm64 Mach-O kernelcache, discovers `pt_attr[6]`
//! automatically from `__DATA_CONST`, flattens segments linearly `[kernel_vmin..kernel_vmax)`,
//! patches `genter` (`0x0020_1420..3f`) -> `hvc` and locked IMPDEF sysregs (`SPRR`, `PMCR0`,
//! `CLPC`, `S3_6_C15_C0_{4,5}`) -> `hvc` per `docs/hw-specs/apple-m4-el2-gxf-sptm.md` §5.3,
//! and prepends the 4 KiB `MKXN` bundle header for single-stream `PushKind::GuestBlob` upload.
#![forbid(unsafe_code)]

use crate::{input, output, usb_host, Result};
use makepad_os_apple_core::xnu_patch::{
    find_pt_attrs, parse_xnu_macho, patch_xnu_exec_slice, vm_prot, xnu_stage_flags,
    XnuBundleHeader, XnuPatchStats, XNU_BUNDLE_HDR_LEN, XNU_BUNDLE_MAGIC,
};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

pub const DEFAULT_STAGE0_CMDLINE: &str = "-v serial=3 debug=0x144 -no_compat_check cpus=1";
pub const DEFAULT_STAGE1_CMDLINE: &str =
    "-v -s serial=3 serial-device-name=uart0 amfi_get_out_of_my_way=1 cs_enforcement_disable=1 aprr_jit=0 debug=0x144 -no_compat_check cpus=2";

/// Parses, flattens, and patches a raw arm64 Mach-O kernelcache into an `MKXN` bundle.
pub fn build_xnu_bundle(
    macho: &[u8],
    stage_flags: u32,
    cmdline: &str,
) -> Result<(Vec<u8>, XnuBundleHeader, XnuPatchStats)> {
    let parsed = parse_xnu_macho(macho).map_err(|e| format!("parse XNU Mach-O failed: {e:?}"))?;
    let flat_len_u64 = parsed
        .kernel_vmax
        .checked_sub(parsed.kernel_vmin)
        .ok_or("invalid kernel VM span")?;
    let flat_len = usize::try_from(flat_len_u64).map_err(|_| "kernel VM span overflow")?;
    if flat_len == 0 || flat_len > 250 * 1024 * 1024 {
        return Err(format!("kernel VM span out of bounds: {flat_len} bytes"));
    }

    // Automatically locate pt_attr[6] inside __DATA_CONST (fallback: scan all RO/RW segments).
    let mut pt_attrs = None;
    for seg in &parsed.segs[..parsed.seg_count] {
        if seg.name_str() == "__DATA_CONST" && seg.filesize != 0 {
            let fo = seg.fileoff as usize;
            let fs = seg.filesize as usize;
            if let Some(found) = find_pt_attrs(seg.vmaddr, &macho[fo..fo + fs]) {
                pt_attrs = Some(found);
                break;
            }
        }
    }
    let pt_attrs = pt_attrs.ok_or("failed to auto-discover pt_attr[6] globals in __DATA_CONST")?;

    let mut bundle = vec![0u8; XNU_BUNDLE_HDR_LEN + flat_len];
    let flat = &mut bundle[XNU_BUNDLE_HDR_LEN..];
    let mut stats = XnuPatchStats::default();

    for seg in &parsed.segs[..parsed.seg_count] {
        let dst_off = (seg.vmaddr - parsed.kernel_vmin) as usize;
        let copy_len = (seg.filesize as usize).min(seg.vmsize as usize);
        let src_off = seg.fileoff as usize;
        if dst_off + copy_len > flat.len() || src_off + copy_len > macho.len() {
            return Err(format!("segment `{}` out of bounds", seg.name_str()));
        }
        flat[dst_off..dst_off + copy_len].copy_from_slice(&macho[src_off..src_off + copy_len]);
        if (seg.initprot & vm_prot::EXEC) != 0
            || matches!(seg.name_str(), "__TEXT_EXEC" | "__TEXT_BOOT_EXEC")
        {
            patch_xnu_exec_slice(&mut flat[dst_off..dst_off + copy_len], &mut stats);
        }
    }

    let mut hdr = XnuBundleHeader {
        stage_flags,
        seg_count: parsed.seg_count as u32,
        kernel_vmin: parsed.kernel_vmin,
        kernel_vmax: parsed.kernel_vmax,
        kernel_entry: parsed.kernel_entry,
        flat_len: flat_len_u64,
        pt_attrs,
        segs: parsed.segs,
        cmdline: [0; 256],
    };
    hdr.set_cmdline(cmdline);
    hdr.encode(&mut bundle[..XNU_BUNDLE_HDR_LEN])
        .ok_or("failed to encode XnuBundleHeader")?;
    Ok((bundle, hdr, stats))
}

fn parse_stage_opts(opts: &[&str]) -> Result<(u32, String)> {
    let mut flags = xnu_stage_flags::PRUNE_ANS
        | xnu_stage_flags::PRUNE_SEP
        | xnu_stage_flags::PRUNE_QSPI
        | xnu_stage_flags::NVME_WRITE_BLOCK
        | xnu_stage_flags::SINGLE_CORE;
    let mut cmdline: Option<String> = None;
    let mut i = 0usize;
    while i < opts.len() {
        match opts[i] {
            "--stage0" => {
                flags |= xnu_stage_flags::PRUNE_ANS | xnu_stage_flags::NVME_WRITE_BLOCK;
                i += 1;
            }
            "--stage1" => {
                flags &= !xnu_stage_flags::PRUNE_ANS;
                flags |= xnu_stage_flags::NVME_WRITE_BLOCK;
                if cmdline.is_none() {
                    cmdline = Some(DEFAULT_STAGE1_CMDLINE.to_string());
                }
                i += 1;
            }
            "--smp" => {
                flags &= !xnu_stage_flags::SINGLE_CORE;
                i += 1;
            }
            "--cmdline" if i + 1 < opts.len() => {
                cmdline = Some(opts[i + 1].to_string());
                i += 2;
            }
            other => return Err(format!("unknown XNU loader option `{other}`")),
        }
    }
    let cmd = cmdline.unwrap_or_else(|| DEFAULT_STAGE0_CMDLINE.to_string());
    if !cmd.split_whitespace().any(|t| t == "cpus=1") {
        flags &= !xnu_stage_flags::SINGLE_CORE;
    }
    Ok((flags, cmd))
}

/// Offline `apple-img pack-xnu <in.macho> <out.mkxn> [--stage0|--stage1] [--cmdline "..."]`.
pub fn pack_xnu(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let strs: Vec<&str> = args
        .iter()
        .map(|s| s.to_str().ok_or_else(|| "non-UTF-8 argument".to_string()))
        .collect::<Result<_>>()?;
    if strs.len() < 2 {
        return Err("usage: apple-img pack-xnu <in.macho> <out.mkxn> [--stage0|--stage1] [--cmdline <str>]".into());
    }
    let (src_path, raw) = input(Path::new(strs[0]))?;
    let dest = Path::new(strs[1]);
    let (flags, cmdline) = parse_stage_opts(&strs[2..])?;
    let (bundle, hdr, stats) = build_xnu_bundle(&raw, flags, &cmdline)?;
    output(dest, &[src_path], &bundle)?;
    writeln!(
        out,
        "packed MKXN: {} bytes (vmin={:#x} vmax={:#x} entry={:#x} segs={} flags={:#x})\n  \
         pt_attrs={:#x?}\n  \
         patched {} insns (genter={} sprr={} pmcr0={} clpc={} s36_c15_c0={})\n  \
         cmdline={:?}",
        bundle.len(),
        hdr.kernel_vmin,
        hdr.kernel_vmax,
        hdr.kernel_entry,
        hdr.seg_count,
        hdr.stage_flags,
        hdr.pt_attrs,
        stats.total(),
        stats.genter_patched,
        stats.sprr_patched,
        stats.pmcr0_patched,
        stats.clpc_patched,
        stats.s36_c15_c0_patched,
        hdr.cmdline_str(),
    )
    .map_err(|e| e.to_string())
}

/// Live `apple-img hv <dev> load-xnu <in.macho_or_mkxn> [--stage0|--stage1] [--cmdline "..."]`.
pub fn load_xnu_usb(dev: &Path, path: &Path, opts: &[&str], out: &mut impl Write) -> Result<()> {
    let (_, raw) = input(path)?;
    let (bundle, hdr, stats_opt) = if raw.starts_with(&XNU_BUNDLE_MAGIC) {
        let hdr = XnuBundleHeader::decode(&raw).ok_or("corrupt MKXN bundle header")?;
        (raw, hdr, None)
    } else {
        let (flags, cmdline) = parse_stage_opts(opts)?;
        let (b, h, s) = build_xnu_bundle(&raw, flags, &cmdline)?;
        (b, h, Some(s))
    };
    if let Some(st) = stats_opt {
        writeln!(
            out,
            "prepared MKXN: {} MiB (entry={:#x}, patched {} insns: genter={} sprr={} pmcr0={} clpc={} s36={})",
            bundle.len() / (1024 * 1024),
            hdr.kernel_entry,
            st.total(),
            st.genter_patched,
            st.sprr_patched,
            st.pmcr0_patched,
            st.clpc_patched,
            st.s36_c15_c0_patched,
        )
        .map_err(|e| e.to_string())?;
    }
    usb_host::push_guest_blob(dev, &bundle, out)
}
