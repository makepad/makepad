//! Per-app cold/warm timing metadata. The boot document owns the weighted target
//! and easing; this module only reports measured work and previous phase durations.
use relax_compiler::cache::PoolBackendMode;
use relax_compiler::run_state::{Phase, State};
use std::{
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Clone)]
pub struct History {
    pub path: PathBuf,
    cold: [f64; 6],
    warm: [f64; 6],
    /// the cold and the warm budgets are a measured run's, not the defaults
    measured: [bool; 2],
}

/// How far each measured run moves a measured budget towards its own durations.
const BLEND: f64 = 0.5;

impl History {
    /// The app's timings (`key`: its name's hash). A pool boot keeps its own, beside the
    /// window's remembered geometry: it never reads the legacy cache, and its phases take
    /// other times than a legacy boot's.
    pub fn of_app(key: u64) -> Self {
        let pool = PoolBackendMode::selected() == PoolBackendMode::PoolV2;
        let path = if pool {
            relax_compiler::dirs::relax_dir().join("windows").join(format!("{key:016x}.pool.timings"))
        } else {
            relax_compiler::dirs::cache_dir().join("boot").join(format!("{key:016x}.timings"))
        };
        Self::load(path, pool)
    }

    fn load(path: PathBuf, pool: bool) -> Self {
        let mut history = Self {
            path,
            // Initial budgets in seconds. Most cold installs happen after main starts; a warm
            // pool boot links, with the frontend skipped, and then draws.
            cold: [1.0, 2.0, 1.0, 2.0, 1.0, 10.0],
            warm: if pool { [0.05, 0.1, 0.05, 0.05, 0.8, 0.3] } else { [0.4, 0.2, 0.1, 0.3, 0.2, 1.0] },
            measured: [false; 2],
        };
        if let Ok(text) = std::fs::read_to_string(&history.path) {
            let mut lines = text.lines();
            if lines.next() == Some("relax-boot-timings 1") {
                for (dst, measured) in [&mut history.cold, &mut history.warm].into_iter().zip(&mut history.measured) {
                    if let Some(values) = lines.next().and_then(|line| {
                        let v: Vec<f64> = line
                            .split_whitespace()
                            .map(str::parse)
                            .collect::<Result<_, _>>()
                            .ok()?;
                        let v: [f64; 6] = v.try_into().ok()?;
                        (v.iter().all(|v| v.is_finite() && *v >= 0.0)
                            && v.iter().sum::<f64>() > 0.0)
                            .then_some(v)
                    }) {
                        *dst = values;
                        *measured = true;
                    }
                }
            }
        }
        history
    }

    /// A finished run's phase durations: they replace a default budget and move a measured
    /// one halfway (a single slow or quick run does not swing the next bar).
    fn record(&mut self, warm: bool, measured: [f64; 6]) {
        let budget = if warm { &mut self.warm } else { &mut self.cold };
        if std::mem::replace(&mut self.measured[warm as usize], true) {
            for (b, m) in budget.iter_mut().zip(measured) {
                *b += (m - *b) * BLEND;
            }
        } else {
            *budget = measured;
        }
    }

    /// An unmeasured budget saves as an empty line: the next load keeps its default unmeasured.
    fn contents(&self) -> String {
        let line = |budget: &[f64; 6], measured: bool| {
            if measured { budget.map(|v| v.to_string()).join(" ") } else { String::new() }
        };
        format!("relax-boot-timings 1\n{}\n{}\n", line(&self.cold, self.measured[0]), line(&self.warm, self.measured[1]))
    }
}

pub fn save(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pending = path.with_extension("pending");
    std::fs::write(&pending, contents)?;
    std::fs::rename(pending, path)
}

pub struct Progress {
    pub history: History,
    began: Instant,
    entered: Instant,
    phase: Phase,
    measured: [f64; 6],
    complete: [bool; 6],
    /// an O3 precompile ran in this boot: its phases are not a start's, and no budget learns them
    precompiled: bool,
}

impl Progress {
    pub fn new(history: History) -> Self {
        let now = Instant::now();
        Self {
            history,
            began: now,
            entered: now,
            phase: Phase::Resolve,
            measured: [0.0; 6],
            complete: [false; 6],
            precompiled: false,
        }
    }
    /// What a progress report counts: only an O3 precompile counts bodies, in its
    /// codegen and its publication (all there is to see of one that reuses every body).
    pub fn counts(&mut self, phase: Phase, total: Option<u64>) {
        self.precompiled |= matches!(phase, Phase::Codegen | Phase::Link) && total.is_some();
    }
    pub fn reset(&mut self) {
        *self = Self::new(self.history.clone());
    }
    pub fn phase(&mut self, phase: Phase) {
        if self.phase != phase {
            let now = Instant::now();
            self.measured[self.phase as usize] += now.duration_since(self.entered).as_secs_f64();
            self.complete[self.phase as usize] = true;
            // A linked launch skips the frontend. The handoff to main is the first
            // point at which all preceding work is known to be complete.
            if phase == Phase::FirstFrame {
                self.complete.fill(true);
            }
            self.complete[phase as usize] = false;
            self.entered = now;
            self.phase = phase;
        }
    }
    pub fn tick(&mut self, state: &mut State) {
        state.elapsed = self.began.elapsed().as_secs_f64();
        state.checked_bodies = relax_compiler::type_queries::BODIES_CHECKED.load(std::sync::atomic::Ordering::Relaxed);
        if matches!(self.phase, Phase::Codegen | Phase::FirstFrame) {
            // The terminal's current_item also takes the crate loader's lock.
            let live = relax_compiler::postframe::live_snapshot();
            state.current.clear();
            if let Ok(name) = std::str::from_utf8(&live.label[..live.label_len as usize]) {
                state.current.push_str(name);
            }
        }
        let weights = if state.warm {
            self.history.warm
        } else {
            self.history.cold
        };
        state.total_weight = weights.iter().sum();
        state.phase_weights = weights;
        let i = self.phase as usize;
        state.phase_weight = if self.complete[i] { 0.0 } else { weights[i].max(f64::EPSILON) };
        state.phase_elapsed = self.measured[i];
        if !self.complete[i] {
            state.phase_elapsed += self.entered.elapsed().as_secs_f64();
        }
        state.completed_weight = weights
            .iter()
            .zip(self.complete)
            .filter_map(|(weight, done)| done.then_some(*weight))
            .sum();
    }
    /// The app is on screen: this run's durations go into the history (this process's retries
    /// read it), and the file to save it to.
    pub fn finish(&mut self, warm: bool) -> (PathBuf, String) {
        self.complete.fill(true);
        self.measured[self.phase as usize] += self.entered.elapsed().as_secs_f64();
        if !self.precompiled {
            self.history.record(warm, self.measured);
        }
        (self.history.path.clone(), self.history.contents())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisiting_a_phase_never_counts_it_twice_and_main_closes_skipped_work() {
        let history = History { path: PathBuf::new(), cold: [2.0; 6], warm: [1.0; 6], measured: [false; 2] };
        let mut p = Progress::new(history);
        let mut state = State::default();
        p.phase(Phase::Parse);
        p.phase(Phase::Resolve);
        p.tick(&mut state);
        assert_eq!((state.completed_weight, state.phase_weight, state.total_weight), (2.0, 2.0, 12.0));
        p.phase(Phase::Link);
        p.tick(&mut state);
        assert_eq!(state.completed_weight, 4.0);
        p.reset();
        state.warm = true;
        p.phase(Phase::FirstFrame);
        p.tick(&mut state);
        assert_eq!((state.completed_weight, state.phase_weight, state.total_weight), (5.0, 1.0, 6.0));
        let _ = p.finish(true);
        p.tick(&mut state);
        assert_eq!(state.completed_weight, state.total_weight);
        assert_eq!(state.phase_weight, 0.0);
    }

    /// A start that precompiled its O3 cache links warm afterwards: the minute it compiled is no
    /// warm start's codegen, and the next start's bar never waits for it.
    #[test]
    fn a_precompile_teaches_no_budget() {
        let mut p = Progress::new(History { path: PathBuf::new(), cold: [2.0; 6], warm: [1.0; 6], measured: [false; 2] });
        for counted in [Phase::Codegen, Phase::Link] {
            p.phase(counted);
            p.counts(counted, Some(900));
            let _ = p.finish(true);
            assert_eq!((p.history.warm, p.history.measured), ([1.0; 6], [false; 2]), "{counted:?}");
            p.reset();
        }
        // a start's own phases count no bodies, and its load counts crates
        for (phase, total) in [(Phase::Parse, Some(40)), (Phase::Link, None), (Phase::Codegen, None)] {
            p.phase(phase);
            p.counts(phase, total);
        }
        let _ = p.finish(true);
        assert_eq!(p.history.measured, [false, true]);
    }

    #[test]
    fn a_measured_run_replaces_the_defaults_and_later_ones_blend_in() {
        let dir = std::env::temp_dir().join(format!("relax-boot-timings-{}", std::process::id()));
        let path = dir.join("app.pool.timings");
        let mut history = History::load(path.clone(), true);
        // a linked pool boot is mostly its link and first frame, not the skipped frontend
        assert!(history.warm[Phase::Link as usize] > history.warm[Phase::Parse as usize] * 4.0);
        assert!(history.warm[Phase::FirstFrame as usize] < history.warm.iter().sum::<f64>() * 0.5);
        history.record(true, [0.0, 0.0, 0.0, 0.0, 0.6, 0.2]);
        assert_eq!(history.warm, [0.0, 0.0, 0.0, 0.0, 0.6, 0.2]);
        save(&path, &history.contents()).unwrap();
        let mut loaded = History::load(path.clone(), true);
        assert_eq!((loaded.warm, loaded.measured), (history.warm, [false, true]));
        assert_eq!(loaded.cold, History::load(PathBuf::new(), true).cold);
        loaded.record(true, [0.0, 0.0, 0.0, 0.0, 1.0, 0.4]);
        assert!(loaded.warm.iter().zip([0.0, 0.0, 0.0, 0.0, 0.8, 0.3]).all(|(a, b)| (a - b).abs() < 1e-9));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
