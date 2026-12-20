//! Shared contract vocabulary and validator, also used by stock Rust's attribute macros.
include!("../../../relax_api/macro_impl/src/effects.rs");

#[cfg(test)]
mod tests {
    use super::{parse_effect_attr, EffectBits as E};

    #[test]
    fn effects_presets_and_rank_boundaries() {
        let cases = [
            ("no_alloc", E::ALLOC | E::DEALLOC),
            ("no_alloc_only", E::ALLOC),
            ("no_lock", E::LOCK | E::BLOCKING_WAIT),
            ("no_io", E::FS_IO | E::NET_IO | E::PROC_IO),
            ("no_net", E::NET_IO),
            ("no_panic", E::PANIC),
            ("bounded_loop", E::UNBOUNDED_LOOP),
            ("pure", E::NO_IO | E::CLOCK_ENV | E::GLOBAL_MUT | E::NO_LOCK),
            ("rt_audio", E::NO_ALLOC | E::NO_LOCK | E::NO_IO | E::PANIC | E::UNBOUNDED_LOOP),
            ("realtime", E::NO_ALLOC | E::NO_LOCK | E::NO_IO | E::PANIC | E::UNBOUNDED_LOOP),
            ("irq_context", E::NO_ALLOC | E::NO_IO | E::UNBOUNDED_LOOP),
            ("ui_thread", E::NO_IO | E::BLOCKING_WAIT),
        ];
        for (name, bits) in cases {
            let contract = parse_effect_attr(name, &[]).unwrap();
            assert_eq!(contract.forbid, bits, "{name}");
            assert_eq!(contract.rt_entry, matches!(name, "rt_audio" | "realtime" | "irq_context"));
            assert!(contract.produces.is_empty());
            assert_eq!(contract.lock_ceiling, (name == "irq_context").then_some(0));
            assert!(parse_effect_attr(name, &["true"]).is_err());
        }
        assert_eq!(parse_effect_attr("lock_rank", &["0"]).unwrap().lock_rank, Some(0));
        assert_eq!(parse_effect_attr("lock_rank", &["255", ","]).unwrap().lock_rank, Some(255));
        for n in ["", "+1", "-1", "256", "9u8", "rank"] {
            assert!(parse_effect_attr("lock_rank", &[n]).is_err());
        }
        assert!(parse_effect_attr("lock_rank", &["1", ",", "2"]).is_err());
        assert!(parse_effect_attr("no_aloc", &[]).is_err());
        // realtime is rt_audio's bits under its own name: diagnostics keep calling it rt_audio
        assert_eq!(parse_effect_attr("realtime", &[]).unwrap().directive(), Some("rt_audio"));
    }

    #[test]
    fn effects_producer_marks_name_the_bits_a_leaf_produces() {
        let lock = parse_effect_attr("effect", &["lock", ",", "blocking_wait", ","]).unwrap();
        assert_eq!((lock.produces, lock.forbid, lock.directive()), (E::LOCK | E::BLOCKING_WAIT, E::NONE, None));
        assert_eq!(parse_effect_attr("effect", &["alloc"]).unwrap().produces, E::ALLOC);
        for bad in [&[][..], &["lock", "lock"], &["lock", ",", "lock"], &["indirect_open"], &["no_alloc"], &["lock", ",", ","], &["spin"]] {
            assert!(parse_effect_attr("effect", bad).is_err(), "{bad:?}");
        }
        // a producer mark stays with its item: an impl block's mark is no method's
        let mut member = parse_effect_attr("no_panic", &[]).unwrap();
        member.inherit(&lock);
        assert!(member.produces.is_empty());
        member.add(parse_effect_attr("effect", &["dealloc"]).unwrap());
        assert_eq!(member.produces, E::DEALLOC);
    }

    #[test]
    fn effects_allow_requires_a_literal_reason_and_stays_local() {
        let parse = |args: &[&str]| parse_effect_attr("allow_effect", args);
        for bad in ["\"\"", "\"   \"", r#""\n\t\x20\u{20}""#, "r\"\"", "why", "123", "b\"no\""] {
            assert!(parse(&["alloc", ",", "reason", "=", bad]).is_err(), "{bad}");
        }
        assert!(parse(&["no_alloc"]).is_err());
        assert!(parse(&["reason", "=", "\"why\""]).is_err());
        assert!(parse(&["aloc", ",", "reason", "=", "\"why\""]).is_err());
        let mut outer = parse(&["no_alloc", ",", "panic", ",", "reason", "=", r##"r#"early, "setup""#"##, ","]).unwrap();
        assert_eq!(&*outer.allow_reasons[0].1, "early, \"setup\"");
        assert_eq!(outer.allow, E::NO_ALLOC | E::PANIC);
        outer.add(parse_effect_attr("no_io", &[]).unwrap());
        let mut member = parse_effect_attr("bounded_loop", &[]).unwrap();
        member.inherit(&outer);
        assert!(member.allow.is_empty() && member.allow_reasons.is_empty());
        assert_eq!(member.forbid, E::NO_IO | E::UNBOUNDED_LOOP);
    }
}
