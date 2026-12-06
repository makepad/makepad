// The wasm bridge's message bridge without the Function constructor
// (libs/wasm_bridge/src/wasm_bridge.js, `WasmBridge.load_js_message_bridge`): the app's
// generated ToWasmMsg / FromWasmMsg code becomes a module imported from a blob: URL, so it
// runs under a CSP without 'unsafe-eval' (a peer-shipped app's sandboxed frame).
//
// wasm_bridge.js lies outside this package's folder, which the page runner (libs/web_test)
// serves alone, so there the test is skipped; `node --test` runs it, once with the Function
// constructor and eval poisoned and once more under V8's own refusal
// (--disallow-code-generation-from-strings, what a CSP without 'unsafe-eval' does). Node
// imports no blob: URL, so under Node the blob's source goes to the import as a data: URL.

const harness = await import("makepad-web-test").catch(() => null);
const { test } = harness ?? await import("node:test");
const assert = harness ? harness.assert : (await import("node:assert/strict")).default;
const is_node = typeof process !== "undefined" && !!(process.versions && process.versions.node);
const bridge_url = new URL("../../../../libs/wasm_bridge/src/wasm_bridge.js", import.meta.url);
const bridge = await import(bridge_url.href).catch(error => ({ load_error: error }));
const skip = bridge.load_error
  ? `wasm_bridge.js does not load here (${bridge.load_error && bridge.load_error.message})`
  : false;

// The app's generated bridge as `wasm_get_js_message_bridge` writes it (web.rs): an object
// of the a11y codec and the two message classes, extending the base classes it is given.
const BRIDGE_CODE = `return {
a11y: (() => {
const roles = {};
roles[1] = "button";
function decodeUpdate(bytes) { return { roles, first: bytes[0] }; }
return {decodeUpdate, roles};
})(),
ToWasmMsg:class extends ToWasmMsg{
ToWasmHostBytes(t0){
let app = this.app;
app.sent.push(t0.channel);
}
},
FromWasmMsg:class extends FromWasmMsg{
1234(){
let app = this.app;
let args = {};
app.FromWasmHostBytes(args);
}
}
}`;

// A wasm instance as far as the loader reads it: its memory holding the bridge's code as a
// FromWasmMsg (capacity and length words, then the string as a length and one u32 a char).
function fake_wasm(code, wasm_app) {
  const memory = new WebAssembly.Memory({ initial: 1 });
  const ptr = 256;
  const u32 = new Uint32Array(memory.buffer);
  u32[(ptr >> 2) + 2] = code.length;
  for (let i = 0; i < code.length; i++) {
    u32[(ptr >> 2) + 3 + i] = code.charCodeAt(i);
  }
  const freed = [];
  const asked = [];
  return {
    freed,
    asked,
    _memory: memory,
    exports: {
      memory,
      wasm_get_js_message_bridge(app) {
        asked.push(app);
        return ptr;
      },
      wasm_msg_free(at) {
        freed.push(at);
      },
    },
    wasm_app,
  };
}

function poisoned() {
  throw new EvalError("code generation from strings is refused (no 'unsafe-eval')");
}

test("wasm_bridge_blob_import_under_strict_csp_node_test", { skip }, async () => {
  const { WasmBridge, ToWasmMsg, FromWasmMsg } = bridge;
  const RealFunction = Function;
  const function_prototype = RealFunction.prototype;
  const real_constructor = function_prototype.constructor;
  const real_eval = globalThis.eval;
  const real_create = URL.createObjectURL;
  const real_revoke = URL.revokeObjectURL;
  const RealBlob = globalThis.Blob;
  const created = [];
  const revoked = [];
  globalThis.Blob = class extends RealBlob {
    constructor(parts, options) {
      super(parts, options);
      this.makepad_parts = parts;
    }
  };
  URL.createObjectURL = (blob) => {
    // A browser imports the blob itself; Node gets the same source as a data: URL.
    const url = is_node
      ? "data:text/javascript;charset=utf-8," + encodeURIComponent(blob.makepad_parts.join(""))
      : real_create.call(URL, blob);
    created.push({ url, type: blob.type, source: blob.makepad_parts.join("") });
    return url;
  };
  URL.revokeObjectURL = (url) => {
    revoked.push(url);
    if (!is_node) real_revoke.call(URL, url);
  };
  globalThis.Function = poisoned;
  function_prototype.constructor = poisoned;
  globalThis.eval = poisoned;
  let loaded;
  try {
    if (is_node && process.execArgv.includes("--disallow-code-generation-from-strings")) {
      // V8 itself refuses here, as a page's CSP without 'unsafe-eval' does.
      assert.throws(() => new RealFunction("return 1"), EvalError);
    }
    const wasm = fake_wasm(BRIDGE_CODE, 7);
    loaded = await WasmBridge.load_js_message_bridge(wasm, 7);
    assert.deepEqual(wasm.asked, [7], "the bridge is asked of the app it was made for");
    assert.deepEqual(wasm.freed, [256], "the code's message is freed");
  } finally {
    globalThis.Function = RealFunction;
    function_prototype.constructor = real_constructor;
    globalThis.eval = real_eval;
    globalThis.Blob = RealBlob;
    URL.createObjectURL = real_create;
    URL.revokeObjectURL = real_revoke;
  }

  // One module, of the generated code, imported and revoked at once.
  assert.equal(created.length, 1);
  assert.equal(created[0].type, "text/javascript");
  assert.equal(created[0].source, "export default (ToWasmMsg, FromWasmMsg) => {\n" + BRIDGE_CODE + "\n}");
  assert.deepEqual(revoked, [created[0].url]);
  assert.equal(loaded.code, BRIDGE_CODE);

  // The classes extend the bridge's own and work on a host.
  const { msg_class } = loaded;
  assert.ok(msg_class.ToWasmMsg.prototype instanceof ToWasmMsg);
  assert.ok(msg_class.FromWasmMsg.prototype instanceof FromWasmMsg);
  assert.deepEqual(msg_class.a11y.decodeUpdate([9]), { roles: { 1: "button" }, first: 9 });
  const host = { sent: [], got: 0, FromWasmHostBytes() { this.got += 1; } };
  const to_wasm = Object.create(msg_class.ToWasmMsg.prototype);
  to_wasm.app = host;
  to_wasm.ToWasmHostBytes({ channel: 4 });
  assert.deepEqual(host.sent, [4]);
  const from_wasm = Object.create(msg_class.FromWasmMsg.prototype);
  from_wasm.app = host;
  from_wasm[1234]();
  assert.equal(host.got, 1);

  // A host given the resolved bridge stubs the handlers its runtime lacks, as the
  // synchronous path does.
  const subject = Object.create(WasmBridge.prototype);
  subject.use_js_message_bridge(msg_class, loaded.code);
  assert.equal(subject.msg_class, msg_class);
  assert.equal(typeof subject.FromWasmHostBytes, "function");
});

// The same test once more in a Node whose V8 refuses every string compilation.
test("wasm_bridge_blob_import_under_disallowed_code_generation", {
  skip: skip || (!is_node && "spawns Node") || (is_node && process.env.MAKEPAD_WASM_BRIDGE_CSP_CHILD === "1" && "the child itself"),
}, async () => {
  const { spawnSync } = await import("node:child_process");
  const { fileURLToPath } = await import("node:url");
  const env = { ...process.env, MAKEPAD_WASM_BRIDGE_CSP_CHILD: "1" };
  delete env.NODE_TEST_CONTEXT;
  const child = spawnSync(process.execPath, [
    "--disallow-code-generation-from-strings",
    fileURLToPath(import.meta.url),
  ], { env, encoding: "utf8" });
  assert.equal(child.status, 0, `${child.stdout}\n${child.stderr}`);
  assert.match(child.stdout, /wasm_bridge_blob_import_under_strict_csp_node_test/);
});

test("wasm_bridge_env_exposes_web_glyph_imports_and_handles_missing_dom", { skip: !is_node }, async () => {
  const { readFile } = await import("node:fs/promises");
  // The packaged host resolves these two modules into its own runtime.
  const source = (await readFile(new URL("./web.js", import.meta.url), "utf8"))
    .replace("../makepad_wasm_bridge/wasm_bridge.js", bridge_url.href)
    .replace("./a11y.js", new URL("./a11y.js", import.meta.url).href);
  const { WasmWebBrowser } = await import("data:text/javascript;charset=utf-8," + encodeURIComponent(source));
  const env = {};
  const attach = bridge.init_env(env);
  assert.equal(env.js_web_glyph_measure(0, 0, 0, 0), 0);
  assert.equal(env.js_web_glyph_rasterize(0, 0, 32, 0, 0, 0, 0), 0);
  attach({ _bridge: {} });
  assert.equal(env.js_web_glyph_measure(40, 4, 400, 0), 0);
  assert.equal(env.js_web_glyph_rasterize(40, 4, 32, 400, 0, 64, 32), 0);
  const host = Object.create(WasmWebBrowser.prototype);
  attach({ _bridge: host });
  assert.equal(env.js_web_glyph_measure(40, 4, 400, 0), 0);
  assert.equal(env.js_web_glyph_rasterize(40, 4, 32, 400, 0, 64, 32), 0);

  const text = "🌩️", bytes = new TextEncoder().encode(text);
  const flags = 700 | (1 << 16) | (1 << 17);
  let reads = 0, fills = 0, canvases = 0, empty = false;
  class Canvas {
    constructor() { canvases++; }
    getContext(type, options) {
      assert.equal(type, "2d");
      assert.deepEqual(options, { willReadFrequently: true });
      return {
        canvas: this,
        measureText(s) {
          assert.equal(s, text);
          assert.match(this.font, /^italic 700 (64|32)px "Apple Color Emoji"/);
          return { width: 48 };
        },
        clearRect() {},
        fillText(s, x, y) {
          assert.equal(s, text);
          assert.deepEqual([x, y, this.textAlign, this.textBaseline, this.fillStyle], [16, 44, "left", "alphabetic", "#ffffff"]);
          fills++;
        },
        getImageData(x, y, w, h) {
          reads++;
          const data = new Uint8ClampedArray(w * h * 4);
          if (!empty) {
            data.set([40, 60, 80, 255], (42 * w + 15) * 4);
            data.set([180, 90, 50, 128], (44 * w + 16) * 4);
          }
          return { data };
        },
      };
    }
  }

  const original_canvas = Object.getOwnPropertyDescriptor(globalThis, "OffscreenCanvas");
  const original_document = Object.getOwnPropertyDescriptor(globalThis, "document");
  try {
    for (const shared of [false, true]) {
      // Exercise both the offscreen and detached document canvas paths.
      globalThis.OffscreenCanvas = shared ? class { getContext() { return null; } } : Canvas;
      globalThis.document = { createElement(tag) { assert.equal(tag, "canvas"); return new Canvas(); } };
      host.glyph_context = undefined;
      host.memory = new WebAssembly.Memory({ initial: 1, maximum: 2, shared });
      assert.equal(host.memory.buffer instanceof SharedArrayBuffer, shared);
      new Uint8Array(host.memory.buffer, 40, bytes.length).set(bytes);
      assert.equal(env.js_web_glyph_measure(40, bytes.length, flags, 0), 1);
      assert.equal(new DataView(host.memory.buffer).getFloat32(0, true), 0.75);
      const before = reads;
      empty = false;
      assert.equal(env.js_web_glyph_rasterize(40, bytes.length, 32, flags, 4, 64, 4), 3);
      host.memory.grow(1); // Rust may grow memory when resizing its Vec between calls.
      const meta = new DataView(host.memory.buffer, 4, 20);
      assert.deepEqual([meta.getUint32(0, true), meta.getUint32(4, true), meta.getFloat32(8, true), meta.getFloat32(12, true), meta.getUint32(16, true)], [2, 3, -1, -1, 0]);
      assert.equal(env.js_web_glyph_rasterize(40, bytes.length, 32, flags, 4, 64, 24), 1);
      assert.equal(reads, before + 1);
      assert.equal(fills, reads);
      const rgba = new Uint8Array(host.memory.buffer, 64, 24);
      assert.deepEqual([...rgba.slice(0, 4)], [40, 60, 80, 255]);
      assert.deepEqual([...rgba.slice(20)], [180, 90, 50, 128]);
      empty = true;
      assert.equal(env.js_web_glyph_rasterize(40, bytes.length, 32, flags, 4, 64, 24), 2);
      assert.equal(meta.getUint32(0, true) + meta.getUint32(4, true), 0);
      assert.equal(env.js_web_glyph_measure(0xffffffff, 2, flags, 0), 0);
    }
    assert.equal(canvases, 2);
  } finally {
    if (original_canvas) Object.defineProperty(globalThis, "OffscreenCanvas", original_canvas);
    else delete globalThis.OffscreenCanvas;
    if (original_document) Object.defineProperty(globalThis, "document", original_document);
    else delete globalThis.document;
  }
});
