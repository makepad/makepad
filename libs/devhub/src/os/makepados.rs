//! Hardware supplied by the resident JIT host. This path can also run in a host test without
//! the kernel, a Linux procfs or the checkout applier.

#![forbid(unsafe_code)]

use crate::embed::Hardware;
use crate::lease::{caps, Caps, Temp};
use makepad_compact_str::CompactStr;

pub(crate) fn hardware(h: Hardware) -> Caps {
    let mut features: Vec<CompactStr> = ["domain-runs", "git-blobs", "overlay-edits", "nested", "ship-done", "detach", "tell"]
        .map(Into::into).into();
    if h.vm.iter().any(|v| v.starts_with("linux-")) {
        features.push("vm-linux".into());
        if h.vulkan == "venus" { features.push("vm-vulkan".into()); }
    }
    let busy = h.gpu_busy_pct.filter(|v| (0.0..=100.0).contains(v));
    if busy.is_some() { features.push("gpu-quiet".into()); }
    let shared = !h.shared_gpu.is_empty();
    Caps {
        os: h.os.into(),
        arch: h.arch.into(),
        cpu_target: caps::cpu_target(&h.cpu).into(),
        cpu: h.cpu.into(),
        load1: h.load1,
        cpu_pct: (h.cores != 0).then(|| (100.0 * h.load1 / f64::from(h.cores)).clamp(0.0, 100.0)),
        temps: h.cpu_temp_c.filter(|t| t.is_finite()).map(|c| Temp { sensor: "cpu:package".into(), c, limit: None }).into_iter().collect(),
        display: h.display,
        input_idle_ms: h.input_idle_ms,
        watched: h.watched,
        hub_rev: h.hub_rev.into(),
        deploy: h.deploy_rev.into(),
        disk_free_gb: h.disk_free_gb,
        disk_total_gb: h.disk_total_gb,
        disk_floor_gb: h.disk_floor_gb,
        ram_resident_gb: h.ram_resident_gb,
        cores: h.cores,
        ram_gb: h.ram_gb,
        ram_avail_gb: h.ram_avail_gb,
        // The shared-GPU wire field carries utilization without inventing dedicated VRAM.
        mac_gpu: busy.filter(|_| shared).map(|pct| (pct, Vec::new())),
        gpu_busy: busy.filter(|_| !shared && h.gpus.len() == 1).map(|pct| (pct, 0.0)).into_iter().collect(),
        gpus: h.gpus,
        shared_gpu: h.shared_gpu.into(),
        no_vm: if h.vm.is_empty() { h.no_vm } else { String::new() },
        vm: h.vm,
        vm_cores: h.vm_cores,
        vm_ram_gb: h.vm_ram_gb,
        vm_swap_gb: h.vm_swap_gb,
        rustc: h.rustc.into(),
        rust_targets: h.rust_targets,
        vm_pool: h.vm_pool,
        vulkan: h.vulkan.into(),
        features,
        ..Default::default()
    }
}
