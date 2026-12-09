#![forbid(unsafe_code)]
//! Port 1 is a byte stream. The protocol threads may wait for room/data,
//! but the VM only moves what fits at a slice boundary.
use super::{lock, Wake};
use crate::supervisor::HostTransport;
use makepad_os_arm64_softvm::{dev::virtio_console::CONSOLE_PORT_BUFFER, SoftVm};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Default)]
struct Buffers {
    to_guest: VecDeque<u8>,
    from_guest: VecDeque<u8>,
    closed: bool,
}

pub(super) struct Pipe {
    buffers: Mutex<Buffers>,
    changed: Condvar,
    wake: Arc<Wake>,
}

impl Pipe {
    pub(super) fn pair(wake: Arc<Wake>) -> (Arc<Self>, HostTransport) {
        let pipe = Arc::new(Self { buffers: Mutex::default(), changed: Condvar::new(), wake });
        let close = pipe.clone();
        let transport = HostTransport {
            reader: Box::new(Endpoint(pipe.clone())),
            writer: Box::new(Endpoint(pipe.clone())),
            closer: Box::new(move || close.close()),
        };
        (pipe, transport)
    }

    pub(super) fn close(&self) {
        lock(&self.buffers).closed = true;
        self.changed.notify_all();
        self.wake.notify();
    }

    /// A blocked host reader leaves backpressure in the VirtIO TX queue.
    /// The final device buffer can still be queued before publishing EOF.
    pub(super) fn pump(&self, vm: &mut SoftVm, finishing: bool) {
        let console = &mut vm.bus.virtio_console;
        let mut buffers = lock(&self.buffers);
        if buffers.closed {
            if !finishing && console.device().host_open(1) {
                console.close_port(1);
            }
            return;
        }
        if !buffers.to_guest.is_empty() && console.device().rx_len(1) < CONSOLE_PORT_BUFFER {
            let n = console.push_rx(1, buffers.to_guest.as_slices().0);
            buffers.to_guest.drain(..n);
            self.changed.notify_all();
        }
        if (finishing || buffers.from_guest.is_empty()) && console.device().tx_len(1) != 0 {
            let output = console.drain_tx(1);
            if buffers.from_guest.is_empty() {
                buffers.from_guest = output.into();
            } else {
                buffers.from_guest.extend(output);
            }
            self.changed.notify_all();
        }
    }
}

struct Endpoint(Arc<Pipe>);

impl Read for Endpoint {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let pipe = &self.0;
        let mut buffers = pipe.changed.wait_while(lock(&pipe.buffers), |b| b.from_guest.is_empty() && !b.closed)
            .unwrap_or_else(|e| e.into_inner());
        let bytes = buffers.from_guest.as_slices().0;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        buffers.from_guest.drain(..n);
        let drained = n > 0 && buffers.from_guest.is_empty();
        drop(buffers);
        if drained {
            pipe.wake.notify();
        }
        Ok(n)
    }
}

impl Write for Endpoint {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let pipe = &self.0;
        let mut buffers = pipe.changed.wait_while(lock(&pipe.buffers), |b| b.to_guest.len() == CONSOLE_PORT_BUFFER && !b.closed)
            .unwrap_or_else(|e| e.into_inner());
        if buffers.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "soft VM port closed"));
        }
        let n = buf.len().min(CONSOLE_PORT_BUFFER - buffers.to_guest.len());
        buffers.to_guest.extend(&buf[..n]);
        drop(buffers);
        pipe.wake.notify();
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
