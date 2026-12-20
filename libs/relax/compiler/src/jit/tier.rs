pub const UNKNOWN: u8 = 0;
/// baseline code (no inlining of program fns; built before the first present)
pub const BASELINE: u8 = 1;
pub const O1: u8 = 2;
pub const O2: u8 = 3;
pub const O3: u8 = 4;
/// a live patch's forwarder: a jump to a newer version of the slot's fn (install_forward)
pub const FORWARD: u8 = 5;
/// makepad inspect's instrumented build: O1 code generation of the slot's RIR with probe calls
pub const INSTRUMENTED: u8 = 6;
/// a compile error's stub (the call panics)
pub const STUB: u8 = 7;
/// makepad inspect's instrumented build at O3: the probes are in the fn's RIR before the O3
/// pipeline (the same tier as the O3 code it replaced)
pub const INSTRUMENTED_O3: u8 = 8;
/// PGO's counted build (counted_build): O1 code generation of the slot's RIR with a counter per
/// block, or the O3 pipeline's for a slot whose code was O3 already (never back to O1). It runs
/// until the slot's O3 build, or for good while the slot is parked
pub const COUNTED: u8 = 9;
pub const NAMES: [&str; 10] = ["?", "baseline", "O1", "O2", "O3", "forwarder", "instrumented", "error-stub", "O3-instrumented", "counted"];
