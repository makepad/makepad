//! Runs the stock system's walking policy without the robot: is the file whole, is it for this duck, how
//! long does a step take, and is the answer made of numbers. Nothing here knows of a servo.
#![forbid(unsafe_code)]

use super::emmc_log;
use core::fmt;
use duck_ctl::{check_policy, controller::observation, policy::Scratch, MlpPolicy, PolicyError, JOINTS};

/// In slot B, where `current` is a link to the release in use.
pub const PATH: &str = "/opt/robot/policies/current/velstand.onnx";
/// For the file, which has 793,705 bytes in the known release.
pub const ROOM: usize = 850 << 10;
/// Steps that are timed, after a first one that finds the caches cold.
const STEPS: u64 = 5;
/// The file is only read with this much of a boot trial left. Interrupts are off for up to 2 s meanwhile,
/// and with them the trial's end.
pub const TRIAL_LEFT_NS: u64 = 4_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    NoMemory,
    /// Less than [`TRIAL_LEFT_NS`] of the trial is left: nothing was read.
    TrialEnds,
    File(emmc_log::Fault),
    /// The file is broken, or not for this robot.
    Policy(PolicyError),
    Step(PolicyError),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Report {
    pub bytes: usize,
    pub read_us: u64,
    /// For the file's structure, every weight and what it says about its robot.
    pub parse_us: u64,
    /// The first step, then the fastest and the mean of those after it.
    pub first_us: u64,
    pub least_us: u64,
    pub mean_us: u64,
    pub action: [f32; JOINTS],
}

/// What the policy sees of a duck that stands upright and still in its standing pose, from which joint
/// angles count, and that nobody steers.
fn standing_still() -> [f32; observation::SIZE] {
    let mut seen = [0.0; observation::SIZE];
    seen[observation::GRAVITY + 2] = -1.0;
    seen
}

pub fn run(file: &[u8], read_us: u64, scratch: &mut Scratch, now_us: impl Fn() -> u64) -> Result<Report, Fault> {
    let start = now_us();
    let net = MlpPolicy::from_onnx(file).map_err(Fault::Policy)?;
    check_policy(&net).map_err(Fault::Policy)?;
    let parse_us = now_us().saturating_sub(start);
    let (seen, mut action) = (standing_still(), [0.0; JOINTS]);
    let mut step = || {
        let start = now_us();
        net.eval(&seen, &mut action, scratch).map_err(Fault::Step)?;
        Ok(now_us().saturating_sub(start))
    };
    let first_us = step()?;
    let (mut least_us, mut sum_us) = (u64::MAX, 0);
    for _ in 0..STEPS {
        let took_us = step()?;
        (least_us, sum_us) = (least_us.min(took_us), sum_us + took_us);
    }
    Ok(Report { bytes: file.len(), read_us, parse_us, first_us, least_us, mean_us: sum_us / STEPS, action })
}

/// The line for the log.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Checked(pub Result<Report, Fault>);

impl fmt::Display for Checked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = match &self.0 {
            Ok(r) => r,
            Err(e) => return write!(f, "velstand.onnx check=failed: {e:?}"),
        };
        write!(f, "velstand.onnx bytes={} check=ok read_us={} parse_us={} eval_us={} eval_mean_us={} eval_first_us={} finite={} act0={:.4?}", r.bytes, r.read_us, r.parse_us,
            r.least_us, r.mean_us, r.first_us, r.action.iter().all(|v| v.is_finite()), &r.action[..4])
    }
}
