import { WasmBridge } from "../makepad_wasm_bridge/wasm_bridge.js"
import { MakepadA11y } from "./a11y.js"

// The drawable has no pixel budget of its own: the canvas is the CSS size at
// the device's pixel ratio, bounded only by the device's reported limits
// (MAX_TEXTURE_SIZE, MAX_RENDERBUFFER_SIZE, MAX_VIEWPORT_DIMS) and, on a phone,
// by MAKEPAD_PHONE_MAX_DPR. A page author can still choose a budget
// (`renderpixelbudget`) or a ceiling (`maxdpr`, which a phone honours too) on
// the canvas. Nothing else in the runtime lowers it: an app scales its own
// targets on measured GPU time.
export const MAKEPAD_WEBGL_PIXEL_BUDGET = Infinity;

// A phone's DPR ceiling where its canvas sets no `maxdpr`: a 3x screen draws at 2x, which
// takes 4/9 of the pixels (and of each full-screen target's memory) for a picture the eye
// barely tells apart at arm's length, and keeps the tab further from the OS memory limit.
export const MAKEPAD_PHONE_MAX_DPR = 2.0;

function makepad_positive_number(value, fallback) {
    const number = Number(value);
    return Number.isFinite(number) && number > 0 ? number : fallback;
}

export function makepad_device_pixel_ratio(value) {
    return makepad_positive_number(value, 1.0);
}

// An iPad or a folding Apple device, which Safari presents as a Mac: a Mac has no touch
// screen. `navigator.platform` is deprecated and may be empty, so the user agent counts too.
export function makepad_is_touch_mac(nav) {
    return (nav.maxTouchPoints || 0) > 1
        && (nav.platform === "MacIntel" || /Macintosh/i.test(nav.userAgent || ""));
}

// Whether the in-app (renderstack) soft keyboard is the only text input path: a touch-first
// device (a phone, a tablet, an iPad that reports itself as a Mac), unless the page says
// otherwise with `?vkbd=1|0` or `window.makepadVirtualKeyboard = true|false`. A touch laptop
// with a mouse or trackpad keeps its hardware keyboard path.
export function makepad_use_renderstack_keyboard(win, nav, search) {
    const media = query => typeof win.matchMedia === "function" && win.matchMedia(query).matches;
    const touch_points = nav.maxTouchPoints || 0;
    const coarse = media("(pointer: coarse)");
    const any_fine = media("(any-pointer: fine)");
    const mobile_platform = /Android|iPhone|iPad|iPod|Mobile/i.test(nav.userAgent || "")
        || makepad_is_touch_mac(nav);
    const query_vkbd = new URLSearchParams(search || "").get("vkbd");
    if (query_vkbd === "1" || win.makepadVirtualKeyboard === true) return true;
    if (query_vkbd === "0" || win.makepadVirtualKeyboard === false) return false;
    return (coarse && !any_fine) || (mobile_platform && touch_points > 0);
}

// The media queries that change with a foldable's posture and segments, for its listeners.
export const MAKEPAD_FOLD_MEDIA_QUERIES = [
    "(device-posture: folded)",
    "(horizontal-viewport-segments: 2)",
    "(vertical-viewport-segments: 2)",
];

// A foldable's posture and the parts its fold splits the canvas into (the Device Posture and
// Viewport Segments APIs): `{posture_folded, posture_api_available, viewport_segments}`.
// `canvas` is the canvas's client rect; each segment is `{x, y, width, height}` in CSS px from
// its top-left, clipped to it, and there are none unless the fold crosses it.
// `read_env_segment(column, row)` reads CSS `env(viewport-segment-*)` for a page without
// `window.viewport.segments`. `external` (makepad_fold_state), the fold a host page measured
// for this frame, takes the place of the browser's own: the host sees what a frame cannot (the
// device's posture where the browser reports none, a frame it turned, the person's own split).
export function makepad_measure_fold(win, nav, canvas, read_env_segment, external) {
    const {posture_folded, posture_api_available, viewport_segments: segments} = external || makepad_own_fold(win, nav, read_env_segment);
    const number = value => Number.isFinite(Number(value)) ? Number(value) : NaN;
    const viewport_segments = [];
    for (const segment of segments) {
        const x = number(segment?.x ?? segment?.left), y = number(segment?.y ?? segment?.top);
        const left = Math.max(0, x - canvas.left), top = Math.max(0, y - canvas.top);
        const right = Math.min(canvas.width, x + number(segment?.width) - canvas.left);
        const bottom = Math.min(canvas.height, y + number(segment?.height) - canvas.top);
        if (right > left && bottom > top) viewport_segments.push({x: left, y: top, width: right - left, height: bottom - top});
    }
    return {posture_folded, posture_api_available,
        viewport_segments: viewport_segments.length > 1 ? viewport_segments : []};
}

function makepad_own_fold(win, nav, read_env_segment) {
    const media = query => typeof win.matchMedia === "function" && Boolean(win.matchMedia(query)?.matches);
    const posture_type = nav?.devicePosture?.type;
    const has_posture_type = typeof posture_type === "string";
    const folded_media = media("(device-posture: folded)");
    // Exactly one posture matches where the media feature exists.
    const posture_api_available = has_posture_type || folded_media || media("(device-posture: continuous)");
    const posture_folded = has_posture_type ? posture_type === "folded" : folded_media;
    let segments = win.viewport?.segments;
    if (!Array.isArray(segments)) {
        const columns = media("(horizontal-viewport-segments: 2)");
        const rows = !columns && media("(vertical-viewport-segments: 2)");
        segments = (columns || rows) && typeof read_env_segment === "function"
            ? [[0, 0], columns ? [1, 0] : [0, 1]].map(([column, row]) => read_env_segment(column, row))
            : [];
    }
    return {posture_folded, posture_api_available, viewport_segments: segments};
}

// A host's fold for a frame (set_external_fold): `{posture_folded, posture_api_available,
// viewport_segments: [{x, y, width, height}]}` in CSS px over the frame's viewport, or null.
export function makepad_fold_state(fold) {
    if (!fold || typeof fold !== "object") return null;
    const segments = Array.isArray(fold.viewport_segments) ? fold.viewport_segments : [];
    return {
        posture_folded: fold.posture_folded === true,
        posture_api_available: fold.posture_api_available === true,
        viewport_segments: segments.map(s => ({x: Number(s?.x), y: Number(s?.y), width: Number(s?.width), height: Number(s?.height)})),
    };
}

// The display rotation (WasmWebBrowser.set_display_rotation): the app's picture turned `deg`
// clockwise on its canvas, a quarter turn at a time. The canvas keeps its size and place; the
// app lays out the turned picture (its width is the canvas's height at 90 and 270), draws it
// turned (its window pass's projection and scissors, DisplayRotation in Rust) and hears every
// pointer turned back by the helpers below. Points are CSS px from the canvas's top-left;
// `phys_w` x `phys_h` is the canvas's own (unturned) size.

// The quarter turn nearest `deg`, in degrees clockwise: 0, 90, 180 or 270 (-90 is 270, a half
// rounds up). Anything that is not a finite number is upright.
export function makepad_normalize_display_rotation(deg) {
    const turns = Math.round(Number(deg) / 90);
    return Number.isFinite(turns) ? ((turns % 4 + 4) % 4) * 90 : 0;
}

// The canvas's safe area `{top, right, bottom, left}` as the turned picture's: at 90 the
// picture's top lies along the canvas's right edge, at 270 along its left.
export function makepad_rotate_safe_area_insets(insets, deg) {
    const {top, right, bottom, left} = insets;
    switch (makepad_normalize_display_rotation(deg)) {
        case 90: return {top: right, right: bottom, bottom: left, left: top};
        case 180: return {top: bottom, right: left, bottom: top, left: right};
        case 270: return {top: left, right: top, bottom: right, left: bottom};
        default: return {top, right, bottom, left};
    }
}

// A point on the canvas as the turned picture's (makepad_logical_to_physical_point undoes it).
export function makepad_physical_to_logical_point(x, y, phys_w, phys_h, deg) {
    switch (makepad_normalize_display_rotation(deg)) {
        case 90: return {x: y, y: phys_w - x};
        case 180: return {x: phys_w - x, y: phys_h - y};
        case 270: return {x: phys_h - y, y: x};
        default: return {x, y};
    }
}

// A point of the turned picture on the canvas: at 90 the picture's top-left is the canvas's
// top-right, at 270 its bottom-left.
export function makepad_logical_to_physical_point(x, y, phys_w, phys_h, deg) {
    switch (makepad_normalize_display_rotation(deg)) {
        case 90: return {x: phys_w - y, y: x};
        case 180: return {x: phys_w - x, y: phys_h - y};
        case 270: return {x: y, y: phys_h - x};
        default: return {x, y};
    }
}

// A movement on the canvas (a wheel's scroll, a locked pointer's movement) as the picture's.
export function makepad_physical_to_logical_delta(dx, dy, deg) {
    switch (makepad_normalize_display_rotation(deg)) {
        case 90: return {x: dy, y: -dx};
        case 180: return {x: -dx, y: -dy};
        case 270: return {x: -dy, y: dx};
        default: return {x: dx, y: dy};
    }
}

// A rect `{x, y, width, height}` mapped by `map(x, y)`, one of the point maps above: a quarter
// turn keeps a rect a rect, so its two corners make the other.
export function makepad_turn_rect(rect, map) {
    const a = map(rect.x, rect.y), b = map(rect.x + rect.width, rect.y + rect.height);
    return {x: Math.min(a.x, b.x), y: Math.min(a.y, b.y), width: Math.abs(b.x - a.x), height: Math.abs(b.y - a.y)};
}

// One uniform scale for both axes, lowered only to fit a page's pixel budget and
// the device's limits. At the full scale the drawable is the canvas's own
// device-pixel box: the browser snaps both CSS edges of the canvas to device
// pixels, and a drawable a pixel smaller than that box is stretched over it and
// resampled every frame, which blurs all text at fractional ratios. A lowered
// drawable is floored so it stays within its bounds. The logical size handed to
// the app is the drawable at the scale, so the app's pass is exactly the drawable.
export function makepad_compute_webgl_size(
    width,
    height,
    scale_ceiling,
    limits = {},
    pixel_budget = MAKEPAD_WEBGL_PIXEL_BUDGET,
    left = 0,
    top = 0,
) {
    const css_width = Number.isFinite(Number(width)) && Number(width) > 0
        ? Number(width)
        : 0;
    const css_height = Number.isFinite(Number(height)) && Number(height) > 0
        ? Number(height)
        : 0;
    const max_width = makepad_positive_number(limits.max_width, Number.MAX_SAFE_INTEGER);
    const max_height = makepad_positive_number(limits.max_height, Number.MAX_SAFE_INTEGER);
    const budget = Number(pixel_budget) > 0 ? Number(pixel_budget) : MAKEPAD_WEBGL_PIXEL_BUDGET;
    const requested_scale = Number(scale_ceiling) > 0 ? Number(scale_ceiling) : 1.0;

    if (css_width === 0 || css_height === 0) {
        return {
            logical_width: css_width,
            logical_height: css_height,
            width: 0,
            height: 0,
            scale: requested_scale,
        };
    }

    // Dividing the square roots avoids overflowing width * height for hostile
    // or accidentally enormous inputs.
    const budget_scale = Math.sqrt(budget)
        / Math.sqrt(css_width)
        / Math.sqrt(css_height);
    const scale = Math.min(
        requested_scale,
        budget_scale,
        max_width / css_width,
        max_height / css_height,
    );
    if (!Number.isFinite(scale) || scale <= 0) {
        return {
            logical_width: css_width,
            logical_height: css_height,
            width: 0,
            height: 0,
            scale: 0,
        };
    }

    let physical_width = Math.max(1, Math.min(max_width, Math.floor(css_width * scale)));
    let physical_height = Math.max(1, Math.min(max_height, Math.floor(css_height * scale)));
    if (scale === requested_scale) {
        const rounded_width = Math.max(1, Math.round((left + css_width) * scale) - Math.round(left * scale));
        const rounded_height = Math.max(1, Math.round((top + css_height) * scale) - Math.round(top * scale));
        if (rounded_width <= max_width && rounded_height <= max_height && rounded_width * rounded_height <= budget) {
            physical_width = rounded_width;
            physical_height = rounded_height;
        }
    }
    return {
        logical_width: physical_width / scale,
        logical_height: physical_height / scale,
        width: physical_width,
        height: physical_height,
        scale,
    };
}

// GPU safety. A page may at
// worst lose its own context; it must never queue unbounded GPU work, hold a
// GPU busy for longer than an operating system tolerates, or leak GPU memory
// unnoticed. Nothing here refuses work or stops drawing, and nothing is a
// guessed budget: the bounds come from the browser's own frame pipeline, the
// operating systems' GPU watchdogs and the viewport.
//
// Watchdog: one fence per animation frame.
// - Backpressure: while MAX_FRAMES_IN_FLIGHT frames (the depth of the
//   browser's own swap chain) are unsignalled, the next animation frame
//   waits instead of queueing more work, so queued GPU work never grows with
//   time. The frame is delayed, never dropped.
// - A frame the GPU ran for longer than HUNG_FRAME_MS (half of the
//   shortest operating-system GPU watchdog, Windows' 2 s TDR, after which the
//   driver resets the device for every application) is counted and
//   reported (`hung_frames`, `worst_frame_ms`); the drawable is never
//   changed for it. GPU-bound slowness is the app's to handle (it scales its
//   own targets on measured GPU time).
export const MAKEPAD_GPU_MAX_FRAMES_IN_FLIGHT = 3;
export const MAKEPAD_GPU_HUNG_FRAME_MS = 1000;

// Pages draw with WebGPU where it starts, else with WebGL2 (init_gpu).
export const MAKEPAD_WEBGPU_BY_DEFAULT = true;

// The GPU APIs a build draws with, as the bits `wasm_gpu_backends` returns (to_wasm.rs
// WebGpuBackend::bit).
export const MAKEPAD_GPU_BACKEND_WEBGL2 = 1;
export const MAKEPAD_GPU_BACKEND_WEBGPU = 2;

const makepad_gpu_backend_names = ["webgl2", "webgpu"];

// Which GPU API a page draws with: `{ backend: "webgl2" | "webgpu", reason }`. The build decides
// first (`drawable`, its `wasm_gpu_backends`: one without a shader compiler whose shader pack is
// not WGSL throughout draws WebGL2 only), then the URL (`?backend=webgl2`, `?backend=webgpu`;
// `?gpu=` too), then the page (`window.makepadWebBackend`, which `MAKEPAD_WEB_BACKEND` writes at
// build time, or a `webgl2` attribute on its canvas), then WebXR, whose layers are WebGL: a page
// that can present or is presenting draws with WebGL2, then this tab session (`fell_back`: the
// browser rejected the page's WGSL earlier in it, makepad_webgpu_record_fallback). Otherwise
// WebGPU, and WebGL2 where WebGPU does not start.
export function makepad_gpu_choice({
    search = "",
    drawable = MAKEPAD_GPU_BACKEND_WEBGL2 | MAKEPAD_GPU_BACKEND_WEBGPU,
    page_backend = null,
    canvas_webgl2 = false,
    xr = false,
    fell_back = false,
} = {}) {
    if (!(drawable & MAKEPAD_GPU_BACKEND_WEBGPU)) return { backend: "webgl2", reason: "build" };
    const query = new URLSearchParams(search);
    const asked = [query.get("backend"), query.get("gpu")].find((name) => makepad_gpu_backend_names.includes(name));
    if (asked) return { backend: asked, reason: "url" };
    if (makepad_gpu_backend_names.includes(page_backend)) return { backend: page_backend, reason: "page" };
    if (canvas_webgl2) return { backend: "webgl2", reason: "page" };
    if (xr) return { backend: "webgl2", reason: "xr" };
    if (fell_back) return { backend: "webgl2", reason: "session" };
    return { backend: MAKEPAD_WEBGPU_BY_DEFAULT ? "webgpu" : "webgl2", reason: "default" };
}

// The sessionStorage key of a tab session's one fallback from WebGPU to WebGL2 (its value: why).
export const MAKEPAD_WEBGPU_FALLBACK_KEY = "makepad_webgpu_fallback";

// The realm's own record of that fallback (`window.makepad_webgpu_fallback`, its value: why),
// for a frame whose sessionStorage cannot keep it (an opaque-origin frame throws on reading
// it): an app started again in the same frame (a host restarting it on `onWebGpuFallback`)
// draws with WebGL2. A reload forgets it.
function makepad_webgpu_fallback_in_realm() {
    return typeof window.makepad_webgpu_fallback === "string";
}

// The page's sessionStorage, or null where it has none or may not read it (a sandboxed frame
// throws on the property itself).
export function makepad_session_storage() {
    try {
        return window.sessionStorage || null;
    } catch (_error) {
        return null;
    }
}

// Whether this tab session (or this frame's realm) fell back to WebGL2 before
// (makepad_webgpu_record_fallback).
export function makepad_webgpu_fell_back(storage) {
    if (makepad_webgpu_fallback_in_realm()) return true;
    try {
        return !!storage && storage.getItem(MAKEPAD_WEBGPU_FALLBACK_KEY) !== null;
    } catch (_error) {
        return false;
    }
}

// Records this tab session's one fallback to WebGL2. True when a reload will find it; false
// when it fell back before, or when sessionStorage cannot keep it (none, a sandboxed frame, a
// full quota): a page that reloaded without it would start WebGPU again, so the record stays
// in the realm alone (makepad_webgpu_fallback_in_realm).
export function makepad_webgpu_record_fallback(storage, reason) {
    if (makepad_webgpu_fell_back(storage)) return false;
    const why = String(reason).slice(0, 500);
    try {
        if (storage) {
            storage.setItem(MAKEPAD_WEBGPU_FALLBACK_KEY, why);
            if (storage.getItem(MAKEPAD_WEBGPU_FALLBACK_KEY) !== null) return true;
        }
    } catch (_error) {
    }
    window.makepad_webgpu_fallback = why;
    return false;
}

// Insets a host measured for a frame that cannot read its own (`{top, right, bottom, left}`
// in CSS px): each side finite and non-negative (0 otherwise); null for none.
export function makepad_safe_area_insets(insets) {
    if (!insets || typeof insets !== "object") return null;
    const side = value => makepad_positive_number(value, 0);
    return {top: side(insets.top), right: side(insets.right), bottom: side(insets.bottom), left: side(insets.left)};
}

export function makepad_create_gpu_watchdog() {
    return {
        in_flight: [],
        frames: 0,
        held_frames: 0,
        hung_frames: 0,
        worst_ms: 0,
    };
}

// Records one completed frame's latency (as seen running). Returns true for
// a hung frame (longer than HUNG_FRAME_MS).
export function makepad_gpu_watchdog_complete(watchdog, latency_ms) {
    watchdog.frames += 1;
    if (latency_ms > watchdog.worst_ms) {
        watchdog.worst_ms = latency_ms;
    }
    if (latency_ms > MAKEPAD_GPU_HUNG_FRAME_MS) {
        watchdog.hung_frames += 1;
        return true;
    }
    return false;
}

// Ledger: live GPU bytes by object (textures, buffers, renderbuffers), kept
// by wrapping the context's allocation calls. Accounting only, it never
// refuses. It reports, once each, with what dominates:
// - at least one texture allocated per animation frame, on average over two
//   whole seconds in a row: a steady frame allocates nothing, so this is a target
//   re-created per frame (a size that changes each frame) instead of reused;
// - GL_OUT_OF_MEMORY, the driver's own allocation failure, with the live
//   bytes at that moment.
// `makepad_gpu_stats()` on the page gives the numbers to harnesses and the
// export's browser-safety gate.
export function makepad_gpu_texel_bytes(gl, internal_format, type) {
    switch (internal_format) {
        case gl.RGBA32F: case gl.RGBA32UI: case gl.RGBA32I: return 16;
        case gl.RGB32F: return 12;
        case gl.RGBA16F: case gl.RG32F: case gl.RGBA16UI: case gl.RGBA16I: case gl.RG32UI: return 8;
        case gl.RGB16F: return 6;
        case gl.R32F: case gl.RG16F: case gl.R32UI: case gl.R32I: case gl.RGB10_A2:
        case gl.R11F_G11F_B10F: case gl.DEPTH_COMPONENT32F: case gl.DEPTH24_STENCIL8:
        case gl.DEPTH_COMPONENT24: case gl.DEPTH32F_STENCIL8: return 4;
        case gl.R16F: case gl.RG8: case gl.DEPTH_COMPONENT16: case gl.R16UI: return 2;
        case gl.R8: case gl.R8UI: case gl.ALPHA: case gl.LUMINANCE: return 1;
        // Block-compressed formats, named by their extensions and not by the
        // context: 16-byte 4x4 blocks (BC7 and BC6H, BC5, EAC RG11, ETC2 RGBA8,
        // ASTC 4x4), then ETC2's 8-byte blocks.
        case 0x8E8C: case 0x8E8D: case 0x8E8E: case 0x8E8F: case 0x8DBD: case 0x8DBE:
        case 0x9272: case 0x9273: case 0x9278: case 0x9279: case 0x93B0: case 0x93D0: return 1;
        case 0x9270: case 0x9271: case 0x9274: case 0x9275: case 0x9276: case 0x9277: return 0.5;
        default:
            // RGBA8, SRGB8_ALPHA8 and the unsized formats, whose size the
            // component type gives.
            if (type === gl.FLOAT) return 16;
            if (type === gl.HALF_FLOAT) return 8;
            return 4;
    }
}

export function makepad_create_gpu_ledger() {
    return {
        objects: new Map(),
        bytes: { texture: 0, buffer: 0, renderbuffer: 0 },
        peak_bytes: 0,
        allocations: 0,
        // The current one-second window: its start, animation frames and
        // texture allocations (by size).
        window_start: -1,
        window_frames: 0,
        window_textures: 0,
        first_texture_batch: 0,
        image_frame: -1,
        batched_images: 0,
        window_sizes: new Map(),
        warned_churn: false,
        warned_oom: false,
        buffers: makepad_gpu_buffer_bindings(),
    };
}

// The buffer bound to each target, kept from the context's own bind calls
// (makepad_install_gpu_ledger). ELEMENT_ARRAY_BUFFER belongs to the bound
// vertex array, so it is kept per vertex array (null: the default one).
function makepad_gpu_buffer_bindings() {
    return { targets: new Map(), vertex_array: null, elements: new Map() };
}

export function makepad_gpu_ledger_total(ledger) {
    return ledger.bytes.texture + ledger.bytes.buffer + ledger.bytes.renderbuffer;
}

// Sets the bytes `object` (of `kind`) holds under `part` (a cube face or
// mip level of a texture; 0 for buffers and renderbuffers).
export function makepad_gpu_ledger_set(ledger, kind, object, part, bytes, has_pixels = false) {
    if (!object || !Number.isFinite(bytes) || bytes < 0) {
        return;
    }
    let entry = ledger.objects.get(object);
    if (!entry) {
        entry = { kind, instance_role: object._instance_ledger_role, parts: new Map(), bytes: 0 };
        ledger.objects.set(object, entry);
    }
    const old = entry.parts.get(part) || 0;
    entry.parts.set(part, bytes);
    entry.bytes += bytes - old;
    ledger.bytes[kind] += bytes - old;
    ledger.allocations += 1;
    const total = makepad_gpu_ledger_total(ledger);
    if (total > ledger.peak_bytes) {
        ledger.peak_bytes = total;
    }
    if (kind === "texture") {
        ledger.window_textures += 1;
        // A set of new images arriving together is one upload batch for
        // churn. Count every storage allocation and redefinition separately.
        if (has_pixels && !old) {
            if (ledger.image_frame === ledger.window_frames) ledger.batched_images += 1;
            ledger.image_frame = ledger.window_frames;
        }
        const size_key = `${Math.round(bytes / 1024)} KB`;
        ledger.window_sizes.set(size_key, (ledger.window_sizes.get(size_key) || 0) + 1);
    }
}

// Ends one animation frame at `now` (ms). `gl_error` is the context's
// getError() for the frame (or 0); `report` takes one message.
export function makepad_gpu_ledger_frame(ledger, now, gl_error, out_of_memory, report) {
    if (ledger.window_start < 0) {
        ledger.window_start = now;
    }
    ledger.window_frames += 1;
    // A single load can span two windows when the first paint compiles
    // shaders. Require repeated allocations within each window, even
    // when one frame alone took a second.
    if (!ledger.first_texture_batch) ledger.first_texture_batch = ledger.window_textures;
    if (now - ledger.window_start >= 1000 && ledger.window_frames > 1) {
        const churning = ledger.window_textures - ledger.batched_images >= ledger.window_frames &&
            ledger.window_textures > ledger.first_texture_batch;
        ledger.churn_seconds = churning ? (ledger.churn_seconds || 0) + 1 : 0;
        if (!ledger.warned_churn && ledger.churn_seconds >= 2) {
            ledger.warned_churn = true;
            const common = [...ledger.window_sizes.entries()].sort((a, b) => b[1] - a[1]).slice(0, 3)
                .map(([size, count]) => `${count}x ${size}`).join(", ");
            report(`makepad: ${ledger.window_textures} textures allocated in ${ledger.window_frames} frames within a second (${common}): a render target re-created each frame (a size that changes every frame?) instead of reused`);
        }
        ledger.window_start = now;
        ledger.window_frames = 0;
        ledger.window_textures = 0;
        ledger.first_texture_batch = 0;
        ledger.image_frame = -1;
        ledger.batched_images = 0;
        ledger.window_sizes.clear();
    }
    if (gl_error === out_of_memory && out_of_memory !== undefined && !ledger.warned_oom) {
        ledger.warned_oom = true;
        const total = makepad_gpu_ledger_total(ledger);
        report(`makepad: the GPU driver is out of memory (GL_OUT_OF_MEMORY) with ${Math.round(total / 1048576)} MB live on this page (textures ${Math.round(ledger.bytes.texture / 1048576)} MB, buffers ${Math.round(ledger.bytes.buffer / 1048576)} MB, renderbuffers ${Math.round(ledger.bytes.renderbuffer / 1048576)} MB, peak ${Math.round(ledger.peak_bytes / 1048576)} MB)`);
    }
}

export function makepad_gpu_ledger_free(ledger, object) {
    const entry = object && ledger.objects.get(object);
    if (!entry) {
        return;
    }
    ledger.bytes[entry.kind] -= entry.bytes;
    ledger.objects.delete(object);
}

// A lost context took every object with it: nothing is live any more (the
// peak stays, it is history).
export function makepad_gpu_ledger_forget_all(ledger) {
    ledger.objects.clear();
    ledger.bytes.texture = 0;
    ledger.bytes.buffer = 0;
    ledger.bytes.renderbuffer = 0;
    ledger.buffers = makepad_gpu_buffer_bindings();
}

export function makepad_gpu_ledger_stats(ledger) {
    let textures = 0;
    let instance_slab_bytes = 0, instance_mirror_bytes = 0;
    for (const entry of ledger.objects.values()) {
        if (entry.kind === "texture") textures += 1;
        if (entry.instance_role === "slab") instance_slab_bytes += entry.bytes;
        if (entry.instance_role === "mirror") instance_mirror_bytes += entry.bytes;
    }
    return {
        live_bytes: makepad_gpu_ledger_total(ledger),
        texture_bytes: ledger.bytes.texture,
        buffer_bytes: ledger.bytes.buffer,
        instance_slab_bytes,
        instance_mirror_bytes,
        renderbuffer_bytes: ledger.bytes.renderbuffer,
        live_textures: textures,
        peak_bytes: ledger.peak_bytes,
        allocations: ledger.allocations,
    };
}

// Wraps `gl`'s allocation calls so `ledger` follows every live byte. The
// wrapped calls behave exactly as before (the ledger never refuses).
export function makepad_install_gpu_ledger(gl, ledger) {
    const wrap = (name, before) => {
        const original = gl[name];
        if (typeof original !== "function") {
            return;
        }
        gl[name] = function (...args) {
            try {
                before(args);
            } catch (_error) {
            }
            return original.apply(gl, args);
        };
    };
    const texture_binding = (target) => {
        if (target === gl.TEXTURE_2D) return gl.getParameter(gl.TEXTURE_BINDING_2D);
        if (target === gl.TEXTURE_3D) return gl.getParameter(gl.TEXTURE_BINDING_3D);
        if (target === gl.TEXTURE_2D_ARRAY) return gl.getParameter(gl.TEXTURE_BINDING_2D_ARRAY);
        if (target === gl.TEXTURE_CUBE_MAP || (target >= gl.TEXTURE_CUBE_MAP_POSITIVE_X && target <= gl.TEXTURE_CUBE_MAP_NEGATIVE_Z)) {
            return gl.getParameter(gl.TEXTURE_BINDING_CUBE_MAP);
        }
        return null;
    };
    // Buffer allocations come every frame (the orphaned uniform stream), so
    // their target's binding is followed from the bind calls instead of
    // asked of the context with gl.getParameter on each one.
    const buffer_binding = (target) => target === gl.ELEMENT_ARRAY_BUFFER
        ? ledger.buffers.elements.get(ledger.buffers.vertex_array) ?? null
        : ledger.buffers.targets.get(target) ?? null;
    const bind_buffer = (target, buffer) => {
        if (target === gl.ELEMENT_ARRAY_BUFFER) {
            ledger.buffers.elements.set(ledger.buffers.vertex_array, buffer ?? null);
        } else {
            ledger.buffers.targets.set(target, buffer ?? null);
        }
    };
    wrap("bindBuffer", ([target, buffer]) => bind_buffer(target, buffer));
    // An indexed binding also binds the target's generic binding point.
    wrap("bindBufferBase", ([target, _index, buffer]) => bind_buffer(target, buffer));
    wrap("bindBufferRange", ([target, _index, buffer]) => bind_buffer(target, buffer));
    wrap("bindVertexArray", ([vertex_array]) => {
        ledger.buffers.vertex_array = vertex_array ?? null;
    });
    wrap("deleteVertexArray", ([vertex_array]) => {
        if (!vertex_array) return;
        ledger.buffers.elements.delete(vertex_array);
        if (ledger.buffers.vertex_array === vertex_array) ledger.buffers.vertex_array = null;
    });
    // Mip levels below the base add a third (texStorage) or their own size.
    wrap("texStorage2D", ([target, levels, format, width, height]) => {
        const bytes = width * height * makepad_gpu_texel_bytes(gl, format, 0) * (levels > 1 ? 4 / 3 : 1);
        const faces = target === gl.TEXTURE_CUBE_MAP ? 6 : 1;
        makepad_gpu_ledger_set(ledger, "texture", texture_binding(target), "storage", bytes * faces);
    });
    wrap("texStorage3D", ([target, levels, format, width, height, depth]) => {
        const bytes = width * height * depth * makepad_gpu_texel_bytes(gl, format, 0) * (levels > 1 ? 4 / 3 : 1);
        makepad_gpu_ledger_set(ledger, "texture", texture_binding(target), "storage", bytes);
    });
    wrap("texImage2D", (args) => {
        // The (target, level, internalformat, width, height, ...) forms;
        // the DOM-source forms (6 arguments) take the source's size.
        let [target, level, format, width, height] = args;
        let type = args[7];
        if (args.length === 6) {
            const source = args[5];
            width = source && (source.videoWidth || source.naturalWidth || source.width);
            height = source && (source.videoHeight || source.naturalHeight || source.height);
            type = args[4];
        }
        if (!Number.isFinite(width) || !Number.isFinite(height)) {
            return;
        }
        const bytes = width * height * makepad_gpu_texel_bytes(gl, format, type);
        const pixels = args.length === 6 ? args[5] : args[8];
        makepad_gpu_ledger_set(ledger, "texture", texture_binding(target), `${target}:${level}`, bytes, pixels != null);
    });
    wrap("deleteTexture", ([texture]) => makepad_gpu_ledger_free(ledger, texture));
    wrap("bufferData", ([target, data_or_size]) => {
        const bytes = typeof data_or_size === "number" ? data_or_size : (data_or_size ? data_or_size.byteLength : 0);
        makepad_gpu_ledger_set(ledger, "buffer", buffer_binding(target), 0, bytes);
    });
    // Deleting a bound buffer unbinds it from the context's targets and the
    // bound vertex array (another vertex array keeps it, as GL does).
    wrap("deleteBuffer", ([buffer]) => {
        makepad_gpu_ledger_free(ledger, buffer);
        if (!buffer) return;
        for (const [target, bound] of ledger.buffers.targets) {
            if (bound === buffer) ledger.buffers.targets.set(target, null);
        }
        const elements = ledger.buffers.elements;
        if (elements.get(ledger.buffers.vertex_array) === buffer) elements.set(ledger.buffers.vertex_array, null);
    });
    wrap("renderbufferStorage", ([_target, format, width, height]) => {
        const bytes = width * height * makepad_gpu_texel_bytes(gl, format, 0);
        makepad_gpu_ledger_set(ledger, "renderbuffer", gl.getParameter(gl.RENDERBUFFER_BINDING), 0, bytes);
    });
    wrap("renderbufferStorageMultisample", ([_target, samples, format, width, height]) => {
        const bytes = width * height * makepad_gpu_texel_bytes(gl, format, 0) * Math.max(1, samples);
        makepad_gpu_ledger_set(ledger, "renderbuffer", gl.getParameter(gl.RENDERBUFFER_BINDING), 0, bytes);
    });
    wrap("deleteRenderbuffer", ([renderbuffer]) => makepad_gpu_ledger_free(ledger, renderbuffer));
}

const MAKEPAD_CRASH_MAX_REPORTS = 20;
const MAKEPAD_CRASH_POST_BYTES = 64 * 1024;
const MAKEPAD_CRASH_GET_BYTES = 8 * 1024;
export const makepad_page_console = {};
for (const level of ["log", "warn", "error"]) {
    const method = typeof console !== "undefined" ? console[level] : undefined;
    makepad_page_console[level] = typeof method === "function" ? method.bind(console) : () => {};
}

function makepad_json_replacer(_key, value) {
    if (typeof value === "bigint") {
        return value.toString();
    }
    if (value instanceof Error) {
        return {
            name: value.name,
            message: value.message,
            stack: value.stack || ""
        };
    }
    if (typeof value === "function") {
        return `[function ${value.name || "anonymous"}]`;
    }
    return value;
}

function makepad_safe_json(value) {
    const seen = new WeakSet();
    try {
        const text = JSON.stringify(value, (key, item) => {
            item = makepad_json_replacer(key, item);
            if (item && typeof item === "object") {
                if (seen.has(item)) {
                    return "[circular]";
                }
                seen.add(item);
            }
            return item;
        });
        return text === undefined ? "null" : text;
    } catch (_error) {
        return JSON.stringify("[unserializable]");
    }
}

function makepad_json_bytes(text) {
    if (typeof TextEncoder !== "undefined") {
        return new TextEncoder().encode(text).byteLength;
    }
    return unescape(encodeURIComponent(text)).length;
}

function makepad_console_text(parts) {
    const values = Array.isArray(parts) ? parts : [parts];
    return values.map(value => {
        if (typeof value === "string") {
            return value;
        }
        if (value instanceof Error) {
            return value.stack || `${value.name}: ${value.message}`;
        }
        if (value && typeof value === "object") {
            return makepad_safe_json(value);
        }
        try {
            return String(value);
        } catch (_error) {
            return "[unprintable]";
        }
    }).join(" ").replace(/\s*\r?\n\s*/g, " ");
}

export function makepad_create_breadcrumb_ring(limit = 30, max_length = 300, started_at = Date.now()) {
    const entries = [];
    return {
        push(level, parts, now = Date.now(), worker_index) {
            try {
                const entry = {
                    ms: Math.max(0, Math.round(now - started_at)),
                    level: String(level),
                    text: makepad_console_text(parts).slice(0, max_length)
                };
                if (worker_index !== undefined && worker_index !== null) {
                    entry.worker = worker_index;
                }
                entries.push(entry);
                if (entries.length > limit) {
                    entries.splice(0, entries.length - limit);
                }
            } catch (_error) {
            }
        },
        snapshot() {
            return entries.map(entry => ({ ...entry }));
        }
    };
}

function makepad_report_message(data) {
    if (!data || typeof data !== "object") {
        return data === undefined ? "" : String(data);
    }
    for (const key of ["message", "reason_message", "text", "error"]) {
        if (data[key] !== undefined && data[key] !== null) {
            return String(data[key]);
        }
    }
    return "";
}

function makepad_report_stack(data) {
    if (!data || typeof data !== "object") {
        return "";
    }
    return String(data.stack || data.reason_stack || data.trap_stack || "");
}

export function makepad_report_key(kind, data) {
    const stack_lines = makepad_report_stack(data)
        .split("\n")
        .map(line => line.trim())
        .filter(Boolean);
    const top_frame = stack_lines.find(line => /^(at\s|.*wasm-function|.*\.wasm(?:\?|:|$))/.test(line))
        || stack_lines[1]
        || stack_lines[0]
        || "";
    return `${kind}\n${makepad_report_message(data)}\n${top_frame}`;
}

export function makepad_create_report_gate(max_reports = MAKEPAD_CRASH_MAX_REPORTS) {
    const seen = new Set();
    let count = 0;
    return {
        accept(kind, data) {
            const key = makepad_report_key(kind, data);
            if (count >= max_reports || seen.has(key)) {
                return false;
            }
            seen.add(key);
            count += 1;
            return true;
        },
        count() {
            return count;
        }
    };
}

export function makepad_truncate_report(report, max_bytes = MAKEPAD_CRASH_GET_BYTES) {
    const fits = value => makepad_json_bytes(value) <= max_bytes;
    let candidate = { ...report };
    let text = makepad_safe_json(candidate);
    if (fits(text)) {
        return text;
    }

    delete candidate.breadcrumbs;
    text = makepad_safe_json(candidate);
    if (fits(text)) {
        return text;
    }

    const original_data = makepad_safe_json(candidate.data);
    candidate.data = { truncated: true, text: "" };
    let low = 0;
    let high = original_data.length;
    while (low < high) {
        const middle = Math.ceil((low + high) / 2);
        candidate.data.text = original_data.slice(0, middle);
        if (fits(makepad_safe_json(candidate))) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    candidate.data.text = original_data.slice(0, low);
    text = makepad_safe_json(candidate);
    if (fits(text)) {
        return text;
    }

    candidate = {
        v: report.v,
        kind: String(report.kind || "").slice(0, 200),
        app: String(report.app || "").slice(0, 200),
        href: String(report.href || "").slice(0, 512),
        user_agent: String(report.user_agent || "").slice(0, 512),
        time: report.time,
        wasm_memory_bytes: report.wasm_memory_bytes,
        hardware_concurrency: report.hardware_concurrency,
        has_thread_support: report.has_thread_support,
        data: { truncated: true }
    };
    text = makepad_safe_json(candidate);
    if (fits(text)) {
        return text;
    }
    return makepad_safe_json({ v: 1, kind: "report.truncated", data: { truncated: true } });
}

function makepad_is_wasm_trap(kind, data) {
    if (kind !== "window.error" && kind !== "window.unhandledrejection" && kind !== "startup.exception") {
        return false;
    }
    const detail = `${makepad_report_message(data)}\n${makepad_report_stack(data)}`;
    return /WebAssembly(?:\.|\s)|RuntimeError|wasm-function|\.wasm(?:\?|:|\b)|unreachable|memory access out of bounds|table index is out of bounds|null function/i.test(detail);
}

function makepad_create_crash_reporter() {
    const breadcrumbs = makepad_create_breadcrumb_ring();
    const gate = makepad_create_report_gate();
    let wasm = null;
    let page_hiding = false;
    let pending_panic = null;
    let dead = false;
    let dead_error = null;
    let suppressed_followups = 0;

    const app_name = () => {
        try {
            return location.pathname.split("/").filter(Boolean)[0] || "";
        } catch (_error) {
            return "";
        }
    };

    const memory_bytes = () => {
        try {
            const memory = wasm && (wasm._memory || (wasm.exports && wasm.exports.memory));
            return memory && memory.buffer ? memory.buffer.byteLength : null;
        } catch (_error) {
            return null;
        }
    };

    const thread_support = () => {
        try {
            if (wasm && typeof wasm._has_thread_support === "boolean") {
                return wasm._has_thread_support;
            }
            return typeof SharedArrayBuffer !== "undefined"
                && (typeof crossOriginIsolated === "undefined" || crossOriginIsolated === true);
        } catch (_error) {
            return false;
        }
    };

    const build_payload = (kind, data) => ({
        v: 1,
        kind,
        app: app_name(),
        href: typeof location === "undefined" ? "" : String(location.href),
        user_agent: typeof navigator === "undefined" ? "" : String(navigator.userAgent || ""),
        time: Date.now(),
        wasm_memory_bytes: memory_bytes(),
        hardware_concurrency: typeof navigator !== "undefined" && Number.isFinite(navigator.hardwareConcurrency)
            ? navigator.hardwareConcurrency
            : null,
        has_thread_support: thread_support(),
        breadcrumbs: breadcrumbs.snapshot(),
        data
    });

    // @section crash-upload
    const fallback_get = async payload => {
        try {
            if (typeof fetch !== "function") {
                return false;
            }
            const text = makepad_truncate_report(payload, MAKEPAD_CRASH_GET_BYTES);
            await fetch('/$report_error?data=' + encodeURIComponent(text), { cache: 'no-store' });
            return true;
        } catch (_error) {
            return false;
        }
    };
    // @end crash-upload

    const send = async (kind, data) => {
        try {
            // Keep one slot available for the terminal wasm.dead diagnostic.
            if (kind !== "wasm.dead" && gate.count() >= MAKEPAD_CRASH_MAX_REPORTS - 1) {
                return false;
            }
            if (!gate.accept(kind, data)) {
                return false;
            }
            // @section crash-upload
            const payload = build_payload(kind, data);
            const text = makepad_truncate_report(payload, MAKEPAD_CRASH_POST_BYTES);
            if (page_hiding && typeof navigator !== "undefined" && typeof navigator.sendBeacon === "function") {
                try {
                    if (navigator.sendBeacon('/api/crash', new Blob([text], { type: 'application/json' }))) {
                        return true;
                    }
                } catch (_error) {
                }
            }
            if (typeof fetch !== "function") {
                return false;
            }
            const response = await fetch('/api/crash', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: text,
                keepalive: true,
                cache: 'no-store'
            });
            if (response.status === 404 || response.status === 405) {
                return fallback_get(payload);
            }
            return response.ok;
            // @end crash-upload
        } catch (_error) {
            return false;
        }
    };

    const take_pending_panic = () => {
        if (!pending_panic || Date.now() - pending_panic.time > 1000) {
            return null;
        }
        const panic = pending_panic;
        pending_panic = null;
        clearTimeout(panic.timer);
        return panic;
    };

    const reporter = {
        report(kind, data) {
            try {
                kind = String(kind || "unknown");
                if (kind === "wasm.panic") {
                    if (pending_panic) {
                        clearTimeout(pending_panic.timer);
                        void send("wasm.panic", pending_panic.data);
                    }
                    const panic = { data, time: Date.now(), timer: null };
                    panic.timer = setTimeout(() => {
                        if (pending_panic === panic) {
                            pending_panic = null;
                            void send("wasm.panic", data);
                        }
                    }, 1000);
                    pending_panic = panic;
                    return Promise.resolve(true);
                }
                if (makepad_is_wasm_trap(kind, data)) {
                    // A build whose panics are plain traps (a published film)
                    // names no message: the function and code offset look the
                    // panic up in the build's symbol file.
                    const site = /wasm-function\[(\d+)\]:0x([0-9a-f]+)/i.exec(makepad_report_stack(data));
                    if (site) {
                        console.error(`makepad: wasm trap in function ${site[1]} at 0x${site[2]} (see the build's film.symbols)`);
                    }
                    reporter.mark_wasm_dead(data);
                    const panic = take_pending_panic();
                    if (panic) {
                        return send("wasm.panic", {
                            ...panic.data,
                            trap_message: makepad_report_message(data),
                            trap_stack: makepad_report_stack(data)
                        });
                    }
                }
                return send(kind, data);
            } catch (_error) {
                return Promise.resolve(false);
            }
        },
        set_wasm(next_wasm) {
            try {
                wasm = next_wasm;
            } catch (_error) {
            }
        },
        add_breadcrumb(level, parts, worker_index) {
            breadcrumbs.push(level, parts, Date.now(), worker_index);
        },
        mark_wasm_dead(error) {
            try {
                if (dead) {
                    return;
                }
                dead = true;
                dead_error = {
                    message: makepad_report_message(error),
                    stack: makepad_report_stack(error)
                };
                setTimeout(() => {
                    void send("wasm.dead", {
                        suppressed_followups,
                        first_trap: dead_error
                    });
                }, 2000);
            } catch (_error) {
            }
        },
        is_wasm_dead() {
            return dead;
        },
        suppress_followup() {
            if (dead) {
                suppressed_followups += 1;
            }
        },
        set_page_hiding(value) {
            page_hiding = !!value;
            if (page_hiding && pending_panic) {
                const panic = pending_panic;
                pending_panic = null;
                clearTimeout(panic.timer);
                void send("wasm.panic", panic.data);
            }
        }
    };
    return reporter;
}

export const makepad_crash_reporter = makepad_create_crash_reporter();

if (typeof window !== "undefined") {
    window.makepad_crash_reporter = makepad_crash_reporter;
    for (const level of ["log", "warn", "error"]) {
        try {
            const original = console[level];
            if (typeof original !== "function") {
                continue;
            }
            console[level] = function (...parts) {
                makepad_crash_reporter.add_breadcrumb(level, parts);
                return original.apply(console, parts);
            };
        } catch (_error) {
        }
    }
    window.addEventListener("pagehide", () => makepad_crash_reporter.set_page_hiding(true));
    window.addEventListener("pageshow", () => makepad_crash_reporter.set_page_hiding(false));
}

// ---- audio output without threads
// A module whose memory is not shared runs no wasm on the audio thread. The UI thread renders
// the app's audio ahead of the device instead (MakepadAudioFifoOutput.pump, from a timer and
// from every animation frame, never inside another wasm call) into a FIFO that a worklet
// without wasm plays (makepad_audio_fifo_worklet). Each block carries when it will be heard,
// so the app can show what is heard rather than what it rendered last. The export's trace
// host (wasm-export trace/src/audio.rs) runs the same pump with these constants.

// Frames per render call: the worklet's render quantum.
export const MAKEPAD_AUDIO_BLOCK_FRAMES = 128;
// How far ahead of the worklet the UI thread keeps the FIFO (seconds): longer than the
// main thread's usual stalls between pumps, short enough that a scratch answers the hand.
export const MAKEPAD_AUDIO_FIFO_LEAD_S = 0.040;
// The pump's timer (seconds); every animation frame pumps as well.
export const MAKEPAD_AUDIO_PUMP_INTERVAL_S = 0.010;

// The worklet, run in the AudioWorkletGlobalScope from this function's own source text
// (makepad_audio_fifo_worklet_url): it uses nothing from outside the function. It plays the
// stereo blocks the port sends, in order; with too few queued it plays silence for the rest
// and counts an underrun (once the first block came). It reports what it has played:
// `consumed` stream frames, of which the next plays at context frame `frame`.
export function makepad_audio_fifo_worklet() {
    // Once fed, a report every 8 render quanta, and when a run of underruns starts.
    const REPORT_QUANTA = 8;
    class MakepadAudioFifo extends AudioWorkletProcessor {
        constructor() {
            super();
            this.chunks = [];
            this.read = 0;
            this.consumed = 0;
            this.fed = false;
            this.starved = false;
            this.underruns = 0;
            this.underrun_frames = 0;
            // postMessage snapshots this object before returning.
            this.report = { consumed: 0, frame: 0, underruns: 0, underrun_frames: 0 };
            this.quanta = 0;
            this.stopped = false;
            this.port.onmessage = e => {
                const message = e.data;
                if (message.stop) {
                    this.stopped = true;
                    return;
                }
                this.chunks.push(message);
                this.fed = true;
            };
        }

        process(_inputs, outputs) {
            const out = outputs[0];
            const frames = out[0].length;
            let at = 0;
            while (at < frames && this.chunks.length > 0) {
                const chunk = this.chunks[0];
                const take = Math.min(frames - at, chunk.left.length - this.read);
                for (let c = 0; c < out.length; c++) {
                    if (c < 2) {
                        const from = c === 0 ? chunk.left : chunk.right;
                        // A subarray would allocate a view per channel per quantum.
                        const to = out[c];
                        for (let i = 0; i < take; i++) to[at + i] = from[this.read + i];
                    } else {
                        out[c].fill(0, at, at + take);
                    }
                }
                at += take;
                this.read += take;
                if (this.read === chunk.left.length) {
                    this.chunks.shift();
                    this.read = 0;
                }
            }
            this.consumed += at;
            const short = frames - at;
            let starts_starving = false;
            if (short > 0) {
                for (let c = 0; c < out.length; c++) {
                    out[c].fill(0, at);
                }
                if (this.fed) {
                    starts_starving = !this.starved;
                    this.underruns += 1;
                    this.underrun_frames += short;
                }
            }
            this.starved = short > 0 && this.fed;
            this.quanta += 1;
            if (this.fed && (starts_starving || this.quanta % REPORT_QUANTA === 0)) {
                this.report.consumed = this.consumed;
                this.report.frame = currentFrame + frames;
                this.report.underruns = this.underruns;
                this.report.underrun_frames = this.underrun_frames;
                this.port.postMessage(this.report);
            }
            return !this.stopped;
        }
    }
    registerProcessor("makepad-audio-fifo", MakepadAudioFifo);
}

let makepad_audio_fifo_worklet_blob_url = null;

function makepad_audio_fifo_worklet_url() {
    if (makepad_audio_fifo_worklet_blob_url === null) {
        const source = `(${makepad_audio_fifo_worklet.toString()})();\n`;
        makepad_audio_fifo_worklet_blob_url = URL.createObjectURL(new Blob([source], { type: "text/javascript" }));
    }
    return makepad_audio_fifo_worklet_blob_url;
}

// The UI thread's side of the FIFO. `render(frames, stream_frame, heard_at)` renders one
// block of the app's audio and returns its planar stereo samples (2 * frames floats, valid
// until the next call): `stream_frame` is the block's first frame on this output's stream,
// `heard_at` when that frame will be heard (seconds of performance.now()).
export class MakepadAudioFifoOutput {
    constructor(context, port, render) {
        this.context = context;
        this.port = port;
        this.render = render;
        this.sample_rate = context.sampleRate;
        this.lead_frames = Math.ceil(MAKEPAD_AUDIO_FIFO_LEAD_S * this.sample_rate / MAKEPAD_AUDIO_BLOCK_FRAMES) * MAKEPAD_AUDIO_BLOCK_FRAMES;
        this.written = 0;
        this.blocks = 0;
        this.report = { consumed: 0, frame: 0, underruns: 0, underrun_frames: 0 };
        port.onmessage = e => {
            const report = e.data;
            if (report && typeof report.consumed === "number") {
                this.report = report;
            }
        };
    }

    // The stream frames the worklet has played by now: its last report moved on by the
    // context's clock since, never past what was sent (a FIFO run dry stops there).
    consumed() {
        const report = this.report;
        const now_frame = this.context.currentTime * this.sample_rate;
        return Math.min(this.written, Math.max(report.consumed, report.consumed + now_frame - report.frame));
    }

    // The output's clock: the context's time `context_time` is heard at this performance.now()
    // (milliseconds). The context's own output timestamp when it has one, else its latencies.
    heard_ms(context_time) {
        const context = this.context;
        const stamp = typeof context.getOutputTimestamp === "function" ? context.getOutputTimestamp() : null;
        if (stamp && stamp.performanceTime > 0) {
            return stamp.performanceTime + (context_time - stamp.contextTime) * 1000;
        }
        const latency = (context.baseLatency || 0) + (context.outputLatency || 0);
        return performance.now() + (context_time - context.currentTime + latency) * 1000;
    }

    // The FIFO topped up to the lead with whole blocks, sent in one message. The number of
    // blocks rendered; none while the context does not run (it would only grow stale).
    pump() {
        if (this.context.state !== "running") {
            return 0;
        }
        if (this.written === 0) {
            // The stream starts with its first block: the worklet plays it from the quantum
            // after the one it renders now (the quanta before played silence, unfed).
            this.report = { consumed: 0, frame: this.context.currentTime * this.sample_rate, underruns: 0, underrun_frames: 0 };
        }
        const consumed = this.consumed();
        const need = this.lead_frames - (this.written - consumed);
        if (need <= 0) {
            return 0;
        }
        const block = MAKEPAD_AUDIO_BLOCK_FRAMES;
        const blocks = Math.ceil(need / block);
        const left = new Float32Array(blocks * block);
        const right = new Float32Array(blocks * block);
        // Stream frame `written` plays once what is queued before it has played.
        const now_time = this.context.currentTime;
        const heard_ms = this.heard_ms(now_time + (this.written - consumed) / this.sample_rate);
        for (let b = 0; b < blocks; b++) {
            const at = b * block;
            const planes = this.render(block, this.written, (heard_ms + at / this.sample_rate * 1000) / 1000);
            left.set(planes.subarray(0, block), at);
            right.set(planes.subarray(block, 2 * block), at);
            this.written += block;
        }
        this.blocks += blocks;
        this.port.postMessage({ left, right }, [left.buffer, right.buffer]);
        return blocks;
    }

    // The stream frame heard now (fractional; negative before the first is heard).
    heard_frame() {
        const now_time = this.context.currentTime;
        const ahead_s = (this.heard_ms(now_time) - performance.now()) / 1000;
        return this.consumed() - ahead_s * this.sample_rate;
    }

    stats() {
        const consumed = this.consumed();
        return {
            sample_rate: this.sample_rate,
            written: this.written,
            consumed,
            heard_frame: this.heard_frame(),
            lead_frames: this.written - consumed,
            blocks: this.blocks,
            underruns: this.report.underruns,
            underrun_frames: this.report.underrun_frames,
        };
    }

    stop() {
        this.port.onmessage = null;
        try {
            this.port.postMessage({ stop: true });
        } catch (_error) {
        }
    }
}

export class WasmWebBrowser extends WasmBridge {
    // `options` (all optional): `msg_class`, `msg_code` and `wasm_app`, a message bridge
    // `WasmBridge.load_js_message_bridge` resolved for an app already made (a runtime
    // without the Function constructor); `host_bridge`, the MessagePort to the page that
    // hosts a peer-shipped app (`Event::WebHostBytes` / `Cx::send_web_host_bytes`).
    // A peer-shipped app's page also passes `resources` (a Map or plain object of
    // dependency path -> Uint8Array: its fonts and icons, provided before `ToWasmInit`),
    // `offlineResourcesOnly` (nothing is ever fetched; a resource left out fails at once),
    // `onPhase(name)` (startup steps) and `onFirstFrame()` (the loader came off). Any page may
    // pass `safeAreaInsets` (set_external_safe_area_insets), `fold` (set_external_fold),
    // `displayRotation` (set_display_rotation) and `onWebGpuFallback({reason})`
    // (webgpu_rejected_wgsl).
    constructor(wasm, dispatch, canvas, options) {
        super(wasm, dispatch);
        if (wasm === undefined) {
            return
        }
        makepad_crash_reporter.set_wasm(wasm);
        if (options && options.msg_class) {
            this.wasm_app = options.wasm_app;
            this.use_js_message_bridge(options.msg_class, options.msg_code || "");
        } else {
            this.wasm_app = this.wasm_create_app();
            this.create_js_message_bridge(this.wasm_app);
        }
        this.host_bridge = (options && (options.host_bridge || options.hostBridge)) || null;
        this.host_bridge_warned = false;
        this.peer_resources = (options && options.resources) || null;
        this.preloaded_resources = new Map();
        this.offline_resources_only = !!(options && options.offlineResourcesOnly);
        this.on_phase = (options && typeof options.onPhase === "function") ? options.onPhase : null;
        this.on_first_frame = (options && typeof options.onFirstFrame === "function") ? options.onFirstFrame : null;
        this.on_webgpu_fallback = (options && typeof options.onWebGpuFallback === "function") ? options.onWebGpuFallback : null;
        this.external_safe_area_insets = makepad_safe_area_insets(options && options.safeAreaInsets);
        this.external_fold = makepad_fold_state(options && options.fold);
        this.display_rotation = makepad_normalize_display_rotation(options && options.displayRotation);
        // The canvas the picture turns on (update_window_info): its top-left on the page and
        // its CSS size, which input is turned about.
        this.display_frame = {left: 0, top: 0, width: 0, height: 0};
        this.sent_window_info = "";

        this.dispatch = dispatch;
        this.canvas = canvas;
        this.key_focus_takes_text = false;
        this.ime_input = null;
        this.ime_composing = false;
        this.mouse_down_on_canvas = false;
        this.mouse_buttons_down = new Map();
        this.last_mouse_state = null;
        this.pointer_lock_point = null;
        this._pending_mouse_dx = 0;
        this._pending_mouse_dy = 0;
        this.mouse_press_gen = 0;
        this.active_mouse_pointer_id = null;
        this.defer_focus_sync = false;
        this.touch_active = false;
        this.touch_moved = false;
        this.touch_starts = new Map();
        // The app owns all gestures over its drawable, including pinch and
        // two-finger pan; never hand them to page zoom/scroll.
        this.canvas.style.touchAction = 'none';
        this.canvas.style.outline = 'none';
        const browser = this;
        this.handlers = new Proxy({}, {
            set(target, property, value) {
                target[property] = typeof value === "function" ? (...args) => {
                    if (makepad_crash_reporter.is_wasm_dead()) {
                        makepad_crash_reporter.suppress_followup();
                        return;
                    }
                    return value(...args);
                } : value;
                return true;
            }
        });
        this.timers = [];
        // @section clipboard
        this.programmatic_copy = null;
        this.has_copy_response = false;
        this.text_copy_response = "";
        this.text_copy_html = "";
        this.text_copy_markdown = "";
        // @end clipboard
        // @section websocket
        this.web_sockets = [];
        this.network_web_sockets = {};
        // @end websocket
        this.network_http_requests = new Map();
        this.network_http_hosts = new Map();
        // @section legacy-http
        this.legacy_http_requests = new Set();
        // @end legacy-http
        // @section storage
        this.storage_db_promise = null;
        // @end storage
        this.window_info = {}
        this.physical_device_dpi = makepad_device_pixel_ratio(window.devicePixelRatio);
        this.render_quality = null;
        // The GPU driver (init_gpu): what the browser asks of whichever API draws, why that one
        // (makepad_gpu_choice), whether WebGPU was chosen and did not start, and whether the page
        // reloads to draw with WebGL2 (webgpu_rejected_wgsl).
        this.gpu = null;
        this.gpu_choice = null;
        this.gpu_fallback = false;
        this.gpu_reloading = false;
        this.xr_capabilities = {
            vr_supported: false,
            ar_supported: false
        };
        // @section xr
        this.xr_supported = false;
        // @end xr
        this.signal_timeout = null;
        this.workers = new Map();
        this.thread_isolation_reported = false;
        this.worker_console_recent = new Map();
        this.thread_stack_arena = [];
        this.thread_stack_size = 2 * 1024 * 1024;
        this.ui_wake_queued = false;
        this.frame_at = NaN;
        this.frame_timer = 0;
        this.frame_timer_at = NaN;
        this.buffer_upload_serial = 0;
        this.loader_removed = false;
        this.loader_seen_animation_frame = false;
        this.loader_quiet_animation_frames = 0;
        this.loader_after_presented_frame_id = 0;
        this.loader_fallback_timer = null;
        // @section file-dialog
        this.virtual_file_max_size = 512 * 1024 * 1024;
        this.virtual_file_max_total_size = 512 * 1024 * 1024;
        // @end file-dialog
        this.init_detection();
        // @section midi
        this.midi_inputs = [];
        this.midi_outputs = [];
        // @end midi
        this.audio_context = null;
        this.audio_worklet = null;
        this.audio_fifo = null;
        this.audio_pump_timer = null;
        this.audio_callback_started = false;
        this.audio_callback_watchdog = null;
        this.audio_startup_cancel = null;

        this.dispatch_first_msg();
    }

    web_glyph_context() {
        if (this.glyph_context !== undefined) return this.glyph_context;
        const options = { willReadFrequently: true };
        let ctx;
        if (typeof OffscreenCanvas !== "undefined") {
            try { ctx = new OffscreenCanvas(1, 1).getContext("2d", options); } catch {}
        }
        if (!ctx && typeof document !== "undefined") {
            ctx = document.createElement("canvas").getContext("2d", options);
        }
        this.glyph_context = ctx || null;
        return this.glyph_context;
    }

    web_glyph_text(ptr, len) {
        const buffer = this.memory.buffer;
        const bytes = new Uint8Array(buffer, ptr >>> 0, len >>> 0);
        const shared = typeof SharedArrayBuffer !== "undefined" && buffer instanceof SharedArrayBuffer;
        this.glyph_decoder ??= new TextDecoder("utf-8", { fatal: true });
        return this.glyph_decoder.decode(shared ? bytes.slice() : bytes);
    }

    web_glyph_font(em, flags) {
        const weight = Math.max(100, Math.min(900, (flags & 0xffff) || 400));
        const italic = flags & (1 << 16) ? "italic " : "";
        const stack = flags & (1 << 17)
            ? '"Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji", "Twemoji Mozilla", system-ui, sans-serif'
            : 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", "Segoe UI Symbol", "Apple Symbols", "Noto Sans Symbols 2", sans-serif, "Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji"';
        return italic + weight + " " + em + "px " + stack;
    }

    js_web_glyph_measure(ptr, len, flags, out) {
        try {
            const ctx = this.web_glyph_context();
            if (!ctx || !len) return 0;
            const text = this.web_glyph_text(ptr, len);
            ctx.font = this.web_glyph_font(64, flags);
            new DataView(this.memory.buffer).setFloat32(out >>> 0, ctx.measureText(text).width / 64, true);
            return 1;
        } catch { return 0; }
    }

    web_glyph_bitmap(ctx, text, em, flags) {
        const font = this.web_glyph_font(em, flags);
        ctx.font = font;
        const metrics = ctx.measureText(text);
        const pen = Math.ceil(em * 0.5), baseline = Math.ceil(em * 1.35);
        const width = Math.min(512, pen * 2 + Math.ceil(Math.max(metrics.width, metrics.actualBoundingBoxRight || 0)));
        const height = Math.min(384, baseline + Math.ceil(Math.max(em, metrics.actualBoundingBoxDescent || 0)));
        // Growing a canvas resets its context state. Keep the high-water size and read only this glyph.
        if (ctx.canvas.width < width) ctx.canvas.width = width;
        if (ctx.canvas.height < height) ctx.canvas.height = height;
        ctx.font = font;
        ctx.textBaseline = "alphabetic";
        ctx.textAlign = "left";
        ctx.fillStyle = "#ffffff";
        ctx.clearRect(0, 0, width, height);
        ctx.fillText(text, pen, baseline);
        const pixels = ctx.getImageData(0, 0, width, height).data;
        let left = width, top = height, right = -1, bottom = -1;
        for (let y = 0; y < height; y++) {
            for (let x = 0; x < width; x++) {
                if (pixels[(y * width + x) * 4 + 3] === 0) continue;
                left = Math.min(left, x);
                right = Math.max(right, x);
                top = Math.min(top, y);
                bottom = y;
            }
        }
        if (right < left) return null;
        const w = right - left + 1, h = bottom - top + 1;
        const rgba = new Uint8Array(w * h * 4);
        for (let y = 0; y < h; y++) {
            const start = ((top + y) * width + left) * 4;
            rgba.set(pixels.subarray(start, start + w * 4), y * w * 4);
        }
        return { text, em, flags, w, h, x: left - pen, y: baseline - bottom - 1, rgba };
    }

    js_web_glyph_rasterize(ptr, len, dpxs_per_em, flags, meta_ptr, rgba_ptr, cap) {
        try {
            const ctx = this.web_glyph_context();
            if (!ctx || !len || !Number.isFinite(dpxs_per_em) || dpxs_per_em <= 0) return 0;
            const text = this.web_glyph_text(ptr, len);
            const em = Math.min(128, dpxs_per_em);
            const meta = new DataView(this.memory.buffer, meta_ptr >>> 0, 20);
            let bitmap = this.glyph_retry;
            this.glyph_retry = null;
            if (!bitmap || bitmap.text !== text || bitmap.em !== em || bitmap.flags !== flags) {
                bitmap = this.web_glyph_bitmap(ctx, text, em, flags);
            }
            meta.setUint32(0, bitmap?.w ?? 0, true);
            meta.setUint32(4, bitmap?.h ?? 0, true);
            meta.setFloat32(8, bitmap?.x ?? 0, true);
            meta.setFloat32(12, bitmap?.y ?? 0, true);
            meta.setUint32(16, 0, true);
            if (!bitmap) return 2;
            if ((cap >>> 0) < bitmap.rgba.length) {
                this.glyph_retry = bitmap;
                return 3;
            }
            new Uint8Array(this.memory.buffer, rgba_ptr >>> 0, bitmap.rgba.length).set(bitmap.rgba);
            return 1;
        } catch { return 0; }
    }

    js_monotonic_now() {
        return performance.now() / 1000.0;
    }

    js_worker_wait(_timeout_ms) {
        throw new Error("js_worker_wait may only run in a Web Worker");
    }

    js_wake_ui() {
        if (makepad_crash_reporter.is_wasm_dead()) {
            makepad_crash_reporter.suppress_followup();
            return;
        }
        if (this.ui_wake_queued) {
            return;
        }
        this.ui_wake_queued = true;
        queueMicrotask(() => {
            this.ui_wake_queued = false;
            if (makepad_crash_reporter.is_wasm_dead()) {
                makepad_crash_reporter.suppress_followup();
                return;
            }
            this.deliver_signals();
        });
    }

    // Signals from other threads (finished jobs, loads, the audio thread)
    // go to the app at once only while no animation frame is coming; with
    // one requested they wait for it and travel in its message batch, so
    // the app runs once per frame (a wake right after a frame's callback
    // was a second full pump in the same task).
    deliver_signals() {
        if (this.req_anim_frame_id) {
            return;
        }
        const flags = this.exports.wasm_check_signal();
        if (flags !== 0) {
            this.to_wasm.ToWasmSignal({ flags });
            this.do_wasm_pump();
        }
    }

    js_spawn_thread(request_id, context_ptr, stack_size, name_ptr, name_len) {
        if (!this.wasm._has_thread_support) {
            // Only a threaded build spawns: its memory is shared, and a page that is not
            // cross-origin isolated has no SharedArrayBuffer to hand it to a worker.
            if (!this.thread_isolation_reported) {
                this.thread_isolation_reported = true;
                console.error("makepad: this app is built with WebAssembly threads, but the page is not cross-origin isolated, so its work runs without worker threads. Serve the page with Cross-Origin-Opener-Policy: same-origin and Cross-Origin-Embedder-Policy: require-corp (a frame also needs allow=\"cross-origin-isolated\").");
            }
            return 0;
        }
        const name = this.u8_to_string(name_ptr, name_len);
        this.create_thread({ request_id, context_ptr, stack_size, name });
        return 1;
    }

    shutdown_thread_runtime() {
        // @section threads
        for (const [request_id, record] of this.workers) {
            record.closed = true;
            record.worker.terminate();
            if (record.started) {
                this.exports.wasm_thread_worker_lost(request_id);
            } else {
                this.exports.wasm_thread_failed_to_start(request_id);
            }
            if (!record.thread_info.wasm_bindgen && record.thread_info.tls_ptr) {
                this.thread_stack_arena.push({
                    ptr: record.thread_info.tls_ptr,
                    words: record.thread_info.alloc_words
                });
            }
        }
        this.workers.clear();
        for (const block of this.thread_stack_arena) {
            this.exports.wasm_thread_dealloc_tls_and_stack(block.ptr, block.words);
        }
        this.thread_stack_arena.length = 0;
        // @end threads
    }

    emit_app_lifecycle(state) {
        this.to_wasm.ToWasmAppLifecycle({ state });
    }

    emit_app_inactive() {
        if (!this.lifecycle_is_visible) {
            return;
        }
        this.lifecycle_is_visible = false;
        this.gpu_timer_reset();
        this.emit_app_lifecycle(2);
        this.emit_app_lifecycle(1);
    }

    emit_app_active() {
        if (this.lifecycle_is_visible) {
            return;
        }
        this.lifecycle_is_visible = true;
        this.lifecycle_shutdown_sent = false;
        this.emit_app_lifecycle(0);
        this.emit_app_lifecycle(3);
    }

    emit_app_shutdown() {
        if (this.lifecycle_shutdown_sent) {
            return;
        }
        this.lifecycle_shutdown_sent = true;
        this.emit_app_lifecycle(4);
    }

    bind_app_lifecycle() {
        this.lifecycle_is_visible = !document.hidden;
        this.lifecycle_shutdown_sent = false;

        document.addEventListener("visibilitychange", () => {
            if (document.hidden) {
                this.emit_app_inactive();
            } else {
                this.emit_app_active();
                this.recover_after_hidden();
            }
            this.do_wasm_pump();
        });

        window.addEventListener("pagehide", (event) => {
            this.emit_app_inactive();
            if (!event.persisted) {
                this.emit_app_shutdown();
            }
            this.do_wasm_pump();
            if (!event.persisted) {
                this.shutdown_thread_runtime();
            }
        });

        window.addEventListener("pageshow", (event) => {
            if (event.persisted) {
                this.emit_app_active();
                this.recover_after_hidden();
                this.do_wasm_pump();
            }
        });

    }

    // Back in front (a phone's app switcher, a locked screen, the back-forward cache): the
    // screen may have turned or folded meanwhile, the OS may have taken the GPU without the
    // page hearing of it yet, and may have suspended the audio (or a call interrupted it). A
    // resume WebKit holds for a gesture stays pending until resume_audio_from_gesture asks.
    recover_after_hidden() {
        this.handlers?.on_screen_settle?.();
        const gpu = this.gpu;
        if (gpu && !gpu.context_lost && gpu.is_context_lost()) {
            gpu.on_context_lost();
        }
        gpu?.on_page_visible?.();
        const audio_context = this.audio_context;
        if (audio_context && this.had_user_gesture
            && (audio_context.state === "suspended" || audio_context.state === "interrupted")) {
            audio_context.resume().catch(() => {});
        }
    }

    // @section history
    emit_location_change() {
        this.to_wasm.ToWasmLocationChange({
            pathname: location.pathname + "",
            search: location.search + "",
            hash: location.hash + "",
        });
    }
    // @end history

    // @section live-reload
    install_live_reload_bridge() {
        window.makepad_wasm_live_file_change = (file_name, content) => {
            this.to_wasm.ToWasmLiveFileChange({file_name, content});
            this.do_wasm_pump();
        };

        let queue = window.makepad_wasm_live_file_change_queue || [];
        while (queue.length > 0) {
            let [file_name, content] = queue.shift();
            window.makepad_wasm_live_file_change(file_name, content);
        }
    }
    // @end live-reload

    async load_deps() {
        this.to_wasm = this.new_to_wasm();
        // @section xr
        await this.query_xr_capabilities();
        // @end xr
        // Without a GPU the page says why (the driver did) and the app never starts.
        if (!await this.init_gpu()) return;
        // @section live-reload
        this.install_live_reload_bridge();
        // @end live-reload
        this.update_window_info();

        // Pages may opt out before startup with makepadA11yEnabled = false, or ?a11y=0.
        this.a11y = new MakepadA11y(this, window.makepadA11yEnabled !== false
            && new URLSearchParams(location.search).get("a11y") !== "0");

        const hardware_concurrency = Number.isFinite(navigator.hardwareConcurrency)
            ? Math.max(1, Math.floor(navigator.hardwareConcurrency))
            : 1;
        // A peer-shipped app's resources go in before the app starts, so its first
        // loads find them in the dependency table and never fetch.
        this.provide_peer_resources();
        this.to_wasm.ToWasmInit({
            a11y_enabled: this.a11y.enabled,
            gpu_info: this.gpu.gpu_info,
            cpu_cores: hardware_concurrency,
            wasm_memory_max_pages: this.wasm._memory_max_pages || 16384,
            xr_capabilities: this.xr_capabilities,
            browser_info: {
                protocol: location.protocol + "",
                host: location.host + "",
                hostname: location.hostname + "",
                pathname: location.pathname + "",
                search: location.search + "",
                hash: location.hash + "",
                has_thread_support: this.wasm._has_thread_support,
                is_phone: WasmBridge.is_phone(),
                use_renderstack_keyboard: !!this.use_renderstack_keyboard,
            },
            window_info: this.window_info,
        });

        this.do_wasm_pump();
        // only bind the event handlers now
        // to stop them firing into wasm early
        this.bind_mouse_and_touch();
        // @section file-dialog
        this.bind_file_drop();
        // @end file-dialog
        this.bind_keyboard();
        // @section text-input
        if (this.a11y?.enabled) this.ensure_ime_input();
        // @end text-input
        // @section clipboard
        this.bind_clipboard();
        // @end clipboard
        this.bind_screen_resize();
        this.bind_app_lifecycle();
        this.bind_host_bridge();
        // @section history
        window.addEventListener("popstate", () => {
            this.emit_location_change();
            this.do_wasm_pump();
        });
        window.addEventListener("hashchange", () => {
            this.emit_location_change();
            this.do_wasm_pump();
        });
        // @end history
        this.focus_keyboard_input();
        this.to_wasm.ToWasmRedrawAll();
        this.do_wasm_pump();
        this.schedule_loader_fallback();
    }

    // The GPU driver contract (`this.gpu`), what the browser asks of the API that draws:
    //   backend                          "webgl2" | "webgpu"
    //   gpu_info                         ToWasmInit's WGpuInfo (to_wasm.rs), every field named
    //   context_lost / is_context_lost() the device is gone (is_context_lost also asks the API)
    //   on_context_lost()                a batch failed because the device went away
    //   on_canvas_resized(w, h)          the canvas backing changed size
    //   on_pump_begin() / on_pump_end()  around each Wasm message batch
    //   timer_begin() / timer_end(entry) / timer_poll(in_a_row) / timer_reset()   frame GPU time
    //   watchdog_hold() / watchdog_submit()   frames in flight (makepad_create_gpu_watchdog)
    //   ledger_stats()                   live GPU bytes (makepad_gpu_ledger_stats), or null
    //   forget_lost_gpu_state()          a restored device starts without the lost one's queries
    //   compile_webgpu_shader(args)      FromWasmCompileWebGpuShader (WebGPU drivers)
    //   use_webgpu_shader(args)          FromWasmUseWebGpuShader (WebGPU drivers)
    //   on_page_visible()                optional: the page is in front again (recover_after_hidden)
    // A WebGPU driver registers `WasmWebBrowser.webgpu_driver_factory = (browser, choice) =>
    // driver | null` (async allowed); null, or a throw, falls back to WebGL2. A driver that took
    // the canvas's WebGPU context and then failed replaces the canvas (replace_canvas).
    static webgpu_driver_factory = null;

    // Picks and creates the driver (makepad_gpu_choice) before ToWasmInit; null without a GPU.
    async init_gpu() {
        let xr = this.xr_capabilities.vr_supported || this.xr_capabilities.ar_supported;
        // @section xr
        try {
            xr = xr || window.localStorage.getItem("xr_presenting") === "true";
        } catch (_storage_error) {
        }
        // @end xr
        const canvas = this.canvas;
        const choice = makepad_gpu_choice({
            search: location.search,
            drawable: this.gpu_backends_drawn(),
            page_backend: window.makepadWebBackend,
            canvas_webgl2: !!(canvas && typeof canvas.hasAttribute === "function" && canvas.hasAttribute("webgl2")),
            xr,
            fell_back: makepad_webgpu_fell_back(makepad_session_storage()),
        });
        this.gpu_choice = choice;
        if (choice.reason === "session") {
            makepad_page_console.log("makepad: this browser rejected the page's WGSL earlier in this tab: drawing with WebGL2");
        }
        let gpu = null;
        if (choice.backend === "webgpu") {
            gpu = await this.try_create_webgpu_driver(choice);
            if (!gpu) {
                // Asked for by name it is worth a warning; by default it is the usual fallback.
                const say = choice.reason === "default" ? makepad_page_console.log : makepad_page_console.warn;
                say("makepad: WebGPU is unavailable here: drawing with WebGL2");
                this.gpu_fallback = true;
            }
        }
        this.gpu = gpu || this.create_webgl2_driver();
        return this.gpu;
    }

    // The GPU APIs the app's build draws with (`wasm_gpu_backends`, MAKEPAD_GPU_BACKEND_*): its
    // app made, so a build without the compiler says whether its shader pack is WGSL throughout.
    // A module that does not say (a peer's, built before WebGPU) draws WebGL2.
    gpu_backends_drawn() {
        return typeof this.exports.wasm_gpu_backends === "function"
            ? this.exports.wasm_gpu_backends(this.wasm_app)
            : MAKEPAD_GPU_BACKEND_WEBGL2;
    }

    // The WebGPU driver's word that the browser rejected a WGSL module (`message`) before any
    // frame drew. A page on WebGPU by default (neither the URL nor the page asked for it) records
    // that for the tab session and reloads, drawing with WebGL2 from then on (makepad_gpu_choice
    // `fell_back`): once a session at most, and never where the record cannot be kept. A page
    // whose host passed `onWebGpuFallback` hands it `{reason, kept}` instead (kept: a reload
    // would find the record): an opaque-origin frame keeps it only in its realm, so its host
    // starts the app again on a fresh canvas, or reloads the frame with `?backend=webgl2`. True
    // when it reloads or the host took it.
    webgpu_rejected_wgsl(message) {
        if (!this.gpu_choice || this.gpu_choice.reason !== "default" || this.gpu_reloading) return false;
        const kept = makepad_webgpu_record_fallback(makepad_session_storage(), message);
        const host = this.on_webgpu_fallback;
        if (!kept && !host) return false;
        this.gpu_reloading = true;
        if (host) {
            makepad_page_console.warn(`makepad: this browser rejected the page's WGSL (${message}): its host starts it again with WebGL2`);
            try {
                host({ reason: String(message), kept });
            } catch (error) {
                makepad_page_console.warn("makepad: onWebGpuFallback failed:", error);
            }
            return true;
        }
        makepad_page_console.warn(`makepad: this browser rejected the page's WGSL (${message}): reloading to draw with WebGL2 for this tab`);
        this.reload_page();
        return true;
    }

    reload_page() {
        location.reload();
    }

    // A fresh canvas in this one's place (its attributes, style and position in the page): a
    // canvas that ever had a WebGPU context never gives a WebGL2 one. Before ToWasmInit only:
    // nothing is bound to the canvas yet.
    replace_canvas() {
        const old = this.canvas;
        const fresh = old.cloneNode(false);
        if (old.parentNode) old.parentNode.replaceChild(fresh, old);
        this.canvas = fresh;
        return fresh;
    }

    async try_create_webgpu_driver(choice) {
        const factory = WasmWebBrowser.webgpu_driver_factory;
        if (typeof factory !== "function") return null;
        try {
            return (await factory(this, choice)) || null;
        } catch (error) {
            makepad_page_console.warn("makepad: the WebGPU driver failed to start:", error);
            return null;
        }
    }

    // The WebGL2 driver (web_gl.js WasmWebGL), or null when the page has no WebGL2.
    create_webgl2_driver() {
        return null;
    }

    get gpu_context_lost() {
        return !!(this.gpu && this.gpu.context_lost);
    }

    FromWasmCompileWebGpuShader(args) {
        this.gpu.compile_webgpu_shader(args);
    }

    FromWasmUseWebGpuShader(args) {
        this.gpu.use_webgpu_shader(args);
    }

    // The page's resources in hand (`resources`, `offlineResourcesOnly`), ahead of
    // `ToWasmInit`: the mode first, then each file as `ToWasmProvideDependency`, pumped
    // in batches of at most 512 KiB so the bridge never holds the whole bundle at once
    // (one file over that goes alone). The last batch travels with `ToWasmInit`.
    // The page's map is let go, and a file that is a view into a larger buffer (one unpacked
    // bundle of the wasm and all its files, tens of MB) is kept as its own copy, so the
    // bundle is freed once the page drops it.
    provide_peer_resources() {
        if (this.offline_resources_only) {
            this.to_wasm.ToWasmPeerResourceMode({ offline_only: true });
        }
        const resources = this.peer_resources;
        this.peer_resources = null;
        if (!resources) {
            return;
        }
        this.on_phase?.("resources");
        const entries = resources instanceof Map ? resources.entries() : Object.entries(resources);
        const batch_limit = 512 * 1024;
        let batch_bytes = 0;
        for (const [path, value] of entries) {
            let bytes = ArrayBuffer.isView(value)
                ? new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
                : new Uint8Array(value);
            if (bytes.byteLength !== bytes.buffer.byteLength) {
                bytes = bytes.slice();
            }
            this.preloaded_resources.set(String(path), bytes);
            if (batch_bytes > 0 && batch_bytes + bytes.byteLength > batch_limit) {
                this.do_wasm_pump();
                batch_bytes = 0;
            }
            this.to_wasm.ToWasmProvideDependency({ path: String(path), bytes });
            batch_bytes += bytes.byteLength;
        }
    }

    // A request's file among the page's resources, by the dependency path its URL
    // ends in (`/makepad_widgets/resources/x.ttf`, maybe under a base path).
    preloaded_resource_for(url) {
        let path = String(url).split(/[?#]/)[0];
        try {
            path = decodeURIComponent(path);
        } catch (_) {
        }
        path = path.replace(/^[a-z][a-z0-9+.-]*:\/\/[^/]*/i, "").replace(/^\/+/, "");
        const direct = this.preloaded_resources.get(path);
        if (direct) {
            return direct;
        }
        for (const [key, bytes] of this.preloaded_resources) {
            if (path.endsWith("/" + key)) {
                return bytes;
            }
        }
        return null;
    }

    // Offline peer sandbox (`offlineResourcesOnly`): a request never reaches fetch.
    // A GET or HEAD of a provided file answers from memory; anything else fails, on a
    // microtask as a fetch would.
    network_http_dispatch_offline(entry) {
        entry.state = "active";
        const bytes = (entry.method === "GET" || entry.method === "HEAD")
            ? this.preloaded_resource_for(entry.fetch_url)
            : null;
        queueMicrotask(() => {
            if (this.network_http_requests.get(entry.request_key) !== entry) {
                return;
            }
            if (bytes) {
                const body = entry.method === "HEAD" ? new Uint8Array(0) : bytes;
                const headers_u8 = this.string_to_u8(`content-length: ${bytes.byteLength}\r\n`);
                const body_u8 = this.array_to_u8(body);
                entry.response_bytes = body.byteLength;
                this.exports.wasm_network_http_response(
                    entry.request_id_lo,
                    entry.request_id_hi,
                    entry.metadata_id_lo,
                    entry.metadata_id_hi,
                    200,
                    headers_u8.ptr,
                    headers_u8.len,
                    body_u8.ptr,
                    body_u8.len
                );
            } else {
                const message_u8 = this.string_to_u8("offline peer sandbox");
                this.exports.wasm_network_http_error(
                    entry.request_id_lo,
                    entry.request_id_hi,
                    entry.metadata_id_lo,
                    entry.metadata_id_hi,
                    message_u8.ptr,
                    message_u8.len
                );
            }
            this.network_http_finish(entry);
        });
    }

    remove_canvas_loader() {
        if (this.loader_removed) {
            return;
        }
        this.loader_removed = true;
        if (this.loader_after_presented_frame_id) {
            window.cancelAnimationFrame(this.loader_after_presented_frame_id);
            this.loader_after_presented_frame_id = 0;
        }
        if (this.loader_fallback_timer) {
            clearTimeout(this.loader_fallback_timer);
            this.loader_fallback_timer = null;
        }
        var loaders = document.getElementsByClassName('canvas_loader');
        while (loaders.length > 0) {
            let loader = loaders[0];
            if (loader.parentNode) {
                loader.parentNode.removeChild(loader);
            }
            else {
                break;
            }
        }
        // The page that hosts a peer-shipped app fades its own loader now.
        if (this.on_first_frame) {
            try {
                this.on_first_frame();
            } catch (error) {
                console.error("[makepad] onFirstFrame failed", error);
            }
        }
    }

    schedule_loader_fallback() {
        if (this.loader_removed || this.loader_fallback_timer) {
            return;
        }
        this.loader_fallback_timer = window.setTimeout(() => {
            this.remove_canvas_loader();
        }, 1500);
    }

    cancel_loader_after_presented_frame() {
        if (!this.loader_after_presented_frame_id) {
            return;
        }
        window.cancelAnimationFrame(this.loader_after_presented_frame_id);
        this.loader_after_presented_frame_id = 0;
    }

    schedule_loader_after_presented_frame() {
        if (this.loader_removed || this.loader_after_presented_frame_id) {
            return;
        }
        this.loader_after_presented_frame_id = window.requestAnimationFrame(() => {
            this.loader_after_presented_frame_id = 0;
            if (
                !this.loader_removed &&
                this.loader_seen_animation_frame &&
                this.loader_quiet_animation_frames >= 2
            ) {
                this.remove_canvas_loader();
            }
        });
    }

    update_startup_loader(pump_duration_ms) {
        if (this.loader_removed) {
            return;
        }
        if (!this.in_animation_frame) {
            if (this.loader_seen_animation_frame) {
                this.loader_quiet_animation_frames = 0;
                this.cancel_loader_after_presented_frame();
            }
            return;
        }
        if (!this.loader_seen_animation_frame) {
            this.loader_seen_animation_frame = true;
            // The app's start may have used up the time: its frames get all of it.
            clearTimeout(this.loader_fallback_timer);
            this.loader_fallback_timer = null;
            this.schedule_loader_fallback();
        }
        if (pump_duration_ms <= 16) {
            this.loader_quiet_animation_frames += 1;
        }
        else {
            this.loader_quiet_animation_frames = 0;
            this.cancel_loader_after_presented_frame();
            return;
        }
        if (this.loader_quiet_animation_frames >= 2) {
            this.schedule_loader_after_presented_frame();
        }
        else {
            this.cancel_loader_after_presented_frame();
        }
    }

    // @section history
    FromWasmOpenUrl(args) {
        if (args.in_place) {
            window.location.href = args.url;
        }
        else {
            var link = document.createElement("a");
            link.href = args.url;
            link.target = "_blank";
            link.click();
        }
    }

    FromWasmBrowserUpdateUrl(args) {
        const next = new URL(args.url || "", window.location.href);
        const nextHref = next.pathname + next.search + next.hash;
        const currentHref = location.pathname + location.search + location.hash;
        if (nextHref === currentHref) {
            return;
        }
        if (args.replace) {
            window.history.replaceState(null, "", nextHref);
        }
        else {
            window.history.pushState(null, "", nextHref);
        }
    }

    FromWasmBrowserHistoryGo(args) {
        if (args.delta === -1) {
            window.history.back();
        }
        else if (args.delta === 1) {
            window.history.forward();
        }
        else {
            window.history.go(args.delta);
        }
    }
    // @end history

    FromWasmStartTimer(args) {
        let timer_id = args.timer_id;
        const interval_seconds = Number(args.interval);
        if (!Number.isFinite(interval_seconds) || interval_seconds < 0) {
            console.error(`Invalid timer interval for ${timer_id}: ${args.interval}`);
            return;
        }
        const interval_ms = Math.min(interval_seconds * 1000.0, 2147483647);

        for (let i = 0; i < this.timers.length; i++) {
            if (this.timers[i].timer_id == timer_id) {
                console.error("Timer ID collision!")
                return
            }
        }
        var timer = { timer_id, repeats: args.repeats };
        if (args.repeats === true) {

            timer.sys_id = window.setInterval(e => {
                this.to_wasm.ToWasmTimerFired({ timer_id });
                this.do_wasm_pump();
            }, Math.max(4, interval_ms));
        }
        else {
            timer.sys_id = window.setTimeout(e => {
                for (let i = 0; i < this.timers.length; i++) {
                    let timer = this.timers[i];
                    if (timer.timer_id == timer_id) {
                        this.timers.splice(i, 1);
                        break;
                    }
                }
                this.to_wasm.ToWasmTimerFired({ timer_id });
                this.do_wasm_pump();
            }, interval_ms);
        }
        this.timers.push(timer)
    }

    FromWasmStopTimer(args) {
        for (let i = 0; i < this.timers.length; i++) {
            let timer = this.timers[i];
            if (timer.timer_id == args.timer_id) {
                if (timer.repeats) {
                    window.clearInterval(timer.sys_id);
                }
                else {
                    window.clearTimeout(timer.sys_id);
                }
                this.timers.splice(i, 1);
                return
            }
        }
    }

    // @section geolocation
    FromWasmStartLocationUpdates() {
        if (this.geo_watch_id !== undefined) {
            return; // already watching
        }
        if (!navigator.geolocation) {
            this.to_wasm.ToWasmLocationError({ code: 0, message: "geolocation API unavailable" });
            this.do_wasm_pump();
            return;
        }
        this.geo_watch_id = navigator.geolocation.watchPosition(
            (pos) => {
                let c = pos.coords;
                // Option<f64> encodes as undefined; browser nulls must convert
                this.to_wasm.ToWasmLocationUpdate({
                    lon: c.longitude,
                    lat: c.latitude,
                    accuracy_m: c.accuracy,
                    altitude_m: c.altitude === null ? undefined : c.altitude,
                    speed_mps: c.speed === null ? undefined : c.speed,
                    heading_deg: (c.heading === null || isNaN(c.heading)) ? undefined : c.heading,
                    time: pos.timestamp / 1000.0,
                });
                this.do_wasm_pump();
            },
            (err) => {
                this.to_wasm.ToWasmLocationError({ code: err.code, message: err.message });
                this.do_wasm_pump();
            },
            { enableHighAccuracy: true, maximumAge: 1000 }
        );
    }

    FromWasmStopLocationUpdates() {
        if (this.geo_watch_id !== undefined) {
            navigator.geolocation.clearWatch(this.geo_watch_id);
            this.geo_watch_id = undefined;
        }
    }
    // @end geolocation

    // `pump` false: the change goes with the batch the caller pumps next.
    notify_pointer_lock(locked, pump = true) {
        if (!this.to_wasm || makepad_crash_reporter.is_wasm_dead()) return;
        this.to_wasm.ToWasmPointerLockChanged({ locked });
        if (pump) this.do_wasm_pump();
    }

    // Runs inside the pump of the mouse or key event that asked, which keeps the
    // user gesture the browser requires. A request the browser's state already
    // answers is answered again (after this pump): the app asks only when it thinks
    // otherwise, and would wait for a change that never comes.
    FromWasmLockMousePointer(args) {
        if (!args.lock) {
            if (document.pointerLockElement) {
                if (document.exitPointerLock) document.exitPointerLock();
                return;
            }
            // The browser ended the lock without a pointerlockchange.
            if (!this.pointer_lock_point) return;
            this.pointer_lock_point = null;
            queueMicrotask(() => this.notify_pointer_lock(false));
            return;
        }
        if (document.pointerLockElement === this.canvas) {
            this.pointer_lock_point ??= { x: this.last_mouse_state?.x ?? 0, y: this.last_mouse_state?.y ?? 0 };
            queueMicrotask(() => this.notify_pointer_lock(true));
            return;
        }
        if (!this.canvas.requestPointerLock) return;
        // Pre-promise browsers return nothing and report a refusal through pointerlockerror.
        const request = this.canvas.requestPointerLock();
        if (request && typeof request.catch === "function") {
            request.catch(() => this.handlers.on_pointer_lock_error());
        }
    }

    FromWasmFullScreen() {
        if (document.body.requestFullscreen) {
            document.body.requestFullscreen();
            return
        }
        if (document.body.webkitRequestFullscreen) {
            document.body.webkitRequestFullscreen();
            return
        }
        if (document.body.mozRequestFullscreen) {
            document.body.mozRequestFullscreen();
            return
        }
    }

    FromWasmNormalScreen() {
        // Exiting is a DOCUMENT call (entering is on the element); nothing
        // to do unless the page is actually fullscreen.
        if (!is_fullscreen()) {
            return
        }
        if (document.exitFullscreen) {
            document.exitFullscreen();
            return
        }
        if (document.webkitExitFullscreen) {
            document.webkitExitFullscreen();
            return
        }
        if (document.mozCancelFullScreen) {
            document.mozCancelFullScreen();
            return
        }
    }

    flush_coalesced_input() {
        const move = this._pending_mouse_move;
        const wheel = this._pending_wheel;
        if (!move && !wheel) return;
        // Order the two retained samples by their last arrival, even when
        // the browser gives them the same timestamp.
        if (wheel && this._mouse_move_last) this.to_wasm.ToWasmScroll(wheel);
        if (move) {
            this.to_wasm.ToWasmMouseMove({
                was_out: false, mouse: move, dx: this._pending_mouse_dx, dy: this._pending_mouse_dy,
            });
        }
        if (wheel && !this._mouse_move_last) this.to_wasm.ToWasmScroll(wheel);
        this._pending_mouse_move = null;
        this._pending_mouse_dx = 0;
        this._pending_mouse_dy = 0;
        this._pending_wheel = null;
    }

    FromWasmRequestAnimationFrame() {
        this.request_animation_frame();
    }

    request_animation_frame() {
        if (this.req_anim_frame_id || (this.gpu_context_lost
            ? !this._pending_mouse_move && !this._pending_wheel : this.xr !== undefined)) {
            return;
        }
        // A frame asked for during an animation frame comes a display frame after it.
        const in_a_row = this.in_animation_frame;
        this.req_anim_frame_id = window.requestAnimationFrame(time => {
            this.req_anim_frame_id = 0;
            if (this.wasm == null) return;
            if (this.gpu_context_lost) {
                // Input can still reach the app while rendering is paused.
                this.flush_coalesced_input();
                const flags = this.exports.wasm_check_signal();
                if (flags !== 0) this.to_wasm.ToWasmSignal({ flags });
                this.do_wasm_pump();
                return;
            }
            if (this.xr !== undefined) return;
            // Without threads the audio FIFO is topped up first: the frame's work may take long.
            this.pump_audio();
            this.first_draw_this_frame = false;
            if (this.gpu_watchdog_hold()) {
                // The GPU is still on earlier frames: no new work until it
                // drains (the frame is only delayed, never dropped).
                this.FromWasmRequestAnimationFrame();
                return
            }
            this.flush_coalesced_input();
            // Programs whose compile finished are taken up before this
            // frame's GL work is queued: reading their status and locations
            // waits for the GPU process, which has least to do now (later in
            // the frame it was a 15-60 ms stall behind the frame's own work).
            if (this.pending_webgl_shader_count > 0 && this.poll_pending_webgl_shaders().ready != 0) {
                this.to_wasm.ToWasmRedrawAll();
            }
            // The signals that waited for this frame (deliver_signals),
            // before it: what finished is there for its draw.
            const flags = this.exports.wasm_check_signal();
            if (flags !== 0) {
                this.to_wasm.ToWasmSignal({ flags });
            }
            this.gpu_timer_poll(in_a_row);
            const gpu_query = this.gpu_timer_begin();
            this.to_wasm.ToWasmAnimationFrame({ time: time / 1000.0, in_a_row });
            this.in_animation_frame = true;
            this.do_wasm_pump();
            this.in_animation_frame = false;
            this.a11y?.afterFrame();
            this.gpu_timer_end(gpu_query);
            this.gpu_watchdog_submit();
            // Draws of programs waiting for their first draw were left out
            // (first draws spread): the next frame draws again.
            if (this.first_draws_deferred) {
                this.first_draws_deferred = false;
                this.to_wasm.ToWasmRedrawAll();
                this.FromWasmRequestAnimationFrame();
            }
        })
    }

    FromWasmRequestAnimationFrameAt(args) {
        this.frame_at = args.at;
    }

    clear_frame_timer() {
        if (this.frame_timer) {
            window.clearTimeout(this.frame_timer);
            this.frame_timer = 0;
        }
    }

    // GPU watchdog (see makepad_create_gpu_watchdog): the driver polls the
    // frames in flight; true while too many are, so this animation frame waits.
    gpu_watchdog_hold() {
        return this.gpu ? this.gpu.watchdog_hold() : false;
    }

    gpu_watchdog_submit() {
        if (this.gpu) this.gpu.watchdog_submit();
    }

    // Follows the context's live GPU bytes from its creation on (see
    // makepad_install_gpu_ledger), and publishes `makepad_gpu_stats()`.
    install_gpu_ledger(gl) {
        if (this.gpu_ledger || !gl) {
            return;
        }
        this.gpu_ledger = makepad_create_gpu_ledger();
        makepad_install_gpu_ledger(gl, this.gpu_ledger);
        this.publish_gpu_stats();
    }

    // `makepad_gpu_stats()` and `makepad_gpu_inventory()` on the page, whichever driver draws.
    publish_gpu_stats() {
        if (typeof window !== "undefined" && window && !window.makepad_gpu_stats) {
            window.makepad_gpu_stats = () => this.gpu_safety_stats();
        }
        // What holds GPU memory, by owner (the runtime's own view; rows carry
        // the page's texture slot to join the ledger): a Promise of
        // {textures: [{texture_id, kind, format, w, h, bytes, owner, dropped}], ...}
        // (dropped: every handle went; its storage is retired within frames).
        if (typeof window !== "undefined" && window && !window.makepad_gpu_inventory) {
            this.gpu_inventory_requests = new Map();
            this.gpu_inventory_next = 0;
            window.makepad_gpu_inventory = () => new Promise((resolve) => {
                const request_id = ++this.gpu_inventory_next;
                this.gpu_inventory_requests.set(request_id, resolve);
                this.to_wasm.ToWasmGpuInventory({ request_id });
                this.do_wasm_pump();
            });
        }
    }

    // A restored context starts without the old one's fences, timer queries
    // (the driver's) and objects.
    forget_lost_gpu_state() {
        if (this.gpu_watchdog) {
            this.gpu_watchdog.in_flight = [];
        }
        if (this.gpu) this.gpu.forget_lost_gpu_state();
        if (this.gpu_ledger) {
            makepad_gpu_ledger_forget_all(this.gpu_ledger);
        }
    }

    // What the GPU safety layer saw: for test harnesses and the export's
    // browser-safety gate (`makepad_gpu_stats()` on the page).
    gpu_safety_stats() {
        const watchdog = this.gpu_watchdog || makepad_create_gpu_watchdog();
        return {
            backend: this.gpu ? this.gpu.backend : null,
            // Why it draws with that API (makepad_gpu_choice), and whether WebGPU was chosen
            // and did not start.
            backend_reason: this.gpu_choice ? this.gpu_choice.reason : null,
            backend_fallback: this.gpu_fallback,
            frames: watchdog.frames,
            held_frames: watchdog.held_frames,
            hung_frames: watchdog.hung_frames,
            worst_frame_ms: Math.round(watchdog.worst_ms),
            // null: no budget (the device's limits only).
            pixel_budget: Number.isFinite(this.ensure_render_quality().pixel_budget) ? this.ensure_render_quality().pixel_budget : null,
            ledger: this.gpu ? this.gpu.ledger_stats() : null,
        };
    }

    // Frame GPU time (gpu_frame_timer): the driver measures each animation
    // frame's GPU work and reports it (ToWasmGpuFrameTimes) when the GPU has
    // it, a few frames later; a driver without timer queries reports nothing.
    FromWasmGpuFrameTimer(args) {
        this.gpu_timer_on = args.on;
        if (!args.on) this.gpu_timer_reset();
    }

    gpu_timer_reset() {
        if (this.gpu) this.gpu.timer_reset();
    }

    gpu_timer_begin() {
        return this.gpu ? this.gpu.timer_begin() : null;
    }

    gpu_timer_end(entry) {
        if (this.gpu) this.gpu.timer_end(entry);
    }

    gpu_timer_poll(in_a_row) {
        if (this.gpu) this.gpu.timer_poll(in_a_row);
    }

    FromWasmSetDocumentTitle(args) {
        document.title = args.title
    }

    FromWasmSetMouseCursor(args) {
        //console.log(args);
        document.body.style.cursor = web_cursor_map[args.web_cursor] || 'default'
    }

    FromWasmGpuInventory(args) {
        const resolve = this.gpu_inventory_requests && this.gpu_inventory_requests.get(args.request_id);
        if (resolve) {
            this.gpu_inventory_requests.delete(args.request_id);
            resolve(JSON.parse(args.json));
        }
    }

    // @section clipboard
    FromWasmTextCopyResponse(args) {
        this.has_copy_response = true;
        this.text_copy_response = args.response
        this.text_copy_html = args.html
        this.text_copy_markdown = args.markdown
    }

    // A copy or cut with richer flavours writes them all into the event's clipboard
    // (text/markdown stays on this browser's clipboard for a paste into a page);
    // a plain copy leaves the textarea's selected text to the browser.
    write_copy_flavours(e) {
        if (!this.text_copy_html && !this.text_copy_markdown) {
            return;
        }
        e.clipboardData.setData('text/plain', this.text_copy_response);
        if (this.text_copy_html) {
            e.clipboardData.setData('text/html', this.text_copy_html);
        }
        if (this.text_copy_markdown) {
            e.clipboardData.setData('text/markdown', this.text_copy_markdown);
        }
        e.preventDefault();
    }

    clear_copy_flavours() {
        this.has_copy_response = false;
        this.text_copy_response = "";
        this.text_copy_html = "";
        this.text_copy_markdown = "";
    }

    bind_clipboard() {
        const should_handle = e => (this.a11y?.enabled || this.use_renderstack_keyboard) && !this.programmatic_copy
            && this.a11y.ownsDomFocus() && !this.a11y.isSemanticTextElement(document.activeElement)
            && !this.a11y.isSemanticTextElement(e.target);
        document.addEventListener("beforecopy", e => {
            if (should_handle(e)) e.preventDefault();
        });
        document.addEventListener("beforecut", e => {
            if (should_handle(e) && this.key_focus_takes_text) e.preventDefault();
        });
        for (const type of ["copy", "cut"]) {
            document.addEventListener(type, e => {
                if (!e.clipboardData) return;
                if (type === "copy" && this.programmatic_copy) {
                    const {text, html} = this.programmatic_copy;
                    e.clipboardData.setData("text/plain", text);
                    if (html) e.clipboardData.setData("text/html", html);
                } else {
                    if (!should_handle(e)) return;
                    this.clear_copy_flavours();
                    if (type === "cut") this.to_wasm.ToWasmTextCut();
                    else this.to_wasm.ToWasmTextCopy();
                    this.do_wasm_pump();
                    // The app wrote nothing (a collapsed caret): the clipboard stays as it was.
                    if (!this.has_copy_response) return;
                    e.clipboardData.setData("text/plain", this.text_copy_response);
                    if (this.text_copy_html) e.clipboardData.setData("text/html", this.text_copy_html);
                    if (this.text_copy_markdown) e.clipboardData.setData("text/markdown", this.text_copy_markdown);
                }
                e.preventDefault();
            });
        }
        document.addEventListener("paste", e => {
            if (!should_handle(e) || !e.clipboardData) return;
            e.preventDefault();
            const text = e.clipboardData.getData("text/plain");
            this.clipboard_read_awaits_paste = false;
            this.to_wasm.ToWasmPasteFlavours({text, html: e.clipboardData.getData("text/html"),
                markdown: e.clipboardData.getData("text/markdown")});
            if (text) this.to_wasm.ToWasmTextInput({was_paste: true, replace_last: false, input: text});
            this.do_wasm_pump();
        });
    }

    copy_via_exec_command(text, html) {
        const previous = document.activeElement;
        // Set until focus is back where it was: the copy listener writes these flavours,
        // and the legacy textarea's blur handler leaves the temporary textarea its focus.
        this.programmatic_copy = {text, html};
        const copy = () => {
            try { return !!document.execCommand?.("copy"); }
            catch { return false; }
        };
        let ta;
        try {
            if (copy()) return true;
            ta = document.createElement("textarea");
            ta.style.cssText = "position:fixed;left:-100px;top:-100px;opacity:0";
            ta.value = text;
            document.body.appendChild(ta);
            ta.select();
            return copy();
        } finally {
            try {
                if (ta) {
                    ta.remove();
                    // This runs inside a wasm pump. Focus going back is not the user's: a semantic
                    // node must not answer it with a focus action, a pump inside this one.
                    if (this.a11y?.enabled) this.a11y.focusElement(previous);
                    else previous?.focus?.({preventScroll: true});
                }
            } finally { this.programmatic_copy = null; }
        }
    }

    // A read the app asked for outside a paste event (`Cx::read_clipboard`, from a Paste
    // button's tap): the page reads the clipboard now, in the turn of the user's gesture that
    // asked, as a browser requires (it may ask the user first), and answers as a paste event's
    // flavours do (ToWasmPasteFlavours), empty where it may not read (an opaque-origin frame
    // without `allow="clipboard-read"`). Asked in a paste shortcut's key, the paste event that
    // follows answers instead.
    FromWasmReadClipboard() {
        const answer = (text) => {
            this.clipboard_read_awaits_paste = false;
            this.to_wasm.ToWasmPasteFlavours({text, html: "", markdown: ""});
            this.do_wasm_pump();
        };
        const key = window.event;
        if (key && key.type === "keydown" && (key.ctrlKey || key.metaKey)
            && (key.code === "KeyV" || String(key.key).toLowerCase() === "v")) {
            this.clipboard_read_awaits_paste = true;
            setTimeout(() => {
                if (this.clipboard_read_awaits_paste) answer("");
            }, 0);
            return;
        }
        let reading;
        try {
            reading = navigator.clipboard?.readText?.();
        } catch (_error) {
        }
        Promise.resolve(reading).then(text => answer(typeof text === "string" ? text : ""), () => answer(""));
    }

    async FromWasmCopyToClipboard(args) {
        if (window.origin === "null" || !navigator.clipboard?.writeText) {
            return this.copy_via_exec_command(args.text, args.html);
        }
        try {
            if (args.html) {
                await navigator.clipboard.write([new ClipboardItem({
                    'text/plain': new Blob([args.text], {type: 'text/plain'}),
                    'text/html': new Blob([args.html], {type: 'text/html'})
                })]);
            } else {
                await navigator.clipboard.writeText(args.text);
            }
        } catch {
            return this.copy_via_exec_command(args.text, args.html);
        }
    }
    // @end clipboard

    // @section storage
    storage_database() {
        if (this.storage_db_promise !== null) {
            return this.storage_db_promise;
        }
        this.storage_db_promise = new Promise((resolve, reject) => {
            const request = indexedDB.open("makepad-storage", 1);
            request.onupgradeneeded = () => {
                const db = request.result;
                const store = db.objectStoreNames.contains("values")
                    ? request.transaction.objectStore("values")
                    : db.createObjectStore("values", { keyPath: "id" });
                if (!store.indexNames.contains("namespace")) {
                    store.createIndex("namespace", "namespace", { unique: false });
                }
            };
            request.onsuccess = () => resolve(request.result);
            request.onerror = () => reject(request.error || new Error("could not open IndexedDB"));
            request.onblocked = () => reject(new Error("IndexedDB upgrade was blocked"));
        });
        return this.storage_db_promise;
    }

    storage_id(namespace, key) {
        return namespace + "\u0000" + key;
    }

    storage_error_text(error) {
        if (error && error.message) {
            return error.message;
        }
        return String(error || "unknown IndexedDB error");
    }

    storage_send_result(args, op, result = {}) {
        this.to_wasm.ToWasmStorageResult({
            request_id_lo: args.request_id_lo,
            request_id_hi: args.request_id_hi,
            op,
            found: result.found === true,
            value: result.value || new Uint8Array(0),
            keys: result.keys || [],
            has_next: result.next !== undefined,
            next: result.next || "",
            length_lo: result.length === undefined ? 0 : result.length >>> 0,
            length_hi: result.length === undefined ? 0 : Math.floor(result.length / 0x100000000),
            usage_lo: result.usage === undefined ? 0 : result.usage >>> 0,
            usage_hi: result.usage === undefined ? 0 : Math.floor(result.usage / 0x100000000),
            quota_lo: result.quota === undefined ? 0 : result.quota >>> 0,
            quota_hi: result.quota === undefined ? 0 : Math.floor(result.quota / 0x100000000),
            error_kind: result.error_kind || 0,
            error: result.error || ""
        });
        this.do_wasm_pump();
    }

    storage_request(request) {
        return new Promise((resolve, reject) => {
            request.onsuccess = () => resolve(request.result);
            request.onerror = () => reject(request.error || new Error("IndexedDB request failed"));
        });
    }
    // @end storage

    // The page that hosts a peer-shipped app (its `host_bridge`, a MessagePort or anything
    // with postMessage and addEventListener/onmessage) and the app trade `{ channel, bytes }`
    // messages: `bytes` an ArrayBuffer (or a typed array), `channel` a u32 whose meaning is
    // theirs. Bound with the other input once the app is initialised, so nothing reaches it
    // early; a MessagePort holds what arrives before then.
    bind_host_bridge() {
        const bridge = this.host_bridge;
        if (!bridge) {
            return;
        }
        const receive = (event) => {
            const data = event ? event.data : undefined;
            if (!data || !Number.isInteger(data.channel) || data.channel < 0 || data.channel > 0xFFFFFFFF) {
                console.warn("makepad: host bridge message without a u32 channel; ignored");
                return;
            }
            const bytes = data.bytes;
            if (!(bytes instanceof ArrayBuffer) && !ArrayBuffer.isView(bytes)) {
                console.warn("makepad: host bridge message without bytes; ignored");
                return;
            }
            this.host_bytes_to_wasm(data.channel, ArrayBuffer.isView(bytes)
                ? new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength)
                : bytes);
        };
        if (typeof bridge.addEventListener === "function") {
            bridge.addEventListener("message", receive);
            if (typeof bridge.start === "function") {
                bridge.start();
            }
        } else {
            bridge.onmessage = receive;
        }
    }

    // Bytes from the host page to the app: `Event::WebHostBytes`.
    host_bytes_to_wasm(channel, bytes) {
        if (makepad_crash_reporter.is_wasm_dead()) {
            makepad_crash_reporter.suppress_followup();
            return;
        }
        this.to_wasm.ToWasmHostBytes({ channel, bytes });
        this.do_wasm_pump();
    }

    // Bytes from the app to the host page (`Cx::send_web_host_bytes`): copied out of the
    // wasm memory and transferred.
    FromWasmHostBytes(args) {
        const bytes = this.clone_data_u8(args.bytes);
        this.free_data_u8(args.bytes);
        const bridge = this.host_bridge;
        if (!bridge || typeof bridge.postMessage !== "function") {
            if (!this.host_bridge_warned) {
                this.host_bridge_warned = true;
                console.warn("makepad: the app sent host bytes, but this page has no host bridge; dropped");
            }
            return;
        }
        bridge.postMessage({ channel: args.channel, bytes: bytes.buffer }, [bytes.buffer]);
    }

    // Runtime-generated modules (wasm_link.rs): instantiated against our
    // memory, their exports placed in our function table and called from
    // wasm through call_indirect. Emptied slots are reused.
    FromWasmLinkModule(args) {
        const bytes = this.clone_data_u8(args.bytes);
        this.free_data_u8(args.bytes);
        const reply = (slots, error) => {
            this.to_wasm.ToWasmModuleLinked({ request_id: args.request_id, slots, error });
            this.do_wasm_pump();
        };
        const table = this.exports.__indirect_function_table;
        if (!(table instanceof WebAssembly.Table)) {
            reply([], "the function table is not exported (link with --export-table --growable-table)");
            return;
        }
        WebAssembly.instantiate(bytes, { env: { memory: this.wasm._memory } }).then(({ instance }) => {
            const free = this.wasm_link_free || (this.wasm_link_free = []);
            const slots = [];
            for (const f of Object.values(instance.exports)) {
                if (typeof f !== "function") {
                    continue;
                }
                const slot = free.length > 0 ? free.pop() : table.grow(1);
                table.set(slot, f);
                slots.push(slot);
            }
            reply(slots, "");
        }).catch(error => reply([], String(error && error.message || error)));
    }

    FromWasmUnlinkSlots(args) {
        const table = this.exports.__indirect_function_table;
        const free = this.wasm_link_free || (this.wasm_link_free = []);
        for (const slot of args.slots) {
            table.set(slot, null);
            free.push(slot);
        }
    }

    // @section storage
    FromWasmStorageGet(args) {
        this.storage_database().then(db => {
            const request = db.transaction("values", "readonly")
                .objectStore("values").get(this.storage_id(args.namespace, args.key));
            return this.storage_request(request);
        }).then(record => {
            this.storage_send_result(args, 0, record === undefined
                ? { found: false }
                : { found: true, value: record.value });
        }).catch(error => {
            this.storage_send_result(args, 0, { error: this.storage_error_text(error) });
        });
    }

    FromWasmStorageSet(args) {
        const value = this.clone_data_u8(args.value);
        this.free_data_u8(args.value);
        this.storage_database().then(db => new Promise((resolve, reject) => {
            const transaction = db.transaction("values", "readwrite");
            transaction.oncomplete = () => resolve();
            transaction.onerror = () => reject(transaction.error || new Error("IndexedDB write failed"));
            transaction.onabort = () => reject(transaction.error || new Error("IndexedDB write aborted"));
            transaction.objectStore("values").put({
                id: this.storage_id(args.namespace, args.key),
                namespace: args.namespace,
                key: args.key,
                value: value.buffer
            });
        })).then(() => {
            this.storage_send_result(args, 1);
        }).catch(error => {
            this.storage_send_result(args, 1, {
                error: this.storage_error_text(error),
                error_kind: error && error.name === "QuotaExceededError" ? 1 : 0
            });
        });
    }

    FromWasmStorageDelete(args) {
        this.storage_database().then(db => new Promise((resolve, reject) => {
            const transaction = db.transaction("values", "readwrite");
            transaction.oncomplete = () => resolve();
            transaction.onerror = () => reject(transaction.error || new Error("IndexedDB delete failed"));
            transaction.onabort = () => reject(transaction.error || new Error("IndexedDB delete aborted"));
            transaction.objectStore("values").delete(this.storage_id(args.namespace, args.key));
        })).then(() => {
            this.storage_send_result(args, 2);
        }).catch(error => {
            this.storage_send_result(args, 2, { error: this.storage_error_text(error) });
        });
    }

    FromWasmStorageList(args) {
        this.storage_database().then(db => new Promise((resolve, reject) => {
            const keys = [];
            const request = db.transaction("values", "readonly")
                .objectStore("values").index("namespace")
                .openCursor(IDBKeyRange.only(args.namespace));
            request.onerror = () => reject(request.error || new Error("IndexedDB cursor failed"));
            request.onsuccess = () => {
                const cursor = request.result;
                if (cursor === null) {
                    resolve(keys);
                    return;
                }
                const key = cursor.value.key;
                if (key.startsWith(args.prefix) && (!args.has_after || key > args.after)) {
                    keys.push(key);
                    if (keys.length > args.limit) {
                        resolve(keys);
                        return;
                    }
                }
                cursor.continue();
            };
        })).then(keys => {
            let next;
            if (keys.length > args.limit) {
                keys.length = args.limit;
                next = keys[keys.length - 1];
            }
            this.storage_send_result(args, 3, { keys, next });
        }).catch(error => {
            this.storage_send_result(args, 3, { error: this.storage_error_text(error) });
        });
    }

    FromWasmStorageGetRange(args) {
        this.storage_database().then(db => {
            const request = db.transaction("values", "readonly")
                .objectStore("values").get(this.storage_id(args.namespace, args.key));
            return this.storage_request(request);
        }).then(record => {
            if (record === undefined) {
                this.storage_send_result(args, 4, { found: false });
                return;
            }
            const value = new Uint8Array(record.value);
            const offset = args.offset_hi > 0x1fffff
                ? Number.MAX_SAFE_INTEGER
                : args.offset_lo + args.offset_hi * 0x100000000;
            const end = Math.min(value.length, offset + args.len);
            const range = offset >= value.length ? new Uint8Array(0) : value.slice(offset, end);
            this.storage_send_result(args, 4, { found: true, value: range });
        }).catch(error => {
            this.storage_send_result(args, 4, { error: this.storage_error_text(error) });
        });
    }

    FromWasmStorageStat(args) {
        this.storage_database().then(db => {
            const request = db.transaction("values", "readonly")
                .objectStore("values").get(this.storage_id(args.namespace, args.key));
            return this.storage_request(request);
        }).then(record => {
            this.storage_send_result(args, 5, record === undefined
                ? { found: false }
                : { found: true, length: record.value.byteLength });
        }).catch(error => {
            this.storage_send_result(args, 5, { error: this.storage_error_text(error) });
        });
    }

    FromWasmStorageEstimate(args) {
        const estimate = navigator.storage && navigator.storage.estimate;
        if (!estimate) {
            this.storage_send_result(args, 6, { error: "storage estimate is unavailable" });
            return;
        }
        navigator.storage.estimate().then(result => {
            this.storage_send_result(args, 6, {
                usage: Math.max(0, Math.floor(result.usage || 0)),
                quota: Math.max(0, Math.floor(result.quota || 0))
            });
        }).catch(error => {
            this.storage_send_result(args, 6, { error: this.storage_error_text(error) });
        });
    }
    // @end storage

    // @section text-input
    FromWasmKeyFocusTakesText(args) {
        this.key_focus_takes_text = args.takes_text;
        this.a11y?.onKeyFocusTakesText(args.takes_text);
    }

    should_prevent_ime_keydown(e) {
        // A synthetic keydown (autofill) can come without `key`.
        const key = e.key || "", k = key.toLowerCase();
        if (e.getModifierState?.("AltGraph")) return false;
        if (e.ctrlKey && e.altKey && !e.metaKey && key.length === 1 && !/^[0-6]$/.test(key)) return false;
        if (key === "F5" || key === "F12") return false;
        if (e.ctrlKey || e.metaKey) {
            if (!e.altKey && !e.shiftKey && ["c", "x", "v", "r", "w", "t", "n", "q", "l"].includes(k)) return false;
            if (e.altKey && !e.shiftKey && k === "i") return false;
            if (e.shiftKey && !e.altKey && (k === "i" || k === "j")) return false;
            return true;
        }
        if (e.keyCode === 121 && e.shiftKey && !e.altKey) return true;
        return ["Enter", "Tab", "Backspace", "Delete", "Escape", "ArrowUp", "ArrowDown", "ArrowLeft",
            "ArrowRight", "Home", "End", "PageUp", "PageDown", "Insert"].includes(key);
    }

    ensure_ime_input() {
        // With the in-app keyboard no DOM text input exists: focusing one opens the browser's.
        if (this.ime_input || !this.a11y?.enabled || this.use_renderstack_keyboard) return;
        const ta = this.ime_input = document.createElement("textarea");
        ta.tabIndex = -1;
        ta.spellcheck = false;
        ta.setAttribute("aria-hidden", "true");
        for (const attr of ["autocomplete", "autocorrect", "autocapitalize"]) ta.setAttribute(attr, "off");
        ta.style.cssText = "position:fixed;left:-100px;top:-100px;width:1px;height:1px;opacity:0;border:0;padding:0;margin:0;resize:none;outline:none;overflow:hidden;pointer-events:none;z-index:1000";
        const send_text = input => {
            if (!input) return;
            this.to_wasm.ToWasmTextInput({was_paste: false, replace_last: false, input});
            this.do_wasm_pump();
        };
        const key_message = (e, key_code) => ({key: {
            key_code, char_code: e.charCode || 0, is_repeat: !!e.repeat,
            time: e.timeStamp / 1000, modifiers: pack_key_modifier(e),
        }});
        ta.addEventListener("compositionstart", () => { this.ime_composing = true; });
        ta.addEventListener("compositionend", e => {
            this.ime_composing = false;
            const text = ta.value || e.data || "";
            ta.value = "";
            send_text(text);
        });
        ta.addEventListener("input", e => {
            if (this.ime_composing || e.isComposing) return;
            const text = ta.value;
            ta.value = "";
            if (text === "\n") {
                // A soft keyboard can commit Enter without an identifiable keydown.
                const message = key_message(e, 13);
                this.flush_coalesced_input();
                this.to_wasm.ToWasmKeyDown(message);
                this.to_wasm.ToWasmKeyUp(message);
                this.do_wasm_pump();
            } else send_text(text);
        });
        for (const [type, down] of [["keydown", true], ["keyup", false]]) {
            ta.addEventListener(type, e => {
                e.stopPropagation();
                if (down) this.resume_audio_from_gesture();
                if (e.isComposing || this.ime_composing || e.keyCode === 229) return;
                if (down && this.should_prevent_ime_keydown(e)) e.preventDefault();
                this.to_wasm[down ? "ToWasmKeyDown" : "ToWasmKeyUp"](key_message(e, e.keyCode));
                this.do_wasm_pump();
            });
        }
        ta.addEventListener("blur", () => {
            this.ime_composing = false;
            ta.value = "";
        });
        document.body.appendChild(ta);
    }

    remove_ime_input() {
        this.ime_input?.remove();
        this.ime_input = null;
        this.ime_composing = false;
    }

    update_ime_input_pos(pos) {
        if (!this.ime_input) return;
        const r = pos && this.canvas.getBoundingClientRect();
        const at = pos && this.logical_to_physical_point(pos.x, pos.y);
        this.ime_input.style.left = (pos ? r.left + at.x : -100) + "px";
        this.ime_input.style.top = (pos ? r.top + at.y : -100) + "px";
    }

    FromWasmShowTextIME(args) {
        if (this.use_renderstack_keyboard) return;
        if (this.a11y?.enabled) {
            if (!this.a11y.isSemanticEditableFocus()) this.update_ime_input_pos(args);
        } else this.update_text_area_pos(this.logical_to_page_point(args.x, args.y));
    }

    FromWasmA11yUpdate(args) {
        try {
            const bytes = new Uint8Array(this.memory.buffer, args.bytes.ptr, args.bytes.len);
            this.a11y.apply(args.window, this.msg_class.a11y.decodeUpdate(bytes));
        } finally { this.free_data_u8(args.bytes); }
    }

    FromWasmA11yActionDone(args) {
        const req = (BigInt(args.req_hi) << 32n) | BigInt(args.req_lo);
        this.a11y?.actionDone(req, args.result);
        window.dispatchEvent(new CustomEvent("makepad-a11y-action-done", {detail: {
            req, result: args.result,
        }}));
    }

    FromWasmHideTextIME() {
        if (this.use_renderstack_keyboard) return;
        if (this.a11y?.enabled) this.update_ime_input_pos(null);
        else this.update_text_area_pos({ x: -3000, y: -3000 });
    }
    // @end text-input

    // @section websocket
    /*
    FromWasmWebSocketOpen(args) {
        let id_lo = args.id_lo;
        let id_hi = args.id_hi;
        let url = args.url;
        let web_socket = new WebSocket(args.url);
        web_socket.binaryType = "arraybuffer";
        this.web_sockets[args.web_socket_id] = web_socket;
        
        web_socket.onclose = e => {
            console.log("Auto reconnecting websocket");
            this.to_wasm.ToWasmWebSocketClose({web_socket_id})
            this.do_wasm_pump();
        }
        web_socket.onerror = e => {
            console.error("Websocket error", e);
            this.to_wasm.ToWasmWebSocketError({id_lo,id_hi, error: "" + e})
            this.do_wasm_pump();
        }
        web_socket.onmessage = e => {
            if(typeof e.data == "string"){
                this.to_wasm.ToWasmWebSocketString({
                    id_lo,id_hi,
                    data: e.data
                })
            }
            else{
                this.to_wasm.ToWasmWebSocketBinary({
                    id_lo,id_hi,
                    data: e.data
                })
            }
            this.do_wasm_pump();
        }
        web_socket.onopen = e => {
            for (let item of web_socket._queue) {
                web_socket.send(item);
            }
            web_socket._queue.length = 0;
            this.to_wasm.ToWasmWebSocketOpen({id_lo,id_hi});
            this.do_wasm_pump();
        }
        web_socket._queue = []
    }*/

    FromWasmWebSocketSend(args) {
        let web_socket = this.web_sockets[args.web_socket_id];
        if (web_socket.readyState == 0) {
            web_socket._queue.push(this.clone_data_u8(args.data))
        }
        else {
            web_socket.send(this.clone_data_u8(args.data));
        }
        this.free_data_u8(args.data);
    }
    // @end websocket

    dispose_audio_worklet(audio_worklet) {
        if (!audio_worklet) {
            return;
        }
        if (audio_worklet.port) {
            audio_worklet.port.onmessage = null;
        }
        audio_worklet.onprocessorerror = null;
        try {
            audio_worklet.disconnect();
        } catch (_error) {
        }
    }

    stop_audio_output() {
        this.audio_start_args = null;
        if (this.audio_callback_watchdog !== null) {
            clearTimeout(this.audio_callback_watchdog);
            this.audio_callback_watchdog = null;
        }
        if (this.audio_startup_cancel) {
            this.audio_startup_cancel();
            this.audio_startup_cancel = null;
        }
        if (this.audio_pump_timer !== null) {
            clearInterval(this.audio_pump_timer);
            this.audio_pump_timer = null;
        }
        if (this.audio_fifo) {
            this.audio_fifo.stop();
            this.audio_fifo = null;
        }
        if (this.audio_worklet) {
            this.dispose_audio_worklet(this.audio_worklet);
            this.audio_worklet = null;
        }
        const audio_context = this.audio_context;
        this.audio_context = null;
        if (audio_context) {
            try {
                const closing = audio_context.close();
                if (closing && typeof closing.catch === "function") {
                    closing.catch(error => {
                        console.error(`web audio: close failed: ${error}`);
                    });
                }
            } catch (error) {
                console.error(`web audio: close failed: ${error}`);
            }
        }
    }

    FromWasmStopAudioOutput(_args) {
        this.stop_audio_output();
    }

    // Without threads: the FIFO topped up (a timer and every animation frame call this,
    // outside any other wasm call).
    pump_audio() {
        const fifo = this.audio_fifo;
        if (!fifo || makepad_crash_reporter.is_wasm_dead()) {
            return;
        }
        if (fifo.pump() > 0 && !this.audio_callback_started) {
            this.audio_callback_started = true;
            if (this.audio_callback_watchdog !== null) {
                clearTimeout(this.audio_callback_watchdog);
                this.audio_callback_watchdog = null;
            }
            console.log(
                `web audio: fifo running state=${this.audio_context.state} sample_rate=${fifo.sample_rate} lead=${fifo.lead_frames} frames`,
            );
        }
    }

    // A page opened with ?test=1: the app's media clock and the output's state, for a
    // test harness: `makepad_test_clock`, and the harness's own hooks where it defined
    // them (`__bt_film_time`, `__bt_heard_time`, `__bt_audio`). Nothing is logged.
    FromWasmTestClock(args) {
        const audio = this.audio_fifo ? this.audio_fifo.stats() : null;
        const clock = {
            at: performance.now(),
            film: args.film,
            rendered: args.rendered,
            speed: args.speed,
            audio,
            // The media time heard now: the rendered end, moved back by what is still
            // between it and the ear.
            heard: audio ? args.rendered - args.speed * (audio.written - audio.heard_frame) / audio.sample_rate : null,
        };
        globalThis.makepad_test_clock = clock;
        globalThis.__bt_film_time?.(clock.film);
        globalThis.__bt_heard_time?.(clock.heard);
        globalThis.__bt_audio?.(clock.audio);
    }

    watch_audio_callback(audio_context) {
        if (!this.audio_worklet
            || this.audio_callback_started
            || this.audio_callback_watchdog !== null) {
            return;
        }
        this.audio_callback_watchdog = setTimeout(() => {
            this.audio_callback_watchdog = null;
            if (this.audio_context === audio_context && !this.audio_callback_started) {
                console.error(
                    `web audio: callback never called state=${audio_context.state} sample_rate=${audio_context.sampleRate} buffer=pending`,
                );
            }
        }, 3000);
    }

    resume_audio_from_gesture() {
        this.had_user_gesture = true;
        if (!this.audio_context && this.audio_start_args) {
            const args = this.audio_start_args;
            this.audio_start_args = null;
            this.start_audio_output(args, 1);
            return;
        }
        const audio_context = this.audio_context;
        if (!audio_context) {
            return;
        }
        if (audio_context.state === "running") {
            this.watch_audio_callback(audio_context);
            return;
        }
        if (audio_context.state === "closed") {
            return;
        }
        // Every gesture asks again while the context is not running. WebKit grants
        // activation on pointerup/touchend, not on touchstart, and a resume() asked
        // without activation stays pending (it never settles): waiting for it skipped
        // the touchend that could start the sound (iOS played silently). Asking again
        // is harmless: resume() of a running context resolves at once. An iOS context
        // "interrupted" by a call or another app also comes back this way.
        audio_context.resume().then(() => {
            if (this.audio_context !== audio_context) {
                return;
            }
            if (audio_context.state === "running") {
                this.watch_audio_callback(audio_context);
            }
        }).catch(error => {
            console.error(
                `web audio: resume failed state=${audio_context.state} sample_rate=${audio_context.sampleRate} buffer=pending: ${error}`,
            );
        });
    }

    FromWasmStartAudioOutput(args) {
        if (this.audio_context) {
            return
        }
        // The web's rule: an output is created inside a user gesture. The wasm asks at
        // start-up; the first click or key press creates the context and the worklet.
        if (!this.had_user_gesture) {
            this.audio_start_args = args;
            return;
        }
        this.start_audio_output(args, 1);
    }

    start_audio_output(args, attempt) {
        if (this.audio_context) {
            return
        }
        let audio_context;
        try {
            audio_context = new AudioContext({
                latencyHint: "interactive"
            });
        } catch (error) {
            console.error(`web audio: context creation failed: ${error}`);
            return;
        }
        this.audio_context = audio_context;
        this.audio_callback_started = false;
        // iOS: Web Audio is an "ambient" session by default, which the ring/silent switch
        // mutes; a film or app that plays sound is "playback". And the context must be
        // resumed while the gesture that created it is still on the stack.
        if (navigator.audioSession) {
            try { navigator.audioSession.type = "playback"; } catch (_e) {}
        }
        if (audio_context.state === "suspended") {
            audio_context.resume().catch(() => {});
        }

        const start_worklet = async () => {
            let cancel_startup;
            const cancelled = new Promise((_, reject) => {
                cancel_startup = () => reject(new Error("audio startup cancelled"));
            });
            this.audio_startup_cancel = cancel_startup;
            if (this.wasm._secondary_ready) {
                await Promise.race([this.wasm._secondary_ready, cancelled]);
            }
            if (this.audio_context !== audio_context) {
                throw new Error("audio startup cancelled");
            }
            // Shared memory: the wasm renders on the audio thread (the threads' worklet). Else
            // the UI thread renders ahead into a FIFO the worklet plays (makepad_audio_fifo_worklet).
            const threaded = this.wasm._has_thread_support;
            let thread_info = null;
            let module_url = null;
            // @section threads
            if (threaded) {
                // alloc_thread_stack(request_id, context_ptr, stack_size): the audio thread has no
                // spawn request, and its context pointer is the wasm audio access — passing it as
                // the request id left the worklet reading its audio state from address zero.
                thread_info = this.alloc_thread_stack(0, args.context_ptr);
                if (!thread_info) {
                    throw new Error("thread stack allocation prerequisites are unavailable");
                }
                module_url = globalThis.makepad_audio_worklet_url || "./makepad_platform/audio_worklet.js";
            }
            // @end threads
            if (module_url === null) {
                module_url = makepad_audio_fifo_worklet_url();
            }

            // A stalled module load (seen: it never settles until a second context exists)
            // is not waited on forever — the deadline fails this attempt, and the retry below
            // starts over on a fresh context.
            let load_timeout = null;
            try {
                await Promise.race([
                    audio_context.audioWorklet.addModule(module_url, { credentials: 'omit' }),
                    new Promise((_, reject) => {
                        load_timeout = setTimeout(() => reject(new Error("worklet module load stalled")), 4000);
                    }),
                    cancelled,
                ]);
            } finally {
                if (load_timeout !== null) {
                    clearTimeout(load_timeout);
                }
                if (this.audio_startup_cancel === cancel_startup) {
                    this.audio_startup_cancel = null;
                }
            }
            if (this.audio_context !== audio_context) {
                throw new Error("audio startup cancelled");
            }

            if (!threaded) {
                const audio_worklet = new AudioWorkletNode(audio_context, "makepad-audio-fifo", {
                    numberOfInputs: 0,
                    numberOfOutputs: 1,
                    outputChannelCount: [2],
                });
                const fifo = new MakepadAudioFifoOutput(audio_context, audio_worklet.port, (frames, stream_frame, heard_at) => {
                    const ptr = this.exports.wasm_audio_output_entrypoint(
                        args.context_ptr, frames, 2, audio_context.sampleRate, stream_frame, heard_at,
                    );
                    return new Float32Array(this.memory.buffer, ptr, frames * 2);
                });
                audio_worklet.onprocessorerror = (err) => {
                    console.error(`web audio: processor failed: ${err}`);
                };
                audio_worklet.connect(audio_context.destination);
                return { audio_worklet, fifo };
            }

            const audio_worklet = new AudioWorkletNode(audio_context, 'audio-worklet', {
                numberOfInputs: 0,
                numberOfOutputs: 1,
                outputChannelCount: [2],
                // The worklet's monotonic clock is the page's (performance.now()).
                processorOptions: { thread_info, time_origin: performance.timeOrigin }
            });

            audio_worklet.port.onmessage = (e) => {
                if (this.audio_context !== audio_context) {
                    return;
                }
                let data = e.data;
                switch (data.message_type) {
                    case "console_log":
                        console.log(data.value);
                        break;

                    case "console_error":
                        console.error(data.value);
                        break;

                    case "wake_ui":
                        // the audio thread raised the UI signal (meters, transport state): pump like a wake
                        this.js_wake_ui();
                        break;

                    case "audio_callback_started":
                        this.audio_callback_started = true;
                        if (this.audio_callback_watchdog !== null) {
                            clearTimeout(this.audio_callback_watchdog);
                            this.audio_callback_watchdog = null;
                        }
                        console.log(
                            `web audio: callback running state=${audio_context.state} sample_rate=${data.sample_rate} buffer=${data.frames}x${data.channels}`,
                        );
                        break;
                }
            };
            audio_worklet.onprocessorerror = (err) => {
                console.error(`web audio: processor failed: ${err}`);
            }
            audio_worklet.connect(audio_context.destination);

            return { audio_worklet, fifo: null };
        };

        start_worklet().then(({ audio_worklet, fifo }) => {
            if (this.audio_context !== audio_context) {
                if (fifo) {
                    fifo.stop();
                }
                this.dispose_audio_worklet(audio_worklet);
                return;
            }
            this.audio_worklet = audio_worklet;
            if (fifo) {
                this.audio_fifo = fifo;
                this.audio_pump_timer = setInterval(() => this.pump_audio(), MAKEPAD_AUDIO_PUMP_INTERVAL_S * 1000);
                this.pump_audio();
            }
            if (audio_context.state === "running") {
                this.watch_audio_callback(audio_context);
            }
        }).catch(error => {
            if (this.audio_context !== audio_context) {
                return;
            }
            console.error(`web audio: start failed (attempt ${attempt}): ${error}`);
            this.audio_context = null;
            audio_context.close().catch(() => {});
            if (attempt < 3) {
                this.start_audio_output(args, attempt + 1);
            }
        });
    }

    FromWasmQueryAudioDevices(args) {
        const publish_devices = (devices_enum) => {
            let devices = []
            for (let device of devices_enum) {
                if (device.kind == "audioinput") {
                    devices.push({
                        web_device_id: "" + device.deviceId,
                        label: "" + device.label,
                        is_output: false
                    });
                }
            }
            // AudioContext.destination is the browser-selected output. Until
            // this backend supports setSinkId, expose that one honest route
            // instead of device choices FromWasmStartAudioOutput cannot use.
            const output = devices_enum.find(device =>
                device.kind == "audiooutput" && device.deviceId == "default"
            ) || devices_enum.find(device => device.kind == "audiooutput");
            devices.push({
                web_device_id: output ? "" + output.deviceId : "default",
                label: output && output.label ? "" + output.label : "Browser audio",
                is_output: true
            });
            this.to_wasm.ToWasmAudioDeviceList({ devices });
            this.do_wasm_pump();
        };
        const query = navigator.mediaDevices?.enumerateDevices();
        if (!query) {
            console.warn("web audio: device enumeration unavailable; using browser default");
            publish_devices([]);
            return;
        }
        query.then(publish_devices).catch(error => {
            console.warn(`web audio: device enumeration failed; using browser default: ${error}`);
            publish_devices([]);
        });
    }

    // @section midi
    FromWasmUseMidiInputs(args) {
        outer:
        for (let input of this.midi_inputs) {
            for (let uid of args.input_uids) {
                if (input.uid == uid) {
                    input.port.onmidimessage = (e) => {
                        let data = e.data;
                        this.to_wasm.ToWasmMidiInputData({
                            uid,
                            data: (data[0] << 16) | (data[1] << 8) | data[2],
                        });
                        this.do_wasm_pump();
                    }
                    continue outer;
                }
            }
            input.onmidimessage = undefined
        }
    }

    FromWasmSendMidiOutput(args) {
        for (let output of this.midi_outputs) {
            if (output.uid == args.uid) {
                output.port.send([(data >> 16) & 0xff, (data >> 8) & 0xff, (data >> 0) & 0xff]);
            }
        }
    }

    FromWasmQueryMidiPorts() {
        if (this.reload_midi_ports) {
            return this.reload_midi_ports();
        }
        if (navigator.requestMIDIAccess) {
            navigator.requestMIDIAccess().then((midi) => {
                this.reload_midi_ports = () => {
                    this.midi_inputs.length = 0;
                    this.midi_outputs.length = 0;
                    let ports = [];
                    for (let input_pair of midi.inputs) {
                        let port = input_pair[1];
                        this.midi_inputs.push({
                            uid: "" + port.id,
                            port
                        });
                        ports.push({
                            uid: "" + port.id,
                            name: port.name,
                            is_output: false
                        });
                    }
                    for (let output_pair of midi.outputs) {
                        let port = output_pair[1];
                        this.midi_outputs.push({
                            uid: "" + port.id,
                            port
                        });
                        ports.push({
                            uid: "" + port.id,
                            name: port.name,
                            is_output: true
                        });
                    }
                    this.to_wasm.ToWasmMidiPortList({ ports });
                    this.do_wasm_pump();
                }
                midi.onstatechange = (e) => {
                    this.reload_midi_ports();
                }
                this.reload_midi_ports();
            }, () => {});
        }
    }
    // @end midi

    // @section xr
    FromWasmStartPresentingXR() {

    }
    // @end xr

    // @section threads
    alloc_thread_stack(request_id, context_ptr, requested_stack_size) {
        if (!this.wasm._has_thread_support) {
            console.warn("alloc_thread_stack unavailable: wasm threading support is disabled");
            return null;
        }
        if (this.exports.__stack_pointer === undefined) {
            console.warn("alloc_thread_stack unavailable: missing __stack_pointer export");
            return null;
        }
        var ret = {
            request_id,
            module: this.wasm._module,
            secondary_module: this.wasm._secondary_module,
            memory: this.wasm._memory,
            context_ptr
        };
        // @section bindgen
        if (typeof this.exports.__wbindgen_start !== 'undefined') {
            if (requested_stack_size && requested_stack_size !== this.thread_stack_size) {
                console.warn("custom worker stack size is unavailable for wasm-bindgen workers");
                return null;
            }
            ret.wasm_bindgen = true;
            return ret;
        }
        // @end bindgen
        if (this.exports.__tls_size === undefined) {
            console.warn("alloc_thread_stack unavailable: missing __tls_size export");
            return null;
        }
        if (typeof this.exports.wasm_thread_alloc_tls_and_stack !== "function") {
            console.warn("alloc_thread_stack unavailable: missing wasm_thread_alloc_tls_and_stack export");
            return null;
        }
        const raw_tls_size = this.exports.__tls_size.value;
        const tls_size = (raw_tls_size + 7) & ~7;
        // Manual workers use a real 2 MiB default. A validated Rust
        // ThreadOptions::stack_size can override it per worker.
        const stack_size = requested_stack_size || this.thread_stack_size;
        if (((tls_size + stack_size) & 7) !== 0) {
            console.warn("alloc_thread_stack unavailable: stack size is not 8-byte aligned");
            return null;
        }
        const alloc_words = (tls_size + stack_size) >> 3;
        const arena_index = this.thread_stack_arena.findIndex(block => block.words === alloc_words);
        if (arena_index >= 0) {
            const block = this.thread_stack_arena.splice(arena_index, 1)[0];
            ret.tls_ptr = block.ptr;
        } else {
            ret.tls_ptr = this.exports.wasm_thread_alloc_tls_and_stack(alloc_words);
            this.update_array_buffer_refs();
        }
        ret.alloc_words = alloc_words;
        ret.stack_ptr = ret.tls_ptr + tls_size + stack_size - 8;
        ret.wasm_bindgen = false;
        return ret;
    }

    // thanks to JP Posma with Zaplib for figuring out how to do the stack_pointer export without wasm bindgen
    // https://github.com/Zaplib/zaplib/blob/650305c856ea64d9c2324cbd4b8751ffbb971ac3/zaplib/cargo-zaplib/src/build.rs#L48
    // https://github.com/Zaplib/zaplib/blob/7cb3bead16f963e60c840aa2be3bf28a47ac533e/zaplib/web/common.ts#L313
    // And Ingvar Stepanyan for https://web.dev/webassembly-threads/
    // example build command:
    // RUSTFLAGS="-C target-feature=+atomics,+bulk-memory,+mutable-globals -C link-arg=--export=__stack_pointer" cargo build -p thing_to_compile --target=wasm32-unknown-unknown -Z build-std=panic_abort,std
    create_thread(args) {
        let allocated_thread_info = null;
        (async () => {
            if (this.wasm._secondary_ready) {
                await this.wasm._secondary_ready;
            }
            if (!this.wasm._has_thread_support) {
                throw new Error("wasm file was not compiled with threading support");
            }
            let thread_info = this.alloc_thread_stack(args.request_id, args.context_ptr, args.stack_size);
            if (!thread_info) {
                throw new Error("thread stack allocation prerequisites are missing");
            }
            allocated_thread_info = thread_info;
            // A classic worker (web_worker.js imports nothing): an opaque-origin,
            // cross-origin-isolated frame refuses a module worker from a blob.
            const worker_options = { name: args.name || `makepad-worker-${args.request_id}` };
            // @section bindgen
            // wasm-bindgen's worker imports its glue (cargo-makepad --bindgen).
            if (thread_info.wasm_bindgen) worker_options.type = 'module';
            // @end bindgen
            let worker = new Worker(
                globalThis.makepad_web_worker_url || './makepad_platform/web_worker.js',
                worker_options
            );
            const record = { worker, thread_info, started: false, closed: false };
            this.workers.set(args.request_id, record);
            const release = () => {
                if (record.closed) {
                    return;
                }
                record.closed = true;
                worker.terminate();
                this.workers.delete(args.request_id);
                if (!thread_info.wasm_bindgen && thread_info.tls_ptr) {
                    this.thread_stack_arena.push({ ptr: thread_info.tls_ptr, words: thread_info.alloc_words });
                }
            };
            worker.onmessage = event => {
                if (record.closed) {
                    return;
                }
                const message = event.data || {};
                const message_kind = message.kind || message.type;
                if (message_kind === 'breadcrumb') {
                    const level = ["log", "warn", "error"].includes(message.level)
                        ? message.level
                        : "log";
                    const text = message.text || "";
                    makepad_crash_reporter.add_breadcrumb(`worker.${level}`, [text], args.request_id);
                    const key = `${level}\n${text}`;
                    const now = performance.now();
                    const previous = this.worker_console_recent.get(key);
                    this.worker_console_recent.set(key, now);
                    if (previous === undefined || now - previous > 100) {
                        makepad_page_console[level](`[worker ${args.request_id}] ${text}`);
                    }
                    if (this.worker_console_recent.size > 100) {
                        for (const [old_key, seen_at] of this.worker_console_recent) {
                            if (now - seen_at > 100) {
                                this.worker_console_recent.delete(old_key);
                            }
                        }
                    }
                } else if (message_kind === 'panic') {
                    record.last_panic = { text: String(message.text || ""), time: Date.now() };
                } else if (message_kind === 'spawn_request') {
                    this.create_thread(message);
                } else if (message_kind === 'wake_ui') {
                    this.js_wake_ui();
                } else if (message_kind === 'started') {
                    record.started = true;
                    this.exports.wasm_thread_started(args.request_id);
                } else if (message_kind === 'finished') {
                    this.exports.wasm_thread_finished(args.request_id);
                    release();
                } else if (message_kind === 'trapped') {
                    report_browser_issue("worker.error", {
                        worker_index: args.request_id,
                        message: message.message || message.error || "worker trapped",
                        filename: message.filename || "",
                        lineno: message.lineno || 0,
                        stack: message.stack || "",
                        panic: record.last_panic && Date.now() - record.last_panic.time <= 1000
                            ? record.last_panic.text
                            : ""
                    });
                    this.exports.wasm_thread_worker_lost(args.request_id);
                    release();
                } else if (message_kind === 'failed_to_start') {
                    report_browser_issue("worker.error", {
                        worker_index: args.request_id,
                        message: message.message || message.error || "worker failed to start",
                        filename: message.filename || "",
                        lineno: message.lineno || 0,
                        stack: message.stack || ""
                    });
                    this.exports.wasm_thread_failed_to_start(args.request_id);
                    release();
                }
            };
            const on_worker_error = error => {
                if (record.closed) {
                    return;
                }
                console.error(error);
                report_browser_issue("worker.error", {
                    worker_index: args.request_id,
                    message: error && error.message ? String(error.message) : String(error),
                    filename: error && error.filename ? String(error.filename) : "",
                    lineno: error && error.lineno ? error.lineno : 0,
                    colno: error && error.colno ? error.colno : 0,
                    stack: error && error.error && error.error.stack ? String(error.error.stack) : "",
                    panic: record.last_panic && Date.now() - record.last_panic.time <= 1000
                        ? record.last_panic.text
                        : ""
                });
                if (record.started) {
                    this.exports.wasm_thread_worker_lost(args.request_id);
                } else {
                    this.exports.wasm_thread_failed_to_start(args.request_id);
                }
                release();
            };
            worker.onerror = on_worker_error;
            worker.addEventListener("error", on_worker_error);
            worker.addEventListener("messageerror", error => {
                if (record.closed) {
                    return;
                }
                report_browser_issue("worker.error", {
                    worker_index: args.request_id,
                    message: error && error.message ? String(error.message) : "worker message could not be decoded",
                    filename: "",
                    lineno: 0,
                    stack: ""
                });
                if (record.started) {
                    this.exports.wasm_thread_worker_lost(args.request_id);
                } else {
                    this.exports.wasm_thread_failed_to_start(args.request_id);
                }
                release();
            });
            worker.postMessage(thread_info);
            this.start_signal_poll();
        })().catch(err => {
            console.error(err);
            report_browser_issue("worker.error", {
                worker_index: args.request_id,
                message: err && err.message ? String(err.message) : String(err),
                filename: err && err.fileName ? String(err.fileName) : "",
                lineno: err && err.lineNumber ? err.lineNumber : 0,
                stack: err && err.stack ? String(err.stack) : ""
            });
            const record = this.workers.get(args.request_id);
            if (record) {
                record.closed = true;
                record.worker.terminate();
                this.workers.delete(args.request_id);
            }
            if (allocated_thread_info && !allocated_thread_info.wasm_bindgen) {
                this.thread_stack_arena.push({
                    ptr: allocated_thread_info.tls_ptr,
                    words: allocated_thread_info.alloc_words
                });
            }
            this.exports.wasm_thread_failed_to_start(args.request_id);
        });
    }

    // @end threads

    start_signal_poll() {
        // Workers post wake_ui for immediate delivery. Keep a fallback only
        // while a worker exists, including its final outstanding signals.
        if (this.poll_timer || !this.wasm?._has_thread_support || !this.workers.size) return;
        this.poll_timer = window.setInterval(() => {
            const dead = makepad_crash_reporter.is_wasm_dead();
            if (dead || !this.workers.size) {
                window.clearInterval(this.poll_timer);
                this.poll_timer = 0;
            }
            if (!dead) this.deliver_signals();
        }, 250);
    }

    // @section legacy-http
    parse_and_set_headers(request, headers_string) {
        let lines = headers_string.split("\r\n");
        for (let line of lines) {
            let parts = line.split(": ");
            if (parts.length == 2) {
                request.setRequestHeader(parts[0], parts[1]);
            }
        }
    }
    // @end legacy-http

    id_to_key(id_lo, id_hi) {
        return `${id_lo}:${id_hi}`;
    }

    alloc_u8(input_u8) {
        let ptr = this.wasm_new_data_u8(input_u8.length);
        let out = new Uint8Array(this.memory.buffer, ptr, input_u8.length);
        out.set(input_u8);
        return { ptr, len: input_u8.length };
    }

    string_to_u8(s) {
        const encoder = new TextEncoder();
        return this.alloc_u8(encoder.encode(s));
    }

    array_to_u8(u8_array) {
        return this.alloc_u8(u8_array);
    }

    u8_to_array(ptr, len) {
        let u8 = new Uint8Array(this.memory.buffer, ptr, len);
        let copy = new Uint8Array(len);
        copy.set(u8);
        return copy;
    }

    js_network_http_request(
        request_id_lo,
        request_id_hi,
        metadata_id_lo,
        metadata_id_hi,
        url_ptr,
        url_len,
        method_ptr,
        method_len,
        headers_ptr,
        headers_len,
        body_ptr,
        body_len,
        max_body_lo,
        max_body_hi
    ) {
        let url = this.u8_to_string(url_ptr, url_len);
        let method = this.u8_to_string(method_ptr, method_len);
        let headers_raw = this.u8_to_string(headers_ptr, headers_len);
        let body = body_len > 0 ? this.u8_to_array(body_ptr, body_len) : undefined;
        let request_key = this.id_to_key(request_id_lo, request_id_hi);
        let max_body = max_body_lo + max_body_hi * 4294967296;
        let headers = new Headers();
        for (let line of headers_raw.split("\r\n")) {
            if (!line) {
                continue;
            }
            let sep = line.indexOf(":");
            if (sep <= 0) {
                continue;
            }
            let key = line.slice(0, sep).trim();
            let value = line.slice(sep + 1).trim();
            if (!key) {
                continue;
            }
            try {
                headers.append(key, value);
            }
            catch (_error) {
            }
        }

        let parsed_url;
        try {
            parsed_url = new URL(url, window.location.href);
        }
        catch (_error) {
            parsed_url = new URL(window.location.href);
        }
        const telemetry = new URLSearchParams(parsed_url.hash.slice(1));
        const is_archive = telemetry.get("makepad-http") === "archive";
        const is_archive_range = is_archive && telemetry.get("range") === "1";
        const tile_keys = telemetry.get("tiles") || "-";
        const priority = Number(telemetry.get("priority") || Number.MAX_SAFE_INTEGER);
        const range_bytes = Number(telemetry.get("bytes") || 0);
        parsed_url.hash = "";
        const fetch_url = parsed_url.href;
        const host_key = parsed_url.origin;
        const entry = {
            request_key,
            request_id_lo,
            request_id_hi,
            metadata_id_lo,
            metadata_id_hi,
            fetch_url,
            method,
            headers,
            body,
            max_body,
            host_key,
            is_archive,
            is_archive_range,
            tile_keys,
            priority,
            range_bytes,
            state: "queued",
            controller: null,
            stall_timer: null,
            started_at: 0,
            response_bytes: 0,
        };
        this.network_http_requests.set(request_key, entry);
        if (!is_archive) {
            this.network_http_dispatch(entry);
            return;
        }
        let host = this.network_http_hosts.get(host_key);
        if (!host) {
            host = { active: 0, pending: 0, queue: [], round: null };
            this.network_http_hosts.set(host_key, host);
        }
        host.pending += 1;
        host.queue.push(entry);
        host.queue.sort((left, right) =>
            left.priority - right.priority
            || right.range_bytes - left.range_bytes
            || left.fetch_url.localeCompare(right.fetch_url)
        );
        this.network_http_pump(host_key);
    }

    network_http_pump(host_key) {
        const host = this.network_http_hosts.get(host_key);
        if (!host) {
            return;
        }
        while (host.active < 5 && host.queue.length > 0) {
            const entry = host.queue.shift();
            if (this.network_http_requests.get(entry.request_key) !== entry) {
                continue;
            }
            host.active += 1;
            this.network_http_dispatch(entry);
        }
    }

    network_http_dispatch(entry) {
        if (this.offline_resources_only) {
            this.network_http_dispatch_offline(entry);
            return;
        }
        entry.state = "active";
        entry.controller = new AbortController();
        entry.started_at = performance.now();
        if (entry.is_archive_range) {
            let host = this.network_http_hosts.get(entry.host_key);
            if (!host.round) {
                host.round = {
                    started_at: entry.started_at,
                    ranges: 0,
                    bytes: 0,
                    tiles: new Set(),
                };
            }
            host.round.ranges += 1;
            for (const key of entry.tile_keys.split(",")) {
                if (key && key !== "-") {
                    host.round.tiles.add(key);
                }
            }
        }
        const arm_stall_timer = () => {
            if (entry.stall_timer !== null) {
                window.clearTimeout(entry.stall_timer);
            }
            entry.stall_timer = window.setTimeout(() => {
                entry.controller.abort("HTTP request stalled for 20 seconds after dispatch");
            }, 20000);
        };
        arm_stall_timer();
        this.exports.wasm_network_http_progress(
            entry.request_id_lo,
            entry.request_id_hi,
            0,
            0
        );
        fetch(entry.fetch_url, {
            method: entry.method,
            headers: entry.headers,
            body: entry.body,
            signal: entry.controller.signal,
            redirect: "manual",
        }).then(async response => {
            arm_stall_timer();
            let response_headers = "";
            response.headers.forEach((value, key) => {
                response_headers += `${key}: ${value}\r\n`;
            });
            const declared = response.headers.get("content-length");
            if (entry.method !== "HEAD" && declared !== null && Number(declared) > entry.max_body) {
                entry.controller.abort();
                throw "response body exceeds configured limit";
            }
            let chunks = [];
            let response_body_len = 0;
            if (response.body !== null) {
                const reader = response.body.getReader();
                for (;;) {
                    const item = await reader.read();
                    if (item.done) {
                        break;
                    }
                    arm_stall_timer();
                    response_body_len += item.value.byteLength;
                    if (response_body_len > entry.max_body) {
                        entry.controller.abort();
                        throw "response body exceeds configured limit";
                    }
                    chunks.push(item.value);
                }
            }
            let response_body = new Uint8Array(response_body_len);
            let body_at = 0;
            for (const chunk of chunks) {
                response_body.set(chunk, body_at);
                body_at += chunk.byteLength;
            }
            let headers_u8 = this.string_to_u8(response_headers);
            let body_u8 = this.array_to_u8(response_body);
            entry.response_bytes = response_body.length;
            if (response.status >= 400) {
                console.error("[makepad][http][fail]", response.status, entry.fetch_url);
            }
            this.exports.wasm_network_http_response(
                entry.request_id_lo,
                entry.request_id_hi,
                entry.metadata_id_lo,
                entry.metadata_id_hi,
                response.status,
                headers_u8.ptr,
                headers_u8.len,
                body_u8.ptr,
                body_u8.len
            );
        }).catch(error => {
            console.error(
                "[makepad][http][err]",
                entry.method,
                entry.fetch_url,
                "" + error,
                `tiles=${entry.tile_keys}`
            );
            let message_u8 = this.string_to_u8("" + error);
            this.exports.wasm_network_http_error(
                entry.request_id_lo,
                entry.request_id_hi,
                entry.metadata_id_lo,
                entry.metadata_id_hi,
                message_u8.ptr,
                message_u8.len
            );
        }).finally(() => {
            this.network_http_finish(entry);
        });
    }

    network_http_finish(entry) {
        if (entry.stall_timer !== null) {
            window.clearTimeout(entry.stall_timer);
            entry.stall_timer = null;
        }
        if (this.network_http_requests.get(entry.request_key) === entry) {
            this.network_http_requests.delete(entry.request_key);
        }
        entry.state = "done";
        if (!entry.is_archive) {
            return;
        }
        const host = this.network_http_hosts.get(entry.host_key);
        if (!host) {
            return;
        }
        host.active = Math.max(0, host.active - 1);
        host.pending = Math.max(0, host.pending - 1);
        if (host.round && entry.is_archive_range) {
            host.round.bytes += entry.response_bytes;
        }
        this.network_http_pump(entry.host_key);
        if (host.pending === 0) {
            if (host.round) {
                host.round = null;
            }
            if (host.active === 0 && host.queue.length === 0) {
                this.network_http_hosts.delete(entry.host_key);
            }
        }
    }

    js_network_http_cancel(request_id_lo, request_id_hi) {
        let request_key = this.id_to_key(request_id_lo, request_id_hi);
        let entry = this.network_http_requests.get(request_key);
        if (!entry) {
            return;
        }
        if (entry.is_archive && entry.state === "queued") {
            const host = this.network_http_hosts.get(entry.host_key);
            if (host) {
                host.queue = host.queue.filter(item => item !== entry);
                host.pending = Math.max(0, host.pending - 1);
                if (host.pending === 0 && host.round) {
                    host.round = null;
                }
            }
            this.network_http_requests.delete(request_key);
            entry.state = "cancelled";
            const message_u8 = this.string_to_u8("HTTP request cancelled before dispatch");
            this.exports.wasm_network_http_error(
                entry.request_id_lo,
                entry.request_id_hi,
                entry.metadata_id_lo,
                entry.metadata_id_hi,
                message_u8.ptr,
                message_u8.len
            );
            if (host && host.pending === 0 && host.active === 0) {
                this.network_http_hosts.delete(entry.host_key);
            }
            return;
        }
        if (entry.is_archive && entry.state === "active") {
            return;
        }
        entry.controller.abort();
        this.network_http_requests.delete(request_key);
    }

    // @section websocket
    js_network_ws_open(socket_id_lo, socket_id_hi, url_ptr, url_len, _headers_ptr, _headers_len) {
        let socket_key = this.id_to_key(socket_id_lo, socket_id_hi);
        let url = this.u8_to_string(url_ptr, url_len);
        let web_socket = new WebSocket(url);
        web_socket.binaryType = "arraybuffer";
        this.network_web_sockets[socket_key] = web_socket;
        web_socket.onclose = _e => {
            this.exports.wasm_network_ws_closed(socket_id_lo, socket_id_hi);
            delete this.network_web_sockets[socket_key];
        };
        web_socket.onerror = e => {
            let message = this.string_to_u8("" + e);
            this.exports.wasm_network_ws_error(
                socket_id_lo,
                socket_id_hi,
                message.ptr,
                message.len
            );
        };
        web_socket.onmessage = e => {
            if (typeof e.data == "string") {
                let data = this.string_to_u8("" + e.data);
                this.exports.wasm_network_ws_text(
                    socket_id_lo,
                    socket_id_hi,
                    data.ptr,
                    data.len
                );
            }
            else {
                let data = this.array_to_u8(new Uint8Array(e.data));
                this.exports.wasm_network_ws_binary(
                    socket_id_lo,
                    socket_id_hi,
                    data.ptr,
                    data.len
                );
            }
        };
        web_socket.onopen = _e => {
            this.exports.wasm_network_ws_opened(socket_id_lo, socket_id_hi);
        };
    }

    js_network_ws_send_binary(socket_id_lo, socket_id_hi, data_ptr, data_len) {
        let socket = this.network_web_sockets[this.id_to_key(socket_id_lo, socket_id_hi)];
        if (socket && socket.readyState === WebSocket.OPEN) {
            socket.send(this.u8_to_array(data_ptr, data_len));
        }
    }

    js_network_ws_send_text(socket_id_lo, socket_id_hi, data_ptr, data_len) {
        let socket = this.network_web_sockets[this.id_to_key(socket_id_lo, socket_id_hi)];
        if (socket && socket.readyState === WebSocket.OPEN) {
            socket.send(this.u8_to_string(data_ptr, data_len));
        }
    }

    js_network_ws_close(socket_id_lo, socket_id_hi) {
        let socket_key = this.id_to_key(socket_id_lo, socket_id_hi);
        let socket = this.network_web_sockets[socket_key];
        if (socket) {
            socket.close();
            delete this.network_web_sockets[socket_key];
        }
    }
    // @end websocket

    // @section legacy-http
    FromWasmHTTPRequest(args) {
        const req = new XMLHttpRequest();
        this.legacy_http_requests.add(req);
        req.open(args.method, args.url);
        req.responseType = "arraybuffer";
        this.parse_and_set_headers(req, args.headers);

        const body = this.clone_data_u8(args.body);

        req.addEventListener("load", event => {
            let responseEvent = event.target;
            if (responseEvent.status < 200 || responseEvent.status >= 300) {
                report_browser_issue("xhr.http_error", {
                    method: args.method,
                    url: args.url,
                    status: responseEvent.status,
                });
            }

            this.to_wasm.ToWasmHTTPResponse({
                request_id_lo: args.request_id_lo,
                request_id_hi: args.request_id_hi,
                metadata_id_lo: args.metadata_id_lo,
                metadata_id_hi: args.metadata_id_hi,
                status: responseEvent.status,
                body: responseEvent.response,
                headers: responseEvent.getAllResponseHeaders()
            });
            this.do_wasm_pump();
        });

        req.addEventListener("error", event => {
            let errorMessage = "An error occurred with the HTTP request.";
            if (!navigator.onLine) {
                errorMessage = "The browser is offline.";
            }
            report_browser_issue("xhr.error", {
                method: args.method,
                url: args.url,
                message: errorMessage,
            });

            this.to_wasm.ToWasmHttpRequestError({
                request_id_lo: args.request_id_lo,
                request_id_hi: args.request_id_hi,
                error: errorMessage,
            });
            this.do_wasm_pump();
        });

        req.addEventListener("timeout", event => {
            report_browser_issue("xhr.timeout", {
                method: args.method,
                url: args.url,
            });
            this.to_wasm.ToWasmHttpRequestError({
                request_id_lo: args.request_id_lo,
                request_id_hi: args.request_id_hi,
                error: "The HTTP request timed out.",
            });
            this.do_wasm_pump();
        });

        req.addEventListener("abort", event => {
            report_browser_issue("xhr.abort", {
                method: args.method,
                url: args.url,
            });
            this.to_wasm.ToWasmHttpRequestError({
                request_id_lo: args.request_id_lo,
                request_id_hi: args.request_id_hi,
                error: "The HTTP request was aborted.",
            });
            this.do_wasm_pump();
        });

        req.addEventListener("progress", event => {
            if (event.lengthComputable) {
                this.to_wasm.ToWasmHttpResponseProgress({
                    request_id_lo: args.request_id_lo,
                    request_id_hi: args.request_id_hi,
                    loaded: event.loaded,
                    total: event.total,
                });
                this.do_wasm_pump();
            }
        });

        req.upload.addEventListener("progress", (event) => {
            if (event.lengthComputable) {
                this.to_wasm.ToWasmHttpUploadProgress({
                    request_id_lo: args.request_id_lo,
                    request_id_hi: args.request_id_hi,
                    loaded: event.loaded,
                    total: event.total,
                });
                this.do_wasm_pump();
            }
        });
        req.addEventListener("loadend", () => {
            this.legacy_http_requests.delete(req);
        });

        try {
            req.send(body);
        } finally {
            this.free_data_u8(args.body);
        }
    }

    FromWasmCancelHTTPRequest(args) {
        // Web doesn't provide a way to cancel XHR requests by ID
        // This would require tracking requests, which we don't currently do
    }
    // @end legacy-http

    // @section file-dialog
    FromWasmSetVirtualFileLimits(args) {
        this.virtual_file_max_size = args.max_file_size;
        this.virtual_file_max_total_size = args.max_total_size;
    }

    read_virtual_files(file_list, max_file_size, max_total_size) {
        const files = Array.from(file_list);
        let total = 0;
        for (const file of files) {
            if (file.size > max_file_size) {
                return Promise.reject(new Error(
                    `file '${file.name}' is ${file.size} bytes, exceeding the per-file limit of ${max_file_size} bytes`
                ));
            }
            total += file.size;
            if (!Number.isSafeInteger(total) || total > max_total_size) {
                return Promise.reject(new Error(
                    `selected files total ${total} bytes, exceeding the per-drop limit of ${max_total_size} bytes`
                ));
            }
        }
        return Promise.all(files.map(async file => {
            const bytes = await file.arrayBuffer();
            if (bytes.byteLength > max_file_size) {
                throw new Error(
                    `file '${file.name}' grew to ${bytes.byteLength} bytes, exceeding the per-file limit of ${max_file_size} bytes`
                );
            }
            return {
                name: file.name + "",
                mime: file.type + "",
                bytes,
            };
        })).then(loaded => {
            const loaded_total = loaded.reduce((sum, file) => sum + file.bytes.byteLength, 0);
            if (!Number.isSafeInteger(loaded_total) || loaded_total > max_total_size) {
                throw new Error(
                    `loaded files total ${loaded_total} bytes, exceeding the per-drop limit of ${max_total_size} bytes`
                );
            }
            return loaded;
        });
    }

    FromWasmSelectFileDialog(args) {
        const input = document.createElement('input');
        input.type = 'file';
        input.style.display = 'none';
        input.multiple = args.multiple;
        if (args.accept) {
            input.accept = args.accept;
        }
        document.body.appendChild(input);

        let settled = false;
        let selection_started = false;
        let picker_blurred_window = false;
        const cleanup = () => {
            window.removeEventListener('blur', on_blur);
            window.removeEventListener('focus', on_focus);
            if (input.parentNode) {
                input.parentNode.removeChild(input);
            }
        };
        const finish = (cancelled, files, error) => {
            if (settled) {
                return;
            }
            settled = true;
            cleanup();
            this.to_wasm.ToWasmFileDialogResult({
                id_lo: args.id_lo,
                id_hi: args.id_hi,
                cancelled,
                error,
                files,
            });
            this.do_wasm_pump();
        };
        const cancel = () => finish(true, [], "");
        const on_blur = () => {
            picker_blurred_window = true;
        };
        const on_focus = () => {
            if (picker_blurred_window) {
                window.setTimeout(() => {
                    if (!selection_started) {
                        cancel();
                    }
                }, 0);
            }
        };

        input.addEventListener('change', () => {
            selection_started = true;
            if (!input.files || input.files.length === 0) {
                cancel();
                return;
            }
            this.read_virtual_files(input.files, args.max_file_size, args.max_total_size)
                .then(files => finish(false, files, ""))
                .catch(error => finish(true, [], "" + error));
        });
        // Modern browsers report picker dismissal directly. The blur/focus
        // pair below is the fallback for older engines; engines that expose
        // neither signal cannot report cancellation until another result.
        input.addEventListener('cancel', cancel);
        window.addEventListener('blur', on_blur);
        window.addEventListener('focus', on_focus);

        // This method is dispatched synchronously by do_wasm_pump(), so the
        // click stays in the button/mouse event task whenever the app queued
        // the dialog from that handler. Browsers reject later, unprompted calls.
        try {
            input.click();
        }
        catch (error) {
            finish(true, [], "browser rejected file picker: " + error);
        }
    }
    // @end file-dialog

    // @section permissions
    async FromWasmCheckPermission(args) {
        try {
            if (args.permission === 'microphone' || args.permission === 'camera' || args.permission === 'geolocation') {
                // Check if Permissions API is available
                if (navigator.permissions && navigator.permissions.query) {
                    const result = await navigator.permissions.query({ name: args.permission });
                    let status;
                    switch (result.state) {
                        case 'granted':
                            status = 1; // Granted
                            break;
                        case 'denied':
                            status = 3; // DeniedPermanent (browsers don't distinguish)
                            break;
                        case 'prompt':
                        default:
                            status = 0; // NotDetermined
                            break;
                    }
                    this.to_wasm.ToWasmPermissionResult({
                        permission: args.permission,
                        request_id: args.request_id,
                        status: status
                    });
                } else if (args.permission === 'geolocation') {
                    // No Permissions API — cannot check without prompting
                    this.to_wasm.ToWasmPermissionResult({
                        permission: args.permission,
                        request_id: args.request_id,
                        status: 0 // NotDetermined
                    });
                } else {
                    // Fallback: try to check if we already have a stream
                    const kind = args.permission === 'microphone' ? 'audioinput' : 'videoinput';
                    try {
                        const devices = await navigator.mediaDevices.enumerateDevices();
                        const hasDevice = devices.some(device => device.kind === kind && device.label !== '');
                        this.to_wasm.ToWasmPermissionResult({
                            permission: args.permission,
                            request_id: args.request_id,
                            status: hasDevice ? 1 : 0 // Granted if we see labels, NotDetermined otherwise
                        });
                    } catch {
                        // Can't determine, assume not determined
                        this.to_wasm.ToWasmPermissionResult({
                            permission: args.permission,
                            request_id: args.request_id,
                            status: 0 // NotDetermined
                        });
                    }
                }
            } else {
                // Unknown permission type
                this.to_wasm.ToWasmPermissionResult({
                    permission: args.permission,
                    request_id: args.request_id,
                    status: 3 // DeniedPermanent
                });
            }
        } catch (error) {
            console.error('Permission check failed:', error);
            this.to_wasm.ToWasmPermissionResult({
                permission: args.permission,
                request_id: args.request_id,
                status: 3 // DeniedPermanent on error
            });
        }
        this.do_wasm_pump();
    }

    async FromWasmRequestPermission(args) {
        try {
            if (args.permission === 'microphone' || args.permission === 'camera') {
                try {
                    // Request media access
                    const constraints = args.permission === 'microphone' ? { audio: true } : { video: true };
                    const stream = await navigator.mediaDevices.getUserMedia(constraints);
                    // Successfully got permission, close the stream immediately
                    stream.getTracks().forEach(track => track.stop());

                    this.to_wasm.ToWasmPermissionResult({
                        permission: args.permission,
                        request_id: args.request_id,
                        status: 1 // Granted
                    });
                } catch (error) {
                    // Permission was denied or error occurred
                    let status = 3; // DeniedPermanent (default)

                    if (error.name === 'NotAllowedError' || error.name === 'PermissionDeniedError') {
                        // User explicitly denied permission
                        status = 3; // DeniedPermanent (browsers don't re-prompt)
                    } else if (error.name === 'NotFoundError' || error.name === 'DevicesNotFoundError') {
                        // No device found
                        status = 3; // DeniedPermanent (can't grant without device)
                    } else if (error.name === 'NotReadableError' || error.name === 'TrackStartError') {
                        // Device is in use or hardware error
                        status = 2; // DeniedCanRetry
                    }

                    this.to_wasm.ToWasmPermissionResult({
                        permission: args.permission,
                        request_id: args.request_id,
                        status: status
                    });
                }
            } else if (args.permission === 'geolocation' && navigator.geolocation) {
                // One-shot position read triggers the browser prompt;
                // callbacks pump for themselves.
                navigator.geolocation.getCurrentPosition(
                    (_pos) => {
                        this.to_wasm.ToWasmPermissionResult({
                            permission: args.permission,
                            request_id: args.request_id,
                            status: 1 // Granted
                        });
                        this.do_wasm_pump();
                    },
                    (err) => {
                        this.to_wasm.ToWasmPermissionResult({
                            permission: args.permission,
                            request_id: args.request_id,
                            status: err.code === 1 ? 3 : 2 // denied : retryable
                        });
                        this.do_wasm_pump();
                    },
                    { timeout: 30000 }
                );
                return;
            } else {
                // Unknown permission type
                this.to_wasm.ToWasmPermissionResult({
                    permission: args.permission,
                    request_id: args.request_id,
                    status: 3 // DeniedPermanent
                });
            }
        } catch (error) {
            console.error('Permission request failed:', error);
            this.to_wasm.ToWasmPermissionResult({
                permission: args.permission,
                request_id: args.request_id,
                status: 3 // DeniedPermanent on error
            });
        }
        this.do_wasm_pump();
    }
    // @end permissions

    // calling into wasm

    wasm_create_app() {
        let new_ptr = this.exports.wasm_create_app();
        this.update_array_buffer_refs();
        return new_ptr
    }


    wasm_return_first_msg() {
        let ret_ptr = this.exports.wasm_return_first_msg(this.wasm_app)
        this.update_array_buffer_refs();
        return this.new_from_wasm(ret_ptr);
    }

    dispatch_first_msg() {
        let from_wasm = this.wasm_return_first_msg();
        from_wasm.dispatch_on_app();
        from_wasm.free();
    }

    do_wasm_pump() {
        if (makepad_crash_reporter.is_wasm_dead()) {
            makepad_crash_reporter.suppress_followup();
            return;
        }
        let started = performance.now();
        let from_wasm = null;
        const gpu = this.gpu;
        try {
            this.buffer_upload_serial += 1;
            let to_wasm = this.to_wasm;
            this.to_wasm = this.new_to_wasm();
            if (gpu) gpu.on_pump_begin();
            from_wasm = this.wasm_process_msg(to_wasm);
            // The reply says when the next `time_fps` frame wants its animation frame, if it does.
            this.frame_at = NaN;
            from_wasm.dispatch_on_app();
            const dispatched = from_wasm;
            from_wasm = null;
            dispatched.free();
            if (gpu) gpu.on_pump_end();
            const at = this.frame_at;
            if (!Number.isFinite(at) || this.req_anim_frame_id || this.xr !== undefined || this.gpu_context_lost) {
                this.clear_frame_timer();
            } else if (!this.frame_timer || this.frame_timer_at !== at) {
                this.clear_frame_timer();
                this.frame_timer_at = at;
                const wait = () => {
                    this.frame_timer = 0;
                    const now = this.js_monotonic_now();
                    if (now >= at) {
                        this.FromWasmRequestAnimationFrame();
                        return;
                    }
                    // setTimeout counts whole milliseconds, so we round up and check again.
                    this.frame_timer = window.setTimeout(wait, Math.min(Math.ceil((at - now) * 1000.0), 2147483647));
                };
                wait();
            }
            this.update_startup_loader(performance.now() - started);
        } catch (error) {
            if (gpu && gpu.is_context_lost()) {
                // The context went away under this batch: the rest of it is
                // dropped (the restore repaints) and the app runs on.
                if (from_wasm) {
                    from_wasm.free();
                }
                gpu.on_context_lost();
                return;
            }
            makepad_crash_reporter.mark_wasm_dead(error);
            void makepad_crash_reporter.report("window.error", {
                message: error && error.message ? String(error.message) : String(error),
                stack: error && error.stack ? String(error.stack) : ""
            });
            throw error;
        }
    }


    wasm_process_msg(to_wasm) {
        if (this.debug_sum_ptr !== undefined) {
            let ptr = this.debug_sum_ptr;
            this.debug_sum_ptr = undefined;
            var u8_out = new Uint8Array(this.memory.buffer, ptr.ptr, ptr.len);
            let sum = 0
            for (let i = 0; i < ptr.len; i++) {
                sum += u8_out[i];
            }
        }


        let ret_ptr = this.exports.wasm_process_msg(to_wasm.release_ownership(), this.wasm_app)
        this.update_array_buffer_refs();
        return this.new_from_wasm(ret_ptr);
    }


    // init and setup


    init_detection() {
        const nav = window.navigator;
        this.detect = {
            user_agent: nav.userAgent,
            // iPadOS reports itself as a Mac: its touch points tell it apart.
            is_mobile_safari: /iPhone|iPad|iPod/i.test(nav.platform || "") || makepad_is_touch_mac(nav),
            is_touch_device: ('ontouchstart' in window || navigator.maxTouchPoints),
            is_firefox: navigator.userAgent.toLowerCase().indexOf('firefox') > -1,
            use_touch_scroll_overlay: window.ontouchstart === null,
        };

        this.detect.is_android = this.detect.user_agent.match(/Android/i)
        this.detect.is_add_to_homescreen_safari = this.detect.is_mobile_safari && navigator.standalone
        this.use_renderstack_keyboard = makepad_use_renderstack_keyboard(window, nav, location.search);
    }

    ensure_render_quality() {
        if (this.render_quality !== null) {
            return this.render_quality;
        }
        const canvas = this.canvas;
        const read_number = (name, fallback) => {
            const attribute = canvas.getAttribute(name);
            return makepad_positive_number(attribute, fallback);
        };
        // Optional page-author choices; without them the drawable follows
        // the device (see MAKEPAD_WEBGL_PIXEL_BUDGET), a phone's at most at
        // MAKEPAD_PHONE_MAX_DPR.
        this.render_quality = {
            pixel_budget: read_number("renderpixelbudget", MAKEPAD_WEBGL_PIXEL_BUDGET),
            dpr_ceiling: read_number("maxdpr", WasmBridge.is_phone() ? MAKEPAD_PHONE_MAX_DPR : Infinity),
        };
        return this.render_quality;
    }

    update_window_info() {
        var w;
        var h;
        let left = 0;
        let top = 0;
        const canvas = this.canvas;

        if (canvas.getAttribute("fullpage") && this.detect.is_add_to_homescreen_safari) { // extremely ugly. but whatever.
            if (window.orientation == 90 || window.orientation == -90) {
                h = screen.width;
                w = screen.height - 90;
            }
            else {
                w = screen.width;
                h = screen.height - 80;
            }
        }
        else {
            const rect = canvas.getBoundingClientRect();
            w = rect.width;
            h = rect.height;
            left = rect.left;
            top = rect.top;
        }
        const physical_device_dpi = makepad_device_pixel_ratio(window.devicePixelRatio);
        this.physical_device_dpi = physical_device_dpi;
        const quality = this.ensure_render_quality();
        const size = makepad_compute_webgl_size(
            w,
            h,
            Math.min(physical_device_dpi, quality.dpr_ceiling),
            this.webgl_limits,
            quality.pixel_budget,
            left,
            top,
        );
        if (canvas.width !== size.width || canvas.height !== size.height) {
            this.gpu_timer_reset();
        }
        if (canvas.width !== size.width) {
            canvas.width = size.width;
        }
        if (canvas.height !== size.height) {
            canvas.height = size.height;
        }

        if (this.gpu) this.gpu.on_canvas_resized(size.width, size.height);

        this.dpi_factor = size.scale;
        // The drawable stays the canvas's own size whatever the display rotation: the app gets
        // the turned picture's size and draws it turned (set_display_rotation).
        const rotation = makepad_normalize_display_rotation(this.display_rotation);
        const swap = rotation === 90 || rotation === 270;
        this.display_frame = {left: left + (window.scrollX || 0), top: top + (window.scrollY || 0),
            width: size.logical_width, height: size.logical_height};
        this.window_info.display_rotation = rotation;
        this.window_info.dpi_factor = size.scale;
        this.window_info.inner_width = swap ? size.logical_height : size.logical_width;
        this.window_info.inner_height = swap ? size.logical_width : size.logical_height;
        this.window_info.is_fullscreen = is_fullscreen();
        this.window_info.can_fullscreen = can_fullscreen();
        // The page's safe area (a notch, a home indicator) where it overlaps the canvas. A canvas
        // that reaches past the layout viewport (sized to `100lvh` while iOS shrinks `innerHeight`)
        // still ends at the screen's edge: there it takes the edge's whole inset, never more.
        const insets = this.measure_safe_area_insets();
        const view_w = window.innerWidth || 0, view_h = window.innerHeight || 0;
        const safe = makepad_rotate_safe_area_insets({
            top: Math.max(0, insets.top - top),
            left: Math.max(0, insets.left - left),
            bottom: view_h > 0 ? Math.max(0, insets.bottom - Math.max(0, view_h - (top + h))) : insets.bottom,
            right: view_w > 0 ? Math.max(0, insets.right - Math.max(0, view_w - (left + w))) : insets.right,
        }, rotation);
        this.window_info.safe_top = safe.top;
        this.window_info.safe_left = safe.left;
        this.window_info.safe_bottom = safe.bottom;
        this.window_info.safe_right = safe.right;
        // Measured on the canvas, then turned with the picture, top-left first again.
        const fold = makepad_measure_fold(window, navigator, {left, top, width: w, height: h},
            (column, row) => this.measure_env_viewport_segment(column, row), this.external_fold);
        this.window_info.posture_folded = fold.posture_folded;
        this.window_info.posture_api_available = fold.posture_api_available;
        this.window_info.viewport_segments = rotation === 0 ? fold.viewport_segments : fold.viewport_segments
            .map(segment => makepad_turn_rect(segment, (x, y) => this.physical_to_logical_point(x, y)))
            .sort((a, b) => a.y - b.y || a.x - b.x);
    }

    // Turns the app's picture `deg` clockwise on its canvas, a quarter turn at a time (-90 is
    // 270; makepad_normalize_display_rotation), for a host that holds its display sideways:
    // the canvas keeps its size and its place on the page, so the browser composites nothing
    // new and reallocates nothing. The app gets the turned picture's size, safe area and fold,
    // draws it turned and hears every pointer turned back. A change reaches the app at once;
    // before it starts, ToWasmInit carries it.
    set_display_rotation(deg) {
        const next = makepad_normalize_display_rotation(deg);
        if (next === this.display_rotation) return;
        // Input already turned the old way goes first.
        if (this.to_wasm !== undefined && !makepad_crash_reporter.is_wasm_dead()) this.flush_coalesced_input();
        this.display_rotation = next;
        if (typeof this.handlers?.on_screen_resize === "function") {
            this.handlers.on_screen_resize();
        }
        this.a11y?.syncGeometry();
    }

    // A point on the canvas (CSS px from its top-left) as the app sees it, for a host that
    // hands the app a position of its own (a drop it caught); logical_to_physical_point is
    // the way back.
    physical_to_logical_point(x, y) {
        if (!this.display_rotation) return {x, y};
        const frame = this.display_frame;
        return makepad_physical_to_logical_point(x, y, frame.width, frame.height, this.display_rotation);
    }

    logical_to_physical_point(x, y) {
        if (!this.display_rotation) return {x, y};
        const frame = this.display_frame;
        return makepad_logical_to_physical_point(x, y, frame.width, frame.height, this.display_rotation);
    }

    // A rect of the app's picture `{x, y, width, height}` as the canvas's (an overlay a host
    // lays over something the app drew).
    logical_to_physical_rect(rect) {
        return makepad_turn_rect(rect, (x, y) => this.logical_to_physical_point(x, y));
    }

    // A point on the page (pointer events' `pageX`/`pageY`) as the app's: as it is upright;
    // otherwise turned about the canvas, which keeps its place on the page.
    page_to_logical_point(x, y) {
        if (!this.display_rotation) return {x, y};
        const frame = this.display_frame;
        const point = this.physical_to_logical_point(x - frame.left, y - frame.top);
        return {x: point.x + frame.left, y: point.y + frame.top};
    }

    logical_to_page_point(x, y) {
        if (!this.display_rotation) return {x, y};
        const frame = this.display_frame;
        const point = this.logical_to_physical_point(x - frame.left, y - frame.top);
        return {x: point.x + frame.left, y: point.y + frame.top};
    }

    // One viewport segment from CSS `env(viewport-segment-* column row)`, read off a hidden
    // probe of its own, in CSS px over the layout viewport; null where there is no DOM to probe.
    measure_env_viewport_segment(column, row) {
        if (typeof document.createElement !== "function" || typeof window.getComputedStyle !== "function"
            || !document.body) return null;
        const probes = this.viewport_segment_probes ??= new Map();
        const key = column + " " + row;
        let probe = probes.get(key);
        if (!probe) {
            probe = document.createElement("div");
            probe.setAttribute("aria-hidden", "true");
            const env = name => `env(viewport-segment-${name} ${column} ${row}, 0px)`;
            probe.style.cssText = "position:fixed;visibility:hidden;pointer-events:none;"
                + `left:${env("left")};top:${env("top")};width:${env("width")};height:${env("height")}`;
            document.body.appendChild(probe);
            probes.set(key, probe);
        }
        const style = window.getComputedStyle(probe);
        return {x: parseFloat(style?.left), y: parseFloat(style?.top),
            width: parseFloat(style?.width), height: parseFloat(style?.height)};
    }

    // CSS `env(safe-area-inset-*)` in CSS pixels, read from one hidden probe whose padding is
    // those insets, each side at least what the host measured for this frame
    // (set_external_safe_area_insets). All zero where the page has no safe area or no DOM to
    // probe, and no host said otherwise.
    measure_safe_area_insets() {
        const external = this.external_safe_area_insets;
        const own = this.measure_own_safe_area_insets();
        if (!external) return own;
        return {top: Math.max(own.top, external.top), right: Math.max(own.right, external.right),
            bottom: Math.max(own.bottom, external.bottom), left: Math.max(own.left, external.left)};
    }

    measure_own_safe_area_insets() {
        const none = {top: 0, right: 0, bottom: 0, left: 0};
        if (typeof document.createElement !== "function" || typeof window.getComputedStyle !== "function"
            || !document.body) return none;
        let probe = this.safe_area_probe;
        if (!probe) {
            probe = this.safe_area_probe = document.createElement("div");
            probe.setAttribute("aria-hidden", "true");
            probe.style.cssText = "position:fixed;left:0;top:0;width:0;height:0;visibility:hidden;pointer-events:none;"
                + "padding:env(safe-area-inset-top) env(safe-area-inset-right) env(safe-area-inset-bottom) env(safe-area-inset-left)";
            document.body.appendChild(probe);
        }
        const style = window.getComputedStyle(probe);
        const px = value => makepad_positive_number(parseFloat(value), 0);
        return {top: px(style?.paddingTop), right: px(style?.paddingRight),
            bottom: px(style?.paddingBottom), left: px(style?.paddingLeft)};
    }

    // The safe area a host page measured for this frame, which cannot read its own: inside an
    // opaque-origin (sandboxed) iframe `env(safe-area-inset-*)` is 0. `{top, right, bottom,
    // left}` in CSS px over this frame's viewport (the host's insets less where the frame sits
    // in it), each side finite and non-negative; null hands the frame back its own. A change
    // reaches the app at once.
    set_external_safe_area_insets(insets) {
        const next = makepad_safe_area_insets(insets);
        const prev = this.external_safe_area_insets;
        const same = prev === next || (prev && next && prev.top === next.top && prev.right === next.right
            && prev.bottom === next.bottom && prev.left === next.left);
        if (same) return;
        this.external_safe_area_insets = next;
        // Before the app started, ToWasmInit carries them.
        if (typeof this.handlers?.on_screen_resize === "function") {
            this.handlers.on_screen_resize();
        }
    }

    // The fold a host page measured for this frame (makepad_fold_state), in CSS px over this
    // frame's viewport: what an opaque-origin frame or a browser without the Device Posture API
    // cannot see, or a split the person chose. It takes the place of the frame's own measure
    // (makepad_measure_fold); null hands that back. A change reaches the app at once.
    set_external_fold(fold) {
        const next = makepad_fold_state(fold);
        if (JSON.stringify(next) === JSON.stringify(this.external_fold ?? null)) return;
        this.external_fold = next;
        // Before the app started, ToWasmInit carries it.
        if (typeof this.handlers?.on_screen_resize === "function") {
            this.handlers.on_screen_resize();
        }
    }

    // @section xr
    query_xr_capabilities() {
        return Promise.all([]);
    }
    // @end xr

    bind_screen_resize() {
        this.sent_window_info = JSON.stringify(this.window_info);
        // Many sources ask (below); the app hears of a change only.
        this.handlers.on_screen_resize = () => {
            this.update_window_info();
            const info = JSON.stringify(this.window_info);
            if (info === this.sent_window_info) return;
            this.sent_window_info = info;
            if (this.to_wasm !== undefined) {
                this.to_wasm.ToWasmResizeWindow({ window_info: this.window_info });
                this.FromWasmRequestAnimationFrame();
            }
        }
        // A turn or a fold can land after its events: iOS reports the old bounds and safe area
        // in `orientationchange` and a moment after, so the next two frames measure again.
        let settle_frames = 0;
        const settle = () => {
            settle_frames -= 1;
            this.handlers.on_screen_resize();
            if (settle_frames > 0) window.requestAnimationFrame(settle);
        };
        this.handlers.on_screen_settle = () => {
            const idle = settle_frames === 0;
            settle_frames = 2;
            this.handlers.on_screen_resize();
            if (idle) window.requestAnimationFrame(settle);
        }

        // TODO! BIND THESE SOMEWHERE USEFUL
        this.handlers.on_app_got_focus = () => {
            this.to_wasm.ToWasmWindowGotFocus();
            this.do_wasm_pump();
        }

        this.handlers.on_app_lost_focus = () => {
            this.to_wasm.ToWasmWindowLostFocus();
            this.do_wasm_pump();
        }

        window.addEventListener('resize', _ => this.handlers.on_screen_resize())
        window.addEventListener('orientationchange', _ => this.handlers.on_screen_settle())
        // A foldable can bend without resizing the window; its posture and segment queries say so.
        const posture = navigator.devicePosture;
        if (posture && typeof posture.addEventListener === "function") {
            posture.addEventListener('change', _ => this.handlers.on_screen_settle());
        }
        this.fold_media = typeof window.matchMedia === "function"
            ? MAKEPAD_FOLD_MEDIA_QUERIES.map(query => window.matchMedia(query)) : [];
        for (const list of this.fold_media) {
            if (typeof list?.addEventListener === "function") {
                list.addEventListener('change', _ => this.handlers.on_screen_settle());
            }
        }
        // The canvas's own box (a host's layout, a folding phone's frame) and the visual
        // viewport (pinch zoom, a browser's bars) change without a window resize. The
        // canvas's CSS box is the page's: its backing size never feeds back into it.
        if (typeof ResizeObserver === "function") {
            this.canvas_resize_observer = new ResizeObserver(_ => this.handlers.on_screen_resize());
            this.canvas_resize_observer.observe(this.canvas);
        }
        const visual_viewport = window.visualViewport;
        if (visual_viewport && typeof visual_viewport.addEventListener === "function") {
            visual_viewport.addEventListener('resize', _ => this.handlers.on_screen_settle());
            visual_viewport.addEventListener('scroll', _ => this.handlers.on_screen_resize());
        }
        // Fullscreen is part of the window geometry (`is_fullscreen`), and
        // the browser leaves it on its own Esc without telling the page a
        // key was pressed — this is how the app learns. A resize does not
        // always come with it (a viewport already at screen size, or an
        // emulated one, keeps its size).
        document.addEventListener('fullscreenchange', _ => this.handlers.on_screen_resize())
        document.addEventListener('webkitfullscreenchange', _ => this.handlers.on_screen_resize())
    }

    release_mouse_pointer_capture() {
        const id = this.active_mouse_pointer_id;
        this.active_mouse_pointer_id = null;
        if (id === null || typeof this.canvas?.releasePointerCapture !== "function") return;
        try {
            if (typeof this.canvas.hasPointerCapture !== "function" || this.canvas.hasPointerCapture(id)) {
                this.canvas.releasePointerCapture(id);
            }
        } catch (_) {} // The browser may already have retired the pointer.
    }

    bind_mouse_and_touch() {
        this.mouse_down_on_canvas = false;
        this.mouse_buttons_down = new Map();
        this.last_mouse_state = null;
        this.pointer_lock_point = null;
        this._pending_mouse_dx = 0;
        this._pending_mouse_dy = 0;
        this.mouse_press_gen = 0;
        this.active_mouse_pointer_id = null;

        var canvas = this.canvas
        /*
        TODO fix/test this
        let overlay_scroll_pointer;
        if (this.detect.use_touch_scroll_overlay) {
            var ts = this.touch_scroll_overlay = document.createElement('div')
            ts.className = "makepad_webgl_scroll_overlay"
            var ts_inner = document.createElement('div')
            var style = document.createElement('style')
            style.innerHTML = "\n"
                + "div.makepad_webgl_scroll_overlay {\n"
                + "z-index: 10000;\n"
                + "margin:0;\n"
                + "overflow:scroll;\n"
                + "top:0;\n"
                + "left:0;\n"
                + "width:100%;\n"
                + "height:100%;\n"
                + "position:fixed;\n"
                + "background-color:transparent\n"
                + "}\n"
                + "div.cx_webgl_scroll_overlay div{\n"
                + "margin:0;\n"
                + "width:400000px;\n"
                + "height:400000px;\n"
                + "background-color:transparent\n"
                + "}\n"
          
            document.body.appendChild(style)
            ts.appendChild(ts_inner);
            document.body.appendChild(ts);
            canvas = ts;
          
            ts.scrollTop = 200000;
            ts.scrollLeft = 200000;
            let last_scroll_top = ts.scrollTop;
            let last_scroll_left = ts.scrollLeft;
            let scroll_timeout = null;
          
            this.handlers.on_overlay_scroll = e => {
                let new_scroll_top = ts.scrollTop;
                let new_scroll_left = ts.scrollLeft;
                let dx = new_scroll_left - last_scroll_left;
                let dy = new_scroll_top - last_scroll_top;
                last_scroll_top = new_scroll_top;
                last_scroll_left = new_scroll_left;
              
                window.clearTimeout(scroll_timeout);
              
                scroll_timeout = window.setTimeout(_ => {
                    ts.scrollTop = 200000;
                    ts.scrollLeft = 200000;
                    last_scroll_top = ts.scrollTop;
                    last_scroll_left = ts.scrollLeft;
                }, 200);
              
                let finger = overlay_scroll_pointer;
                if (overlay_scroll_pointer) {
                    this.to_wasm.ToWasmScroll({
                        x: overlay_scroll_pointer.x,
                        y: overlay_scroll_pointer.y,
                        modifiers: overlay_scroll_pointer.modifiers,
                        is_touch: overlay_scroll_pointer.is_touch,
                        scroll_x: dx,
                        scroll_y: dy,
                        time: e.timeStamp / 1000.0;
                    });
                    this.do_wasm_pump();
                }
            }
          
            ts.addEventListener('scroll', e => this.handlers.on_overlay_scroll(e))
        }*/

        /*
        var mouse_fingers = [];
        function mouse_to_finger(e) {
            let mf = mouse_fingers[e.button] || (mouse_fingers[e.button] = {});
            mf.x = e.pageX;
            mf.y = e.pageY;
            mf.digit = e.button;
            mf.time = e.timeStamp / 1000.0;
            mf.modifiers = pack_key_modifier(e);
            mf.touch = false;
            return mf
        }*/

        // Pointers are kept as the page reports them and turned into the app's picture as
        // they go to it (page_to_logical_point).
        const mouse_to_wasm_wmouse = e => {
            // While the pointer is locked the app sees it pinned at the lock point.
            const pin = this.pointer_lock_point;
            const at = this.page_to_logical_point(pin ? pin.x : e.pageX, pin ? pin.y : e.pageY);
            return {
                x: at.x,
                y: at.y,
                button: e.button,
                time: e.timeStamp / 1000.0,
                modifiers: pack_key_modifier(e)
            }
        };
        function normalize_mouse_button(e) {
            return Number.isFinite(e?.button) ? e.button : 0;
        }
        function mouse_button_mask(button) {
            if (button === 0) return 1;
            if (button === 1) return 4;
            if (button === 2) return 2;
            if (Number.isInteger(button) && button >= 3 && button < 31) return 1 << button;
            return 0;
        }
        const compute_expected_mask = (button, e) => {
            const mask = mouse_button_mask(button);
            if (typeof e.buttons !== "number" || (e.buttons & mask) !== 0) return mask;
            // A synthetic mousedown can report no bits even while held.
            if (e.buttons === 0) return 0;
            // A macOS Ctrl+click can report the secondary button with the primary bit.
            let held_mask = 0;
            for (const [b, info] of this.mouse_buttons_down) {
                if (b !== button) held_mask |= info.mask;
            }
            return (e.buttons & ~held_mask) || e.buttons;
        };
        const record_last_mouse = e => {
            const last = this.last_mouse_state;
            this.last_mouse_state = {
                x: Number.isFinite(e.pageX) ? e.pageX : (last?.x ?? 0),
                y: Number.isFinite(e.pageY) ? e.pageY : (last?.y ?? 0),
                time: Number.isFinite(e.timeStamp) ? e.timeStamp / 1000 : (last?.time ?? 0),
                modifiers: pack_key_modifier(e),
            };
        };
        const synthetic_mouse_up_wmouse = (button, e, use_event_modifiers) => {
            const last = this.last_mouse_state;
            let time = last?.time ?? 0;
            if (Number.isFinite(e?.timeStamp)) time = e.timeStamp / 1000;
            else if (typeof performance !== "undefined" && typeof performance.now === "function") {
                time = performance.now() / 1000;
            }
            const at = this.page_to_logical_point(last?.x ?? (Number.isFinite(e?.pageX) ? e.pageX : 0),
                last?.y ?? (Number.isFinite(e?.pageY) ? e.pageY : 0));
            return {
                x: at.x,
                y: at.y,
                time, button, modifiers: use_event_modifiers && e ? pack_key_modifier(e) : 0,
            };
        };
        const take_released_mouse_buttons = (e, ignore_button = null) => {
            const released = [];
            if (this.mouse_buttons_down.size && typeof e.buttons === "number") {
                for (const [button, {mask}] of this.mouse_buttons_down) {
                    if (button !== ignore_button && mask !== 0 && (e.buttons & mask) === 0) {
                        this.mouse_buttons_down.delete(button);
                        released.push(button);
                    }
                }
            }
            return released.reverse();
        };
        const end_canvas_press = () => {
            this.mouse_down_on_canvas = false;
            this.release_mouse_pointer_capture();
        };
        const emit_mouse_ups = (buttons, e, use_event_modifiers) => {
            for (const button of buttons) {
                this.to_wasm.ToWasmMouseUp({mouse: synthetic_mouse_up_wmouse(button, e, use_event_modifiers)});
            }
        };
        const release_all_mouse_buttons = (e, use_event_modifiers = false) => {
            end_canvas_press();
            if (!this.mouse_buttons_down.size) return;
            const buttons = Array.from(this.mouse_buttons_down.keys()).reverse();
            this.mouse_buttons_down.clear();
            if (!this.to_wasm || makepad_crash_reporter.is_wasm_dead()) return;
            this.flush_coalesced_input();
            emit_mouse_ups(buttons, e, use_event_modifiers);
            this.do_wasm_pump();
        };
        const reset_touch_state = () => {
            this.touch_active = false;
            this.touch_moved = false;
            this.touch_starts.clear();
        };
        this.handlers.on_window_blur = e => {
            reset_touch_state();
            release_all_mouse_buttons(e);
        };
        this.handlers.on_visibility_change = e => {
            if (!document.hidden) return;
            reset_touch_state();
            release_all_mouse_buttons(e);
        };
        window.addEventListener('blur', e => this.handlers.on_window_blur(e));
        document.addEventListener('visibilitychange', e => this.handlers.on_visibility_change(e));

        const focus_mouse = e => {
            const r = canvas.getBoundingClientRect();
            this.focus_keyboard_input(true, this.physical_to_logical_point(e.clientX - r.left, e.clientY - r.top));
        };
        this.handlers.on_mouse_down = e => {
            const button = normalize_mouse_button(e);
            // A second down can be the first evidence that the previous up was lost.
            const previous_order = this.mouse_buttons_down.has(button) ? Array.from(this.mouse_buttons_down.keys()).reverse() : null;
            let stale = take_released_mouse_buttons(e, button);
            if (previous_order) {
                this.mouse_buttons_down.delete(button);
                stale = previous_order.filter(b => !this.mouse_buttons_down.has(b));
            }
            if (!this.to_wasm || makepad_crash_reporter.is_wasm_dead()) return;
            const mask = compute_expected_mask(button, e);
            this.mouse_down_on_canvas = true;
            this.mouse_press_gen += 1;
            this.mouse_buttons_down.set(button, {mask});
            this.resume_audio_from_gesture();
            e.preventDefault();
            this.defer_focus_sync = true;
            try {
                this.flush_coalesced_input();
                // A lock the browser ended without a pointerlockchange: the app hears of it
                // before the press, which is where a game asks for the lock again.
                if (this.pointer_lock_point && document.pointerLockElement !== canvas) {
                    this.pointer_lock_point = null;
                    this.notify_pointer_lock(false, false);
                }
                emit_mouse_ups(stale, e, true);
                record_last_mouse(e);
                this.to_wasm.ToWasmMouseDown({mouse: mouse_to_wasm_wmouse(e)});
                this.do_wasm_pump();
            } finally { this.defer_focus_sync = false; }
            focus_mouse(e);
            this.resume_audio_from_gesture();
        };

        this.handlers.on_mouse_up = e => {
            const button = normalize_mouse_button(e);
            const from_canvas = this.mouse_down_on_canvas;
            this.mouse_buttons_down.delete(button);
            const extra_released = take_released_mouse_buttons(e);
            if (!this.mouse_buttons_down.size) end_canvas_press();
            if (!this.to_wasm || makepad_crash_reporter.is_wasm_dead()) return;
            e.preventDefault();
            this.defer_focus_sync = from_canvas;
            try {
                this.flush_coalesced_input();
                emit_mouse_ups(extra_released, e, true);
                record_last_mouse(e);
                this.to_wasm.ToWasmMouseUp({mouse: mouse_to_wasm_wmouse(e)});
                this.do_wasm_pump();
            } finally { this.defer_focus_sync = false; }
            if (from_canvas) focus_mouse(e);
        };

        this.handlers.on_mouse_move = e => {
            if (document.body.scrollTop) document.body.scrollTop = 0;
            if (document.body.scrollLeft) document.body.scrollLeft = 0;
            const released = take_released_mouse_buttons(e);
            if (released.length && !this.mouse_buttons_down.size) end_canvas_press();
            if (!this.to_wasm || makepad_crash_reporter.is_wasm_dead()) return;
            if (released.length) {
                this.flush_coalesced_input();
                emit_mouse_ups(released, e, true);
                this.do_wasm_pump();
            }
            if (!this.pointer_lock_point) record_last_mouse(e);
            this._pending_mouse_move = mouse_to_wasm_wmouse(e);
            // Coalesced moves add up; the browser reports movement only while locked.
            if (this.pointer_lock_point) {
                const moved = makepad_physical_to_logical_delta(Number.isFinite(e.movementX) ? e.movementX : 0,
                    Number.isFinite(e.movementY) ? e.movementY : 0, this.display_rotation);
                this._pending_mouse_dx += moved.x;
                this._pending_mouse_dy += moved.y;
            }
            this._mouse_move_last = true;
            this.request_animation_frame();
        }

        this.handlers.on_mouse_out = e => {
            const released = take_released_mouse_buttons(e);
            if (released.length && !this.mouse_buttons_down.size) end_canvas_press();
            if (!this.to_wasm || makepad_crash_reporter.is_wasm_dead()) return;
            this.flush_coalesced_input();
            emit_mouse_ups(released, e, true);
            record_last_mouse(e);
            this.to_wasm.ToWasmMouseMove({ was_out: true, mouse: mouse_to_wasm_wmouse(e), dx: 0, dy: 0 });
            this.do_wasm_pump();
        }

        this.handlers.on_pointer_down = e => {
            if (e.pointerType !== "mouse" || typeof canvas.setPointerCapture !== "function" || !Number.isInteger(e.pointerId)) return;
            try {
                canvas.setPointerCapture(e.pointerId);
                this.active_mouse_pointer_id = e.pointerId;
            } catch (_) {} // Fall back to the window's mouse events.
        };
        this.handlers.on_pointer_cancel = e => {
            if (e.pointerType !== "mouse") return;
            if (this.active_mouse_pointer_id === e.pointerId) this.active_mouse_pointer_id = null;
            release_all_mouse_buttons(e);
        };
        this.handlers.on_lost_pointer_capture = e => {
            if (e.pointerType !== "mouse") return;
            if (this.active_mouse_pointer_id === e.pointerId) this.active_mouse_pointer_id = null;
            if (!this.mouse_buttons_down.size) return;
            // A real mouseup can follow capture loss in the same task.
            const gen = this.mouse_press_gen;
            Promise.resolve().then(() => {
                if (this.mouse_press_gen !== gen || !this.mouse_buttons_down.size) return;
                release_all_mouse_buttons(e);
            });
        };
        canvas.addEventListener('pointerdown', e => this.handlers.on_pointer_down(e));
        canvas.addEventListener('pointercancel', e => this.handlers.on_pointer_cancel(e));
        canvas.addEventListener('lostpointercapture', e => this.handlers.on_lost_pointer_capture(e));
        canvas.addEventListener('mousedown', e => this.handlers.on_mouse_down(e))
        // The mouseup of a canvas press can miss the window (a semantic text input keeps its
        // own). A press anywhere else ends it, so that press's release takes no focus here.
        window.addEventListener('mousedown', e => {
            if (e.target !== canvas) this.mouse_down_on_canvas = false;
        }, true);
        window.addEventListener('mouseup', e => this.handlers.on_mouse_up(e))
        window.addEventListener('mousemove', e => this.handlers.on_mouse_move(e));
        window.addEventListener('mouseout', e => this.handlers.on_mouse_out(e));

        // The browser grants, refuses or ends the pointer lock (Esc, focus loss) on its own.
        this.handlers.on_pointer_lock_change = () => {
            const locked = document.pointerLockElement === canvas;
            if (locked) {
                this.flush_coalesced_input();
                this.pointer_lock_point = {
                    x: this.last_mouse_state?.x ?? 0,
                    y: this.last_mouse_state?.y ?? 0,
                };
            } else {
                if (!this.pointer_lock_point) return;
                this.flush_coalesced_input();
                this.pointer_lock_point = null;
            }
            this.notify_pointer_lock(locked);
        };
        this.handlers.on_pointer_lock_error = () => {
            this.pointer_lock_point = null;
            this.notify_pointer_lock(false);
        };
        document.addEventListener('pointerlockchange', () => this.handlers.on_pointer_lock_change());
        document.addEventListener('pointerlockerror', () => this.handlers.on_pointer_lock_error());

        // Semantic inputs handle their own keys and may stop propagation.
        for (const type of ["keydown", "keyup", "mouseleave"]) {
            window.addEventListener(type, () => this.flush_coalesced_input(), true);
        }
        this.handlers.on_contextmenu = e => {
            this.flush_coalesced_input();
            e.preventDefault()
            return false
        }

        canvas.addEventListener('contextmenu', e => this.handlers.on_contextmenu(e))

        const touch_to_wasm_wtouch = (t, state, time, i) => {
            const at = this.page_to_logical_point(t.pageX, t.pageY);
            // A quarter turn lays the contact ellipse's x radius along the picture's y; its
            // angle stays.
            const swap = this.display_rotation === 90 || this.display_rotation === 270;
            return {
                time,
                state,
                x: at.x,
                y: at.y,
                radius_x: swap ? t.radiusY : t.radiusX,
                radius_y: swap ? t.radiusX : t.radiusY,
                rotation_angle: t.rotationAngle,
                force: t.force,
                uid: t.identifier === undefined ? i : t.identifier,
            }
        };

        const touches_to_wasm_wtouches = (e, state) => {
            let f = [];

            for (let i = 0; i < e.changedTouches.length; i++) {
                f.push(touch_to_wasm_wtouch(e.changedTouches[i], state, e.timeStamp / 1000.0, i));
            }

            touch_loop:
            for (let i = 0; i < e.touches.length; i++) {
                let t = e.touches[i];
                for (let j = 0; j < e.changedTouches.length; j++) {
                    if (e.changedTouches[j].identifier == t.identifier) {
                        continue touch_loop;
                    }
                }
                f.push(touch_to_wasm_wtouch(t, 0, e.timeStamp / 1000.0, i));
            }
            /*
            let dump = "";
            let statev = ["stable","start","move","stop"]
            for( let i = 0; i<f.length;i++){
                dump += statev[f[i].state] +"("+(-f[i].uid%10)+"), "
            }
            console.log(dump);*/
            return f
        };

        const TOUCH_DRAG_SLOP = 5; // matches Makepad TAP_COUNT_DISTANCE
        const touch_coords = t => ({
            x: t.clientX ?? t.pageX ?? 0,
            y: t.clientY ?? t.pageY ?? 0,
        });
        // Where a finger is on the canvas, as the app's picture (a semantic field's bounds).
        const touch_canvas_point = t => {
            if (!t) return null;
            const r = canvas.getBoundingClientRect();
            if (t.clientX !== undefined && t.clientY !== undefined) {
                return this.physical_to_logical_point(t.clientX - r.left, t.clientY - r.top);
            }
            return this.physical_to_logical_point(
                (t.pageX ?? 0) - (r.left + (window.scrollX || 0)),
                (t.pageY ?? 0) - (r.top + (window.scrollY || 0)),
            );
        };

        this.handlers.on_touchstart = e => {
            this.resume_audio_from_gesture();
            e.preventDefault();
            // A finger on the screen: the next hardware key says again that a keyboard is there,
            // after a tap on a field brought the in-app keyboard back.
            this.physical_keyboard_seen = false;
            if (!this.touch_active) {
                this.touch_active = true;
                this.touch_moved = false;
                this.touch_starts.clear();
            }
            if (this.touch_starts.size > 0 || (e.touches?.length ?? 0) > 1 || (e.changedTouches?.length ?? 0) > 1) {
                this.touch_moved = true;
            }
            for (let i = 0; i < (e.changedTouches?.length ?? 0); i++) {
                const t = e.changedTouches[i];
                const id = t.identifier === undefined ? i : t.identifier;
                this.touch_starts.set(id, touch_coords(t));
            }
            this.flush_coalesced_input();
            this.to_wasm.ToWasmTouchUpdate({
                time: e.timeStamp / 1000.0,
                modifiers: pack_key_modifier(e),
                touches: touches_to_wasm_wtouches(e, 1)
            });
            this.do_wasm_pump();
            this.resume_audio_from_gesture();
            return false;
        };

        this.handlers.on_touchmove = e => {
            e.preventDefault();
            if ((e.touches?.length ?? 0) > 1) {
                this.touch_moved = true;
            }
            for (let i = 0; i < (e.changedTouches?.length ?? 0); i++) {
                const t = e.changedTouches[i];
                const id = t.identifier === undefined ? i : t.identifier;
                const pos = touch_coords(t);
                const start = this.touch_starts.get(id);
                if (!start) {
                    this.touch_starts.set(id, pos);
                } else if (Math.hypot(pos.x - start.x, pos.y - start.y) >= TOUCH_DRAG_SLOP) {
                    this.touch_moved = true;
                }
            }
            this.flush_coalesced_input();
            this.to_wasm.ToWasmTouchUpdate({
                time: e.timeStamp / 1000.0,
                modifiers: pack_key_modifier(e),
                touches: touches_to_wasm_wtouches(e, 2)
            });
            this.do_wasm_pump();
            return false;
        };

        this.handlers.on_touch_end_cancel_leave = e => {
            // WebKit lets audio start in a touchend, not in a touchstart.
            this.resume_audio_from_gesture();
            e.preventDefault();
            const is_end = e.type === "touchend";
            if (!is_end) {
                this.touch_moved = true;
            }
            for (let i = 0; i < (e.changedTouches?.length ?? 0); i++) {
                const t = e.changedTouches[i];
                const id = t.identifier === undefined ? i : t.identifier;
                const start = this.touch_starts.get(id);
                if (start) {
                    const pos = touch_coords(t);
                    if (Math.hypot(pos.x - start.x, pos.y - start.y) >= TOUCH_DRAG_SLOP) {
                        this.touch_moved = true;
                    }
                    this.touch_starts.delete(id);
                }
            }
            const remaining = e.touches?.length ?? 0;
            this.touch_active = true;
            try {
                this.flush_coalesced_input();
                this.to_wasm.ToWasmTouchUpdate({
                    time: e.timeStamp / 1000.0,
                    modifiers: pack_key_modifier(e),
                    touches: touches_to_wasm_wtouches(e, is_end ? 3 : 4)
                });
                this.do_wasm_pump();
            } finally {
                if (remaining === 0) {
                    this.touch_active = false;
                }
            }
            if (remaining === 0) {
                const was_moved = this.touch_moved;
                this.touch_moved = false;
                this.touch_starts.clear();
                if (is_end && !was_moved) {
                    this.focus_keyboard_input(true, touch_canvas_point(e.changedTouches?.[0]));
                } else {
                    this.a11y?.onTouchDragOrCancel();
                }
            }
            return false;
        };

        canvas.addEventListener('touchstart', e => this.handlers.on_touchstart(e), { passive: false })
        canvas.addEventListener('touchmove', e => this.handlers.on_touchmove(e), { passive: false })
        canvas.addEventListener('touchend', e => this.handlers.on_touch_end_cancel_leave(e), { passive: false });
        canvas.addEventListener('touchcancel', e => this.handlers.on_touch_end_cancel_leave(e), { passive: false });
        canvas.addEventListener('touchleave', e => this.handlers.on_touch_end_cancel_leave(e), { passive: false });
        // Audio may start on any gesture the browser grants activation to, wherever on the
        // page it lands (the credits button, an overlay): WebKit grants it on pointerup,
        // touchend, mouseup, click and keydown, never on pointerdown/touchstart. Passive and
        // capturing, so no handler's preventDefault can hide the gesture from the audio.
        for (const type of ['pointerup', 'touchend', 'mouseup', 'click', 'keydown']) {
            document.addEventListener(type, () => this.resume_audio_from_gesture(), { capture: true, passive: true });
        }

        var last_wheel_time;
        var last_was_wheel;
        this.handlers.on_mouse_wheel = e => {
            //var finger = mouse_to_finger(e)
            e.preventDefault()
            let delta = e.timeStamp - last_wheel_time;
            last_wheel_time = e.timeStamp;
            // typical web bullshit. this reliably detects mousewheel or touchpad on mac in safari
            if (this.detect.is_firefox) {
                last_was_wheel = e.deltaMode == 1
            }
            else { // detect it
                if (Math.abs(Math.abs((e.deltaY / e.wheelDeltaY)) - (1. / 3.)) < 0.00001 || !last_was_wheel && delta < 250) {
                    last_was_wheel = false;
                }
                else {
                    last_was_wheel = true;
                }
            }
            //console.log(e.deltaY / e.wheelDeltaY);
            //last_delta = delta;
            var fac = 1
            if (e.deltaMode === 1) fac = 40
            else if (e.deltaMode === 2) fac = window.offsetHeight

            const modifiers = pack_key_modifier(e);
            const is_touch = !last_was_wheel;
            let wheel = this._pending_wheel;
            if (wheel && (wheel.modifiers !== modifiers || wheel.is_touch !== is_touch)) {
                this.flush_coalesced_input();
                wheel = null;
            }
            if (!wheel) {
                wheel = { modifiers, is_touch, scroll_x: 0, scroll_y: 0 };
                this._pending_wheel = wheel;
            }
            const at = this.page_to_logical_point(e.pageX, e.pageY);
            const scroll = makepad_physical_to_logical_delta(e.deltaX * fac, e.deltaY * fac, this.display_rotation);
            wheel.x = at.x;
            wheel.y = at.y;
            wheel.time = e.timeStamp / 1000.0;
            wheel.scroll_x += scroll.x;
            wheel.scroll_y += scroll.y;
            this._mouse_move_last = false;
            this.request_animation_frame();
        };
        canvas.addEventListener('wheel', e => this.handlers.on_mouse_wheel(e))
    }

    // @section file-dialog
    bind_file_drop() {
        const canvas = this.canvas;
        const file_count = transfer => {
            if (!transfer) return 0;
            if (transfer.files?.length) return transfer.files.length;
            let count = 0;
            for (const item of transfer.items || []) {
                if (item.kind === 'file') count++;
            }
            if (count) return count;
            // Protected drag data can expose only a type until the drop.
            for (const type of transfer.types || []) {
                if (type === 'Files' || type === 'application/x-moz-file') return 1;
            }
            return 0;
        };
        const position = event => {
            const rect = canvas.getBoundingClientRect();
            return this.physical_to_logical_point(event.clientX - rect.left, event.clientY - rect.top);
        };
        const emit_drag = (event, count, left) => {
            const pos = position(event);
            this.to_wasm.ToWasmFileDrag({
                x: pos.x,
                y: pos.y,
                modifiers: pack_key_modifier(event),
                file_count: count,
                left,
            });
            this.do_wasm_pump();
        };

        let active_file_count = 0;
        const hover = event => {
            active_file_count = file_count(event.dataTransfer);
            if (!active_file_count) return;
            event.preventDefault();
            event.dataTransfer.dropEffect = 'copy';
            emit_drag(event, active_file_count, false);
        };
        // A focused semantic input can receive the drag above the canvas.
        window.addEventListener('dragenter', hover, true);
        window.addEventListener('dragover', hover, true);
        window.addEventListener('dragleave', event => {
            if (event.relatedTarget !== null || !active_file_count) return;
            const count = active_file_count;
            active_file_count = 0;
            emit_drag(event, count, true);
        }, true);
        window.addEventListener('drop', event => {
            active_file_count = 0;
            const transfer = event.dataTransfer;
            if (!file_count(transfer)) return;
            event.preventDefault();
            const pos = position(event);
            const modifiers = pack_key_modifier(event);
            let file_list = transfer.files;
            if (!file_list?.length) {
                file_list = [];
                for (const item of transfer.items || []) {
                    if (item.kind !== 'file') continue;
                    const file = item.getAsFile();
                    if (file) file_list.push(file);
                }
            }
            this.read_virtual_files(
                file_list,
                this.virtual_file_max_size,
                this.virtual_file_max_total_size,
            ).then(files => {
                this.to_wasm.ToWasmFileDrop({
                    x: pos.x,
                    y: pos.y,
                    modifiers,
                    files,
                });
                this.do_wasm_pump();
            }).catch(error => {
                this.to_wasm.ToWasmFileDropError({error: "" + error});
                this.do_wasm_pump();
            });
        }, true);
    }
    // @end file-dialog

    bind_keyboard() {
        // The in-app keyboard types for itself, and the canvas hears hardware keys (a11y.js).
        if (this.a11y?.enabled || this.use_renderstack_keyboard) return;
        if (this.detect.is_mobile_safari || this.detect.is_android) { // mobile keyboards are unusable on a UI like this. Not happening.
            return
        }

        var ta = this.text_area = document.createElement('textarea')
        ta.tabIndex = -1;
        ta.setAttribute('aria-hidden', 'true');
        ta.className = "cx_webgl_textinput"
        ta.setAttribute('autocomplete', 'off')
        ta.setAttribute('autocorrect', 'off')
        ta.setAttribute('autocapitalize', 'off')
        ta.setAttribute('spellcheck', 'false')
        var style = this.keyboard_style || (this.keyboard_style = document.createElement('style'))

        style.innerHTML = "\n"
            + "textarea.cx_webgl_textinput {\n"
            + "z-index: 1000;\n"
            + "position: absolute;\n"
            + "opacity: 0;\n"
            + "border-radius: 4px;\n"
            + "color:white;\n"
            + "font-size: 6;\n"
            + "background: gray;\n"
            + "-moz-appearance: none;\n"
            + "appearance:none;\n"
            + "border:none;\n"
            + "resize: none;\n"
            + "outline: none;\n"
            + "overflow: hidden;\n"
            + "text-indent: 0px;\n"
            + "padding: 0 0px;\n"
            + "margin: 0 -1px;\n"
            + "text-indent: 0px;\n"
            + "-ms-user-select: text;\n"
            + "-moz-user-select: text;\n"
            + "-webkit-user-select: text;\n"
            + "user-select: text;\n"
            + "white-space: pre!important;\n"
            + "}\n"
            + "textarea: focus.cx_webgl_textinput {\n"
            + "outline: 0px !important;\n"
            + "-webkit-appearance: none;\n"
            + "}"

        document.body.appendChild(style)
        ta.style.left = -100 + 'px'
        ta.style.top = -100 + 'px'
        ta.style.height = 1 + 'px'
        ta.style.width = 1 + 'px'

        //document.addEventListener('focusout', this.onFocusOut.bind(this))
        var was_paste = false;
        this.neutralize_ime = false;
        var last_len = 0;

        // @section clipboard
        this.handlers.on_cut = e => {
            this.write_copy_flavours(e);
            setTimeout(_ => {
                ta.value = "";
                this.clear_copy_flavours();
                last_len = 0;
            }, 0)
        }

        ta.addEventListener('cut', e => this.handlers.on_cut(e));

        this.handlers.on_copy = e => {
            this.write_copy_flavours(e);
            setTimeout(_ => {
                ta.value = "";
                this.clear_copy_flavours();
                last_len = 0;
            }, 0)
        }

        ta.addEventListener('copy', e => this.handlers.on_copy(e));

        this.handlers.on_paste = e => {
            was_paste = true;
            // the reads this paste asks for get what its clipboard holds
            const data = e.clipboardData;
            if (data) {
                this.clipboard_read_awaits_paste = false;
                this.to_wasm.ToWasmPasteFlavours({
                    text: data.getData('text/plain'),
                    html: data.getData('text/html'),
                    markdown: data.getData('text/markdown'),
                });
            }
        }

        ta.addEventListener('paste', e => this.handlers.on_paste(e));
        // @end clipboard

        // @section text-input
        this.handlers.on_select = e => { }

        ta.addEventListener('select', e => this.handlers.on_select(e))

        this.handlers.on_input = e => {
            // if IME composition is in progress, do not handle the normal input event
            if (is_composing) {
                // console.log('⏸️ Skipping input event during composition');
                return;
            }
            if (ta.value.length > 0) {
                if (was_paste) {
                    was_paste = false;

                    this.to_wasm.ToWasmTextInput({
                        was_paste: true,
                        input: ta.value.substring(last_len),
                        replace_last: false,
                    })
                    ta.value = "";
                }
                else {
                    var replace_last = false;
                    var text_value = ta.value;
                    if (ta.value.length >= 2) { // we want the second char
                        text_value = ta.value.substring(1, 2);
                        ta.value = text_value;
                    }
                    else if (ta.value.length == 1 && last_len == ta.value.length) { // its an IME replace
                        replace_last = true;
                    }
                    // we should send a replace last
                    if (replace_last || text_value != '\n') {
                        this.to_wasm.ToWasmTextInput({
                            was_paste: false,
                            input: text_value,
                            replace_last: replace_last,
                        });
                    }
                }
                this.do_wasm_pump();
            }
            last_len = ta.value.length;
        };
        ta.addEventListener('input', e => this.handlers.on_input(e));

        // add composition events handling, this is the standard way to handle IME input
        var is_composing = false;
        var composition_data = "";

        ta.addEventListener('compositionstart', e => {
            is_composing = true;
            composition_data = "";
        });

        ta.addEventListener('compositionupdate', e => {
            composition_data = e.data || "";
        });

        ta.addEventListener('compositionend', e => {
            is_composing = false;

            // send final IME input result
            if (e.data && e.data !== '\n') {
                this.to_wasm.ToWasmTextInput({
                    was_paste: false,
                    input: e.data,
                    replace_last: composition_data.length > 0, // 如果之前有组合数据，则替换
                });
                this.do_wasm_pump();
            }

            composition_data = "";
            // clear textarea
            ta.value = "";
            last_len = 0;
        });
        // @end text-input

        ta.addEventListener('mousedown', e => this.handlers.on_mouse_down(e));
        ta.addEventListener('mouseup', e => this.handlers.on_mouse_up(e));
        ta.addEventListener('wheel', e => this.handlers.on_mouse_wheel(e));

        ta.addEventListener('contextmenu', e => this.handlers.on_contextmenu(e));

        ta.addEventListener('blur', e => {
            // A programmatic copy focuses its own textarea and restores this one itself.
            if (!this.programmatic_copy) this.focus_keyboard_input();
        })

        var ugly_ime_hack = false;

        this.handlers.on_keydown = e => {
            this.resume_audio_from_gesture();
            let code = e.keyCode;

            //if (code == 91) {firefox_logo_key = true; e.preventDefault();}
            if (code == 18 || code == 17 || code == 16) e.preventDefault(); // alt
            if (code === 8 || code === 9) e.preventDefault() // backspace/tab
            if (code === 121 && e.shiftKey && !e.ctrlKey && !e.altKey && !e.metaKey) {
                e.preventDefault() // Shift+F10: tweaker
            }
            // @section clipboard
            if ((code === 88 || code == 67) && (e.metaKey || e.ctrlKey)) { // copy or cut
                // we need to request the clipboard
                this.clear_copy_flavours();
                if (code === 88) this.to_wasm.ToWasmTextCut();
                else this.to_wasm.ToWasmTextCopy();
                this.do_wasm_pump();
                ta.value = this.text_copy_response;
                ta.selectionStart = 0;
                ta.selectionEnd = ta.value.length;
            }
            // @end clipboard
            //    this.keyboardCut = true // x cut
            //if(code === 65 && (e.metaKey || e.ctrlKey)) this.keyboardSelectAll = true     // all (select all)
            if (code === 89 && (e.metaKey || e.ctrlKey)) e.preventDefault() // all (select all)
            if (code === 83 && (e.metaKey || e.ctrlKey)) e.preventDefault() // ctrl s
            // @section text-input
            if (code === 90 && (e.metaKey || e.ctrlKey)) {
                this.update_text_area_pos();
                ta.value = "";
                ugly_ime_hack = true;
                ta.readOnly = true;
                e.preventDefault()
            }
            // @end text-input
            // if we are using arrow keys, home or end
            let key_code = e.keyCode;

            if (key_code >= 33 && key_code <= 40) {
                ta.value = "";
                last_len = ta.value.length;
            }
            //if(key_code
            this.to_wasm.ToWasmKeyDown({
                key: {
                    key_code: key_code,
                    char_code: e.charCode,
                    is_repeat: e.repeat,
                    time: e.timeStamp / 1000.0,
                    modifiers: pack_key_modifier(e)
                }
            })

            this.do_wasm_pump();
            this.resume_audio_from_gesture();
        };

        ta.addEventListener('keydown', e => this.handlers.on_keydown(e));

        this.handlers.on_keyup = e => {
            let code = e.keyCode;

            if (code == 18 || code == 17 || code == 16) e.preventDefault(); // alt
            if (code == 91) { e.preventDefault(); }
            // @section text-input
            var ta = this.text_area;
            if (ugly_ime_hack) {
                ugly_ime_hack = false;
                document.body.removeChild(ta);
                this.bind_keyboard();
                this.update_text_area_pos();
            }
            // @end text-input
            this.to_wasm.ToWasmKeyUp({
                key: {
                    key_code: e.keyCode,
                    char_code: e.charCode,
                    is_repeat: e.repeat,
                    time: e.timeStamp / 1000.0,
                    modifiers: pack_key_modifier(e)
                }
            })
            this.do_wasm_pump();
        };
        ta.addEventListener('keyup', e => this.handlers.on_keyup(e));
        document.body.appendChild(ta);
        ta.focus();
    }


    // internal helper api


    // @section text-input
    update_text_area_pos(pos) {
        if (this.a11y?.enabled) return; // Semantic inputs use their full node bounds.
        if (this.text_area && pos) {
            //this.text_area.style.left = (Math.round(pos.x) -2) + "px";
            //this.text_area.style.top = (Math.round(pos.y) + 4) + "px"
            this.text_area.style.left = (Math.round(pos.x) - 2) + "px";
            this.text_area.style.top = (Math.round(pos.y) + 4) + "px"
        }
    }
    // @end text-input

    focus_keyboard_input(from_user = false, point = null) {
        if (this.a11y?.enabled) {
            this.a11y.focusKeyboard(from_user, point);
            return;
        }
        if (this.use_renderstack_keyboard) {
            // The canvas takes hardware keys; inside a sandboxed iframe this focus is also what
            // brings the frame its keyboard.
            if (!from_user && !document.hasFocus()) return;
            if (document.activeElement !== this.canvas) this.canvas.focus({preventScroll: true});
            return;
        }
        if (!this.text_area) return;
        if (!from_user && !document.hasFocus()) return;
        this.text_area.focus({preventScroll: true});
    }
}

function can_fullscreen() {
    return (document.fullscreenEnabled || document.webkitFullscreenEnabled || document.mozFullscreenEnabled) ? true : false
}

function is_fullscreen() {
    return (document.fullscreenElement || document.webkitFullscreenElement || document.mozFullscreenElement) ? true : false
}

function report_browser_issue(kind, data) {
    try {
        if (typeof window.makepad_report_browser_issue === "function") {
            window.makepad_report_browser_issue(kind, data);
            return;
        }
        makepad_crash_reporter.report(kind, data);
    } catch (_error) {
    }
}

let web_cursor_map = [
    "none", //Hidden=>0
    "default", //Default=>1,
    "crosshair", //CrossHair=>2,
    "pointer", //Hand=>3,
    "default", //Arrow=>4,
    "move", //Move=>5,
    "text", //Text=>6,
    "wait", //Wait=>7,
    "help", //Help=>8,
    "not-allowed", //NotAllowed=>9,
    "n-resize", // NResize=>10,
    "ne-resize", // NeResize=>11,
    "e-resize", // EResize=>12,
    "se-resize", // SeResize=>13,
    "s-resize", // SResize=>14,
    "sw-resize", // SwResize=>15,
    "w-resize", // WResize=>16,
    "nw-resize", // NwResize=>17,
    "ns-resize", //NsResize=>18,
    "nesw-resize", //NeswResize=>19,
    "ew-resize", //EwResize=>20,
    "nwse-resize", //NwseResize=>21,
    "col-resize", //ColResize=>22,
    "row-resize", //RowResize=>23,
    "grab", //Grab=>24
    "grabbing", //Grabbing=>25    
]

//var firefox_logo_key = false;
function pack_key_modifier(e) {
    return (e.shiftKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.altKey ? 4 : 0) | (e.metaKey ? 8 : 0)
}
