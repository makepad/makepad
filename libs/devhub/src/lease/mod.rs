//! Orchestration: leases instead of locks (DESIGN.md §10; interfaces in the lane's LEASE.SPEC.md).
//!
//! A lease is a share of a node (or all of it) for one lane and one kind of work. The master
//! schedules ([`sched`], [`master`]); the node starts, watches and cleans up what runs under a
//! lease ([`exec`]), measures what it has ([`caps`]) and guards its disk ([`disk`]). Leases end
//! on release or when their holder stops beating, never for running long. Native lane leases
//! use bounded per-lane trees; CI, gates and user boxes keep the work tree. One lease at a time
//! holds a tree.
//! Overlay JITs mount pinned stores and lane edits without moving a tree.
//! Dev stores, overlays, run home, build tree and target live in `<work>/dev`, separate
//! from deployment. [`jitstore`] owns dev binaries and coalesces builds of pinned inputs.
//! Timed leases exclude both. Concurrent leases share cores, RAM, GPUs and disk headroom;
//! small jobs prefer hot boxes, with measured class durations correcting their placement.

pub mod loaders;
pub mod jitstore;
#[cfg(feature = "checkout")]
pub mod overlay_compare;
#[cfg(feature = "checkout")]
pub mod overlay_selftest;
#[cfg(feature = "checkout")]
pub mod shadow;
#[cfg(feature = "checkout")]
pub mod relaxgit;
pub mod argv;
pub mod caps;
pub mod client;
pub(crate) mod costs;
pub mod jit;
pub mod disk;
pub mod domain;
pub mod exec;
pub mod history;
pub mod master;
pub mod offline;
#[cfg(feature = "checkout")]
pub mod native;
pub mod panel;
pub mod patch;
pub mod prof;
pub mod replay;
pub mod runner;
pub mod sched;
pub mod ship;
#[cfg(feature = "checkout")]
pub mod tree;
pub mod user;
pub mod hand;
pub mod wt;

use makepad_compact_str::CompactStr;
use makepad_remote::json_str;
use std::time::Duration;

/// A cached JIT resolve answers in milliseconds; flat 1 s waits cost each CI shard about 2 s (11-28).
pub(crate) fn pending_poll_delay(previous: Duration) -> Duration {
    (previous * 2).clamp(Duration::from_millis(100), Duration::from_secs(1))
}

/// Leases that warm a box's dev JIT store, code cache or native lane target using idle CPU.
pub const WARM_LANE_PREFIX: &str = "warm-";

/// The master's per-box dev JIT prebuild of the landed tip: lane-priority, one per box.
pub const PREBUILD_LANE_PREFIX: &str = "prebuild-";

/// A queue wait a person counts as long ([`long_waits`]).
pub const LONG_WAIT_MS: u64 = 10 * 60_000;

/// The leases queued [`LONG_WAIT_MS`] or more as every count a person reads takes them: the
/// panel's queue and needs, `devhub queue --long`. A check-in counted a sweep's serial jobs as 14
/// of 15 starved leases while boxes idled, and a box's prebuild beside a live session among them
/// (11-17).
#[derive(Debug, PartialEq)]
pub struct LongWaits<T> {
    /// waits on another lane, cores, RAM or a hold: starvation, each its own
    pub starved: Vec<T>,
    /// per lane, its leases queued behind its own lease in its tree ([`sched::Sched::own_wait`]):
    /// the lane's serial plan, one line
    pub serial: Vec<(String, Vec<T>)>,
    /// the boxes' prebuilds ([`PREBUILD_LANE_PREFIX`]) and the lanes' warm legs
    /// ([`WARM_LANE_PREFIX`]): speculative warm-ups, a line of their own, never starvation (a box
    /// where one never fits stays in sight there; two lanes' warm legs read as starved, 11-17)
    pub prebuilds: Vec<T>,
}

impl<T> LongWaits<T> {
    /// What a person counts as waiting long: each starved lease, and a lane's serial plan once.
    pub fn count(&self) -> usize {
        self.starved.len() + self.serial.len()
    }
}

/// [`LongWaits`] of the `queued` leases, in their order: `waited_ms` how long one has waited,
/// `lane` its lane, `own` whether it waits only on its own lane's lease.
pub fn long_waits<T: Copy>(queued: impl IntoIterator<Item = T>, waited_ms: impl Fn(T) -> u64, lane: impl Fn(T) -> String, own: impl Fn(T) -> bool) -> LongWaits<T> {
    let mut w = LongWaits { starved: Vec::new(), serial: Vec::new(), prebuilds: Vec::new() };
    for l in queued.into_iter().filter(|l| waited_ms(*l) >= LONG_WAIT_MS) {
        let name = lane(l);
        if name.starts_with(PREBUILD_LANE_PREFIX) || name.starts_with(WARM_LANE_PREFIX) {
            w.prebuilds.push(l);
        } else if own(l) {
            match w.serial.iter_mut().find(|(n, _)| *n == name) {
                Some((_, ls)) => ls.push(l),
                None => w.serial.push((name, vec![l])),
            }
        } else {
            w.starved.push(l);
        }
    }
    w
}

/// The cores `devhub test` asks by default for a package that depends on makepad-test, whose
/// tests run apps side by side, a third as many as the cores they are told: four at once. Its
/// class's measure then charges it ([`sched::Req::cores_default`]); `--cores` asks otherwise.
pub const APP_TESTS_CORES: f64 = 12.0;

/// The package whose dependents' tests run apps ([`APP_TESTS_CORES`]).
pub const APP_TESTS_PACKAGE: &str = "makepad-test";

/// The folder in a lease's tmp where its runs put the logs worth keeping (`DEVHUB_KEEP`: a failed
/// step's, tools/run/fixture/keep_logs.sh): the holder copies it next to its own log before the
/// lease ends and the tmp goes ([`client::kept`]).
pub const KEEP_DIR: &str = "keep";

/// The file in a lease's tmp its node makes when its run is to stop at its next step
/// (`DEVHUB_YIELD`: a timed run past twice its estimate while a timed ask waits on its box, or a
/// long one while a short one waits there, [`sched::Sched::say_overruns`]). It holds why. A timed series or bench checks it between steps
/// and, once it exists, stops after the current step with its partial results and releases.
pub const YIELD_FILE: &str = "yield";

/// The file in a lease's tmp its node appends the lease's holder's lines to (`DEVHUB_TOLD`,
/// `lease-tell`): a tests shard's answers from the run's dealer, each unit of the run's one queue
/// it is to run next (bucket.rs [`crate::bucket`] `Dealer`, land_gate.sh GATE_QUEUE).
pub const TOLD_FILE: &str = "told";

/// What a lease guards (DESIGN.md §10.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Build,
    Test,
    Screen,
    Long,
    Timed,
    Gpu,
    Inspect,
    Gate,
    Ci,
}

pub const KINDS: [Kind; 9] = [Kind::Build, Kind::Test, Kind::Screen, Kind::Long, Kind::Timed, Kind::Gpu, Kind::Inspect, Kind::Gate, Kind::Ci];

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Build => "build",
            Kind::Test => "test",
            Kind::Screen => "screen",
            Kind::Long => "long",
            Kind::Timed => "timed",
            Kind::Gpu => "gpu",
            Kind::Inspect => "inspect",
            Kind::Gate => "gate",
            Kind::Ci => "ci",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        KINDS.iter().copied().find(|k| k.as_str() == s)
    }

    /// Everything but `inspect` writes to the node (builds, runs, windows): off on a node whose
    /// dev switch is off.
    pub fn writes(self) -> bool {
        self != Kind::Inspect
    }

    /// The nice level of this kind's runs: 10 leaves a program's thread classes their offsets (up to
    /// +8, libs/cpu_budget), and timed work runs at the level a person's app gets, so its numbers
    /// are theirs. Linux only: a run's scope keeps the box's desktop ahead of it there. A Mac has no
    /// scopes, and its classes are QoS, not nice.
    pub fn nice(self) -> i32 {
        if self == Kind::Timed && cfg!(target_os = "linux") { 0 } else { 10 }
    }

    /// Shares the node with other leases, counted against its slots.
    pub fn shared(self) -> bool {
        matches!(self, Kind::Build | Kind::Test | Kind::Screen | Kind::Long | Kind::Gate | Kind::Ci)
    }

    /// Overlays contend only with timed work; ordinary tree writes and CI use separate slots.
    pub fn conflicts(self, src: Src, other: Kind, other_src: Src) -> bool {
        if src == Src::Overlay || other_src == Src::Overlay { return self == Kind::Timed || other == Kind::Timed; }
        self.writes() && other.writes() && (self == Kind::Timed || other == Kind::Timed || (self == Kind::Ci) == (other == Kind::Ci))
    }
}

/// The source layer a lease runs from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Src { #[default] Tree, Overlay }

impl Src {
    pub fn as_str(self) -> &'static str { match self { Self::Tree => "tree", Self::Overlay => "overlay" } }
    pub fn parse(s: &str) -> Option<Self> { match s { "tree" => Some(Self::Tree), "overlay" => Some(Self::Overlay), _ => None } }
    /// Lane JIT commands default to overlays; CI gate overlays are selected separately and keyed per pin.
    /// A look (`run --look`: a command that touches neither the tree nor build output, `ps` or a
    /// log's tail) runs on an overlay whatever it is: it holds no tree, so it never waits behind the
    /// lane's own tree lease (a `--tree` live session held one box's tree while the lane's listing
    /// of that box queued behind it, 11-22).
    pub fn for_run(kind: Kind, argv: &[String], tree: bool, look: bool) -> Self {
        if look {
            return Self::Overlay;
        }
        if !tree && matches!(kind, Kind::Test | Kind::Screen | Kind::Gpu | Kind::Long | Kind::Build) && loaders::cargo_run_args(argv).is_some() { Self::Overlay } else { Self::Tree }
    }

    /// Jobs and live sessions persist the placement needs alongside the source.
    /// A plain tree can run from a guest's private copy of the pinned files.
    #[cfg(feature = "checkout")]
    pub(crate) fn with_checkout(self, needs: &mut CompactStr, required: bool) -> Result<Self, String> {
        let mut pairs = sched::parse_needs(needs);
        if required {
            sched::add_needs(&mut pairs, "checkout=1")?;
            *needs = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",").into();
        }
        Ok(if sched::needs_checkout(&pairs) { Self::Tree } else { self })
    }
}

/// Interactive work goes ahead of background requests without stopping running work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Priority { #[default] Background, Interactive }

impl Priority {
    pub fn as_str(self) -> &'static str { match self { Self::Background => "background", Self::Interactive => "interactive" } }
    pub fn parse(s: &str) -> Option<Self> { match s { "background" => Some(Self::Background), "interactive" => Some(Self::Interactive), _ => None } }

    /// A shared lease's scope CPU weight (Linux) for its `cores`: 100 a core for interactive work
    /// and live sessions, 1 a core for background work. A background run past its charge then
    /// yields the box to them under contention, and still takes all of it while they idle. A
    /// weight, not a nice level: each run has its own scope, a sibling of a live session's, and
    /// nice orders threads only inside one. Live calls waited 96-125 s behind a prebuild charged
    /// 4 and a gate charged 8 that ran past their charges (11-06).
    pub fn cpu_weight(self, cores: f64) -> u32 {
        let per_core = match self { Self::Background => 1.0, Self::Interactive => 100.0 };
        (cores * per_core).round().clamp(1.0, 10_000.0) as u32
    }

    /// A shared lease's scope CPU weight (Linux) for its `cores`, by who waits on it:
    /// - 100 a core: attended interactive work, a live session in a call, and a person's visible
    ///   interactive screen session between calls too (someone drives its window);
    /// - 10 a core: the land queue's work that asks interactive (the fast gates, the hot bucket),
    ///   which nobody attends ([`nobody_attends`]): ten times background work, a tenth of a person's;
    /// - 1 a core: background work, and a headless live session between calls;
    /// - 0 (the idle CPU class) for a live session at rest.
    ///
    /// The user's Town demo on a screen box, a visible 3-core session, dropped to background weight
    /// once its launch's call ended, 3 against a fast gate's 800 and a tests shard's 12, and read
    /// as stuck while the land queue held its box (11-27).
    pub fn lease_cpu_weight(kind: Kind, priority: Priority, live: bool, idle: bool, rest: bool, lane: &str, cores: f64) -> u32 {
        if live && idle && rest { return 0; }
        let per_core = if live {
            if !idle || kind == Kind::Screen && priority == Priority::Interactive { 100.0 } else { 1.0 }
        } else {
            match priority {
                Priority::Background => 1.0,
                Priority::Interactive if sched::land_queue_lane(lane) => 10.0,
                Priority::Interactive => 100.0,
            }
        };
        (cores * per_core).round().clamp(1.0, 10_000.0) as u32
    }
}

/// Whether nobody attends a lease's runs as they go: a timed run, or background work, never a
/// live session, a screen lease or an inspection (someone drives those). Its JIT runs are
/// `makepad run --unattended` ([`loaders::unattended_run`], the run's own `makepad` on PATH): a
/// panic unwinds and a compile error ends the run, exiting non-zero, where an attended run parks
/// for a decision. A timed lease on a bench box waited 13 min on an app parked at a compile
/// refusal with its window up, for someone to stop it (11-14). One that still parks (a JIT that
/// started some other way) is ended once it has gone quiet ([`sched::PANIC_QUIET_MS`]).
/// A land queue's lease (`lane`: [`sched::land_queue_lane`]) is nobody's at any priority: the
/// pipeline, which nobody watches. The hot bucket and the fast gates ask interactive, and a
/// panicking test of theirs would park for a person who never comes, the land queue behind it (11-22).
pub fn nobody_attends(kind: Kind, priority: Priority, live: bool, lane: &str) -> bool {
    !live && (sched::land_queue_lane(lane) || !matches!(kind, Kind::Screen | Kind::Inspect) && (kind == Kind::Timed || priority == Priority::Background))
}

/// Placement class from measured walls, estimates or kind defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CostClass { Small, Medium, Large }

impl CostClass {
    pub fn as_str(self) -> &'static str { match self { Self::Small => "small", Self::Medium => "medium", Self::Large => "large" } }
    pub fn parse(s: &str) -> Option<Self> { match s { "small" => Some(Self::Small), "medium" => Some(Self::Medium), "large" => Some(Self::Large), _ => None } }
    pub fn default_for(kind: Kind) -> Self {
        match kind { Kind::Test | Kind::Screen | Kind::Gpu | Kind::Inspect => Self::Small, Kind::Ci => Self::Medium, _ => Self::Large }
    }
    pub fn from_wall(ms: u64, cores: f64) -> Self {
        if ms < 90_000 && cores <= 4.0 { Self::Small } else if ms < 1_200_000 { Self::Medium } else { Self::Large }
    }
}

/// A run class without its test filter (`test:<pkg>[:<target>][?<filter>]`): a filtered run and
/// the whole suite are measured apart; what reads the package or target reads this.
pub fn base_class(class: &str) -> &str {
    class.split_once('?').map_or(class, |(base, _)| base)
}

/// Default measurement class: kind and three command words, with paths stripped; for the JIT
/// (`makepad <args>`, through cargo or not) what it runs: `<kind> makepad <subcommand> <package>
/// [<target>]` ([`jit_class_words`]). Under three words every JIT command was one class, `test
/// cargo run --profile`: CI shards, minute-long live tests and hour-long sessions measured as one,
/// whose median moved with whichever ended last (3m07s, then 6m15s, while CI legs ran 6-31 min,
/// 11-04). Stall warnings and RAM asks read the class. A JIT class names what runs, so lanes share
/// it; any other command's words say little of what it does (`bash sweep.sh`, `cargo test -p`), so
/// it is measured per lane, `<kind> <words> @<lane>`, but for devhub's own gates and CI, the same
/// script whichever lane asks. Over the last 3100 such runs that took the runs a stall check would
/// call past their measure from 129 to 80.
pub fn run_class(lane: &str, kind: Kind, argv: &[String]) -> String {
    let (words, lane): (Vec<String>, Option<&str>) = match loaders::cargo_run_args(argv) {
        Some(args) => {
            let mut words: Vec<String> = std::iter::once("makepad".to_string()).chain(jit_class_words(args)).collect();
            // a filtered test run is measured apart from its whole suite, as `devhub test`'s is
            // ([`base_class`]: the suite's measure until the filter has its own). One class held
            // a Fab bin's one-test runs (1-2 min, 2-10 GB) with its whole suite at 4 threads (15-18
            // min, 28 GB): a run of one test asked 33.5 GB, and waited 12 min for it (L774136, 11-10)
            // and a run's app arguments, which choose its work, apart from its bare run ([`app_args_key`])
            let rest: Vec<&str> = args.iter().map(String::as_str).skip_while(|a| *a != "--").collect();
            let key = match args.first().map(String::as_str) {
                Some("test") => filter_key(&rest),
                Some("run") => app_args_key(&rest),
                _ => String::new(),
            };
            if let Some(last) = words.last_mut().filter(|_| !key.is_empty()) { *last = format!("{last}?{key}"); }
            (words, None)
        }
        // an `env [-u K] K=V ..` prefix only sets the run's environment: the class is its command
        // (a fast gate's GATE_PROVEN list made every gate a class of its own, never measured)
        None => (loaders::command_of(argv).iter().take(3).map(|s| s.rsplit(['/', '\\']).next().unwrap_or(s).to_string()).collect(), (!matches!(kind, Kind::Gate | Kind::Ci)).then_some(lane)),
    };
    let class = std::iter::once(kind.as_str().to_string()).chain(words).collect::<Vec<_>>().join(" ");
    lane.map_or(class.clone(), |lane| format!("{class} @{lane}"))
}

/// What a JIT run's class adds when its box keeps no binary of its tree and cargo builds the JIT
/// first: that build is its job then, minutes, where the kept binary's run of the same command is
/// a fraction of a second. One class for both held CI's JIT pre-build, `ci makepad --version`,
/// building for 6 min, to its warm runs' 0 s, and called it stalled (11-07).
pub const JIT_BUILD_RUN: &str = " +jit-build";

/// What a run's output says as cargo starts building its tree's JIT ([`JIT_BUILT`] once built): a
/// live session's run is building between the two, not silent, whatever its log's quiet says
/// (cargo's lines come with the notice that it built).
/// Like every line a master reads from a node's output, it says "JIT" until no master that knows
/// only that word is left: nodes update before or after their master. Readers take either word.
pub const JIT_BUILD_PENDING: &str = "cargo builds this tree's JIT first; the command runs on it once built";
/// What a run's output says once cargo built its tree's JIT, before the build's time in seconds.
pub const JIT_BUILT: &str = "devhub: cargo built this tree's JIT in ";
/// [`JIT_BUILD_PENDING`] and [`JIT_BUILT`] as nodes may say them later.
pub const RELAX_BUILD_PENDING: &str = "cargo builds this tree's Relax Compiler first; the command runs on it once built";
pub const RELAX_BUILT: &str = "devhub: cargo built this tree's Relax Compiler in ";

/// The class a lease is measured by: the one it asked, else its first run's ([`run_class`]); and
/// when its box said cargo builds its JIT first ([`JIT_BUILD_RUN`]), that job.
pub fn lease_class(asked: &str, run: &str) -> String {
    match asked {
        "" => run.to_string(),
        asked if run.ends_with(JIT_BUILD_RUN) && !asked.ends_with(JIT_BUILD_RUN) => format!("{asked}{JIT_BUILD_RUN}"),
        asked => asked.to_string(),
    }
}

/// A run class without the lane [`run_class`] measures it under: what tables across lanes group by.
pub fn class_command(class: &str) -> &str {
    class.rsplit_once(" @").map_or(class, |(command, _)| command)
}

/// A run class whose command is a script interpreter: its class names the driver script, not
/// whichever workload ran inside it (a lane's `bash run.sh @lane`, or a land-queue driver like
/// `land_gate.sh` / `mac_tests.sh`). A memory end of such a class gives no RAM peak for later runs
/// ([`master::CostRecords`]).
pub fn script_class(class: &str) -> bool {
    matches!(
        class_command(class).split(' ').nth(1),
        Some("bash" | "sh" | "zsh" | "cmd" | "powershell" | "pwsh" | "python" | "python3" | "node")
    )
}

/// A run class that is a lane's own script: its name says nothing of its work (one `bash sweep.sh`
/// ran 9 s, the next 14 min), so its walls judge no run ([`sched::Sched::say_stalled`]). devhub's
/// own scripts (a gate, a CI leg, a land-queue run or probe) do one job and keep their measure.
pub fn lane_script(class: &str) -> bool {
    script_class(class)
        && class.rsplit_once(" @").is_some_and(|(_, lane)| {
            !sched::land_queue_lane(lane.strip_suffix(JIT_BUILD_RUN).unwrap_or(lane))
        })
}

/// A test run's filter (libtest's words after `--`, without its output and thread flags) as one
/// class word: `test:<pkg>[:<target>]?<filter>` is measured apart from the whole suite.
pub(crate) fn filter_key(args: &[&str]) -> String {
    let mut out = Vec::new();
    let mut words = args.iter().skip_while(|a| **a == "--");
    while let Some(w) = words.next() {
        match *w {
            "--nocapture" | "--show-output" | "-q" | "--quiet" => {}
            "--test-threads" | "--color" | "--format" => { words.next(); }
            w if ["--test-threads=", "--color=", "--format="].iter().any(|p| w.starts_with(p)) => {}
            w => out.push(w.split_whitespace().collect::<Vec<_>>().join("_")),
        }
    }
    out.join(",")
}

/// A JIT run's app arguments (its words after `--`) as one class word: `run <pkg>?<args>` is
/// measured apart from the bare run, whose measure it falls back to ([`base_class`]). Flags say
/// nothing of the work (`--remote`) and stay out; a path counts by its last part. One class held
/// every variant of an example, peaks of 1-3 GB: it asked 3.4 GB for a `board-acc` run over a 2 s
/// window, which grew to 19.8 GB on a 16 GB Mac and swapped there for over an hour (L1325540, 11-18).
pub(crate) fn app_args_key(args: &[&str]) -> String {
    args.iter().skip_while(|a| **a == "--").filter(|a| !a.starts_with('-'))
        .map(|a| a.rsplit(['/', '\\']).next().unwrap_or(a).split_whitespace().collect::<Vec<_>>().join("_"))
        .filter(|a| !a.is_empty()).collect::<Vec<_>>().join(",")
}

/// The JIT's flags that take a value (the value is no package).
/// The profile of every JIT test run devhub drives (`devhub test`, --live, the warm prebuild, CI's
/// JIT shards, the land gate's and the tests bucket's units): release with cargo test's checks, debug
/// assertions and overflow checks on (the root Cargo.toml's `[profile.release-checks]`), so a red
/// reproduces as it ran. A test routed to cargo stays `cargo test --release`: a checked cargo build
/// would be a second copy of every crate in target/.
pub const JIT_TEST_PROFILE: [&str; 2] = ["--profile", "release-checks"];

const JIT_VALUE_FLAGS: &[&str] = &["--profile", "--report-to", "--run-dir", "--cfg", "--boundary", "--known-refused", "--workspace-dir", "--features", "-F", "--target", "--logfile", "--agent", "--domain", "--idle-min", "--print", "--crate-name", "--crate-type", "--check-cfg", "--cap-lints", "--harness", "--manifest-path"];

/// What a JIT command runs, from its arguments (before any `--`): its subcommand, its package (the
/// first word that is no flag and no flag's value, or `-p`'s), and the test, bin or example it
/// names (`--lib`, `--tests` too). Its test filters and a run's app arguments ([`run_class`] adds
/// them) are no part of it.
fn jit_class_words(args: &[String]) -> Vec<String> {
    let mut it = args.iter().take_while(|a| *a != "--");
    let Some(sub) = it.next() else { return Vec::new() };
    let (mut package, mut target) = (None, None);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--test" | "--bin" | "--example" => target = it.next().map(|v| format!("{a} {v}")),
            "--lib" | "--tests" | "--bins" => target = Some(a.clone()),
            "-p" | "--package" => package = package.or(it.next().cloned()),
            f if JIT_VALUE_FLAGS.contains(&f) => { it.next(); }
            f if f.starts_with('-') => {}
            p => package = package.or(Some(p.to_string())),
        }
    }
    std::iter::once(sub.clone()).chain(package).chain(target).collect()
}

/// The program a JIT `run` starts, named as cargo names its binary and the run its own executable
/// (relax-compiler selfexe.rs program_name): `--bin`'s value, else its package's last part. None
/// for any other JIT command (`makepad test` starts its targets from links of its own).
pub fn run_program(args: &[String]) -> Option<String> {
    let words = jit_class_words(args);
    if words.first().map(String::as_str) != Some("run") {
        return None;
    }
    let flags: Vec<&String> = args.iter().take_while(|a| *a != "--").collect();
    let bin = flags.iter().position(|f| *f == "--bin").and_then(|i| flags.get(i + 1)).map(|v| v.to_string())
        .or_else(|| flags.iter().find_map(|f| f.strip_prefix("--bin=").map(str::to_string)));
    bin.or_else(|| words.get(1).filter(|p| !p.starts_with('-')).and_then(|p| std::path::Path::new(p).file_stem()).map(|s| s.to_string_lossy().into_owned()))
}

/// Reserved cores, RAM and disk in GB, and GPUs. Concurrent leases sum these costs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cost {
    pub cores: f64,
    pub ram_gb: f64,
    pub disk_gb: f64,
    pub gpus: u32,
}

impl Cost {
    /// The kind's default (DESIGN.md §10.8); `warm` = the lane already has a target on the node.
    pub fn default_for(kind: Kind, warm: bool) -> Cost {
        let c = |cores, ram_gb, disk_gb, gpus| Cost { cores, ram_gb, disk_gb, gpus };
        match kind {
            Kind::Build => c(8.0, 12.0, if warm { 2.0 } else { 20.0 }, 0),
            Kind::Gate => c(8.0, 12.0, if warm { 2.0 } else { 20.0 }, 0),
            Kind::Test => c(4.0, 6.0, 2.0, 0),
            Kind::Screen | Kind::Ci => c(2.0, 4.0, 1.0, 0),
            Kind::Long => c(4.0, 8.0, 5.0, 0),
            Kind::Gpu => c(2.0, 4.0, 1.0, 1),
            Kind::Inspect => c(0.0, 0.0, 0.0, 0),
            Kind::Timed => c(0.0, 0.0, 2.0, 0),
        }
    }
}

/// A node's role (`lease.conf role =`): user WMs and devices differ in budgets and disk policy, not in the dev switch (default on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Pool,
    /// long-cycle pool box: native tree leases (land gates, native builds) go here, CI never
    Long,
    Hot,
    Suite,
    Bench,
    UserWm,
    Device,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Pool => "pool",
            Role::Long => "long",
            Role::Hot => "hot",
            Role::Suite => "suite",
            Role::Bench => "bench",
            Role::UserWm => "user-wm",
            Role::Device => "device",
        }
    }

    pub fn parse(s: &str) -> Option<Role> {
        [Role::Pool, Role::Long, Role::Hot, Role::Suite, Role::Bench, Role::UserWm, Role::Device].into_iter().find(|r| r.as_str() == s)
    }

    /// User machines take named jobs only, with no CI slots.
    pub fn users(self) -> bool {
        matches!(self, Role::UserWm | Role::Device)
    }
}

/// Pinned lane work gets its own native tree on work boxes; CI and landings keep the shared tree.
pub fn native_lane(lane: &str, kind: Kind, role: Role) -> bool {
    kind.writes() && !matches!(kind, Kind::Ci | Kind::Gate) && !matches!(lane, sched::CI_LANE | sched::LANDING_LANE) && !role.users()
}

/// One temperature in Celsius; an unclassified sensor without a sane limit is display-only.
#[derive(Clone, Debug, PartialEq)]
pub struct Temp {
    pub sensor: CompactStr,
    pub c: f64,
    pub limit: Option<f64>,
}

impl Temp {
    fn to_json(&self) -> String {
        format!("{{\"sensor\":{},\"c\":{},\"limit\":{}}}", json_str(&self.sensor), self.c, self.limit.map_or("null".into(), |l| l.to_string()))
    }

    fn parse(v: &makepad_strict_json::Value) -> Option<Self> {
        Some(Self {
            sensor: v.get("sensor")?.as_str()?.into(),
            c: v.get("c").and_then(num).filter(|c| c.is_finite())?,
            limit: v.get("limit").and_then(num).filter(|l| l.is_finite() && *l > 0.0),
        })
    }
}

/// A sensor still above its hub's cooling threshold; new leases wait for it.
#[derive(Clone, Debug, PartialEq)]
pub struct HotTemp {
    pub sensor: CompactStr,
    pub c: f64,
    pub limit: f64,
}

impl HotTemp {
    fn to_json(&self) -> String {
        format!("{{\"sensor\":{},\"c\":{},\"limit\":{}}}", json_str(&self.sensor), self.c, self.limit)
    }

    fn parse(v: &makepad_strict_json::Value) -> Option<Self> {
        let t = Temp::parse(v)?;
        Some(Self { sensor: t.sensor, c: t.c, limit: t.limit? })
    }
}

/// One build guest consumes a fixed reservation including its writable
/// disk and any GPU mappings. CPU guests share the pool. A GPU guest owns
/// it for its lease. Current readiness can change without altering capacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VmPool {
    pub slots: u32,
    /// What a guest without a GPU takes from the box.
    pub reserve_gb: f64,
    /// The same with the RAM behind a GPU's frames and mappings.
    pub gpu_reserve_gb: f64,
    pub venus: bool,
    pub exclusive: bool,
    pub cpu_ready: bool,
    pub venus_ready: bool,
    pub exclusive_ready: bool,
}

impl VmPool {
    pub fn new(slots: u32, reserve_gb: f64, venus: bool, exclusive: bool) -> Self {
        Self { slots, reserve_gb, gpu_reserve_gb: reserve_gb, venus, exclusive, cpu_ready: slots != 0,
            venus_ready: venus, exclusive_ready: exclusive }
    }

    pub fn reserve(&self, gpu: runner::VmGpu) -> f64 {
        if gpu == runner::VmGpu::None { self.reserve_gb } else { self.gpu_reserve_gb }
    }

    pub fn ready(&self, gpu: runner::VmGpu) -> bool {
        use runner::VmGpu;
        self.slots != 0 && match gpu {
            VmGpu::None => self.cpu_ready,
            VmGpu::Venus => self.venus && self.venus_ready,
            VmGpu::Exclusive => self.exclusive && self.exclusive_ready,
        }
    }

    fn json(self) -> String {
        let Self { slots, reserve_gb, gpu_reserve_gb, venus, exclusive, cpu_ready, venus_ready, exclusive_ready } = self;
        format!(r#","vm_pool":{{"slots":{slots},"reserve_gb":{reserve_gb},"gpu_reserve_gb":{gpu_reserve_gb},"venus":{venus},"exclusive":{exclusive},"cpu_ready":{cpu_ready},"venus_ready":{venus_ready},"exclusive_ready":{exclusive_ready}}}"#)
    }

    fn parse(v: &makepad_strict_json::Value) -> Option<Self> {
        let slots = u32::try_from(v.get("slots")?.as_u64()?).ok()?;
        let reserve_gb = num(v.get("reserve_gb")?)?;
        // A node that charges every guest alike says one number.
        let gpu_reserve_gb = match v.get("gpu_reserve_gb") { Some(gb) => num(gb)?, None => reserve_gb };
        if !reserve_gb.is_finite() || reserve_gb <= 0.0 || !gpu_reserve_gb.is_finite() || gpu_reserve_gb < reserve_gb { return None; }
        Some(Self { slots, reserve_gb, gpu_reserve_gb,
            venus: v.get("venus")?.as_bool()?,
            exclusive: v.get("exclusive")?.as_bool()?,
            cpu_ready: v.get("cpu_ready")?.as_bool()?,
            venus_ready: v.get("venus_ready")?.as_bool()?,
            exclusive_ready: v.get("exclusive_ready")?.as_bool()?,
        })
    }
}

/// A node's capabilities and health, as its hub measures them (`caps` service).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Caps {
    /// None on older hubs and Windows; measured by the node, never inferred by the master.
    pub exec_limits: Option<crate::os::ExecLimits>,
    pub node: CompactStr,
    pub arch: CompactStr,
    pub os: CompactStr,
    /// Guest platforms this node can start, and the resources of its build VM.
    pub vm: Vec<String>,
    /// Why a MakepadOS node has no guest (empty: it has one, or an older hub).
    pub no_vm: String,
    pub vm_cores: u32,
    pub vm_ram_gb: f64,
    /// Per-guest disk swap. Older hubs report RAM alone.
    pub vm_swap_gb: f64,
    pub vm_pool: Option<VmPool>,
    /// Empty unless this node provides a Vulkan implementation.
    pub vulkan: CompactStr,
    pub cpu: CompactStr,
    /// the `-C target-cpu` every program it runs may be built for ([`caps::cpu_target`]): what a
    /// build `--for` it takes in place of `native` (empty: an older hub)
    pub cpu_target: CompactStr,
    pub cores: u32,
    /// The CPUs its lease.conf pins shared kinds (`cpus.shared`) and timed leases (`cpus.timed`)
    /// to, counted (0: not pinned, all of `cores`): what a lease of each can use
    /// ([`Caps::cores_for`]). Budgeted at all 32 cores, a box's shared leases were charged 32 on the
    /// 16 CPUs they are pinned to: load 66 with 70 threads runnable (11-06).
    pub cpus_shared: u32,
    pub cpus_timed: u32,
    pub load1: f64,
    pub ram_gb: f64,
    pub ram_avail_gb: f64,
    /// What the box holds in RAM outside its leases (its WM, services, hub, kernel, tmpfs; on a
    /// Mac the OS's own and every app's too): the memory in use, less the leases' own at the same
    /// look, measured each caps poll (0: an older hub)
    pub ram_resident_gb: f64,
    pub disk_free_gb: f64,
    pub disk_total_gb: f64,
    /// `name:vram_gb` per GPU
    pub gpus: Vec<(String, f64)>,
    /// per GPU, in the order of `gpus`: (use %, VRAM used GB)
    pub gpu_busy: Vec<(f64, f64)>,
    /// The GPU the box draws on that no lease reserves, by name: a Mac's (Apple silicon's is its
    /// chip's, named by the chip). No lease resource, so not in `gpus` (the GPUs leases reserve,
    /// with their VRAM: gpu lease slots), but what a `--needs gpu=1` ask asks for: without it every
    /// Mac read gpu=none, and a Metal session pinned to a Mac was denied (L1616264, 11-23).
    /// Empty: none, or an older hub.
    pub shared_gpu: CompactStr,
    /// Temperatures and the hub's hysteresis state; empty on older hubs and other platforms.
    pub temps: Vec<Temp>,
    pub hot: Vec<HotTemp>,
    /// CPU use of all cores since the previous measure (None: the first one)
    pub cpu_pct: Option<f64>,
    /// The tasks that waited for a CPU since the previous measure, on average (Linux: the run
    /// delay `/proc/schedstat` sums per CPU, over the time between the two looks; None elsewhere
    /// and on the first look). With `cpu_pct` it is the box's demand: a box busy at 100% reads no
    /// load past its cores anywhere else (16-core pool boxes at load 23-34, 11-18).
    pub cpu_wait: Option<f64>,
    /// the box's CPU since the previous measure by whose it was ([`crate::top::cpu_split`]), cores
    /// on average: each lease's, and the busiest processes outside them (what, pid). A box measured
    /// busier than its leases' charges names a lease past its charge and these as what took the rest
    pub busy_leases: Vec<(String, f64)>,
    pub busy_outside: Vec<(String, u32, f64)>,
    /// Total measured CPU in cores across processes outside leases, zero on older hubs.
    pub outside_cores: f64,
    /// the compilers at work in each lease's tree ([`crate::top::CpuSplit::builds`]): (lease,
    /// cores, the crate the busiest builds). A live session's app's builds keep the session from
    /// its idle end (`orch::live`).
    pub lease_builds: Vec<(String, f64, String)>,
    /// `cpu_wait` by lease: each lease's share of it by its run scopes' runnable threads at the
    /// look. A box's waiting tasks read as work outside its leases while a tests shard's own
    /// threads made them (22 waiting beside a 12-core shard, L1447930, 11-19).
    pub wait_leases: Vec<(String, f64)>,
    /// A Mac's GPU used outside every lease since the previous look, % of the GPU, and its
    /// busiest three outside users (what, pid, % of the GPU), what a GPU timing waits on
    /// ([`sched::Req::gpu`]); None off a Mac, on the first look, or if the registry could not be read
    pub mac_gpu: Option<(f64, Vec<(String, u32, f64)>)>,
    /// a display / WM session the node can show windows on
    pub display: Option<String>,
    /// what a WM of ours there answered on another hosted wire (its probe): it hosts no app of
    /// today, so the box takes no screen or gui lease until that WM restarts; empty: none such
    pub wm_wire: String,
    /// why the box's live WM shows nothing ([`caps::dark_of`]): every window opened there times
    /// out on its first frame, so the box takes no screen or gui lease until it shows one; empty:
    /// it shows one, or could not say
    pub wm_dark: String,
    /// what the box's waiting WM restart waits on when only leases hold it: it drains, taking no
    /// new lease the restart would wait for until it has restarted ([`sched::Req::cut_by_wm_restart`]);
    /// empty: none waits, or a person's reason holds it (it never drains for those)
    pub wm_drain: String,
    /// what on the box runs older code than its checkout ([`crate::sync::serve::stale_runs`]): its
    /// WM or a JIT app whose binary a build replaced, how long ago, and a waiting WM restart's wait,
    /// since when and on what; empty: everything there runs its checkout's build
    pub stale: String,
    /// since when the oldest of [`Self::stale`] has been so: when a build first replaced what it
    /// runs, else its start (wall ms; 0: none)
    pub stale_since_ms: u64,
    /// percent and charging, on devices with a battery
    pub battery: Option<(u32, bool)>,
    pub role: Option<Role>,
    pub spec: String,
    /// slots per kind from the node's lease.conf (kind, n)
    pub slots: Vec<(Kind, u32)>,
    pub disk_floor_gb: f64,
    /// where its disk warns: the JIT's floor less a margin ([`disk::warn_gb`])
    pub disk_warn_gb: f64,
    pub timed: bool,
    /// a pool box that takes timed work while the bench boxes that meet it are taken by it
    /// (`timed = spare`, [`sched`]'s spare rule)
    pub timed_spare: bool,
    /// `checkout` (desktop) or `store` (JIT hosts): DEVHUB2's applier
    pub apply: CompactStr,
    /// The Desk Link endpoint of a JIT host that embeds one ([`crate::embed`]); None elsewhere.
    pub desk_link: Option<crate::embed::DeskLinkState>,
    /// A dev switch flip made on the node itself (its tray / task view), not yet taken by the
    /// master: the master adopts it (saves, pushes), and the push clears it here.
    pub dev_req: Option<bool>,
    /// the commits the node's work tree holds (`<makepad sha>[,<commercial sha>]`, [`tree::Pin`];
    /// empty: unknown): the scheduler prefers a node already there for a lease of those commits
    pub tree: CompactStr,
    /// Lanes with native trees (and warm targets) on this box; the configured capacity.
    pub native: Vec<String>,
    pub native_trees: u32,
    /// the deployment checkout's commits, in the same form as `tree`; empty: no deployment
    pub deploy: CompactStr,
    /// a sync apply moves and builds the deployment now: no timed lease starts until it ends
    pub applying: bool,
    /// the hub builds itself now ([`exec::build_hub`]): no timed lease starts beside it (its cores
    /// are the self-update's lease, [`sched::Req::hub_build`])
    pub hub_building: bool,
    /// its background builds (its own, its deployment's) keep to its efficiency cores: a Mac a
    /// person uses ([`crate::os::clamps_background`])
    pub background_qos: bool,
    /// whether its default audio output runs, as its hub's last probe found
    /// ([`caps::probe_audio`]): what an `audio` need reads. None where no probe ran (a box a
    /// person uses, a Windows box, one without the player, an older hub)
    pub audio_out: Option<bool>,
    /// the hub's pre-warm runs now (sync/prewarm.rs): a lease start stops it, and the RAM it holds
    /// among the residents passes
    pub prewarming: bool,
    /// the commit the node's hub was started from (empty: a hub from before it said so)
    pub hub_rev: CompactStr,
    /// the hub's resident memory and its live heap ([`crate::heap`]), MB (0: not said)
    pub hub_rss_mb: u64,
    pub hub_heap_mb: u64,
    /// why this box cannot link a program (its toolchain probe); empty: it can
    pub sick: String,
    /// the kernel's clock source on an x86 Linux box (`tsc`, `hpet`); empty elsewhere
    /// ([`caps::slow_clock`])
    pub clocksource: CompactStr,
    /// the CEF distribution its checkout holds ([`caps::cef_dist`]): a live session's app is given
    /// it (`MAKEPAD_CEF_DIST_DIR`); empty: none, or a hub too old to say, and the app is given none
    pub cef_dist: String,
    /// a Mac's memory pressure (`kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4
    /// critical); 0 elsewhere ([`caps::mac_pressure`])
    pub mem_pressure: u32,
    /// a Linux box's memory stall: PSI `full avg10` in percent; 0 elsewhere
    /// ([`caps::memory_stall`])
    pub mem_stall: f64,
    /// its PSI `some avg10` (percent; 0 elsewhere): set against its leases' own stalls
    /// ([`caps::own_stall`])
    pub mem_some: f64,
    /// its leases whose runs sit at their own memory cap (`MemoryHigh`): lease, its scope's stall
    /// (PSI `some avg10`, percent) and the cap, GB ([`caps::scope_cap_of`])
    pub capped_leases: Vec<(String, f64, f64)>,
    /// the outage of this hub its WM recorded before it ran ([`makepad_devhub_conf::Trouble`]):
    /// handed out in one caps answer, which the master says as a warning; empty: none
    pub trouble: String,
    /// what the node's hub waits on now, one line each ([`crate::held::stalls`]): `<waiter>
    /// waits on <lock> held by <holder>` (a deadlock said as one)
    pub stalls: Vec<String>,
    /// the node's rustc (`1.97.1`; empty: not known)
    pub rustc: CompactStr,
    /// the targets its toolchain holds a std for (`x86_64-pc-windows-msvc`; [`caps::rust_targets`]):
    /// a run that builds for one goes only where it is. Empty: a hub from before the report.
    pub rust_targets: Vec<String>,
    /// the facilities the hub has ([`FEATURES`]); empty: a hub from before feature reports
    pub features: Vec<CompactStr>,
    /// Optional per-box dev JIT store report.
    pub jit_store: Option<std::sync::Arc<jitstore::Snapshot>>,
    /// the services the node's WM supervises (`~/.makepad/wm/<name>.state`): name, start wall ms
    pub services: Vec<(String, u64)>,
    /// those of [`Self::services`] that run a build their checkout has since replaced
    /// ([`crate::sync::serve::stale_runs`]): the update roll restarts them, whenever they started
    pub services_stale: Vec<String>,
    /// ms since a person's last input at the box, as its WM or a Mac's HID system saw it
    /// ([`user`]; None: none since its hub started, or nothing senses it): a visible live
    /// session there is in use meanwhile. It takes the box out of no pool.
    pub input_idle_ms: Option<u64>,
    /// someone watches the box's screen ([`user::UserTrack::watched`]): what they would see waits
    /// (a WM restart, a screen lease's app ended as forgotten); leases go on as ever
    pub watched: bool,
    /// an app of ours that runs outside every lease and that a person uses now, or did within
    /// [`hand::GRACE_MS`] ([`HandHeld`]): the box takes no work that does not name it
    pub hand_held: Option<HandHeld>,
}

/// An app of ours running outside devhub that a person uses ([`hand`]), by its own say (an XR
/// headset streaming its view).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct HandHeld {
    /// the registry's label (`Fab`)
    pub app: String,
    pub pid: u32,
    /// how a person uses it: `an XR headset (Quest 3)`, and since when it ended while its grace
    /// lasts
    pub how: String,
}

impl HandHeld {
    pub fn to_json(&self) -> String {
        format!("{{\"app\":{},\"pid\":{},\"how\":{}}}", json_str(&self.app), self.pid, json_str(&self.how))
    }

    pub fn parse(v: &makepad_strict_json::Value) -> Option<HandHeld> {
        Some(HandHeld { app: v.get("app")?.as_str()?.to_string(), pid: v.get("pid").and_then(num).unwrap_or(0.0) as u32, how: v.get("how").and_then(|x| x.as_str()).unwrap_or("").to_string() })
    }

    /// `held: Fab in use by a person via an XR headset (Quest 3)`.
    pub fn line(&self) -> String {
        format!("held: {} in use by a person via {}", self.app, self.how)
    }
}

/// One hub build that finished on a node: when (wall ms), how long, the CPU seconds of its
/// processes and the most RAM they held at once (None: not measured there, Windows). Its hub's
/// restart answer carries it to the master's ledger, the measure of its class.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HubMeasure {
    pub end_ms: u64,
    pub wall_ms: u64,
    pub cpu_s: Option<f64>,
    pub peak_gb: Option<f64>,
}

impl HubMeasure {
    pub fn to_json(&self) -> String {
        let n = |x: Option<f64>| x.map_or("null".to_string(), |x| format!("{x:.3}"));
        format!("{{\"end_ms\":{},\"wall_ms\":{},\"cpu_s\":{},\"peak_gb\":{}}}", self.end_ms, self.wall_ms, n(self.cpu_s), n(self.peak_gb))
    }

    pub fn parse(v: &makepad_strict_json::Value) -> Option<HubMeasure> {
        let n = |k: &str| v.get(k).and_then(num).filter(|x| x.is_finite() && *x >= 0.0);
        Some(HubMeasure { end_ms: n("end_ms")? as u64, wall_ms: n("wall_ms")? as u64, cpu_s: n("cpu_s"), peak_gb: n("peak_gb") })
    }
}

/// The facilities this build's hub has, by name, reported in its caps ([`Caps::features`]). A
/// request lists the ones its fields need and goes only to a hub that reports them all, in place
/// of the one protocol number a facility used to raise. A new facility is a new
/// name here; none is ever renamed or reused.
pub const FEATURES: &[&str] = &[
    "domain-runs", // the resident JIT can start isolated domains
    "domain-apps-only", // this host has no domain-local check or test driver
    "vm-linux", // Linux guest runs
    "vm-snapshot", // disposable guest snapshots
    "vm-vulkan", // Vulkan in a guest
    "ship-done", // a tree lease's shipped sources
    "overlay", // overlay sources and base blobs
    "native-trees", // per-lane native trees
    "detach", // detachable live runs
    "jit-inputs", // compiled-file dev JIT inputs, a dep-info mismatch never fails
    "handover", // its restart ends nothing, so it restarts for its update at once
    "warm-trees", // warm leases use another lane's native tree and target
    "overlay-edits", // each overlay lease has its own edits
    "hub-jobs", // a hub build takes the jobs its room was granted, `hub-restart <sha> jobs=N`
    "shared-native", // the shards of one tests bucket run share their native tree
    "tell", // `lease-tell`, the lease's `$DEVHUB_TOLD` file, the tests run's queue
    "jit-ask", // an explicit `--jit` is the run's JIT for any command, held for it at `$MAKEPAD_LOADER`
    "jit-copy", // `jit-read` / `jit-put`, a `--jit` copied to the box a lease is granted on
    "nested", // a rev names any nested repository
    "for-cpu", // a lease builds `--for` another box's CPU
    "deploy-jobs", // an apply's prebuild takes the jobs its room was granted, `apply ... jobs=N`
    "gpu-quiet", // a GPU timing (`gpu` in its lease-start) waits for its GPU, not the box's CPU
    "jit-jobs", // a lease's JIT build admitted on fewer cores than it measures builds on those, `cost.jit_jobs`
    "live-threads", // a live session that asked its cores runs its JIT and app on them, `cost.threads`
    "pool-cores", // a live test session's long-lived pools size from its call's charge, `cost.pool_cores`
    "serial", // its USB serial devices, their claims and sessions (`crate::serial`)
    "start-unquiet", // a timed start past its wait for a quiet box starts beside the work outside every lease, `unquiet`
    "kept-native", // a kept lane's native tree is never taken for room nor swept, `kept` in a lease start names them
    "call-cores", // a live call that starts short runs on its cores, `lease-weight <id> call <cores>` (Linux: its scopes' CPUQuota)
    "launch-cores", // a live launch that starts short runs on its cores, `cost.call_cores` in its lease-start, and so do the scopes a confined call starts
    "grant-cores", // a shared lease that is no live session can be held to its grant, `lease-weight <id> grant [<cores>]` (Linux: its scopes' CPUQuota)
];

/// Whether `t` can be a `-C target-cpu` a lease builds for (it goes into the build's flags):
/// lowercase letters, digits, `-` and `.`.
pub fn valid_cpu_target(t: &str) -> bool {
    !t.is_empty() && t.len() <= 40 && t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}
/// In a box's refusal of a timed lease's start: something builds there, and the master places the
/// lease again on a new look at the box.
pub const TIMED_AFTER: &str = "timed work starts after it";

impl Caps {
    pub fn has(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    pub fn role(&self) -> Role {
        self.role.unwrap_or(Role::Pool)
    }

    /// The cores a lease of `kind` runs on: the CPUs its kind is pinned to, else all of them.
    pub fn cores_for(&self, kind: Kind) -> u32 {
        let pinned = if kind == Kind::Timed { self.cpus_timed } else { self.cpus_shared };
        if pinned > 0 { pinned.min(self.cores) } else { self.cores }
    }

    pub fn slots(&self, kind: Kind) -> u32 {
        self.slots.iter().find(|(k, _)| *k == kind).map_or(0, |(_, n)| *n)
    }

    pub fn to_json(&self) -> String {
        let gpus: Vec<String> = self
            .gpus
            .iter()
            .enumerate()
            .map(|(i, (n, v))| {
                let busy = self.gpu_busy.get(i).map_or(String::new(), |(u, m)| format!(",\"util_pct\":{u:.0},\"used_gb\":{m:.1}"));
                format!("{{\"name\":{},\"vram_gb\":{v:.1}{busy}}}", json_str(n))
            })
            .collect();
        let vm = self.vm.iter().map(|v| json_str(v)).collect::<Vec<_>>().join(",");
        let mut vm_pool = self.vm_pool.map_or_else(String::new, VmPool::json)
            + &if self.no_vm.is_empty() { String::new() } else { format!(",\"no_vm\":{}", json_str(&self.no_vm)) };
        if self.vm_swap_gb != 0.0 {
            vm_pool.push_str(&format!(",\"vm_swap_gb\":{}", makepad_strict_json::Value::F64(self.vm_swap_gb).to_json()));
        }
        let exec_limits = self.exec_limits.map_or("null".into(), |l| l.to_json());
        let temps = self.temps.iter().map(Temp::to_json).collect::<Vec<_>>().join(",");
        let hot = self.hot.iter().map(HotTemp::to_json).collect::<Vec<_>>().join(",");
        let slots: Vec<String> = self.slots.iter().map(|(k, n)| format!("\"{}\":{n}", k.as_str())).collect();
        format!(
            "{{\"exec_limits\":{exec_limits},\"temps\":[{temps}],\"hot\":[{hot}],\"rustc\":{},\"node\":{},\"arch\":{},\"os\":{},\"vm\":[{vm}],\"vm_cores\":{},\"vm_ram_gb\":{}{vm_pool},\"vulkan\":{},\"cpu\":{},\"cpu_target\":{},\"cores\":{},\"cpus_shared\":{},\"cpus_timed\":{},\"cpu_pct\":{},\"cpu_wait\":{},\"load1\":{:.2},\"ram_gb\":{:.1},\"ram_avail_gb\":{:.1},\"ram_resident_gb\":{:.1},\"disk_free_gb\":{:.1},\"disk_total_gb\":{:.1},\"gpus\":[{}],\"shared_gpu\":{},\"display\":{},\"battery\":{},\"role\":\"{}\",\"spec\":{},\"slots\":{{{}}},\"disk_floor_gb\":{:.0},\"disk_warn_gb\":{:.0},\"timed\":{},\"timed_spare\":{},\"apply\":{},\"desk_link\":{},\"dev_req\":{},\"tree\":{},\"deploy\":{},\"applying\":{},\"stalls\":[{}],\"sick\":{},\"clocksource\":{},\"cef_dist\":{},\"mem_pressure\":{},\"mem_stall\":{:.1},\"trouble\":{},\"wm_wire\":{},\"wm_dark\":{},\"wm_drain\":{},\"stale\":{},\"stale_since_ms\":{},\"hub_rev\":{},\"hub_rss_mb\":{},\"hub_heap_mb\":{},\"features\":[{}]{}{},\"services\":{{{}}},\"services_stale\":[{}],\"input_idle_ms\":{},\"watched\":{},\"hand_held\":{}}}",
            json_str(&self.rustc),
            json_str(&self.node),
            json_str(&self.arch),
            json_str(&self.os),
            self.vm_cores,
            self.vm_ram_gb,
            json_str(&self.vulkan),
            json_str(&self.cpu),
            json_str(&self.cpu_target),
            self.cores,
            self.cpus_shared,
            self.cpus_timed,
            self.cpu_pct.map_or("null".to_string(), |p| format!("{p:.1}")),
            self.cpu_wait.map_or("null".to_string(), |w| format!("{w:.2}")),
            self.load1,
            self.ram_gb,
            self.ram_avail_gb,
            self.ram_resident_gb,
            self.disk_free_gb,
            self.disk_total_gb,
            gpus.join(","),
            json_str(&self.shared_gpu),
            self.display.as_deref().map_or("null".to_string(), json_str),
            self.battery.map_or("null".to_string(), |(p, c)| format!("{{\"pct\":{p},\"charging\":{c}}}")),
            self.role().as_str(),
            json_str(&self.spec),
            slots.join(","),
            self.disk_floor_gb,
            self.disk_warn_gb,
            self.timed,
            self.timed_spare,
            json_str(&self.apply),
            self.desk_link.as_ref().map_or("null".to_string(), |d| d.to_json()),
            match self.dev_req { Some(true) => "true", Some(false) => "false", None => "null" },
            json_str(&self.tree),
            json_str(&self.deploy),
            self.applying,
            self.stalls.iter().map(|l| json_str(l)).collect::<Vec<_>>().join(","),
            json_str(&self.sick),
            json_str(&self.clocksource),
            json_str(&self.cef_dist),
            self.mem_pressure,
            self.mem_stall,
            json_str(&self.trouble),
            json_str(&self.wm_wire),
            json_str(&self.wm_dark),
            json_str(&self.wm_drain),
            json_str(&self.stale),
            self.stale_since_ms,
            json_str(&self.hub_rev),
            self.hub_rss_mb,
            self.hub_heap_mb,
            self.features.iter().map(|f| json_str(f)).collect::<Vec<_>>().join(","),
            format!(",\"rust_targets\":[{}],\"native\":[{}],\"native_trees\":{}{},\"hub_building\":{},\"background_qos\":{},\"audio_out\":{},\"prewarming\":{},\"busy_leases\":[{}],\"busy_outside\":[{}],\"outside_cores\":{:.2},\"wait_leases\":[{}],\"lease_builds\":[{}],\"mem_some\":{:.1},\"capped_leases\":[{}]", self.rust_targets.iter().map(|t| json_str(t)).collect::<Vec<_>>().join(","), self.native.iter().map(|l| json_str(l)).collect::<Vec<_>>().join(","), self.native_trees, self.jit_store.as_ref().map_or(String::new(), |v| format!(",\"jit_store\":{}", v.to_json())), self.hub_building, self.background_qos, self.audio_out.map_or("null".to_string(), |b| b.to_string()), self.prewarming,
                self.busy_leases.iter().map(|(lease, cores)| format!("{{\"lease\":{},\"cores\":{cores:.2}}}", json_str(lease))).collect::<Vec<_>>().join(","),
                self.busy_outside.iter().map(|(what, pid, cores)| format!("{{\"what\":{},\"pid\":{pid},\"cores\":{cores:.2}}}", json_str(what))).collect::<Vec<_>>().join(","),
                self.outside_cores,
                self.wait_leases.iter().map(|(lease, tasks)| format!("{{\"lease\":{},\"tasks\":{tasks:.2}}}", json_str(lease))).collect::<Vec<_>>().join(","),
                self.lease_builds.iter().map(|(lease, cores, what)| format!("{{\"lease\":{},\"cores\":{cores:.2},\"what\":{}}}", json_str(lease), json_str(what))).collect::<Vec<_>>().join(","),
                self.mem_some,
                self.capped_leases.iter().map(|(lease, stall, high)| format!("{{\"lease\":{},\"stall\":{stall:.1},\"high_gb\":{high:.2}}}", json_str(lease))).collect::<Vec<_>>().join(",")),
            self.mac_gpu.as_ref().map_or(String::new(), |(pct, on)| format!(",\"mac_gpu\":{{\"pct\":{pct:.0},\"on\":[{}]}}", on.iter().map(|(what, pid, pct)| format!("{{\"what\":{},\"pid\":{pid},\"pct\":{pct:.2}}}", json_str(what))).collect::<Vec<_>>().join(","))),
            self.services.iter().map(|(n, t)| format!("{}:{t}", json_str(n))).collect::<Vec<_>>().join(","),
            self.services_stale.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(","),
            self.input_idle_ms.map_or("null".to_string(), |m| m.to_string()),
            self.watched,
            self.hand_held.as_ref().map_or("null".to_string(), |h| h.to_json()),
        )
    }

    pub fn parse(text: &str) -> Option<Caps> {
        let v = makepad_strict_json::parse(text.as_bytes()).ok()?;
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let f = |k: &str| v.get(k).and_then(num).unwrap_or(0.0);
        let mut c = Caps {
            exec_limits: v.get("exec_limits").and_then(crate::os::ExecLimits::parse),
            temps: v.get("temps").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(Temp::parse).collect(),
            hot: v.get("hot").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(HotTemp::parse).collect(),
            node: s("node").into(),
            arch: s("arch").into(),
            os: s("os").into(),
            vm: v.get("vm").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            no_vm: s("no_vm").into(),
            vm_cores: f("vm_cores") as u32,
            vm_ram_gb: f("vm_ram_gb"),
            vm_swap_gb: match v.get("vm_swap_gb") {
                Some(gb) => num(gb).filter(|n| n.is_finite() && *n >= 0.0)?,
                None => 0.0,
            },
            vm_pool: match v.get("vm_pool") { Some(pool) => Some(VmPool::parse(pool)?), None => None },
            vulkan: s("vulkan").into(),
            cpu: s("cpu").into(),
            cpu_target: s("cpu_target").into(),
            cores: f("cores") as u32,
            cpus_shared: f("cpus_shared") as u32,
            cpus_timed: f("cpus_timed") as u32,
            cpu_pct: v.get("cpu_pct").and_then(num),
            cpu_wait: v.get("cpu_wait").and_then(num),
            outside_cores: f("outside_cores"),
            load1: f("load1"),
            ram_gb: f("ram_gb"),
            ram_avail_gb: f("ram_avail_gb"),
            ram_resident_gb: f("ram_resident_gb"),
            disk_free_gb: f("disk_free_gb"),
            disk_total_gb: f("disk_total_gb"),
            display: v.get("display").and_then(|x| x.as_str()).map(str::to_string),
            role: Role::parse(s("role")),
            spec: s("spec").into(),
            disk_floor_gb: f("disk_floor_gb"),
            disk_warn_gb: f("disk_warn_gb"),
            timed: v.get("timed").and_then(|x| x.as_bool()).unwrap_or(false),
            timed_spare: v.get("timed_spare").and_then(|x| x.as_bool()).unwrap_or(false),
            apply: s("apply").into(),
            desk_link: v.get("desk_link").and_then(crate::embed::DeskLinkState::parse),
            dev_req: v.get("dev_req").and_then(|x| x.as_bool()),
            tree: s("tree").into(),
            native: v.get("native").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            native_trees: v.get("native_trees").and_then(num).map_or(caps::NATIVE_TREES, |n| n as u32),
            deploy: s("deploy").into(),
            applying: v.get("applying").and_then(|x| x.as_bool()).unwrap_or(false),
            hub_building: v.get("hub_building").and_then(|x| x.as_bool()).unwrap_or(false),
            background_qos: v.get("background_qos").and_then(|x| x.as_bool()).unwrap_or(false),
            audio_out: v.get("audio_out").and_then(|x| x.as_bool()),
            prewarming: v.get("prewarming").and_then(|x| x.as_bool()).unwrap_or(false),
            hub_rev: s("hub_rev").into(),
            hub_rss_mb: f("hub_rss_mb") as u64,
            hub_heap_mb: f("hub_heap_mb") as u64,
            sick: s("sick").into(),
            clocksource: s("clocksource").into(),
            cef_dist: s("cef_dist").into(),
            mem_pressure: f("mem_pressure") as u32,
            mem_stall: f("mem_stall"),
            mem_some: f("mem_some"),
            trouble: s("trouble").into(),
            stalls: v.get("stalls").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            wm_wire: s("wm_wire").into(),
            wm_dark: s("wm_dark").into(),
            wm_drain: s("wm_drain").into(),
            stale: s("stale").into(),
            stale_since_ms: f("stale_since_ms") as u64,
            rustc: s("rustc").into(),
            rust_targets: v.get("rust_targets").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            features: v.get("features").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(CompactStr::from)).collect(),
            jit_store: v.get("jit_store").filter(|v| !v.is_null()).map(|v| std::sync::Arc::new(jitstore::Snapshot::parse(v))),
            services: match v.get("services") {
                Some(makepad_strict_json::Value::Obj(o)) => o.iter().filter_map(|(k, x)| num(x).map(|t| (k.clone(), t as u64))).collect(),
                _ => Vec::new(),
            },
            services_stale: v.get("services_stale").and_then(|v| v.as_arr()).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            input_idle_ms: v.get("input_idle_ms").and_then(num).map(|m| m as u64),
            watched: v.get("watched").and_then(|x| x.as_bool()).unwrap_or(false),
            hand_held: v.get("hand_held").and_then(HandHeld::parse),
            shared_gpu: v.get("shared_gpu").and_then(|x| x.as_str()).unwrap_or("").into(),
            ..Default::default()
        };
        if let Some(a) = v.get("gpus").and_then(|x| x.as_arr()) {
            for g in a {
                c.gpus.push((g.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(), g.get("vram_gb").and_then(num).unwrap_or(0.0)));
                if let Some(u) = g.get("util_pct").and_then(num) {
                    c.gpu_busy.push((u, g.get("used_gb").and_then(num).unwrap_or(0.0)));
                }
            }
        }
        for b in v.get("busy_leases").and_then(|x| x.as_arr()).unwrap_or(&[]) {
            c.busy_leases.push((b.get("lease").and_then(|x| x.as_str()).unwrap_or("").to_string(), b.get("cores").and_then(num).unwrap_or(0.0)));
        }
        for b in v.get("lease_builds").and_then(|x| x.as_arr()).unwrap_or(&[]) {
            let text = |k: &str| b.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            c.lease_builds.push((text("lease"), b.get("cores").and_then(num).unwrap_or(0.0), text("what")));
        }
        for b in v.get("wait_leases").and_then(|x| x.as_arr()).unwrap_or(&[]) {
            c.wait_leases.push((b.get("lease").and_then(|x| x.as_str()).unwrap_or("").to_string(), b.get("tasks").and_then(num).unwrap_or(0.0)));
        }
        for b in v.get("capped_leases").and_then(|x| x.as_arr()).unwrap_or(&[]) {
            c.capped_leases.push((b.get("lease").and_then(|x| x.as_str()).unwrap_or("").to_string(), b.get("stall").and_then(num).unwrap_or(0.0), b.get("high_gb").and_then(num).unwrap_or(0.0)));
        }
        let busy = |b: &makepad_strict_json::Value, unit: &str| (b.get("what").and_then(|x| x.as_str()).unwrap_or("").to_string(), b.get("pid").and_then(num).unwrap_or(0.0) as u32, b.get(unit).and_then(num).unwrap_or(0.0));
        c.busy_outside = v.get("busy_outside").and_then(|x| x.as_arr()).unwrap_or(&[]).iter().map(|b| busy(b, "cores")).collect();
        c.mac_gpu = v.get("mac_gpu").and_then(|g| Some((g.get("pct").and_then(num)?, g.get("on").and_then(|x| x.as_arr()).unwrap_or(&[]).iter().map(|b| busy(b, "pct")).collect())));
        if let Some(b) = v.get("battery").filter(|b| b.get("pct").is_some()) {
            c.battery = Some((b.get("pct").and_then(num).unwrap_or(0.0) as u32, b.get("charging").and_then(|x| x.as_bool()).unwrap_or(false)));
        }
        if let Some(sl) = v.get("slots") {
            for k in KINDS {
                if let Some(n) = sl.get(k.as_str()).and_then(num) {
                    c.slots.push((k, n as u32));
                }
            }
        }
        Some(c)
    }
}

/// A JSON number as f64 (strict-json keeps integers and floats apart).
pub fn num(v: &makepad_strict_json::Value) -> Option<f64> {
    match v {
        makepad_strict_json::Value::Int(i) => Some(*i as f64),
        makepad_strict_json::Value::F64(f) => Some(*f),
        _ => None,
    }
}

/// The lease words of `makepad devhub` (`wt` runs locally; the rest talk to the master).
pub fn cli(args: &[&str]) -> Option<i32> {
    if let Some(code) = wt::cli(args) {
        return Some(code);
    }
    client::cli(args)
}

/// The commits a lease runs at: makepad, and each nested repository it named
/// ([`crate::nested`]), by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pin {
    pub makepad: String,
    pub nested: std::collections::BTreeMap<String, String>,
}

impl Pin {
    /// makepad at `makepad`, no nested repository.
    pub fn at(makepad: &str) -> Pin {
        Pin { makepad: makepad.to_string(), nested: Default::default() }
    }

    /// The pin with nested repository `name` at `sha`.
    pub fn with(mut self, name: &str, sha: &str) -> Pin {
        self.nested.insert(name.to_string(), sha.to_string());
        self
    }

    /// A tree at this pin serves a lease at `other` without moving: the same makepad commit, and
    /// the same commit of each nested repository both name (a lease that names none of one takes
    /// the tree's as it is).
    pub fn fits(&self, other: &Pin) -> bool {
        self.makepad == other.makepad && self.nested.iter().all(|(name, sha)| other.nested.get(name).is_none_or(|o| o == sha))
    }

    /// `<makepad sha>[,<name>=<sha>]...` (the ledger's and caps' form).
    pub fn key(&self) -> String {
        self.nested.iter().fold(self.makepad.clone(), |k, (name, sha)| format!("{k},{name}={sha}"))
    }

    pub fn parse(key: &str) -> Option<Pin> {
        let mut it = key.split(',');
        let mut pin = Pin::at(it.next().filter(|s| hex40(s))?);
        for side in it {
            let (name, sha) = side.split_once('=')?;
            if !crate::nested::valid(name) || !hex40(sha) || pin.nested.insert(name.to_string(), sha.to_string()).is_some() {
                return None;
            }
        }
        Some(pin)
    }

    /// The commits of a pinned `--rev` (`branch@sha[,<name>=branch@sha]...`, [`pin_revs`]).
    pub fn of_rev(spec: &str) -> Option<Pin> {
        let (mk, nested) = parse_pinned(spec).ok()?;
        Some(Pin { makepad: mk.sha, nested: nested.into_iter().map(|(name, side)| (name, side.sha)).collect() })
    }

    pub fn short(&self) -> String {
        let s = |x: &str| x[..10.min(x.len())].to_string();
        self.nested.iter().fold(s(&self.makepad), |k, (name, sha)| format!("{k},{name}={}", s(sha)))
    }

    /// Each repository of the pin: its name, its commit and what its paths start with in the tree
    /// (makepad's nothing, a nested one's `apps/<name>/`).
    pub fn repos(&self) -> Vec<(&str, &str, String)> {
        std::iter::once(("makepad", self.makepad.as_str(), String::new())).chain(self.nested.iter().map(|(name, sha)| (name.as_str(), sha.as_str(), crate::nested::prefix(name)))).collect()
    }

    /// The repository of the pin a tree path is in, its commit and the path inside it.
    pub fn repo_of<'a>(&'a self, path: &'a str) -> (&'a str, &'a str, &'a str) {
        match crate::nested::split(path, self.nested.keys().map(String::as_str)) {
            Some((name, rest)) => (name, self.nested[name].as_str(), rest),
            None => ("makepad", self.makepad.as_str(), path),
        }
    }

    /// The bucket and CI ledgers' pair of the pin ([`crate::state::Pair`]: makepad, and the nested
    /// repository it pairs).
    pub fn pair(&self) -> crate::state::Pair {
        crate::state::Pair::new(&self.makepad, self.nested.get(crate::state::PAIRED).map_or("", String::as_str))
    }
}

fn hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// One side of a lease's `--rev`: the branch and the commit it named when the lease was ordered.
/// A node's word for a pinned commit its store does not hold (a push the master thought done).
pub const NO_COMMIT: &str = "this box's store has no commit";

/// A node's word for objects of a pinned commit's tree its store lacks, though it holds the
/// commit: `<NO_OBJECTS> <repo> <id>..: <why>`. Every bundle leaves out what the store's refs
/// reach, so only a fill of exactly these brings them ([`lacking_objects`]).
pub const NO_OBJECTS: &str = "this box's store lacks objects of";

/// The repository and the object ids of a [`NO_OBJECTS`] answer.
pub fn lacking_objects(e: &str) -> Option<(String, Vec<String>)> {
    let rest = &e[e.find(NO_OBJECTS)? + NO_OBJECTS.len()..];
    let mut words = rest.split(':').next()?.split_whitespace();
    let repo = words.next()?.to_string();
    let ids: Vec<String> = words.filter(|w| hex40(w)).map(str::to_string).collect();
    (!ids.is_empty()).then_some((repo, ids))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevPin {
    pub branch: String,
    pub sha: String,
}

/// Pins `--rev <branch>[@<sha>][,<name>=<branch>[@<sha>]]...` once, at order time, in the lane's
/// repo (`repo_dir`; nested repository `name`'s side in its `apps/<name>`): every branch name
/// becomes `branch@<full sha>`. The master then ships exactly those commits, so a branch that
/// another landing moves while this lease queues or ships can neither mismatch the bundle nor
/// pair a makepad commit with a later nested one.
pub fn pin_revs(repo_dir: &std::path::Path, spec: &str) -> Result<String, String> {
    let mut out = Vec::new();
    let mut named = std::collections::BTreeSet::new();
    for (i, part) in spec.split(',').enumerate() {
        let (name, part) = if i == 0 { (None, part) } else { let (name, side) = nested_side(spec, part)?; (Some(name), side) };
        if let Some(name) = name.filter(|n| !named.insert(*n)) {
            return Err(format!("--rev `{spec}`: {name} twice"));
        }
        // a nested side the lane lacks resolves in the user's checkout (a job's rev named Source
        // Library at its tip, and its re-pin in the lane found no commit, #7434, 11-19)
        let dir = name.map_or_else(|| repo_dir.to_path_buf(), |n| crate::nested::checkout(repo_dir, n).unwrap_or_else(|| repo_dir.join(crate::nested::dir(n))));
        let (branch, sha) = part.split_once('@').map_or((part, None), |(b, s)| (b, Some(s)));
        if branch.is_empty() || branch.starts_with('-') || branch.contains(char::is_whitespace) {
            return Err(format!("--rev `{spec}`: `{branch}` is not a branch name"));
        }
        let what = match sha {
            Some(s) if (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) => format!("{s}^{{commit}}"),
            Some(s) => return Err(format!("--rev `{spec}`: `{s}` is not a commit id")),
            None => format!("refs/heads/{branch}^{{commit}}"),
        };
        let side = |full: String| name.map_or_else(|| format!("{branch}@{full}"), |n| format!("{n}={branch}@{full}"));
        // a branch or a full id: read in-process; an abbreviated id, or one that read missed, asks
        // git (one of four `devhub test`s a lane started together was told `--rev: .. has no
        // commit` of the commit all four ran, 11-13: git's read lists the packs again as a repack
        // moves them)
        if let Some(full) = sha.is_none_or(|s| s.len() == 40).then(|| crate::gitread::rev(&dir, &what)).flatten() {
            out.push(side(full));
            continue;
        }
        let o = crate::git_exec::command()
            .arg("-C")
            .arg(&dir)
            .args(["rev-parse", "-q", "--verify", &what])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("git: {e}"))?;
        let full = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !o.status.success() || full.len() != 40 {
            return Err(format!("--rev: {} has no {}", dir.display(), sha.map_or(format!("branch {branch}"), |s| format!("commit {s}"))));
        }
        out.push(side(full));
    }
    Ok(out.join(","))
}

/// A nested side of a `--rev` (`<name>=<branch>[@<sha>]`): the repository's name and the side.
fn nested_side<'a>(spec: &str, part: &'a str) -> Result<(&'a str, &'a str), String> {
    match part.split_once('=') {
        Some((name, side)) if crate::nested::valid(name) => Ok((name, side)),
        Some((name, _)) => Err(format!("--rev `{spec}`: `{name}` is not a nested repository's name")),
        None => Err(format!("--rev `{spec}`: `{part}` names no nested repository: write `<name>=<branch>`, as in `work,commercial=main`")),
    }
}

/// The pinned sides of a `--rev` ([`pin_revs`]'s output): makepad's, and each nested repository's
/// by name.
pub fn parse_pinned(spec: &str) -> Result<(RevPin, Vec<(String, RevPin)>), String> {
    let one = |p: &str| {
        let (branch, sha) = p.split_once('@').ok_or_else(|| format!("rev `{p}` names no commit (branch@sha): the CLI pins it at order time"))?;
        if branch.is_empty() || sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err(format!("rev `{p}` is not branch@<40-hex sha>"));
        }
        Ok(RevPin { branch: branch.to_string(), sha: sha.to_string() })
    };
    let mut it = spec.split(',');
    let mk = one(it.next().unwrap_or(""))?;
    let mut nested: Vec<(String, RevPin)> = Vec::new();
    for part in it {
        let (name, side) = nested_side(spec, part)?;
        if nested.iter().any(|(n, _)| n == name) {
            return Err(format!("rev `{spec}`: {name} twice"));
        }
        nested.push((name.to_string(), one(side)?));
    }
    Ok((mk, nested))
}

/// A pinned `--rev` ([`pin_revs`]) as a lease's lines say it: each repository's branch and short
/// commit, nested ones by name (`rc-x@621f4e19c4,source-library=slmain@06739bed58`).
pub fn rev_said(spec: &str) -> String {
    let side = |p: &RevPin| format!("{}@{}", p.branch, &p.sha[..10]);
    match parse_pinned(spec) {
        Ok((mk, nested)) => nested.iter().fold(side(&mk), |k, (name, p)| format!("{k},{name}={}", side(p))),
        Err(_) => spec.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Timed work and background work run their JIT runs unattended: `--unattended` among a
    /// `makepad run`'s flags, bare or in its cargo form, past an `env` prefix, once; nothing else
    /// changes. A live session, a screen lease or an inspection is someone's, background or not.
    #[test]
    fn a_lease_nobody_attends_runs_its_jit_runs_unattended() {
        assert!(nobody_attends(Kind::Timed, Priority::Interactive, false, "lane"), "timed work runs alone");
        assert!(nobody_attends(Kind::Test, Priority::Background, false, "lane") && nobody_attends(Kind::Build, Priority::Background, false, "lane"));
        assert!(!nobody_attends(Kind::Test, Priority::Interactive, false, "lane"), "an agent waits on it");
        assert!(!nobody_attends(Kind::Test, Priority::Background, true, "lane"), "a live session");
        assert!(!nobody_attends(Kind::Screen, Priority::Background, false, "lane") && !nobody_attends(Kind::Inspect, Priority::Background, false, "lane"));
        // the land queue's work is nobody's at any priority: the hot bucket and the fast gates ask
        // interactive, and nobody watches the pipeline
        for (kind, lane) in [(Kind::Test, sched::TOP_LANE), (Kind::Gate, "landq-fast"), (Kind::Test, "landq-mac"), (Kind::Gate, sched::LANDING_LANE)] {
            assert!(nobody_attends(kind, Priority::Interactive, false, lane), "{lane}");
        }
        let argv = |a: &str| a.split(' ').map(String::from).collect::<Vec<_>>();
        let un = |a: &str| loaders::unattended_run(argv(a)).join(" ");
        assert_eq!(un("makepad run -p app -- --x"), "makepad run --unattended -p app -- --x");
        assert_eq!(un("env A=1 makepad run app"), "env A=1 makepad run --unattended app");
        assert_eq!(un("cargo run --profile host -q -p makepad-run --bin makepad -- run app"), "cargo run --profile host -q -p makepad-run --bin makepad -- run --unattended app");
        assert_eq!(un("makepad run --unattended app"), "makepad run --unattended app", "once");
        assert_eq!(un("makepad run app -- --unattended"), "makepad run --unattended app -- --unattended", "the app's own words are not Relax's");
        for same in ["makepad test makepad-x", "makepad check app", "sh -c walk.py", "cargo run -p other -- run"] {
            assert_eq!(un(same), same);
        }
    }

    /// A nested build's lease line said only "sources at the worktree's HEAD" (11-07: a lane's
    /// nested tree was right, and nothing said which it was).
    #[test]
    fn a_leases_line_names_each_repositorys_branch_and_commit() {
        let (a, b) = ("1".repeat(40), "2".repeat(40));
        assert_eq!(rev_said(&format!("rc-x@{a},source-library=slmain@{b}")), "rc-x@1111111111,source-library=slmain@2222222222");
        assert_eq!(rev_said(&format!("work@{a}")), "work@1111111111");
    }

    #[test]
    fn land_queue_bisect_script_is_not_lane_script() {
        for class in [
            "test bash land_gate.sh fast @landq-bisect",
            "test bash land_gate.sh testrun @landq-bisect",
            "test bash land_gate.sh testrun @landq-bisect +jit-build",
            "test bash land_gate.sh testrun 12 cores @landq-tests",
            "test bash land_gate.sh hot @landq-hot",
            "test bash mac_tests.sh @landq-mac",
            "test bash land_gate.sh fast @landgate +jit-build",
            "gate bash land_gate.sh fast",
        ] {
            assert!(!lane_script(class), "{class}: devhub's own script keeps its wall measure");
            assert!(script_class(class), "{class}: script wrapper gives no memory-end RAM peak");
        }
        assert!(lane_script("long bash sweep.sh @sweep"));
        assert!(script_class("long bash sweep.sh @sweep"));
        assert!(!script_class("test makepad test makepad-baz"));
        assert!(!script_class("build cargo check @landq-windows"));
    }

    #[test]
    fn a_runs_class_is_its_command_past_an_env_prefix() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let gate = |proven: &str| run_class("lane", Kind::Gate, &argv(&["env", proven, "-u", "X", "bash", "tools/run/fixture/land_gate.sh", "fast", "a1"]));
        assert_eq!(gate("GATE_PROVEN=check a"), "gate bash land_gate.sh fast");
        assert_eq!(gate("GATE_PROVEN=check a"), gate("GATE_PROVEN=check b;suite c"), "one class whatever is proven");
        assert_eq!(run_class("lane", Kind::Test, &argv(&["cargo", "run", "--profile"])), "test cargo run --profile @lane", "no JIT invocation: its words, in its lane");
        assert_ne!(run_class("a", Kind::Long, &argv(&["bash", "sweep.sh"])), run_class("b", Kind::Long, &argv(&["bash", "sweep.sh"])), "one script's name in two lanes is two commands");
        assert_eq!(class_command(&run_class("a", Kind::Long, &argv(&["bash", "sweep.sh"]))), "long bash sweep.sh");
        assert_eq!(run_class("a", Kind::Ci, &argv(&["bash", "ci.sh"])), run_class("b", Kind::Ci, &argv(&["bash", "ci.sh"])), "devhub's own scripts: one class");
        assert!(lane_script(&run_class("a", Kind::Long, &argv(&["bash", "sweep.sh"]))));
        assert!(!lane_script(&run_class("a", Kind::Ci, &argv(&["bash", "ci.sh"]))), "devhub's own script");
        assert!(!lane_script(&run_class("a", Kind::Long, &argv(&["cargo", "build"]))));
        // the JIT: what it runs, whichever way it is called; its app args are no part, a test
        // filter measures apart from its whole suite, whose measure it falls back to
        let cargo = |args: &[&str]| run_class("lane", Kind::Test, &argv(&[&["cargo", "run", "--profile", "host", "-q", "-p", "makepad-run", "--bin", "makepad", "--"][..], args].concat()));
        assert_eq!(cargo(&["test", "makepad-baz", "--lib", "--", "--exact", "a::b"]), "test makepad test makepad-baz --lib?--exact,a::b");
        assert_eq!(run_class("lane", Kind::Test, &argv(&["makepad", "test", "-p", "makepad-baz", "--bin", "baz", "--", "a b", "--nocapture", "--test-threads", "2"])), "test makepad test makepad-baz --bin baz?a_b", "its output and thread flags are no part");
        assert_eq!(base_class(&cargo(&["test", "makepad-baz", "--lib", "--", "--exact", "a::b"])), cargo(&["test", "makepad-baz", "--lib", "--", "--nocapture"]), "the suite's class");
        assert_eq!(cargo(&["test", "makepad-baz"]), "test makepad test makepad-baz");
        assert_eq!(cargo(&["test", "-p", "makepad-foo", "--test", "it", "--features", "gpu"]), "test makepad test makepad-foo --test it");
        assert_eq!(cargo(&["run", "--report-to", "/s/calculator.report", "makepad-app-calculator", "--no-default-features", "--features", "standalone", "--", "--remote"]), "test makepad run makepad-app-calculator", "an app's flags choose no work");
        // a run's app arguments choose its work: measured apart, the bare run's measure till then
        let variant = cargo(&["run", "--unattended", "fab-elec-mcu-cosim", "--example", "realtime", "--", "board-acc", "2.0", "100", "--out", "/t/x.wav"]);
        assert_eq!(variant, "test makepad run fab-elec-mcu-cosim --example realtime?board-acc,2.0,100,x.wav");
        assert_ne!(variant, cargo(&["run", "fab-elec-mcu-cosim", "--example", "realtime", "--", "board-acc", "0.05", "100", "--out", "/t/x.wav"]), "another window, another class");
        assert_eq!(base_class(&variant), cargo(&["run", "fab-elec-mcu-cosim", "--example", "realtime"]), "the bare run's class");
        assert_eq!(run_class("lane", Kind::Build, &argv(&["env", "FOO_MUTE=1", "makepad", "check", "makepad-bar"])), "build makepad check makepad-bar", "lanes share what names its package");
        assert_eq!(run_class("lane", Kind::Build, &argv(&["makepad", "--version"])), "build makepad --version");
        assert_ne!(cargo(&["test", "makepad-baz"]), cargo(&["run", "makepad-app-foo"]), "a CI shard and a session are measured apart");
        // the program a JIT run starts, which its process is named after (exec.rs launch_link)
        let program = |args: &[&str]| run_program(&argv(args));
        assert_eq!(program(&["run", "--report-to", "/s/r", "makepad-app-calculator", "--features", "standalone", "--", "--remote", "--bin", "x"]).as_deref(), Some("makepad-app-calculator"), "the package; app arguments are no part");
        assert_eq!(program(&["run", "apps/demo", "--bin", "demo-bin"]).as_deref(), Some("demo-bin"));
        assert_eq!(program(&["run", "apps/demo", "--bin=demo-bin"]).as_deref(), Some("demo-bin"));
        assert_eq!(program(&["run", "https://example.com/org/robrix"]).as_deref(), Some("robrix"), "a source's last part");
        assert_eq!(program(&["test", "makepad-baz"]), None, "a test's targets start from its own links");
        // a run cargo builds its JIT for is that job, whether its lease asked a class or not
        let built = format!("ci makepad --version{JIT_BUILD_RUN}");
        assert_eq!(lease_class("", &built), built);
        assert_eq!(lease_class("", "ci makepad --version"), "ci makepad --version");
        assert_eq!(lease_class("timed makepad run makepad-foo", &format!("timed makepad run makepad-foo{JIT_BUILD_RUN}")), format!("timed makepad run makepad-foo{JIT_BUILD_RUN}"));
        assert_eq!(lease_class(&built, &built), built, "said once");
        assert_eq!(lease_class("test cargo test", "test git rev-parse HEAD"), "test cargo test", "otherwise the asked class stays");
        // and the JIT past an env prefix runs on the overlay, never a native checkout's build
        let jit = argv(&["env", "RELAX_O3=1", "cargo", "run", "--profile", "host", "-q", "-p", "makepad-run", "--bin", "makepad", "--", "live", "a"]);
        assert_eq!(Src::for_run(Kind::Test, &jit, false, false), Src::Overlay);
        assert_eq!(Src::for_run(Kind::Test, &jit, true, false), Src::Tree);
        // a look runs on an overlay whatever its command: it holds no tree (11-22)
        let look = argv(&["sh", "-c", "systemctl --user list-units 'makepad-wm-app-*'"]);
        assert_eq!((Src::for_run(Kind::Test, &look, false, false), Src::for_run(Kind::Test, &look, false, true)), (Src::Tree, Src::Overlay));
    }

    #[test]
    fn caps_round_trip() {
        let empty = Caps::default();
        assert!(Caps::parse(&empty.to_json()).unwrap().features.is_empty());
        assert!(Caps::parse("{}").unwrap().features.is_empty());
        let c = Caps {
            exec_limits: Some(crate::os::ExecLimits { total: 2 * 1024 * 1024, per_string: Some(128 * 1024) }),
            node: "node-a".into(),
            arch: "x86_64".into(),
            os: "linux".into(),
            cpu: "CPU-B".into(),
            cpu_target: "x86-64-v3".into(),
            cores: 16,
            cpus_shared: 8,
            cpus_timed: 6,
            load1: 3.5,
            ram_gb: 60.0,
            ram_avail_gb: 40.0,
            ram_resident_gb: 4.5,
            disk_free_gb: 105.0,
            disk_total_gb: 1200.0,
            gpus: vec![("GPU-B".into(), 32.0)],
            gpu_busy: vec![(37.0, 4.5)],
            shared_gpu: "CHIP-A".into(),
            temps: vec![Temp { sensor: "k10temp:Tctl".into(), c: 87.125, limit: Some(90.0) }, Temp { sensor: "unknown:temp1".into(), c: 55.5, limit: None }],
            hot: vec![HotTemp { sensor: "k10temp:Tctl".into(), c: 87.125, limit: 90.0 }],
            cpu_pct: Some(12.5),
            cpu_wait: Some(3.25),
            busy_leases: vec![("L7".into(), 11.5), ("L9".into(), 0.25)],
            busy_outside: vec![("indexer --all".into(), 4_000_021, 2.25), ("dumper".into(), 4_000_020, 0.75)],
            outside_cores: 3.45,
            lease_builds: vec![("L7".into(), 9.5, "makepad_widgets".into())],
            wait_leases: vec![("L7".into(), 2.75)],
            capped_leases: vec![("L8".into(), 31.5, 18.0)],
            mac_gpu: Some((14.0, vec![("dumper".into(), 4_000_020, 14.0)])),
            display: Some("wm".into()),
            battery: None,
            role: Some(Role::Pool),
            spec: "CPU-B+GPU-B".into(),
            slots: vec![(Kind::Build, 2), (Kind::Test, 2)],
            disk_floor_gb: 25.0,
            disk_warn_gb: 50.0,
            timed: true,
            timed_spare: true,
            apply: "checkout".into(),
            desk_link: Some(crate::embed::DeskLinkState { on: true, port: 8790, note: "listens on 192.0.2.85:8790".into() }),
            dev_req: Some(true),
            tree: format!("{},commercial={}", "a".repeat(40), "c".repeat(40)).into(),
            native: vec!["lane-a".into()],
            native_trees: caps::NATIVE_TREES,
            deploy: format!("{},commercial={}", "b".repeat(40), "d".repeat(40)).into(),
            applying: true,
            hub_building: true,
            background_qos: true,
            audio_out: Some(false),
            prewarming: true,
            rustc: "1.97.1".into(),
            vm: vec!["linux-x64".into()],
            no_vm: "no guest kernel".into(),
            vm_cores: 4,
            vm_ram_gb: 5.25,
            vm_swap_gb: 8.0,
            vm_pool: Some(VmPool { venus_ready: false, gpu_reserve_gb: 8.5, ..VmPool::new(3, 7.0, true, true) }),
            vulkan: "venus".into(),
            rust_targets: vec!["aarch64-apple-darwin".into(), "x86_64-pc-windows-msvc".into()],
            hub_rev: "b".repeat(40).into(),
            hub_rss_mb: 3_840,
            hub_heap_mb: 410,
            sick: String::new(),
            clocksource: "hpet".into(),
            cef_dist: "/srv/cef/dist".into(),
            mem_pressure: 2,
            mem_stall: 12.5,
            mem_some: 20.5,
            trouble: "devhub on node-a could not run for 12 s (2 tries): exited (signal: 9 (SIGKILL))".into(),
            stalls: vec!["lease/exec.rs:1184 (makepad-remote-7) waits on lease start held by lease/exec.rs:1763 (makepad-remote-3) (for 12 s)".into()],
            wm_wire: "makepad-wm-0 answered \"makepad-wm mismatch 0123\"".into(),
            wm_dark: "its WM's window is 0x0: no output shows it".into(),
            wm_drain: "screen lease L9 of lane-s (its windows)".into(),
            stale: "makepad-wm#41 runs a build replaced 7d 2h ago; its WM restart waits since 7d 2h ago for: makepad-sandbox runs".into(),
            stale_since_ms: 1_700_000_000_000,
            features: FEATURES.iter().map(|&f| f.into()).collect(),
            jit_store: None,
            services: vec![("ai-hub".into(), 1_700_000_000_000)],
            services_stale: vec!["ai-hub".into()],
            input_idle_ms: Some(42_000),
            watched: true,
            hand_held: Some(HandHeld { app: "Fab".into(), pid: 41, how: "an XR headset".into() }),
        };
        assert_eq!(Caps::parse(&c.to_json()), Some(c.clone()));
        let old = Caps::parse(r#"{"node":"box-a"}"#).unwrap();
        assert!(old.vm.is_empty() && old.vulkan.is_empty());
        assert_eq!(old.vm_pool, None);
        assert!(Caps::parse(r#"{"vm_pool":{}}"#).is_none());
        let pool = c.vm_pool.unwrap();
        assert!(pool.ready(runner::VmGpu::Exclusive) && pool.ready(runner::VmGpu::None));
        assert!(!pool.ready(runner::VmGpu::Venus));
        assert_eq!([runner::VmGpu::None, runner::VmGpu::Venus, runner::VmGpu::Exclusive].map(|gpu| pool.reserve(gpu)), [7.0, 8.5, 8.5]);
        let one = Caps::parse(&c.to_json().replace(r#""gpu_reserve_gb":8.5,"#, "")).unwrap().vm_pool.unwrap();
        assert_eq!(one.reserve(runner::VmGpu::Venus), 7.0, "a node that names one reservation charges it to both");
        assert_eq!((old.vm_cores, old.vm_ram_gb), (0, 0.0));
        assert_eq!(old.vm_swap_gb, 0.0);
        assert!(old.rustc.is_empty() && old.rust_targets.is_empty());
        assert_eq!(Caps::parse(r#"{"vm_ram_gb":6}"#).unwrap().vm_swap_gb, 0.0);
        for bad in ["-1", "null", r#""NaN""#] {
            assert!(Caps::parse(&format!(r#"{{"vm_swap_gb":{bad}}}"#)).is_none());
        }
        let invalid = Caps { vm_swap_gb: f64::NAN, ..Default::default() }.to_json();
        assert!(makepad_strict_json::parse(invalid.as_bytes()).is_ok() && Caps::parse(&invalid).is_none());
        assert_eq!(old.outside_cores, 0.0);
        assert!(old.temps.is_empty() && old.hot.is_empty(), "an older hub reports no temperatures or alerts");
        let wire = c.to_json();
        let value = makepad_strict_json::parse(wire.as_bytes()).unwrap();
        let user = &value.get("mac_gpu").unwrap().get("on").unwrap().as_arr().unwrap()[0];
        assert_eq!(user.get("pct").and_then(num), Some(14.0), "GPU users carry percent of the GPU on the wire");
        assert!(user.get("cores").is_none(), "GPU use is not CPU cores");
        let none = Caps { desk_link: None, mac_gpu: None, input_idle_ms: None, watched: false, hand_held: None, ..c };
        assert_eq!(Caps::parse(&none.to_json()), Some(none.clone()));
        assert_eq!((none.cores_for(Kind::Build), none.cores_for(Kind::Test), none.cores_for(Kind::Timed)), (8, 8, 6), "each kind runs on the CPUs it is pinned to");
        let unpinned = Caps { cpus_shared: 0, cpus_timed: 0, ..none };
        assert_eq!((unpinned.cores_for(Kind::Build), unpinned.cores_for(Kind::Timed)), (16, 16), "an unpinned box's leases use all its cores");
    }
}
