# MakepadOS services

`makepad_os_abi::services::Client` runs without an allocator. Its transport
performs one synchronous, nonblocking host call per operation. The host supplies
the caller's identity. `who()` reports the current domain incarnation, which
changes on relaunch.

## Send a request and reply

The service owner registers a unique name and explicitly grants a trusted
client incarnation access. A launcher uses `owner.child(slot)?` with the
domain ID from its HAL launch event once that child is running. The host
resolves only the launcher's own children. A relaunch in the same slot
requires a fresh lookup and grant. Both limits apply to the shared request FIFO
and independently to each client's reply FIFO.

```rust
use makepad_os_abi::services::{Client, DomainId, Error, Transport};

fn example(
    owner: &mut Client<impl Transport>,
    caller: &mut Client<impl Transport>,
    authorized: DomainId,
) -> Result<(), Error> {
    let service = owner.register("example.echo", 16, 4096)?;
    owner.grant(service, authorized)?;

    let route = caller.open("example.echo")?;
    caller.send(route, 42, b"hello")?;

    let mut buffer = [0; 128];
    let request = owner.recv(service, &mut buffer)?;
    let meta = request.metadata;
    owner.reply(service, meta.route, meta.id, request.payload)?;

    let answer = caller.recv(route, &mut buffer)?;
    assert_eq!(answer.metadata.id, 42);
    assert_eq!(answer.payload, b"hello");
    owner.revoke(service, authorized)?;
    owner.unregister(service)
}
```

In an app, run each side on its own event loop. On `Empty`, return to the
loop. On `Busy` or `Full`, retain the pending operation and its bytes for a
later retry. A message larger than the queue's byte limit cannot fit.
`peek` returns the next message's metadata without reserving it.
`recv` leaves a message queued on `TooSmall(meta)`, so the caller can retry
with room for `meta.len` bytes. A successful receive borrows the filled prefix
of the output buffer.

Use the request's **route and ID** together for a reply. Two clients can use
the same ID. Revocation drops both directions of that grant. Unregistering or
exiting destroys owned services and their routes. Acquire fresh grants and
handles after restart.

## Native embedding

The trusted MakepadOS binding can adapt the host export to `Transport` with
one function. A guest supplies its own transport across the VM boundary.

```rust
use makepad_os_abi::services::{Client, RawCall, Words};

unsafe extern "C" {
    fn mkp_service_call(header: *const u64, input: *const u8, len: usize,
        output: *mut u8, capacity: usize, response: *mut u64) -> i32;
}

fn native(header: &Words, input: &[u8], output: &mut [u8], response: &mut Words) -> i32 {
    let call: RawCall = mkp_service_call;
    // SAFETY: The trusted host reads and writes only the supplied ranges,
    // ignores empty byte buffers and retains no pointers after this call.
    unsafe {
        call(header.as_ptr(), input.as_ptr(), input.len(),
            output.as_mut_ptr(), output.len(), response.as_mut_ptr())
    }
}

let mut client = Client::new(native);
```

The header and response each contain four native `u64` words. The header
holds the operation and three arguments. Names are UTF-8 bytes with no
terminator. Successful identity and handle calls return the value in word
zero. Receive and peek return `[peer, route, id, len]`, including on a short
receive buffer. The operation and status constants live in `os/abi/src/services.rs`.

The resident host registers this symbol in the boot ABI. It binds the root
application and each child to a separate incarnation on entry. A native call
uses the current thread's domain and heap. Stopping a child closes its routes.
The host returns `Busy` on contention and wakes the HAL after queuing a request
or reply. Native code shares the host's address space and must be trusted.

## VM boundary

A monitor can attach one `Directory::connect()` principal to each VM on
creation and disconnect it on teardown. Keep that principal in the monitor.
Copy the request to host memory, reserve a host reply buffer and call
`Directory::dispatch_guest`. Each buffer starts with four little-endian
64-bit words followed by the input or output bytes. The status is a separate
signed 32-bit return value. Return only the response words and, for a
successful receive, exactly the payload length in word three.

The dispatcher validates the envelope before performing the operation.
The monitor must still enforce guest memory bounds, resource budgets and
the list of services a VM may expose. The VM device transport and its wake
interrupt are not wired into the Linux guest yet.
