//! What a stream encoder reads a GPU picture from, the same on every OS: a shared surface
//! ([`SurfaceHandle`]: the platform's handle, its size and pixel layout) and the completion of the
//! GPU work that drew it ([`GpuCompletion`]). Cx makes both (`Cx::encode_surface`,
//! `Cx::frame_completion`); capture sources make their own handles.
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The pixels a surface holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceFormat {
    /// NV12 packed into BGRA8 texels by the `draw_nv12_pack` shaders, luma rows then chroma
    /// rows. Widths between multiples of four are padded to whole texels in each row.
    PackedNv12,
    /// A BGRA8 picture (a window, a screen capture).
    Bgra8,
    /// A native biplanar NV12 picture (a screen capture's).
    Nv12,
}

/// Which platform handle `SurfaceHandle::id` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceKind {
    /// Linux: a DMA-BUF registered with `makepad_hal::dmabuf::hal_dmabuf_register`.
    DmaBuf,
    /// Apple: an IOSurface id.
    IoSurface,
    /// Windows: the wire key of a keyed-mutex shared texture (`makepad_hal::shared_texture`).
    D3d11Keyed,
    /// MakepadOS: zero-copy linear scanout surface handle resolved by the host's hardware encoder.
    DirectScanout,
}

/// A GPU picture an encoder may read: the producer keeps the surface alive while the handle
/// lives (`keep`: Linux's DMA-BUF registration, released with the last clone).
#[derive(Clone)]
pub struct SurfaceHandle {
    pub id: u64,
    pub kind: SurfaceKind,
    /// The surface's size in pixels of `format` (a `PackedNv12` surface of a `w` x `h` picture
    /// is `w` x `h`, not its texel size).
    pub size: [u32; 2],
    pub format: SurfaceFormat,
    keep: Option<Arc<dyn Send + Sync>>,
}

impl SurfaceHandle {
    pub fn new(id: u64, kind: SurfaceKind, size: [u32; 2], format: SurfaceFormat) -> SurfaceHandle {
        SurfaceHandle { id, kind, size, format, keep: None }
    }

    /// This handle keeps `owner` alive (dropped with the last clone of the handle).
    pub fn keeping(mut self, owner: Arc<dyn Send + Sync>) -> SurfaceHandle {
        self.keep = Some(owner);
        self
    }

    /// The same surface read as another layout or size (a capture's frame of the size it came).
    pub fn with(&self, size: [u32; 2], format: SurfaceFormat) -> SurfaceHandle {
        SurfaceHandle { size, format, ..self.clone() }
    }
}

impl std::fmt::Debug for SurfaceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} {} {}x{} {:?}", self.kind, self.id, self.size[0], self.size[1], self.format)
    }
}

/// A sync_file the reader's GPU waits on (Linux).
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub type SyncFile = std::os::fd::OwnedFd;
/// No sync_file off Linux (never made there).
#[cfg(any(not(target_os = "linux"), makepad_os))]
pub struct SyncFile {
    _never: (),
}

/// What a [`CompletionSource`] answers: complete, with a sync_file the reader's GPU waits on or
/// none; or failed.
pub type SourceAnswer = Result<Option<SyncFile>, String>;

/// Where a completion's answer comes from (Cx: the HAL's frame completion): `None` while
/// pending. An answered source goes on answering: several readers may look at once.
pub trait CompletionSource: Send + Sync {
    fn poll(&self) -> Option<SourceAnswer>;
    /// Waits at most `timeout` for the answer; woken by it, never by a timer.
    fn wait(&self, timeout: Duration) -> Option<SourceAnswer>;
}

struct Inner {
    /// None once answered (or complete from the start).
    source: Option<Arc<dyn CompletionSource>>,
    answer: Option<Result<(), String>>,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    sync_file: Option<std::os::fd::OwnedFd>,
}

impl Inner {
    fn settle(&mut self, answer: SourceAnswer) {
        self.source = None;
        self.answer = Some(match answer {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            Ok(sync) => {
                self.sync_file = sync;
                Ok(())
            }
            #[cfg(any(not(target_os = "linux"), makepad_os))]
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        });
    }
}

/// When a frame's pictures may be read (`Cx::frame_completion`; one per frame, cloned for every
/// reader). [`Self::wait`] returns when the reader may go on; on Linux the reader's GPU then
/// waits for [`Self::sync_file`] (the CPU never waits for the GPU there).
#[derive(Clone)]
pub struct GpuCompletion(Arc<Mutex<Inner>>);

impl GpuCompletion {
    /// Complete already (a picture whose GPU work is done, a CPU picture).
    pub fn done() -> GpuCompletion {
        GpuCompletion(Arc::new(Mutex::new(Inner {
            source: None,
            answer: Some(Ok(())),
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            sync_file: None,
        })))
    }

    /// Answered by `source`.
    pub fn from_source(source: Arc<dyn CompletionSource>) -> GpuCompletion {
        GpuCompletion(Arc::new(Mutex::new(Inner {
            source: Some(source),
            answer: None,
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            sync_file: None,
        })))
    }

    /// The answer, once there is one.
    pub fn poll(&self) -> Option<Result<(), String>> {
        let mut s = self.inner();
        if s.answer.is_none() {
            let answer = s.source.as_ref()?.poll()?;
            s.settle(answer);
        }
        s.answer.clone()
    }

    /// Waits (at most `timeout`) for the answer; woken by it, never by a timer.
    pub fn wait(&self, timeout: Duration) -> Result<(), String> {
        // the source is waited for outside the lock: other readers poll meanwhile
        let source = self.inner().source.clone();
        let answer = source.and_then(|source| source.wait(timeout));
        let mut s = self.inner();
        if let Some(answer) = answer.filter(|_| s.answer.is_none()) {
            s.settle(answer);
        }
        s.answer.clone().unwrap_or_else(|| Err("the frame's GPU work never completed".into()))
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A sync_file of its own for the reader's GPU to wait on (Linux), once answered; `None`
    /// when the work is complete already.
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    pub fn sync_file(&self) -> Option<std::os::fd::OwnedFd> {
        self.inner().sync_file.as_ref().and_then(|fd| fd.try_clone().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;

    /// Answers once told to, and says when somebody waits.
    #[derive(Default)]
    struct Told(Mutex<(bool, u32)>, Condvar);

    impl CompletionSource for Told {
        fn poll(&self) -> Option<SourceAnswer> {
            self.0.lock().unwrap().0.then_some(Ok(None))
        }
        fn wait(&self, timeout: Duration) -> Option<SourceAnswer> {
            let mut told = self.0.lock().unwrap();
            told.1 += 1;
            self.1.notify_all();
            self.1.wait_timeout_while(told, timeout, |t| !t.0).unwrap().0.0.then_some(Ok(None))
        }
    }

    #[test]
    fn a_waiting_reader_leaves_the_others_free_to_poll() {
        let source = Arc::new(Told::default());
        let ready = GpuCompletion::from_source(source.clone());
        assert!(ready.wait(Duration::ZERO).is_err(), "a timeout is no answer");
        std::thread::scope(|scope| {
            let waiters = [(); 2].map(|_| scope.spawn(|| ready.wait(Duration::from_secs(10))));
            let both = source.1.wait_timeout_while(source.0.lock().unwrap(), Duration::from_secs(10), |t| t.1 < 3).unwrap().0;
            assert_eq!(both.1, 3);
            drop(both);
            assert!(ready.poll().is_none());
            source.0.lock().unwrap().0 = true;
            source.1.notify_all();
            for waiter in waiters { waiter.join().unwrap().unwrap(); }
        });
        assert!(matches!(ready.poll(), Some(Ok(()))));
        assert_eq!(Arc::strong_count(&source), 1, "an answered completion lets its source go");
    }
}
