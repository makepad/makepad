#[cfg(target_os = "macos")]
use makepad_platform::confine::{self, ConfineRules, LockState};
#[cfg(target_os = "macos")]
use std::{env, fs, os::unix::fs::DirBuilderExt, path::{Path, PathBuf}, process::Command, time::{SystemTime, UNIX_EPOCH}};

#[cfg(target_os = "macos")]
const REOPEN_CHILD: &str = "MAKEPAD_CONFINE_REOPEN_CHILD";

fn main() {
    #[cfg(target_os = "macos")]
    {
        if env::var_os(REOPEN_CHILD).is_some() {
            locked_device_recovery_and_lazy_font();
            return;
        }
        locked_device_recovery_and_lazy_font();
        println!("locked_device_recovery_and_lazy_font passed");
    }
}

#[cfg(target_os = "macos")]
struct Tree(PathBuf);

#[cfg(target_os = "macos")]
impl Tree {
    fn new(parent: &Path) -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = parent.join(format!("confine-probe-{}-{stamp}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

#[cfg(target_os = "macos")]
impl Drop for Tree {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg(target_os = "macos")]
fn locked_device_recovery_and_lazy_font() {
    use makepad_platform::{font_policy::LAZY_FONT_FALLBACKS, makepad_hal as hal, script::res, Cx, Event, WindowHandle};
    use std::{cell::Cell, rc::Rc, time::{Duration, Instant}};

    // This integration binary links the platform without the widgets crate. Register the
    // real font directory exactly as a binary linking that crate does.
    const WIDGETS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../widgets");
    makepad_platform::makepad_script::script_manifest!(WIDGETS);
    const VERIFIED: &str = "locked Metal recovery, lazy font and offscreen window verified";
    if env::var_os(REOPEN_CHILD).is_none() {
        let home = Tree::new(Path::new(&env::var_os("HOME").unwrap()));
        let temp = home.0.join("tmp");
        fs::DirBuilder::new().mode(0o700).create(&temp).unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .env(REOPEN_CHILD, &temp).env("TMPDIR", &temp).env("MAKEPAD_HOME", home.0.join(".makepad"))
            .env("MAKEPAD_HIDE_WINDOWS", "1")
            .env("MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_MS", "1")
            .env_remove("MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_APP")
            .env_remove("MAKEPAD_CONFINE").env_remove("MAKEPAD_CONFINED")
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains(VERIFIED),
            "locked reopen child exited with {}\n{stdout}\n{}", output.status, String::from_utf8_lossy(&output.stderr));
        return;
    }

    // On macOS the JIT materializes a store-backed font in a private temporary file.
    let temp = PathBuf::from(env::var_os(REOPEN_CHILD).unwrap());
    confine::enter(Some(ConfineRules { app: "confine-reopen", temp: Some(temp), ..Default::default() }));
    assert!(matches!(confine::state(), LockState::Locked { mechanism: "Seatbelt", .. }), "reopens require Seatbelt: {:?}", confine::state());
    let info = hal::hal_open(&hal::OpenReq { backend: hal::backend_id::METAL, flags: hal::open_flags::OFFSCREEN_WINDOWS,
        ..Default::default() });
    assert_eq!(info.backend, hal::backend_id::METAL, "the locked session needs a real Metal device");
    let mut events = hal::EventStore::new(info.session, 64, 65536);
    let mut lost = None;
    let mut recovered = false;
    let start = Instant::now();
    while !recovered {
        assert!(start.elapsed() < Duration::from_secs(5), "Metal failed to recover after device loss under the lock");
        let mut buf = events.buf();
        let count = hal::hal_pump(20_000_000, &mut buf);
        for (_, event) in events.reader(count, buf.arena_len) {
            match event {
                hal::HalEvent::DeviceLost { generation, .. } => lost = Some(generation),
                hal::HalEvent::DeviceReset { generation } => recovered = lost.is_some_and(|old| old.checked_add(1) == Some(generation)),
                _ => {}
            }
        }
    }

    let logical = LAZY_FONT_FALLBACKS[0].asset.resource_path;
    let widgets = Path::new(env!("CARGO_MANIFEST_DIR")).with_file_name("widgets");
    let confirmed_window = Rc::new(Cell::new(None));
    let confirmed = confirmed_window.clone();
    let mut cx = Cx::new(Box::new(move |_, event| {
        if let Event::WindowGeomChange(geom) = event {
            confirmed.set(Some(geom.window_id));
        }
    }));
    let path = cx.with_vm(|vm| {
        vm.register_crate_manifest("makepad_widgets", widgets.to_str().unwrap());
        res::crate_resource_abs_path(vm, logical).expect("the lazy fallback face has a crate resource path")
    });
    #[cfg(not(relax))]
    {
        let root = widgets.join("resources").canonicalize().expect("the lazy font resource directory exists");
        assert!(confine::rules().iter().any(|r| r.path == root && r.why == "app resources" && r.access == confine::Access::Read),
            "the native lock grants read access to the lazy font resource directory");
    }
    let data = cx.get_resource_font_bytes_by_path(&path).unwrap_or_else(|| panic!(
        "could not load the lazy font face under the lock: {path}"));
    let mut cmd = hal::CmdWriter::new(info.session);
    let source = match data.path() {
        Some(path) => hal::font::FontSource::Path(path.to_str().unwrap()),
        None => hal::font::FontSource::Bytes(data.as_slice()),
    };
    cmd.open_font(1, 0, &[], source);
    hal::hal_submit(&cmd.buf());
    let start = Instant::now();
    'font: loop {
        assert!(start.elapsed() < Duration::from_secs(5), "the lazy font face did not open under the lock: {logical}");
        let mut buf = events.buf();
        let count = hal::hal_pump(20_000_000, &mut buf);
        for (_, event) in events.reader(count, buf.arena_len) {
            if let hal::HalEvent::FontOpened { font: 1, status, len, .. } = event {
                assert_eq!(status, hal::font::wire::font_status::OPENED, "the locked font service could not open {logical}");
                assert!(len > 0, "the locked font service mapped an empty face: {logical}");
                break 'font;
            }
        }
    }

    // The recovered Metal session now services a normal window create offscreen.
    cx.hal_attach_session(info);
    let window = WindowHandle::new(&mut cx);
    let start = Instant::now();
    while confirmed_window.get() != Some(window.window_id()) {
        assert!(start.elapsed() < Duration::from_secs(5), "the HAL did not confirm the new offscreen window under the lock");
        assert!(cx.hal_session_turn(20_000_000, false), "the locked session ended while creating the new offscreen window");
    }
    cx.hal_close_session();
    hal::hal_close_all();
    println!("{VERIFIED}");
}
