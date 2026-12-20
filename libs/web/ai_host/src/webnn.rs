#![forbid(unsafe_code)]
//! Context-local WebNN resources. Inference uses immutable input snapshots
//! outside the handle tables. Only a successful dispatch publishes outputs.

use crate::budget::{self, Budget, Charge};
use crate::webnn_lower::{Data, Plan, Target};
use makepad_ai_accel::CancelToken;
use makepad_web_types::ai::*;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}};

type Result<T> = std::result::Result<T, WebNnError>;

struct Tensor {
    desc: WebNnTensorDesc,
    data: Data,
    _charge: Charge,
}

#[derive(Default)]
struct Handles {
    tensors: HashMap<u64, Arc<Tensor>>,
    graphs: HashMap<u64, Arc<Plan>>,
}

struct Context {
    target: Target,
    cancel: CancelToken,
    budget: Arc<Budget>,
    handles: Mutex<Handles>,
}

impl Context {
    fn check(&self) -> Result<()> {
        self.cancel.check().map_err(|_| WebNnError::Aborted)
    }
}

/// A host service, shared by documents. The global handle namespace also
/// prevents a stale id from accidentally selecting another context's tensor.
#[derive(Default)]
pub struct HostWebNnBackend {
    reference: bool,
    next: AtomicU64,
    contexts: Mutex<HashMap<u64, Arc<Context>>>,
    bytes: Arc<AtomicU64>,
}

impl HostWebNnBackend {
    pub fn reference_only() -> Self {
        Self { reference: true, ..Self::default() }
    }

    pub fn live_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Acquire)
    }

    fn id(&self) -> Result<u64> {
        self.next.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map(|n| n + 1).map_err(|_| WebNnError::QuotaExceeded)
    }

    fn context(&self, id: u64) -> Result<Arc<Context>> {
        self.contexts.lock().unwrap().get(&id).cloned().ok_or(WebNnError::ContextLost)
    }
}

impl WebNnBackend for HostWebNnBackend {
    fn capabilities(&self, device: WebNnDeviceType) -> WebNnCapabilities {
        Target::select(device, self.reference).capabilities()
    }

    fn create_context(&self, origin: &str, device: WebNnDeviceType, quota: u64) -> Result<u64> {
        if origin.is_empty() || origin == "null" { return Err(WebNnError::PermissionDenied) }
        let target = Target::select(device, self.reference);
        let limit = budget::limit(target.caps.device_memory_bytes);
        let bytes = if quota == 0 { limit } else { quota.min(limit) };
        if bytes == 0 { return Err(WebNnError::QuotaExceeded) }
        let id = self.id()?;
        self.contexts.lock().unwrap().insert(id, Arc::new(Context {
            target, cancel: CancelToken::default(), budget: Budget::new(bytes, self.bytes.clone()),
            handles: Mutex::default(),
        }));
        Ok(id)
    }

    fn destroy_context(&self, id: u64) {
        let ctx = self.contexts.lock().unwrap().remove(&id);
        if let Some(ctx) = ctx { ctx.cancel.cancel() }
    }

    fn create_tensor(&self, ctx_id: u64, desc: &WebNnTensorDesc) -> Result<u64> {
        let ctx = self.context(ctx_id)?;
        if desc.dtype == WebNnDtype::Float16 { return Err(WebNnError::NotSupported) }
        let size = desc.byte_len()?;
        let charge = ctx.budget.reserve(size)?;
        let tensor = Arc::new(Tensor {
            desc: desc.clone(), data: Data::zeros(desc.dtype, size as usize), _charge: charge,
        });
        let id = self.id()?;
        ctx.check()?;
        ctx.handles.lock().unwrap().tensors.insert(id, tensor);
        Ok(id)
    }

    fn write_tensor(&self, ctx_id: u64, tensor_id: u64, bytes: &[u8]) -> Result<()> {
        let ctx = self.context(ctx_id)?;
        let mut handles = ctx.handles.lock().unwrap();
        let tensor = handles.tensors.get_mut(&tensor_id).ok_or(WebNnError::InvalidHandle)?;
        let value = Arc::get_mut(tensor).ok_or(WebNnError::InvalidHandle)?;
        if !value.desc.writable || value.desc.byte_len()? != bytes.len() as u64 {
            return Err(WebNnError::InvalidDescriptor)
        }
        value.data.write(bytes);
        ctx.check()
    }

    fn read_tensor(&self, ctx_id: u64, tensor_id: u64) -> Result<Vec<u8>> {
        let ctx = self.context(ctx_id)?;
        let tensor = ctx.handles.lock().unwrap().tensors.get(&tensor_id)
            .cloned().ok_or(WebNnError::InvalidHandle)?;
        if !tensor.desc.readable { return Err(WebNnError::InvalidDescriptor) }
        let bytes = tensor.data.bytes();
        ctx.check()?;
        Ok(bytes)
    }

    fn destroy_tensor(&self, ctx_id: u64, tensor_id: u64) {
        if let Ok(ctx) = self.context(ctx_id) {
            ctx.handles.lock().unwrap().tensors.remove(&tensor_id);
        }
    }

    fn compile_graph(&self, ctx_id: u64, graph: &WebNnGraphIr) -> Result<u64> {
        let ctx = self.context(ctx_id)?;
        let digest = Plan::digest(graph);
        let hit = ctx.handles.lock().unwrap().graphs.values()
            .find(|plan| plan.digest == digest && &plan.graph == graph).cloned();
        let plan = match hit {
            Some(plan) => plan,
            None => Arc::new(Plan::compile(graph, digest, &ctx.target, &ctx.budget, &ctx.cancel)?),
        };
        let id = self.id()?;
        ctx.check()?;
        ctx.handles.lock().unwrap().graphs.insert(id, plan);
        Ok(id)
    }

    fn dispatch(&self, ctx_id: u64, graph_id: u64, inputs: &[(String, u64)], outputs: &[(String, u64)])
        -> Result<WebNnDispatchStats> {
        let ctx = self.context(ctx_id)?;
        let handles = ctx.handles.lock().unwrap();
        let plan = handles.graphs.get(&graph_id).cloned().ok_or(WebNnError::InvalidHandle)?;
        let mut bound = HashSet::new();
        let mut bind = |expected: &[(String, u32)], supplied: &[(String, u64)], output: bool| {
            let map: HashMap<_, _> = supplied.iter().map(|(name, id)| (name, *id)).collect();
            if supplied.len() != expected.len() || map.len() != expected.len() {
                return Err(WebNnError::InvalidDescriptor)
            }
            expected.iter().map(|(name, index)| {
                let id = *map.get(name).ok_or(WebNnError::InvalidDescriptor)?;
                let tensor = handles.tensors.get(&id).ok_or(WebNnError::InvalidHandle)?;
                let desc = &plan.graph.nodes[*index as usize].desc;
                if tensor.desc.dtype != desc.dtype || tensor.desc.shape != desc.shape ||
                    (!bound.insert(id) && output) || (output && Arc::strong_count(tensor) != 1) {
                    return Err(WebNnError::InvalidDescriptor)
                }
                Ok((*index, id, tensor.clone()))
            }).collect::<Result<Vec<_>>>()
        };
        let sources = bind(&plan.inputs, inputs, false)?;
        let destinations = bind(&plan.graph.outputs, outputs, true)?;
        drop(handles);
        let _scratch = ctx.budget.reserve(plan.workspace)?;
        let (values, stats) = plan.run(&ctx.target, &ctx.cancel, sources.iter().map(|(i, _, t)| (*i, &t.data)))?;
        let mut handles = ctx.handles.lock().unwrap();
        ctx.check()?;
        // Reserve all writers before publishing even one tensor. A concurrent
        // read, destruction or second dispatch must never yield a partial update.
        for (_, id, tensor) in &destinations {
            if !handles.tensors.contains_key(id) || Arc::strong_count(tensor) != 2 {
                return Err(WebNnError::InvalidHandle)
            }
        }
        for (index, id, tensor) in destinations {
            drop(tensor);
            let dst = Arc::get_mut(handles.tensors.get_mut(&id).unwrap()).unwrap();
            dst.data = values[index as usize].as_ref().unwrap().clone();
        }
        Ok(stats)
    }

    fn destroy_graph(&self, ctx_id: u64, graph_id: u64) {
        if let Ok(ctx) = self.context(ctx_id) {
            ctx.handles.lock().unwrap().graphs.remove(&graph_id);
        }
    }
}
