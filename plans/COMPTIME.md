# Compile-time code: `const`, reflection, and annotation consumers

Status: **§9 stages 1–4 and 6 implemented (2026-12-16 – 12-18); stage 5 (consumers) open.**
See §10–§12 for what was built
and where it differs from the design below. Written 2026-12-15. Supersedes `plans/DATA.md`
§Reflection (whose stated blocker, TRAITS.md stages 2–3, has shipped) and completes DATA.md
stage 6, whose annotations are validated and then discarded. Uses the syntax in `plans/SYNTAX.md`
(`type`, `=>`, braces, `is`, `when`).

**Goal:** one consistent model for compile-time work that lets a *library* written in froglang
do what only the compiler can do today. The motivating consumers are:

- a lightweight SQLite library (not an ORM): `CREATE TABLE`/`INSERT`/row mapping driven by a
  type's fields and `#primary_key`/`#column(…)`;
- an agent harness: functions marked `#tool(description = …)` get a JSON schema and a dispatch
  table, with no hand-written registry;
- `Show`/`Eq`/`Ord`/JSON as prelude froglang (TRAITS.md stage 6) instead of Rust in `codegen/`
  and `typeck.rs`.

---

## 1. Inventory: what exists today

There is no user-facing compile-time syntax beyond annotations and literal defaults. Everything
else is implicit and type-directed.

| Mechanism | What it does | Where |
| --- | --- | --- |
| Monomorphization | `<T: Bound>` generics specialized per instantiation; trait calls resolved statically; default bodies specialized per impl | TRAITS.md stage 3 |
| Defunctionalization | Function values exist only at compile time; a higher-order callee is cloned per function passed in | `lower_function_values` |
| Return-type direction | The expected type selects code: `read(s): T`, `json.parse(s): T`, `zero(): Self` | `lower_read`, `lower_json_parse` |
| Hardcoded derives | `print_value` (codegen); `desugar_struct_eq` (AST); `repr`/`json.to_str` (typed-AST fragment swap, `desugar_notation`); `read`/`json.parse` builders; derived `abort` for types `Linear` by containment | DATA.md calls this "compile-time reflection, hardcoded" |
| Desugars | `?`/`!`/`catch` → `match`; `Truthy` → per-member tag dispatch | `lower_try`, `coerce_truthy` |
| Constants | `ConstValue`: literals and unary `-` only, for struct-field defaults and annotation arguments | `typeck.rs`, `enum ConstValue` |
| Annotations | `annotation` declarations; `#name(args)` typed and validated, **then discarded** | `strip_and_validate_annotations` |
| Built-in annotation | `#deny(implicit-copy)`: special-cased, undeclared, argument isn't an identifier | `validate_deny` |
| Magic namespaces | `json.` recognized by the call's shape when `json` isn't shadowed; `Trait.member(x)` prefix form | `lower_call` |
| Order independence | Two-pass hoisting of types, annotations, trait names; imports are literal paths | |
| Rust side | `#[frog_fn]`, `#[derive(FrogData/FrogUnion)]`, cargo feature `json_simd`, `builder().prelude(src)` | `froglang-macros`, `host.rs` |

**Not present:** `const` declarations, compile-time function evaluation, conditional
compilation, user-level reflection, macros, static assertions, `#test`.

**Planned elsewhere, folded in here:** DATA.md's `reflect.fields(T)` with loops unrolled during
monomorphization (Zig's `@typeInfo` + `inline for`, explicitly no macros or quoting); TRAITS.md
stage 6's derives as prelude code; DATA.md stage 6's leftover placements (parameters, whole
variants); NOGC.md's module-level `#deny`. DATA.md stage 7 (host exposure, `state.data_decls()`)
stays a separate, cheaper path for Rust-side consumers. It reads the same annotation table this
doc introduces.

**Stale:** DESIGN.md's `Scope(errors=#collect)` uses `#` as a symbol literal. CONCURRENCY.md
already replaced it with `Scope(all)`; delete it so `#` means only "annotation".

## 2. Inconsistencies this fixes

1. **Two mechanisms for one job.** `json.parse`/`read` are compiler intrinsics chosen by the
   expected type. With reflection they become library functions, and return-type direction stays
   as the ordinary generic-inference rule it already is for `zero(): Self`.
2. **`#deny` is a second annotation system.** It becomes a prelude declaration (§5).
3. **Annotation arguments can't name a constant**, because nothing declares one.
4. **Magic namespaces multiply** (`json.` today, `reflect.` planned). Both become prelude
   modules.
5. **Nothing reads annotations.** Validation without a consumer is wasted work, and the one
   consumer (the compiler) doesn't follow its own rules.

---

## 3. The model: expansion vs. evaluation

Two different kinds of compile-time work:

- **Expansion** happens during monomorphization: unroll a loop, select a branch, resolve a field
  access statically. It's total and cheap, and needs no interpreter. Almost all the value is
  here.
- **Evaluation** computes values at compile time. Keep it tiny: literals, operators and other
  constants, with **no function calls** to start with. Grow it only for a concrete case.

There is no compile-time I/O, no AST quoting, no `macro` keyword, and no new evaluator.

### `const` is the one compile-time keyword

It sits beside `let` and `mut`: `mut` binds something mutable, `const` binds something known at
compile time.

```frog
const PREFIX = "app_"                    // evaluation: literals + operators over consts
const LIMIT = 10 * 1024

const for f in fields(T) { … }           // expansion: unrolled once per field
const if T is Int { … } else { … }      // expansion: only the chosen branch is type-checked
```

- **`const` declarations** are allowed at module top level and in function bodies. They can be
  used anywhere a value can, and anywhere a `ConstValue` is required (field defaults, annotation
  arguments): `#column(PREFIX + "id")`.
- **`const for x in E { body }`** requires `E` to be a const list. The body is instantiated once
  per element, with `x` bound as a const. It's a statement producing `None`; use `mut`
  accumulators inside it. `const for … do expr` is the single-expression form, and there is no
  `const` comprehension (yet).
- **`const if C { … } else { … }`** requires `C` to be a const `Bool`. Unselected branches are
  parsed but **not type-checked**; that's what lets one body handle `Int` and `Str` fields
  differently. Both branches must still parse and resolve names.
- **Errors inside expanded code** name the expansion: *"in `insert<Person>`, expansion for field
  `age`: …"*, with the span pointing at the source line inside the loop. Without this, debugging
  is miserable. It's a requirement, not a polish item.

### Where expansion happens

In the existing monomorphization pass. A generic function's `const for`/`const if` are expanded
per instantiation, after type arguments are known and before lowering. A non-generic function
expands once. That's why reflection needed TRAITS.md stages 2–3, and why it's now unblocked.

## 4. Reflection

The reflection functions live in a prelude module (`reflect`, imported implicitly; the names below
are unqualified for brevity). Each returns a **const list of descriptors**, usable only in const
contexts.

```frog
fields(T): List<Field>               // struct fields, declared order; for a union variant,
                                     // common fields then its own
variants(T): List<Variant>           // members of a nominal union (`type S is A | B`)
functions(module, #ann): List<Func>  // functions in `module` carrying `#ann`
```

| Descriptor member | Const value |
| --- | --- |
| `T.name`, `T.has(#a)`, `T.annotation(#a)` | a type in const context: its declared name and its own annotations |
| `f.name` | `Str` |
| `f.type` | the field's type: usable in **type positions** and `const if f.type is …` |
| `f.annotation(#a)` | `a?`: the typed annotation value, or `none` |
| `f.has(#a)` | `Bool` |
| `f.default` | the default's `ConstValue`, or `none` |
| `v.name`, `v.type`, `fields(v.type)` | a variant's name and its struct type |
| `g.name`, `g.params`, `g.returns` | a function's name, parameter descriptors, return type |
| `g(args)` | a **direct call** to that function |

Value access is static:

```frog
row.[f]          // static field access; f must be const. Typed as f.type
```

**`#name` in expression position always refers to an annotation**, so annotation names keep
their own flat, dotted namespace (`#db.model`) without colliding with values or types.

**Types as const values, and only that.** Inside a const context, `f.type` and `T` can appear in
type positions (`json.parse(s): f.type`) and in `const if … is …`. They are never runtime values,
can't be stored, and have no `Type` value type outside const contexts. This is the smallest
version of "types as values" that covers the consumers below. Revisit if it proves too narrow.

**Function descriptors fit defunctionalization exactly.** `g` is a compile-time entity, so
`g(args)` is a direct call: a tool registry needs no escaping closures, function pointers or
`dyn`. froglang's rule that "the compiler must be able to name the callee" is satisfied by
construction.

**`functions` is scoped to a module, never the whole program.** `tools.functions(#tool)` (with
`import "./tools.frog" as tools`) is deterministic, needs no link-time collection, and behaves
the same in the REPL. A whole-program form would make a function's meaning depend on files it
never mentions.

## 5. Annotations, completed

- **Storage.** Validated annotations are kept as `ConstValue`s on their declaration (type, field,
  variant, function, parameter) in one table. Reflection reads it, and so does DATA.md stage 7's
  host API.
- **Placement.** Add whole-variant (`#a Circle(…)`) and parameter (`func f(#a x: Int)`, plus the
  trailing form) annotations, which DATA.md stage 6 deferred. `#target(…)` restrictions stay
  deferred: a consumer that sees an annotation it can't use should raise its own error.
- **Arguments are const expressions,** not just literals. `ConstValue` widens to cover `List` and
  values of fieldless union variants, so an annotation can take an enum-like argument.
- **`#deny` is ordinary.** It becomes `annotation deny(lints: List<Lint>)` in the prelude, with
  `type Lint is implicit_copy() | …`. It's validated like any other annotation, and the compiler
  reads it from the table. `#deny(implicit-copy)` is renamed to `#deny(implicit_copy)`. Module-level
  `#deny` (NOGC.md) falls out of placement.
- **The compiler consumes only prelude-declared annotations, through the same table.** No
  annotation gets a private code path again.

## 6. Derives

DESIGN.md's rule stands: **structural derives are automatic, with no `#[derive(…)]`.** What
changes is who writes them. `Show`, `Eq`, `Ord`, `json.to_str`/`json.parse` and `repr`/`read`
become prelude functions written with `const for`/`const if`. Annotations *configure* them:

```frog
type Person(
    id: Int          #primary_key
    first: Str       #json("firstName")
    email: Str?      #json(skip)
)
```

`#json("firstName")` finally takes effect because the JSON library reads it. Union tagging also
becomes a library choice: `#json(tag = "type")` on a union gives the internally tagged
`{"type": "text", …}` that LLM APIs use, next to today's externally tagged default.

**Order of migration:** don't rewrite the Rust derives first. Build the mechanism, write the new
consumers (SQLite, tools) against it, then port `json` (it has a property-tested law, so a
regression is caught immediately), then `repr`/`read`, then `Show`/`Eq`/`Ord`. Keep
`print_value` (the diagnostic tier, DATA.md) in Rust: it's the debugging escape hatch and
shouldn't depend on the thing being debugged.

**Performance:** the generated code is the same shape as today's Rust-emitted walks (unrolled,
static field access, no descriptors at runtime). Compile time grows with expansion size; measure
it on `benches/` before and after porting `json`.

---

## 7. Worked examples

### SQLite: insert and create

```frog
annotation table(name: Str)
annotation column(name: Str)
annotation primary_key

func table_name<T>(): Str =
    const if T.has(#table) then T.annotation(#table).name else T.name.to_lower()

func column_name(const f: Field): Str =
    const if f.has(#column) then f.annotation(#column).name else f.name

func insert<T>(mut db: Db, row: T): Int | DbError {
    mut cols: List<Str> = []
    mut vals: List<SqlValue> = []
    const for f in fields(T) {
        const if not f.has(#primary_key) {
            cols.push(column_name(f))
            vals.push(SqlValue.from(row.[f]))
        }
    }
    let marks = [for _ in vals do "?"].join(", ")
    db.exec("INSERT INTO ${table_name<T>()} (${cols.join(", ")}) VALUES (${marks})", vals)
}

func query<T>(mut db: Db, sql: Str, params: List<SqlValue>): List<T> | DbError {
    mut out: List<T> = []
    for r in db.rows(sql, params)? {
        out.push(T(const for f in fields(T) do f.name = r.get(column_name(f))?: f.type))
    }
    out
}
```

`Db` is a `Linear` handle around a host function (`#[frog_fn]` over rusqlite). `SqlValue` is
`type SqlValue is Null() | I(Int) | F(Float) | S(Str)`, with `SqlValue.from` a generic over the
field type using `const if`.

Two new things appear here that §3–4 don't yet cover:

- **`const f: Field` parameters.** A function taking a descriptor must be instantiated per
  argument, the same way defunctionalization clones per function argument. Proposed: a `const`
  parameter is a compile-time parameter, monomorphized like a type parameter. Zig's `comptime`
  parameters, which CLOSURES.md already cites.
- **`const for` inside an argument list** (`T(… f.name = …)`) builds a call's named arguments.
  This is a genuinely new expansion position. The alternative is a reflective constructor
  `construct<T>(…)`. **Open:** pick one before implementing.

### Agent tools

```frog
// tools.frog
annotation tool(description: Str)
annotation describe(text: Str)

type ReadArgs(path: Str #describe("file to read, relative to the workspace"))

#tool("Read a text file")
func read(args: ReadArgs): Str | ErrMsg can Fs = read_file(args.path)
```

```frog
// harness.frog
import "./tools.frog" as tools

func schema<T>(): Dict<Str, Json> {
    mut props: Dict<Str, Json> = {}
    const for f in fields(T) {
        props[f.name] = {
            "type": json_type<f.type>(),
            "description": const if f.has(#describe) then f.annotation(#describe).text else "",
        }
    }
    {"type": "object", "properties": props}
}

func tool_specs(): List<Dict<Str, Json>> {
    mut out = []
    const for g in tools.functions(#tool) {
        out.push({"name": g.name, "description": g.annotation(#tool).description,
                  "input_schema": schema<g.params[0].type>()})
    }
    out
}

func dispatch(name: Str, input: Str): Str | ToolError can Fs {
    const for g in tools.functions(#tool) {
        if name == g.name then return json.to_str(g(json.parse(input)?)?)
    }
    ToolError(msg = "unknown tool ${name}")
}

// the harness runs tools inside a narrowed authority (NOGC.md §3.4)
with Fs(read_only = "/workspace"), without Net { dispatch(call.name, call.input) }
```

v1 convention: a tool takes one argument struct. That makes schema generation `fields` over one
type and decoding a single `json.parse`. `Json` (a dynamic JSON value: `Null | Bool | Num | Str
| List<Json> | Dict<Str, Json>`) is needed for tool inputs whose shape isn't known statically, and
for building schemas. It's an ordinary recursive union in the prelude, not a compiler feature.

---

## 8. Open questions

**Decisions (2026-12-16):**

- **Q1 → `construct<T>(…)`.** No `const for` in ordinary argument lists; a reflective
  constructor carries the per-field values.
- **Q2/Q6 → everything compile-time goes in `<…>`.** Descriptors are type-level arguments
  (`column_name<f>()`), not a new `const` parameter kind; explicit type arguments are spelled
  `schema<ReadArgs>()`, and the parser disambiguates `<` after a callee name.
- **Expansion re-checks per instantiation.** Generic bodies are normally type-checked once
  against abstract binders and the *typed* tree is cloned per instantiation. A function that uses
  `const if`/`const for`/reflection instead keeps its untyped AST as a template, and each
  instantiation is expanded and type-checked from scratch (Zig-style). Such functions need fully
  explicit signatures. Every other generic keeps the check-once path.
- **Scope of the first implementation:** §9 stages 1–3, then review.


1. **Constructing values reflectively:** `const for` in argument position, or `construct<T>`
   (§7)?
2. **`const` parameters:** are they a new parameter kind, or do descriptors become type-level
   arguments (`column_name<f>()`)? The latter reuses monomorphization unchanged but puts a value
   in angle brackets.
3. **Recursion in expansion.** `Show<Tree>` expands `Show<Tree>` again. It must become a call to
   the instantiated function, not further inlining. That's the same rule monomorphization already
   follows, but `const for` must not unroll *through* calls.
4. **Code size.** Per-type and per-descriptor instantiation multiplies. Add a size report next to
   `frog check --copies`?
5. **REPL:** a new `#tool` function defined in a later REPL entry isn't seen by a `dispatch` that
   was already instantiated. Module scoping makes this rare (tools live in files), but document it.
6. **Explicit type arguments at call sites** (`schema<ReadArgs>()`, `json_type<f.type>()`) are
   assumed above. Verify the parser accepts `<…>` on a call, or decide the spelling.

## 9. Order of work

1. Annotation table, new placements (variant, parameter), `#deny` as a prelude declaration.
   *(DATA.md stage 7's host exposure can ship from the same table.)*
2. `const` declarations; `ConstValue` widened (operators, lists, fieldless variants).
3. `const if` / `const for` expansion in monomorphization, `fields`/`variants`, `row.[f]`,
   expansion-aware errors.
4. `functions(module, #ann)` and descriptor calls; `const` parameters (resolve open question 2
   first).
5. Consumers: the `Json` prelude type, a SQLite library, the tool harness.
6. Port `json` to prelude code, then `repr`/`read`, then `Show`/`Eq`/`Ord`.

---

## 10. Implementation notes (stages 1–3, 2026-12-16)

Tests: `froglang-core/tests/test_comptime.rs`. Everything is in `typeck.rs` unless noted.

**Syntax.** `plans/SYNTAX.md` is not implemented, so the forms are spelled in today's syntax:
`data` (not `type`), `const if C then A else B`, `const for x in E (if C) do body`. An `else if`
chained onto a `const if` is const too. Explicit type arguments are `f<T>(...)`: `<` after a name
is parsed speculatively (`Grammar::try_type_args`) and kept only when `<` touches the name (no
whitespace), a complete type list follows, and `>` touches the `(`, so `a < b` and
`[a < b, c > (a)]` stay comparisons (`f<T>(x)` must be written tight). `x.annotation(#a)` parses although
`annotation` is a keyword.

**Stage 1: annotation table.** `AnnotationTarget` (type, field, variant, function, parameter,
other statement) → `Vec<AnnotationValue>` (name and every field's `ConstValue`, defaults filled
in), read through `TypeChecker::annotations_on` / `annotation_table`. Top-level functions are keyed
by bare name (a redeclaration replaces them); a function declared in a nested block is keyed by its
span (`Statement`), so it never clobbers a same-named top-level function. In an imported module a
bare-Bool shorthand (`#json(skip)`) is matched by its source spelling. Uses are collected while a
block's declarations are hoisted and validated once every `data` and `annotation` declaration of
the block is known (`hoist_declarations`), so an annotation field may be typed by a union
declared beside it. Field owners use `struct_templates` keys (`Shape.Circle` for a variant's
fields, common fields included). A redeclared function (REPL) replaces its entries; a failed entry
rolls them back.
- Placements added: whole variant (leading only: `#a Circle(...)`) and parameter (leading and
  trailing), including trait and impl member parameters (keyed `Trait.member` / `Type.member`).
- `ConstValue` covers lists and fieldless variants. Sugar: an annotation whose only field is a
  list takes its elements positionally (`#deny(implicit_copy)` ≡ `#deny(lints = [implicit_copy])`).
- `#deny` is declared in a compiler prelude (`COMPILER_PRELUDE`: `data Lint is implicit_copy`,
  `annotation deny(lints: List<Lint>)`) seeded into every checker, and read back from the table.
  The dashed spelling gets a "did you mean `implicit_copy`?" error.
- Annotation arguments are module-rewritten like other expressions, and an annotation from another
  module can be used qualified (`#db.table` with `import "./db.frog" as db`). That was not
  possible before.
- **Not done:** module-level `#deny`. §5 says it "falls out of placement", but no module
  placement syntax is defined (and spans still carry no file, NOGC.md's original blocker). Host
  exposure (`state.data_decls()`) wasn't added; the table is public on `FrogState::tc`.

**Stage 2: `const`.** `const NAME (: T)? = expr`, at top level or in a block, is
`Mutability::Const` on an ordinary `Assign`, so modules import and mangle it like any top-level
name. A const has no storage: its value lives on its scope binding (`Binding::constant`), and a
reference inlines it. The binding still shadows and is shadowed lexically like a `let`. A
block's consts are hoisted and evaluated on first use (cycles are an error), so field defaults
and annotation arguments can name one declared later. Evaluation (`eval_const`) covers literals,
lists, consts, fieldless variants, unary `-`/`not`, arithmetic with runtime promotion, comparisons,
`and`/`or`, `Str`/`List` `+`, and interpolation. Overflow and division by zero are compile errors.
There are no function calls.

**Stage 3: expansion and reflection.**
- **Templates** (decided in §8): a generic `func` with declared `<T>` whose body uses `const
  if`/`const for`, `.[f]`, `#a`, explicit type arguments, or a binder as a value
  (`is_comptime_template`) is not lowered at its declaration. Its declared signature, which must
  be fully annotated, is bound as a scheme, and its untyped declaration is kept with a snapshot of
  the scope (froglang is declare-before-use). Each call instantiates it eagerly: binders are read
  off the instantiated signature, or taken from explicit type arguments (needed when a binder
  appears in no parameter, e.g. `table_name<T>()`). The body is then lowered under a mangled name
  with each binder bound to its concrete type, and spliced into the entry by `monomorphize_generics`.
  Instances are cached per (template, types) across entries. The cache entry is claimed before the
  body is lowered, so recursion calls the instance (§8 Q3). Other generics keep the check-once
  path, and also accept explicit type arguments now.
- Consequences: a template can only be called directly, not passed as a value. Its type arguments
  must be known at the call, so a template can't be called from an ordinary generic function at
  an abstract `T`; only from another template or a concrete call site.
- **Non-generic code** expands inline (`const for f in fields(Person)` at top level or in an
  ordinary function), since every input is already known.
- `const if` lowers only the chosen branch. **Deviation:** unselected branches are parsed but not
  name-resolved (§3 asks for both), since there is no separate resolution pass to run them
  through.
- `const for` lowers its body once per element, each in its own scope with the variable bound as a
  const. Its value is `none`.
- Reflection: `fields(T)`, `variants(T)` (unless a user binding shadows the name),
  `x.has(#a)`, `x.annotation(#a)` (`none` when absent; reading a member of that `none` is an
  error), and the descriptor members of §4: `T.name`, `f.name`, `f.type`, `f.default`,
  `v.name`, `v.type`. Names are the declared ones, without module prefixes.
- `T is P` in a constant is a subtype test. A bare generic name (`f.type is List`) tests the
  constructor.
- Types and descriptors exist only in const contexts. A const-rooted field access or reflection
  call in value position is evaluated and inlined if the result has a runtime value (`f.name`).
  Otherwise it's an error. `f.type`/`T` work in type positions, including type arguments
  (`show<f.type>(x.[f])`).
- Errors name the expansion and point at the line inside the loop: *"in `total<P>`, expansion
  for field `s`: ..."*.
- **Not done in stage 3:** `construct<T>(...)`, descriptor-valued type arguments
  (`column_name<f>()`), `functions(module, #ann)` and descriptor calls (all stage 4, below), the
  code-size report (§8 Q4), and the `benches/` measurement (§6), which belongs with porting `json`.

## 11. Implementation notes (stage 4, 2026-12-17)

Tests: the stage-4 section of `froglang-core/tests/test_comptime.rs`.

- **`functions`.** `functions(#a)` lists the functions of the module it's written in;
  `functions(m, #a)` and `m.functions(#a)` list those of an import alias `m`. All three give the
  top-level `func`s carrying `#a`, in declaration order (`TypeChecker::declared_functions`).
  `frontend::modules` makes this work by rewriting an alias used as a value into its module's
  declaration prefix (`__mod3__`), which the checker reads as `ConstValue::Module`. Inside a
  module, it also adds that prefix to a one-argument `functions(#a)`.
  - A listed function declared *after* the expansion point is an error, not silently skipped:
    froglang is declare-before-use, and a registry that quietly misses a tool would be worse.
  - A template sees the functions declared before the template itself (its scope is the
    declaration's).
- **Function descriptors** (`ConstValue::Func`): `g.name`, `g.params` (parameter descriptors
  with `.name`, `.type`, `.has`/`.annotation`), `g.returns`, `g.has(#a)`/`g.annotation(#a)`.
  `g(args)` is rewritten into a direct call by name, so defunctionalization sees an ordinary
  call. Constant lists can be indexed (`g.params[0]`).
- **Descriptor paths in types.** A type position accepts an indexed path rooted at a constant:
  `schema<g.params[0].type>()`, `let r: g.returns = g(x)`. The type grammar accepts `[N]` only
  touching a dotted name.
- **Descriptors as type-level arguments** (§8 Q2): `column_name<f>()` passes the field
  descriptor `f`. Inside the template instance `f` is a `const` binding instead of a type.
  Instances are cached per descriptor identity, as for types. Passing a descriptor to an
  ordinary (non-template) generic is an error.
- **`construct<T>(f -> value)`** (§8 Q1): `value` is expanded once per field of `T` with `f`
  bound to the field descriptor, and the results become the constructor's arguments. `T` may be
  a struct (generic ones too, at concrete arguments) or a union variant (`Shape.Circle`, typed
  as the union like any variant constructor). It's an expansion, not a closure, so `?` and
  `return` in `value` act on the enclosing function. That is what `query<T>` in §7 needs:
  `construct<T>(f -> r.get(column_name<f>())?)`.

## 12. Implementation notes (stage 6, 2026-12-18)

Tests: the stage-6 section of `froglang-core/tests/test_comptime.rs`, plus the existing JSON
suites (`test_json.rs`, `test_notation_law.rs`) unchanged.

- **The compiler prelude.** `froglang-core/src/frontend/prelude.frog` is compiled into the
  binary. Its `annotation`/`data` declarations are ordinary, so user code can name `Json`,
  `#json` and `#deny`. Every `func` in it is a template; the templates share one scope, which
  also holds the runtime leaves (`frog_json_*`, `__json_str`, `__str_join`, …). They are
  instantiated on demand by `TypeChecker::prelude_call`. `json` is now a reserved annotation
  name.
- **Late instances.** `json.to_str`/`json.parse` are desugared after monomorphization, so the
  instances they request are spliced in by `TypeChecker::splice_late_instances`, which runs in
  `pipeline.rs` after `desugar_notation`.
- **What JSON gained by the move:**
  - `#json("wireName")`, `#json(skip)` (the field's default is used on read), and
    `#json(tag = "type")` (internally tagged unions; positional variants are rejected with
    `compile_error`).
  - Recursive types serialize and parse. The old builders rejected them.
  - A dynamic `Json` document type.
  - About 600 lines of Rust builders (`build_json*`, `build_read_json*`) deleted.
- **Language additions the port needed:**
  - Union-to-union widening.
  - `T.kind`/`args`/`members`/`positional`/`union`/`is_variant` and `f.index`/`f.positional`.
  - A member descriptor in an `is` pattern.
  - Forward-referencing and mutually recursive templates.
  - `compile_error("msg")`.
  - A single positional annotation argument fills the first field.
  - Explicit-union type arguments widen the call's arguments.
- **Fixed on the way:** `None == None` compared false in codegen (`f() == none`).
- **Compile time** (`benches/pipeline.rs`, `front_end` group = type check + every lowering pass,
  no codegen; `json` case new): unchanged — json 2.52 ms → 2.49 ms, fib/structs/orders within
  ±5%. `end_to_end/json` is ~5.5% slower (53.4 → 56.3 ms): the template-generated code costs a
  little more to compile or run than the hand-built trees did. Loading the prelude adds no
  measurable cost to programs that don't use JSON.

### `repr`/`read`, `Show`, `Eq`

Tests: the "stage 6: repr/read/Eq" section of `test_comptime.rs`, plus the existing notation
suites (`test_repr.rs`, `test_read.rs`, `test_interpolation.rs`, `test_union_eq.rs`,
`test_notation_law.rs`).

- **`repr`, interpolation and `message`** are one template, `__fmt<M, T>`. `M` is a marker
  variant (`__Notation.as_repr` / `as_display` / `as_message`) that selects the mode:
  - canonical `repr` never calls user code;
  - display calls a type's own `Show.show`;
  - message asks the value itself (or each member of a union of errors) for its
    `Error.message`, and displays everything inside it.

  User bodies are reached through `__user_show(x)` / `__user_message(x)`, guarded by the new
  descriptor members `T.has_show` / `T.has_message`. `desugar_notation` keeps the one
  interpolation rule that isn't per type: a `Str` directly in `"${s}"` is inserted raw.
- **`read`** is `__read<T>`, `json.parse`'s twin over `runtime::read`'s accessors. `lower_read`
  keeps the frame (open, sticky-error check, `ReadError`), and its ambiguity check now walks
  every nested union (`check_unions_deep`, shared with JSON).
- **`Eq`**: `==`/`!=` on a struct, list, dict, range or union stays a `Binary` through
  lowering. `desugar_notation` then rewrites it into `__eq<T>(a, b)`, so generic code compares
  at its instantiated type. Scalars still compare in codegen. Codegen's `eq_*` helpers remain
  for `x in xs`. `desugar_struct_eq` and `check_comparable` are gone.
- **`Ord` has nothing to port.** `<` is defined only on `Int`/`Float`/`Str`; there is no
  structural `Ord` derive. Adding one would be a new feature (a `__cmp<T>` template in the same
  style), not a port.
- **Recursive types** now have `repr`, `read`, interpolation and `==`; the
  `check_no_recursive_union` bans on those are lifted. `print` still rejects them: it stays
  codegen's own `print_value` (§6: the diagnostic tier shouldn't depend on the thing being
  debugged).
- **Reader fallbacks.** After a mismatch, a union reader used to read its last (JSON: first)
  variant off the bad node to get a placeholder. For a recursive type that never terminates.
  The fallback is now `__zero<T>()`, which builds a value without reading anything.
  `T.zero_member` picks a union member that can be built without a value of the union itself.
  Lists and dicts are empty, so they break cycles.
- **Fixed on the way** (pre-existing, `codegen::compile_widen`): a variant constructor retyped
  to its exact variant and then widened into its own *boxed* nominal union (every recursive
  union is boxed) was boxed with the sorted member position. `is` tests the declaration index,
  so `t is Branch` failed whenever the two orders differed (`data Tree is Leaf | Branch(...)`).
  It now boxes exactly as `compile_variant_init` does.
- **Deleted:** `build_repr*`, `build_read*`, `build_struct_eq`, `NotationMode`, about 900
  lines.
- **Compile time** (`front_end` and `end_to_end` groups, json/orders/structs/strings/tree,
  against the json-port commit): every case is within ±4%. `tree` is the only regression, at
  +3–4%.
