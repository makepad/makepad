import { assert, read_text, test } from "makepad-web-test";

test("web_audio_worklet resolves imports of both halves of a split program", async () => {
  const primary = [{ module: "env", kind: "function", name: "js_time_now" }];
  const secondary = ["js_monotonic_now", "js_wake_ui"].map(name => ({ module: "env", kind: "function", name }));
  const boot = Promise.withResolvers();
  const memory = new WebAssembly.Memory({ initial: 1, maximum: 3, shared: true });
  let woke = false, started = 0, views = 0, ptr = 16;
  class Samples extends Float32Array {
    constructor(buffer) { super(buffer); views++; }
  }
  class Processor {
    port = { postMessage(message) {
      if (message.message_type === "audio_callback_started") started++;
      if (message.message_type === "wake_ui") woke = true;
      if (message.message_type === "console_error") boot.reject(new Error(message.value));
    }};
  }
  const wasm = {
    Module: { imports: module => module },
    Table: WebAssembly.Table,
    Global: WebAssembly.Global,
    async instantiate(module, { env, $p }) {
      if (module === primary) {
        assert.ok(Number.isFinite(env.js_time_now()));
        return { exports: {
          $s: new WebAssembly.Table({ element: "anyfunc", initial: 0 }),
          __stack_pointer: {},
          __wasm_init_tls: boot.resolve,
          wasm_audio_output_entrypoint: () => ptr,
        }};
      }
      assert.equal(module, secondary);
      assert.ok($p.$s instanceof WebAssembly.Table);
      assert.ok(Number.isFinite(env.js_monotonic_now()));
      env.js_wake_ui();
      return { exports: {} };
    },
  };
  const source = read_text(new URL("./audio_worklet.js", import.meta.url));
  let Worklet;
  new Function("AudioWorkletProcessor", "registerProcessor", "WebAssembly", "sampleRate", "currentFrame", "Float32Array", source)(
    Processor, (_, cls) => { Worklet = cls; }, wasm, 48000, 0, Samples,
  );
  const worklet = new Worklet({ processorOptions: { thread_info: { memory, module: primary, secondary_module: secondary, tls_ptr: 48 } } });
  assert.equal(await boot.promise, 48);
  assert.ok(woke);
  assert.equal(views, 1, "the worklet prepares its sample view at startup");
  const out = [new Float32Array(128), new Float32Array(128)];
  function render(value) {
    const samples = new Float32Array(memory.buffer, ptr, 256);
    samples[0] = value;
    samples[255] = -value;
    assert.ok(worklet.process([], [out]));
    assert.equal(out[0][0], value);
    assert.equal(out[1][127], -value);
  }
  render(0.5);
  memory.grow(1);
  render(0.25);
  assert.equal(views, 1, "growing another part of the heap does not allocate on the audio thread");
  ptr = 65536;
  render(0.75);
  assert.equal(views, 2, "moving the buffer beyond the view refreshes it");
  assert.equal(started, 1);
});
