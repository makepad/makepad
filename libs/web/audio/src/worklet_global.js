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
    // DOMException is exposed in every global. Legacy codes are positions in this list.
    const LEGACY = ("IndexSize DomstringSize HierarchyRequest WrongDocument InvalidCharacter NoDataAllowed "
        + "NoModificationAllowed NotFound NotSupported InuseAttribute InvalidState Syntax InvalidModification "
        + "Namespace InvalidAccess Validation TypeMismatch Security Network Abort UrlMismatch QuotaExceeded "
        + "Timeout InvalidNodeType DataClone").split(" ");
    // These legacy constants have no error name of their own any more.
    const RETIRED = new Set(["DomstringSize", "NoDataAllowed", "Validation"]);
    const exceptions = new WeakMap(), limits = new WeakMap();
    const slot = (map, o) => {
        const value = map.get(o);
        if (!value) throw new TypeError("Illegal invocation");
        return value;
    };
    // `Error`'s constructor reads `name` for the stack, before the new object has its slots.
    let constructing = false;
    const text = (o, key) => constructing && !exceptions.has(o) ? "" : slot(exceptions, o)[key];
    class DOMException extends Error {
        constructor(message = "", name = "Error") {
            constructing = true;
            super();
            constructing = false;
            exceptions.set(this, {message: String(message), name: String(name)});
        }
        get name() { return text(this, "name"); }
        get message() { return text(this, "message"); }
        get code() {
            const name = slot(exceptions, this).name;
            return 1 + LEGACY.findIndex(n => !RETIRED.has(n) && name === (n === "UrlMismatch" ? "URLMismatchError" : n + "Error"));
        }
    }
    LEGACY.forEach((n, i) => {
        const key = n.replace(/([a-z])([A-Z])/g, "$1_$2").toUpperCase() + "_ERR";
        for (const target of [DOMException, DOMException.prototype])
            Object.defineProperty(target, key, {value: i + 1, enumerable: true});
    });
    const limit = value => {
        if (value === undefined) return null;
        const n = Number(value);
        if (!Number.isFinite(n)) throw new TypeError("Value is not a finite floating-point number");
        if (n < 0) throw new RangeError("quota and requested must not be negative");
        return n;
    };
    class QuotaExceededError extends DOMException {
        constructor(message = "", options = {}) {
            super(message, "QuotaExceededError");
            const quota = limit(options?.quota), requested = limit(options?.requested);
            if (quota !== null && requested !== null && requested < quota)
                throw new RangeError("requested must not be less than quota");
            limits.set(this, {quota, requested});
        }
        get quota() { return slot(limits, this).quota; }
        get requested() { return slot(limits, this).requested; }
    }
    for (const [name, value] of [["DOMException", DOMException], ["QuotaExceededError", QuotaExceededError]]) {
        Object.defineProperty(value.prototype, Symbol.toStringTag, {value: name, configurable: true});
        Object.defineProperty(globalThis, name, {value, writable: true, configurable: true});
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
