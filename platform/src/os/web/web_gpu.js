import {
  WasmWebBrowser,
  MAKEPAD_GPU_HUNG_FRAME_MS,
  MAKEPAD_GPU_MAX_FRAMES_IN_FLIGHT,
  makepad_compute_webgl_size,
  makepad_create_gpu_ledger,
  makepad_create_gpu_watchdog,
  makepad_gpu_ledger_frame,
  makepad_gpu_ledger_free,
  makepad_gpu_ledger_set,
  makepad_gpu_ledger_stats,
  makepad_gpu_watchdog_complete,
  makepad_page_console,
} from "./web.js";

// The WebGPU driver (web.js `this.gpu`, the driver contract there). web_gl.js hands it the
// page's GPU commands when the page draws with WebGPU; it records each Wasm batch into one
// command encoder and submits it when the batch ends. Uploads (queue writes) land before the
// encoder's commands run, so one that comes while the encoder is open submits it first
// (ensure_no_open_encoder); a repaint uploads ahead of its passes, so a frame is one submit.
//
// The bindings follow the WGSL draw shaders (shader_ir_wgsl.rs, FromWasmCompileWebGpuShader):
// @group(0) the five standard uniform blocks (draw_pass, draw_list, draw_call, user, live) at
// dynamic offsets into the frame's uniform stream, @group(1) the instance slab as a read-only
// storage buffer (records at @builtin(instance_index), so a draw starts at its rows as its
// firstInstance), @group(2) the shader's own textures, samplers, uniform blocks and storage.

const MAKEPAD_WEBGPU_BUFFER_MAP_READ = 0x1;
const MAKEPAD_WEBGPU_BUFFER_COPY_SRC = 0x4;
const MAKEPAD_WEBGPU_BUFFER_COPY_DST = 0x8;
const MAKEPAD_WEBGPU_BUFFER_INDEX = 0x10;
const MAKEPAD_WEBGPU_BUFFER_VERTEX = 0x20;
const MAKEPAD_WEBGPU_BUFFER_UNIFORM = 0x40;
const MAKEPAD_WEBGPU_BUFFER_STORAGE = 0x80;
const MAKEPAD_WEBGPU_BUFFER_QUERY_RESOLVE = 0x200;
const MAKEPAD_WEBGPU_TEXTURE_COPY_SRC = 0x1;
const MAKEPAD_WEBGPU_TEXTURE_COPY_DST = 0x2;
const MAKEPAD_WEBGPU_TEXTURE_BINDING = 0x4;
const MAKEPAD_WEBGPU_RENDER_ATTACHMENT = 0x10;
// GPUShaderStage VERTEX | FRAGMENT
const MAKEPAD_WEBGPU_DRAW_STAGES = 0x3;
const MAKEPAD_WEBGPU_MAP_READ = 0x1;

export const MAKEPAD_WEBGPU_OPTIONAL_FEATURES = [
  "float32-filterable",
  "float32-blendable",
  "rg11b10ufloat-renderable",
  "depth32float-stencil8",
  "timestamp-query",
  "shader-f16",
  "texture-compression-bc",
  "texture-compression-astc",
  "texture-compression-etc2",
  "indirect-first-instance",
  "subgroups",
];

// What draws need past WebGPU's defaults (a 3D material samples 18+ textures, an MRT pass
// writes up to 128 bytes a sample), each capped by the adapter.
const MAKEPAD_WEBGPU_WANTED_LIMITS = [
  ["maxTextureDimension2D", 16384],
  ["maxTextureDimension3D", 2048],
  ["maxTextureArrayLayers", 2048],
  ["maxSampledTexturesPerShaderStage", 48],
  ["maxInterStageShaderVariables", 28],
  ["maxColorAttachmentBytesPerSample", 128],
  ["maxStorageBuffersInVertexStage", 8],
  ["maxStorageBuffersPerShaderStage", 10],
  ["maxBufferSize", 512 * 1024 * 1024],
  ["maxStorageBufferBindingSize", 512 * 1024 * 1024],
  ["maxUniformBufferBindingSize", 65536],
  ["maxDynamicUniformBuffersPerPipelineLayout", 10],
];

// Zeros behind the uniform stream: an empty range binds there, and every range's binding
// (MAKEPAD_WEBGPU_UNIFORM_BINDING bytes from its offset) stays inside the buffer.
const MAKEPAD_WEBGPU_UNIFORM_TAIL = 65536;
const MAKEPAD_WEBGPU_BIND_GROUPS_PER_SHADER = 256;
// The most memory kept between uploads for copies out of shared Wasm memory.
const MAKEPAD_WEBGPU_MAX_STAGING = 16 << 20;
const MAKEPAD_WEBGPU_RESTORE_ATTEMPTS = 3;
// How long the builder worker may leave its pipelines unanswered before the page builds them.
const MAKEPAD_WEBGPU_BUILDER_TIMEOUT_MS = 10000;
// A browser may hold a page's draws while it builds a pipeline of the same page, asynchronous or
// not (WebKit: 0.2 to 0.6 s each on a first visit). A worker has its own connection to the GPU
// process: what it builds first, the page then gets from the system's shader cache in
// milliseconds. Its own pipeline and any error of it are let go: the page's build reports them.
const MAKEPAD_WEBGPU_BUILDER = `let ready;
const start = async ({ options, desc }) => (await navigator.gpu.requestAdapter(options)).requestDevice(desc);
onmessage = async ({ data: { id, gpu, code, groups, desc } }) => {
  try {
    const device = await (ready ??= start(gpu));
    const module = device.createShaderModule({ code });
    const layout = device.createPipelineLayout({ bindGroupLayouts: groups.map((entries) => device.createBindGroupLayout({ entries })) });
    await device.createRenderPipelineAsync({ ...desc, layout, vertex: { ...desc.vertex, module }, fragment: { ...desc.fragment, module } });
  } catch (_error) {}
  postMessage(id);
};`;
// What ledger_stats() counts per animation frame.
const MAKEPAD_WEBGPU_FRAME_STATS = ["submits", "draws", "create_bind_group", "create_pipeline"];
// Timestamps one frame may write: a pass's start and end, so 32 passes (more go untimed).
const MAKEPAD_WEBGPU_FRAME_TIMESTAMPS = 64;
// Frames whose timestamps may be on their way back at once; a frame that finds every readback
// busy goes untimed rather than wait.
const MAKEPAD_WEBGPU_TIMER_READBACKS = 4;
// The colour-target codes (web_color_format_code, WColorTarget::format).
const MAKEPAD_WEBGPU_TARGET_FORMATS = ["bgra8unorm", "r32float", "rgba32float", "rgba16float", "r16float", "r8unorm", "rg16float"];
// Bytes a texel of a colour format takes (a render target's ledger size and readback rows).
const MAKEPAD_WEBGPU_TEXEL_BYTES = {
  bgra8unorm: 4, rgba8unorm: 4, r32float: 4, rgba32float: 16, rgba16float: 8, r16float: 2, r8unorm: 1, rg16float: 4,
};
// FromWasmAllocTextureCompressed* format codes (from_wasm.rs web_compressed_format_code): the
// WebGPU format and the feature that samples it. Each 4x4 block is 16 bytes.
const MAKEPAD_WEBGPU_COMPRESSED_FORMATS = [
  ["bc7-rgba-unorm", "texture-compression-bc"],
  ["bc5-rg-unorm", "texture-compression-bc"],
  ["astc-4x4-unorm", "texture-compression-astc"],
];
// FromWasmAllocTextureVolume format codes (VolumeFormat): the format and its bytes a texel.
const MAKEPAD_WEBGPU_VOLUME_FORMATS = [["r8unorm", 1], ["rgba8unorm", 4]];
const MAKEPAD_WEBGPU_TEXTURE_DIMS = ["2d", "2d-array", "3d", "cube", "cube-array"];
// Sampler address codes: repeat, clamp to edge, clamp to zero (no border colour in WebGPU),
// mirrored repeat.
const MAKEPAD_WEBGPU_ADDRESS_MODES = ["repeat", "clamp-to-edge", "clamp-to-edge", "mirror-repeat"];
const MAKEPAD_WEBGPU_VERTEX_FORMATS = ["uint32", "uint32x2", "uint32x3", "uint32x4"];
// ToWasmInstanceUploadFailed scopes (web_gl.js INSTANCE_FAILURE_*).
const MAKEPAD_WEBGPU_INSTANCE_BACKING = 0;
const MAKEPAD_WEBGPU_INSTANCE_REGION = 1;
// The resource group's entry kinds.
const MAKEPAD_WEBGPU_RESOURCE_TEXTURE = 0;
const MAKEPAD_WEBGPU_RESOURCE_SAMPLER = 1;
const MAKEPAD_WEBGPU_RESOURCE_UNIFORM = 2;
const MAKEPAD_WEBGPU_RESOURCE_STORAGE = 3;

const MAKEPAD_WEBGPU_BLEND_OVER = {
  color: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
  alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
};
const MAKEPAD_WEBGPU_BLEND_ADD = {
  color: { srcFactor: "one", dstFactor: "one", operation: "add" },
  alpha: { srcFactor: "one", dstFactor: "one", operation: "add" },
};
const MAKEPAD_WEBGPU_BLEND_MAX = {
  color: { srcFactor: "one", dstFactor: "one", operation: "max" },
  alpha: { srcFactor: "one", dstFactor: "one", operation: "max" },
};

// A fullscreen triangle sampling the level above: one mip level of a texture.
const MAKEPAD_WEBGPU_MIP_WGSL = [
  "@group(0) @binding(0) var src: texture_2d<f32>;",
  "@group(0) @binding(1) var smp: sampler;",
  "struct Out { @builtin(position) pos: vec4f, @location(0) uv: vec2f };",
  "@vertex fn vs(@builtin(vertex_index) i: u32) -> Out {",
  "  let p = vec2f(f32((i << 1u) & 2u), f32(i & 2u));",
  "  var o: Out;",
  "  o.pos = vec4f(p * 2.0 - 1.0, 0.0, 1.0);",
  "  o.uv = vec2f(p.x, 1.0 - p.y);",
  "  return o;",
  "}",
  "@fragment fn fs(v: Out) -> @location(0) vec4f { return textureSample(src, smp, v.uv); }",
].join("\n");

function makepad_webgpu_id(value) {
  return Number.isSafeInteger(value) && value >= 0;
}

function makepad_webgpu_is_u32(value) {
  return Number.isInteger(value) && value >= 0 && value <= 0xffffffff;
}

function makepad_webgpu_region_valid(region) {
  return !!region && makepad_webgpu_is_u32(region.index) && makepad_webgpu_is_u32(region.gen);
}

function makepad_webgpu_message(error) {
  return error && error.message ? String(error.message) : String(error);
}

function makepad_webgpu_report_issue(kind, data) {
  try {
    if (typeof window !== "undefined" && window && typeof window.makepad_report_browser_issue === "function") {
      window.makepad_report_browser_issue(kind, data);
    }
  } catch (_error) {
  }
}

// The device limits a page asks for: MAKEPAD_WEBGPU_WANTED_LIMITS within the adapter's, and
// the adapter's own (smallest) uniform offset alignment.
export function makepad_webgpu_required_limits(adapter_limits) {
  const limits = {};
  for (const [key, wanted] of MAKEPAD_WEBGPU_WANTED_LIMITS) {
    if (!(key in adapter_limits) || adapter_limits[key] == null) continue;
    limits[key] = Math.min(wanted, adapter_limits[key]);
  }
  const align = adapter_limits.minUniformBufferOffsetAlignment;
  if ("minUniformBufferOffsetAlignment" in adapter_limits && align != null) {
    limits.minUniformBufferOffsetAlignment = align;
  }
  return limits;
}

// The blend a draw's flags ask for (web_gl.js set_blend_mode): premultiplied source-over,
// ONE/ONE add, per-channel max; none without alpha_blend.
export function makepad_webgpu_blend(alpha_blend, blend_add, blend_max) {
  if (!alpha_blend) return undefined;
  if (blend_add) return MAKEPAD_WEBGPU_BLEND_ADD;
  if (blend_max) return MAKEPAD_WEBGPU_BLEND_MAX;
  return MAKEPAD_WEBGPU_BLEND_OVER;
}

// A draw's scissor rect ([x, y, w, h] in the pass's requested pixels, top-left origin) as the
// target's texels in `out`: scaled like a downscaled target, the edges rounded inwards and
// clamped to the target. False when nothing of it is left.
export function makepad_webgpu_scissor(rect, scale_x, scale_y, width, height, out) {
  const left = Math.max(0, Math.min(width, Math.ceil(rect[0] * scale_x)));
  const top = Math.max(0, Math.min(height, Math.ceil(rect[1] * scale_y)));
  const right = Math.max(0, Math.min(width, Math.floor((rect[0] + rect[2]) * scale_x)));
  const bottom = Math.max(0, Math.min(height, Math.floor((rect[1] + rect[3]) * scale_y)));
  if (!(right > left && bottom > top)) return false;
  out[0] = left;
  out[1] = top;
  out[2] = right - left;
  out[3] = bottom - top;
  return true;
}

export function makepad_webgpu_mip_levels(width, height) {
  return Math.floor(Math.log2(Math.max(width, height))) + 1;
}

function makepad_webgpu_same_uids(uids, key, n) {
  if (uids.length !== n) return false;
  for (let i = 0; i < n; i++) if (uids[i] !== key[i]) return false;
  return true;
}

// Bytes of one level of a block-compressed image: 16-byte 4x4 blocks, a partial block whole
// (CompressedTextureFormat::level_bytes).
export function makepad_webgpu_block_bytes(width, height) {
  return Math.ceil(Math.max(1, width) / 4) * Math.ceil(Math.max(1, height) / 4) * 16;
}

// The frame and per-pass GPU time of a frame's timestamps (`stamps`, nanoseconds; a pass wrote
// its start at `at` and its end after it). A pass opened again (after an upload inside it) has
// a segment each, summed. `ms` spans the first start to the last end; `busy_ms` sums the passes.
// Passes overlap on tiled GPUs, so a pass's `gpu_ms` (start to end) does not add up; its
// `frame_ms` is how far it moved the frame's end in submission order, and those sum to `ms`.
export function makepad_webgpu_frame_times(segments, stamps) {
  const passes = new Map();
  const timed = [];
  let first = Infinity;
  let last = -Infinity;
  let busy = 0;
  for (const { info, at } of segments) {
    const begin = Number(stamps[at]);
    const end = Number(stamps[at + 1]);
    // An unwritten or reordered pair (a pass the GPU skipped) is left out.
    if (!(begin > 0 && end >= begin)) continue;
    first = Math.min(first, begin);
    last = Math.max(last, end);
    timed.push({ info, begin, end });
  }
  if (!(last >= first)) return null;
  let reached = first;
  for (const { info, begin, end } of timed) {
    const ms = (end - begin) / 1e6;
    const frame_ms = Math.max(0, end - reached) / 1e6;
    reached = Math.max(reached, end);
    busy += ms;
    const pass = passes.get(info);
    if (pass) {
      pass.gpu_ms += ms;
      pass.frame_ms += frame_ms;
    } else {
      passes.set(info, { pass_id: info.pass_id, kind: info.kind, width: info.width, height: info.height, draws: info.draws, gpu_ms: ms, frame_ms });
    }
  }
  return { ms: (last - first) / 1e6, busy_ms: busy, passes: [...passes.values()] };
}

export class WebGpuDriver {
  // How long the adapter and device may take to start before the page draws with WebGL2 (a
  // browser whose GPU process is gone can leave requestAdapter unanswered).
  static start_timeout_ms = 5000;

  // The driver, or null when this page cannot draw with WebGPU (no secure context, no
  // navigator.gpu, no adapter, a software adapter unless the URL asked for WebGPU, no storage
  // buffers in the vertex stage, a device that would not start in time, or a canvas that would
  // not configure). Nothing touches the canvas before the device is in hand; a canvas whose
  // WebGPU context then fails is replaced, so WebGL2 draws on a fresh one.
  static async tryCreate(page, choice) {
    const gpu = typeof navigator !== "undefined" && navigator ? navigator.gpu : undefined;
    if (typeof window === "undefined" || !window || !window.isSecureContext || !gpu) return null;
    const canvas = page.canvas;
    if (!canvas || typeof canvas.getContext !== "function") return null;
    const acquired = await WebGpuDriver.acquire_device_in_time(gpu, canvas, choice);
    if (!acquired) return null;
    const context = WebGpuDriver.configure_context(gpu, canvas, acquired.device, null);
    if (!context) {
      acquired.device.destroy();
      page.replace_canvas();
      return null;
    }
    return new WebGpuDriver(page, gpu, choice, acquired, context);
  }

  // acquire_device, or null when it takes longer than start_timeout_ms; a device that comes
  // after that is let go.
  static async acquire_device_in_time(gpu, canvas, choice) {
    const timeout_ms = WebGpuDriver.start_timeout_ms;
    const late = {};
    let timer = 0;
    const acquiring = WebGpuDriver.acquire_device(gpu, canvas, choice);
    const first = await Promise.race([
      acquiring,
      new Promise((resolve) => { timer = setTimeout(() => resolve(late), timeout_ms); }),
    ]);
    clearTimeout(timer);
    if (first !== late) return first;
    makepad_page_console.warn(`makepad: WebGPU did not start within ${timeout_ms} ms`);
    acquiring.then((acquired) => {
      if (acquired) acquired.device.destroy();
    });
    return null;
  }

  static async acquire_device(gpu, canvas, choice) {
    const has_attribute = (name) => typeof canvas.hasAttribute === "function" && canvas.hasAttribute(name);
    const options = { powerPreference: has_attribute("lowpower") ? "low-power" : "high-performance" };
    let adapter = null;
    try {
      adapter = await gpu.requestAdapter(options);
    } catch (error) {
      makepad_page_console.warn("makepad: the WebGPU adapter request failed:", makepad_webgpu_message(error));
      return null;
    }
    if (!adapter) return null;
    if ((adapter.info?.isFallbackAdapter ?? adapter.isFallbackAdapter) && choice?.reason !== "url") return null;
    const limits = adapter.limits;
    const vertex_storage = "maxStorageBuffersInVertexStage" in limits
      ? limits.maxStorageBuffersInVertexStage
      : limits.maxStorageBuffersPerShaderStage;
    if (!(vertex_storage >= 1)) return null;
    const features = MAKEPAD_WEBGPU_OPTIONAL_FEATURES.filter((name) => adapter.features.has(name));
    const desc = { label: "makepad", requiredFeatures: features, requiredLimits: makepad_webgpu_required_limits(limits) };
    let device = null;
    try {
      device = await adapter.requestDevice(desc);
    } catch (error) {
      makepad_page_console.warn("makepad: the WebGPU device request failed:", makepad_webgpu_message(error));
      return null;
    }
    return device ? { adapter, device, options, desc } : null;
  }

  // The canvas drawn with `device`; a canvas that ever had a WebGPU context has no WebGL one,
  // so this comes after everything else that can fail.
  static configure_context(gpu, canvas, device, context) {
    try {
      context = context || canvas.getContext("webgpu");
      if (!context) return null;
      const opaque = typeof canvas.hasAttribute === "function" && canvas.hasAttribute("noalpha");
      context.configure({
        device,
        format: gpu.getPreferredCanvasFormat(),
        alphaMode: opaque ? "opaque" : "premultiplied",
      });
      return context;
    } catch (error) {
      makepad_page_console.warn("makepad: the WebGPU canvas would not configure:", makepad_webgpu_message(error));
      return null;
    }
  }

  constructor(page, gpu, choice, acquired, context) {
    this.page = page;
    this.backend = "webgpu";
    this.navigator_gpu = gpu;
    this.choice = choice;
    this.context = context;
    this.canvas_format = gpu.getPreferredCanvasFormat();
    this.context_lost = false;
    this.device = null;
    this.builder = null; // the worker that builds ahead (build_pipeline), while there is work
    this.builder_refused = false;
    this.device_generation = 0;
    this.loss_requested = false;
    this.restoring = false;
    this.spread_first_draws = false;
    this.last_poll = 0; // of the frames in flight (watchdog_hold)
    this.busy_ms = 0; // the page's own time in its message batches, and that at the last poll
    this.busy_at_poll = 0;
    this.pump_began = 0;
    this.pump_depth = 0;
    this.reports = new Set();
    this.error_messages = new Set();
    this.dyn_offsets_u32 = new Uint32Array(5);
    this.scissor_scratch = [0, 0, 0, 0];
    this.next_uid = 1;
    this.copy_wasm_writes = false;
    this.write_staging = null;
    this.memory_u8 = null;
    this.tail_scratch = new Uint8Array(4);
    this.instance_scratch = null;
    this.pending_destroys = [];
    this.after_pass = [];
    this.captures_to_map = [];
    this.pending_captures = new Set();
    this.pending_completions = [];
    this.readback_reserved_bytes = 0;
    this.readback_api_active = false;
    this.shaders_done = 0;
    this.shaders_done_scheduled = false;
    // A frame drew (watchdog_submit): from then on a shader the browser rejects is that
    // shader's failure alone, never a reason to leave WebGPU (check_wgsl_rejected).
    this.drew_frame = false;
    // Frame GPU time (timer_begin): the timestamp objects (made on first use), the frame being
    // timed, the times not yet sent and the last timed frame (ledger_stats().webgpu).
    this.timestamps = null;
    this.timer_frame = null;
    this.timer_epoch = 0;
    this.timer_results = { starts: [], times: [] };
    this.timer_stats = { frames: 0, last_frame_gpu_ms: 0, last_frame_gpu_busy_ms: 0, last_frame_passes: [] };
    // The GPU as WebGL2 names it (identify), when the adapter does not.
    this.identity = null;
    // Totals since the driver started (ledger_stats().webgpu); `frame` is the last
    // animation frame's.
    this.stats = {
      frames: 0,
      submits: 0,
      draws: 0,
      create_bind_group: 0,
      create_pipeline: 0,
      // Pipelines made ahead of any draw (prewarm).
      prewarm_pipelines: 0,
      uncaptured_errors: 0,
      device_losses: 0,
      restores: 0,
      external_copies: 0,
    };
    this.frame_start = { submits: 0, draws: 0, create_bind_group: 0, create_pipeline: 0 };
    this.last_frame = { submits: 0, draws: 0, create_bind_group: 0, create_pipeline: 0 };
    if (!page.gpu_ledger) page.gpu_ledger = makepad_create_gpu_ledger();
    if (typeof page.publish_gpu_stats === "function") page.publish_gpu_stats();
    this.attach_device(acquired);
    if (typeof window !== "undefined" && window && !window.makepad_gpu_lose_device) {
      window.makepad_gpu_lose_device = () => this.simulate_device_loss();
    }
  }

  // A device (the first, or one after a loss) and everything made from it.
  attach_device({ adapter, device, options, desc }) {
    const generation = ++this.device_generation;
    this.builder_gpu = { options, desc };
    this.adapter = adapter;
    this.device = device;
    this.queue = device.queue;
    this.features = device.features;
    this.limits = device.limits;
    this.uniform_align = this.limits.minUniformBufferOffsetAlignment || 256;
    this.uniform_binding_size = Math.min(MAKEPAD_WEBGPU_UNIFORM_TAIL, this.limits.maxUniformBufferBindingSize || 16384);
    this.gpu_info = this.make_gpu_info(adapter, device);
    this.page.gpu_info = this.gpu_info;
    this.page.webgl_limits = this.make_page_limits(this.limits);
    if (typeof device.addEventListener === "function") {
      device.addEventListener("uncapturederror", (event) => this.on_uncaptured_error(event, generation));
    }
    if (device.lost && typeof device.lost.then === "function") {
      device.lost.then((info) => this.on_device_lost(info, generation));
    }
    this.reset_tables();
    this.create_shared_objects();
  }

  // The GPU's name: WebGL2's (identify) where the adapter keeps it to itself, as Chrome does
  // (vendor "apple", architecture "metal-3"), so a page ranks its GPU (the app's quality tier)
  // the same whichever API draws. A name without the device or its description is masked.
  make_gpu_info(adapter, device) {
    const limits = device.limits;
    const info = adapter.info || {};
    const has = (name) => device.features.has(name);
    const renderer = [info.architecture, info.device, info.description].filter(Boolean).join(" ");
    const named = !!(info.device || info.description);
    const identity = !named && this.identity && this.identity.unmasked_gpu ? this.identity : null;
    return {
      min_uniform_vectors: Math.floor((limits.maxUniformBufferBindingSize || 16384) / 16),
      float_color_targets: true,
      float16_blend_targets: true,
      max_texture_size: limits.maxTextureDimension2D,
      max_renderbuffer_size: limits.maxTextureDimension2D,
      unmasked_gpu: identity ? true : named,
      uniform_buffer_offset_alignment: limits.minUniformBufferOffsetAlignment,
      max_uniform_block_size: limits.maxUniformBufferBindingSize,
      vendor: identity ? identity.vendor : String(info.vendor || "unknown"),
      renderer: identity ? identity.renderer : renderer || "unknown",
      backend: "webgpu",
      shader_f16: has("shader-f16"),
      float32_filterable: has("float32-filterable"),
      float32_blendable: has("float32-blendable"),
      texture_bc7: has("texture-compression-bc"),
      texture_astc4x4: has("texture-compression-astc"),
      texture_etc2: has("texture-compression-etc2"),
      timestamp_query: has("timestamp-query"),
      max_color_attachment_bytes: limits.maxColorAttachmentBytesPerSample,
      max_sampled_textures_per_stage: limits.maxSampledTexturesPerShaderStage,
      max_inter_stage_vars: limits.maxInterStageShaderVariables,
      max_storage_buffers_vertex: "maxStorageBuffersInVertexStage" in limits
        ? limits.maxStorageBuffersInVertexStage
        : limits.maxStorageBuffersPerShaderStage,
      max_texture_3d_size: limits.maxTextureDimension3D || 0,
    };
  }

  // The GPU's name as WebGL2 reports it (`{ vendor, renderer, unmasked_gpu }`, web_gl.js
  // makepad_webgl_gpu_identity), for a device whose adapter does not name it; before ToWasmInit.
  identify(identity) {
    this.identity = identity || null;
    this.gpu_info = this.make_gpu_info(this.adapter, this.device);
    this.page.gpu_info = this.gpu_info;
  }

  // The limits web.js sizes the canvas and targets by (makepad_query_webgl_limits' shape).
  make_page_limits(limits) {
    const size = limits.maxTextureDimension2D;
    const textures = limits.maxSampledTexturesPerShaderStage;
    return {
      max_texture_size: size,
      max_renderbuffer_size: size,
      max_cube_map_texture_size: size,
      max_vertex_texture_units: textures,
      max_fragment_texture_units: textures,
      max_combined_texture_units: textures * 2,
      max_array_texture_layers: limits.maxTextureArrayLayers,
      max_width: size,
      max_height: size,
    };
  }

  reset_tables() {
    this.shaders = [];
    // Shaders no draw has asked for yet (by id, FromWasmCompileWebGpuShader's prewarm), ready
    // ones that may lack a standard variant, the compiles draws wait for, and the background run.
    this.prewarm_shaders = new Map();
    this.prewarm_variants = [];
    this.awaited_shaders = 0;
    this.prewarm_run = null;
    this.close_builder();
    this.array_buffers = [];
    this.index_buffers = [];
    this.instance_slabs = new Map();
    this.pending_instance_slabs = new Set();
    this.draw_bindings = [];
    this.textures = [];
    this.samplers = new Map();
    this.fallback_textures = new Map();
    this.mip_pipelines = new Map();
    this.pending_mipmaps = new Set();
    this.format_ids = new Map();
    this.uniform_stream = { record: null, capacity: 0, len: 0, zero_off: 0, bind_group: null };
    this.encoder = null;
    this.pass = null;
    this.pass_state = null;
    this.current_canvas_texture = null;
    this.current_canvas_view = null;
    this.canvas_depth = null;
  }

  create_shared_objects() {
    const device = this.device;
    const uniform = { type: "uniform", hasDynamicOffset: true, minBindingSize: 0 };
    this.uniform_entries = [0, 1, 2, 3, 4].map((binding) => ({ binding, visibility: MAKEPAD_WEBGPU_DRAW_STAGES, buffer: uniform }));
    this.instance_entries = [{ binding: 0, visibility: MAKEPAD_WEBGPU_DRAW_STAGES, buffer: { type: "read-only-storage" } }];
    this.uniform_layout = device.createBindGroupLayout({
      label: "makepad uniforms",
      entries: this.uniform_entries,
    });
    this.instance_layout = device.createBindGroupLayout({
      label: "makepad instances",
      entries: this.instance_entries,
    });
    this.empty_layout = device.createBindGroupLayout({ label: "makepad no resources", entries: [] });
    this.empty_bind_group = this.create_bind_group({ label: "makepad no resources", layout: this.empty_layout, entries: [] });
    // Storage for shaders without instances (and storage buffers no draw supplies).
    this.dummy_storage = this.create_buffer_record("makepad empty storage", 65536, MAKEPAD_WEBGPU_BUFFER_STORAGE, null);
    this.dummy_instance_bind_group = this.create_bind_group({
      label: "makepad no instances",
      layout: this.instance_layout,
      entries: [{ binding: 0, resource: { buffer: this.dummy_storage.buffer } }],
    });
    this.ensure_uniform_stream(0);
  }

  is_context_lost() {
    return this.context_lost;
  }

  // A batch threw while the device was lost: its open work goes (device.lost restores).
  on_context_lost() {
    this.pump_depth = 0;
    this.encoder = null;
    this.pass = null;
    this.pass_state = null;
    this.after_pass.length = 0;
  }

  // The canvas texture follows the canvas size by itself; its depth is made again at the new size.
  on_canvas_resized(width, height) {
    const depth = this.canvas_depth;
    if (depth && (depth.width !== width || depth.height !== height)) {
      this.pending_destroys.push(depth.texture);
      this.canvas_depth = null;
    }
  }

  on_pump_begin() {
    if (this.pump_depth === 0) this.pump_began = performance.now();
    this.pump_depth += 1;
  }

  // A batch inside a batch (a handler that pumps) records into the outer batch's encoder.
  on_pump_end() {
    if (this.pump_depth > 0) this.pump_depth -= 1;
    if (this.pump_depth > 0) return;
    this.busy_ms += performance.now() - this.pump_began;
    if (this.context_lost) {
      this.on_context_lost();
      return;
    }
    const timing = this.timer_frame;
    if (timing && timing.writes && !timing.resolved) this.resolve_timestamps(timing);
    this.submit_encoder();
    this.pass_state = null;
    this.current_canvas_texture = null;
    this.current_canvas_view = null;
    for (const object of this.pending_destroys) object.destroy();
    this.pending_destroys.length = 0;
    for (const capture of this.captures_to_map) this.map_capture(capture);
    this.captures_to_map.length = 0;
    for (const args of this.pending_completions) this.complete_after_submit(args);
    this.pending_completions.length = 0;
  }

  // Frames in flight, as WebGl2Driver counts them, by the queue's own completion. Its answer waits
  // for this thread, so a frame's latency is what was seen: still unanswered now, it ran at least
  // until the poll before, less what the page computed meanwhile: batch after batch of a second
  // each can keep the answer waiting. A page that computes never reads as a slow GPU.
  watchdog_hold() {
    const page = this.page;
    if (this.context_lost) return false;
    if (!page.gpu_watchdog) page.gpu_watchdog = makepad_create_gpu_watchdog();
    const watchdog = page.gpu_watchdog;
    while (watchdog.in_flight.length > 0 && watchdog.in_flight[0].done) {
      const frame = watchdog.in_flight.shift();
      if (makepad_gpu_watchdog_complete(watchdog, frame.latency)) {
        makepad_page_console.error(`makepad: a GPU frame ran ${Math.round(frame.latency)} ms, over the ${MAKEPAD_GPU_HUNG_FRAME_MS} ms that keeps clear of the operating systems' GPU reset`);
      }
    }
    for (const frame of watchdog.in_flight) {
      if (this.last_poll > frame.submitted) frame.latency = this.last_poll - frame.submitted - (this.busy_at_poll - frame.busy);
    }
    this.last_poll = performance.now();
    this.busy_at_poll = this.busy_ms;
    if (watchdog.in_flight.length >= MAKEPAD_GPU_MAX_FRAMES_IN_FLIGHT) {
      watchdog.held_frames += 1;
      return true;
    }
    return false;
  }

  watchdog_submit() {
    const page = this.page;
    if (this.context_lost) return;
    if (!page.gpu_watchdog) page.gpu_watchdog = makepad_create_gpu_watchdog();
    const now = performance.now();
    if (page.gpu_ledger) {
      makepad_gpu_ledger_frame(page.gpu_ledger, now, 0, undefined, (message) => makepad_page_console.error(message));
    }
    const stats = this.stats;
    stats.frames += 1;
    for (const key of MAKEPAD_WEBGPU_FRAME_STATS) {
      this.last_frame[key] = stats[key] - this.frame_start[key];
      this.frame_start[key] = stats[key];
    }
    if (this.last_frame.draws > 0) this.drew_frame = true;
    this.prewarm();
    const frame = { submitted: now, busy: this.busy_ms, done: false, latency: 0 };
    page.gpu_watchdog.in_flight.push(frame);
    const done = () => { frame.done = true; };
    this.queue.onSubmittedWorkDone().then(done, done);
  }

  ledger_stats() {
    const ledger = this.page.gpu_ledger;
    const stats = ledger ? makepad_gpu_ledger_stats(ledger) : {};
    const timer = this.timer_stats;
    stats.webgpu = {
      ...this.stats,
      last_frame: { ...this.last_frame },
      timed_frames: timer.frames,
      last_frame_gpu_ms: timer.last_frame_gpu_ms,
      last_frame_gpu_busy_ms: timer.last_frame_gpu_busy_ms,
      last_frame_passes: timer.last_frame_passes.map((pass) => ({ ...pass })),
    };
    return stats;
  }

  // --- frame GPU time (timestamp-query) ---
  // The animation frame's passes write their start and end into one query set (the pass's
  // timestampWrites); the batch's submit resolves them into a readback buffer, mapped once the
  // GPU has them. The frame's span goes to the app (ToWasmGpuFrameTimes, as WebGl2Driver
  // reports its TIME_ELAPSED queries) at a later frame's timer_poll. Without the feature (or
  // with every readback still on its way) a frame goes untimed: nothing ever waits on the GPU.

  timing_available() {
    return !this.context_lost && !!this.features && this.features.has("timestamp-query");
  }

  // The query set, the resolve buffer and the readback ring of this device, made on first use.
  timestamp_objects() {
    if (!this.timestamps) {
      const device = this.device;
      const bytes = MAKEPAD_WEBGPU_FRAME_TIMESTAMPS * 8;
      this.timestamps = {
        query_set: device.createQuerySet({ label: "makepad frame timestamps", type: "timestamp", count: MAKEPAD_WEBGPU_FRAME_TIMESTAMPS }),
        resolve: device.createBuffer({
          label: "makepad timestamps",
          size: bytes,
          usage: MAKEPAD_WEBGPU_BUFFER_QUERY_RESOLVE | MAKEPAD_WEBGPU_BUFFER_COPY_SRC,
        }),
        readbacks: Array.from({ length: MAKEPAD_WEBGPU_TIMER_READBACKS }, () => ({
          buffer: device.createBuffer({
            label: "makepad timestamp readback",
            size: bytes,
            usage: MAKEPAD_WEBGPU_BUFFER_COPY_DST | MAKEPAD_WEBGPU_BUFFER_MAP_READ,
          }),
          busy: false,
        })),
      };
    }
    return this.timestamps;
  }

  destroy_timestamp_objects() {
    const objects = this.timestamps;
    this.timestamps = null;
    this.timer_frame = null;
    if (!objects) return;
    objects.query_set.destroy();
    objects.resolve.destroy();
    for (const readback of objects.readbacks) readback.buffer.destroy();
  }

  // Times stop: what was measured before is not sent (WebGl2Driver.timer_reset).
  timer_reset() {
    this.timer_epoch += 1;
    this.timer_results = { starts: [], times: [] };
    if (this.timestamps) this.page.to_wasm.ToWasmGpuFrameTimes({ starts: [], times: [] });
  }

  timer_begin() {
    const page = this.page;
    if (!page.gpu_timer_on || page.lifecycle_is_visible === false || !this.timing_available()) return null;
    const readback = this.timestamp_objects().readbacks.find((entry) => !entry.busy);
    if (!readback) return null;
    readback.busy = true;
    const frame = {
      start: performance.now(),
      readback,
      generation: this.device_generation,
      epoch: this.timer_epoch,
      writes: 0,
      segments: [],
      resolved: false,
    };
    this.timer_frame = frame;
    return frame;
  }

  // The frame's timestamps go into its readback inside its last encoder (on_pump_end).
  resolve_timestamps(frame) {
    this.end_pass();
    const encoder = this.ensure_encoder();
    const objects = this.timestamps;
    encoder.resolveQuerySet(objects.query_set, 0, frame.writes, objects.resolve, 0);
    encoder.copyBufferToBuffer(objects.resolve, 0, frame.readback.buffer, 0, frame.writes * 8);
    frame.resolved = true;
  }

  // The frame is submitted (its batch ended): its readback maps when the GPU is past it.
  timer_end(frame) {
    if (this.timer_frame === frame) this.timer_frame = null;
    if (!frame || frame.generation !== this.device_generation) return;
    const readback = frame.readback;
    if (!frame.resolved || this.context_lost) {
      readback.busy = false;
      return;
    }
    const bytes = frame.writes * 8;
    readback.buffer.mapAsync(MAKEPAD_WEBGPU_MAP_READ, 0, bytes).then(() => {
      // A lost device's buffers went with it.
      if (frame.generation !== this.device_generation) return;
      const stamps = new BigUint64Array(readback.buffer.getMappedRange(0, bytes).slice(0));
      readback.buffer.unmap();
      readback.busy = false;
      this.finish_timed_frame(frame, stamps);
    }, () => {
      if (frame.generation === this.device_generation) readback.busy = false;
    });
  }

  finish_timed_frame(frame, stamps) {
    const times = makepad_webgpu_frame_times(frame.segments, stamps);
    if (!times) return;
    const stats = this.timer_stats;
    stats.frames += 1;
    stats.last_frame_gpu_ms = times.ms;
    stats.last_frame_gpu_busy_ms = times.busy_ms;
    stats.last_frame_passes = times.passes;
    if (frame.epoch !== this.timer_epoch) return;
    this.timer_results.starts.push(frame.start);
    this.timer_results.times.push(times.ms);
  }

  // At an animation frame: the frames the GPU has timed since the last one go to the app; a
  // new animation chain starts clean (frames from before idle are not its frames).
  timer_poll(in_a_row) {
    if (!this.page.gpu_timer_on || !this.timing_available()) return;
    if (!in_a_row) {
      this.timer_reset();
      return;
    }
    const results = this.timer_results;
    if (!results.starts.length) return;
    this.timer_results = { starts: [], times: [] };
    this.page.to_wasm.ToWasmGpuFrameTimes(results);
  }

  // A new device starts without the lost one's timestamp objects or times.
  forget_lost_gpu_state() {
    this.timer_frame = null;
    this.timer_epoch += 1;
    this.timer_results = { starts: [], times: [] };
  }

  // --- reports ---

  report_once(key, message, detail) {
    if (this.reports.has(key) || this.reports.size >= 256) return;
    this.reports.add(key);
    makepad_page_console.error(`makepad: WebGPU ${message}`, detail === undefined ? "" : detail);
    makepad_webgpu_report_issue("webgpu.draw", { message, key });
  }

  on_uncaptured_error(event, generation) {
    if (generation !== this.device_generation) return;
    if (typeof event.preventDefault === "function") event.preventDefault();
    this.stats.uncaptured_errors += 1;
    const message = makepad_webgpu_message(event.error);
    if (this.error_messages.has(message) || this.error_messages.size >= 64) return;
    this.error_messages.add(message);
    makepad_page_console.error("makepad: WebGPU error:", message);
    makepad_webgpu_report_issue("webgpu.error", { message });
  }

  // --- the device's loss and restore ---

  // Loses the device the way a GPU reset does (for harnesses: `makepad_gpu_lose_device()`).
  simulate_device_loss() {
    if (this.context_lost || !this.device) return false;
    this.loss_requested = true;
    this.device.destroy();
    return true;
  }

  on_device_lost(info, generation) {
    if (generation !== this.device_generation) return;
    const requested = this.loss_requested;
    this.loss_requested = false;
    // A device the page destroyed itself (unloading) is not a loss.
    if (info && info.reason === "destroyed" && !requested) return;
    this.stats.device_losses += 1;
    this.context_lost = true;
    makepad_page_console.warn("makepad: the WebGPU device was lost; drawing on a new one", info && info.message ? info.message : "");
    this.fail_captures();
    this.drop_device_state();
    if (typeof this.page.forget_lost_gpu_state === "function") this.page.forget_lost_gpu_state();
    return this.restore_device();
  }

  drop_device_state() {
    this.destroy_timestamp_objects();
    this.pump_depth = 0;
    this.after_pass.length = 0;
    this.pending_destroys.length = 0;
    this.captures_to_map.length = 0;
    this.shaders_done = 0;
    const completions = this.pending_completions.splice(0);
    for (const args of completions) this.complete_after_submit(args);
    this.reset_tables();
  }

  // A hidden page asks for no device: a phone loses it as the page goes to the background and
  // gives none back there, so attempts spent hidden would leave the page without graphics when
  // it returns. on_page_visible restores it then.
  async restore_device() {
    const page = this.page;
    if (this.restoring) return false;
    this.restoring = true;
    try {
      for (let attempt = 0; attempt < MAKEPAD_WEBGPU_RESTORE_ATTEMPTS; attempt++) {
        if (page.wasm == null || page.lifecycle_is_visible === false) return false;
        const acquired = await WebGpuDriver.acquire_device_in_time(this.navigator_gpu, page.canvas, this.choice);
        if (acquired && page.lifecycle_is_visible !== false
          && WebGpuDriver.configure_context(this.navigator_gpu, page.canvas, acquired.device, this.context)) {
          this.attach_device(acquired);
          this.context_lost = false;
          this.stats.restores += 1;
          if (typeof page.hide_webgl_context_lost_message === "function") page.hide_webgl_context_lost_message();
          makepad_page_console.warn("makepad: a new WebGPU device draws; rebuilding the GPU resources");
          // The app forgets its GPU state, redraws everything and asks for a frame.
          page.to_wasm.ToWasmGpuReset({});
          page.do_wasm_pump();
          return true;
        }
        if (acquired) acquired.device.destroy();
        await new Promise((resolve) => setTimeout(resolve, 250 * (attempt + 1)));
      }
      if (page.lifecycle_is_visible === false) return false;
      makepad_page_console.warn("makepad: no WebGPU device came back; graphics paused");
      if (typeof page.show_webgl_context_lost_message === "function") {
        page.show_webgl_context_lost_message("Graphics paused: the GPU device was lost and did not come back.");
      }
      return false;
    } finally {
      this.restoring = false;
    }
  }

  // The page is in front again: a lost device whose restore waited for it, or ran out of
  // attempts, tries again.
  on_page_visible() {
    if (this.context_lost && !this.restoring && this.page.wasm != null) this.restore_device();
  }

  // --- objects ---

  // The validation error of what ran since push_error_scope(), or null (also for a lost device).
  push_error_scope() {
    this.device.pushErrorScope("validation");
  }

  pop_error_scope() {
    return this.device.popErrorScope().catch(() => null);
  }

  create_bind_group(desc) {
    this.stats.create_bind_group += 1;
    return this.device.createBindGroup(desc);
  }

  create_buffer_record(label, size, usage, role) {
    const record = { buffer: this.device.createBuffer({ label, size, usage }), size };
    if (role) record._instance_ledger_role = role;
    makepad_gpu_ledger_set(this.page.gpu_ledger, "buffer", record, 0, size);
    return record;
  }

  // Destroyed once the batch's work is submitted (work already queued keeps it alive).
  retire_buffer(record) {
    makepad_gpu_ledger_free(this.page.gpu_ledger, record);
    this.pending_destroys.push(record.buffer);
  }

  retire_texture(record) {
    makepad_gpu_ledger_free(this.page.gpu_ledger, record);
    this.pending_mipmaps.delete(record);
    this.pending_destroys.push(record.texture);
  }

  // `spec.mips`: the GPU makes the chain from level 0; `spec.mip_levels`: the CPU sends that
  // many; `spec.external`: copyExternalImageToTexture writes it (video frames).
  create_texture_record(spec) {
    const layers = spec.layers || 1;
    const mip_levels = spec.mip_levels || (spec.mips ? makepad_webgpu_mip_levels(spec.width, spec.height) : 1);
    let usage = MAKEPAD_WEBGPU_TEXTURE_BINDING | MAKEPAD_WEBGPU_TEXTURE_COPY_DST;
    if (spec.mips || spec.render_target || spec.external) usage |= MAKEPAD_WEBGPU_RENDER_ATTACHMENT;
    if (spec.render_target) usage |= MAKEPAD_WEBGPU_TEXTURE_COPY_SRC;
    const texture = this.device.createTexture({
      label: spec.label,
      size: { width: spec.width, height: spec.height, depthOrArrayLayers: layers },
      dimension: spec.dimension || "2d",
      format: spec.format,
      mipLevelCount: mip_levels,
      usage,
    });
    const record = {
      uid: this.next_uid++,
      texture,
      view: texture.createView({ dimension: spec.view_dimension }),
      kind: spec.kind,
      format: spec.format,
      format_code: spec.format_code,
      width: spec.width,
      height: spec.height,
      layers,
      view_dimension: spec.view_dimension,
      mip_levels,
      filterable: spec.filterable !== false,
      depth: !!spec.depth,
      render_target: !!spec.render_target,
    };
    const texel_bytes = spec.texel_bytes || 4;
    const bytes = spec.bytes || spec.width * spec.height * layers * texel_bytes * (mip_levels > 1 ? 4 / 3 : 1);
    makepad_gpu_ledger_set(this.page.gpu_ledger, "texture", record, 0, Math.round(bytes), !spec.render_target);
    return record;
  }

  // --- the encoder and its passes ---

  ensure_encoder() {
    if (!this.encoder) this.encoder = this.device.createCommandEncoder({ label: "makepad frame" });
    return this.encoder;
  }

  end_pass() {
    if (this.pass) {
      this.pass.end();
      this.pass = null;
    }
    if (this.after_pass.length) {
      const encoder = this.ensure_encoder();
      for (const run of this.after_pass) run(encoder);
      this.after_pass.length = 0;
    }
  }

  submit_encoder() {
    this.end_pass();
    const encoder = this.encoder;
    if (!encoder) return;
    this.encoder = null;
    this.queue.submit([encoder.finish()]);
    this.stats.submits += 1;
  }

  // Queue writes run before the open encoder's commands would: those are submitted first, and
  // the open pass goes on (loading what it drew) at its next draw.
  ensure_no_open_encoder() {
    if (this.encoder) this.submit_encoder();
  }

  begin_pass(state) {
    this.end_pass();
    state.format_id = this.format_id(state.color_formats, state.depth_format);
    // What the frame's GPU time names the pass by (ledger_stats().webgpu.last_frame_passes).
    state.info = { pass_id: state.pass_id, kind: state.kind, width: state.width, height: state.height, draws: 0 };
    state.offsets = new Uint32Array(5);
    state.scissor = [0, 0, 0, 0];
    this.pass_state = state;
    this.open_pass();
  }

  open_pass() {
    const state = this.pass_state;
    const encoder = this.ensure_encoder();
    if (this.pending_mipmaps.size) {
      for (const record of this.pending_mipmaps) this.generate_mipmaps(encoder, record);
      this.pending_mipmaps.clear();
    }
    // A timed frame's pass (each segment, when it opens again) writes its start and end.
    const timing = this.timer_frame;
    if (timing && !timing.resolved && timing.writes + 2 <= MAKEPAD_WEBGPU_FRAME_TIMESTAMPS) {
      state.desc.timestampWrites = {
        querySet: this.timestamps.query_set,
        beginningOfPassWriteIndex: timing.writes,
        endOfPassWriteIndex: timing.writes + 1,
      };
      timing.segments.push({ info: state.info, at: timing.writes });
      timing.writes += 2;
    } else if (state.desc.timestampWrites) {
      delete state.desc.timestampWrites;
    }
    this.pass = encoder.beginRenderPass(state.desc);
    // Reopened (after an upload inside the pass), it keeps what it drew.
    for (const attachment of state.desc.colorAttachments) attachment.loadOp = "load";
    if (state.desc.depthStencilAttachment) state.desc.depthStencilAttachment.depthLoadOp = "load";
    state.pipeline = null;
    state.uniform_group = null;
    state.instance_group = null;
    state.resource_group = null;
    state.vertex_buffer = null;
    state.index_buffer = null;
    state.index_format = null;
    state.scissored = false;
  }

  format_id(color_formats, depth_format) {
    const name = `${color_formats.join(",")}/${depth_format || "-"}`;
    let id = this.format_ids.get(name);
    if (id === undefined) {
      id = this.format_ids.size + 1;
      this.format_ids.set(name, id);
    }
    return id;
  }

  FromWasmBeginRenderCanvas(args) {
    if (this.context_lost) return;
    this.end_pass();
    this.pass_state = null;
    const canvas = this.page.canvas;
    if (!canvas.width || !canvas.height) return;
    if (!this.current_canvas_texture) {
      try {
        this.current_canvas_texture = this.context.getCurrentTexture();
        this.current_canvas_view = this.current_canvas_texture.createView();
      } catch (error) {
        this.report_once("canvas-texture", `canvas texture unavailable: ${makepad_webgpu_message(error)}`);
        return;
      }
    }
    const width = this.current_canvas_texture.width;
    const height = this.current_canvas_texture.height;
    let depth = this.canvas_depth;
    if (!depth || depth.width !== width || depth.height !== height) {
      if (depth) this.pending_destroys.push(depth.texture);
      const texture = this.device.createTexture({
        label: "makepad canvas depth",
        size: { width, height },
        format: "depth32float",
        usage: MAKEPAD_WEBGPU_RENDER_ATTACHMENT,
      });
      depth = this.canvas_depth = { texture, view: texture.createView(), width, height };
    }
    const c = args.clear_color;
    this.begin_pass({
      desc: {
        label: "makepad canvas",
        colorAttachments: [{
          view: this.current_canvas_view,
          clearValue: { r: c.r, g: c.g, b: c.b, a: c.a },
          loadOp: "clear",
          storeOp: "store",
        }],
        depthStencilAttachment: {
          view: depth.view,
          depthClearValue: Math.min(1, Math.max(0, args.clear_depth)),
          depthLoadOp: "clear",
          depthStoreOp: "store",
        },
      },
      color_formats: [this.canvas_format],
      depth_format: "depth32float",
      pass_id: null,
      kind: "canvas",
      width,
      height,
      scale_x: 1,
      scale_y: 1,
      targets: null,
    });
  }

  reject_render_target(reason, args) {
    this.report_once(`render-target:${reason}`, `render target rejected: ${reason}`, {
      pass_id: args && args.pass_id,
      width: args && args.width,
      height: args && args.height,
    });
  }

  FromWasmBeginRenderTexture(args) {
    if (this.context_lost) return;
    this.end_pass();
    this.pass_state = null;
    if (!args || !Array.isArray(args.color_targets) || !args.depth_target) {
      this.reject_render_target("missing color/depth target metadata", args);
      return;
    }
    if (!Number.isSafeInteger(args.width) || !Number.isSafeInteger(args.height) || args.width <= 0 || args.height <= 0) {
      this.reject_render_target("dimensions must be positive safe integers", args);
      return;
    }
    const size = makepad_compute_webgl_size(args.width, args.height, 1.0, this.page.webgl_limits);
    if (size.width <= 0 || size.height <= 0) {
      this.reject_render_target("dimensions cannot fit the WebGPU limits", args);
      return;
    }
    const width = size.width;
    const height = size.height;
    const scaled = width !== args.width || height !== args.height;
    if (scaled && args.color_targets.some((target) => target && target.format >= 1 && target.format <= 4)) {
      this.reject_render_target("Float data targets cannot be downscaled", args);
      return;
    }
    const color_formats = [];
    const color_attachments = [];
    const targets = new Set();
    const store = args.color_scratch ? "discard" : "store";
    for (const target of args.color_targets) {
      const format = MAKEPAD_WEBGPU_TARGET_FORMATS[target && target.format];
      if (!format || !makepad_webgpu_id(target.texture_id)) {
        this.reject_render_target(`unknown colour target format ${target && target.format}`, args);
        return;
      }
      const { record, fresh } = this.render_target(target.texture_id, width, height, format, target.format, false);
      const c = target.clear_color || { r: 0, g: 0, b: 0, a: 0 };
      color_formats.push(format);
      targets.add(record);
      color_attachments.push({
        view: record.view,
        clearValue: { r: c.r, g: c.g, b: c.b, a: c.a },
        loadOp: fresh || !target.init_only ? "clear" : "load",
        storeOp: store,
      });
    }
    let depth_attachment;
    const depth_target = args.depth_target;
    if (depth_target.attached) {
      if (!makepad_webgpu_id(depth_target.texture_id)) {
        this.reject_render_target("invalid depth target", args);
        return;
      }
      const { record, fresh } = this.render_target(depth_target.texture_id, width, height, "depth32float", -1, true);
      targets.add(record);
      depth_attachment = {
        view: record.view,
        depthClearValue: Math.min(1, Math.max(0, depth_target.clear_depth)),
        depthLoadOp: fresh || !depth_target.init_only ? "clear" : "load",
        depthStoreOp: "store",
      };
    }
    if (!color_attachments.length && !depth_attachment) {
      this.reject_render_target("a pass needs a colour or depth target", args);
      return;
    }
    this.begin_pass({
      desc: { label: `makepad pass ${args.pass_id}`, colorAttachments: color_attachments, depthStencilAttachment: depth_attachment },
      color_formats,
      depth_format: depth_attachment ? "depth32float" : null,
      pass_id: args.pass_id,
      kind: "texture",
      width,
      height,
      scale_x: width / args.width,
      scale_y: height / args.height,
      targets,
    });
  }

  // The render target texture `texture_id` at this size and format: kept, or made again
  // (`fresh`: its contents are undefined until cleared).
  render_target(texture_id, width, height, format, format_code, depth) {
    const old = this.textures[texture_id];
    if (old && old.render_target && old.width === width && old.height === height && old.format === format) {
      return { record: old, fresh: false };
    }
    if (old) this.retire_texture(old);
    const float32 = format === "r32float" || format === "rgba32float";
    const record = this.create_texture_record({
      label: `makepad target ${texture_id}`,
      kind: "target",
      format,
      format_code,
      width,
      height,
      view_dimension: "2d",
      render_target: true,
      depth,
      filterable: depth ? false : !float32 || this.features.has("float32-filterable"),
      texel_bytes: format === "rgba32float" ? 16 : format === "rgba16float" ? 8 : format === "r16float" ? 2 : format === "r8unorm" ? 1 : 4,
    });
    this.textures[texture_id] = record;
    return { record, fresh: true };
  }

  FromWasmSetDefaultDepthAndBlendMode() {
    // Depth and blend state is each draw's pipeline (pipeline_for).
  }

  FromWasmSpreadFirstDraws(args) {
    // Pipelines build off the main thread (createRenderPipelineAsync): no draw waits to spread.
    this.spread_first_draws = !!(args && args.on);
  }

  // --- uploads ---

  wasm_u8() {
    const buffer = this.page.memory.buffer;
    if (!this.memory_u8 || this.memory_u8.buffer !== buffer) this.memory_u8 = new Uint8Array(buffer);
    return this.memory_u8;
  }

  // Bytes of `slice` in Wasm memory, or -1 when it is not inside it.
  wasm_range(slice, element_size, length_is_bytes) {
    if (!slice || !Number.isSafeInteger(slice.ptr) || !Number.isSafeInteger(slice.len) || slice.ptr < 0 || slice.len < 0) {
      return -1;
    }
    const bytes = length_is_bytes ? slice.len : slice.len * element_size;
    if (bytes === 0) return 0;
    if (slice.ptr % element_size !== 0 || slice.ptr + bytes > this.page.memory.buffer.byteLength) return -1;
    return bytes;
  }

  // Runs `write(data, offset)` with Wasm memory itself, or (a browser that takes no shared
  // memory in queue writes) with a copy of the `byte_length` bytes at `ptr`. A queue write has
  // taken its bytes when it returns, so all but the rare huge ones share one copy's memory.
  queue_write(write, ptr, byte_length) {
    if (!this.copy_wasm_writes) {
      try {
        write(this.wasm_u8(), ptr);
        return;
      } catch (error) {
        if (!(error instanceof TypeError)) throw error;
        this.copy_wasm_writes = true;
      }
    }
    const bytes = this.wasm_u8().subarray(ptr, ptr + byte_length);
    let staging = this.write_staging;
    if (!staging || staging.length < byte_length) {
      let size = 65536;
      while (size < byte_length) size *= 2;
      staging = new Uint8Array(size);
      if (size <= MAKEPAD_WEBGPU_MAX_STAGING) this.write_staging = staging;
    }
    staging.set(bytes);
    write(staging, 0);
  }

  write_buffer(buffer, offset, ptr, len) {
    this.ensure_no_open_encoder();
    const whole = len - (len % 4);
    if (whole) this.queue_write((data, at) => this.queue.writeBuffer(buffer, offset, data, at, whole), ptr, whole);
    if (whole !== len) {
      // Queue writes are whole words: the last bytes go up zero-padded.
      const tail = this.tail_scratch;
      tail.fill(0);
      tail.set(this.wasm_u8().subarray(ptr + whole, ptr + len));
      this.queue.writeBuffer(buffer, offset + whole, tail, 0, 4);
    }
  }

  ensure_uniform_stream(len) {
    const stream = this.uniform_stream;
    if (stream.record && len <= stream.capacity) return;
    let capacity = Math.max(65536, stream.capacity);
    while (capacity < len) capacity *= 2;
    if (stream.record) this.retire_buffer(stream.record);
    stream.record = this.create_buffer_record(
      "makepad uniform stream",
      capacity + MAKEPAD_WEBGPU_UNIFORM_TAIL,
      MAKEPAD_WEBGPU_BUFFER_UNIFORM | MAKEPAD_WEBGPU_BUFFER_COPY_DST,
      null,
    );
    stream.capacity = capacity;
    stream.zero_off = capacity;
    const size = this.uniform_binding_size;
    stream.bind_group = this.create_bind_group({
      label: "makepad uniform stream",
      layout: this.uniform_layout,
      entries: [0, 1, 2, 3, 4].map((binding) => ({ binding, resource: { buffer: stream.record.buffer, offset: 0, size } })),
    });
  }

  FromWasmUploadUniformStream({ data }) {
    if (this.context_lost) return;
    const stream = this.uniform_stream;
    stream.len = 0;
    const len = this.wasm_range(data, 1, true);
    if (len < 0) {
      this.report_once("uniform-stream", "uniform stream is outside Wasm memory", data);
      return;
    }
    this.ensure_uniform_stream(len);
    if (len) this.write_buffer(stream.record.buffer, 0, data.ptr, len);
    stream.len = len;
  }

  // The stream offset a draw binds for `range`, or -1 for a range the stream does not hold.
  uniform_offset(range) {
    const stream = this.uniform_stream;
    if (!range || range.len === 0) return stream.zero_off;
    if (!makepad_webgpu_is_u32(range.off) || !makepad_webgpu_is_u32(range.len) ||
        range.off % this.uniform_align !== 0 || range.off + range.len > stream.len) {
      return -1;
    }
    return range.off;
  }

  // An array or index buffer's new contents: its storage grows to the next power of two and
  // shrinks below a quarter (web_gl.js upload_numeric_buffer), else it is written in place.
  upload_numeric(table, buffer_id, kind, usage, ptr, byte_length, length) {
    let entry = table[buffer_id];
    if (!entry) entry = table[buffer_id] = { record: null, buffer: null, capacity: 0, valid: false, byte_length: 0, length: 0, index_width: 0, format: null };
    entry.valid = false;
    let capacity = 256;
    while (capacity < byte_length) capacity *= 2;
    if (!entry.record || byte_length > entry.capacity || (byte_length * 4 < entry.capacity && capacity !== entry.capacity)) {
      if (entry.record) this.retire_buffer(entry.record);
      entry.record = this.create_buffer_record(`makepad ${kind} ${buffer_id}`, capacity, usage | MAKEPAD_WEBGPU_BUFFER_COPY_DST, null);
      entry.buffer = entry.record.buffer;
      entry.capacity = capacity;
    }
    if (byte_length) this.write_buffer(entry.buffer, 0, ptr, byte_length);
    entry.byte_length = byte_length;
    entry.length = length;
    entry.valid = true;
    return entry;
  }

  FromWasmAllocArrayBuffer(args) {
    if (this.context_lost) return;
    if (!args || !makepad_webgpu_id(args.buffer_id)) {
      this.report_once("array:id", "array buffer id is not a nonnegative safe integer", args);
      return;
    }
    const compact = !!(args.byte_data && args.byte_data.len);
    if (compact && args.data && args.data.len) {
      this.report_once(`array:${args.buffer_id}:both`, "array upload contains both byte and f32 data");
      return;
    }
    const slice = compact ? args.byte_data : args.data;
    const bytes = this.wasm_range(slice, compact ? 1 : 4, compact);
    if (bytes < 0) {
      this.report_once(`array:${args.buffer_id}:range`, "array upload is outside Wasm memory");
      return;
    }
    this.upload_numeric(this.array_buffers, args.buffer_id, "vertices", MAKEPAD_WEBGPU_BUFFER_VERTEX, slice.ptr, bytes, slice.len);
  }

  // Only the changed bytes go up while the buffer holds these vertices, otherwise all of them do.
  FromWasmUpdateArrayBuffer(args) {
    if (this.context_lost || !args) return;
    const entry = this.array_buffers[args.buffer_id];
    const compact = args.byte_data.len !== 0;
    const slice = compact ? args.byte_data : args.data;
    const bytes = this.wasm_range(slice, compact ? 1 : 4, compact);
    const { start, end } = args;
    if (!entry || !entry.valid || entry.byte_length !== bytes || !(start < end && end <= bytes) || start % 4 || end % 4) {
      this.FromWasmAllocArrayBuffer(args);
      return;
    }
    this.write_buffer(entry.buffer, start, slice.ptr + start, end - start);
  }

  FromWasmAllocIndexBuffer(args) {
    if (this.context_lost) return;
    if (!args || !makepad_webgpu_id(args.buffer_id)) {
      this.report_once("index:id", "index buffer id is not a nonnegative safe integer", args);
      return;
    }
    const width = args.index_width;
    if (width !== 2 && width !== 4) {
      this.report_once(`index:${args.buffer_id}:width`, `unsupported index width ${width}`);
      return;
    }
    const slice = width === 2 ? args.byte_data : args.data;
    const bytes = this.wasm_range(slice, width, width === 2);
    if (bytes < 0 || bytes % width) {
      this.report_once(`index:${args.buffer_id}:range`, "index upload is outside Wasm memory");
      return;
    }
    const entry = this.upload_numeric(this.index_buffers, args.buffer_id, "indices", MAKEPAD_WEBGPU_BUFFER_INDEX, slice.ptr, bytes, bytes / width);
    entry.index_width = width;
    entry.format = width === 2 ? "uint16" : "uint32";
  }

  // The same for u32 indices.
  FromWasmUpdateIndexBuffer({ buffer_id, start, end, data }) {
    if (this.context_lost) return;
    const entry = this.index_buffers[buffer_id];
    const bytes = this.wasm_range(data, 4, false);
    if (!entry || !entry.valid || entry.index_width !== 4 || entry.byte_length !== bytes || !(start < end && end <= bytes) || start % 4 || end % 4) {
      this.FromWasmAllocIndexBuffer({ buffer_id, data, byte_data: { ptr: 0, len: 0 }, index_width: 4 });
      return;
    }
    this.write_buffer(entry.buffer, start, data.ptr + start, end - start);
  }

  report_instance_upload_failed(identity, scope, reason, region) {
    const failure = { slab_slot: identity && identity.slab_slot, backing_generation: identity && identity.backing_generation, scope, region };
    this.report_once(`instance-upload:${scope}:${reason}`, reason, failure);
    if (makepad_webgpu_is_u32(failure.slab_slot) && makepad_webgpu_is_u32(failure.backing_generation)) {
      this.page.to_wasm.ToWasmInstanceUploadFailed(failure);
    }
  }

  FromWasmCreateInstanceSlab(args) {
    if (this.context_lost) return;
    if (!args || !makepad_webgpu_is_u32(args.slab_slot) || !makepad_webgpu_is_u32(args.backing_generation)) {
      this.report_once("instance-slab:id", "invalid instance slab identity", args);
      return;
    }
    const existing = this.instance_slabs.get(args.slab_slot);
    if (existing) {
      if (existing.backing_generation !== args.backing_generation || existing.capacity_bytes !== args.capacity_bytes) {
        this.report_instance_upload_failed(args, MAKEPAD_WEBGPU_INSTANCE_BACKING, "instance slab slot is already occupied");
      }
      return;
    }
    const slab = {
      slab_slot: args.slab_slot,
      backing_generation: args.backing_generation,
      capacity_bytes: args.capacity_bytes,
      valid: false,
      record: null,
      bind_group: null,
      regions: new Map(),
      writes: [],
      batch_end: 0,
    };
    this.instance_slabs.set(slab.slab_slot, slab);
    const capacity = slab.capacity_bytes;
    if (!Number.isSafeInteger(capacity) || capacity <= 0 || capacity % 4 || capacity > this.limits.maxStorageBufferBindingSize) {
      this.report_instance_upload_failed(slab, MAKEPAD_WEBGPU_INSTANCE_BACKING, "invalid instance slab capacity");
      return;
    }
    slab.record = this.create_buffer_record(
      `makepad instances ${slab.slab_slot}`,
      capacity,
      MAKEPAD_WEBGPU_BUFFER_STORAGE | MAKEPAD_WEBGPU_BUFFER_COPY_DST,
      "slab",
    );
    slab.bind_group = this.create_bind_group({
      label: `makepad instances ${slab.slab_slot}`,
      layout: this.instance_layout,
      entries: [{ binding: 0, resource: { buffer: slab.record.buffer } }],
    });
    slab.valid = true;
  }

  FromWasmWriteInstanceRegion(args) {
    if (this.context_lost) return;
    const slab = this.instance_slabs.get(args && args.slab_slot);
    if (!slab || slab.backing_generation !== args.backing_generation) {
      this.report_instance_upload_failed(args, MAKEPAD_WEBGPU_INSTANCE_BACKING, "instance slab is missing or invalid");
      return;
    }
    if (!slab.valid) return; // Create already reported the failed backing.
    const { region, byte_off, byte_len, parts } = args;
    if (!makepad_webgpu_region_valid(region)) {
      if (region) slab.regions.delete(region.index);
      this.report_once("instance-region:id", "invalid instance region token", args);
      return;
    }
    const fail = (reason) => {
      slab.regions.delete(region.index);
      this.report_instance_upload_failed(slab, MAKEPAD_WEBGPU_INSTANCE_REGION, reason, region);
    };
    const end = byte_off + byte_len;
    if (!makepad_webgpu_id(byte_off) || !makepad_webgpu_id(byte_len) || end > slab.capacity_bytes ||
        byte_off % 4 || byte_len % 4 || !Array.isArray(parts)) {
      fail("invalid instance region extent or parts");
      return;
    }
    let size = 0;
    for (const part of parts) {
      const bytes = this.wasm_range(part, 1, true);
      if (bytes < 0) {
        fail("instance region part is outside Wasm memory");
        return;
      }
      if (part.ptr % 4 || part.len % 4) {
        fail("instance region part is not whole words");
        return;
      }
      size += bytes;
    }
    if (size !== byte_len) {
      fail("instance region parts do not fill the destination");
      return;
    }
    // One run per slab (web_gl.js FromWasmWriteInstanceRegion): writes come in the order of
    // their bump allocation, the bytes between two are padding no region holds.
    if (byte_len) {
      const last = slab.writes.length ? slab.writes[slab.writes.length - 1] : null;
      if (last) {
        const run_end = last.byte_off + last.byte_len;
        const gap = byte_off - run_end;
        if (gap < 0 || gap > 4096 || (gap > 0 && run_end < slab.batch_end) ||
            end - slab.writes[0].byte_off > 256 * 1024) {
          this.flush_instance_run(slab);
        }
      } else {
        this.pending_instance_slabs.add(slab);
      }
      slab.writes.push(args);
    }
    slab.regions.set(region.index, { gen: region.gen, byte_off, byte_len });
  }

  // The source slices are borrowed only until this repaint's pre-pass flush.
  FromWasmFlushInstanceUploads() {
    if (this.context_lost) return;
    for (const slab of this.pending_instance_slabs) {
      this.flush_instance_run(slab);
      slab.batch_end = 0;
    }
    this.pending_instance_slabs.clear();
  }

  flush_instance_run(slab) {
    const writes = slab.writes;
    if (!writes.length) return;
    const start = writes[0].byte_off;
    const last = writes[writes.length - 1];
    const end = last.byte_off + last.byte_len;
    slab.batch_end = Math.max(slab.batch_end, end);
    try {
      if (writes.length === 1) {
        let offset = start;
        for (const { ptr, len } of last.parts) {
          if (len) this.write_buffer(slab.record.buffer, offset, ptr, len);
          offset += len;
        }
      } else {
        const size = end - start;
        if (!this.instance_scratch || this.instance_scratch.length < size) {
          this.instance_scratch = new Uint8Array(2 ** Math.ceil(Math.log2(size)));
        }
        const scratch = this.instance_scratch;
        const bytes = this.wasm_u8();
        // Padding between regions goes up as zeros.
        let offset = 0;
        for (const write of writes) {
          const at = write.byte_off - start;
          if (at > offset) scratch.fill(0, offset, at);
          offset = at;
          for (const { ptr, len } of write.parts) {
            scratch.set(bytes.subarray(ptr, ptr + len), offset);
            offset += len;
          }
        }
        this.ensure_no_open_encoder();
        this.queue.writeBuffer(slab.record.buffer, start, scratch, 0, size);
      }
    } catch (error) {
      for (const { region } of writes) {
        const written = slab.regions.get(region.index);
        if (written && written.gen === region.gen) slab.regions.delete(region.index);
        this.report_instance_upload_failed(slab, MAKEPAD_WEBGPU_INSTANCE_REGION, `instance region write failed: ${makepad_webgpu_message(error)}`, region);
      }
    }
    writes.length = 0;
  }

  // A draw's buffers by id (web_gl.js keeps a VAO; WebGPU binds them at the draw).
  FromWasmAllocVao(args) {
    if (this.context_lost) return;
    if (!args || !makepad_webgpu_id(args.vao_id) || !makepad_webgpu_id(args.shader_id) ||
        !makepad_webgpu_id(args.geom_ib_id) || !makepad_webgpu_id(args.geom_vb_id)) {
      this.report_once("vao:ids", "draw buffer ids are not nonnegative safe integers", args);
      return;
    }
    const end = args.byte_off + args.byte_len;
    if (!makepad_webgpu_is_u32(args.slab_slot) || !makepad_webgpu_is_u32(args.backing_generation) ||
        !makepad_webgpu_region_valid(args.region) || !makepad_webgpu_id(args.byte_off) || !makepad_webgpu_id(args.byte_len) ||
        !Number.isSafeInteger(args.instance_byte_offset) ||
        args.instance_byte_offset < args.byte_off || args.instance_byte_offset > end) {
      this.draw_bindings[args.vao_id] = undefined;
      this.report_once("vao:instance-region", "invalid draw instance region", args);
      return;
    }
    this.draw_bindings[args.vao_id] = {
      shader_id: args.shader_id,
      geom_ib_id: args.geom_ib_id,
      geom_vb_id: args.geom_vb_id,
      slab_slot: args.slab_slot,
      backing_generation: args.backing_generation,
      region: args.region,
      byte_off: args.byte_off,
      byte_len: args.byte_len,
      instance_start: args.instance_byte_offset,
    };
  }

  FromWasmFreeWebGLResources(args) {
    if (this.context_lost || !args) return;
    const array_buffer_ids = new Set(args.array_buffer_ids || []);
    const index_buffer_ids = new Set(args.index_buffer_ids || []);
    const vao_ids = new Set(args.vao_ids || []);
    const retired_slabs = new Map();
    for (const { slab_slot, backing_generation } of args.instance_slabs || []) {
      const slab = this.instance_slabs.get(slab_slot);
      if (slab && slab.backing_generation === backing_generation) retired_slabs.set(slab_slot, slab);
    }
    // A draw whose buffers go goes with them (their ids may come back as other buffers).
    for (let id = 0; id < this.draw_bindings.length; id++) {
      const binding = this.draw_bindings[id];
      if (binding && (array_buffer_ids.has(binding.geom_vb_id) || index_buffer_ids.has(binding.geom_ib_id) ||
          (retired_slabs.get(binding.slab_slot) || {}).backing_generation === binding.backing_generation)) {
        vao_ids.add(id);
      }
    }
    for (const id of vao_ids) this.draw_bindings[id] = undefined;
    for (const id of array_buffer_ids) {
      const entry = this.array_buffers[id];
      if (!entry) continue;
      if (entry.record) this.retire_buffer(entry.record);
      this.array_buffers[id] = undefined;
    }
    for (const id of index_buffer_ids) {
      const entry = this.index_buffers[id];
      if (!entry) continue;
      if (entry.record) this.retire_buffer(entry.record);
      this.index_buffers[id] = undefined;
    }
    for (const slab of retired_slabs.values()) {
      this.pending_instance_slabs.delete(slab);
      if (slab.record) this.retire_buffer(slab.record);
      this.instance_slabs.delete(slab.slab_slot);
    }
    for (const id of new Set(args.texture_ids || [])) {
      const record = this.textures[id];
      if (!record) continue;
      this.retire_texture(record);
      this.textures[id] = undefined;
    }
    for (const table of [this.draw_bindings, this.array_buffers, this.index_buffers, this.textures]) {
      while (table.length && table[table.length - 1] === undefined) table.pop();
    }
  }

  // --- textures ---

  // Checks an image upload: its id, size and source slice (`elements` of `element_size` bytes).
  texture_source(args, element_size, elements) {
    if (!args || !makepad_webgpu_id(args.texture_id)) {
      this.report_once("texture:id", "texture id is not a nonnegative safe integer", args);
      return false;
    }
    const max = this.limits.maxTextureDimension2D;
    if (!Number.isSafeInteger(args.width) || !Number.isSafeInteger(args.height) || args.width <= 0 || args.height <= 0 ||
        args.width > max || args.height > max) {
      this.report_once(`texture:${args.texture_id}:size`, "texture dimensions are invalid or over the device limit", {
        width: args.width, height: args.height, max,
      });
      return false;
    }
    const data = args.data;
    const bytes = this.wasm_range(data, element_size, false);
    if (bytes < 0 || data.ptr === 0 || data.len < elements) {
      this.report_once(`texture:${args.texture_id}:source`, "texture source is shorter than the image or outside Wasm memory", {
        required_elements: elements,
      });
      return false;
    }
    return true;
  }

  // The texture `texture_id` for an image of `spec`: written in place while it holds one of
  // the same kind and size, else made again.
  texture_for_upload(texture_id, spec) {
    const old = this.textures[texture_id];
    if (old && !old.render_target && old.kind === spec.kind && old.width === spec.width && old.height === spec.height &&
        old.mip_levels === (spec.mip_levels || old.mip_levels)) {
      return old;
    }
    if (old) this.retire_texture(old);
    const record = this.create_texture_record({ label: `makepad texture ${texture_id}`, ...spec });
    this.textures[texture_id] = record;
    return record;
  }

  // `rows_per_image`: rows (of blocks, compressed) between the images of a multi-layer write.
  write_texture(record, x, y, z, width, height, layers, ptr, bytes_per_row, byte_length, mip_level = 0, rows_per_image = height) {
    this.ensure_no_open_encoder();
    this.queue_write((data, offset) => this.queue.writeTexture(
      { texture: record.texture, mipLevel: mip_level, origin: { x, y, z } },
      data,
      { offset, bytesPerRow: bytes_per_row, rowsPerImage: rows_per_image },
      { width, height, depthOrArrayLayers: layers },
    ), ptr, byte_length);
  }

  // `levels` CPU levels of a BGRA image at `ptr` (level 0 first, each half the one before)
  // into `layer`.
  write_bgra_levels(record, layer, ptr, levels) {
    let offset = 0;
    let w = record.width;
    let h = record.height;
    for (let level = 0; level < levels; level++) {
      this.write_texture(record, 0, 0, layer, w, h, 1, ptr + offset, w * 4, w * h * 4, level);
      offset += w * h * 4;
      w = Math.max(1, w >> 1);
      h = Math.max(1, h >> 1);
    }
  }

  // Texels (BGRA words) of `levels` levels of a `width` x `height` chain.
  static chain_texels(width, height, levels) {
    let texels = 0;
    for (let level = 0; level < levels; level++) {
      texels += Math.max(1, width >> level) * Math.max(1, height >> level);
    }
    return texels;
  }

  // The CPU levels an upload brings (mip_levels > 1), or 0 when the GPU makes the chain; at
  // most the full chain.
  cpu_levels(args) {
    const levels = args.mip_levels >>> 0;
    return levels > 1 ? Math.min(levels, makepad_webgpu_mip_levels(args.width, args.height)) : 0;
  }

  // Wasm's BGRA words are B, G, R, A bytes: a bgra8unorm texture takes them as they are.
  // With CPU levels (mip_levels > 1) they go up as they are, else level 0 does and the GPU
  // makes the chain (generate_mipmaps).
  FromWasmAllocTextureImage2D_BGRAu8_32(args) {
    const levels = args ? this.cpu_levels(args) : 0;
    const texels = levels ? WebGpuDriver.chain_texels(args.width, args.height, levels) : args && args.width * args.height;
    if (this.context_lost || !this.texture_source(args, 4, texels)) return;
    const mips = !levels && !!args.generate_mipmaps;
    const record = this.texture_for_upload(args.texture_id, {
      kind: levels ? "bgra8-levels" : mips ? "bgra8-mip" : "bgra8",
      format: "bgra8unorm",
      width: args.width,
      height: args.height,
      view_dimension: "2d",
      mips,
      mip_levels: levels,
    });
    if (levels) {
      this.write_bgra_levels(record, 0, args.data.ptr, levels);
      return;
    }
    this.write_texture(record, 0, 0, 0, args.width, args.height, 1, args.data.ptr, args.width * 4, args.width * args.height * 4);
    if (mips) this.pending_mipmaps.add(record);
  }

  // Only the changed rect goes up while the texture holds this image at this size, otherwise
  // the whole image does.
  FromWasmUpdateTextureRect_BGRAu8_32(args) {
    this.update_texture_rect(args, "bgra8", 1, (image) => this.FromWasmAllocTextureImage2D_BGRAu8_32(image));
  }

  FromWasmUpdateTextureRect_f32(args) {
    if (args && args.channels === 4) {
      this.update_texture_rect(args, "rgba32f", 4, (image) => this.FromWasmAllocTextureImage2D_RGBAf32(image));
    } else {
      this.update_texture_rect(args, "r32f", 1, (image) => this.FromWasmAllocTextureImage2D_Rf32(image));
    }
  }

  // Texels of `words` 32-bit words each; `upload_whole` takes the image.
  update_texture_rect(args, kind, words, upload_whole) {
    if (this.context_lost || !args) return;
    const image = { texture_id: args.texture_id, width: args.image_width, height: args.image_height, data: args.data };
    const record = this.textures[args.texture_id];
    const fits = makepad_webgpu_id(args.x) && makepad_webgpu_id(args.y) && args.width > 0 && args.height > 0 &&
      args.x + args.width <= args.image_width && args.y + args.height <= args.image_height;
    if (!record || record.kind !== kind || record.width !== args.image_width || record.height !== args.image_height || !fits) {
      upload_whole(image);
      return;
    }
    if (!this.texture_source(image, 4, args.image_width * args.image_height * words)) return;
    const texel = words * 4;
    const row = args.image_width * texel;
    this.write_texture(record, args.x, args.y, 0, args.width, args.height, 1,
      args.data.ptr + args.y * row + args.x * texel, row, (args.height - 1) * row + args.width * texel);
  }

  FromWasmAllocTextureImage2D_Ru8(args) {
    if (this.context_lost || !this.texture_source(args, 1, args && args.width * args.height)) return;
    const record = this.texture_for_upload(args.texture_id, {
      kind: "r8",
      format: "r8unorm",
      width: args.width,
      height: args.height,
      view_dimension: "2d",
      texel_bytes: 1,
    });
    this.write_texture(record, 0, 0, 0, args.width, args.height, 1, args.data.ptr, args.width, args.width * args.height);
  }

  FromWasmAllocTextureImage2D_Rf32(args) {
    this.upload_float_texture(args, "r32f", "r32float", 1);
  }

  FromWasmAllocTextureImage2D_RGBAf32(args) {
    this.upload_float_texture(args, "rgba32f", "rgba32float", 4);
  }

  // An image of `channels` 32-bit floats a texel.
  upload_float_texture(args, kind, format, channels) {
    if (this.context_lost || !this.texture_source(args, 4, args && args.width * args.height * channels)) return;
    const texel_bytes = channels * 4;
    const record = this.texture_for_upload(args.texture_id, {
      kind,
      format,
      width: args.width,
      height: args.height,
      view_dimension: "2d",
      filterable: this.features.has("float32-filterable"),
      texel_bytes,
    });
    this.write_texture(record, 0, 0, 0, args.width, args.height, 1, args.data.ptr, args.width * texel_bytes, args.width * args.height * texel_bytes);
  }

  // Six square faces (+X, -X, +Y, -Y, +Z, -Z), one after the other.
  FromWasmAllocTextureCube_BGRAu8_32(args) {
    if (this.context_lost || !this.texture_source(args, 4, args && args.width * args.height * 6)) return;
    if (args.width !== args.height) {
      this.report_once(`texture:${args.texture_id}:cube`, "cube texture faces must be square");
      return;
    }
    const record = this.texture_for_upload(args.texture_id, {
      kind: "cube-bgra8",
      format: "bgra8unorm",
      width: args.width,
      height: args.height,
      layers: 6,
      view_dimension: "cube",
    });
    this.write_texture(record, 0, 0, 0, args.width, args.height, 6, args.data.ptr, args.width * 4, args.width * args.height * 24);
  }

  // Layer-major: each layer's level 0 followed by its CPU mips (equal chains), which go up as
  // they are (mip_levels > 1); else the GPU makes the mips from level 0.
  FromWasmAllocTextureArray_BGRAu8_32(args) {
    if (this.context_lost || !args) return;
    const layers = args.layers;
    if (!Number.isSafeInteger(layers) || layers <= 0 || layers > this.limits.maxTextureArrayLayers) {
      this.report_once(`texture:${args.texture_id}:layers`, "array texture layer count is invalid or over the device limit");
      return;
    }
    if (!this.texture_source(args, 4, args.width * args.height * layers)) return;
    const stride = args.data.len / layers;
    if (!Number.isSafeInteger(stride)) {
      this.report_once(`texture:${args.texture_id}:stride`, "array layers must have equal texel counts");
      return;
    }
    const levels = this.cpu_levels(args);
    if (levels && stride < WebGpuDriver.chain_texels(args.width, args.height, levels)) {
      this.report_once(`texture:${args.texture_id}:chain`, "array layers are shorter than their mip chains");
      return;
    }
    const mips = !levels && !!args.generate_mipmaps;
    const record = this.texture_for_upload(args.texture_id, {
      kind: `array-bgra8x${layers}${levels ? "-levels" : mips ? "-mip" : ""}`,
      format: "bgra8unorm",
      width: args.width,
      height: args.height,
      layers,
      view_dimension: "2d-array",
      mips,
      mip_levels: levels,
    });
    for (let layer = 0; layer < layers; layer++) {
      const ptr = args.data.ptr + layer * stride * 4;
      if (levels) this.write_bgra_levels(record, layer, ptr, levels);
      else this.write_texture(record, 0, 0, layer, args.width, args.height, 1, ptr, args.width * 4, args.width * args.height * 4);
    }
    if (mips) this.pending_mipmaps.add(record);
  }

  // A block-compressed chain (2D, or `layers` equal chains layer-major): each level's 4x4 blocks
  // in raster order, written as they are. Level 0 must be whole blocks (WebGPU sizes the
  // smaller levels by blocks, so their copies cover the partial block).
  alloc_compressed(args, layers, view_dimension) {
    if (this.context_lost || !args || !makepad_webgpu_id(args.texture_id)) return;
    const entry = MAKEPAD_WEBGPU_COMPRESSED_FORMATS[args.format];
    if (!entry || !this.features.has(entry[1])) {
      this.report_once(`texture:${args.texture_id}:compressed`, `compressed format ${args.format} is not on this device`);
      return;
    }
    const max = this.limits.maxTextureDimension2D;
    const { width, height } = args;
    if (!Number.isSafeInteger(width) || !Number.isSafeInteger(height) || width <= 0 || height <= 0 || width > max || height > max ||
        width % 4 || height % 4) {
      this.report_once(`texture:${args.texture_id}:size`, "a compressed texture's size must be whole 4x4 blocks within the device limit", { width, height });
      return;
    }
    if (!Number.isSafeInteger(layers) || layers <= 0 || layers > this.limits.maxTextureArrayLayers) {
      this.report_once(`texture:${args.texture_id}:layers`, "array texture layer count is invalid or over the device limit");
      return;
    }
    const levels = Math.max(1, Math.min(args.mip_levels >>> 0, makepad_webgpu_mip_levels(width, height)));
    let chain = 0;
    for (let level = 0; level < levels; level++) chain += makepad_webgpu_block_bytes(width >> level, height >> level);
    // Layers are equal chains (a stride of the source's length over the layers).
    const bytes = this.wasm_range(args.data, 1, true);
    const stride = bytes / layers;
    if (bytes < 0 || args.data.ptr === 0 || !Number.isSafeInteger(stride) || stride < chain) {
      this.report_once(`texture:${args.texture_id}:source`, "compressed source is not equal chains of its mip levels or is outside Wasm memory", { required_bytes: chain * layers });
      return;
    }
    const record = this.texture_for_upload(args.texture_id, {
      kind: `${entry[0]}x${layers}:${view_dimension}`,
      format: entry[0],
      width,
      height,
      layers,
      view_dimension,
      mip_levels: levels,
      bytes: chain * layers,
    });
    for (let layer = 0; layer < layers; layer++) {
      let offset = args.data.ptr + layer * stride;
      for (let level = 0; level < levels; level++) {
        const w = Math.max(1, width >> level);
        const h = Math.max(1, height >> level);
        const len = makepad_webgpu_block_bytes(w, h);
        const block_w = Math.ceil(w / 4);
        const block_h = Math.ceil(h / 4);
        this.write_texture(record, 0, 0, layer, block_w * 4, block_h * 4, 1, offset, block_w * 16, len, level, block_h);
        offset += len;
      }
    }
  }

  FromWasmAllocTextureCompressed2D(args) {
    this.alloc_compressed(args, 1, "2d");
  }

  FromWasmAllocTextureCompressedArray(args) {
    this.alloc_compressed(args, args && args.layers, "2d-array");
  }

  // A region of a volume (3D) texture from its whole CPU image (rows, then slices): made (or
  // made again at another size or format) and written at x, y, z.
  FromWasmAllocTextureVolume(args) {
    if (this.context_lost || !args || !makepad_webgpu_id(args.texture_id)) return;
    const entry = MAKEPAD_WEBGPU_VOLUME_FORMATS[args.format];
    const max = this.limits.maxTextureDimension3D || 0;
    const { width, height, depth } = args;
    const sized = (n) => Number.isSafeInteger(n) && n > 0 && n <= max;
    if (!entry || !sized(width) || !sized(height) || !sized(depth)) {
      this.report_once(`texture:${args.texture_id}:volume`, "volume format or size is not on this device", { width, height, depth, max });
      return;
    }
    const { x, y, z, region_width: rw, region_height: rh, region_depth: rd } = args;
    const inside = (o, n, total) => Number.isSafeInteger(o) && Number.isSafeInteger(n) && o >= 0 && n > 0 && o + n <= total;
    if (!inside(x, rw, width) || !inside(y, rh, height) || !inside(z, rd, depth)) {
      this.report_once(`texture:${args.texture_id}:region`, "volume region is outside the volume", args);
      return;
    }
    const bpp = entry[1];
    const bytes = this.wasm_range(args.data, 1, true);
    if (bytes < 0 || args.data.ptr === 0 || bytes < width * height * depth * bpp) {
      this.report_once(`texture:${args.texture_id}:source`, "volume source is shorter than the volume or outside Wasm memory");
      return;
    }
    const record = this.texture_for_upload(args.texture_id, {
      kind: `volume-${entry[0]}x${depth}`,
      format: entry[0],
      width,
      height,
      layers: depth,
      dimension: "3d",
      view_dimension: "3d",
      texel_bytes: bpp,
    });
    const row = width * bpp;
    const start = ((z * height + y) * width + x) * bpp;
    this.write_texture(record, x, y, z, rw, rh, rd, args.data.ptr + start, row,
      ((rd - 1) * height + (rh - 1)) * row + rw * bpp, 0, height);
  }

  // A video frame (`<video>`, VideoFrame or ImageBitmap) into texture `texture_id` (rgba8unorm,
  // made again at another size) by copyExternalImageToTexture; the caller closes the frame.
  upload_external_image(texture_id, source, width, height) {
    if (this.context_lost || !source) return false;
    const max = this.limits.maxTextureDimension2D;
    if (!makepad_webgpu_id(texture_id) || !Number.isSafeInteger(width) || !Number.isSafeInteger(height) ||
        width <= 0 || height <= 0 || width > max || height > max) {
      this.report_once(`texture:${texture_id}:external-size`, "video frame id or size is invalid or over the device limit", { width, height, max });
      return false;
    }
    const record = this.texture_for_upload(texture_id, {
      kind: "external",
      format: "rgba8unorm",
      width,
      height,
      view_dimension: "2d",
      external: true,
    });
    this.ensure_no_open_encoder();
    try {
      this.queue.copyExternalImageToTexture({ source }, { texture: record.texture }, { width, height });
    } catch (error) {
      this.report_once(`texture:${texture_id}:external`, `a video frame did not copy: ${makepad_webgpu_message(error)}`);
      return false;
    }
    this.stats.external_copies += 1;
    return true;
  }

  mip_pipeline(format) {
    let pipeline = this.mip_pipelines.get(format);
    if (!pipeline) {
      const module = this.device.createShaderModule({ label: "makepad mipmaps", code: MAKEPAD_WEBGPU_MIP_WGSL });
      pipeline = this.device.createRenderPipeline({
        label: `makepad mipmaps ${format}`,
        layout: "auto",
        vertex: { module },
        fragment: { module, targets: [{ format }] },
        primitive: { topology: "triangle-list" },
      });
      this.mip_pipelines.set(format, pipeline);
    }
    return pipeline;
  }

  // Each level drawn from the one above it, layer by layer, ahead of the pass that samples it.
  generate_mipmaps(encoder, record) {
    const pipeline = this.mip_pipeline(record.format);
    const layout = pipeline.getBindGroupLayout(0);
    const sampler = this.sampler_for(1, 1, false, 1, true);
    for (let layer = 0; layer < record.layers; layer++) {
      const level_view = (level) => record.texture.createView({
        dimension: "2d", baseMipLevel: level, mipLevelCount: 1, baseArrayLayer: layer, arrayLayerCount: 1,
      });
      for (let level = 1; level < record.mip_levels; level++) {
        const bind_group = this.create_bind_group({
          layout,
          entries: [{ binding: 0, resource: level_view(level - 1) }, { binding: 1, resource: sampler }],
        });
        const pass = encoder.beginRenderPass({
          label: "makepad mipmap",
          colorAttachments: [{ view: level_view(level), loadOp: "clear", clearValue: { r: 0, g: 0, b: 0, a: 0 }, storeOp: "store" }],
        });
        pass.setPipeline(pipeline);
        pass.setBindGroup(0, bind_group);
        pass.draw(3);
        pass.end();
      }
    }
  }

  // Samplers are shared by their state. `filtering` is the binding's type: a non-filtering
  // binding takes nearest filters only; anisotropy needs every filter linear.
  sampler_for(filter, address, compare, anisotropy, filtering) {
    const linear = filter === 1 && filtering;
    const max_anisotropy = linear ? Math.max(1, Math.min(16, anisotropy | 0)) : 1;
    const key = `${linear ? 1 : 0}:${filtering ? 1 : 0}:${address}:${compare ? 1 : 0}:${max_anisotropy}`;
    let sampler = this.samplers.get(key);
    if (!sampler) {
      const mode = MAKEPAD_WEBGPU_ADDRESS_MODES[address] || "clamp-to-edge";
      const desc = {
        addressModeU: mode,
        addressModeV: mode,
        addressModeW: mode,
        magFilter: linear ? "linear" : "nearest",
        minFilter: linear ? "linear" : "nearest",
        mipmapFilter: filtering ? "linear" : "nearest",
      };
      if (compare) desc.compare = "less-equal";
      if (max_anisotropy > 1) desc.maxAnisotropy = max_anisotropy;
      sampler = this.device.createSampler(desc);
      this.samplers.set(key, sampler);
    }
    return sampler;
  }

  // What an unbound texture slot samples: zeros, and for depth the far plane (1.0), so a
  // depth test or compare against it never occludes (WebGL2's unbound sampler is 0x0 there).
  fallback_texture(dim, depth) {
    const key = `${dim}:${depth ? 1 : 0}`;
    let record = this.fallback_textures.get(key);
    if (!record) {
      const layers = dim === "cube" || dim === "cube-array" ? 6 : 1;
      const texture = this.device.createTexture({
        label: `makepad empty ${key}`,
        size: { width: 1, height: 1, depthOrArrayLayers: layers },
        dimension: dim === "3d" ? "3d" : "2d",
        format: depth ? "depth32float" : "rgba8unorm",
        usage: MAKEPAD_WEBGPU_TEXTURE_BINDING | (depth ? MAKEPAD_WEBGPU_RENDER_ATTACHMENT : MAKEPAD_WEBGPU_TEXTURE_COPY_DST),
      });
      if (depth) {
        // Its own submit, ahead of the frame's encoder that samples it.
        const encoder = this.device.createCommandEncoder({ label: "makepad empty depth" });
        for (let layer = 0; layer < layers; layer++) {
          encoder.beginRenderPass({
            colorAttachments: [],
            depthStencilAttachment: {
              view: texture.createView({ dimension: "2d", baseArrayLayer: layer, arrayLayerCount: 1 }),
              depthClearValue: 1,
              depthLoadOp: "clear",
              depthStoreOp: "store",
            },
          }).end();
        }
        this.queue.submit([encoder.finish()]);
      }
      record = { uid: this.next_uid++, texture, view: texture.createView({ dimension: dim }), view_dimension: dim, depth, filterable: !depth };
      this.fallback_textures.set(key, record);
    }
    return record;
  }

  // --- shaders and pipelines ---

  // Rust counts each compile until it hears it is done (ToWasmWebGLShadersDone, failed or
  // not); the dones of a moment go as one message.
  shader_done() {
    this.shaders_done += 1;
    if (this.shaders_done_scheduled) return;
    this.shaders_done_scheduled = true;
    const generation = this.device_generation;
    queueMicrotask(() => {
      this.shaders_done_scheduled = false;
      const count = this.shaders_done;
      this.shaders_done = 0;
      const page = this.page;
      if (!count || generation !== this.device_generation || this.context_lost || page.wasm == null) return;
      page.to_wasm.ToWasmWebGLShadersDone({ count, waited: 0 });
      page.do_wasm_pump();
    });
  }

  fail_shader(shader, reason) {
    if (shader.failed) return;
    shader.failed = true;
    makepad_page_console.error(`makepad: WebGPU shader ${shader.name} failed: ${reason}`);
    makepad_webgpu_report_issue("webgpu.shader", { name: shader.name, reason: String(reason).slice(0, 2000) });
    if (!this.drew_frame) this.check_wgsl_rejected(shader);
  }

  // A shader that failed before any frame drew: when the browser's WGSL compiler rejected its
  // module (getCompilationInfo errors: a browser whose WGSL differs from the one the shaders
  // were checked on), the page may leave WebGPU for the tab session (web.js
  // webgpu_rejected_wgsl). Any other failure is the shader's own.
  async check_wgsl_rejected(shader) {
    const errors = await this.compile_errors(shader);
    if (!errors.length || typeof this.page.webgpu_rejected_wgsl !== "function") return;
    const first = errors[0];
    this.page.webgpu_rejected_wgsl(`shader ${shader.name} ${first.lineNum}:${first.linePos} ${first.message}`);
  }

  // A GLSL program on a WebGPU page (the app compiled for the other API): it never draws.
  FromWasmCompileWebGLShader(args) {
    if (this.context_lost) return;
    this.report_once(`glsl:${args && args.shader_name}`, `cannot draw the GLSL shader ${args && args.shader_name}`);
    this.shader_done();
  }

  // The shader's layout entries and resource plan from its binding table (shader_ir_wgsl.rs):
  // the standard uniforms at @group(0) binding = kind, the instances at @group(1) binding 0,
  // the rest in the resource group. A message, or null.
  prepare_shader(shader, args) {
    const bindings = args.bindings || {};
    const group = bindings.resource_group >>> 0;
    if (group < 2) return `resource group ${group} overlaps the uniform or instance group`;
    if (bindings.has_instance_buffer && (bindings.instance_group !== 1 || bindings.instance_binding !== 0)) {
      return `instances at @group(${bindings.instance_group}) @binding(${bindings.instance_binding}), not @group(1) @binding(0)`;
    }
    if (args.uses_f16 && !this.features.has("shader-f16")) return "the shader enables f16 and the device has no shader-f16";
    const entries = [];
    const plan = [];
    for (const u of bindings.uniforms || []) {
      if (u.kind <= 4) {
        if (u.group !== 0 || u.binding !== u.kind) return `uniform ${u.name} at @group(${u.group}) @binding(${u.binding})`;
        continue;
      }
      if (u.group !== group) return `uniform ${u.name} outside the resource group`;
      entries.push({ binding: u.binding, visibility: MAKEPAD_WEBGPU_DRAW_STAGES, buffer: { type: "uniform", minBindingSize: 0 } });
      plan.push({ type: MAKEPAD_WEBGPU_RESOURCE_UNIFORM, binding: u.binding, name: u.name, size: Math.max(16, Math.ceil((u.std140_size || 0) / 16) * 16), current: null });
    }
    for (const t of bindings.textures || []) {
      if (t.group !== group) return `texture @binding(${t.binding}) outside the resource group`;
      const dim = MAKEPAD_WEBGPU_TEXTURE_DIMS[t.dim] || "2d";
      entries.push({
        binding: t.binding,
        visibility: MAKEPAD_WEBGPU_DRAW_STAGES,
        texture: { sampleType: t.depth ? "depth" : t.filterable ? "float" : "unfilterable-float", viewDimension: dim },
      });
      plan.push({
        type: MAKEPAD_WEBGPU_RESOURCE_TEXTURE,
        binding: t.binding,
        slot: t.xr_depth ? -1 : t.slot,
        dim,
        depth: !!t.depth,
        filterable: !!t.filterable,
        current: null,
      });
    }
    for (const s of bindings.samplers || []) {
      if (s.group !== group) return `sampler @binding(${s.binding}) outside the resource group`;
      entries.push({
        binding: s.binding,
        visibility: MAKEPAD_WEBGPU_DRAW_STAGES,
        sampler: { type: s.compare ? "comparison" : s.filtering ? "filtering" : "non-filtering" },
      });
      plan.push({
        type: MAKEPAD_WEBGPU_RESOURCE_SAMPLER,
        binding: s.binding,
        sampler: this.sampler_for(s.filter, s.address, s.compare, s.anisotropy, s.filtering || s.compare),
      });
    }
    for (const b of bindings.storage_buffers || []) {
      if (b.group !== group) return `storage ${b.name} outside the resource group`;
      entries.push({ binding: b.binding, visibility: MAKEPAD_WEBGPU_DRAW_STAGES, buffer: { type: "read-only-storage" } });
      plan.push({ type: MAKEPAD_WEBGPU_RESOURCE_STORAGE, binding: b.binding });
    }
    const attributes = (args.geom_attribs || []).map((attr, i) => {
      const location = Number(String(attr.name).slice(String(attr.name).lastIndexOf("_") + 1));
      return {
        shaderLocation: Number.isInteger(location) ? location : i,
        offset: attr.offset,
        format: MAKEPAD_WEBGPU_VERTEX_FORMATS[attr.size - 1] || "uint32x4",
      };
    });
    shader.vertex_buffers = attributes.length
      ? [{ arrayStride: args.geom_attribs[0].stride, stepMode: "vertex", attributes }]
      : [];
    shader.resource_group = group;
    shader.layout_entries = entries;
    shader.plan = plan;
    shader.key_scratch = [];
    shader.last_key = [];
    return null;
  }

  compile_webgpu_shader(args) {
    if (this.context_lost || !args || !makepad_webgpu_id(args.shader_id)) return;
    if (args.prewarm) this.prewarm_shaders.set(args.shader_id, args);
    else this.build_shader(args, true);
  }

  // A draw needs a shader sent with `prewarm`: Rust counts it from here on.
  use_webgpu_shader(args) {
    if (this.context_lost || !args) return;
    const waiting = this.prewarm_shaders.get(args.shader_id);
    if (waiting) {
      this.prewarm_shaders.delete(args.shader_id);
      this.build_shader(waiting, true);
      return;
    }
    const shader = this.shaders[args.shader_id];
    if (!shader || shader.ready || shader.failed) {
      this.shader_done();
    } else if (!shader.awaited) {
      shader.awaited = true;
      this.awaited_shaders += 1;
    }
  }

  // Builds what no draw waits for, one shader at a time, from the first frame on and while no
  // draw waits for a compile.
  async prewarm() {
    if (this.prewarm_run || !this.drew_frame) return;
    const run = this.prewarm_run = {};
    while (this.prewarm_run === run && !this.context_lost && !this.awaited_shaders) {
      // A shader's other variants come before the next shader: a first draw in the middle of the
      // run finds all of them, or none and waits for just what it needs.
      const shader = this.prewarm_variants.shift();
      if (shader) {
        await this.warm_variants(shader);
        shader.code = null;
        continue;
      }
      const [args] = this.prewarm_shaders.values();
      if (!args) break;
      this.prewarm_shaders.delete(args.shader_id);
      await this.build_shader(args, false);
    }
    if (this.prewarm_run !== run) return;
    this.prewarm_run = null;
    if (!this.awaited_shaders) this.close_builder();
  }

  // A pipeline no draw waits for is built by the worker first, and so is one that a draw waits
  // for while the worker runs.
  build_pipeline(shader, desc, awaited) {
    const make = () => this.device.createRenderPipelineAsync(desc);
    if (!this.builder && !awaited) this.open_builder();
    const builder = this.builder;
    if (!builder) return make();
    return new Promise((resolve) => {
      const id = builder.next_id++;
      builder.jobs.set(id, resolve);
      if (builder.jobs.size === 1) this.watch_builder(builder);
      const { label, vertex: { buffers }, fragment: { targets }, primitive, depthStencil } = desc;
      builder.worker.postMessage({
        id, gpu: this.builder_gpu, code: shader.code, groups: shader.layout_groups,
        desc: { label, vertex: { buffers }, fragment: { targets }, primitive, depthStencil },
      });
    }).then(make);
  }

  open_builder() {
    if (this.builder_refused || typeof window.Worker !== "function") return;
    const url = URL.createObjectURL(new Blob([MAKEPAD_WEBGPU_BUILDER], { type: "text/javascript" }));
    try {
      const worker = new window.Worker(url, { name: "makepad-webgpu-builder" });
      const builder = this.builder = { worker, url, jobs: new Map(), next_id: 0, timer: 0 };
      worker.onmessage = ({ data: id }) => {
        const resolve = builder.jobs.get(id);
        builder.jobs.delete(id);
        this.watch_builder(builder);
        if (resolve) resolve();
      };
      worker.onerror = () => this.refuse_builder(builder);
    } catch (_error) {
      URL.revokeObjectURL(url);
      this.builder_refused = true;
    }
  }

  watch_builder(builder) {
    clearTimeout(builder.timer);
    if (builder.jobs.size) builder.timer = setTimeout(() => this.refuse_builder(builder), MAKEPAD_WEBGPU_BUILDER_TIMEOUT_MS);
  }

  // No worker here, or one that does not answer: the page builds by itself from now on.
  refuse_builder(builder) {
    if (this.builder !== builder) return;
    this.builder_refused = true;
    this.close_builder();
  }

  close_builder() {
    const builder = this.builder;
    if (!builder) return;
    this.builder = null;
    clearTimeout(builder.timer);
    builder.worker.terminate();
    URL.revokeObjectURL(builder.url);
    for (const resolve of builder.jobs.values()) resolve();
  }

  // The targets a shader's draws go to: the canvas, and texture passes with and without depth.
  // One that writes several targets has no standard pass.
  standard_targets(shader) {
    const format = MAKEPAD_WEBGPU_TARGET_FORMATS[shader.color_format] || this.canvas_format;
    const targets = shader.color_format === 0 && format !== this.canvas_format ? [[this.canvas_format, "depth32float"]] : [];
    targets.push([format, "depth32float"], [format, null]);
    return (shader.outputs === 1 ? targets : targets.slice(0, 1)).map(([color, depth_format]) => (
      { color_formats: [color], depth_format, format_id: this.format_id([color], depth_format) }));
  }

  // The standard variants a ready shader lacks. A draw that needs one before it is there makes
  // it itself (pipeline_variant).
  warm_variants(shader) {
    const made = [];
    for (const state of this.standard_targets(shader)) {
      const key = state.format_id * 1024 + shader.draw_state;
      if (shader.pipelines.has(key)) continue;
      const desc = this.pipeline_descriptor(shader, state.color_formats, state.depth_format, shader.draw_state);
      if (typeof desc === "string") continue;
      this.stats.prewarm_pipelines += 1;
      made.push(this.build_pipeline(shader, desc, false).then((pipeline) => {
        if (!shader.pipelines.has(key)) shader.pipelines.set(key, pipeline);
      }, () => {}));
    }
    return Promise.all(made);
  }

  // Settles once the shader is ready or failed. `awaited`: a draw waits for it, and Rust hears.
  build_shader(args, awaited) {
    const device = this.device;
    const generation = this.device_generation;
    const shader = {
      id: args.shader_id,
      name: String(args.name || `shader ${args.shader_id}`),
      color_format: args.color_format >>> 0,
      blend_op: args.blend_op >>> 0,
      outputs: (args.outputs >>> 0) || 1,
      has_instances: !!(args.bindings && args.bindings.has_instance_buffer),
      instance_stride: (args.instance_slots >>> 0) * 4,
      module: null,
      pipeline_layout: null,
      resource_layout: null,
      pipelines: new Map(),
      bind_groups: new Map(),
      last_bind_group: null,
      custom: [],
      static_bind_group: null,
      draw_state: args.draw_state >>> 0,
      awaited,
      warm: null,
      ready: false,
      failed: false,
    };
    this.shaders[shader.id] = shader;
    if (awaited) this.awaited_shaders += 1;
    let done = false;
    let settle;
    const settled = new Promise((resolve) => { settle = resolve; });
    const current = () => generation === this.device_generation && this.shaders[shader.id] === shader;
    const finish = (failure) => {
      if (done) {
        if (failure && current()) this.fail_shader(shader, failure);
        return;
      }
      done = true;
      settle();
      if (!current()) return;
      if (failure) this.fail_shader(shader, failure);
      else shader.ready = true;
      if (!failure) this.prewarm_variants.push(shader);
      if (!shader.awaited) return;
      this.awaited_shaders -= 1;
      this.shader_done();
      this.prewarm();
    };
    const failure = this.prepare_shader(shader, args);
    if (failure) {
      finish(failure);
      return settled;
    }
    this.push_error_scope();
    try {
      shader.code = String(args.wgsl || "");
      shader.module = device.createShaderModule({ label: shader.name, code: shader.code });
      shader.resource_layout = shader.layout_entries.length
        ? device.createBindGroupLayout({ label: shader.name, entries: shader.layout_entries })
        : this.empty_layout;
      const layouts = [this.uniform_layout, this.instance_layout];
      while (layouts.length < shader.resource_group) layouts.push(this.empty_layout);
      layouts[shader.resource_group] = shader.resource_layout;
      shader.layout_groups = [this.uniform_entries, this.instance_entries];
      while (shader.layout_groups.length < shader.resource_group) shader.layout_groups.push([]);
      shader.layout_groups[shader.resource_group] = shader.layout_entries;
      shader.pipeline_layout = device.createPipelineLayout({ label: shader.name, bindGroupLayouts: layouts });
      if (!shader.layout_entries.length) shader.static_bind_group = this.empty_bind_group;
    } catch (error) {
      this.pop_error_scope();
      finish(makepad_webgpu_message(error));
      return settled;
    }
    this.pop_error_scope().then((error) => {
      if (error) finish(error.message);
    });
    // Rust sends the compile (or the first use) just before the draws of a pass. While the
    // shader is pending, warm each distinct layout and draw state it meets
    // (e.g. HDR and MRT, with and without culling) before requesting repaint.
    let pending = 0;
    shader.warm = (state, bits) => {
      if (!current() || done) return;
      try {
        const key = state.format_id * 1024 + bits;
        if (shader.pipelines.has(key)) return;
        const desc = this.pipeline_descriptor(shader, state.color_formats, state.depth_format, bits);
        if (typeof desc === "string") return finish(desc);
        shader.pipelines.set(key, null);
        pending += 1;
        this.stats[shader.awaited ? "create_pipeline" : "prewarm_pipelines"] += 1;
        this.build_pipeline(shader, desc, shader.awaited).then((pipeline) => {
          if (current()) shader.pipelines.set(key, pipeline);
          if (--pending === 0) {
            shader.warm = null;
            finish(null);
          }
        }, (error) => {
          shader.warm = null;
          this.compile_messages(shader).then((messages) => finish(`${makepad_webgpu_message(error)}${messages}`));
        });
      } catch (error) {
        finish(makepad_webgpu_message(error));
      }
    };
    const standard = () => shader.warm?.(this.standard_targets(shader)[0], shader.draw_state);
    // A culled draw still owes Rust a reply.
    if (awaited && this.pass_state) queueMicrotask(() => {
      if (!shader.pipelines.size) standard();
    });
    else standard();
    return settled;
  }

  // The module's compile errors (getCompilationInfo), the first 8.
  async compile_errors(shader) {
    try {
      const info = shader.module && typeof shader.module.getCompilationInfo === "function"
        ? await shader.module.getCompilationInfo()
        : null;
      return info ? info.messages.filter((m) => m.type === "error").slice(0, 8) : [];
    } catch (_error) {
      return [];
    }
  }

  // The module's compile errors, for a failure report.
  async compile_messages(shader) {
    const errors = await this.compile_errors(shader);
    return errors.map((m) => `\n  ${m.lineNum}:${m.linePos} ${m.message}`).join("");
  }

  blendable(format) {
    return (format !== "r32float" && format !== "rg32float" && format !== "rgba32float") ||
      this.features.has("float32-blendable");
  }

  // The pipeline of `shader` for a pass's targets and a draw's state bits (pipeline_bits), or a
  // message when the targets cannot take it.
  pipeline_descriptor(shader, color_formats, depth_format, bits) {
    const blend = makepad_webgpu_blend(!!(bits & 4), !!(bits & 16), !!(bits & 8));
    const targets = [];
    for (let i = 0; i < color_formats.length; i++) {
      const format = color_formats[i];
      if (!(shader.outputs & (1 << i))) {
        targets.push({ format, writeMask: 0 });
        continue;
      }
      if (blend && !this.blendable(format)) return `blending into a ${format} target needs float32-blendable`;
      targets.push(blend ? { format, blend } : { format });
    }
    const cull = bits >> 5;
    const desc = {
      label: shader.name,
      layout: shader.pipeline_layout,
      vertex: { module: shader.module, buffers: shader.vertex_buffers },
      fragment: { module: shader.module, targets },
      primitive: { topology: "triangle-list", cullMode: cull === 0 ? "none" : cull === 2 ? "front" : "back", frontFace: "ccw" },
    };
    if (depth_format) {
      // web_gl.js: depth test always on, LEQUAL or GREATER, depth mask per draw.
      desc.depthStencil = {
        format: depth_format,
        depthWriteEnabled: !!(bits & 1),
        depthCompare: bits & 2 ? "greater" : "less-equal",
      };
    }
    return desc;
  }

  // A variant a pass or draw state first needs: made at once (the GPU process builds it ahead
  // of the draw that uses it, no frame goes without the draw). Initial variants were made
  // asynchronously while the shader compiled.
  pipeline_variant(shader, state, bits, key) {
    const desc = this.pipeline_descriptor(shader, state.color_formats, state.depth_format, bits);
    if (typeof desc === "string") {
      shader.pipelines.set(key, null);
      this.report_once(`pipeline:${shader.name}:${desc}`, `shader ${shader.name}: ${desc}`);
      return null;
    }
    const generation = this.device_generation;
    this.push_error_scope();
    const pipeline = this.device.createRenderPipeline(desc);
    this.stats.create_pipeline += 1;
    this.pop_error_scope().then((error) => {
      if (error && generation === this.device_generation && this.shaders[shader.id] === shader) {
        shader.pipelines.set(key, null);
        this.fail_shader(shader, error.message);
      }
    });
    shader.pipelines.set(key, pipeline);
    return pipeline;
  }

  // --- draws ---

  // The texture a draw binds for `entry`, or null when the draw must not run.
  binding_texture(entry, textures) {
    if (entry.slot < 0) return this.fallback_texture(entry.dim, entry.depth);
    const texture_id = textures ? textures[entry.slot] : undefined;
    if (texture_id === undefined || texture_id === null) return this.fallback_texture(entry.dim, entry.depth);
    if (!makepad_webgpu_id(texture_id)) {
      this.report_once(`draw-texture:${entry.slot}:id`, `texture ${entry.slot} has an invalid id`);
      return null;
    }
    const record = this.textures[texture_id];
    if (!record) return this.fallback_texture(entry.dim, entry.depth);
    const compatible = record.view_dimension === entry.dim &&
      (record.depth ? entry.depth || !entry.filterable : !entry.depth && (record.filterable || !entry.filterable));
    if (!compatible) {
      this.report_once(`draw-texture:${texture_id}:kind`, `texture ${texture_id} (${record.format} ${record.view_dimension}) does not fit a ${entry.dim}${entry.depth ? " depth" : ""} binding`);
      return null;
    }
    const targets = this.pass_state && this.pass_state.targets;
    if (targets && targets.has(record)) {
      this.report_once(`draw-texture:${texture_id}:target`, `texture ${texture_id} is an active render target`);
      return null;
    }
    return record;
  }

  // The draw's own uniform block `entry`: a buffer per contents (generation), written when
  // made, so no queue write lands under the open pass.
  binding_uniform(shader, entry, inputs, index) {
    let input = null;
    if (inputs) {
      for (const candidate of inputs) {
        if (candidate.block_name === entry.name || candidate.block_name === `${entry.name}_Uniforms`) {
          input = candidate;
          break;
        }
      }
      if (!input && inputs.length > index) input = inputs[index];
    }
    let held = shader.custom[entry.binding];
    if (!held) held = shader.custom[entry.binding] = { record: null, lo: -1, hi: -1, len: -1 };
    const lo = input ? input.generation_lo : 0;
    const hi = input ? input.generation_hi : 0;
    const len = input ? this.wasm_range(input.data, 1, true) : 0;
    if (len < 0) return null;
    if (held.record && held.lo === lo && held.hi === hi && held.len === len) return held.record;
    const size = Math.max(entry.size, Math.ceil(len / 16) * 16);
    const buffer = this.device.createBuffer({
      label: `${shader.name} ${entry.name}`,
      size,
      usage: MAKEPAD_WEBGPU_BUFFER_UNIFORM,
      mappedAtCreation: true,
    });
    if (len) new Uint8Array(buffer.getMappedRange(0, size)).set(this.wasm_u8().subarray(input.data.ptr, input.data.ptr + len));
    buffer.unmap();
    if (held.record) this.retire_buffer(held.record);
    held.record = { uid: this.next_uid++, buffer, size };
    makepad_gpu_ledger_set(this.page.gpu_ledger, "buffer", held.record, 0, size);
    held.lo = lo;
    held.hi = hi;
    held.len = len;
    return held.record;
  }

  // The draw's resource group: cached by what it binds (each texture and buffer has its own
  // uid), the shader's last one first. Null when the draw must not run.
  resource_bind_group(shader, args) {
    if (shader.static_bind_group) return shader.static_bind_group;
    const key = shader.key_scratch;
    const last = shader.last_key;
    let n = 0;
    let same = shader.last_bind_group !== null;
    let custom = 0;
    for (const entry of shader.plan) {
      let record;
      if (entry.type === MAKEPAD_WEBGPU_RESOURCE_TEXTURE) {
        record = this.binding_texture(entry, args.textures);
      } else if (entry.type === MAKEPAD_WEBGPU_RESOURCE_UNIFORM) {
        record = this.binding_uniform(shader, entry, args.custom_uniforms, custom++);
      } else {
        continue;
      }
      if (!record) return null;
      entry.current = record;
      if (same && last[n] !== record.uid) same = false;
      key[n++] = record.uid;
    }
    if (same && last.length === n) return shader.last_bind_group;
    key.length = n;
    // Cached under a hash of the uids; a chain holds the rare collisions.
    let hash = n;
    for (let i = 0; i < n; i++) hash = Math.imul(hash ^ key[i], 0x9e3779b1) >>> 0;
    const chain = shader.bind_groups.get(hash);
    let cached = chain;
    while (cached && !makepad_webgpu_same_uids(cached.uids, key, n)) cached = cached.next;
    let bind_group;
    if (cached) {
      bind_group = cached.bind_group;
      shader.bind_groups.delete(hash);
      shader.bind_groups.set(hash, chain);
    } else {
      const entries = [];
      for (const entry of shader.plan) {
        switch (entry.type) {
          case MAKEPAD_WEBGPU_RESOURCE_TEXTURE:
            entries.push({ binding: entry.binding, resource: entry.current.view });
            break;
          case MAKEPAD_WEBGPU_RESOURCE_SAMPLER:
            entries.push({ binding: entry.binding, resource: entry.sampler });
            break;
          case MAKEPAD_WEBGPU_RESOURCE_UNIFORM:
            entries.push({ binding: entry.binding, resource: { buffer: entry.current.buffer } });
            break;
          default:
            entries.push({ binding: entry.binding, resource: { buffer: this.dummy_storage.buffer } });
        }
      }
      bind_group = this.create_bind_group({ label: shader.name, layout: shader.resource_layout, entries });
      if (!chain && shader.bind_groups.size >= MAKEPAD_WEBGPU_BIND_GROUPS_PER_SHADER) {
        shader.bind_groups.delete(shader.bind_groups.keys().next().value);
      }
      shader.bind_groups.delete(hash);
      shader.bind_groups.set(hash, { uids: key.slice(0, n), bind_group, next: chain || null });
    }
    last.length = n;
    for (let i = 0; i < n; i++) last[i] = key[i];
    shader.last_bind_group = bind_group;
    return bind_group;
  }

  FromWasmDrawCall(args) {
    if (this.context_lost) return;
    if (!args || !makepad_webgpu_id(args.shader_id) || !makepad_webgpu_id(args.vao_id)) {
      this.report_once("draw:ids", "draw shader/buffer ids are not nonnegative safe integers", args);
      return;
    }
    const ranges = args.instance_ranges;
    if (!Array.isArray(ranges) || ranges.length === 0) return;
    const shader = this.shaders[args.shader_id];
    if (!shader) {
      this.report_once(`draw:${args.shader_id}:shader`, `shader ${args.shader_id} is missing`);
      return;
    }
    if (shader.failed) return;
    const state = this.pass_state;
    if (!state) return;
    const bits = (args.depth_write ? 1 : 0) | (args.depth_test_greater ? 2 : 0) | (args.alpha_blend ? 4 : 0) |
      (args.blend_max ? 8 : 0) | (args.blend_add ? 16 : 0) | ((args.cull_mode >>> 0) & 3) << 5;
    if (!shader.ready) {
      shader.warm?.(state, bits);
      return;
    }
    const binding = this.draw_bindings[args.vao_id];
    if (!binding) {
      this.report_once(`draw:${args.vao_id}:buffers`, "the draw's buffers are missing", { shader: shader.name });
      return;
    }
    const geometry = this.array_buffers[binding.geom_vb_id];
    if (shader.vertex_buffers.length && !(geometry && geometry.valid && geometry.byte_length)) {
      this.report_once(`draw:${args.vao_id}:geometry`, "geometry buffer is missing or empty", { shader: shader.name });
      return;
    }
    const index = this.index_buffers[binding.geom_ib_id];
    if (!index || !index.valid || index.index_width !== args.index_width) {
      this.report_once(`draw:${args.vao_id}:index`, "index buffer is missing or has another width", { shader: shader.name });
      return;
    }
    let first_row = 0;
    let rows = Number.MAX_SAFE_INTEGER;
    let instance_bind_group = this.dummy_instance_bind_group;
    if (shader.has_instances) {
      const slab = this.instance_slabs.get(binding.slab_slot);
      if (!slab || !slab.valid || slab.backing_generation !== binding.backing_generation) {
        this.report_once(`draw:${args.vao_id}:slab`, "instance slab backing is missing or invalid", { shader: shader.name });
        return;
      }
      const written = slab.regions.get(binding.region.index);
      if (!written || written.gen !== binding.region.gen || written.byte_off !== binding.byte_off || written.byte_len !== binding.byte_len) {
        this.report_once(`draw:${args.vao_id}:region`, "instance region is missing or has a different extent", { shader: shader.name });
        return;
      }
      const stride = shader.instance_stride;
      const bytes = written.byte_off + written.byte_len - binding.instance_start;
      if (!stride || bytes % stride || binding.instance_start % stride) {
        this.report_once(`draw:${args.vao_id}:rows`, "instance buffer contains a partial record", { shader: shader.name });
        return;
      }
      first_row = binding.instance_start / stride;
      rows = bytes / stride;
      instance_bind_group = slab.bind_group;
    }
    for (const range of ranges) {
      if (!range || !makepad_webgpu_is_u32(range.first) || !(range.count > 0) || range.first + range.count > rows) {
        this.report_once(`draw:${args.vao_id}:range`, "instance range is outside the resident rows", { shader: shader.name, rows });
        return;
      }
    }
    const offsets = this.dyn_offsets_u32;
    const pass_off = this.uniform_offset(args.pass_uniforms);
    const list_off = this.uniform_offset(args.draw_list_uniforms);
    const call_off = this.uniform_offset(args.draw_call_uniforms);
    const user_off = this.uniform_offset(args.user_uniforms);
    const live_off = this.uniform_offset(args.live_uniforms);
    if (pass_off < 0 || list_off < 0 || call_off < 0 || user_off < 0 || live_off < 0) {
      this.report_once(`draw:${shader.name}:uniforms`, "a uniform range is outside the frame's uniform stream", { shader: shader.name });
      return;
    }
    const key = state.format_id * 1024 + bits;
    let pipeline = shader.pipelines.get(key);
    if (pipeline === undefined) pipeline = this.pipeline_variant(shader, state, bits, key);
    if (!pipeline) return;
    const resources = this.resource_bind_group(shader, args);
    if (!resources) return;
    const scissor = this.scissor_scratch;
    if (args.scissor && !makepad_webgpu_scissor(args.scissor, state.scale_x, state.scale_y, state.width, state.height, scissor)) {
      return;
    }
    if (!this.pass) this.open_pass();
    const pass = this.pass;
    // Pass state the encoder already holds is not set again.
    const held = state.scissor;
    if (args.scissor) {
      if (!state.scissored || held[0] !== scissor[0] || held[1] !== scissor[1] || held[2] !== scissor[2] || held[3] !== scissor[3]) {
        pass.setScissorRect(scissor[0], scissor[1], scissor[2], scissor[3]);
        held[0] = scissor[0];
        held[1] = scissor[1];
        held[2] = scissor[2];
        held[3] = scissor[3];
        state.scissored = true;
      }
    } else if (state.scissored) {
      pass.setScissorRect(0, 0, state.width, state.height);
      state.scissored = false;
    }
    if (state.pipeline !== pipeline) {
      pass.setPipeline(pipeline);
      state.pipeline = pipeline;
    }
    const uniform_group = this.uniform_stream.bind_group;
    const bound = state.offsets;
    if (state.uniform_group !== uniform_group || bound[0] !== pass_off || bound[1] !== list_off ||
      bound[2] !== call_off || bound[3] !== user_off || bound[4] !== live_off) {
      offsets[0] = bound[0] = pass_off;
      offsets[1] = bound[1] = list_off;
      offsets[2] = bound[2] = call_off;
      offsets[3] = bound[3] = user_off;
      offsets[4] = bound[4] = live_off;
      pass.setBindGroup(0, uniform_group, offsets, 0, 5);
      state.uniform_group = uniform_group;
    }
    if (state.instance_group !== instance_bind_group) {
      pass.setBindGroup(1, instance_bind_group);
      state.instance_group = instance_bind_group;
    }
    if (state.resource_group !== resources) {
      pass.setBindGroup(shader.resource_group, resources);
      state.resource_group = resources;
    }
    if (shader.vertex_buffers.length && state.vertex_buffer !== geometry.buffer) {
      pass.setVertexBuffer(0, geometry.buffer);
      state.vertex_buffer = geometry.buffer;
    }
    if (state.index_buffer !== index.buffer || state.index_format !== index.format) {
      pass.setIndexBuffer(index.buffer, index.format);
      state.index_buffer = index.buffer;
      state.index_format = index.format;
    }
    const count = index.length;
    for (const range of ranges) {
      pass.drawIndexed(count, range.count, 0, 0, first_row + range.first);
    }
    state.info.draws += 1;
    this.stats.draws += 1;
  }

  // --- completion and readback ---

  FromWasmPollGpuCompletion(args) {
    // The batch's own work counts: asked inside it, the answer waits for its submit.
    if (this.pump_depth > 0) {
      this.pending_completions.push(args);
      return;
    }
    this.complete_after_submit(args);
  }

  complete_after_submit(args) {
    const page = this.page;
    const generation = this.device_generation;
    const finish = (success) => {
      if (page.wasm == null) return;
      page.to_wasm.ToWasmGpuCompletion({ ...args, success: success && generation === this.device_generation && !this.context_lost });
      page.do_wasm_pump();
    };
    if (this.context_lost) {
      queueMicrotask(() => finish(false));
      return;
    }
    this.queue.onSubmittedWorkDone().then(() => finish(true), () => finish(false));
  }

  // A render target's pixels as rows from the top: RGBA bytes for a BGRA target (web_gl.js has
  // the same reply), a float or single-channel target's own texels (Texture::read_back's bytes
  // a texel); in chunks of at most 256 KiB an animation frame across all captures.
  FromWasmRequestRenderTextureCapture(args) {
    const page = this.page;
    const ticket_lo = args.ticket_lo || 0;
    const ticket_hi = args.ticket_hi || 0;
    if (ticket_lo || ticket_hi) this.readback_api_active = true;
    if (args.register_only) return;
    const send = (error, data = new Uint8Array(0), offset = 0, complete = true, width = 0, height = 0) => {
      if (page.wasm == null || this.context_lost) return;
      page.to_wasm.ToWasmRenderTextureCapture({
        texture_id: args.texture_id, ticket_lo, ticket_hi, width, height, offset, complete, data, error,
      });
      if (this.pump_depth > 0) queueMicrotask(() => page.do_wasm_pump());
      else page.do_wasm_pump();
    };
    if (this.context_lost) return; // the loss already failed every ticket
    const record = this.textures[args.texture_id];
    if (!record || !record.render_target || record.depth) {
      send("render target is not allocated");
      return;
    }
    const width = record.width;
    const height = record.height;
    if ((args.width && args.width !== width) || (args.height && args.height !== height)) {
      send("allocation changed");
      return;
    }
    const texel_bytes = MAKEPAD_WEBGPU_TEXEL_BYTES[record.format];
    if (!texel_bytes) {
      send(`capture of a ${record.format} target is not supported`);
      return;
    }
    const byte_length = width * height * texel_bytes;
    if (byte_length > 32 * 1024 * 1024 - this.readback_reserved_bytes || this.pending_captures.size >= 256) {
      send("readback capacity exceeded");
      return;
    }
    // Buffer copies take rows of whole 256 bytes.
    const bytes_per_row = Math.ceil(width * texel_bytes / 256) * 256;
    const buffer = this.device.createBuffer({
      label: "makepad capture",
      size: bytes_per_row * height,
      usage: MAKEPAD_WEBGPU_BUFFER_COPY_DST | MAKEPAD_WEBGPU_BUFFER_MAP_READ,
    });
    const capture = {
      buffer, width, height, bytes_per_row, byte_length, row: width * texel_bytes, swizzle: record.format === "bgra8unorm",
      done: false, frame_id: 0, pixels: null, offset: 0, finish: null,
    };
    this.pending_captures.add(capture);
    this.readback_reserved_bytes += byte_length;
    capture.finish = (error) => {
      if (capture.done) return false;
      capture.done = true;
      if (capture.frame_id) window.cancelAnimationFrame(capture.frame_id);
      capture.frame_id = 0;
      this.pending_captures.delete(capture);
      this.readback_reserved_bytes -= byte_length;
      if (capture.buffer) capture.buffer.destroy();
      capture.buffer = null;
      if (error) send(error);
      return true;
    };
    capture.send = send;
    const texture = record.texture;
    const copy = (encoder) => encoder.copyTextureToBuffer(
      { texture },
      { buffer, bytesPerRow: bytes_per_row, rowsPerImage: height },
      { width, height },
    );
    // A copy cannot go inside a pass: it follows the open one (the target's pixels so far).
    if (this.pass) this.after_pass.push(copy);
    else copy(this.ensure_encoder());
    this.captures_to_map.push(capture);
    if (this.pump_depth === 0) {
      this.submit_encoder();
      this.captures_to_map.length = 0;
      this.map_capture(capture);
    }
  }

  map_capture(capture) {
    const buffer = capture.buffer;
    if (!buffer || capture.done) return;
    buffer.mapAsync(MAKEPAD_WEBGPU_MAP_READ).then(() => {
      if (capture.done) return;
      const mapped = new Uint8Array(buffer.getMappedRange());
      const pixels = new Uint8Array(capture.byte_length);
      const row = capture.row;
      for (let y = 0; y < capture.height; y++) {
        const src = y * capture.bytes_per_row;
        const dst = y * row;
        if (!capture.swizzle) {
          pixels.set(mapped.subarray(src, src + row), dst);
          continue;
        }
        for (let x = 0; x < row; x += 4) {
          pixels[dst + x] = mapped[src + x + 2];
          pixels[dst + x + 1] = mapped[src + x + 1];
          pixels[dst + x + 2] = mapped[src + x];
          pixels[dst + x + 3] = mapped[src + x + 3];
        }
      }
      buffer.unmap();
      buffer.destroy();
      capture.buffer = null;
      capture.pixels = pixels;
      capture.frame_id = window.requestAnimationFrame((time) => this.deliver_capture(capture, time));
    }, (error) => capture.finish(`WebGPU readback failed: ${makepad_webgpu_message(error)}`));
  }

  deliver_capture(capture, frame_time) {
    capture.frame_id = 0;
    if (capture.done) return;
    if (this.page.wasm == null) {
      capture.finish();
      return;
    }
    // One budget across every capture, not one per ticket.
    if (this.readback_copy_frame !== frame_time) {
      this.readback_copy_frame = frame_time;
      this.readback_copy_bytes = 0;
    }
    const count = Math.min(capture.byte_length - capture.offset, 256 * 1024 - this.readback_copy_bytes);
    if (count > 0) {
      const start = capture.offset;
      const data = capture.pixels.slice(start, start + count);
      capture.offset += count;
      this.readback_copy_bytes += count;
      const complete = capture.offset === capture.byte_length;
      if (complete && !capture.finish()) return;
      capture.send("", data, start, complete, capture.width, capture.height);
      if (complete) return;
    }
    capture.frame_id = window.requestAnimationFrame((time) => this.deliver_capture(capture, time));
  }

  // The loss ends every readback: their tickets fail as device lost (web_gl.js does the same).
  fail_captures() {
    for (const capture of this.pending_captures) {
      capture.done = true;
      if (capture.frame_id) window.cancelAnimationFrame(capture.frame_id);
      capture.frame_id = 0;
    }
    this.pending_captures.clear();
    this.readback_reserved_bytes = 0;
    const page = this.page;
    if (this.readback_api_active && page.to_wasm && page.to_wasm.ToWasmRenderTextureCapture) {
      page.to_wasm.ToWasmRenderTextureCapture({
        texture_id: 0, ticket_lo: 0xffffffff, ticket_hi: 0xffffffff,
        width: 0, height: 0, offset: 0, complete: true,
        data: new Uint8Array(0), error: "device lost",
      });
      queueMicrotask(() => page.do_wasm_pump());
    }
  }
}

WasmWebBrowser.webgpu_driver_factory = (page, choice) => WebGpuDriver.tryCreate(page, choice);
