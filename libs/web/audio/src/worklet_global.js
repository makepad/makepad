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
    // Event is exposed in every global. Its timeStamp is the scope's own clock (milliseconds).
    const prevented = new WeakSet();
    class Event {
        constructor(type, init) {
            if (arguments.length < 1) throw new TypeError("Event requires a type");
            const o = init == null ? {} : init;
            Object.defineProperties(this, {
                type: {value: String(type), enumerable: true},
                bubbles: {value: !!o.bubbles, enumerable: true},
                cancelable: {value: !!o.cancelable, enumerable: true},
                composed: {value: !!o.composed, enumerable: true},
                timeStamp: {value: globalThis.currentTime * 1000, enumerable: true},
                defaultPrevented: {get() { return prevented.has(this); }, enumerable: true},
            });
        }
        preventDefault() { if (this.cancelable) prevented.add(this); }
    }
    Object.assign(globalThis, {WorkletGlobalScope, AudioWorkletGlobalScope, MessagePort, Event});
    return function(port, event) {
        const f = event.type === "message" ? handlers.get(port) : port.onmessageerror;
        if (typeof f === "function") { try { f.call(port, event); } catch (_) {} }
        let map = listeners.get(port), set = map && map.get(event.type);
        if (set) for (const listener of [...set]) {
            try {
                if (typeof listener === "function") listener.call(port, event);
                else listener.handleEvent(event);
            } catch (_) {}
        }
    };
})()
