//! Host-only extended state stays out of MakepadOS, even on a Linux triple.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuMatrixCaps {
    pub makepad_os: bool,
    pub neon: bool,
    pub dotprod: bool,
    pub fp16: bool,
    pub sme: bool,
    pub sme2: bool,
    pub sme_f32f32: bool,
    pub sme_f16f16: bool,
    pub sme_i16i64: bool,
    /// Effective streaming vector length for the F32 kernel, or zero.
    pub svl_bytes: usize,
    pub avx2: bool,
    pub fma: bool,
    pub f16c: bool,
    pub avx512vnni: bool,
}

/// Safe to query on a worker before its first decode. Only static CPU
/// features are cached. SVL belongs to the calling thread.
pub fn detect() -> CpuMatrixCaps {
    let caps = features();
    #[cfg(all(feature = "std", not(makepad_os), not(relax), target_arch = "aarch64", target_os = "macos"))]
    if caps.sme && caps.sme2 && caps.sme_f32f32 {
        return CpuMatrixCaps { svl_bytes: crate::sme2::svl_bytes(), ..caps };
    }
    caps
}

pub(crate) fn features() -> CpuMatrixCaps {
    #[cfg(all(feature = "std", not(makepad_os)))]
    {
        static CAPS: std::sync::OnceLock<CpuMatrixCaps> = std::sync::OnceLock::new();
        *CAPS.get_or_init(probe)
    }
    #[cfg(any(not(feature = "std"), makepad_os))]
    probe()
}

fn probe() -> CpuMatrixCaps {
    let caps = CpuMatrixCaps { makepad_os: cfg!(makepad_os), ..CpuMatrixCaps::default() };
    #[cfg(all(feature = "std", not(makepad_os), target_arch = "x86_64"))]
    let caps = CpuMatrixCaps {
        avx2: std::is_x86_feature_detected!("avx2"),
        fma: std::is_x86_feature_detected!("fma"),
        f16c: std::is_x86_feature_detected!("f16c"),
        avx512vnni: std::is_x86_feature_detected!("avx512f") &&
            std::is_x86_feature_detected!("avx512vnni"),
        ..caps
    };
    #[cfg(all(feature = "std", not(makepad_os), target_arch = "aarch64"))]
    let caps = CpuMatrixCaps {
        neon: std::arch::is_aarch64_feature_detected!("neon"),
        dotprod: std::arch::is_aarch64_feature_detected!("dotprod"),
        fp16: std::arch::is_aarch64_feature_detected!("fp16"),
        ..caps
    };
    #[cfg(all(any(not(feature = "std"), makepad_os), target_arch = "aarch64"))]
    let caps = CpuMatrixCaps {
        neon: cfg!(target_feature = "neon"),
        dotprod: cfg!(target_feature = "dotprod"),
        fp16: cfg!(target_feature = "fp16"),
        ..caps
    };
    #[cfg(all(feature = "std", not(makepad_os), not(relax), target_arch = "aarch64", target_os = "macos"))]
    let caps = crate::sme2::probe(caps);
    caps
}
