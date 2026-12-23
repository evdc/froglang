use std::io::Write;

use super::heap::{FrogList, FrogStr, FrogVariant, Heap, TASK_HEAP, ACTIVE_HEAP};

/// Call `f` with a mutable reference to the active Heap.
/// Uses the `FrogState`-owned heap if one is executing on this thread,
/// otherwise falls back to the thread-local TASK_HEAP.
pub(super) fn with_heap<F, R>(f: F) -> R
where
    F: FnOnce(&mut Heap) -> R,
{
    let ptr = ACTIVE_HEAP.with(|h| h.get());
    if !ptr.is_null() {
        unsafe { f(&mut *ptr) }
    } else {
        TASK_HEAP.with(|h| {
            let mut borrowed = h.borrow_mut();
            f(&mut borrowed)
        })
    }
}

// ── String operations ─────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn frog_alloc_str(data: i64, len: i64) -> i64 {
    with_heap(|heap| {
        heap.alloc_str(unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) }) as i64
    })
}

#[no_mangle]
pub extern "C" fn frog_str_len(s: i64) -> i64 {
    unsafe { (*(s as *const FrogStr)).len as i64 }
}

#[no_mangle]
pub extern "C" fn frog_str_concat(a: i64, b: i64) -> i64 {
    let a_ptr = a as *const FrogStr;
    let b_ptr = b as *const FrogStr;
    let struct_size = std::mem::size_of::<FrogStr>();
    let (a_len, b_len) = unsafe { ((*a_ptr).len as usize, (*b_ptr).len as usize) };
    let total_len = a_len + b_len;

    // Build concatenated bytes into a temporary stack buffer.
    let mut buf = Vec::with_capacity(total_len);
    unsafe {
        let a_data = (a_ptr as *const u8).add(struct_size);
        let b_data = (b_ptr as *const u8).add(struct_size);
        buf.extend_from_slice(std::slice::from_raw_parts(a_data, a_len));
        buf.extend_from_slice(std::slice::from_raw_parts(b_data, b_len));
    }

    with_heap(|heap| {
        heap.alloc_str(&buf) as i64
    })
}

#[no_mangle]
pub extern "C" fn frog_str_eq(a: i64, b: i64) -> i64 {
    let a_ptr = a as *const FrogStr;
    let b_ptr = b as *const FrogStr;
    let struct_size = std::mem::size_of::<FrogStr>();
    unsafe {
        let a_len = (*a_ptr).len as usize;
        let b_len = (*b_ptr).len as usize;
        if a_len != b_len { return 0; }
        let a_data = (a_ptr as *const u8).add(struct_size);
        let b_data = (b_ptr as *const u8).add(struct_size);
        let a_bytes = std::slice::from_raw_parts(a_data, a_len);
        let b_bytes = std::slice::from_raw_parts(b_data, b_len);
        if a_bytes == b_bytes { 1 } else { 0 }
    }
}

/// Lexicographic byte comparison: -1 if a < b, 0 if a == b, 1 if a > b.
#[no_mangle]
pub extern "C" fn frog_str_cmp(a: i64, b: i64) -> i64 {
    let a_ptr = a as *const FrogStr;
    let b_ptr = b as *const FrogStr;
    let struct_size = std::mem::size_of::<FrogStr>();
    unsafe {
        let a_len = (*a_ptr).len as usize;
        let b_len = (*b_ptr).len as usize;
        let a_data = (a_ptr as *const u8).add(struct_size);
        let b_data = (b_ptr as *const u8).add(struct_size);
        let a_bytes = std::slice::from_raw_parts(a_data, a_len);
        let b_bytes = std::slice::from_raw_parts(b_data, b_len);
        match a_bytes.cmp(b_bytes) {
            std::cmp::Ordering::Less    => -1,
            std::cmp::Ordering::Equal   => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }
}

/// `needle in haystack` for strings — substring search. `1` if `haystack`
/// contains `needle` as a contiguous byte run (the empty string is always
/// contained, matching Python's `"" in s`), else `0`.
#[no_mangle]
pub extern "C" fn frog_str_contains(needle: i64, haystack: i64) -> i64 {
    let needle_ptr = needle as *const FrogStr;
    let haystack_ptr = haystack as *const FrogStr;
    let struct_size = std::mem::size_of::<FrogStr>();
    unsafe {
        let needle_len = (*needle_ptr).len as usize;
        let haystack_len = (*haystack_ptr).len as usize;
        if needle_len > haystack_len { return 0; }
        let needle_data = (needle_ptr as *const u8).add(struct_size);
        let haystack_data = (haystack_ptr as *const u8).add(struct_size);
        let needle_bytes = std::slice::from_raw_parts(needle_data, needle_len);
        let haystack_bytes = std::slice::from_raw_parts(haystack_data, haystack_len);
        if haystack_bytes.windows(needle_len.max(1)).any(|w| w == needle_bytes) || needle_len == 0 {
            1
        } else {
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn frog_str_print(s: i64) {
    let ptr = s as *const FrogStr;
    unsafe {
        let len = (*ptr).len as usize;
        let data = (ptr as *const u8).add(std::mem::size_of::<FrogStr>());
        let bytes = std::slice::from_raw_parts(data, len);
        let _ = std::io::stdout().write_all(bytes);
        let _ = std::io::stdout().flush();
    }
}

/// `s`, quoted and escaped as a frog string literal — the shared body of
/// `frog_str_repr_print` (writes it to stdout) and `frog_str_repr`
/// (`plans/DATA.md` stage 5: `repr`'s allocating twin, returning a fresh
/// `FrogStr` instead). `crate::notation::escape_str`, not Rust's `{:?}`:
/// `escape_debug` spells escapes froglang's lexer doesn't accept.
fn escaped_str(s: i64) -> String {
    let ptr = s as *const FrogStr;
    unsafe {
        let len = (*ptr).len as usize;
        let data = (ptr as *const u8).add(std::mem::size_of::<FrogStr>());
        let bytes = std::slice::from_raw_parts(data, len);
        crate::notation::escape_str(&String::from_utf8_lossy(bytes))
    }
}

/// Print a string as a quoted, escaped literal. Composite value formatting
/// uses this so string fields remain unambiguous while plain `print(str)`
/// keeps its existing raw-text behavior.
#[no_mangle]
pub extern "C" fn frog_str_repr_print(s: i64) {
    let _ = write!(std::io::stdout(), "{}", escaped_str(s));
    let _ = std::io::stdout().flush();
}

/// Print a host-owned byte slice. Used by generated formatting code for
/// punctuation and struct field names; unlike `FrogStr`, these bytes do not
/// live on the GC heap.
#[no_mangle]
pub extern "C" fn frog_bytes_print(data: i64, len: i64) {
    let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
    let _ = std::io::stdout().write_all(bytes);
    let _ = std::io::stdout().flush();
}

#[no_mangle]
pub extern "C" fn frog_str_println(s: i64) {
    frog_str_print(s);
    let _ = std::io::stdout().write_all(b"\n");
    let _ = std::io::stdout().flush();
}

#[no_mangle]
pub extern "C" fn frog_int_println(n: i64) {
    println!("{n}");
}

#[no_mangle]
pub extern "C" fn frog_float_println(n: f64) {
    println!("{}", crate::notation::float_repr(n));
}

#[no_mangle]
pub extern "C" fn frog_bool_println(b: i8) {
    println!("{}", b != 0);
}

#[no_mangle]
pub extern "C" fn frog_int_print(n: i64) { print!("{n}"); }

#[no_mangle]
pub extern "C" fn frog_float_print(n: f64) { print!("{}", crate::notation::float_repr(n)); }

#[no_mangle]
pub extern "C" fn frog_bool_print(b: i8) { print!("{}", b != 0); }

// List printing lives in codegen (`print_list`), not here: the runtime has
// no element-type information, so a runtime printer could only emit
// `<struct>`/`<list>` placeholders. See plans/DATA.md stage 0.

// ── `repr` leaves (plans/DATA.md stage 5) ───────────────────────────────────
//
// The allocating twins of `frog_{int,float,bool,str}_print` above: each
// returns a fresh `FrogStr` instead of writing to stdout, for
// `desugar_notation`'s scalar arms (`typeck.rs`) to concatenate.

#[no_mangle]
pub extern "C" fn frog_int_repr(n: i64) -> i64 {
    let s = n.to_string();
    with_heap(|heap| {
        heap.alloc_str(s.as_bytes()) as i64
    })
}

#[no_mangle]
pub extern "C" fn frog_float_repr(n: f64) -> i64 {
    let s = crate::notation::float_repr(n);
    with_heap(|heap| {
        heap.alloc_str(s.as_bytes()) as i64
    })
}

#[no_mangle]
pub extern "C" fn frog_bool_repr(b: i8) -> i64 {
    let s = if b != 0 { "true" } else { "false" };
    with_heap(|heap| {
        heap.alloc_str(s.as_bytes()) as i64
    })
}

#[no_mangle]
pub extern "C" fn frog_str_repr(s: i64) -> i64 {
    let escaped = escaped_str(s);
    with_heap(|heap| {
        heap.alloc_str(escaped.as_bytes()) as i64
    })
}

/// Concatenate a `List<Str>` with a separator between elements —
/// `desugar_notation`'s `List<T>` arm reduces its per-element `repr`
/// fragments this way instead of an O(depth) `+` chain. An **internal**
/// builtin, not `stdlib`'s host `join`: base `FrogState::new()` has no
/// stdlib, and `repr` must not be stdlib-only (`typeck.rs`'s
/// `compile_call` dispatches on the callee name `"__str_join"`, exactly
/// like `print`/`push`/`len`, and only `desugar_notation` ever synthesizes
/// a call to it — it is never a name user source can spell).
#[no_mangle]
pub extern "C" fn frog_str_join(list: i64, sep: i64) -> i64 {
    let len = frog_list_len(list);
    let sep_ptr = sep as *const FrogStr;
    let (sep_data, sep_len) = unsafe {
        let l = (*sep_ptr).len as usize;
        ((sep_ptr as *const u8).add(std::mem::size_of::<FrogStr>()), l)
    };
    let sep_bytes = unsafe { std::slice::from_raw_parts(sep_data, sep_len) };

    let mut buf: Vec<u8> = Vec::new();
    for i in 0..len {
        if i > 0 { buf.extend_from_slice(sep_bytes); }
        let elem = frog_list_get(list, i, 0);
        let elem_ptr = elem as *const FrogStr;
        unsafe {
            let elem_len = (*elem_ptr).len as usize;
            let elem_data = (elem_ptr as *const u8).add(std::mem::size_of::<FrogStr>());
            buf.extend_from_slice(std::slice::from_raw_parts(elem_data, elem_len));
        }
    }

    with_heap(|heap| {
        heap.alloc_str(&buf) as i64
    })
}

// ── List operations ───────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn frog_alloc_list(cap: i64, size: i64, ptrs: i64) -> i64 {
    with_heap(|heap| {
        heap.alloc_list(cap as usize, size as usize, ptrs as usize) as i64
    })
}

#[no_mangle]
pub extern "C" fn frog_list_len(list: i64) -> i64 {
    unsafe { (*(list as *const FrogList)).len as i64 }
}

/// Terminate the process with a diagnostic. Called for an out-of-range list
/// index (after negative-index normalization).
///
/// This is a hard exit, not a catchable froglang-level error: the caller is
/// always JIT-compiled code reached through a raw function-pointer call (see
/// `FrogState::call_jit`), which has no unwind tables, so panicking here
/// (unlike the codegen-construction panics caught in `FrogState::eval`)
/// cannot be safely unwound through — it would corrupt the stack rather than
/// produce a clean error. `process::exit` never unwinds, so it's the only
/// safe way out of this call frame.
#[no_mangle]
pub extern "C" fn frog_index_out_of_bounds(idx: i64, len: i64) -> ! {
    frog_abort(format_args!("index {} out of bounds for list of length {}", idx, len));
}

/// `Byte` arithmetic whose result doesn't fit where it is being put.
#[no_mangle]
pub extern "C" fn frog_byte_overflow(n: i64) -> ! {
    frog_abort(format_args!("{} doesn't fit in a Byte, which holds 0 to 255", n));
}

/// Terminate the process with `msg` — the single exit point every froglang
/// runtime abort goes through, so they all report the same way (see
/// `frog_index_out_of_bounds`'s note on why this is `process::exit` and not
/// a Rust panic).
///
/// Prefer this over emitting a Cranelift `trap` for anything a *program*
/// can trigger. A `trap` raises SIGILL, which kills the process with exit
/// 132 and no diagnostic whatsoever — `panic("boom")` used to print its
/// message and then die that way, and `1 / 0` died that way with no output
/// at all. `trap` stays correct for genuinely unreachable IR (a `Never`-typed
/// tail), which is what it's for.
pub(super) fn frog_abort(msg: std::fmt::Arguments) -> ! {
    let _ = std::io::stdout().flush();
    eprintln!("frog: {}", msg);
    std::process::exit(1);
}

/// Report an explicit `panic(msg)` (and `!`'s unwrap-failure desugaring,
/// which resolves to the same reserved builtin) and terminate.
#[no_mangle]
pub extern "C" fn frog_panic(s: i64) -> ! {
    let ptr = s as *const FrogStr;
    let msg = unsafe {
        let len = (*ptr).len as usize;
        let data = (ptr as *const u8).add(std::mem::size_of::<FrogStr>());
        String::from_utf8_lossy(std::slice::from_raw_parts(data, len)).into_owned()
    };
    frog_abort(format_args!("{}", msg));
}

/// Report an integer-division fault and terminate. `is_zero` is non-zero for
/// a divide-by-zero and zero for the one other case `sdiv`/`srem` fault on,
/// `Int::MIN / -1`, whose true quotient is not representable. Codegen tests
/// both conditions ahead of the division and passes the flag, so one call
/// site covers both messages — see `emit_int_div_guard` in `codegen/mod.rs`.
#[no_mangle]
pub extern "C" fn frog_div_error(is_zero: i64) -> ! {
    if is_zero != 0 {
        frog_abort(format_args!("division by zero"));
    }
    frog_abort(format_args!("division overflow: Int.MIN / -1 is not representable"));
}

/// Resolve a possibly-negative index (Python-style: -1 is the last element)
/// against `len`, terminating the process if it's still out of range.
fn resolve_index(idx: i64, len: i64) -> usize {
    let real_idx = if idx < 0 { len + idx } else { idx };
    if real_idx < 0 || real_idx >= len {
        frog_index_out_of_bounds(idx, len);
    }
    real_idx as usize
}

/// Read word `word` of element `idx`. An element narrower than a word (a
/// `Bool` or `Byte`) reads as its zero-extended value, so for a one-leaf element
/// type word 0 is always the element's wire value. For any other, which word
/// holds which leaf is `layout::ElemLayout`'s business.
#[no_mangle]
pub extern "C" fn frog_list_get(list: i64, idx: i64, word: i64) -> i64 {
    unsafe {
        let list = list as *const FrogList;
        let elem = Heap::list_elem(list, resolve_index(idx, (*list).len as i64));
        let size = (*list).size as usize;
        if size >= 8 { return *(elem as *const i64).add(word as usize); }
        let mut out = [0u8; 8];
        std::ptr::copy_nonoverlapping(elem, out.as_mut_ptr(), size);
        i64::from_le_bytes(out)
    }
}

/// Remove element `idx` (negative counts from the end, out of range aborts),
/// shifting the elements after it down one place. What the element holds is
/// not dropped: the caller has already read them out and owns them now
/// (`__list_take`, the move-out half of `pop`/`remove` on a `List`).
#[no_mangle]
pub extern "C" fn frog_list_remove_at(list: i64, idx: i64) {
    unsafe {
        let list_ptr = list as *mut FrogList;
        let (len, size) = ((*list_ptr).len as usize, (*list_ptr).size as usize);
        let at = resolve_index(idx, len as i64);
        std::ptr::copy(Heap::list_elem(list_ptr, at + 1), Heap::list_elem(list_ptr, at), (len - at - 1) * size);
        (*list_ptr).len = (len - 1) as u32;
    }
}

/// Clamp a possibly-negative, possibly-out-of-range slice bound against
/// `len`. Unlike `resolve_index`, this never errors — Python-style slicing
/// silently clamps to the valid range instead of raising on an out-of-range
/// bound.
fn clamp_bound(idx: i64, len: i64) -> i64 {
    let real_idx = if idx < 0 { len + idx } else { idx };
    real_idx.clamp(0, len)
}

/// Slice `list[start..end]` into a freshly-allocated list, following
/// Python-style semantics: bounds are clamped (never an error), negative
/// bounds count from the end, and `end < start` yields an empty list.
///
/// `start`/`end` use `i64::MIN`/`i64::MAX` as sentinels for "omitted" (i.e.
/// `list[:end]` / `list[start:]` / `list[:]`) — see codegen's `Slice` arm.
#[no_mangle]
pub extern "C" fn frog_list_slice(list: i64, start: i64, end: i64) -> i64 {
    let list_ptr = list as *const FrogList;
    let (len, size, ptrs) = unsafe { ((*list_ptr).len as i64, (*list_ptr).size as usize, (*list_ptr).ptrs as usize) };

    let s = if start == i64::MIN { 0 } else { clamp_bound(start, len) };
    let e = if end == i64::MAX { len } else { clamp_bound(end, len) };
    let count = (e.max(s) - s) as usize;

    with_heap(|heap| {
        let new_list = heap.alloc_list(count, size, ptrs);
        unsafe {
            (*new_list).len = count as u32;
            std::ptr::copy_nonoverlapping(Heap::list_elem(list_ptr, s as usize), (*new_list).data, count * size);
        }
        new_list as i64
    })
}

/// Deep-copy the heap value `w`, `Str`s included, so the result shares no
/// object with its source: what a consumer that keeps a view of a value calls
/// (`codegen::own_vals`). `w` may be `0` or an immediate, which is returned
/// unchanged. `w` may carry tag bits (an inline union's tagged pointer word),
/// and the copy carries the same tag.
#[no_mangle]
pub extern "C" fn frog_clone(w: i64) -> i64 {
    if !super::heap::is_heap_ptr(w) {
        return w;
    }
    with_heap(|heap| {
        let cloned = unsafe { heap.clone_obj(super::heap::heap_ptr(w)) };
        (cloned as i64) | (w & super::heap::TAG_MASK)
    })
}

/// Free the object `w` and everything it owns.
/// A no-op for immediates, scalars and null, so codegen may drop a slot that
/// was never filled or was already moved out of (both hold 0).
#[no_mangle]
pub extern "C" fn frog_drop(w: i64) {
    if !super::heap::is_heap_ptr(w) {
        return;
    }
    with_heap(|heap| unsafe { heap.drop_tree(super::heap::heap_ptr(w)) });
}

/// Start a `with Arena` region (`Heap::arena_enter`).
#[no_mangle]
pub extern "C" fn frog_arena_enter() {
    with_heap(|heap| heap.arena_enter());
}

/// The region's block has its result: allocation returns to the enclosing
/// allocator, so the result can be copied out (`Heap::arena_evac_begin`).
#[no_mangle]
pub extern "C" fn frog_arena_evac() {
    with_heap(|heap| heap.arena_evac_begin());
}

/// Free the region, once the result is copied out (`Heap::arena_release`).
#[no_mangle]
pub extern "C" fn frog_arena_release() {
    with_heap(|heap| heap.arena_release());
}

/// Free only the object `w` itself, not what it points at. Used for the
/// intermediate list that `keys`/`values`/`slice` build before deep-copying it.
#[no_mangle]
pub extern "C" fn frog_drop_shallow(w: i64) {
    if !super::heap::is_heap_ptr(w) {
        return;
    }
    with_heap(|heap| unsafe { heap.free_shallow(super::heap::heap_ptr(w)) });
}

/// Make room for one more element (`Heap::grow_list`). Codegen writes the element
/// itself, since only it knows the layout.
#[no_mangle]
pub extern "C" fn frog_list_grow(list: i64) {
    with_heap(|heap| unsafe { heap.grow_list(list as *mut FrogList) });
}

/// Append a one-word element, as codegen's `push_element` would.
#[cfg(test)]
pub(crate) fn push_word(list: i64, val: i64) {
    unsafe {
        let l = list as *mut FrogList;
        assert_eq!((*l).size, 8);
        if (*l).len == (*l).cap { frog_list_grow(list); }
        *(Heap::list_elem(l, (*l).len as usize) as *mut i64) = val;
        (*l).len += 1;
    }
}

/// Materialize `start..end` (end-exclusive) as a freshly-allocated
/// `List<Int>`. `end <= start` yields an empty list, matching `frog_list_slice`'s
/// "never errors, just clamps" convention rather than `frog_list_get`'s.
#[no_mangle]
pub extern "C" fn frog_range(start: i64, end: i64) -> i64 {
    let len = if end > start { (end - start) as usize } else { 0 };

    with_heap(|heap| {
        let list = heap.alloc_list(len, 8, 0);
        unsafe {
            (*list).len = len as u32;
            for i in 0..len {
                *(Heap::list_elem(list, i) as *mut i64) = start + i as i64;
            }
        }
        list as i64
    })
}

// ── Variant (nominal union member) operations ───────────────────────────────

/// Allocate a GC-managed `FrogVariant`: `tag` is the member's declaration
/// index, `nslots` its flattened payload width, `ptr_mask` marks which
/// slots are heap pointers — all computed at codegen time from
/// `TypeChecker::UnionDef`/`codegen::enum_field_leaf_types`. Payload slots
/// start zeroed; the caller (codegen's `VariantInit`) fills them in with
/// `frog_variant_set` right after this returns.
#[no_mangle]
pub extern "C" fn frog_alloc_variant(tag: i64, nslots: i64, ptr_mask: i64) -> i64 {
    with_heap(|heap| {
        heap.alloc_variant(tag as u32, nslots as usize, ptr_mask as u64) as i64
    })
}

/// A payload-less member of a *boxed* union is an immediate — the value
/// carries its own tag and there is nothing to dereference. See heap.rs's
/// "Word encoding" section.
#[no_mangle]
pub extern "C" fn frog_variant_tag(variant: i64) -> i64 {
    if !super::heap::is_heap_ptr(variant) {
        return super::heap::immediate_variant_tag(variant);
    }
    unsafe { (*(variant as *const FrogVariant)).tag as i64 }
}

/// Read raw payload slot `slot` — always in-bounds by construction (the
/// slot index is a compile-time constant computed from the variant's own
/// declared layout, never runtime-derived the way a list index is), so
/// unlike `frog_list_get` there is no bounds check here.
#[no_mangle]
pub extern "C" fn frog_variant_get(variant: i64, slot: i64) -> i64 {
    unsafe {
        let ptr = variant as *const FrogVariant;
        let data = (ptr as *const u8).add(std::mem::size_of::<FrogVariant>()) as *const i64;
        *data.add(slot as usize)
    }
}

#[no_mangle]
pub extern "C" fn frog_variant_set(variant: i64, slot: i64, val: i64) {
    unsafe {
        let ptr = variant as *mut FrogVariant;
        let data = (ptr as *mut u8).add(std::mem::size_of::<FrogVariant>()) as *mut i64;
        *data.add(slot as usize) = val;
    }
}

// ── GC diagnostics ───────────────────────────────────────────────────────────

/// Print a full heap dump to stderr. Callable as `heap_dump()` from froglang.
#[no_mangle]
pub extern "C" fn frog_heap_dump() {
    super::heap::heap_dump();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frog_alloc_str_and_len() {
        let s = b"world";
        let ptr = frog_alloc_str(s.as_ptr() as i64, s.len() as i64);
        assert_eq!(frog_str_len(ptr), 5);
    }

    #[test]
    fn test_frog_str_concat_len() {
        let a = b"foo";
        let b = b"bar";
        let pa = frog_alloc_str(a.as_ptr() as i64, a.len() as i64);
        let pb = frog_alloc_str(b.as_ptr() as i64, b.len() as i64);
        let pc = frog_str_concat(pa, pb);
        assert_eq!(frog_str_len(pc), 6);
    }

    #[test]
    fn test_frog_str_eq() {
        let a = b"abc";
        let b = b"abc";
        let c = b"xyz";
        let pa = frog_alloc_str(a.as_ptr() as i64, a.len() as i64);
        let pb = frog_alloc_str(b.as_ptr() as i64, b.len() as i64);
        let pc = frog_alloc_str(c.as_ptr() as i64, c.len() as i64);
        assert_eq!(frog_str_eq(pa, pb), 1);
        assert_eq!(frog_str_eq(pa, pc), 0);
    }

    #[test]
    fn test_frog_str_cmp() {
        let a = b"abc";
        let b = b"abd";
        let pa = frog_alloc_str(a.as_ptr() as i64, a.len() as i64);
        let pb = frog_alloc_str(b.as_ptr() as i64, b.len() as i64);
        assert_eq!(frog_str_cmp(pa, pb), -1);
        assert_eq!(frog_str_cmp(pb, pa), 1);
        assert_eq!(frog_str_cmp(pa, pa), 0);
    }

    #[test]
    fn test_frog_list_push_and_get() {
        let list = frog_alloc_list(2, 8, 0);
        push_word(list, 10);
        push_word(list, 20);
        push_word(list, 30);  // triggers realloc
        assert_eq!(frog_list_len(list), 3);
        assert_eq!(frog_list_get(list, 0, 0), 10);
        assert_eq!(frog_list_get(list, 1, 0), 20);
        assert_eq!(frog_list_get(list, 2, 0), 30);
    }

    /// Read a `FrogStr`'s bytes back into an owned Rust `String`, for
    /// asserting on what the new `repr`-leaf FFI functions allocated.
    fn read_str(ptr: i64) -> String {
        let p = ptr as *const FrogStr;
        unsafe {
            let len = (*p).len as usize;
            let data = (p as *const u8).add(std::mem::size_of::<FrogStr>());
            String::from_utf8_lossy(std::slice::from_raw_parts(data, len)).into_owned()
        }
    }

    #[test]
    fn test_frog_int_repr() {
        assert_eq!(read_str(frog_int_repr(42)), "42");
        assert_eq!(read_str(frog_int_repr(-7)), "-7");
    }

    #[test]
    fn test_frog_float_repr() {
        assert_eq!(read_str(frog_float_repr(1.0)), "1.0");
        assert_eq!(read_str(frog_float_repr(f64::INFINITY)), "inf");
    }

    #[test]
    fn test_frog_bool_repr() {
        assert_eq!(read_str(frog_bool_repr(1)), "true");
        assert_eq!(read_str(frog_bool_repr(0)), "false");
    }

    #[test]
    fn test_frog_str_repr_escapes_and_quotes() {
        let s = b"a\nb";
        let ptr = frog_alloc_str(s.as_ptr() as i64, s.len() as i64);
        assert_eq!(read_str(frog_str_repr(ptr)), "\"a\\nb\"");
    }

    #[test]
    fn test_frog_str_join() {
        // One word per element, a pointer: the
        // `List<Str>` layout `desugar_notation`'s `List<T>` arm produces.
        let list = frog_alloc_list(3, 8, 1);
        for s in [&b"a"[..], &b"b"[..], &b"c"[..]] {
            let ptr = frog_alloc_str(s.as_ptr() as i64, s.len() as i64);
            push_word(list, ptr);
        }
        let sep = b", ";
        let sep_ptr = frog_alloc_str(sep.as_ptr() as i64, sep.len() as i64);
        assert_eq!(read_str(frog_str_join(list, sep_ptr)), "a, b, c");
    }

    #[test]
    fn test_frog_str_join_empty_list_is_empty_string() {
        let list = frog_alloc_list(0, 8, 1);
        let sep = b", ";
        let sep_ptr = frog_alloc_str(sep.as_ptr() as i64, sep.len() as i64);
        assert_eq!(read_str(frog_str_join(list, sep_ptr)), "");
    }
}
