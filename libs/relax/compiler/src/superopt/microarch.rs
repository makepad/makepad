//! Scheduling estimates for the oracle. These describe representative cores and do
//! not enable any instructions. The feature mask remains authoritative.

#![forbid(unsafe_code)]

use super::key::CpuFeatures;

#[derive(Clone, Debug)]
pub struct MicroarchCard {
    pub family: &'static str,
    pub decode_width: u8,
    pub vector_pipes: u8,
    pub vector_bits: u16,
    pub load_ports: u8,
    pub store_ports: u8,
    pub l1d_kib: u32,
    pub line_bytes: u32,
    /// Approximate FP dependency latencies in cycles (FMA, multiply, add).
    pub fp_latency: (u8, u8, u8),
    pub mispredict_cycles: u8,
}

impl MicroarchCard {
    pub fn host(cpu: &CpuFeatures) -> Self {
        if cpu.arch == "aarch64" {
            if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
                return Self {
                    family: "Apple Silicon (performance core)", decode_width: 8, vector_pipes: 4, vector_bits: 128,
                    load_ports: 3, store_ports: 2, l1d_kib: 128, line_bytes: 128, fp_latency: (4, 3, 3), mispredict_cycles: 13,
                };
            }
            return Self {
                family: "generic ARM64", decode_width: 4, vector_pipes: 2, vector_bits: 128,
                load_ports: 2, store_ports: 1, l1d_kib: 32, line_bytes: 64, fp_latency: (4, 4, 3), mispredict_cycles: 12,
            };
        }
        let card = Self {
            family: "generic x86-64", decode_width: 4, vector_pipes: 2,
            // the widest vectors Relax's x64 back end makes: 256 bits
            vector_bits: if cpu.features.iter().any(|f| f == "avx") { 256 } else { 128 },
            load_ports: 2, store_ports: 1, l1d_kib: 32, line_bytes: 64, fp_latency: (4, 4, 4), mispredict_cycles: 16,
        };
        #[cfg(target_arch = "x86_64")]
        let card = card.x86_host();
        card
    }

    /// Keep only a family classification and numeric L1D geometry. In particular
    /// never forward a hypervisor-provided vendor or brand string to the oracle.
    #[cfg(target_arch = "x86_64")]
    fn x86_host(mut self) -> Self {
        use std::arch::x86_64::__cpuid;
        let root = __cpuid(0);
        match (&root.ebx.to_le_bytes(), &root.edx.to_le_bytes(), &root.ecx.to_le_bytes()) {
            (b"Genu", b"ineI", b"ntel") => {
                self.family = "Intel x86-64";
                if root.eax >= 4 {
                    let cache = __cpuid(4);
                    if cache.eax & 0x1f == 1 && (cache.eax >> 5) & 7 == 1 {
                        let line = (cache.ebx & 4095) + 1;
                        let partitions = ((cache.ebx >> 12) & 1023) + 1;
                        let ways = (cache.ebx >> 22) + 1;
                        let bytes = u128::from(line * partitions) * u128::from(ways) * (u128::from(cache.ecx) + 1);
                        if let Ok(kib @ 1..) = u32::try_from(bytes / 1024) {
                            self.l1d_kib = kib;
                            self.line_bytes = line;
                        }
                    }
                }
            }
            (b"Auth", b"enti", b"cAMD") => {
                self.family = "AMD x86-64";
                if root.eax >= 1 {
                    let id = __cpuid(1).eax;
                    if (id >> 8) & 0xf == 0xf && (id >> 20) & 0xff >= 8 {
                        self.family = "AMD Zen";
                        self.fp_latency = (4, 3, 3);
                    }
                }
                if __cpuid(0x8000_0000).eax >= 0x8000_0005 {
                    let cache = __cpuid(0x8000_0005).ecx;
                    if cache >> 24 != 0 && cache & 255 != 0 {
                        self.l1d_kib = cache >> 24;
                        self.line_bytes = cache & 255;
                    }
                }
            }
            _ => {}
        }
        self
    }

    pub fn l1_load_bytes_per_cycle(&self) -> u32 {
        u32::from(self.load_ports) * u32::from(self.vector_bits) / 8
    }

    pub fn describe(&self) -> String {
        let (fma, mul, add) = self.fp_latency;
        format!(
            "{} estimates — decode {} instructions/cycle, {} vector pipes x {} bits, {} load + {} store ports.\n\
             L1D {} KiB, {} B lines. Unaligned loads may be cheap within a line, costlier across lines or pages.\n\
             FP latency (cycles) FMA {}, mul {}, add {}. Branch mispredict ~{} cycles. Use only listed CPU features.\n",
            self.family, self.decode_width, self.vector_pipes, self.vector_bits, self.load_ports, self.store_ports,
            self.l1d_kib, self.line_bytes, fma, mul, add, self.mispredict_cycles
        )
    }
}

#[derive(Clone, Debug)]
pub struct BaselineProfile {
    pub ns_per_call: f64,
    pub ns_per_elem: Option<f64>,
    pub bytes_per_call: f64,
    pub bottleneck: String,
}

impl BaselineProfile {
    pub fn describe(&self, card: &MicroarchCard) -> String {
        let peak = card.l1_load_bytes_per_cycle();
        let mut s = format!("O3 measured {:.3} ns/call", self.ns_per_call);
        if let Some(ns) = self.ns_per_elem {
            s += &format!(", estimated {:.4} ns/elem", ns);
        }
        s += &format!(". Estimated L1 load roofline ~{} B/cycle", peak);
        if self.bytes_per_call > 0.0 {
            s += &format!(" (~{:.1} cycles to read {:.0} B once if resident)", self.bytes_per_call / f64::from(peak), self.bytes_per_call);
        }
        s += &format!(".\nPotential bottleneck — {}.\n", self.bottleneck);
        s
    }
}
