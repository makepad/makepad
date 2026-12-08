(() => {
    const listeners = new WeakMap(), handlers = new WeakMap();
    class WorkletGlobalScope {}
    class AudioWorkletGlobalScope extends WorkletGlobalScope {}
    Object.setPrototypeOf(globalThis, AudioWorkletGlobalScope.prototype);
    class MessagePort {
        constructor() { throw new TypeError("Illegal constructor"); }
        get onmessage() { return handlers.get(this) || null; }
        set onmessage(f) {
            handlers.set(this, typeof f === 'function' ? f : null);
            if (typeof f === 'function') this.start();
        }
        addEventListener(type, f) {
            if (!f) return;
            let map = listeners.get(this);
            if (!map) listeners.set(this, map = new Map());
            let set = map.get(type);
            if (!set) map.set(type, set = new Set());
            set.add(f);
        }
        removeEventListener(type, f) {
            let map = listeners.get(this), set = map && map.get(type);
            if (set) set.delete(f);
        }
    }
    Object.assign(globalThis, {WorkletGlobalScope, AudioWorkletGlobalScope, MessagePort});
    return function(port, event) {
        const f = event.type === "message" ? handlers.get(port) : port.onmessageerror;
        if (typeof f === "function") f.call(port, event);
        let map = listeners.get(port), set = map && map.get(event.type);
        if (set) for (const listener of set) {
            if (typeof listener === "function") listener.call(port, event);
            else listener.handleEvent(event);
        }
    };
})()
