use alloc::{string::String, vec::Vec};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BackendId {
    Cuda, Metal, Vulkan, BareMetalNv, BareMetalAgx, BareMetalAmd, BareMetalIntel,
    BareMetalV3d, BareMetalAne, CoreMlAne, CpuMatrix, CpuScalar,
}

/// The ordinal identifies an adapter in the current inventory, never a cache target.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DeviceId {
    pub backend: BackendId,
    pub ordinal: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ExecutionTier {
    ProgrammableCompute,
    CompiledNeuralGraph,
    CpuMatrix,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CoherencyMode {
    #[default]
    ExplicitFlush,
    /// Requires evidence for this allocation and both participating engines.
    HardwareCoherent,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Preemption {
    #[default]
    Unknown,
    Batch,
    Dispatch,
    Threadgroup,
    Instruction,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Precision {
    F32, F16, Bf16, F8E4M3, F8E5M2, NvFp4E2M1Ue4M3, Int8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MatrixTile {
    pub input: Precision,
    pub accumulator: Precision,
    pub mnk: [u16; 3],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendCapabilities {
    pub device: DeviceId,
    pub name: String,
    pub architecture: Option<(u32, u32)>,
    pub device_memory_bytes: u64,
    pub matrix_precisions: Vec<Precision>,
    pub cooperative_tiles: Vec<MatrixTile>,
    pub unified_memory: bool,
    pub coherency: CoherencyMode,
    pub subgroup_size: u32,
    pub max_threads_per_group: u32,
    pub max_threadgroup_bytes: u32,
    pub sram_bytes: u64,
    pub graph_capture: bool,
    pub prefers_splash_gemm: bool,
    pub preemption: Preemption,
}

impl BackendCapabilities {
    /// Unknown limits are zero. Adapters populate only verified capabilities.
    pub fn new(device: DeviceId) -> Self {
        Self {
            device, name: String::new(), architecture: None, device_memory_bytes: 0,
            matrix_precisions: Vec::new(), cooperative_tiles: Vec::new(),
            unified_memory: false, coherency: CoherencyMode::default(), subgroup_size: 0,
            max_threads_per_group: 0, max_threadgroup_bytes: 0, sram_bytes: 0,
            graph_capture: false, prefers_splash_gemm: false, preemption: Preemption::Unknown,
        }
    }
}
