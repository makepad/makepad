#![forbid(unsafe_code)]
//! Graph builders hold only validated descriptors, topology and immutable constants.
//! The host owns tensor storage, allocation limits, compilation and execution.
use crate::fetch_js::option;
use crate::js_host::{arg, field, internal, method, prop, host_parts, Capability, WebHost};
use crate::messaging_js::{define_interface, illegal, new_proto};
use crate::window_ai_js::{document, secure_origin, DocumentAi};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, HostClassId, JsContext, JsException, JsValue, ObjId};
use makepad_web_types::ai::*;
use WebNnOpKind::*;
use WebNnOpOptions as Opt;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Graphs {
    pub(crate) class: Option<HostClassId>,
    contexts: HashMap<u64, Context>,
    builders: HashMap<u64, (u64, WebNnGraphIr)>,
}

struct Context {
    caps: WebNnCapabilities,
    staged_bytes: u64,
}

impl Graphs {
    pub(crate) fn clear(&mut self, nn: &dyn WebNnBackend) {
        self.builders.clear();
        for (id, _) in self.contexts.drain() { nn.destroy_context(id); }
    }
}

fn failure(vm: &mut Vm, h: &WebHost, e: WebNnError) -> JsException {
    let name = match e {
        WebNnError::NotSupported => "NotSupportedError", WebNnError::PermissionDenied => "NotAllowedError",
        WebNnError::QuotaExceeded => "QuotaExceededError", WebNnError::Aborted => "AbortError",
        WebNnError::InvalidHandle | WebNnError::ContextLost => "InvalidStateError",
        WebNnError::ExecutionFailed(_) => "OperationError",
        _ => return vm.type_error("Invalid WebNN graph or tensor descriptor"),
    };
    h.dom_exception(vm, name, "WebNN request failed")
}

fn access<R>(cx: &mut JsContext, f: impl FnOnce(&mut Vm, &WebHost, &DocumentAi, &dyn WebNnBackend, &mut Graphs)
    -> JsResult<R>) -> JsResult<R> {
    let (vm, h) = host_parts(cx)?;
    let doc = document(vm, h, "webnn")?;
    let nn = doc.nn.as_deref().ok_or_else(|| failure(vm, h, WebNnError::NotSupported))?;
    let mut graphs = doc.tensors.lock().unwrap();
    f(vm, h, doc, nn, &mut graphs)
}

fn wrap(vm: &mut Vm, h: &WebHost, graphs: &Graphs, name: &str, id: u64, owner: JsValue, extra: JsValue) -> JsValue {
    let p = h.proto(vm, name);
    JsValue::from_obj(vm.alloc_host_object(Some(p), graphs.class.unwrap(), id, vec![JsValue::from_obj(p), owner, extra]))
}

fn handle(vm: &mut Vm, h: &WebHost, g: &Graphs, v: JsValue, name: &str, parent: Option<JsValue>) -> JsResult<u64> {
    let Some((class, id)) = v.as_obj().and_then(|o| vm.host_data(o)) else { return Err(vm.type_error("Expected WebNN resource")) };
    if Some(class) != g.class || internal(vm, v, 0).as_obj() != Some(h.proto(vm, name))
        || parent.is_some_and(|p| p != internal(vm, v, 1)) {
        return Err(vm.type_error("Wrong WebNN resource or context"));
    }
    Ok(id)
}

fn context(vm: &mut Vm, h: &WebHost, g: &Graphs, t: JsValue) -> JsResult<u64> {
    let id = handle(vm, h, g, t, "MLContext", None)?;
    if !g.contexts.contains_key(&id) { return Err(failure(vm, h, WebNnError::ContextLost)); }
    Ok(id)
}

macro_rules! operators {
    ($($kind:ident => $name:literal : $argc:literal),+ $(,)?) => {
        fn op_name(kind: WebNnOpKind) -> &'static str { match kind { $($kind => $name),+ } }
        fn ops(vm: &mut Vm, p: ObjId) {
            $(method(vm, p, $name, $argc, |cx, t, a| operation(cx, t, a, $kind, $argc));)+
        }
    };
}

operators! {
    Conv1d => "conv1d":2, Conv2d => "conv2d":2, MatMul => "matmul":2, Gemm => "gemm":2,
    BiasAdd => "biasAdd":2, Add => "add":2, Sub => "sub":2, Mul => "mul":2, Div => "div":2, Pow => "pow":2,
    Relu => "relu":1, Gelu => "gelu":1, Silu => "silu":1, Sigmoid => "sigmoid":1, Tanh => "tanh":1,
    LayerNormalization => "layerNormalization":1, BatchNormalization => "batchNormalization":3,
    Softmax => "softmax":1, ScaledDotProductAttention => "scaledDotProductAttention":3,
    Reshape => "reshape":1, Transpose => "transpose":1, Slice => "slice":1, Concat => "concat":1, Cast => "cast":1,
    AveragePool2d => "averagePool2d":1, MaxPool2d => "maxPool2d":1, Resample2d => "resample2d":1,
    Gather => "gather":2, ReduceMean => "reduceMean":1, ReduceSum => "reduceSum":1,
    ReduceMax => "reduceMax":1, ReduceMin => "reduceMin":1, Exp => "exp":1, Log => "log":1,
    Sqrt => "sqrt":1, Abs => "abs":1, Neg => "neg":1, Clamp => "clamp":1, Where => "where":3,
    QuantizeLinear => "quantizeLinear":3, DequantizeLinear => "dequantizeLinear":3,
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || !crate::locks_js::secure_context(h) { return; }
    let ml = define_interface(vm, h, "ML", "", illegal);
    let obj = vm.alloc_ordinary(Some(ml));
    crate::navigator_js::navigator_getter(vm, h, "ml", JsValue::from_obj(obj));
    let ctx = define_interface(vm, h, "MLContext", "", illegal);
    let builder = define_interface(vm, h, "MLGraphBuilder", "", builder);
    define_interface(vm, h, "MLOperand", "", illegal);
    for name in ["MLGraph", "MLTensor"] {
        let p = define_interface(vm, h, name, "", illegal);
        method(vm, p, "destroy", 0, destroy);
    }
    method(vm, ml, "createContext", 0, |cx, _, a| {
        let result = create_context(cx, arg(a, 0));
        Capability::from_result(cx, result)
    });
    method(vm, ctx, "createTensor", 1, |cx, t, a| {
        let result = create_tensor(cx, t, arg(a, 0));
        Capability::from_result(cx, result)
    });
    method(vm, ctx, "readTensor", 1, |cx, t, a| {
        let result = access(cx, |vm, h, _, nn, g| {
            let id = context(vm, h, g, t)?;
            let tensor = handle(vm, h, g, arg(a, 0), "MLTensor", Some(t))?;
            let data = nn.read_tensor(id, tensor).map_err(|e| failure(vm, h, e))?;
            Ok(JsValue::from_obj(vm.new_array_buffer(data)))
        });
        Capability::from_result(cx, result)
    });
    method(vm, ctx, "writeTensor", 2, |cx, t, a| access(cx, |vm, h, _, nn, g| {
        let id = context(vm, h, g, t)?;
        let tensor = handle(vm, h, g, arg(a, 0), "MLTensor", Some(t))?;
        let Some(data) = vm.as_bytes_view(arg(a, 1)) else { return Err(vm.type_error("Expected BufferSource")) };
        nn.write_tensor(id, tensor, data).map_err(|e| failure(vm, h, e))?;
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, ctx, "dispatch", 3, dispatch);
    method(vm, ctx, "opSupportLimits", 0, limits);
    method(vm, ctx, "destroy", 0, destroy);
    method(vm, builder, "input", 2, |cx, t, a| leaf(cx, t, a, false));
    method(vm, builder, "constant", 2, |cx, t, a| leaf(cx, t, a, true));
    method(vm, builder, "build", 1, |cx, t, a| {
        let result = build(cx, t, arg(a, 0));
        Capability::from_result(cx, result)
    });
    ops(vm, builder);
}

fn create_context(cx: &mut JsContext, opt: JsValue) -> JsResult<JsValue> {
    let v = option(cx, opt, "deviceType")?;
    let device = if v.is_undefined() { WebNnDeviceType::Cpu } else { match &*cx.to_string(v)? {
        "cpu" => WebNnDeviceType::Cpu, "gpu" => WebNnDeviceType::Gpu, "npu" => WebNnDeviceType::Npu,
        _ => return Err(cx.vm.type_error("Unknown device type")),
    }};
    let (lost, resolve, _) = cx.promise_capability()?;
    access(cx, |vm, h, doc, nn, g| {
        let origin = secure_origin(vm, h)?;
        let mut caps = nn.capabilities(device);
        if !caps.available { return Err(failure(vm, h, WebNnError::NotSupported)); }
        let quota = doc.quota().min(caps.max_context_vram_bytes);
        if quota == 0 { return Err(failure(vm, h, WebNnError::QuotaExceeded)); }
        caps.max_context_vram_bytes = quota;
        caps.max_tensor_bytes = caps.max_tensor_bytes.min(quota);
        let id = nn.create_context(&origin, device, quota).map_err(|e| failure(vm, h, e))?;
        g.contexts.insert(id, Context { caps, staged_bytes: 0 });
        let ctx = wrap(vm, h, g, "MLContext", id, JsValue::UNDEFINED, JsValue::from_obj(resolve));
        field(vm, ctx.as_obj().unwrap(), "lost", JsValue::from_obj(lost));
        Ok(ctx)
    })
}

fn limits(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    access(cx, |vm, h, _, _, g| {
        let caps = &g.contexts[&context(vm, h, g, t)?].caps;
        let o = vm.new_object();
        let backend = vm.new_string(&caps.backend_name);
        field(vm, o, "backendName", backend);
        field(vm, o, "maxTensorByteLength", JsValue::from_f64(caps.max_tensor_bytes as f64));
        let types = |vm: &mut Vm, accepted: &[WebNnDtype]| {
            let names = accepted.iter().filter(|d| caps.supported_dtypes.contains(d))
                .map(|&d| vm.new_string(dtype_name(d))).collect();
            JsValue::from_obj(vm.new_array(names))
        };
        let all = types(vm, &caps.supported_dtypes);
        field(vm, o, "dataTypes", all);
        let layout = vm.new_string("nchw");
        field(vm, o, "preferredInputLayout", layout);
        let mut names = Vec::new();
        for &op in &caps.supported_ops {
            let name = op_name(op);
            names.push(vm.new_string(name));
            let info = vm.new_object();
            use WebNnDtype::*;
            let floats = &[Float32][..];
            let quantized = &[Int8, Uint8][..];
            let mut operand = |key, dtypes: &[WebNnDtype]| {
                let arg = vm.new_object();
                let dtypes = types(vm, dtypes);
                field(vm, arg, "dataTypes", dtypes);
                field(vm, info, key, JsValue::from_obj(arg));
            };
            match op {
                Cast | Reshape => {
                    operand("input", &caps.supported_dtypes);
                    operand("output", &caps.supported_dtypes);
                }
                Where => {
                    operand("condition", &[Uint8]);
                    operand("trueValue", floats);
                    operand("falseValue", floats);
                    operand("output", floats);
                }
                QuantizeLinear | DequantizeLinear => {
                    operand("input", if op == QuantizeLinear { floats } else { quantized });
                    operand("scale", floats);
                    operand("zeroPoint", quantized);
                    operand("output", if op == QuantizeLinear { quantized } else { floats });
                }
                _ => {
                    if op == Gather { operand("indices", &[Int32, Uint32]); }
                    operand("input", floats);
                    operand("output", floats);
                }
            }
            field(vm, o, name, JsValue::from_obj(info));
        }
        let names = vm.new_array(names);
        field(vm, o, "supportedOps", JsValue::from_obj(names));
        Ok(JsValue::from_obj(o))
    })
}

fn destroy(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let resolve = access(cx, |vm, h, _, nn, g| {
        if let Ok(id) = handle(vm, h, g, t, "MLContext", None) {
            if g.contexts.remove(&id).is_some() {
                g.builders.retain(|_, (owner, _)| *owner != id);
                nn.destroy_context(id);
                return Ok(Some(internal(vm, t, 2)));
            }
        } else {
            let obj = t.as_obj().ok_or_else(|| vm.type_error("Expected WebNN resource"))?;
            let ctx = internal(vm, JsValue::from_obj(obj), 1);
            let id = handle(vm, h, g, ctx, "MLContext", None)?;
            if let Ok(graph) = handle(vm, h, g, t, "MLGraph", None) { nn.destroy_graph(id, graph); }
            else { nn.destroy_tensor(id, handle(vm, h, g, t, "MLTensor", None)?); }
        }
        Ok(None)
    })?;
    if let Some(f) = resolve { cx.call(f, JsValue::UNDEFINED, &[])?; }
    Ok(JsValue::UNDEFINED)
}

fn dtype_name(d: WebNnDtype) -> &'static str {
    match d {
        WebNnDtype::Float32 => "float32", WebNnDtype::Float16 => "float16", WebNnDtype::Int32 => "int32",
        WebNnDtype::Uint32 => "uint32", WebNnDtype::Int8 => "int8", WebNnDtype::Uint8 => "uint8",
    }
}

fn dtype(cx: &mut JsContext, value: JsValue) -> JsResult<WebNnDtype> {
    use WebNnDtype::*;
    let s = cx.to_string(value)?;
    [Float32, Float16, Int32, Uint32, Int8, Uint8].into_iter().find(|&d| dtype_name(d) == &*s)
        .ok_or_else(|| cx.vm.type_error("Unsupported tensor data type"))
}

fn list(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<JsValue>> {
    let n = v.as_obj().and_then(|o| cx.vm.array_len(o)).ok_or_else(|| cx.vm.type_error("Expected an array"))?;
    (0..n).map(|i| {
        let key = Atom::from_index(i).ok_or_else(|| cx.vm.type_error("Invalid array index"))?;
        let value = cx.get_v(v, key)?;
        if value.is_undefined() { return Err(cx.vm.type_error("Missing array entry")); }
        Ok(cx.root(value))
    }).collect()
}

fn uint(cx: &mut JsContext, v: JsValue) -> JsResult<u32> {
    let n = cx.to_number(v)?;
    if n.fract() != 0. || n < 0. || n > u32::MAX as f64 { return Err(cx.vm.type_error("Expected unsigned integer")); }
    Ok(n as u32)
}

fn dims(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<u32>> {
    list(cx, v)?.into_iter().map(|x| uint(cx, x)).collect()
}

fn desc(cx: &mut JsContext, v: JsValue) -> JsResult<WebNnTensorDesc> {
    let data_type = prop(cx, v, "dataType")?;
    let dtype = dtype(cx, data_type)?;
    let shape = prop(cx, v, "shape")?;
    let shape = dims(cx, shape)?;
    let readable = prop(cx, v, "readable")?;
    let writable = prop(cx, v, "writable")?;
    Ok(WebNnTensorDesc { dtype, shape, readable: cx.vm.truthy(readable), writable: cx.vm.truthy(writable) })
}

fn describe(vm: &mut Vm, v: JsValue, desc: &WebNnTensorDesc) {
    let o = v.as_obj().unwrap();
    let dtype = vm.new_string(dtype_name(desc.dtype));
    field(vm, o, "dataType", dtype);
    let shape = vm.new_array(desc.shape.iter().map(|&n| JsValue::from_f64(n as f64)).collect());
    field(vm, o, "shape", JsValue::from_obj(shape));
}

fn create_tensor(cx: &mut JsContext, t: JsValue, v: JsValue) -> JsResult<JsValue> {
    let d = desc(cx, v)?;
    access(cx, |vm, h, _, nn, g| {
        let id = context(vm, h, g, t)?;
        let tensor = nn.create_tensor(id, &d).map_err(|e| failure(vm, h, e))?;
        let obj = wrap(vm, h, g, "MLTensor", tensor, t, JsValue::UNDEFINED);
        describe(vm, obj, &d);
        Ok(obj)
    })
}

fn builder(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "MLGraphBuilder")?;
    let t = arg(a, 0);
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let doc = document(vm, h, "webnn")?;
    let mut g = doc.tensors.lock().unwrap();
    let ctx = context(vm, h, &g, t)?;
    g.builders.insert(id, (ctx, WebNnGraphIr::default()));
    let obj = wrap(vm, h, &g, "MLGraphBuilder", id, t, JsValue::UNDEFINED);
    vm.set_object_proto(obj.as_obj().unwrap(), Some(proto));
    Ok(obj)
}

fn append(vm: &mut Vm, h: &WebHost, g: &mut Graphs, t: JsValue, node: WebNnNode) -> JsResult<JsValue> {
    let id = handle(vm, h, g, t, "MLGraphBuilder", None)?;
    let Some((ctx, ir)) = g.builders.get_mut(&id) else { return Err(failure(vm, h, WebNnError::InvalidHandle)); };
    let caps = &g.contexts[ctx].caps;
    let size = node.desc.byte_len().map_err(|e| failure(vm, h, e))?;
    if size > caps.max_tensor_bytes { return Err(failure(vm, h, WebNnError::QuotaExceeded)); }
    if !caps.supported_dtypes.contains(&node.desc.dtype) ||
        matches!(&node.operand, WebNnOperand::Op { kind, .. } if !caps.supported_ops.contains(kind)) {
        return Err(failure(vm, h, WebNnError::NotSupported));
    }
    let index = ir.nodes.len() as u64;
    let obj = wrap(vm, h, g, "MLOperand", index, t, JsValue::UNDEFINED);
    describe(vm, obj, &node.desc);
    g.builders.get_mut(&id).unwrap().1.nodes.push(node);
    Ok(obj)
}

fn leaf(cx: &mut JsContext, t: JsValue, a: &[JsValue], constant: bool) -> JsResult<JsValue> {
    let desc = desc(cx, arg(a, if constant { 0 } else { 1 }))?;
    if !constant {
        let operand = WebNnOperand::Input(cx.to_string(arg(a, 0))?.to_string());
        return access(cx, |vm, h, _, _, g| append(vm, h, g, t, WebNnNode { desc, operand }));
    }
    access(cx, |vm, h, _, _, g| {
        let id = handle(vm, h, g, t, "MLGraphBuilder", None)?;
        let owner = g.builders.get(&id).ok_or_else(|| failure(vm, h, WebNnError::InvalidHandle))?.0;
        let ctx = &g.contexts[&owner];
        let len = desc.byte_len().map_err(|e| failure(vm, h, e))?;
        if len > ctx.caps.max_tensor_bytes || len > ctx.caps.max_context_vram_bytes - ctx.staged_bytes {
            return Err(failure(vm, h, WebNnError::QuotaExceeded));
        }
        let Some(bytes) = vm.as_bytes_view(arg(a, 1)) else { return Err(vm.type_error("Expected BufferSource")) };
        if len != bytes.len() as u64 { return Err(vm.type_error("Wrong constant size")); }
        let operand = WebNnOperand::Constant(Arc::from(bytes));
        let result = append(vm, h, g, t, WebNnNode { desc, operand })?;
        g.contexts.get_mut(&owner).unwrap().staged_bytes += len;
        Ok(result)
    })
}

fn vec_opt(cx: &mut JsContext, opt: JsValue, name: &str, default: Vec<u32>) -> JsResult<Vec<u32>> {
    let v = option(cx, opt, name)?;
    if v.is_undefined() { Ok(default) } else { dims(cx, v) }
}

fn pair(cx: &mut JsContext, opt: JsValue, name: &str, default: [u32; 2]) -> JsResult<[u32; 2]> {
    vec_opt(cx, opt, name, default.to_vec())?.try_into().map_err(|_| cx.vm.type_error("Expected pair"))
}

fn number(cx: &mut JsContext, opt: JsValue, name: &str, default: f32) -> JsResult<f32> {
    let v = option(cx, opt, name)?;
    if v.is_undefined() { Ok(default) } else { Ok(cx.to_number(v)? as f32) }
}

fn flag(cx: &mut JsContext, opt: JsValue, name: &str) -> JsResult<bool> {
    let v = option(cx, opt, name)?;
    Ok(cx.vm.truthy(v))
}

fn axis(cx: &mut JsContext, opt: JsValue, default: u32) -> JsResult<u32> {
    let v = option(cx, opt, "axis")?;
    if v.is_undefined() { Ok(default) } else { uint(cx, v) }
}

fn padding(cx: &mut JsContext, opt: JsValue, n: usize) -> JsResult<Vec<[u32; 2]>> {
    let v = vec_opt(cx, opt, "padding", vec![0; n * 2])?;
    if v.len() != n * 2 { return Err(cx.vm.type_error("Invalid padding")); }
    Ok(v.chunks_exact(2).map(|p| [p[0], p[1]]).collect())
}

fn operation(cx: &mut JsContext, t: JsValue, args: &[JsValue], kind: WebNnOpKind, argc: usize) -> JsResult<JsValue> {
    let mut operands = if kind == Concat { list(cx, arg(args, 0))? }
        else { args.get(..argc).ok_or_else(|| cx.vm.type_error("Missing operand"))?.to_vec() };
    let opt = arg(args, argc);
    for &key in match kind {
        Conv1d | Conv2d => &["bias"][..], Gemm => &["c"],
        LayerNormalization | BatchNormalization => &["scale", "bias"], _ => &[],
    } {
        let v = option(cx, opt, key)?;
        if !v.is_undefined() {
            if key == "bias" && matches!(kind, LayerNormalization | BatchNormalization) && operands.len() == argc {
                return Err(cx.vm.type_error("Normalization bias requires scale"));
            }
            operands.push(cx.root(v));
        }
    }
    let (indices, inputs) = access(cx, |vm, h, _, _, g| {
        let id = handle(vm, h, g, t, "MLGraphBuilder", None)?;
        let (_, graph) = g.builders.get(&id).ok_or_else(|| failure(vm, h, WebNnError::InvalidHandle))?;
        let mut indices = Vec::new();
        let mut inputs = Vec::new();
        for v in operands {
            let i = handle(vm, h, g, v, "MLOperand", Some(t))?;
            indices.push(i as u32);
            inputs.push(graph.nodes[i as usize].desc.clone());
        }
        Ok((indices, inputs))
    })?;
    let x = &inputs.first().ok_or_else(|| cx.vm.type_error("Missing input"))?.shape;
    let rank = x.len();
    let mut shape = None;
    let mut cast = None;
    let options = match kind {
        Conv1d | Conv2d => {
            let n = if kind == Conv1d { 1 } else { 2 };
            let groups = option(cx, opt, "groups")?;
            for (key, supported) in [("inputLayout", if n == 1 { "ncw" } else { "nchw" }),
                ("filterLayout", if n == 1 { "oiw" } else { "oihw" })] {
                let v = option(cx, opt, key)?;
                if !v.is_undefined() && &*cx.to_string(v)? != supported { return Err(cx.vm.type_error("Unsupported layout")); }
            }
            Opt::Conv { padding: padding(cx, opt, n)?, strides: vec_opt(cx, opt, "strides", vec![1; n])?,
                dilations: vec_opt(cx, opt, "dilations", vec![1; n])?,
                groups: if groups.is_undefined() { 1 } else { uint(cx, groups)? } }
        }
        Gemm => Opt::Gemm { alpha: number(cx, opt, "alpha", 1.)?, beta: number(cx, opt, "beta", 1.)?,
            transpose_a: flag(cx, opt, "aTranspose")?, transpose_b: flag(cx, opt, "bTranspose")? },
        LayerNormalization | BatchNormalization => Opt::Normalization {
            axes: if kind == BatchNormalization { vec![axis(cx, opt, 1)?] }
                else { vec_opt(cx, opt, "axes", vec![rank.saturating_sub(1) as u32])? },
            epsilon: number(cx, opt, "epsilon", 1e-5)? },
        ScaledDotProductAttention => Opt::Attention { scale: number(cx, opt, "scale",
            1. / (*x.last().unwrap_or(&1) as f32).sqrt())?, causal: flag(cx, opt, "isCausal")? },
        Softmax => Opt::Axis(if opt.is_undefined() { rank.saturating_sub(1) as u32 } else { uint(cx, opt)? }),
        Concat => Opt::Axis(uint(cx, opt)?),
        Gather => Opt::Axis(axis(cx, opt, 0)?),
        Reshape => { shape = Some(dims(cx, opt)?); Opt::None }
        Cast => { cast = Some(dtype(cx, opt)?); Opt::None }
        Transpose => Opt::Transpose { permutation: vec_opt(cx, opt, "permutation", (0..rank as u32).rev().collect())? },
        Slice => Opt::Slice { starts: dims(cx, opt)?, sizes: dims(cx, arg(args, 2))?,
            strides: vec_opt(cx, arg(args, 3), "strides", vec![1; rank])? },
        AveragePool2d | MaxPool2d => {
            if rank != 4 { return Err(cx.vm.type_error("Expected NCHW")); }
            Opt::Pool { window: pair(cx, opt, "windowDimensions", [x[2], x[3]])?,
                padding: padding(cx, opt, 2)?.try_into().unwrap(), strides: pair(cx, opt, "strides", [1, 1])?,
                dilations: pair(cx, opt, "dilations", [1, 1])? }
        }
        Resample2d => {
            let axes = pair(cx, opt, "axes", [2, 3])?;
            let mut out = x.clone();
            let sizes = option(cx, opt, "sizes")?;
            let sizes = if sizes.is_undefined() {
                let v = option(cx, opt, "scales")?;
                let scales = if v.is_undefined() { vec![JsValue::from_i32(1); 2] } else { list(cx, v)? };
                if scales.len() != 2 { return Err(cx.vm.type_error("Expected two scales")); }
                let mut sizes = vec![];
                for (&a, scale) in axes.iter().zip(scales) {
                    let n = x.get(a as usize).ok_or_else(|| cx.vm.type_error("Invalid axis"))?;
                    sizes.push((*n as f64 * cx.to_number(scale)?) as u32);
                }
                sizes
            } else { dims(cx, sizes)? };
            if sizes.len() != 2 { return Err(cx.vm.type_error("Expected two sizes")); }
            for (&a, n) in axes.iter().zip(sizes) {
                *out.get_mut(a as usize).ok_or_else(|| cx.vm.type_error("Invalid axis"))? = n;
            }
            shape = Some(out);
            let mode = option(cx, opt, "mode")?;
            Opt::Resample { axes, linear: !mode.is_undefined() && &*cx.to_string(mode)? == "linear" }
        }
        ReduceMean | ReduceSum | ReduceMax | ReduceMin => Opt::Reduce {
            axes: vec_opt(cx, opt, "axes", (0..rank as u32).collect())?, keep_dimensions: flag(cx, opt, "keepDimensions")? },
        Clamp => Opt::Clamp { min: number(cx, opt, "minValue", f32::NEG_INFINITY)?,
            max: number(cx, opt, "maxValue", f32::INFINITY)? },
        _ => Opt::None,
    };
    access(cx, |vm, h, _, _, g| {
        let desc = infer_desc(kind, &inputs.iter().collect::<Vec<_>>(), &options, shape, cast).map_err(|e| failure(vm, h, e))?;
        let operand = WebNnOperand::Op { kind, inputs: indices, options };
        append(vm, h, g, t, WebNnNode { desc, operand })
    })
}

fn record(cx: &mut JsContext, value: JsValue) -> JsResult<Vec<(String, JsValue)>> {
    let obj = value.as_obj().ok_or_else(|| cx.vm.type_error("Expected named resources"))?;
    let keys = cx.mop_own_keys(obj)?;
    cx.root_atoms(&keys);
    let mut fields = vec![];
    for key in keys {
        if cx.vm.atoms.is_symbol(key) || cx.vm.own_flags(obj, key).is_some_and(|f| !f.enumerable()) { continue; }
        let name = cx.vm.atoms.to_rc(key).to_string();
        let item = cx.get_v(value, key)?;
        fields.push((name, cx.root(item)));
    }
    Ok(fields)
}

fn build(cx: &mut JsContext, t: JsValue, outputs: JsValue) -> JsResult<JsValue> {
    let fields = record(cx, outputs)?;
    access(cx, |vm, h, _, nn, g| {
        let id = handle(vm, h, g, t, "MLGraphBuilder", None)?;
        let mut names = Vec::new();
        for (name, obj) in fields {
            names.push((name, handle(vm, h, g, obj, "MLOperand", Some(t))? as u32));
        }
        let (ctx, mut ir) = g.builders.remove(&id).ok_or_else(|| failure(vm, h, WebNnError::InvalidHandle))?;
        let state = g.contexts.get_mut(&ctx).unwrap();
        for node in &ir.nodes {
            if let WebNnOperand::Constant(bytes) = &node.operand { state.staged_bytes -= bytes.len() as u64; }
        }
        ir.outputs = names;
        let graph = nn.compile_graph(ctx, &ir).map_err(|e| failure(vm, h, e))?;
        let owner = internal(vm, t, 1);
        Ok(wrap(vm, h, g, "MLGraph", graph, owner, JsValue::UNDEFINED))
    })
}

fn dispatch(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (inputs, outputs) = (record(cx, arg(a, 1))?, record(cx, arg(a, 2))?);
    access(cx, |vm, h, _, nn, g| {
        let ctx = context(vm, h, g, t)?;
        let graph = handle(vm, h, g, arg(a, 0), "MLGraph", Some(t))?;
        let mut tensors = |fields: Vec<(String, JsValue)>| fields.into_iter().map(|(name, obj)| {
            handle(vm, h, g, obj, "MLTensor", Some(t)).map(|id| (name, id))
        }).collect::<JsResult<Vec<_>>>();
        let (inputs, outputs) = (tensors(inputs)?, tensors(outputs)?);
        nn.dispatch(ctx, graph, &inputs, &outputs).map_err(|e| failure(vm, h, e))?;
        Ok(JsValue::UNDEFINED)
    })
}
