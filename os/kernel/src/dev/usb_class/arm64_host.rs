//! Host-runnable unit tests for pure-Rust ARM64 kernel modules (`cargo test --lib`).

#[path = "../../arch/arm64/board/apple/apple_boot_policy.rs"]
mod apple_boot_policy;
#[path = "../../arch/arm64/board/apple/apple_m0_contract.rs"]
mod apple_m0_contract;
#[path = "../../arch/arm64/board/apple/apple_net_tx.rs"]
mod apple_net_tx;
#[path = "../../arch/arm64/board/apple/apple_smp_ping.rs"]
mod apple_smp_ping;
#[path = "../../arch/arm64/board/apple/apple_video_frame.rs"]
mod apple_video_frame;
#[path = "../../arch/arm64/usb_store.rs"]
mod usb_store;
#[path = "../../arch/arm64/board/apple/apple_mmu.rs"]
mod apple_mmu;
#[path = "../../arch/arm64/board/apple/apple_kexec.rs"]
mod apple_kexec;
#[path = "../../arch/arm64/board/apple/apple_cpu_dvfs.rs"]
mod apple_cpu_dvfs;
