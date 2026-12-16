# Compile-time code: `const`, reflection, and annotation consumers

Status: **design, nothing implemented.** Written 2026-12-15. Supersedes `plans/DATA.md`
§Reflection (whose stated blocker, TRAITS.md stages 2–3, has shipped) and completes DATA.md
stage 6, whose annotations are validated and then discarded. Uses the syntax in `plans/SYNTAX.md`
(`type`, `=>`, braces, `implements`).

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
