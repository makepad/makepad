// Transferable streams (WHATWG Streams, "cross-realm transforms"): a stream stays in its realm
// and pipes to or from one end of a MessageChannel; the other realm builds a stream over the
// other end. Evaluates to `{ send, receive }`; `kind` is 0 readable, 1 writable, 2 transform.
(function () {
  "use strict";
  const post = (port, type, value) => port.postMessage({ type, value });
  const trySendError = (port, reason) => { try { post(port, "error", reason); } catch (e) {} };
  const cloneFailure = (port, controller) => () => {
    const error = new DOMException("The stream message could not be read", "DataCloneError");
    trySendError(port, error);
    controller.error(error);
    port.close();
  };

  function writable(port) {
    let pending = Promise.withResolvers();
    const release = () => { if (pending) { pending.resolve(); pending = undefined; } };
    return new WritableStream({
      start(controller) {
        port.onmessage = ({ data }) => {
          if (data.type === "error") controller.error(data.value);
          release();
        };
        port.onmessageerror = cloneFailure(port, controller);
      },
      write(chunk) {
        return (pending ? pending.promise : Promise.resolve()).then(() => {
          pending = Promise.withResolvers();
          try {
            post(port, "chunk", chunk);
          } catch (e) {
            trySendError(port, e);
            port.close();
            throw e;
          }
        });
      },
      close() { post(port, "close"); port.close(); },
      abort(reason) { try { post(port, "error", reason); } finally { port.close(); } },
    });
  }

  function readable(port) {
    return new ReadableStream({
      start(controller) {
        port.onmessage = ({ data }) => {
          if (data.type === "chunk") { controller.enqueue(data.value); return; }
          if (data.type === "close") controller.close();
          else controller.error(data.value);
          port.close();
        };
        port.onmessageerror = cloneFailure(port, controller);
      },
      pull() { post(port, "pull"); },
      cancel(reason) { try { post(port, "error", reason); } finally { port.close(); } },
    }, { highWaterMark: 0 });
  }

  const ignore = () => {};
  // The ports to move for one transferred stream, with its local half already piping.
  function send(stream, kind) {
    if (kind === 2) return [...send(stream.readable, 0), ...send(stream.writable, 1)];
    const { port1, port2 } = new MessageChannel();
    const piped = kind === 0 ? stream.pipeTo(writable(port1)) : readable(port1).pipeTo(stream);
    piped.catch(ignore);
    return [port2];
  }
  function receive(kind, first, second) {
    if (kind === 0) return readable(first);
    if (kind === 1) return writable(first);
    return [readable(first), writable(second)];
  }
  return { send, receive };
})
