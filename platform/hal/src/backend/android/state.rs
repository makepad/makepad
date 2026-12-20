//! JNI-free surface identity and MotionEvent translation, shared by the device and host tests.
use crate::{input, TouchPoint};
use std::sync::{atomic::{AtomicU32, Ordering}, Mutex};

#[derive(Debug, PartialEq, Eq)]
pub enum SurfaceStatus { Lost, Native { generation: u64, size: [u32; 2] } }

#[derive(Debug, Default)]
pub struct SurfaceState {
    pub generation: u64,
    pub window: Option<usize>,
    pub size: [u32; 2],
}
impl SurfaceState {
    pub fn status(&self) -> SurfaceStatus {
        if self.window.is_some() { SurfaceStatus::Native { generation: self.generation, size: self.size } }
        else { SurfaceStatus::Lost }
    }
    pub fn created(&mut self, window: usize, size: [u32; 2]) {
        self.generation += 1;
        self.window = Some(window);
        self.size = size;
    }
    pub fn changed(&mut self, window: usize, size: [u32; 2]) {
        if self.window != Some(window) { self.created(window, size); }
        else { self.size = size; }
    }
    pub fn destroyed(&mut self) { self.window = None; }
}

/// Android reports some state again on every layout pass (onGlobalLayout): the insets, the IME.
/// Keeps `value` in `last` and says whether it differs; an unchanged report is not passed on.
pub fn report_changed<T: PartialEq>(last: &mut T, value: T) -> bool {
    if *last == value { return false; }
    *last = value;
    true
}

/// What intents asked the app to open (`drag_item` kind, then the path or URL) and no app took
/// yet: the intent that starts the app comes before any app has the Activity's window.
#[derive(Debug, Default)]
pub struct AppOpens(Vec<(u32, String)>);
impl AppOpens {
    pub fn push(&mut self, kind: u32, item: String) { self.0.push((kind, item)); }
    /// Every waiting item, oldest first, as the count and payload of one `AppOpen` for `app`,
    /// the one that has the Activity's window; with none (`None`) they wait on.
    pub fn take_for<T>(&mut self, app: Option<T>) -> Option<(T, u32, Vec<u8>)> {
        let app = app.filter(|_| !self.0.is_empty())?;
        let items = std::mem::take(&mut self.0);
        let list: Vec<(u32, &str)> = items.iter().map(|(kind, item)| (*kind, item.as_str())).collect();
        Some((app, items.len() as u32, crate::buffers::pack_drag_items(&list)))
    }
}

/// The threads that work on each frame besides the one that draws, as (thread id, CPU clock
/// id). `changes` moves with every arrival and departure, so the drawing thread takes the lock
/// to read the list only when it has another one than the last it read.
#[derive(Debug, Default)]
pub struct FrameHelpers { threads: Mutex<Vec<(i32, i32)>>, changes: AtomicU32 }
impl FrameHelpers {
    pub const fn new() -> Self { Self { threads: Mutex::new(Vec::new()), changes: AtomicU32::new(0) } }
    fn changed(&self, change: impl FnOnce(&mut Vec<(i32, i32)>)) {
        change(&mut self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        self.changes.fetch_add(1, Ordering::Release);
    }
    pub fn add(&self, thread: i32, clock: i32) { self.changed(|threads| threads.push((thread, clock))); }
    pub fn remove(&self, thread: i32) { self.changed(|threads| threads.retain(|(t, _)| *t != thread)); }
    pub fn changes(&self) -> u32 { self.changes.load(Ordering::Acquire) }
    /// The list, and the `changes` it is the list of.
    pub fn list(&self) -> (u32, Vec<(i32, i32)>) {
        let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        (self.changes(), threads.clone())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pointer {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

/// Android positions are physical pixels; HAL input uses window points. History is passed
/// as ACTION_MOVE, preserving its own uptime-nanosecond timestamp in the enclosing event.
pub fn touches(action: i32, index: usize, pointers: &[Pointer], dpi: f32) -> Vec<TouchPoint> {
    if !matches!(action, 0 | 1 | 2 | 3 | 5 | 6) { return Vec::new(); }
    pointers.iter().enumerate().map(|(i, p)| TouchPoint {
        id: p.id,
        phase: if action == 3 { input::touch::STOP }
            else if action == 2 { input::touch::MOVE }
            else if i != index { input::touch::STABLE }
            else if matches!(action, 0 | 5) { input::touch::START }
            else { input::touch::STOP },
        x: p.x / dpi, y: p.y / dpi, force: p.pressure,
    }).collect()
}

#[derive(Debug, PartialEq)]
pub struct TouchSample { pub time_ns: u64, pub cancelled: bool, pub points: Vec<TouchPoint> }

pub fn sample(action: i32, index: usize, pointers: &[Pointer], dpi: f32, time_ns: u64, historical: bool) -> TouchSample {
    TouchSample { time_ns, cancelled: action == 3 && !historical, points: touches(if historical { 2 } else { action }, index, pointers, dpi) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn surface_lifetime() {
        let mut s = SurfaceState::default();
        assert_eq!(s.status(), SurfaceStatus::Lost);
        s.created(7, [100, 200]);
        assert_eq!(s.status(), SurfaceStatus::Native { generation: 1, size: [100, 200] });
        s.changed(7, [200, 100]);
        assert_eq!((s.generation, s.size), (1, [200, 100]));
        s.changed(8, [300, 100]);
        assert_eq!(s.generation, 2);
        s.destroyed();
        assert_eq!(s.status(), SurfaceStatus::Lost);
        s.created(8, [300, 100]);
        assert_eq!(s.generation, 3);
        s.created(8, [300, 100]);
        assert_eq!(s.generation, 4);
    }
    #[test]
    fn motion_pointer_transitions_and_history() {
        let p = [Pointer { id: 42, x: 12., y: 18., pressure: 0.7 }, Pointer { id: 9, x: 20., y: 30., pressure: 1. }];
        let start = touches(5, 1, &p, 2.);
        assert_eq!((start[0].phase, start[1].phase), (input::touch::STABLE, input::touch::START));
        assert_eq!((start[0].id, start[0].x, start[0].y, start[0].force), (42, 6., 9., 0.7));
        assert_eq!(touches(6, 0, &p, 2.)[0].phase, input::touch::STOP);
        assert!(touches(3, 1, &p, 2.).iter().all(|p| p.phase == input::touch::STOP));
        assert!(touches(2, 0, &p, 2.).iter().all(|p| p.phase == input::touch::MOVE));
        assert!(sample(3, 0, &p, 2., 17, false).cancelled);
        assert!(!sample(1, 0, &p, 2., 18, false).cancelled);
        let history = sample(5, 1, &p, 2., 123_456_789, true);
        let current = sample(5, 1, &p, 2., 123_456_799, false);
        assert_eq!((history.time_ns, current.time_ns), (123_456_789, 123_456_799));
        assert!(history.points.iter().all(|p| p.phase == input::touch::MOVE));
        assert_eq!(current.points[1].phase, input::touch::START);
        assert!(touches(8, 0, &p, 2.).is_empty());
        assert!(touches(0, 0, &[], 2.).is_empty());
    }
    #[test]
    fn a_report_repeated_by_a_layout_pass_is_not_news() {
        let mut insets = [0f32; 4];
        assert!(report_changed(&mut insets, [24., 0., 16., 0.]));
        assert!(!report_changed(&mut insets, [24., 0., 16., 0.]));
        assert!(report_changed(&mut insets, [0., 0., 0., 0.]));
        let mut ime = None;
        assert!(report_changed(&mut ime, Some((0, false))));
        assert!(!report_changed(&mut ime, Some((0, false))));
        assert!(report_changed(&mut ime, Some((300, true))));
        assert_eq!(ime, Some((300, true)));
    }
    #[test]
    fn frame_helpers_say_when_their_list_is_another_one() {
        let helpers = FrameHelpers::new();
        let (seen, list) = helpers.list();
        assert!(list.is_empty() && helpers.changes() == seen);
        helpers.add(41, 7);
        assert_ne!(helpers.changes(), seen);
        let (seen, list) = helpers.list();
        assert_eq!((list, helpers.changes()), (vec![(41, 7)], seen));
        helpers.add(42, 8);
        helpers.remove(41);
        assert_ne!(helpers.changes(), seen);
        assert_eq!(helpers.list().1, [(42, 8)]);
    }
    #[test]
    fn what_an_intent_opens_waits_for_an_app_to_attach() {
        use crate::{buffers::read_drag_items, input::drag_item::{FILE, STRING}};
        let mut opens = AppOpens::default();
        assert!(opens.take_for(Some(7)).is_none());
        opens.push(FILE, "/sdcard/notes.md".into());
        opens.push(STRING, "https://example.com/a?b=1".into());
        assert!(opens.take_for(None::<u32>).is_none());
        let (app, count, payload) = opens.take_for(Some(7)).unwrap();
        assert_eq!((app, count), (7, 2));
        assert_eq!(read_drag_items(&payload, count), [(FILE, "/sdcard/notes.md".to_string()), (STRING, "https://example.com/a?b=1".to_string())]);
        assert!(opens.take_for(Some(7)).is_none());
    }
}
