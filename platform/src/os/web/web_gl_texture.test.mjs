import { assert, read_text, test } from "makepad-web-test";

const source = read_text(new URL("./web_gl.js", import.meta.url))
  .replace(/^import \{[\s\S]*?\} from "\.\/web\.js";\n/, "")
  .replace(/^export /gm, "");
const load = new Function(
  "WasmWebBrowser",
  "console",
  "makepad_compute_webgl_size",
  "MAKEPAD_WEBGL_PIXEL_BUDGET",
  `${source}\nreturn WasmWebGL;`,
);
const WasmWebGL = load(class WasmWebBrowser {}, {
  log() {},
  warn() {},
  error() {},
}, (width, height) => ({ width, height, scale: 1 }), 16 * 1024 * 1024);

function makeMockGl() {
  let next_id = 1;
  const calls = {
    create: 0,
    deleted: [],
    binds: [],
    parameters: [],
    images: [],
    mipmaps: [],
    sub_images: [],
    storage: [],
    blocks: [],
    pixel_store: [],
    get_errors: 0,
    get_parameters: 0,
    framebuffers: 0,
    framebuffer_binds: [],
    framebuffer_status: 0,
  };
  const gl = {
    NO_ERROR: 0,
    TEXTURE_2D: 1,
    TEXTURE_CUBE_MAP: 2,
    TEXTURE_CUBE_MAP_POSITIVE_X: 3,
    TEXTURE_CUBE_MAP_NEGATIVE_X: 4,
    TEXTURE_CUBE_MAP_POSITIVE_Y: 5,
    TEXTURE_CUBE_MAP_NEGATIVE_Y: 6,
    TEXTURE_CUBE_MAP_POSITIVE_Z: 7,
    TEXTURE_CUBE_MAP_NEGATIVE_Z: 8,
    TEXTURE_MAG_FILTER: 9,
    TEXTURE_MIN_FILTER: 10,
    TEXTURE_WRAP_S: 11,
    TEXTURE_WRAP_T: 12,
    TEXTURE_WRAP_R: 13,
    LINEAR: 14,
    NEAREST: 15,
    CLAMP_TO_EDGE: 16,
    RGBA: 17,
    RGBA32F: 18,
    R8: 19,
    RED: 20,
    UNSIGNED_BYTE: 21,
    FLOAT: 22,
    UNPACK_ALIGNMENT: 23,
    UNPACK_ROW_LENGTH: 124,
    FRAMEBUFFER: 24,
    COLOR_ATTACHMENT0: 25,
    DEPTH_STENCIL_ATTACHMENT: 26,
    FRAMEBUFFER_COMPLETE: 27,
    TEXTURE_2D_ARRAY: 28,
    TEXTURE_MAX_LEVEL: 29,
    LINEAR_MIPMAP_LINEAR: 30,
    R32F: 31,
    COLOR_BUFFER_BIT: 1,
    DEPTH_BUFFER_BIT: 2,
    STENCIL_BUFFER_BIT: 4,
    createTexture() {
      calls.create += 1;
      if (this.create_throws) throw new Error("create failed");
      if (this.create_null) return null;
      return { id: next_id++ };
    },
    deleteTexture(texture) {
      calls.deleted.push(texture);
    },
    bindTexture(...args) {
      calls.binds.push(args);
    },
    texParameteri(...args) {
      calls.parameters.push(args);
    },
    texImage2D(...args) {
      calls.images.push(args);
      if (this.image_throws) throw new Error("image failed");
    },
    texImage3D(...args) {
      calls.images.push(args);
    },
    texStorage2D(...args) {
      calls.storage.push(args);
    },
    texStorage3D(...args) {
      calls.storage.push(args);
    },
    compressedTexSubImage2D(...args) {
      calls.blocks.push(args);
    },
    compressedTexSubImage3D(...args) {
      calls.blocks.push(args);
    },
    generateMipmap(target) {
      calls.mipmaps.push(target);
    },
    texSubImage2D(...args) {
      calls.sub_images.push(args);
      if (this.sub_image_throws) throw new Error("sub-image failed");
    },
    pixelStorei(...args) {
      calls.pixel_store.push(args);
      if (this.pixel_store_throws_at === calls.pixel_store.length) {
        throw new Error("pixel store failed");
      }
    },
    getError() {
      calls.get_errors += 1;
      const error = this.next_error || this.NO_ERROR;
      this.next_error = this.NO_ERROR;
      return error;
    },
    getParameter() {
      calls.get_parameters += 1;
      return 8192;
    },
    createFramebuffer() {
      calls.framebuffers += 1;
      return { id: `framebuffer-${calls.framebuffers}` };
    },
    bindFramebuffer(...args) {
      calls.framebuffer_binds.push(args);
    },
    framebufferTexture2D() {},
    checkFramebufferStatus() {
      calls.framebuffer_status += 1;
      return this.FRAMEBUFFER_COMPLETE;
    },
    viewport() {},
    depthMask() {},
    clearColor() {},
    clearDepth() {},
    clear() {},
  };
  gl.calls = calls;
  return gl;
}

// `gl_checks`: the page's GL error queries (window.makepad_gl_checks).
function subject(memory_bytes = 4096, gl_checks = true) {
  const gl = makeMockGl();
  const value = Object.assign(Object.create(WasmWebGL.prototype), {
    gl,
    gl_checks,
    memory: { buffer: new ArrayBuffer(memory_bytes) },
    textures: [],
    framebuffers: [],
    active_render_target_textures: new Set(),
    webgl_limits: {
      max_texture_size: 8192,
      max_cube_map_texture_size: 4096,
    },
    bgra_upload_scratch: new Uint32Array(0),
    _texture_upload_reports: new Set(),
    _invalid_texture_upload_ids: new Set(),
    _render_target_size_reports: new Set(),
    render_target_rejected: false,
    webgl_context_lost: false,
    ext_color_buffer_float: {},
    xr: undefined,
    video_players: {},
    to_wasm: { ToWasmVideoTextureUpdated() {} },
    do_wasm_pump() {},
    ensure_video_animation_frame() {},
    ensure_render_quality() { return { pixel_budget: 16 * 1024 * 1024 }; },
  });
  return value;
}

function upload_args(texture_id, width, height, ptr, len) {
  return { texture_id, width, height, data: { ptr, len } };
}

function rect_args(texture_id, image_width, image_height, x, y, width, height, ptr, len) {
  return {
    texture_id,
    image_width,
    image_height,
    x,
    y,
    width,
    height,
    data: { ptr, len },
  };
}

function render_target_args(texture_id, width, height, pass_id = 1) {
  return {
    pass_id,
    width,
    height,
    color_targets: [{
      texture_id,
      format: 0,
      init_only: false,
      clear_color: { r: 0, g: 0, b: 0, a: 0 },
    }],
    depth_target: { attached: false },
  };
}

test("valid BGRA, odd-width R8, R32F, RGBA32F, and cube uploads preserve their formats", () => {
  const bgra = subject();
  new Uint32Array(bgra.memory.buffer, 4, 2).set([0x44332211, 0xddccbbaa]);
  bgra.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(1, 1, 1, 4, 2));
  assert.equal(bgra.textures[1]._render_target_valid, true);
  assert.equal(bgra.textures[1]._texture_upload_format, "bgra8");
  assert.deepEqual(
    [...bgra.gl.calls.images[0].at(-1)],
    [0x33, 0x22, 0x11, 0x44],
  );

  const r8 = subject();
  new Uint8Array(r8.memory.buffer, 1, 3).set([9, 8, 7]);
  r8.FromWasmAllocTextureImage2D_Ru8(upload_args(2, 3, 1, 1, 3));
  assert.equal(r8.gl.calls.images[0][2], r8.gl.R8);
  assert.deepEqual(r8.gl.calls.pixel_store, [
    [r8.gl.UNPACK_ALIGNMENT, 1],
    [r8.gl.UNPACK_ALIGNMENT, 4],
  ]);

  const float = subject();
  new Float32Array(float.memory.buffer, 4, 8).set([
    Number.NaN, 1, 2, 3, 4, 5, 6, 7,
  ]);
  float.FromWasmAllocTextureImage2D_RGBAf32(upload_args(3, 2, 1, 4, 8));
  assert.equal(float.gl.calls.images[0][2], float.gl.RGBA32F);
  assert.equal(float.gl.calls.images[0].at(-1)[0], Number.NaN);
  assert.ok(float.gl.calls.parameters.some((entry) => entry[2] === float.gl.NEAREST));

  const single = subject();
  new Float32Array(single.memory.buffer, 4, 6).set([-60.5, 0.25, 1, 2, 3, 4]);
  single.FromWasmAllocTextureImage2D_Rf32(upload_args(5, 3, 2, 4, 6));
  const { gl } = single;
  assert.deepEqual(gl.calls.images[0].slice(0, 8), [gl.TEXTURE_2D, 0, gl.R32F, 3, 2, 0, gl.RED, gl.FLOAT]);
  assert.deepEqual([...gl.calls.images[0].at(-1)], [-60.5, 0.25, 1, 2, 3, 4]);
  assert.ok(gl.calls.parameters.some((entry) => entry[2] === gl.NEAREST));

  const cube = subject();
  new Uint32Array(cube.memory.buffer, 4, 24).fill(0xff102030);
  cube.FromWasmAllocTextureCube_BGRAu8_32(upload_args(4, 2, 2, 4, 24));
  assert.equal(cube.gl.calls.images.length, 6);
  assert.deepEqual(
    cube.gl.calls.images.map((entry) => entry[0]),
    [
      cube.gl.TEXTURE_CUBE_MAP_POSITIVE_X,
      cube.gl.TEXTURE_CUBE_MAP_NEGATIVE_X,
      cube.gl.TEXTURE_CUBE_MAP_POSITIVE_Y,
      cube.gl.TEXTURE_CUBE_MAP_NEGATIVE_Y,
      cube.gl.TEXTURE_CUBE_MAP_POSITIVE_Z,
      cube.gl.TEXTURE_CUBE_MAP_NEGATIVE_Z,
    ],
  );
  assert.equal(cube.textures[4]._texture_target, cube.gl.TEXTURE_CUBE_MAP);
});

test("a BGRA array uploads each layer's base image and skips its smaller mips", () => {
  const s = subject();
  const upload = len => s.FromWasmAllocTextureArray_BGRAu8_32({ ...upload_args(1, 2, 1, 4, len), layers: 2 });
  new Uint32Array(s.memory.buffer, 4, 6).set([0xff010203, 0xff040506, 0, 0xff070809, 0xff0a0b0c, 0]);
  upload(5);
  assert.equal(s.gl.calls.create, 0, "a partial layer is rejected");
  upload(6);
  assert.equal(s.textures[1]._texture_target, s.gl.TEXTURE_2D_ARRAY);
  assert.deepEqual([...s.gl.calls.images[0].at(-1)], [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]);
});

test("format and cube byte accounting, with no byte cap of the runtime's own", () => {
  const s = subject(4);
  s.memory.buffer = { byteLength: 64 * 1024 * 1024 + 4 };
  const bgra_boundary = s.admit_texture_upload(
    upload_args(1, 4096, 4096, 4, 4096 * 4096),
    {
      faces: 1,
      bytes_per_texel: 4,
      elements_per_texel: 1,
      element_size: 4,
      nearest: false,
    },
  );
  assert.equal(bgra_boundary.allocation_bytes, 64 * 1024 * 1024);

  s.memory.buffer = { byteLength: 8192 * 8192 + 1 };
  assert.equal(s.admit_texture_upload(
    upload_args(2, 8192, 8192, 1, 8192 * 8192),
    {
      faces: 1,
      bytes_per_texel: 1,
      elements_per_texel: 1,
      element_size: 1,
      nearest: false,
    },
  ).allocation_bytes, 64 * 1024 * 1024);

  s.memory.buffer = { byteLength: 2048 * 2048 * 16 + 4 };
  assert.equal(s.admit_texture_upload(
    upload_args(3, 2048, 2048, 4, 2048 * 2048 * 4),
    {
      faces: 1,
      bytes_per_texel: 16,
      elements_per_texel: 4,
      element_size: 4,
      nearest: true,
    },
  ).allocation_bytes, 64 * 1024 * 1024);

  s.memory.buffer = { byteLength: 2048 * 2048 * 6 * 4 + 4 };
  assert.equal(s.admit_texture_upload(
    upload_args(4, 2048, 2048, 4, 2048 * 2048 * 6),
    {
      faces: 6,
      bytes_per_texel: 4,
      elements_per_texel: 1,
      element_size: 4,
      nearest: false,
    },
  ).allocation_bytes, 96 * 1024 * 1024);
  assert.equal(s.gl.calls.create, 0);
});

test("bad dimensions and slices reject before typed scratch or any GL call", () => {
  const cases = [
    (s) => s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(1, 0, 1, 4, 1)),
    (s) => s.FromWasmAllocTextureImage2D_Ru8(upload_args(1, 1.5, 1, 4, 2)),
    (s) => s.FromWasmAllocTextureImage2D_Rf32(upload_args(1, 2, 2, 4, 3)),
    (s) => s.FromWasmAllocTextureImage2D_RGBAf32(
      upload_args(1, Number.MAX_SAFE_INTEGER + 1, 1, 4, 4),
    ),
    (s) => {
      s.webgl_limits.max_texture_size = Number.MAX_SAFE_INTEGER;
      s.FromWasmAllocTextureImage2D_Ru8(
        upload_args(1, Number.MAX_SAFE_INTEGER, 2, 4, 4),
      );
    },
    (s) => s.FromWasmAllocTextureImage2D_Ru8(upload_args(1, 8193, 1, 4, 8193)),
    (s) => s.FromWasmAllocTextureCube_BGRAu8_32(upload_args(1, 2, 1, 4, 12)),
    (s) => s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(1, 2, 2, 4, 3)),
    (s) => s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(1, 1, 1, 2, 1)),
    (s) => s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(1, 1, 1, 4096, 1)),
    (s) => s.FromWasmAllocTextureImage2D_Ru8(upload_args(1, 1, 1, 0, 1)),
    (s) => s.FromWasmAllocTextureImage2D_Ru8(upload_args(1, 1, 1, 4, 1.5)),
    (s) => s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(1, 0, 1, 0, 0, 1, 1, 4, 1)),
    (s) => s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(1, 2, 2, 0, 0, 1, 1, 4, 3)),
    (s) => s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(1, 1, 1, 0, 0, 1, 1, 4096, 1)),
    (s) => s.FromWasmUpdateTextureRect_f32({ ...rect_args(1, 2, 2, 0, 0, 1, 1, 4, 3), channels: 1 }),
  ];
  for (const run of cases) {
    const s = subject();
    run(s);
    assert.equal(s.bgra_upload_scratch.length, 0);
    assert.equal(s.gl.calls.create, 0);
    assert.equal(s.gl.calls.binds.length, 0);
    assert.equal(s.gl.calls.images.length, 0);
    assert.equal(s.gl.calls.pixel_store.length, 0);
    assert.equal(s.gl.calls.get_errors, 0);
    assert.equal(s.gl.calls.get_parameters, 0);
    assert.equal(s._invalid_texture_upload_ids.has(1), true);
  }
});

test("unsafe texture ids reject without indexing the shared texture table", () => {
  for (const texture_id of [-1, 1.5, Number.MAX_SAFE_INTEGER + 1]) {
    const s = subject();
    s.FromWasmAllocTextureImage2D_Ru8(upload_args(texture_id, 1, 1, 4, 1));
    s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(texture_id, 1, 1, 0, 0, 1, 1, 4, 1));
    assert.equal(s.textures.length, 0);
    assert.equal(s.gl.calls.create, 0);
    assert.equal(s.gl.calls.binds.length, 0);
  }
});

test("invalid updates poison stale textures and a later valid allocation recovers the same object", () => {
  const s = subject();
  new Uint32Array(s.memory.buffer, 4, 2).fill(0xff000000);
  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(7, 1, 1, 4, 1));
  const texture = s.textures[7];
  assert.equal(texture._render_target_valid, true);

  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(7, 2, 1, 4, 1));
  assert.equal(s.textures[7], texture);
  assert.equal(texture._render_target_valid, false);
  assert.equal(s.gl.calls.images.length, 1);

  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(7, 2, 1, 4, 2));
  assert.equal(s.textures[7], texture);
  assert.equal(texture._render_target_valid, true);
  assert.equal(texture._texture_upload_width, 2);
  assert.equal(s._invalid_texture_upload_ids.has(7), false);
  assert.equal(s.gl.calls.images.length, 2);
});

test("allocation errors, read by the deferred check, delete new objects, invalidate existing ones, and recover", () => {
  const fresh = subject();
  new Uint8Array(fresh.memory.buffer, 4, 2).fill(1);
  fresh.gl.next_error = 77;
  fresh.FromWasmAllocTextureImage2D_Ru8(upload_args(3, 1, 1, 4, 1));
  // No device query where the allocation happens: the check reads it later.
  assert.equal(fresh.gl.calls.get_errors, 0);
  assert.equal(fresh.check_allocations(true), 77);
  assert.equal(fresh.textures[3], undefined);
  assert.equal(fresh.gl.calls.deleted.length, 1);
  assert.equal(fresh._invalid_texture_upload_ids.has(3), true);
  fresh.FromWasmAllocTextureImage2D_Ru8(upload_args(3, 1, 1, 4, 1));
  assert.equal(fresh.textures[3]._render_target_valid, true);

  const existing = subject();
  new Uint8Array(existing.memory.buffer, 4, 2).fill(1);
  existing.FromWasmAllocTextureImage2D_Ru8(upload_args(4, 1, 1, 4, 1));
  const texture = existing.textures[4];
  existing.check_allocations(true);
  existing.gl.next_error = 91;
  existing.FromWasmAllocTextureImage2D_Ru8(upload_args(4, 2, 1, 4, 2));
  existing.check_allocations(true);
  assert.equal(existing.textures[4], texture);
  assert.equal(texture._render_target_valid, false);
  assert.equal(existing.gl.calls.deleted.length, 0);
  existing.FromWasmAllocTextureImage2D_Ru8(upload_args(4, 2, 1, 4, 2));
  assert.equal(texture._render_target_valid, true);
});

test("createTexture null/throw and R8 exceptions fail closed with alignment restored", () => {
  for (const mode of ["create_null", "create_throws"]) {
    const s = subject();
    new Uint8Array(s.memory.buffer, 4, 1).fill(1);
    s.gl[mode] = true;
    assert.doesNotThrow(() => {
      s.FromWasmAllocTextureImage2D_Ru8(upload_args(5, 1, 1, 4, 1));
    });
    assert.equal(s.textures[5], undefined);
    assert.equal(s._invalid_texture_upload_ids.has(5), true);
  }

  const failed_image = subject();
  new Uint8Array(failed_image.memory.buffer, 4, 3).fill(1);
  failed_image.gl.image_throws = true;
  failed_image.FromWasmAllocTextureImage2D_Ru8(upload_args(6, 3, 1, 4, 3));
  assert.deepEqual(failed_image.gl.calls.pixel_store, [
    [failed_image.gl.UNPACK_ALIGNMENT, 1],
    [failed_image.gl.UNPACK_ALIGNMENT, 4],
  ]);
  assert.equal(failed_image.gl.calls.deleted.length, 1);

  const failed_update = subject();
  new Uint8Array(failed_update.memory.buffer, 4, 3).fill(1);
  failed_update.FromWasmAllocTextureImage2D_Ru8(upload_args(7, 3, 1, 4, 3));
  failed_update.gl.sub_image_throws = true;
  failed_update.FromWasmAllocTextureImage2D_Ru8(upload_args(7, 3, 1, 4, 3));
  assert.deepEqual(failed_update.gl.calls.pixel_store.slice(-2), [
    [failed_update.gl.UNPACK_ALIGNMENT, 1],
    [failed_update.gl.UNPACK_ALIGNMENT, 4],
  ]);
  assert.equal(failed_update.textures[7]._render_target_valid, false);
});

test("32-bit float images take a linear sampler only with OES_texture_float_linear", () => {
  for (const float_linear of [false, true]) {
    const s = subject();
    s.float_linear = float_linear;
    s.FromWasmAllocTextureImage2D_Rf32(upload_args(1, 1, 1, 4, 1));
    s.FromWasmAllocTextureImage2D_RGBAf32(upload_args(2, 1, 1, 4, 4));
    s.FromWasmAllocTextureImage2D_Ru8(upload_args(3, 1, 1, 4, 1));
    assert.deepEqual([1, 2, 3].map((id) => s.textures[id]._filterable), [float_linear, float_linear, true]);
  }
});

test("same-size updates use sub-images without new allocation or device queries", () => {
  const variants = [
    ["FromWasmAllocTextureImage2D_BGRAu8_32", upload_args(1, 1, 1, 4, 1), 1],
    ["FromWasmAllocTextureImage2D_Ru8", upload_args(2, 3, 1, 4, 3), 1],
    ["FromWasmAllocTextureImage2D_Rf32", upload_args(6, 3, 1, 4, 3), 1],
    ["FromWasmAllocTextureImage2D_RGBAf32", upload_args(3, 1, 1, 4, 4), 1],
    ["FromWasmAllocTextureCube_BGRAu8_32", upload_args(4, 1, 1, 4, 6), 6],
    // The first rect has no texture to go into, so the whole image allocates one.
    ["FromWasmUpdateTextureRect_BGRAu8_32", rect_args(5, 1, 1, 0, 0, 1, 1, 4, 1), 1],
    ["FromWasmUpdateTextureRect_f32", { ...rect_args(7, 1, 1, 0, 0, 1, 1, 4, 4), channels: 4 }, 1],
  ];
  for (const [method, args, upload_count] of variants) {
    const s = subject();
    s[method](args);
    s[method](args);
    assert.equal(s.gl.calls.create, 1);
    assert.equal(s.gl.calls.images.length, upload_count);
    assert.equal(s.gl.calls.sub_images.length, upload_count);
    // The allocation's check is deferred; the update adds none.
    assert.equal(s.gl.calls.get_errors, 0);
    s.check_allocations(true);
    assert.equal(s.gl.calls.get_errors, 1);
    assert.equal(s.gl.calls.get_parameters, 0);
  }
});

test("BGRA rect updates swizzle only the rect into the texture's storage", () => {
  const s = subject();
  new Uint32Array(s.memory.buffer, 4, 6).set([
    0x01020304, 0x11121314, 0x21222324,
    0x31323334, 0x41424344, 0x51525354,
  ]);
  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(8, 3, 2, 4, 6));
  const texture = s.textures[8];
  s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(8, 3, 2, 1, 0, 2, 2, 4, 6));
  assert.equal(s.textures[8], texture);
  assert.equal(texture._render_target_valid, true);
  assert.equal(s.gl.calls.create, 1);
  assert.equal(s.gl.calls.images.length, 1);
  assert.equal(s.gl.calls.sub_images.length, 1);
  assert.deepEqual(s.gl.calls.binds.at(-1), [s.gl.TEXTURE_2D, texture]);
  const update = s.gl.calls.sub_images[0];
  assert.deepEqual(update.slice(0, 8), [
    s.gl.TEXTURE_2D, 0, 1, 0, 2, 2, s.gl.RGBA, s.gl.UNSIGNED_BYTE,
  ]);
  assert.deepEqual([...update[8]], [
    0x12, 0x13, 0x14, 0x11, 0x22, 0x23, 0x24, 0x21,
    0x42, 0x43, 0x44, 0x41, 0x52, 0x53, 0x54, 0x51,
  ]);

  // A lost context drops it like every other GL command.
  s.webgl_context_lost = true;
  s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(8, 3, 2, 1, 0, 2, 2, 4, 6));
  assert.equal(s.gl.calls.sub_images.length, 1);
});

test("float rect updates read the rect where it lies in the image", () => {
  for (const [channels, allocate, format] of [
    [1, "FromWasmAllocTextureImage2D_Rf32", "RED"],
    [4, "FromWasmAllocTextureImage2D_RGBAf32", "RGBA"],
  ]) {
    const s = subject();
    const rect = { ...rect_args(8, 3, 2, 1, 1, 2, 1, 4, 6 * channels), channels };
    s[allocate](upload_args(8, 3, 2, 4, 6 * channels));
    s.FromWasmUpdateTextureRect_f32(rect);
    assert.deepEqual([s.gl.calls.images.length, s.gl.calls.sub_images.length], [1, 1]);
    const update = s.gl.calls.sub_images[0];
    assert.deepEqual(update.slice(0, 8), [s.gl.TEXTURE_2D, 0, 1, 1, 2, 1, s.gl[format], s.gl.FLOAT]);
    assert.deepEqual([update[8].length, update[9]], [6 * channels, 4 * channels]);
    assert.deepEqual(s.gl.calls.pixel_store, [[s.gl.UNPACK_ROW_LENGTH, 3], [s.gl.UNPACK_ROW_LENGTH, 0]]);

    // Another size, or a rect outside the image: all of it goes up.
    s.FromWasmUpdateTextureRect_f32({ ...rect, image_height: 1, y: 0, data: { ptr: 4, len: 3 * channels } });
    s.FromWasmUpdateTextureRect_f32({ ...rect, image_height: 1, data: { ptr: 4, len: 3 * channels } });
    assert.deepEqual([s.gl.calls.images.length, s.gl.calls.sub_images.length], [2, 2]);
    assert.equal(s.gl.calls.sub_images[1][5], 1);
  }
});

test("BGRA rect updates send the whole image when the texture can't take just the rect", () => {
  const fill = (s) => new Uint32Array(s.memory.buffer, 4, 6).fill(0xff102030);
  const rect = rect_args(10, 3, 2, 1, 1, 1, 1, 4, 6);

  // Nothing on the GPU yet.
  const fresh = subject();
  fill(fresh);
  fresh.FromWasmUpdateTextureRect_BGRAu8_32(rect);
  assert.equal(fresh.gl.calls.images.length, 1);
  assert.deepEqual(fresh.gl.calls.images[0].slice(3, 5), [3, 2]);
  assert.equal(fresh.gl.calls.sub_images.length, 0);
  assert.equal(fresh.textures[10]._texture_upload_format, "bgra8");

  // The image changed size since its last upload.
  const resized = subject();
  fill(resized);
  resized.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(10, 3, 1, 4, 3));
  resized.FromWasmUpdateTextureRect_BGRAu8_32(rect);
  assert.equal(resized.gl.calls.images.length, 2);
  assert.deepEqual(resized.gl.calls.images[1].slice(3, 5), [3, 2]);
  assert.equal(resized.gl.calls.sub_images.length, 0);

  // Its last upload was rejected, so what the texture holds is stale.
  const poisoned = subject();
  fill(poisoned);
  poisoned.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(10, 3, 2, 4, 6));
  poisoned.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(10, 3, 2, 4, 5));
  assert.equal(poisoned.textures[10]._render_target_valid, false);
  poisoned.FromWasmUpdateTextureRect_BGRAu8_32(rect);
  assert.equal(poisoned.gl.calls.images.length, 2);
  assert.equal(poisoned.gl.calls.sub_images.length, 0);
  assert.equal(poisoned.textures[10]._render_target_valid, true);
  assert.equal(poisoned._invalid_texture_upload_ids.has(10), false);

  // A render pass drew into it.
  const rendered = subject();
  fill(rendered);
  rendered.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(10, 3, 2, 4, 6));
  rendered.FromWasmBeginRenderTexture(render_target_args(10, 3, 2));
  assert.equal(rendered.gl.calls.images.length, 2);
  rendered.FromWasmUpdateTextureRect_BGRAu8_32(rect);
  assert.equal(rendered.gl.calls.images.length, 3);
  assert.equal(rendered.gl.calls.sub_images.length, 0);
  assert.equal(rendered.textures[10]._texture_upload_format, "bgra8");
  assert.equal(rendered.textures[10]._width, undefined);

  // The rect isn't a nonempty part of the image.
  for (const [x, y, width, height] of [[2, 0, 2, 1], [0, 2, 1, 1], [0, 0, 0, 1], [-1, 0, 1, 1]]) {
    const s = subject();
    fill(s);
    s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(10, 3, 2, 4, 6));
    s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(10, 3, 2, x, y, width, height, 4, 6));
    assert.equal(s.gl.calls.images.length, 1);
    assert.equal(s.gl.calls.sub_images.length, 1);
    assert.deepEqual(s.gl.calls.sub_images[0].slice(2, 6), [0, 0, 3, 2]);
  }
});

test("a rect upload that throws fails closed and the next rect sends the whole image", () => {
  const s = subject();
  new Uint32Array(s.memory.buffer, 4, 6).fill(0xff102030);
  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(11, 3, 2, 4, 6));
  const texture = s.textures[11];
  s.gl.sub_image_throws = true;
  assert.doesNotThrow(() => {
    s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(11, 3, 2, 0, 0, 1, 1, 4, 6));
  });
  assert.equal(texture._render_target_valid, false);
  assert.equal(s._invalid_texture_upload_ids.has(11), true);

  s.gl.sub_image_throws = false;
  s.FromWasmUpdateTextureRect_BGRAu8_32(rect_args(11, 3, 2, 0, 0, 1, 1, 4, 6));
  assert.equal(s.textures[11], texture);
  assert.equal(texture._render_target_valid, true);
  assert.equal(s._invalid_texture_upload_ids.has(11), false);
  assert.equal(s.gl.calls.images.length, 2);
});

test("2D/cube target switches replace transactionally and invalidate stale FBO identity", () => {
  const s = subject();
  new Uint32Array(s.memory.buffer, 4, 6).fill(0xff001122);
  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(9, 1, 1, 4, 1));
  const old_2d = s.textures[9];
  const framebuffer = {
    _color_attachments: [old_2d],
    _depth_attachment: null,
  };
  s.framebuffers.push(framebuffer);
  s.active_render_target_textures.add(old_2d);

  s.FromWasmAllocTextureCube_BGRAu8_32(upload_args(9, 1, 1, 4, 6));
  const cube = s.textures[9];
  assert.notEqual(cube, old_2d);
  assert.equal(cube._texture_target, s.gl.TEXTURE_CUBE_MAP);
  assert.equal(cube._render_target_valid, true);
  assert.equal(old_2d._render_target_valid, false);
  assert.deepEqual(s.gl.calls.deleted, [old_2d]);
  assert.equal(framebuffer._color_attachments, undefined);
  assert.equal(s.active_render_target_textures.size, 0);
  assert.equal(s.render_target_rejected, true);

  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(9, 1, 1, 4, 1));
  assert.notEqual(s.textures[9], cube);
  assert.equal(s.textures[9]._texture_target, s.gl.TEXTURE_2D);
  assert.deepEqual(s.gl.calls.deleted, [old_2d, cube]);
});

test("image and render-target writers force each other to restore storage", () => {
  const s = subject();
  new Float32Array(s.memory.buffer, 4, 8).fill(1);

  s.FromWasmAllocTextureImage2D_RGBAf32(upload_args(10, 2, 1, 4, 8));
  const texture = s.textures[10];
  s.FromWasmBeginRenderTexture(render_target_args(10, 2, 1));

  assert.equal(s.gl.calls.images.length, 2);
  assert.equal(s.gl.calls.images[1][2], s.gl.RGBA);
  assert.equal(texture._texture_upload_format, undefined);
  assert.equal(texture._texture_target, s.gl.TEXTURE_2D);
  assert.equal(s.gl.calls.framebuffer_status, 1);

  s.FromWasmAllocTextureImage2D_RGBAf32(upload_args(10, 2, 1, 4, 8));
  assert.equal(s.gl.calls.images.length, 3);
  assert.equal(s.gl.calls.sub_images.length, 0);
  assert.equal(s.gl.calls.images[2][2], s.gl.RGBA32F);
  assert.equal(texture._width, undefined);
  assert.equal(s.framebuffers[1]._color_attachments, undefined);

  s.FromWasmBeginRenderTexture(render_target_args(10, 2, 1));
  assert.equal(s.gl.calls.images.length, 4);
  assert.equal(s.gl.calls.images[3][2], s.gl.RGBA);
  assert.equal(s.gl.calls.framebuffer_status, 2);
});

test("a successful render target recovers an id rejected by image admission", () => {
  const s = subject();
  s.FromWasmAllocTextureImage2D_Ru8(upload_args(11, 2, 1, 4, 1));
  assert.equal(s._invalid_texture_upload_ids.has(11), true);

  s.FromWasmBeginRenderTexture(render_target_args(11, 2, 1));
  assert.equal(s.render_target_rejected, false);
  assert.equal(s._invalid_texture_upload_ids.has(11), false);
  assert.equal(s.textures[11]._render_target_valid, true);
  assert.equal(s.textures[11]._texture_target, s.gl.TEXTURE_2D);
});

test("render targets reject cube ids before an incompatible texture bind", () => {
  const s = subject();
  new Uint32Array(s.memory.buffer, 4, 6).fill(0xff001122);
  s.FromWasmAllocTextureCube_BGRAu8_32(upload_args(12, 1, 1, 4, 6));
  const texture_bind_count = s.gl.calls.binds.length;

  s.FromWasmBeginRenderTexture(render_target_args(12, 1, 1));
  assert.equal(s.render_target_rejected, true);
  assert.equal(s.gl.calls.binds.length, texture_bind_count);
  assert.equal(s.gl.calls.framebuffers, 0);
});

test("video replaces poster storage, recovers its id, and forces the next image allocation", () => {
  const s = subject();
  new Uint32Array(s.memory.buffer, 4, 2).fill(0xff001122);
  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(13, 1, 1, 4, 1));
  const texture = s.textures[13];
  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(13, 2, 1, 4, 1));
  assert.equal(s._invalid_texture_upload_ids.has(13), true);

  s.video_players.demo = {
    playing: true,
    texture_id: 13,
    texture_initialized: false,
    video: { readyState: 2, currentTime: 0, videoWidth: 1, videoHeight: 1 },
    video_id_lo: 1,
    video_id_hi: 0,
  };
  s.update_video_textures();
  assert.equal(texture._texture_target, s.gl.TEXTURE_2D);
  assert.equal(texture._texture_upload_width, 1);
  assert.equal(texture._texture_upload_height, 1);
  assert.equal(texture._texture_upload_format, "video-rgba8");
  assert.equal(texture._render_target_valid, true);
  assert.equal(s._invalid_texture_upload_ids.has(13), false);

  s.FromWasmBeginRenderTexture(render_target_args(13, 1, 1));
  assert.equal(texture._texture_upload_format, undefined);
  s.update_video_textures();
  assert.equal(texture._texture_upload_format, "video-rgba8");

  s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(13, 1, 1, 4, 1));
  assert.equal(s.gl.calls.images.length, 5);
  assert.equal(s.gl.calls.sub_images.length, 0);
});

test("video dimensions are admitted before GL and cached storage uses sub-images", () => {
  const oversized = subject();
  let oversized_updates = 0;
  oversized.to_wasm.ToWasmVideoTextureUpdated = () => oversized_updates++;
  oversized.video_players.demo = {
    playing: true,
    texture_id: 20,
    texture_initialized: false,
    video: {
      readyState: 2,
      currentTime: 0,
      // Over the device's MAX_TEXTURE_SIZE (8192 in this subject).
      videoWidth: 8193,
      videoHeight: 8193,
    },
    video_id_lo: 1,
    video_id_hi: 0,
  };
  oversized.update_video_textures();
  assert.equal(oversized.gl.calls.create, 0);
  assert.equal(oversized.gl.calls.binds.length, 0);
  assert.equal(oversized.gl.calls.images.length, 0);
  assert.equal(oversized.gl.calls.get_errors, 0);
  assert.equal(oversized.gl.calls.get_parameters, 0);
  assert.equal(oversized_updates, 0);

  const s = subject();
  let updates = 0;
  s.to_wasm.ToWasmVideoTextureUpdated = () => updates++;
  const video = {
    readyState: 2,
    currentTime: 0,
    videoWidth: 0,
    videoHeight: 0,
  };
  s.video_players.demo = {
    playing: true,
    texture_id: 21,
    texture_initialized: false,
    video,
    video_id_lo: 1,
    video_id_hi: 0,
  };
  s.update_video_textures();
  assert.equal(s.gl.calls.create, 0);
  assert.equal(s._texture_upload_reports.size, 0);

  video.videoWidth = -1;
  video.videoHeight = 2160;
  s.update_video_textures();
  assert.equal(s.gl.calls.create, 0);
  assert.equal(s._invalid_texture_upload_ids.has(21), true);
  assert.equal(updates, 0);

  video.videoWidth = 3840;
  s.update_video_textures();
  assert.equal(s.gl.calls.create, 1);
  assert.equal(s.gl.calls.images.length, 1);
  assert.equal(s.gl.calls.sub_images.length, 0);
  assert.equal(s.gl.calls.get_errors, 0);
  s.check_allocations(true);
  assert.equal(s.gl.calls.get_errors, 1);
  assert.equal(s.gl.calls.get_parameters, 0);
  assert.equal(s._invalid_texture_upload_ids.has(21), false);
  assert.equal(updates, 1);

  s.update_video_textures();
  assert.equal(s.gl.calls.create, 1);
  assert.equal(s.gl.calls.images.length, 1);
  assert.equal(s.gl.calls.sub_images.length, 1);
  s.check_allocations(true);
  assert.equal(s.gl.calls.get_errors, 1);
  assert.equal(s.gl.calls.get_parameters, 0);
  assert.equal(updates, 2);

  video.videoWidth = 1920;
  video.videoHeight = 1080;
  s.update_video_textures();
  assert.equal(s.gl.calls.images.length, 2);
  assert.equal(s.gl.calls.sub_images.length, 1);
  s.check_allocations(true);
  assert.equal(s.gl.calls.get_errors, 2);
  assert.equal(updates, 3);
});

test("video createTexture exceptions fail closed and can recover", () => {
  const s = subject();
  let updates = 0;
  s.to_wasm.ToWasmVideoTextureUpdated = () => updates++;
  s.video_players.demo = {
    playing: true,
    texture_id: 22,
    texture_initialized: false,
    video: {
      readyState: 2,
      currentTime: 0,
      videoWidth: 1280,
      videoHeight: 720,
    },
    video_id_lo: 1,
    video_id_hi: 0,
  };
  s.gl.create_throws = true;
  assert.doesNotThrow(() => s.update_video_textures());
  assert.equal(s.textures[22], undefined);
  assert.equal(s._invalid_texture_upload_ids.has(22), true);
  assert.equal(updates, 0);

  s.gl.create_throws = false;
  s.update_video_textures();
  assert.equal(s.textures[22]._render_target_valid, true);
  assert.equal(s._invalid_texture_upload_ids.has(22), false);
  assert.equal(updates, 1);
});

test("diagnostics are deduplicated by fault class", () => {
  const s = subject();
  const args = upload_args(1, 0, 1, 4, 1);
  s.FromWasmAllocTextureImage2D_BGRAu8_32(args);
  s.FromWasmAllocTextureImage2D_BGRAu8_32(args);
  assert.deepEqual([...s._texture_upload_reports], ["invalid-dimensions"]);
});

test("allocation checks wait for an idle GPU or run at most every two seconds", () => {
  const s = subject();
  new Uint8Array(s.memory.buffer, 4, 2).fill(1);
  s.FromWasmAllocTextureImage2D_Ru8(upload_args(3, 1, 1, 4, 1));
  // The GPU is busy and the allocation is new: no query yet.
  s.check_allocations(false, false);
  assert.equal(s.gl.calls.get_errors, 0);
  // Idle: one query for everything allocated.
  s.check_allocations(false, true);
  assert.equal(s.gl.calls.get_errors, 1);
  // Nothing allocated since: no query even when idle.
  s.check_allocations(false, true);
  assert.equal(s.gl.calls.get_errors, 1);
  // Busy for over two seconds since an allocation: it is checked anyway.
  s.FromWasmAllocTextureImage2D_Ru8(upload_args(4, 1, 1, 4, 1));
  s.pending_allocation_since = performance.now() - 2500;
  s.check_allocations(false, false);
  assert.equal(s.gl.calls.get_errors, 2);
});

test("mip textures get a full chain from generateMipmap and regenerate on every upload", () => {
  const s = subject();
  const gl = s.gl;
  const max_level = () => gl.calls.parameters.filter(([, key]) => key === gl.TEXTURE_MAX_LEVEL).map(([, , value]) => value);
  const min_filter = () => gl.calls.parameters.filter(([, key]) => key === gl.TEXTURE_MIN_FILTER).map(([, , value]) => value);

  s.FromWasmAllocTextureImage2D_BGRAu8_32({ ...upload_args(1, 4, 2, 4, 8), generate_mipmaps: true });
  assert.deepEqual(max_level(), [2], "4x2 has three levels");
  assert.deepEqual(min_filter(), [gl.LINEAR_MIPMAP_LINEAR]);
  assert.deepEqual(gl.calls.mipmaps, [gl.TEXTURE_2D]);
  assert.equal(gl.calls.images.length, 1);

  s.FromWasmAllocTextureImage2D_BGRAu8_32({ ...upload_args(1, 4, 2, 4, 8), generate_mipmaps: true });
  assert.equal(gl.calls.images.length, 1, "the same size uploads in place");
  assert.equal(gl.calls.sub_images.length, 1);
  assert.deepEqual(gl.calls.mipmaps, [gl.TEXTURE_2D, gl.TEXTURE_2D], "a re-upload rebuilds the chain");
  assert.deepEqual(max_level(), [2, 2]);

  s.FromWasmAllocTextureImage2D_BGRAu8_32({ ...upload_args(1, 4, 2, 4, 8), generate_mipmaps: false });
  assert.equal(gl.calls.images.length, 2, "losing the chain reallocates");
  assert.deepEqual(max_level(), [2, 2, 0]);
  assert.equal(min_filter().at(-1), gl.LINEAR);
  assert.equal(gl.calls.mipmaps.length, 2);

  s.FromWasmAllocTextureImage2D_BGRAu8_32({ ...upload_args(2, 4, 2, 4, 8) });
  assert.deepEqual(max_level().at(-1), 0);
  assert.equal(gl.calls.mipmaps.length, 2, "a plain texture never generates mips");

  s.FromWasmAllocTextureImage2D_BGRAu8_32({ ...upload_args(3, 1, 1, 4, 1), generate_mipmaps: true });
  assert.equal(max_level().at(-1), 0, "one texel is one level");
});

test("mip array textures generate the chain on the array target", () => {
  const s = subject();
  const gl = s.gl;
  gl.texImage3D = (...args) => gl.calls.images.push(args);
  gl.texSubImage3D = (...args) => gl.calls.sub_images.push(args);
  s.FromWasmAllocTextureArray_BGRAu8_32({ ...upload_args(5, 4, 4, 4, 48), layers: 3, generate_mipmaps: true });
  const level = () => gl.calls.parameters.filter(([, key]) => key === gl.TEXTURE_MAX_LEVEL).map(([, , value]) => value);
  assert.deepEqual(level(), [2]);
  assert.deepEqual(gl.calls.mipmaps, [gl.TEXTURE_2D_ARRAY]);
  s.FromWasmAllocTextureArray_BGRAu8_32({ ...upload_args(5, 4, 4, 4, 48), layers: 3, generate_mipmaps: true });
  assert.equal(gl.calls.sub_images.length, 1);
  assert.deepEqual(gl.calls.mipmaps, [gl.TEXTURE_2D_ARRAY, gl.TEXTURE_2D_ARRAY]);
  s.FromWasmAllocTextureArray_BGRAu8_32({ ...upload_args(6, 4, 4, 4, 48), layers: 3 });
  assert.equal(level().at(-1), 0);
  assert.equal(gl.calls.mipmaps.length, 2);
});

test("a second identical render pass begin attaches and selects nothing again", () => {
  const s = subject();
  const gl = s.gl;
  let attached = 0;
  let draw_buffers = 0;
  gl.framebufferTexture2D = () => { attached++; };
  gl.drawBuffers = () => { draw_buffers++; };
  const args = {
    ...render_target_args(1, 4, 4),
    depth_target: { attached: true, texture_id: 2, init_only: false, clear_depth: 1 },
  };
  gl.DEPTH24_STENCIL8 = 31;
  s.FromWasmBeginRenderTexture(args);
  assert.equal(attached, 2, "color and depth attach on first use");
  s.FromWasmBeginRenderTexture(args);
  assert.equal(attached, 2);
  assert.equal(draw_buffers, 0);

  s.FromWasmBeginRenderTexture({ ...args, depth_target: { attached: false } });
  assert.equal(attached, 3, "a depth detach is a change");
  s.FromWasmBeginRenderTexture({ ...args, depth_target: { attached: false } });
  assert.equal(attached, 3);

  s.FromWasmBeginRenderTexture(args);
  assert.equal(attached, 4, "re-attaching depth is a change");
  s.FromWasmBeginRenderTexture(render_target_args(3, 4, 4));
  assert.equal(attached, 6, "another color texture and a depth detach");
  s.FromWasmBeginRenderTexture(render_target_args(3, 4, 4));
  assert.equal(attached, 6);
});

test("a failed pass begin re-attaches everything on the next one", () => {
  const s = subject();
  const gl = s.gl;
  let attached = 0;
  gl.framebufferTexture2D = () => { attached++; };
  const args = render_target_args(1, 4, 4);
  s.FromWasmBeginRenderTexture(args);
  assert.equal(attached, 2);
  gl.texImage2D = () => { throw new Error("allocation failed"); };
  s.FromWasmBeginRenderTexture({ ...args, width: 8, color_targets: [{ ...args.color_targets[0], texture_id: 9 }] });
  assert.equal(s.render_target_rejected, true);
  gl.texImage2D = () => {};
  s.FromWasmBeginRenderTexture(args);
  assert.equal(attached, 4, "the attachments after a failure are unknown");
});

test("only scratch color attachments are invalidated, after their pass, while its framebuffer is bound", () => {
  const s = subject();
  const gl = s.gl;
  const events = [];
  gl.invalidateFramebuffer = (target, list) => events.push(["invalidate", target, list]);
  gl.bindFramebuffer = (target, fb) => events.push(["bind", fb && fb.id]);
  const plain = render_target_args(1, 4, 4, 1);
  const scratch = {
    ...render_target_args(2, 4, 4, 2),
    depth_target: { attached: true, texture_id: 3, init_only: false, clear_depth: 1 },
    color_scratch: true,
  };
  s.FromWasmBeginRenderTexture(plain);
  s.FromWasmBeginRenderTexture(scratch);
  assert.deepEqual(events.filter(([kind]) => kind === "invalidate"), []);
  s.FromWasmBeginRenderTexture(plain);
  assert.deepEqual(events.filter(([kind]) => kind === "invalidate"), [["invalidate", gl.FRAMEBUFFER, [gl.COLOR_ATTACHMENT0]]]);
  const at = events.findIndex(([kind]) => kind === "invalidate");
  assert.deepEqual(events[at - 1], ["bind", "framebuffer-2"], "the scratch pass's framebuffer is still bound");
  s.FromWasmBeginRenderTexture(plain);
  assert.equal(events.filter(([kind]) => kind === "invalidate").length, 1, "each pass is discarded once");

  s.FromWasmBeginRenderTexture(scratch);
  delete gl.invalidateFramebuffer;
  assert.doesNotThrow(() => s.FromWasmBeginRenderTexture(plain));
});

const BC7 = 0x8e8c, BC5 = 0x8dbd, ASTC = 0x93b0;

function compressed_subject(formats = [BC7, BC5, ASTC]) {
  const s = subject(8192);
  s.webgl_limits.max_array_texture_layers = 256;
  s.compressed_formats = formats;
  return s;
}

test("a compressed chain goes up block for block down to 1x1", () => {
  const s = compressed_subject();
  const gl = s.gl;
  // 12x20, 6x10, 3x5, 1x2, 1x1: 15, 6, 2, 1, 1 blocks.
  const image = { ...upload_args(1, 12, 20, 32, 400), format: 0, mip_levels: 5 };
  s.FromWasmAllocTextureCompressed2D(image);
  assert.deepEqual(gl.calls.storage, [[gl.TEXTURE_2D, 5, BC7, 12, 20]]);
  assert.deepEqual(gl.calls.blocks.map(([target, level, x, y, w, h, format, , at, len]) => [target, level, x, y, w, h, format, at, len]), [
    [gl.TEXTURE_2D, 0, 0, 0, 12, 20, BC7, 0, 240],
    [gl.TEXTURE_2D, 1, 0, 0, 6, 10, BC7, 240, 96],
    [gl.TEXTURE_2D, 2, 0, 0, 3, 5, BC7, 336, 32],
    [gl.TEXTURE_2D, 3, 0, 0, 1, 2, BC7, 368, 16],
    [gl.TEXTURE_2D, 4, 0, 0, 1, 1, BC7, 384, 16],
  ]);
  const view = gl.calls.blocks[0][7];
  assert.deepEqual([view.buffer === s.memory.buffer, view.byteOffset, view.length], [true, 32, 400], "read in place");
  const parameter = (key) => gl.calls.parameters.filter(p => p[1] === key).map(p => p[2]);
  assert.deepEqual(parameter(gl.TEXTURE_MAX_LEVEL), [4]);
  assert.deepEqual(parameter(gl.TEXTURE_MIN_FILTER), [gl.LINEAR_MIPMAP_LINEAR]);
  assert.deepEqual(parameter(gl.TEXTURE_WRAP_S), [gl.CLAMP_TO_EDGE]);
  assert.equal(gl.calls.mipmaps.length, 0);
  assert.equal(s.textures[1]._filterable, true);

  // One level (levels asked past the chain are cut to it) filters without mips.
  s.FromWasmAllocTextureCompressed2D({ ...upload_args(2, 4, 4, 32, 16), format: 1, mip_levels: 1 });
  assert.deepEqual(gl.calls.storage.at(-1), [gl.TEXTURE_2D, 1, BC5, 4, 4]);
  assert.equal(parameter(gl.TEXTURE_MIN_FILTER).at(-1), gl.LINEAR);
  s.FromWasmAllocTextureCompressed2D({ ...upload_args(3, 4, 4, 32, 48), format: 2, mip_levels: 9 });
  assert.deepEqual(gl.calls.storage.at(-1), [gl.TEXTURE_2D, 3, ASTC, 4, 4]);
});

test("a compressed array reads each layer's levels from its layer-major chain", () => {
  const s = compressed_subject();
  const gl = s.gl;
  // 8x4 and 4x2 (2 and 1 blocks) of three layers, each layer's chain 48 bytes.
  s.FromWasmAllocTextureCompressedArray({ ...upload_args(1, 8, 4, 16, 144), layers: 3, format: 2, mip_levels: 2 });
  assert.deepEqual(gl.calls.storage, [[gl.TEXTURE_2D_ARRAY, 2, ASTC, 8, 4, 3]]);
  assert.deepEqual(gl.calls.blocks.map(([target, level, , , layer, w, h, depth, format, , at, len]) => [target, level, layer, w, h, depth, format, at, len]), [
    [gl.TEXTURE_2D_ARRAY, 0, 0, 8, 4, 1, ASTC, 0, 32],
    [gl.TEXTURE_2D_ARRAY, 1, 0, 4, 2, 1, ASTC, 32, 16],
    [gl.TEXTURE_2D_ARRAY, 0, 1, 8, 4, 1, ASTC, 48, 32],
    [gl.TEXTURE_2D_ARRAY, 1, 1, 4, 2, 1, ASTC, 80, 16],
    [gl.TEXTURE_2D_ARRAY, 0, 2, 8, 4, 1, ASTC, 96, 32],
    [gl.TEXTURE_2D_ARRAY, 1, 2, 4, 2, 1, ASTC, 128, 16],
  ]);
  assert.equal(s.textures[1]._texture_target, gl.TEXTURE_2D_ARRAY);
  // One layer is an array too.
  s.FromWasmAllocTextureCompressedArray({ ...upload_args(2, 4, 4, 16, 16), layers: 1, format: 0, mip_levels: 1 });
  assert.equal(s.textures[2]._texture_target, gl.TEXTURE_2D_ARRAY);
});

test("immutable compressed storage updates in place and is replaced by any other image", () => {
  const s = compressed_subject();
  const gl = s.gl;
  const image = { ...upload_args(1, 8, 8, 16, 64), format: 0, mip_levels: 1 };
  s.FromWasmAllocTextureCompressed2D(image);
  const first = s.textures[1];
  s.FromWasmAllocTextureCompressed2D(image);
  assert.equal(s.textures[1], first);
  assert.deepEqual([gl.calls.storage.length, gl.calls.blocks.length], [1, 2]);

  // Another size, format, level count, target or kind of image: a new object each time.
  const writers = [
    () => s.FromWasmAllocTextureCompressed2D({ ...image, width: 4 }),
    () => s.FromWasmAllocTextureCompressed2D({ ...image, width: 4, format: 2 }),
    () => s.FromWasmAllocTextureCompressed2D({ ...image, width: 4, format: 2, mip_levels: 2 }),
    () => s.FromWasmAllocTextureCompressedArray({ ...image, layers: 1 }),
    () => s.FromWasmAllocTextureImage2D_BGRAu8_32(upload_args(1, 2, 2, 16, 4)),
    () => s.FromWasmAllocTextureCompressed2D(image),
    () => s.FromWasmBeginRenderTexture(render_target_args(1, 8, 8)),
    () => s.FromWasmAllocTextureCompressed2D(image),
  ];
  for (const write of writers) {
    const old = s.textures[1];
    write();
    assert.notEqual(s.textures[1], old);
    assert.equal(gl.calls.deleted.at(-1), old);
    assert.equal(s.textures[1]._render_target_valid, true);
  }
  assert.equal(gl.calls.deleted.length, writers.length);
});

test("compressed uploads the context or the data cannot serve are rejected before any GL call", () => {
  const image = { ...upload_args(1, 8, 8, 16, 64), format: 0, mip_levels: 1 };
  const cases = [
    [{ ...image }, [null, BC5, ASTC]],
    [{ ...image, format: 3 }],
    [{ ...image, width: 6 }],
    [{ ...image, mip_levels: 2 }],
    [{ ...image, width: 0 }],
    [{ ...image, width: 16384 }],
    [{ ...image, data: { ptr: 8160, len: 64 } }],
  ];
  for (const [args, formats] of cases) {
    const s = compressed_subject(formats);
    s.FromWasmAllocTextureCompressed2D(args);
    assert.deepEqual([s.gl.calls.create, s.gl.calls.storage.length], [0, 0], JSON.stringify(args));
    assert.ok(s._invalid_texture_upload_ids.has(1));
  }
  for (const layers of [0, 257, undefined, 3]) {
    const s = compressed_subject();
    s.FromWasmAllocTextureCompressedArray({ ...image, width: 4, height: 4, layers });
    assert.equal(s.gl.calls.create, 0, `${layers} layers`);
  }
});
