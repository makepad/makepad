const AUDIO_WORKLET_SIGNAL_BATCHING = 8;
const SPLIT_SLOT_EXPORT_PREFIX = "$s";

function patch_split_table(primary_exports, secondary_exports) {
    const split_table = primary_exports.$s;
    if (!(split_table instanceof WebAssembly.Table)) {
        throw new Error("primary wasm missing $s export");
    }
    for (const [name, value] of Object.entries(secondary_exports)) {
        if (!name.startsWith(SPLIT_SLOT_EXPORT_PREFIX)) {
            continue;
        }
        const slot = Number.parseInt(name.slice(SPLIT_SLOT_EXPORT_PREFIX.length), 10);
        if (!Number.isInteger(slot)) {
            continue;
        }
        split_table.set(slot, value);
    }
}

class AudioWorklet extends AudioWorkletProcessor {
    constructor(options) {
        super(options);

        let thread_info = options.processorOptions.thread_info;

        const instantiate_secondary = async (primary_wasm, env) => {
            if (!thread_info.secondary_module) {
                return;
            }
            const secondary_instance = await WebAssembly.instantiate(thread_info.secondary_module, {
                env,
                $p: primary_wasm.exports
            });
            patch_split_table(primary_wasm.exports, secondary_instance.exports);
        };

        function chars_to_string(chars_ptr, len) {
            let out = "";
            let array = new Uint32Array(thread_info.memory.buffer, chars_ptr, len);
            for (let i = 0; i < len; i++) {
                out += String.fromCharCode(array[i]);
            }
            return out
        }

        let env = {
            memory: thread_info.memory,

            js_console_error: (chars_ptr, len) => {
                this.port.postMessage({
                    message_type: "console_error",
                    value: chars_to_string(chars_ptr, len)
                });
            },

            js_console_log: (chars_ptr, len) => {
                this.port.postMessage({
                    message_type: "console_log",
                    value: chars_to_string(chars_ptr, len)
                });
            },
            js_web_socket_send_string(id, str_ptr, str_len) {
            },

            js_web_socket_send_binary(id, bin_ptr, bin_len) {
            },

            js_open_web_socket: (id, url_ptr, url_len) => {

            }
        };
        // The module declares every import the platform links against — threads, clocks,
        // the network — and WebAssembly.instantiate refuses the whole module when one is
        // missing, which left the audio thread without a callback. Complete the set from
        // the module's own import list: clocks tell the time, a wake reaches the UI thread
        // through the port, and everything else (spawning, sockets, HTTP) is not something
        // the audio thread does, so those stubs report and return.
        const report = (text) => this.port.postMessage({ message_type: "console_error", value: text });
        // A split build can import the clocks and other functions only in the secondary.
        let imports = WebAssembly.Module.imports(thread_info.module);
        if (thread_info.secondary_module) {
            imports = imports.concat(WebAssembly.Module.imports(thread_info.secondary_module));
        }
        for (const imp of imports) {
            if (imp.module !== "env" || imp.kind !== "function" || env[imp.name] !== undefined) continue;
            const name = imp.name;
            if (name === "js_time_now") {
                env[name] = () => Date.now() / 1000.0;
            } else if (name === "js_monotonic_now") {
                // The UI thread's clock (performance.now(), from the page's time
                // origin): a worklet has no performance clock of its own.
                const origin = options.processorOptions.time_origin || 0;
                env[name] = () => (Date.now() - origin) / 1000.0;
            } else if (name === "js_wake_ui") {
                env[name] = () => this.port.postMessage({ message_type: "wake_ui" });
            } else {
                env[name] = (..._args) => { report("audio thread: " + name + " is not available on the audio thread"); return 0; };
            }
        }
        WebAssembly.instantiate(thread_info.module, { env }).then(async wasm => {
            await instantiate_secondary(wasm, env);

            wasm.exports.__stack_pointer.value = thread_info.stack_ptr;
            wasm.exports.__wasm_init_tls(thread_info.tls_ptr);
            // A worklet may not block: its waits spin (the optimiser's
            // `waits` pass).
            if (wasm.exports.__makepad_cannot_block instanceof WebAssembly.Global) {
                wasm.exports.__makepad_cannot_block.value = 1;
            }

            this._context = {
                exports: wasm.exports,
                memory: env.memory,
                f32: new Float32Array(env.memory.buffer),
                started: { message_type: "audio_callback_started", sample_rate: 0, frames: 0, channels: 0 },
                context_ptr: thread_info.context_ptr,
            }
        }).catch(error => {
            this.port.postMessage({
                message_type: "console_error",
                value: "Cannot instantiate wasm" + error
            });
        })
    }

    process(inputs, outputs, parameters) {
        // A throw inside process() kills the processor silently (the page only sees an
        // ErrorEvent without a message): report it once with the real text, then stop.
        try {
            return this.process_inner(inputs, outputs, parameters);
        } catch (error) {
            if (!this._reported) {
                this._reported = true;
                this.port.postMessage({
                    message_type: "console_error",
                    value: "audio worklet: process threw: " + (error && error.stack ? error.stack : error)
                });
            }
            return false;
        }
    }

    process_inner(inputs, outputs, parameters) {
        if (this._context !== undefined) {
            let context = this._context;

            let frames = outputs[0][0].length;
            let channels = outputs[0].length;

            // The block's first frame (the context's frame counter); when it is heard is
            // unknown here (NaN: no time): a worklet has no clock of the page's.
            let output_ptr = context.exports.wasm_audio_output_entrypoint(
                context.context_ptr,
                frames,
                channels,
                sampleRate,
                currentFrame,
                NaN,
            );

            if (context.started) {
                context.started.sample_rate = sampleRate;
                context.started.frames = frames;
                context.started.channels = channels;
                this.port.postMessage(context.started);
                context.started = null;
            }

            // A shared memory view still covers the original pages after growth.
            // Refresh only if the output buffer itself moved past those pages.
            const ptr_f32 = output_ptr >>> 2;
            if (ptr_f32 + frames * channels > context.f32.length) {
                context.f32 = new Float32Array(context.memory.buffer);
            }
            let f32 = context.f32;
            // lets copy the values from wasm to the output buffer
            for (let c = 0; c < channels; c++) {
                let base = c * frames + ptr_f32;
                let out = outputs[0][c];
                for (let i = 0; i < frames; i++) {
                    out[i] = f32[base + i];
                }
            }
        }
        return true;
    }
}

registerProcessor('audio-worklet', AudioWorklet);
