import { assert, read_text, test } from "makepad-web-test";

const source = read_text(new URL("./web_gl.js", import.meta.url))
  .replace(/^import \{[\s\S]*?\} from "\.\/web\.js";\n/, "")
  .replace(/^export /gm, "");
const load = new Function(
  "WasmWebBrowser",
  `${source}\nreturn WasmWebGL;`,
);
const WasmWebGL = load(class WasmWebBrowser {});

function makeMockGl() {
  let nextId = 1;
  const live = new Set();
  const deleted = [];
  const make = (kind) => {
    const object = { kind, id: nextId++ };
    live.add(object);
    return object;
  };
  const remove = (kind, object) => {
    if (object && live.delete(object)) deleted.push([kind, object.id]);
  };
  return {
    live,
    deleted,
    ARRAY_BUFFER: 1,
    ELEMENT_ARRAY_BUFFER: 2,
    STATIC_DRAW: 3,
    TEXTURE_2D: 4,
    TEXTURE_MAG_FILTER: 5,
    TEXTURE_MIN_FILTER: 6,
    TEXTURE_WRAP_S: 7,
    TEXTURE_WRAP_T: 8,
    LINEAR: 9,
    CLAMP_TO_EDGE: 10,
    RGBA: 11,
    UNSIGNED_BYTE: 12,
    UNSIGNED_INT: 13,
    NO_ERROR: 0,
    createBuffer: () => make("buffer"),
    createVertexArray: () => make("vao"),
    createTexture: () => make("texture"),
    createFramebuffer: () => make("framebuffer"),
    deleteBuffer: (object) => remove("buffer", object),
    deleteVertexArray: (object) => remove("vao", object),
    deleteTexture: (object) => remove("texture", object),
    deleteFramebuffer: (object) => remove("framebuffer", object),
    bindVertexArray() {},
    bindBuffer() {},
    bufferData() {},
    bufferSubData() {},
    bindTexture() {},
    texParameteri() {},
    texImage2D() {},
    getError: () => 0,
  };
}

function makeHarness() {
  const harness = Object.create(WasmWebGL.prototype);
  harness.gl = makeMockGl();
  harness.memory = { buffer: new ArrayBuffer(64) };
  harness.draw_shaders = [{ pending: true }];
  harness.array_buffers = [];
  harness.instance_slabs = new Map();
  harness.index_buffers = [];
  harness.vaos = [];
  harness.textures = [];
  harness.framebuffers = [];
  harness.bgra_upload_scratch = new Uint32Array(0);
  harness._missing_shader_ids = new Set();
  return harness;
}

// A resource set's instance rows: a slab slot apart from the ones the batch free below retires.
const setSlab = id => ({ slab_slot: 100 + id, backing_generation: 7 });
const setRows = id => ({
  ...setSlab(id), region: { index: 0, gen: 0 }, byte_off: 0, byte_len: 16, instance_byte_offset: 0,
});

function allocateResourceSet(harness, id) {
  const ptr = { ptr: 4, len: 4 };
  const empty = { ptr: 0, len: 0 };
  harness.FromWasmAllocArrayBuffer({ buffer_id: id, data: ptr, byte_data: empty });
  harness.FromWasmCreateInstanceSlab({ ...setSlab(id), capacity_bytes: 16 });
  harness.FromWasmAllocIndexBuffer({
    buffer_id: id,
    data: { ptr: 4, len: 3 },
    byte_data: empty,
    index_width: 4,
  });
  harness.FromWasmAllocVao({
    vao_id: id,
    shader_id: 0,
    geom_ib_id: id,
    geom_vb_id: id,
    ...setRows(id),
  });
  harness.FromWasmAllocTextureImage2D_BGRAu8_32({
    texture_id: id,
    width: 1,
    height: 1,
    data: { ptr: 4, len: 1 },
  });
  harness.framebuffers[id] = harness.gl.createFramebuffer();
}

function freeResourceSet(harness, id) {
  harness.FromWasmFreeWebGLResources({
    instance_slabs: [setSlab(id)],
    array_buffer_ids: [id],
    index_buffer_ids: [id],
    // Deliberately omit the VAO: buffer and slab dependency cleanup must find it.
    vao_ids: [],
    texture_ids: [id],
    framebuffer_ids: [id],
  });
}

test("changed vertices go up alone while the buffer holds the rest", () => {
  const s = makeHarness();
  const uploads = [];
  s.gl.bufferSubData = (_target, offset, data) => uploads.push([offset, [...new Uint8Array(data.buffer, data.byteOffset, data.byteLength)]]);
  const bytes = new Uint8Array(s.memory.buffer).map((_, i) => i);
  new Uint8Array(s.memory.buffer).set(bytes);
  const changed = (len, start, end) => ({ buffer_id: 0, start, end, data: { ptr: 4, len }, byte_data: { ptr: 0, len: 0 } });
  const all = (len) => [0, [...bytes.slice(4, 4 + len * 4)]];
  // Nothing on the GPU yet, then a part, another size, and a part outside the vertices.
  for (const args of [changed(4, 4, 8), changed(4, 4, 8), changed(3, 4, 8), changed(3, 8, 16)]) s.FromWasmUpdateArrayBuffer(args);
  assert.deepEqual(uploads, [all(4), [4, [8, 9, 10, 11]], all(3), all(3)]);
});

test("changed indices go up alone while none reaches past the checked ones", () => {
  const s = makeHarness();
  const uploads = [];
  s.gl.bufferSubData = (_target, offset, data) => uploads.push([offset, [...new Uint32Array(data.buffer, data.byteOffset, data.byteLength / 4)]]);
  const indices = new Uint32Array(s.memory.buffer, 4, 6);
  const change = (values, start, end) => {
    indices.set(values);
    s.FromWasmUpdateIndexBuffer({ buffer_id: 0, start, end, data: { ptr: 4, len: values.length } });
  };
  change([0, 1, 2, 2, 1, 3], 0, 12);
  change([0, 1, 2, 3, 0, 1], 12, 24);
  change([0, 1, 4, 3, 0, 1], 8, 12);
  change([0, 1, 2], 0, 4);
  assert.deepEqual(uploads, [[0, [0, 1, 2, 2, 1, 3]], [12, [3, 0, 1]], [0, [0, 1, 4, 3, 0, 1]], [0, [0, 1, 2]]]);
});

test("uniform_stream_reuses_capacity_via_bufferSubData_without_getParameter", () => {
  const web_source = read_text(new URL("./web.js", import.meta.url))
    .replace(/^import .*\n/gm, "").replace(/^export /gm, "");
  const install_ledger = new Function("WasmBridge", "window", "console", web_source +
    "\nreturn gl => makepad_install_gpu_ledger(gl, makepad_create_gpu_ledger());"
  )(class {}, { addEventListener() {} }, { log() {}, warn() {}, error() {} });
  const s = makeHarness();
  const gl = s.gl;
  const calls = [];
  let bound;
  Object.assign(gl, {
    UNIFORM_BUFFER: 22, UNIFORM_BUFFER_BINDING: 23, STREAM_DRAW: 24,
    bindBuffer(target, buffer) { bound = buffer; },
    getParameter(key) { calls.push(["query", key]); return bound; },
    bufferData(target, data, usage) {
      calls.push(typeof data === "number" ? ["orphan", data, usage] : ["allocate", data.byteLength, usage]);
    },
    bufferSubData(target, off, data) { calls.push(["update", off, data.byteLength]); },
  });
  install_ledger(gl);
  const upload = len => s.FromWasmUploadUniformStream({ data: { ptr: 4, len } });
  for (const len of [32, 32, 8, 48, 16]) upload(len);
  assert.deepEqual(calls.splice(0), [
    ["allocate", 32, gl.STREAM_DRAW],
    ["orphan", 32, gl.STREAM_DRAW], ["update", 0, 32],
    ["orphan", 32, gl.STREAM_DRAW], ["update", 0, 8],
    ["allocate", 48, gl.STREAM_DRAW],
    ["orphan", 48, gl.STREAM_DRAW], ["update", 0, 16],
  ], "the ledger follows the stream's binding from bindBuffer, never asking the context");
  assert.equal(s.uniform_stream_len, 16, "only the latest upload is addressable");
  s.forget_lost_gpu_state = () => {};
  s.reset_webgl_objects();
  upload(8);
  assert.deepEqual(calls, [["allocate", 8, gl.STREAM_DRAW]], "a restored buffer has no old capacity");
});

test("WebGL retirement is idempotent, dependency-safe, and bounded across slot reuse", () => {
  const harness = makeHarness();

  // The packet stream and a disjoint live set survive every cleanup batch.
  harness.FromWasmUploadUniformStream({ data: { ptr: 4, len: 16 } });
  const stream = harness.uniform_stream_buf;
  assert.ok(harness.gl.live.has(stream));
  allocateResourceSet(harness, 10);
  assert.ok(harness.array_buffers[10].valid && harness.index_buffers[10].valid);
  const shared = {
    array: harness.array_buffers[10].gl_buf,
    index: harness.index_buffers[10].gl_buf,
    vao: harness.vaos[10].gl_vao,
    texture: harness.textures[10],
    framebuffer: harness.framebuffers[10],
  };
  const sharedLiveCount = harness.gl.live.size;

  // Allocating a VAO does not allocate any private uniform buffers.
  harness.FromWasmAllocVao({
    vao_id: 5,
    shader_id: 0,
    geom_ib_id: 10,
    geom_vb_id: 10,
    ...setRows(10),
  });
  assert.equal(harness.gl.live.size, sharedLiveCount);
  const explicitVao = harness.vaos[5];
  explicitVao.gl_vao = harness.gl.createVertexArray();
  harness.FromWasmFreeWebGLResources({
    array_buffer_ids: [],
    index_buffer_ids: [],
    vao_ids: [5],
    texture_ids: [],
    framebuffer_ids: [],
  });
  assert.equal(harness.vaos[5], undefined);
  assert.ok(!harness.gl.live.has(explicitVao.gl_vao));
  assert.equal(harness.gl.live.size, sharedLiveCount);

  // Both slabs use the live geometry at 10. Retiring them in one batch
  // must find every dependent VAO, even those sharing one of the backings.
  const slabs = [10, 11].map(slab_slot => ({ slab_slot, backing_generation: 1 }));
  const failed = { slab_slot: 10, backing_generation: 0 };
  const failures = [];
  harness.to_wasm = { ToWasmInstanceUploadFailed: msg => failures.push(msg) };
  const allocate = harness.gl.createBuffer;
  harness.gl.createBuffer = () => null;
  harness.FromWasmCreateInstanceSlab({ ...failed, capacity_bytes: 16 });
  assert.deepEqual(failures, [{ ...failed, scope: 0, region: undefined }], "a null GL buffer reports a backing failure");
  harness.FromWasmFreeWebGLResources({ instance_slabs: [failed] });
  harness.gl.createBuffer = allocate;
  for (const identity of slabs) harness.FromWasmCreateInstanceSlab({ ...identity, capacity_bytes: 16 });
  for (let id = 0; id < 3; id++) {
    harness.FromWasmAllocVao({
      ...slabs[id % 2], vao_id: id, shader_id: 0, geom_ib_id: 10, geom_vb_id: 10,
      region: { index: id, gen: 0 }, byte_off: 0, byte_len: 16, instance_byte_offset: 0,
    });
  }
  harness.FromWasmFreeWebGLResources({ instance_slabs: slabs });
  assert.ok([0, 1, 2].every(id => harness.vaos[id] === undefined), "a batch free retires every dependent VAO");
  assert.ok(!harness.instance_slabs.has(10) && !harness.instance_slabs.has(11), "a batch free removes both slab slots");
  assert.ok(harness.instance_slabs.has(setSlab(10).slab_slot), "a batch free keeps the live set's slab");
  assert.equal(harness.gl.live.size, sharedLiveCount, "freeing slabs releases their buffers");
  assert.equal(harness.array_buffers[10].gl_buf, shared.array, "a slab slot may alias a live geometry buffer id");

  let maximumLiveCount = sharedLiveCount;
  for (let cycle = 0; cycle < 100; cycle++) {
    allocateResourceSet(harness, 0);
    maximumLiveCount = Math.max(maximumLiveCount, harness.gl.live.size);
    const retiredVao = harness.vaos[0];
    const retiredArray = harness.array_buffers[0].gl_buf;

    freeResourceSet(harness, 0);
    assert.equal(harness.vaos[0], undefined);
    assert.equal(harness.array_buffers[0], undefined);
    assert.ok(!harness.gl.live.has(retiredVao.gl_vao));
    assert.ok(!harness.gl.live.has(retiredArray));

    const deletes = harness.gl.deleted.length;
    freeResourceSet(harness, 0);
    assert.equal(harness.gl.deleted.length, deletes);
    assert.equal(harness.gl.live.size, sharedLiveCount);
  }

  assert.equal(harness.array_buffers[10].gl_buf, shared.array);
  assert.equal(harness.index_buffers[10].gl_buf, shared.index);
  assert.equal(harness.vaos[10].gl_vao, shared.vao);
  assert.equal(harness.textures[10], shared.texture);
  assert.equal(harness.framebuffers[10], shared.framebuffer);
  assert.ok(harness.gl.live.has(stream));
  assert.ok(maximumLiveCount <= sharedLiveCount + 6);
  assert.ok(harness.array_buffers.length <= 12);
  assert.ok(harness.index_buffers.length <= 11);
  assert.ok(harness.vaos.length <= 11);
  assert.ok(harness.textures.length <= 11);
  assert.ok(harness.framebuffers.length <= 11);
});

test("completion reports only a signalled GPU fence and retires it", async () => {
  const harness = makeHarness();
  harness.wasm = {};
  const reports = [];
  harness.to_wasm = { ToWasmGpuCompletion: value => reports.push(value) };
  harness.do_wasm_pump = () => {};
  let polls = 0, deleted = 0;
  Object.assign(harness.gl, {
    SYNC_GPU_COMMANDS_COMPLETE: 20, TIMEOUT_EXPIRED: 21, WAIT_FAILED: 22,
    fenceSync: () => ({}), flush() {}, isContextLost: () => false,
    clientWaitSync: (_fence, flags, timeout) => {
      assert.equal(flags, 0); assert.equal(timeout, 0);
      return ++polls < 3 ? 21 : 23;
    },
    deleteSync: () => deleted++,
  });
  harness.FromWasmPollGpuCompletion({ serial_lo: 17, serial_hi: 2 });
  assert.equal(reports.length, 0);
  await new Promise(resolve => setTimeout(resolve, 70));
  assert.deepEqual(reports, [{ serial_lo: 17, serial_hi: 2, success: true }]);
  assert.equal(deleted, 1);
  harness.gl.clientWaitSync = () => harness.gl.WAIT_FAILED;
  harness.FromWasmPollGpuCompletion({ serial_lo: 18, serial_hi: 2 });
  assert.deepEqual(reports.at(-1), { serial_lo: 18, serial_hi: 2, success: false });
  assert.equal(deleted, 2);
});

// VideoSource::InMemory: the bytes leave the wasm memory as a blob: URL the
// player owns, the <video> plays it, and cleanup (or a player prepared again
// under the same id) revokes exactly that URL.
test("web_gl_video_bytes_blob_lifecycle_test", () => {
  const harness = makeHarness();
  harness.video_players = {};
  const released = [];
  harness.to_wasm = { ToWasmVideoPlaybackResourcesReleased: (args) => released.push(args) };
  let pumps = 0;
  harness.do_wasm_pump = () => { pumps += 1; };
  // An MP4's first bytes: a box size and "ftypisom".
  new Uint8Array(harness.memory.buffer, 8, 12).set([0, 0, 0, 24, 102, 116, 121, 112, 105, 115, 111, 109]);
  const freed = [];
  harness.clone_data_u8 = (obj) => new Uint8Array(harness.memory.buffer, obj.ptr, obj.len).slice();
  harness.free_data_u8 = (obj) => freed.push(obj);
  const created = [];
  const revoked = [];
  const real_create = URL.createObjectURL;
  const real_revoke = URL.revokeObjectURL;
  URL.createObjectURL = (blob) => {
    const url = real_create.call(URL, blob);
    created.push({ url, blob });
    return url;
  };
  URL.revokeObjectURL = (url) => {
    revoked.push(url);
    real_revoke.call(URL, url);
  };
  const prepare = () => {
    const bytes = { ptr: 8, len: 12, capacity: 12 };
    harness.FromWasmPrepareVideoBytes({
      video_id_lo: 3, video_id_hi: 0, texture_id: 5, mime: "video/mp4",
      bytes, autoplay: false, should_loop: true,
    });
    return bytes;
  };
  try {
    const first_bytes = prepare();
    assert.equal(created.length, 1);
    const first = created[0].url;
    assert.ok(first.startsWith("blob:"), first);
    assert.equal(created[0].blob.size, 12);
    assert.equal(created[0].blob.type, "video/mp4");
    assert.deepEqual(freed, [first_bytes], "the wasm's copy is freed once the blob has its own");
    const first_player = harness.video_players["3_0"];
    assert.equal(first_player.video.src, first);
    assert.equal(first_player.object_url, first);
    assert.equal(first_player.video.loop, true);
    assert.equal(first_player.video.muted, false);
    assert.deepEqual(revoked, []);

    // Prepared again under the same id: the first player lets go of its URL.
    prepare();
    assert.equal(created.length, 2);
    const second = created[1].url;
    assert.notEqual(second, first);
    assert.deepEqual(revoked, [first]);
    assert.equal(first_player.disposed, true);
    const player = harness.video_players["3_0"];
    assert.equal(player.video.src, second);

    harness.FromWasmCleanupVideoPlaybackResources({ video_id_lo: 3, video_id_hi: 0 });
    assert.deepEqual(revoked, [first, second]);
    assert.equal(player.object_url, null);
    assert.equal(player.video.getAttribute("src"), null);
    assert.equal(harness.video_players["3_0"], undefined);
    assert.deepEqual(released, [{ video_id_lo: 3, video_id_hi: 0 }]);
    assert.equal(pumps, 1);

    // Nothing is left to revoke twice.
    harness.FromWasmCleanupVideoPlaybackResources({ video_id_lo: 3, video_id_hi: 0 });
    harness.dispose_video_player(player);
    assert.deepEqual(revoked, [first, second]);
    assert.equal(released.length, 1);
  } finally {
    URL.createObjectURL = real_create;
    URL.revokeObjectURL = real_revoke;
    for (const key of Object.keys(harness.video_players)) {
      harness.dispose_video_player(harness.video_players[key]);
    }
  }
});

// What the browser does to a player on its own reaches the app; what the app asked for does not
// come back to it.
test("web_gl_video_browser_stops_and_errors_reach_the_app", async () => {
  const harness = makeHarness();
  harness.video_players = {};
  const heard = [];
  harness.to_wasm = Object.fromEntries(["ToWasmVideoPlaybackPaused", "ToWasmVideoDecodingError", "ToWasmVideoPlaybackCompleted"]
    .map(name => [name, args => heard.push([name.slice(6), args])]));
  harness.do_wasm_pump = () => {};
  harness.ensure_video_animation_frame = () => {};
  const id = { video_id_lo: 9, video_id_hi: 0 };
  let answer = Promise.resolve();
  const on = {};
  const video = { paused: true, ended: false, error: null, addEventListener(name, handler) { on[name] = handler; }, removeEventListener() {},
    play() { this.paused = false; return answer; }, pause() { this.paused = true; }, removeAttribute() {}, load() {} };
  const createElement = document.createElement;
  document.createElement = () => video;
  try { harness.prepare_video_player({ ...id, texture_id: 1, autoplay: false, should_loop: false }, "blob:x", null); }
  finally { document.createElement = createElement; }
  const player = harness.video_players["9_0"];

  harness.FromWasmBeginVideoPlayback(id);
  on.play();
  assert.equal(player.playing, true);
  harness.FromWasmPauseVideoPlayback(id);
  assert.equal(player.playing, false, "no position follows the app's own pause");
  on.pause();
  assert.deepEqual(heard, [], "the app's own pause is not reported back");

  harness.FromWasmResumeVideoPlayback(id);
  on.play();
  video.paused = true;
  on.pause();
  assert.deepEqual(heard.splice(0), [["VideoPlaybackPaused", id]], "a media key's pause is");

  answer = Promise.reject(Object.assign(new Error("gesture"), { name: "NotAllowedError" }));
  const warn = console.warn;
  console.warn = () => {};
  try {
    harness.FromWasmResumeVideoPlayback(id);
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.deepEqual(heard.splice(0), [["VideoPlaybackPaused", id]], "and so is a refused start");
    answer = Promise.reject(Object.assign(new Error("paused"), { name: "AbortError" }));
    harness.FromWasmResumeVideoPlayback(id);
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.deepEqual(heard, [], "an interrupted start is no refusal");
  } finally { console.warn = warn; }

  on.error();
  assert.deepEqual(heard.splice(0).map(([name, args]) => [name, args.video_id_lo, /^media error /.test(args.error)]), [["VideoDecodingError", 9, true]]);
});

// Pictures the hosting page decoded (VideoFrame, ImageBitmap) go into a texture without passing
// through the wasm memory, and every one is closed once and acknowledged once: shown, replaced
// unshown (the page's one-in-flight backpressure), failed, released, or met by a lost context.
test("webgl_external_video_frame_uploads_and_always_closes", () => {
  const harness = makeHarness();
  const uploads = [];
  let refuse = false;
  Object.assign(harness.gl, {
    UNPACK_FLIP_Y_WEBGL: 30,
    TEXTURE_MAX_LEVEL: 31,
    pixelStorei() {},
    isContextLost: () => false,
    texImage2D: (...args) => uploads.push(["texImage2D", args.at(-1).seq]),
    texSubImage2D: (...args) => {
      if (refuse) throw new Error("upload refused");
      uploads.push(["texSubImage2D", args.at(-1).seq]);
    },
  });
  const acks = [];
  harness.host_bridge = { send_frame_ack: (slot, seq) => acks.push([slot, seq]) };
  const reports = [];
  harness.report_texture_upload_once = (fault) => reports.push(fault);
  const frames = [];
  const give = (slot, seq, width, height) => {
    const frame = { seq, closed: 0, close() { this.closed += 1; } };
    frames.push(frame);
    return harness.set_external_video_frame(slot, { frame, seq, width, height });
  };
  const bind = (slot) => harness.FromWasmBindExternalVideoFrame({ slot, texture_id: 7 });

  bind(0);
  assert.deepEqual([uploads, acks, harness.textures[7]], [[], [], undefined], "nothing held: nothing happens");

  // The first picture makes the texture's storage, the next of its size is written into it,
  // and a new size makes it again.
  for (const [seq, width, height] of [[1, 1280, 720], [2, 1280, 720], [3, 1920, 1080]]) {
    assert.ok(give(0, seq, width, height));
    assert.equal(frames.at(-1).closed, 0, "a picture is held until it is bound");
    bind(0);
  }
  assert.deepEqual(uploads, [["texImage2D", 1], ["texSubImage2D", 2], ["texImage2D", 3]]);
  assert.deepEqual(acks, [[0, 1], [0, 2], [0, 3]]);
  const texture = harness.textures[7];
  assert.ok(harness.gl.live.has(texture) && texture._texture_upload_width === 1920 && texture._texture_upload_height === 1080);

  // One picture in flight per slot: a newer one closes and acknowledges the one not shown.
  assert.ok(give(0, 4, 1920, 1080) && give(0, 5, 1920, 1080));
  assert.deepEqual([frames[3].closed, frames[4].closed, acks.at(-1)], [1, 0, [0, 4]], "the unshown picture is dropped, the newer one held");
  bind(0);
  bind(0);
  assert.deepEqual([uploads.at(-1), acks.at(-1), uploads.length], [["texSubImage2D", 5], [0, 5], 4], "a picture is bound once");

  // An upload that throws still closes and acknowledges its picture, takes nothing else down,
  // and the next picture makes the storage again.
  refuse = true;
  give(0, 6, 1920, 1080);
  bind(0);
  refuse = false;
  assert.deepEqual([frames[5].closed, acks.at(-1), reports, uploads.length], [1, [0, 6], ["external-video-upload"], 4]);
  give(0, 7, 1920, 1080);
  bind(0);
  assert.deepEqual([uploads.at(-1), harness.textures[7] === texture], [["texImage2D", 7], true]);

  // Another slot is its own; released unshown, or of no size, a picture is closed all the same.
  give(1, 1, 640, 360);
  harness.FromWasmReleaseExternalVideoSlot({ slot: 1 });
  harness.FromWasmReleaseExternalVideoSlot({ slot: 1 });
  assert.equal(give(1, 2, 0, 360), false, "a picture without a size is not held");
  assert.deepEqual(acks.slice(-2), [[1, 1], [1, 2]]);
  // A lost context shows nothing and keeps nothing.
  harness.webgl_context_lost = true;
  give(0, 8, 1920, 1080);
  bind(0);
  harness.webgl_context_lost = false;
  assert.deepEqual([acks.at(-1), uploads.length], [[0, 8], 5]);
  // The page going away lets go of everything still held.
  give(0, 9, 1920, 1080);
  give(3, 1, 320, 180);
  harness.release_external_video_frames();
  assert.deepEqual(acks.slice(-2), [[0, 9], [3, 1]]);

  assert.deepEqual(frames.map((frame) => frame.closed), frames.map(() => 1), "every picture is closed exactly once");
  assert.equal(acks.length, frames.length, "and acknowledged exactly once");
  assert.equal(harness.external_video_frames.size, 0);
  assert.equal(harness.gl.live.has(texture), true, "the texture stays the app's");
});
