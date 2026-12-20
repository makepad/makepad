//! The JIT's trace hooks when the compiler has no export pipeline.
use crate::jit::Unit;
use relax_backend::{passes::RoRead, rir::{Func, Sym}};
use relax_codegen::opt::InlineLimits;

pub fn enabled() -> bool { false }
pub fn new_unit() -> usize { 0 }
pub fn entry(_: usize, _: u32) {}
pub fn root(_: u32, _: &str) {}
pub fn export(_: u32, _: &str) {}
pub fn capture(_: usize, _: u32, _: &Func) {}
pub fn note_samples(_: &Unit, _: impl Iterator<Item = (u32, u64)>) {}
pub fn reset_statics() {}

pub enum O3Policy { Off, Hot, All }
pub fn o3_policy() -> O3Policy { O3Policy::Off }
pub fn o3_crate(_: &Unit, _: u32) -> bool { false }
pub fn sampled_hot(_: u32) -> bool { false }
pub fn defer_o3(_: u32) -> bool { false }
pub fn note_o3_body(_: u32) {}
pub fn o3_lto() -> bool { false }
pub fn o3_cold_tiny() -> bool { false }
pub fn full_o1() -> bool { false }
pub fn o1_folds() -> bool { false }
pub fn size_first_on() -> bool { false }
pub fn stash_size_first(_: u32, _: Func) {}
pub fn take_size_first(_: u32, _: bool) -> Option<Func> { None }
pub fn prepare_shipping(_: &Unit, _: &mut Func) {}
pub fn ro_read(_: usize, _: Sym, _: u32) -> RoRead { RoRead::No }
pub fn shipping_fn_addresses(_: &Unit, _: &mut Func) -> bool { false }

pub const EXPORT_O1_INLINE: [usize; 4] = [0; 4];

// RELAX_O1_INLINE applies to the native JIT independently of export.
pub fn o1_inline_limits(lim: InlineLimits, var: &'static str, _: Option<[usize; 4]>) -> InlineLimits {
    static LIMITS: std::sync::OnceLock<Option<[usize; 4]>> = std::sync::OnceLock::new();
    let limits = LIMITS.get_or_init(|| {
        let v = std::env::var(var).ok()?;
        v.split(',').filter_map(|x| x.trim().parse().ok()).collect::<Vec<_>>().try_into().ok()
    });
    match *limits {
        Some([hint_insts, leaf_insts, leaf_blocks, chain_insts]) =>
            InlineLimits { hint_insts, leaf_insts, leaf_blocks, chain_insts, ..lim },
        None => lim,
    }
}
