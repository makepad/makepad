//! [`RelaxHints`]: what the hint attributes of relax-api (`#[relax_api::devirt]`, ..) ask of
//! Relax's phases, and [`parse_relax_hint_attr`], which reads one. Both are
//! relax-api-macro-impl's own file, included here, so the attributes and the compiler read one
//! vocabulary; `include!` also puts that file in this crate's source stamp.

include!("../../../relax_api/macro_impl/src/hints.rs");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_hint_form_parses_prints_and_parses_back() {
        let specialize = |mask| RelaxHints { specialize_args: mask, ..RelaxHints::NONE };
        let forms: &[(&str, &str, RelaxHints)] = &[
            ("devirt", "", RelaxHints::DEVIRT),
            ("simd", "fast", RelaxHints::SIMD_FAST),
            ("simd", " fast, ", RelaxHints::SIMD_FAST),
            ("simd_fast", "", RelaxHints::SIMD_FAST),
            ("pure", "", RelaxHints::PURE),
            ("runtime_const", "", RelaxHints::RUNTIME_CONST),
            ("cold_stub", "", RelaxHints::COLD_STUB),
            ("no_alias", "", RelaxHints::NO_ALIAS),
            ("escape_free", "", RelaxHints::ESCAPE_FREE),
            ("hot_loop", "", RelaxHints::HOT_LOOP),
            ("specialize", "0", specialize(1)),
            ("specialize", "0, 2, 31,", specialize(1 | 1 << 2 | 1 << 31)),
            // as a token stream may print it: spaced, over lines
            ("relax_hint", "devirt,\n simd (fast), specialize (1)", RelaxHints::DEVIRT.union(RelaxHints::SIMD_FAST).union(specialize(2))),
            ("relax_hint", "pure, pure(), specialize(0), specialize(3),", RelaxHints::PURE.union(specialize(0b1001))),
        ];
        let mut all = RelaxHints::NONE;
        for &(name, args, want) in forms {
            for path in [&[name][..], &["relax_api", name], &["relax", "hint", name]] {
                assert_eq!(RelaxHints::parse_attr(path, args), Ok(want), "parse {path:?}({args})");
            }
            assert_eq!(parse_relax_hint_attr(&["relax_hint"], &want.to_string()), Ok(want), "print and parse back {name}({args}): `{want}`");
            assert!(!want.is_empty() && want.contains(want) && want.contains(RelaxHints::NONE), "set tests of {name}");
            all = all.union(want);
        }
        assert_eq!(parse_relax_hint_attr(&["relax_hint"], &all.to_string()), Ok(all), "every hint at once: `{all}`");
        for (i, (_, spelling, hint)) in FLAG_HINTS.iter().enumerate() {
            assert!(all.contains(*hint), "{spelling} is in the union");
            assert!(FLAG_HINTS[i + 1..].iter().all(|(.., other)| !hint.contains(*other)), "{spelling} has its own bit");
        }
        assert!(!RelaxHints::DEVIRT.contains(RelaxHints::PURE), "contains: another flag");
        assert!(!specialize(1).contains(specialize(2)), "contains: another parameter");
        assert!(RelaxHints::default() == RelaxHints::NONE && RelaxHints::NONE.is_empty() && RelaxHints::NONE.to_string().is_empty(), "no hint");
    }

    #[test]
    fn typos_and_bad_arguments_are_refused() {
        let bad: &[(&str, &str, &str)] = &[
            ("devirtualize", "", "unknown hint `devirtualize`"),
            ("relax_api", "", "unknown hint `relax_api`"),
            ("assume", "x > 0", "unknown hint `assume`"),
            ("devirt", "always", "`devirt` takes no argument"),
            ("simd_fast", "fast", "takes no argument"),
            ("simd", "", "write `simd(fast)`"),
            ("simd", "unknown", "not `simd(unknown)`"),
            ("simd", "fast, wide", "write `simd(fast)`"),
            ("specialize", "", "needs a parameter index"),
            ("specialize", "bad", "not `bad`"),
            ("specialize", "- 1", "not `- 1`"),
            ("specialize", "+1", "not `+1`"),
            ("specialize", "0u32", "not `0u32`"),
            ("specialize", "32", "not `32`"),
            ("specialize", "4294967296", "not `4294967296`"),
            ("specialize", "1, 1", "twice"),
            ("specialize", "0,,1", "empty item"),
            ("relax_hint", "", "needs a hint"),
            ("relax_hint", ",", "empty item"),
            ("relax_hint", "devirt pure", "unknown hint `devirt pure`"),
            ("relax_hint", "devirt, banana", "unknown hint `banana`"),
            ("relax_hint", "simd(banana)", "not `simd(banana)`"),
            ("relax_hint", "relax_hint(pure)", "unknown hint `relax_hint`"),
            ("relax_hint", "specialize(0", "unbalanced"),
            ("relax_hint", "pure)", "unbalanced"),
            ("relax_hint", "specialize(0) x", "cannot read the hint"),
        ];
        for &(name, args, why) in bad {
            match parse_relax_hint_attr(&["relax_api", name], args) {
                Err(e) => assert!(e.contains(why), "{name}({args}): `{e}` should say `{why}`"),
                Ok(hints) => panic!("{name}({args}) was read as `{hints}`"),
            }
        }
        assert!(parse_relax_hint_attr(&[], "").is_err(), "no path");
    }
}
