#![forbid(unsafe_code)]

use makepad_os_v3d_isa::{
    decode, encode,
    golden::{COLOR_FS, CS, TEXTURE_FS, VS},
    isa::*,
    sched::{schedule, schedule_with_z},
    validate::{validate, validate_with_z},
};

const NOP: u64 = CS[19];
const SWITCH: u64 = CS[16];

fn alu(a: Alu) -> u64 {
    encode(Instruction::Alu(a)).unwrap()
}

fn mov(dst: Dst, src: Src) -> u64 {
    alu(Alu::default().add(Add::Mov, dst, src, Src::None))
}

fn signal(sig: Sig, dst: Option<Dst>) -> u64 {
    alu(Alu::default().signal(sig, dst))
}

fn branch(bytes: i32) -> u64 {
    encode(Instruction::Branch(Branch::relative(bytes, BranchCond::Anya))).unwrap()
}

fn shader(body: &[u64]) -> Vec<u64> {
    [body, &CS[16..]].concat()
}

fn rejected(words: &[u64], expected: &str) {
    let error = validate(words, 4).unwrap_err();
    assert!(error.contains(expected), "{error} (expected {expected})");
}

#[test]
fn golden_programs_obey_the_abi() {
    for words in [&CS[..], &VS, &COLOR_FS, &TEXTURE_FS] {
        validate(words, 4).unwrap();
        assert_eq!(schedule(words, 4).unwrap(), words);
    }
}

#[test]
fn termination_slots_check_physical_sources_and_destinations() {
    for r in [2, 3] {
        for slot in 1..=3 {
            for op in [mov(Dst::Rf(4), Src::Rf(r)), mov(Dst::Rf(r), Src::Rf(5)),
                signal(Sig::Ldunifrf, Some(Dst::Rf(r)))]
            {
                let mut words = shader(&[]);
                words[slot] = op;
                rejected(&words, "rf2 or rf3");
            }
        }
        validate(&[SWITCH, mov(Dst::Rf(4), Src::Imm(r)), NOP, NOP], 4).unwrap();
    }
    rejected(&[SWITCH, NOP, NOP], "thrend");
    rejected(&[SWITCH], "truncated");
    rejected(&[SWITCH, NOP, NOP, NOP, NOP], "thrend");
    rejected(&[SWITCH, CS[0], NOP, NOP], "restricted");
    rejected(&[SWITCH, CS[8], NOP, NOP], "restricted");
}

#[test]
fn thread_budget_is_checked_for_both_pipes_and_signals() {
    for op in [mov(Dst::Rf(63), Src::Rf(1)), mov(Dst::Rf(4), Src::Rf(32)),
        alu(Alu::default().mul(Mul::Mov, Dst::Rf(4), Src::Rf(32), Src::None)),
        signal(Sig::Ldunifrf, Some(Dst::Rf(32)))]
    {
        let words = shader(&[op]);
        rejected(&words, "four-thread");
        validate(&words, 2).unwrap();
        assert!(validate(&words, 3).is_err());
    }
}

#[test]
fn all_write_ports_participate_in_conflicts() {
    let add = Alu::default().add(Add::Mov, Dst::Rf(5), Src::Rf(4), Src::None);
    for op in [
        add.mul(Mul::Mov, Dst::Rf(5), Src::Rf(6), Src::None),
        add.signal(Sig::Ldunifrf, Some(Dst::Rf(5))),
        add.mul(Mul::Mov, Dst::Rf(0), Src::Rf(6), Src::None).signal(Sig::Ldunif, None),
    ] {
        rejected(&shader(&[alu(op)]), "multiple writes");
    }
}

#[test]
fn implicit_writes_respect_rf0_and_varying_alignment() {
    let def = mov(Dst::Rf(0), Src::Rf(4));
    let use_zero = mov(Dst::Rf(5), Src::Rf(0));
    let load = signal(Sig::Ldunif, None);
    rejected(&shader(&[use_zero]), "rf0 read before definition");
    rejected(&shader(&[def, load, NOP, use_zero]), "clobbers");
    validate(&shader(&[def, use_zero, load, NOP, use_zero]), 4).unwrap();
    rejected(&[&[def][..], &COLOR_FS].concat(), "clobbers");
    rejected(&shader(&[def, branch(8), NOP, NOP, NOP, use_zero, load]), "clobbers");
    rejected(&shader(&[branch(8), NOP, NOP, NOP, def, use_zero]), "rf0 read before definition");
    rejected(&shader(&[COLOR_FS[0], load]), "aligned fadd");
    rejected(&shader(&[COLOR_FS[0], NOP, COLOR_FS[1]]), "aligned fadd");
    rejected(&shader(&[COLOR_FS[0], COLOR_FS[2]]), "aligned fadd");
    let add = Alu::default().add(Add::Fadd, Dst::Rf(5), Src::Rf(0), Src::Rf(5));
    rejected(&shader(&[COLOR_FS[0], alu(add.flags(Cond::IFA))]), "aligned fadd");
    rejected(&shader(&[COLOR_FS[0], alu(add.signal(Sig::Ldunif, None))]), "uniform load");
}

#[test]
fn unifa_requires_local_setup_and_three_intervening_words() {
    let setup = mov(Dst::Magic(Magic::Unifa), Src::Rf(5));
    for load in [signal(Sig::Ldunifa, None), signal(Sig::Ldunifarf, Some(Dst::Rf(4)))] {
        rejected(&shader(&[setup, NOP, NOP, load]), "three intervening");
        rejected(&shader(&[load]), "without local");
        rejected(&shader(&[setup, SWITCH, NOP, NOP, load]), "crosses thrsw");
        rejected(&shader(&[setup, branch(0), NOP, NOP, NOP, load]), "crosses control flow");
        let corrected = schedule(&shader(&[setup, load]), 4).unwrap();
        assert_eq!(corrected, shader(&[setup, NOP, NOP, NOP, load]));
    }
}

#[test]
fn no_nested_control_flow_or_sync_in_switch_slots() {
    for m in [Magic::Sync, Magic::Syncu, Magic::Syncb] {
        let tsy = mov(Dst::Magic(m), Src::Rf(4));
        rejected(&shader(&[SWITCH, NOP, tsy]), "TSY");
    }
    rejected(&shader(&[SWITCH, SWITCH, NOP, NOP]), "delay slot");
    rejected(&shader(&[SWITCH, branch(0), NOP, NOP, NOP]), "delay slot");
    rejected(&[branch(0), NOP, NOP], "missing branch delay");
    rejected(&shader(&[branch(0), NOP, NOP]), "delay slot");
    rejected(&shader(&[branch(0), NOP, branch(0), NOP, NOP, NOP]), "delay slot");
    rejected(&shader(&[branch(-8), NOP, NOP, NOP]), "branch into delay");
    rejected(&shader(&[branch(32), NOP, NOP, NOP]), "outside shader");
}

#[test]
fn tmu_drains_only_after_configuration_trigger_and_yield() {
    let [config, t, s, get] = [TEXTURE_FS[3], TEXTURE_FS[4], TEXTURE_FS[5], TEXTURE_FS[9]];
    rejected(&shader(&[t, config, s]), "without prior");
    rejected(&shader(&[config, s, t]), "expected tmut");
    rejected(&shader(&[config, t, config, s]), "unfinished TMU");
    rejected(&shader(&[config, t, s, get]), "completed thrsw");
    rejected(&shader(&[config, t, s, SWITCH, NOP, get]), "delay slot");
    rejected(&shader(&[config, t, s, SWITCH, NOP, NOP]), "unfinished TMU");
    rejected(&shader(&[&TEXTURE_FS[3..13], &[get]].concat()), "more than four");
    let direct = mov(Dst::Magic(Magic::Tmuc), Src::Rf(5));
    validate(&shader(&[direct, direct, t, s, SWITCH, NOP, NOP, get]), 4).unwrap();
}

#[test]
fn stores_and_depth_writes_need_completion() {
    rejected(&shader(&[CS[8]]), "missing vpmwt");
    rejected(&shader(&[CS[8], CS[0]]), "missing vpmwt");
    let tlbu = COLOR_FS[9];
    let words = shader(&[tlbu, tlbu]);
    assert!(validate_with_z(&words, 4, &[0]).unwrap_err().contains("TLB Z"));
    let fixed = schedule_with_z(&words, 4, &[0]).unwrap();
    assert_eq!(fixed, shader(&[tlbu, NOP, NOP, NOP, tlbu]));
    validate_with_z(&fixed, 4, &[0]).unwrap();
    assert!(validate_with_z(&fixed, 4, &[1]).is_err());
}

#[test]
fn scheduler_interlocks_reads_and_overwrites_and_relocates_loops() {
    let recip = alu(Alu::default().add(Add::Recip, Dst::Rf(4), Src::Rf(5), Src::None));
    for op in [mov(Dst::Rf(6), Src::Rf(4)), mov(Dst::Rf(4), Src::Rf(6))] {
        let words = shader(&[recip, op, branch(-48), NOP, NOP, NOP]);
        rejected(&words, "too soon");
        let result = schedule(&words, 4).unwrap();
        assert_eq!(result, shader(&[recip, NOP, NOP, NOP, op, branch(-72), NOP, NOP, NOP]));
        rejected(&shader(&[signal(Sig::Ldunifrf, Some(Dst::Rf(4))), op]), "too soon");
    }
}

#[test]
fn coissue_preserves_labels_dependencies_and_branch_slots() {
    let add = mov(Dst::Rf(5), Src::Rf(4));
    let mul = alu(Alu::default().mul(Mul::Fmul, Dst::Rf(8), Src::Rf(6), Src::Rf(7)));
    let paired = schedule(&shader(&[branch(16), NOP, NOP, NOP, add, mul]), 4).unwrap();
    assert_eq!(paired[0], branch(8));
    let Instruction::Alu(a) = decode(paired[4]).unwrap() else { panic!() };
    assert_eq!((a.add.op, a.mul.op), (Add::Mov, Mul::Fmul));
    for words in [
        shader(&[branch(8), NOP, NOP, NOP, add, mul]),
        shader(&[branch(0), add, mul, NOP]),
        shader(&[mul, mov(Dst::Rf(5), Src::Rf(8))]),
        shader(&[mul, mov(Dst::Rf(6), Src::Rf(4))]),
        shader(&[mov(Dst::Rf(6), Src::Rf(4)), mul]),
        shader(&[mov(Dst::Rf(8), Src::Rf(4)), mul]),
    ] {
        assert_eq!(schedule(&words, 4).unwrap(), words);
    }
}
