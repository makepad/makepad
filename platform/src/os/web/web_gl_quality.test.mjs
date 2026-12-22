import { assert, read_text, test } from "makepad-web-test";

const quiet_console = {
  log() {},
  warn() {},
  error() {},
};

const web_window = {
  devicePixelRatio: 2,
  innerWidth: 1920,
  innerHeight: 1080,
  navigator: { userAgent: "test", platform: "test" },
  addEventListener() {},
};
const web_document = {
  fullscreenEnabled: false,
  webkitFullscreenEnabled: false,
  mozFullscreenEnabled: false,
  fullscreenElement: null,
  webkitFullscreenElement: null,
  mozFullscreenElement: null,
};
class MockWasmBridge {
  static phone = false;
  static is_phone() {
    return this.phone;
  }
}

const web_source = read_text(new URL("./web.js", import.meta.url))
  .replace(/^import .*wasm_bridge\.js"\n/, "")
  .replace(/^import .*a11y\.js"\n/m, "")
  .replace(/^export /gm, "");
// The accessibility tree is not under test here: the browser constructs it only when a11y is on.
class MockA11y {}
const load_web = new Function(
  "WasmBridge",
  "MakepadA11y",
  "window",
  "document",
  "navigator",
  "screen",
  "performance",
  "console",
  `${web_source}\nreturn {
    MAKEPAD_WEBGL_PIXEL_BUDGET,
    MAKEPAD_PHONE_MAX_DPR,
    WasmWebBrowser,
    makepad_safe_area_insets,
    makepad_crash_reporter,
    makepad_compute_webgl_size,
    makepad_device_pixel_ratio
  };`,
);
const web = load_web(
  MockWasmBridge,
  MockA11y,
  web_window,
  web_document,
  web_window.navigator,
  { width: 0, height: 0 },
  { now: () => 0 },
  quiet_console,
);

const gl_window = {
  devicePixelRatio: 2,
  location: { reload() {} },
  media: [],
  cancelled: [],
  cleared_intervals: [],
  cleared_timeouts: [],
  addEventListener() {},
  matchMedia(query) {
    const media = {
      query,
      listener: null,
      addEventListener(_name, listener) {
        this.listener = listener;
      },
      removeEventListener(_name, listener) {
        if (this.listener === listener) this.listener = null;
      },
    };
    this.media.push(media);
    return media;
  },
  setInterval(callback) {
    this.interval_callback = callback;
    return 91;
  },
  clearInterval(id) {
    this.cleared_intervals.push(id);
  },
  clearTimeout(id) {
    this.cleared_timeouts.push(id);
  },
  requestAnimationFrame() {
    throw new Error("an animation frame must not be requested in this test");
  },
  cancelAnimationFrame(id) {
    this.cancelled.push(id);
  },
};

function mock_element(tag) {
  return {
    tag,
    type: "",
    textContent: "",
    style: {},
    children: [],
    listeners: {},
    setAttribute(name, value) {
      this[name] = value;
    },
    appendChild(child) {
      this.children.push(child);
      child.parentNode = this;
    },
    addEventListener(name, listener) {
      this.listeners[name] = listener;
    },
    removeChild(child) {
      this.children = this.children.filter(other => other !== child);
      child.parentNode = null;
    },
  };
}

const gl_document = {
  body: mock_element("body"),
  createElement: mock_element,
};
const gl_messages = { errors: [], warnings: [] };
const gl_console = {
  log() {},
  warn(...parts) {
    gl_messages.warnings.push(parts);
  },
  error(...parts) {
    gl_messages.errors.push(parts);
  },
};

const web_gl_source = read_text(new URL("./web_gl.js", import.meta.url))
  .replace(/^import \{[\s\S]*?\} from "\.\/web\.js";\n/, "")
  .replace(/^export /gm, "");
const load_web_gl = new Function(
  "MAKEPAD_WEBGL_PIXEL_BUDGET",
  "WasmWebBrowser",
  "makepad_compute_webgl_size",
  "makepad_device_pixel_ratio",
  "window",
  "document",
  "performance",
  "console",
  `${web_gl_source}\nreturn {
    WasmWebGL,
    WebGl2Driver,
    makepad_query_webgl_limits,
    makepad_render_target_size
  };`,
);
const web_gl = load_web_gl(
  web.MAKEPAD_WEBGL_PIXEL_BUDGET,
  web.WasmWebBrowser,
  web.makepad_compute_webgl_size,
  web.makepad_device_pixel_ratio,
  gl_window,
  gl_document,
  { now: () => 0 },
  gl_console,
);

function assert_bounded(size, budget = web.MAKEPAD_WEBGL_PIXEL_BUDGET, limits = { max_width: 8192, max_height: 8192 }) {
  assert.ok(size.width * size.height <= budget);
  assert.ok(size.width <= limits.max_width && size.height <= limits.max_height);
  assert.equal(Math.ceil(size.logical_width * size.scale - 0.01), size.width);
  assert.equal(Math.ceil(size.logical_height * size.scale - 0.01), size.height);
}

test("large, retina, phone, and hidden viewports use a uniform DPI within the device limits", () => {
  const limits = { max_width: 8192, max_height: 8192 };

  const large = web.makepad_compute_webgl_size(10000, 10000, 1.5, limits);
  assert.ok(large.scale < 1);
  assert_bounded(large);

  const retina = web.makepad_compute_webgl_size(800, 600, 1.5, limits);
  assert.equal(retina.scale, 1.5);
  assert.deepEqual([retina.width, retina.height], [1200, 900]);

  const phone = web.makepad_compute_webgl_size(390, 844, 1.0, limits);
  assert.equal(phone.scale, 1.0);
  assert.deepEqual([phone.width, phone.height], [390, 844]);

  const quality = (phone, maxdpr = null) => {
    MockWasmBridge.phone = phone;
    try {
      return Object.assign(Object.create(web.WasmWebBrowser.prototype), {
        canvas: { getAttribute: (name) => name === "maxdpr" ? maxdpr : null },
        render_quality: null,
      }).ensure_render_quality();
    } finally {
      MockWasmBridge.phone = false;
    }
  };
  // A phone draws at most at 2x unless its page says otherwise; elsewhere the device's ratio.
  assert.equal(web.MAKEPAD_PHONE_MAX_DPR, 2);
  assert.deepEqual([quality(true).dpr_ceiling, quality(true).pixel_budget], [2, Infinity]);
  assert.equal(quality(true, "3").dpr_ceiling, 3, "a page's own maxdpr holds on a phone");
  assert.equal(quality(true, "1.5").dpr_ceiling, 1.5);
  assert.equal(quality(false).dpr_ceiling, Infinity);
  const phone_3x = web.makepad_compute_webgl_size(390, 844, Math.min(3, quality(true).dpr_ceiling), limits);
  assert.deepEqual([phone_3x.scale, phone_3x.width, phone_3x.height], [2, 780, 1688], "a 3x phone draws 4/9 of the pixels");
  // A page author's budget still bounds the drawable.
  const budgeted = web.makepad_compute_webgl_size(1920, 1080, 2, limits, 1024 * 1024);
  assert_bounded(budgeted, 1024 * 1024);

  // The CSS area fits the budget at scale 1, but rounding to 11 x 11 would exceed it.
  const rounded_over_budget = web.makepad_compute_webgl_size(10.75, 10.75, 1, limits, 116);
  assert.equal(rounded_over_budget.scale, 1);
  assert.deepEqual([rounded_over_budget.width, rounded_over_budget.height], [10, 10]);

  const hidden = web.makepad_compute_webgl_size(0, Number.NaN, 1.5, limits);
  assert.deepEqual([hidden.width, hidden.height], [0, 0]);
  assert.equal(hidden.scale, 1.5);
});

test("canvas pixels and WASM window info receive the same effective DPI", () => {
  const viewports = [];
  const canvas = {
    width: 0,
    height: 0,
    getBoundingClientRect() {
      return { left: 0, top: 0, width: 1920, height: 1080 };
    },
    getAttribute() {
      return null;
    },
  };
  const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    canvas,
    detect: { is_add_to_homescreen_safari: false },
    gl: { viewport: (...args) => viewports.push(args) },
    webgl_context_lost: false,
    webgl_limits: { max_width: 4096, max_height: 4096 },
    render_quality: null,
    window_info: {},
  });
  browser.gpu = new web_gl.WebGl2Driver(browser);
  web.WasmWebBrowser.prototype.update_window_info.call(browser);

  assert.equal(browser.window_info.dpi_factor, browser.dpi_factor);
  assert.equal(canvas.width, Math.floor(1920 * browser.window_info.dpi_factor));
  assert.equal(canvas.height, Math.floor(1080 * browser.window_info.dpi_factor));
  assert.deepEqual(viewports.at(-1), [0, 0, canvas.width, canvas.height]);
  assert.deepEqual(
    [browser.window_info.inner_width, browser.window_info.inner_height],
    [1920, 1080],
  );
});

test("the canvas backing is the canvas's own device-pixel box at any ratio", () => {
  // DPR, CSS left/top/width/height, and devicePixelContentBoxSize from Chrome.
  const rows = [
    [0.9375, 0, 0, 1601.0667724609375, 815, 1501, 764],
    [0.9375, 13.366667747497559, 7.100000381469727, 980.800048828125, 533.4000244140625, 919, 500],
    [0.800000011920929, 13.359375, 7.08984375, 980.78125, 533.4765625, 784, 426],
    [1.25, 13.3625, 7.099999904632568, 981.7750244140625, 390.0874938964844, 1227, 487],
    [1.75, 13.366071701049805, 7.098214626312256, 980.794677734375, 533.1875, 1717, 934],
    [0.8, 0, 0, 1603.75, 890, 1283, 712],
    // A width limit reduces the scale to 0.5 and floors the height to 31.
    [2, 0, 0, 128, 63.75, 64, 31, { max_width: 64, max_height: 64 }],
  ];
  const previous_dpr = web_window.devicePixelRatio;
  try {
    for (const [dpr, left, top, width, height, expected_width, expected_height, limits] of rows) {
      const row = `DPR ${dpr}, ${width} x ${height} at (${left}, ${top})`;
      const rect = { left, top, width, height };
      web_window.devicePixelRatio = dpr;
      const canvas = {
        getBoundingClientRect() { return rect; },
        getAttribute(name) {
          return name === "fullpage" && left === 0 && top === 0 ? "true" : null;
        },
      };
      const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
        canvas,
        detect: { is_add_to_homescreen_safari: false },
        render_quality: null,
        webgl_limits: limits,
        window_info: {},
      });
      browser.update_window_info();

      const { inner_width, inner_height, dpi_factor } = browser.window_info;
      assert.deepEqual([canvas.width, canvas.height], [expected_width, expected_height], row);
      assert.equal(Math.ceil(inner_width * dpi_factor - 0.01), canvas.width, row);
      assert.equal(Math.ceil(inner_height * dpi_factor - 0.01), canvas.height, row);
      if (limits) {
        assert.ok(dpi_factor < dpr, row);
        assert.ok(canvas.width <= limits.max_width && canvas.height <= limits.max_height, row);
      } else {
        assert.equal(dpi_factor, dpr, row);
        assert.ok(Math.abs(inner_width - rect.width) * dpr < 1, row);
      }
    }
  } finally {
    web_window.devicePixelRatio = previous_dpr;
  }
});

test("a host's safe area reaches a frame that reads none; a turn settles; the app hears changes only", () => {
  const rect = { left: 0, top: 0, width: 1920, height: 1080 };
  // A real element, as the ResizeObserver takes only one.
  const canvas = globalThis.document.createElement("canvas");
  canvas.getBoundingClientRect = () => rect;
  const sent = [];
  const frames = [];
  const window_listeners = {};
  const previous = {
    add: web_window.addEventListener, raf: web_window.requestAnimationFrame, doc: web_document.addEventListener,
  };
  web_window.addEventListener = (name, listener) => { window_listeners[name] = listener; };
  web_window.requestAnimationFrame = (callback) => frames.push(callback);
  web_document.addEventListener = () => {};
  const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    canvas,
    detect: { is_add_to_homescreen_safari: false },
    render_quality: null,
    window_info: {},
    handlers: {},
    // Out of range sides count as none.
    external_safe_area_insets: web.makepad_safe_area_insets({ top: 47, bottom: 34, left: -5, right: "x" }),
    to_wasm: { ToWasmResizeWindow: ({ window_info }) => sent.push({ ...window_info }) },
    FromWasmRequestAnimationFrame() {},
  });
  const safe = () => {
    const info = sent.at(-1);
    return [info.safe_top, info.safe_right, info.safe_bottom, info.safe_left];
  };
  try {
    // An opaque-origin frame's own `env()` is 0 (here: no DOM to probe); ToWasmInit carries the host's.
    browser.update_window_info();
    const info = browser.window_info;
    assert.deepEqual([info.safe_top, info.safe_right, info.safe_bottom, info.safe_left], [47, 0, 34, 0]);
    browser.bind_screen_resize();
    browser.handlers.on_screen_resize();
    assert.equal(sent.length, 0, "nothing changed: nothing sent");

    // The phone turns: the host measures again, and the app hears it at once.
    rect.width = 1080;
    rect.height = 1920;
    web_window.innerWidth = 1080;
    web_window.innerHeight = 1920;
    browser.set_external_safe_area_insets({ top: 0, right: 59, bottom: 21, left: 59 });
    assert.equal(sent.length, 1);
    assert.deepEqual(safe(), [0, 59, 21, 59]);
    assert.deepEqual([sent[0].inner_width, sent[0].inner_height], [1080, 1920]);
    browser.set_external_safe_area_insets({ top: 0, right: 59, bottom: 21, left: 59 });
    browser.handlers.on_screen_resize();
    assert.equal(sent.length, 1, "the same insets again send nothing");

    // iOS reports a turn's bounds a moment after `orientationchange`: the next frames measure again.
    window_listeners.orientationchange();
    assert.equal(sent.length, 1, "the old bounds at the event");
    rect.width = web_window.innerWidth = 1920;
    rect.height = web_window.innerHeight = 1080;
    frames.shift()();
    assert.equal(sent.length, 2, "the settled bounds a frame later");
    assert.deepEqual([sent[1].inner_width, sent[1].inner_height], [1920, 1080]);
    assert.equal(frames.length, 1, "one more frame measures");
    frames.shift()();
    assert.deepEqual([frames.length, sent.length], [0, 2], "and the settle stops");

    // null hands the frame its own safe area back.
    browser.set_external_safe_area_insets(null);
    assert.deepEqual(safe(), [0, 0, 0, 0]);
  } finally {
    browser.canvas_resize_observer?.disconnect();
    web_window.addEventListener = previous.add;
    web_window.requestAnimationFrame = previous.raf;
    web_document.addEventListener = previous.doc;
    web_window.innerWidth = 1920;
    web_window.innerHeight = 1080;
  }
});

test("a turned display keeps the canvas's device pixels and hands the app the turned picture", () => {
  // A phone's portrait canvas, `100lvw x 100lvh` at DPR 2, its host turning the picture.
  const rect = { left: 0, top: 0, width: 390, height: 844 };
  // A real element, as the ResizeObserver takes only one.
  const canvas = globalThis.document.createElement("canvas");
  canvas.getBoundingClientRect = () => rect;
  const sent = [];
  const resized = [];
  let timer_resets = 0;
  const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    canvas,
    detect: { is_add_to_homescreen_safari: false },
    render_quality: { pixel_budget: Infinity, dpr_ceiling: Infinity },
    window_info: {},
    handlers: {},
    gpu: { on_canvas_resized: (width, height) => resized.push([width, height]) },
    gpu_timer_reset() { timer_resets += 1; },
    external_safe_area_insets: web.makepad_safe_area_insets({ top: 47, right: 0, bottom: 34, left: 0 }),
    to_wasm: { ToWasmResizeWindow: ({ window_info }) => sent.push({ ...window_info }) },
    FromWasmRequestAnimationFrame() {},
  });
  const previous = { add: web_window.addEventListener, doc: web_document.addEventListener };
  web_window.addEventListener = () => {};
  web_document.addEventListener = () => {};
  try {
    web_window.innerWidth = 390;
    web_window.innerHeight = 844;
    browser.update_window_info();
    browser.bind_screen_resize();
    assert.deepEqual([canvas.width, canvas.height, timer_resets], [780, 1688, 1]);
    const rows = [
      [90, [844, 390], [0, 34, 0, 47]],
      [180, [390, 844], [34, 0, 47, 0]],
      [-90, [844, 390], [0, 47, 0, 34]],
      [0, [390, 844], [47, 0, 34, 0]],
    ];
    for (const [deg, size, safe] of rows) {
      browser.set_display_rotation(deg);
      const info = sent.at(-1);
      assert.deepEqual([info.inner_width, info.inner_height, info.dpi_factor], [...size, 2], `${deg}: the turned picture`);
      assert.deepEqual([info.safe_top, info.safe_right, info.safe_bottom, info.safe_left], safe, `${deg}: its safe area`);
      // Not one pixel of the drawable changes: no reallocation, no new GPU timer.
      assert.deepEqual([canvas.width, canvas.height, resized.at(-1), timer_resets], [780, 1688, [780, 1688], 1], `${deg}`);
      // The app's pass at its DPI is the drawable, turned.
      assert.deepEqual([Math.ceil(info.inner_width * 2 - 0.01), Math.ceil(info.inner_height * 2 - 0.01)],
        deg % 180 ? [1688, 780] : [780, 1688]);
    }
    assert.deepEqual(sent.map((info) => info.display_rotation), [90, 180, 270, 0], "one message per turn");
    browser.set_display_rotation(360);
    assert.equal(sent.length, 4, "the same turn again sends nothing");
  } finally {
    browser.canvas_resize_observer?.disconnect();
    web_window.addEventListener = previous.add;
    web_document.addEventListener = previous.doc;
    web_window.innerWidth = 1920;
    web_window.innerHeight = 1080;
  }
});

test("a canvas taller than a shrunk layout viewport takes the edge's inset, never more", () => {
  // A home-screen app sized to `100lvw x 100lvh` after iOS shrank `innerHeight` on a turn back.
  const rect = { left: 0, top: 0, width: 400, height: 844 };
  const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    canvas: { getBoundingClientRect: () => rect, getAttribute: () => null },
    detect: { is_add_to_homescreen_safari: false },
    render_quality: null,
    window_info: {},
    external_safe_area_insets: web.makepad_safe_area_insets({ top: 47, right: 12, bottom: 34, left: 0 }),
  });
  try {
    web_window.innerWidth = 390;
    web_window.innerHeight = 760;
    browser.update_window_info();
    const info = browser.window_info;
    assert.deepEqual([info.safe_top, info.safe_right, info.safe_bottom, info.safe_left], [47, 12, 34, 0]);
    // A canvas that ends short of the viewport's edge still sheds what it does not reach.
    rect.height = 740;
    web_window.innerHeight = 760;
    browser.update_window_info();
    assert.equal(browser.window_info.safe_bottom, 14);
  } finally {
    web_window.innerWidth = 1920;
    web_window.innerHeight = 1080;
  }
});

test("back in front, the page measures again, finds a GPU it lost while hidden and resumes its audio", () => {
  const calls = [];
  const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    handlers: { on_screen_settle: () => calls.push("settle") },
    gpu: {
      context_lost: false,
      is_context_lost: () => true,
      on_context_lost() { calls.push("gpu lost"); },
      on_page_visible() { calls.push("gpu visible"); },
    },
    audio_context: { state: "suspended", resume() { calls.push("audio resume"); return Promise.resolve(); } },
    had_user_gesture: true,
  });
  browser.recover_after_hidden();
  assert.deepEqual(calls, ["settle", "gpu lost", "gpu visible", "audio resume"]);
  // Audio that never had the user's gesture, or that runs, is left alone; a GPU that is fine too.
  calls.length = 0;
  browser.had_user_gesture = false;
  browser.gpu.is_context_lost = () => false;
  browser.recover_after_hidden();
  browser.had_user_gesture = true;
  browser.audio_context.state = "running";
  browser.recover_after_hidden();
  assert.deepEqual(calls, ["settle", "gpu visible", "settle", "gpu visible"]);
});

test("unchanged canvas dimensions do not reallocate its backbuffer", () => {
  // 640x480 CSS pixels at the window's device pixel ratio of 2.
  let width = 1280;
  let height = 960;
  let width_sets = 0;
  let height_sets = 0;
  const canvas = {
    getBoundingClientRect() {
      return { left: 0, top: 0, width: 640, height: 480 };
    },
    getAttribute() { return null; },
    get width() { return width; },
    set width(value) { width = value; width_sets += 1; },
    get height() { return height; },
    set height(value) { height = value; height_sets += 1; },
  };
  const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    canvas,
    detect: { is_add_to_homescreen_safari: false },
    gl: { viewport() {} },
    webgl_context_lost: false,
    webgl_limits: { max_width: 4096, max_height: 4096 },
    render_quality: null,
    window_info: {},
  });

  browser.update_window_info();

  assert.equal(width_sets, 0);
  assert.equal(height_sets, 0);
});

test("timers reject malformed delays and clamp repeating rates", () => {
  const intervals = [];
  const timeouts = [];
  const previous_set_interval = web_window.setInterval;
  const previous_set_timeout = web_window.setTimeout;
  web_window.setInterval = (_callback, delay) => {
    intervals.push(delay);
    return intervals.length;
  };
  web_window.setTimeout = (_callback, delay) => {
    timeouts.push(delay);
    return timeouts.length;
  };
  try {
    const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
      webgl_context_lost: false,
      timers: [],
      to_wasm: { ToWasmTimerFired() {} },
      do_wasm_pump() {},
    });
    browser.FromWasmStartTimer({ timer_id: 1, repeats: true, interval: Number.NaN });
    browser.FromWasmStartTimer({ timer_id: 2, repeats: true, interval: Number.POSITIVE_INFINITY });
    browser.FromWasmStartTimer({ timer_id: 3, repeats: true, interval: -1 });
    browser.FromWasmStartTimer({ timer_id: 4, repeats: true, interval: 0 });
    browser.FromWasmStartTimer({ timer_id: 5, repeats: true, interval: 0.003 });
    browser.FromWasmStartTimer({ timer_id: 6, repeats: true, interval: 0.01 });
    browser.FromWasmStartTimer({ timer_id: 7, repeats: false, interval: 0 });

    assert.deepEqual(intervals, [4, 4, 10]);
    assert.deepEqual(timeouts, [0]);
    assert.equal(browser.timers.length, 4);
  } finally {
    web_window.setInterval = previous_set_interval;
    web_window.setTimeout = previous_set_timeout;
  }
});

test("legacy HTTP requests preserve arbitrary binary bodies", () => {
  const previous_xhr = globalThis.XMLHttpRequest;
  let request;
  class MockXMLHttpRequest {
    constructor() {
      request = this;
      this.listeners = {};
      this.upload = { addEventListener() {} };
    }
    open() {}
    setRequestHeader() {}
    addEventListener(name, listener) { this.listeners[name] = listener; }
    send(body) { this.body = body; }
  }
  globalThis.XMLHttpRequest = MockXMLHttpRequest;
  try {
    let frees = 0;
    const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
      webgl_context_lost: false,
      legacy_http_requests: new Set(),
      clone_data_u8() { return new Uint8Array([0xff, 0x00, 0x80]); },
      free_data_u8() { frees += 1; },
    });
    assert.doesNotThrow(() => browser.FromWasmHTTPRequest({
      method: "POST",
      url: "/binary",
      headers: "",
      body: {},
    }));
    assert.ok(request.body instanceof Uint8Array);
    assert.deepEqual([...request.body], [0xff, 0x00, 0x80]);
    assert.equal(frees, 1);
  } finally {
    if (previous_xhr === undefined) {
      delete globalThis.XMLHttpRequest;
    } else {
      globalThis.XMLHttpRequest = previous_xhr;
    }
  }
});

test("render targets are uniformly bounded and malformed sizes are rejected", () => {
  const limits = { max_width: 2048, max_height: 1024 };
  const unscaled = web.makepad_compute_webgl_size(1200, 800, 1.0, limits);
  assert.deepEqual([unscaled.width, unscaled.height], [1200, 800]);

  const target = web_gl.makepad_render_target_size(4096, 2048, limits);
  assert.equal(target.ok, true);
  assert.equal(target.scaled, true);
  assert.deepEqual([target.width, target.height], [2048, 1024]);
  assert.ok(target.width * target.height <= web.MAKEPAD_WEBGL_PIXEL_BUDGET);
  assert.equal(target.width / target.height, 2);

  assert.equal(
    web_gl.makepad_render_target_size(Number.POSITIVE_INFINITY, 100, limits).ok,
    false,
  );
  assert.equal(web_gl.makepad_render_target_size(0, 100, limits).ok, false);
});

test("a malformed render pass is rejected without GL allocation or exception", () => {
  const viewports = [];
  const errors_before = gl_messages.errors.length;
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    canvas: { getAttribute() { return null; } },
    gl: {
      FRAMEBUFFER: 1,
      bindFramebuffer() {},
      viewport: (...args) => viewports.push(args),
    },
    webgl_context_lost: false,
    webgl_limits: { max_width: 2048, max_height: 2048 },
    render_quality: null,
    render_target_rejected: false,
    _render_target_size_reports: new Set(),
    active_render_target_textures: new Set([{ id: "old-target" }]),
    xr: undefined,
  });
  const malformed = {
    width: Number.POSITIVE_INFINITY,
    height: 100,
    color_targets: [],
    depth_target: { attached: false },
  };

  assert.doesNotThrow(() => subject.FromWasmBeginRenderTexture(malformed));
  assert.doesNotThrow(() => subject.FromWasmBeginRenderTexture(malformed));
  assert.equal(subject.render_target_rejected, true);
  assert.equal(subject.active_render_target_textures.size, 0);
  assert.deepEqual(viewports, [[0, 0, 0, 0], [0, 0, 0, 0]]);
  assert.equal(gl_messages.errors.length, errors_before + 1);
});

function mock_gl() {
  const calls = new Map();
  const gl = {
    MAX_TEXTURE_SIZE: 1,
    MAX_CUBE_MAP_TEXTURE_SIZE: 2,
    MAX_RENDERBUFFER_SIZE: 3,
    MAX_VIEWPORT_DIMS: 4,
    MAX_VERTEX_UNIFORM_VECTORS: 5,
    MAX_FRAGMENT_UNIFORM_VECTORS: 6,
    MAX_VERTEX_ATTRIBS: 7,
    MAX_ARRAY_TEXTURE_LAYERS: 8,
    MAX_UNIFORM_BUFFER_BINDINGS: 9,
    UNIFORM_BUFFER_OFFSET_ALIGNMENT: 10,
    MAX_UNIFORM_BLOCK_SIZE: 11,
    MAX_VERTEX_TEXTURE_IMAGE_UNITS: 12,
    MAX_TEXTURE_IMAGE_UNITS: 13,
    MAX_COMBINED_TEXTURE_IMAGE_UNITS: 14,
    createSampler() { return {}; },
    samplerParameteri() {},
    getParameter(parameter) {
      calls.set(parameter, (calls.get(parameter) || 0) + 1);
      if (parameter === this.MAX_VERTEX_TEXTURE_IMAGE_UNITS) return 20;
      if (parameter === this.MAX_TEXTURE_IMAGE_UNITS) return 24;
      if (parameter === this.MAX_COMBINED_TEXTURE_IMAGE_UNITS) return 40;
      if (parameter === this.MAX_TEXTURE_SIZE) return 8192;
      if (parameter === this.MAX_CUBE_MAP_TEXTURE_SIZE) return 4096;
      if (parameter === this.MAX_RENDERBUFFER_SIZE) return 4096;
      if (parameter === this.MAX_VIEWPORT_DIMS) return new Int32Array([6144, 3072]);
      if (parameter === this.MAX_UNIFORM_BUFFER_BINDINGS) return 36;
      if (parameter === this.UNIFORM_BUFFER_OFFSET_ALIGNMENT) return 64;
      if (parameter === this.MAX_UNIFORM_BLOCK_SIZE) return 32768;
      if (parameter === this.MAX_VERTEX_ATTRIBS) return 16;
      if (parameter === this.MAX_ARRAY_TEXTURE_LAYERS) return 2048;
      return 256;
    },
    getExtension() {
      return null;
    },
  };
  gl.calls = calls;
  return gl;
}

function webgl_subject(attributes = {}) {
  const gl = mock_gl();
  const parent = mock_element("parent");
  const canvas = mock_element("canvas");
  canvas.width = 1200;
  canvas.height = 800;
  canvas.parentNode = parent;
  canvas.getAttribute = (name) => name in attributes ? attributes[name] : null;
  canvas.hasAttribute = (name) => name in attributes;
  canvas.getContext = (_kind, options) => {
    canvas.context_options = options;
    return gl;
  };
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    canvas,
    handlers: { on_screen_resize() { subject.resize_count += 1; } },
    resize_count: 0,
    timers: [],
    window_info: {
      dpi_factor: 1.25,
      inner_width: 960,
      inner_height: 640,
    },
    webgl_context_lost: false,
  });
  return { subject, canvas, gl, parent };
}

test("float16 blend targets are reported apart from the full float set", () => {
  for (const [available, full, half] of [
    [["EXT_color_buffer_float"], true, true],
    [["EXT_color_buffer_half_float"], false, true],
    [[], false, false],
  ]) {
    const { subject, gl } = webgl_subject();
    gl.getExtension = (name) => available.includes(name) ? {} : null;
    const before = gl_messages.errors.length;
    assert.equal(subject.init_webgl_context(), true);
    assert.equal(subject.gpu_info.float_color_targets, full, available.join());
    assert.equal(subject.gpu_info.float16_blend_targets, half, available.join());
    assert.equal(gl_messages.errors.length, before + (full ? 0 : 1));
  }
});

test("compressed formats are asked of each context, and BC7 is reported only with BC5", () => {
  const extensions = {
    EXT_texture_compression_bptc: { COMPRESSED_RGBA_BPTC_UNORM_EXT: 0x8e8c },
    EXT_texture_compression_rgtc: { COMPRESSED_RED_GREEN_RGTC2_EXT: 0x8dbd },
    WEBGL_compressed_texture_astc: { COMPRESSED_RGBA_ASTC_4x4_KHR: 0x93b0 },
    WEBGL_compressed_texture_etc: {},
  };
  const [bptc, rgtc, astc, etc] = Object.keys(extensions);
  const { subject, gl } = webgl_subject();
  let available = [];
  gl.getExtension = (name) => available.includes(name) ? extensions[name] : null;
  subject.init_webgl_context();
  for (const [names, flags, formats] of [
    [[], [false, false, false], [null, null, null]],
    [[bptc], [false, false, false], [0x8e8c, null, null]],
    [[rgtc], [false, false, false], [null, 0x8dbd, null]],
    [[bptc, rgtc], [true, false, false], [0x8e8c, 0x8dbd, null]],
    [[astc, etc], [false, true, true], [null, null, 0x93b0]],
  ]) {
    available = names;
    // As at the start and after a restored context.
    subject.setup_webgl_context();
    const { texture_bc7, texture_astc4x4, texture_etc2 } = subject.gpu_info;
    assert.deepEqual([texture_bc7, texture_astc4x4, texture_etc2], flags, names.join());
    assert.deepEqual(subject.compressed_formats, formats, names.join());
  }
});

test("compressed uploads pass a real context's checks, partial blocks and layers included", () => {
  const canvas = document.createElement("canvas");
  const gl = canvas.getContext("webgl2");
  assert.ok(gl, "the pixel guard requires a WebGL2 context");
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gl, canvas, memory: { buffer: new ArrayBuffer(1024) },
  });
  subject.reset_webgl_objects();
  subject.setup_webgl_context();
  const image = { texture_id: 1, width: 12, height: 20, mip_levels: 5, data: { ptr: 16, len: 400 } };
  subject.compressed_formats.forEach((internal_format, format) => {
    if (!internal_format) return;
    subject.FromWasmAllocTextureCompressed2D({ ...image, format });
    assert.equal(gl.getError(), gl.NO_ERROR, `format ${format}`);
    assert.equal(gl.getTexParameter(gl.TEXTURE_2D, gl.TEXTURE_IMMUTABLE_LEVELS), 5);
    subject.FromWasmAllocTextureCompressedArray({ ...image, format, texture_id: 2, layers: 2, data: { ptr: 16, len: 800 } });
    assert.equal(gl.getError(), gl.NO_ERROR, `format ${format} array`);
    assert.equal(gl.getTexParameter(gl.TEXTURE_2D_ARRAY, gl.TEXTURE_IMMUTABLE_LEVELS), 5);
  });
  subject.FromWasmFreeWebGLResources({ texture_ids: [1, 2] });
  assert.equal(gl.getError(), gl.NO_ERROR);
});

test("masked WebGL renderers are resolved through the debug extension only when generic", () => {
  const debug = { UNMASKED_VENDOR_WEBGL: 901, UNMASKED_RENDERER_WEBGL: 902 };
  for (const [name, renderer, unmasked, asks, expected] of [
    ["chrome masked", "WebKit WebGL", { 901: "NVIDIA", 902: "ANGLE (NVIDIA, GeForce RTX 4070)" }, true, "ANGLE (NVIDIA, GeForce RTX 4070)"],
    ["firefox real", "NVIDIA GeForce RTX 4070", {}, false, "NVIDIA GeForce RTX 4070"],
    ["safari apple", "WebGL", { 901: "Apple Inc.", 902: "Apple GPU" }, true, "Apple GPU"],
    ["masked without extension data", "Mozilla", null, true, "Mozilla"],
  ]) {
    const { subject, gl } = webgl_subject();
    const base = gl.getParameter;
    gl.VENDOR = 801;
    gl.RENDERER = 802;
    let asked = false;
    gl.getExtension = (ext) => {
      if (ext !== "WEBGL_debug_renderer_info") return null;
      asked = true;
      return unmasked ? debug : null;
    };
    gl.getParameter = function (parameter) {
      if (parameter === 801) return "Google Inc.";
      if (parameter === 802) return renderer;
      if (unmasked && parameter in unmasked) return unmasked[parameter];
      return base.call(this, parameter);
    };
    assert.equal(subject.init_webgl_context(), true);
    assert.equal(asked, asks, name);
    assert.equal(subject.gpu_info.renderer, expected, name);
    assert.equal(subject.gpu_info.unmasked_gpu, name.startsWith("chrome") || name.startsWith("firefox"), name);
    assert.equal(subject.gpu_info.max_renderbuffer_size, 4096, name);
    assert.equal(gl.calls.get(gl.MAX_RENDERBUFFER_SIZE), 1, `${name}: no second MAX_RENDERBUFFER_SIZE read`);
  }
});

test("GL limits are queried once and canvas MSAA is opt-in", () => {
  const first = webgl_subject();
  assert.equal(first.subject.init_webgl_context(), true);
  assert.equal(first.canvas.context_options.antialias, false);
  assert.equal(first.canvas.context_options.powerPreference, "high-performance");
  assert.equal("preferLowPowerToHighPerformance" in first.canvas.context_options, false);
  assert.deepEqual(first.subject.webgl_limits, {
    max_texture_size: 8192,
    max_renderbuffer_size: 4096,
    max_cube_map_texture_size: 4096,
    max_array_texture_layers: 2048,
    max_vertex_texture_units: 20, max_fragment_texture_units: 24, max_combined_texture_units: 40,
    max_width: 4096,
    max_height: 3072,
  });
  assert.equal(first.subject.init_webgl_context(), true);
  assert.equal(first.subject.max_uniform_buffer_bindings, 36);
  assert.equal(first.subject.gpu_info.uniform_buffer_offset_alignment, 64);
  assert.equal(first.subject.gpu_info.max_uniform_block_size, 32768);
  assert.equal(first.gl.calls.get(first.gl.MAX_TEXTURE_SIZE), 1);
  assert.equal(first.gl.calls.get(first.gl.MAX_CUBE_MAP_TEXTURE_SIZE), 1);
  assert.equal(first.gl.calls.get(first.gl.MAX_RENDERBUFFER_SIZE), 1);
  assert.equal(first.gl.calls.get(first.gl.MAX_VIEWPORT_DIMS), 1);
  assert.equal(first.gl.calls.get(first.gl.MAX_VERTEX_ATTRIBS), 1);
  assert.equal(first.gl.calls.get(first.gl.MAX_ARRAY_TEXTURE_LAYERS), 1);

  for (const limit of [first.gl.MAX_VERTEX_TEXTURE_IMAGE_UNITS, first.gl.MAX_TEXTURE_IMAGE_UNITS, first.gl.MAX_COMBINED_TEXTURE_IMAGE_UNITS]) {
    assert.equal(first.gl.calls.get(limit), 1);
  }

  const opted_in = webgl_subject({ antialias: "" });
  assert.equal(opted_in.subject.init_webgl_context(), true);
  assert.equal(opted_in.canvas.context_options.antialias, true);

  const low_power = webgl_subject({ lowpower: "" });
  assert.equal(low_power.subject.init_webgl_context(), true);
  assert.equal(low_power.canvas.context_options.powerPreference, "low-power");
});

function render_target_subject({ float_extension = true } = {}) {
  let object_id = 0;
  const calls = { framebuffers: 0, textures: 0, status: 0, images: 0, image_args: [] };
  const gl = {
    FRAMEBUFFER: 1,
    TEXTURE_2D: 2,
    COLOR_ATTACHMENT0: 3,
    DEPTH_STENCIL_ATTACHMENT: 4,
    FRAMEBUFFER_COMPLETE: 5,
    COLOR_BUFFER_BIT: 1,
    DEPTH_BUFFER_BIT: 2,
    STENCIL_BUFFER_BIT: 4,
    NO_ERROR: 0,
    RGBA: 6,
    UNSIGNED_BYTE: 7,
    LINEAR: 8,
    NEAREST: 9,
    TEXTURE_MAG_FILTER: 10,
    TEXTURE_MIN_FILTER: 11,
    TEXTURE_WRAP_S: 12,
    TEXTURE_WRAP_T: 13,
    CLAMP_TO_EDGE: 14,
    R32F: 15, RGBA32F: 16, RGBA16F: 17, RED: 18, FLOAT: 19, HALF_FLOAT: 20,
    createFramebuffer() {
      calls.framebuffers += 1;
      return { id: ++object_id };
    },
    createTexture() {
      calls.textures += 1;
      return { id: ++object_id };
    },
    bindFramebuffer() {},
    bindTexture() {},
    texParameteri() {},
    texImage2D(...args) { calls.images += 1; calls.image_args.push(args); },
    framebufferTexture2D() {},
    getError() { return this.NO_ERROR; },
    checkFramebufferStatus() {
      calls.status += 1;
      return this.next_status || this.FRAMEBUFFER_COMPLETE;
    },
    viewport() {},
    depthMask() {},
    clearColor() {},
    clearDepth() {},
    clear() {},
  };
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gl,
    // Completeness is checked (a development page or the export's gate).
    gl_checks: true,
    ext_color_buffer_float: float_extension ? {} : null,
    webgl_context_lost: false,
    render_target_rejected: false,
    texture_pass_front_face_cw: false,
    webgl_limits: { max_width: 1024, max_height: 1024 },
    framebuffers: [],
    textures: [],
    xr: undefined,
    _render_target_size_reports: new Set(),
    ensure_render_quality() {
      return { pixel_budget: web.MAKEPAD_WEBGL_PIXEL_BUDGET };
    },
  });
  return { subject, gl, calls };
}

function render_target_args(texture_id, width = 100, height = 100, format = 0) {
  return {
    pass_id: 1,
    width,
    height,
    color_targets: [{
      texture_id,
      format,
      init_only: false,
      clear_color: { r: 0, g: 0, b: 0, a: 0 },
    }],
    depth_target: { attached: false },
  };
}

for (const format of [1, 2, 3]) test(`float format ${format} rejects missing support and safety downscale before allocation`, () => {
  const missing = render_target_subject({ float_extension: false });
  missing.subject.textures[7] = { _render_target_valid: true };
  missing.subject.FromWasmBeginRenderTexture(render_target_args(7, 100, 100, format));
  assert.equal(missing.subject.render_target_rejected, true);
  assert.equal(missing.subject.textures[7]._render_target_valid, false);
  assert.equal(missing.calls.framebuffers, 0);
  assert.equal(missing.calls.textures, 0);

  const oversized = render_target_subject();
  oversized.subject.webgl_limits = { max_width: 64, max_height: 64 };
  oversized.subject.FromWasmBeginRenderTexture(render_target_args(8, 128, 64, format));
  assert.equal(oversized.subject.render_target_rejected, true);
  assert.equal(oversized.calls.framebuffers, 0);
  assert.equal(oversized.calls.textures, 0);
});

test("float targets preserve signed/HDR RGBA instead of silently allocating RGBA8", () => {
  for (const format of [1,2,3]) {
    const {subject,gl,calls}=render_target_subject();
    subject.FromWasmBeginRenderTexture(render_target_args(1,32,600,format));
    assert.equal(subject.render_target_rejected,false);
    const args=calls.image_args[0];
    assert.equal(args[2],[0,gl.R32F,gl.RGBA32F,gl.RGBA16F][format]);
    assert.equal(args[6],format===1?gl.RED:gl.RGBA);
    assert.equal(args[7],format===3?gl.HALF_FLOAT:gl.FLOAT);
  }
});

test("changing same-sized framebuffer attachments rechecks completeness and invalidates failures", () => {
  const { subject, gl, calls } = render_target_subject();
  subject.FromWasmBeginRenderTexture(render_target_args(1));
  assert.equal(subject.render_target_rejected, false);
  assert.equal(calls.status, 1);

  subject.textures[2] = {
    _width: 100,
    _height: 100,
    _format: 0,
    _render_target_valid: true,
  };
  gl.next_status = 999;
  subject.FromWasmBeginRenderTexture(render_target_args(2));
  assert.equal(calls.status, 2);
  assert.equal(subject.render_target_rejected, true);
  assert.equal(subject.textures[2]._render_target_valid, false);
  assert.equal(calls.images, 1);
});

test("physical DPR listener does not loop when effective DPR is lower", () => {
  const { subject } = webgl_subject();
  subject.init_webgl_context();
  assert.equal(subject.physical_device_dpi, 2);
  assert.equal(subject.window_info.dpi_factor, 1.25);

  gl_window.devicePixelRatio = 3;
  gl_window.media.at(-1).listener();
  assert.equal(subject.resize_count, 1);
  assert.equal(subject.physical_device_dpi, 3);
  gl_window.media.at(-1).listener();
  assert.equal(subject.resize_count, 1);
});

function frame_timer(available = true) {
  const events = [], deleted = [];
  let queries = 0;
  const gl = {
    QUERY_RESULT_AVAILABLE: 1, QUERY_RESULT: 2,
    getExtension(name) {
      assert.equal(name, "EXT_disjoint_timer_query_webgl2");
      return available ? { TIME_ELAPSED_EXT: 3, GPU_DISJOINT_EXT: 4 } : null;
    },
    createQuery() { return { id: ++queries }; },
    beginQuery(type) { assert.equal(type, 3); },
    endQuery(type) { assert.equal(type, 3); },
    deleteQuery(query) { deleted.push(query.id); },
    getParameter(type) { assert.equal(type, 4); return this.disjoint; },
    getQueryParameter(query, type) {
      if (type === this.QUERY_RESULT_AVAILABLE) return !!query.ready;
      assert.ok(query.ready, "never request the result of an unfinished query");
      return query.id * 1500000;
    },
  };
  const page = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    gl, lifecycle_is_visible: true,
    to_wasm: { ToWasmGpuFrameTimes(msg) { events.push(msg); }, ToWasmAppLifecycle() {} },
  });
  page.gpu = new web_gl.WebGl2Driver(page);
  assert.equal(page.gpu_timer_begin(), null);
  page.FromWasmGpuFrameTimer({ on: true });
  return { page, gl, events, deleted };
}

test("GPU timing is optional, nonblocking and reports completed durations once", () => {
  const unavailable = frame_timer(false);
  assert.equal(unavailable.page.gpu_timer_begin(), null);
  unavailable.page.gpu_timer_poll(true);
  assert.deepEqual(unavailable.events, []);

  const { page, events, deleted } = frame_timer();
  for (let i = 0; i < 4; ++i) page.gpu_timer_end(page.gpu_timer_begin());
  assert.equal(page.gpu_timer_begin(), null);
  page.gpu_timer_poll(true);
  assert.deepEqual(events, []);
  for (const entry of page.gpu_timer_pending.slice(0, 2)) entry.query.ready = true;
  page.gpu_timer_poll(true);
  page.gpu_timer_poll(true);
  assert.deepEqual(events, [{ starts: [0, 0], times: [1.5, 3] }]);
  assert.deepEqual(deleted, [1, 2]);
});

test("disjoint, idle, resize and pause discard outstanding GPU queries", () => {
  const { page, gl, events, deleted } = frame_timer();
  page.gpu_timer_end(page.gpu_timer_begin());
  page.gpu_timer_end(page.gpu_timer_begin());
  page.gpu_timer_pending[0].query.ready = true;
  gl.disjoint = true;
  page.gpu_timer_poll(true);
  gl.disjoint = false;
  assert.deepEqual(deleted, [1, 2]);
  assert.deepEqual(events, [{ starts: [], times: [] }]);
  page.gpu_timer_end(page.gpu_timer_begin());
  page.gpu_timer_poll(false);
  page.gpu_timer_end(page.gpu_timer_begin());
  Object.assign(page, {
    canvas: { width: 1, height: 1, getAttribute() {}, getBoundingClientRect: () => ({ left: 0, top: 0, width: 10, height: 10 }) },
    window_info: {}, render_quality: null, webgl_limits: { max_width: 4096, max_height: 4096 },
  });
  gl.viewport = () => {};
  page.update_window_info();
  page.gpu_timer_end(page.gpu_timer_begin());
  page.emit_app_inactive();
  assert.equal(page.gpu_timer_begin(), null);
  assert.deepEqual(deleted, [1, 2, 3, 4, 5]);
  assert.equal(events.length, 4);
  assert.ok(events.every(e => e.times.length === 0));
});

test("context loss pauses graphics, asks the browser to restore it and keeps the app's timers", () => {
  gl_window.devicePixelRatio = 2;
  let reloads = 0;
  gl_window.location.reload = () => { reloads += 1; };
  const { subject, canvas, parent } = webgl_subject();
  subject.init_webgl_context();
  subject.req_anim_frame_id = 11;
  subject.webgl_shader_poll_frame_id = 12;
  subject.video_anim_frame_id = 13;
  subject.poll_timer = 15;
  subject.timers = [
    { repeats: true, sys_id: 17 },
    { repeats: false, sys_id: 18 },
  ];
  let prevent_default_calls = 0;
  const loss = canvas.listeners.webglcontextlost;
  const cancelled_before = gl_window.cancelled.length;
  loss({ preventDefault() { prevent_default_calls += 1; } });

  assert.equal(subject.webgl_context_lost, true);
  // Without preventDefault the browser would never restore the context.
  assert.equal(prevent_default_calls, 1);
  assert.equal(reloads, 0);
  assert.deepEqual(gl_window.cancelled.slice(cancelled_before), [11, 12, 13]);
  assert.equal(subject.req_anim_frame_id, 0);
  // The app runs on: its timers and the signal poll stay.
  assert.equal(subject.timers.length, 2);
  assert.equal(subject.poll_timer, 15);
  assert.equal(gl_window.cleared_intervals.includes(15), false);
  assert.equal(parent.children.length, 1);
  assert.equal(
    gl_messages.warnings.filter(parts => String(parts[0]).includes("context lost")).length,
    1,
  );

  loss({ preventDefault() { prevent_default_calls += 1; } });
  assert.equal(prevent_default_calls, 2);
  assert.equal(parent.children.length, 1);
  assert.equal(reloads, 0);
  const reload_button = parent.children[0].children[1];
  reload_button.listeners.click();
  assert.equal(reloads, 1);
});

test("context loss wakes deferred signals when cancelling an animation frame without a signal poll timer", () => {
  const { subject, canvas } = webgl_subject();
  subject.init_webgl_context();
  subject.wasm = {};
  subject.poll_timer = 0;
  subject.req_anim_frame_id = 41;
  let wakes = 0;
  subject.js_wake_ui = () => { wakes += 1; };

  canvas.listeners.webglcontextlost({ preventDefault() {} });
  assert.equal(subject.webgl_context_lost, true);
  assert.equal(subject.req_anim_frame_id, 0);
  assert.equal(wakes, 1);
});

test("a restored context starts empty, enables its extensions again and tells the app", () => {
  const { subject, canvas, gl, parent } = webgl_subject();
  const extensions = [];
  gl.getExtension = (name) => {
    extensions.push(name);
    return name === "KHR_parallel_shader_compile" ? { COMPLETION_STATUS_KHR: 1 } : null;
  };
  subject.init_webgl_context();
  assert.ok(subject.parallel_shader_compile);
  const to_wasm = [];
  let pumps = 0;
  Object.assign(subject, {
    to_wasm: {
      ToWasmGpuFrameTimes(args) { to_wasm.push(["ToWasmGpuFrameTimes", args]); },
      ToWasmGpuReset(args) { to_wasm.push(["ToWasmGpuReset", args]); },
    },
    do_wasm_pump() { pumps += 1; },
    draw_shaders: [{ program: {} }, { program: {}, pending: true }],
    array_buffers: [{ gl_buf: {} }],
    index_buffers: [{ gl_buf: {} }],
    vaos: [{ gl_vao: {} }],
    textures: [{}, {}],
    framebuffers: [{}],
    instance_slabs: new Map([[0, { gl_buf: {}, mirror: {} }]]),
    _sampler_fallback_textures: new Map([[1, {}]]),
    _invalid_texture_upload_ids: new Set([3]),
    pending_webgl_shader_count: 1,
    pending_allocation_checks: [() => {}],
    gpu_watchdog: { in_flight: [{ sync: {} }] },
    gpu_timer_ext: {},
    gpu_timer_pending: [{ query: {} }],
    video_players: {},
  });
  canvas.listeners.webglcontextlost({ preventDefault() {} });
  assert.deepEqual(subject.gpu_timer_pending, []);
  assert.deepEqual(to_wasm.shift(), ["ToWasmGpuFrameTimes", { starts: [], times: [] }]);
  assert.equal(parent.children.length, 1);
  // Nothing of the lost context is touched while it is lost.
  assert.equal(subject.draw_shaders.length, 2);

  extensions.length = 0;
  canvas.listeners.webglcontextrestored({});

  assert.equal(subject.webgl_context_lost, false);
  assert.equal(subject.render_target_rejected, false);
  for (const table of ["draw_shaders", "array_buffers", "index_buffers", "vaos", "textures", "framebuffers"]) {
    assert.deepEqual(subject[table], [], table);
  }
  assert.equal(subject.instance_slabs.size, 0, "the lost context's instance slabs are forgotten");
  assert.equal(subject._sampler_fallback_textures.size, 0);
  assert.equal(subject._invalid_texture_upload_ids.size, 0);
  assert.equal(subject.pending_webgl_shader_count, 0);
  assert.deepEqual(subject.pending_allocation_checks, []);
  assert.deepEqual(subject.gpu_watchdog.in_flight, []);
  assert.equal(subject.gpu_timer_ext, undefined);
  assert.deepEqual(subject.gpu_timer_pending, []);
  // A restored context has no extensions enabled: they are asked for again.
  assert.ok(extensions.includes("KHR_parallel_shader_compile"));
  assert.ok(extensions.includes("EXT_color_buffer_float"));
  assert.ok(subject.parallel_shader_compile);
  assert.equal(parent.children.length, 0);
  assert.deepEqual(to_wasm, [["ToWasmGpuReset", {}]]);
  assert.equal(pumps, 1);

  // A second restore without a loss in between changes nothing.
  canvas.listeners.webglcontextrestored({});
  assert.equal(to_wasm.length, 1);
});

test("a restore uploads a paused video's frame again", () => {
  const { subject, canvas } = webgl_subject();
  subject.init_webgl_context();
  const player = {
    playing: false,
    disposed: false,
    texture_initialized: true,
    texture_id: 4,
    video: { readyState: 4, videoWidth: 2, videoHeight: 2, currentTime: 1 },
  };
  let frames = 0;
  const previous_request = gl_window.requestAnimationFrame;
  gl_window.requestAnimationFrame = () => { frames += 1; return 77; };
  try {
    Object.assign(subject, {
      to_wasm: { ToWasmGpuReset() {} },
      do_wasm_pump() {},
      video_players: { video: player },
    });
    canvas.listeners.webglcontextlost({ preventDefault() {} });
    canvas.listeners.webglcontextrestored({});
  } finally {
    gl_window.requestAnimationFrame = previous_request;
  }
  assert.equal(player.texture_initialized, false);
  assert.equal(player.needs_upload, true);
  assert.equal(frames, 1);
  assert.equal(subject.video_anim_frame_id, 77);
});

test("a GL command that throws on a lost context marks the loss; the rest of its batch runs", () => {
  const reporter = web.makepad_crash_reporter;
  const previous = {
    is_wasm_dead: reporter.is_wasm_dead,
    mark_wasm_dead: reporter.mark_wasm_dead,
    report: reporter.report,
  };
  const reports = [];
  let marked_dead = 0;
  reporter.is_wasm_dead = () => false;
  reporter.mark_wasm_dead = () => { marked_dead += 1; };
  reporter.report = (...args) => { reports.push(args); return Promise.resolve(true); };
  try {
    let loss_queries = 0;
    let overlays = 0;
    let frees = 0;
    let after = 0;
    const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
      gl: {
        VERTEX_SHADER: 1,
        createShader() { return null; },
        shaderSource(shader) {
          assert.equal(shader, null);
          throw new TypeError("null shader allocation");
        },
        isContextLost() { loss_queries += 1; return true; },
      },
      canvas: { width: 10, height: 10 },
      window_info: {},
      physical_device_dpi: 1,
      webgl_context_lost: false,
      buffer_upload_serial: 0,
      to_wasm: {},
      new_to_wasm: () => ({}),
      wasm_process_msg() {
        return {
          dispatch_on_app: () => {
            this.FromWasmCompileWebGLShader({ shader_id: 0, vertex: "", pixel: "" });
            // GL commands after the loss do nothing; other commands run.
            this.FromWasmCompileWebGLShader({ shader_id: 1, vertex: "", pixel: "" });
            after += 1;
          },
          free() { frees += 1; },
        };
      },
      webgl_shader_timeline_start: undefined,
      webgl_shader_batch_program_count: 0,
      active_render_target_textures: new Set(),
      show_webgl_context_lost_message() { overlays += 1; },
    });
    subject.gpu = new web_gl.WebGl2Driver(subject);

    assert.doesNotThrow(() => subject.do_wasm_pump());
    assert.equal(subject.webgl_context_lost, true);
    assert.equal(loss_queries, 1);
    assert.equal(after, 1);
    assert.equal(frees, 1);
    assert.equal(overlays, 1);
    // The app keeps running: the next batch is processed.
    subject.do_wasm_pump();
    assert.equal(after, 2);
    assert.equal(frees, 2);
    assert.equal(marked_dead, 0);
    assert.equal(reports.length, 0);

    const wasm_error = new Error("actual Wasm failure");
    const actual = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
      webgl_context_lost: false,
      gl: { isContextLost() { return false; } },
      buffer_upload_serial: 0,
      to_wasm: {},
      new_to_wasm: () => ({}),
      wasm_process_msg() { throw wasm_error; },
    });
    assert.throws(() => actual.do_wasm_pump(), /actual Wasm failure/);
    assert.equal(marked_dead, 1);
    assert.equal(reports.length, 1);
    assert.equal(reports[0][0], "window.error");
  } finally {
    reporter.is_wasm_dead = previous.is_wasm_dead;
    reporter.mark_wasm_dead = previous.mark_wasm_dead;
    reporter.report = previous.report;
  }
});

test("lost context during vertex rejection frees the Wasm message and keeps the runtime", () => {
  const reporter = web.makepad_crash_reporter;
  const previous = {
    is_wasm_dead: reporter.is_wasm_dead,
    mark_wasm_dead: reporter.mark_wasm_dead,
    report: reporter.report,
  };
  let marked_dead = 0;
  let reports = 0;
  reporter.is_wasm_dead = () => false;
  reporter.mark_wasm_dead = () => { marked_dead += 1; };
  reporter.report = () => { reports += 1; return Promise.resolve(true); };
  try {
    let dispatches = 0;
    let frees = 0;
    let overlays = 0;
    let worker_terminations = 0;
    const ordinary_rejections = () => gl_messages.errors.filter(
      parts => String(parts[0]).includes("vertex submission rejected"),
    ).length;
    const rejection_count = ordinary_rejections();
    const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
      gl: { isContextLost() { return true; } },
      canvas: { width: 10, height: 10 },
      window_info: {},
      physical_device_dpi: 1,
      webgl_context_lost: false,
      buffer_upload_serial: 0,
      to_wasm: {},
      new_to_wasm: () => ({}),
      workers: new Map([[1, { worker: { terminate() { worker_terminations += 1; } } }]]),
      wasm_process_msg() {
        return {
          dispatch_on_app: () => {
            dispatches += 1;
            this.report_vertex_submission_once(
              "instancebufferinvalid",
              "WebGL buffer upload error37442",
              {},
            );
          },
          free() { frees += 1; },
        };
      },
      reset_active_render_target_textures() {},
      show_webgl_context_lost_message() { overlays += 1; },
    });
    subject.gpu = new web_gl.WebGl2Driver(subject);

    assert.doesNotThrow(() => subject.do_wasm_pump());
    assert.equal(dispatches, 1);
    assert.equal(subject.webgl_context_lost, true);
    assert.equal(overlays, 1);
    assert.equal(frees, 1);
    assert.equal(worker_terminations, 0);
    assert.equal(subject.workers.size, 1);
    assert.equal(ordinary_rejections(), rejection_count);
    assert.equal(marked_dead, 0);
    assert.equal(reports, 0);
  } finally {
    reporter.is_wasm_dead = previous.is_wasm_dead;
    reporter.mark_wasm_dead = previous.mark_wasm_dead;
    reporter.report = previous.report;
  }
});

test("context loss keeps workers, I/O and media", () => {
  const calls = {
    wasm: 0,
    worker: 0,
    fetch: 0,
    xhr: 0,
    socket: 0,
    video_pause: 0,
    video_load: 0,
    audio_disconnect: 0,
    audio_close: 0,
    geolocation: 0,
  };
  const worker = {
    onmessage() {},
    onerror() {},
    onmessageerror() {},
    terminate() { calls.worker += 1; },
  };
  const controller = { abort() { calls.fetch += 1; } };
  const xhr = { abort() { calls.xhr += 1; } };
  const socket = {
    onopen() {},
    onmessage() {},
    onerror() {},
    onclose() {},
    close() { calls.socket += 1; },
  };
  const video = {
    pause() { calls.video_pause += 1; },
    load() { calls.video_load += 1; },
    removeAttribute() {},
    removeEventListener() {},
  };
  const player = {
    video,
    playing: true,
    disposed: false,
    handlers: { loadedmetadata() {}, ended() {}, play() {}, pause() {} },
  };
  const audio_worklet = {
    port: { onmessage() {} },
    onprocessorerror() {},
    disconnect() { calls.audio_disconnect += 1; },
  };
  const audio_context = {
    close() { calls.audio_close += 1; },
  };
  const parent = mock_element("parent");
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    webgl_context_lost: false,
    canvas: { width: 10, height: 10, parentNode: parent },
    window_info: {},
    physical_device_dpi: 1,
    timers: [],
    workers: new Map([[7, {
      worker,
      thread_info: { tls_ptr: 64, alloc_words: 8 },
      started: true,
      closed: false,
    }]]),
    thread_stack_arena: [{ ptr: 32, words: 4 }],
    network_http_requests: new Map([["1:2", {
      state: "active",
      stall_timer: null,
      controller,
    }]]),
    network_http_hosts: new Map([["host", {}]]),
    legacy_http_requests: new Set([xhr]),
    network_web_sockets: { socket },
    midi_inputs: [],
    geo_watch_id: 44,
    video_players: { video: player },
    pending_render_texture_captures: new Set(),
    audio_worklet,
    audio_context,
    exports: new Proxy({}, { get: () => () => { calls.wasm += 1; } }),
    to_wasm: new Proxy({}, { get: () => () => { calls.wasm += 1; } }),
    reset_active_render_target_textures() {},
  });

  subject.handle_webgl_context_lost({});
  subject.handle_webgl_context_lost({});

  assert.deepEqual(calls, {
    wasm: 0,
    worker: 0,
    fetch: 0,
    xhr: 0,
    socket: 0,
    video_pause: 0,
    video_load: 0,
    audio_disconnect: 0,
    audio_close: 0,
    geolocation: 0,
  });
  assert.equal(subject.workers.size, 1);
  assert.equal(worker.onmessage === null, false);
  assert.equal(subject.network_http_requests.size, 1);
  assert.equal(subject.video_players.video, player);
  assert.equal(player.disposed, false);
  assert.equal(subject.geo_watch_id, 44);
  assert.equal(subject.audio_context, audio_context);
  assert.equal(parent.children.length, 1);
});

test("wake and media replies reach the app while the context is lost", async () => {
  let wasm_calls = 0;
  const wake = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    webgl_context_lost: true,
    ui_wake_queued: false,
    exports: { wasm_check_signal() { wasm_calls += 1; return 1; } },
    to_wasm: { ToWasmSignal() { wasm_calls += 1; } },
    do_wasm_pump() { wasm_calls += 1; },
  });
  wake.js_wake_ui();
  await Promise.resolve();
  assert.equal(wasm_calls, 3);

  let resolve_devices;
  const devices = new Promise(resolve => { resolve_devices = resolve; });
  const previous_media_devices = web_window.navigator.mediaDevices;
  web_window.navigator.mediaDevices = { enumerateDevices: () => devices };
  let media_calls = 0;
  const media = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
    webgl_context_lost: false,
    to_wasm: { ToWasmAudioDeviceList() { media_calls += 1; } },
    do_wasm_pump() { media_calls += 1; },
  });
  media.FromWasmQueryAudioDevices({});
  media.webgl_context_lost = true;
  resolve_devices([]);
  await Promise.resolve();
  await Promise.resolve();
  web_window.navigator.mediaDevices = previous_media_devices;
  assert.equal(media_calls, 2);
});

test("lifecycle listeners keep reporting while the context is lost", () => {
  const window_listeners = {};
  const document_listeners = {};
  const previous_window_listener = web_window.addEventListener;
  const previous_document_listener = web_document.addEventListener;
  const previous_hidden = web_document.hidden;
  web_window.addEventListener = (name, listener) => { window_listeners[name] = listener; };
  web_document.addEventListener = (name, listener) => { document_listeners[name] = listener; };
  web_document.hidden = false;
  try {
    const lifecycle = [];
    let pumps = 0;
    const browser = Object.assign(Object.create(web.WasmWebBrowser.prototype), {
      webgl_context_lost: false,
      to_wasm: { ToWasmAppLifecycle({ state }) { lifecycle.push(state); } },
      do_wasm_pump() { pumps += 1; },
      shutdown_thread_runtime() {},
    });
    browser.bind_app_lifecycle();
    browser.webgl_context_lost = true;
    web_document.hidden = true;
    document_listeners.visibilitychange();

    assert.deepEqual(lifecycle, [2, 1]);
    assert.equal(pumps, 1);
    assert.equal(browser.lifecycle_is_visible, false);
  } finally {
    web_window.addEventListener = previous_window_listener;
    web_document.addEventListener = previous_document_listener;
    web_document.hidden = previous_hidden;
  }
});

test("context loss ends readback polling without touching lost GL", () => {
  let next_frame = 40;
  const callbacks = new Map();
  const previous_request = gl_window.requestAnimationFrame;
  gl_window.requestAnimationFrame = callback => {
    next_frame += 1;
    callbacks.set(next_frame, callback);
    return next_frame;
  };
  const gl_calls = { wait: 0, lost: 0, delete: 0 };
  const gl = {
    FRAMEBUFFER: 1,
    FRAMEBUFFER_BINDING: 2,
    PIXEL_PACK_BUFFER: 3,
    PIXEL_PACK_BUFFER_BINDING: 4,
    PACK_ALIGNMENT: 5,
    COLOR_ATTACHMENT0: 6,
    TEXTURE_2D: 7,
    FRAMEBUFFER_COMPLETE: 8,
    STREAM_READ: 9,
    RGBA: 10,
    UNSIGNED_BYTE: 11,
    SYNC_GPU_COMMANDS_COMPLETE: 12,
    NO_ERROR: 0,
    createFramebuffer: () => ({}),
    createBuffer: () => ({}),
    getParameter: () => null,
    bindFramebuffer() {},
    framebufferTexture2D() {},
    checkFramebufferStatus() { return this.FRAMEBUFFER_COMPLETE; },
    bindBuffer() {},
    bufferData() {},
    pixelStorei() {},
    readPixels() {},
    fenceSync: () => ({}),
    flush() {},
    getError() { return this.NO_ERROR; },
    deleteSync() { gl_calls.delete += 1; },
    deleteBuffer() { gl_calls.delete += 1; },
    deleteFramebuffer() { gl_calls.delete += 1; },
    isContextLost() { gl_calls.lost += 1; return true; },
    clientWaitSync() { gl_calls.wait += 1; return 0; },
  };
  let wasm_calls = 0;
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gl,
    wasm: {},
    webgl_context_lost: false,
    canvas: { width: 10, height: 10, parentNode: mock_element("parent") },
    window_info: {},
    textures: [{ _render_target_valid: true, _width: 2, _height: 2 }],
    pending_render_texture_captures: new Set(),
    video_players: {},
    timers: [],
    to_wasm: { ToWasmRenderTextureCapture() { wasm_calls += 1; } },
    do_wasm_pump() { wasm_calls += 1; },
  });

  subject.FromWasmRequestRenderTextureCapture({ texture_id: 0 });
  const queued_callback = callbacks.get(next_frame);
  assert.equal(subject.pending_render_texture_captures.size, 1);
  subject.handle_webgl_context_lost({});
  queued_callback();
  gl_window.requestAnimationFrame = previous_request;

  assert.ok(gl_window.cancelled.includes(next_frame));
  assert.equal(subject.pending_render_texture_captures.size, 0);
  assert.equal(subject.readback_reserved_bytes, 0);
  assert.deepEqual(gl_calls, { wait: 0, lost: 0, delete: 0 });
  assert.equal(wasm_calls, 0);
});

function blend_subject() {
  const draws = [];
  const state = { enabled: false, factors: [], equation: [] };
  const gl = {
    BLEND: 1, DEPTH_TEST: 2, CULL_FACE: 3, ONE: 4, ONE_MINUS_SRC_ALPHA: 5,
    FUNC_ADD: 6, MAX: 7, LEQUAL: 8, CCW: 9, TRIANGLES: 10,
    enable(cap) { if (cap === this.BLEND) state.enabled = true; },
    disable(cap) { if (cap === this.BLEND) state.enabled = false; },
    blendFunc(src, dst) { state.factors = [src, dst, src, dst]; },
    blendFuncSeparate(...factors) { state.factors = factors; },
    blendEquationSeparate(...equation) { state.equation = equation; },
    depthFunc() {}, depthMask() {}, useProgram() {}, frontFace() {}, bindVertexArray() {},
    deleteShader() {}, deleteProgram() {}, deleteBuffer() {},
    drawElementsInstanced() { draws.push({ ...state }); },
  };
  const buffer = {};
  const shader = { shader_id: 1, shader_name: "hdr_accumulation", outputs: 1, linked: true, program: {}, version: 1, texture_locs: [] };
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gl, draw_shaders: [undefined, shader],
    vaos: [undefined, { shader_id: 1, shader_version: 1, ready: true, gl_vao: {}, geometry_gl_buf: buffer, instance_gl_buf: buffer, index_gl_buf: buffer }],
    ext_color_buffer_float: {}, ext_float_blend: {}, render_color_targets: [{ format: 3 }],
    pending_webgl_shader_count: 0, webgl_shader_batch_failed_count: 0, webgl_shader_batch_program_count: 0,
    to_wasm: { ToWasmWebGLShadersDone() {} },
    schedule_webgl_shader_summary() {},
    preflight_webgl_draw() {
      return {
        ok: true, geometry_buffer: { gl_buf: buffer }, instance_buffer: { gl_buf: buffer },
        index_buffer: { gl_buf: buffer, index_type: 0 }, indices: 6,
        instance_stride: 4, layout: { instance: { active: [] } },
      };
    },
  });
  subject.FromWasmSetDefaultDepthAndBlendMode();
  return { subject, gl, state, draws };
}

function compile_subject() {
  const { subject, gl } = blend_subject();
  const events = [];
  Object.assign(gl, {
    createShader: () => ({}), shaderSource() {}, compileShader() {},
    createProgram: () => ({}), attachShader() {}, linkProgram() {},
    getShaderParameter: () => true, getProgramParameter: () => true,
    getShaderInfoLog: () => "compile failed", getUniformLocation: () => null,
    INVALID_INDEX: 0xffffffff, getUniformBlockIndex: () => 0xffffffff,
  });
  Object.assign(subject, {
    wasm: {}, webgl_limits: { max_vertex_texture_units: 8, max_fragment_texture_units: 8, max_combined_texture_units: 16 },
    to_wasm: {
      ToWasmWebGLShadersDone: args => events.push(args),
      ToWasmRedrawAll: () => events.push("redraw"),
    },
    FromWasmRequestAnimationFrame: () => events.push("frame"),
  });
  const compile = (args = {}) => subject.FromWasmCompileWebGLShader({
    shader_id: 0, textures: [], geometry_slots: 0, instance_slots: 0, ...args,
  });
  return { subject, gl, events, compile };
}

test("poll_pending_webgl_shaders_pumps_failed_async_shader_completion", () => {
  const { subject, gl, events, compile } = compile_subject();
  subject.parallel_shader_compile = { COMPLETION_STATUS_KHR: 1 };
  gl.getShaderParameter = () => false;
  const results = [];
  const poll = subject.poll_pending_webgl_shaders.bind(subject);
  subject.poll_pending_webgl_shaders = () => {
    const result = poll();
    results.push(result);
    return result;
  };
  const saved = gl_window.requestAnimationFrame;
  const frames = [];
  gl_window.requestAnimationFrame = callback => frames.push(callback);
  try {
    compile();
    assert.deepEqual(events, []);
    frames.shift()();
    assert.deepEqual(results, [{ ready: 0, done: 1 }]);
    assert.deepEqual(events, [{ count: 1, waited: 0 }, "frame"]);
    assert.deepEqual(poll(), { ready: 0, done: 0 });
    assert.equal(frames.length, 0);
  } finally {
    gl_window.requestAnimationFrame = saved;
  }
});

test("sync_shader_compile_schedules_animation_frame_to_deliver_done_when_wasm_live", () => {
  const { subject, events, compile } = compile_subject();
  subject.parallel_shader_compile = null;
  subject.ext_float_blend = null;
  for (const live of [true, false]) {
    subject.wasm = live ? {} : null;
    for (const blend_add of [false, true]) {
      compile({ blend_add, color_format: 2 });
      assert.deepEqual(events.splice(0), live ? [{ count: 1, waited: 0 }, "frame"] : [{ count: 1, waited: 0 }]);
      assert.equal(!!subject.draw_shaders[0].compile_failed, blend_add);
    }
  }
});

test("cull_mode caches enable/cullFace and switches Front/Back/None", () => {
  const { subject, gl, draws } = blend_subject();
  const calls = [];
  Object.assign(gl, mock_gl(), {
    FRONT: 0x0404, BACK: 0x0405,
    enable(cap) { if (cap === gl.CULL_FACE) calls.push("enable"); },
    disable(cap) { if (cap === gl.CULL_FACE) calls.push("disable"); },
    cullFace(face) { calls.push(face); },
  });
  function draw(cull_mode, expected) {
    const before = draws.length;
    subject.FromWasmDrawCall({ shader_id: 1, vao_id: 1, alpha_blend: true, cull_mode, instance_ranges: [{ first: 0, count: 1 }] });
    assert.equal(draws.length, before + 1);
    assert.deepEqual(calls.splice(0), expected);
  }

  draw(0, ["disable"]);
  draw(0, []);
  draw(1, ["enable", gl.BACK]);
  draw(1, []);
  draw(2, [gl.FRONT]);
  draw(2, []);
  draw(1, [gl.BACK]);
  draw(0, ["disable"]);

  // Lose the context with front-face culling enabled. Restore starts disabled, facing back.
  draw(2, ["enable", gl.FRONT]);
  const { draw_shaders, vaos } = subject;
  subject.to_wasm.ToWasmGpuReset = () => Object.assign(subject, { draw_shaders, vaos });
  subject.do_wasm_pump = () => {};
  subject.webgl_context_lost = true;
  subject.handle_webgl_context_restored();
  draw(0, []);
  draw(1, ["enable"]);
  draw(2, [gl.FRONT]);
});

test("cull_mode Front culls CCW on both canvas and texture passes", () => {
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 32;
  const gl = canvas.getContext("webgl2", { preserveDrawingBuffer: true });
  assert.ok(gl, "the pixel guard requires a WebGL2 context");
  const subject = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gl, canvas, memory: { buffer: new ArrayBuffer(128) },
  });
  subject.reset_webgl_objects();
  subject.setup_webgl_context();
  const program = gl.createProgram();
  const compile = (type, source) => {
    const shader = gl.createShader(type);
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    assert.ok(gl.getShaderParameter(shader, gl.COMPILE_STATUS), gl.getShaderInfoLog(shader));
    gl.attachShader(program, shader);
    gl.deleteShader(shader);
  };
  compile(gl.VERTEX_SHADER, `#version 300 es
    layout(location=0) in vec2 position;
    uniform float mp_clip_y_flip;
    void main() {
      gl_Position = vec4(position, 0.0, 1.0);
      if (mp_clip_y_flip > 0.5) gl_Position.y = -gl_Position.y;
    }`);
  compile(gl.FRAGMENT_SHADER, `#version 300 es
    precision mediump float;
    out vec4 color;
    void main() { color = vec4(1.0); }`);
  gl.linkProgram(program);
  assert.ok(gl.getProgramParameter(program, gl.LINK_STATUS), gl.getProgramInfoLog(program));
  const clip_y_flip_loc = gl.getUniformLocation(program, "mp_clip_y_flip");
  assert.ok(clip_y_flip_loc);
  const float_attr = { type_code: 0, gl_type: gl.FLOAT, offset: 0 };
  subject.draw_shaders[0] = {
    program, version: 1, clip_y_flip_loc, texture_locs: [],
    geom_attribs: [{ ...float_attr, loc: 0, size: 2, stride: 8 }],
    inst_attribs: [{ ...float_attr, loc: -1, size: 1, stride: 4 }],
  };

  // The left quad is counter-clockwise and the right quad is clockwise.
  const vertices = new Float32Array(subject.memory.buffer, 8, 12);
  vertices.set([-1, -1, 0, -1, 1, -1, -1, 1, 0, 1, 1, 1]);
  const indices = new Uint16Array(subject.memory.buffer, 56, 12);
  indices.set([0, 1, 4, 0, 4, 3, 1, 5, 2, 1, 4, 5]);
  const empty = { ptr: 0, len: 0 };
  subject.FromWasmAllocArrayBuffer({ buffer_id: 0, data: { ptr: vertices.byteOffset, len: vertices.length }, byte_data: empty });
  subject.FromWasmAllocIndexBuffer({ buffer_id: 0, index_width: 2, data: empty, byte_data: { ptr: indices.byteOffset, len: indices.byteLength } });
  const row = { slab_slot: 0, backing_generation: 1, region: { index: 0, gen: 1 }, byte_off: 0, byte_len: 4 };
  subject.FromWasmCreateInstanceSlab({ ...row, capacity_bytes: 4 });
  subject.FromWasmWriteInstanceRegion({ ...row, parts: [{ ptr: 80, len: 4 }] });
  subject.FromWasmFlushInstanceUploads();
  subject.FromWasmAllocVao({ ...row, vao_id: 0, shader_id: 0, geom_ib_id: 0, geom_vb_id: 0, instance_byte_offset: 0 });
  const range = { off: 0, len: 0 };
  const args = {
    shader_id: 0, vao_id: 0, index_width: 2, instance_ranges: [{ first: 0, count: 1 }],
    pass_uniforms: range, draw_list_uniforms: range, draw_call_uniforms: range, user_uniforms: range, live_uniforms: range,
  };
  const fbo = gl.createFramebuffer();
  const texture = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, texture);
  gl.texStorage2D(gl.TEXTURE_2D, 1, gl.RGBA8, 32, 32);
  gl.bindFramebuffer(gl.FRAMEBUFFER, fbo);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, texture, 0);
  assert.equal(gl.checkFramebufferStatus(gl.FRAMEBUFFER), gl.FRAMEBUFFER_COMPLETE);
  gl.clearColor(0, 0, 0, 1);
  const black = [0, 0, 0, 255], white = [255, 255, 255, 255];
  for (const target of [fbo, null]) {
    gl.bindFramebuffer(gl.FRAMEBUFFER, target);
    subject.texture_pass_front_face_cw = target === fbo;
    for (const [cull_mode, left, right] of [[0, white, white], [1, white, black], [2, black, white]]) {
      gl.clear(gl.COLOR_BUFFER_BIT);
      subject.FromWasmDrawCall({ ...args, cull_mode });
      for (const [x, expected] of [[8, left], [24, right]]) {
        const pixel = new Uint8Array(4);
        gl.readPixels(x, 16, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, pixel);
        assert.deepEqual(Array.from(pixel), expected, `${target ? "texture" : "canvas"}, mode ${cull_mode}, x=${x}`);
      }
    }
  }
  gl.deleteFramebuffer(fbo);
  gl.deleteTexture(texture);
  gl.deleteVertexArray(subject.vaos[0].gl_vao);
  gl.deleteBuffer(subject.array_buffers[0].gl_buf);
  gl.deleteBuffer(subject.index_buffers[0].gl_buf);
  gl.deleteBuffer(subject.instance_slabs.get(0).gl_buf);
  gl.deleteProgram(program);
});

test("Add blends color and alpha with ONE/ONE and restores Over after the draw", () => {
  const { subject, gl, state, draws } = blend_subject();
  const args = { shader_id: 1, vao_id: 1, alpha_blend: true, instance_ranges: [{ first: 0, count: 1 }] };
  subject.FromWasmDrawCall({ ...args, blend_add: true });
  assert.deepEqual(draws[0], { enabled: true, factors: [gl.ONE, gl.ONE, gl.ONE, gl.ONE], equation: [gl.FUNC_ADD, gl.FUNC_ADD] });
  const over = [gl.ONE, gl.ONE_MINUS_SRC_ALPHA, gl.ONE, gl.ONE_MINUS_SRC_ALPHA];
  subject.FromWasmDrawCall({ ...args, blend_max: true });
  subject.FromWasmDrawCall(args);
  subject.FromWasmDrawCall({ ...args, blend_add: true, alpha_blend: false });
  subject.FromWasmDrawCall(args);
  assert.deepEqual(draws[1], { enabled: true, factors: over, equation: [gl.MAX, gl.MAX] });
  assert.deepEqual(draws[2], { enabled: true, factors: over, equation: [gl.FUNC_ADD, gl.FUNC_ADD] });
  assert.equal(draws[3].enabled, false);
  assert.deepEqual(draws[4], { enabled: true, factors: over, equation: [gl.FUNC_ADD, gl.FUNC_ADD] });
});

test("blend state is set lazily and only when the mode changes", () => {
  const { subject, gl, draws } = blend_subject();
  const calls = [];
  for (const name of ["enable", "disable", "blendFunc", "blendEquationSeparate"]) {
    const original = gl[name];
    gl[name] = function (...a) {
      if (a[0] === gl.BLEND || !name.startsWith("dis") && !name.startsWith("en")) calls.push(name);
      return original.apply(this, a);
    };
  }
  const opaque = { shader_id: 1, vao_id: 1, alpha_blend: false, instance_ranges: [{ first: 0, count: 1 }] };
  const over = { ...opaque, alpha_blend: true };
  subject.FromWasmDrawCall(over);
  assert.deepEqual(calls, [], "Over is the pass default");
  for (let i = 0; i < 3; i++) subject.FromWasmDrawCall(opaque);
  assert.deepEqual(calls, ["disable"], "consecutive opaque draws disable blending once");
  subject.FromWasmDrawCall({ ...over, blend_max: true });
  assert.deepEqual(calls.slice(1), ["enable", "blendEquationSeparate"], "Off to Max leaves the Over function alone");
  assert.deepEqual(draws.at(-1).equation, [gl.MAX, gl.MAX]);
  subject.FromWasmDrawCall({ ...over, blend_add: true });
  assert.deepEqual(draws.at(-1), { enabled: true, factors: [gl.ONE, gl.ONE, gl.ONE, gl.ONE], equation: [gl.FUNC_ADD, gl.FUNC_ADD] });
  subject.FromWasmDrawCall(opaque);
  subject.FromWasmDrawCall(over);
  assert.deepEqual(draws.at(-1), { enabled: true, factors: [gl.ONE, gl.ONE_MINUS_SRC_ALPHA, gl.ONE, gl.ONE_MINUS_SRC_ALPHA], equation: [gl.FUNC_ADD, gl.FUNC_ADD] },
    "Over after Add through Off restores the function");
  subject.reset_draw_state();
  calls.length = 0;
  subject.FromWasmDrawCall(opaque);
  assert.deepEqual(calls, ["disable"]);
});

test("unsupported Add fails once with its shader name and missing float capability", () => {
  for (const [format, capability] of [[3, "EXT_color_buffer_float"], [2, "EXT_float_blend"]]) {
    for (const compile of [true, false]) {
      const { subject, draws } = blend_subject();
      subject[capability === "EXT_color_buffer_float" ? "ext_color_buffer_float" : "ext_float_blend"] = null;
      subject.render_color_targets = [{ format }];
      // A rejected framebuffer still reports the Add pipeline's missing capability.
      subject.render_target_rejected = capability === "EXT_color_buffer_float";
      const before = gl_messages.errors.length;
      let done = 0;
      subject.to_wasm.ToWasmWebGLShadersDone = ({ count }) => { done += count; };
      if (compile) {
        subject.FromWasmCompileWebGLShader({ shader_id: 1, shader_name: "hdr_accumulation", color_format: format, blend_add: true });
      }
      for (let i = 0; i < 2; i++) subject.FromWasmDrawCall({ shader_id: 1, vao_id: 1, alpha_blend: true, blend_add: true });
      assert.equal(subject.draw_shaders[1].compile_failed, true);
      assert.equal(draws.length, 0);
      assert.equal(gl_messages.errors.length, before + 1);
      const message = gl_messages.errors.at(-1).join(" ");
      assert.match(message, /hdr_accumulation/);
      assert.ok(message.includes(capability));
      assert.equal(done, compile ? 1 : 0, "a completed shader does not finish its compile twice");
    }
  }
  const { subject } = blend_subject();
  subject.ext_float_blend = null;
  assert.equal(subject.add_blend_error(3), null, "RGBA16F only needs EXT_color_buffer_float");
  assert.equal(subject.add_blend_error(0), null, "normalized targets need no float extension");
});

test("webgl2_multi_sampler_same_texture_and_unit_limit", () => {
  const inputs = [
    { name: "tex_img", ty: "sampler2D", slot: 0, stages: 2, filter: 0, address: 1, compare: false, anisotropy: 1 },
    { name: "mp_s1_img", ty: "sampler2D", slot: 0, stages: 2, filter: 1, address: 0, compare: false, anisotropy: 16 },
  ];
  const range = { off: 0, len: 0 };
  const args = {
    shader_id: 1, vao_id: 1, textures: [7], index_width: 2, instance_ranges: [{ first: 0, count: 1 }],
    pass_uniforms: range, draw_list_uniforms: range, draw_call_uniforms: range, user_uniforms: range, live_uniforms: range,
  };
  const { subject, gl, draws } = blend_subject();
  const created = [], assigned = [], bound = [], images = [], deleted = [];
  let unit;
  Object.assign(gl, {
    TEXTURE0: 100, TEXTURE_2D: 101, TEXTURE_2D_ARRAY: 102, FLOAT: 103,
    TEXTURE_MIN_FILTER: 1, TEXTURE_MAG_FILTER: 2, TEXTURE_WRAP_S: 3, TEXTURE_WRAP_T: 4, TEXTURE_WRAP_R: 5,
    LINEAR: 6, NEAREST: 7, LINEAR_MIPMAP_LINEAR: 8, NEAREST_MIPMAP_LINEAR: 9, REPEAT: 10, CLAMP_TO_EDGE: 11,
    getProgramParameter: program => program.linked,
    getProgramInfoLog: () => "driver link log", getShaderParameter: () => true,
    getUniformLocation: (_, name) => ["mp_inst_data", ...inputs.map(b => b.name)].includes(name) ? { name } : null,
    getUniformBlockIndex: () => 0xffff_ffff, INVALID_INDEX: 0xffff_ffff, getAttribLocation: () => -1,
    createSampler() { const sampler = { id: created.length, params: {} }; created.push(sampler); return sampler; },
    samplerParameteri: (sampler, key, value) => { sampler.params[key] = value; },
    samplerParameterf: (sampler, key, value) => { sampler.params[key] = value; },
    uniform1i: (loc, value) => assigned.push([loc.name, value]),
    activeTexture: value => { unit = value - gl.TEXTURE0; },
    bindSampler: (unit, sampler) => bound.push([unit, sampler]),
    bindTexture: (target, texture) => images.push([unit, target, texture]),
    deleteProgram: program => deleted.push(program),
  });
  const image = { _texture_target: gl.TEXTURE_2D, _filterable: true }, mirror = {};
  const vao = subject.vaos[1];
  const slab = { gl_buf: vao.instance_gl_buf, valid: true, backing_generation: 1, regions: new Map([[0, { gen: 1, byte_off: 0, byte_len: 4 }]]),
    mirror };
  Object.assign(vao, { geom_vb_id: 0, geom_ib_id: 0, slab_slot: 0, backing_generation: 1, region: { index: 0, gen: 1 },
    byte_off: 0, byte_len: 4, instance_start: 0 });
  Object.assign(subject, {
    array_buffers: [{ valid: true, gl_buf: vao.geometry_gl_buf, byte_length: 24 }],
    instance_slabs: new Map([[0, slab]]),
    index_buffers: [{ valid: true, gl_buf: vao.index_gl_buf, index_width: 2, length: 3, max_index: 2 }],
    textures: [], max_vertex_attribs: 8,
    nearest_samplers: Array.from({ length: 8 }, (_, id) => ({ nearest: id })),
    anisotropy_ext: { TEXTURE_MAX_ANISOTROPY_EXT: 12 }, max_anisotropy: 8,
    webgl_limits: { max_vertex_texture_units: 1, max_fragment_texture_units: 2, max_combined_texture_units: 3 },
  });
  delete subject.preflight_webgl_draw;
  subject.textures[7] = image;
  const descriptor = linked => ({
    shader_id: 1, shader_name: "two_samplers", program: { linked }, vsh: {}, fsh: {}, status_ms: 0,
    geometry_slots: 0, instance_slots: 1, vertex: "uniform highp usampler2DArray mp_inst_data;",
    textures: inputs,
  });
  assert.equal(subject.finish_webgl_shader(descriptor(true)), true);
  assert.deepEqual(assigned, [["tex_img", 0], ["mp_s1_img", 1], ["mp_inst_data", 2]]);
  assert.equal(created.length, 2);
  for (const axis of [gl.TEXTURE_WRAP_S, gl.TEXTURE_WRAP_T, gl.TEXTURE_WRAP_R]) {
    assert.equal(created[0].params[axis], gl.CLAMP_TO_EDGE);
    assert.equal(created[1].params[axis], gl.REPEAT);
  }
  assert.deepEqual(created.map(s => [s.params[gl.TEXTURE_MIN_FILTER], s.params[gl.TEXTURE_MAG_FILTER]]),
    [[gl.NEAREST_MIPMAP_LINEAR, gl.NEAREST], [gl.LINEAR_MIPMAP_LINEAR, gl.LINEAR]]);
  assert.equal(created[1].params[subject.anisotropy_ext.TEXTURE_MAX_ANISOTROPY_EXT], 8);
  subject.FromWasmDrawCall(args);
  assert.equal(draws.length, 1);
  assert.deepEqual(images, [[0, gl.TEXTURE_2D, image], [1, gl.TEXTURE_2D, image], [2, gl.TEXTURE_2D_ARRAY, mirror]]);
  assert.deepEqual(bound, [[0, created[0]], [1, created[1]], [2, null]]);
  image._filterable = false;
  subject.FromWasmDrawCall(args);
  assert.equal(images.length, 3, "the same textures stay bound");
  assert.deepEqual(bound.slice(3), [[0, subject.nearest_samplers[2]], [1, subject.nearest_samplers[0]]]);
  subject.webgl_limits.max_combined_texture_units = 2;
  for (const linked of [true, false]) {
    const rejected = descriptor(linked);
    assert.equal(subject.finish_webgl_shader(rejected), false);
    assert.equal(deleted.at(-1), rejected.program);
    const message = gl_messages.errors.at(-1).join(" ");
    assert.match(message, /compile_fail\.units shader two_samplers/);
    assert.match(message, /vertex=1 \(max 1\), fragment=2 \(max 2\), combined=3 \(max 2\)/);
    assert.match(message, /logical_textures=1, extra_sampler_pairs=1, pick_twins=0, inst_data=1/);
    if (!linked) assert.match(message, /driver link log/);
  }
  assert.equal(created.length, 2, "overflow creates no shader samplers");
  assert.equal(assigned.length, 3, "draws and rejected links assign no units");

  const canvas = document.createElement("canvas");
  canvas.width = 2;
  canvas.height = 1;
  const gpu = canvas.getContext("webgl2", { antialias: false, preserveDrawingBuffer: true });
  assert.ok(gpu, "pixel readback needs WebGL2");
  const live = Object.assign(Object.create(web_gl.WasmWebGL.prototype), {
    gl: gpu, canvas, memory: { buffer: new ArrayBuffer(128) },
    to_wasm: { ToWasmWebGLShadersDone() {} }, schedule_webgl_shader_summary() {},
  });
  live.reset_webgl_objects();
  live.setup_webgl_context();
  live.parallel_shader_compile = null;
  live.FromWasmCompileWebGLShader({
    shader_id: 1, shader_name: "two_samplers", textures: inputs.map(b => ({ ...b, anisotropy: 1 })),
    geometry_slots: 2, instance_slots: 1,
    vertex: `#version 300 es
      in vec2 packed_geometry_0;
      void main() { gl_Position = vec4(packed_geometry_0, 0., 1.); }`,
    pixel: `#version 300 es
      precision highp float;
      uniform sampler2D tex_img;
      uniform sampler2D mp_s1_img;
      out vec4 color;
      void main() {
        vec2 uv = vec2(1.5, 0.5);
        color = gl_FragCoord.x < 1.0 ? texture(tex_img, uv) : texture(mp_s1_img, uv);
      }`,
  });
  assert.equal(live.draw_shaders[1].linked, true);
  new Float32Array(live.memory.buffer, 8, 6).set([-1, -1, 3, -1, -1, 3]);
  new Uint16Array(live.memory.buffer, 32, 3).set([0, 1, 2]);
  // BGRA words with intensity 254 give an exactly representable half-intensity blend.
  new Uint32Array(live.memory.buffer, 64, 4).set([0xfffe0000, 0xff0000fe, 0xff0000fe, 0xfffe0000]);
  const empty = { ptr: 0, len: 0 };
  live.FromWasmAllocTextureImage2D_BGRAu8_32({ texture_id: 7, width: 2, height: 2, data: { ptr: 64, len: 4 } });
  gpu.bindTexture(gpu.TEXTURE_2D, live.textures[7]);
  assert.equal(gpu.getTexParameter(gpu.TEXTURE_2D, gpu.TEXTURE_MAX_LEVEL), 0);
  live.FromWasmAllocArrayBuffer({ buffer_id: 0, data: { ptr: 8, len: 6 }, byte_data: empty });
  live.FromWasmAllocIndexBuffer({ buffer_id: 0, index_width: 2, data: empty, byte_data: { ptr: 32, len: 6 } });
  const row = { slab_slot: 0, backing_generation: 1, region: { index: 0, gen: 1 }, byte_off: 0, byte_len: 4 };
  live.FromWasmCreateInstanceSlab({ ...row, capacity_bytes: 4 });
  live.FromWasmWriteInstanceRegion({ ...row, parts: [{ ptr: 40, len: 4 }] });
  live.FromWasmFlushInstanceUploads();
  live.FromWasmAllocVao({ ...row, vao_id: 1, shader_id: 1, geom_ib_id: 0, geom_vb_id: 0, instance_byte_offset: 0 });
  gpu.disable(gpu.DITHER);
  live.FromWasmDrawCall(args);
  const pixels = new Uint8Array(8);
  gpu.readPixels(0, 0, 2, 1, gpu.RGBA, gpu.UNSIGNED_BYTE, pixels);
  assert.equal(gpu.getError(), gpu.NO_ERROR);
  assert.deepEqual([...pixels], [254, 0, 0, 255, 127, 0, 127, 255]);
  for (const b of live.draw_shaders[1].texture_locs) gpu.deleteSampler(b.sampler);
  for (const sampler of live.nearest_samplers) gpu.deleteSampler(sampler);
  gpu.deleteProgram(live.draw_shaders[1].program);
  gpu.deleteTexture(live.textures[7]);
  gpu.deleteVertexArray(live.vaos[1].gl_vao);
  gpu.deleteBuffer(live.array_buffers[0].gl_buf);
  gpu.deleteBuffer(live.index_buffers[0].gl_buf);
  gpu.deleteBuffer(live.instance_slabs.get(0).gl_buf);
});
