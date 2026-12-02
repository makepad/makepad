use proc_macro::TokenStream;

// The expansion lives in relax-api-macro-impl (Relax links it directly); this is the
// rustc proc-macro entry point.
use relax_api_macro_impl::*;

#[proc_macro_attribute]
pub fn relax_api(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_api_impl(attr, item)
}

/// Export layouts for Options spelled in unmarked items of a provided crate.
#[proc_macro]
pub fn option_layouts(input: TokenStream) -> TokenStream {
    option_layouts_impl(input)
}

/// Several hints at once: `#[relax_api::relax_hint(devirt, simd(fast), specialize(0))]`.
#[proc_macro_attribute]
pub fn relax_hint(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("relax_hint", attr, item)
}

/// Hint: profile the indirect and `dyn` calls here and inline their frequent targets.
#[proc_macro_attribute]
pub fn devirt(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("devirt", attr, item)
}

/// Hint, `simd(fast)`: finite fast-math and vectorized reductions here.
#[proc_macro_attribute]
pub fn simd(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("simd", attr, item)
}

/// Hint: `simd(fast)`.
#[proc_macro_attribute]
pub fn simd_fast(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("simd_fast", attr, item)
}

/// Hint: the fn has no side effect and its result depends on its arguments alone.
#[proc_macro_attribute]
pub fn pure(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("pure", attr, item)
}

/// Hint: the static is set at run time and then rarely changes.
#[proc_macro_attribute]
pub fn runtime_const(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("runtime_const", attr, item)
}

/// Hint, `specialize(i, ..)`: compile copies for the values seen in these parameters.
#[proc_macro_attribute]
pub fn specialize(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("specialize", attr, item)
}

/// Hint: the fn rarely runs; keep it out of its callers' hot code.
#[proc_macro_attribute]
pub fn cold_stub(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("cold_stub", attr, item)
}

/// Hint: the fn's references are expected to reach distinct memory.
#[proc_macro_attribute]
pub fn no_alias(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("no_alias", attr, item)
}

/// Hint: what the fn allocates is expected not to outlive it.
#[proc_macro_attribute]
pub fn escape_free(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("escape_free", attr, item)
}

/// Hint: the fn's loops are where the program spends its time.
#[proc_macro_attribute]
pub fn hot_loop(attr: TokenStream, item: TokenStream) -> TokenStream {
    relax_hint_impl("hot_loop", attr, item)
}
