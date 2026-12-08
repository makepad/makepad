pub const UNKNOWN: u8 = 0;
/// compiled in this run (a lazy compile, a speculative build ahead, a tier-up)
pub const FRESH: u8 = 1;
/// linked from the disk cache (an earlier run's code: the warm cache)
pub const CACHE: u8 = 2;
/// placed from the disk cache's startup image before main (warm cache too)
pub const IMAGE: u8 = 3;
/// a live patch (hot reload) of this run
pub const PATCH: u8 = 4;
/// built by makepad inspect (probes, counters, breakpoints, `tier` pins)
pub const INSPECT: u8 = 5;
pub const O3_BASELINE: u8 = 6;
pub const NAMES: [&str; 7] = ["?", "fresh", "warm-cache", "warm-image", "live-patch", "inspect", "o3-baseline"];
