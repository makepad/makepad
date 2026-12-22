//! Modular contracts on promoted MIR. Proofs are local to a body, including its
//! closure bodies. Only successful checks can enter the body verdict store.
#![forbid(unsafe_code)]
pub use relax_front::contracts::*;
use crate::body_facts::{FactCodec, FactDecodec, read_u32};
use crate::diag::{Diagnostic, Suggestion};
use crate::item_hints::{fn_contracts, has_contracts};
use crate::program::{DefId, Program};

mod audit;
mod digest;
mod prove;
mod shrink;
mod std_specs;
mod unique;
pub use audit::{audit_contracts, ContractAudit, Verdict};
pub use digest::contract_digest;
pub(crate) use prove::prove;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BodyContractSummary {
    /// Closure index (zero for the owner), MIR block, stable callee and the hash of its
    /// contracts' text, for O3 in this process.
    pub verified_calls: Vec<(u32, u32, DefId, [u8; 32])>,
    /// The `contract_digest` each of `verified_calls` was proved against.
    pub call_digests: Vec<[u8; 32]>,
    /// Closure index and MIR block of an assertion, or a call into std, shown unable to panic.
    pub discharged_asserts: Vec<(u32, u32)>,
    /// Closure index and MIR header block of a loop shown to end because a slice gets shorter.
    pub bounded_loops: Vec<(u32, u32)>,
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
        for (&(idx, bb, d, text), digest) in self.verified_calls.iter().zip(&self.call_digests) {
            for word in [idx, bb, c.def(d)?] { out.extend_from_slice(&word.to_le_bytes()); }
            out.extend_from_slice(&text);
            out.extend_from_slice(digest);
        }
        for sites in [&self.discharged_asserts, &self.bounded_loops] {
            out.extend_from_slice(&u32::try_from(sites.len()).ok()?.to_le_bytes());
            for &(idx, bb) in sites {
                out.extend_from_slice(&idx.to_le_bytes());
                out.extend_from_slice(&bb.to_le_bytes());
            }
        }
        Some(())
    }

    pub(crate) fn decode(bytes: &mut &[u8], d: &mut dyn FactDecodec) -> Option<Self> {
        let mut s = Self::default();
        for _ in 0..read_u32(bytes)? {
            let site = (read_u32(bytes)?, read_u32(bytes)?, d.def(read_u32(bytes)?)?, bytes.get(..32)?.try_into().ok()?);
            *bytes = &bytes[32..];
            s.verified_calls.push(site);
            s.call_digests.push(bytes.get(..32)?.try_into().ok()?);
            *bytes = &bytes[32..];
        }
        for sites in [&mut s.discharged_asserts, &mut s.bounded_loops] {
            for _ in 0..read_u32(bytes)? { sites.push((read_u32(bytes)?, read_u32(bytes)?)); }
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

    /// Facts std's functions return, and the writes and branches that must not leak them.
    #[test]
    fn std_facts_on_mir() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            use std::{collections::VecDeque, ops::Range};
            pub struct Reader<'a> { bytes: &'a [u8], at: usize }
            pub enum Fault { End, Other(u8) }
            impl<'a> Reader<'a> {
                #[relax::no_panic] #[relax::no_alloc]
                #[relax::ensures(Ok(s) => s.len() == n)]
                pub fn take(&mut self, n: usize) -> Result<&'a [u8], Fault> {
                    let at = self.at;
                    let end = at.checked_add(n).ok_or(Fault::End)?;
                    let part = self.bytes.get(at..end).ok_or(Fault::End)?;
                    self.at = end;
                    Ok(part)
                }
                #[relax::no_panic] #[relax::no_alloc]
                pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Fault> { Ok(self.take(N)?.try_into().unwrap()) }
                #[relax::no_panic]
                pub fn byte(&mut self) -> Result<u8, Fault> { Ok(self.take(1)?[0]) }
                #[relax::no_panic]
                pub fn bad_byte(&mut self) -> Result<u8, Fault> { Ok(self.take(1)?[1]) }
            }
            #[relax::no_panic]
            #[relax::ensures(Ok(r) => r.start <= r.end && r.end <= max && r.end - r.start == len)]
            pub fn span(at: u64, len: u64, max: usize) -> Result<Range<usize>, Fault> {
                match at.checked_add(len) {
                    Some(end) if end <= max as u64 => Ok(at as usize..end as usize),
                    _ => Err(Fault::Other(1)),
                }
            }
            #[relax::ensures(Ok(r) => r.end < max)]
            pub fn bad_span(at: usize, max: usize) -> Result<Range<usize>, Fault> {
                if at <= max { Ok(0..at) } else { Err(Fault::End) }
            }
            #[relax::no_panic]
            pub fn load<const N: usize>(bytes: &[u8], at: u64) -> Result<[u8; N], Fault> {
                let range = span(at, N as u64, bytes.len())?;
                Ok(bytes[range].try_into().unwrap())
            }
            #[relax::no_panic]
            pub fn store<const N: usize>(bytes: &mut [u8], at: u64, value: [u8; N]) -> Result<(), Fault> {
                let range = span(at, N as u64, bytes.len())?;
                bytes[range].copy_from_slice(&value);
                Ok(())
            }
            #[relax::no_panic]
            pub fn load_byte(bytes: &[u8], at: u64) -> Result<u8, Fault> {
                let at = span(at, 1, bytes.len())?.start;
                Ok(bytes[at])
            }
            #[relax::no_panic] #[relax::no_alloc]
            #[relax::requires(offset + out.len() <= ring.len())]
            pub fn copy_ring(ring: &VecDeque<u8>, offset: usize, out: &mut [u8]) {
                let (a, b) = ring.as_slices();
                if offset >= a.len() {
                    let start = offset - a.len();
                    return out.copy_from_slice(&b[start..start + out.len()]);
                }
                let first = &a[offset..];
                if out.len() <= first.len() { return out.copy_from_slice(&first[..out.len()]); }
                let (head, tail) = out.split_at_mut(first.len());
                head.copy_from_slice(first);
                tail.copy_from_slice(&b[..tail.len()]);
            }
            pub fn ring_caller(ring: &VecDeque<u8>, out: &mut [u8; 4]) { if ring.len() >= 4 { copy_ring(ring, 0, out) } }
            pub fn short_ring(ring: &VecDeque<u8>, out: &mut [u8; 4]) { if ring.len() >= 3 { copy_ring(ring, 0, out) } }
            #[relax::no_panic]
            pub fn words(data: &[u8]) -> u32 {
                let mut sum = 0u32;
                let words = data.chunks_exact(4);
                for c in words { sum ^= u32::from_be_bytes(c.try_into().unwrap()); }
                let (pairs, _) = data.as_chunks::<2>();
                for p in pairs { sum ^= u32::from(p[1]); }
                sum
            }
            #[relax::no_panic]
            pub fn bad_words(data: &[u8]) -> u8 { let mut x = 0; for c in data.chunks_exact(4) { x ^= c[4]; } x }
            #[relax::no_panic]
            pub fn header(t: &[u8]) -> Option<&[u8]> {
                let rest = t.get(1..)?;
                let (head, body) = rest.split_at_checked(4)?;
                let n = usize::from(head[0]).max(4);
                if n - 4 > body.len() { return None; }
                Some(&body[n - 4..])
            }
            #[relax::no_panic]
            pub fn bad_cut(t: &[u8], n: usize) -> &[u8] { &t[n..] }
            pub struct Pair { a: usize, b: usize }
            #[relax::no_panic]
            pub fn field_write(xs: &[u8], mut p: Pair) -> u8 {
                if p.a >= xs.len() { return 0; }
                p.b = xs.len();
                xs[p.a]
            }
            #[relax::no_panic]
            pub fn bad_field_write(xs: &[u8], p: Pair) -> u8 {
                if p.a >= xs.len() { return 0; }
                let mut q = p;
                q.a = xs.len();
                xs[q.a]
            }
            #[relax::no_panic]
            pub fn bad_variant(xs: &[u8], r: Result<usize, usize>) -> u8 {
                match r { Ok(i) if i < xs.len() => 0, Ok(_) => 1, Err(i) => xs[i] }
            }
            pub struct Blocks { list: [u32; 4], count: usize }
            #[relax::no_panic]
            pub fn push(mut r: Blocks, n: u32) -> Blocks {
                if r.count >= r.list.len() { return r; }
                r.list[r.count] = n;
                r
            }
            #[relax::no_panic]
            pub fn push_all(xs: &[u8]) -> Blocks {
                let mut r = Blocks { list: [0; 4], count: 0 };
                for c in xs.chunks_exact(8) {
                    if r.count >= r.list.len() { break; }
                    r.list[r.count] = u32::from_be_bytes(c[..4].try_into().unwrap());
                    r.count += 1;
                }
                r
            }
            #[relax::no_panic]
            pub fn bad_unwrap(xs: &[u8]) -> u8 { *xs.first().unwrap() }
            #[relax::no_panic]
            pub fn unwrapped(xs: &[u8]) -> u8 { if xs.is_empty() { 0 } else { *xs.first().unwrap() } }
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
            errors.extend(summary.diagnostics.into_iter().map(|d| (prog.name(owner.owner), d.code, d.notes)));
        }
        errors.sort();
        let found: Vec<_> = errors.iter().map(|(name, code, _)| (*name, code.as_str())).collect();
        assert_eq!(found, [("bad_span", "E9004"), ("short_ring", "E9003")], "{errors:#?}");
        let violations = crate::effects::verify_structured(&prog, &tcx, &crates, summaries);
        let mut names: Vec<_> = violations.iter().map(|v| v.fn_name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["bad_byte", "bad_cut", "bad_field_write", "bad_unwrap", "bad_variant", "bad_words"], "{violations:#?}");
    }

    /// An interpreter's shape: a loop around a wide match, each arm with temporaries, calls and
    /// checks of its own. The proof holds the facts of live values only, so its states grow with
    /// the arms, not with the arms times all that was ever computed.
    #[test]
    fn a_wide_match_keeps_its_states_small() {
        let held = |arms: usize| {
            let arms: String = (0..arms).map(|i| format!(
                "{i} => {{ let a = xs.get(at + 1).copied().unwrap_or(0) as usize; let b = a + {i}; let c = b * 2; \
                 let (p, q) = (b, c); if p < xs.len() && q > p {{ sum ^= xs[p]; at += 1; }} else {{ at = xs.iter().position(|&x| x == 7).unwrap(); }} }}\n")).collect();
            let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(&format!("
                pub fn run(xs: &[u8], mut at: usize) -> u8 {{
                    let mut sum = 0;
                    while at < xs.len() {{ match xs[at] {{ {arms} _ => return sum }} }}
                    sum
                }}"), 2021, "proof");
            let run = crate::borrowck::body::owners(&prog).find(|o| prog.def(o.owner).krate == user).unwrap().owner;
            let body = tcx.typeck_unstored(&prog, run);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            super::prove::WORK.set((0, 0));
            let (_, proof) = crate::effects::summarize_with_contracts(&prog, &tcx, &body);
            (super::prove::WORK.get(), proof.discharged_asserts.len())
        };
        let ((few_steps, few), _) = held(8);
        let ((steps, facts), proven) = held(64);
        assert!(proven > 64, "each arm's guarded read is proven: {proven}");
        assert!(steps < 10 * few_steps && facts < 10 * few, "8 times the arms: {few_steps} -> {steps} blocks, {few} -> {facts} facts");
    }

    /// Check `source`: each function's summary, the errors' codes and notes, and the functions
    /// that break an effect.
    fn proved(source: &str) -> (super::Program, crate::tcx::Tcx, Vec<bool>, Vec<(String, super::BodyContractSummary)>, Vec<String>) {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(source, 2021, "proof");
        let mut crates = vec![false; prog.crates.len()];
        crates[user as usize] = true;
        let mut effects = crate::fxhash::HashMap::default();
        let mut summaries = Vec::new();
        for owner in crate::borrowck::body::owners(&prog).filter(|o| prog.def(o.owner).krate == user) {
            let body = tcx.typeck_unstored(&prog, owner.owner);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            let (effect, mut summary) = crate::effects::summarize_with_contracts(&prog, &tcx, &body);
            summary.finish(&prog, owner.owner);
            effects.insert(owner.owner, std::sync::Arc::new(effect));
            summaries.push((prog.name(owner.owner).to_string(), summary));
        }
        let mut broken: Vec<_> = crate::effects::verify_structured(&prog, &tcx, &crates, effects).into_iter().map(|v| v.fn_name).collect();
        broken.sort();
        broken.dedup();
        (prog, tcx, crates, summaries, broken)
    }

    fn errors(summaries: &[(String, super::BodyContractSummary)]) -> Vec<(&str, &str)> {
        let mut out: Vec<_> = summaries.iter().flat_map(|(n, s)| s.diagnostics.iter().map(move |d| (n.as_str(), d.code.as_str()))).collect();
        out.sort();
        out.dedup();
        out
    }

    #[test]
    fn passed_checks_are_facts_but_overflow_checks_are_not() {
        let (_, _, _, summaries, broken) = proved(r#"
            #[relax::requires(i < xs.len())]
            #[relax::no_panic]
            pub fn get(xs: &[u8], i: usize) -> u8 { xs[i] }
            pub fn after_index(xs: &[u8], i: usize) -> u8 { let a = xs[i]; a ^ get(xs, i) }
            pub fn after_other(xs: &[u8], ys: &[u8], i: usize) -> u8 { let a = ys[i]; a ^ get(xs, i) }
            pub fn after_change(xs: &[u8], mut i: usize) -> u8 { let a = xs[i]; i += 1; a ^ get(xs, i) }
            #[relax::requires(n > 0)]
            pub fn split(n: u32) -> u32 { n }
            pub fn after_division(n: u32) -> u32 { let a = 8 / n; a + split(n) }
            #[relax::requires(n < 255)]
            pub fn next(n: u8) -> u8 { n }
            pub fn after_overflow(n: u8) -> u8 { let a = n + 1; a ^ next(n) }
            pub fn near(xs: &[u8], i: usize) -> u8 { if i <= xs.len() { get(xs, i) } else { 0 } }
        "#);
        assert_eq!(errors(&summaries), [("after_change", "E9003"), ("after_other", "E9003"), ("after_overflow", "E9003"), ("near", "E9003")]);
        assert!(broken.is_empty(), "{broken:?}");
        let note = |name: &str| summaries.iter().find(|s| s.0 == name).unwrap().1.diagnostics[0].notes[0].clone();
        assert_eq!(note("near"), "need `i < xs.len()`; known `i <= xs.len()`");
        assert_eq!(note("after_other"), "need `i < xs.len()`; nothing known relates `i` and `xs.len()`");
    }

    #[test]
    fn fields_behind_a_unique_borrow() {
        let (_, _, _, summaries, broken) = proved(r#"
            pub struct Ring { buf: [u8; 8], len: usize, items: Vec<u8> }
            impl Ring {
                #[relax::requires(self.len < 8)]
                #[relax::ensures(self.len <= 8)]
                #[relax::no_panic]
                pub fn push(&mut self, x: u8) { self.buf[self.len] = x; self.len += 1; }
                #[relax::ensures(self.len == 0)]
                #[relax::no_panic]
                pub fn clear(&mut self) { self.len = 0; }
                #[relax::ensures(self.len == 0)]
                pub fn bad_clear(&mut self) { self.len = 0; self.len += 1; }
                pub fn guarded(&mut self, x: u8) { if self.len < 8 { self.push(x); } }
                pub fn cleared(&mut self, x: u8) { self.clear(); self.push(x); }
                pub fn bad_twice(&mut self, x: u8) { if self.len < 8 { self.push(x); self.push(x); } }
                pub fn unknown(&mut self) { self.len = 9; }
                pub fn bad_after_call(&mut self, x: u8) { if self.len < 8 { self.unknown(); self.push(x); } }
                pub fn bad_reborrow(&mut self, x: u8) { self.clear(); let r = &mut self.len; *r = 9; self.push(x); }
                pub fn bad_struct_reborrow(&mut self, x: u8) { self.clear(); let r = &mut *self; r.len = 9; self.push(x); }
                pub fn bad_replaced(&mut self, x: Ring, y: u8) { self.clear(); *self = x; self.push(y); }
                pub fn bad_raw(&mut self, x: u8) { let p = self as *mut Ring; self.len = 0; unsafe { (*p).len = 9; } self.push(x); }
                pub fn bad_closure(&mut self, x: u8) { self.clear(); let mut f = || self.len = 9; f(); self.push(x); }
                pub fn other_field(&mut self, x: u8) { self.clear(); self.items.push(x); self.push(x); }
                #[relax::ensures(self.len == 1)]
                pub fn bad_lent(&mut self) -> &mut usize { self.len = 1; &mut self.len }
            }
            #[relax::requires(r.len < 8)]
            pub fn free(r: &mut Ring) -> usize { r.len }
            pub fn swapped(a: &mut Ring, b: &mut Ring) -> usize { if a.len < 8 { free(b) } else { 0 } }
            pub fn lent_across_a_branch(r: &mut Ring, now: bool) { if r.len < 8 { r.push(if now { 1 } else { 2 }); } }
            #[derive(Clone, Copy)] pub struct Span { at: usize, end: usize }
            #[relax::no_panic]
            pub fn bad_copy(xs: &[u8], s: &mut Span) -> u8 {
                let old = *s;
                if s.at >= xs.len() { return 0; }
                s.at = xs.len();
                if old.at < s.at { return xs[old.at]; }
                xs[s.at]
            }
        "#);
        assert_eq!(errors(&summaries), [
            ("bad_after_call", "E9003"), ("bad_clear", "E9004"), ("bad_closure", "E9003"), ("bad_lent", "E9004"), ("bad_raw", "E9003"),
            ("bad_reborrow", "E9003"), ("bad_replaced", "E9003"), ("bad_struct_reborrow", "E9003"), ("bad_twice", "E9003"), ("swapped", "E9003"),
        ], "{summaries:#?}");
        assert_eq!(broken, ["bad_copy"]);
    }

    /// A postcondition about the struct says nothing while the result can still write it.
    #[test]
    fn a_live_result_hides_the_struct() {
        let (_, _, _, summaries, _) = proved(r#"
            pub struct Count { n: usize }
            #[relax::ensures(c.n == 1)]
            pub fn lend<'a>(c: &'a mut Count, spare: &'a mut usize) -> &'a mut usize { c.n = 1; spare }
            #[relax::ensures(c.n == 1)]
            pub fn set(c: &mut Count) { c.n = 1; }
            #[relax::requires(c.n == 1)]
            pub fn one(c: &mut Count) { c.n = 1; }
            pub fn good(c: &mut Count) { set(c); one(c); }
            pub fn hidden(c: &mut Count, x: &mut usize) { *lend(c, x) = 2; one(c); }
        "#);
        assert_eq!(errors(&summaries), [("hidden", "E9003")]);
    }

    #[test]
    fn vec_lengths() {
        let (_, _, _, summaries, broken) = proved(r#"
            #[relax::requires(i < v.len())]
            #[relax::no_panic]
            pub fn at(v: &Vec<u8>, i: usize) -> u8 { v[i] }
            #[relax::requires(i < xs.len())]
            #[relax::no_panic]
            pub fn get(xs: &[u8], i: usize) -> u8 { xs[i] }
            pub struct Store { items: Vec<u8>, at: usize }
            impl Store {
                #[relax::no_panic]
                pub fn read(&self) -> u8 { if self.at < self.items.len() { at(&self.items, self.at) ^ get(&self.items, self.at) } else { 0 } }
                #[relax::no_panic]
                pub fn write(&mut self, x: u8) { if self.at < self.items.len() { self.items[self.at] = x; self.items[self.at] = x; } }
                #[relax::no_panic]
                pub fn part(&mut self) -> &[u8] { if self.at <= self.items.len() { &self.items[self.at..] } else { &[] } }
                pub fn bad_cut(&mut self) -> u8 { if self.at < self.items.len() { self.items.clear(); at(&self.items, self.at) } else { 0 } }
                #[relax::no_panic]
                pub fn bad_end(&self) -> u8 { self.items[self.items.len()] }
            }
            pub fn passed(v: &mut Vec<u8>, i: usize) -> u8 { v[i] = 1; at(v, i) }
        "#);
        assert_eq!(errors(&summaries), [("bad_cut", "E9003")], "{summaries:#?}");
        assert_eq!(broken, ["bad_end"]);
    }

    #[test]
    fn loops_that_shorten_a_slice() {
        let (_, _, _, summaries, _) = proved(r#"
            #[relax::requires(n > 0)]
            pub fn marker(n: usize) {}
            pub fn options(mut bytes: &[u8]) -> usize {
                let mut seen = 0;
                while let Some(&kind) = bytes.first() {
                    if kind == 0 { break; }
                    if kind == 1 { bytes = &bytes[1..]; continue; }
                    let Some(&len) = bytes.get(1) else { break };
                    if len < 2 || len as usize > bytes.len() { break; }
                    let (opt, rest) = bytes.split_at(len as usize);
                    for x in opt { seen ^= *x as usize; }
                    bytes = rest;
                }
                seen
            }
            pub fn halves(mut xs: &[u8]) { while xs.len() > 1 { xs = &xs[xs.len() / 2..]; } }
            pub fn bad_same(mut bytes: &[u8]) { while !bytes.is_empty() { bytes = &bytes[0..]; } }
            pub fn bad_skip(mut bytes: &[u8]) { while let Some(&k) = bytes.first() { if k == 1 { continue; } bytes = &bytes[1..]; } }
            pub fn bad_zero(mut bytes: &[u8]) {
                while let Some(&len) = bytes.first() {
                    if len as usize > bytes.len() { break; }
                    let (_, rest) = bytes.split_at(len as usize);
                    bytes = rest;
                }
            }
            pub fn bad_reset(all: &[u8]) { let mut xs = all; while !xs.is_empty() { xs = &xs[1..]; if xs.is_empty() { xs = all; } } }
            pub fn bad_outer(all: &[u8]) { loop { let mut xs = all; while !xs.is_empty() { xs = &xs[1..]; } } }
            pub fn bad_swap(mut a: &[u8], mut b: &[u8]) { while a.len() > 1 { let t = &a[1..]; a = b; b = t; } }
        "#);
        let loops = |name: &str| summaries.iter().find(|s| s.0 == name).unwrap().1.bounded_loops.len();
        // `halves` keeps at least half, and drops at least one
        assert_eq!(["options", "halves", "bad_same", "bad_skip", "bad_zero", "bad_reset", "bad_swap"].map(loops), [1, 1, 0, 0, 0, 0, 0]);
        assert_eq!(loops("bad_outer"), 1, "the inner loop ends, the outer one does not");
    }

    #[test]
    fn digests_name_the_meaning() {
        let (prog, tcx, _, summaries, _) = proved(r#"
            const MAX: usize = 8;
            mod other { const MAX: usize = 9; #[relax::requires(i < MAX)] pub fn larger(i: usize) {} }
            #[relax::requires(i < MAX)] pub fn named(i: usize) {}
            #[relax::requires(i < 8)] pub fn literal(i: usize) {}
            #[relax::requires(at < 4 + 4)] pub fn renamed(at: usize) {}
            #[relax::requires(i < 8)] pub fn typed(i: u32) {}
            #[relax::requires(i < n)] pub fn pair(i: usize, n: usize) {}
            #[relax::requires(a < b)] pub fn pair_renamed(a: usize, b: usize) {}
            #[relax::requires(n > i)] pub fn pair_turned(i: usize, n: usize) {}
            #[relax::requires(i < n)] pub fn pair_swapped(n: usize, i: usize) {}
            #[relax::requires(i < n && n < 8)] pub fn both(i: usize, n: usize) {}
            #[relax::requires(n < 8)] #[relax::requires(i < n)] pub fn split(i: usize, n: usize) {}
            pub struct A { x: usize, y: usize }
            pub struct B { y: usize, x: usize }
            #[relax::requires(a.x < 8)] pub fn field(a: &A) {}
            #[relax::requires(a.y < 8)] pub fn field_other(a: &A) {}
            #[relax::requires(a.x < 8)] pub fn field_moved(a: &B) {}
            #[relax::ensures(ret < 8)] pub fn result(i: usize) -> usize { i & 7 }
            #[relax::ensures(|r| r < 8)] pub fn result_named(i: usize) -> usize { i & 7 }
            #[relax::requires(i < N)] pub fn generic<const N: usize>(i: usize) {}
            #[relax::requires(i < M)] pub fn generic_renamed<const M: usize>(i: usize) {}
            pub fn caller() { named(3); }
        "#);
        assert_eq!(errors(&summaries), []);
        let env = crate::tcx::TypingEnv::fully_monomorphized(&prog);
        let digest = |name: &str| {
            let d = (0..prog.defs.len() as u32).map(crate::program::DefId).find(|&d| prog.name(d) == name && !super::fn_contracts(&prog, d).is_empty()).unwrap();
            super::contract_digest(&prog, &tcx, env, d, &super::fn_contracts(&prog, d)).unwrap()
        };
        for (a, b) in [("named", "literal"), ("named", "renamed"), ("pair", "pair_renamed"), ("pair", "pair_turned"), ("both", "split"),
            ("result", "result_named"), ("generic", "generic_renamed")] { assert_eq!(digest(a), digest(b), "{a} {b}"); }
        for (a, b) in [("named", "larger"), ("literal", "typed"), ("pair", "pair_swapped"), ("pair", "both"), ("field", "field_other"),
            ("field", "field_moved"), ("literal", "result"), ("named", "generic")] { assert_ne!(digest(a), digest(b), "{a} {b}"); }
        let caller = &summaries.iter().find(|s| s.0 == "caller").unwrap().1;
        assert_eq!(caller.call_digests, [digest("named")]);
    }

    #[test]
    fn audit_reports_proof_and_o3_rule() {
        let (prog, tcx, crates, summaries, _) = proved(r#"
            pub struct Mixer { frames: usize }
            impl Mixer {
                #[relax::requires(first_frame <= samples.len() / 2)]
                pub fn push_stereo_from(&self, samples: &[f32], first_frame: usize) -> usize { samples[first_frame * 2..].len() / 2 }
            }
            #[relax::requires(i < xs.len())] pub fn get(xs: &[u8], i: usize) -> u8 { xs[i] }
            #[relax::ensures(ret < 8)] pub fn bad(i: usize) -> usize { i }
            #[relax::requires(i < N)] pub fn generic<const N: usize>(i: usize) {}
            #[relax::requires(i < 8)] pub fn signed(i: usize, x: i32) {}
            pub trait Clamp { #[relax::ensures(ret < 8)] fn clamp(&self, x: usize) -> usize; }
            impl Clamp for Mixer { fn clamp(&self, x: usize) -> usize { x & 7 } }
            pub fn plain() {}
        "#);
        let rows = super::audit_contracts(&prog, &tcx, &crates, |d| summaries.iter().find(|s| s.0 == prog.name(d)).map(|s| &s.1), |_| true);
        let found: Vec<_> = rows.iter().map(|r| (r.item.rsplit("::").next().unwrap(), r.verdict == super::Verdict::Proved, r.o3.clone().err().unwrap_or_default())).collect();
        let method = "a method: O3 uses the contracts of free functions only".to_string();
        assert_eq!(found, [
            ("push_stereo_from", true, method.clone()), ("get", true, String::new()), ("bad", false, "its body is not proved".into()),
            ("generic", true, "a generic function: O3 uses the contracts of non-generic functions only".into()),
            ("signed", true, "parameter `x` is `i32`: only unsigned integers up to 64 bits and slices are bound".into()),
            ("clamp", false, "a trait method: O3 uses the contracts of free functions only".into()), ("clamp", true, method),
        ]);
        assert!(rows.iter().all(|r| r.digest.is_some()));
        assert!(rows[0].text().contains("proof: proved\n    O3: not usable (a method"), "{}", rows[0].text());
        assert!(rows[0].to_json().contains("\"proof\":\"proved\"") && rows[0].to_json().contains("\"o3_usable\":false"), "{}", rows[0].to_json());
        assert!(rows[2].to_json().contains("\"errors\":[\"E9004\"]"), "{}", rows[2].to_json());
        assert!(rows[6].inherited.is_some());
        assert!(super::audit_contracts(&prog, &tcx, &vec![false; crates.len()], |_| None, |_| true).is_empty());
    }
}
