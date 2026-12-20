//! Publish motion from the events the WM already receives. Mapping and
//! (only for isolated hubs) network I/O belong to the worker.

use makepad_ai_hub::gpu_pacing_shm::{monotonic_ns, PacingMap, ACTIVE_NS};
use makepad_ai_hub::providers::fleet_http;
use makepad_widgets::makepad_platform::thread::ThreadOptions;
use makepad_widgets::{Cx, Event};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

struct HttpPacing {
    pending_until: AtomicU64,
    closed: AtomicBool,
    worker: thread::Thread,
}

impl HttpPacing {
    fn new(worker: thread::Thread) -> Self {
        Self {
            pending_until: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            worker,
        }
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    #[cfg_attr(relax, makepad::allow_effect(alloc, dealloc, unbounded_loop, reason = "Thread::unpark is an O(1) atomic swap plus futex_wake"))]
    fn push(&self, until: u64) {
        self.pending_until.store(until, Ordering::Release);
        self.worker.unpark();
    }

    fn take(&self) -> Option<u64> {
        let until = self.pending_until.swap(0, Ordering::AcqRel);
        (until != 0).then_some(until)
    }
}

enum Publisher {
    Mapped(PacingMap),
    Http(Arc<HttpPacing>),
}

#[derive(Default)]
pub(super) struct GpuPacing {
    publisher: Arc<OnceLock<Publisher>>,
    next_post_ns: u64,
}

impl Drop for GpuPacing {
    fn drop(&mut self) {
        if let Some(Publisher::Http(http)) = self.publisher.get() {
            http.closed.store(true, Ordering::Release);
            http.worker.unpark();
        }
    }
}

impl GpuPacing {
    pub fn start(&self, cx: &Cx) {
        let publisher = self.publisher.clone();
        let frame_ns = (cx.display_frame_interval() * 1e9).round() as u64;
        let options = ThreadOptions { name: Some("wm-gpu-pacing".into()), ..Default::default() };
        match cx.thread_spawner().spawn_worker(options, move || {
            // An isolated hub can have its own filesystem even when this WM can mmap.
            let base = std::env::var("MAKEPAD_GPU_PACING_HUB").ok().filter(|s| !s.is_empty());
            if base.is_none() {
                match PacingMap::open() {
                    Ok(page) => {
                        page.target_frame_ns.store(frame_ns, Ordering::Relaxed);
                        let _ = publisher.set(Publisher::Mapped(page));
                        return;
                    }
                    Err(e) => makepad_widgets::log!("wm: GPU pacing page unavailable, using hub control: {e}"),
                }
            }
            let Some(base) = base.or_else(|| crate::hub_app::load_conf().1.base_url()) else { return };
            let base = base.trim_end_matches('/');
            if let Some(endpoint) = base.strip_prefix("https://") {
                makepad_network::fleet::id::mark_fleet_endpoint(endpoint);
            }
            let url = format!("{base}/control/pacing");
            // Latest-deadline atomic slot coalesces while a request is in flight.
            // Drop sets `closed` and unparks this worker when the desktop exits.
            let http = Arc::new(HttpPacing::new(thread::current()));
            let _ = publisher.set(Publisher::Http(http.clone()));
            drop(publisher);
            let mut failed = false;
            loop {
                let until = match http.take() {
                    Some(until) => until,
                    None => {
                        if http.closed.load(Ordering::Acquire) { break; }
                        thread::park();
                        continue;
                    }
                };
                let left = until.saturating_sub(monotonic_ns());
                if left == 0 { continue; }
                let body = makepad_strict_json::obj(vec![("active_ns", makepad_strict_json::Value::Int(left as i64))]);
                let result = fleet_http::request_json("POST", &url, Some(&body), None);
                let error = match result {
                    Ok((200, _)) => { failed = false; continue; }
                    Ok((status, _)) => format!("HTTP {status}"),
                    Err(e) => e,
                };
                if !failed {
                    failed = true;
                    makepad_widgets::log!("wm: GPU pacing request failed: {error}");
                }
            }
        }) {
            Ok(worker) => worker.detach(),
            Err(e) => makepad_widgets::log!("wm: cannot start GPU pacing: {e}"),
        }
    }

    pub fn on_event(&mut self, cx: &Cx, event: &Event) {
        // NextFrame covers the desk, pane and HUD animators. A status
        // repaint alone must not keep an otherwise static desktop busy.
        let active = match event {
            Event::Draw(_) => cx.window_frame_gpu_time().is_some_and(|t| t > 0.6 * cx.display_frame_interval()),
            Event::NextFrame(frame) => !frame.set.is_empty(),
            Event::Scroll(_) | Event::Pinch(_)
            | Event::Drag(_) | Event::TouchUpdate(_) => true,
            Event::MouseMove(_) => cx.fingers.first_mouse_button.is_some(),
            Event::WindowGeomChange(e) => e.old_geom.inner_size != e.new_geom.inner_size,
            _ => false,
        };
        if active { self.stamp(monotonic_ns()); }
        if matches!(event, Event::Draw(_)) && cx.window_frame_gpu_time().is_some_and(|t| t > cx.display_frame_interval()) {
            if let Some(Publisher::Mapped(page)) = self.publisher.get() {
                page.compositor_miss_count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    fn stamp(&mut self, now: u64) {
        match self.publisher.get() {
            Some(Publisher::Mapped(page)) => {
                page.stamp(now);
                // The display's phase is unknown here: the frame is due one interval from now.
                page.stamp_deadline(now.saturating_add(page.target_frame_ns.load(Ordering::Relaxed)));
            }
            Some(Publisher::Http(http)) => {
                if now >= self.next_post_ns {
                    http.push(now + ACTIVE_NS);
                    self.next_post_ns = now + ACTIVE_NS / 2;
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_hub::gpu_pacing_shm::SharedGpuPacing;

    #[test]
    fn stamp_extends_deadline_and_expires_cleanly() {
        let page = SharedGpuPacing::default();
        assert!(!page.is_ui_active(0));
        page.stamp(10);
        page.stamp(20);
        assert!(page.is_ui_active(10 + ACTIVE_NS));
        assert!(page.is_ui_active(20 + ACTIVE_NS - 1));
        assert!(!page.is_ui_active(20 + ACTIVE_NS));

        let mut wm = GpuPacing::default();
        let http = Arc::new(HttpPacing::new(thread::current()));
        assert!(wm.publisher.set(Publisher::Http(http.clone())).is_ok());
        wm.stamp(10);
        assert_eq!(http.take(), Some(10 + ACTIVE_NS));
        wm.stamp(20);
        assert_eq!(http.take(), None);
        wm.stamp(10 + ACTIVE_NS / 2);
        assert_eq!(http.take(), Some(10 + ACTIVE_NS + ACTIVE_NS / 2));
    }
}
