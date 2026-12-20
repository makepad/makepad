//! Placement across already registered workers. OS admission and hardware
//! qualification stay with the owner of the selected device.
use crate::{BackendCapabilities, CancelToken, ComputeBackend, CpuMatrixBackend, ExecutionTier,
    MatrixTile, NeuralGraphBackend, Precision, SubmitOutcome, UnsupportedReason, WorkloadClass};
use alloc::{boxed::Box, vec::Vec};

pub enum Backend {
    Compute(Box<dyn ComputeBackend>),
    Graph(Box<dyn NeuralGraphBackend>),
    Cpu(Box<dyn CpuMatrixBackend>),
}

impl Backend {
    pub fn caps(&self) -> &BackendCapabilities {
        match self {
            Self::Compute(b) => b.caps(),
            Self::Graph(b) => b.caps(),
            Self::Cpu(b) => b.caps(),
        }
    }

    pub fn tier(&self) -> ExecutionTier {
        match self {
            Self::Compute(_) => ExecutionTier::ProgrammableCompute,
            Self::Graph(_) => ExecutionTier::CompiledNeuralGraph,
            Self::Cpu(_) => ExecutionTier::CpuMatrix,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShapeMode {
    Static,
    Dynamic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fallback {
    Disabled,
    OnUnsupported,
}

#[derive(Clone, Copy, Debug)]
pub struct Workload {
    pub class: WorkloadClass,
    pub shapes: ShapeMode,
    pub precision: Precision,
    pub tile: Option<MatrixTile>,
    pub requires_capture: bool,
    pub fallback: Fallback,
}

impl Workload {
    fn preference(self) -> [ExecutionTier; 3] {
        use ExecutionTier::*;
        match (self.shapes, self.class) {
            (ShapeMode::Static, WorkloadClass::RealtimeAi) =>
                [CompiledNeuralGraph, CpuMatrix, ProgrammableCompute],
            (ShapeMode::Static, _) => [CompiledNeuralGraph, ProgrammableCompute, CpuMatrix],
            (ShapeMode::Dynamic, WorkloadClass::RealtimeAi) =>
                [CpuMatrix, ProgrammableCompute, CompiledNeuralGraph],
            (ShapeMode::Dynamic, _) => [ProgrammableCompute, CpuMatrix, CompiledNeuralGraph],
        }
    }

    fn eligible(self, backend: &Backend) -> bool {
        let caps = backend.caps();
        !(self.shapes == ShapeMode::Dynamic && matches!(backend, Backend::Graph(_))) &&
            (!self.requires_capture || (matches!(backend, Backend::Compute(_)) && caps.graph_capture)) &&
            caps.matrix_precisions.contains(&self.precision) &&
            self.tile.is_none_or(|tile| tile.input == self.precision && caps.cooperative_tiles.contains(&tile))
    }
}

#[derive(Default)]
pub struct AccelRouter {
    backends: Vec<Backend>,
}

impl AccelRouter {
    pub fn register(&mut self, backend: Backend) {
        self.backends.push(backend);
    }

    /// The caller supplies stage-specific execution for each supported tier.
    /// Ties follow registration order. Preserve accepted fences even if a
    /// concurrent cancellation arrives during the kick.
    pub fn dispatch<T>(&mut self, work: Workload, cancel: &CancelToken,
        mut attempt: impl FnMut(&mut Backend, &CancelToken) -> SubmitOutcome<T>) -> SubmitOutcome<T> {
        let mut reason = UnsupportedReason::Backend;
        for tier in work.preference() {
            for backend in &mut self.backends {
                if cancel.check().is_err() { return SubmitOutcome::Cancelled }
                if backend.tier() != tier || !work.eligible(backend) { continue }
                match attempt(backend, cancel) {
                    SubmitOutcome::Accepted(value) => return SubmitOutcome::Accepted(value),
                    _ if cancel.check().is_err() => return SubmitOutcome::Cancelled,
                    SubmitOutcome::Unsupported(why) if work.fallback == Fallback::OnUnsupported => reason = why,
                    other => return other,
                }
            }
        }
        if cancel.check().is_err() { SubmitOutcome::Cancelled } else { SubmitOutcome::Unsupported(reason) }
    }
}
