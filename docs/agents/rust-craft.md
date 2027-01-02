# Rust & Makepad Craft Guidelines

Practical coding standards for writing simple, idiomatic, fast, low-churn Rust and Makepad UI code across this repository. Pair with [AGENTS.md](../../AGENTS.md) and [Splash reference](splash.md).

## 1. Scope, Root Causes & Formatting

- **No formatter churn:** Never run `rustfmt` or `cargo fmt`, and never leave formatting-only churn (rewrapped lines, reflowed signatures, reshuffled imports) in a diff. Match the formatting and voice the file already uses.
- **Fix the root cause where it lives:** No stacked workarounds, speculative guards, or compat shims. If a shared framework or widget mechanism lacks what callers need, fix it cleanly in the owning crate and finish every instance of the pattern in the same pass.
- **Everything earns its place:** Every new field, type, variant, channel, global, `cfg` option, helper, and dependency needs a concrete reason.
  - Inline short single-use helpers; extract a helper at two or more callers (or when splitting a feature into its own module).
  - Never ship near-duplicate functions, structs, or APIs — unify them with a small mode/enum or fix the existing one.
  - Keep host files (`app.rs`, top-level screens) thin; put each feature's state, DSL, and helpers in its own module.

## 2. Types, Ownership & State

- **One concept, one value:** Replace parallel booleans describing one state with a single enum; group fields/messages that always travel together; keep user choices separate from derived effective values; don't store redundant flags you can compute cheaply.
- **Make misuse hard:** Convert units once at the boundary; use exact conversions (`try_from().ok()`) rather than silent saturating casts that lie; never `.unwrap()`, panic, or raw byte-slice untrusted input (UTF-8, web/network/file bytes) in non-test code.
- **Ownership & RAII cleanup:** Let the component displaying state own it (`take()` / `put_back()`), so showing a new item hides/cleans up the previous one automatically. Avoid new global `static` flags or extra `Cx` globals unless genuinely justified.
- **Push, don't poll:** React to the actual trigger (`handle_event`, actions, OS callbacks, completion signals). Never poll rare state on a timer or re-check it on every `draw_walk` / `FingerHoverOver`.

## 3. Data Layout, Zero-Alloc DOD, Safety & Concurrency

Write hot Rust in Makepad like a flat, zero-allocation systems language: caller-owned buffers, flat `Copy` arenas, integer IDs, bitmasks, thin generic shells, and machine-checked allocation budgets. Default crates.io idioms (`.clone()`, `HashMap<String, _>`, owned `String`/`Vec` returns, deep monomorphized generics) are review blockers on hot paths (loops, parsers, lexers, `draw_walk`, `handle_event`, compiler passes, packet/IO framing, HAL submit, realtime audio).

### Enforceable DOD Rules

1. **Output-buffer-first APIs (`*_into` / `Cow` / slices):** On functions called per-item, per-token, per-packet, or per-frame, never return a fresh `String` or `Vec`. Accept `out: &mut String` / `out: &mut Vec<T>` / `&mut Scratch` and reuse capacity via `.clear()` (never `std::mem::take`, which drops warm capacity back to 0!), or return `&'a str` / `Cow<'a, str>` / `fmt::Display` wrappers.
2. **Hard layout contracts on hot types (`const assert`):** Pin hot IR, AST, DOM, layout, render, CAD, and packet structs/enums with:
   ```rust
   const _: () = assert!(std::mem::size_of::<T>() <= N && !std::mem::needs_drop::<T>());
   ```
   Move variable-length payloads (`Vec`, `String`, `Box`) into flat arena slices `(start: u32, len: u16)` (SoA) and rare cold fields into `Option<Box<Cold>>`, `Box<[T]>`, or shared-initial `Arc` groups. Shrink/bound long-lived arenas and caches instead of letting capacity ratchet forever.
3. **Zero borrow-checker `.clone()` escape hatches:** Never paper over `E0502`/`E0382` with `.clone()`, `.to_string()`, `Arc<Mutex<_>>`, or `Rc<RefCell<_>>` inside loops, `draw_walk`, `handle_event`, parsers, or passes. Resolve borrow conflicts with:
   - index loops (`for i in 0..self.items.len()`),
   - split struct borrows (`&self.read` + `&mut self.write`), or
   - swapping into a reusable scratch buffer and restoring it.
4. **Ban `std::collections::HashMap<String, _>` on hot paths:** Check the workspace zero-alloc primitive table below first. For string keys, use interned integer IDs (`AtomId`, `Sym`, `LiveId`), `CompactStr`, or borrowed lookup keys with `FxHashMap` (never allocate a `String` just to `.get()`). For dense integer keys (`0..N`), use flat `Vec<T>` or **epoch-stamped dense tables** (`vals: Vec<T>, epoch: Vec<u32>, cur: u32`, `O(1)` clear).
5. **Pack flags into bitmasks & unused tag bits:** Replace `Vec<bool>`, `HashSet<u32>`, and linear side-`Vec` `.contains()` scans with `u64`/`u16` bitmasks or unused bits in existing tag/metadata bytes.
6. **Thin generic shells over non-generic cores & bounded monoliths:**
   - For any generic function/type `> 30` lines or instantiated `> 5` times, keep a 3–5 line generic wrapper calling a **single non-generic inner core** over slices, `Layout`, tables, or concrete IDs.
   - Pass named comparators (`v.sort_by(f64::total_cmp)`) instead of per-site closures (`|a, b| a.total_cmp(b)`) so sort families are not stamped out per call site.
   - Keep dispatch/event/phase functions modular: extract large independent match arms and sequential phases into methods instead of 2,000+ instruction monoliths.
7. **Machine-enforced allocation & effect gates:**
   - Guard hot-path unit tests (`draw_walk`, `handle_event`, parsers, lexers, HAL submit, packet framing) with `test_alloc::measured` (included in test builds via `#[path = ".../platform/src/test_alloc.rs"] mod test_alloc;`, `assert_eq!(allocs, 0)`).
   - Use Relax compile-time effects (`#[cfg_attr(relax, relax::no_alloc)]`, `#[cfg_attr(relax, relax::no_lock)]`, `#[cfg_attr(relax, relax::no_panic)]` — or `#[relax::no_alloc]` when depending on `relax-attr`, checked in `libs/relax/types/src/effects/`) where applicable on realtime audio, kernel, HAL submit, and untrusted parser paths.
8. **4-line DOD Budget Header in perf-sensitive AI briefs:** Start every performance-sensitive brief with:
   - **Layout target:** e.g. `Node <= 32 B Copy`, flat `u32` arena, `const assert`,
   - **Alloc/lock budget:** e.g. `0` allocs/frame verified by `test_alloc::measured`, `0` mutexes,
   - **Workspace primitives to reuse:** exact types and paths from the table below,
   - **Forbid list:** no `.clone()` in loops, no `HashMap<String>`, no `format!`/`.to_string()` on hot path, no unoutlined generic bodies.

### Write This, Not That (Hot Paths)

| Avoid (Slow Default) | Write Instead (Zero-Alloc DOD) |
|---|---|
| `fn format_val(x: f64) -> String { format!("{x:.2}") }` | `fn format_val_into(x: f64, out: &mut String)` + `out.clear()` (or `fmt::Display` wrapper) |
| `let s = std::mem::take(&mut self.buf);` | Borrow `&self.buf` and call `self.buf.clear()` (keeps warm heap capacity) |
| `for x in self.items.clone() { self.handle(x); }` | `for i in 0..self.items.len() { ... }` or split fields / reusable scratch `Vec` |
| `map.get(&key.to_string())` / `HashMap<String, V>` | `CompactStr` / `AtomId` / `Sym` / `LiveId` + `FxHashMap`, or dense `Vec<V>` |
| `enum Op { Call(Vec<VReg>, Vec<VReg>), ... }` | `enum Op { Call(CallId), ... }` backed by flat `args: Vec<VReg>` (`Copy`, `<= 24 B`) |
| `impl<O: Handle> Solver<O> { /* 500 lines */ }` | 3-line generic edge mapping `O <-> ObjRef` calling 1 non-generic solver core |
| `xs.sort_by(\|a, b\| a.total_cmp(b))` | `xs.sort_by(f64::total_cmp)` (one monomorphized sort family across the crate) |
| `vec![0u8; 99]` / `Vec::new()` per packet/draw | Stack `[u8; 99]`, `SmallVec`, `PacketPool`/`FrameBuf`, or per-owner scratch |

### Existing Workspace Zero-Alloc Primitives (Reuse First)

| Primitive | Location | Use For |
|---|---|---|
| `CompactStr` / `ArcStringMut` | `makepad_platform` (`libs/micro_serde/compact_str`, `platform/src/arc_string_mut.rs`) | 24 B SSO strings (`<= 24 B` inline, zero heap alloc) & widget text |
| `SmallVec<A>` | `libs/smallvec/` (`makepad_platform::SmallVec`) | Stack-inline small vectors without heap spill |
| `StackVec`, `StackString` | `libs/stack/src/lib.rs` | Frame-scoped thread-local bump allocations |
| `FxHashMap` / `FastHashMap` | `libs/fxhash/lib.rs`, `makepad_platform::FastHashMap` | Fast non-cryptographic hashing for internal non-adversarial keys |
| `DomAtomTable` / `AtomId(u32)` | `libs/web/dom/src/atom.rs` | Interned HTML/CSS/layout tag & attribute IDs |
| `StrBuf` | `libs/web/js/src/js_string.rs` | Inline 21 B SSO JS↔DOM string conversions |
| `Sym`, `TyList`, `SmallVRegs`, `PosLists` | `libs/relax/{front,types,compiler,backend}` | Interned compiler names, type lists, inline vregs, flat CSR position lists |
| `PacketPool` / `FrameBuf` | `os/net/src/packet_pool.rs` (`pub(super)` in `os/net`) | Zero-alloc in-place network packet framing & buffer-pool pattern |
| `SharedVec<T>` | `libs/devhub/src/state.rs` | CoW `Arc<Vec<T>>` snapshots avoiding full-document deep clones |
| `test_alloc::measured` | `platform/src/test_alloc.rs` | Unit-test gate asserting exact `0` heap allocations on hot paths |

### Hot Marks, Concurrency & Safety

- **`#[relax(hot)]`:** The ahead-of-time build inlines in full in loops, and on straight lines only callees about the size of a call. Mark measured pure-compute code with `#![cfg_attr(relax, relax(hot))]` in its module or crate (`cfg(relax)` in the crate's `check-cfg`), or `#[relax_attr::relax(hot)]` on a fn; it covers everything inside. `makepad profile <package>` lists the hottest code without a mark, and `RELAX_AOT_CLASS=full` builds everything in full to compare. Leave UI and event code unmarked: a live run builds what it finds hot by itself.
- **Zero-lock by default:** Prefer ownership transfer, atomics, triple buffers, SPSC rings, and thread-local state over mutexes. Treat `handle_event`, `draw_walk`, and realtime audio callbacks as hot paths — keep allocations (`.clone()`, `format!`, new `Vec`/`String`) and blocking locks out of them.
- **Safe core, audited `unsafe` islands:** Prefer `#![forbid(unsafe_code)]` in core/library crates. Where `unsafe` is genuinely required (HAL, OS/MMIO, FFI, JIT trampolines), every `unsafe` block carries a concise `// SAFETY:` comment stating its concrete aliasing, lifetime/provenance, bounds/alignment, and concurrency invariants.

## 4. Naming, Control Flow & Comments

- **Clear verbs and plain vocabulary:** Grep surrounding code and copy its established names.
  - Functions that do work are verbs (`build_*`, `populate_*`, `show_*`/`hide_*`, `mark_*`, `handle_*`, `request_*`, `get_*`); plain field accessors are nouns; bools and predicates start with `is_`, `was_`, `are_`, `has_`, or `can_`.
  - Use standard Rust verbs (`take`/`put_back`, `clear`, `remove`, `drop`, never `checkout`/`return` or `forget_`).
  - Carry units in positional names (`start_byte`, `*_index`, `*_height`, `*_fraction`). If a field needs a comment to explain what it holds, rename the field.
- **Flat, idiomatic control flow:** Guard and bail early with `let ... else { return }`; prefer precise `Option`/`Result` combinators (`map_or`, `is_some_and`, `is_none_or`, `then_some`, `unwrap_or_else`, `.ok()?`) and `let`-chains over nested `match`/`if let`.
- **Short, plain, timeless comments (1–2 lines):**
  - Skip comments when the code or name already says it; write them for non-obvious invariants, magic values, `None` semantics, or `// SAFETY:`.
  - Document new types, enums, modules, and non-obvious public functions with a one-line summary, blank `///`, and details only if needed (always say what `true` and `false` mean for bool returns).
  - Describe the code as it is *now* — never put fix history (`"instead of the old..."`, `"was choppy before"`) or removed-code narratives in comments; those belong in commit messages.
  - Never drop or silently reword existing author comments during a refactor.

## 5. Makepad UI & Splash Craft

- **Typed setters over `script_apply_eval!`:** Set widget properties via typed setters or direct field writes (`view.walk.margin = ...`) on hot paths; reserve `script_apply_eval!` (with `+:` merges) for shader instance vars without Rust fields.
- **Hot widget refs & VM re-entrancy:** Cache frequently accessed widget refs in `#[rust]` fields instead of repeating `ids!(...)` lookups every frame/event. Use `vm.with_cx_mut(|cx| ...)` instead of `vm.cx_mut()` whenever code can re-enter `cx.with_vm` (animators, `TextInput` events).
- **Showing state & reading controls:** Rust state is the one source of truth. Show it through `Ui` (`widgets/core/src/ui.rs`) from a single `sync` function; every setter skips an unchanged value, so it can run on each change without redraws or allocations. Name a control with `id!(go)`, a nested one with `ids!(panel.go)` (`WidgetPath` takes both).
  ```rust
  let ui = &mut self.view.ui(cx);
  ui.text(id!(speed), format_args!("{} baud", self.baud)).enable(id!(send), self.open).choose(&TABS, Some(self.tab));
  for id in self.view.clicks(cx, actions) { if let Some(tab) = choice_of(&TABS, id) { self.tab = tab } }
  ```
  `clicks`, `checks`, `sliders`, `dropdowns`, `text_changes` and `text_returns` return an `ActionVec`, which holds one action without allocating. They never name a control inside a `Splash` guest; keep that boundary when matching actions by name yourself.
- **List rows:** `list.draw_rows(cx, scope, len, id!(Row), |ui, row| ...)` draws a `PortalList`'s rows (`draw_rows_with` picks a template per row); `list.row_clicks(cx, actions)` and `row_checks`/`row_sliders`/`row_dropdowns` name the row and the control used in it.
- **Events & hit-testing:** Handle pointer/hover via `event.hits(cx, area)` rather than raw `MouseMove`/`MouseLeave`. Trigger buttons inside draggable regions on `FingerUp`. Emit actions from `handle_event`, never `draw_walk` (redraws requested during draw are dropped). Call `reset_hover(cx)` when unhiding buttons; wrap raw `Icon`/`TextInput` in a `View` for `set_visible`.
- **Visual precision & runtime verification:** Use `Fit`/`Fill` instead of brittle fixed pixel caps; set `spacing: 0` on icon-only buttons; remember `Button` carries a default 3 pt vertical margin that partial `Inset` overrides; never flash black/white between frames or let nested scroll views leak scroll to their parent.
- **Runtime DSL/shader check:** `makepad check` / `cargo check` cannot catch Splash DSL or shader errors — always run the app or preview, check logs for zero runtime/widget errors, and visually inspect screenshots across states and narrow widths.

## 6. Honest Verification & Dependencies

- **Zero warnings, zero shortcuts:** Never silence warnings with `#[allow(...)]` or weaken assertions. State explicitly what was compiled vs actually executed.
- **Tight dependency graph:** Add external crates only with explicit user approval; use `{ workspace = true }` and minimal features; never add semver upper bounds on published crates.
- **Loud, actionable errors:** Prefer clear, specific errors and `log!` state transitions over silent drops; never silently swallow user-triggered failures.
