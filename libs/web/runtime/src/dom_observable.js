(function () {
"use strict";
// The DOM `Observable` API: `Observable`, `Subscriber` and `EventTarget.when()`.
// `hooks.detached()` answers whether this realm's frame left the page, and
// `hooks.onAbort(signal, algorithm)` runs `algorithm` before the abort event.
return function (hooks) {
  const window_ = globalThis, Promise_ = Promise, AbortController_ = AbortController, AbortSignal_ = AbortSignal;
  const addListener = EventTarget.prototype.addEventListener;
  const any = AbortSignal.any.bind(AbortSignal), report = window_.reportError.bind(window_);
  const aborted = Object.getOwnPropertyDescriptor(AbortSignal.prototype, "aborted").get;
  // None of a removed frame's observers are called.
  const detached = hooks.detached, onAbort = hooks.onAbort;

  const attempt = (callback, value) => {
    try { callback(value); } catch (e) { report(e); }
  };
  const isObject = v => v !== null && (typeof v === "object" || typeof v === "function");
  const required = (args, n) => {
    if (args.length < n) throw new TypeError(n + " argument(s) required, but only " + args.length + " present");
  };
  const callable = v => {
    if (typeof v !== "function") throw new TypeError("The callback is not a function");
    return v;
  };
  const amount = v => {
    // `unsigned long long`: a negative count wraps to one no source reaches.
    const n = Math.trunc(Number(v));
    return !Number.isFinite(n) ? 0 : n < 0 ? Infinity : n + 0;
  };
  // A Web IDL dictionary of callbacks, its members read in lexicographical order.
  function callbacks(value, names) {
    const out = {};
    if (typeof value === "function") { out.next = value; return out; }
    if (value === undefined || value === null) return out;
    if (!isObject(value)) throw new TypeError("The observer is neither a function nor an object");
    for (const name of names) {
      const member = value[name];
      if (member !== undefined) out[name] = callable(member);
    }
    return out;
  }
  function signalOf(options) {
    if (options === undefined || options === null) return undefined;
    if (!isObject(options)) throw new TypeError("The options are not an object");
    const signal = options.signal;
    if (signal !== undefined) aborted.call(signal);
    return signal;
  }

  // Subscriptions whose iterator ran to its end or failed.
  const finished = new WeakSet();
  let creatingSubscriber = false, subscribeTo, newSubscriber;
  class Subscriber {
    #active = true; #controller = new AbortController_(); #teardowns = []; #observers = new Set();
    constructor() {
      if (!creatingSubscriber) throw new TypeError("Illegal constructor");
    }
    static {
      newSubscriber = () => {
        creatingSubscriber = true;
        try { return new Subscriber(); } finally { creatingSubscriber = false; }
      };
      // Adds an observer, which leaves again when its signal aborts.
      subscribeTo = (subscriber, observer, signal) => {
        subscriber.#observers.add(observer);
        if (signal === undefined) return;
        const leave = () => {
          if (!subscriber.#active) return;
          subscriber.#observers.delete(observer);
          if (!subscriber.#observers.size) subscriber.#close(signal.reason);
        };
        if (signal.aborted) leave(); else onAbort(signal, leave);
      };
    }
    #close(reason) {
      if (!this.#active) return;
      this.#active = false;
      this.#controller.abort(reason);
      const teardowns = this.#teardowns;
      this.#teardowns = [];
      for (let i = teardowns.length - 1; i >= 0 && !detached(); i--) attempt(teardowns[i]);
    }
    next(value) {
      const observers = this.#observers;
      required(arguments, 1);
      if (!this.#active || detached()) return;
      for (const observer of Array.from(observers)) if (observer.next) attempt(observer.next, value);
    }
    error(error) {
      const observers = this.#observers;
      required(arguments, 1);
      if (detached()) return;
      if (!this.#active) { report(error); return; }
      const targets = Array.from(observers);
      this.#close(error);
      for (const observer of targets) if (observer.error) attempt(observer.error, error); else report(error);
    }
    complete() {
      const observers = this.#observers;
      if (!this.#active || detached()) return;
      const targets = Array.from(observers);
      this.#close();
      for (const observer of targets) if (observer.complete) attempt(observer.complete);
    }
    addTeardown(teardown) {
      const teardowns = this.#teardowns;
      required(arguments, 1);
      callable(teardown);
      if (detached()) return;
      if (this.#active) teardowns.push(teardown); else attempt(teardown);
    }
    get active() { return this.#active; }
    get signal() { return this.#controller.signal; }
  }

  let subscribe, isObservable;
  class Observable {
    #producer; #subscriber = null;
    constructor(callback) {
      required(arguments, 1);
      this.#producer = callable(callback);
    }
    static {
      isObservable = v => isObject(v) && #producer in v;
      subscribe = (source, observer, signal) => {
        const producer = source.#producer;
        if (detached()) return;
        const current = source.#subscriber;
        // One subscription serves every observer while it is active.
        if (current !== null && current.active) { subscribeTo(current, observer, signal); return; }
        const subscriber = newSubscriber();
        source.#subscriber = subscriber;
        subscribeTo(subscriber, observer, signal);
        try { producer(subscriber); } catch (e) { subscriber.error(e); }
      };
    }
    subscribe(observer = {}, options = {}) {
      if (!isObservable(this)) throw new TypeError("Illegal invocation");
      subscribe(this, callbacks(observer, ["complete", "error", "next"]), signalOf(options));
    }
    static from(value) {
      required(arguments, 1);
      return from(value);
    }
    takeUntil(value) {
      const source = check(this);
      required(arguments, 1);
      const notifier = from(value);
      return new Observable(subscriber => {
        const done = () => subscriber.complete();
        subscribe(notifier, { next: done, error: done }, subscriber.signal);
        if (subscriber.active) subscribe(source, forward(subscriber), subscriber.signal);
      });
    }
    map(mapper) {
      const source = check(this);
      required(arguments, 1);
      callable(mapper);
      return operator(source, subscriber => {
        let index = 0;
        return value => {
          let mapped;
          try { mapped = mapper(value, index++); } catch (e) { subscriber.error(e); return; }
          subscriber.next(mapped);
        };
      });
    }
    filter(predicate) {
      const source = check(this);
      required(arguments, 1);
      callable(predicate);
      return operator(source, subscriber => {
        let index = 0;
        return value => {
          let keep;
          try { keep = predicate(value, index++); } catch (e) { subscriber.error(e); return; }
          if (keep) subscriber.next(value);
        };
      });
    }
    take(count) {
      const source = check(this);
      required(arguments, 1);
      const limit = amount(count);
      return new Observable(subscriber => {
        let remaining = limit;
        if (remaining === 0) { subscriber.complete(); return; }
        subscribe(source, {
          next: value => {
            subscriber.next(value);
            if (--remaining === 0) subscriber.complete();
          },
          error: e => subscriber.error(e),
          complete: () => subscriber.complete(),
        }, subscriber.signal);
      });
    }
    drop(count) {
      const source = check(this);
      required(arguments, 1);
      const limit = amount(count);
      return operator(source, subscriber => {
        let remaining = limit;
        return value => {
          if (remaining > 0) remaining--; else subscriber.next(value);
        };
      });
    }
    flatMap(mapper) {
      const source = check(this);
      required(arguments, 1);
      callable(mapper);
      return new Observable(subscriber => {
        const queue = [];
        let index = 0, busy = false, done = false;
        const start = value => {
          let inner;
          try { inner = from(mapper(value, index++)); } catch (e) { subscriber.error(e); return; }
          subscribe(inner, {
            next: v => subscriber.next(v),
            error: e => subscriber.error(e),
            complete: () => {
              if (queue.length) start(queue.shift());
              else {
                busy = false;
                if (done) subscriber.complete();
              }
            },
          }, subscriber.signal);
        };
        subscribe(source, {
          next: value => {
            if (busy) queue.push(value);
            else { busy = true; start(value); }
          },
          error: e => subscriber.error(e),
          complete: () => {
            done = true;
            if (!busy && !queue.length) subscriber.complete();
          },
        }, subscriber.signal);
      });
    }
    switchMap(mapper) {
      const source = check(this);
      required(arguments, 1);
      callable(mapper);
      return new Observable(subscriber => {
        let index = 0, current = null, done = false;
        subscribe(source, {
          next: value => {
            if (current !== null) current.abort();
            const controller = current = new AbortController_();
            let inner;
            try { inner = from(mapper(value, index++)); } catch (e) { subscriber.error(e); return; }
            subscribe(inner, {
              next: v => subscriber.next(v),
              error: e => subscriber.error(e),
              complete: () => {
                if (current !== controller) return;
                current = null;
                if (done) subscriber.complete();
              },
            }, any([controller.signal, subscriber.signal]));
          },
          error: e => subscriber.error(e),
          complete: () => {
            done = true;
            if (current === null) subscriber.complete();
          },
        }, subscriber.signal);
      });
    }
    inspect(inspector = {}) {
      const source = check(this);
      const tap = callbacks(inspector, ["abort", "complete", "error", "next", "subscribe"]);
      return new Observable(subscriber => {
        if (tap.subscribe) {
          try { tap.subscribe(); } catch (e) { subscriber.error(e); return; }
        }
        const signal = subscriber.signal;
        // The abort callback is for unsubscription, not for the source ending.
        let watching = !!tap.abort;
        if (watching) onAbort(signal, () => { if (watching) attempt(tap.abort, signal.reason); });
        const settle = () => { watching = false; };
        subscribe(source, {
          next: value => {
            if (tap.next) {
              try { tap.next(value); } catch (e) { settle(); subscriber.error(e); return; }
            }
            subscriber.next(value);
          },
          error: error => {
            settle();
            if (tap.error) {
              try { tap.error(error); } catch (e) { subscriber.error(e); return; }
            }
            subscriber.error(error);
          },
          complete: () => {
            settle();
            if (tap.complete) {
              try { tap.complete(); } catch (e) { subscriber.error(e); return; }
            }
            subscriber.complete();
          },
        }, signal);
      });
    }
    catch(callback) {
      const source = check(this);
      required(arguments, 1);
      callable(callback);
      return new Observable(subscriber => {
        subscribe(source, {
          next: v => subscriber.next(v),
          error: error => {
            let inner;
            try { inner = from(callback(error)); } catch (e) { subscriber.error(e); return; }
            subscribe(inner, forward(subscriber), subscriber.signal);
          },
          complete: () => subscriber.complete(),
        }, subscriber.signal);
      });
    }
    finally(callback) {
      const source = check(this);
      required(arguments, 1);
      callable(callback);
      return new Observable(subscriber => {
        subscriber.addTeardown(() => callback());
        subscribe(source, forward(subscriber), subscriber.signal);
      });
    }
    toArray(options = {}) {
      return consume(this, () => options, (resolve) => {
        const values = [];
        return { next: v => values.push(v), complete: () => resolve(values) };
      });
    }
    forEach(callback, options = {}) {
      const count = arguments.length;
      return consume(this, () => { required({ length: count }, 1); callable(callback); return options; }, (resolve, reject, stop) => {
        let index = 0;
        return {
          next: v => {
            try { callback(v, index++); } catch (e) { reject(e); stop(e); }
          },
          complete: () => resolve(undefined),
        };
      });
    }
    every(predicate, options = {}) {
      const count = arguments.length;
      return consume(this, () => { required({ length: count }, 1); callable(predicate); return options; },
        (resolve, reject, stop) => quantify(predicate, false, resolve, reject, stop));
    }
    some(predicate, options = {}) {
      const count = arguments.length;
      return consume(this, () => { required({ length: count }, 1); callable(predicate); return options; },
        (resolve, reject, stop) => quantify(predicate, true, resolve, reject, stop));
    }
    first(options = {}) {
      return consume(this, () => options, (resolve, reject, stop) => ({
        next: v => { resolve(v); stop(); },
        complete: () => reject(new RangeError("The Observable has no values")),
      }));
    }
    last(options = {}) {
      return consume(this, () => options, (resolve, reject) => {
        let has = false, last;
        return {
          next: v => { has = true; last = v; },
          complete: () => has ? resolve(last) : reject(new RangeError("The Observable has no values")),
        };
      });
    }
    find(predicate, options = {}) {
      const count = arguments.length;
      return consume(this, () => { required({ length: count }, 1); callable(predicate); return options; }, (resolve, reject, stop) => {
        let index = 0;
        return {
          next: v => {
            let found;
            try { found = predicate(v, index++); } catch (e) { reject(e); stop(e); return; }
            if (found) { resolve(v); stop(); }
          },
          complete: () => resolve(undefined),
        };
      });
    }
    reduce(reducer, initialValue = undefined, options = {}) {
      const count = arguments.length;
      return consume(this, () => { required({ length: count }, 1); callable(reducer); return options; }, (resolve, reject, stop) => {
        let has = count > 1, total = initialValue, index = 0;
        return {
          next: v => {
            if (!has) { has = true; total = v; index++; return; }
            try { total = reducer(total, v, index++); } catch (e) { reject(e); stop(e); }
          },
          complete: () => has ? resolve(total) : reject(new TypeError("Reduce of no values with no initial value")),
        };
      });
    }
  }

  function check(source) {
    if (!isObservable(source)) throw new TypeError("Illegal invocation");
    return source;
  }
  const forward = subscriber => ({
    next: v => subscriber.next(v),
    error: e => subscriber.error(e),
    complete: () => subscriber.complete(),
  });
  // An operator that only changes the values passing through.
  function operator(source, step) {
    return new Observable(subscriber => {
      const observer = forward(subscriber);
      observer.next = step(subscriber);
      subscribe(source, observer, subscriber.signal);
    });
  }
  function quantify(predicate, sought, resolve, reject, stop) {
    let index = 0;
    return {
      next: v => {
        let passed;
        try { passed = !!predicate(v, index++); } catch (e) { reject(e); stop(e); return; }
        if (passed === sought) { resolve(sought); stop(); }
      },
      complete: () => resolve(!sought),
    };
  }
  // The promise-returning operators: an invalid call rejects. `sink` receives
  // `stop` when it can end the subscription itself.
  function consume(source, prepare, sink) {
    return new Promise_((resolve, reject) => {
      check(source);
      const given = signalOf(prepare());
      let signal = given, stop;
      // With `stop`, the subscription's signal depends on the given one and
      // aborts after it; without, it is the given one itself.
      if (sink.length > 2) {
        const controller = new AbortController_();
        signal = given === undefined ? controller.signal : any([controller.signal, given]);
        stop = reason => controller.abort(reason);
      }
      if (signal !== undefined) {
        if (signal.aborted) { reject(signal.reason); return; }
        onAbort(signal, () => reject(signal.reason));
      }
      const observer = sink(resolve, reject, stop);
      observer.error = reject;
      subscribe(source, observer, signal);
    });
  }

  function from(value) {
    if (!isObject(value)) throw new TypeError("The value cannot be converted to an Observable");
    if (isObservable(value)) return value;
    const asynchronous = value[Symbol.asyncIterator];
    if (asynchronous !== undefined && asynchronous !== null) {
      callable(asynchronous);
      return new Observable(subscriber => iterate(subscriber, value, Symbol.asyncIterator, drainAsync));
    }
    const synchronous = value[Symbol.iterator];
    if (synchronous !== undefined && synchronous !== null) {
      callable(synchronous);
      return new Observable(subscriber => iterate(subscriber, value, Symbol.iterator, drain));
    }
    if (value instanceof Promise_) {
      return new Observable(subscriber => {
        value.then(v => { subscriber.next(v); subscriber.complete(); }, e => subscriber.error(e));
      });
    }
    throw new TypeError("The value cannot be converted to an Observable");
  }
  const checkClosed = result => {
    if (!isObject(result)) throw new TypeError("The iterator's return() must return an Object");
  };
  // The iterator method is read again for each subscription.
  function iterate(subscriber, value, symbol, run) {
    if (subscriber.signal.aborted) return;
    let method = value[symbol], wrap = false;
    if (symbol === Symbol.asyncIterator && (method === undefined || method === null)) {
      method = value[Symbol.iterator];
      wrap = true;
    }
    let iterator = callable(method).call(value);
    if (!isObject(iterator)) throw new TypeError("The iterator is not an object");
    if (wrap) iterator = asyncFromSync(iterator);
    if (subscriber.signal.aborted) return;
    onAbort(subscriber.signal, () => {
      // Completion and errors also abort: only an unsubscription closes the iterator.
      if (finished.has(subscriber)) return;
      const call = () => {
        const close = iterator.return;
        if (close === undefined || close === null) return undefined;
        return close.call(iterator, subscriber.signal.reason);
      };
      if (symbol === Symbol.asyncIterator) {
        // A failure rejects a promise nothing handles.
        new Promise_(resolve => resolve(call())).then(result => { if (result !== undefined || iterator.return) checkClosed(result); });
      } else {
        const result = call();
        if (result !== undefined || iterator.return) checkClosed(result);
      }
    });
    run(subscriber, iterator);
  }
  function asyncFromSync(iterator) {
    const next = iterator.next;
    const step = result => {
      if (!isObject(result)) throw new TypeError("The iterator result is not an object");
      const done = !!result.done;
      return Promise_.resolve(result.value).then(value => ({ value, done }));
    };
    return {
      next: () => new Promise_(resolve => resolve(step(next.call(iterator)))),
      return: reason => new Promise_(resolve => {
        const close = iterator.return;
        resolve(close === undefined || close === null ? { done: true } : step(close.call(iterator, reason)));
      }),
    };
  }
  function drain(subscriber, iterator) {
    const next = iterator.next;
    while (!subscriber.signal.aborted) {
      let result, done, value;
      try {
        result = next.call(iterator);
        if (!isObject(result)) throw new TypeError("The iterator result is not an object");
        done = result.done;
        if (!done) value = result.value;
      } catch (e) {
        finished.add(subscriber);
        subscriber.error(e);
        return;
      }
      if (done) {
        finished.add(subscriber);
        subscriber.complete();
        return;
      }
      subscriber.next(value);
    }
  }
  function drainAsync(subscriber, iterator) {
    const fail = e => { finished.add(subscriber); subscriber.error(e); };
    let next;
    const step = () => {
      if (subscriber.signal.aborted) return;
      let pending;
      try {
        if (next === undefined) next = iterator.next;
        pending = Promise_.resolve(next.call(iterator));
      } catch (e) {
        pending = Promise_.reject(e);
      }
      pending.then(result => {
        let done, value;
        try {
          if (!isObject(result)) throw new TypeError("The iterator result is not an object");
          done = result.done;
          // An abort still lets a pending result's `done` be read.
          if (subscriber.signal.aborted) return;
          if (!done) value = result.value;
        } catch (e) { fail(e); return; }
        if (done) {
          finished.add(subscriber);
          subscriber.complete();
          return;
        }
        subscriber.next(value);
        step();
      }, e => { if (!subscriber.signal.aborted) fail(e); });
    };
    step();
  }

  const when = {
    when(type, options = {}) {
      const target = this === undefined || this === null ? window_ : this;
      // Throws for a receiver that is not an EventTarget.
      addListener.call(target, "", null);
      required(arguments, 1);
      // Resolve the receiver's realm before argument conversion can navigate it.
      const Constructor = hooks.observableFor(target);
      const name = String(type);
      const capture = !!(options && options.capture), passive = options ? options.passive : undefined;
      return new Constructor(subscriber => {
        if (subscriber.signal.aborted) return;
        const settings = { capture, signal: subscriber.signal };
        if (passive !== undefined) settings.passive = !!passive;
        addListener.call(target, name, event => subscriber.next(event), settings);
      });
    },
  }.when;

  Object.defineProperty(EventTarget.prototype, "when", { value: when, writable: true, enumerable: true, configurable: true });
  const enumerate = (target, skip) => {
    for (const key of Object.getOwnPropertyNames(target)) {
      if (skip.includes(key)) continue;
      const descriptor = Object.getOwnPropertyDescriptor(target, key);
      descriptor.enumerable = true;
      Object.defineProperty(target, key, descriptor);
    }
  };
  hooks.Observable = Observable;
  enumerate(Observable, ["length", "name", "prototype"]);
  for (const Class of [Observable, Subscriber]) {
    enumerate(Class.prototype, ["constructor"]);
    Object.defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
    Object.defineProperty(window_, Class.name, { value: Class, writable: true, enumerable: false, configurable: true });
  }
};
})()
