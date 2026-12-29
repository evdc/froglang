# Syntax revision: `type`, `=>`, `is`, braces, `when`

Status: **design, nothing implemented.** Written 2026-12-15, revised 2026-12-17. Companion to
`plans/COMPTIME.md`, which settles the compile-time half of the same revision.

froglang is unreleased, so this is a breaking change across the board. Every `.frog` file in the
tree (tests, benches, examples) is migrated in the same change. Nothing here is gated behind
compatibility.

| # | Change | Status |
| --- | --- | --- |
| 1 | `data` → `type`; `=` declares aliases, refinements and variants | proposed |
| 2 | `=>` for lambdas and function types; `(e) =>` in `catch` | proposed |
| 3 | `is` for trait conformance, `extend T is Trait { … }` for standalone impls; `provides` kept only for what a `with` context grants | proposed |
| 4 | `{ … }` is a map literal; blocks exist only in *body slots* | **decided** (braces for maps) |
| 5 | No records or record types | **decided** |
| 6 | Table projections deferred; if built, spelled `people.{name, age}` | **decided** |
| 7 | `match` → `when`; `is` on every arm; literal, range and trait arms; `when { … }` with no subject | **decided** |

**Design constraint for all of it: spend the novelty budget on semantics, not syntax.** froglang
already asks users to learn mutable value semantics without a GC, inferred borrow/consume,
`Linear`, unions instead of wrapper types, closures that can't escape, capabilities and `const`
expansion. Syntax should sit near the middle of TypeScript, Kotlin, Rust and Swift, and depart
from them only where a departure buys real expressiveness or consistency. A practical test: an
agent that knows those languages should be able to write correct froglang from a short skill doc
that lists only the differences (see "Skill-doc summary" at the end).

---

## 1. `type`

One declaration keyword. What follows the name tells you which kind of declaration it is:

```frog
type Point(x: Int, y: Int)                    // ( … )  nominal struct
type Point3(x: Int, y: Int, z: Int) is Eq     // is     conformance (§3)

type Shape =                                   // =      a set of values; `Name(…)` alternatives
    | Circle(r: Float)                         //        declare new nominal variants
    | Rect(w: Float, h: Float)
    | Empty()

type Tok = Int | Eof()                         // mixed: existing Int plus new variant Tok.Eof
type Result = Int | ParseError                 // pure alias: no new variants
type Address = Str                             // alias
type Digit = 0..=9                             // refinement of Int

error ParseError(msg: Str)                     // shorthand for: type ParseError(msg: Str) is Error
```

**The rule for `=`: the right-hand side is a type expression and denotes a set of values.** In
that expression:

- an alternative written with a field list, `Name(…)` (including `Name()`), **declares** a new
  nominal variant, qualified as `Shape.Circle`;
- a bare name **refers** to an existing type.

So `type R = Int | ParseError` is an alias and `type Shape = | Circle(…) | …` declares variants.
A fieldless variant must be written `Empty()` at the declaration, as it is today (`Blank()` in the
JSON tests), otherwise `type S = Empty` would silently become an alias or an "unknown type" error.
A leading `|` is allowed so multi-line unions line up. This replaces today's
`data Shape is Circle(…) | …`; `is` in a declaration now means conformance only (§3).

- **Refinements are subtypes, not aliases.** `Digit ≤ Int`, so widening is free. Narrowing is
  `x is Digit` (flow-narrowed like any union member) or the fallible constructor
  `Digit(x): Digit | RangeError`. Both fit errors-as-values.
- **Ranges in type position use the same operators as in expressions.** `0..9` is half-open
  there too, so digits are `0..=9`. Two meanings for one operator would be a trap. (`..=` is new
  in both positions.)
- Literal types (`type Dir = "n" | "s" | "e" | "w"`) fit the same rule but are not part of this
  change.

### `type` is a soft keyword

`type` is too common an identifier to reserve. JSON discriminators are `"type"`, LLM API content
blocks are `{"type": "text"}`, and SQL tables often have a `type` column. Those are exactly the
consumers `COMPTIME.md` targets. `type` is a keyword only **at the start of a statement, followed
by an identifier** (Python 3.12's rule). Everywhere else it is an identifier: a field named
`type`, `x.type`, `let type = …`. Inside a `trait` body, `type Handle` declares an associated type
(NOGC.md §3.3's `Context`), which fits the same rule.

`data` stops being a keyword entirely.

## 2. `=>`

```frog
xs.map(x => x * 2)
(a, b) => a + b
() => 42
(x: Int, y) => x + y                       // typed params: `:` suppressed inside `( )` here
read_file(p) catch (e) => { log(e); "" }   // was `catch [e] -> { … }`
read_file(p) catch ""                       // fallback form unchanged
```

- **Function types follow:** `(Int, Int) => Int`, replacing `(Int, Int -> Int)`. The dedicated
  type parser owns `=>`. The old paren-wrapping rule existed only because the infix `expr : Type`
  let `->` fire at Assign precedence, and that problem goes away. `f: Int => Int` without parens
  stays an error, for readability and to keep `:` ascription unambiguous.
- **Printing a type with bounds** changes from `(Num t) => t -> t` to `<t: Num>(t) => t`.
- **Cover grammar, unchanged:** `( … )` parses as a tuple/grouping and is reinterpreted as a
  parameter list when `=>` follows (`Grammar::arrow_func`).
- **`catch`'s handler** is a lambda *literal* or a fallback expression. A function-valued fallback
  can't be confused with a handler.
- **`=>` is only for lambdas and function types.** Rust, Scala and C# habits will produce
  `is Circle(r) => …` in `when` arms; the parser must say *"`when` arms use `then`; `=>` is for
  lambdas"* (§7).
- `->` becomes unused. It stays unassigned, and comprehensions keep `do`.

## 3. `is` for traits, `extend`, `provides`

`provides` covers two relations today (TRAITS.md Part 6 even tabulates them), and NOGC.md §3.3
uses it for a third, "capabilities a `with` body may use". Split them, and use `is` for
conformance:

```frog
type Circle(r: Int) is Shape {                       // inline impl, with a body
    func area(c: Circle): Int = c.r * c.r
}
type File(fd: Int) is Read, Write, Linear, Abort     // markers and impls listed after the fields
type Shape is Drawable =                             // a union declares conformance before `=`
    | Circle(r: Float)
    | Rect(w: Float, h: Float)

extend Shape is Drawable {                           // standalone impl
    func draw(s: Shape): Str = when s {
        is Circle(r)  then "○ ${r}"
        is Rect(w, h) then "▭ ${w}×${h}"
    }
}
extend Int is Drawable { func draw(n: Int): Str = "${n}" }

type Scope(…) is Context provides Spawn              // `provides`: what a `with` body may use
```

**Why `is`:** it makes `is` the language's one membership operator. A type is a set of values
(§1), a trait is the set of types that implement it, and every use of `is` asks or states
"belongs to":

| Form | Meaning |
| --- | --- |
| `s is Circle(r)` | value is that variant (plus destructuring) |
| `w is Int(v)` | value is that union member |
| `d is Digit` | value is in the refinement (range check) |
| `x is Drawable` | value's type implements the trait (§7) |
| `const if T is Drawable` | the same, on a type, at compile time (`COMPTIME.md`) |
| `type Point(…) is Drawable` | declares that every `Point` belongs to `Drawable` |

Rules:

- **Standalone impls need `extend`** (Swift's word). At statement start, `Int is Drawable { … }`
  would parse as the expression `Int is Drawable` followed by `{`, the same problem TRAITS.md hit
  with an infix `provides`. One keyword serves inline conformance and standalone impls alike,
  which is the duality TRAITS.md set out to keep simple.
- **Bodies go in `extend` for unions.** A body after a variant list (`= | A(…) | B(…) { … }`)
  parses, but sits far from the `is` it belongs to. For a plain struct, the inline
  `type Circle(r: Int) is Shape { … }` reads fine and is allowed.
- **Bounds keep `:`.** `<T: Drawable>` already reads as "has type"; changing it to
  `<T is Drawable>` would be consistent but noisy, with no change in meaning.
- `error X(…)` stays as shorthand for `type X(…) is Error`.

Capability design itself is revisited separately. Notes for that revision:

- **Explicit grants (NOGC §3.3) over implicit binding (TRAITS Part 6).** `with file { }` should
  not make `file` the ambient `Write`.
- **`can C` compiles as a hidden parameter** (evidence passing), monomorphized on the instance's
  type, so no vtables are needed.
- **Effect polymorphism is free.** Defunctionalization already clones a higher-order callee per
  function argument, so `apply(f, x)` inherits `f`'s `can Net` per clone.

## 4. Braces

**`{` is never a prefix expression.** In expression position it opens a map literal. Directly
after a construct's header, it opens that construct's body. Blocks still exist as bodies, but
there are no free-standing block expressions.

```frog
let m = {"key": "val", "n": 1}            // Dict<Str, …>, JSON-pasteable
let byname = {for p in ps do p.name: p}   // see "Comprehensions" below
let empty: Dict<Str, Int> = {}
```

- **Keys are expressions** (Python, not JS): `{name: 1}` keys on the *variable* `name`. JSON still
  pastes in because JSON keys are quoted.
- **`{}` is the empty map.** There are no set literals; write `Set([…])`. `{x}` is an error, not a
  one-element set.
- **`:` inside `{ }`** is the key separator. Ascription (`expr : Type`) is suppressed there, as it
  already is inside `[ ]` (`Parser::with_colon_suppressed`).
- **`[k: v]` and `[:]` are removed.**

### Body slots

`then`, `do`, `else` and `=` are followed by an *expression*. A `{` directly after a header is a
*body*, and a body's last expression is its value. Every construct gets both forms:

| construct | body | single expression |
| --- | --- | --- |
| function | `func f(x: Int): Int { … }` | `func f(x: Int): Int = expr` |
| if | `if c { … } else { … }` | `if c then a else b` |
| for | `for x in xs { … }` | `for x in xs do expr` |
| `when` arm | `is Circle(c) { … }` | `is Circle(c) then expr` |
| `when` arm, no subject | `c > 0 { … }` | `c > 0 then expr` |
| `else` arm | `else { … }` | `else expr` |
| lambda | `x => { … }` | `x => expr` |
| with | `with Arena { … }` | — |
| trait / extend / when | `trait T { … }`, `extend T is U { … }`, `when s { … }`, `when { … }` | — |

`else if` chains as `else if c { … }`. Mixed forms are allowed (`if c then a else { … }`).

Consequences:

- **Header expressions never take postfix `{`.** In `if c {`, `for x in xs {` and `when s {`, the
  expression parser stops at `{` (Rust's struct-literal restriction). This is why table
  projection, if built, is spelled `people.{name, age}`: `.{` is unambiguous anywhere.
- **`x => {` is a body (TypeScript's choice).** To return a map from a lambda, write
  `x => ({…})`. A body whose first statement is `"k": v` can't parse as a block, since ascription
  needs a type on its right. So the parser can say *"did you mean a map literal? write
  `x => ({ … })`"*. JavaScript can't give that error because of labels; froglang has none.
- **Migration is mechanical.** DATA.md found every `{` in the tree after a keyword or `=`. The
  rewrite: drop `= ` before a function's `{`, drop `then`/`do` before `{`, and swap `[k: v]` for
  `{k: v}`. Note that `for x in xs do { … }` *changes meaning* (it becomes a map literal), so the
  migration must rewrite it, not just let it parse.
- **Discarded literals are errors.** A map literal in statement position whose value is dropped
  is a type error, extending the existing must-consume rule for `Error` values. This catches
  muscle memory (`then { side_effect() }`).
- **No bare block expression.** `do { … }` was considered and rejected: it reads identically to
  `for … do { … }`, which is a map literal. The body slots cover nearly every real use; if a case
  turns up, pick a word that isn't already a delimiter.

### Comprehensions

```frog
[for x in xs if x > 0 do x * 2]        // List, unchanged
{for p in ps do p.name: p.age}          // Dict
```

`[for x in xs do {x * 2}]` is an error: a one-element "set" isn't a literal.

## 5. No records

Unnamed struct types (`{name: Str, age: Int}`) and record literals are not part of the language.
Named structs cover them: construction syntax is already notation (`Person(name="A", age=1)`, see
DATA.md). That leaves braces with exactly one meaning in expression position, and none in type
position. `func f(): T {` never has to decide whether `{` starts a type.

## 6. Table projections

Deferred, and possibly never built (`plans/scratch.md`). The spelling is reserved as
`people.{name, age}` so it can't collide with body-slot `{`.

## 7. Conditionals and patterns: `when`

`match` is renamed `when`, keeps `is` on every arm, and gains literal, range and trait arms plus
a form with no subject. This is Kotlin's `when` (subject, `is` arms, `else`, subject-less form),
spelled with froglang's `then` and braces. It takes the semantics of Cheng & Parreaux, *The
Ultimate Conditional Syntax* (OOPSLA 2024), where they are cheap and familiar, and defers the
rest (see "Considered" below).

```frog
when s {                                          // must be exhaustive, or end in `else`
    is Circle(r) and r > 10.0 then "big circle"   // guard; bindings carry forward
    is Circle(r)  then "circle"
    is Rect(w, h) { log(w); "rect" }              // block arm (body slot)
    else               "other"
}

when n {
    is 0     then "zero"                          // literal: a singleton set
    is 1..=9 then "digit"                         // range: a refinement, same `is`
    else          "other"
}

when x {                                          // x: Shape | Point | Str
    is Drawable then x.draw()                     // trait arm; x narrowed to Shape | Point
    is Str(s)   then s
}

when {                                            // no subject: a multi-way if
    n < 0                then "negative"
    cfg.get(k) is Int(v) then "set: ${v}"
    else                      "default"
}

if x is Circle(r) and r > 1.0 { … }               // single test plus `and` chains, as today
if name.starts_with("_") and name.parse_int() is Int(i) and i < arity then i
else ErrMsg(msg = "bad name")
```

### Grammar

```
when_expr := "when" expr "{" arm* else_arm? "}"         // with a subject
           | "when" "{" cond_arm* else_arm? "}"         // no subject
arm       := "is" pattern ("and" expr)* arm_body
cond_arm  := expr ("and" expr)* arm_body                // a Bool or Truthy condition
else_arm  := "else" (expr | block)
arm_body  := "then" expr | block
pattern   := Name ("." Name)? ("(" binder ("," binder)* ")")?   // variant / member / trait
           | literal                                    // Int, Float, Str, Bool, none
           | range                                      // a..b, a..=b with literal bounds
```

Arms are separated by newlines (as today) or `;`. `when {` with nothing between is the
subject-less form; it's unambiguous because a map literal can't be a subject in header position.

### Rules

- **Every arm with a subject starts with `is`.** A bare name in arm position is an error, never a
  binding, so there is no Rust-style "capitalized means variant" convention and no `Foo` vs `foo`
  binding confusion. The fallback is `else`, not `_`.
- **Bindings carry forward through `and`** to the arm's body (flow narrowing, which froglang
  already does). Swift's multi-clause `if let` and Rust's let-chains are the precedent. The same
  holds for `if x is P and …`.
- **Exhaustiveness covers the whole `when`.** It must cover every member of the subject's type, or
  end in `else`. A trait arm covers every member that implements the trait (generalizing today's
  `is Error` arms). A literal or range arm never counts as exhaustive by itself (`is true` /
  `is false` over `Bool` excepted); neither does a subject-less condition, so `when { }` with no
  `else` is exhaustive only when its result type is `None` (statement use). An arm with a guard
  doesn't count towards coverage.
- **`if` keeps its implicit `else none`.** An `if` without `else` is still typed `T | None`. Only
  `when` carries an exhaustiveness obligation, which is why multi-arm matching gets its own
  keyword rather than reusing `if`.
- **A runtime trait test needs a union.** froglang has no `any`, so `x is Drawable` needs a union
  in `x`'s static type. It compiles to a tag test against the members that implement the trait,
  and narrows `x` to that sub-union, where member calls work under the existing "every member
  implements it" rule. On a concrete type the answer is known statically: warn "always true" /
  "always false". On a generic `T`, use `const if T is Drawable` (`COMPTIME.md`).
- **Guards borrow until the arm commits.** `is Circle(r) and r > 10.0` can bind `r` and then fail,
  and later arms still need `s` intact. Bindings in an arm are borrows until `then` or the block
  starts; only the committed arm may consume. This refines NOGC.md's rule that "a match arm that
  binds fields consumes". Guards already exist, so this isn't new exposure, but `Linear` checking
  must state it.

### Diagnostics the migration must ship

Agents (and people) arrive with Rust, Scala, C#, OCaml and Kotlin habits. Each of these gets a
targeted message, not a generic parse error:

| Wrote | Message |
| --- | --- |
| `is Circle(r) => …` / `-> …` | `when` arms use `then`; `=>` is for lambdas |
| `Circle(r) then …` | `when` arms start with `is` |
| `_ then …` | the fallback arm is `else` |
| `is Circle(r) when r > 1` / `if r > 1` | guards use `and` |
| `match s { … }` | `match` is now `when` |

### Lowering and compile cost

No new machinery. Today's right-fold `match` lowering is kept. Guards, literal tests and range
tests become ordinary conditions in the arm's test, and a subject-less `when` is an `if`/`else`
chain. Coverage stays a per-member check on the subject's union. The paper's normalization pass is
not needed, because nothing here backtracks across arms.

### Considered and deferred

From *The Ultimate Conditional Syntax*. Each is a compatible extension, to add only when real
froglang code shows the need:

- **Operator arms** (`when n { == 0 then …; < 0 then … }`). Literal and range arms plus
  `when { }` cover most uses. `is` on every arm keeps room for them.
- **Nested arms that fall through** (`is Var(n) and env.get(n) { is …; is … }`, where failing
  continues at the next outer arm). An exhaustive nested `when` in the arm body covers the common
  case. If added, generate code to a CFG with one shared fallthrough block per level, not the
  paper's tree normalization, which can duplicate code (the same bug class as the exponential
  guard cloning `lower_match` once had).
- **`let` between arms**, evaluated only when the arms above it failed. A `let` before the `when`,
  or a subject-less `when`, covers it.
- **Map patterns** (`is {"type": "text", "text": Str(t)}`). Wanted for the agent harness
  (`COMPTIME.md` §7). Reserved: they slot into `pattern` with no conflict, because `{` after `is`
  is never anything else.

Rejected:

- **Multi-arm `if`** (`if s { is A then …; is B then … }`, the paper's own spelling). It needs a
  first-token rule to tell a body from a split, and it clashes with `if`'s implicit `else none`:
  a forgotten variant would quietly turn `Int` into `Int | None`.
- **`x is { A then … }`.** It blocks map patterns and can't mix in other arm kinds.
- **Postfix `s match { … }`** (Scala). The chaining it buys mostly overlaps with `?` and `catch`.
- **Dropping `is` from arms** (`when s { Circle(r) then … }`). Literal and trait arms would then
  clash with bare-name binders, and `is` would stop meaning one thing.

---

## Order of work

1. Braces and body slots, plus the discarded-literal lint. This is the biggest grammar change;
   do it first so the rest migrates once.
2. `when`: the rename, literal/range/trait arms, `when { }`, and the diagnostics table.
3. `=>` and function types.
4. `type` (soft keyword), aliases, variants after `=`. Refinement types are a separate
   typechecker stage.
5. `is` conformance and `extend`. `provides` stays parsed, for contexts only, once NOGC step 7
   builds them.

## Skill-doc summary

The differences from TypeScript, Kotlin, Rust and Swift that an agent needs to know, as a check
on the novelty budget. If this list grows much past a screen, something has gone wrong.

- `type Point(x: Int, y: Int)` declares a struct; `type S = | A(…) | B()` declares variants;
  `type X = Str` is an alias. `type P(…) is Trait` declares conformance; `extend Int is Trait { … }`
  adds an impl.
- Lambdas are `(a, b) => expr`; function types are `(Int) => Int`.
- `{"k": v}` is a map. Braces after a header are a body. There are no block expressions and no
  set literals. Return a map from a lambda as `x => ({…})`.
- `then`/`do`/`=` introduce a single expression; `{` introduces a body.
- `when s { is P then e; else e }`: arms start with `is`, use `then` (not `=>`), guard with `and`,
  and fall back with `else`. `when { cond then e }` is a multi-way if.
- `x is P` tests and narrows anywhere: variants, union members, literals, ranges, traits.
- An `if` without `else` has type `T | None`; a `when` must be exhaustive.
