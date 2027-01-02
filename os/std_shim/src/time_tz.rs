//! Linux LP64 time ABI used by the resident image.
use crate::{fs_store, pal, set_errno, Lock, EFAULT};
use alloc::{boxed::Box, vec::Vec};
use core::ffi::{c_char, c_int, c_long, c_void};
use core::ptr;
use makepad_os_core::abi::time_zone::PosixTz;
use makepad_os_core::wall_clock::{civil_to_unix_secs, unix_secs_to_civil, CivilDateTime, NS_PER_SEC};

const EOVERFLOW: i32 = 75;
const UTC: &[u8] = b"UTC\0";
const EMPTY: &[u8] = b"\0";

#[repr(C)]
pub struct Timeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Tm {
    pub tm_sec: i32,
    pub tm_min: i32,
    pub tm_hour: i32,
    pub tm_mday: i32,
    pub tm_mon: i32,
    pub tm_year: i32,
    pub tm_wday: i32,
    pub tm_yday: i32,
    pub tm_isdst: i32,
    pub tm_gmtoff: i64,
    pub tm_zone: *const c_char,
}

const _: () = assert!(core::mem::size_of::<Tm>() == 56 && core::mem::offset_of!(Tm, tm_gmtoff) == 40);

#[cfg_attr(not(test), export_name = "timezone")]
pub static mut TIMEZONE: c_long = 0;
#[cfg_attr(not(test), export_name = "daylight")]
pub static mut DAYLIGHT: c_int = 0;
#[cfg_attr(not(test), export_name = "tzname")]
pub static mut TZNAME: [*mut c_char; 2] = [UTC.as_ptr() as *mut c_char, EMPTY.as_ptr() as *mut c_char];

#[derive(Clone, Copy)]
struct Zone {
    tz: PosixTz,
    names: [&'static [u8]; 2],
}
impl Zone {
    const UTC: Self = Self { tz: PosixTz::UTC, names: [UTC, EMPTY] };
}

struct Cache {
    active: Option<Zone>,
    generation: u64,
    // The time zone file's generation `active` was read at: a new choice shows at the next call.
    file: u64,
    // tm_zone can outlive a call to tzset. Intern each distinct abbreviation once.
    names: Vec<&'static [u8]>,
}
impl Cache {
    fn intern(&mut self, name: &[u8]) -> &'static [u8] {
        if name.is_empty() {
            return EMPTY;
        }
        if name == b"UTC" {
            return UTC;
        }
        if let Some(&known) = self.names.iter().find(|n| n.strip_suffix(&[0]) == Some(name)) {
            return known;
        }
        let mut bytes = name.to_vec();
        bytes.push(0);
        let name = Box::leak(bytes.into_boxed_slice()) as &'static [u8];
        self.names.push(name);
        name
    }
}
static CACHE: Lock<Cache> = Lock::new(Cache { active: None, generation: 0, file: 0, names: Vec::new() });

pub(crate) fn invalidate() {
    let mut cache = CACHE.lock();
    cache.active = None;
    cache.generation = cache.generation.wrapping_add(1);
}

fn file_tz() -> Option<PosixTz> {
    let fd = unsafe { fs_store::open(c"/cache/etc/tz".as_ptr(), 0, 0) };
    if fd < 0 {
        return None;
    }
    let mut spec = Vec::new();
    let mut block = [0; 128];
    let tz = loop {
        let n = unsafe { fs_store::read(fd, block.as_mut_ptr().cast(), block.len()) };
        if n < 0 {
            break None;
        }
        if n == 0 {
            break PosixTz::from_spec(&spec);
        }
        spec.extend_from_slice(&block[..n as usize]);
    };
    fs_store::close(fd);
    tz
}

fn active() -> Zone {
    loop {
        // Before the file is read, so a change during the read is read again.
        let file = fs_store::time_zone_gen();
        let generation = {
            let cache = CACHE.lock();
            if let Some(zone) = cache.active.filter(|_| cache.file == file) {
                return zone;
            }
            cache.generation
        };
        let saved_errno = unsafe { *crate::__errno_location() };
        let tz = crate::env_tz().or_else(file_tz).unwrap_or(PosixTz::UTC);
        set_errno(saved_errno);
        let mut cache = CACHE.lock();
        if cache.generation != generation {
            continue;
        }
        let names = [cache.intern(&tz.std_abbr[..tz.std_abbr_len as usize]), cache.intern(&tz.dst_abbr[..tz.dst_abbr_len as usize])];
        let zone = Zone { tz, names };
        unsafe {
            TIMEZONE = -c_long::from(tz.std_east_secs);
            DAYLIGHT = i32::from(tz.dst_rule.is_some());
            TZNAME = names.map(|s| s.as_ptr() as *mut c_char);
        }
        cache.active = Some(zone);
        cache.file = file;
        return zone;
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn tzset() {
    invalidate();
    active();
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn gettimeofday(tv: *mut Timeval, _tz: *mut c_void) -> c_int {
    if !tv.is_null() {
        let ns = (pal().wall_clock_ns)();
        tv.write(Timeval { tv_sec: (ns / NS_PER_SEC) as i64, tv_usec: (ns % NS_PER_SEC / 1000) as i64 });
    }
    0
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn time(out: *mut i64) -> i64 {
    let now = ((pal().wall_clock_ns)() / NS_PER_SEC) as i64;
    if !out.is_null() {
        out.write(now);
    }
    now
}

fn broken_down(utc: i64, zone: Zone) -> Option<Tm> {
    let (offset, dst) = zone.tz.offset_at(utc);
    let local = utc.checked_add(i64::from(offset))?;
    let dt = unix_secs_to_civil(local);
    if civil_to_unix_secs(dt) != Some(local) {
        return None;
    }
    Some(Tm {
        tm_sec: dt.second.into(),
        tm_min: dt.minute.into(),
        tm_hour: dt.hour.into(),
        tm_mday: dt.day.into(),
        tm_mon: i32::from(dt.month) - 1,
        tm_year: dt.year.checked_sub(1900)?,
        tm_wday: dt.weekday.into(),
        tm_yday: dt.yday.into(),
        tm_isdst: dst.into(),
        tm_gmtoff: offset.into(),
        tm_zone: zone.names[usize::from(dst)].as_ptr().cast(),
    })
}

unsafe fn to_tm(timer: *const i64, out: *mut Tm, zone: Zone) -> *mut Tm {
    if timer.is_null() || out.is_null() {
        set_errno(EFAULT);
        return ptr::null_mut();
    }
    let Some(value) = broken_down(timer.read(), zone) else {
        set_errno(EOVERFLOW);
        return ptr::null_mut();
    };
    out.write(value);
    out
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn gmtime_r(timer: *const i64, out: *mut Tm) -> *mut Tm {
    to_tm(timer, out, Zone::UTC)
}
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn localtime_r(timer: *const i64, out: *mut Tm) -> *mut Tm {
    to_tm(timer, out, active())
}

// POSIX permits unnormalized fields. Normalize against day one of the requested month.
unsafe fn make_time(tm: *mut Tm, zone: Zone) -> i64 {
    if tm.is_null() {
        set_errno(EFAULT);
        return -1;
    }
    let m = (*tm).tm_mon;
    let year = i64::from((*tm).tm_year) + 1900 + i64::from(m.div_euclid(12));
    let Ok(year) = i32::try_from(year) else {
        set_errno(EOVERFLOW);
        return -1;
    };
    let first = CivilDateTime { year, month: (m.rem_euclid(12) + 1) as u8, day: 1, ..Default::default() };
    let local = civil_to_unix_secs(first).unwrap()
        + (i64::from((*tm).tm_mday) - 1) * 86400
        + i64::from((*tm).tm_hour) * 3600
        + i64::from((*tm).tm_min) * 60
        + i64::from((*tm).tm_sec);
    let std = local - i64::from(zone.tz.std_east_secs);
    let utc = if zone.tz.dst_rule.is_some() {
        let dst = local - i64::from(zone.tz.dst_east_secs);
        let hint = (*tm).tm_isdst;
        // Automatic choice prefers standard time in a fold and advances through a spring gap.
        if hint > 0 || hint < 0 && zone.tz.offset_at(std).1 && zone.tz.offset_at(dst).1 {
            dst
        } else {
            std
        }
    } else {
        std
    };
    let Some(normalized) = broken_down(utc, zone) else {
        set_errno(EOVERFLOW);
        return -1;
    };
    tm.write(normalized);
    utc
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn mktime(tm: *mut Tm) -> i64 {
    make_time(tm, active())
}
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn timegm(tm: *mut Tm) -> i64 {
    make_time(tm, Zone::UTC)
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    #[test]
    fn posix_time_abi_normalizes_and_resolves_dst() {
        let _serial = fs_store::test_env::TEST_SERIAL.lock().unwrap();
        fs_store::test_env::install_fresh_store(makepad_os_core::store::STORE_MIN_BLOCKS as usize);
        fs_store::test_env::with_store(|s| s.put_kv(b"/cache/etc/tz", b"IST-5:30\n").unwrap());
        assert_eq!(file_tz().unwrap().std_east_secs, 19800);
        let mut tm = core::mem::MaybeUninit::uninit();
        let mut tv = Timeval { tv_sec: 0, tv_usec: 0 };
        unsafe {
            assert_eq!(gettimeofday(&mut tv, ptr::null_mut()), 0);
            assert_eq!((tv.tv_sec, tv.tv_usec), (time(ptr::null_mut()), 123456));
            assert_eq!(gmtime_r(&0, tm.as_mut_ptr()), tm.as_mut_ptr());
            let mut tm = tm.assume_init();
            tm.tm_mday = 0;
            tm.tm_hour = 24;
            assert_eq!(timegm(&mut tm), 0);
            assert_eq!((tm.tm_mday, tm.tm_hour, tm.tm_wday), (1, 0, 4));
            let zone = Zone { tz: PosixTz::parse(b"EST5EDT,M3.2.0,M11.1.0").unwrap(), names: [b"EST\0", b"EDT\0"] };
            let first = 1793511000; // 2026-11-01 05:30 UTC, first local 01:30
            for (hint, expected) in [(1, first), (0, first + 3600), (-1, first + 3600)] {
                let mut local = broken_down(first, zone).unwrap();
                assert_eq!((local.tm_hour, local.tm_min), (1, 30));
                local.tm_isdst = hint;
                assert_eq!(make_time(&mut local, zone), expected);
            }
            assert!(gmtime_r(&i64::MAX, &mut tm).is_null());

            // Exercise the exported functions and the lazy cache through the mock PAL.
            tzset();
            assert_eq!(localtime_r(&first, &mut tm), &mut tm as *mut Tm);
            assert_eq!(mktime(&mut tm), first);
            assert_eq!(tm.tm_zone, TZNAME[tm.tm_isdst as usize].cast_const());
            assert_eq!({ TIMEZONE }, -c_long::from(active().tz.std_east_secs));
            assert_eq!({ DAYLIGHT }, i32::from(active().tz.dst_rule.is_some()));
        }
    }

    /// A clock that never calls `tzset` again follows the zone a person picks.
    #[test]
    fn local_time_follows_the_time_zone_file_live() {
        let _serial = fs_store::test_env::TEST_SERIAL.lock().unwrap();
        fs_store::test_env::install_fresh_store(makepad_os_core::store::STORE_MIN_BLOCKS as usize);
        let write = |text: &[u8]| unsafe {
            let fd = fs_store::open(c"/cache/etc/tz.new".as_ptr(), 0o1101, 0o644);
            assert_eq!(fs_store::write(fd, text.as_ptr().cast(), text.len()), text.len() as isize);
            assert_eq!(fs_store::close(fd), 0);
            assert_eq!(fs_store::rename(c"/cache/etc/tz.new".as_ptr(), c"/cache/etc/tz".as_ptr()), 0);
        };
        let clock = |utc: i64| unsafe {
            let mut tm = core::mem::MaybeUninit::uninit();
            assert!(!localtime_r(&utc, tm.as_mut_ptr()).is_null());
            let tm = tm.assume_init();
            (tm.tm_hour, tm.tm_min, tm.tm_gmtoff, tm.tm_isdst, fs_store::test_env::cstr(tm.tm_zone))
        };
        let (winter, summer) = (1_768_478_400, 1_784_116_800); // 2026-01-15 and 2026-07-15, 12:00 UTC
        unsafe { tzset() };
        assert_eq!(clock(winter), (12, 0, 0, 0, &b"UTC"[..]), "no file");
        write(b"Europe/Amsterdam\n");
        assert_eq!(clock(winter), (13, 0, 3600, 0, &b"CET"[..]));
        assert_eq!(clock(summer), (14, 0, 7200, 1, &b"CEST"[..]));
        // the last second of summer time, and the first of winter's
        assert_eq!((clock(1_792_889_999).0, clock(1_792_890_000).0), (2, 2));
        assert_eq!((clock(1_792_889_999).2, clock(1_792_890_000).2), (7200, 3600));
        write(b"EST5EDT,M3.2.0,M11.1.0");
        assert_eq!(clock(summer), (8, 0, -14400, 1, &b"EDT"[..]));
        write(b"Asia/Kolkata");
        assert_eq!(clock(summer), (17, 30, 19800, 0, &b"IST"[..]));
        write(b"not a zone");
        assert_eq!(clock(summer).2, 0, "an unreadable zone is UTC");
    }
}
