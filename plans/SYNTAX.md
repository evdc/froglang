# Syntax revision: `type`, `=>`, `implements`, braces

Status: **design, nothing implemented.** Written 2026-12-15. Companion to `plans/COMPTIME.md`,
which settles the compile-time half of the same revision.

froglang is unreleased, so this is a breaking change across the board. Every `.frog` file in the
tree (tests, benches, examples) is migrated in the same change. Nothing here is gated behind
compatibility.

| # | Change | Status |
| --- | --- | --- |
| 1 | `data` → `type`; the same keyword covers aliases and refinements | proposed |
| 2 | `=>` for lambdas and function types; `(e) =>` in `catch` | proposed |
| 3 | `provides` → `implements` for trait impls; `provides` kept only for what a `with` context grants | proposed |
| 4 | `{ … }` is a map literal; blocks exist only in *body slots* | **decided** (braces for maps) |
| 5 | No records or record types | **decided** |
| 6 | Table projections deferred; if built, spelled `people.{name, age}` | **decided** |

---

## 1. `type`

One declaration keyword. The token after the name tells you which kind of declaration it is:

```frog
type Point(x: Int, y: Int)                   // ( … )  nominal struct
type Shape is Circle(r: Float) | Rect(w: Int, h: Int)   // is   nominal union
type Address = Str                           // =      a set of values: transparent alias
type Digit = 0..=9                           // =      a set of values: refinement of Int
error ParseError(msg: Str)                   // unchanged: `type … implements Error`
```

**The rule for `=`: the right-hand side is a type expression and denotes a set of values.** An
alias is a refinement with no predicate. `type X = A | B` names an existing union. It never
declares variants. Declaring variants always uses `is`.

- **Error, not a guess:** `type S = Circle(r: Float) | …` (fields after `=`) is an error that
  points at `is`.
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
- `->` becomes unused. It stays unassigned, and comprehensions keep `do`.

## 3. `implements` / `provides`

`provides` covers two relations today (TRAITS.md Part 6 even tabulates them). NOGC.md §3.3 then
uses it for a third meaning, "capabilities a `with` body may use". Split them:

```frog
type Circle(r: Int) implements Shape { func area(c: Circle): Int = c.r * c.r }
implements Shape for Int { func area(n: Int): Int = n }       // standalone
type File(fd: Int) implements Read, Write, Linear, Abort      // markers

// a `with` context declares what its body may use (NOGC.md §3.3)
type Scope(…) implements Context provides Spawn
```

One keyword for inline and standalone impls, as TRAITS.md chose. Capability design itself is
revisited separately. Notes for that revision:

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
let m = {"key": "val", "n": 1}       // Dict<Str, …>, JSON-pasteable
let byname = {for p in ps do p.name: p}  // see "Comprehensions" below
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
| match arm | `is Circle(c) { … }` | `is Circle(c) then expr` |
| lambda | `x => { … }` | `x => expr` |
| with | `with Arena { … }` | — |
| trait / impl / match | `trait T { … }`, `match s { … }` | — |

`else if` chains as `else if c { … }`. Mixed forms are allowed (`if c then a else { … }`).

Consequences:

- **Header expressions never take postfix `{`.** In `if c {`, `for x in xs {` and `match s {`, the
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

---

## Order of work

1. Braces and body slots, plus the discarded-literal lint. This is the biggest grammar change;
   do it first so the rest migrates once.
2. `=>` and function types.
3. `type` (soft keyword), aliases. Refinement types are a separate typechecker stage.
4. `implements`. `provides` stays parsed, for contexts only, once NOGC step 7 builds them.
