#![forbid(unsafe_code)]
use crate::{cache, mil, runtime, ComputeUnits};
use makepad_ai_accel::*;
use std::{collections::BTreeMap, path::PathBuf};

/// A synchronous inference worker. Construct and use it off the UI thread.
/// Each enqueue returns a retired fence. Cancellation during prediction is
/// observed after Core ML releases the arrays. Discard such outputs.
pub struct CoreMlBackend {
    pool: ResourcePool<runtime::Array, TensorSpec>,
    caps: BackendCapabilities,
    root: PathBuf,
    units: ComputeUnits,
    version: Vec<u8>,
    models: BTreeMap<u64, (runtime::Model, cache::Artifact)>,
    mappings: BTreeMap<u64, MappingHandle>,
    slot: u64,
}

impl CoreMlBackend {
    pub fn new(root: impl Into<PathBuf>, units: ComputeUnits) -> AccelResult<Self> {
        let version = runtime::version()?;
        let device = DeviceId { backend: BackendId::CoreMlAne, ordinal: 0 };
        let mut caps = BackendCapabilities::new(device);
        caps.name = format!("Core ML ({units:?})");
        Ok(Self {
            pool: ResourcePool::new(device, 0, 0)?, caps, root: root.into(), units, version,
            models: BTreeMap::new(), mappings: BTreeMap::new(), slot: 0,
        })
    }

    /// Apply one optional pointwise operation to each exported feature.
    pub fn compile_with_outputs(&mut self, graph: &NeuralGraph, weights: Weights,
        outputs: &[mil::OutputOp]) -> AccelResult<CompiledGraphHandle> {
        let key = cache::key_with_outputs(graph, &weights, &self.version, outputs)?;
        let artifact = cache::load_or_build(&self.root, &key, |dst| {
            let package = mil::emit_with_outputs(graph, &weights, outputs)?;
            let scratch = cache::Scratch::new(&std::env::temp_dir()).map_err(|_| AccelError::InvalidResource)?;
            let path = scratch.0.join("graph.mlpackage");
            package.write(&path).map_err(|_| AccelError::InvalidResource)?;
            let compiled = cache::Scratch(runtime::compile(&path)?);
            compiled.install(dst).map_err(|_| AccelError::InvalidResource)
        })?;
        let model = runtime::Model::load(&artifact.path, self.units)?;
        let handle = self.pool.issue_graph(graph, weights)?;
        self.models.insert(handle.id(), (model, artifact));
        Ok(handle)
    }

    pub fn artifact(&self, compiled: &CompiledGraphHandle) -> AccelResult<&cache::Artifact> {
        self.stream().check(compiled.stream())?;
        self.models.get(&compiled.id()).map(|p| &p.1).ok_or(AccelError::InvalidResource)
    }

    /// Access mode describes device access. A read-only input may be
    /// overwritten by its host owner between predictions.
    pub fn allocate(&mut self, spec: &TensorSpec, access: AccessMode) -> AccelResult<TensorView> {
        let alignment = match spec.encoding {
            StorageEncoding::F32 => 4, StorageEncoding::F16 => 2,
            _ => return Err(AccelError::Unsupported(UnsupportedReason::Precision)),
        };
        let array = runtime::Array::new(spec)?;
        let bytes = spec.required_bytes()?;
        let domain = if array.is_pixel_buffer() { MemDomain::UnifiedShared } else { MemDomain::HostCpu };
        self.slot = self.slot.checked_add(1).ok_or(AccelError::Overflow)?;
        let handle = self.pool.register(self.slot, AllocationInfo { bytes, alignment, domain }, array)?;
        let map = self.pool.map(&handle, 0, access, CoherencyMode::ExplicitFlush, spec.clone())?;
        self.mappings.insert(self.slot, map.clone());
        TensorView::new(map, 0, bytes, spec.clone(), access)
    }

    fn array(&mut self, view: &TensorView) -> AccelResult<&mut runtime::Array> {
        if view.offset() != 0 || self.pool.resolve(view.mapping())? != view.spec() {
            return Err(AccelError::InvalidResource);
        }
        self.pool.idle_backing(view.buffer())
    }

    pub fn write_f32(&mut self, view: &TensorView, values: &[f32]) -> AccelResult<()> {
        self.array(view)?.write(values)
    }

    pub fn read_f32(&mut self, view: &TensorView) -> AccelResult<Vec<f32>> {
        self.array(view)?.read()
    }

    /// The u16 values are IEEE binary16 bit patterns.
    pub fn write_f16(&mut self, view: &TensorView, bits: &[u16]) -> AccelResult<()> {
        self.array(view)?.write(bits)
    }

    pub fn read_f16(&mut self, view: &TensorView) -> AccelResult<Vec<u16>> {
        self.array(view)?.read()
    }

    pub fn free(&mut self, view: TensorView) -> AccelResult<()> {
        self.pool.unmap(view.mapping(), |_| Ok(()))?;
        self.mappings.remove(&view.buffer().slot());
        self.pool.free(view.buffer())?;
        Ok(())
    }

    fn submit(&mut self, bindings: OwnedBindings, cancel: CancelToken) -> AccelResult<SubmitOutcome<FenceHandle>> {
        cancel.check()?;
        let id = bindings.compiled.id();
        self.artifact(&bindings.compiled)?;
        let mut arrays = Vec::new();
        let inputs = bindings.inputs.len();
        for view in bindings.inputs.iter().chain(&bindings.outputs) {
            arrays.push(self.array(view)?.clone());
        }
        let guard = self.pool.bind(bindings)?;
        // Host access ends before dispatch. MLMultiArray and CoreVideo own
        // cache maintenance, including the lock/unlock pairs on CPU access.
        let result = self.pool.submit(guard, &cancel, |_, _| Ok(()), |_| Ok(()));
        if let SubmitOutcome::Accepted(fence) = result {
            let (inputs, outputs) = arrays.split_at(inputs);
            let prediction = cancel.check().and_then(|_| self.models[&id].0.predict(inputs, outputs));
            let state = match prediction.and_then(|_| cancel.check()) {
                Ok(()) => FenceState::Completed,
                Err(AccelError::Cancelled) => FenceState::Cancelled,
                Err(e) => FenceState::Failed(e),
            };
            self.pool.retire(fence, state, |_, _| Ok(()))?;
        }
        Ok(result)
    }
}

impl Drop for CoreMlBackend {
    fn drop(&mut self) {
        for mapping in self.mappings.values() {
            let _ = self.pool.unmap(mapping, |_| Ok(()));
        }
    }
}

impl FenceBackend for CoreMlBackend {
    fn caps(&self) -> &BackendCapabilities { &self.caps }
    fn stream(&self) -> StreamId { self.pool.stream() }
    fn fence_state(&mut self, fence: FenceHandle) -> AccelResult<FenceState> { self.pool.state(fence) }
    fn release_fence(&mut self, fence: FenceHandle) -> AccelResult<()> { self.pool.release_fence(fence) }
}

impl NeuralGraphBackend for CoreMlBackend {
    fn compile(&mut self, graph: &NeuralGraph, weights: Weights) -> AccelResult<CompiledGraphHandle> {
        self.compile_with_outputs(graph, weights, &[])
    }

    fn enqueue(&mut self, bindings: OwnedBindings, cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        self.submit(bindings, cancel).unwrap_or_else(Into::into)
    }

    fn destroy(&mut self, compiled: CompiledGraphHandle) -> AccelResult<()> {
        self.stream().check(compiled.stream())?;
        self.models.remove(&compiled.id()).ok_or(AccelError::InvalidResource)?;
        Ok(())
    }
}
