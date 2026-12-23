# Layout: how list elements are stored

Status: stage 1 of §7 and `Bool`/`Byte` from stage 2 are **done** (2026-12-23); the rest is a proposal.

Before stage 1, every leaf of every list element took one 8-byte slot, so a `List<Bool>` used 64 bits
per flag. Nothing in the language requires that. There are no references, so no program can hold
the address of an element or of a field inside one: `xs[i]` loads leaves into registers, `xs[i].f
= v` stores one, and a `mut xs[i]` argument is copied in and out. **How an element is laid out is
therefore the compiler's choice, and changing it can't change what a program means.**

## 1. What it is worth

A scan of 4M items reading two of four fields, in Rust (M3 Max):

| Layout | Bytes read per item | Time |
|---|---|---|
| one 8-byte slot per field (before) | 32 | 3.2 ms |
| one array per field, 8 bytes each | 16 | 1.6 ms |
| fields packed to their natural width | 12 | 1.1 ms |

All three run at about 40 GB/s: when a list doesn't fit in cache, time follows bytes. The second
effect is memory itself. A list of 20M `Bool`s peaks at 161 MB today and needs 20.

Two caveats. A list that fits in cache gains little. And froglang's own loops must be fast enough
to be limited by memory before they gain what Rust did here, which partly waits for a better
backend.

Measured in froglang after stage 2 (AOT, M3 Max):

| Program | 8-byte elements | 1-byte elements |
|---|---|---|
| a list of 20M `Bool`s, peak memory | 161 MB | 21 MB |
| sieve of 10M, five times (flags as `Int` / as `Bool`) | 1.59 s, 81 MB | 0.39 s, 11 MB |

The sieve gains because its flags now fit in cache. Programs whose lists hold only pointers and
`Int`s (`orders`, `life`, `words`, `sum`) are unchanged.

## 2. `ElemLayout`

`froglang-core/src/layout.rs`. A pure function of the element's leaf types (`struct_fields`):

- each leaf has a **width**: 1 byte for `Bool` and `Byte`, 8 for everything else;
- leaves are placed **pointers first, then by decreasing width**, in declaration order within a
  group, so there is no padding except at the end;
- the result is a byte offset per leaf, a **size**, and a **pointer count**.

```
data Item(on: Bool, name: Str, qty: Int, kind: Byte)

leaf      name   qty    on   kind  (pad)
offset    0      8      16   17    18..24        size 24, ptrs 1
```

Both sides that know element types compute it independently and must agree: codegen, and the host
boundary (`FromFrog`/`ToFrog for Vec<T>`) from a Rust type's `leaves()`.

**The runtime knows only `(size, ptrs)`.** Clone, drop, slice and remove are type-blind and work
from the list header. Pointers first is what makes two numbers enough: the first `ptrs` words of
each element are the ones to follow. It replaces a 64-bit mask, which also limited an element to 64
leaves.

`len` and `cap` count elements, not slots, so the length of a struct list is a load and no longer a
division.

## 3. What stays 8 bytes wide

- **Values in registers and in variables.** Layout is about storage. Loading a `Bool` gives the
  same `I8` as always.
- **The host call ABI, REPL bindings and union columns.** One 8-byte wire word per leaf. An inline
  union's columns are shared between members of different types, so they can't take one member's
  width.
- **`Dict` entries and boxed variants.** They can use the same layout, but are reached through
  `frog_dict_slot(entry, slot)`, which assumes words. A dict entry also carries a hash and an index
  entry, so packing it saves proportionally less.

## 4. `Byte`

An unsigned 8-bit integer, `0..=255`, and the element type of a byte buffer: one byte each in a
list. It is the only fixed-width integer. A family (`I32`, `U16`, …) would bring overflow
rules, conversions and literal suffixes for each member, and §5 covers the storage case better.

- **It widens to `Int`** wherever an `Int` (or `Float`) is expected. That never loses anything.
- **Arithmetic is done in `Int`.** `let n = a + b` is an `Int`, and there is no wrapping.
- **The destination decides.** Where a `Byte` is declared (`let c: Byte = a + 1`, a parameter, a
  field, `bytes.push(a + 1)`), arithmetic on `Byte`s and literals narrows to it. The result is
  checked once, at the end, and aborts if it doesn't fit, as an out-of-bounds index does. So
  `(a + b) / 2` works for 200 and 100. A comparison is not a destination and never aborts.
  With ranged integers (§5), a check the compiler can prove, as for `a / 2`, goes away.
- `Byte` does not implement `Num`, since `T + T` would not be a `T`.
- **An integer literal is a `Byte` where one is expected**, checked at compile time:
  `let b: Byte = 65`, `bytes.push(10)`, and beside another `Byte` in `[b, 10]` or
  `if c then b else 0`. `300` there is a type error (`TypeChecker::fit_literals`).
- **Comparing with a number compares as numbers**: `b == 300` is `false`, not an error.
- **Any other `Int` needs `Byte(n)`**, which returns `Byte | ErrMsg`.
- It implements `Eq`, `Ord`, `Hash`, `Show` and `Truthy`. It prints and serializes as a number, and
  `read` and `json.parse` reject one out of range.
- `Int | Byte` can't be `read` or parsed: both members are written as a number.

## 5. Ranged integers

An `Int` field can't be narrowed by inference, because nothing bounds it. The programmer has to say:

```
data Item(sku: Int, qty: Int in 0..256, unit_price: Int in 0..1000000)
```

The range is a property of the place, not a new type. Reading gives an `Int`, arithmetic is 64-bit,
and storing a value outside the range aborts like an out-of-range index. The layout picks the
narrowest width that holds the range: 1 and 4 bytes here, so an `Item` takes 13 and not 24.

`Byte` is close to `Int in 0..256`, and remains worth having: a buffer's element type should be
distinct from a number that happens to be small.

## 6. Columns

One array per field instead of one array of elements, for scans that read few of many fields:

```
rows      [sku cat qty price][sku cat qty price]…     data + i*size + offset[leaf]
columns   [sku sku …][cat cat …][qty …][price …]      data + cap*offset[leaf] + i*width[leaf]
```

Only the address computation changes. Inline unions work too: the tag is a column, so counting one
variant reads only tags.

**Costs.** Reading a whole element at random touches a cache line per column. So does every push,
swap and remove, and growing the list moves every column. A slice is no longer `(data, len)`
(`VIEWS.md` §2) but also needs the capacity and a start index, so borrowed parameters of such a
list take a different shape.

**Who chooses.** Every function handling a `List<Item>` must agree, so the choice belongs to the
element type. Choosing automatically has two problems: the compiler has to guess which loops
matter, and in the REPL, code arrives after lists exist. So it starts as a hint that never changes
meaning (placeholder syntax):

```
#layout(columns)
data Item(sku: Int, category: Category, qty: Int, unit_price: Int)
```

An AOT build sees the whole program, so it could choose later, or `frog check` could suggest it.

## 7. Staging

1. `ElemLayout`: byte sizes and offsets in codegen, the runtime and the host boundary; `len` and
   `cap` in elements.
2. `Bool` and the new `Byte` at 1 byte. The tag of a union with no pointers (`Category` above) is
   next: it takes a word because every tag column is currently a pointer column.
3. Ranged integers (§5).
4. `#layout(columns)` (§6). Wait for a program that needs it.
5. Choosing columns automatically in AOT builds.

## 8. Open questions

- **L1. Should `Dict` entries pack?** Measure a `Dict<Str, Bool>` first.
- **L2. Does `Int in 0..256` belong to fields only, or to any place?** Fields and list elements are
  where storage matters. Parameters would make it a contract, which is a bigger feature.
- **L3. Bit-packed `Bool`s?** Another 8x, but a store becomes a read-modify-write. Probably a
  library type.
