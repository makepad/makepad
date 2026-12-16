// Pending macro invocations inside sibling `const _: () = { ... };` blocks must
// stay parented to their own anonymous block module when expanded in a later pass,
// rather than reparenting into the enclosing module and colliding with E0428.

mod emitter {
    const _: () = {
        crate::define_entry!(1);
        let _ = &ENTRY;
    };
    const _: () = {
        crate::define_entry!(2);
        let _ = &ENTRY;
    };

    pub fn first() -> u32 {
        const _: () = {
            crate::define_entry!(10);
            let _ = &ENTRY;
        };
        const _: () = {
            crate::define_entry!(20);
            let _ = &ENTRY;
        };
        let mut sum = 0;
        const _: () = {
            crate::define_entry!(30);
            let _ = &ENTRY;
        };
        sum += 30;
        sum
    }
}

#[macro_export]
macro_rules! define_entry {
    ($v:expr) => {
        static ENTRY: u32 = $v;
    };
}

#[test]
fn sibling_const_blocks_keep_distinct_pending_macro_scopes() {
    assert_eq!(emitter::first(), 30);
}
