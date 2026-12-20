use makepad_os_core::hal::CoreRole;

/// The RK3399's six cores: four Cortex-A53 (cluster 0) for the OS and the JIT, two Cortex-A72
/// (cluster 1) for hard real-time acquisition and the waveform UI.
pub const RK3399_CORES: [(u64, CoreRole); 6] =
    [(0x000, CoreRole::OsJit), (0x001, CoreRole::OsJit), (0x002, CoreRole::OsJit), (0x003, CoreRole::OsJit), (0x100, CoreRole::HardRt), (0x101, CoreRole::HardRt)];

/// The role of a core by its MPIDR on a big.LITTLE RK3399: cluster 1 is the big one.
pub const fn rk3399_role(mpidr: u64) -> CoreRole {
    if (mpidr >> 8) & 0xFF == 1 {
        CoreRole::HardRt
    } else {
        CoreRole::OsJit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_roles_match_topology() {
        for (mpidr, role) in RK3399_CORES {
            assert_eq!(rk3399_role(mpidr), role, "{mpidr:#x}");
        }
        assert_eq!(RK3399_CORES.iter().filter(|c| c.1 == CoreRole::HardRt).count(), 2, "two A72 Hard-RT cores");
    }
}
