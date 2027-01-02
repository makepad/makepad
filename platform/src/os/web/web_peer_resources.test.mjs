import { assert, read_text, test } from "makepad-web-test";

// A peer-shipped app runs in a frame with `connect-src 'none'`: its page hands
// over the fonts and icons before the app starts (`resources`), and with
// `offlineResourcesOnly` the runtime never calls fetch, answering what it can
// from those files and failing the rest. The page fades its own loader on
// `onFirstFrame`.

const web_window = {
  devicePixelRatio: 1,
  innerWidth: 800,
  innerHeight: 600,
  navigator: { userAgent: "test", platform: "test" },
  addEventListener() {},
  requestAnimationFrame() {
    return 1;
  },
  cancelAnimationFrame() {},
  setTimeout() {
    return 1;
  },
};
const web_document = {
  loaders: [],
  getElementsByClassName() {
    return this.loaders;
  },
};
class MockWasmBridge {
  static is_phone() {
    return false;
  }
}
const source = read_text(new URL("./web.js", import.meta.url))
  .replace(/^import .*\n/gm, "")
  .replace(/^export /gm, "");
const load = new Function(
  "WasmBridge",
  "window",
  "document",
  "navigator",
  "screen",
  "performance",
  "console",
  `${source}\nreturn { WasmWebBrowser };`,
);
const { WasmWebBrowser } = load(
  MockWasmBridge,
  web_window,
  web_document,
  web_window.navigator,
  { width: 0, height: 0 },
  { now: () => 0 },
  { log() {}, warn() {}, error() {} },
);

const FONT = "makepad_widgets/resources/IBMPlexSans-Text.ttf";
const ICON = "makepad_widgets/resources/icons/search.svg";
const EMOJI = "makepad_widgets/resources/NotoColorEmoji.ttf";

// A browser with the wasm side stubbed: the network exports record what the
// app was told, the message bridge records each pumped batch.
function browser(options) {
  const b = Object.create(WasmWebBrowser.prototype);
  b.peer_resources = options.resources || null;
  b.preloaded_resources = new Map();
  b.offline_resources_only = !!options.offlineResourcesOnly;
  b.on_phase = options.onPhase || null;
  b.on_first_frame = options.onFirstFrame || null;
  b.network_http_requests = new Map();
  b.network_http_hosts = new Map();
  b.told = [];
  b.exports = {
    wasm_network_http_progress: () => b.told.push(["progress"]),
    wasm_network_http_response: (lo, hi, mlo, mhi, status, _hp, headers, _bp, body) =>
      b.told.push(["response", lo, status, headers, body]),
    wasm_network_http_error: (lo, hi, mlo, mhi, _mp, message) => b.told.push(["error", lo, message]),
  };
  b.string_to_u8 = (s) => ({ ptr: 0, len: s });
  b.array_to_u8 = (a) => ({ ptr: 0, len: a.byteLength });
  b.batch = [];
  b.pumps = [];
  b.to_wasm = {
    ToWasmPeerResourceMode: (args) => b.batch.push(["mode", args.offline_only]),
    ToWasmProvideDependency: (args) => b.batch.push(["dep", args.path, args.bytes.byteLength]),
  };
  b.do_wasm_pump = () => {
    b.pumps.push(b.batch);
    b.batch = [];
  };
  b.loader_removed = false;
  b.loader_after_presented_frame_id = 0;
  b.loader_fallback_timer = null;
  return b;
}

let next_request = 1;
function request(b, method, fetch_url) {
  const id = next_request++;
  const entry = {
    request_key: `${id}`,
    request_id_lo: id,
    request_id_hi: 0,
    metadata_id_lo: 0,
    metadata_id_hi: 0,
    method,
    fetch_url,
    headers: {},
    body: undefined,
    max_body: 1 << 30,
    host_key: "",
    is_archive: false,
    is_archive_range: false,
    tile_keys: "",
    priority: 0,
    range_bytes: 0,
    state: "queued",
    controller: null,
    stall_timer: null,
    started_at: 0,
    response_bytes: 0,
  };
  b.network_http_requests.set(entry.request_key, entry);
  b.network_http_dispatch(entry);
  return id;
}

const microtasks = () => new Promise((resolve) => setTimeout(resolve, 0));

test("web_js_offline_peer_mode_blocks_fetch", async () => {
  const real_fetch = globalThis.fetch;
  let fetches = 0;
  globalThis.fetch = () => {
    fetches += 1;
    return Promise.reject(new TypeError("fetch must not run"));
  };
  try {
    let first_frames = 0;
    const font = new Uint8Array(300 * 1024);
    const b = browser({
      resources: new Map([[FONT, font], [ICON, new Uint8Array(40)]]),
      offlineResourcesOnly: true,
      onFirstFrame: () => (first_frames += 1),
    });
    b.provide_peer_resources();

    const got_font = request(b, "GET", `/${FONT}`);
    const got_icon = request(b, "GET", `/examples/town/${ICON}?v=1`);
    const head_font = request(b, "HEAD", `/${FONT}`);
    const no_emoji = request(b, "GET", `/${EMOJI}`);
    const no_post = request(b, "POST", `/${FONT}`);
    assert.deepEqual(b.told, [], "answers come on a microtask, as a fetch's would");
    await microtasks();

    assert.equal(fetches, 0, "fetch was never called");
    assert.deepEqual(b.told, [
      ["response", got_font, 200, `content-length: ${font.byteLength}\r\n`, font.byteLength],
      ["response", got_icon, 200, "content-length: 40\r\n", 40],
      ["response", head_font, 200, `content-length: ${font.byteLength}\r\n`, 0],
      ["error", no_emoji, "offline peer sandbox"],
      ["error", no_post, "offline peer sandbox"],
    ]);
    assert.equal(b.network_http_requests.size, 0, "every request finished");

    // The loader comes off once, and the page hears of it once.
    b.remove_canvas_loader();
    b.remove_canvas_loader();
    assert.equal(first_frames, 1);
  } finally {
    globalThis.fetch = real_fetch;
  }
});

test("resources go in before init in batches of at most 512 KiB", () => {
  const phases = [];
  const kib = 1024;
  const b = browser({
    // A plain object works as well as a Map.
    resources: {
      "a/resources/one.ttf": new Uint8Array(300 * kib),
      "a/resources/two.ttf": new Uint8Array(200 * kib),
      "a/resources/big.ttf": new Uint8Array(600 * kib),
      "a/resources/icon.svg": new Uint8Array(4 * kib),
    },
    offlineResourcesOnly: true,
    onPhase: (name) => phases.push(name),
  });
  b.provide_peer_resources();
  assert.deepEqual(b.pumps, [
    [["mode", true], ["dep", "a/resources/one.ttf", 300 * kib], ["dep", "a/resources/two.ttf", 200 * kib]],
    // A file over the limit goes alone.
    [["dep", "a/resources/big.ttf", 600 * kib]],
  ]);
  // The last batch is left for the pump that carries ToWasmInit.
  assert.deepEqual(b.batch, [["dep", "a/resources/icon.svg", 4 * kib]]);
  assert.deepEqual(phases, ["resources"]);
  assert.equal(b.preloaded_resources.size, 4);
  // load_deps provides them before it sends ToWasmInit.
  const provide_at = source.indexOf("this.provide_peer_resources();");
  assert.ok(provide_at > 0 && provide_at < source.indexOf("this.to_wasm.ToWasmInit({"));
});

test("a file that is a view into the page's bundle is kept as its own copy, and the page's map let go", () => {
  // One unpacked bundle holds the wasm and every file; the page hands views into it.
  const bundle = new Uint8Array(1 << 20);
  bundle.set([1, 2, 3], 4096);
  const own = new Uint8Array(64);
  const resources = new Map([["a/resources/font.ttf", bundle.subarray(4096, 4096 + 300)], ["a/resources/icon.svg", own]]);
  const b = browser({ resources });
  b.provide_peer_resources();
  assert.equal(b.peer_resources, null, "the runtime keeps no hold on the page's map");
  const font = b.preloaded_resources.get("a/resources/font.ttf");
  assert.ok(font.buffer !== bundle.buffer && font.buffer.byteLength === 300, "the font no longer pins the bundle");
  assert.deepEqual(Array.from(font.subarray(0, 3)), [1, 2, 3]);
  assert.equal(b.preloaded_resources.get("a/resources/icon.svg").buffer, own.buffer, "a file with a buffer of its own is not copied");
  assert.deepEqual(b.batch, [["dep", "a/resources/font.ttf", 300], ["dep", "a/resources/icon.svg", 64]]);
});

test("an app without peer resources sends no mode and provides nothing", () => {
  const b = browser({});
  b.provide_peer_resources();
  assert.deepEqual(b.pumps, []);
  assert.deepEqual(b.batch, []);
  assert.equal(b.offline_resources_only, false);
});

// The page fades its loader on the app's own frames, not on a clock that ran out while the app
// was starting: a host opens its live feed then, and would show a client still at work.
test("the first frame is told once the app's frames are quiet, however long its start took", () => {
  const timers = new Map(), frames = [];
  let next = 1, first = 0;
  const { setTimeout: old_timeout, requestAnimationFrame: old_frame } = web_window;
  web_window.setTimeout = (run) => { timers.set(next, run); return next++; };
  web_window.requestAnimationFrame = (run) => frames.push(run);
  try {
    const b = browser({ onFirstFrame: () => first++ });
    b.loader_seen_animation_frame = false;
    b.loader_quiet_animation_frames = 0;
    b.in_animation_frame = false;
    b.update_startup_loader(2000);
    assert.equal(timers.size, 0, "no clock runs while the app starts");
    b.schedule_loader_fallback();
    const started = b.loader_fallback_timer;
    b.in_animation_frame = true;
    b.update_startup_loader(900);
    assert.notEqual(b.loader_fallback_timer, started, "the first frame starts the clock again");
    b.update_startup_loader(5);
    assert.equal(frames.length, 0);
    b.update_startup_loader(5);
    assert.equal(frames.length, 1);
    assert.equal(first, 0);
    frames[0]();
    assert.equal(first, 1);
    assert.equal(b.loader_fallback_timer, null);

    // An app whose frames are never quiet still loses its loader.
    const busy = browser({ onFirstFrame: () => first++ });
    busy.loader_seen_animation_frame = false;
    busy.loader_quiet_animation_frames = 0;
    busy.in_animation_frame = true;
    for (let n = 0; n < 3; n++) busy.update_startup_loader(40);
    timers.get(busy.loader_fallback_timer)();
    assert.equal(first, 2);
  } finally {
    web_window.setTimeout = old_timeout;
    web_window.requestAnimationFrame = old_frame;
  }
});
