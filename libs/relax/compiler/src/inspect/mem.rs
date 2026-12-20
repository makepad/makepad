//! `memory`: where the process's memory is and why, now and over time (DESIGN.md §5).
//!
//! One snapshot is a flat list of named byte counts (nodes, `/`-separated paths):
//! - `rss/...` (Linux): the resident set split by what smaps says each mapping is (the heap,
//!   relax's named mappings, GPU driver mappings, the relax cache files, libraries, ...); these
//!   add up to the RSS. `regions/...` (macOS): resident pages by VM tag, private vs shared --
//!   shared file pages are counted whole, so they do not add up to the kernel's resident size.
//! - `malloc/...`: the allocator's own view: in use, held free (the retention a trim returns; on
//!   Linux its resident part: exact with glibc's mapping names, else a bound), and glibc's free
//!   chunks, trimmed pages included.
//! - `owned/...` (Linux, with glibc's mapping names, `GLIBC_TUNABLES=glibc.mem.decorate_maps=1`):
//!   what the allocators handed out (malloc in use, Relax's arenas live, the domain heaps in use)
//!   plus the anonymous memory outside every allocator's mappings, by node. A leak grows it; an
//!   allocator keeping freed pages does not (CI's restart_in_place judges it).
//! - `relax/...`: what Relax holds for the app: JIT code / data / statics, the burst arena, the
//!   compiler's heap by subsystem when RELAX_MEM_REPORT counts it, structure sizes on request.
//!
//! No owner needed (structure sizes excepted, asked with a timeout); nothing kept running but a
//! resident-size ring the detector fills four times a second, with phase markers.

use super::now_ms;
use relax_session::sync::Mutex;

pub struct Snap {
    pub at_ms: u64,
    pub nodes: Vec<(String, u64)>,
}

impl Snap {
    pub fn get(&self, k: &str) -> u64 {
        self.nodes.iter().find(|n| n.0 == k).map_or(0, |n| n.1)
    }
    fn add(&mut self, k: &str, v: u64) {
        match self.nodes.iter_mut().find(|n| n.0 == k) {
            Some(n) => n.1 += v,
            None => self.nodes.push((k.to_string(), v)),
        }
    }
}

pub const MB: f64 = 1048576.0;

pub fn mb(v: u64) -> String {
    format!("{:.1}", v as f64 / MB)
}

/// A signed MB delta as a JSON number (no `+`: JSON has none).
pub fn smb(v: i64) -> String {
    format!("{:.1}", v as f64 / MB)
}

// ------------------------------------------------------------------ the timeline ring

/// (ms, resident bytes); every other point is dropped when full (the start is kept, resolution
/// halves)
pub static RING: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
static RING_STEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub static MARKS: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());
const RING_MAX: usize = 4096;

/// A detector tick: the resident size now (every `RING_STEP`-th tick once the ring halved).
pub fn tick(n: u64, rss: u64) {
    if n % 4 == 0 {
        super::flightrec::counter("rss", rss as i64);
    }
    let step = RING_STEP.load(std::sync::atomic::Ordering::Relaxed);
    if n % step != 0 {
        return;
    }
    let _k = crate::zone_alloc::kept();
    let mut r = RING.lock().unwrap_or_else(|e| e.into_inner());
    r.push((now_ms(), rss));
    if r.len() >= RING_MAX {
        let kept: Vec<(u64, u64)> = r.iter().copied().step_by(2).collect();
        *r = kept;
        RING_STEP.store(step * 2, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A phase marker on the memory timeline (main start, first present, snapshots, the app's marks).
pub fn mark(label: &str) {
    let _k = crate::zone_alloc::kept();
    let mut m = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() < 1024 {
        crate::zone_alloc::kept_with(|| m.push((now_ms(), label.to_string())));
    }
}

// ------------------------------------------------------------------ taking a snapshot

pub fn take(compiler: bool, partial: &mut Vec<String>) -> Snap {
    let mut s = Snap { at_ms: now_ms(), nodes: Vec::new() };
    os_regions(&mut s);
    malloc_stats(&mut s);
    relax_parts(&mut s, compiler, partial);
    owned_parts(&mut s);
    s
}

/// Heap residency needs just the mapping walk. Do not query the live VM,
/// allocator registries or compiler structures on the way into the app.
#[cfg(any(target_vendor = "apple", all(target_os = "linux", not(feature = "makepados"))))]
pub(crate) fn kept_resident() -> Option<u64> {
    let mut regions = Snap { at_ms: now_ms(), nodes: Vec::new() };
    os_regions(&mut regions);
    #[cfg(target_os = "linux")]
    if !glibc_names(&regions) { return None; }
    let sum: u64 = regions.nodes.iter().filter_map(|(name, bytes)| {
        let category = name.strip_prefix("rss/anon/").or_else(|| name.strip_prefix("regions/private/"))?;
        (category.starts_with("malloc") || matches!(category, "sbrk" | "realloc")).then_some(*bytes)
    }).sum();
    (sum != 0).then_some(sum)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn os_regions(s: &mut Snap) {
    let text = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
    let home = std::env::var("RELAX_HOME").unwrap_or_default();
    let mut cat = String::new();
    let (mut rss, mut anon) = (0u64, 0u64);
    // where the last malloc arena mapping ended, and its heap: glibc names a secondary arena's
    // first range when it makes the heap, and the part a later grow_heap makes writable stays
    // unnamed, so an unnamed mapping right after it in the same heap is that arena's too
    let mut arena_end: Option<(u64, u64)> = None;
    let flush = |s: &mut Snap, cat: &str, rss: u64, anon: u64| {
        if rss == 0 {
            return;
        }
        s.add("rss", rss);
        s.add(&format!("rss/anon/{}", cat), anon);
        if rss > anon {
            s.add(&format!("rss/file/{}", cat), rss - anon);
        }
    };
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if first.contains('-') && first.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            flush(s, &cat, rss, anon);
            rss = 0;
            anon = 0;
            let mut range = first.split('-').map(|x| u64::from_str_radix(x, 16).unwrap_or(0));
            let (lo, hi) = (range.next().unwrap_or(0), range.next().unwrap_or(0));
            cat = classify_path(smaps_name(line), &home);
            if cat == UNNAMED && arena_end.is_some_and(|(end, heap)| lo == end && lo & !(ARENA_HEAP - 1) == heap) {
                cat = MALLOC_ARENAS.into();
            }
            arena_end = (cat == MALLOC_ARENAS).then(|| (hi, lo & !(ARENA_HEAP - 1)));
        } else if let Some(v) = line.strip_prefix("Rss:") {
            rss = kb(v);
        } else if let Some(v) = line.strip_prefix("Anonymous:") {
            anon = kb(v);
        }
    }
    flush(s, &cat, rss, anon);
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for l in status.lines() {
        if let Some(v) = l.strip_prefix("VmHWM:") {
            s.add("peak_rss", kb(v));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn kb(v: &str) -> u64 {
    v.split_whitespace().next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) * 1024
}

/// A mapping's name in an smaps header line: all after the inode, spaces included (`[anon: glibc:
/// malloc arena]`, a path with a space, ` (deleted)`).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn smaps_name(line: &str) -> &str {
    let mut rest = line;
    for _ in 0..5 {
        rest = rest.trim_start();
        rest = rest.find(char::is_whitespace).map_or("", |i| &rest[i..]);
    }
    rest.trim()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const UNNAMED: &str = "unnamed (driver memory, raw mappings; malloc's and glibc's thread stacks without its mapping names)";
#[cfg(any(target_os = "linux", target_os = "android"))]
const MALLOC_ARENAS: &str = "malloc arenas";
/// The size and alignment of a glibc secondary arena's heap (HEAP_MAX_SIZE on 64-bit targets).
#[cfg(any(target_os = "linux", target_os = "android"))]
const ARENA_HEAP: u64 = 64 << 20;
/// The anonymous mappings an allocator hands out from (`rss/anon/` nodes): what of them is in use
/// is its own `owned` part, the rest it holds free.
#[cfg(any(target_os = "linux", target_os = "android"))]
const ALLOCATOR_MAPPINGS: [&str; 7] = ["malloc main heap", MALLOC_ARENAS, "malloc large blocks", "Relax burst arena", "named relax-compiler", "named relax-slots", "named relax-domain"];

/// What a mapping is, from its smaps name.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn classify_path(path: &str, home: &str) -> String {
    match path {
        "" => UNNAMED.into(),
        "[heap]" => "malloc main heap".into(),
        "[stack]" => "main stack".into(),
        "[vdso]" | "[vvar]" | "[vsyscall]" | "[vvar_vclock]" => "kernel".into(),
        p if p.starts_with("[anon:relax-jit-code") => "Relax JIT code".into(),
        p if p.starts_with("[anon:relax-jit-data") => "Relax JIT data".into(),
        p if p.starts_with("[anon:relax-burst") => "Relax burst arena".into(),
        p if p.starts_with("[anon:relax-stack") => "Relax compile stacks".into(),
        // glibc's names (glibc.mem.decorate_maps, 2.39 on): ` glibc: malloc arena`, ` glibc:
        // malloc` (a block mmapped whole), ` glibc: pthread stack: <tid>`
        p if p.starts_with("[anon:") => match p["[anon:".len()..].trim_end_matches(']').trim() {
            "glibc: malloc arena" => MALLOC_ARENAS.into(),
            "glibc: malloc" => "malloc large blocks".into(),
            n if n.starts_with("glibc: pthread stack") => "thread stacks".into(),
            n => format!("named {}", n),
        },
        p if p.starts_with("/dev/dri") || p.starts_with("/dev/nvidia") || p.contains("/drm") => "GPU driver mappings".into(),
        p if p.starts_with("/memfd:") => format!("memfd {}", p.trim_start_matches("/memfd:").split(' ').next().unwrap_or("")),
        p if p.contains("/.relax/") || p.contains("/relax/") || (!home.is_empty() && p.starts_with(home)) => "Relax cache files".into(),
        p if p.contains(".so") => "shared libraries".into(),
        p if p.ends_with("/makepad") || p.contains("target/release/makepad") => "makepad binary".into(),
        p if p.ends_with(".ttf") || p.ends_with(".otf") || p.ends_with(".ttc") => "fonts".into(),
        _ => "other files".into(),
    }
}

#[cfg(target_vendor = "apple")]
fn os_regions(s: &mut Snap) {
    extern "C" {
        static mach_task_self_: u32;
        static vm_page_size: usize;
        fn task_info(task: u32, flavor: i32, info: *mut u64, count: *mut u32) -> i32;
        fn mach_vm_region_recurse(task: u32, addr: *mut u64, size: *mut u64, depth: *mut u32, info: *mut u32, count: *mut u32) -> i32;
    }
    let task = unsafe { mach_task_self_ };
    // TASK_VM_INFO: resident 2, resident peak 3, internal 6, external 8, compressed 15, phys_footprint 18,
    // ledger_phys_footprint_peak 21 (rev3: count 84)
    let mut vm = [0u64; 48];
    let mut count: u32 = 93;
    if unsafe { task_info(task, 22, vm.as_mut_ptr(), &mut count) } == 0 {
        // the resident size is the kernel's (the region walk below counts pages a file and other
        // processes share too, so its parts do not add up to it)
        s.add("rss", vm[2]);
        s.add("footprint", vm[18]);
        s.add("peak_rss", vm[3]);
        s.add("compressed", vm[15]);
        // the peak that counts on macOS: the peak resident size includes pages given back with
        // MADV_FREE_REUSABLE (the arenas' release) that the kernel had not taken yet
        if count >= 84 {
            s.add("peak_footprint", vm[21]);
        }
    }
    let page = unsafe { vm_page_size } as u64;
    let (mut addr, mut depth) = (0u64, 0u32);
    // RELAX_MEM_REGIONS=1: the largest resident regions (address, size, resident, dirtied, tag, share mode, protection)
    let list = std::env::var_os("RELAX_MEM_REGIONS").is_some();
    let mut big: Vec<(u64, u64, u64, u64, u32, u32, u32)> = Vec::new();
    // a VM object mapped more than once (Relax's JIT code has a writable and an executable view;
    // shared libraries' pages) counts once
    let mut seen_objects: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for _ in 0..200_000 {
        let mut size = 0u64;
        let mut info = [0u32; 19];
        let mut n = 19u32;
        if unsafe { mach_vm_region_recurse(task, &mut addr, &mut size, &mut depth, info.as_mut_ptr(), &mut n) } != 0 {
            break;
        }
        // vm_region_submap_info_64 (pack 4): user_tag 5, pages_resident 6, share_mode byte 3 of 11, is_submap 12
        if info[12] != 0 {
            depth += 1;
            continue;
        }
        let resident = info[6] as u64 * page;
        let object = (info[17] as u64) | ((info[18] as u64) << 32);
        if resident > 0 && (object == 0 || seen_objects.insert(object)) {
            let share_mode = (info[11] >> 24) & 0xff;
            // SM_COW 1, SM_PRIVATE 2, SM_EMPTY 3, SM_SHARED 4, SM_TRUESHARED 5, SM_PRIVATE_ALIASED 6,
            // SM_SHARED_ALIASED 7
            let shared = matches!(share_mode, 4 | 5 | 7);
            let cat = tag_name(info[5]);
            s.add(&format!("regions/{}/{}", if shared { "shared" } else { "private" }, cat), resident);
            // pages_reusable (index 16): resident but MADV_FREE_REUSABLE -- in the resident size, not in the footprint
            if list {
                big.push((resident, addr, size, info[9] as u64 * page, info[5], share_mode, info[0]));
            }
            let reusable = info[16] as u64 * page;
            if reusable > 0 {
                s.add(&format!("regions reusable/{}/{}", if shared { "shared" } else { "private" }, cat), reusable);
            }
            let dirty = info[9] as u64 * page;
            if dirty > 0 {
                s.add(&format!("regions dirtied/{}/{}", if shared { "shared" } else { "private" }, cat), dirty);
            }
        }
        addr += size;
    }
    if list {
        if let Some(a) = crate::jit::unit_areas() {
            extern "C" { fn mincore(addr: *mut u8, len: usize, vec: *mut u8) -> i32; }
            let names = ["exec", "ro data", "rw", "syms"];
            for k in 0..4 {
                let (lo, hi) = match k { 0 => (a[0], a[1]), 1 => (a[1], a[2]), 2 => (a[2], a[2] + crate::jit::UNIT_RW_SIZE), _ => (a[2] + crate::jit::UNIT_RW_SIZE, a[4]) };
                let pages = ((hi - lo) / page) as usize;
                let mut v = vec![0u8; pages];
                let mut res = 0usize;
                for chunk in 0..(pages + 4095) / 4096 {
                    let (c0, c1) = (chunk * 4096, ((chunk + 1) * 4096).min(pages));
                    if unsafe { mincore((lo + c0 as u64 * page) as *mut u8, (c1 - c0) * page as usize, v.as_mut_ptr().add(c0)) } == 0 {
                        res += v[c0..c1].iter().filter(|b| **b & 1 != 0).count();
                    }
                }
                eprintln!("relax mem unit {}: {:#x}..{:#x} ({:.0} MB) resident {:.1} MB", names[k], lo, hi, (hi - lo) as f64 / 1048576.0, res as f64 * page as f64 / 1048576.0);
            }
        }
        big.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        for (res, a, size, dirty, tag, share, prot) in big.into_iter().take(14) {
            extern "C" {
                fn proc_regionfilename(pid: i32, address: u64, buffer: *mut u8, size: u32) -> i32;
                fn getpid() -> i32;
            }
            let mut buf = [0u8; 1024];
            let n = unsafe { proc_regionfilename(getpid(), a, buf.as_mut_ptr(), buf.len() as u32) };
            let file = if n > 0 { String::from_utf8_lossy(&buf[..n as usize]).into_owned() } else { String::new() };
            eprintln!("relax mem region: {:#x} size {:.1} MB resident {:.1} MB dirtied {:.1} MB tag {} share {} prot {} file {}", a, size as f64 / 1048576.0, res as f64 / 1048576.0, dirty as f64 / 1048576.0, tag, share, prot, file);
        }
    }
}

/// The macOS VM region tags (mach/vm_statistics.h `VM_MEMORY_*`, macOS 26 SDK), each by its
/// own name, so no large owner hides in one bucket. The numbers are the header's: tags 80/81
/// once read as GPU and IOSurface here, which are CORPSEINFO and ASL; the GPU's own are
/// IOACCELERATOR 100 and IOSURFACE 88.
#[cfg(any(target_vendor = "apple", test))]
const VM_TAGS: &[(u32, &str)] = &[
    (0, "untagged (Relax JIT code/data, burst arena, mapped files)"),
    (1, "malloc"),
    (2, "malloc small"),
    (3, "malloc large"),
    (4, "malloc huge"),
    (5, "sbrk"),
    (6, "realloc"),
    (7, "malloc tiny"),
    (8, "malloc large reusable"),
    (9, "malloc large reused"),
    (10, "analysis tool"),
    (11, "malloc nano"),
    (12, "malloc medium"),
    (13, "malloc probabilistic guard"),
    (20, "mach msg"),
    (21, "IOKit"),
    (30, "stacks"),
    (31, "guard"),
    (32, "shared pmap"),
    (33, "dylib"),
    (34, "Objective-C dispatchers"),
    (35, "unshared pmap"),
    (36, "libchannel"),
    (40, "AppKit"),
    (41, "Foundation"),
    (42, "CoreGraphics"),
    (43, "CoreServices"),
    (44, "Java"),
    (45, "CoreData"),
    (46, "CoreData object ids"),
    (50, "ATS (fonts)"),
    (51, "layer kit (Core Animation)"),
    (52, "CGImage"),
    (53, "tcmalloc"),
    (54, "CoreGraphics data"),
    (55, "CoreGraphics shared"),
    (56, "CoreGraphics framebuffers"),
    (57, "CoreGraphics backing stores"),
    (58, "CoreGraphics xalloc"),
    (60, "dyld"),
    (61, "dyld malloc"),
    (62, "SQLite"),
    (63, "JavaScriptCore"),
    (64, "JavaScriptCore JIT"),
    (65, "JavaScriptCore register file"),
    (66, "GLSL"),
    (67, "OpenCL"),
    (68, "CoreImage"),
    (69, "WebCore purgeable buffers"),
    (70, "ImageIO"),
    (71, "CoreProfile"),
    (72, "assetsd"),
    (73, "os_alloc_once"),
    (74, "libdispatch"),
    (75, "Accelerate"),
    (76, "CoreUI"),
    (77, "CoreUI file"),
    (78, "genealogy"),
    (79, "RawCamera"),
    (80, "corpse info"),
    (81, "ASL"),
    (82, "Swift runtime"),
    (83, "Swift metadata"),
    (84, "DHMM"),
    (85, "DFR"),
    (86, "SceneKit"),
    (87, "Skywalk"),
    (88, "IOSurface"),
    (89, "libnetwork"),
    (90, "audio"),
    (91, "video bitstream"),
    (92, "CoreMedia XPC"),
    (93, "CoreMedia RPC"),
    (94, "CoreMedia memory pool"),
    (95, "CoreMedia read cache"),
    (96, "CoreMedia crabs"),
    (97, "QuickLook thumbnails"),
    (98, "accounts"),
    (99, "sanitizer"),
    (100, "GPU (IOAccelerator)"),
    (101, "CoreMedia regwarp"),
    (102, "EAR decoder"),
    (103, "CoreUI cached image data"),
    (104, "ColorSync"),
    (105, "backtrace info"),
    (106, "CoreMedia HLS"),
    (107, "compositor services"),
    (230, "Rosetta"),
    (231, "Rosetta thread context"),
    (232, "Rosetta indirect branch map"),
    (233, "Rosetta return stack"),
    (234, "Rosetta executable heap"),
    (235, "Rosetta user LDT"),
    (236, "Rosetta arena"),
    (239, "Rosetta 10"),
    (240, "application specific 1"),
    (241, "application specific 2"),
    (242, "application specific 3"),
    (243, "application specific 4"),
    (244, "application specific 5"),
    (245, "application specific 6"),
    (246, "application specific 7"),
    (247, "application specific 8"),
    (248, "application specific 9"),
    (249, "application specific 10"),
    (250, "application specific 11"),
    (251, "application specific 12"),
    (252, "application specific 13"),
    (253, "application specific 14"),
    (254, "application specific 15"),
    (255, "application specific 16"),
];

/// A macOS VM region tag as its category (`VM_TAGS`).
#[cfg(any(target_vendor = "apple", test))]
fn tag_name(t: u32) -> &'static str {
    VM_TAGS.iter().find(|(tag, _)| *tag == t).map_or("tag not in vm_statistics.h", |(_, name)| name)
}

#[cfg(test)]
mod vm_tag_tests {
    /// The tags a GPU-heavy app shows, pinned to the SDK header's numbers.
    #[test]
    fn vm_tags_follow_the_sdk_header() {
        use super::tag_name;
        assert_eq!(tag_name(100), "GPU (IOAccelerator)");
        assert_eq!(tag_name(88), "IOSurface");
        assert_eq!(tag_name(75), "Accelerate");
        assert_eq!(tag_name(76), "CoreUI");
        assert_eq!(tag_name(80), "corpse info");
        assert_eq!(tag_name(81), "ASL");
        assert_eq!(tag_name(30), "stacks");
        assert_eq!(tag_name(7), "malloc tiny");
        assert_eq!(tag_name(120), "tag not in vm_statistics.h");
        assert!(super::VM_TAGS.windows(2).all(|w| w[0].0 < w[1].0), "one name per tag, in order");
    }
}

#[cfg(windows)]
fn os_regions(s: &mut Snap) {
    s.add("rss", crate::memstat::resident());
}

#[cfg(target_os = "linux")]
fn malloc_stats(s: &mut Snap) {
    #[repr(C)]
    struct Mallinfo2 {
        arena: usize,
        ordblks: usize,
        smblks: usize,
        hblks: usize,
        hblkhd: usize,
        usmblks: usize,
        fsmblks: usize,
        uordblks: usize,
        fordblks: usize,
        keepcost: usize,
    }
    extern "C" {
        fn mallinfo2() -> Mallinfo2;
    }
    let m = unsafe { mallinfo2() };
    let in_use = (m.uordblks + m.hblkhd) as u64;
    s.add("malloc/in use", in_use);
    s.add("malloc/in use/large blocks (mmapped)", m.hblkhd as u64);
    // fordblks counts free chunks whether or not a trim already gave their pages back, so it is
    // no resident size. What they keep resident is the anonymous memory of malloc's mappings
    // beyond what is in use (os_regions ran first): with glibc's names those are exact; without,
    // the arenas are among the unnamed mappings, with thread stacks and driver memory, and the
    // free chunks bound it.
    let heap = s.get("rss/anon/malloc main heap");
    let held = if glibc_names(s) {
        (heap + s.get(&format!("rss/anon/{}", MALLOC_ARENAS)) + s.get("rss/anon/malloc large blocks")).saturating_sub(in_use)
    } else {
        (m.fordblks as u64).min((heap + s.get(&format!("rss/anon/{}", UNNAMED))).saturating_sub(in_use))
    };
    s.add("malloc/held free", held);
    s.add("malloc/free chunks, trimmed included (not resident)", m.fordblks as u64);
}

/// Whether glibc named its mappings (`GLIBC_TUNABLES=glibc.mem.decorate_maps=1`, glibc 2.39 on):
/// its thread stacks are, in every process with a thread it made.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn glibc_names(s: &Snap) -> bool {
    ["thread stacks", MALLOC_ARENAS, "malloc large blocks"].iter().any(|n| s.nodes.iter().any(|x| x.0.strip_prefix("rss/anon/") == Some(*n)))
}

/// The `owned` nodes (with glibc's names; module doc): A malloc in use, B Relax's arenas live
/// (compiler, burst, slots), C the domain heaps in use, D the anonymous memory outside
/// ALLOCATOR_MAPPINGS, by its `rss/anon/` node. Held-free pages are in none of them.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn owned_parts(s: &mut Snap) {
    if !glibc_names(s) {
        return;
    }
    let a = s.get("malloc/in use");
    let b = s.get("relax/compiler arena live") + s.get("relax/burst arena live") + s.get("relax/slot arena live");
    let c: u64 = crate::domain::list().iter().map(|d| d.arena_in_use as u64).sum();
    let outside: Vec<(String, u64)> = s.nodes.iter()
        .filter_map(|(k, v)| k.strip_prefix("rss/anon/").filter(|n| !ALLOCATOR_MAPPINGS.contains(n)).map(|n| (n.to_string(), *v)))
        .collect();
    let d: u64 = outside.iter().map(|x| x.1).sum();
    s.add("owned", a + b + c + d);
    s.add("owned/malloc in use", a);
    s.add("owned/Relax arenas live", b);
    s.add("owned/domain heaps in use", c);
    s.add("owned/outside allocators", d);
    for (n, v) in outside {
        s.add(&format!("owned/outside allocators/{}", n), v);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn owned_parts(_s: &mut Snap) {}

#[cfg(target_vendor = "apple")]
fn malloc_stats(s: &mut Snap) {
    #[repr(C)]
    #[derive(Default)]
    struct Stats {
        blocks_in_use: u32,
        size_in_use: usize,
        max_size_in_use: usize,
        size_allocated: usize,
    }
    extern "C" {
        static mach_task_self_: u32;
        fn malloc_get_all_zones(task: u32, reader: *const u8, out: *mut *const usize, count: *mut u32) -> i32;
        fn malloc_zone_statistics(zone: *const u8, stats: *mut Stats);
        fn malloc_get_zone_name(zone: *const u8) -> *const i8;
    }
    let mut zones: *const usize = std::ptr::null();
    let mut n = 0u32;
    if unsafe { malloc_get_all_zones(mach_task_self_, std::ptr::null(), &mut zones, &mut n) } != 0 {
        return;
    }
    for i in 0..n as usize {
        let z = unsafe { *zones.add(i) } as *const u8;
        if z.is_null() {
            continue;
        }
        let mut st = Stats::default();
        unsafe { malloc_zone_statistics(z, &mut st) };
        let name = unsafe {
            let p = malloc_get_zone_name(z);
            if p.is_null() { "zone".to_string() } else { std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        s.add("malloc/in use", st.size_in_use as u64);
        s.add(&format!("malloc/in use/{}", name), st.size_in_use as u64);
        s.add("malloc/held free", st.size_allocated.saturating_sub(st.size_in_use) as u64);
    }
}

#[cfg(any(windows, target_os = "android"))]
/// bionic has no mallinfo2 before API 34.
fn malloc_stats(_s: &mut Snap) {}

fn relax_parts(s: &mut Snap, compiler: bool, partial: &mut Vec<String>) {
    let up = crate::jit::current_unit();
    if !up.is_null() {
        let (code, data, rw) = unsafe { &*up }.reserved_use();
        s.add("relax/JIT code (incl. thunks, stubs)", code);
        s.add("relax/JIT read-only data", data);
        s.add("relax/program statics", rw);
    }
    let (program, host) = super::heap::live_totals();
    if let Some(live) = program {
        s.add("malloc/in use/program (tracked stacks, est.)", live.max(0) as u64);
    }
    if let Some(live) = host {
        s.add("malloc/in use/Relax + compiled-in crates (tracked stacks, est.)", live.max(0) as u64);
    }
    // Splash VMs (their registry's estimates, as of their last evaluation / collection)
    for v in super::vm_summaries() {
        if let Ok(j) = crate::json::parse(v.as_bytes()) {
            let b = j.get("heap_bytes_est").map_or(0.0, |x| x.num()) as u64;
            if b > 0 {
                let id = j.get("vm").map(|x| x.str().to_string()).unwrap_or_default();
                let label = j.get("label").map(|x| x.str().to_string()).unwrap_or_default();
                s.add(&format!("splash/{} {}", label, id), b);
            }
        }
    }
    let (committed, live, _) = crate::zone_alloc::burst_stats();
    s.add("relax/burst arena committed", committed as u64);
    s.add("relax/burst arena live", live as u64);
    let (jobs, survivor_jobs, survivor_bytes) = crate::zone_alloc::job_stats();
    s.add("relax/job arena/jobs ended", jobs as u64);
    s.add("relax/job arena/jobs that left survivors", survivor_jobs as u64);
    s.add("relax/job arena/survivor bytes (not copied out)", survivor_bytes as u64);
    s.add("relax/settle rebuilds", crate::jit::settle_rebuild::rebuilds() as u64);
    let (ccommitted, clive, cchunks) = crate::zone_alloc::compiler_stats();
    s.add("relax/compiler arena committed", ccommitted as u64);
    s.add("relax/compiler arena live", clive as u64);
    s.add("relax/compiler arena/chunks (2 MB)", cchunks as u64);
    let (touched, slots, large, listed) = crate::zone_alloc::compiler_detail();
    s.add("relax/compiler arena/small chunks touched", touched as u64);
    s.add("relax/compiler arena/small live slots", slots as u64);
    s.add("relax/compiler arena/large blocks", large as u64);
    s.add("relax/compiler arena/chunks listed for reuse", listed as u64);
    let (committed, live, chunks) = crate::zone_alloc::slots_stats();
    s.add("relax/slot arena committed", committed as u64);
    s.add("relax/slot arena live", live as u64);
    s.add("relax/slot arena/chunks (2 MB)", chunks as u64);
    let (touched, slots, large, listed) = crate::zone_alloc::slots_detail();
    s.add("relax/slot arena/small chunks touched", touched as u64);
    s.add("relax/slot arena/small live slots", slots as u64);
    s.add("relax/slot arena/large blocks", large as u64);
    s.add("relax/slot arena/chunks listed for reuse", listed as u64);
    if crate::memstat::enabled() {
        for (i, name) in crate::memstat::TAG_NAMES.iter().enumerate() {
            let v = crate::memstat::live_of_index(i);
            if v > 0 {
                s.add(&format!("relax/compiler heap (RELAX_MEM_REPORT)/{}", name), v as u64);
            }
        }
    }
    if compiler && !up.is_null() {
        let r = crate::owner::call_within(crate::owner::Class::Program, 3000, move || crate::memreport::unit_sizes(unsafe { &*up }));
        match r {
            Some(rows) => {
                for (k, v) in rows {
                    if v > 0 && !k.starts_with(' ') {
                        s.add(&format!("relax/compiler structures/{}", k), v);
                    }
                }
            }
            None => partial.push(format!("compiler structures: owner busy ({})", crate::owner::serving_note())),
        }
    }
}
