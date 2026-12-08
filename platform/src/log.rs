use crate::cx::Cx;
pub use crate::makepad_error_log::*;
use makepad_studio_protocol::{AppToStudio, StudioLogItem};

#[allow(unused)]
fn log_level_prefix(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Panic => "[!]",
        LogLevel::Error => "[E]",
        LogLevel::Warning => "[W]",
        LogLevel::Log => "[I]",
        LogLevel::Wait => "[.]",
    }
}

#[cfg(target_os = "android")]
fn android_logcat_write(
    file_name: &str,
    line_start: u32,
    column_start: u32,
    message: &str,
    level: LogLevel,
) {
    use std::ffi::c_int;
    extern "C" {
        pub fn __android_log_write(prio: c_int, tag: *const u8, text: *const u8) -> c_int;
    }

    let prio: c_int = match level {
        LogLevel::Error | LogLevel::Panic => 6,
        LogLevel::Warning => 5,
        _ => 4,
    };
    let msg = format!(
        "{}:{}:{} - {}\0",
        file_name,
        line_start + 1,
        column_start + 1,
        message
    );
    unsafe { __android_log_write(prio, "Makepad\0".as_ptr(), msg.as_ptr()) };
}

impl Cx {
    pub fn init_log() {
        static TRACE_TOPICS_INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        TRACE_TOPICS_INIT.get_or_init(|| {
            set_trace_topics(&std::env::var("MAKEPAD_TRACE").unwrap_or_default());
        });
        #[cfg(not(target_arch = "wasm32"))]
        async_sink::init();
        set_log_handler(log_with_level_makepad_platform);
    }
}

/// Default directory for trace artifacts that are too large for the log.
pub fn trace_log_dir(topic: &str) -> std::path::PathBuf {
    #[cfg(target_arch = "wasm32")]
    let base = std::path::PathBuf::from("/tmp");
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(deprecated)]
    let base = std::env::home_dir().unwrap_or_else(std::env::temp_dir);
    base.join(".makepad").join("logs").join(topic)
}

// The only native stderr/remote/Studio writer is this long-lived consumer.
// Producers never wait for a pipe, a remote ring lock, or logger capacity.
// The channel stays std mpsc: its bounded try_send takes no lock (the
// makepad_network::mpsc one does), and a real-time callback may log.
#[cfg(not(target_arch = "wasm32"))]
mod async_sink {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, RecvTimeoutError, SyncSender, TrySendError},
        OnceLock,
    };

    const FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

    pub(super) enum Message {
        Record(Box<dyn FnOnce() + Send>),
        Deferred(DeferredLog),
        /// Every message queued before this one has been pushed into `log_ring`.
        Flush(SyncSender<()>),
        /// the consumer returns
        Stop,
    }
    /// A hosted app ended (its domain is being torn down): the consumer returns after it has written
    /// what was queued before the stop, so the domain has no thread left.
    pub(super) fn stop() {
        if let Some(Some(tx)) = SINK.get() {
            let _ = tx.send(Message::Stop);
        }
    }
    static SINK: OnceLock<Option<SyncSender<Message>>> = OnceLock::new();
    static DROPPED: AtomicU64 = AtomicU64::new(0);
    static FLUSH_STALLED: AtomicBool = AtomicBool::new(false);

    pub(super) fn init() {
        SINK.get_or_init(|| {
            // MAKEPAD_LOG_SINK=<records> deepens the queue for diagnostic runs that log in bursts
            let depth = std::env::var("MAKEPAD_LOG_SINK").ok().and_then(|v| v.parse().ok()).unwrap_or(1024usize);
            let (tx, rx) = sync_channel::<Message>(depth);
            std::thread::Builder::new().name("makepad-log".into()).spawn(move || {
                let mut reported = 0;
                let report_dropped = |reported: &mut u64| {
                    let dropped = DROPPED.load(Ordering::Relaxed);
                    if dropped != *reported {
                        write_log_record("logger", 0, 0, 0, 0,
                            format!("log sink dropped {} records (total {})", dropped - *reported, dropped),
                            LogLevel::Warning);
                        *reported = dropped;
                    }
                };
                while let Ok(message) = rx.recv() {
                    if matches!(message, Message::Stop) {
                        return;
                    }
                    if let Message::Flush(done) = message {
                        report_dropped(&mut reported);
                        let _ = done.try_send(());
                        continue;
                    }
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match message {
                        Message::Record(write) => write(),
                        Message::Deferred(record) => record.write(),
                        Message::Flush(_) | Message::Stop => {}
                    })).is_err() {
                        DROPPED.fetch_add(1, Ordering::Relaxed);
                    }
                    report_dropped(&mut reported);
                }
            }).ok().map(|_| tx)
        });
    }

    pub(super) fn submit(message: Message) {
        if try_submit(message).is_ok() {
            return;
        }
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn try_submit(message: Message) -> Result<(), Message> {
        if let Some(Some(tx)) = SINK.get() {
            return tx.try_send(message).map_err(|error| match error {
                std::sync::mpsc::TrySendError::Full(value)
                | std::sync::mpsc::TrySendError::Disconnected(value) => value,
            });
        }
        Err(message)
    }

    pub(super) fn dropped() -> u64 { DROPPED.load(Ordering::Relaxed) }

    fn note_flush_incomplete(reason: &str) {
        // Bypass both the bounded sink channel (full or stalled) and stderr (which the consumer
        // may be blocked writing to); record once per episode in the in-memory ring so the
        // degraded `/log` reply carries the warning without deadlocking or spamming.
        if !FLUSH_STALLED.swap(true, Ordering::AcqRel) {
            crate::log_ring::push(
                LogLevel::Warning,
                format!(
                    "{} logger:1:1 - log sink flush incomplete ({reason}); /log answered with buffered lines",
                    log_level_prefix(LogLevel::Warning),
                ),
            );
        }
    }

    pub(super) fn flush() {
        let Some(Some(tx)) = SINK.get() else { return };
        let (done_tx, done_rx) = sync_channel(1);
        match tx.try_send(Message::Flush(done_tx)) {
            Ok(()) => match done_rx.recv_timeout(FLUSH_TIMEOUT) {
                Ok(()) => FLUSH_STALLED.store(false, Ordering::Release),
                Err(RecvTimeoutError::Timeout) => {
                    note_flush_incomplete("timed out after 500 ms");
                }
                Err(RecvTimeoutError::Disconnected) => {}
            },
            Err(TrySendError::Full(_)) => {
                note_flush_incomplete("sink queue full");
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// A hosted app ends: the log consumer thread returns (records logged after it are counted as dropped).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn stop_sink() {
    async_sink::stop();
}

/// Drain records already submitted to the native async log sink into `log_ring`.
/// Called by the remote `/log` route so reads see every `log!()` that happened-before the query;
/// never called on real-time or UI hot paths.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn flush_sink() {
    async_sink::flush();
}

/// Number of log records refused by the bounded native sink.
pub fn dropped_log_records() -> u64 {
    #[cfg(not(target_arch = "wasm32"))]
    { async_sink::dropped() }
    #[cfg(target_arch = "wasm32")]
    { 0 }
}

/// Move expensive diagnostic formatting to the logger along with its values.
pub struct DeferredLog {
    file: &'static str,
    line: u32,
    column: u32,
    format: Box<dyn FnOnce() -> String + Send>,
}

impl DeferredLog {
    pub fn new(
        file: &'static str,
        line: u32,
        column: u32,
        format: impl FnOnce() -> String + Send + 'static,
    ) -> Self {
        Self {
            file,
            line,
            column,
            format: Box::new(format),
        }
    }

    fn write(self) {
        write_log_record(
            self.file,
            self.line,
            self.column,
            self.line,
            self.column,
            (self.format)(),
            LogLevel::Log,
        );
    }

    /// A caller that owes a diagnostic can retain and retry a full queue on
    /// a later frame. No formatting, waiting, or dropped-record accounting
    /// happens until the caller explicitly abandons that owned record.
    pub fn try_submit(self) -> Result<(), Self> {
        #[cfg(not(target_arch = "wasm32"))]
        match async_sink::try_submit(async_sink::Message::Deferred(self)) {
            Ok(()) => Ok(()),
            Err(async_sink::Message::Deferred(record)) => Err(record),
            Err(async_sink::Message::Record(_))
            | Err(async_sink::Message::Flush(_))
            | Err(async_sink::Message::Stop) => unreachable!(),
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.write();
            Ok(())
        }
    }
}

pub fn defer_log(
    file: &'static str,
    line: u32,
    column: u32,
    format: impl FnOnce() -> String + Send + 'static,
) {
    #[cfg(not(target_arch = "wasm32"))]
    async_sink::submit(async_sink::Message::Deferred(DeferredLog::new(
        file, line, column, format,
    )));
    #[cfg(target_arch = "wasm32")]
    write_log_record(file, line, column, line, column, format(), LogLevel::Log);
}

pub(crate) fn log_with_level_makepad_platform(
    file_name: &str,
    line_start: u32,
    column_start: u32,
    line_end: u32,
    column_end: u32,
    message: String,
    level: LogLevel,
) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let file_name = file_name.to_owned();
        async_sink::submit(async_sink::Message::Record(Box::new(move || {
            write_log_record(
                &file_name,
                line_start,
                column_start,
                line_end,
                column_end,
                message,
                level,
            )
        })));
    }
    #[cfg(target_arch = "wasm32")]
    write_log_record(file_name, line_start, column_start, line_end, column_end, message, level);
}

fn write_log_record(
    file_name: &str,
    line_start: u32,
    column_start: u32,
    line_end: u32,
    column_end: u32,
    message: String,
    level: LogLevel,
) {
    // lets send out our log message on the studio websocket
    #[cfg(target_arch = "wasm32")]
    {
        #[link(wasm_import_module = "env")]
        extern "C" {
            pub fn js_console_log(u8_ptr: u32, len: u32);
            pub fn js_console_error(u8_ptr: u32, len: u32);
        }
        let msg = format!(
            "{}:{}:{} - {}",
            file_name, line_start, column_start, message
        );
        let buf = msg.as_bytes();
        if let LogLevel::Error = level {
            unsafe { js_console_error(buf.as_ptr() as u32, buf.len() as u32) };
        } else {
            unsafe { js_console_log(buf.as_ptr() as u32, buf.len() as u32) };
        }
    }

    #[cfg(target_os = "android")]
    android_logcat_write(file_name, line_start, column_start, &message, level);

    // Every line, always: the app's own console reads this ring, and so does
    // the remote surface's /log route. It costs a lock and a small
    // allocation, well under the terminal write below.
    crate::log_ring::push(
        level,
        format!(
            "{} {}:{}:{} - {}",
            log_level_prefix(level),
            file_name,
            line_start + 1,
            column_start + 1,
            message
        ),
    );

    let studio_enabled = Cx::has_studio_web_socket();
    let studio_connected = Cx::has_studio_web_socket_connected();

    if !studio_connected {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            use std::io::Write;
            // Log lines go to stderr: stdout is the program's own output (a
            // CLI's report, a headless tool's JSON) and carries nothing else.
            // A closed reader must not kill the consumer and strand every
            // subsequent record. This lock is taken only on the logger.
            let _ = writeln!(std::io::stderr().lock(), "{} {}:{}:{} - {}",
                log_level_prefix(level), file_name, line_start + 1, column_start + 1, message);
        }
        #[cfg(target_os = "ios")]
        {
            use makepad_apple_sys::{str_to_nsstring, NSLog};
            let msg = format!(
                "{} {}:{}:{} - {}",
                log_level_prefix(level),
                file_name,
                line_start + 1,
                column_start + 1,
                message
            );
            // the message as an argument: a `%` in it is no format directive
            unsafe { NSLog(str_to_nsstring("%@"), str_to_nsstring(&msg)) };
        }
    }

    if studio_enabled {
        Cx::send_studio_message(AppToStudio::LogItem(StudioLogItem {
            file_name: file_name.to_string(),
            line_start,
            column_start,
            line_end,
            column_end,
            message,
            explanation: None,
            level,
        }));
    }
}

use std::time::Duration;

pub struct ProfileStart {
    started_at: f64,
}

impl ProfileStart {
    pub fn elapsed(&self) -> Duration {
        Duration::from_secs_f64((Cx::monotonic_now() - self.started_at).max(0.0))
    }
}

pub fn profile_start() -> ProfileStart {
    ProfileStart {
        started_at: Cx::monotonic_now(),
    }
}

#[macro_export]
macro_rules! profile_end {
    ( $ inst: expr) => {
        $crate::log::log_with_level(
            file!(),
            line!(),
            column!(),
            line!(),
            column!() + 4,
            format!(
                "Profile time {} ms",
                ($inst.elapsed().as_nanos() as f64) / 1000000f64
            ),
            $crate::log::LogLevel::Log,
        )
    };
}

#[macro_export]
macro_rules!profile_end_log {
    ( $inst:expr, $ ( $ t: tt) *) => {
        $crate::log::log_with_level(
            file!(),
            line!(),
            column!(),
            line!(),
            column!() + 4,
            format!("Profile time {} {}",( $ inst.elapsed().as_nanos() as f64) / 1000000f64, format!( $ ( $ t) *)),
            $ crate::log::LogLevel::Log
        )
    }
}

#[macro_export]
macro_rules! fmt_over {
    ($dst:expr, $($arg:tt)*) => {
        {
            $dst.clear();
            use std::fmt::Write;
            $dst.write_fmt(std::format_args!($($arg)*)).unwrap();
        }
    };
}

#[macro_export]
macro_rules! fmt_over_ref {
    ($dst:expr, $($arg:tt)*) => {
        {
            $dst.clear();
            use std::fmt::Write;
            $dst.write_fmt(std::format_args!($($arg)*)).unwrap();
            &$dst
        }
    };
}
