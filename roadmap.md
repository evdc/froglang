## Current status — 2026-12-15

**Where things are.** Active work is on the `nogc` branch, which is strictly ahead of `main`
(merge is a fast-forward). `plans/NOGC.md` steps 0-6 are done: the GC is deleted, and memory is
unique ownership with inferred borrow/consume conventions and statically placed drops, checked by
a leak oracle (`FROG_LEAK_CHECK=1`, which replaced `FROG_GC_STRESS`). On top of that, `with Arena`,
`Pool<T>`/`Id<T>`, the `Abort` trait and `?`, full `Linear` checking (containment, `match`
consumption, moving out of containers via `pop`/`remove`/`replace`), `frog check --copies`,
`#deny(implicit_copy)` and `copy()` all ship. Everything dated before 2026-11 below predates this:
mentions of GC stress, stack maps and copy-on-write are history.

**Fixed 2026-12-14: the build was broken on x86_64 Linux** (it was only ever exercised on
macOS/aarch64). `froglang-macros/cargo.toml` was committed lowercase, so cargo could not load the
workspace on a case-sensitive filesystem. Separately, 8 tests failed in Cranelift with "Too many
return values to fit in registers": a flattened struct/union return plus `mut` copy-outs fits
aarch64's 8 return registers but not x86_64's 2. Both ISAs (JIT and AOT) now set
`enable_multi_ret_implicit_sret`; only froglang-to-froglang calls return more than one value, so
the non-C-ABI return area is safe (`codegen/mod.rs`, regression test in `test_build_cli.rs`). The
`Dockerfile` also pinned Rust 1.82, below Cranelift 0.135's 1.95 minimum. CI (`.github/workflows/ci.yml`) now runs the suite, plain and leak-checked, on x86_64 Linux.

**Compile-time code (2026-12-16 – 12-18):** `plans/COMPTIME.md` stages 1–4 and 6 ship: the
annotation table (with variant/parameter placements, `#deny` as a prelude annotation), `const`
declarations, `const if`/`const for` with `fields`/`variants`/`.[f]` reflection via
per-instantiation templates and explicit type arguments (`f<T>()`), `functions(module, #ann)`,
descriptor calls, and `construct<T>`. JSON, `repr`/`read`, interpolation/`Show`, and structural
`==` are now froglang templates in the compiler prelude (`frontend/prelude.frog`); recursive types
gained all four, and `#json(...)` configures JSON. Stage 5 (the SQLite and agent-tool consumer
libraries) is next on that track.

### Next priorities, in order

1. **Merge `nogc` into `main`.**
2. **NOGC step 7**: the `with` protocol, second-class handles, the cleanup stack, the resource
   table and panic-time aborts (`plans/NOGC.md` §3, §6 step 7). This is the base for
   `plans/CONCURRENCY.md` stage 2 onward, which no longer needs stage 1's unwinder.
   Gaps left by steps 5-6 to close alongside it:
   - a plain struct with two or more `Linear` fields cannot be consumed by user code;
   - a `Pool` of `Linear` values cannot be emptied (`remove` does not return the value);
   - no derived `abort` for unions; a `Linear` value can be taken apart from any module;
   - module-level `#deny` and a REPL setting for the copy report;
   - `Id<T>` cannot key a `Dict` (needs multi-word keys in the Dict FFI).
3. ~~**Near-term usability**~~ — **done 2026-12-15** (details under "Near-term"): `frog check`
   diagnostics, the line-joining rule, operators as `Num` members, user `Show` /
   `Error.message`, impls for generic types. Left out deliberately: `Eq`/`Ord` overrides, and
   `Num`/`Show`/`Error` bodies on a generic type.
4. **Then choose: concurrency or self-hosting.** Concurrency is fully designed and now has its
   memory foundation. Self-hosting got cheaper: `plans/SELFHOST.md` G6 (GC roots for emitted C, the
   former crux) no longer exists. Its first steps, G1 `args()` and G2 `exec()`, are small and
   still unbuilt.
5. **NOGC open questions** worth settling as data comes in: Q1 (`Str`-only refcounting if timing
   shows extraction copies matter), Q5 (user-definable projections), Q8 (host-passed arenas),
   Q9 (user `abort` bodies on panic).

---

## History (2026-09-01 to 2026-09-16)

Consolidated 2026-09-01 from a full audit of `plans/*.md`, README's "Up Next", and this file's
own prior contents against the actual code/tests. Several previously-listed "not started" items
turned out to be shipped and undocumented; a few "done" claims turned out stale; one previously
unknown crash-on-valid-code bug was found in the process. Superseded entries below have been
removed rather than struck through — check `plans/*.md` git history if you want the trail.

### Newly found, fixed 2026-09-02

- ~~**Bug (crash): `Truthy` coercion panics on a real union type.**~~ **Fixed.** `if find() then
  ...` / `find() or 0` where `find(): Int | None` used to hit `unreachable!("Truthy on non-Truthy
  type {}", other)` in `codegen::compile_truthy` (`codegen/mod.rs:3522`) — the type checker
  correctly accepted the union (`type_implements_rec`'s "every member" rule), but codegen only
  ever learned to read a bare scalar/`List`/`None`'s own bits, never how to dispatch on a union's
  runtime tag first. Fixed by desugaring in `coerce_truthy` instead of teaching codegen a new
  node — the same pattern `?`/`!`/`catch` already use: tag-test each member right-to-left,
  narrow, and recurse `coerce_truthy` on the narrowed value to reuse its own (already-working)
  scalar rule. No codegen changes needed. `test_truthy_and_narrowing.rs` and the full suite still
  pass; spot-checked 2- and 3-member unions (`Int | Str | None`) by hand across `if`/`or`.
- ~~**"Cheaper primitive-member union matches"** (was listed below as near-term).~~ **Done.**
  The premise was already stale when written: `plans/RUNTIME.md` Part 1's tagged-pointer
  representation had removed the boxing, so `Int | E` is an unboxed `(tag+ptr, scalar)` register
  pair and the `fallible`/`infallible` benchmark pair now run within noise of each other.
  What the audit did turn up in that area, both fixed:
  - **Bug (crash): a union with a `Float` member could not be matched at all.** Any
    `match`/`?`/`!`/`catch` on `Float | E` aborted in Cranelift's verifier (`iconst_bounds`,
    "entered unreachable code"). `TypedExprKind::Conditional`'s missing-false-branch path built
    its unreachable placeholder with `iconst`, which is integer-only, while the merge block a
    `Float`-member match joins into is `F64`. `Int`/`Bool` members were fine, which is why it
    survived — one-line fix to use the existing `placeholder_value` helper.
  - **The rightmost arm of an exhaustive `match` carried a tag test that cannot fail.**
    `fold_match_arm` folds right-to-left, so a `None` tail plus an unguarded arm means every
    other member is handled to its left; the test is now dropped. A guarded last arm keeps
    both test and guard, since the guard may have side effects. Two-member unions — the shape
    `?`/`!`/`catch` desugar to — go from two branches per dispatch to one; `orders` drops from
    496 to 463 CLIF instructions and 91 to 80 blocks. Wall-clock is unchanged (the branch
    predicted perfectly), so this is a code-size and compile-work win, not a speed one.
  - Tests: four new cases in `tests/test_union_repr.rs`, each also run under `FROG_GC_STRESS=1`.
  - Added `FROG_DUMP_CLIF`, the sibling of `FROG_DUMP_LIVENESS`/`FROG_JIT_SYMBOLS`: without a
    view of the emitted IR, a verifier panic names no froglang code at all.
- ~~**Bug (parse): an `else`-less `if` parsed only as the last expression in a file.**~~
  **Fixed.** `if cond then side_effect()` followed by any further statement failed with
  "expected an operator" on the *next* line — at top level, in a `{}` block, and as a function
  body alike. `Grammar::conditional` skipped newlines after the true branch before looking for
  `else`, eating the separator the enclosing block was about to require. Nothing was wrong with
  the semantics: the implicit `else none` (so the type is `T | None`) has always been there in
  the type checker; this was purely the newline rule. Fixed with the existing
  `Parser::peek_past_newlines_is`, which commits to the skip only when an `else` really
  follows and otherwise rolls back onto the newline — the same primitive the `data ... is`
  variant list already uses for the same ambiguity. Tests in `test_parser.rs` (structural, both
  directions) and `test_run.rs` (statement-position behaviour).
- ~~**A sweep of the rest of the newline/separator grammar.**~~ **Fixed.** Probing every
  delimiter turned up four more gaps of the same kind — "when is a newline whitespace and when
  is it a separator?" — answered with one rule: a newline is whitespace after a *required*
  delimiter (the grammar demands more input, so it cannot mean "statement over") and inside
  `( )`/`[ ]` (the closing bracket is an unambiguous terminator), and is a separator everywhere
  else.
  - **`;` did not separate *top-level* statements.** `print("a"); print("b")` was "expected
    newline, found `;`", though the identical line inside `{ }` worked — `Grammar::block_expr`
    accepted both separators, `Parser::statement` only `Newline`.
  - **Newlines were not allowed inside `( )`.** `(1\n)` and `(\n1)` failed;
    `Parser::expression_list` had long since made them insignificant inside `[ ]` and call
    argument lists, and documented why. Extended to `func`/`data` parameter and field lists,
    which had the same gap on the declaration side of the same parens.
  - **Bug: `(x, y) -> x + y` did not parse** — a form the README documents. `grouping` gave up
    at the comma; `arrow_func` had had the `Expression::Tuple` → parameters branch all along,
    so only the way in was missing. `()` is now a zero-parameter lambda's list too. The `->` is
    *required* after a parenthesised comma list — `Expression::Tuple` is also the list
    literal's node, so an arrow-less one would quietly make `(1, 2)` mean `[1, 2]`; it is an
    error naming the missing `->`, mirroring `type_atom`'s type-level wording.
  - **`->`, `do`, `in`, `catch`, `provides` did not skip a following newline**, though `=`,
    `then`, `else` and `is` did — nothing distinguished them, it was just an oversight. So
    `x ->`⏎`body`, `for i in xs do`⏎`body` and `[for i in 0..3`⏎`do i * 2]` all work now.
  - **Doc fix:** README described function types as `(T1, T2, ...) -> R`. The parser has only
    ever accepted `(T1, T2 -> R)` — parens around the whole type, arrow included — which is
    what makes `f: (Int -> Int)` unambiguous without lookahead.

### Corrections to formerly-stale docs (fixed 2026-09-01)

- **README "Up Next"**: "Flow narrowing and `Truthy`" was listed as ERRORS.md phases 6-7, "not
  started" — actually shipped (`test_truthy_and_narrowing.rs`, 12 passing tests: Truthy in
  `if`/`for`/`match` guards, short-circuit coercion, nominal/anonymous-union flow narrowing,
  `Error`-trait arm exhaustiveness). The `Truthy`-on-union crash above is the one real gap left in
  that area. The exponential match-guard bug and the qualified-variant-in-type-position gap it also
  listed are both fixed this session (see commit history).
- **ERRORS.md**: header said "Status: design. Nothing here is implemented" — badly stale. Verified
  live: `data X is A | B` sugar, `match`/`is`/destructuring, `error X(...)`, `provides`, `?`
  propagation, `catch`, `!`, the tagged-pointer union representation. `Type::Enum` is gone, folded
  into `Type::Union` exactly as the doc's "what this deletes" section wanted.
- **EMBEDDING.md**: listed `Result<T, E>` ↔ `T | E` marshalling as deferred ("ABI supports it, only
  the trait impl is missing") — actually implemented (`ToFrog for Result<T, E>`, `host.rs`), and
  the stdlib already depends on it for every fallible file/string function.
- **Modules**: this file used to list "Modules" as a bare, unannotated open item — actually fully
  implemented (imports, qualified/named, cycles, diamonds, cross-module structs/traits/shadowing;
  see `froglang-core/tests/programs/modules/`).
- **User-definable generics**: also previously listed here as blocking self-hosting — done, both
  generic functions and generic structs, with real monomorphization (`plans/TRAITS.md` Stage 3,
  `test_generics_stage2.rs`/`test_generics_stage3.rs`). This *unblocks* `Dict`/`Map` below as a
  pure stdlib task.
- **`mut xs = []; print(xs)` printing `<?>` placeholders**: no longer reproducible (tried the
  original repro plus two variants) — fixed silently at some point, undocumented.

### Newly done, 2026-09-06

- ~~**First-class functions.**~~ **Done, tier 1** — `plans/CLOSURES.md`, `tests/test_closures.rs`
  (50 tests), README's "First-class functions". A function can be passed as an argument, a
  lambda can capture enclosing `let` bindings, and a `func` can be nested. No closure object,
  function pointer, or indirect call was added: `TypeChecker::lower_function_values` hoists
  every lambda to a top-level declaration, turns each capture into a by-value parameter, and
  clones a higher-order callee per function it is passed, so codegen only ever sees direct
  calls. This also fixed two crash-on-valid-code bugs listed below — a nested `func` panicked
  with `no entry found for key`, and a function reading a top-level `let` with `unbound
  variable in codegen` — since both are the same missing feature (a free name becomes a
  parameter). Capture is by value and immutable by design; capturing a `mut` is rejected with
  the fix in the message. **Escaping** function values (returned, stored in a list/struct
  field, bound to a `mut`) remain rejected — that is tier 2, deliberately unbuilt.
- ~~**String interpolation.**~~ **Done** — `plans/INTERPOLATION.md`, `tests/test_interpolation.rs`,
  README's "String interpolation". Every `"..."` interpolates `${expr}`, holding any expression;
  a value formats exactly as `print` formats it (a `Str` raw, everything else via `repr`), so the
  three spellings of the notation can't drift. As predicted, this was cheap because `DATA.md`
  Stage 5's `repr` is a typed-AST desugar over *types*: it is a lexer change, a grammar rule, and
  one lowering, with codegen and the runtime untouched. Two things the prediction missed —
  `read` shares the parser, so **data** had to be kept non-interpolating (`Parser::parse_data`)
  or `read(repr(x)) == x` would break for any string containing `${`; and the raw-vs-quoted
  choice has to be made in `desugar_notation` rather than at lowering, because inside a generic
  body the piece's type is still an unresolved `TypeVar` (it printed `<"hi">` for `show("hi")`
  until it moved). Format specifiers and user-implementable `Show` are still open.
- ~~**`frog check` accepted programs `frog run` rejected.**~~ **Fixed** as part of the above:
  `check` ran only `check_and_lower`, never any post-lowering validation, so it printed a type
  for programs that then failed to compile. It now runs monomorphization and the function-value
  pass too.
- **Correction to this file and to README's "Up Next":** both led their usability section with
  *"Better error messages — errors still print as raw `Debug` output"*, called it the
  single highest-leverage item, and were **stale** — `plans/DATA.md` Stage 3 shipped the
  rustc-style renderer (`src/diagnostics.rs`, `render_span`), and errors have carried a
  filename, source line and caret since. The one place still printing a raw `Spanned<TypeError>`
  is `frog check`'s own two `println!`s in `main.rs`, which is a small, specific fix rather
  than a project-level priority.

### Newly done, 2026-09-09

- ~~**`Dict`/`Map`.**~~ **Done** — `["key": value]` literal syntax, `[:]` for empty
  (the bikesheded "Other Ideas" runner-up, one character instead of `Dict{...}`).
  `Dict<K, V>` is a builtin-boxed type (`FrogDict` in `runtime/gc.rs`, following `List`'s
  model, not `Range`'s), backed by a swappable `runtime::dict::DictBackend` — the default
  is `hashbrown::HashTable` — installed per-`FrogState` via `FrogStateBuilder::dict_backend`.
  A new structural `Trait::Hash`, deliberately narrow for now: `Int`/`Float`/`Bool`/`Str`
  keys only, not recursed into `List`/struct/union members, since there is no runtime
  polymorphic hashing or equality (`codegen::eq_value` is emitted per statically-known
  type) to hash a compound key with — widening this is real future work (synthesized
  per-`K` `__hash_K`/`__keyeq_K` functions), not a rule change. Full surface: `d[k]`
  (panics on a missing key, mirroring `xs[i]`), `.get(k)` → `V | KeyError`, `k in d`
  (O(1), not a value scan), `==` (structural, order-independent), `len`, truthiness,
  `d[k] = v` (insert-or-overwrite, COW-safe, nested paths work), `.keys()`/`.values()`
  (insertion order — no tombstones, so `0..len` already *is* that order), `for k in d`
  (desugars to `.keys()`), `.remove(k)` → `V | KeyError` (compacts, preserves order).
  `repr`, `read`, and `json.to_str`/`json.parse` (JSON object, `Str` keys only) all round-
  trip; `tests/test_dict.rs` (41 tests) plus extensions to `test_host_fns.rs`,
  `test_repr.rs`, `test_read.rs`. Along the way, fixed a real pre-existing gap in
  `TypeChecker::lower_expected`: it only tried `unify`ing an unresolved `TypeVar` when the
  *value's* type was the var, never when the *expected slot* was — invisible until `Dict`
  gave the checker its first "grow into an unconstrained slot via index-assignment" case
  (`mut d = [:]; d[k] = v`), since `List` has no analogous path (`xs[i] = v` requires `i`
  already in bounds). Not done: structural (non-scalar) keys, `Set`, and `Dict` in the
  "impls for generic types" gap below (`provides` on a generic builtin still errors).

### Near-term (usability + gaps most likely to bite real code) — all five done 2026-12-15

- ~~**`frog check`'s own diagnostics**~~ — `check`, `check --copies` and `build` share
  `load_program` in `main.rs`, which keeps the filename and source, so a type error renders
  with the same caret `run` prints (`test_build_cli.rs`).
- ~~**A real line-joining rule**~~ — the lexer keeps a bracket stack and emits no `Newline`
  while the innermost open bracket is `(` or `[` (Python's rule); a nested `{` restores them.
  Outside brackets, a newline after a binary operator joins, and so does one before `.` or
  `catch` (neither has a prefix rule, so a line starting with one can't be a statement). **A
  leading binary operator outside brackets does not join** — `-` is also negation, so `a` ⏎
  `-1` stays two statements; documented in README "Syntax". `#ann` attachment stays line-based
  inside field lists via `Lexer::joined_line` (`test_parser.rs`).
- ~~**Operators desugaring to member calls**~~ — `Num` gained optional members
  `add`/`sub`/`mul`/`div`/`neg`; a declared struct or nominal union implementing them gets the
  operators, rewritten into member calls after monomorphization (`desugar_operator_members`).
  Primitives keep the inline path. `Eq`/`Ord` overrides are not done (`plans/TRAITS.md` Stage 6).
- ~~**User `Show` and `Error.message`**~~ — a `show` body is how `print`/interpolation display a
  type at any depth; `repr` never uses it, so the `read(repr(x)) == x` law holds.
  `e.message()` works on every `Error` (user body, else display form) and the `!` abort uses it.
- ~~**Impls for generic types**~~ — members become generic `func`s over the type's binders and
  are monomorphized per use; standalone form `provides T for Box<A>`. A `Num`/`Show`/`Error`
  body on a generic type is still rejected.

### Path to a self-hosting compiler — updated gap list

- ~~User-definable generics~~ — **done**.
- ~~Modules~~ — **done**.
- ~~`Dict`/`Map`~~ — **done** (see "Newly done, 2026-09-09" above).
- ~~An AOT compile path — swap the Cranelift JIT for `cranelift-object`, link against the runtime.~~
  **done** (`plans/AOT.md`). `frog build prog.frog -o prog` emits a relocatable object from a
  `Codegen<ObjectModule>` (the same `Codegen` the JIT drives, now generic over `Module`) and links
  it against `libfroglang_core.a` with `cc`. String literals are relocated data objects (not baked
  pointers), GC stack maps are serialized and registered at load time (`FROG_GC_STRESS`-verified;
  both retired with the GC in 2026-11, `plans/AOT.md`),
  and a generated `main` runs the program for side effects via `frog_rt_main`, discarding the final
  value. Host functions link and run against an AOT `FrogCtx`. Whole-corpus JIT/AOT differential is
  green; the JIT path is behaviorally unchanged.
- Embedding API: struct and inline-union marshalling shipped 2026-09-10. Still open: boxed or
  wider nominal unions, `mut` parameters, generic host functions, and reading a struct/union out
  through `FrogValue` (`plans/EMBEDDING.md`, "What's deferred").
- **Superseded by `plans/SELFHOST.md`** (2026-09-16), which names the real gates: G1/G2
  (`args`, `exec`), then the emit-C backend. G6 there is moot since the GC removal.

### Perf backlog (deduplicated from this file + `RUNTIME.md`)

- Unbox variants *with* payloads — flatten into tag-plus-fields slots like structs already are,
  boxing only self-referential enums (`Tree`). `orders.frog` still allocates one `FrogVariant` per
  enum value.
- ~~Elide the COW mark when passing a list to a non-`mut` parameter~~ — **moot**: COW is gone
  (`plans/NOGC.md`). A borrowed parameter is not copied at all; `frog check --copies` reports the
  copies that remain.
- Small-leaf-function inlining — ~20% on `orders.frog` from hand-inlining two call sites.
- ~~Top-level `let` bindings aren't capturable from functions~~ — **fixed 2026-09-06** by the
  first-class-functions work above: a free name in a function body becomes a by-value parameter,
  which is real capture rather than the clean rejection this entry offered as the alternative.
  `life.frog`/`words.frog` no longer need to thread constants through as parameters, though
  neither has been rewritten to stop doing so.
- `#[frog_fn]`'s `Str` argument marshalling copies into an owned `String` per call
  (`__frog_shim_starts_with` is 14% of `benches/words.frog`); a `&str`-based ABI would remove it.
- `RUNTIME.md`'s open item: list-stride overhead is 7.5ns/elem vs. Rust's 2.6ns, unexplained —
  nobody has profiled why since the doc was written.
- **Moot since 2026-11** (COW no longer exists). Previously rejected, already measured
  (`RUNTIME.md`): eliding copy-on-write barriers entirely. Worth 0% on orders/life/words, ~1-10% on synthetic push/index-assign loops — not
  enough headroom to justify the analysis. Don't revisit without new measurements.

### `plans/TRAITS.md` — Stage 6/7 + Deferred (still accurate, doc self-audits well)

- Stage 6 (mostly done 2026-12-15): `Num` operators as members, user `Show`, `Error.message`,
  impls for generic types. Open: `Eq`/`Ord` overrides, built-in bodies on generic types.
- Stage 7 (untouched): capabilities (`provides`/`can`/`without` as implicit instances) — merges
  with `plans/CONCURRENCY.md` Stage 7.
- Deferred (by design, not urgency): associated types, blanket impls, higher-kinded parameters,
  `any Trait` boxed existentials, opt-out from structural traits, annotation-driven derives,
  trait members in `data` fields + variance, general trait inheritance (`trait A: B`).

### `plans/CONCURRENCY.md` — fully unimplemented, single largest remaining design surface

539 lines of staged design, zero corresponding code (verified: no `spawn`/`Scope`/fiber-switch/
`defer` anywhere in `froglang-core/src`). **Partly rewritten by `plans/NOGC.md`; see the note at
the top of `CONCURRENCY.md`.** Staged plan as originally written, in order: **Unwinding** (JIT frame unwind,
`defer`/`with`, panic-as-unwind) → **Fibers** (stack-switch trampoline, pooled stacks, per-task
shadow-stack registry) → **Scheduler and I/O** (run queue, timers, kqueue, swappable `Io` value,
deterministic test `Io`) → **Scopes** (`spawn`/`scope`, lexical-nesting-only) → **Supervisors**
(`Scope` library type, `all`/`collect`/`race`/`n_of`, `Deadline`/`Shield`/`Limit`) → **Regions**
(region-bound types, contagion, whole-program retention checking) → **Capabilities** (shared with
`TRAITS.md` Stage 7). ~~Cross-doc TODO: whether `Scope`/`Task(T)` need `Linear`~~ — settled by NOGC Q7: `Task<T>` is
dropped, and resources are `Linear` with `Abort`.

### `plans/DATA.md` — data notation/serialization: stages 0, 2, 3, 5, 6, 8 done; 1 half; 4, 7 open

(Corrected 2026-12-14: this heading said 4-8 were open, but `repr`/`read`, annotations and JSON
shipped 2026-09-03 to 09-06.) Stage 4 (`Sink`/`StrBuf`) is unblocked, since `Trait::Linear` (its
prerequisite) exists, but it is still unstarted. Stage 7 (host exposure) is open. Open question worth resolving before more code depends on it: whether
closing `project_list_aliasing_gap` (see `~/.claude` memory, or just: does a `List<T>` still alias
through a `mut` binding once index-assign exists) is a hard prerequisite for the repr/read
round-trip law, since `MUTABILITY.md` Stage 7/8 (COW, paths-as-places) may have already narrowed
or closed it without DATA.md's design being updated to reflect that. (Now moot: there is no
aliasing under unique ownership, so a `List<T>` cannot alias through a `mut` binding.)

### Open design questions worth resolving before more code depends on them

- **`plans/TRAITS.md`**: does `[Int]` survive as sugar for `List<Int>`? How much bound inference
  before requiring the bound be written? Do prelude operator traits admit user impls on user types
  (`data Vec2(...) provides Num`)? A display form for bounds on function types (`[~t2:Num] ->
  ~t2:Num` prints today, unreadable). "Instantiated from here" error chains for per-instantiation
  trait failures.
- **`plans/MUTABILITY.md`**: call-site marker spelling for a `mut` argument, `List` covariance,
  the large-struct flattening threshold, `mut` + UFCS composition, REPL `let`/`mut` persistence
  across entries.
- **`plans/DATA.md`**: which JSON stack is canonical for a value crossing the embedding boundary;
  default union tagging (external vs. internal); is `StrBuf` the same object as `Sink`, or does
  `Sink` come later as an abstraction over it.

---

Other Ideas
- tagged numeric literals, eg `14hr`, `33mi`, `12.34s`
    - lexer recognizes them, interpretation is up to libraries/user
    - perhaps it just desugars to creating a struct like `Tagged(tag='hr', val=14)`
    - built-in unit math / dimensional analysis is probably out of scope here
- similarly, native date/time syntax?

---

Methods — **decided**, see `plans/TRAITS.md` Part 1

- UFCS: `x.f(args)` resolves in a fixed order — a field of `x`, then a member of an impl for
  `typeof(x)`, then a free `func f` whose first parameter accepts `typeof(x)`
- `List.push(xs, x)` is rejected, as this note wanted. `xs.push(x)` and `s1.concat(s2)` work
- No overload on the first argument type: members are namespaced by their impl, so nothing
  collides. The OOP-ish and Go-style sketches below were both declined — a receiver cannot
  express `compare(a: Self, b: Self)` or `zero(): Self`, which are the two members that matter
  most for a language whose error story is trait-keyed
- The prefix form for a member is trait-qualified: `Ord.compare(a, b)`
- `mut` is not written on a dot-call receiver: `xs.push(x)`, not `mut xs.push(x)`. See the
  amendment at the end of `plans/MUTABILITY.md` §3

Declined sketches, kept for the record:

---

sketching JSON/etc serde

```
data Person(
    name: Str
    age: Int
    last_name: Str  #json:lastName
    email: Str?     // optional
)

let txt = '{"name": "Alice", "lastName": "Jones", "age": 42}'
// needs a generic argument in expression position here
let alice = json.parse[Person](txt)

let alice = json.parse(txt) as Person       // another way?
```

Intersects with reflection/meta-programming. You end up needing *some* facility for it, eventually
- Runtime reflection: more constrained, pays cost at runtime but you're likely not doing reflect in hot loops anyway
- Compile time (macros, comptime, etc): better runtime perf, can do more, costs compile time (which froglang wants to keep fast also), more footguns / surface area to do Weird Things

compile time: 
- `comptime` or `static` keyword or `$` sigil like `comptime if os == OSX`, `static if os == OSX`, `$if os == OSX` etc
- quote/unquote syntax, e.g. ` for quoting expressions and $ for unquote/splice/interpolate
- `macro` keyword for functions that run at compile time (after parse, before codegen), taking an AST and producing an AST

eg
```
macro adder(n: Int) {
    return `x -> x + $n`
}

let inc = adder(1)
// At macro expansion time, the AST is replaced with the equivalent of
// let inc = x -> x + 1

inc(2)  // 3
```

runtime:
- `reflect` or `meta` module that can be imported
```
import reflect

// example from above
data Person(
    name: Str
    age: Int
    last_name: Str  #json:lastName
    email: Str?     // optional
)

reflect.fields(Person)  // :: List[reflect.FieldInfo]
reflect.fields(Person)[2].annotations   // reflect.FieldAnnotation("json:lastName")

// psuedo
func to_json(d: T): Str = {
    let fields = []
    for f in reflect.fields(T) do {
        let field_name = if f.annotations[0].startswith("json:") then 
            f.annotations[0].split(":")[1]
        else f.name
        let field_val = reflect.get_field(d, field_name)        // ???
        fields.push('"${field_name}": ${field_val}')
    }
    // ...
}
```

how does Go work with struct field annotations?

---

QoL things
- Skip field/arg names when the variable has the same name as the field/arg:
```
data Person(name: Str, age: Int)
let name = "alice"
let age = 42
let alice = Person(name=name, age=age)      // long form
let alice2 = Person(name, age)  // short form

func foo(name: Str, age: Int) = ...
foo(name, age)      // works here too
```

- lambdas having `[param1, param2] -> e` syntax is an old holdover (at one time, `[]` was going to be tuple syntax)
    - should be `(param1, param2) -> e`
    - maybe `=>` actually to match JS, free up `->` for other uses


1. `{key=val}` for maps, `{thing1, thing2}` for sets (will want them eventually), and a different block syntax
    1a. `let result = do ... end` for blocks
    1b. `()` for blocks: `(expr)` is already grouping, which is a sort of degenerate case of blocks (a group with 1 element)
    1c. In unambiguous positions, e.g. `func foo(arg): Ret { ... }` we can still use curly braces (e.g. JS manages to do this)
2. `[key=val]` for maps, paralleling `[a, b, c]` for lists; a map is like a list with named instead of positional "arguments"
    2a. Then we don't have a dedicated literal for sets and have to do like `Set(a, b, c)` or something but maybe that's fine
    2b. This is a bit unusual syntax but does parallel struct constructors and fn calls, and has precedent in Lua

a fully consistent, unambiguous syntax would be like
- `{1, 2, 3}` for anonymous tuples, `{a=1, b=2}` for named tuples / anonymous structs, `Person{name="Alice", age=42}` for nominal structs
- `(x; y)` for blocks and grouping both (unambiguous with calls, `(` in prefix vs infix position)
- `[1, 2, 3]` for lists and `["apple"=1, "banana"=2]` (expression keys) for maps

... but I don't exactly like `Person{name="Alice", age=42}` for some reason (Python familiarity, perhaps)

---

Improvements to Ranges
- Range as a builtin type (Std prelude)
  - `data Range<T>(T, T)`
  - member functions for contains, iter, ...
  - `x .. y` syntax simply desugars to `Range(x, y)` (instead of materializing a List)
- That implies user-definable traits for 
  - Iterable (provides `next()`)
  - Container (provides `has()`, `len()`)
  - Builtin `for ... in` syntax uses Iterable, `x in y` operator uses Container
  - We still want the common case to be as performant as possible
- Range types (limited: only ints)
  - `let x: 0..256` for example
  - Subtyping: R <: S iff R.start >= S.start and R.end <= S.end
  - Probably don't attempt to widen via arithmetic, e.g. `func f(a: 0..3, b: 0..4) = a * b`, the return type isn't inferred `0..12`
    - Just widens to Int?
    - What languages do feature this, and what does e.g. Ada (one that I remember has range types) do?
  - Do not attempt to add generalized refinement types as a first step