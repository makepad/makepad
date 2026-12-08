//! A profile's samples as the runtime's recorders (the flight recorder's stalls, the `prof`
//! stream) hold them. relax-inspect's profiler takes and expands them; without it there are none.

pub struct Sample {
    pub os_id: u64,
    pub frames: Vec<u64>,
    /// events this sample stands for (hardware events: the period the kernel sampled at; CPU
    /// time: 1)
    pub weight: u64,
    /// when it was taken (clock::wall_ns; Linux: when its ring was drained, within 10 ms)
    pub t: u64,
    /// the thread was on a CPU (false only for `wall=1` samples of a waiting thread)
    pub on_cpu: bool,
}

/// What a sample counts. CPU time works everywhere; the hardware events need Linux perf_event
/// (macOS gives an unprivileged process no per-thread hardware sampling).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ev {
    Cpu,
    Cycles,
    Instructions,
    BranchMisses,
    CacheMisses,
}

impl Ev {
    pub fn parse(s: &str) -> Result<Ev, String> {
        Ok(match s {
            "cpu" | "time" | "task-clock" => Ev::Cpu,
            "cycles" => Ev::Cycles,
            "instructions" | "ins" => Ev::Instructions,
            "branch-misses" | "branches" => Ev::BranchMisses,
            "cache-misses" | "cache" => Ev::CacheMisses,
            _ => return Err(format!("ev={}: cpu | cycles | instructions | branch-misses | cache-misses", s)),
        })
    }
    /// The sampling period of a hardware event for about `hz` samples per second of a busy
    /// thread (~4 G cycles or instructions a second; misses far fewer). Linux only (perf_event).
    #[cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(dead_code))]
    pub fn period(self, hz: u64) -> u64 {
        let per_s: u64 = match self {
            Ev::Cpu => 1_000_000_000,
            Ev::Cycles | Ev::Instructions => 4_000_000_000,
            Ev::BranchMisses => 40_000_000,
            Ev::CacheMisses => 4_000_000,
        };
        (per_s / hz.max(1)).max(1)
    }

    pub fn name(self) -> &'static str {
        match self {
            Ev::Cpu => "CPU time",
            Ev::Cycles => "cycles",
            Ev::Instructions => "instructions",
            Ev::BranchMisses => "branch misses",
            Ev::CacheMisses => "cache misses",
        }
    }
}

pub struct Run {
    pub samples: Vec<Sample>,
    pub threads: Vec<super::threads::Thread>,
    pub secs: f64,
    pub hz: u64,
    pub lost: u64,
    /// why sampling stopped early or skipped rounds (client gone, capture lock busy)
    pub notes: Vec<String>,
    /// what the samples count (a hardware event falls back to CPU time where it cannot be opened)
    pub ev: Ev,
}

/// One frame of an expanded stack.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct XFrame {
    pub name: String,
    /// "O3", "O1", "baseline", ... for JIT code; "inl" for an inlined level; "native" for host code
    pub tier: String,
    /// file:line of the pc in this frame (JIT frames)
    pub at: String,
    /// JIT frames: the slot's build version now (installs so far, `versions <fn>`); 0 otherwise
    pub gen: u32,
}

/// The profiler's `collect_ev`: samples for `secs` at `hz` per thread from the threads `want` picks.
pub fn collect_ev(secs: f64, hz: u64, ev: Ev, want: &dyn Fn(&super::threads::Thread) -> bool, cancel: &dyn Fn() -> bool) -> Run {
    match super::hooks::server() {
        Some(server) => (server.collect_samples)(secs, hz, ev, want, cancel),
        None => {
            // no sampler: the window still passes, so a caller's loop stays paced
            std::thread::sleep(std::time::Duration::from_secs_f64(secs));
            Run { samples: Vec::new(), threads: Vec::new(), secs, hz, lost: 0, notes: Vec::new(), ev }
        }
    }
}

/// Each sample's frames expanded: (os id, t, frames outermost first, weight).
pub fn expand(run: &Run, partial: &mut Vec<String>) -> Vec<(u64, u64, Vec<XFrame>, u64)> {
    super::hooks::server().map_or_else(Vec::new, |server| (server.expand_samples)(run, partial))
}
