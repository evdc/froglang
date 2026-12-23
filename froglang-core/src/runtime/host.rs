//! The runtime half of the host-function embedding API — see
//! `plans/EMBEDDING.md`.
//!
//! A host (Rust) function compiled to a shim callable from JIT code has the
//! uniform signature `extern "C" fn(ctx: *mut FrogCtx, args: *const i64, out:
//! *mut i64)`. `FrogCtx` is that shim's only way to touch the heap — it
//! carries the executing `FrogState`'s `Heap` plus the struct/union
//! layout tables codegen itself uses, so a shim can build a `Str`/`List`/
//! struct/union value without any layout baked into it at compile time.
//!
//! Ownership across the boundary (plans/NOGC.md §6 step 3): a host function
//! **borrows** its arguments and **transfers** its result. Arguments are
//! read in place by `FromFrog`, either borrowed (`&str`) or copied out into
//! owned Rust values (`String`); the caller still owns them and frees them itself (`conventions::infer` treats every
//! host function as a borrower). A result is built from fresh objects by
//! `ToFrog` through this `FrogCtx` and written to `out`, and the caller
//! takes ownership of whatever it finds there, exactly as for any other
//! call's result. Nothing is rooted, since nothing is ever collected.

use std::cell::Cell;

use crate::frontend::typeck::{StructDefs, UnionDefs};
use crate::runtime::heap::{Heap, ACTIVE_HEAP, TASK_HEAP};

thread_local! {
    /// The `FrogCtx` for the `FrogState` currently executing on this
    /// thread, published by `FrogState::call_jit` around each JIT call —
    /// mirrors `heap::ACTIVE_HEAP`, kept separate because it carries strictly
    /// more (and shorter-lived: valid only inside one `call_jit`, not for
    /// the `FrogState`'s whole lifetime) than a heap pointer.
    static ACTIVE_CTX: Cell<*mut FrogCtx> = const { Cell::new(std::ptr::null_mut()) };
}

/// Publish `ctx` as the active one for the duration of `f`. Used by
/// `FrogState::call_jit`; nests correctly with re-entrant JIT calls the
/// same way `heap::JitFrameGuard` does, by saving and restoring rather than
/// clearing.
pub fn with_active_ctx<R>(ctx: &mut FrogCtx, f: impl FnOnce() -> R) -> R {
    let previous = ACTIVE_CTX.with(|c| c.replace(ctx as *mut FrogCtx));
    let result = f();
    ACTIVE_CTX.with(|c| c.set(previous));
    result
}

/// The runtime import a host-call site fetches its `ctx` argument from
/// (registered in `Codegen::new_with_hosts`, aliased to the frog-invisible
/// name `frog_ctx_current`). Never bakes a host address into JIT code —
/// see `plans/EMBEDDING.md`'s "Getting the ctx pointer without baking an
/// address".
#[no_mangle]
pub extern "C" fn frog_ctx_current() -> i64 {
    ACTIVE_CTX.with(|c| c.get() as i64)
}

/// AOT entry harness (`plans/AOT.md`, G5). The standalone-binary analogue of
/// `FrogState::call_jit`: publish this thread's `TASK_HEAP` as the active heap
/// (so every runtime `frog_*` call and host shim allocates into it through a
/// raw pointer, exactly as the JIT does with `FrogState::heap`), publish a
/// `FrogCtx` so host-function shims can fetch it via `frog_ctx_current`, then
/// run the program's `__frog_main` for its side effects and **discard** the
/// result — decision (a): a compiled program is a script, not a REPL entry, so
/// its final expression value is evaluated for effect and thrown away.
///
/// `entry` is `__frog_main`'s address (a C-ABI `(i64) -> i64` that writes its
/// top-level bindings into `out_ptr`). `out_ptr` is a caller-owned buffer wide
/// enough for those bindings. Nothing reads it back: the process exits, so
/// the bindings it names are never freed.
///
/// The `FrogCtx` carries *empty* struct/union tables (G6): no shipped
/// `ToFrog`/`FromFrog` impl consults them — they compute layout compositionally
/// from `leaves()` (`plans/EMBEDDING.md`, "AOT considerations") — so an AOT
/// binary needs no serialized type tables to marshal host arguments.
///
/// # Safety
/// `entry` must be a valid `__frog_main` address emitted by the object
/// backend. Intended to be called only from AOT-emitted `main`.
#[no_mangle]
pub unsafe extern "C" fn frog_rt_main(entry: usize, out_ptr: i64) -> i32 {
    let entry: extern "C" fn(i64) -> i64 = std::mem::transmute(entry);

    // A raw pointer to this thread's `Heap` without holding a `RefCell`
    // borrow open — so the short `TASK_HEAP.borrow_mut()` fallbacks inside
    // `with_heap` never conflict. Publishing it as `ACTIVE_HEAP` routes all
    // heap access through this pointer instead, mirroring `call_jit`.
    let heap_ptr = TASK_HEAP.with(|h| h.as_ptr());
    ACTIVE_HEAP.with(|p| p.set(heap_ptr));

    let empty_structs = StructDefs::default();
    let empty_unions = UnionDefs::default();
    let mut ctx = FrogCtx::new(heap_ptr, &empty_structs, &empty_unions);
    with_active_ctx(&mut ctx, || {
        entry(out_ptr);
    });

    ACTIVE_HEAP.with(|p| p.set(std::ptr::null_mut()));
    // The binary's `main` is the emitted C one, not Rust's `lang_start`, so
    // Rust's at-exit stdout flush never runs: anything a program wrote
    // after its last newline (`write_stdout("x")`) would sit in the
    // `LineWriter` and be lost when `main` returns. `frog_abort` flushes
    // for the same reason on the error path.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    0
}

/// What a host shim uses to read its arguments, build heap values, and
/// write its result. One instance lives on `FrogState::call_jit`'s stack
/// for the duration of one JIT entry — every host call made during that
/// entry sees the same `FrogCtx`, not a fresh one per call.
#[repr(C)]
pub struct FrogCtx {
    heap:    *mut Heap,
    structs: *const StructDefs,
    unions:  *const UnionDefs,
}

impl FrogCtx {
    /// # Safety
    /// `heap` must be a valid, exclusively-owned `Heap` for the duration
    /// this `FrogCtx` is published, and `structs`/`unions` must outlive it
    /// (both hold for `FrogState::call_jit`, which builds this from `self`
    /// and never lets it escape the call).
    pub unsafe fn new(heap: *mut Heap, structs: *const StructDefs, unions: *const UnionDefs) -> Self {
        FrogCtx { heap, structs, unions }
    }

    fn heap(&mut self) -> &mut Heap {
        unsafe { &mut *self.heap }
    }

    pub fn structs(&self) -> &StructDefs {
        unsafe { &*self.structs }
    }

    pub fn unions(&self) -> &UnionDefs {
        unsafe { &*self.unions }
    }

    /// Allocate a `Str` from `s`. The caller owns it once it is in `out`.
    pub fn alloc_str(&mut self, s: &str) -> i64 {
        self.heap().alloc_str(s.as_bytes()) as i64
    }

    /// Borrow a `Str` argument's bytes. `w` must be a live `FrogStr`
    /// pointer — true of any `Str`-typed argument slot, which the caller
    /// owns until the call returns.
    ///
    /// # Safety
    /// `w` must be a valid, live `FrogStr` pointer.
    pub unsafe fn str_of<'a>(&self, w: i64) -> &'a str {
        crate::runtime::heap::frog_str_as_str(w as *const crate::runtime::heap::FrogStr)
    }

    /// Allocate a `List<T>` of `stride`-wide elements (`stride == 1` for
    /// every non-struct `T` — see `FrogList`'s doc comment in `heap.rs`) from
    /// a flat, already-wire-formatted `i64` buffer. The list takes ownership
    /// of every object `elems` names.
    pub fn alloc_list(&mut self, elems: &[i64], stride: usize, ptr_mask: u64) -> i64 {
        let elem_count = if stride == 0 { 0 } else { elems.len() / stride.max(1) };
        let list = self.heap().alloc_list(elem_count, stride, ptr_mask);
        unsafe {
            (*list).len = elems.len() as u32;
            if !elems.is_empty() {
                std::ptr::copy_nonoverlapping(elems.as_ptr(), (*list).data, elems.len());
            }
        }
        list as i64
    }

    /// Borrow a `List`'s elements as one flat run of slots, `stride` per
    /// element (`alloc_list`'s convention).
    ///
    /// # Safety
    /// `w` must be a live `FrogList` pointer, unmodified for `'a` (true of
    /// an argument for the length of the host call, see `str_of`).
    pub unsafe fn list_slots<'a>(&self, w: i64) -> &'a [i64] {
        let list = w as *const crate::runtime::heap::FrogList;
        std::slice::from_raw_parts((*list).data, (*list).len as usize)
    }

    /// Allocate a `Dict<K, V>` from `entries` — a flat, already-wire-
    /// formatted buffer of `kstride + vstride`-wide `(key, value)` blocks,
    /// in the insertion order the resulting `Dict` should report. The dict
    /// takes ownership of every object `entries` names. `key_kind` is a `runtime::dict::KeyKind`
    /// discriminant. Builds the hash index in one pass (`rebuild`, the
    /// same one `Heap::clone_obj`'s `Dict` arm uses) rather than
    /// inserting one entry at a time.
    ///
    /// A duplicate key in `entries` is **not** deduplicated here — the
    /// caller (a `ToFrog` impl driven by a Rust collection that is itself
    /// already key-unique, e.g. `HashMap`) never produces one; passing
    /// one anyway leaves both entries in `entries` but only the *last*
    /// reachable through the index, the same "last write wins" a repeated
    /// key in a source-level Dict literal gets.
    pub fn alloc_dict(&mut self, entries: &[i64], kstride: usize, vstride: usize, ptr_mask: u64, key_kind: u32) -> i64 {
        use crate::runtime::dict::{hash_key, dict_index_mut, KeyKind};
        let stride = (kstride + vstride).max(1);
        let elem_count = if stride == 0 { 0 } else { entries.len() / stride };
        let dict = self.heap().alloc_dict(elem_count, kstride, vstride, ptr_mask, key_kind);
        unsafe {
            (*dict).len = elem_count as u32;
            if !entries.is_empty() {
                std::ptr::copy_nonoverlapping(entries.as_ptr(), (*dict).entries, entries.len());
            }
            let kind = KeyKind::from_u32(key_kind);
            let dict_entries = (*dict).entries;
            let mut pairs = (0..elem_count).map(|i| {
                let key = *dict_entries.add(i * stride);
                (hash_key(kind, key), i as u32)
            });
            dict_index_mut(dict).rebuild(&mut pairs);
        }
        dict as i64
    }

    /// Borrow a `Dict`'s entries as one flat run of slots, `kstride +
    /// vstride` per entry, in insertion order. `list_slots`' twin.
    ///
    /// # Safety
    /// As `list_slots`, for a `FrogDict`.
    pub unsafe fn dict_slots<'a>(&self, w: i64) -> &'a [i64] {
        let dict = w as *const crate::runtime::heap::FrogDict;
        // An empty dict may have no buffer at all (`Heap::alloc_dict`).
        if (*dict).len == 0 { return &[]; }
        let stride = ((*dict).kstride + (*dict).vstride) as usize;
        std::slice::from_raw_parts((*dict).entries, (*dict).len as usize * stride)
    }
}

/// The argument slots of a host call, borrowed for no longer than `_frame`
/// (a local of the shim). Without that tie `from_raw_parts` would let the
/// lifetime be anything, and a `#[frog_fn]` taking `&'static str` would
/// compile and dangle.
///
/// # Safety
/// `args` must point at `len` initialized slots, live for the whole call.
pub unsafe fn call_args<'a>(_frame: &'a (), args: *const i64, len: usize) -> &'a [i64] {
    std::slice::from_raw_parts(args, len)
}
