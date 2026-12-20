// Page-side WebIDL wrappers. Fetch and promise settlement run on the document
// event loop. The native methods captured below never evaluate modules here.
(() => {
    const proto = AudioWorklet.prototype;
    const base = proto.contextBase, requests = proto.moduleRequests, submit = proto.submitModule, armClose = proto.armClose;
    const sharedPort = proto.sharedPort;
    delete proto.sharedPort;
    delete proto.contextBase;
    delete proto.moduleRequests;
    delete proto.submitModule;
    delete proto.armClose;
    function completion(port) {
        return new Promise((resolve, reject) => {
            port.onmessage = event => {
                port.close();
                if (!event.data) { resolve(); return; }
                const i = event.data.indexOf('\n');
                const name = event.data.slice(0, i), msg = event.data.slice(i + 1);
                if (name === 'TypeError') reject(new TypeError(msg));
                else if (name === 'SyntaxError') reject(new SyntaxError(msg));
                else if (name === 'RangeError') reject(new RangeError(msg));
                else reject(new DOMException(msg, name));
            };
        });
    }
    const nativeClose = Function.prototype.call.bind(AudioContext.prototype.close);
    Object.defineProperty(AudioContext.prototype, 'close', {
        writable: true, configurable: true,
        value: function close() {
            let port, closed;
            try {
                port = armClose(this);
                closed = nativeClose(this);
            } catch (error) {
                return Promise.reject(error);
            }
            return port ? closed.then(() => completion(port)) : closed;
        }
    });
    const scopes = new WeakMap(), contexts = new WeakMap();
    const fetchScript = fetch, resolveURL = URL;
    const attribute = (target, source) => Object.defineProperties(target, Object.getOwnPropertyDescriptors(source));
    attribute(BaseAudioContext.prototype, {
        get audioWorklet() {
            base(this);
            if (!scopes.has(this)) {
                const worklet = Object.create(proto);
                scopes.set(this, worklet);
                contexts.set(worklet, this);
            }
            return scopes.get(this);
        }
    });
    const ports = new WeakMap();
    attribute(proto, {
        get port() {
            if (!ports.has(this)) ports.set(this, sharedPort(contexts.get(this)));
            return ports.get(this);
        }
    });
    const modules = new WeakMap();
    async function load(ctx, root, credentials) {
        const entries = [], pending = [root], visited = new Set();
        while (pending.length) {
            const requested = pending.pop();
            if (visited.has(requested)) continue;
            visited.add(requested);
            let response, source;
            try {
                response = await fetchScript(requested, {credentials, mode: 'cors'});
                if (!response.ok) throw new Error('HTTP ' + response.status);
                source = await response.text();
            } catch (error) {
                throw new DOMException(String(error), 'AbortError');
            }
            const finalURL = response.url || requested;
            entries.push([requested, source, finalURL]);
            for (const dep of requests(source, finalURL, response.headers.get('Content-Type'))) {
                if (!visited.has(dep)) pending.push(dep);
            }
        }
        await completion(submit(ctx, root, entries));
    }
    Object.defineProperty(Worklet.prototype, 'addModule', {
        writable: true, configurable: true,
        async value(url, options = {}) {
            const ctx = contexts.get(this), root = new resolveURL(url, base(ctx)).href;
            if (ctx.state === 'closed') throw new DOMException('Audio context is closed', 'InvalidStateError');
            const credentials = options.credentials === undefined ? 'same-origin' : options.credentials;
            let cache = modules.get(this);
            if (!cache) { cache = new Map(); modules.set(this, cache); }
            if (!cache.has(root)) cache.set(root, load(ctx, root, credentials));
            await cache.get(root);
        }
    });

    const node = AudioWorkletNode.prototype, backing = node.paramMap;
    delete node.paramMap;
    const maps = new WeakMap(), wrappers = new WeakMap(), mapProto = AudioParamMap.prototype;
    attribute(node, {get parameters() {
        const inner = backing.call(this);
        if (!wrappers.has(inner)) {
            const view = Object.create(mapProto);
            wrappers.set(inner, view);
            maps.set(view, inner);
        }
        return wrappers.get(inner);
    }});
    for (const key of ['get', 'has', 'keys', 'values', 'entries']) {
        const method = Map.prototype[key];
        const value = function(...args) { return method.apply(maps.get(this), args); };
        Object.defineProperties(value, {name: {value: key, configurable: true},
            length: {value: method.length, configurable: true}});
        Object.defineProperty(mapProto, key, {value, configurable: true, writable: true, enumerable: true});
    }
    // A maplike's `@@iterator` is its `entries` function.
    Object.defineProperty(mapProto, Symbol.iterator, {value: mapProto.entries, configurable: true, writable: true});
    // An accessor literal names its getter "get size".
    Object.defineProperty(mapProto, 'size',
        Object.getOwnPropertyDescriptor({get size() { return maps.get(this).size; }}, 'size'));
    Object.defineProperty(mapProto, 'forEach', {configurable: true, writable: true, enumerable: true,
        value: {forEach(callback) {
            const receiver = arguments[1];
            maps.get(this).forEach((value, key) => callback.call(receiver, value, key, this));
        }}.forEach});
})();
