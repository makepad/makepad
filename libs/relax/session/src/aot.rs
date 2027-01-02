//! How much of the ahead-of-time optimizer a function gets.
//!
//! Desktop builds stream unmarked functions. A live promotion or `#[relax(O2)]`
//! selects bounded O3. Both bounded and full optimization have the O3Full pool rank.
//!
//! `#[relax(hot)]`, `#[relax(O3)]`, `#[relax(O3, always)]` and `RELAX_AOT_CLASS=full`
//! remove the straight-line limit. `o3bounded` runs the optimizer on unmarked functions with bounded
//! inlining, as does an explicit `RELAX_OPT=+bounded=<n>`. Each override has its own cache key.

/// The largest callee (its own instructions) a `Bounded` function copies outside its loops. It lets
/// in the accessors and one-call wrappers library code is made of: at 10 code without a mark kept
/// calls that cost it far more time than their copies cost the build.
pub const STRAIGHT: usize = 15;

const FULL: &str = "+aot=full";
const O3_BOUNDED: &str = "+aot=o3bounded";
const LIMIT: &str = "+bounded=";

/// The token of `RELAX_AOT_CLASS`.
pub(crate) fn class_token(value: Option<&std::ffi::OsStr>) -> Result<Option<String>, String> {
    match value.and_then(|v| v.to_str()) {
        None | Some("" | "bounded") => Ok(None),
        Some("full") => Ok(Some(FULL.into())),
        Some("o3bounded") => Ok(Some(O3_BOUNDED.into())),
        Some(v) => Err(format!("RELAX_AOT_CLASS: expected `bounded`, `o3bounded` or `full`, got `{v}`")),
    }
}

impl crate::Options {
    pub fn aot_full(&self) -> bool {
        self.opt.iter().any(|t| t == FULL)
    }

    pub fn bounded_fast(&self) -> bool {
        !self.opt.iter().any(|t| t == FULL || t == O3_BOUNDED || t.starts_with(LIMIT))
    }

    /// What a `Bounded` function copies outside its loops; None: every function is built in full.
    pub fn bounded_straight(&self) -> Option<usize> {
        if self.aot_full() { return None; }
        Some(self.opt.iter().find_map(|t| t.strip_prefix(LIMIT)?.parse().ok()).unwrap_or(STRAIGHT))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Options;

    fn with(class: Option<&str>, opt: Option<&str>) -> Result<Options, String> {
        Options::read_for_test(|name| match name {
            "RELAX_AOT_CLASS" => class.map(Into::into),
            "RELAX_OPT" => opt.map(Into::into),
            _ => None,
        })
    }

    #[test]
    fn only_an_override_changes_the_cache_key() {
        let plain = with(None, None).unwrap();
        assert_eq!(plain.bounded_straight(), Some(STRAIGHT));
        let bounded = with(Some("bounded"), None).unwrap();
        assert!(plain.bounded_fast() && bounded.bounded_fast());
        assert_eq!(bounded.fingerprint(), plain.fingerprint());
        let o3 = with(Some("o3bounded"), None).unwrap();
        assert_eq!(o3.bounded_straight(), Some(STRAIGHT));
        let full = with(Some("full"), None).unwrap();
        let wide = with(None, Some("+bounded=25")).unwrap();
        assert!(!o3.bounded_fast() && !full.bounded_fast() && !wide.bounded_fast());
        assert_ne!(o3.fingerprint(), plain.fingerprint());
        assert_ne!(o3.fingerprint(), full.fingerprint());
        assert_eq!((full.bounded_straight(), wide.bounded_straight()), (None, Some(25)));
        assert!(full.fingerprint() != plain.fingerprint() && wide.fingerprint() != plain.fingerprint());
        assert!(with(Some("fast"), None).unwrap_err().contains("RELAX_AOT_CLASS"));
    }
}
