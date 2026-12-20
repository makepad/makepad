//! Modular contracts on promoted MIR. Proofs are local to a body, including its
//! closure bodies. Only successful checks can enter the body verdict store.
#![forbid(unsafe_code)]
pub use relax_front::contracts::*;
use crate::body_facts::{FactCodec, FactDecodec, read_u32};
use crate::diag::{Diagnostic, Suggestion};
use crate::item_hints::{fn_contracts, has_contracts};
use crate::program::{DefId, Program};

mod prove;
pub(crate) use prove::prove;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BodyContractSummary {
    /// Closure index (zero for the owner), MIR block, stable callee and predicate digest.
    pub verified_calls: Vec<(u32, u32, DefId, [u8; 32])>,
    pub discharged_asserts: Vec<(u32, u32)>,
    pub diagnostics: Vec<Diagnostic>,
    unavailable: Option<u32>,
}

pub(crate) fn needs_proof(prog: &Program, body: &crate::typeck::Body) -> bool {
    has_contracts(prog) && std::iter::once(body.def).chain(body.dependencies.iter().copied())
        .chain(body.methods.values().map(|m| m.def))
        .any(|d| !fn_contracts(prog, d).is_empty()
            || prog.trait_item_def_id.get(&d).is_some_and(|&decl| !fn_contracts(prog, decl).is_empty()))
}

impl BodyContractSummary {
    pub fn verified(&self) -> bool { self.diagnostics.is_empty() && self.unavailable.is_none() }

    pub(crate) fn unavailable(&mut self, index: u32) { self.unavailable = Some(index); }

    pub fn finish(&mut self, prog: &Program, d: DefId) {
        if let Some(index) = self.unavailable {
            let def = prog.def(d);
            self.error(prog, d, prog.files[def.file as usize].ast.item(def.item).lo,
                "E9005", format!("cannot verify contracts without MIR for body {index}"));
        }
    }

    fn error(&mut self, prog: &Program, d: DefId, pos: u32, code: &str, message: String) {
        let f = prog.def(d).file as usize;
        let (line, col) = prog.files[f].error_line_col(pos);
        let mut diag = Diagnostic::new("contracts", prog.file_paths[f].to_string(), line as u32, col as u32, format!("{code}: {message}"));
        diag.item = Some(prog.def_path(d));
        let help = match code {
            "E9003" => "guard the call or establish the required bounds in the caller",
            "E9004" => "check every return path against the declared postcondition",
            _ => "use integer parameters, booleans or slice lengths in a supported comparison",
        };
        diag.suggestion = Some(Suggestion { message: help.into(), replacement: None });
        self.diagnostics.push(diag);
    }

    pub(crate) fn encode(&self, c: &mut dyn FactCodec, out: &mut Vec<u8>) -> Option<()> {
        if !self.verified() { return None; }
        out.extend_from_slice(&u32::try_from(self.verified_calls.len()).ok()?.to_le_bytes());
        for &(idx, bb, d, digest) in &self.verified_calls {
            for word in [idx, bb, c.def(d)?] { out.extend_from_slice(&word.to_le_bytes()); }
            out.extend_from_slice(&digest);
        }
        out.extend_from_slice(&u32::try_from(self.discharged_asserts.len()).ok()?.to_le_bytes());
        for &(idx, bb) in &self.discharged_asserts {
            out.extend_from_slice(&idx.to_le_bytes());
            out.extend_from_slice(&bb.to_le_bytes());
        }
        Some(())
    }

    pub(crate) fn decode(bytes: &mut &[u8], d: &mut dyn FactDecodec) -> Option<Self> {
        let mut s = Self::default();
        for _ in 0..read_u32(bytes)? {
            let site = (read_u32(bytes)?, read_u32(bytes)?, d.def(read_u32(bytes)?)?, bytes.get(..32)?.try_into().ok()?);
            *bytes = &bytes[32..];
            s.verified_calls.push(site);
        }
        for _ in 0..read_u32(bytes)? {
            s.discharged_asserts.push((read_u32(bytes)?, read_u32(bytes)?));
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bounds_proof_distinguishes_named_and_inline_constants() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            const VERSION: usize = 1;
            #[repr(C)] struct Header { count: u32, data: [u8; 4] }
            pub fn read(bytes: &[u8; 8]) -> (u8, u8) {
                let offset = std::mem::offset_of!(Header, data);
                (bytes[VERSION], bytes[offset])
            }
        "#, 2021, "proof");
        let owner = crate::borrowck::body::owners(&prog)
            .find(|o| prog.def(o.owner).krate == user && prog.name(o.owner) == "read").unwrap();
        let body = tcx.typeck_unstored(&prog, owner.owner);
        assert!(body.errors.is_empty(), "{:?}", body.errors);
        assert_eq!(body.inline_const_types.len(), 1);
        let (_, proof) = crate::effects::summarize_with_contracts(&prog, &tcx, &body);
        let (errors, _) = tcx.dcx.drain_reported();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(proof.discharged_asserts.len(), 1, "only VERSION is known during analysis");
    }

    #[test]
    fn contracts_on_mir() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            #[relax::requires(i < xs.len())]
            #[relax::no_panic]
            pub fn get(xs: &[u8], i: usize) -> u8 { xs[i] }
            #[relax::no_panic]
            pub fn guarded(xs: &[u8], i: usize) -> u8 { if i < xs.len() { get(xs, i) } else { 0 } }
            #[relax::requires(a + b < xs.len())]
            #[relax::no_panic]
            pub fn combined(xs: &[u8], a: usize, b: usize) -> u8 { xs[a + b] }
            #[relax::requires(a + b <= 1024)]
            #[relax::ensures(ret == a + b)]
            pub fn add(a: usize, b: usize) -> usize { a + b }
            pub struct Ring { len: usize }
            impl Ring {
                #[relax::requires(self.len > 0)]
                #[relax::no_panic]
                pub fn last(&self) -> usize { self.len - 1 }
            }
            pub fn last(len: usize) -> usize { if len > 0 { Ring { len }.last() } else { 0 } }
            pub trait Bound {
                #[relax::no_panic]
                #[relax::requires(n > 0)]
                #[relax::ensures(ret < n)]
                fn clamp(&self, n: usize) -> usize;
            }
            impl Bound for Ring {
                #[relax::no_panic]
                fn clamp(&self, limit: usize) -> usize { limit - 1 }
            }
            #[relax::no_panic]
            pub fn dynamic(x: &dyn Bound, a: &[u8; 8]) -> u8 { a[x.clamp(8)] }
            pub struct Broken;
            impl Bound for Broken {
                fn clamp(&self, n: usize) -> usize { n }
            }
            #[relax::requires(ready => i < xs.len())]
            #[relax::no_panic]
            pub fn selected(xs: &[u8], i: usize, ready: bool) -> u8 { if ready { xs[i] } else { 0 } }
            #[relax::no_panic]
            pub fn found(xs: &[u8], i: usize) -> u8 { if let Some(_) = xs.get(i) { xs[i] } else { 0 } }
            #[relax::ensures(Some(end) => end == a + b)]
            pub fn checked(a: usize, b: usize) -> Option<usize> { a.checked_add(b) }
            #[relax::ensures(ret <= a)]
            pub fn remaining(a: usize, b: usize) -> usize { a.saturating_sub(b) }
            pub fn unguarded(xs: &[u8], i: usize) -> u8 { get(xs, i) }
            #[relax::ensures(|r| r < 8)]
            pub fn mask(i: usize) -> usize { i & 7 }
            #[relax::no_panic]
            pub fn masked(xs: &[u8; 8], i: usize) -> u8 { xs[mask(i)] }
            #[relax::no_panic]
            pub fn masked_local(xs: &[u8; 8], i: usize) -> u8 { xs[i & 7] }
            #[relax::ensures(ret < 8)]
            pub fn bad_return(i: usize) -> usize { if i == 7 { 8 } else { 1 } }
            #[relax::requires(missing > 1)]
            pub fn invalid(_x: usize) {}
            #[relax::no_panic]
            pub fn div(x: u32) -> u32 { if x != 0 { 1 / x } else { 0 } }
            #[relax::no_panic]
            pub fn zero(x: u32) -> u32 { 1 / x }
            #[relax::no_panic]
            pub fn looped(xs: &[u8]) { let mut i = 0; while i < xs.len() { let _x = xs[i]; i += 1; } }
            #[relax::no_panic]
            pub fn stale(xs: &[u8], mut i: usize) -> u8 { if i < xs.len() { i = xs.len(); xs[i] } else { 0 } }
            #[relax::no_panic]
            pub fn aliased(xs: &[u8], mut i: usize) -> u8 {
                if i < xs.len() { let at = &mut i; *at = xs.len(); xs[i] } else { 0 }
            }
            #[relax::ensures(ret <= xs.len())]
            pub fn prefix_len(xs: &[u8], n: usize) -> usize {
                match xs.split_at_checked(n) { Some((left, _)) => left.len(), None => 0 }
            }
            #[relax::no_panic]
            pub fn counted(xs: &[u8]) { for i in 0..xs.len() { let _x = xs[i]; } }
            #[relax::no_panic]
            pub fn paired(xs: &[u8]) { for i in 0..xs.len() / 2 { let _x = xs[i * 2 + 1]; } }
            #[relax::no_panic]
            #[relax::requires(rows * cols <= xs.len())]
            pub fn rect(xs: &[u8], rows: usize, cols: usize) {
                for i in 0..rows { for j in 0..cols { let _x = xs[i * cols + j]; } }
            }
            #[relax::no_panic]
            pub fn some(xs: &[u8]) -> u8 { if let Some(i) = first(xs.len()) { xs[i] } else { 0 } }
            #[relax::requires(i < N)]
            #[relax::no_panic]
            pub fn array<const N: usize>(xs: &[u8; N], i: usize) -> u8 { xs[i] }
            pub fn array_caller(xs: &[u8; 8]) -> u8 { array(xs, 7) }
            #[relax::ensures(Ok(r) => r.start <= r.end && r.end <= n)]
            pub fn region(n: usize) -> Result<core::ops::Range<usize>, ()> { Ok(0..n) }
            #[relax::requires(i < 4)]
            #[relax::ensures(ret <= 4)]
            #[relax::no_panic]
            pub fn inc(i: u32) -> u32 { i + 1 }
            #[relax::ensures(Some(i) => i < n)]
            pub fn first(n: usize) -> Option<usize> { if n > 0 { Some(0) } else { None } }
        "#, 2021, "proof");
        let mut crates = vec![false; prog.crates.len()];
        crates[user as usize] = true;
        let mut summaries = crate::fxhash::HashMap::default();
        let mut errors = Vec::new();
        for owner in crate::borrowck::body::owners(&prog).filter(|o| prog.def(o.owner).krate == user) {
            let body = tcx.typeck_unstored(&prog, owner.owner);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            let (effects, mut summary) = crate::effects::summarize_with_contracts(&prog, &tcx, &body);
            summary.finish(&prog, owner.owner);
            summaries.insert(owner.owner, std::sync::Arc::new(effects));
            for d in summary.diagnostics {
                assert!(d.suggestion.is_some() && d.item.is_some());
                errors.push((prog.name(owner.owner), d.code));
            }
        }
        errors.sort();
        assert_eq!(errors, [("bad_return", "E9004".into()), ("clamp", "E9004".into()), ("invalid", "E9005".into()), ("unguarded", "E9003".into())]);
        let violations = crate::effects::verify_structured(&prog, &tcx, &crates, summaries);
        let mut names: Vec<_> = violations.iter().map(|v| v.fn_name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["aliased", "stale", "zero"], "{violations:#?}");
    }
}
