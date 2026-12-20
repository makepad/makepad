/// Whether the CPU running the JIT'd code has ARMv8.1 LSE atomics (`cas`, `ldadd`, ...). Every
/// Apple arm64 CPU does; Android and Linux ask the kernel (HWCAP_ATOMICS: Cortex-A53/A73 class
/// cores have none). `RELAX_NO_LSE=1` forces the ARMv8.0 exclusive-load/store loops (to test
/// them on an LSE machine; stored code is keyed by this class, relax-compiler codegen_id::target_tag).
pub fn lse_atomics() -> bool {
    static LSE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LSE.get_or_init(|| {
        if std::env::var_os("RELAX_NO_LSE").is_some_and(|v| !v.is_empty()) {
            return false;
        }
        #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
        {
            extern "C" {
                fn getauxval(t: u64) -> u64;
            }
            const AT_HWCAP: u64 = 16;
            const HWCAP_ATOMICS: u64 = 1 << 8;
            return unsafe { getauxval(AT_HWCAP) } & HWCAP_ATOMICS != 0;
        }
        #[allow(unreachable_code)]
        true
    })
}

/// Keep the register allocator and emitter on the same target CPU. Bare metal
/// always uses ARMv8.0 exclusive accesses, even on an LSE-capable build host.
pub fn target_lse_atomics(options: &relax_session::Options) -> bool {
    options.target != "aarch64-unknown-none" && options.cpu.arm_lse.unwrap_or_else(lse_atomics)
}

/// Whether the CPU running the JIT'd code has FEAT_DotProd (`sdot` / `udot`, ARMv8.2's
/// optional and ARMv8.4's required dot products). Every Apple arm64 CPU does; Android and Linux
/// ask the kernel (HWCAP_ASIMDDP: Cortex-A53/A72 class cores have none). `RELAX_NO_DOTPROD=1`
/// expands them (legal.rs) on a machine that has them.
pub fn dotprod() -> bool {
    static DOT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DOT.get_or_init(|| {
        if std::env::var_os("RELAX_NO_DOTPROD").is_some_and(|v| !v.is_empty()) {
            return false;
        }
        #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
        let probe = {
            extern "C" {
                fn getauxval(t: u64) -> u64;
            }
            const AT_HWCAP: u64 = 16;
            const HWCAP_ASIMDDP: u64 = 1 << 20;
            // SAFETY: getauxval only reads the process's auxiliary vector
            (unsafe { getauxval(AT_HWCAP) } & HWCAP_ASIMDDP) != 0
        };
        #[cfg(not(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android"))))]
        let probe = cfg!(all(target_arch = "aarch64", target_vendor = "apple"));
        probe
    })
}

/// Whether code for `options`' target may use `sdot` / `udot`. An explicit `arm_dotprod`
/// decides. Without one only the host's own CPU is probed: a target CPU named by its other
/// features (`arm_lse` set: AOT images, cross-target caches) is taken to have none, so an ARMv8.0
/// image built on a dot-product host never carries them; bare metal never does.
pub fn target_dotprod(options: &relax_session::Options) -> bool {
    options.target != "aarch64-unknown-none" && options.cpu.arm_dotprod.unwrap_or_else(|| options.cpu.arm_lse.is_none() && dotprod())
}
