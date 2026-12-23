# Views: slices without references

Status: **proposal** (2026-12-23), except step 1 of §8, which is done. No speedup claimed here has
been measured yet.

The motivation is `words`: idiomatic Rust slices a document into `&str` and never copies, while
froglang's `split` returns owned strings. Rust rewritten to own every word takes 232 ms where
the `&str` version takes 58 ms (M3 Max, `benches/words`, 8000 rounds), so this gap is in the
language model and no backend will close it. The question is how to have cheap slices of `Str` and `List`
in a language with mutable value semantics, Linear types and no references.

## 1. The rule

**A slice is a value. A view is how the compiler represents a slice nobody keeps.**

`xs[a..b]` means an independent copy, as it does today. The compiler reads the source in place
instead when the difference can't be observed:

1. nothing writes to, moves or drops the source while the slice is live, and
2. the slice isn't *kept*: stored in a place, a list, a dict or a struct, or passed to a
   consuming parameter.

Otherwise it copies. This is `NOGC.md`'s copy-on-keep rule ("reads are views, only keepers
copy"), extended from whole objects to parts of them. It is also what §1.2 there already says
of `let c = b`: a borrow when `b` is neither mutated nor moved during `c`'s live range.

```
total(xs[1..3])                    // view: `total` only reads
let s = xs[0..2]; print(s)         // view
let s = xs[0..2]; xs[0] = 9; s     // copy, made at the `let`: written while `s` is live
cache.push(line[0..4])             // copy: kept
```

The choice is static and conservative: a write on *any* path within the live range means a copy.
No lifetime, annotation or new type is visible to the user. Code that depends on a slice being
free says so with `#deny(implicit-copy)`.

"Second-class" therefore describes the representation, not something a program can name. That
is the difference from Zest's and Goose's second-class references, and from Rust's `&[T]`.

## 2. Representation

An owned `List` is a pointer to a `FrogList` header and a `Str` is a pointer to a `FrogStr` with
its bytes inline. Neither can describe part of another object, so a view is a pair:
`(data, len)`.

**Every borrowed `List` or `Str` parameter takes the pair**, whether it is given a whole object or
a slice. Conventions are already inferred per parameter (`conventions.rs`) and recorded for later
REPL entries (`Signatures`), so caller and callee agree, and one compiled function serves both. A
borrowing callee never needs the header: `cap` only matters to growth, and the stride and pointer
mask are known from the element type. Passing the length and buffer in registers also saves
reloading them from the header on every access.

A callee that keeps its parameter has the `Consume` convention and takes an owned object, so a
slice passed there is materialized by the caller.

Consequences to handle:

- A `FrogStr` is NUL-terminated and a view isn't. Nothing may rely on the terminator.
- The host ABI passes one slot per `Str`/`List`. `FromFrog for &str` and `Vec<T>` would take two.
- `Dict` has no slices and stays a pointer.

## 3. Returning a view

`trim(s)` returns part of its argument. Conventions gain a third fact beside Borrow and Consume:
**the result is part of parameter *i***. The caller treats the call as a view of its own argument,
under the same two rules. It is inferred from the body, like the others.

- If some path returns part of the parameter and another returns a fresh value, the function
  returns an owned value and the first path copies.
- If the argument is a temporary (`let t = trim(read_file(p)!)`), the temporary is moved into a
  hidden binding with `t`'s scope.
- A result that could be part of either of two parameters copies, to begin with.

## 4. Slices that outlive a call chain

A view can't be put in a container. If it could, the container would be a view too, and so on
upward: that is the region-bound typing (Rule B) `NOGC.md` §3 removed. Two idioms cover the need.

**Iterate instead of collecting.** `for w in s.split(" ")` should not build a list. `split` becomes
lazy in a `for` or comprehension header, and each `w` is a view of `s` for one iteration.
`let ws = s.split(" ")` still builds a list of owned strings.

**Store positions instead of views.** A `Range<Int>` is already plain, unboxed data:

```
data Token(kind: Kind, span: Range<Int>)
src[tok.span]                      // a view, taken where it is used
```

This is `Id<T>` again: position-independent data, resolved against its owner. It copies, compares
and serializes, and a bad one is an out-of-range error, never a dangling pointer. `Str` needs
indexing by a byte range for this, aborting when it splits a character.

## 5. Mutable slices

`sort(mut xs[0..n])` makes a range a place, next to today's `xs[i]` and `x.f`. (It is rejected now
as an invalid assignment target.) The callee gets exclusive access to a fixed-length run.

- **It can't change length.** Growing a slice would have to splice into the source. A `mut`
  parameter the callee pushes to or pops from therefore can't be given a slice; that is one more
  inferred fact, and a type error at the call.
- **Exclusivity** stays the single-root check, so `f(mut xs[0..2], mut xs[2..4])` is rejected even
  though the runs are disjoint. A checked split primitive can come later.

## 6. Linear values and `with` handles

One analysis answers "is this kept, or is its source disturbed?". What happens when the answer is
yes depends on the type:

| | A view that would have to become a copy |
| --- | --- |
| ordinary value | copies |
| `Linear`, or containing one | compile error: it can't be duplicated |
| `with` handle (`NOGC.md` §3.3) | compile error: it can't outlive its block |

So Linear values behave as if `#deny(implicit-copy)` were always on, and handles need no separate
escape checker.

**Prerequisite: Linear values can't be lent today.** `linear.rs` treats every Linear argument as
handed over, so a read-only `peek(h)` followed by another use of `h` is rejected as aliasing. A
parameter with the Borrow convention should read a Linear value without discharging the
obligation, which stays with the caller. Slices of a `List` of Linear values then follow: lending
`hs[0..2]` is fine, keeping it is an error.

## 7. Hazards

- **A write during the view. Fixed (step 1).** `xs[0] + { xs[0] = "z"; "" }` read freed memory: the
  left operand is a view and the right one drops what it points at. Rebinding or consuming the
  source did the same (`xs[0] + eat(xs)`). `frontend/views.rs` now finds every operand that a later
  sibling disturbs, and codegen owns it at the point it is evaluated. This is rule 1 for views that
  live within one expression; step 4 needs the same question answered over a live range.
- **A place resolved too early. Fixed (step 1).** `xs[0] = v` found the list, then evaluated `v`,
  which could replace the list. The order is now indices, value, place. Visible effects: in
  `d["k"] = d.len()` the length no longer counts the new entry, and an out-of-range index is
  reported after the value's side effects and not before them.
- **A loop that writes to its own source.** Since step 1, `for x in a do { a.push(x) }` iterates over
  a copy of `a` taken at the start, so the body's writes are never seen by the loop. That also
  makes a captured `(data, len)` safe there. The price is one copy for such a loop.
- **Drop and move timing.** A live view counts as a use of its source: the source can't be moved
  out or dropped before the view's last use.
- **The lint is blind to slices.** `frog check --copies` reports none for `total(a[1..3])`, though
  each slice allocates. Until it counts them, `#deny(implicit-copy)` promises less than it says.
- **Predictability.** Adding a write can turn a view into a copy somewhere else in the function.
  This is the cost of the design, and the lint is the answer to it.

Unaffected: closures capture by value, so they hide no views. Inside `with Arena` outer places are
frozen, so views of them are always valid, and the block's result is kept and so copied.

## 8. Staging

1. **Done.** Fix the operand hazard with rule 1. `tests/test_views_fuzz.rs` checks random
   expressions against a model with no views in it. Extend its grammar with each step below.
2. Count slices in `check --copies`.
3. `(data, len)` for borrowed `List`/`Str` parameters, and slices as arguments.
4. `let` views, then returned views (§3).
5. Lazy `split`, `Str` indexed by a range (§4). Expected to matter most for `words`.
6. Lending Linear values, then `mut` slices.

## 9. Open questions

- **V1. Should falling back to a copy be silent?** Recommended: yes for ordinary values, as in
  `NOGC.md` Q2, with the lint.
- **V2. Is lazy `split` special?** It could be a compiler-known form, or the first use of a general
  lazy `Iterable`. The general one is preferable if user iterators are coming anyway.
- **V3. RC for `Str`** (`NOGC.md` Q1). Views remove the borrowed cases and RC would make the kept
  ones cheap. They compose, so decide RC after measuring step 5.
