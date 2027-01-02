import { assert, read_text, test } from "makepad-web-test";

// The browser runtime (web.js) asks the GPU through a driver (`this.gpu`): which API a page
// draws with (makepad_gpu_choice, init_gpu), the WebGL2 driver over the page's context
// (web_gl.js WebGl2Driver), the WebGPU driver (web_gpu.js WebGpuDriver, against a recording
// mock of the API) and what a driver hears of each Wasm batch.

const warnings = [];
const quiet_console = {
  log() {},
  warn(...parts) {
    warnings.push(parts.join(" "));
  },
  error() {},
};
const storage = new Map();
const web_window = {
  devicePixelRatio: 1,
  innerWidth: 800,
  innerHeight: 600,
  navigator: { userAgent: "test", platform: "test" },
  localStorage: {
    getItem: (key) => storage.has(key) ? storage.get(key) : null,
  },
  addEventListener() {},
  requestAnimationFrame() {
    return 1;
  },
  cancelAnimationFrame() {},
  setTimeout() {
    return 1;
  },
};
const page_location = { search: "" };
class MockWasmBridge {
  static is_phone() {
    return false;
  }
}

const web_source = read_text(new URL("./web.js", import.meta.url))
  .replace(/^import .*\n/gm, "")
  .replace(/^export /gm, "");
const web = new Function(
  "WasmBridge",
  "window",
  "document",
  "navigator",
  "screen",
  "performance",
  "console",
  "location",
  `${web_source}\nreturn {
    MAKEPAD_GPU_HUNG_FRAME_MS,
    MAKEPAD_GPU_MAX_FRAMES_IN_FLIGHT,
    MAKEPAD_WEBGPU_BY_DEFAULT,
    MAKEPAD_GPU_BACKEND_WEBGL2,
    MAKEPAD_GPU_BACKEND_WEBGPU,
    MAKEPAD_WEBGPU_FALLBACK_KEY,
    WasmWebBrowser,
    makepad_compute_webgl_size,
    makepad_create_gpu_ledger,
    makepad_create_gpu_watchdog,
    makepad_device_pixel_ratio,
    makepad_gpu_choice,
    makepad_gpu_ledger_frame,
    makepad_gpu_ledger_free,
    makepad_gpu_ledger_set,
    makepad_gpu_ledger_stats,
    makepad_gpu_watchdog_complete,
    makepad_page_console,
    makepad_session_storage,
    makepad_webgpu_fell_back,
    makepad_webgpu_record_fallback
  };`,
)(
  MockWasmBridge,
  web_window,
  { getElementsByClassName: () => [] },
  web_window.navigator,
  { width: 0, height: 0 },
  { now: () => 0 },
  quiet_console,
  page_location,
);

const web_gl_source = read_text(new URL("./web_gl.js", import.meta.url))
  .replace(/^import \{[\s\S]*?\} from "\.\/web\.js";\n/, "")
  .replace(/^export /gm, "");
const web_gl_imports = [
  "WasmWebBrowser",
  "makepad_compute_webgl_size",
  "makepad_device_pixel_ratio",
  "MAKEPAD_GPU_HUNG_FRAME_MS",
  "MAKEPAD_GPU_MAX_FRAMES_IN_FLIGHT",
  "makepad_create_gpu_watchdog",
  "makepad_gpu_ledger_frame",
  "makepad_gpu_ledger_stats",
  "makepad_gpu_watchdog_complete",
  "makepad_page_console",
];
const web_gl = new Function(
  ...web_gl_imports,
  "window",
  "document",
  "performance",
  "console",
  `${web_gl_source}\nreturn { WasmWebGL, WebGl2Driver };`,
)(
  ...web_gl_imports.map(name => web[name]),
  {
    devicePixelRatio: 1,
    matchMedia: () => ({ addEventListener() {}, removeEventListener() {} }),
    addEventListener() {},
  },
  document,
  performance,
  quiet_console,
);

// web_gpu.js over the same web.js: it registers its factory on that WasmWebBrowser.
const gpu_window = {
  isSecureContext: true,
  requestAnimationFrame: () => 1,
  cancelAnimationFrame() {},
};
const gpu_navigator = {};
const gpu_clock = { now: 0 };
const web_gpu_source = read_text(new URL("./web_gpu.js", import.meta.url))
  .replace(/^import \{[\s\S]*?\} from "\.\/web\.js";\n/, "")
  .replace(/^export /gm, "");
const web_gpu_imports = [
  "WasmWebBrowser",
  "MAKEPAD_GPU_HUNG_FRAME_MS",
  "MAKEPAD_GPU_MAX_FRAMES_IN_FLIGHT",
  "makepad_compute_webgl_size",
  "makepad_create_gpu_ledger",
  "makepad_create_gpu_watchdog",
  "makepad_gpu_ledger_frame",
  "makepad_gpu_ledger_free",
  "makepad_gpu_ledger_set",
  "makepad_gpu_ledger_stats",
  "makepad_gpu_watchdog_complete",
  "makepad_page_console",
];
const webgpu = new Function(
  ...web_gpu_imports,
  "window",
  "navigator",
  "performance",
  `${web_gpu_source}\nreturn {
    WebGpuDriver,
    MAKEPAD_WEBGPU_OPTIONAL_FEATURES,
    makepad_webgpu_block_bytes,
    makepad_webgpu_frame_times,
    makepad_webgpu_blend,
    makepad_webgpu_required_limits,
    makepad_webgpu_scissor,
  };`,
)(
  ...web_gpu_imports.map(name => web[name]),
  gpu_window,
  gpu_navigator,
  { now: () => gpu_clock.now },
);
const webgpu_factory = web.WasmWebBrowser.webgpu_driver_factory;

test("the build, then the URL, then the page, then WebXR choose the GPU API; WebGPU by default", () => {
  const choose = web.makepad_gpu_choice;
  assert.equal(web.MAKEPAD_WEBGPU_BY_DEFAULT, true);
  // to_wasm.rs WebGpuBackend::bit.
  assert.deepEqual([web.MAKEPAD_GPU_BACKEND_WEBGL2, web.MAKEPAD_GPU_BACKEND_WEBGPU], [1, 2]);
  assert.deepEqual(choose(), { backend: "webgpu", reason: "default" });
  assert.deepEqual(choose({ search: "?backend=webgl2" }), { backend: "webgl2", reason: "url" });
  assert.deepEqual(choose({ search: "?a11y=0&backend=webgpu" }), { backend: "webgpu", reason: "url" });
  assert.deepEqual(choose({ search: "?gpu=webgl2" }), { backend: "webgl2", reason: "url" });
  assert.deepEqual(choose({ search: "?backend=webgl2&gpu=webgpu" }), { backend: "webgl2", reason: "url" });
  assert.deepEqual(choose({ search: "?backend=metal&gpu=webgl2" }), { backend: "webgl2", reason: "url" });
  assert.deepEqual(
    choose({ search: "?backend=webgpu", page_backend: "webgl2", canvas_webgl2: true, xr: true }),
    { backend: "webgpu", reason: "url" },
  );
  assert.deepEqual(choose({ search: "?backend=metal" }), { backend: "webgpu", reason: "default" });
  assert.deepEqual(choose({ page_backend: "webgl2", xr: true }), { backend: "webgl2", reason: "page" });
  assert.deepEqual(choose({ page_backend: "webgpu", xr: true }), { backend: "webgpu", reason: "page" });
  assert.deepEqual(choose({ page_backend: "auto" }), { backend: "webgpu", reason: "default" });
  assert.deepEqual(choose({ canvas_webgl2: true, xr: true }), { backend: "webgl2", reason: "page" });
  assert.deepEqual(choose({ xr: true }), { backend: "webgl2", reason: "xr" });
  // A build that draws WebGL2 only (no compiler, a shader pack not WGSL throughout) never
  // starts WebGPU, whatever the URL or the page asks.
  const glsl_pack = web.MAKEPAD_GPU_BACKEND_WEBGL2;
  for (const asked of [{}, { search: "?backend=webgpu" }, { page_backend: "webgpu" }]) {
    assert.deepEqual(choose({ ...asked, drawable: glsl_pack }), { backend: "webgl2", reason: "build" });
  }
  // A tab session whose WGSL the browser rejected draws WebGL2 by default; an ask still wins.
  assert.deepEqual(choose({ fell_back: true }), { backend: "webgl2", reason: "session" });
  assert.deepEqual(choose({ fell_back: true, search: "?backend=webgpu" }), { backend: "webgpu", reason: "url" });
  assert.deepEqual(choose({ fell_back: true, page_backend: "webgpu" }), { backend: "webgpu", reason: "page" });
  assert.deepEqual(choose({ fell_back: true, xr: true }), { backend: "webgl2", reason: "xr" });
});

// A page whose WebGL2 driver is `webgl2` (null: no WebGL2) and whose module draws with the APIs
// `drawable` names (null: a module from before WebGPU, without wasm_gpu_backends); `asked`
// collects the app each wasm_gpu_backends call names.
function gpu_page({ webgl2 = { backend: "webgl2" }, attributes = [], drawable = 3, asked = [] } = {}) {
  const page = Object.create(web.WasmWebBrowser.prototype);
  page.xr_capabilities = { vr_supported: false, ar_supported: false };
  page.canvas = { hasAttribute: (name) => attributes.includes(name) };
  page.wasm_app = 0x1230;
  page.exports = drawable === null ? {} : { wasm_gpu_backends: (app) => { asked.push(app); return drawable; } };
  page.webgl2_drivers = 0;
  page.create_webgl2_driver = () => {
    page.webgl2_drivers += 1;
    return webgl2;
  };
  return page;
}

// `factory` stands in for web_gpu.js's (null: no WebGPU driver registered) and the
// registered one comes back after.
async function with_page_state({ search = "", page_backend, xr_presenting, factory = null }, run) {
  page_location.search = search;
  web_window.makepadWebBackend = page_backend;
  if (xr_presenting !== undefined) storage.set("xr_presenting", xr_presenting);
  const registered = web.WasmWebBrowser.webgpu_driver_factory;
  web.WasmWebBrowser.webgpu_driver_factory = factory;
  try {
    await run();
  } finally {
    page_location.search = "";
    delete web_window.makepadWebBackend;
    storage.clear();
    web.WasmWebBrowser.webgpu_driver_factory = registered;
  }
}

test("init_gpu falls back to WebGL2 when no WebGPU driver starts", async () => {
  // Asked for, with no driver registered: a warning.
  await with_page_state({ search: "?backend=webgpu" }, async () => {
    const webgl2 = { backend: "webgl2" };
    const page = gpu_page({ webgl2 });
    const before = warnings.length;
    assert.equal(await page.init_gpu(), webgl2);
    assert.equal(page.gpu, webgl2);
    assert.deepEqual(page.gpu_choice, { backend: "webgpu", reason: "url" });
    assert.equal(page.gpu_fallback, true);
    assert.equal(page.webgl2_drivers, 1);
    assert.equal(warnings.length, before + 1);
  });
  // By default (no ask): the usual fallback, said without a warning (a driver that throws is
  // still one).
  const defaults = [[null, 0], [async () => null, 0], [() => { throw new Error("no adapter"); }, 1]];
  for (const [factory, warned] of defaults) {
    await with_page_state({ factory }, async () => {
      const page = gpu_page();
      const before = warnings.length;
      assert.equal((await page.init_gpu()).backend, "webgl2");
      assert.deepEqual(page.gpu_choice, { backend: "webgpu", reason: "default" });
      assert.equal(page.gpu_fallback, true);
      assert.equal(page.webgl2_drivers, 1);
      assert.equal(warnings.length - before, warned);
    });
  }
  // A driver that starts draws; WebGL2 is never created.
  const webgpu = { backend: "webgpu" };
  for (const state of [{ search: "?backend=webgpu" }, {}]) {
    const asked = [];
    await with_page_state({ ...state, factory: async (page, choice) => { asked.push([page, choice]); return webgpu; } }, async () => {
      const page = gpu_page();
      assert.equal(await page.init_gpu(), webgpu);
      assert.equal(page.gpu, webgpu);
      assert.equal(page.gpu_fallback, undefined);
      assert.equal(page.webgl2_drivers, 0);
      assert.deepEqual(asked, [[page, { backend: "webgpu", reason: state.search ? "url" : "default" }]]);
    });
  }
  // No WebGL2 either: no GPU, the app does not start.
  await with_page_state({}, async () => {
    const page = gpu_page({ webgl2: null });
    assert.equal(await page.init_gpu(), null);
  });
  // The module is asked with its app: a build without the compiler answers by its shader pack.
  await with_page_state({}, async () => {
    const asked = [];
    await gpu_page({ asked }).init_gpu();
    assert.deepEqual(asked, [0x1230]);
  });
});

test("?backend=webgl2, the page's opt-outs, WebXR and a WebGL2-only build keep the WebGPU driver unasked", async () => {
  let asked = 0;
  const factory = () => { asked += 1; return { backend: "webgpu" }; };
  const cases = [
    [{ search: "?backend=webgl2", factory }, {}, "url"],
    [{ search: "?gpu=webgl2", factory }, {}, "url"],
    [{ factory }, { attributes: ["webgl2"] }, "page"],
    [{ page_backend: "webgl2", factory }, {}, "page"],
    [{ xr_presenting: "true", factory }, {}, "xr"],
    [{ factory }, { xr: true }, "xr"],
    // A GLSL shader pack without the compiler, even asked for WebGPU by name.
    [{ search: "?backend=webgpu", factory }, { drawable: 1 }, "build"],
    [{ page_backend: "webgpu", factory }, { drawable: 1 }, "build"],
    // A peer's module from before WebGPU does not say what it draws.
    [{ factory }, { drawable: null }, "build"],
  ];
  for (const [state, options, reason] of cases) {
    await with_page_state(state, async () => {
      const page = gpu_page(options);
      if (options.xr) page.xr_capabilities.vr_supported = true;
      assert.equal((await page.init_gpu()).backend, "webgl2");
      assert.deepEqual(page.gpu_choice, { backend: "webgl2", reason });
      assert.equal(page.gpu_fallback, undefined, reason);
    });
  }
  assert.equal(asked, 0);
});

test("a canvas whose WebGPU context failed is replaced in place before WebGL2 draws", () => {
  const parent = {
    children: [],
    replaceChild(fresh, old) {
      this.children[this.children.indexOf(old)] = fresh;
    },
  };
  const old = {
    attributes: { class: "full_canvas", webgl2: null },
    style: { touchAction: "none" },
    parentNode: parent,
    cloneNode(deep) {
      return { attributes: { ...this.attributes }, style: { ...this.style }, parentNode: parent, deep, cloneNode: this.cloneNode };
    },
  };
  parent.children.push(old);
  const page = Object.create(web.WasmWebBrowser.prototype);
  page.canvas = old;
  const fresh = page.replace_canvas();
  assert.equal(page.canvas, fresh);
  assert.notEqual(fresh, old);
  assert.equal(fresh.deep, false);
  assert.deepEqual(fresh.attributes, old.attributes);
  assert.deepEqual(fresh.style, old.style);
  assert.deepEqual(parent.children, [fresh]);
});

test("the driver opens and closes each Wasm batch; a lost device drops the batch", () => {
  const events = [];
  let lost = false;
  const gpu = {
    on_pump_begin() { events.push("begin"); },
    on_pump_end() { events.push("end"); },
    is_context_lost() { events.push("lost?"); return lost; },
    on_context_lost() { events.push("lost"); },
  };
  let fail = false;
  const page = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    gpu,
    buffer_upload_serial: 0,
    to_wasm: {},
    new_to_wasm: () => ({}),
    wasm_process_msg() {
      events.push("process");
      return {
        dispatch_on_app() {
          events.push("dispatch");
          if (fail) throw new Error("the device went away");
        },
        free() { events.push("free"); },
      };
    },
    update_startup_loader() {},
  });
  page.do_wasm_pump();
  assert.deepEqual(events, ["begin", "process", "dispatch", "free", "end"]);

  events.length = 0;
  fail = true;
  lost = true;
  assert.doesNotThrow(() => page.do_wasm_pump());
  assert.deepEqual(events, ["begin", "process", "dispatch", "lost?", "free", "lost"]);
});

test("WebGPU shader compiles go to the page's driver", () => {
  const compiled = [];
  const page = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    gpu: { compile_webgpu_shader(args) { compiled.push(args); } },
  });
  page.FromWasmCompileWebGpuShader({ shader_id: 3, wgsl: "" });
  assert.deepEqual(compiled, [{ shader_id: 3, wgsl: "" }]);
});

test("the WebGL2 driver answers from the page's context", () => {
  const viewports = [];
  let context_lost = false;
  const page = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gl: {
      viewport: (...args) => viewports.push(args),
      isContextLost() {
        if (context_lost === "throws") throw new Error("gone");
        return context_lost;
      },
    },
    webgl_context_lost: false,
    gpu_info: { backend: "webgl2" },
    gpu_timer_ext: {},
    gpu_timer_pending: [{}],
  });
  const gpu = new web_gl.WebGl2Driver(page);
  page.gpu = gpu;
  assert.equal(gpu.backend, "webgl2");
  assert.equal(gpu.gpu_info, page.gpu_info);
  assert.equal(gpu.ledger_stats(), null);
  gpu.on_pump_begin();
  gpu.on_pump_end();

  gpu.on_canvas_resized(30, 20);
  assert.deepEqual(viewports, [[0, 0, 30, 20]]);
  assert.equal(page.gpu_context_lost, false);
  assert.equal(gpu.is_context_lost(), false);
  context_lost = true;
  assert.equal(gpu.is_context_lost(), true);
  context_lost = "throws";
  assert.equal(gpu.is_context_lost(), false);

  page.webgl_context_lost = true;
  assert.equal(gpu.context_lost, true);
  assert.equal(page.gpu_context_lost, true);
  assert.equal(gpu.is_context_lost(), true);
  gpu.on_canvas_resized(40, 20);
  assert.deepEqual(viewports, [[0, 0, 30, 20]]);

  gpu.forget_lost_gpu_state();
  assert.equal(page.gpu_timer_ext, undefined);
  assert.deepEqual(page.gpu_timer_pending, []);
});

// The Rust reader's fields (to_wasm.rs WGpuInfo) by name and type.
function wgpu_info_fields() {
  const source = read_text(new URL("./to_wasm.rs", import.meta.url));
  const body = source.slice(source.indexOf("pub struct WGpuInfo {"));
  return [...body.slice(0, body.indexOf("\n}")).matchAll(/^\s+pub (\w+): (\w+),$/gm)]
    .map(([, name, ty]) => ({ name, ty }));
}

test("the WebGL2 driver's gpu_info names every WGpuInfo field with its type", () => {
  const fields = wgpu_info_fields();
  for (const name of ["vendor", "backend", "shader_f16", "max_sampled_textures_per_stage", "max_storage_buffers_vertex"]) {
    assert.ok(fields.some(f => f.name === name), name);
  }
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 4;
  const page = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    canvas,
    handlers: { on_screen_resize() {} },
    timers: [],
    window_info: {},
    webgl_context_lost: false,
  });
  const gpu = page.create_webgl2_driver();
  assert.ok(gpu instanceof web_gl.WebGl2Driver, "the pixel guard requires a WebGL2 context");
  assert.equal(page.gpu, gpu);
  const js_type = { String: "string", bool: "boolean", u32: "number" };
  for (const { name, ty } of fields) {
    assert.ok(name in gpu.gpu_info, `gpu_info.${name} is missing`);
    assert.equal(typeof gpu.gpu_info[name], js_type[ty], `gpu_info.${name}: ${ty}`);
    if (ty === "u32") assert.ok(Number.isInteger(gpu.gpu_info[name]) && gpu.gpu_info[name] >= 0, name);
  }
  assert.equal(gpu.gpu_info.backend, "webgl2");
  assert.ok(gpu.gpu_info.max_sampled_textures_per_stage >= 16);
});

test("load_deps starts the GPU after the XR query and before anything pumps or ToWasmInit", () => {
  const source = read_text(new URL("./web.js", import.meta.url));
  const load_deps = source.slice(source.indexOf("    async load_deps() {"));
  const at = (text) => {
    const index = load_deps.indexOf(text);
    assert.ok(index > 0, text);
    return index;
  };
  assert.ok(at("await this.query_xr_capabilities();") < at("if (!await this.init_gpu()) return;"));
  assert.ok(at("if (!await this.init_gpu()) return;") < at("this.install_live_reload_bridge();"));
  assert.ok(at("this.install_live_reload_bridge();") < at("this.provide_peer_resources();"));
  assert.ok(at("this.provide_peer_resources();") < at("gpu_info: this.gpu.gpu_info,"));
});

// --- WebGPU: web_gpu.js WebGpuDriver against a recording mock of the API ---

const ADAPTER_LIMITS = {
  maxTextureDimension2D: 16384,
  maxTextureDimension3D: 2048,
  maxTextureArrayLayers: 2048,
  maxSampledTexturesPerShaderStage: 32,
  maxInterStageShaderVariables: 28,
  maxColorAttachmentBytesPerSample: 128,
  maxStorageBuffersInVertexStage: 8,
  maxStorageBuffersPerShaderStage: 10,
  maxBufferSize: 4294967296,
  maxStorageBufferBindingSize: 4294967292,
  maxUniformBufferBindingSize: 65536,
  maxDynamicUniformBuffersPerPipelineLayout: 10,
  minUniformBufferOffsetAlignment: 256,
};

// navigator.gpu whose devices record what is made, written, encoded and submitted.
// `hang`: "adapter" or "device" leaves that request unanswered until `release()`. A device's
// `reject_wgsl` (a message) makes the browser's WGSL compiler reject the modules made from then on.
function mock_webgpu({ adapter = true, fallback = false, vertex_storage = 8, device_error = null, hang = null } = {}) {
  const devices = [];
  const adapter_requests = [];
  let release_hung = null;
  const answer = (stage, value) => hang === stage
    ? new Promise((resolve) => { release_hung = () => resolve(value()); })
    : value();
  const make_device = (desc) => {
    let lose;
    const made = (list, d) => {
      const object = { desc: d, destroyed: false, destroy() { object.destroyed = true; } };
      list.push(object);
      return object;
    };
    const device = {
      desc,
      features: new Set(desc.requiredFeatures),
      limits: { ...ADAPTER_LIMITS, ...desc.requiredLimits },
      buffers: [], textures: [], bind_groups: [], pipelines: [], async_pipelines: [], encoders: [], writes: [],
      query_sets: [], external_copies: [],
      submits: 0,
      listeners: {},
      lost: new Promise((resolve) => { lose = resolve; }),
      lose: (info) => lose(info),
      addEventListener(type, listener) { device.listeners[type] = listener; },
      pushErrorScope() {},
      popErrorScope: () => Promise.resolve(null),
      destroyed: false,
      destroy() {
        device.destroyed = true;
        lose({ reason: "destroyed", message: "" });
      },
      createBuffer(d) {
        const buffer = made(device.buffers, d);
        if (d.mappedAtCreation) {
          buffer.range = new ArrayBuffer(d.size);
          buffer.getMappedRange = () => buffer.range;
        }
        buffer.unmap = () => {};
        buffer.mapAsync = () => Promise.resolve();
        return buffer;
      },
      createTexture(d) {
        const texture = made(device.textures, d);
        texture.createView = (view) => ({ texture, view });
        return texture;
      },
      createQuerySet: (d) => made(device.query_sets, d),
      createSampler: (d) => ({ desc: d }),
      createBindGroupLayout: (d) => ({ desc: d }),
      createPipelineLayout: (d) => ({ desc: d }),
      createBindGroup: (d) => made(device.bind_groups, d),
      reject_wgsl: null,
      createShaderModule: (d) => {
        const errors = device.reject_wgsl ? [{ type: "error", lineNum: 1, linePos: 5, message: device.reject_wgsl }] : [];
        return { desc: d, errors, getCompilationInfo: () => Promise.resolve({ messages: [{ type: "info", message: "ok" }, ...errors] }) };
      },
      createRenderPipeline(d) {
        const pipeline = made(device.pipelines, d);
        pipeline.getBindGroupLayout = () => ({});
        return pipeline;
      },
      createRenderPipelineAsync: (d) => d.vertex.module.errors.length
        ? Promise.reject(new Error("invalid shader module"))
        : Promise.resolve(made(device.async_pipelines, d)),
      createCommandEncoder() {
        const encoder = { passes: [], copies: [], resolves: [], buffer_copies: [], finish: () => ({ encoder }) };
        encoder.beginRenderPass = (d) => {
          const ops = [];
          const pass = {
            desc: d,
            loads: d.colorAttachments.map(a => a.loadOp),
            depth_load: d.depthStencilAttachment ? d.depthStencilAttachment.depthLoadOp : null,
            ops,
            end() { ops.push(["end"]); },
            setBindGroup(index, group, offsets, start, length) {
              ops.push(["setBindGroup", index, group, offsets ? Array.from(offsets.subarray(start, start + length)) : []]);
            },
          };
          for (const name of ["setPipeline", "setVertexBuffer", "setIndexBuffer", "setScissorRect", "drawIndexed", "draw"]) {
            pass[name] = (...args) => ops.push([name, ...args]);
          }
          encoder.passes.push(pass);
          return pass;
        };
        encoder.copyTextureToBuffer = (...args) => encoder.copies.push(args);
        encoder.resolveQuerySet = (...args) => encoder.resolves.push(args);
        encoder.copyBufferToBuffer = (...args) => encoder.buffer_copies.push(args);
        device.encoders.push(encoder);
        return encoder;
      },
      queue: {
        writeBuffer(buffer, offset, data, data_offset, size) {
          device.writes.push({ buffer, offset, bytes: Array.from(data.subarray(data_offset, data_offset + size)), after: device.submits });
        },
        writeTexture(destination, _data, layout, size) {
          device.writes.push({ texture: destination.texture, origin: destination.origin, mip: destination.mipLevel, layout, size, after: device.submits });
        },
        copyExternalImageToTexture(source, destination, size) {
          if (source.source.fail) throw new Error("the frame is gone");
          device.external_copies.push({ source, destination, size, after: device.submits });
        },
        submit(list) { device.submits += list.length; },
        onSubmittedWorkDone: () => Promise.resolve(),
      },
    };
    devices.push(device);
    return device;
  };
  const gpu = {
    getPreferredCanvasFormat: () => "bgra8unorm",
    async requestAdapter(options) {
      adapter_requests.push(options);
      if (!adapter) return null;
      return answer("adapter", () => ({
        info: { vendor: "test vendor", architecture: "test arch", isFallbackAdapter: fallback },
        features: new Set(["float32-filterable", "shader-f16", "timestamp-query", "texture-compression-bc", "dual-source-blending"]),
        limits: { ...ADAPTER_LIMITS, maxStorageBuffersInVertexStage: vertex_storage },
        async requestDevice(desc) {
          if (device_error) throw device_error;
          return answer("device", () => make_device(desc));
        },
      }));
    },
  };
  return { gpu, devices, adapter_requests, release: () => release_hung() };
}

// A page as WebGpuDriver uses it: canvas, Wasm memory, the app's ToWasm messages (`sent`),
// the contexts its canvases were asked for (`contexts`) and the canvases it replaced.
// `configure`: false, a context whose configure throws.
function webgpu_page({ attributes = [], context = true, configure = true } = {}) {
  const page = {
    sent: [],
    configured: [],
    contexts: [],
    replaced: [],
    pumps: 0,
    forgotten: 0,
    wasm: {},
    memory: { buffer: new ArrayBuffer(1 << 16) },
    to_wasm: new Proxy({}, { get: (_target, name) => (args) => page.sent.push([name, args]) }),
    do_wasm_pump() { page.pumps += 1; },
    forget_lost_gpu_state() { page.forgotten += 1; },
    replace_canvas() {
      page.replaced.push(page.canvas);
      page.canvas = make_canvas();
      return page.canvas;
    },
  };
  page.context = {
    configure(desc) {
      if (!configure) throw new Error("unsupported format");
      page.configured.push(desc);
    },
    getCurrentTexture: () => ({ width: page.canvas.width, height: page.canvas.height, createView: () => ({ canvas: true }) }),
  };
  const make_canvas = () => {
    const canvas = {
      width: 64,
      height: 32,
      hasAttribute: (name) => attributes.includes(name),
      getContext(kind) {
        page.contexts.push([canvas, kind]);
        return kind === "webgpu" && context ? page.context : null;
      },
    };
    return canvas;
  };
  page.canvas = make_canvas();
  return page;
}

async function start_webgpu(options = {}, page_options = {}, choice = { backend: "webgpu", reason: "url" }) {
  const mock = mock_webgpu(options);
  gpu_navigator.gpu = mock.gpu;
  const page = webgpu_page(page_options);
  const gpu = await webgpu_factory(page, choice);
  return { mock, page, gpu, device: mock.devices[mock.devices.length - 1] };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

// One shader: a 2-slot geometry, 4-slot instance records, a texture and its sampler.
function quad_shader(overrides = {}) {
  return {
    shader_id: 0,
    name: "quad",
    wgsl: "@vertex fn vertex_main() {}",
    uses_f16: false,
    color_format: 0,
    blend_op: 0,
    outputs: 1,
    draw_state: 0b101,
    prewarm: false,
    geometry_slots: 2,
    instance_slots: 4,
    geom_attribs: [{ name: "packed_geometry_0", offset: 0, size: 2, stride: 8, gl_type: 0, normalized: 0, integer: 1 }],
    bindings: {
      resource_group: 2,
      uniforms: [
        { name: "draw_pass", kind: 0, group: 0, binding: 0, std140_size: 672 },
        { name: "draw_call", kind: 2, group: 0, binding: 2, std140_size: 16 },
      ],
      textures: [{ slot: 0, group: 2, binding: 0, dim: 0, depth: false, filterable: true, xr_depth: false }],
      samplers: [{ group: 2, binding: 1, filtering: true, compare: false, index: 0, filter: 1, address: 1, anisotropy: 1 }],
      storage_buffers: [],
      has_instance_buffer: true,
      instance_group: 1,
      instance_binding: 0,
    },
    ...overrides,
  };
}

function quad_draw(overrides = {}) {
  return {
    custom_uniforms: [],
    instance_ranges: [{ first: 1, count: 2 }],
    vao_id: 0,
    shader_id: 0,
    index_width: 2,
    depth_write: true,
    depth_test_greater: false,
    alpha_blend: true,
    blend_max: false,
    blend_add: false,
    cull_mode: 0,
    pass_uniforms: { off: 0, len: 672 },
    draw_list_uniforms: { off: 0, len: 0 },
    draw_call_uniforms: { off: 768, len: 16 },
    user_uniforms: { off: 0, len: 0 },
    live_uniforms: { off: 0, len: 0 },
    textures: [3],
    ...overrides,
  };
}

// The uploads a repaint makes ahead of its passes (web.rs pre_pass_uploads): an instance region
// at byte 64 of its slab (4 rows of 16 bytes), 3 u16 indices, 8 f32 vertices, a 2x2 image.
async function upload_quad(gpu, page) {
  new Uint8Array(page.memory.buffer).set([1, 0, 2, 0, 3, 0], 3072);
  gpu.compile_webgpu_shader(quad_shader());
  gpu.on_pump_begin();
  gpu.FromWasmCreateInstanceSlab({ slab_slot: 0, backing_generation: 1, capacity_bytes: 4096 });
  gpu.FromWasmWriteInstanceRegion({
    slab_slot: 0, backing_generation: 1, region: { index: 0, gen: 1 }, byte_off: 64, byte_len: 64, parts: [{ ptr: 2048, len: 64 }],
  });
  gpu.FromWasmFlushInstanceUploads();
  gpu.FromWasmAllocIndexBuffer({ buffer_id: 0, data: { ptr: 0, len: 0 }, byte_data: { ptr: 3072, len: 6 }, index_width: 2 });
  gpu.FromWasmAllocArrayBuffer({ buffer_id: 0, data: { ptr: 3200, len: 8 }, byte_data: { ptr: 0, len: 0 } });
  gpu.FromWasmAllocVao({
    vao_id: 0, shader_id: 0, geom_ib_id: 0, geom_vb_id: 0, slab_slot: 0, backing_generation: 1,
    region: { index: 0, gen: 1 }, byte_off: 64, byte_len: 64, instance_byte_offset: 64,
  });
  gpu.FromWasmAllocTextureImage2D_BGRAu8_32({ texture_id: 3, width: 2, height: 2, generate_mipmaps: false, data: { ptr: 4096, len: 4 } });
  gpu.on_pump_end();
  await settle();
}

function canvas_frame(gpu, draws) {
  gpu.on_pump_begin();
  gpu.FromWasmUploadUniformStream({ data: { ptr: 8192, len: 1024 } });
  gpu.FromWasmBeginRenderCanvas({ clear_color: { r: 0, g: 0, b: 0, a: 1 }, clear_depth: 1 });
  gpu.FromWasmSetDefaultDepthAndBlendMode();
  for (const draw of draws) {
    if (typeof draw === "function") draw();
    else gpu.FromWasmDrawCall(draw);
  }
  gpu.on_pump_end();
  gpu.watchdog_submit();
}

const last_pass = (device) => {
  const encoder = device.encoders[device.encoders.length - 1];
  return encoder.passes[encoder.passes.length - 1];
};
const pass_ops = (pass, name) => pass.ops.filter(op => op[0] === name).map(op => op.slice(1));

test("a busy page is no hung GPU frame, a frame the GPU holds for over a second is", async () => {
  const { gpu, page, device } = await start_webgpu();
  let answer;
  device.queue.onSubmittedWorkDone = () => new Promise(resolve => { answer = resolve; });
  // Each poll is an animation frame. The queue's answer comes after the one at `polls`' end.
  // With `computing`, the page's own batches fill the time between them.
  const run = async (polls, computing = false) => {
    gpu_clock.now = 0;
    gpu.watchdog_hold();
    gpu.watchdog_submit();
    for (const now of polls) {
      if (computing) gpu.on_pump_begin();
      gpu_clock.now = now;
      if (computing) gpu.on_pump_end();
      gpu.watchdog_hold();
    }
    answer();
    await settle();
    gpu.watchdog_hold();
    return page.gpu_watchdog.hung_frames;
  };
  assert.equal(await run([16, 1500]), 0, "the page computed from 16 to 1500 ms");
  assert.equal(await run([1600, 3200, 3216], true), 0, "the page computed twice before it could hear the answer");
  const frames = Array.from({ length: 90 }, (_, i) => 16 * (i + 1));
  assert.equal(await run(frames), 1, "the page polled on time and the GPU was not done");
  gpu_clock.now = 0;
});

test("the WebGPU driver registers its factory and starts only where WebGPU can draw", async () => {
  assert.equal(typeof webgpu_factory, "function");
  const choice = { backend: "webgpu", reason: "default" };
  gpu_window.isSecureContext = false;
  assert.equal((await start_webgpu({}, {}, choice)).gpu, null, "an insecure page");
  gpu_window.isSecureContext = true;
  gpu_navigator.gpu = undefined;
  assert.equal(await webgpu_factory(webgpu_page(), choice), null, "no navigator.gpu");
  assert.equal((await start_webgpu({ adapter: false }, {}, choice)).gpu, null, "no adapter");
  assert.equal((await start_webgpu({ fallback: true }, {}, choice)).gpu, null, "a software adapter");
  assert.equal((await start_webgpu({ fallback: true })).gpu.backend, "webgpu", "a software adapter ?gpu=webgpu asked for");
  assert.equal((await start_webgpu({ vertex_storage: 0 }, {}, choice)).gpu, null, "no vertex storage buffers");
  assert.equal((await start_webgpu({ device_error: new Error("no") }, {}, choice)).gpu, null, "no device");
  const no_canvas = await start_webgpu({}, { context: false }, choice);
  assert.equal(no_canvas.gpu, null, "no WebGPU canvas");
  assert.ok(no_canvas.device.desc && no_canvas.mock.devices.length === 1);
  const low = await start_webgpu({}, { attributes: ["lowpower", "noalpha"] }, choice);
  assert.deepEqual(low.mock.adapter_requests, [{ powerPreference: "low-power" }]);
  assert.equal(low.page.configured[0].alphaMode, "opaque");
});

test("WebGPU takes the canvas only with a device in hand and falls back in time, on a fresh canvas", async () => {
  const choice = { backend: "webgpu", reason: "default" };
  // No adapter, a software one, no vertex storage, no device: the canvas was never asked.
  for (const options of [{ adapter: false }, { fallback: true }, { vertex_storage: 0 }, { device_error: new Error("no") }]) {
    const { gpu, page } = await start_webgpu(options, {}, choice);
    assert.equal(gpu, null);
    assert.deepEqual(page.contexts, [], JSON.stringify(options));
    assert.deepEqual(page.replaced, []);
  }
  // A context that will not configure: the device goes and WebGL2 gets a fresh canvas.
  const refused = await start_webgpu({}, { configure: false }, choice);
  assert.equal(refused.gpu, null);
  assert.equal(refused.device.destroyed, true);
  assert.equal(refused.page.replaced.length, 1);
  assert.deepEqual(refused.page.contexts, [[refused.page.replaced[0], "webgpu"]]);
  assert.notEqual(refused.page.canvas, refused.page.replaced[0]);
  // An adapter or a device that never comes: WebGL2 after start_timeout_ms, the canvas untouched,
  // and a device that comes after that is let go.
  const timeout = webgpu.WebGpuDriver.start_timeout_ms;
  assert.equal(timeout, 5000);
  webgpu.WebGpuDriver.start_timeout_ms = 10;
  try {
    for (const hang of ["adapter", "device"]) {
      const mock = mock_webgpu({ hang });
      gpu_navigator.gpu = mock.gpu;
      const page = webgpu_page();
      const before = warnings.length;
      assert.equal(await webgpu_factory(page, choice), null, hang);
      assert.equal(warnings.length, before + 1);
      assert.deepEqual(page.contexts, []);
      assert.deepEqual(mock.devices, []);
      mock.release();
      await settle();
      await settle();
      assert.equal(mock.devices.length, 1, hang);
      assert.equal(mock.devices[0].destroyed, true, hang);
      assert.deepEqual(page.contexts, []);
    }
  } finally {
    webgpu.WebGpuDriver.start_timeout_ms = timeout;
  }
  // In time: the device draws.
  const started = await start_webgpu({}, {}, choice);
  assert.equal(started.gpu.backend, "webgpu");
  assert.equal(started.device.destroyed, false);
  assert.deepEqual(started.page.replaced, []);
});

test("the WebGPU device asks for what draws need, capped by the adapter, and names every WGpuInfo field", async () => {
  const { gpu, page, device } = await start_webgpu();
  assert.deepEqual(device.desc.requiredFeatures, ["float32-filterable", "timestamp-query", "shader-f16", "texture-compression-bc"]);
  assert.deepEqual(
    webgpu.MAKEPAD_WEBGPU_OPTIONAL_FEATURES.filter(name => device.desc.requiredFeatures.includes(name)),
    device.desc.requiredFeatures,
  );
  const limits = device.desc.requiredLimits;
  assert.equal(limits.maxSampledTexturesPerShaderStage, 32, "capped by the adapter");
  assert.equal(limits.maxBufferSize, 512 * 1024 * 1024);
  assert.equal(limits.maxStorageBufferBindingSize, 512 * 1024 * 1024);
  assert.equal(limits.maxColorAttachmentBytesPerSample, 128);
  assert.equal(limits.minUniformBufferOffsetAlignment, 256);
  assert.deepEqual(webgpu.makepad_webgpu_required_limits({ maxTextureDimension2D: 8192, maxBufferSize: null }), { maxTextureDimension2D: 8192 });
  assert.deepEqual(page.configured[0].format, "bgra8unorm");
  assert.equal(page.configured[0].alphaMode, "premultiplied");
  assert.equal(page.configured[0].device, device);

  const js_type = { String: "string", bool: "boolean", u32: "number" };
  for (const { name, ty } of wgpu_info_fields()) {
    assert.equal(typeof gpu.gpu_info[name], js_type[ty], `gpu_info.${name}: ${ty}`);
    if (ty === "u32") assert.ok(Number.isInteger(gpu.gpu_info[name]) && gpu.gpu_info[name] >= 0, name);
  }
  assert.equal(page.gpu_info, gpu.gpu_info);
  assert.equal(gpu.gpu_info.backend, "webgpu");
  assert.equal(gpu.gpu_info.max_sampled_textures_per_stage, 32);
  assert.equal(gpu.gpu_info.shader_f16, true);
  assert.equal(gpu.gpu_info.float32_blendable, false);
  assert.equal(page.webgl_limits.max_texture_size, 16384);
  assert.equal(page.webgl_limits.max_array_texture_layers, 2048);

  // Device errors are reported once each.
  const error = { error: { message: "bad bind group" }, preventDefault() {} };
  device.listeners.uncapturederror(error);
  device.listeners.uncapturederror(error);
  assert.equal(gpu.ledger_stats().webgpu.uncaptured_errors, 2);
  assert.equal(gpu.error_messages.size, 1);
});

test("a WebGPU frame is one encoder and one submit, the uploads ahead of it", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  assert.deepEqual(page.sent.filter(([name]) => name === "ToWasmWebGLShadersDone"), [["ToWasmWebGLShadersDone", { count: 1, waited: 0 }]]);
  assert.equal(device.submits, 0, "uploads alone submit nothing");
  // u16 indices: whole words, then the odd tail zero-padded.
  const index_writes = device.writes.filter(w => w.buffer && w.buffer.desc.label === "makepad indices 0");
  assert.deepEqual(index_writes.map(w => [w.offset, w.bytes]), [[0, [1, 0, 2, 0]], [4, [3, 0, 0, 0]]]);

  canvas_frame(gpu, [quad_draw()]);
  assert.equal(device.submits, 1);
  assert.ok(device.writes.every(w => w.after === 0), "every write lands before the frame's commands");
  const pass = last_pass(device);
  assert.deepEqual(pass.loads, ["clear"]);
  assert.deepEqual(pass_ops(pass, "setBindGroup")[0].slice(0, 1), [0]);
  const zero = gpu.uniform_stream.zero_off;
  assert.deepEqual(pass_ops(pass, "setBindGroup")[0][2], [0, zero, 768, zero, zero], "dynamic offsets, empty ranges at the zero tail");
  assert.equal(pass_ops(pass, "setIndexBuffer")[0][1], "uint16");
  // The region starts at byte 64 of 16-byte records: rows 4.. ; the range's first row is 1.
  assert.deepEqual(pass_ops(pass, "drawIndexed"), [[3, 2, 0, 0, 5]]);
  assert.equal(pass_ops(pass, "setPipeline")[0][0], device.async_pipelines[0], "the default variant was built asynchronously");
  assert.equal(device.pipelines.length, 0);

  // Steady state: the same frame again makes no bind group and no pipeline.
  const bind_groups = device.bind_groups.length;
  canvas_frame(gpu, [quad_draw(), quad_draw()]);
  assert.equal(device.bind_groups.length, bind_groups);
  assert.deepEqual(gpu.ledger_stats().webgpu.last_frame, { submits: 1, draws: 2, create_bind_group: 0, create_pipeline: 0 });

  // An upload inside the pass submits what came before; the pass goes on, keeping its pixels.
  canvas_frame(gpu, [
    quad_draw(),
    () => gpu.FromWasmAllocArrayBuffer({ buffer_id: 0, data: { ptr: 3200, len: 8 }, byte_data: { ptr: 0, len: 0 } }),
    quad_draw(),
  ]);
  const encoders = device.encoders.slice(-2);
  assert.deepEqual(encoders.map(e => e.passes.map(p => [p.loads, p.depth_load])), [[[["clear"], "clear"]], [[["load"], "load"]]]);
  assert.equal(device.submits, 4);
});

test("WebGPU builds undrawn shaders in the background, and no draw makes a standard pipeline", async () => {
  const { gpu, page, device } = await start_webgpu();
  const answers = () => page.sent.filter(([name]) => name === "ToWasmWebGLShadersDone").length;
  await upload_quad(gpu, page);
  assert.equal(answers(), 1);
  const hidden = (shader_id, overrides = {}) => quad_shader({ shader_id, name: `hidden ${shader_id}`, prewarm: true, ...overrides });
  for (const args of [hidden(1), hidden(2, { draw_state: 0b1000001 }), hidden(3), hidden(4, { color_format: 3, draw_state: 1 })]) gpu.compile_webgpu_shader(args);
  await settle_all();
  assert.equal(device.async_pipelines.length, 1, "nothing is built before the first frame");
  // A draw that comes first takes its shader out of the queue; Rust hears of that one alone.
  gpu.use_webgpu_shader({ shader_id: 3 });
  await settle_all();
  assert.deepEqual([answers(), gpu.shaders[3].ready, gpu.shaders[1]], [2, true, undefined]);

  canvas_frame(gpu, [quad_draw()]);
  await settle_all();
  assert.deepEqual([1, 2, 4].map(id => gpu.shaders[id].ready), [true, true, true]);
  assert.equal(answers(), 2, "nobody waits for a background build");
  const variants = (id) => device.async_pipelines.filter(p => p.desc.vertex.module === gpu.shaders[id].module)
    .map(({ desc }) => [desc.fragment.targets[0].format, desc.depthStencil?.format, desc.primitive.cullMode]);
  for (const id of [0, 1, 3]) assert.deepEqual(variants(id), [["bgra8unorm", "depth32float", "none"], ["bgra8unorm", undefined, "none"]]);
  assert.deepEqual(variants(2).map(v => v[2]), ["front", "front"], "in the state its draws have");
  assert.deepEqual(variants(4).map(v => v.slice(0, 2)), [["rgba16float", "depth32float"], ["rgba16float", undefined]]);

  const order = device.async_pipelines.map(p => gpu.shaders.findIndex(shader => shader?.module === p.desc.vertex.module));
  assert.deepEqual(order, [0, 3, 0, 3, 1, 1, 2, 2, 4, 4], "each is whole before the next is begun");

  // The page that shows them waits for no compile and makes no pipeline, with depth or without.
  gpu.use_webgpu_shader({ shader_id: 1 });
  await Promise.resolve();
  assert.equal(answers(), 3, "a built shader is answered at once");
  gpu.on_pump_begin();
  gpu.FromWasmAllocVao({
    vao_id: 1, shader_id: 1, geom_ib_id: 0, geom_vb_id: 0, slab_slot: 0, backing_generation: 1,
    region: { index: 0, gen: 1 }, byte_off: 64, byte_len: 64, instance_byte_offset: 64,
  });
  gpu.FromWasmUploadUniformStream({ data: { ptr: 8192, len: 1024 } });
  texture_pass(gpu, [0], [quad_draw({ shader_id: 1, vao_id: 1 })]);
  gpu.on_pump_end();
  assert.equal(pass_ops(last_pass(device), "drawIndexed").length, 1);
  canvas_frame(gpu, [quad_draw({ shader_id: 1, vao_id: 1 })]);
  assert.equal(device.pipelines.length, 0);
  assert.equal(gpu.ledger_stats().webgpu.prewarm_pipelines, 8);

  // One asked for while it is being built answers once, when it is ready.
  gpu.compile_webgpu_shader(hidden(5));
  canvas_frame(gpu, [quad_draw()]);
  assert.equal(gpu.shaders[5].ready, false);
  gpu.use_webgpu_shader({ shader_id: 5 });
  gpu.use_webgpu_shader({ shader_id: 5 });
  assert.equal(answers(), 3);
  await settle_all();
  assert.deepEqual([answers(), gpu.awaited_shaders, gpu.prewarm_run], [4, 0, null]);

  // A lost device takes the queue with it: Rust sends the shaders again.
  gpu.compile_webgpu_shader(hidden(6));
  gpu.simulate_device_loss();
  await settle_all();
  assert.deepEqual([gpu.prewarm_shaders.size, gpu.prewarm_variants.length, gpu.shaders.length], [0, 0, 0]);
});

test("a worker builds the pipelines no draw waits for ahead of the page", async () => {
  const workers = [];
  gpu_window.Worker = class {
    constructor(url) { Object.assign(this, { url, jobs: [], terminated: false }); workers.push(this); }
    postMessage(job) { this.jobs.push(structuredClone(job)); }
    terminate() { this.terminated = true; }
    answer() { this.onmessage({ data: this.jobs.shift().id }); }
  };
  try {
    const { gpu, page, device } = await start_webgpu();
    await upload_quad(gpu, page);
    assert.equal(workers.length, 0, "what the first frame needs is built by the page");
    gpu.compile_webgpu_shader(quad_shader({ shader_id: 1, name: "hidden", wgsl: "// hidden", prewarm: true }));
    gpu.compile_webgpu_shader(quad_shader({ shader_id: 2, name: "shown", wgsl: "// shown", prewarm: true }));
    canvas_frame(gpu, [quad_draw()]);
    await settle_all();
    const [worker] = workers;
    const built = device.async_pipelines.length;
    const [job] = worker.jobs;
    assert.deepEqual([job.desc.label, job.desc.depthStencil], ["quad", undefined], "the shader on the screen gets its other variant first");
    assert.deepEqual(job.groups, [gpu.uniform_entries, gpu.instance_entries, gpu.shaders[0].layout_entries]);
    worker.answer();
    await settle_all();
    assert.equal(device.async_pipelines.length, built + 1, "the page builds it once the worker has");
    assert.deepEqual([worker.jobs[0].code, gpu.shaders[1].ready], ["// hidden", false]);

    // A page opens meanwhile: its shader is not built beside the frames either.
    gpu.use_webgpu_shader({ shader_id: 2 });
    assert.equal(worker.jobs[1].code, "// shown");
    worker.answer();
    worker.answer();
    await settle_all();
    assert.deepEqual([gpu.shaders[1].ready, gpu.shaders[2].ready], [true, true]);
    while (worker.jobs.length) { worker.answer(); await settle_all(); }
    assert.deepEqual([worker.terminated, gpu.builder, workers.length], [true, null, 1], "it goes when the work is done");

    // One that cannot run leaves the work to the page.
    gpu.compile_webgpu_shader(quad_shader({ shader_id: 3, name: "later", prewarm: true }));
    canvas_frame(gpu, [quad_draw()]);
    workers[1].onerror();
    await settle_all();
    assert.deepEqual([gpu.shaders[3].ready, workers[1].terminated, workers.length], [true, true, 2]);
    gpu.compile_webgpu_shader(quad_shader({ shader_id: 4, name: "last", prewarm: true }));
    canvas_frame(gpu, [quad_draw()]);
    await settle_all();
    assert.deepEqual([gpu.shaders[4].ready, workers.length], [true, 2]);
  } finally {
    delete gpu_window.Worker;
  }
});

test("WebGPU draws map blend, depth, cull and scissor like the WebGL2 driver", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  const over = webgpu.makepad_webgpu_blend(true, false, false);
  assert.deepEqual(over.color, { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" });
  assert.deepEqual(over.alpha, over.color);
  assert.deepEqual(webgpu.makepad_webgpu_blend(true, true, true).color, { srcFactor: "one", dstFactor: "one", operation: "add" });
  assert.deepEqual(webgpu.makepad_webgpu_blend(true, false, true).color, { srcFactor: "one", dstFactor: "one", operation: "max" });
  assert.equal(webgpu.makepad_webgpu_blend(false, true, true), undefined);

  const prewarmed = device.async_pipelines[0].desc;
  assert.deepEqual(prewarmed.depthStencil, { format: "depth32float", depthWriteEnabled: true, depthCompare: "less-equal" });
  assert.deepEqual(prewarmed.primitive, { topology: "triangle-list", cullMode: "none", frontFace: "ccw" });
  assert.deepEqual(prewarmed.fragment.targets, [{ format: "bgra8unorm", blend: over }]);
  assert.deepEqual(prewarmed.vertex.buffers, [{ arrayStride: 8, stepMode: "vertex", attributes: [{ shaderLocation: 0, offset: 0, format: "uint32x2" }] }]);
  assert.equal(prewarmed.layout.desc.bindGroupLayouts.length, 3);

  canvas_frame(gpu, [
    quad_draw({ depth_test_greater: true, depth_write: false, alpha_blend: false, cull_mode: 2 }),
    quad_draw({ scissor: [10.5, -4, 100, 20] }),
    quad_draw({ scissor: [70, 0, 10, 10] }),
    quad_draw(),
  ]);
  const variant = device.pipelines[0].desc;
  assert.deepEqual(variant.depthStencil, { format: "depth32float", depthWriteEnabled: false, depthCompare: "greater" });
  assert.equal(variant.primitive.cullMode, "front");
  assert.deepEqual(variant.fragment.targets, [{ format: "bgra8unorm" }]);
  const pass = last_pass(device);
  // Top-left origin, edges rounded inwards, clamped to the 64x32 canvas; nothing left: no draw.
  assert.deepEqual(pass_ops(pass, "setScissorRect"), [[11, 0, 53, 16], [0, 0, 64, 32]]);
  assert.equal(pass_ops(pass, "drawIndexed").length, 3);
  const out = [0, 0, 0, 0];
  assert.equal(webgpu.makepad_webgpu_scissor([0, 0, 8, 8], 0.5, 0.5, 4, 4, out), true);
  assert.deepEqual(out, [0, 0, 4, 4]);
  assert.equal(webgpu.makepad_webgpu_scissor([1, 1, 0, 4], 1, 1, 4, 4, out), false);
});

test("WebGPU textures go up as they are, update in place and build their mips on the GPU", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  const image = device.writes.find(w => w.texture);
  assert.equal(image.texture.desc.format, "bgra8unorm");
  assert.deepEqual([image.layout, image.size], [{ offset: 4096, bytesPerRow: 8, rowsPerImage: 2 }, { width: 2, height: 2, depthOrArrayLayers: 1 }]);
  const textures = device.textures.length;

  gpu.on_pump_begin();
  gpu.FromWasmUpdateTextureRect_BGRAu8_32({ texture_id: 3, image_width: 2, image_height: 2, x: 1, y: 1, width: 1, height: 1, data: { ptr: 4096, len: 4 } });
  gpu.FromWasmAllocTextureImage2D_Ru8({ texture_id: 4, width: 3, height: 2, data: { ptr: 5000, len: 6 } });
  gpu.FromWasmAllocTextureImage2D_BGRAu8_32({ texture_id: 5, width: 4, height: 4, generate_mipmaps: true, data: { ptr: 4096, len: 16 } });
  gpu.FromWasmAllocTextureArray_BGRAu8_32({ texture_id: 6, width: 4, height: 4, layers: 2, generate_mipmaps: false, data: { ptr: 4096, len: 42 } });
  gpu.on_pump_end();
  const [rect, glyphs, mipped, layer0, layer1] = device.writes.filter(w => w.texture).slice(1);
  assert.deepEqual([rect.origin, rect.layout, rect.size.width], [{ x: 1, y: 1, z: 0 }, { offset: 4096 + 12, bytesPerRow: 8, rowsPerImage: 1 }, 1]);
  assert.equal(rect.texture, image.texture, "the rect went into the same texture");
  assert.deepEqual([glyphs.texture.desc.format, glyphs.layout.bytesPerRow], ["r8unorm", 3]);
  assert.equal(mipped.texture.desc.mipLevelCount, 3);
  assert.ok(mipped.texture.desc.usage & 0x10, "mips are drawn: the texture is a render attachment");
  assert.deepEqual([layer0.origin.z, layer0.layout.offset, layer1.origin.z, layer1.layout.offset], [0, 4096, 1, 4096 + 21 * 4]);
  assert.equal(device.textures.length, textures + 3);

  const floats = { image_width: 3, image_height: 2, x: 1, y: 1, width: 2, height: 1, channels: 4, data: { ptr: 4096, len: 24 } };
  gpu.on_pump_begin();
  gpu.FromWasmUpdateTextureRect_f32({ texture_id: 7, ...floats });
  gpu.FromWasmUpdateTextureRect_f32({ texture_id: 7, ...floats });
  gpu.on_pump_end();
  const [whole, part] = device.writes.filter(w => w.texture).slice(-2);
  assert.deepEqual([whole.size, part.size].map(s => [s.width, s.height]), [[3, 2], [2, 1]]);
  assert.deepEqual([part.origin, part.layout.offset - whole.layout.offset, part.texture === whole.texture], [{ x: 1, y: 1, z: 0 }, 64, true]);

  const vertices = { buffer_id: 9, start: 4, end: 12, data: { ptr: 4096, len: 8 }, byte_data: { ptr: 0, len: 0 } };
  const written = device.writes.length;
  gpu.on_pump_begin();
  gpu.FromWasmUpdateArrayBuffer(vertices);
  gpu.FromWasmUpdateArrayBuffer(vertices);
  gpu.on_pump_end();
  assert.deepEqual(device.writes.slice(written).map(w => [w.offset, w.bytes.length]), [[0, 32], [4, 8]]);

  const indices = { buffer_id: 9, start: 8, end: 16, data: { ptr: 4096, len: 6 } };
  gpu.on_pump_begin();
  gpu.FromWasmUpdateIndexBuffer(indices);
  gpu.FromWasmUpdateIndexBuffer(indices);
  gpu.on_pump_end();
  assert.deepEqual(device.writes.slice(-2).map(w => [w.offset, w.bytes.length]), [[0, 24], [8, 8]]);

  canvas_frame(gpu, [quad_draw()]);
  const passes = device.encoders[device.encoders.length - 1].passes;
  assert.equal(passes.length, 3, "two mip levels drawn ahead of the canvas pass");
  assert.deepEqual(passes.slice(0, 2).map(p => pass_ops(p, "draw")), [[[3]], [[3]]]);
});

test("a browser that takes no shared memory in queue writes gets every upload from one reused copy", async () => {
  const { gpu, page, device } = await start_webgpu();
  page.memory.buffer = new ArrayBuffer(1 << 20);
  const seen = [];
  for (const name of ["writeBuffer", "writeTexture"]) {
    const write = device.queue[name];
    device.queue[name] = (...args) => {
      const data = args.find(ArrayBuffer.isView);
      if (data.buffer === page.memory.buffer) throw new TypeError("shared memory");
      seen.push(data);
      return write(...args);
    };
  }
  const bytes = new Uint8Array(page.memory.buffer);
  const upload = (value, len) => {
    bytes.fill(value, 4096, 4096 + len * 4);
    gpu.on_pump_begin();
    gpu.FromWasmAllocArrayBuffer({ buffer_id: 9, data: { ptr: 4096, len }, byte_data: { ptr: 0, len: 0 } });
    gpu.FromWasmAllocTextureImage2D_BGRAu8_32({ texture_id: 3, width: 2, height: 2, generate_mipmaps: false, data: { ptr: 4096, len: 4 } });
    gpu.on_pump_end();
  };
  for (let frame = 1; frame <= 50; frame++) upload(frame, 8);
  const uploads = device.writes.filter(w => w.bytes?.length === 32);
  assert.deepEqual(uploads.map(w => w.bytes[31]), Array.from({ length: 50 }, (_, i) => i + 1), "each write took its own bytes");
  assert.ok(seen.length >= 100 && new Set(seen.map(data => data.buffer)).size === 1, "one copy's memory for all of them");
  upload(7, 50000);
  upload(8, 8);
  assert.equal(new Set(seen.map(data => data.buffer)).size, 2, "it grows once and stays");
  assert.ok(device.writes.find(w => w.bytes?.length === 200000).bytes.every(byte => byte === 7));
});

test("WebGPU float images bind to nearest-sampled textures on any device, to filtered ones with float32-filterable", async () => {
  for (const filterable of [false, true]) {
    const { gpu, page, device } = await start_webgpu();
    if (!filterable) gpu.features.delete("float32-filterable");
    await upload_quad(gpu, page);
    const nearest = quad_shader({ shader_id: 1, name: "nearest" });
    nearest.bindings.textures[0].filterable = false;
    Object.assign(nearest.bindings.samplers[0], { filtering: false, filter: 0 });
    gpu.compile_webgpu_shader(nearest);
    gpu.on_pump_begin();
    gpu.FromWasmAllocTextureImage2D_Rf32({ texture_id: 4, width: 3, height: 2, data: { ptr: 5000, len: 6 } });
    gpu.FromWasmAllocTextureImage2D_RGBAf32({ texture_id: 5, width: 3, height: 2, data: { ptr: 5000, len: 24 } });
    gpu.FromWasmAllocTextureImage2D_Rf32({ texture_id: 6, width: 3, height: 2, data: { ptr: 5000, len: 5 } });
    gpu.on_pump_end();
    await settle();
    const [single, rgba] = device.writes.filter(w => w.texture).slice(1);
    assert.deepEqual([single.texture.desc.format, single.layout], ["r32float", { offset: 5000, bytesPerRow: 12, rowsPerImage: 2 }]);
    assert.deepEqual([rgba.texture.desc.format, rgba.layout], ["rgba32float", { offset: 5000, bytesPerRow: 48, rowsPerImage: 2 }]);
    assert.equal(gpu.textures[6], undefined, "a source shorter than the image");
    for (const texture of [4, 5]) {
      canvas_frame(gpu, [quad_draw({ shader_id: 1, textures: [texture] })]);
      assert.equal(pass_ops(last_pass(device), "drawIndexed").length, 1);
      canvas_frame(gpu, [quad_draw({ textures: [texture] })]);
      assert.equal(pass_ops(last_pass(device), "drawIndexed").length, filterable ? 1 : 0);
    }
  }
});

test("WebGPU texture passes clear or load, never sample their own targets, and read back as RGBA", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  const target_pass = (draws) => {
    gpu.on_pump_begin();
    gpu.FromWasmUploadUniformStream({ data: { ptr: 8192, len: 1024 } });
    gpu.FromWasmBeginRenderTexture({
      pass_id: 1, width: 16, height: 8, color_scratch: false,
      color_targets: [{ texture_id: 7, init_only: true, clear_color: { r: 1, g: 0, b: 0, a: 1 }, format: 0 }],
      depth_target: { attached: true, texture_id: 8, init_only: false, clear_depth: 1 },
    });
    for (const draw of draws) {
      if (typeof draw === "function") draw();
      else gpu.FromWasmDrawCall(draw);
    }
    gpu.on_pump_end();
    return last_pass(device);
  };
  const first = target_pass([quad_draw()]);
  assert.deepEqual([first.loads, first.depth_load], [["clear"], "clear"]);
  assert.deepEqual(first.desc.colorAttachments[0].clearValue, { r: 1, g: 0, b: 0, a: 1 });
  assert.equal(pass_ops(first, "drawIndexed").length, 1);
  const second = target_pass([quad_draw({ textures: [7] })]);
  assert.deepEqual([second.loads, second.depth_load], [["load"], "clear"], "init_only keeps the target, the depth clears");
  assert.equal(pass_ops(second, "drawIndexed").length, 0, "a pass never samples its own target");

  // A capture inside the batch copies after the pass and answers with RGBA rows from the top.
  const frames = [];
  gpu_window.requestAnimationFrame = (callback) => {
    frames.push(callback);
    return frames.length;
  };
  try {
    target_pass([() => gpu.FromWasmRequestRenderTextureCapture({ texture_id: 7, ticket_lo: 5, ticket_hi: 0, width: 16, height: 8 })]);
    const encoder = device.encoders[device.encoders.length - 1];
    assert.equal(encoder.copies.length, 1);
    const [, destination, size] = encoder.copies[0];
    assert.deepEqual([destination.bytesPerRow, size], [256, { width: 16, height: 8 }]);
    new Uint8Array(destination.buffer.range = new ArrayBuffer(256 * 8)).set([10, 20, 30, 40]);
    destination.buffer.getMappedRange = () => destination.buffer.range;
    await settle();
    frames.shift()(16);
    const [, reply] = page.sent.filter(([name]) => name === "ToWasmRenderTextureCapture").pop();
    assert.deepEqual([reply.ticket_lo, reply.complete, reply.width, reply.height, reply.error], [5, true, 16, 8, ""]);
    assert.deepEqual(Array.from(reply.data.slice(0, 4)), [30, 20, 10, 40]);
    assert.equal(reply.data.length, 16 * 8 * 4);
  } finally {
    gpu_window.requestAnimationFrame = () => 1;
  }
});

test("a lost WebGPU device is replaced and the app rebuilds on the new one", async () => {
  // The page's own teardown (destroyed without a loss asked for) is no loss.
  const unloading = await start_webgpu();
  unloading.device.destroy();
  await settle();
  assert.deepEqual([unloading.gpu.context_lost, unloading.mock.devices.length, unloading.page.sent.length], [false, 1, 0]);

  const { gpu, page, mock } = await start_webgpu();
  await upload_quad(gpu, page);
  assert.equal(gpu.simulate_device_loss(), true);
  await settle();
  for (let i = 0; i < 10 && !page.sent.some(([name]) => name === "ToWasmGpuReset"); i++) await settle();
  assert.deepEqual(page.sent.filter(([name]) => name === "ToWasmGpuReset"), [["ToWasmGpuReset", {}]]);
  assert.equal(page.forgotten, 1);
  assert.equal(mock.devices.length, 2);
  assert.equal(gpu.device, mock.devices[1]);
  assert.equal(gpu.context_lost, false);
  assert.equal(page.configured[1].device, mock.devices[1], "the canvas draws with the new device");
  assert.deepEqual([gpu.shaders.length, gpu.textures.length, gpu.instance_slabs.size], [0, 0, 0], "nothing of the old device is kept");
  assert.equal(gpu.ledger_stats().webgpu.device_losses, 1);
  assert.equal(gpu.ledger_stats().webgpu.restores, 1);

  // The app uploads again and draws.
  await upload_quad(gpu, page);
  canvas_frame(gpu, [quad_draw()]);
  assert.deepEqual(pass_ops(last_pass(mock.devices[1]), "drawIndexed"), [[3, 2, 0, 0, 5]]);
});

// The page's sessionStorage for `run`: a Map-backed store, or "throws" (a sandboxed frame:
// reading the property throws) or "full" (setItem throws, as at a full quota).
async function with_session(kind, run) {
  const items = new Map();
  const store = {
    getItem: (key) => items.has(key) ? items.get(key) : null,
    setItem(key, value) {
      if (kind === "full") throw new Error("QuotaExceededError");
      items.set(key, String(value));
    },
  };
  if (kind === "throws") {
    Object.defineProperty(web_window, "sessionStorage", { configurable: true, get() { throw new Error("SecurityError"); } });
  } else {
    Object.defineProperty(web_window, "sessionStorage", { configurable: true, value: store });
  }
  try {
    await run(items);
  } finally {
    delete web_window.sessionStorage;
  }
}

// A WebGPU page that falls back as web.js does (webgpu_rejected_wgsl), its reloads counted.
async function start_fallback_page(choice) {
  const started = await start_webgpu({}, {}, choice);
  const page = started.page;
  page.gpu_choice = choice;
  page.reloads = 0;
  page.webgpu_rejected_wgsl = web.WasmWebBrowser.prototype.webgpu_rejected_wgsl;
  page.reload_page = () => { page.reloads += 1; };
  return started;
}

const settle_all = async () => {
  for (let i = 0; i < 4; i++) await settle();
};

test("a default WebGPU page whose WGSL the browser rejects before its first frame reloads on WebGL2, once a tab session", async () => {
  await with_session("store", async (items) => {
    const { gpu, page, device } = await start_fallback_page({ backend: "webgpu", reason: "default" });
    device.reject_wgsl = "unresolved call target 'quantizeToF16'";
    gpu.compile_webgpu_shader(quad_shader());
    await settle_all();
    assert.equal(page.reloads, 1);
    assert.equal(items.get(web.MAKEPAD_WEBGPU_FALLBACK_KEY), "shader quad 1:5 unresolved call target 'quantizeToF16'");
    assert.equal(gpu.shaders[0].failed, true);
    // Another module rejected before the reload lands reloads nothing more.
    gpu.compile_webgpu_shader(quad_shader({ shader_id: 1, name: "text" }));
    await settle_all();
    assert.equal(page.reloads, 1);

    // The reloaded page draws with WebGL2 and never asks the WebGPU driver; asked for by name,
    // it still gets WebGPU.
    let asked = 0;
    const factory = async () => { asked += 1; return { backend: "webgpu" }; };
    await with_page_state({ factory }, async () => {
      const next = gpu_page();
      assert.equal((await next.init_gpu()).backend, "webgl2");
      assert.deepEqual(next.gpu_choice, { backend: "webgl2", reason: "session" });
      assert.equal(next.gpu_fallback, undefined);
    });
    assert.equal(asked, 0);
    await with_page_state({ search: "?backend=webgpu", factory }, async () => {
      assert.equal((await gpu_page().init_gpu()).backend, "webgpu");
    });
    assert.equal(asked, 1);

    // A default page of the same session that is rejected again does not reload: never a loop.
    const again = await start_fallback_page({ backend: "webgpu", reason: "default" });
    again.device.reject_wgsl = "still rejected";
    again.gpu.compile_webgpu_shader(quad_shader());
    await settle_all();
    assert.equal(again.page.reloads, 0);
    assert.equal(items.size, 1);
  });
});

test("WebGPU asked for by name, or a shader rejected after a frame drew, never leaves WebGPU", async () => {
  await with_session("store", async (items) => {
    for (const reason of ["url", "page"]) {
      const { gpu, page, device } = await start_fallback_page({ backend: "webgpu", reason });
      device.reject_wgsl = "unsupported extension";
      gpu.compile_webgpu_shader(quad_shader());
      await settle_all();
      assert.equal(gpu.shaders[0].failed, true, reason);
      assert.equal(page.reloads, 0, reason);
    }
    // A default page that drew a frame: a later rejection is that shader's failure alone.
    const { gpu, page, device } = await start_fallback_page({ backend: "webgpu", reason: "default" });
    await upload_quad(gpu, page);
    canvas_frame(gpu, [quad_draw()]);
    assert.equal(gpu.drew_frame, true);
    device.reject_wgsl = "unsupported extension";
    gpu.compile_webgpu_shader(quad_shader({ shader_id: 1, name: "late" }));
    await settle_all();
    assert.equal(gpu.shaders[1].failed, true);
    assert.equal(page.reloads, 0);
    // A failure that is no WGSL rejection (an f16 module on a device without shader-f16) does
    // not leave WebGPU either, even before a frame drew.
    const fresh = await start_fallback_page({ backend: "webgpu", reason: "default" });
    fresh.gpu.features = new Set();
    fresh.gpu.compile_webgpu_shader(quad_shader({ uses_f16: true }));
    await settle_all();
    assert.equal(fresh.gpu.shaders[0].failed, true);
    assert.equal(fresh.page.reloads, 0);
    assert.equal(items.size, 0);
  });
});

test("a page without a usable sessionStorage never reloads for WGSL; its realm alone keeps the fallback", async () => {
  const restarted = async (kind, backend, reason) => {
    await with_page_state({ factory: async () => ({ backend: "webgpu" }) }, async () => {
      const next = gpu_page();
      assert.equal((await next.init_gpu()).backend, backend, kind);
      assert.deepEqual(next.gpu_choice, { backend, reason }, kind);
    });
  };
  for (const kind of ["throws", "full"]) {
    await with_session(kind, async () => {
      try {
        assert.equal(web.makepad_webgpu_fell_back(web.makepad_session_storage()), false, kind);
        const { gpu, page, device } = await start_fallback_page({ backend: "webgpu", reason: "default" });
        device.reject_wgsl = "unsupported extension";
        gpu.compile_webgpu_shader(quad_shader());
        await settle_all();
        assert.equal(gpu.shaders[0].failed, true, kind);
        assert.equal(page.reloads, 0, kind);
        // An app started again in the same frame draws with WebGL2; a reload (a new realm) would not.
        assert.equal(web_window.makepad_webgpu_fallback, "shader quad 1:5 unsupported extension", kind);
        await restarted(kind, "webgl2", "session");
        delete web_window.makepad_webgpu_fallback;
        await restarted(kind, "webgpu", "default");
      } finally {
        delete web_window.makepad_webgpu_fallback;
      }
    });
  }
  // A store whose reads throw counts as none.
  const broken = { getItem() { throw new Error("SecurityError"); }, setItem() {} };
  assert.equal(web.makepad_webgpu_fell_back(broken), false);
  assert.equal(web.makepad_webgpu_record_fallback(broken, "x"), false);
  assert.equal(web_window.makepad_webgpu_fallback, "x", "kept in the realm alone");
  assert.equal(web.makepad_webgpu_record_fallback(null, "y"), false, "once");
  delete web_window.makepad_webgpu_fallback;
  assert.equal(web.makepad_webgpu_record_fallback(null, "z"), false);
  assert.equal(web_window.makepad_webgpu_fallback, "z");
  delete web_window.makepad_webgpu_fallback;
});

test("a host's onWebGpuFallback takes a rejected WGSL in place of a reload, once", async () => {
  for (const kind of ["store", "throws"]) {
    await with_session(kind, async (items) => {
      try {
        const { gpu, page, device } = await start_fallback_page({ backend: "webgpu", reason: "default" });
        const asked = [];
        page.on_webgpu_fallback = (fallback) => asked.push(fallback);
        device.reject_wgsl = "unsupported extension";
        gpu.compile_webgpu_shader(quad_shader());
        await settle_all();
        gpu.compile_webgpu_shader(quad_shader({ shader_id: 1, name: "text" }));
        await settle_all();
        assert.equal(page.reloads, 0, kind);
        assert.deepEqual(asked, [{ reason: "shader quad 1:5 unsupported extension", kept: kind === "store" }], kind);
        assert.equal(items.size, kind === "store" ? 1 : 0, kind);
        // The host's restart, in this frame, draws with WebGL2.
        await with_page_state({ factory: async () => ({ backend: "webgpu" }) }, async () => {
          assert.equal((await gpu_page().init_gpu()).backend, "webgl2", kind);
        });
      } finally {
        delete web_window.makepad_webgpu_fallback;
      }
    });
  }
});

test("a hidden page restores its lost WebGPU device once it is in front again", async () => {
  const { gpu, page, mock } = await start_webgpu();
  page.lifecycle_is_visible = false;
  assert.equal(gpu.simulate_device_loss(), true);
  for (let i = 0; i < 10; i++) await settle();
  assert.deepEqual([gpu.context_lost, mock.devices.length], [true, 1], "no device is asked for while hidden");
  assert.equal(page.sent.some(([name]) => name === "ToWasmGpuReset"), false);
  // Back in front, the restore has its attempts.
  page.lifecycle_is_visible = true;
  gpu.on_page_visible();
  for (let i = 0; i < 10 && gpu.context_lost; i++) await settle();
  assert.deepEqual([gpu.context_lost, mock.devices.length], [false, 2]);
  assert.equal(gpu.device, mock.devices[1]);
  assert.deepEqual(page.sent.filter(([name]) => name === "ToWasmGpuReset"), [["ToWasmGpuReset", {}]]);
  // A device that is not lost asks for nothing.
  gpu.on_page_visible();
  await settle();
  assert.equal(mock.devices.length, 2);
});

test("a WebGL page hands every GPU command to its WebGPU driver", () => {
  const source = read_text(new URL("./web_gl.js", import.meta.url));
  const names = (list) => [...source.slice(source.indexOf(`const ${list} = [`)).split("];")[0].matchAll(/"(FromWasm\w+)"/g)]
    .map(match => match[1]);
  const webgpu_only = names("MAKEPAD_WEBGPU_ONLY_COMMANDS");
  assert.deepEqual(webgpu_only, ["FromWasmAllocTextureVolume"]);
  const commands = [...names("MAKEPAD_WEBGL_COMMANDS"), ...names("MAKEPAD_GPU_DRIVER_COMMANDS"), ...webgpu_only];
  assert.ok(commands.length >= 25, commands.join());
  const routed = [];
  const gpu = { backend: "webgpu" };
  for (const name of commands) {
    assert.equal(typeof webgpu.WebGpuDriver.prototype[name], "function", name);
    gpu[name] = (args) => routed.push(args.name);
  }
  // A lost WebGL context is never asked: the commands go to the driver.
  const page = Object.assign(Object.create(web_gl.WasmWebGL.prototype), { gpu, webgl_context_lost: true });
  for (const name of commands) page[name]({ name });
  assert.deepEqual(routed, commands);
  // A WebGL2 page reports no volume textures: their uploads do nothing.
  const webgl_page = Object.assign(Object.create(web_gl.WasmWebGL.prototype), { gpu: { backend: "webgl2" } });
  for (const name of webgpu_only) assert.equal(webgl_page[name]({ name }), undefined);
});

// A texture pass of `targets` colour formats (WColorTarget codes) and its draws.
function texture_pass(gpu, formats, draws, pass_id = 1) {
  gpu.FromWasmBeginRenderTexture({
    pass_id, width: 16, height: 8, color_scratch: false,
    color_targets: formats.map((format, i) => ({ texture_id: 7 + i, init_only: false, clear_color: { r: 0, g: 0, b: 0, a: 1 }, format })),
    depth_target: { attached: false },
  });
  for (const draw of draws) gpu.FromWasmDrawCall(draw);
}

test("WebGPU mixes three-output and single-output draws in one HDR pass", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  const opaque = quad_draw({ shader_id: 1, vao_id: 1, alpha_blend: false });
  gpu.on_pump_begin();
  texture_pass(gpu, [3, 0, 3], []);
  gpu.compile_webgpu_shader(quad_shader({ shader_id: 1, outputs: 0b111 }));
  gpu.FromWasmDrawCall(opaque);
  gpu.FromWasmDrawCall(opaque);
  gpu.FromWasmDrawCall({ ...opaque, cull_mode: 1 });
  gpu.on_pump_end();
  await settle();
  assert.equal(device.async_pipelines.length, 3, "the canvas shader and both distinct MRT variants");
  assert.equal(device.async_pipelines[2].desc.primitive.cullMode, "back");
  gpu.on_pump_begin();
  gpu.FromWasmAllocVao({
    vao_id: 1, shader_id: 1, geom_ib_id: 0, geom_vb_id: 0, slab_slot: 0, backing_generation: 1,
    region: { index: 0, gen: 1 }, byte_off: 64, byte_len: 64, instance_byte_offset: 64,
  });
  gpu.FromWasmUploadUniformStream({ data: { ptr: 8192, len: 1024 } });
  texture_pass(gpu, [3, 0, 3], [opaque, quad_draw()]);
  gpu.on_pump_end();
  const pass = last_pass(device);
  assert.equal(pass_ops(pass, "drawIndexed").length, 2);
  assert.equal(pass_ops(pass, "setPipeline")[0][0], device.async_pipelines[1], "the first draw warmed the MRT pipeline");
  assert.deepEqual(pass_ops(pass, "setPipeline").map(([p]) => p.desc.fragment.targets), [
    [{ format: "rgba16float" }, { format: "bgra8unorm" }, { format: "rgba16float" }],
    [{ format: "rgba16float", blend: webgpu.makepad_webgpu_blend(true, false, false) },
      { format: "bgra8unorm", writeMask: 0 }, { format: "rgba16float", writeMask: 0 }],
  ]);
});

test("WebGPU times each frame's passes with timestamp queries and never waits for them", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  assert.equal(gpu.timer_begin(), null, "off until the app asks for GPU times");
  page.gpu_timer_on = true;
  const timed_frame = () => {
    const frame = gpu.timer_begin();
    gpu.on_pump_begin();
    gpu.FromWasmUploadUniformStream({ data: { ptr: 8192, len: 1024 } });
    texture_pass(gpu, [3], [quad_draw(), quad_draw()], 4);
    gpu.FromWasmBeginRenderCanvas({ clear_color: { r: 0, g: 0, b: 0, a: 1 }, clear_depth: 1 });
    gpu.FromWasmDrawCall(quad_draw());
    gpu.on_pump_end();
    gpu.timer_end(frame);
    return frame;
  };
  const frame = timed_frame();
  const encoder = device.encoders[device.encoders.length - 1];
  const query_set = device.query_sets[0];
  assert.deepEqual([query_set.desc.type, query_set.desc.count], ["timestamp", 64]);
  assert.deepEqual(encoder.passes.map(p => p.desc.timestampWrites), [
    { querySet: query_set, beginningOfPassWriteIndex: 0, endOfPassWriteIndex: 1 },
    { querySet: query_set, beginningOfPassWriteIndex: 2, endOfPassWriteIndex: 3 },
  ]);
  assert.deepEqual(encoder.resolves.map(r => r.slice(1, 3)), [[0, 4]], "resolved in the frame's own encoder");
  assert.deepEqual(encoder.buffer_copies.map(c => [c[2], c[4]]), [[frame.readback.buffer, 32]]);
  frame.readback.buffer.getMappedRange = () => BigUint64Array.of(1000000n, 1500000n, 2000000n, 3000000n).buffer;
  await settle();
  const stats = gpu.ledger_stats().webgpu;
  assert.deepEqual([stats.timed_frames, stats.last_frame_gpu_ms, stats.last_frame_gpu_busy_ms], [1, 2, 1.5]);
  assert.deepEqual(stats.last_frame_passes, [
    { pass_id: 4, kind: "texture", width: 16, height: 8, draws: 2, gpu_ms: 0.5, frame_ms: 0.5 },
    { pass_id: null, kind: "canvas", width: 64, height: 32, draws: 1, gpu_ms: 1, frame_ms: 1.5 },
  ]);
  gpu.timer_poll(true);
  assert.deepEqual(page.sent.filter(([name]) => name === "ToWasmGpuFrameTimes").pop(), ["ToWasmGpuFrameTimes", { starts: [0], times: [2] }]);

  // Four readbacks in flight: a fifth frame goes untimed instead of waiting.
  const frames = [timed_frame(), timed_frame(), timed_frame(), timed_frame()];
  assert.equal(new Set(frames.map(f => f.readback)).size, 4);
  const untimed = timed_frame();
  assert.equal(untimed, null);
  assert.equal(last_pass(device).desc.timestampWrites, undefined);
  for (const f of frames) f.readback.buffer.getMappedRange = () => BigUint64Array.of(0n, 0n, 0n, 0n).buffer;
  await settle();
  assert.ok(gpu.timer_begin(), "the readbacks are free again");

  // A pass opened again sums its segments; zero stamps (not written) are skipped.
  const info = { pass_id: 1, kind: "texture", width: 2, height: 2, draws: 3 };
  const times = webgpu.makepad_webgpu_frame_times([{ info, at: 0 }, { info, at: 2 }, { info, at: 4 }], BigUint64Array.of(1000000n, 2000000n, 3000000n, 5000000n, 0n, 0n));
  assert.deepEqual([times.ms, times.busy_ms, times.passes], [4, 3, [{ ...info, gpu_ms: 3, frame_ms: 4 }]]);
  assert.equal(webgpu.makepad_webgpu_frame_times([], new BigUint64Array(0)), null);
  // Overlapping passes (a tiled GPU): the spans add up past the frame, the frame shares do not.
  const a = { pass_id: 1, kind: "texture", width: 4, height: 4, draws: 1 };
  const b = { pass_id: 2, kind: "texture", width: 2, height: 2, draws: 1 };
  const c = { pass_id: null, kind: "canvas", width: 4, height: 4, draws: 1 };
  const overlapped = webgpu.makepad_webgpu_frame_times([{ info: a, at: 0 }, { info: b, at: 2 }, { info: c, at: 4 }],
    BigUint64Array.of(1000000n, 3000000n, 1500000n, 2500000n, 1200000n, 4000000n));
  assert.deepEqual([overlapped.ms, overlapped.busy_ms], [3, 5.8]);
  assert.deepEqual(overlapped.passes.map(p => [p.gpu_ms, p.frame_ms]), [[2, 2], [1, 0], [2.8, 1]]);
});

test("WebGPU uploads CPU mip chains, BC7 blocks and volume regions as they are", async () => {
  const { gpu, device } = await start_webgpu();
  const texture_writes = () => device.writes.filter(w => w.texture);
  gpu.on_pump_begin();
  // A 4x4 image with its 2x2 and 1x1 levels (16 + 4 + 1 words): no GPU mips.
  gpu.FromWasmAllocTextureImage2D_BGRAu8_32({ texture_id: 1, width: 4, height: 4, generate_mipmaps: true, mip_levels: 3, data: { ptr: 4096, len: 21 } });
  const levels = texture_writes();
  assert.deepEqual(levels.map(w => [w.mip, w.layout.offset, w.layout.bytesPerRow, w.size.width]), [[0, 4096, 16, 4], [1, 4160, 8, 2], [2, 4176, 4, 1]]);
  assert.equal(levels[0].texture.desc.mipLevelCount, 3);
  assert.equal(levels[0].texture.desc.usage & 0x10, 0, "levels written, not drawn");
  assert.equal(gpu.pending_mipmaps.size, 0);

  // BC7 8x8 and its levels: 4, 1, 1, 1 blocks; the 2x2 and 1x1 levels copy their whole block.
  assert.equal(webgpu.makepad_webgpu_block_bytes(8, 8), 64);
  gpu.FromWasmAllocTextureCompressed2D({ texture_id: 2, width: 8, height: 8, format: 0, mip_levels: 4, data: { ptr: 8192, len: 112 } });
  const bc7 = texture_writes().slice(3);
  assert.deepEqual([bc7[0].texture.desc.format, bc7[0].texture.desc.mipLevelCount], ["bc7-rgba-unorm", 4]);
  assert.deepEqual(bc7.map(w => [w.mip, w.layout.offset, w.layout.bytesPerRow, w.layout.rowsPerImage, w.size.width, w.size.height]),
    [[0, 8192, 32, 2, 8, 8], [1, 8256, 16, 1, 4, 4], [2, 8272, 16, 1, 4, 4], [3, 8288, 16, 1, 4, 4]]);
  // ASTC (this device has no texture-compression-astc), partial level-0 blocks and a short
  // source make nothing.
  const textures = device.textures.length;
  gpu.FromWasmAllocTextureCompressed2D({ texture_id: 3, width: 8, height: 8, format: 2, mip_levels: 1, data: { ptr: 8192, len: 64 } });
  gpu.FromWasmAllocTextureCompressed2D({ texture_id: 3, width: 6, height: 6, format: 0, mip_levels: 1, data: { ptr: 8192, len: 64 } });
  gpu.FromWasmAllocTextureCompressed2D({ texture_id: 3, width: 8, height: 8, format: 0, mip_levels: 2, data: { ptr: 8192, len: 64 } });
  assert.equal(device.textures.length, textures);
  // A 2-layer BC5 array of one level each.
  gpu.FromWasmAllocTextureCompressedArray({ texture_id: 4, width: 4, height: 4, layers: 2, format: 1, mip_levels: 1, data: { ptr: 8192, len: 32 } });
  const bc5 = texture_writes().slice(-2);
  assert.deepEqual(bc5.map(w => [w.texture.desc.format, w.origin.z, w.layout.offset]), [["bc5-rg-unorm", 0, 8192], ["bc5-rg-unorm", 1, 8208]]);
  assert.equal(gpu.textures[4].view.view.dimension, "2d-array");

  // A 4x4x4 R8 volume: made whole, then a 2x1x1 region at (1, 2, 3) of the same image.
  const volume = { texture_id: 5, width: 4, height: 4, depth: 4, format: 0, data: { ptr: 12288, len: 64 } };
  gpu.FromWasmAllocTextureVolume({ ...volume, x: 0, y: 0, z: 0, region_width: 4, region_height: 4, region_depth: 4 });
  gpu.FromWasmAllocTextureVolume({ ...volume, x: 1, y: 2, z: 3, region_width: 2, region_height: 1, region_depth: 1 });
  const [whole, region] = texture_writes().slice(-2);
  assert.equal(whole.texture, region.texture);
  assert.deepEqual([whole.texture.desc.dimension, whole.texture.desc.format, whole.texture.desc.size], ["3d", "r8unorm", { width: 4, height: 4, depthOrArrayLayers: 4 }]);
  assert.deepEqual([whole.size, region.origin, region.layout, region.size], [
    { width: 4, height: 4, depthOrArrayLayers: 4 },
    { x: 1, y: 2, z: 3 },
    { offset: 12288 + ((3 * 4 + 2) * 4 + 1), bytesPerRow: 4, rowsPerImage: 4 },
    { width: 2, height: 1, depthOrArrayLayers: 1 },
  ]);
  assert.equal(gpu.textures[5].view.view.dimension, "3d");
  gpu.FromWasmAllocTextureVolume({ ...volume, x: 3, y: 0, z: 0, region_width: 2, region_height: 1, region_depth: 1 });
  assert.equal(texture_writes().length, 11, "a region outside the volume goes nowhere");
  gpu.on_pump_end();
  assert.equal(gpu.gpu_info.max_texture_3d_size, 2048);
});

test("WebGPU video frames copy into an rgba8unorm texture and every page frame is closed", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  const video = { kind: "video" };
  const submits = device.submits;
  canvas_frame(gpu, [quad_draw(), () => assert.equal(gpu.upload_external_image(9, video, 8, 4), true), quad_draw()]);
  const [copy] = device.external_copies;
  assert.deepEqual([copy.source.source, copy.size, copy.after], [video, { width: 8, height: 4 }, submits + 1], "after the draws before it");
  const texture = copy.destination.texture;
  assert.equal(texture.desc.format, "rgba8unorm");
  assert.equal(texture.desc.usage & 0x16, 0x16, "sampled, copied to and a render attachment");
  assert.equal(gpu.upload_external_image(9, video, 8, 4), true);
  assert.equal(device.external_copies[1].destination.texture, texture, "the next frame of that size goes into it");
  assert.equal(gpu.upload_external_image(9, video, 20000, 4), false, "over the device limit");
  assert.equal(gpu.upload_external_image(9, { fail: true }, 8, 4), false);
  assert.equal(gpu.ledger_stats().webgpu.external_copies, 2);

  // The page's own pictures: shown or not, each is closed and acknowledged once.
  const acks = [];
  let closed = 0;
  const host = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gpu,
    host_bridge: { send_frame_ack: (slot, seq) => acks.push([slot, seq]) },
  });
  host.set_external_video_frame(0, { frame: { close: () => closed++ }, seq: 7, width: 8, height: 4 });
  host.FromWasmBindExternalVideoFrame({ slot: 0, texture_id: 10 });
  host.set_external_video_frame(1, { frame: { close: () => closed++, fail: true }, seq: 8, width: 8, height: 4 });
  host.FromWasmBindExternalVideoFrame({ slot: 1, texture_id: 10 });
  assert.deepEqual([closed, acks], [2, [[0, 7], [1, 8]]]);
  assert.equal(device.external_copies.length, 3);
  assert.equal(device.external_copies[2].destination.texture, gpu.textures[10].texture);

  // A playing <video> goes up each animation frame and the app hears its position.
  const updates = [];
  let frames_asked = 0;
  Object.assign(host, {
    video_players: { a: { playing: true, texture_id: 11, video_id_lo: 1, video_id_hi: 0, video: { readyState: 4, videoWidth: 8, videoHeight: 4, currentTime: 1.5 } } },
    to_wasm: { ToWasmVideoTextureUpdated: (args) => updates.push(args) },
    do_wasm_pump() {},
    ensure_video_animation_frame: () => frames_asked++,
  });
  host.update_video_textures();
  assert.equal(device.external_copies[3].destination.texture, gpu.textures[11].texture);
  assert.deepEqual([updates[0].current_position_lo, frames_asked], [1500, 1]);
});

test("WebGPU sets pass state once and finds bind groups by what they bind", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  gpu.FromWasmAllocTextureImage2D_BGRAu8_32({ texture_id: 4, width: 2, height: 2, generate_mipmaps: false, mip_levels: 1, data: { ptr: 4096, len: 4 } });
  const scissor = [0, 0, 8, 8];
  canvas_frame(gpu, [quad_draw(), quad_draw(), quad_draw({ scissor }), quad_draw({ scissor }), quad_draw({ draw_call_uniforms: { off: 512, len: 16 } })]);
  const zero = gpu.uniform_stream.zero_off;
  let pass = last_pass(device);
  assert.deepEqual(pass_ops(pass, "setBindGroup").filter(op => op[0] === 0).map(op => op[2]), [[0, zero, 768, zero, zero], [0, zero, 512, zero, zero]]);
  assert.deepEqual(pass_ops(pass, "setScissorRect"), [scissor, [0, 0, 64, 32]]);
  assert.equal(pass_ops(pass, "drawIndexed").length, 5);

  // Texture 4's group is made once; texture 3's is found again.
  const made = device.bind_groups.length;
  canvas_frame(gpu, [quad_draw({ textures: [4] }), quad_draw(), quad_draw({ textures: [4] })]);
  assert.equal(device.bind_groups.length, made + 1);
  pass = last_pass(device);
  assert.equal(pass_ops(pass, "setBindGroup").filter(op => op[0] === 2).length, 3);
  canvas_frame(gpu, [quad_draw({ textures: [4] }), quad_draw(), quad_draw({ textures: [4] })]);
  assert.deepEqual(gpu.ledger_stats().webgpu.last_frame, { submits: 1, draws: 3, create_bind_group: 0, create_pipeline: 0 });
});

test("an unbound WebGPU depth texture reads as the far plane", async () => {
  const { gpu, device } = await start_webgpu();
  const submits = device.submits;
  const depth = gpu.fallback_texture("2d", true);
  const clear = device.encoders[device.encoders.length - 1].passes[0].desc.depthStencilAttachment;
  assert.deepEqual([clear.depthClearValue, clear.depthLoadOp, clear.depthStoreOp], [1, "clear", "store"]);
  assert.equal(device.submits, submits + 1, "cleared ahead of the frame that samples it");
  assert.equal(gpu.fallback_texture("2d", true), depth);
  const encoders = device.encoders.length;
  gpu.fallback_texture("2d", false);
  assert.equal(device.encoders.length, encoders, "a colour fallback stays zero");
});

test("a WebGPU page names its GPU as WebGL2 does where the adapter does not", async () => {
  const { gpu, page } = await start_webgpu();
  assert.deepEqual([gpu.gpu_info.vendor, gpu.gpu_info.renderer, gpu.gpu_info.unmasked_gpu], ["test vendor", "test arch", false]);
  const webgl2_name = { vendor: "Google Inc. (Apple)", renderer: "ANGLE (Apple, ANGLE Metal Renderer: Apple M2)", unmasked_gpu: true };
  gpu.identify(webgl2_name);
  assert.equal(page.gpu_info, gpu.gpu_info);
  assert.deepEqual([gpu.gpu_info.vendor, gpu.gpu_info.renderer, gpu.gpu_info.unmasked_gpu, gpu.gpu_info.backend], [...Object.values(webgl2_name), "webgpu"]);
  gpu.identify({ vendor: "Google Inc.", renderer: "WebKit WebGL", unmasked_gpu: false });
  assert.deepEqual([gpu.gpu_info.vendor, gpu.gpu_info.renderer], ["test vendor", "test arch"], "a masked name changes nothing");
});

test("WebGPU reads back float targets as their own texels, rows padded to 256 bytes", async () => {
  const { gpu, page, device } = await start_webgpu();
  await upload_quad(gpu, page);
  const frames = [];
  gpu_window.requestAnimationFrame = (callback) => frames.push(callback);
  try {
    gpu.on_pump_begin();
    gpu.FromWasmUploadUniformStream({ data: { ptr: 8192, len: 1024 } });
    texture_pass(gpu, [3], [quad_draw()]);
    gpu.FromWasmRequestRenderTextureCapture({ texture_id: 7, ticket_lo: 2, ticket_hi: 0, width: 16, height: 8 });
    gpu.on_pump_end();
    const [, destination] = device.encoders[device.encoders.length - 1].copies[0];
    assert.equal(destination.bytesPerRow, 256, "16 rgba16float texels: 128 bytes a row, padded");
    new Uint8Array(destination.buffer.range = new ArrayBuffer(256 * 8)).set([1, 2, 3, 4, 5, 6, 7, 8]);
    destination.buffer.getMappedRange = () => destination.buffer.range;
    await settle();
    frames.shift()(16);
    const [, reply] = page.sent.filter(([name]) => name === "ToWasmRenderTextureCapture").pop();
    assert.deepEqual([reply.error, reply.data.length], ["", 16 * 8 * 8]);
    assert.deepEqual(Array.from(reply.data.slice(0, 8)), [1, 2, 3, 4, 5, 6, 7, 8]);
  } finally {
    gpu_window.requestAnimationFrame = () => 1;
  }
});
