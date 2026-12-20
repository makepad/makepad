//! The WebGPU CTS Wave 2 test realm: a mock-backed `navigator.gpu` with `__makeCanvasContext`,
//! and `run`, which awaits a script body after a prelude making a device and `check(f)`.

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsContext, JsRuntime, JsValue};
use makepad_web_types::{GpuBackend, MockGpuBackend};
use makepad_web_webgpu::{create_canvas_context, install_webgpu, poll_devices, WebGpuHostState};

pub struct TestHost {
    webgpu: WebGpuHostState,
}

impl HostTraceHook for TestHost {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) {
        self.webgpu.mark_roots(tracer);
    }

    fn trace_host_object(&mut self, class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        self.webgpu.trace_object(class_id, data_id, tracer);
    }

    fn finalize_host_object(&mut self, class_id: HostClassId, data_id: u64) {
        self.webgpu.finalize_object(class_id, data_id);
    }

    fn host_extension_mut(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        if type_id == TypeId::of::<WebGpuHostState>() { Some(&mut self.webgpu) } else { None }
    }
}

fn setup_realm(backend: Arc<dyn GpuBackend>) -> (JsRuntime, TestHost) {
    let mut rt = JsRuntime::new();
    let mut host = TestHost { webgpu: WebGpuHostState::new(backend, "https://example.org".to_string(), true) };
    rt.with_context(None, |cx| {
        install_webgpu(cx, &mut host.webgpu)?;
        // `__makeCanvasContext(canvas)`: a GPUCanvasContext over a plain object with width/height.
        let make = cx.vm.new_native_fn("__makeCanvasContext", 1, |cx: &mut JsContext<'_>, _, args| {
            let canvas = args.first().copied().unwrap_or(JsValue::UNDEFINED);
            Ok(create_canvas_context(cx, canvas, 1, 1)?.1)
        }, false);
        let k = cx.vm.atoms.intern("__makeCanvasContext");
        cx.vm.define_value(cx.vm.global, k, JsValue::from_obj(make), makepad_js::PropFlags::DEFAULT);
        Ok(())
    })
    .expect("install_webgpu");
    (rt, host)
}

/// Runs `code` as the body of an async function after `PRELUDE` and returns its result as text.
pub fn run(rt: &mut JsRuntime, host: &mut TestHost, code: &str) -> String {
    let wrapped = format!(
        "globalThis.__done = false; globalThis.__err = null; globalThis.__res = null;
         (async () => {{
             try {{ globalThis.__res = String(await (async () => {{ {PRELUDE} {code} }})()); }}
             catch (e) {{ globalThis.__err = String(e && (e.name ? e.name + ': ' + e.message : e)); }}
             finally {{ globalThis.__done = true; }}
         }})();"
    );
    if let Err(e) = rt.eval_with_host(&wrapped, "w2.js", host) {
        panic!("JS eval error: {}", rt.describe_exception(&e));
    }
    for _ in 0..8 {
        rt.run_microtasks(Some(host)).expect("run_microtasks");
        rt.with_context(Some(host), |cx| poll_devices(cx)).expect("poll_devices");
        if rt.get_global("__done").as_bool() == Some(true) {
            break;
        }
    }
    assert_eq!(rt.get_global("__done").as_bool(), Some(true), "async test did not settle");
    let err = rt.get_global("__err");
    if !err.is_null() && !err.is_undefined() {
        panic!("JS test failed: {}", rt.to_rust_string(err).unwrap_or_default());
    }
    let res = rt.get_global("__res");
    rt.to_rust_string(res).unwrap_or_default()
}

/// A device, and `check(f)`: "ok", "error" (a validation error `f` raised) or "throw:<name>".
const PRELUDE: &str = r#"
    const adapter = await navigator.gpu.requestAdapter();
    const device = await adapter.requestDevice();
    const L = device.limits;
    const check = async (f) => {
        device.pushErrorScope("validation");
        let threw = null;
        try { f(); } catch (e) { threw = e.name; }
        const e = await device.popErrorScope();
        return threw ? "throw:" + threw : (e ? "error" : "ok");
    };
"#;

pub fn mock() -> (JsRuntime, TestHost, Arc<MockGpuBackend>) {
    let backend = Arc::new(MockGpuBackend::new());
    let (rt, host) = setup_realm(backend.clone());
    (rt, host, backend)
}
