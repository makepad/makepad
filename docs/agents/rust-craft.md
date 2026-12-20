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

## 3. Data Layout, Safety & Concurrency

- **DOD & memory hygiene:** Pin hot struct/enum sizes with `const _: () = assert!(std::mem::size_of::<T>() <= N);`. Split hot vs cold fields (SoA, `Option<Box<Cold>>`, shared-initial `Arc` reset groups, `Box<[T]>` for immutable slices) and shrink/bound long-lived arenas and caches instead of letting capacity ratchet forever.
- **Zero-lock by default:** Prefer ownership transfer, atomics, triple buffers, SPSC rings, and thread-local state over mutexes. Treat `handle_event`, `draw_walk`, and realtime audio callbacks as hot paths — keep allocations (`.clone()`, `format!`, new `Vec`/`String`) and blocking locks out of them.
- **Ownership over defensive `.clone()`:** Don't paper over borrow-checker friction with gratuitous `.clone()` — pass borrows/slices/indices, return `Cow<str>`, or share `Arc` intentionally.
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
- **Events & hit-testing:** Handle pointer/hover via `event.hits(cx, area)` rather than raw `MouseMove`/`MouseLeave`. Trigger buttons inside draggable regions on `FingerUp`. Emit actions from `handle_event`, never `draw_walk` (redraws requested during draw are dropped). Call `reset_hover(cx)` when unhiding buttons; wrap raw `Icon`/`TextInput` in a `View` for `set_visible`.
- **Visual precision & runtime verification:** Use `Fit`/`Fill` instead of brittle fixed pixel caps; set `spacing: 0` on icon-only buttons; remember `Button` carries a default 3 pt vertical margin that partial `Inset` overrides; never flash black/white between frames or let nested scroll views leak scroll to their parent.
- **Runtime DSL/shader check:** `makepad check` / `cargo check` cannot catch Splash DSL or shader errors — always run the app or preview, check logs for zero runtime/widget errors, and visually inspect screenshots across states and narrow widths.

## 6. Honest Verification & Dependencies

- **Zero warnings, zero shortcuts:** Never silence warnings with `#[allow(...)]` or weaken assertions. State explicitly what was compiled vs actually executed.
- **Tight dependency graph:** Add external crates only with explicit user approval; use `{ workspace = true }` and minimal features; never add semver upper bounds on published crates.
- **Loud, actionable errors:** Prefer clear, specific errors and `log!` state transitions over silent drops; never silently swallow user-triggered failures.
