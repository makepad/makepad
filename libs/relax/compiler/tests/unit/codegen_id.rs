use super::*;
use crate::codegen_id::{front_id, id, opt_epoch, target_tag};
use std::env::consts::ARCH;

#[test]
fn correctness_epoch_is_arch_scoped() {
    let x86 = |x, a| correctness_id("x86_64", x, a);
    let arm = |x, a| correctness_id("aarch64", x, a);
    assert_ne!(x86(2, 1), arm(2, 1));
    assert_ne!(x86(2, 1), x86(1, 1));
    assert_eq!(arm(2, 1), arm(1, 1));
    assert_ne!(arm(1, 2), arm(1, 1));
    assert_eq!(x86(1, 2), x86(1, 1));
    assert_eq!(correctness_id("other", 2, 1), correctness_id("other", 1, 2));
    assert_eq!(opt_epoch_for_arch("other"), (OPT_EPOCH_COMMON, 0));
}

#[test]
fn opt_epoch_does_not_invalidate_codegen_id() {
    // Reconstruct the key from the hard inputs alone. Reading the memoized
    // ID twice would miss an optimization epoch accidentally hashed at startup.
    let (correctness, opt) = match ARCH {
        "x86_64" => (CORRECTNESS_EPOCH_X86_64, OPT_EPOCH_X86_64),
        "aarch64" => (CORRECTNESS_EPOCH_AARCH64, OPT_EPOCH_AARCH64),
        _ => (0, 0),
    };
    assert_eq!(opt_epoch(), (OPT_EPOCH_COMMON, opt));
    let mut h = crate::sip::Sip128::new();
    h.str("relax-codegen-epoch-v1");
    for epoch in [STORE_FORMAT_VERSION, RUNTIME_ABI_EPOCH, CORRECTNESS_EPOCH_COMMON, correctness] {
        h.u32(epoch);
    }
    h.u8(cfg!(relax) as u8);
    h.str(&target_tag());
    h.str(env!("RELAX_STD_DIGEST"));
    for set in relax_native_macros::sets() {
        if set.name != relax_native_macros::BASE.name {
            h.str(set.name);
            h.u128(set.stamp);
        }
    }
    assert_eq!(id(), h.finish128());
}

#[test]
fn codegen_id_deterministic_and_nonzero() {
    assert_ne!(id(), 0);
    assert_eq!(id(), id());
    assert_ne!(front_id(), 0);
    assert_ne!(front_id(), id());
}

#[cfg(not(relax))]
#[test]
fn front_layout_version_includes_rustc_release_and_commit() {
    let version = env!("RELAX_RUSTC_VERSION");
    assert!(version.contains("release: ") && version.contains("commit-hash: "), "{version}");
}

#[test]
fn feature_epochs_invalidate_only_dependent_rows() {
    isolated_test!(feature_epochs_invalidate_only_dependent_rows);
    use IrFeature::*;
    let src = "#![no_std] pub fn scalar(x:u64)->u64 { x ^ 42 } pub fn wide(x:u128)->u128 { x ^ 42 }";
    let (mut u, ids) = crate::jit::tests::unit_of("feature_epochs", src, &["scalar", "wide"], false);
    let [scalar, wide] = crate::owner::call(crate::owner::Class::Program, || {
        // SAFETY: the program owner has exclusive use of this fresh unit.
        [ids[0], ids[1]].map(|id| unsafe { crate::jit::compile_fn_with_features(&mut *u, id) }.unwrap().3)
    });
    assert_eq!(scalar & Int128.bit(), 0);
    assert_ne!(wide & Int128.bit(), 0);
    assert_ne!(scalar & wide & CoreAbi.bit(), 0);
    assert_ne!(scalar & wide & IntArith.bit(), 0);
    for (arch, target) in [("x86_64", FEATURE_EPOCHS_X86_64), ("aarch64", FEATURE_EPOCHS_AARCH64)] {
        let rows = [scalar, wide].map(|mask| (mask, feature_epoch_digest(mask, arch)));
        let accepts = |common: &[u16; 64], local: &[u16; 64]| {
            rows.map(|(mask, digest)| digest_with_epochs(mask, common, local) == digest)
        };
        let mut local = target;
        local[Int128 as usize] += 1;
        assert_eq!(accepts(&FEATURE_EPOCHS_COMMON, &target), [true, true]);
        assert_eq!(accepts(&FEATURE_EPOCHS_COMMON, &local), [true, false]);
        let mut common = FEATURE_EPOCHS_COMMON;
        common[CoreAbi as usize] += 1;
        assert_eq!(accepts(&common, &target), [false, false]);
        assert_eq!(feature_epoch_digest(0, arch), feature_epoch_digest(CoreAbi.bit(), arch));
    }
}
