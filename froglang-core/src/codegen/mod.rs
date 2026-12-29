use std::collections::HashMap;
use std::mem::{offset_of, size_of};

use cranelift_codegen::ir::{condcodes::{FloatCC, IntCC}, types, AbiParam, BlockArg, InstBuilder, MachMemFlags, StackSlotData, StackSlotKind, TrapCode, Value};
use cranelift_codegen::{settings, settings::Configurable, Context};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_object::{ObjectBuilder, ObjectModule};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};

use crate::frontend::liveness;
use crate::frontend::views;
use crate::frontend::tokens::{Span, Spanned, Token};
use crate::frontend::typed_ast::{Arg, IterVia, Place, PlaceSeg, TypedExpr, TypedExprKind, TypedExprRef};
use crate::frontend::typeck::{UnionDef, UnionDefs, StructDefs, Type, numeric_join, is_positional_fields};
use crate::runtime::{ffi, heap, dict};
use crate::layout::ElemLayout;
use crate::runtime::heap::{FrogList, FrogVariant};

/// One entry per top-level `func`/lambda declared by `compile_entry`'s Pass
/// 1 — `plans/DATA.md` Stage 3's "fn-ptr → span" table. Keyed by declaration
/// order, not by address: nothing here needs a binary search today, since
/// the only consumer so far is `FrogState::source_map`, a linear lookup by
/// name or entry. `entry_id` is the same number `compile_entry` mangles into
/// the JIT symbol (`{name}__frogfn{entry_id}`) — pair it with
/// `FrogState::entry_sources` to recover the actual source text and
/// filename this declaration came from.
#[derive(Debug, Clone)]
pub struct FnSourceInfo {
    pub name: String,
    pub span: Span,
    pub entry_id: usize,
}

/// Interned string/byte literals, each emitted once as a module-local,
/// read-only data object and referenced by relocation (`symbol_value`) at
/// its use sites — never as a baked `bytes.as_ptr()` immediate, which points
/// into the compiler's own heap and is meaningless in an AOT object (and
/// which forced the now-deleted `string_arena` to keep those bytes alive for
/// the JIT call). See `plans/AOT.md`, G1.
///
/// The counter is module-global so a literal in a later REPL entry never
/// collides with an earlier entry's data symbol; the map dedups identical
/// bytes to one object (immutable, so sharing is always safe).
#[derive(Default)]
struct StrLiterals {
    map:  HashMap<Vec<u8>, DataId>,
    next: usize,
}

impl StrLiterals {
    /// The `DataId` of a read-only data object holding `bytes`, declaring and
    /// defining it on first sight and reusing it thereafter.
    fn intern(&mut self, module: &mut dyn Module, bytes: &[u8]) -> DataId {
        if let Some(&id) = self.map.get(bytes) {
            return id;
        }
        let name = format!("__frog_str_{}", self.next);
        self.next += 1;
        let id = module
            .declare_data(&name, Linkage::Local, /*writable=*/ false, /*tls=*/ false)
            .unwrap_or_else(|e| panic!("declare_data '{}' failed: {}", name, e));
        let mut desc = DataDescription::new();
        desc.define(bytes.to_vec().into_boxed_slice());
        module
            .define_data(id, &desc)
            .unwrap_or_else(|e| panic!("define_data '{}' failed: {}", name, e));
        self.map.insert(bytes.to_vec(), id);
        id
    }
}

/// Emit `(data_ptr, len)` SSA values for `bytes`, materializing a pointer to
/// its interned data object via a `symbol_value` relocation (AOT-clean;
/// resolves to an absolute address under the JIT, a relocation under
/// `cranelift-object`). Both the `StrLit` allocation path and the
/// `print_fragment` formatting path go through here.
fn emit_str_literal(bytes: &[u8], bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> (Value, Value) {
    let id = ctx.str_literals.intern(ctx.module, bytes);
    let gv = ctx.module.declare_data_in_func(id, bcx.func);
    let ptr = bcx.ins().symbol_value(types::I64, gv);
    let len = bcx.ins().iconst(types::I64, bytes.len() as i64);
    (ptr, len)
}

pub struct Codegen<M: Module> {
    pub module: M,
    /// Interned string/byte literal data objects — see `StrLiterals`.
    str_literals: StrLiterals,
    func_ids: HashMap<String, FuncId>,
    builder_ctx: FunctionBuilderContext,
    /// Names registered via `new_with_hosts` — every one of them also has a
    /// `func_ids` entry, like any other callable, but `compile_call` needs
    /// to know *which* names go through the uniform `(ctx, args, out)` shim
    /// calling convention instead of a plain Cranelift call. See
    /// `plans/EMBEDDING.md`.
    host_fns: std::collections::HashSet<String>,
    /// `plans/DATA.md` Stage 3's source map — one entry per top-level
    /// `func`/lambda ever declared, across every entry. Append-only within
    /// an entry; a failed entry truncates back via `restore_source_map`,
    /// mirroring `func_ids`' own checkpoint/restore pair.
    source_map: Vec<FnSourceInfo>,
}

/// The JIT-backed `Codegen` — what `run`/REPL (`state.rs`) drive. The
/// generic `Codegen<M>` exists so the shared emission passes can also be
/// driven by a `cranelift-object` `ObjectModule` for AOT (`plans/AOT.md`,
/// G2); everything JIT-specific (constructing the module, `finalize_definitions`,
/// `get_finalized_function`) lives in `impl Codegen<JITModule>`.
pub type JitCodegen = Codegen<JITModule>;

/// Per-function-compilation context threaded through `compile_expr`.
struct Ctx<'a> {
    func_ids:      &'a HashMap<String, FuncId>,
    module:        &'a mut dyn Module,
    str_literals:  &'a mut StrLiterals,
    /// Field layout for every registered struct, from `TypeChecker::struct_defs`.
    /// Structs are represented unboxed: a struct-typed value is never one
    /// SSA `Value`, it's flattened into as many `Value`s as it has leaf
    /// scalar/heap fields (recursively, for nested struct fields) — see
    /// `struct_fields` and `compile_expr_multi`.
    structs:       &'a StructDefs,
    /// Layout for every registered nominal union, from
    /// `TypeChecker::union_defs`. Consulted to resolve a variant's field
    /// name to a slot offset (`enum_field_leaf_types`); the *width* a union
    /// value flattens to comes from `union_layout`/`struct_fields`, not from
    /// here. An inline union (`union_is_inline`, the common case) is as many
    /// `Value`s as its `UnionLayout` has columns, exactly like a struct;
    /// only the boxed fallback is a single `runtime::heap::FrogVariant`
    /// pointer.
    unions:        &'a UnionDefs,
    /// Anonymous-union "shapes" (keyed by their `Debug`-formatted member
    /// list — stable identity for the same union type) currently being
    /// printed, innermost call last — see `print_union`. A union-typed
    /// struct field is stored as a single opaque boxed pointer, never
    /// flattened (that's what makes a self-referential type like
    /// `data Node is Add(lhs: Node, ...) | ...` representable at all), so
    /// printing one recursively re-derives the same union type at codegen
    /// time with no static bound on depth — `print_union` uses this stack
    /// to detect that recursion and fail clearly instead of emitting an
    /// unbounded branch tree.
    printing_unions: Vec<String>,
    /// The same stack for `eq_union`, which recurses through a union member's
    /// fields exactly as printing does and hits the same wall on a
    /// self-referential type. Kept separate from `printing_unions` because
    /// the two walks nest independently — a comparison inside a `print`
    /// argument is not a recursion.
    comparing_unions: Vec<String>,
    /// This function's own `mut` parameters (name, type), in declaration
    /// order — empty for `build_main_body`'s entry function, which never
    /// has parameters. Consulted by every `return_`-emitting site
    /// (`build_func_body`'s tail, and `compile_return`'s early exit) via
    /// `mut_param_copyout` to append each one's final value after the
    /// ordinary return — see `TypedExprKind::Function`'s doc comment.
    mut_params:    Vec<(String, Type)>,
    /// The `Variable` of each leaf of `mut_params`, in the same order.
    mut_vars:      Vec<Variable>,
    /// This function/entry's move-vs-copy analysis (`liveness::analyze_body`/
    /// `analyze_entry`), consulted by `compile_expr_multi`'s `TypedExprKind::Var`
    /// arm: a `Move`-classified read is the name's last use, so an owned
    /// binding hands its value over instead of being copied by its consumer.
    liveness:      liveness::Liveness,
    /// Operands a later sibling would disturb while they are held
    /// (`views::pinned`). See `pin_vals`.
    pinned:        std::collections::HashSet<crate::frontend::typed_ast::NodeId>,
    /// See `Codegen::host_fns`.
    host_fns:      &'a std::collections::HashSet<String>,
    /// Set just before compiling an expression whose value nobody uses (a
    /// non-tail statement, a discarding loop's body), and consumed on entry to
    /// `compile_expr_multi`, so it applies to that one node. A discarded block or
    /// conditional does not own its result out of its frames (see `own_vals`).
    discard_next: bool,
    /// The slots that own heap values (NOGC §6 step 2),
    /// innermost last. A `Block` frame holds bindings, which live until the
    /// block ends. A statement frame holds the temporaries that statement
    /// produced, which end with it. Dropping a frame frees whatever its slots
    /// still hold, and leaves every slot holding 0. Early exits drop them all.
    frames: Vec<Frame>,
    /// Owned temporaries by their SSA value, so a consumer that keeps a value can
    /// take it back out of its frame (`take_vals`).
    temp_of: HashMap<Value, (Variable, u32)>,
    /// How many conditionals and loops enclose the code being compiled. A
    /// temporary taken at the depth it was registered at is taken on every path
    /// to the end of its frame, so its drop is not emitted (see `take_vals`).
    depth: u32,
    /// The pointer-column variables that hold values this function owns. A read
    /// of any other binding (a borrowed parameter, an earlier entry's binding)
    /// is a borrowed view, and in an owning position it is copied. Keyed by
    /// `Variable`, not by name, so a shadowing declaration is its own owner.
    owned_vars: VarSet,
    /// The variables declared in a scope that is still open (the entry's top level
    /// counts as one). An assignment to one of these is a rebinding, so it must
    /// not register the variable again in an inner frame, or the outer binding
    /// would be freed at the inner block's end. One entry per declaration.
    known: Vec<Variable>,
    /// For each `with Arena` block being compiled, innermost last: how many
    /// frames were open outside it. The frames above that index hold arena
    /// objects, whose drops are no-ops, so an early exit skips them.
    arena_marks: Vec<usize>,
    /// The span of the expression `compile_expr_multi` is working on, so a copy
    /// made while compiling it can say where it is (`CopySite`).
    cur_span: Span,
}

/// One deep copy that codegen made because a consumer kept a value some other
/// owner still holds (`own_vals`): the `implicit-copy` lint's finding
/// (`plans/NOGC.md` §1.4, item 5). `span` is the expression that kept the value
/// (a call whose argument is passed by value, an assignment, a list literal),
/// and `ty` is the copied value's type.
#[derive(Debug, Clone)]
pub struct CopySite {
    pub span: Span,
    pub ty: Type,
}

thread_local! {
    /// `Some` while a caller wants the copy sites of the compile in progress
    /// (`frog check --copies`). Off by default, so ordinary compiles log nothing.
    static COPY_LOG: std::cell::RefCell<Option<Vec<CopySite>>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// Spans under `#deny(implicit_copy)` for the compile in progress, and the
    /// implicit copies found inside them. A copy site is denied when the
    /// expression that kept the value lies within one of the spans.
    static DENY_COPY: std::cell::RefCell<(Vec<Span>, Vec<CopySite>)> = const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
}

/// Set the `#deny(implicit_copy)` spans (`TypeChecker::take_deny_copy_spans`)
/// the next compile on this thread checks, and clear earlier findings.
pub fn set_deny_copy_spans(spans: Vec<Span>) {
    DENY_COPY.with(|d| *d.borrow_mut() = (spans, Vec::new()));
}

/// The implicit copies the last compile made inside a denied span, in compile
/// order. Also clears the spans.
pub fn take_denied_copies() -> Vec<CopySite> {
    DENY_COPY.with(|d| std::mem::take(&mut *d.borrow_mut()).1)
}

/// Start collecting `CopySite`s on this thread. Pair with `take_copy_log`.
pub fn start_copy_log() {
    COPY_LOG.with(|l| *l.borrow_mut() = Some(Vec::new()));
}

/// Stop collecting and return what was found, in compile order.
pub fn take_copy_log() -> Vec<CopySite> {
    COPY_LOG.with(|l| l.borrow_mut().take().unwrap_or_default())
}

/// One scope of owned slots (see `Ctx::frames`).
struct Frame {
    /// True for a block's frame (bindings), false for a statement's (temporaries).
    block: bool,
    slots: Vec<Variable>,
}

/// True iff a slot of this type is a pointer column — a word that may own
/// an object, which drops and clones test with `heap::is_heap_ptr`.
///
/// `Type::Union` is included for both shapes: a boxed union's word is a
/// `FrogVariant` pointer or an immediate, and an inline union's *pointer*
/// columns are exactly what `struct_fields` labels with the union type (its
/// scalar columns are labelled `Type::Int` and are deliberately excluded —
/// a raw `Int` carries no tag bits and must never be followed).
pub fn is_heap_ty(ty: &Type) -> bool {
    matches!(ty, Type::Str | Type::Union(_)) || ty.is_list() || ty.is_dict()
}

/// The largest number of members a union can have and still be laid out
/// inline. Member tags occupy the low 3 bits of the tag word (see heap.rs's
/// "Word encoding"), where `0` is reserved for a plain untagged pointer and
/// `7` for immediates — leaving `1..=6`. A wider union falls back to the
/// boxed one-slot representation.
pub const MAX_INLINE_UNION_MEMBERS: usize = 6;

/// The runtime tag for member `index` of an inline union's *normalized*
/// member list. `Type::normalize` flattens, dedups and sorts, so this is
/// stable for a given type regardless of how it was spelled.
pub fn member_tag(index: usize) -> u32 {
    (index + 1) as u32
}

/// True iff the union `members` is laid out inline (flattened into
/// `UnionLayout`'s slots) rather than boxed into a one-slot `FrogVariant`.
///
/// Boxing is forced by two things, both static properties of the type
/// alone — representation must never depend on *where* a value sits, or
/// `let d: Discount = order.discount` would need a conversion at every
/// field read:
///
///   * more than `MAX_INLINE_UNION_MEMBERS` members — there is no tag left
///     to give them;
///   * self-reference. `data Tree is Leaf | Node(v: Int, l: Tree, r: Tree)`
///     cannot be flattened into a finite slot count. RUNTIME.md sketches
///     unboxing the node while leaving its children boxed; that needs a
///     box/unbox conversion at every field boundary, so this implementation
///     boxes the whole type instead — exactly today's behaviour for such a
///     type, i.e. conservative, not a regression.
pub fn union_is_inline(members: &[Type], structs: &StructDefs) -> bool {
    members.len() <= MAX_INLINE_UNION_MEMBERS && !union_is_recursive(members, structs)
}

/// Is this union reachable from itself by following member types and their
/// struct fields? Only *inline* containment counts: a `List(Tree)` field is
/// a plain pointer, so it breaks the cycle, and so does a nested union that
/// is itself boxed. Struct cycles that never pass through a union are
/// already rejected by `hoist_data_decls`, so the `seen` set here is a
/// belt-and-braces terminator rather than the thing doing the work.
fn union_is_recursive(members: &[Type], structs: &StructDefs) -> bool {
    fn reaches(target: &[Type], ty: &Type, structs: &StructDefs, seen: &mut Vec<Type>) -> bool {
        // `as_struct_name` returns `None` for `List` (it excludes it by
        // construction), so a `List(Tree)` field is never recursed into —
        // it's a pointer regardless of element type, so it breaks the
        // cycle, same as before `Type::Named` collapsed `List`/`Struct`.
        if ty.as_struct_name().is_some() {
            // Cycle detection is over the *type*, not the bare name: two
            // instantiations of one generic struct share a name but are
            // different layouts, and treating the second as "already seen"
            // would cut the walk short.
            if seen.iter().any(|s| s == ty) { return false; }
            seen.push(ty.clone());
            let hit = structs.get(ty).is_some_and(|fields| {
                fields.iter().any(|(_, f)| reaches(target, f, structs, seen))
            });
            seen.pop();
            return hit;
        }
        match ty {
            Type::Union(ms) => {
                ms.as_slice() == target
                    || ms.iter().any(|m| reaches(target, m, structs, seen))
            },
            _ => false,
        }
    }
    members.iter().any(|m| reaches(members, m, structs, &mut Vec::new()))
}

/// True iff a word of this leaf type carries no tag bits of its own, so an
/// enclosing union may overlay its own member tag onto the same word.
///
/// A `Str`/`List` pointer is 8-byte aligned with three spare low bits. A
/// union leaf is not: an inline union's slot 0 already holds *its* tag, and
/// a boxed union's word may be an immediate (`(t << 3) | 7`). Overlaying a
/// second tag on either corrupts it — RUNTIME.md's second open question.
fn overlay_safe(leaf_ty: &Type) -> bool {
    matches!(leaf_ty, Type::Str) || leaf_ty.is_list() || leaf_ty.is_dict()
}

/// Slot layout of an inline union (`union_is_inline`).
///
/// Slot 0 always holds the member tag. Every member's fields are flattened
/// (`struct_fields`) and partitioned by static pointer-ness — that partition
/// is the point of the whole scheme, since it is what makes each slot's
/// pointer-ness a property of the *column* rather than of the value in it.
/// The columns are, in order:
///
///   [ tag+ptr_0 | ptr_1 .. ptr_{P-1} | scalar_0 .. scalar_{S-1} ]
///
/// with `P = max over members(#pointer leaves)` and `S = max over
/// members(#scalar leaves)`. The tag rides in the low 3 bits of pointer slot
/// 0 (a member with no pointer leaves leaves the rest of that word zero, so
/// its slot 0 is just the small tag `1..=6`, which masks to `0` and is
/// correctly not followed).
///
/// When some member's first pointer leaf is itself tagged (`overlay_safe`
/// is false for it), the tag cannot share that word and gets a column of its
/// own instead:
///
///   [ tag | ptr_0 .. ptr_{P-1} | scalar_0 .. scalar_{S-1} ]
///
/// costing one extra slot. Either way the tag is slot 0 and is read with
/// `w & 7`, and slots `0..ptr_end` are exactly the pointer columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnionLayout {
    /// Number of pointer columns.
    pub ptrs: usize,
    /// The widest member's pointer-leaf count — `ptrs` before the forced
    /// minimum of one that hosting the tag imposes. `0` means *no* member
    /// ever puts a pointer in this union at all, so its tag column holds
    /// nothing but a small tag: it owns nothing, so it is not registered for
    /// a drop. `data Discount is NoDiscount | Percent(pct: Int)
    /// | ...` is the case that matters — it is a union by type and pure
    /// scalars by content.
    pub ptrs_used: usize,
    /// Number of scalar columns.
    pub scalars: usize,
    /// True when the tag has a column to itself (see above).
    pub dedicated_tag: bool,
}

impl UnionLayout {
    /// Slot index of this member's pointer leaf `i`.
    pub fn ptr_slot(&self, i: usize) -> usize {
        if self.dedicated_tag { 1 + i } else { i }
    }
    /// Slot index of this member's scalar leaf `i`.
    pub fn scalar_slot(&self, i: usize) -> usize {
        self.ptr_end() + i
    }
    /// One past the last pointer slot. Slot 0 is included even when it
    /// is a dedicated tag: a bare tag `1..=6` masks to zero, so following it
    /// is harmless and keeps the mask contiguous.
    pub fn ptr_end(&self) -> usize {
        if self.dedicated_tag { 1 + self.ptrs } else { self.ptrs }
    }
    pub fn width(&self) -> usize {
        self.ptr_end() + self.scalars
    }
    /// True iff the tag shares slot 0 with a pointer, so reading that
    /// pointer back out needs the tag bits masked off.
    pub fn tag_shares_slot0(&self) -> bool {
        !self.dedicated_tag
    }
    /// Can slot `i` ever hold a heap pointer? False for the scalar columns,
    /// and false for the tag column whenever the tag has it to itself — a
    /// word that only ever holds `1..=6` owns nothing, so it needs no drop.
    pub fn slot_is_scannable(&self, i: usize) -> bool {
        if i >= self.ptr_end() { return false; }
        if self.dedicated_tag { i >= 1 } else { self.ptrs_used > 0 }
    }
}

/// The flattened leaves one union member contributes. `Type::None` (and
/// `Type::Never`, which cannot occur in a value) carry nothing at all — a
/// payload-less member *is* its tag.
fn member_leaf_types(member: &Type, structs: &StructDefs) -> Vec<Type> {
    if matches!(member, Type::None | Type::Never) {
        return Vec::new();
    }
    struct_fields(member, structs).into_iter().map(|(_, t)| t).collect()
}

/// Partition one member's already-flattened leaves into `(pointer leaves,
/// scalar leaves)`, each as `(leaf_index, leaf_type)` so a caller can put
/// them back in declaration order.
fn partition_leaves(leaves: &[Type]) -> (Vec<(usize, Type)>, Vec<(usize, Type)>) {
    let mut ptrs = Vec::new();
    let mut scalars = Vec::new();
    for (i, t) in leaves.iter().enumerate() {
        if is_heap_ty(t) { ptrs.push((i, t.clone())); } else { scalars.push((i, t.clone())); }
    }
    (ptrs, scalars)
}

/// Compute an inline union's layout directly from each member's already-
/// flattened leaf list — the core every `StructDefs`-based caller below
/// reduces to after calling `member_leaf_types`. Exposed so a host-side
/// derive (`froglang_macros`) can build a layout purely compositionally,
/// from its own `leaves()`, with no `StructDefs` lookup at all — see
/// `plans/EMBEDDING.md`.
pub fn union_layout_of_leaves(member_leaves: &[Vec<Type>]) -> UnionLayout {
    let mut ptrs = 0usize;
    let mut scalars = 0usize;
    let mut dedicated_tag = false;
    for leaves in member_leaves {
        let (p, s) = partition_leaves(leaves);
        ptrs = ptrs.max(p.len());
        scalars = scalars.max(s.len());
        if let Some((_, first)) = p.first() {
            if !overlay_safe(first) { dedicated_tag = true; }
        }
    }
    let ptrs_used = ptrs;
    if !dedicated_tag {
        // Slot 0 doubles as pointer column 0, so there is always at least
        // one pointer column to host the tag.
        ptrs = ptrs.max(1);
    }
    UnionLayout { ptrs, ptrs_used, scalars, dedicated_tag }
}

/// Compute `members`'s inline layout. Only valid when `union_is_inline`.
pub fn union_layout(members: &[Type], structs: &StructDefs) -> UnionLayout {
    let member_leaves: Vec<Vec<Type>> = members.iter().map(|m| member_leaf_types(m, structs)).collect();
    union_layout_of_leaves(&member_leaves)
}

/// For each leaf in `leaves` (one member's flattened leaf list, in
/// declaration order), the slot it occupies in the enclosing inline union
/// — plus whether that slot's low bits also hold the tag (so a reader must
/// mask, and a writer must `bor` the tag in). The leaf-list-only core
/// `member_slot_map`/a host-side derive both reduce to.
pub fn member_slot_map_of_leaves(leaves: &[Type], layout: &UnionLayout) -> Vec<(usize, bool)> {
    let mut out = vec![(0usize, false); leaves.len()];
    let (mut p, mut s) = (0usize, 0usize);
    for (i, t) in leaves.iter().enumerate() {
        if is_heap_ty(t) {
            let slot = layout.ptr_slot(p);
            out[i] = (slot, slot == 0 && layout.tag_shares_slot0());
            p += 1;
        } else {
            out[i] = (layout.scalar_slot(s), false);
            s += 1;
        }
    }
    out
}

/// For each of `member`'s leaves, in declaration order, the slot it occupies
/// in the enclosing inline union — plus whether that slot's low bits also
/// hold the tag (so a reader must mask, and a writer must `bor` the tag in).
pub(crate) fn member_slot_map(member: &Type, layout: &UnionLayout, structs: &StructDefs) -> Vec<(usize, bool)> {
    member_slot_map_of_leaves(&member_leaf_types(member, structs), layout)
}

/// Pack one member's flattened leaf values into an inline union's slots.
///
/// `leaf_vals` are `member_leaf_types(member_ty)`'s values in declaration
/// order (empty for a payload-less member — a payload-less member *is* its
/// tag). Every slot the member does not occupy is written as `0`, which
/// fails `heap::is_heap_ptr` and so owns nothing. OR-ing the tag into a
/// pointer's spare low bits does not change which object it names.
fn pack_union_member(
    members: &[Type],
    member_ty: &Type,
    tag: u32,
    leaf_vals: &[Value],
    bcx: &mut FunctionBuilder,
    structs: &StructDefs,
) -> Vec<Value> {
    let layout = union_layout(members, structs);
    let leaf_tys = member_leaf_types(member_ty, structs);
    debug_assert_eq!(
        leaf_tys.len(), leaf_vals.len(),
        "union member {} contributes {} leaves but {} values were supplied",
        member_ty, leaf_tys.len(), leaf_vals.len(),
    );
    let map = member_slot_map(member_ty, &layout, structs);

    let mut slots: Vec<Option<Value>> = vec![None; layout.width()];
    for (i, (slot, shares_tag)) in map.iter().enumerate() {
        let mut w = to_i64_repr(bcx, &leaf_tys[i], leaf_vals[i]);
        if *shares_tag {
            // `heap::heap_ptr` masks the tag off again.
            w = bcx.ins().bor_imm_s(w, tag as i64);
        }
        slots[*slot] = Some(w);
    }
    // Slot 0 always carries the tag. It is already written when this
    // member's first pointer leaf landed there; otherwise the tag stands
    // alone, and `1..=6` masks to `0`, so it names no object.
    if slots[0].is_none() {
        slots[0] = Some(bcx.ins().iconst(types::I64, tag as i64));
    }
    let zero = bcx.ins().iconst(types::I64, 0);
    slots.into_iter().map(|o| o.unwrap_or(zero)).collect()
}

/// Runtime analog of `pack_union_member`, for building an inline union's
/// slots directly from Rust (`host.rs`'s marshalling impls) rather than
/// emitting Cranelift IR. `leaf_vals` are already in wire format — unlike
/// `pack_union_member`'s `Value`s, there is no `to_i64_repr` conversion to
/// do here, only slot placement and tag OR-ing. Takes every member's
/// already-flattened leaf list directly, so a host-side derive can call
/// this with no `StructDefs` lookup at all — see `plans/EMBEDDING.md`.
pub fn pack_union_member_runtime_of_leaves(
    member_leaves: &[Vec<Type>],
    member_index: usize,
    tag: u32,
    leaf_vals: &[i64],
) -> Vec<i64> {
    let layout = union_layout_of_leaves(member_leaves);
    let map = member_slot_map_of_leaves(&member_leaves[member_index], &layout);
    debug_assert_eq!(
        map.len(), leaf_vals.len(),
        "union member {} contributes {} leaves but {} values were supplied",
        member_index, map.len(), leaf_vals.len(),
    );
    let mut slots: Vec<Option<i64>> = vec![None; layout.width()];
    for (i, (slot, shares_tag)) in map.iter().enumerate() {
        let mut w = leaf_vals[i];
        if *shares_tag {
            w |= tag as i64;
        }
        slots[*slot] = Some(w);
    }
    if slots[0].is_none() {
        slots[0] = Some(tag as i64);
    }
    slots.into_iter().map(|o| o.unwrap_or(0)).collect()
}

/// The inverse of `pack_union_member_runtime_of_leaves`: recover
/// `member_index`'s flattened leaf values from an inline union's `slots`,
/// masking the tag off any pointer leaf that shared a column with it.
pub fn unpack_union_member_runtime_of_leaves(
    member_leaves: &[Vec<Type>],
    member_index: usize,
    slots: &[i64],
) -> Vec<i64> {
    let layout = union_layout_of_leaves(member_leaves);
    let map = member_slot_map_of_leaves(&member_leaves[member_index], &layout);
    map.iter()
        .map(|(slot, shares_tag)| {
            let w = slots[*slot];
            if *shares_tag { w & !(heap::TAG_MASK) } else { w }
        })
        .collect()
}

/// Given a union's normalized `members` (in tag order — `member_tag(i)` is
/// member `i`'s runtime tag) and a `(marker type, leaf list)` association
/// built in *declaration* order — the shape a derive macro naturally has,
/// since it only knows source order, not the sorted order `Type::normalize`
/// produces at run time — reorder into normalized order so a caller can
/// index `pack_union_member_runtime_of_leaves`/
/// `unpack_union_member_runtime_of_leaves` by normalized index. Used by
/// `froglang_macros`' `#[derive(FrogUnion)]`; panics if some normalized
/// member has no declared counterpart, which cannot happen for a
/// correctly-generated declaration.
pub fn reorder_member_leaves_by_marker(members: &[Type], declared: &[(Type, Vec<Type>)]) -> Vec<Vec<Type>> {
    members.iter().map(|m| {
        declared.iter().find(|(marker, _)| marker == m)
            .unwrap_or_else(|| panic!(
                "union member {} not found among declared variants {:?}",
                m, declared.iter().map(|(t, _)| t).collect::<Vec<_>>(),
            ))
            .1.clone()
    }).collect()
}


/// The inverse of `pack_union_member`: recover `member_ty`'s flattened leaf
/// values from an inline union's `slots`, in declaration order.
///
/// The caller must already know — from a preceding tag test — that `slots`
/// really holds this member. The leaves are views of the union's own
/// objects: masking the tag off does not change which object that is.
fn unpack_union_member(
    members: &[Type],
    member_ty: &Type,
    slots: &[Value],
    bcx: &mut FunctionBuilder,
    structs: &StructDefs,
) -> Vec<Value> {
    let layout = union_layout(members, structs);
    let leaf_tys = member_leaf_types(member_ty, structs);
    let map = member_slot_map(member_ty, &layout, structs);
    let mut out = Vec::with_capacity(leaf_tys.len());
    for (i, (slot, shares_tag)) in map.iter().enumerate() {
        let mut w = slots[*slot];
        if *shares_tag {
            w = bcx.ins().band_imm_s(w, !heap::TAG_MASK);
        }
        out.push(from_i64_repr(bcx, &leaf_tys[i], w));
    }
    out
}

/// Emit the runtime test "this inline union currently holds the member at
/// normalized index `index`" — one `and` and one compare against a constant,
/// with no load and no branch on representation.
fn emit_inline_tag_test(bcx: &mut FunctionBuilder, slots: &[Value], index: usize) -> Value {
    let tag_bits = bcx.ins().band_imm_s(slots[0], heap::TAG_MASK);
    bcx.ins().icmp_imm_s(IntCC::Equal, tag_bits, member_tag(index) as i64)
}

/// The normalized-member index of nominal union `enum_name`'s variant
/// `variant`.
///
/// A nominal union's declaration order and its `Type::Union`'s member order
/// are different things — `Type::normalize` sorts members by display string
/// — and the typed AST carries the *declaration* index (`VariantInit.tag`,
/// `IsVariant.tag`). Inline layout keys the runtime tag and the slot map off
/// the normalized position, so every nominal-union site converts here.
fn nominal_member_index(members: &[Type], enum_name: &str, variant: &str) -> usize {
    let want = Type::strukt(format!("{}.{}", enum_name, variant));
    members.iter().position(|m| *m == want).unwrap_or_else(|| {
        panic!("variant {}.{} is not a member of its own union's normalized member list", enum_name, variant)
    })
}

/// True iff a value of this type crosses an ABI boundary or a `Conditional`
/// merge block as more than one flat Cranelift value (see `struct_fields`):
/// a struct, or an inline union.
fn is_multi_leaf_type(ty: &Type, structs: &StructDefs) -> bool {
    if ty.is_struct() { return true; }
    match ty {
        Type::Union(members) => union_is_inline(members, structs),
        _ => false,
    }
}

/// Compute the pointer mask for a flattened leaf list (`struct_fields`'s
/// output) about to be embedded in a heap aggregate of 8-byte slots: a boxed
/// `FrogVariant`'s payload or a `Dict`'s entry. (A `List`'s element has an
/// `ElemLayout` instead.)
///
/// Bit `i` set means "drop and clone read slot `i` and apply the uniform
/// `heap::is_heap_ptr`/`heap::heap_ptr` rule". Every word in the system uses one
/// encoding (heap.rs, "Word encoding"), so there is nothing conditional left to
/// express — this replaces the old `(ptr_mask, cond_mask, boxed_tags)` triple
/// and the one-scalar-union-shape-per-aggregate restriction that came with
/// it. A scalar column is *not* marked: a raw `Int` carries no tag bits and
/// could otherwise be mistaken for an address.
pub fn ptr_mask_of<'a>(leafs: impl IntoIterator<Item = &'a Type>) -> i64 {
    let mut mask: i64 = 0;
    for (i, t) in leafs.into_iter().enumerate() {
        if is_heap_ty(t) { mask |= 1i64 << i; }
    }
    mask
}

/// Recursively flatten `ty` into its ordered leaf `(dotted_path, Type)`
/// list. For any non-struct type, returns a single `("", ty)` pair — the
/// empty path lets `var_key` degrade to exactly today's plain `vars["name"]`
/// scheme for every existing scalar type, so nothing about non-struct
/// codegen changes. For a struct type, recurses into each declared
/// field (in declaration order) so a struct-typed field is expanded inline
/// rather than nested, e.g. `Company{ceo: Person{name, age}}` flattens to
/// `[("ceo.name", Str), ("ceo.age", Int)]`.
pub fn struct_fields(ty: &Type, structs: &StructDefs) -> Vec<(String, Type)> {
    if ty.is_struct() {
        // A generic instantiation's concrete layout (`TRAITS.md` Stage 3a)
        // is registered under this same key — the `Type` itself — by
        // `TypeChecker::materialize_struct`/`instantiate_struct` while
        // typeck runs, so by the time codegen calls this, every
        // instantiation appearing anywhere in the typed program is
        // already present.
        let fields = structs.get(ty).cloned().unwrap_or_default();
        let mut out = Vec::new();
        for (fname, fty) in fields {
            for (sub_path, sub_ty) in struct_fields(&fty, structs) {
                let path = if sub_path.is_empty() { fname.clone() } else { format!("{}.{}", fname, sub_path) };
                out.push((path, sub_ty));
            }
        }
        return out;
    }
    match ty {
        // An inline union (`union_is_inline`) is flattened into its
        // `UnionLayout` columns instead of boxing: pointer columns first —
        // slot 0 carrying the member tag — then scalar columns. Each leaf
        // gets a distinct synthetic path (`$p0`, `$s1`, ...) so `var_key`
        // gives it its own binding, and each carries a leaf *type* that
        // states its column's static pointer-ness: the union type itself
        // for a pointer column (`is_heap_ty` is true for it), plain `Int`
        // for a scalar column. That is the whole trick — every consumer
        // downstream (`ptr_mask_of`, `heap_leaves`, `reg_heap`) reads
        // pointer-ness off the column and needs no tag at all.
        Type::Union(members) if union_is_inline(members, structs) => {
            let l = union_layout(members, structs);
            union_columns(&l, ty).into_iter()
                .enumerate()
                .map(|(i, col)| {
                    let name = if i < l.ptr_end() { format!("$p{}", i) } else { format!("$s{}", i - l.ptr_end()) };
                    (name, col)
                })
                .collect()
        },
        _ => vec![(String::new(), ty.clone())],
    }
}

/// The column *types* an inline union of layout `l` flattens to: pointer
/// columns first — slot 0 carrying the member tag — then scalar columns. A
/// column no member ever puts a pointer in is labelled a plain `Int`, so
/// nothing downstream follows it or registers it for a drop (`UnionLayout::
/// slot_is_scannable`); every other pointer column is labelled `union_ty`
/// itself (`is_heap_ty` is true for it). This is `struct_fields`'s inline-
/// union arm factored out so a host-side derive's `leaves()` (`host.rs`)
/// can compute the same columns from a `UnionLayout` it built itself via
/// `union_layout_of_leaves`, with no `StructDefs` involved.
pub fn union_columns(l: &UnionLayout, union_ty: &Type) -> Vec<Type> {
    let mut out = Vec::with_capacity(l.width());
    for i in 0..l.ptr_end() {
        let col = if l.slot_is_scannable(i) { union_ty.clone() } else { Type::Int };
        out.push(col);
    }
    for _ in 0..l.scalars { out.push(Type::Int); }
    out
}

/// Pick out, from one value's flattened leaves, the raw words that may own
/// an object — the leaves whose column is a pointer column. An embedder
/// holding the value frees these (`Heap::drop_word`) when it is done.
///
/// `vals` and `leaf_tys` are aligned 1:1, `leaf_tys` being `struct_fields`'s
/// output for the value's type. Under the uniform word encoding (heap.rs) this
/// is a straight filter on the column type: `drop_word` applies
/// `is_heap_ptr` itself, so a tag-only or immediate word is harmless.
pub fn heap_leaves(vals: &[i64], leaf_tys: &[(String, Type)]) -> Vec<i64> {
    let mut out = Vec::new();
    for (i, (_, ty)) in leaf_tys.iter().enumerate() {
        let Some(&v) = vals.get(i) else { break };
        if is_heap_ty(ty) { out.push(v); }
    }
    out
}

/// Build the `vars` map key for leaf `leaf_path` (from `struct_fields`) of
/// the binding named `base`. For a scalar binding (`leaf_path == ""`) this
/// is just `base` — identical to every key used before structs existed.
fn var_key(base: &str, leaf_path: &str) -> String {
    if leaf_path.is_empty() { base.to_string() } else { format!("{}.{}", base, leaf_path) }
}

/// Read back the current (possibly rebound, by a `PlaceAssign` or plain
/// reassignment inside the body) value of each of `ctx.mut_params`'
/// flattened `Variable`(s), in parameter order — the copy-out half of a
/// `mut` parameter. Called at every `return_`-emitting site
/// (`build_func_body`'s tail, `compile_return`'s early exit) to append
/// after the ordinary return values, matching the extra `AbiParam`s
/// `make_sig` appends to the signature in the same order. Each value leaves
/// the callee, so its slot is cleared: the caller now owns it, and the
/// frame drop must not free it.
///
/// The variables are the parameters' own (`Ctx::mut_vars`), not a lookup by
/// name: an early `return` inside a block that shadows a `mut` parameter must
/// still hand back the parameter, not the shadow.
fn mut_param_copyout(bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Vec<Value> {
    let mut out = Vec::new();
    let params = ctx.mut_params.clone();
    let mut next = 0;
    for (_, ty) in &params {
        for (_, lty) in struct_fields(ty, ctx.structs) {
            let var = ctx.mut_vars[next];
            next += 1;
            out.push(bcx.use_var(var));
            if is_heap_ty(&lty) {
                let zero = bcx.ins().iconst(types::I64, 0);
                bcx.def_var(var, zero);
            }
        }
    }
    out
}

/// The raw funnel for reading a binding named `name`: one `use_var` per
/// flattened leaf, no cloning. Factored out of `compile_expr_multi`'s `Var`
/// arm so `compile_expr_multi_transient` can call it directly and bypass
/// that arm's cloning — see its doc comment for why.
#[inline]
fn read_var_raw(name: &str, ty: &Type, bcx: &mut FunctionBuilder, vars: &Vars, structs: &StructDefs) -> Vec<Value> {
    struct_fields(ty, structs).iter().map(|(path, _)| {
        let key = var_key(name, path);
        let var = *vars.get(&key)
            .unwrap_or_else(|| panic!("unbound variable in codegen: {}", key));
        bcx.use_var(var)
    }).collect()
}

/// Compile `expr` for a *transient* consumer: one that reads a pointer only
/// to address through it (a list index, a struct/union field, a loop's
/// `iterable`) and stores nothing new. A `Var` target is read straight from
/// its binding, so even on the name's last use the binding keeps its value
/// (and drops it at its scope's end) rather than moving it into the
/// statement just to be read.
#[inline]
fn compile_expr_multi_transient(expr: &Spanned<TypedExpr>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    match &expr.item.kind {
        TypedExprKind::Var(name) => {
            let vals = read_var_raw(name, &expr.item.ty, bcx, vars, ctx.structs);
            pin_vals(expr, vals, bcx, ctx)
        }
        _ => compile_expr_multi(expr, bcx, vars, ctx),
    }
}

/// `compile_expr_multi_transient` for a single-leaf transient target.
#[inline]
fn compile_expr_transient(expr: &Spanned<TypedExpr>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Value {
    let vals = compile_expr_multi_transient(expr, bcx, vars, ctx);
    assert_eq!(vals.len(), 1, "compile_expr_transient on a multi-leaf expression");
    vals[0]
}

// ── Inline heap-object access ────────────────────────────────────────────────
//
// Reading a list element, reading or writing a variant payload slot, and
// appending to a list with spare capacity are each a single load or store at
// an offset fixed by the object's own layout.  Routing them through the
// `frog_*` FFI symbols made them opaque out-of-line calls instead, and those
// calls — not the memory traffic they perform — dominated the `orders`
// benchmark's profile.  The hot paths below emit the memory operation
// directly.  Only the uncommon paths (list growth, an index fault) stay calls.

/// Flags for accesses to a live heap object: the pointer came from `alloc`, so
/// it is non-null and 8-byte aligned, and every offset here is derived from
/// the object's declared layout, so nothing can trap.
fn heap_mem() -> MachMemFlags { MachMemFlags::trusted() }

/// `elem_ty`'s leaves, and where each is in an element of a `List<elem_ty>`.
/// Codegen always knows the element type, so it computes the layout and never
/// loads the header's copy of the size, which is there for the type-blind
/// runtime (drop, clone, slice).
fn elem_layout(elem_ty: &Type, ctx: &Ctx) -> (Vec<(String, Type)>, ElemLayout) {
    let leafs = struct_fields(elem_ty, ctx.structs);
    let layout = ElemLayout::of(leafs.iter().map(|(_, t)| t));
    (leafs, layout)
}

/// Allocate an empty list with room for `cap` elements of `layout`.
fn emit_alloc_list(bcx: &mut FunctionBuilder, ctx: &mut Ctx, cap: Value, layout: &ElemLayout) -> Value {
    let size = bcx.ins().iconst(types::I64, layout.size as i64);
    let ptrs = bcx.ins().iconst(types::I64, layout.ptrs as i64);
    let callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_alloc_list"], bcx.func);
    let call = bcx.ins().call(callee, &[cap, size, ptrs]);
    bcx.inst_results(call)[0]
}

/// Address of element `index` of `list`, which the caller knows is in range.
/// Reloads `data` on each use rather than hoisting it, since a push can
/// reallocate the buffer out from under a cached copy.
fn list_elem_addr(bcx: &mut FunctionBuilder, list: Value, index: Value, layout: &ElemLayout) -> Value {
    let data = bcx.ins().load(types::I64, heap_mem(), list, offset_of!(FrogList, data) as i32);
    let byte_off = if layout.size == 1 { index } else { bcx.ins().imul_imm_s(index, layout.size as i64) };
    bcx.ins().iadd(data, byte_off)
}

/// `list`'s element count.
fn emit_list_len(bcx: &mut FunctionBuilder, list: Value) -> Value {
    let raw = bcx.ins().load(types::I32, heap_mem(), list, offset_of!(FrogList, len) as i32);
    bcx.ins().uextend(types::I64, raw)
}

/// Address of element `index` of `list`, for a user-written index: a negative
/// one counts from the end, and one still out of range aborts through
/// `frog_index_out_of_bounds`. The element's leaves are at `layout`'s offsets
/// from the result, which is valid until the list next grows.
///
/// Leaves the builder in a fresh block, past the bounds check.
fn emit_list_elem_addr(bcx: &mut FunctionBuilder, ctx: &mut Ctx, list: Value, index: Value, layout: &ElemLayout) -> Value {
    let len = emit_list_len(bcx, list);
    let real = match const_i64(bcx, index) {
        Some(c) if c >= 0 => index,
        _ => {
            let wrapped = bcx.ins().iadd(index, len);
            let is_neg = bcx.ins().icmp_imm_s(IntCC::SignedLessThan, index, 0);
            bcx.ins().select(is_neg, wrapped, index)
        }
    };
    // Unsigned, so an index still negative after wrapping fails it too.
    let in_range = bcx.ins().icmp(IntCC::UnsignedLessThan, real, len);

    let fault_bb = bcx.create_block();
    let ok_bb    = bcx.create_block();
    bcx.set_cold_block(fault_bb);
    bcx.ins().brif(in_range, ok_bb, &[], fault_bb, &[]);

    bcx.switch_to_block(fault_bb);
    bcx.seal_block(fault_bb);
    let id = ctx.func_ids["frog_index_out_of_bounds"];
    let callee = ctx.module.declare_func_in_func(id, bcx.func);
    bcx.ins().call(callee, &[index, len]);
    // Never returns; see `emit_div_fault_branch`.
    bcx.ins().trap(TrapCode::user(5).expect("nonzero trap code"));

    bcx.switch_to_block(ok_bb);
    bcx.seal_block(ok_bb);
    list_elem_addr(bcx, list, real, layout)
}

/// Load `leafs`, which are leaves `first..` of the element of `layout` at `addr`.
fn load_leaves(bcx: &mut FunctionBuilder, addr: Value, layout: &ElemLayout, first: usize, leafs: &[(String, Type)]) -> Vec<Value> {
    leafs.iter().enumerate()
        .map(|(i, (_, lty))| bcx.ins().load(cl_type(lty), heap_mem(), addr, layout.offset(first + i)))
        .collect()
}

/// Store `vals` as leaves `first..` of the element of `layout` at `addr`.
fn store_leaves(bcx: &mut FunctionBuilder, addr: Value, layout: &ElemLayout, first: usize, vals: &[Value]) {
    for (i, v) in vals.iter().enumerate() {
        bcx.ins().store(heap_mem(), *v, addr, layout.offset(first + i));
    }
}

/// Push a new scope of owned slots (see `Ctx::frames`).
fn push_frame(ctx: &mut Ctx, block: bool) {
    ctx.frames.push(Frame { block, slots: Vec::new() });
}

/// A deep copy of the heap word `v` (`frog_clone`), or `v`
/// itself when it holds no heap object. The test is `heap::is_heap_ptr`, done
/// inline, since most union words are immediates and a call for them is wasted.
fn emit_clone_word(bcx: &mut FunctionBuilder, ctx: &mut Ctx, v: Value) -> Value {
    let tag = bcx.ins().band_imm_s(v, heap::TAG_MASK);
    let not_immediate = bcx.ins().icmp_imm_s(IntCC::NotEqual, tag, heap::TAG_IMMEDIATE);
    let addr = bcx.ins().band_imm_s(v, !heap::TAG_MASK);
    let has_object = bcx.ins().icmp_imm_s(IntCC::NotEqual, addr, 0);
    let go = bcx.ins().band(not_immediate, has_object);
    let call_bb = bcx.create_block();
    let done_bb = bcx.create_block();
    bcx.append_block_param(done_bb, types::I64);
    bcx.ins().brif(go, call_bb, &[], done_bb, &[BlockArg::from(v)]);
    bcx.switch_to_block(call_bb);
    bcx.seal_block(call_bb);
    let id = ctx.func_ids["frog_clone"];
    let callee = ctx.module.declare_func_in_func(id, bcx.func);
    let call = bcx.ins().call(callee, &[v]);
    let cloned = bcx.inst_results(call)[0];
    bcx.ins().jump(done_bb, &[BlockArg::from(cloned)]);
    bcx.switch_to_block(done_bb);
    bcx.seal_block(done_bb);
    let out = bcx.block_params(done_bb)[0];
    out
}

/// Call `frog_drop` on the word `v`, but only when it holds a heap object, which
/// is the test `heap::is_heap_ptr` makes: an immediate (tag 7) or a null word has
/// nothing to free, and most union words are immediates. The check is inline so
/// that a dead slot costs a few instructions and no call.
fn emit_drop_word(bcx: &mut FunctionBuilder, ctx: &mut Ctx, v: Value) {
    let id = ctx.func_ids["frog_drop"];
    let tag = bcx.ins().band_imm_s(v, heap::TAG_MASK);
    let not_immediate = bcx.ins().icmp_imm_s(IntCC::NotEqual, tag, heap::TAG_IMMEDIATE);
    let addr = bcx.ins().band_imm_s(v, !heap::TAG_MASK);
    let has_object = bcx.ins().icmp_imm_s(IntCC::NotEqual, addr, 0);
    let go = bcx.ins().band(not_immediate, has_object);
    let call_bb = bcx.create_block();
    let done_bb = bcx.create_block();
    bcx.ins().brif(go, call_bb, &[], done_bb, &[]);
    bcx.switch_to_block(call_bb);
    bcx.seal_block(call_bb);
    let callee = ctx.module.declare_func_in_func(id, bcx.func);
    bcx.ins().call(callee, &[v]);
    bcx.ins().jump(done_bb, &[]);
    bcx.switch_to_block(done_bb);
    bcx.seal_block(done_bb);
}

/// Free whatever `var` holds and leave it holding 0, so it is a no-op to drop again.
fn drop_var(bcx: &mut FunctionBuilder, ctx: &mut Ctx, var: Variable) {
    // Code after a `return` is unreachable: the block it lands in has no
    // predecessors and must stay empty. Dropping there is never observed.
    if bcx.is_unreachable() { return; }
    let v = bcx.use_var(var);
    emit_drop_word(bcx, ctx, v);
    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.def_var(var, zero);
}

/// Pop the innermost frame, dropping every slot it still holds.
fn pop_frame(bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    let frame = ctx.frames.pop().expect("pop_frame without a matching push_frame");
    for var in frame.slots.iter().copied() {
        if let Some(pos) = ctx.known.iter().rposition(|k| *k == var) {
            ctx.known.remove(pos);
        }
    }
    // The frame's temporaries end with it, so none of them can be taken any more.
    if !frame.slots.is_empty() {
        ctx.temp_of.retain(|_, (var, _)| !frame.slots.contains(var));
    }
    for var in frame.slots.into_iter().rev() {
        drop_var(bcx, ctx, var);
    }
}

/// Drop the innermost frame's slots now, without popping it (a loop's skip path).
fn drop_top_frame_slots(bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    let vars: Vec<Variable> = ctx.frames.last().map(|f| f.slots.iter().rev().copied().collect()).unwrap_or_default();
    for var in vars {
        drop_var(bcx, ctx, var);
    }
}

/// Compile one iteration's body. A `collect` loop keeps the value in its result
/// list. A discarding loop compiles the body as discarded (`Ctx::discard_next`):
/// its temporaries end with the iteration's frame, and nothing is copied out.
fn compile_loop_body(bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx, result_list: Option<Value>, body: &Spanned<TypedExpr>) {
    ctx.discard_next = result_list.is_none();
    let body_vals = compile_expr_multi(body, bcx, vars, ctx);
    if let Some(list_ptr) = result_list {
        let body_vals = own_vals(bcx, ctx, &body.item.ty, body_vals);
        let (_, layout) = elem_layout(&body.item.ty, ctx);
        push_element(bcx, ctx, list_ptr, &body_vals, &layout);
        take_vals(bcx, ctx, &body_vals);
    }
}

/// Drop every slot of every open frame, for an early exit that leaves the whole function.
fn drop_all_frames(bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    // Frames inside a `with Arena` hold arena objects, which the exit already
    // released and whose drops would have been no-ops.
    let open = ctx.arena_marks.first().copied().unwrap_or(ctx.frames.len());
    let vars: Vec<Variable> = ctx.frames[..open].iter().rev()
        .flat_map(|f| f.slots.iter().rev().copied()).collect();
    for var in vars {
        drop_var(bcx, ctx, var);
    }
}

/// Free each heap leaf of `vals` now (for a value nobody will use).
fn drop_vals(bcx: &mut FunctionBuilder, ctx: &mut Ctx, ty: &Type, vals: &[Value]) {
    if bcx.is_unreachable() { return; }
    for (v, (_, lty)) in vals.iter().zip(struct_fields(ty, ctx.structs)) {
        if is_heap_ty(&lty) {
            emit_drop_word(bcx, ctx, *v);
        }
    }
}

/// Register each heap leaf of `vals` as owned by the current statement: it is
/// dropped when that statement ends unless a consumer takes it (`take_vals`).
fn reg_heap(bcx: &mut FunctionBuilder, ctx: &mut Ctx, ty: &Type, vals: &[Value]) {
    if ctx.frames.is_empty() { return; }
    for (v, (_, lty)) in vals.iter().zip(struct_fields(ty, ctx.structs)) {
        if !is_heap_ty(&lty) { continue; }
        let var = bcx.declare_var(types::I64);
        bcx.def_var(var, *v);
        ctx.frames.last_mut().expect("checked non-empty").slots.push(var);
        ctx.temp_of.insert(*v, (var, ctx.depth));
    }
}

/// A consumer keeps `vals`: remove them from their frame so they are not dropped
/// there. A value that was never registered (a scalar, or a view) is left alone.
///
/// When the take happens at the same depth as the registration, every path from
/// the registration to the frame's end runs through it: the depth counts only
/// enclosing conditionals and loops, so no branch can leave the value owned.
/// Then the slot is removed and its drop is never emitted. The take still clears
/// the variable, so a drop emitted earlier (an early return) stays harmless.
fn take_vals(bcx: &mut FunctionBuilder, ctx: &mut Ctx, vals: &[Value]) {
    for v in vals {
        if let Some((var, depth)) = ctx.temp_of.remove(v) {
            let zero = bcx.ins().iconst(types::I64, 0);
            bcx.def_var(var, zero);
            if depth == ctx.depth {
                for f in ctx.frames.iter_mut().rev() {
                    if let Some(pos) = f.slots.iter().position(|slot| *slot == var) {
                        f.slots.remove(pos);
                        break;
                    }
                }
            }
        }
    }
}

/// Bind a new owned leaf `var` to the innermost block frame, which drops it at
/// the block's end. With no block frame open (the entry's top level), the binding
/// is persistent, so it is registered with nothing.
fn register_binding(ctx: &mut Ctx, var: Variable) {
    ctx.known.push(var);
    if let Some(f) = ctx.frames.iter_mut().rev().find(|f| f.block) {
        f.slots.push(var);
    }
}

/// Make every heap leaf of `vals` owned by the current statement.
/// A temporary already is. A view (a read of storage some other owner holds) is
/// copied here, and the copy registered as a temporary. A consumer that keeps a
/// value calls this where it reads the value, so the copy is taken at the same
/// point in evaluation order as the read, and calls `take_vals` once it has stored
/// the value. A consumer that only reads a value calls neither, and copies nothing.
fn own_vals(bcx: &mut FunctionBuilder, ctx: &mut Ctx, ty: &Type, vals: Vec<Value>) -> Vec<Value> {
    if bcx.is_unreachable() { return vals; }
    let leafs = struct_fields(ty, ctx.structs);
    let mut out = Vec::with_capacity(vals.len());
    let mut logged = false;
    for (v, (_, lty)) in vals.into_iter().zip(leafs.iter()) {
        if is_heap_ty(lty) && !ctx.temp_of.contains_key(&v) {
            if !logged {
                logged = true;
                COPY_LOG.with(|l| {
                    if let Some(log) = l.borrow_mut().as_mut() {
                        log.push(CopySite { span: ctx.cur_span, ty: ty.clone() });
                    }
                });
                DENY_COPY.with(|d| {
                    let mut d = d.borrow_mut();
                    let sp = ctx.cur_span;
                    if d.0.iter().any(|w| (w.start.line, w.start.col) <= (sp.start.line, sp.start.col)
                                        && (sp.end.line, sp.end.col) <= (w.end.line, w.end.col)) {
                        d.1.push(CopySite { span: sp, ty: ty.clone() });
                    }
                });
            }
            let copy = emit_clone_word(bcx, ctx, v);
            reg_heap(bcx, ctx, lty, &[copy]);
            out.push(copy);
        } else {
            out.push(v);
        }
    }
    out
}

/// `expr`'s value, just computed. If something evaluated while its consumer
/// still holds it would write to or free what it reads (`Ctx::pinned`), a view
/// is copied now; the statement owns the copy, and the consumer sees the value
/// `expr` had when it was evaluated.
fn pin_vals(expr: &Spanned<TypedExpr>, vals: Vec<Value>, bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Vec<Value> {
    if ctx.pinned.contains(&expr.item.id) { own_vals(bcx, ctx, &expr.item.ty, vals) } else { vals }
}

/// `own_vals` then `take_vals`: for a consumer that stores the value right away.
fn keep_vals(bcx: &mut FunctionBuilder, ctx: &mut Ctx, ty: &Type, vals: Vec<Value>) -> Vec<Value> {
    let vals = own_vals(bcx, ctx, ty, vals);
    take_vals(bcx, ctx, &vals);
    vals
}

/// `list` is a fresh shell whose elements some other owner still
/// holds (`keys`, `values`, `slice`). Return a deep copy that owns its elements,
/// and free the shell alone.
fn own_shared_list(bcx: &mut FunctionBuilder, ctx: &mut Ctx, list: Value) -> Value {
    if bcx.is_unreachable() { return list; }
    let clone_id = ctx.func_ids["frog_clone"];
    let clone_ref = ctx.module.declare_func_in_func(clone_id, bcx.func);
    let call = bcx.ins().call(clone_ref, &[list]);
    let owned = bcx.inst_results(call)[0];
    let shallow_id = ctx.func_ids["frog_drop_shallow"];
    let shallow_ref = ctx.module.declare_func_in_func(shallow_id, bcx.func);
    bcx.ins().call(shallow_ref, &[list]);
    owned
}

/// What a `for` loop does with each body value: discard it (a statement
/// loop) or collect it into a fresh list (a comprehension). `Collect`
/// carries the element layout the result list must be allocated with;
/// `compile_for_loop` does that allocation itself, once it knows how long
/// the iterable is.
enum LoopOutput {
    Discard,
    Collect(ElemLayout),
}

/// Byte offset of payload slot `slot` within a `FrogVariant`.
fn variant_slot_offset(slot: usize) -> i32 {
    (size_of::<FrogVariant>() + slot * 8) as i32
}

/// Append one element, whose leaves are `vals`, to `list`. Spare capacity is the
/// common case, so the element is stored inline and only making room is a call.
/// An element with no leaves (`data E()`) stores nothing and still counts.
fn push_element(bcx: &mut FunctionBuilder, ctx: &mut Ctx, list: Value, vals: &[Value], layout: &ElemLayout) {
    let len = bcx.ins().load(types::I32, heap_mem(), list, offset_of!(FrogList, len) as i32);
    let cap = bcx.ins().load(types::I32, heap_mem(), list, offset_of!(FrogList, cap) as i32);
    let has_room = bcx.ins().icmp(IntCC::UnsignedLessThan, len, cap);

    let grow_bb  = bcx.create_block();
    let store_bb = bcx.create_block();
    bcx.set_cold_block(grow_bb);
    bcx.ins().brif(has_room, store_bb, &[], grow_bb, &[]);

    bcx.switch_to_block(grow_bb);
    bcx.seal_block(grow_bb);
    let grow = ctx.module.declare_func_in_func(ctx.func_ids["frog_list_grow"], bcx.func);
    bcx.ins().call(grow, &[list]);
    bcx.ins().jump(store_bb, &[]);

    bcx.switch_to_block(store_bb);
    bcx.seal_block(store_bb);
    let index = bcx.ins().uextend(types::I64, len);
    let addr = list_elem_addr(bcx, list, index, layout);
    store_leaves(bcx, addr, layout, 0, vals);
    let next_len = bcx.ins().iadd_imm_s(len, 1);
    bcx.ins().store(heap_mem(), next_len, list, offset_of!(FrogList, len) as i32);
}

/// Emit the runtime test `val is <the variant at index `tag`>` for an enum
/// value of `def`'s enum, as an `I8` boolean.
///
/// Which code this needs comes down to which representations `val` can
/// actually have (see heap.rs's "Immediate (unboxed) values"):
///
///   * the tested variant is payload-less — then it is unboxed, and every
///     other value of this enum (boxed or not) has a different bit pattern,
///     so the whole test is one comparison against a constant;
///   * the enum has no payload-less variant at all — then `val` is always a
///     pointer, so the tag can be loaded unconditionally;
///   * otherwise `val` may be an immediate, which can never match a
///     payload-carrying variant but must not be dereferenced to find that
///     out — so the load is guarded by the low-bit test.
fn emit_is_variant(bcx: &mut FunctionBuilder, val: Value, def: &UnionDef, tag: u32) -> Value {
    let target_is_unit = def.common.is_empty()
        && def.variants.get(tag as usize).is_some_and(|(_, fs)| fs.is_empty());
    let any_unit = def.common.is_empty()
        && def.variants.iter().any(|(_, fs)| fs.is_empty());
    emit_tag_test(bcx, val, target_is_unit, any_unit, tag)
}

/// Shared by `emit_is_variant` (a nominal union's own declared tag scheme)
/// and codegen's anonymous-union `TypeTag` test — same runtime shapes
/// (see heap.rs's "Immediate (unboxed) values"), different source of the
/// `target_is_immediate`/`any_immediate` facts (a nominal union's
/// `UnionDef` vs. an anonymous union's flat `Type::Union` member list,
/// where the only immediate member can ever be `Type::None` — see
/// `TypedExprKind::Widen`'s doc comment).
///
/// Which code this needs comes down to which representations `val` can
/// actually have:
///
///   * the tested member is immediate — then every other value of this
///     union (boxed or not) has a different bit pattern, so the whole test
///     is one comparison against a constant;
///   * the union has no immediate member at all — then `val` is always a
///     pointer, so the tag can be loaded unconditionally;
///   * otherwise `val` may be an immediate, which can never match a
///     boxed member but must not be dereferenced to find that out — so the
///     load is guarded by the low-bit test.
fn emit_tag_test(bcx: &mut FunctionBuilder, val: Value, target_is_immediate: bool, any_immediate: bool, tag: u32) -> Value {
    if target_is_immediate {
        return bcx.ins().icmp_imm_s(IntCC::Equal, val, heap::immediate_variant(tag));
    }

    if !any_immediate {
        let actual = bcx.ins().load(types::I32, heap_mem(), val, offset_of!(FrogVariant, tag) as i32);
        return bcx.ins().icmp_imm_s(IntCC::Equal, actual, tag as i64);
    }

    let boxed_bb = bcx.create_block();
    let done_bb  = bcx.create_block();
    bcx.append_block_param(done_bb, types::I8);

    let tag_bits = bcx.ins().band_imm_s(val, heap::TAG_MASK);
    let is_immediate = bcx.ins().icmp_imm_s(IntCC::Equal, tag_bits, heap::TAG_IMMEDIATE);
    let no = bcx.ins().iconst(types::I8, 0);
    bcx.ins().brif(is_immediate, done_bb, &[BlockArg::from(no)], boxed_bb, &[]);

    bcx.switch_to_block(boxed_bb);
    bcx.seal_block(boxed_bb);
    let actual = bcx.ins().load(types::I32, heap_mem(), val, offset_of!(FrogVariant, tag) as i32);
    let matched = bcx.ins().icmp_imm_s(IntCC::Equal, actual, tag as i64);
    bcx.ins().jump(done_bb, &[BlockArg::from(matched)]);

    bcx.switch_to_block(done_bb);
    bcx.seal_block(done_bb);
    bcx.block_params(done_bb)[0]
}

/// Allocate a `FrogVariant`-shaped box holding `flat_vals` (already-computed
/// leaf values, e.g. from `struct_fields`-flattening a struct, or a single
/// scalar) tagged `tag`, and store them in. Shared by `VariantInit` (a
/// nominal union's non-nullary member) and `TypedExprKind::Widen` (boxing a
/// scalar or plain struct into an anonymous union) — both need exactly the
/// same runtime shape, just reached from different typed-AST nodes.
fn box_into_variant(tag: u32, flat_vals: &[Value], flat_types: &[Type], bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Value {
    let tag_val    = bcx.ins().iconst(types::I64, tag as i64);
    let nslots_val = bcx.ins().iconst(types::I64, flat_vals.len() as i64);
    let mask_val   = bcx.ins().iconst(types::I64, ptr_mask_of(flat_types));

    let alloc_id  = ctx.func_ids["frog_alloc_variant"];
    let alloc_ref = ctx.module.declare_func_in_func(alloc_id, bcx.func);
    let call      = bcx.ins().call(alloc_ref, &[tag_val, nslots_val, mask_val]);
    let ptr       = bcx.inst_results(call)[0];
    for (i, (v, t)) in flat_vals.iter().zip(flat_types.iter()).enumerate() {
        let wire = to_i64_repr(bcx, t, *v);
        bcx.ins().store(heap_mem(), wire, ptr, variant_slot_offset(i));
    }
    ptr
}

/// A set of Cranelift `Variable`s (which are not `Hash`).
#[derive(Default)]
pub struct VarSet(std::collections::HashSet<u32>);

impl VarSet {
    fn insert(&mut self, v: Variable) { self.0.insert(v.as_u32()); }
    fn contains(&self, v: &Variable) -> bool { self.0.contains(&v.as_u32()) }
}

/// The name -> Cranelift `Variable` map of the function (or entry) being
/// compiled, one entry per *leaf* of a binding (`var_key`), with lexical
/// scoping.
///
/// A declaration (`let`/`mut`, a loop variable, a match or `catch` binder)
/// gets a fresh `Variable` through `declare_fresh_var`, which remembers what
/// the name meant before. A scope that ends (`open`/`close`: a block, a loop
/// iteration, a conditional branch, a `with Arena` body) puts those meanings
/// back, so an inner binding that shadows an outer one never touches it.
/// This mirrors `TypeChecker::in_scope`, which is what decides which scopes
/// exist; every scope opened there must be opened here.
pub struct Vars {
    map: HashMap<String, Variable>,
    /// What each shadowing declaration displaced, in order: the key and its
    /// previous `Variable`, or `None` if the key was unbound.
    log: Vec<(String, Option<Variable>)>,
    /// How many scopes are open. At 0 a declaration is a persistent top-level
    /// binding of a REPL entry: nothing restores it.
    depth: usize,
    /// The variables that hold a pointer column, so that a top-level
    /// redeclaration knows which old leaves to release.
    heap: VarSet,
}

impl Vars {
    fn new() -> Self {
        Vars { map: HashMap::new(), log: Vec::new(), depth: 0, heap: VarSet::default() }
    }
    fn get(&self, key: &str) -> Option<&Variable> { self.map.get(key) }
    /// Open a scope; pass the result to `close`.
    fn open(&mut self) -> usize {
        self.depth += 1;
        self.log.len()
    }
    /// End the scope `open` returned `mark` for: every key a declaration in it
    /// shadowed means what it meant before.
    fn close(&mut self, mark: usize) {
        self.depth -= 1;
        while self.log.len() > mark {
            let (key, old) = self.log.pop().expect("length checked");
            match old {
                Some(v) => { self.map.insert(key, v); }
                None => { self.map.remove(&key); }
            }
        }
    }
}

impl std::ops::Index<&String> for Vars {
    type Output = Variable;
    fn index(&self, key: &String) -> &Variable { &self.map[key] }
}

/// Look up `name`'s Cranelift `Variable`, declaring a fresh one (with `ty`'s
/// Cranelift type) the first time this name is bound. Reusing the same
/// `Variable` across reassignments — instead of a raw `Value` in a plain
/// `HashMap`, as this codebase used to do — is what lets Cranelift's own SSA
/// construction (`use_var`/`def_var`) insert the phi nodes a reassignment
/// inside a diverging branch or loop body needs; a raw `Value` computed in
/// one block is only valid in blocks it dominates, which a branch/loop body
/// generally isn't, and reading it back afterward is a codegen-time
/// dominance-verifier crash (see [[project_reassignment_dominance_bug]] —
/// this function exists to fix that class of bug).
///
/// For a reassignment or lookup only: a declaration uses `declare_fresh_var`.
fn get_or_declare_var(
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    name: &str,
    ty: &Type,
) -> Variable {
    if let Some(&v) = vars.get(name) {
        return v;
    }
    let v = bcx.declare_var(cl_type(ty));
    vars.map.insert(name.to_string(), v);
    if is_heap_ty(ty) { vars.heap.insert(v); }
    v
}

/// Declare a new variable for the declaration of `key`, which shadows
/// whatever the name meant in an enclosing scope (or earlier in this one):
/// the old meaning comes back when the scope ends (`Vars::close`).
fn declare_fresh_var(
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    key: &str,
    ty: &Type,
) -> Variable {
    let v = bcx.declare_var(cl_type(ty));
    let old = vars.map.insert(key.to_string(), v);
    if vars.depth > 0 {
        vars.log.push((key.to_string(), old));
    }
    if is_heap_ty(ty) { vars.heap.insert(v); }
    v
}

/// A persistent top-level binding (scope depth 0 of a REPL entry) is about to
/// be redeclared as `name`: nothing owns the old one's leaves but the
/// environment, which is replacing it, so release them now and forget the
/// keys (the new binding may have a different type, hence different leaves).
fn release_top_level_binding(bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx, name: &str) {
    let prefix = format!("{}.", name);
    let keys: Vec<String> = vars.map.keys()
        .filter(|k| k.as_str() == name || k.starts_with(&prefix))
        .cloned().collect();
    for k in keys {
        let v = vars.map.remove(&k).expect("key just listed");
        if vars.heap.contains(&v) {
            drop_var(bcx, ctx, v);
        }
    }
}

/// Declare-and-bind a name's `Variable` without a `Ctx` — used for
/// function-parameter and pre-seeded-REPL-binding setup, which both run
/// before `Ctx` is constructed (see `build_func_body`, `build_main_body`).
fn declare_and_def_var(
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    name: &str,
    ty: &Type,
    val: Value,
) {
    let v = bcx.declare_var(cl_type(ty));
    vars.map.insert(name.to_string(), v);
    if is_heap_ty(ty) { vars.heap.insert(v); }
    bcx.def_var(v, val);
}

fn cl_type(ty: &Type) -> types::Type {
    match ty {
        Type::Int   => types::I64,
        Type::Bool | Type::Byte => types::I8,
        Type::Float => types::F64,
        _           => types::I64,
    }
}

/// Wrap SSA values as block arguments. Cranelift 0.135 distinguishes a
/// `BlockArg` (which may also be an exception-table payload) from a plain
/// `Value`; every argument froglang passes is an ordinary value.
fn block_args(vals: &[Value]) -> Vec<BlockArg> {
    vals.iter().copied().map(BlockArg::from).collect()
}

/// A zero of Cranelift type `t`, for a value slot that is never actually
/// observed (the results of an unreachable block's terminator, or a missing
/// `else` branch's contribution to a merge block). `iconst` is integer-only,
/// so float slots must use the float constant instructions instead —
/// `iconst` on an `F64` trips the Cranelift verifier.
fn placeholder_value(bcx: &mut FunctionBuilder, t: types::Type) -> Value {
    if t == types::F64 {
        bcx.ins().f64const(0.0)
    } else if t == types::F32 {
        bcx.ins().f32const(0.0)
    } else {
        bcx.ins().iconst(t, 0)
    }
}

/// Widen a value from its source Cranelift type to the target type, if needed.
fn ensure_width(val: Value, from_ty: &Type, to: types::Type, bcx: &mut FunctionBuilder) -> Value {
    let from = cl_type(from_ty);
    if from == to {
        val
    } else if from == types::I8 && to == types::I64 {
        bcx.ins().uextend(types::I64, val)
    } else {
        val
    }
}

/// Emit Cranelift IR to widen `val` from `from_ty` to `to_ty`.
fn coerce_value(val: Value, from_ty: &Type, to_ty: &Type, bcx: &mut FunctionBuilder) -> Value {
    use crate::frontend::typeck::widens_to;
    if from_ty == to_ty { return val; }
    assert!(widens_to(from_ty, to_ty), "no widening from {:?} to {:?}", from_ty, to_ty);
    match (from_ty, to_ty) {
        (Type::Int, Type::Float) => bcx.ins().fcvt_from_sint(types::F64, val),
        (Type::Byte, Type::Int) => bcx.ins().uextend(types::I64, val),
        (Type::Byte, Type::Float) => bcx.ins().fcvt_from_uint(types::F64, val),
        _ => unreachable!(),
    }
}

/// Convert a value of `ty` to the raw i64 wire representation used to pass
/// results across the JIT boundary: Float is bitcast, Bool and Byte are zero-extended,
/// and Int/Str/List(_) are already i64-shaped (the latter two are pointers).
fn to_i64_repr(bcx: &mut FunctionBuilder, ty: &Type, val: Value) -> Value {
    match ty {
        Type::Float => bcx.ins().bitcast(types::I64, MachMemFlags::new(), val),
        Type::Bool | Type::Byte => bcx.ins().uextend(types::I64, val),
        _           => val,
    }
}

/// Inverse of `to_i64_repr`: convert a raw i64 wire value (e.g. read back out
/// of a `Dict` entry or a boxed variant) into `ty`'s native
/// Cranelift representation.
fn from_i64_repr(bcx: &mut FunctionBuilder, ty: &Type, val: Value) -> Value {
    match ty {
        Type::Float => bcx.ins().bitcast(types::F64, MachMemFlags::new(), val),
        Type::Bool | Type::Byte => bcx.ins().ireduce(types::I8, val),
        _           => val,
    }
}

/// Declare a runtime import function in the module and insert its FuncId.
fn declare_rt(
    module: &mut dyn Module,
    func_ids: &mut HashMap<String, FuncId>,
    sym_name: &str,   // name in the JIT symbol table / linker
    key: &str,        // key in func_ids (may differ to create aliases like "print")
    params: &[types::Type],
    ret: Option<types::Type>,
) {
    let mut sig = module.make_signature();
    for &p in params { sig.params.push(AbiParam::new(p)); }
    if let Some(r) = ret { sig.returns.push(AbiParam::new(r)); }
    let id = module.declare_function(sym_name, Linkage::Import, &sig)
        .unwrap_or_else(|e| panic!("declare '{}' failed: {}", sym_name, e));
    func_ids.insert(key.to_string(), id);
}

/// Emit the fault check that must precede an integer `sdiv`.
///
/// Cranelift's `sdiv` traps on the two inputs whose result isn't
/// representable — `rv == 0`, and `Int.MIN / -1` — and a trap is SIGILL,
/// which killed the process with exit 132 and no diagnostic at all. Both
/// conditions are folded into one branch here so the common path costs a
/// handful of well-predicted ALU ops and a not-taken jump; the fault path
/// calls `ffi::frog_div_error`, which reports and exits cleanly. The flag
/// passed to it distinguishes the two messages, so one call site covers both.
///
/// Emitting this leaves the builder positioned in a fresh "ok" block, so the
/// caller's following `sdiv` lands after the guard.
/// The constant `v` holds, if it is one — used to specialize guards on a
/// literal operand. Reads the IR back rather than threading constant-ness
/// down from the typed AST, so it sees every constant reaching this point
/// however it got here.
fn const_i64(bcx: &FunctionBuilder, v: Value) -> Option<i64> {
    use cranelift_codegen::ir::{instructions::InstructionData, Opcode, ValueDef};
    match bcx.func.dfg.value_def(v) {
        ValueDef::Result(inst, _) => match bcx.func.dfg.insts[inst] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
            _ => None,
        },
        _ => None,
    }
}

fn emit_int_div_guard(bcx: &mut FunctionBuilder, ctx: &mut Ctx, lv: Value, rv: Value) {
    // A literal divisor decides both fault conditions at compile time.
    // `x / 100` is common in ordinary code (`benches/orders.frog`'s `apply`
    // is a percentage calculation in the hot loop), and emitting five
    // instructions, a branch and two blocks to re-establish that 100 is
    // neither 0 nor -1 is pure overhead.
    match const_i64(bcx, rv) {
        // Divides by a constant that can never fault: no guard at all.
        Some(c) if c != 0 && c != -1 => return,
        // `x / -1` faults only for `Int::MIN`, so only that test is left.
        Some(-1) => {
            let is_min = bcx.ins().icmp_imm_s(IntCC::Equal, lv, i64::MIN);
            emit_div_fault_branch(bcx, ctx, is_min, false);
            return;
        }
        // `x / 0` always faults. Keep the call, drop the test around it.
        Some(_) => {
            let always = bcx.ins().iconst(types::I8, 1);
            emit_div_fault_branch(bcx, ctx, always, true);
            return;
        }
        None => {}
    }

    let is_zero = bcx.ins().icmp_imm_s(IntCC::Equal, rv, 0);
    let is_neg1 = bcx.ins().icmp_imm_s(IntCC::Equal, rv, -1);
    let is_min  = bcx.ins().icmp_imm_s(IntCC::Equal, lv, i64::MIN);
    let is_ovf  = bcx.ins().band(is_neg1, is_min);
    let is_bad  = bcx.ins().bor(is_zero, is_ovf);
    emit_div_fault_branch(bcx, ctx, is_bad, is_zero);
}

/// The `Int` `v` as a `Byte`, aborting if it is out of range
/// (`TypeChecker::fit_byte`).
fn emit_narrow_to_byte(bcx: &mut FunctionBuilder, ctx: &mut Ctx, v: Value) -> Value {
    let fits = bcx.ins().icmp_imm_u(IntCC::UnsignedLessThan, v, 256);
    let fault_bb = bcx.create_block();
    let ok_bb    = bcx.create_block();
    bcx.set_cold_block(fault_bb);
    bcx.ins().brif(fits, ok_bb, &[], fault_bb, &[]);

    bcx.switch_to_block(fault_bb);
    bcx.seal_block(fault_bb);
    let callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_byte_overflow"], bcx.func);
    bcx.ins().call(callee, &[v]);
    // Never returns; see `emit_div_fault_branch`.
    bcx.ins().trap(TrapCode::user(6).expect("nonzero trap code"));

    bcx.switch_to_block(ok_bb);
    bcx.seal_block(ok_bb);
    bcx.ins().ireduce(types::I8, v)
}

/// Branch to `frog_div_error` when `is_bad` holds, and carry on otherwise.
/// `is_zero` is the flag that call takes: which of the two faults this is.
fn emit_div_fault_branch(
    bcx: &mut FunctionBuilder,
    ctx: &mut Ctx,
    is_bad: Value,
    is_zero: impl Into<DivFaultKind>,
) {
    let fault_bb = bcx.create_block();
    let ok_bb    = bcx.create_block();
    bcx.ins().brif(is_bad, fault_bb, &[], ok_bb, &[]);

    bcx.switch_to_block(fault_bb);
    bcx.seal_block(fault_bb);
    let flag = match is_zero.into() {
        DivFaultKind::Dynamic(v) => bcx.ins().uextend(types::I64, v),
        DivFaultKind::Known(b) => bcx.ins().iconst(types::I64, b as i64),
    };
    let id = ctx.func_ids["frog_div_error"];
    let callee = ctx.module.declare_func_in_func(id, bcx.func);
    bcx.ins().call(callee, &[flag]);
    // `frog_div_error` is `-> !` and never comes back, but Cranelift still
    // needs this block terminated — and unlike a program-triggerable fault,
    // *this* really is unreachable, which is what `trap` is for.
    bcx.ins().trap(TrapCode::user(3).expect("3 is a valid user trap code"));

    bcx.switch_to_block(ok_bb);
    bcx.seal_block(ok_bb);
}

/// Which integer-division fault a guard reports: computed at runtime, or
/// already decided because the divisor was a literal.
enum DivFaultKind { Dynamic(Value), Known(bool) }
impl From<Value> for DivFaultKind { fn from(v: Value) -> Self { DivFaultKind::Dynamic(v) } }
impl From<bool> for DivFaultKind { fn from(b: bool) -> Self { DivFaultKind::Known(b) } }

/// Emit a non-heap string fragment used while formatting composite values.
fn print_fragment(text: &str, bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    let (data, len) = emit_str_literal(text.as_bytes(), bcx, ctx);
    let id = ctx.func_ids["frog_bytes_print"];
    let callee = ctx.module.declare_func_in_func(id, bcx.func);
    bcx.ins().call(callee, &[data, len]);
}

/// Print a list by emitting the element loop here, in codegen, where the
/// *static* element type is still known — rather than handing the runtime a
/// pointer and a one-byte kind tag, which is what the deleted
/// `frog_list_print`/`list_elem_kind` pair did. The runtime has no type
/// information left, so that version printed `<struct>`/`<list>`
/// placeholders for every element that wasn't a scalar; recursing into
/// `print_value` instead means the type-directed walk reaches through a
/// list, which is what makes nested lists, struct elements and union
/// elements print at all (plans/DATA.md stage 0).
///
/// The loop mirrors `compile_for_loop`'s element read: `emit_list_len` gives
/// the element count, and element `i` needs no bounds check because the
/// header already bounded it.
fn print_list(elem_ty: &Type, list_val: Value, bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    print_fragment("[", bcx, ctx);

    let (elem_leafs, layout) = elem_layout(elem_ty, ctx);
    let len_val = emit_list_len(bcx, list_val);

    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    let exit_bb   = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);

    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.ins().jump(header_bb, &[BlockArg::from(zero)]);

    // Sealed only after the back edge below exists, as in `compile_for_loop`.
    bcx.switch_to_block(header_bb);
    let i = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, i, len_val);
    bcx.ins().brif(in_range, body_bb, &[], exit_bb, &[]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);

    // Separator before every element but the first.
    let sep_bb  = bcx.create_block();
    let elem_bb = bcx.create_block();
    let is_first = bcx.ins().icmp_imm_s(IntCC::Equal, i, 0);
    bcx.ins().brif(is_first, elem_bb, &[], sep_bb, &[]);
    bcx.switch_to_block(sep_bb);
    bcx.seal_block(sep_bb);
    print_fragment(", ", bcx, ctx);
    bcx.ins().jump(elem_bb, &[]);
    bcx.switch_to_block(elem_bb);
    bcx.seal_block(elem_bb);

    let addr = list_elem_addr(bcx, list_val, i, &layout);
    let elem_vals = load_leaves(bcx, addr, &layout, 0, &elem_leafs);
    let mut cursor = 0;
    print_value(elem_ty, &elem_vals, &mut cursor, bcx, ctx);

    // `print_value` may have emitted its own blocks (a union's tag
    // dispatch); the back edge goes from wherever it left the builder.
    let i_next = bcx.ins().iadd_imm_s(i, 1);
    bcx.ins().jump(header_bb, &[BlockArg::from(i_next)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(exit_bb);
    bcx.seal_block(exit_bb);

    print_fragment("]", bcx, ctx);
}

/// Print a dict as `["k": v, ...]`, in insertion order — see `FrogDict`'s
/// doc comment for why that's just entries `0..len` with no tombstone
/// skipping. Mirrors `print_list` exactly, just with a `kstride`/`vstride`
/// split and a `": "` between each pair's key and value.
fn print_dict(key_ty: &Type, val_ty: &Type, dict_val: Value, bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    print_fragment("[", bcx, ctx);

    let key_leafs = struct_fields(key_ty, ctx.structs);
    let val_leafs = struct_fields(val_ty, ctx.structs);
    let kstride = key_leafs.len().max(1) as i64;

    let len_callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_dict_len"], bcx.func);
    let len_call = bcx.ins().call(len_callee, &[dict_val]);
    let len_val = bcx.inst_results(len_call)[0];

    // `[:]` for the empty dict specifically — disambiguates it from an
    // empty list/tuple at the notation level, matching the literal
    // syntax (`plans/DATA.md`'s "print order must be deterministic").
    let is_empty = bcx.ins().icmp_imm_s(IntCC::Equal, len_val, 0);
    let empty_bb = bcx.create_block();
    let nonempty_bb = bcx.create_block();
    let exit_bb = bcx.create_block();
    bcx.ins().brif(is_empty, empty_bb, &[], nonempty_bb, &[]);

    bcx.switch_to_block(empty_bb);
    bcx.seal_block(empty_bb);
    print_fragment(":", bcx, ctx);
    bcx.ins().jump(exit_bb, &[]);

    bcx.switch_to_block(nonempty_bb);
    bcx.seal_block(nonempty_bb);

    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    let loop_exit_bb = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);

    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.ins().jump(header_bb, &[BlockArg::from(zero)]);

    bcx.switch_to_block(header_bb);
    let i = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, i, len_val);
    bcx.ins().brif(in_range, body_bb, &[], loop_exit_bb, &[]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);

    let sep_bb  = bcx.create_block();
    let elem_bb = bcx.create_block();
    let is_first = bcx.ins().icmp_imm_s(IntCC::Equal, i, 0);
    bcx.ins().brif(is_first, elem_bb, &[], sep_bb, &[]);
    bcx.switch_to_block(sep_bb);
    bcx.seal_block(sep_bb);
    print_fragment(", ", bcx, ctx);
    bcx.ins().jump(elem_bb, &[]);
    bcx.switch_to_block(elem_bb);
    bcx.seal_block(elem_bb);

    let slot_id = ctx.func_ids["frog_dict_slot"];
    let mut key_vals = Vec::with_capacity(key_leafs.len());
    for leaf_idx in 0..key_leafs.len() {
        let callee = ctx.module.declare_func_in_func(slot_id, bcx.func);
        let slot_val = bcx.ins().iconst(types::I64, leaf_idx as i64);
        let call = bcx.ins().call(callee, &[dict_val, i, slot_val]);
        let raw = bcx.inst_results(call)[0];
        key_vals.push(from_i64_repr(bcx, &key_leafs[leaf_idx].1, raw));
    }
    let mut val_vals = Vec::with_capacity(val_leafs.len());
    for leaf_idx in 0..val_leafs.len() {
        let callee = ctx.module.declare_func_in_func(slot_id, bcx.func);
        let slot_val = bcx.ins().iconst(types::I64, kstride + leaf_idx as i64);
        let call = bcx.ins().call(callee, &[dict_val, i, slot_val]);
        let raw = bcx.inst_results(call)[0];
        val_vals.push(from_i64_repr(bcx, &val_leafs[leaf_idx].1, raw));
    }

    let mut kcursor = 0;
    print_value(key_ty, &key_vals, &mut kcursor, bcx, ctx);
    print_fragment(": ", bcx, ctx);
    let mut vcursor = 0;
    print_value(val_ty, &val_vals, &mut vcursor, bcx, ctx);

    let i_next = bcx.ins().iadd_imm_s(i, 1);
    bcx.ins().jump(header_bb, &[BlockArg::from(i_next)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(loop_exit_bb);
    bcx.seal_block(loop_exit_bb);
    bcx.ins().jump(exit_bb, &[]);

    bcx.switch_to_block(exit_bb);
    bcx.seal_block(exit_bb);
    print_fragment("]", bcx, ctx);
}

/// Print one value without a trailing newline. Structs are represented as a
/// sequence of flattened leaf values, so this recursively consumes that
/// sequence according to the declared field layout.
fn print_value(ty: &Type, values: &[Value], cursor: &mut usize, bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    // `Range` gets its own round-trippable notation (`0..10`, matching
    // source syntax) rather than falling into the generic struct printer
    // below (which would otherwise print `Range(start=0, end=10)` — `Range`
    // is structurally a 2-field struct to `as_struct_name`, so this has to
    // be checked first).
    if let Some(elem_ty) = ty.as_range_elem() {
        let elem_ty = elem_ty.clone();
        print_value(&elem_ty, values, cursor, bcx, ctx);
        print_fragment("..", bcx, ctx);
        print_value(&elem_ty, values, cursor, bcx, ctx);
        return;
    }
    if let Some(name) = ty.as_struct_name() {
        print_fragment(&format!("{}(", name), bcx, ctx);
        let fields = ctx.structs.get(ty).expect("known struct in codegen");
        // A positionally-declared ("tuple struct") field has no
        // source-level name — `field_name_or_positional` gave it its
        // index instead (`is_positional_fields`) — so print it bare
        // (`Point(1, 2)`), not with that synthetic name attached
        // (`Point(0=1, 1=2)`).
        let positional = is_positional_fields(fields);
        for (i, (field, field_ty)) in fields.iter().enumerate() {
            if i != 0 { print_fragment(", ", bcx, ctx); }
            if !positional { print_fragment(&format!("{}=", field), bcx, ctx); }
            print_value(field_ty, values, cursor, bcx, ctx);
        }
        print_fragment(")", bcx, ctx);
        return;
    }
    if let Some(inner) = ty.as_list_elem() {
        let inner = inner.clone();
        let list_val = values[*cursor];
        *cursor += 1;
        print_list(&inner, list_val, bcx, ctx);
        return;
    }
    if let Some((k, v)) = ty.as_dict_kv() {
        let (k, v) = (k.clone(), v.clone());
        let dict_val = values[*cursor];
        *cursor += 1;
        print_dict(&k, &v, dict_val, bcx, ctx);
        return;
    }
    match ty {
        Type::Union(members) => {
            // Mirrors `struct_fields`'s `Union` arm: a boxed union
            // consumes 1 leaf (the pointer/immediate), an inline one
            // consumes its whole `UnionLayout` width.
            let n = struct_fields(&Type::Union(members.clone()), ctx.structs).len();
            print_union(members, &values[*cursor..*cursor + n], bcx, ctx);
            *cursor += n;
        }
        Type::Str => {
            let id = ctx.func_ids["frog_str_repr_print"];
            let callee = ctx.module.declare_func_in_func(id, bcx.func);
            bcx.ins().call(callee, &[values[*cursor]]);
            *cursor += 1;
        }
        // `None` carries no data — its slot exists only so leaf counts line
        // up (`struct_fields` gives it one, and `print_union_member`
        // materialises a dummy for it), so consume it and print the literal.
        //
        // Lowercase `none`: this prints a *value*, and the value literal is
        // the one that has to read back. `None` is the type's name, which is
        // not spellable in expression position (plans/DATA.md stage 1).
        Type::None => {
            print_fragment("none", bcx, ctx);
            *cursor += 1;
        }
        Type::Int | Type::Float | Type::Bool | Type::Byte => {
            let id = match ty {
                Type::Int | Type::Byte => "frog_int_print",
                Type::Float => "frog_float_print",
                Type::Bool => "frog_bool_print",
                _ => unreachable!(),
            };
            let callee = ctx.module.declare_func_in_func(ctx.func_ids[id], bcx.func);
            // A `Byte` prints as the `Int` it widens to.
            let v = if *ty == Type::Byte { coerce_value(values[*cursor], ty, &Type::Int, bcx) } else { values[*cursor] };
            bcx.ins().call(callee, &[v]);
            *cursor += 1;
        }
        // An element type left unresolved by inference — which only happens
        // for a list that is provably empty (`print([])`), since any element
        // would have fixed the variable. The loop body is therefore dead;
        // emit a `<...>` form rather than a panic, because a placeholder may
        // exist but must never look like notation (plans/DATA.md stage 1).
        Type::TypeVar { .. } => {
            print_fragment("<?>", bcx, ctx);
            *cursor += 1;
        }
        other => panic!("print codegen does not support {:?}", other),
    }
}

/// Print an anonymous union's actual member at runtime — `arg_vals` is
/// `compile_expr_multi`'s output for the union-typed expression: `[ptr_or_
/// immediate]` for a boxed union, or the whole `UnionLayout` width for an
/// inline one, whose tag rides in slot 0's low bits instead of in a boxed
/// header. Branches on the tag at runtime — one
/// comparison block per member except the last, which needs none since the
/// tag is guaranteed to be one of `members`' indices — and prints whichever
/// member actually matched, each in its own block so only that one runs.
fn print_union(members: &[Type], arg_vals: &[Value], bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    // A *self-referential* union-typed struct field (e.g. `Add(lhs: Node,
    // rhs: Node)`'s own `lhs`/`rhs`) is stored as a single opaque boxed
    // pointer rather than flattened into `UnionLayout`'s columns the way
    // every other union is — that's exactly what lets a type like `Node`
    // exist at all (see `union_is_inline`, and `hoist_data_decls`'s
    // self-reference check, which only rejects an *unboxed* cycle). But the
    // boxing is at run time only: printing recurses through
    // `print_union_member` → `print_value` back into `print_union` for that
    // same field type, so a genuinely recursive union would need unbounded
    // branch trees at codegen time — reject it clearly instead of
    // hanging the compiler.
    let shape = format!("{:?}", members);
    if ctx.printing_unions.contains(&shape) {
        panic!(
            "unsupported: printing a recursive union type ({}) isn't supported yet \
             — write a recursive function that formats it field-by-field instead.",
            Type::Union(members.to_vec())
        );
    }
    ctx.printing_unions.push(shape);
    print_union_body(members, arg_vals, bcx, ctx);
    ctx.printing_unions.pop();
}

/// Resolve a `Type::Union` back to the nominal `data X is A | B | ...` it
/// stands for, if it is one. Every `UnionDef` stores the exact normalized
/// `Type::Union` its name denotes (`UnionDef.ty`), so this is a direct
/// lookup rather than a reconstruction — the same relation
/// `TypeChecker::resolve_union` provides on the front-end side.
///
/// The distinction is not cosmetic. A nominal union's runtime tag is its
/// variant's **declaration** index (that's what `VariantInit` writes),
/// whereas a `Type::Union`'s members are sorted by display string
/// (`Type::normalize` step 3). Treating the sorted position as the tag
/// therefore mislabels every variant whose declared order isn't
/// alphabetical, and treating a payload-less variant as boxed dereferences
/// its immediate.
fn resolve_nominal_union<'a>(members: &[Type], unions: &'a UnionDefs) -> Option<(&'a str, &'a UnionDef)> {
    unions.iter()
        .find(|(_, def)| matches!(&def.ty, Type::Union(m) if m.as_slice() == members))
        .map(|(name, def)| (name.as_str(), def))
}

fn print_union_body(members: &[Type], arg_vals: &[Value], bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    let inline = union_is_inline(members, ctx.structs);
    let (nominal, cases) = union_dispatch_cases(members, inline, ctx.unions);

    let merge_bb = bcx.create_block();
    let last = cases.len() - 1;

    for (i, (member_ty, tag)) in cases.iter().enumerate() {
        let body_bb = bcx.create_block();
        // The final case needs no test: the tag is guaranteed to be one of
        // these, so whatever is left must be it.
        let cont_bb = if i < last { Some(bcx.create_block()) } else { None };

        if let Some(cont_bb) = cont_bb {
            let is_match = emit_union_tag_test(members, member_ty, *tag, arg_vals, inline, nominal, bcx);
            bcx.ins().brif(is_match, body_bb, &[], cont_bb, &[]);
        } else {
            bcx.ins().jump(body_bb, &[]);
        }

        bcx.switch_to_block(body_bb);
        bcx.seal_block(body_bb);
        print_union_member(members, member_ty, arg_vals, inline, bcx, ctx);
        bcx.ins().jump(merge_bb, &[]);

        if let Some(cont_bb) = cont_bb {
            bcx.switch_to_block(cont_bb);
            bcx.seal_block(cont_bb);
        }
    }

    bcx.switch_to_block(merge_bb);
    bcx.seal_block(merge_bb);
}

/// Narrow a union member's carrier out of `slots` — the same unboxing
/// `TypedExprKind::Narrow` does, inline or boxed — into that member's own
/// flattened leaves, ready for `print_value`/`eq_value`.
///
/// `None` (and `Never`, which is only ever a layout placeholder) carries no
/// data, so it gets a dummy leaf: every walk over a union's members expects
/// one value per member slot, and `struct_fields` counts one for it.
fn unpack_union_slots(members: &[Type], member_ty: &Type, slots: &[Value], inline: bool, bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Vec<Value> {
    if inline {
        if matches!(member_ty, Type::None | Type::Never) {
            vec![bcx.ins().iconst(types::I64, 0)]
        } else {
            unpack_union_member(members, member_ty, slots, bcx, ctx.structs)
        }
    } else if *member_ty == Type::None {
        vec![bcx.ins().iconst(types::I64, 0)]
    } else if matches!(member_ty, Type::Int | Type::Float | Type::Bool | Type::Byte) {
        vec![from_i64_repr(bcx, member_ty, slots[0])]
    } else {
        let leaf_types: Vec<Type> = struct_fields(member_ty, ctx.structs).into_iter().map(|(_, t)| t).collect();
        read_variant_slots(slots[0], 0, &leaf_types, bcx, ctx)
    }
}

fn print_union_member(members: &[Type], member_ty: &Type, slots: &[Value], inline: bool, bcx: &mut FunctionBuilder, ctx: &mut Ctx) {
    let values = unpack_union_slots(members, member_ty, slots, inline, bcx, ctx);
    let mut cursor = 0;
    print_value(member_ty, &values, &mut cursor, bcx, ctx);
}

/// The member list a union dispatch has to walk, each paired with the tag
/// that identifies it at runtime — shared by `print_union_body` and
/// `eq_union_body` so the two agree on tag provenance, which is the thing
/// that has already gone wrong once (see `resolve_nominal_union`).
///
/// A nominal union walks its variants in *declared* order, since that is
/// what `emit_is_variant` and the boxed `FrogVariant` header agree on; an
/// anonymous one walks the normalized member list. An inline union needs
/// neither: its tag is slot 0's low bits and its members are exactly the
/// normalized list, so declared order is irrelevant.
///
/// Takes `unions` rather than the whole `Ctx` so the returned `UnionDef`
/// borrow lives as long as the definitions themselves, leaving the caller
/// free to keep using `ctx` mutably while it emits.
fn union_dispatch_cases<'a>(members: &[Type], inline: bool, unions: &'a UnionDefs) -> (Option<(&'a str, &'a UnionDef)>, Vec<(Type, u32)>) {
    let nominal = if inline { None } else { resolve_nominal_union(members, unions) };
    let cases = match nominal {
        Some((name, def)) => def.variants.iter().enumerate()
            .map(|(i, (variant, _))| (Type::strukt(format!("{}.{}", name, variant)), i as u32))
            .collect(),
        None => members.iter().cloned().zip(0u32..).collect(),
    };
    (nominal, cases)
}

/// Emit the runtime test "does this union value hold the member at `tag`?".
/// The three representations need three different tests, and picking the
/// wrong one is silently wrong rather than loud — see `resolve_nominal_union`.
fn emit_union_tag_test(
    members: &[Type], member_ty: &Type, tag: u32, vals: &[Value],
    inline: bool, nominal: Option<(&str, &UnionDef)>, bcx: &mut FunctionBuilder,
) -> Value {
    if inline {
        emit_inline_tag_test(bcx, vals, tag as usize)
    } else if let Some((_, def)) = nominal {
        emit_is_variant(bcx, vals[0], def, tag)
    } else {
        // Anonymous boxed unions only ever have `None` as an immediate
        // member — see `TypedExprKind::Widen`.
        let any_immediate = members.contains(&Type::None);
        emit_tag_test(bcx, vals[0], *member_ty == Type::None, any_immediate, tag)
    }
}

/// Structural `==` for two lists of static element type `elem_ty`, emitted
/// here for the same reason `print_list` is: the runtime sees a pointer and
/// a size, and could only compare identity or raw bytes, which is wrong
/// for a `Str` element (two equal strings, two pointers) and wrong again for
/// a nested list.
///
/// Unequal lengths decide it without touching an element; otherwise this is
/// `print_list`'s loop with an early exit — the first unequal element jumps
/// straight to the merge with `false`, so a long common prefix costs only
/// what it compares. Returns an `I8` boolean.
fn eq_list(elem_ty: &Type, lv: Value, rv: Value, bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Value {
    let (elem_leafs, layout) = elem_layout(elem_ty, ctx);
    let l_len = emit_list_len(bcx, lv);
    let r_len = emit_list_len(bcx, rv);

    let merge_bb = bcx.create_block();
    bcx.append_block_param(merge_bb, types::I8);
    let loop_bb   = bcx.create_block();
    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);

    let same_len = bcx.ins().icmp(IntCC::Equal, l_len, r_len);
    let no = bcx.ins().iconst(types::I8, 0);
    bcx.ins().brif(same_len, loop_bb, &[], merge_bb, &[BlockArg::from(no)]);

    bcx.switch_to_block(loop_bb);
    bcx.seal_block(loop_bb);
    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.ins().jump(header_bb, &[BlockArg::from(zero)]);

    // Sealed only after the back edge below exists, as in `print_list`.
    bcx.switch_to_block(header_bb);
    let i = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, i, l_len);
    // Ran off the end with nothing unequal: the lists are equal.
    let yes = bcx.ins().iconst(types::I8, 1);
    bcx.ins().brif(in_range, body_bb, &[], merge_bb, &[BlockArg::from(yes)]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);
    let l_addr = list_elem_addr(bcx, lv, i, &layout);
    let l_vals = load_leaves(bcx, l_addr, &layout, 0, &elem_leafs);
    let r_addr = list_elem_addr(bcx, rv, i, &layout);
    let r_vals = load_leaves(bcx, r_addr, &layout, 0, &elem_leafs);
    let mut cursor = 0;
    let eq = eq_value(elem_ty, &l_vals, &r_vals, &mut cursor, bcx, ctx);

    // `eq_value` may have emitted its own blocks (a nested list's loop);
    // the back edge goes from wherever it left the builder.
    let i_next = bcx.ins().iadd_imm_s(i, 1);
    let no = bcx.ins().iconst(types::I8, 0);
    bcx.ins().brif(eq, header_bb, &[BlockArg::from(i_next)], merge_bb, &[BlockArg::from(no)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(merge_bb);
    bcx.seal_block(merge_bb);
    bcx.block_params(merge_bb)[0]
}

/// `a == b` for `Dict<key_ty, val_ty>` — order-independent by construction:
/// walks `a`'s entries (`0..len`, source/insertion order, but the order
/// doesn't matter to the result) and for each, looks its key up in `b`
/// directly (`frog_dict_find`) rather than comparing position-for-position
/// the way `eq_list` does. Same length first, same reasoning as `eq_list`.
fn eq_dict(key_ty: &Type, val_ty: &Type, lv: Value, rv: Value, bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Value {
    let key_leafs = struct_fields(key_ty, ctx.structs);
    let val_leafs = struct_fields(val_ty, ctx.structs);
    let kstride = key_leafs.len().max(1) as i64;
    let len_id = ctx.func_ids["frog_dict_len"];

    let len_callee = ctx.module.declare_func_in_func(len_id, bcx.func);
    let l_len_call = bcx.ins().call(len_callee, &[lv]);
    let l_len = bcx.inst_results(l_len_call)[0];
    let r_len_call = bcx.ins().call(len_callee, &[rv]);
    let r_len = bcx.inst_results(r_len_call)[0];

    let merge_bb = bcx.create_block();
    bcx.append_block_param(merge_bb, types::I8);
    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);

    let same_len = bcx.ins().icmp(IntCC::Equal, l_len, r_len);
    let no = bcx.ins().iconst(types::I8, 0);
    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.ins().brif(same_len, header_bb, &[BlockArg::from(zero)], merge_bb, &[BlockArg::from(no)]);

    bcx.switch_to_block(header_bb);
    let i = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, i, l_len);
    let yes = bcx.ins().iconst(types::I8, 1);
    bcx.ins().brif(in_range, body_bb, &[], merge_bb, &[BlockArg::from(yes)]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);

    let slot_id = ctx.func_ids["frog_dict_slot"];
    let mut key_vals = Vec::with_capacity(key_leafs.len());
    let mut key_wires = Vec::with_capacity(key_leafs.len());
    for leaf_idx in 0..key_leafs.len() {
        let callee = ctx.module.declare_func_in_func(slot_id, bcx.func);
        let slot_val = bcx.ins().iconst(types::I64, leaf_idx as i64);
        let call = bcx.ins().call(callee, &[lv, i, slot_val]);
        let raw = bcx.inst_results(call)[0];
        key_wires.push(raw);
        key_vals.push(from_i64_repr(bcx, &key_leafs[leaf_idx].1, raw));
    }

    // Only v1's single-leaf scalar/`Str` keys are supported (`Trait::Hash`),
    // so `key_wires[0]` is always the whole key — no `to_i64_repr` needed,
    // `frog_dict_slot`/`from_i64_repr`/`to_i64_repr` round-trip the wire
    // format exactly.
    let find_id = ctx.func_ids["frog_dict_find"];
    let find_callee = ctx.module.declare_func_in_func(find_id, bcx.func);
    let find_call = bcx.ins().call(find_callee, &[rv, key_wires[0]]);
    let r_entry = bcx.inst_results(find_call)[0];

    let neg_one = bcx.ins().iconst(types::I64, -1);
    let found = bcx.ins().icmp(IntCC::NotEqual, r_entry, neg_one);
    let has_val_bb = bcx.create_block();
    let no2 = bcx.ins().iconst(types::I8, 0);
    bcx.ins().brif(found, has_val_bb, &[], merge_bb, &[BlockArg::from(no2)]);

    bcx.switch_to_block(has_val_bb);
    bcx.seal_block(has_val_bb);
    let mut l_vals = Vec::with_capacity(val_leafs.len());
    let mut r_vals = Vec::with_capacity(val_leafs.len());
    for leaf_idx in 0..val_leafs.len() {
        let l_callee = ctx.module.declare_func_in_func(slot_id, bcx.func);
        let l_slot = bcx.ins().iconst(types::I64, kstride + leaf_idx as i64);
        let l_call = bcx.ins().call(l_callee, &[lv, i, l_slot]);
        l_vals.push(from_i64_repr(bcx, &val_leafs[leaf_idx].1, bcx.inst_results(l_call)[0]));

        let r_callee = ctx.module.declare_func_in_func(slot_id, bcx.func);
        let r_slot = bcx.ins().iconst(types::I64, kstride + leaf_idx as i64);
        let r_call = bcx.ins().call(r_callee, &[rv, r_entry, r_slot]);
        r_vals.push(from_i64_repr(bcx, &val_leafs[leaf_idx].1, bcx.inst_results(r_call)[0]));
    }
    let mut cursor = 0;
    let eq = eq_value(val_ty, &l_vals, &r_vals, &mut cursor, bcx, ctx);

    let i_next = bcx.ins().iadd_imm_s(i, 1);
    let no3 = bcx.ins().iconst(types::I8, 0);
    bcx.ins().brif(eq, header_bb, &[BlockArg::from(i_next)], merge_bb, &[BlockArg::from(no3)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(merge_bb);
    bcx.seal_block(merge_bb);
    bcx.block_params(merge_bb)[0]
}

/// `x in xs` — scans `haystack` (a `List<elem_ty>`) for an element equal to
/// `needle` (`needle`'s already-flattened leaves), short-circuiting on the
/// first match. Mirrors `eq_list`'s loop skeleton, but compares one fixed
/// value against each element in turn instead of two lists pairwise.
/// Returns an `I8` boolean.
///
/// `needle_ty` is `elem_ty`, or `Int` for a list of `Byte`s, which are then
/// widened to compare.
fn list_contains(elem_ty: &Type, needle_ty: &Type, needle: &[Value], haystack: Value, bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Value {
    let (elem_leafs, layout) = elem_layout(elem_ty, ctx);
    let len = emit_list_len(bcx, haystack);

    let merge_bb = bcx.create_block();
    bcx.append_block_param(merge_bb, types::I8);
    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);

    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.ins().jump(header_bb, &[BlockArg::from(zero)]);

    // Sealed only after the back edge below exists, as in `eq_list`.
    bcx.switch_to_block(header_bb);
    let i = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, i, len);
    // Ran off the end without a match: not found.
    let no = bcx.ins().iconst(types::I8, 0);
    bcx.ins().brif(in_range, body_bb, &[], merge_bb, &[BlockArg::from(no)]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);
    let addr = list_elem_addr(bcx, haystack, i, &layout);
    let vals = load_leaves(bcx, addr, &layout, 0, &elem_leafs);
    let (elem_ty, vals) = if *elem_ty == Type::Byte && *needle_ty == Type::Int {
        (needle_ty, vec![coerce_value(vals[0], elem_ty, needle_ty, bcx)])
    } else {
        (elem_ty, vals)
    };
    let mut cursor = 0;
    let eq = eq_value(elem_ty, needle, &vals, &mut cursor, bcx, ctx);

    // `eq_value` may have emitted its own blocks; jump from wherever it
    // left the builder.
    let i_next = bcx.ins().iadd_imm_s(i, 1);
    let yes = bcx.ins().iconst(types::I8, 1);
    bcx.ins().brif(eq, merge_bb, &[BlockArg::from(yes)], header_bb, &[BlockArg::from(i_next)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(merge_bb);
    bcx.seal_block(merge_bb);
    bcx.block_params(merge_bb)[0]
}

/// Structural `==` for two values of the same union type — the equality
/// counterpart of `print_union`, and the reason a `data` union compares by
/// contents rather than by box address.
///
/// Both operands are dispatched at runtime, because which member each holds
/// is only known then. The shape is: find the member the *left* one holds
/// (one tag test per case but the last, which needs none — the tag is
/// guaranteed to be one of them), then ask whether the right one holds that
/// same member; if it doesn't the answer is `false` without unpacking
/// anything, and if it does, unpack both carriers and compare them with
/// `eq_value`. Returns an `I8` boolean.
fn eq_union(members: &[Type], l: &[Value], r: &[Value], bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Value {
    // A self-referential union-typed struct field is stored as a single
    // opaque boxed pointer rather than flattened (`union_is_inline`), which
    // is what makes `data Node is Add(lhs: Node, ...)` representable — and
    // what makes this walk re-derive the same union type at codegen time
    // with no static bound on depth. Source-level `==` goes through the
    // prelude's `__eq<T>` instead, which recurses through template
    // instances; this guard is the backstop for `x in xs`, in the same
    // shape as `print_union`'s.
    let shape = format!("{:?}", members);
    if ctx.comparing_unions.contains(&shape) {
        panic!(
            "unsupported: comparing a recursive union type ({}) isn't supported yet \
             — write a recursive function that compares it field-by-field instead.",
            Type::Union(members.to_vec())
        );
    }
    ctx.comparing_unions.push(shape);
    let result = eq_union_body(members, l, r, bcx, ctx);
    ctx.comparing_unions.pop();
    result
}

fn eq_union_body(members: &[Type], l: &[Value], r: &[Value], bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Value {
    let inline = union_is_inline(members, ctx.structs);
    let (nominal, cases) = union_dispatch_cases(members, inline, ctx.unions);

    let merge_bb = bcx.create_block();
    bcx.append_block_param(merge_bb, types::I8);
    let last = cases.len() - 1;

    for (i, (member_ty, tag)) in cases.iter().enumerate() {
        let body_bb = bcx.create_block();
        let cont_bb = if i < last { Some(bcx.create_block()) } else { None };

        if let Some(cont_bb) = cont_bb {
            let is_match = emit_union_tag_test(members, member_ty, *tag, l, inline, nominal, bcx);
            bcx.ins().brif(is_match, body_bb, &[], cont_bb, &[]);
        } else {
            bcx.ins().jump(body_bb, &[]);
        }

        bcx.switch_to_block(body_bb);
        bcx.seal_block(body_bb);

        // The right operand is tested in *every* case, the last included:
        // "left holds this member" says nothing about the right one, and
        // two different members are never equal.
        let same_bb = bcx.create_block();
        let r_match = emit_union_tag_test(members, member_ty, *tag, r, inline, nominal, bcx);
        let no = bcx.ins().iconst(types::I8, 0);
        bcx.ins().brif(r_match, same_bb, &[], merge_bb, &[BlockArg::from(no)]);

        bcx.switch_to_block(same_bb);
        bcx.seal_block(same_bb);
        let l_vals = unpack_union_slots(members, member_ty, l, inline, bcx, ctx);
        let r_vals = unpack_union_slots(members, member_ty, r, inline, bcx, ctx);
        let mut cursor = 0;
        let eq = eq_value(member_ty, &l_vals, &r_vals, &mut cursor, bcx, ctx);
        // `eq_value` may have emitted its own blocks; jump from wherever it
        // left the builder.
        bcx.ins().jump(merge_bb, &[BlockArg::from(eq)]);

        if let Some(cont_bb) = cont_bb {
            bcx.switch_to_block(cont_bb);
            bcx.seal_block(cont_bb);
        }
    }

    bcx.switch_to_block(merge_bb);
    bcx.seal_block(merge_bb);
    bcx.block_params(merge_bb)[0]
}

/// Structural `==` for one value of type `ty`, given both operands' flattened
/// leaves — `print_value`'s counterpart, consuming the same leaf sequence
/// through the same `cursor`. Returns an `I8` boolean.
///
/// Only reached from `eq_list`/`eq_dict`/`eq_union` and `x in xs` (an
/// element, and recursively that element's fields): source-level `==` is
/// the prelude's `__eq<T>`, which short-circuits. This one folds with a bitwise `and` instead — the
/// leaves are already loaded and comparing them has no side effects, so
/// there is nothing to be gained by branching per field.
fn eq_value(ty: &Type, l: &[Value], r: &[Value], cursor: &mut usize, bcx: &mut FunctionBuilder, ctx: &mut Ctx) -> Value {
    if ty.is_struct() {
        let fields = ctx.structs.get(ty).expect("known struct in codegen").clone();
        let mut acc: Option<Value> = None;
        for (_, field_ty) in &fields {
            let sub = eq_value(field_ty, l, r, cursor, bcx, ctx);
            acc = Some(match acc {
                None => sub,
                Some(prev) => bcx.ins().band(prev, sub),
            });
        }
        // A field-less struct: all its values are equal.
        return acc.unwrap_or_else(|| bcx.ins().iconst(types::I8, 1));
    }
    if let Some(inner) = ty.as_list_elem() {
        let inner = inner.clone();
        let (lv, rv) = (l[*cursor], r[*cursor]);
        *cursor += 1;
        return eq_list(&inner, lv, rv, bcx, ctx);
    }
    if let Some((k, v)) = ty.as_dict_kv() {
        let (k, v) = (k.clone(), v.clone());
        let (lv, rv) = (l[*cursor], r[*cursor]);
        *cursor += 1;
        return eq_dict(&k, &v, lv, rv, bcx, ctx);
    }
    let (lv, rv) = (l.get(*cursor).copied(), r.get(*cursor).copied());
    match ty {
        Type::Str => {
            *cursor += 1;
            let callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_str_eq"], bcx.func);
            let call = bcx.ins().call(callee, &[lv.expect("Str leaf"), rv.expect("Str leaf")]);
            let result = bcx.inst_results(call)[0];
            bcx.ins().ireduce(types::I8, result)
        }
        Type::Int | Type::Bool | Type::Byte => {
            *cursor += 1;
            bcx.ins().icmp(IntCC::Equal, lv.expect("scalar leaf"), rv.expect("scalar leaf"))
        }
        Type::Float => {
            *cursor += 1;
            bcx.ins().fcmp(FloatCC::Equal, lv.expect("Float leaf"), rv.expect("Float leaf"))
        }
        // An element type inference never fixed, which only happens for a
        // provably empty list (`[] == []`) — the loop body is dead, so the
        // answer here is never observed. See `print_value`'s same arm.
        Type::TypeVar { .. } => {
            *cursor += 1;
            bcx.ins().iconst(types::I8, 1)
        }
        // Mirrors `print_value`'s `Union` arm: a boxed union consumes 1 leaf
        // (the pointer/immediate), an inline one its whole `UnionLayout`
        // width. Which member is held is a runtime question, so this is a
        // dispatch, not a comparison — see `eq_union`.
        Type::Union(members) => {
            let members = members.clone();
            let n = struct_fields(&Type::Union(members.clone()), ctx.structs).len();
            let (ls, rs) = (l[*cursor..*cursor + n].to_vec(), r[*cursor..*cursor + n].to_vec());
            *cursor += n;
            eq_union(&members, &ls, &rs, bcx, ctx)
        }
        // `None` has exactly one value, so two of them are equal without
        // looking. The leaf exists only so counts line up — `struct_fields`
        // gives it one and `unpack_union_slots` materialises a dummy for it,
        // the same as printing does.
        Type::None => {
            *cursor += 1;
            bcx.ins().iconst(types::I8, 1)
        }
        other => panic!("equality codegen does not support {:?}", other),
    }
}

/// Compile a scalar (non-struct-typed) expression into Cranelift IR,
/// returning its single SSA value. A thin convenience wrapper around
/// `compile_expr_multi` for the many call sites whose operand is always
/// scalar by construction (numeric/boolean operators, conditions, indices,
/// slice bounds, string operations — none of these ever admit a
/// struct-typed operand under the type system). Panics (via the
/// `debug_assert`) if called on a struct-typed expression — those call sites
/// must use `compile_expr_multi` directly.
fn compile_expr(
    expr: &Spanned<TypedExpr>,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Value {
    let mut vs = compile_expr_multi(expr, bcx, vars, ctx);
    debug_assert_eq!(vs.len(), 1,
        "compile_expr called on a multi-valued (struct-typed) expression of type {:?} — use compile_expr_multi", expr.item.ty);
    vs.pop().unwrap()
}

/// Compile a typed expression into Cranelift IR, returning its SSA value(s).
///
/// Every froglang value used to be exactly one Cranelift `Value`; structs
/// broke that, since they're represented unboxed — a struct-typed
/// expression compiles to as many `Value`s as it has leaf scalar/heap
/// fields (recursively, for nested struct fields — see `struct_fields`).
/// Every non-struct-typed expression still produces exactly one `Value`,
/// wrapped in a one-element `Vec`, so nothing about existing (pre-struct)
/// codegen changes in substance.
///
/// A string literal is emitted as a module-local read-only data object
/// (`emit_str_literal`/`StrLiterals`) and referenced by relocation, not as a
/// baked host pointer; `frog_alloc_str` copies its bytes into the heap
/// immediately.
/// The dotted field path made of `segs`, which must all be
/// `PlaceSeg::Field` — `""` for an empty run.
fn dotted_fields(segs: &[PlaceSeg]) -> String {
    segs.iter()
        .map(|s| match s {
            PlaceSeg::Field(f) => f.as_str(),
            PlaceSeg::Index { .. } => unreachable!("caller slices on `Index` boundaries"),
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Where a place's leaf actually lives, once `emit_place_ref` has walked
/// everything above it. Both of the language's mutations, and
/// every `mut` argument, address storage through one of these two shapes.
enum PlaceRef {
    /// Flattened `Variable`s keyed `root[.field]*` — the leaf isn't on the
    /// heap at all. A struct is a flat set of named bindings, so a pure
    /// field path is a rebind, not a store.
    Vars(String),
    /// Leaves `first..` of element `index` of `list`. Kept as an index and
    /// not an address: a `mut` argument's callee can grow the list and move
    /// its buffer before the copy-out.
    Elem { list: Value, index: Value, layout: ElemLayout, first: usize },
    /// Slots `offset..` of entry `entry` of `dict`, already resolved from a
    /// raw key by `emit_place_ref` (`frog_dict_insert` for the final leaf,
    /// `emit_dict_find_or_abort` for every step above it).
    Entry { dict: Value, entry: Value, offset: usize },
}

/// Evaluate a place's `[index]` subexpressions, in order: the first of the two
/// steps of using a place. Whatever else the operation evaluates (an assigned
/// value, a call's other arguments) comes next, and `emit_place_ref` last.
fn emit_place_indices(place: &Place, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    place.index_exprs().map(|index| compile_expr(index, bcx, vars, ctx)).collect()
}

/// Walk a place and return where its leaf lives. Every value has exactly one
/// owner, so a write through the path is never observable through another
/// binding and nothing on the way needs copying.
///
/// `indices` are `emit_place_indices`' values. Nothing the program wrote may be
/// evaluated between this and the last use of the result: it could rebind the
/// root or replace a container on the path, and leave the result dangling.
fn emit_place_ref(
    place: &Place,
    indices: &[Value],
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> PlaceRef {
    let root = place.root.as_str();
    let path = &place.path;
    let Some(last) = path.iter().rposition(|s| matches!(s, PlaceSeg::Index { .. })) else {
        return PlaceRef::Vars(var_key(root, &dotted_fields(path)));
    };
    let PlaceSeg::Index { index, elem_ty, is_dict } = &path[last] else {
        unreachable!("`last` was found by matching `Index`")
    };

    let segs = &path[..last];
    let first = segs.iter().position(|s| matches!(s, PlaceSeg::Index { .. }));

    // Fields before the first `[index]` — the whole run, when there is no
    // index — name one flattened leaf `Variable` holding the outermost
    // list. It was declared when `root` was bound: a `List`/`Dict`-typed
    // leaf never recurses further in `struct_fields`, so this names
    // exactly one.
    let list_key = var_key(root, &dotted_fields(&segs[..first.unwrap_or(segs.len())]));
    let list_var = *vars.get(&list_key)
        .unwrap_or_else(|| panic!("place root '{}' is unbound in codegen", list_key));
    let mut cur = bcx.use_var(list_var);

    // Every further `[index]` step reads a nested list/dict out of its
    // parent. A field run after an index
    // names a slot within that element's own flattened layout
    // (`grid[y].cells[x]`), so it contributes an offset, exactly as the
    // trailing run does below. A `Dict` step reads an *existing* entry
    // (`emit_dict_find_or_abort` — the same abort a missing `List` index
    // gets in `emit_list_elem_addr`), never creates one: only
    // the trailing leaf's own `d[k] = v` does that.
    let mut indices = indices.iter().copied();
    let mut next_index_val = || indices.next().expect("one value per `Index` step");
    let mut rest = first.map_or(&[][..], |i| &segs[i..]);
    while let Some((PlaceSeg::Index { index, elem_ty, is_dict }, tail)) = rest.split_first() {
        let next_index = tail.iter().position(|s| matches!(s, PlaceSeg::Index { .. })).unwrap_or(tail.len());
        // For a `Dict` step, `field_run_offset` gives an offset into the
        // *value* type's own leaves (0-based) — the entry's value leaves
        // start only after its `kstride` key leaves (`FrogDict`'s doc
        // comment), so that has to be added on top. A `List` step has no
        // such split (`kstride` is 0), matching today's behavior exactly.
        let offset = field_run_offset(elem_ty, &tail[..next_index], ctx)
            + if *is_dict { dict_kstride(&index.item.ty, ctx) } else { 0 };
        let idx_val = next_index_val();
        let idx_val = if *is_dict {
            let key_wire = to_i64_repr(bcx, &index.item.ty, idx_val);
            emit_dict_find_or_abort(bcx, ctx, cur, key_wire)
        } else {
            idx_val
        };
        cur = if *is_dict {
            emit_entry_load(bcx, ctx, cur, idx_val, offset)
        } else {
            let (_, layout) = elem_layout(elem_ty, ctx);
            let addr = emit_list_elem_addr(bcx, ctx, cur, idx_val, &layout);
            bcx.ins().load(types::I64, heap_mem(), addr, layout.offset(offset))
        };
        rest = &tail[next_index..];
    }

    let idx_val = next_index_val();
    let idx_val = if *is_dict {
        // The trailing leaf: `d[k] = v` inserts if `k` is absent —
        // `frog_dict_insert`, not `emit_dict_find_or_abort`. A *read*
        // through this same place (`place_load`, e.g. `d[k] += 1`) still
        // goes through the now-inserted (zero-valued) entry, matching
        // how `xs[i] += 1` already requires `i` in bounds first.
        // The dict keeps the key when it is new, so the key is handed over.
        let idx_val = keep_vals(bcx, ctx, &index.item.ty, vec![idx_val])[0];
        let key_wire = to_i64_repr(bcx, &index.item.ty, idx_val);
        let insert_id = ctx.func_ids["frog_dict_insert"];
        let callee = ctx.module.declare_func_in_func(insert_id, bcx.func);
        let call = bcx.ins().call(callee, &[cur, key_wire]);
        bcx.inst_results(call)[0]
    } else {
        idx_val
    };
    let offset = field_run_offset(elem_ty, &path[last + 1..], ctx)
        + if *is_dict { dict_kstride(&index.item.ty, ctx) } else { 0 };
    if *is_dict {
        PlaceRef::Entry { dict: cur, entry: idx_val, offset }
    } else {
        PlaceRef::Elem { list: cur, index: idx_val, layout: elem_layout(elem_ty, ctx).1, first: offset }
    }
}

/// A `Dict` key type's leaf width — v1 keys are exactly the four
/// `Trait::Hash` scalars, always one leaf, but this stays a real
/// computation (not a bare `1`) so the deferred structural-key widening
/// (`Trait::Hash`'s doc comment) needs no change here.
fn dict_kstride(key_ty: &Type, ctx: &Ctx) -> usize {
    struct_fields(key_ty, ctx.structs).len().max(1)
}

/// `frog_dict_find(dict, key_wire)`, aborting (`frog_dict_key_missing`) if
/// absent. The read half of a `Dict` place step — a non-final `[key]` in a
/// path reads an existing entry, it never creates one (that's only ever
/// the path's own trailing leaf, via `frog_dict_insert` — see
/// `emit_place_ref`). Also the codegen `Index` *expression* (`d[k]`,
/// non-place) uses this same shape.
fn emit_dict_find_or_abort(bcx: &mut FunctionBuilder, ctx: &mut Ctx, dict: Value, key_wire: Value) -> Value {
    let find_id = ctx.func_ids["frog_dict_find"];
    let find_callee = ctx.module.declare_func_in_func(find_id, bcx.func);
    let find_call = bcx.ins().call(find_callee, &[dict, key_wire]);
    let entry = bcx.inst_results(find_call)[0];

    let neg_one = bcx.ins().iconst(types::I64, -1);
    let missing = bcx.ins().icmp(IntCC::Equal, entry, neg_one);
    let missing_block = bcx.create_block();
    let found_block = bcx.create_block();
    bcx.append_block_param(found_block, types::I64);
    bcx.ins().brif(missing, missing_block, &[], found_block, &[BlockArg::from(entry)]);

    bcx.switch_to_block(missing_block);
    bcx.seal_block(missing_block);
    let key_missing_id = ctx.func_ids["frog_dict_key_missing"];
    let key_missing_callee = ctx.module.declare_func_in_func(key_missing_id, bcx.func);
    bcx.ins().call(key_missing_callee, &[dict, key_wire]);
    bcx.ins().trap(TrapCode::user(4).expect("nonzero trap code"));

    bcx.switch_to_block(found_block);
    bcx.seal_block(found_block);
    bcx.block_params(found_block)[0]
}

/// The flattened-leaf offset a run of `.field` steps names within `ty`.
fn field_run_offset(ty: &Type, segs: &[PlaceSeg], ctx: &Ctx) -> usize {
    let fields = dotted_fields(segs);
    if fields.is_empty() { 0 } else { dotted_leaf_range(ty, &fields, ctx.structs).0 }
}

/// Read slot `offset` of `dict`'s entry `entry`. The caller resolves the key
/// to an entry first (`emit_dict_find_or_abort`/`frog_dict_insert`).
fn emit_entry_load(bcx: &mut FunctionBuilder, ctx: &mut Ctx, dict: Value, entry: Value, offset: usize) -> Value {
    let off_val = bcx.ins().iconst(types::I64, offset as i64);
    let callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_dict_slot"], bcx.func);
    let call = bcx.ins().call(callee, &[dict, entry, off_val]);
    bcx.inst_results(call)[0]
}

fn emit_entry_store(bcx: &mut FunctionBuilder, ctx: &mut Ctx, dict: Value, entry: Value, offset: usize, val: Value) {
    let off_val = bcx.ins().iconst(types::I64, offset as i64);
    let callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_dict_set_slot"], bcx.func);
    bcx.ins().call(callee, &[dict, entry, off_val, val]);
}

/// Read a place's leaf, one value per flattened leaf of `ty`.
fn place_load(
    pref: &PlaceRef,
    ty: &Type,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Vec<Value> {
    let leafs = struct_fields(ty, ctx.structs);
    match pref {
        PlaceRef::Vars(prefix) => leafs.iter()
            .map(|(sub, lty)| {
                let var = get_or_declare_var(bcx, vars, &var_key(prefix, sub), lty);
                bcx.use_var(var)
            })
            .collect(),
        PlaceRef::Elem { list, index, layout, first } => {
            let addr = emit_list_elem_addr(bcx, ctx, *list, *index, layout);
            load_leaves(bcx, addr, layout, *first, &leafs)
        },
        PlaceRef::Entry { dict, entry, offset } => leafs.iter().enumerate()
            .map(|(i, (_, lty))| {
                let raw = emit_entry_load(bcx, ctx, *dict, *entry, offset + i);
                from_i64_repr(bcx, lty, raw)
            })
            .collect(),
    }
}

/// Write `vals` — one per flattened leaf of `ty` — into a place's leaf.
fn place_store(
    pref: &PlaceRef,
    ty: &Type,
    vals: &[Value],
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) {
    let leafs = struct_fields(ty, ctx.structs);
    match pref {
        PlaceRef::Vars(prefix) => {
            for (v, (sub, lty)) in vals.iter().zip(leafs.iter()) {
                let var = get_or_declare_var(bcx, vars, &var_key(prefix, sub), lty);
                bcx.def_var(var, *v);
            }
        },
        PlaceRef::Elem { list, index, layout, first } => {
            let addr = emit_list_elem_addr(bcx, ctx, *list, *index, layout);
            store_leaves(bcx, addr, layout, *first, vals);
        },
        PlaceRef::Entry { dict, entry, offset } => {
            for (i, (v, (_, lty))) in vals.iter().zip(leafs.iter()).enumerate() {
                let raw = to_i64_repr(bcx, lty, *v);
                emit_entry_store(bcx, ctx, *dict, *entry, offset + i, raw);
            }
        },
    }
}

/// Resolve a place to the mutable-builtin-container value at its leaf
/// (`List` or `Dict`), ready to be mutated in place — `push`'s and
/// `remove`'s receiver respectively. The container object never moves
/// (only its buffer does), so nothing is written back to the place.
///
/// `placeholder_ty` only stands in for `struct_fields`'s benefit: a `List`
/// or `Dict` leaf is always exactly one flattened leaf regardless of its
/// real element/key/value types, so callers pass `Type::list(Type::Int)`
/// or `Type::dict(Type::Int, Type::Int)` — any `List`/`Dict` instantiation
/// resolves to the same one-leaf shape here.
fn emit_mutable_container(
    place: &Place,
    indices: &[Value],
    placeholder_ty: &Type,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Value {
    let pref = emit_place_ref(place, indices, bcx, vars, ctx);
    place_load(&pref, placeholder_ty, bcx, vars, ctx)[0]
}

/// Codegen for `TypedExprKind::PlaceAssign` — resolve the place, store the
/// value into it. The two shapes a place can resolve to (`PlaceRef`) are
/// what used to be this function's two branches.
fn compile_place_assign(
    place: &Place,
    value: &Spanned<TypedExpr>,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) {
    let indices = emit_place_indices(place, bcx, vars, ctx);
    let vals = compile_expr_multi(value, bcx, vars, ctx);
    let vals = keep_vals(bcx, ctx, &value.item.ty, vals);
    let pref = emit_place_ref(place, &indices, bcx, vars, ctx);
    let old = place_load(&pref, &value.item.ty, bcx, vars, ctx);
    drop_vals(bcx, ctx, &value.item.ty, &old);
    place_store(&pref, &value.item.ty, &vals, bcx, vars, ctx);
}

/// Compile `expr`. Its heap leaves are either owned
/// temporaries, registered with the current statement (`reg_heap`) and dropped
/// at its end unless a consumer takes them, or views: reads of storage some other
/// owner holds (a binding, a container's element or field, a union's payload).
/// Reading either costs nothing. A consumer that keeps a value copies a view
/// (`own_vals`), so a copy is made only where a value gets a second owner.
///
/// A view lives as long as what it reads, so where a value flows out of a frame
/// (a block's tail, a conditional's branch, a function's result) it is owned
/// first, unless nobody wants the value (`Ctx::discard_next`).
fn compile_expr_multi(
    expr: &Spanned<TypedExpr>,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Vec<Value> {
    use TypedExprKind as K;
    let discard = std::mem::take(&mut ctx.discard_next);
    let outer_span = std::mem::replace(&mut ctx.cur_span, expr.span);
    let vals = compile_expr_multi_inner(expr, bcx, vars, ctx, discard);
    // A view registers nothing (the `Var` arm registers a moved value itself),
    // nor does a struct literal, whose leaves are its fields' own, nor a
    // discarded block or conditional, whose temporaries already ended inside it.
    let registers = match &expr.item.kind {
        K::Var(_) | K::Index { .. } | K::FieldAccess { .. } | K::VariantField { .. }
        | K::Narrow { .. } | K::Assign { .. } | K::Function { .. } | K::StructInit { .. } => false,
        K::Block(_) | K::Conditional { .. } | K::Arena(_) => !discard,
        _ => true,
    };
    if registers {
        reg_heap(bcx, ctx, &expr.item.ty, &vals);
    }
    // After registering, which is what tells an owned temporary from a view.
    let vals = pin_vals(expr, vals, bcx, ctx);
    // Back to the caller's expression, which may keep this value next.
    ctx.cur_span = outer_span;
    vals
}

/// The body of `compile_expr_multi`. `discard` says nobody uses the value.
fn compile_expr_multi_inner(
    expr: &Spanned<TypedExpr>,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
    discard: bool,
) -> Vec<Value> {
    match &expr.item.kind {
        // A literal can be a `Byte` (`TypeChecker::fit_literals`).
        TypedExprKind::IntLit(n) => vec![bcx.ins().iconst(cl_type(&expr.item.ty), *n)],

        TypedExprKind::BoolLit(b) => vec![bcx.ins().iconst(types::I8, *b as i64)],

        TypedExprKind::FloatLit(f) => vec![bcx.ins().f64const(*f)],

        TypedExprKind::StrLit(s) => {
            let (data_val, len_val) = emit_str_literal(s.as_bytes(), bcx, ctx);

            let func_id = ctx.func_ids["frog_alloc_str"];
            let callee  = ctx.module.declare_func_in_func(func_id, bcx.func);
            let call    = bcx.ins().call(callee, &[data_val, len_val]);
            let result  = bcx.inst_results(call)[0];
            vec![result]
        },

        TypedExprKind::Var(name) => {
            let raw = read_var_raw(name, &expr.item.ty, bcx, vars, ctx.structs);
            // A read is a view of the binding. On the name's last use
            // (`Move`) the binding's own object moves into the statement instead,
            // and the binding is cleared, so a consumer that keeps it takes it
            // without a copy. A name that is not owned (a borrowed parameter)
            // never gives its object away.
            let last_use = ctx.liveness.ownership(expr.item.id) == liveness::Ownership::Move;
            if last_use {
                // The leaves of one binding are owned together or not at all.
                let owned: Vec<Variable> = struct_fields(&expr.item.ty, ctx.structs).iter()
                    .filter(|(_, lty)| is_heap_ty(lty))
                    .map(|(path, _)| vars[&var_key(name, path)])
                    .filter(|var| ctx.owned_vars.contains(var))
                    .collect();
                if !owned.is_empty() {
                    for var in owned {
                        let zero = bcx.ins().iconst(types::I64, 0);
                        bcx.def_var(var, zero);
                    }
                    reg_heap(bcx, ctx, &expr.item.ty, &raw);
                }
            }
            raw
        },

        TypedExprKind::Unary { op, expr: inner } => {
            let v = compile_expr(inner, bcx, vars, ctx);
            vec![match op {
                Token::Minus => {
                    if inner.item.ty == Type::Float {
                        bcx.ins().fneg(v)
                    } else {
                        let zero = bcx.ins().iconst(types::I64, 0);
                        bcx.ins().isub(zero, v)
                    }
                },
                Token::Not => {
                    let one = bcx.ins().iconst(types::I8, 1);
                    bcx.ins().bxor(v, one)
                },
                _ => unimplemented!("unary op {:?}", op),
            }]
        },

        TypedExprKind::Binary { op, left, right } => compile_binary(op, left, right, bcx, vars, ctx),

        TypedExprKind::Conditional { cond, true_branch, false_branch } =>
            compile_conditional(expr, cond, true_branch, false_branch, discard, bcx, vars, ctx),

        TypedExprKind::Call { callable, args } => compile_call(callable, args, bcx, vars, ctx),

        TypedExprKind::Index { target, index } if target.item.ty.is_dict() => {
            let dict_val = compile_expr_transient(target, bcx, vars, ctx);
            let key_ty = target.item.ty.as_dict_kv().expect("checked is_dict above").0.clone();
            let idx_val = compile_expr(index, bcx, vars, ctx);
            let key_wire = to_i64_repr(bcx, &key_ty, idx_val);

            // `d[k]` panics on a missing key, mirroring `xs[i]` — see
            // `frog_dict_key_missing`'s doc comment. `.get` (`finish_get`)
            // is the non-panicking form.
            let entry = emit_dict_find_or_abort(bcx, ctx, dict_val, key_wire);

            let leafs = struct_fields(&expr.item.ty, ctx.structs);
            let kstride = target.item.ty.as_dict_kv().map(|(k, _)| struct_fields(k, ctx.structs).len().max(1)).unwrap_or(1);
            let slot_id = ctx.func_ids["frog_dict_slot"];
            let mut results = Vec::with_capacity(leafs.len());
            for (i, (_, lty)) in leafs.iter().enumerate() {
                let callee = ctx.module.declare_func_in_func(slot_id, bcx.func);
                let slot_val = bcx.ins().iconst(types::I64, (kstride + i) as i64);
                let call = bcx.ins().call(callee, &[dict_val, entry, slot_val]);
                let raw = bcx.inst_results(call)[0];
                results.push(from_i64_repr(bcx, lty, raw));
            }
            results
        },

        TypedExprKind::Index { target, index } => {
            let list_val = compile_expr_transient(target, bcx, vars, ctx);
            let idx_val  = compile_expr(index, bcx, vars, ctx);

            let (leafs, layout) = elem_layout(&expr.item.ty, ctx);
            let addr = emit_list_elem_addr(bcx, ctx, list_val, idx_val, &layout);
            load_leaves(bcx, addr, &layout, 0, &leafs)
        },

        TypedExprKind::Slice { target, start, end } => {
            let list_val = compile_expr_transient(target, bcx, vars, ctx);
            // `frog_list_slice` treats i64::MIN/i64::MAX as "bound omitted"
            // sentinels (see its doc comment) — realistic indices never hit
            // these, so there's no ambiguity with an explicit bound.
            let start_val = match start {
                Some(s) => compile_expr(s, bcx, vars, ctx),
                None => bcx.ins().iconst(types::I64, i64::MIN),
            };
            let end_val = match end {
                Some(e) => compile_expr(e, bcx, vars, ctx),
                None => bcx.ins().iconst(types::I64, i64::MAX),
            };

            let id     = ctx.func_ids["frog_list_slice"];
            let callee = ctx.module.declare_func_in_func(id, bcx.func);
            let call   = bcx.ins().call(callee, &[list_val, start_val, end_val]);
            let result = bcx.inst_results(call)[0];
            let elem_has_heap = expr.item.ty.as_list_elem()
                .is_some_and(|e| struct_fields(e, ctx.structs).iter().any(|(_, t)| is_heap_ty(t)));
            if elem_has_heap {
                vec![own_shared_list(bcx, ctx, result)]
            } else {
                vec![result]
            }
        },

        // A `Range` is two plain `i64` leaves (`start`, `end`) — the exact
        // shape `struct_fields` already produces for `Range<Int>`'s
        // registered 2-field layout (see `lower_range`/`RANGE_NAME`).
        // Neither leaf is a pointer, so there is nothing to own.
        TypedExprKind::Range { start, end } => {
            let start_val = compile_expr(start, bcx, vars, ctx);
            let end_val   = compile_expr(end, bcx, vars, ctx);
            vec![start_val, end_val]
        },

        TypedExprKind::Assign { name, value, decl } => {
            if matches!(value.item.kind, TypedExprKind::Function { .. }) {
                vec![bcx.ins().iconst(types::I64, 0)]
            } else {
                let vals = compile_expr_multi(value, bcx, vars, ctx);
                // The binding keeps the value.
                let vals = keep_vals(bcx, ctx, &value.item.ty, vals);
                let leafs = struct_fields(&value.item.ty, ctx.structs);
                if *decl && vars.depth == 0 {
                    // A persistent top-level binding being redeclared: the
                    // value it replaces has no scope to release it.
                    release_top_level_binding(bcx, vars, ctx, name);
                }
                for (v, (path, lty)) in vals.iter().zip(leafs.iter()) {
                    let key = var_key(name, path);
                    let var = if *decl {
                        // A new variable. The one it shadows (an outer scope's,
                        // or an earlier declaration in this scope) is untouched,
                        // and keeps its own owner.
                        declare_fresh_var(bcx, vars, &key, lty)
                    } else {
                        get_or_declare_var(bcx, vars, &key, lty)
                    };
                    if is_heap_ty(lty) {
                        // A rebinding releases the value it replaces. A fresh slot holds 0, so this is a no-op then.
                        drop_var(bcx, ctx, var);
                        if !ctx.known.contains(&var) {
                            register_binding(ctx, var);
                        }
                        ctx.owned_vars.insert(var);
                    }
                    bcx.def_var(var, *v);
                }
                // The assignment's value is a view of the binding.
                vals
            }
        },

        TypedExprKind::Block(stmts) => {
            push_frame(ctx, true);
            let scope = vars.open();
            let mut last = vec![bcx.ins().iconst(types::I64, 0)];
            let n = stmts.len();
            for (i, stmt) in stmts.iter().enumerate() {
                push_frame(ctx, false);
                let is_tail = i + 1 == n;
                // Only the tail's value is used, and only if the block's is.
                ctx.discard_next = !is_tail || discard;
                let mut vals = compile_expr_multi(stmt, bcx, vars, ctx);
                if is_tail && !discard {
                    // The tail is the block's result, so it leaves this
                    // statement and this block: a view of something either
                    // drops is copied first.
                    vals = keep_vals(bcx, ctx, &stmt.item.ty, vals);
                }
                pop_frame(bcx, ctx);
                last = vals;
            }
            pop_frame(bcx, ctx);
            vars.close(scope);
            last
        },

        TypedExprKind::Function { .. } => {
            vec![bcx.ins().iconst(types::I64, 0)]
        },

        TypedExprKind::List(elems) => compile_list_lit(&expr.item.ty, elems, bcx, vars, ctx),

        TypedExprKind::Dict(pairs) => compile_dict_lit(&expr.item.ty, pairs, bcx, vars, ctx),

        TypedExprKind::ForLoop { var, iterable, cond, body, iter_via } => {
            compile_for_loop(var, iterable, iter_via, cond, body, LoopOutput::Discard, bcx, vars, ctx);
            vec![bcx.ins().iconst(types::I64, 0)]
        },

        TypedExprKind::Comprehension { var, iterable, cond, body, iter_via } => {
            let collect = LoopOutput::Collect(elem_layout(&body.item.ty, ctx).1);
            let result_list = compile_for_loop(var, iterable, iter_via, cond, body, collect, bcx, vars, ctx)
                .expect("LoopOutput::Collect always yields a list");
            vec![result_list]
        },

        TypedExprKind::StructInit { fields, .. } => {
            // Already reordered into declared-field order by typeck — just
            // concatenate each field's own flattened leaf values in order.
            // Ownership is per leaf, so each leaf stays what its field made it
            // (a temporary or a view) until a consumer keeps the struct.
            let mut out = Vec::new();
            for (_, v) in fields {
                out.extend(compile_expr_multi(v, bcx, vars, ctx));
            }
            out
        },

        TypedExprKind::FieldAccess { target, field, enum_name } => {
            match enum_name {
                Some(ename) => {
                    let (offset, leaf_types) = enum_field_leaf_types(ename, None, field, ctx.structs, ctx.unions);
                    if let Type::Union(members) = target.item.ty.clone() {
                        if union_is_inline(&members, ctx.structs) {
                            // A *common* field sits at the same leaf index in
                            // every member (each member's flattened field list
                            // is the common fields followed by its own), and
                            // the pointer/scalar partition preserves order
                            // within each column, so its slot is the same
                            // whichever member is live. Unpacking against the
                            // first member is therefore enough — and needs no
                            // runtime tag test, exactly as the boxed path
                            // needs none.
                            let slots = compile_expr_multi_transient(target, bcx, vars, ctx);
                            let leaves = unpack_union_member(&members, &members[0], &slots, bcx, ctx.structs);
                            return leaves[offset..offset + leaf_types.len()].to_vec();
                        }
                    }
                    // A common field of a boxed union, read out of heap
                    // memory: a view of the union's own payload.
                    let ptr = compile_expr_transient(target, bcx, vars, ctx);
                    read_variant_slots(ptr, offset, &leaf_types, bcx, ctx)
                },
                None => {
                    let target_vals = compile_expr_multi_transient(target, bcx, vars, ctx);
                    let (start, len) = field_slice_range(&target.item.ty, field, ctx.structs);
                    target_vals[start..start + len].to_vec()
                },
            }
        },

        TypedExprKind::PlaceAssign { place, value } => {
            compile_place_assign(place, value, bcx, vars, ctx);
            vec![bcx.ins().iconst(types::I64, 0)]
        },

        TypedExprKind::VariantInit { fields, tag, enum_name, variant } =>
            compile_variant_init(&expr.item.ty, enum_name, variant, fields, *tag, bcx, vars, ctx),

        TypedExprKind::IsVariant { target, enum_name, variant, tag } => {
            if let Type::Union(members) = target.item.ty.clone() {
                if union_is_inline(&members, ctx.structs) {
                    let slots = compile_expr_multi_transient(target, bcx, vars, ctx);
                    let idx = nominal_member_index(&members, enum_name, variant);
                    return vec![emit_inline_tag_test(bcx, &slots, idx)];
                }
            }
            let val = compile_expr_transient(target, bcx, vars, ctx);
            let def = ctx.unions.get(enum_name).expect("known union in codegen").clone();
            vec![emit_is_variant(bcx, val, &def, *tag)]
        },

        TypedExprKind::VariantField { target, enum_name, variant, field } => {
            let (offset, leaf_types) = enum_field_leaf_types(enum_name, Some(variant), field, ctx.structs, ctx.unions);
            if let Type::Union(members) = target.item.ty.clone() {
                if union_is_inline(&members, ctx.structs) {
                    // Already guarded by a preceding `IsVariant`, so which
                    // member is live is known statically here.
                    let slots = compile_expr_multi_transient(target, bcx, vars, ctx);
                    let member_ty = Type::strukt(format!("{}.{}", enum_name, variant));
                    let leaves = unpack_union_member(&members, &member_ty, &slots, bcx, ctx.structs);
                    return leaves[offset..offset + leaf_types.len()].to_vec();
                }
            }
            let ptr = compile_expr_transient(target, bcx, vars, ctx);
            read_variant_slots(ptr, offset, &leaf_types, bcx, ctx)
        },

        TypedExprKind::Return(value) => compile_return(value, bcx, vars, ctx),

        TypedExprKind::NoneLit => vec![bcx.ins().iconst(types::I64, heap::IMMEDIATE_NONE)],

        TypedExprKind::Widen { value, tag } => compile_widen(&expr.item.ty, value, *tag, bcx, vars, ctx),

        // A view of the union's payload.
        TypedExprKind::Narrow { value, .. } => compile_narrow(&expr.item.ty, value, bcx, vars, ctx),

        TypedExprKind::TypeTag { target, tag } => {
            let members = match &target.item.ty {
                Type::Union(members) => members.clone(),
                other => unreachable!("TypeTag target must be a union, got {}", other),
            };
            if union_is_inline(&members, ctx.structs) {
                // The tag is a plain register field (slot 0's low 3 bits) —
                // no load, no branch on representation, just mask and compare.
                // Only the tag is read, so the target is a view: under
                // ownership a live union is not copied just to test it.
                let slots = compile_expr_multi_transient(target, bcx, vars, ctx);
                vec![emit_inline_tag_test(bcx, &slots, *tag as usize)]
            } else {
                let val = compile_expr_transient(target, bcx, vars, ctx);
                let target_is_immediate = members.get(*tag as usize) == Some(&Type::None);
                let any_immediate = members.contains(&Type::None);
                vec![emit_tag_test(bcx, val, target_is_immediate, any_immediate, *tag)]
            }
        },

        // Coerce a `Trait::Truthy` value into `Bool` for condition position
        // — see `TypeChecker::coerce_truthy`. Never reached with
        // `value.item.ty == Type::Bool` (that case is a no-op at lowering
        // and never wrapped in this node).
        // A non-lossy numeric promotion — the same `coerce_value` the
        // binary-operator path uses to bring two operands to a common type,
        // applied here at a declared-slot boundary instead. See
        // `TypedExprKind::Coerce`.
        TypedExprKind::Coerce(value) => {
            let v = compile_expr(value, bcx, vars, ctx);
            take_vals(bcx, ctx, &[v]);
            if expr.item.ty == Type::Byte && value.item.ty == Type::Int {
                return vec![emit_narrow_to_byte(bcx, ctx, v)];
            }
            vec![coerce_value(v, &value.item.ty, &expr.item.ty, bcx)]
        },

        TypedExprKind::Truthy(value) => compile_truthy(value, bcx, vars, ctx),

        TypedExprKind::Arena(body) => {
            call_rt(bcx, ctx, "frog_arena_enter");
            ctx.arena_marks.push(ctx.frames.len());
            // A frame of its own, so the temporaries of a body that is not a
            // block end inside the arena, before it is released.
            push_frame(ctx, false);
            let scope = vars.open();
            ctx.discard_next = discard;
            let vals = compile_expr_multi(body, bcx, vars, ctx);
            pop_frame(bcx, ctx);
            vars.close(scope);
            ctx.arena_marks.pop();
            if bcx.is_unreachable() {
                return vals;
            }
            if discard {
                call_rt(bcx, ctx, "frog_arena_evac");
                call_rt(bcx, ctx, "frog_arena_release");
                return vals;
            }
            arena_exit(bcx, ctx, &expr.item.ty, vals)
        },
    }
}

/// Call the argument-less runtime function `name`.
fn call_rt(bcx: &mut FunctionBuilder, ctx: &mut Ctx, name: &str) {
    let id = ctx.func_ids[name];
    let callee = ctx.module.declare_func_in_func(id, bcx.func);
    bcx.ins().call(callee, &[]);
}

/// Leave the innermost `with Arena`: the block's result `vals` (of type `ty`)
/// is deep-copied into the enclosing allocator, and then the arena is released.
/// The copy happens after `frog_arena_evac`, which makes the enclosing
/// allocator the current one.
fn arena_exit(bcx: &mut FunctionBuilder, ctx: &mut Ctx, ty: &Type, vals: Vec<Value>) -> Vec<Value> {
    call_rt(bcx, ctx, "frog_arena_evac");
    let leafs = struct_fields(ty, ctx.structs);
    let out = vals.into_iter().zip(leafs.iter())
        .map(|(v, (_, lty))| if is_heap_ty(lty) { emit_clone_word(bcx, ctx, v) } else { v })
        .collect();
    call_rt(bcx, ctx, "frog_arena_release");
    out
}

/// The structural comparisons all compute equality; `!=` is its negation.
fn negate_if_ne(op: &Token, eq: Value, bcx: &mut FunctionBuilder) -> Value {
    if *op == Token::NotEq {
        let one = bcx.ins().iconst(types::I8, 1);
        bcx.ins().bxor(eq, one)
    } else {
        eq
    }
}

fn compile_binary(op: &Token, left: &Spanned<TypedExpr>, right: &Spanned<TypedExpr>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    // ── Dict membership (`k in d`) — must short-circuit before the `Str`
    // dispatch just below: `left` (the key) may itself be a `Str`, which
    // that guard would otherwise catch first and misread as
    // `frog_str_contains(key, d)`. No `eq_value`/loop needed here, the
    // whole point of the hash index — `left` is a v1 `Trait::Hash`
    // scalar, always exactly one leaf.
    if *op == Token::In && right.item.ty.is_dict() {
        let key_ty = right.item.ty.as_dict_kv().expect("is_dict implies key/value types").0.clone();
        let lv = compile_expr(left, bcx, vars, ctx);
        let key_wire = to_i64_repr(bcx, &key_ty, lv);
        let rv = compile_expr_transient(right, bcx, vars, ctx);
        let find_id = ctx.func_ids["frog_dict_find"];
        let callee = ctx.module.declare_func_in_func(find_id, bcx.func);
        let call = bcx.ins().call(callee, &[rv, key_wire]);
        let entry = bcx.inst_results(call)[0];
        let neg_one = bcx.ins().iconst(types::I64, -1);
        return vec![bcx.ins().icmp(IntCC::NotEqual, entry, neg_one)];
    }

    // ── List membership (`x in xs`) ──────────────────────────────────
    //
    // Unlike `==`, the two operands have different types (an element and a
    // list), so this can't share `eq_list`'s "both operands are This List"
    // framing — it scans `right` comparing each element to `left` via
    // `eq_value` (`list_contains`), short-circuiting on the first hit.
    // Ahead of the `Str` dispatch for the same reason as `Dict` above: `left`
    // may be a `Str`, which would search the list object as if it were text.
    if *op == Token::In && right.item.ty.is_list() {
        let elem = right.item.ty.as_list_elem().expect("is_list implies an element type").clone();
        let lv = compile_expr_multi(left, bcx, vars, ctx);
        let rv = compile_expr_transient(right, bcx, vars, ctx);
        return vec![list_contains(&elem, &left.item.ty, &lv, rv, bcx, ctx)];
    }

    // ── String operations (must short-circuit before numeric path) ──
    if left.item.ty == Type::Str {
        let lv = compile_expr(left,  bcx, vars, ctx);
        let rv = compile_expr(right, bcx, vars, ctx);
        return vec![match op {
            Token::Plus => {
                let id     = ctx.func_ids["frog_str_concat"];
                let callee = ctx.module.declare_func_in_func(id, bcx.func);
                let call   = bcx.ins().call(callee, &[lv, rv]);
                let result = bcx.inst_results(call)[0];
                result
            },
            Token::EqEq | Token::NotEq => {
                let id     = ctx.func_ids["frog_str_eq"];
                let callee = ctx.module.declare_func_in_func(id, bcx.func);
                let call   = bcx.ins().call(callee, &[lv, rv]);
                let result = bcx.inst_results(call)[0];
                if *op == Token::NotEq {
                    let one   = bcx.ins().iconst(types::I64, 1);
                    let xored = bcx.ins().bxor(result, one);
                    bcx.ins().ireduce(types::I8, xored)
                } else {
                    bcx.ins().ireduce(types::I8, result)
                }
            },
            Token::Lt | Token::Gt | Token::LtEq | Token::GtEq => {
                let id     = ctx.func_ids["frog_str_cmp"];
                let callee = ctx.module.declare_func_in_func(id, bcx.func);
                let call   = bcx.ins().call(callee, &[lv, rv]);
                let cmp    = bcx.inst_results(call)[0];
                let zero   = bcx.ins().iconst(types::I64, 0);
                let cc = match op {
                    Token::Lt   => IntCC::SignedLessThan,
                    Token::Gt   => IntCC::SignedGreaterThan,
                    Token::LtEq => IntCC::SignedLessThanOrEqual,
                    Token::GtEq => IntCC::SignedGreaterThanOrEqual,
                    _ => unreachable!(),
                };
                bcx.ins().icmp(cc, cmp, zero)
            },
            Token::In => {
                let id     = ctx.func_ids["frog_str_contains"];
                let callee = ctx.module.declare_func_in_func(id, bcx.func);
                let call   = bcx.ins().call(callee, &[lv, rv]);
                let result = bcx.inst_results(call)[0];
                bcx.ins().ireduce(types::I8, result)
            },
            _ => unimplemented!("string binary op {:?}", op),
        }];
    }

    // ── Range membership (`x in a..b`) — O(1) bounds check ───────────
    //
    // Unlike List's `in`, this needs no scan at all: a `Range`'s two leaves
    // (`start`, `end`) are already loaded as plain `i64`s by `compile_expr_multi`
    // (no pointer, so `_transient` vs. non-`_transient` is moot — see the
    // `TypedExprKind::Range` codegen arm), so membership is just two `icmp`s.
    if *op == Token::In && right.item.ty.is_range() {
        let lv = compile_expr(left, bcx, vars, ctx);
        let range_vals = compile_expr_multi(right, bcx, vars, ctx);
        let (start_val, end_val) = (range_vals[0], range_vals[1]);
        let ge_start = bcx.ins().icmp(IntCC::SignedGreaterThanOrEqual, lv, start_val);
        let lt_end   = bcx.ins().icmp(IntCC::SignedLessThan, lv, end_val);
        return vec![bcx.ins().band(ge_start, lt_end)];
    }

    // `Dict` and `List` membership are handled at the very top of this
    // function, before the `Str` dispatch above — see that block's comment.

    // ── List equality (structural — see `eq_list`) ──────────────────
    //
    // Source-level `==` on a list, dict or union no longer reaches here:
    // `TypeChecker::desugar_notation` rewrites it into the prelude's
    // `__eq<T>`. These arms remain for any compound `Binary` a later pass
    // synthesizes; `eq_value` itself also backs `x in xs`.
    if left.item.ty.is_list() && matches!(op, Token::EqEq | Token::NotEq) {
        let elem = left.item.ty.as_list_elem().expect("is_list implies an element type").clone();
        // Transient on both sides: a structural comparison reads the two
        // lists and stores nothing, so neither operand is aliased by it.
        // Marking them made `if xs == ys` inside a loop that also pushes
        // quadratic — worse than `len`'s version of the same mistake, since
        // it marked two lists per comparison.
        let lv = compile_expr_transient(left,  bcx, vars, ctx);
        let rv = compile_expr_transient(right, bcx, vars, ctx);
        let eq = eq_list(&elem, lv, rv, bcx, ctx);
        return vec![negate_if_ne(op, eq, bcx)];
    }

    // ── Dict equality (structural, order-independent — see `eq_dict`) ──
    if left.item.ty.is_dict() && matches!(op, Token::EqEq | Token::NotEq) {
        let (key_ty, val_ty) = left.item.ty.as_dict_kv().expect("is_dict implies key/value types");
        let (key_ty, val_ty) = (key_ty.clone(), val_ty.clone());
        let lv = compile_expr_transient(left,  bcx, vars, ctx);
        let rv = compile_expr_transient(right, bcx, vars, ctx);
        let eq = eq_dict(&key_ty, &val_ty, lv, rv, bcx, ctx);
        return vec![negate_if_ne(op, eq, bcx)];
    }

    // ── `None` equality: one value, so always equal ─────────────────
    //
    // Both sides still run, for their effects. Comparing their placeholder
    // words numerically was wrong: a call returning `None` yields a dummy
    // that needn't match a `none` literal's, so `f() == none` was false.
    if left.item.ty == Type::None && right.item.ty == Type::None && matches!(op, Token::EqEq | Token::NotEq) {
        compile_expr_multi(left, bcx, vars, ctx);
        compile_expr_multi(right, bcx, vars, ctx);
        return vec![bcx.ins().iconst(types::I8, if *op == Token::EqEq { 1 } else { 0 })];
    }

    // ── Union equality (runtime tag dispatch — see `eq_union`) ──────
    //
    // `compile_expr_multi`, not `compile_expr`: an inline union occupies its
    // whole layout width, and reaching this through the scalar path below is
    // what used to abort codegen on a multi-leaf operand.
    if matches!(left.item.ty, Type::Union(_)) && matches!(op, Token::EqEq | Token::NotEq) {
        let members = match &left.item.ty { Type::Union(m) => m.clone(), _ => unreachable!() };
        let lv = compile_expr_multi(left,  bcx, vars, ctx);
        let rv = compile_expr_multi(right, bcx, vars, ctx);
        let eq = eq_union(&members, &lv, &rv, bcx, ctx);
        return vec![negate_if_ne(op, eq, bcx)];
    }

    // ── Logical and/or (must short-circuit — `right` can have side
    // effects, e.g. `print`, and must not run when `left` already
    // decides the result) ────────────────────────────────────────
    if *op == Token::And || *op == Token::Or {
        let lv = compile_expr(left, bcx, vars, ctx);

        let rhs_bb   = bcx.create_block();
        let merge_bb = bcx.create_block();
        bcx.append_block_param(merge_bb, types::I8);

        if *op == Token::And {
            // `false and right` == false, without evaluating `right`.
            let zero = bcx.ins().iconst(types::I8, 0);
            bcx.ins().brif(lv, rhs_bb, &[], merge_bb, &[BlockArg::from(zero)]);
        } else {
            // `true or right` == true, without evaluating `right`.
            let one = bcx.ins().iconst(types::I8, 1);
            bcx.ins().brif(lv, merge_bb, &[BlockArg::from(one)], rhs_bb, &[]);
        }

        bcx.switch_to_block(rhs_bb);
        bcx.seal_block(rhs_bb);
        let rv = on_one_path(ctx, |ctx| compile_expr(right, bcx, vars, ctx));
        bcx.ins().jump(merge_bb, &[BlockArg::from(rv)]);

        bcx.switch_to_block(merge_bb);
        bcx.seal_block(merge_bb);
        return vec![bcx.block_params(merge_bb)[0]];
    }

    // ── Numeric operations ──────────────────────────────────────────
    let lv = compile_expr(left,  bcx, vars, ctx);
    let rv = compile_expr(right, bcx, vars, ctx);
    let op_ty = numeric_join(&left.item.ty, &right.item.ty).unwrap_or_else(|| left.item.ty.clone());
    // Two `Byte`s are compared as the `Int`s they widen to: the comparisons
    // below are signed.
    let op_ty = if op_ty == Type::Byte { Type::Int } else { op_ty };
    let lv = coerce_value(lv, &left.item.ty, &op_ty, bcx);
    let rv = coerce_value(rv, &right.item.ty, &op_ty, bcx);
    let is_float = op_ty == Type::Float;
    vec![match op {
        Token::Plus  => if is_float { bcx.ins().fadd(lv, rv) } else { bcx.ins().iadd(lv, rv) },
        Token::Minus => if is_float { bcx.ins().fsub(lv, rv) } else { bcx.ins().isub(lv, rv) },
        Token::Star  => if is_float { bcx.ins().fmul(lv, rv) } else { bcx.ins().imul(lv, rv) },
        Token::Slash => if is_float {
            // IEEE division never faults — x/0.0 is ±inf, 0.0/0.0 is
            // NaN — so no guard here, only on the integer path.
            bcx.ins().fdiv(lv, rv)
        } else {
            emit_int_div_guard(bcx, ctx, lv, rv);
            bcx.ins().sdiv(lv, rv)
        },
        Token::EqEq  => if is_float { bcx.ins().fcmp(FloatCC::Equal,               lv, rv) } else { bcx.ins().icmp(IntCC::Equal,                    lv, rv) },
        Token::NotEq => if is_float { bcx.ins().fcmp(FloatCC::NotEqual,            lv, rv) } else { bcx.ins().icmp(IntCC::NotEqual,                 lv, rv) },
        Token::Lt    => if is_float { bcx.ins().fcmp(FloatCC::LessThan,            lv, rv) } else { bcx.ins().icmp(IntCC::SignedLessThan,            lv, rv) },
        Token::Gt    => if is_float { bcx.ins().fcmp(FloatCC::GreaterThan,         lv, rv) } else { bcx.ins().icmp(IntCC::SignedGreaterThan,         lv, rv) },
        Token::LtEq  => if is_float { bcx.ins().fcmp(FloatCC::LessThanOrEqual,    lv, rv) } else { bcx.ins().icmp(IntCC::SignedLessThanOrEqual,     lv, rv) },
        Token::GtEq  => if is_float { bcx.ins().fcmp(FloatCC::GreaterThanOrEqual,  lv, rv) } else { bcx.ins().icmp(IntCC::SignedGreaterThanOrEqual,  lv, rv) },
        // Token::And/Or are handled above, before `rv` is computed,
        // so they short-circuit — they never reach this match.
        _ => unimplemented!("binary op {:?}", op),
    }]
}

/// `TypedExprKind::Conditional`'s codegen — `expr` is the whole conditional
/// node (needed for `expr.item.ty`, both to pick the `Never`/scalar/
/// multi-leaf join shape and, in the multi-leaf case, to lay out
/// `merge_bb`'s block params via `struct_fields`).
/// A conditional's branches are conditional code, so they run at one more depth.
///
/// Each branch owns its value before it reaches the
/// merge (`keep_vals`), so the merged value is a temporary whichever branch ran.
/// A `discard`ed conditional's branches are discarded too, and the merge
/// receives placeholders instead, since nobody reads it.
#[allow(clippy::too_many_arguments)]
fn compile_conditional(
    expr: &Spanned<TypedExpr>,
    cond: &Spanned<TypedExpr>,
    true_branch: &Spanned<TypedExpr>,
    false_branch: &Option<TypedExprRef>,
    discard: bool,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Vec<Value> {
    ctx.depth += 1;
    let vals = compile_conditional_inner(expr, cond, true_branch, false_branch, discard, bcx, vars, ctx);
    ctx.depth -= 1;
    vals
}

/// One branch of a conditional: owned for the merge, or discarded (see `compile_conditional`).
/// Compile code that runs on only one path (a conditional's branch, the right
/// side of `and`/`or`). What it comes to own, it owns on that path alone, so
/// `temp_of` forgets it afterwards. A name read in two branches is one SSA value
/// in both: if the first branch's last use stayed registered, the second would
/// take its own reads for temporaries it owns and keep them without a copy.
fn on_one_path<R>(ctx: &mut Ctx, compile: impl FnOnce(&mut Ctx) -> R) -> R {
    let mut before = ctx.temp_of.clone();
    let result = compile(ctx);
    // A temporary from before that this path took is gone, as far as anyone knows.
    before.retain(|v, _| ctx.temp_of.contains_key(v));
    ctx.temp_of = before;
    result
}

/// Compile `expr` as a scope of its own (a conditional's branch): a
/// declaration that is not inside a `Block` of its own still ends with it.
/// `ctx.discard_next` is consumed by `expr` as usual.
fn compile_scoped_raw(expr: &Spanned<TypedExpr>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let scope = vars.open();
    let vals = compile_expr_multi(expr, bcx, vars, ctx);
    vars.close(scope);
    vals
}

/// True for a bare `let`/`mut` used as a whole branch: with no `Block` there
/// is no frame to own and release what it binds, so the branch needs one.
fn is_bare_declaration(expr: &Spanned<TypedExpr>) -> bool {
    // A branch widened into a union slot wraps the declaration.
    let mut expr = expr;
    while let TypedExprKind::Widen { value, .. } = &expr.item.kind { expr = value; }
    matches!(&expr.item.kind, TypedExprKind::Assign { decl: true, value, .. }
        if !matches!(value.item.kind, TypedExprKind::Function { .. }))
}

/// `compile_scoped_raw`, for a branch whose value nobody uses.
fn compile_scoped(expr: &Spanned<TypedExpr>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    on_one_path(ctx, |ctx| {
        let bare = is_bare_declaration(expr);
        if bare { push_frame(ctx, true); }
        let vals = compile_scoped_raw(expr, bcx, vars, ctx);
        if bare { pop_frame(bcx, ctx); }
        vals
    })
}

fn compile_branch(branch: &Spanned<TypedExpr>, merge_tys: &[types::Type], discard: bool, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    on_one_path(ctx, |ctx| {
        let bare = is_bare_declaration(branch);
        if bare { push_frame(ctx, true); }
        ctx.discard_next = discard;
        let vals = compile_scoped_raw(branch, bcx, vars, ctx);
        let out = if branch.item.ty == Type::Never {
            vals
        } else if discard {
            merge_tys.iter().map(|&t| placeholder_value(bcx, t)).collect()
        } else {
            keep_vals(bcx, ctx, &branch.item.ty, vals)
        };
        // The binding ends with the branch, after its value has been kept.
        if bare { pop_frame(bcx, ctx); }
        out
    })
}

#[allow(clippy::too_many_arguments)]
fn compile_conditional_inner(
    expr: &Spanned<TypedExpr>,
    cond: &Spanned<TypedExpr>,
    true_branch: &Spanned<TypedExpr>,
    false_branch: &Option<TypedExprRef>,
    discard: bool,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Vec<Value> {
    let cond_val = compile_expr(cond, bcx, vars, ctx);

    let true_bb  = bcx.create_block();
    let false_bb = bcx.create_block();
    let merge_bb = bcx.create_block();

    // `expr.item.ty == Never` means *both* branches terminate
    // (each is itself `Never`-typed, or — a match's "missing tail"
    // default, see `lower_match` — is absent and stands for
    // provably-unreachable code; the type system only ever unifies
    // to `Never` when every contributing side is `Never`, so this
    // is inductive, not an assumption). `?`/`!`'s match desugaring
    // (`ERRORS.md` Phase 5) is the first thing that actually builds
    // this shape at codegen — every arm before it always paired a
    // `Never` branch with a real value on the other side. Since
    // nothing downstream of this conditional is ever reachable,
    // `merge_bb` gets no value and no param; each branch supplies
    // its own terminator (`return_`/a nested `Never` conditional's
    // own trap, or a `Never`-returning `Call` — e.g. `panic` — own
    // trap), or — the "missing tail" case — a `trap` here.
    // `merge_bb` itself is simply never reached and stays
    // unlaid-out.
    if expr.item.ty == Type::Never {
        bcx.ins().brif(cond_val, true_bb, &[], false_bb, &[]);

        bcx.switch_to_block(true_bb);
        bcx.seal_block(true_bb);
        compile_scoped(true_branch, bcx, vars, ctx);
        if true_branch.item.ty != Type::Never {
            bcx.ins().trap(TrapCode::user(2).expect("2 is a valid user trap code"));
        }
        bcx.switch_to_block(false_bb);
        bcx.seal_block(false_bb);
        match false_branch {
            Some(fb) => {
                compile_scoped(fb, bcx, vars, ctx);
                if fb.item.ty != Type::Never {
                    bcx.ins().trap(TrapCode::user(2).expect("2 is a valid user trap code"));
                }
            }
            None => { bcx.ins().trap(TrapCode::user(2).expect("2 is a valid user trap code")); }
        }
        // Every path above already ended in a terminator (a nested
        // `Never` conditional's own trap, `return_`, or the `trap`
        // just emitted) — this conditional itself is `Never`-typed,
        // so it might be the tail of its enclosing function body
        // (`build_func_body`'s own tail `return_`
        // would otherwise try to append to an already-filled
        // block), or nested inside a `Block`/another `Conditional`
        // that keeps building after it. Either way it needs a
        // fresh block to land in — see `Return`'s codegen.
        let dead = bcx.create_block();
        bcx.switch_to_block(dead);
        bcx.seal_block(dead);
        return Vec::new();
    }

    let has_value = expr.item.ty != Type::None;
    // Struct-typed *and* inline-union-typed results both need the
    // K-block-param merge below — see `is_multi_leaf_type`.
    let is_multi = is_multi_leaf_type(&expr.item.ty, ctx.structs);

    if !is_multi {
        // ── scalar path, unchanged from before structs existed ──
        let result_ty = cl_type(&expr.item.ty);
        if has_value {
            bcx.append_block_param(merge_bb, result_ty);
        }

        bcx.ins().brif(cond_val, true_bb, &[], false_bb, &[]);

        bcx.switch_to_block(true_bb);
        bcx.seal_block(true_bb);
        // `compile_expr_multi`, not `compile_expr` — a `Never`-typed
        // branch (a `return`) yields zero values, which the
        // single-value wrapper's assertion would reject; every other
        // scalar branch still yields exactly one, unpacked below.
        let merge_tys: Vec<types::Type> = if has_value { vec![result_ty] } else { Vec::new() };
        let tv = compile_branch(true_branch, &merge_tys, discard, bcx, vars, ctx);
        // A `Never`-typed branch has already emitted its own
        // terminator — jumping to `merge_bb` on top of that would
        // be a second terminator in the same block, which
        // Cranelift rejects. Every other branch shape reaches here
        // normally and joins as before.
        if true_branch.item.ty != Type::Never {
            if has_value {
                let tv = if discard { tv[0] } else { ensure_width(tv[0], &true_branch.item.ty, result_ty, bcx) };
                bcx.ins().jump(merge_bb, &[BlockArg::from(tv)]);
            } else {
                bcx.ins().jump(merge_bb, &[]);
            }
        }
        bcx.switch_to_block(false_bb);
        bcx.seal_block(false_bb);
        if let Some(fb) = false_branch {
            let fv = compile_branch(fb, &merge_tys, discard, bcx, vars, ctx);
            if fb.item.ty != Type::Never {
                if has_value {
                    let fv = if discard { fv[0] } else { ensure_width(fv[0], &fb.item.ty, result_ty, bcx) };
                    bcx.ins().jump(merge_bb, &[BlockArg::from(fv)]);
                } else {
                    bcx.ins().jump(merge_bb, &[]);
                }
            }
        } else if has_value {
            // A value-typed `Conditional` with no false branch: only
            // `fold_match_arm`'s guarded last arm builds one, and only when
            // its `tail` is `None`, which the exhaustiveness check makes
            // unreachable — so this value exists to satisfy the merge
            // block's signature and is never read. `placeholder_value`, not
            // `iconst`: `result_ty` is `F64` whenever the match is on a
            // union with a `Float` member, and `iconst` is integer-only.
            let fv = placeholder_value(bcx, result_ty);
            bcx.ins().jump(merge_bb, &[BlockArg::from(fv)]);
        } else {
            bcx.ins().jump(merge_bb, &[]);
        }
        bcx.switch_to_block(merge_bb);
        bcx.seal_block(merge_bb);

        if has_value {
            let merged = bcx.block_params(merge_bb)[0];
            vec![merged]
        } else {
            vec![bcx.ins().iconst(types::I64, 0)]
        }
    } else {
        // ── multi-leaf path: K block params, one per leaf field
        // (`struct_fields`). Struct unification is nominal/exact,
        // so both branches' leaf types are identical to expr's own;
        // an inline union's branches instead each carry their own
        // `Widen`, inserted by typeck at the join (see
        // `TypeChecker::lower_widen`), so this is still just value
        // plumbing.
        let leafs = struct_fields(&expr.item.ty, ctx.structs);
        let param_tys: Vec<types::Type> = leafs.iter().map(|(_, t)| cl_type(t)).collect();
        for t in &param_tys { bcx.append_block_param(merge_bb, *t); }

        bcx.ins().brif(cond_val, true_bb, &[], false_bb, &[]);

        bcx.switch_to_block(true_bb);
        bcx.seal_block(true_bb);
        let tv = compile_branch(true_branch, &param_tys, discard, bcx, vars, ctx);
        // See the scalar path above for why a `Never`-typed branch
        // must not also jump — it already terminated itself.
        if true_branch.item.ty != Type::Never {
            bcx.ins().jump(merge_bb, &block_args(&tv));
        }
        bcx.switch_to_block(false_bb);
        bcx.seal_block(false_bb);
        match false_branch {
            Some(fb) => {
                let fv = compile_branch(fb, &param_tys, discard, bcx, vars, ctx);
                if fb.item.ty != Type::Never {
                    bcx.ins().jump(merge_bb, &block_args(&fv));
                }
            }
            None => {
                let fv: Vec<Value> = param_tys.iter().map(|&t| placeholder_value(bcx, t)).collect();
                bcx.ins().jump(merge_bb, &block_args(&fv));
            }
        };
        bcx.switch_to_block(merge_bb);
        bcx.seal_block(merge_bb);
        bcx.block_params(merge_bb).to_vec()
    }
}

/// The result type a builtin's synthesized callable carries
/// (`Type::Function { result, .. }`), for builtins whose result type depends
/// on their receiver (`replace`, `__list_take`, `__dict_remove_entry`).
fn callable_result(callable: &Spanned<TypedExpr>) -> Type {
    match &callable.item.ty {
        Type::Function { result, .. } => (**result).clone(),
        other => unreachable!("builtin callable typed {:?}, not a function", other),
    }
}

fn compile_call(callable: &Spanned<TypedExpr>, args: &[Arg], bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let func_name = match &callable.item.kind {
        TypedExprKind::Var(name) => name.clone(),
        _ => panic!("only named function calls supported in codegen"),
    };

    // `push(mut place, v)` — a mutating builtin. It needs no node of its
    // own: its receiver is an ordinary `Arg::Mut`, so all that is special
    // here is what to *do* with the resolved list. The next mutating
    // builtin (`pop`, `insert`, a `Map` operation) is another arm here and
    // nothing else. See `typed_ast::Arg`.
    if func_name == "push" {
        let (Arg::Mut(place), Some(v_arg)) = (&args[0], args[1].value()) else {
            unreachable!("typeck's `finish_push` builds push's receiver as `Arg::Mut`")
        };
        let indices = emit_place_indices(place, bcx, vars, ctx);
        let (_, layout) = elem_layout(&v_arg.item.ty, ctx);
        let vvals = compile_expr_multi(v_arg, bcx, vars, ctx);
        let vvals = keep_vals(bcx, ctx, &v_arg.item.ty, vvals);
        let list_val = emit_mutable_container(place, &indices, &Type::list(Type::Int), bcx, vars, ctx);
        push_element(bcx, ctx, list_val, &vvals, &layout);
        return vec![bcx.ins().iconst(types::I64, 0)];
    }

    // `__dict_remove_entry(mut d, k)` — `.remove` on a `Dict`
    // (`typeck::finish_remove`, never spelled in source; `k` is known to be
    // present). The value moves out: its leaves are read, the entry's value
    // slots are cleared so `frog_dict_remove` releases only the key, and the
    // leaves are returned as this call's own temporaries. No copy, no drop,
    // which is what lets a `Linear` value leave a `Dict`.
    if func_name == "__dict_remove_entry" {
        let (Arg::Mut(place), Some(k_arg)) = (&args[0], args[1].value()) else {
            unreachable!("typeck's `finish_remove` builds this call's receiver as `Arg::Mut`")
        };
        let val_ty = callable_result(callable);
        let indices = emit_place_indices(place, bcx, vars, ctx);
        let key_val = compile_expr(k_arg, bcx, vars, ctx);
        let dict_val = emit_mutable_container(place, &indices, &Type::dict(Type::Int, Type::Int), bcx, vars, ctx);
        let key_wire = to_i64_repr(bcx, &k_arg.item.ty, key_val);
        let entry = emit_dict_find_or_abort(bcx, ctx, dict_val, key_wire);
        let kstride = dict_kstride(&k_arg.item.ty, ctx);
        let leafs = struct_fields(&val_ty, ctx.structs);
        let mut out = Vec::with_capacity(leafs.len());
        let zero = bcx.ins().iconst(types::I64, 0);
        for (i, (_, lty)) in leafs.iter().enumerate() {
            let raw = emit_entry_load(bcx, ctx, dict_val, entry, kstride + i);
            emit_entry_store(bcx, ctx, dict_val, entry, kstride + i, zero);
            out.push(from_i64_repr(bcx, lty, raw));
        }
        let remove_id = ctx.func_ids["frog_dict_remove"];
        let callee = ctx.module.declare_func_in_func(remove_id, bcx.func);
        bcx.ins().call(callee, &[dict_val, key_wire]);
        return out;
    }

    // `__list_take(mut xs, i)` — the move-out half of `pop`/`remove` on a
    // `List` (`typeck::list_moves`, `i` already bounds-checked there). Reads
    // element `i`'s leaves, then closes the gap without dropping them: they
    // are this call's temporaries now, so no copy is made and nothing is
    // dropped, which is what lets a `Linear` element leave a `List`.
    if func_name == "__list_take" {
        let (Arg::Mut(place), Some(i_arg)) = (&args[0], args[1].value()) else {
            unreachable!("typeck builds `__list_take`'s receiver as `Arg::Mut`")
        };
        let elem_ty = callable_result(callable);
        let indices = emit_place_indices(place, bcx, vars, ctx);
        let idx_val = compile_expr(i_arg, bcx, vars, ctx);
        let list_val = emit_mutable_container(place, &indices, &Type::list(Type::Int), bcx, vars, ctx);
        let (leafs, layout) = elem_layout(&elem_ty, ctx);
        let addr = emit_list_elem_addr(bcx, ctx, list_val, idx_val, &layout);
        let out = load_leaves(bcx, addr, &layout, 0, &leafs);
        let remove_id = ctx.func_ids["frog_list_remove_at"];
        let callee = ctx.module.declare_func_in_func(remove_id, bcx.func);
        bcx.ins().call(callee, &[list_val, idx_val]);
        return out;
    }

    // `replace(mut place, v)` — store `v` into the place and hand back what
    // was there. The old leaves are read as a view and returned as this
    // call's temporaries, the new ones are kept by the place, so nothing is
    // copied or dropped: an exchange, the one way to move a value out of a
    // place that must stay filled. A `Dict` place is known to exist
    // (typeck guards it with `k in d`), so resolving it inserts nothing.
    if func_name == "replace" {
        let (Arg::Mut(place), Some(v_arg)) = (&args[0], args[1].value()) else {
            unreachable!("typeck builds `replace`'s receiver as `Arg::Mut`")
        };
        let ty = callable_result(callable);
        let indices = emit_place_indices(place, bcx, vars, ctx);
        let vals = compile_expr_multi(v_arg, bcx, vars, ctx);
        let vals = keep_vals(bcx, ctx, &ty, vals);
        let pref = emit_place_ref(place, &indices, bcx, vars, ctx);
        let old = place_load(&pref, &ty, bcx, vars, ctx);
        place_store(&pref, &ty, &vals, bcx, vars, ctx);
        return old;
    }

    // Everything below reads arguments as values. `print` and the host/user
    // call paths that follow take no `mut` place except through the
    // copy-out at the very end, which resolves them itself.
    let arg_exprs: Vec<&Spanned<TypedExpr>> = args.iter().filter_map(Arg::value).collect();

    // `print` accepts values of any type.  Its runtime entry
    // point is selected here, after type checking has established the
    // concrete argument type, so no invalid Str coercion is emitted.
    if func_name == "print" {
        let arg = arg_exprs[0];
        if arg.item.ty == Type::Never {
            // `print`'s builtin signature has no declared param
            // type, so typeck doesn't reject a `Never` argument
            // (e.g. `print(panic("x"))`) the way it would for an
            // ordinary function call. Compile the arg for its
            // trapping side effect via `compile_expr_multi` (not
            // `compile_expr`, which asserts against multi-valued/
            // zero-valued exprs) and propagate `Never` outward.
            let vals = compile_expr_multi(arg, bcx, vars, ctx);
            debug_assert!(vals.is_empty(), "Never-typed expr produced values");
            return Vec::new();
        }
        // Structs, unions and `none` all go through the same type-directed
        // walk as a nested field would — `print_value`'s `Union` arm does
        // the runtime tag dispatch itself, so the top level needs no
        // separate copy of it, and routing `None` here is what makes
        // `print(none)` work instead of falling into the scalar match's
        // panic below.
        if arg.item.ty.is_struct() || matches!(arg.item.ty, Type::Union(_) | Type::None) {
            // Transient: printing walks the value and stores nothing, so no
            // alias survives this — see the `List` case just below for what
            // marking it here would cost.
            let values = compile_expr_multi_transient(arg, bcx, vars, ctx);
            let mut cursor = 0;
            print_value(&arg.item.ty, &values, &mut cursor, bcx, ctx);
            print_fragment("\n", bcx, ctx);
            return vec![bcx.ins().iconst(types::I64, 0)];
        }
        if let Some(inner) = arg.item.ty.as_list_elem().cloned() {
            // Same type-directed walk the struct case above uses: the
            // element loop is emitted here, not delegated to a runtime
            // function that has lost `inner` (plans/DATA.md stage 0).
            // Transient: `print(xs)` only reads the list.
            let list_val = compile_expr_transient(arg, bcx, vars, ctx);
            print_list(&inner, list_val, bcx, ctx);
            print_fragment("\n", bcx, ctx);
            return vec![bcx.ins().iconst(types::I64, 0)];
        }
        if let Some((k, v)) = arg.item.ty.as_dict_kv() {
            let (k, v) = (k.clone(), v.clone());
            let dict_val = compile_expr_transient(arg, bcx, vars, ctx);
            print_dict(&k, &v, dict_val, bcx, ctx);
            print_fragment("\n", bcx, ctx);
            return vec![bcx.ins().iconst(types::I64, 0)];
        }
        let mut arg_val = compile_expr(arg, bcx, vars, ctx);
        if arg.item.ty == Type::Byte { arg_val = coerce_value(arg_val, &Type::Byte, &Type::Int, bcx); }
        let rt_name = match &arg.item.ty {
            Type::Str => "print",
            Type::Int | Type::Byte => "frog_int_println",
            Type::Float => "frog_float_println",
            Type::Bool => "frog_bool_println",
            ty => panic!("print codegen does not support {:?}", ty),
        };
        let func_id = ctx.func_ids[rt_name];
        let callee = ctx.module.declare_func_in_func(func_id, bcx.func);
        bcx.ins().call(callee, &[arg_val]);
        return vec![bcx.ins().iconst(types::I64, 0)];
    }

    // `len(xs)` / `xs.len()` — `List<T>`/`Str`, polymorphic over `T` per
    // typeck's `finish_len`. No `func_ids` entry backs "len" either, so
    // this is dispatched on the argument's concrete type the same way
    // `print` dispatches on its own — a list's length is read
    // inline, the others through their runtime primitives.
    if func_name == "len" {
        let arg = arg_exprs[0];
        // Transient: `len` reads the header and discards the pointer.
        let arg_val = compile_expr_transient(arg, bcx, vars, ctx);
        if arg.item.ty.is_list() {
            return vec![emit_list_len(bcx, arg_val)];
        }
        let rt_name = if arg.item.ty.is_dict() {
            "frog_dict_len"
        } else {
            match &arg.item.ty {
                Type::Str => "frog_str_len",
                ty => panic!("len codegen does not support {:?}", ty),
            }
        };
        let func_id = ctx.func_ids[rt_name];
        let callee = ctx.module.declare_func_in_func(func_id, bcx.func);
        let call = bcx.ins().call(callee, &[arg_val]);
        return vec![bcx.inst_results(call)[0]];
    }

    // `copy(x)` — an explicit deep copy (see typeck's `finish_copy`). It reads
    // `x` and owns the result, exactly as a consumer that keeps a value does,
    // but is not logged as an implicit copy.
    if func_name == "copy" {
        let arg = arg_exprs[0];
        let vals = compile_expr_multi_transient(arg, bcx, vars, ctx);
        // The call's result registers itself as a temporary, like any call's,
        // so the clones are returned unregistered.
        let leafs = struct_fields(&arg.item.ty, ctx.structs);
        return vals.into_iter().zip(leafs.iter())
            .map(|(v, (_, lty))| if is_heap_ty(lty) { emit_clone_word(bcx, ctx, v) } else { v })
            .collect();
    }

    // `to_list(range)` — the explicit `Range<T> -> List<T>` materialization
    // (see typeck's `finish_to_list`). This is exactly what the old
    // `TypedExprKind::Range` codegen arm used to do unconditionally for
    // every range value — `frog_range` still exists as a runtime primitive,
    // now reached only here, opt-in.
    if func_name == "to_list" {
        let arg = arg_exprs[0];
        let range_vals = compile_expr_multi(arg, bcx, vars, ctx);
        let (start_val, end_val) = (range_vals[0], range_vals[1]);
        let id     = ctx.func_ids["frog_range"];
        let callee = ctx.module.declare_func_in_func(id, bcx.func);
        let call   = bcx.ins().call(callee, &[start_val, end_val]);
        let result = bcx.inst_results(call)[0];
        return vec![result];
    }

    // `keys(d)`/`d.keys()`, `values(d)`/`d.values()` — see typeck's
    // `finish_keys_values`. `func_name` is `"keys"` or `"values"` itself,
    // so no separate flag needs threading through.
    if func_name == "keys" || func_name == "values" {
        let arg = arg_exprs[0];
        let (key_ty, val_ty) = arg.item.ty.as_dict_kv().map(|(k, v)| (k.clone(), v.clone())).expect("finish_keys_values checked this is a Dict");
        let dict_val = compile_expr_transient(arg, bcx, vars, ctx);
        let mut result = compile_dict_keys_or_values(&key_ty, &val_ty, func_name == "keys", dict_val, bcx, ctx);
        // `keys(d)`/`values(d)` put the dict's own key or value objects into a
        // new list, so the result must not share them with `d`. A deep copy
        // of the whole result list gives it private elements. Only the heap
        // leaves of the element type matter: a scalar key or value is copied
        // by value already.
        let elem_ty = if func_name == "keys" { &key_ty } else { &val_ty };
        if struct_fields(elem_ty, ctx.structs).iter().any(|(_, t)| is_heap_ty(t)) {
            result = own_shared_list(bcx, ctx, result);
        }
        return vec![result];
    }

    // A registered host function (`FrogStateBuilder::func`,
    // `plans/EMBEDDING.md`) — every one shares the uniform
    // `extern "C" fn(ctx, args, out)` shim signature regardless of its frog
    // type, so it's called through a stack-slot arg/out buffer instead of a
    // native Cranelift call. See "The uniform shim ABI" in the design doc.
    if ctx.host_fns.contains(&func_name) {
        return compile_host_call(&func_name, callable, &arg_exprs, bcx, vars, ctx);
    }

    let func_id = ctx.func_ids[&func_name];
    let local_callee = ctx.module.declare_func_in_func(func_id, bcx.func);

    let param_types: Vec<Type> = match &callable.item.ty {
        Type::Function { params, .. } => params.clone(),
        _ => vec![],
    };
    let return_ty: Type = match &callable.item.ty {
        Type::Function { result, .. } => *result.clone(),
        _ => Type::Int,
    };

    // A `mut` argument is passed by loading its place; the copy-out below
    // writes the callee's final value back into that same place.
    let mut arg_places: Vec<(PlaceRef, Type)> = Vec::new();
    // One group of leaves per argument. A place's are its indices until every
    // argument is evaluated, and its loaded value after that.
    let mut arg_vals: Vec<Vec<Value>> = Vec::with_capacity(args.len());
    // An argument the callee consumes is owned where it is read (`own_vals`), but
    // taken only once every argument is compiled: until the call runs, the
    // statement still owns it, so an early exit in a later argument
    // (`g(make_str(), h()?)`) frees it. A borrowed argument is passed as it is.
    let mut owned_args: Vec<Value> = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        let a = match arg {
            Arg::Value(e) => e,
            Arg::Mut(place) => {
                arg_vals.push(emit_place_indices(place, bcx, vars, ctx));
                continue;
            },
        };
        if is_multi_leaf_type(&a.item.ty, ctx.structs) {
            // Struct args are never widened (nominal/exact match),
            // and an inline-union arg is already the exact target
            // union type by the time codegen sees it (widening
            // happens earlier, at the `Widen` node itself) — either
            // way, flatten straight into the call's arg list, in
            // the same K-`AbiParam`-per-arg order `make_sig` uses.
            let mut av = compile_expr_multi(a, bcx, vars, ctx);
            if !crate::frontend::conventions::is_borrowed_arg(a.item.id) {
                av = own_vals(bcx, ctx, &a.item.ty, av);
                owned_args.extend(&av);
            }
            arg_vals.push(av);
        } else {
            let mut v = compile_expr(a, bcx, vars, ctx);
            if !crate::frontend::conventions::is_borrowed_arg(a.item.id) {
                v = own_vals(bcx, ctx, &a.item.ty, vec![v])[0];
                owned_args.push(v);
            }
            if let Some(param_ty) = param_types.get(i) {
                v = coerce_value(v, &a.item.ty, param_ty, bcx);
            }
            arg_vals.push(vec![v]);
        }
    }
    for (i, arg) in args.iter().enumerate() {
        let Arg::Mut(place) = arg else { continue };
        let param_ty = param_types.get(i).cloned().unwrap_or(Type::Int);
        let pref = emit_place_ref(place, &arg_vals[i], bcx, vars, ctx);
        arg_vals[i] = place_load(&pref, &param_ty, bcx, vars, ctx);
        arg_places.push((pref, param_ty));
    }

    take_vals(bcx, ctx, &owned_args);
    let call = bcx.ins().call(local_callee, &arg_vals.concat());
    if return_ty == Type::Never {
        // The callee never actually hands control back here —
        // either it's `panic` (its FFI print call genuinely does
        // return, so this `trap` is what actually stops execution
        // — see `default_context`'s registration and
        // `declare_rt`'s `"panic"` alias) or a user-declared
        // `: Never` function, whose own tail can only ever be
        // reached on a dead block (`build_func_body`'s Never-body
        // handling), so it never really falls through to return
        // control either — the trap is dead code there, but keeps
        // this block's IR well-formed regardless. Mirrors
        // `Conditional`'s own `Type::Never` codegen path exactly.
        bcx.ins().trap(TrapCode::user(2).expect("2 is a valid user trap code"));
        let dead = bcx.create_block();
        bcx.switch_to_block(dead);
        bcx.seal_block(dead);
        return Vec::new();
    }
    // Every `mut`-marked argument's final value follows the primary
    // return, one contiguous group per argument in call order, sized by
    // that argument's own flattened leaf count — `make_sig`/
    // `build_func_body` on the callee side append exactly these leaves,
    // in this order, after its own declared return (`Function`'s doc
    // comment in `typed_ast.rs`). Split them off before handling the
    // primary return so the three branches below don't need to know
    // about `mut` arguments at all.
    let all_results = bcx.inst_results(call).to_vec();
    let primary_leaf_count = if return_ty == Type::None { 0 } else { struct_fields(&return_ty, ctx.structs).len() };
    let (primary_raw, mut copyout_raw) = all_results.split_at(primary_leaf_count);

    let primary_results = if return_ty == Type::None {
        vec![bcx.ins().iconst(types::I64, 0)]
    } else {
        primary_raw.to_vec()
    };

    // Copy-out: store each `mut` argument's returned leaves back into the
    // place the argument named, which `emit_place_ref` resolved on the way
    // in — what lets a `mut` argument be `f(mut b.items)` and not just
    // `f(mut xs)`.
    for (pref, ty) in &arg_places {
        let leafs = struct_fields(ty, ctx.structs);
        let (this_arg, rest) = copyout_raw.split_at(leafs.len());
        copyout_raw = rest;
        place_store(pref, ty, this_arg, bcx, vars, ctx);
    }

    primary_results
}

/// Call a registered host function through the uniform shim ABI: flatten
/// every argument's leaves into a stack-allocated `args` buffer (raw i64
/// wire format — `to_i64_repr`, the same convention `FrogList`'s data
/// buffer and `__frog_main`'s `out_ptr` already use), call the shim as
/// `shim(frog_ctx_current(), &args, &out)`, then load `out`'s leaves back.
///
/// The buffers are Cranelift stack slots because a host shim's `extern "C"`
/// signature can't itself return more than one value (needed for a
/// struct/union result) or accept `Bool`/`Float` in their native Cranelift
/// types (`cl_type` gives them `I8`/`F64`, not `I64`). The host borrows the
/// arguments and hands over the result (`runtime::host`'s module doc).
fn compile_host_call(func_name: &str, callable: &Spanned<TypedExpr>, args: &[&Spanned<TypedExpr>], bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let return_ty: Type = match &callable.item.ty {
        Type::Function { result, .. } => *result.clone(),
        _ => Type::Int,
    };

    // Flatten every argument into (wire-format value, leaf type) pairs, in
    // the same order `struct_fields` would enumerate them — matching
    // `make_sig`'s own per-arg flattening convention.
    let mut arg_leaves: Vec<(Value, Type)> = Vec::new();
    for a in args {
        if is_multi_leaf_type(&a.item.ty, ctx.structs) {
            let leafs = struct_fields(&a.item.ty, ctx.structs);
            // A host function borrows its arguments (`conventions`' borrowers).
            let vals = compile_expr_multi(a, bcx, vars, ctx);
            for (v, (_, lty)) in vals.iter().zip(leafs.iter()) {
                arg_leaves.push((to_i64_repr(bcx, lty, *v), lty.clone()));
            }
        } else {
            let v = compile_expr(a, bcx, vars, ctx);
            arg_leaves.push((to_i64_repr(bcx, &a.item.ty, v), a.item.ty.clone()));
        }
    }

    let arg_slots = arg_leaves.len().max(1);
    let args_ss = bcx.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot, (arg_slots * 8) as u32, 3,
    ));
    for (i, (v, _)) in arg_leaves.iter().enumerate() {
        bcx.ins().stack_store(types::I64, *v, args_ss, (i * 8) as i32);
    }
    let args_addr = bcx.ins().stack_addr(types::I64, args_ss, 0);

    let ret_leaf_tys: Vec<Type> = struct_fields(&return_ty, ctx.structs).into_iter().map(|(_, t)| t).collect();
    let out_slots = ret_leaf_tys.len().max(1);
    let out_ss = bcx.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot, (out_slots * 8) as u32, 3,
    ));
    let out_addr = bcx.ins().stack_addr(types::I64, out_ss, 0);

    let ctx_id = ctx.func_ids["frog_ctx_current"];
    let ctx_callee = ctx.module.declare_func_in_func(ctx_id, bcx.func);
    let ctx_call = bcx.ins().call(ctx_callee, &[]);
    let ctx_val = bcx.inst_results(ctx_call)[0];

    let func_id = ctx.func_ids[func_name];
    let local_callee = ctx.module.declare_func_in_func(func_id, bcx.func);
    bcx.ins().call(local_callee, &[ctx_val, args_addr, out_addr]);

    if return_ty == Type::None {
        return vec![bcx.ins().iconst(types::I64, 0)];
    }
    let mut results = Vec::with_capacity(ret_leaf_tys.len());
    for (i, lty) in ret_leaf_tys.iter().enumerate() {
        let raw = bcx.ins().stack_load(types::I64, types::I64, out_ss, (i * 8) as i32);
        results.push(from_i64_repr(bcx, lty, raw));
    }
    results
}

fn compile_list_lit(list_ty: &Type, elems: &[Spanned<TypedExpr>], bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let elem_ty = list_ty.as_list_elem().cloned().unwrap_or(Type::Int);
    let (_, layout) = elem_layout(&elem_ty, ctx);
    let cap = bcx.ins().iconst(types::I64, elems.len() as i64);
    let list_ptr = emit_alloc_list(bcx, ctx, cap, &layout);
    // The statement owns the list while its elements compile, so an early
    // exit in a later element (`[a(), b()?]`) frees the list and every
    // element already pushed into it. Each element is taken once pushed,
    // since the list owns it from then on.
    reg_heap(bcx, ctx, list_ty, &[list_ptr]);

    for elem in elems {
        let evs = compile_expr_multi(elem, bcx, vars, ctx);
        let evs = own_vals(bcx, ctx, &elem.item.ty, evs);
        push_element(bcx, ctx, list_ptr, &evs, &layout);
        take_vals(bcx, ctx, &evs);
    }

    // `compile_expr_multi` registers the finished list again as this node's result.
    take_vals(bcx, ctx, &[list_ptr]);
    vec![list_ptr]
}

/// The `runtime::dict::KeyKind` discriminant for a `Dict` key type —
/// `Trait::Hash`'s members. Reuses `KeyKind`'s own `#[repr(u32)]`
/// values rather than re-hardcoding them, so the two enumerations can't
/// silently drift apart.
pub(crate) fn key_kind_of(ty: &Type) -> i64 {
    match ty {
        // A `Byte` key is hashed and compared as its zero-extended word.
        Type::Int | Type::Byte => dict::KeyKind::Int as i64,
        Type::Float => dict::KeyKind::Float as i64,
        Type::Bool  => dict::KeyKind::Bool as i64,
        Type::Str   => dict::KeyKind::Str as i64,
        // `[:]`'s key type is a fresh, never-constrained `TypeVar` —
        // nothing is ever inserted (there's no mutation yet — Dict
        // literals are the only construction path), so which `KeyKind`
        // this dict is tagged with is unobservable. `Int`'s arbitrary but
        // harmless.
        Type::TypeVar { .. } => dict::KeyKind::Int as i64,
        other => unreachable!("Dict key type {:?} is not Hash — typeck should have rejected it", other),
    }
}

fn compile_dict_lit(
    dict_ty: &Type,
    pairs: &[(Spanned<TypedExpr>, Spanned<TypedExpr>)],
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Vec<Value> {
    let (key_ty, val_ty) = dict_ty.as_dict_kv()
        .map(|(k, v)| (k.clone(), v.clone()))
        .unwrap_or((Type::Int, Type::Int));
    let key_leafs = struct_fields(&key_ty, ctx.structs);
    let val_leafs = struct_fields(&val_ty, ctx.structs);
    // v1 keys are exactly the four `Trait::Hash` scalars, always one leaf.
    let kstride = key_leafs.len().max(1) as i64;
    let vstride = val_leafs.len() as i64;
    let mut all_leaf_tys: Vec<Type> = key_leafs.iter().map(|(_, t)| t.clone()).collect();
    all_leaf_tys.extend(val_leafs.iter().map(|(_, t)| t.clone()));
    let ptr_mask = ptr_mask_of(all_leaf_tys.iter());

    let n = pairs.len() as i64;
    let cap_val      = bcx.ins().iconst(types::I64, n);
    let kstride_val  = bcx.ins().iconst(types::I64, kstride);
    let vstride_val  = bcx.ins().iconst(types::I64, vstride);
    let mask_val     = bcx.ins().iconst(types::I64, ptr_mask);
    let key_kind_val = bcx.ins().iconst(types::I64, key_kind_of(&key_ty));

    let alloc_id = ctx.func_ids["frog_alloc_dict"];
    let alloc_ref = ctx.module.declare_func_in_func(alloc_id, bcx.func);
    let alloc_call = bcx.ins().call(alloc_ref, &[cap_val, kstride_val, vstride_val, mask_val, key_kind_val]);
    let dict_ptr = bcx.inst_results(alloc_call)[0];
    // As in `compile_list_lit`, the statement owns the dict while its pairs
    // compile, and each key and value is taken once the dict holds it. An
    // early exit in a value leaves its entry's value slots at 0, which a
    // drop skips.
    reg_heap(bcx, ctx, dict_ty, &[dict_ptr]);

    let insert_id = ctx.func_ids["frog_dict_insert"];
    let insert_ref = ctx.module.declare_func_in_func(insert_id, bcx.func);
    let set_slot_id = ctx.func_ids["frog_dict_set_slot"];
    let set_slot_ref = ctx.module.declare_func_in_func(set_slot_id, bcx.func);

    for (pair_idx, (k, v)) in pairs.iter().enumerate() {
        let kv = compile_expr(k, bcx, vars, ctx);
        let kv = own_vals(bcx, ctx, &key_ty, vec![kv])[0];
        let kv_wire = to_i64_repr(bcx, &key_ty, kv);
        let insert_call = bcx.ins().call(insert_ref, &[dict_ptr, kv_wire]);
        let entry = bcx.inst_results(insert_call)[0];
        take_vals(bcx, ctx, &[kv]);

        let vvs = compile_expr_multi(v, bcx, vars, ctx);
        let vvs = own_vals(bcx, ctx, &v.item.ty, vvs);
        // A repeated key (`["a": x, "a": y]`) lands on the earlier pair's
        // entry, whose value the new one replaces, so that value is freed
        // first. A new entry's value slots hold 0, which a drop skips, and
        // the first pair can never repeat a key.
        if pair_idx > 0 {
            for (i, (_, lty)) in val_leafs.iter().enumerate() {
                if is_heap_ty(lty) {
                    let old = emit_entry_load(bcx, ctx, dict_ptr, entry, kstride as usize + i);
                    emit_drop_word(bcx, ctx, old);
                }
            }
        }
        for (i, (vv, (_, lty))) in vvs.iter().zip(val_leafs.iter()).enumerate() {
            let wire = to_i64_repr(bcx, lty, *vv);
            let slot_val = bcx.ins().iconst(types::I64, kstride + i as i64);
            bcx.ins().call(set_slot_ref, &[dict_ptr, entry, slot_val, wire]);
        }
        take_vals(bcx, ctx, &vvs);
    }

    // `compile_expr_multi` registers the finished dict again as this node's result.
    take_vals(bcx, ctx, &[dict_ptr]);
    vec![dict_ptr]
}

/// `d.keys()` / `d.values()` — allocate a `List` of exactly `frog_dict_len
/// (d)` elements and fill it by reading each entry's key (or value)
/// leaves straight out of `d`, in insertion order (`FrogDict`'s doc
/// comment: no tombstones, so `0..len` already *is* that order — the
/// same fact `print_dict`/`eq_dict` lean on). Mirrors `compile_list_lit`'s
/// allocation and `print_dict`'s loop skeleton.
fn compile_dict_keys_or_values(
    key_ty: &Type,
    val_ty: &Type,
    wants_keys: bool,
    dict_val: Value,
    bcx: &mut FunctionBuilder,
    ctx: &mut Ctx,
) -> Value {
    let key_leafs = struct_fields(key_ty, ctx.structs);
    let val_leafs = struct_fields(val_ty, ctx.structs);
    let kstride = key_leafs.len().max(1) as i64;
    let (leafs, base_offset) = if wants_keys { (&key_leafs, 0) } else { (&val_leafs, kstride) };
    let layout = ElemLayout::of(leafs.iter().map(|(_, t)| t));

    let len_callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_dict_len"], bcx.func);
    let len_call = bcx.ins().call(len_callee, &[dict_val]);
    let len_val = bcx.inst_results(len_call)[0];

    let list_ptr = emit_alloc_list(bcx, ctx, len_val, &layout);

    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    let exit_bb   = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);
    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.ins().jump(header_bb, &[BlockArg::from(zero)]);

    bcx.switch_to_block(header_bb);
    let i = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, i, len_val);
    bcx.ins().brif(in_range, body_bb, &[], exit_bb, &[]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);

    let slot_id = ctx.func_ids["frog_dict_slot"];
    let mut vals = Vec::with_capacity(leafs.len());
    for (leaf_idx, (_, lty)) in leafs.iter().enumerate() {
        let callee = ctx.module.declare_func_in_func(slot_id, bcx.func);
        let slot_val = bcx.ins().iconst(types::I64, base_offset + leaf_idx as i64);
        let call = bcx.ins().call(callee, &[dict_val, i, slot_val]);
        let raw = bcx.inst_results(call)[0];
        vals.push(from_i64_repr(bcx, lty, raw));
    }
    push_element(bcx, ctx, list_ptr, &vals, &layout);

    let i_next = bcx.ins().iadd_imm_s(i, 1);
    bcx.ins().jump(header_bb, &[BlockArg::from(i_next)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(exit_bb);
    bcx.seal_block(exit_bb);

    list_ptr
}

fn compile_variant_init(
    union_ty: &Type,
    enum_name: &str,
    variant: &str,
    fields: &[(String, TypedExprRef)],
    tag: u32,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Vec<Value> {
    // `fields` is the enum's common fields followed by this variant's own
    // (see `check_and_lower`'s variant-call arm), i.e. exactly
    // `struct_fields(Type::strukt("Enum.Variant"))`'s order.
    let mut flat_vals: Vec<Value> = Vec::new();
    let mut flat_types: Vec<Type> = Vec::new();
    for (_, v) in fields {
        let fv = compile_expr_multi(v, bcx, vars, ctx);
        flat_vals.extend(own_vals(bcx, ctx, &v.item.ty, fv));
        flat_types.extend(struct_fields(&v.item.ty, ctx.structs).into_iter().map(|(_, t)| t));
    }
    // Taken only after every field is compiled, so an early exit in a later
    // field still frees the earlier ones (see `compile_call`).
    take_vals(bcx, ctx, &flat_vals);

    if let Type::Union(members) = union_ty {
        if union_is_inline(members, ctx.structs) {
            // No heap object: the variant's fields go straight into the
            // union's columns, tagged in slot 0. This is what unboxes
            // `data Discount is NoDiscount | Percent(pct: Int) | ...` —
            // `roadmap.md`'s top perf item.
            let idx = nominal_member_index(members, enum_name, variant);
            let member_ty = Type::strukt(format!("{}.{}", enum_name, variant));
            return pack_union_member(members, &member_ty, member_tag(idx), &flat_vals, bcx, ctx.structs);
        }
    } else {
        // `union_ty` isn't a union at all: the checked expected type at
        // this construction site was the variant's own qualified struct
        // type directly (`let c: Shape.Circle = Circle(r=3)`), not
        // `Shape` — see `TypeChecker::lower_expected`'s `exact_variant`
        // case. No tag, no box: an ordinary flattened struct value, same
        // representation `StructInit` produces for any other `data` type.
        return flat_vals;
    }

    // A boxed union's variant with no fields at all — neither its own nor
    // common ones its enum declares — carries no information beyond its
    // tag, so it needs no heap object: emit the tag as an immediate. See
    // heap.rs's "Word encoding" for why the GC can tell the two apart.
    if fields.is_empty() {
        return vec![bcx.ins().iconst(types::I64, heap::immediate_variant(tag))];
    }
    vec![box_into_variant(tag, &flat_vals, &flat_types, bcx, ctx)]
}

fn compile_return(value: &Option<TypedExprRef>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let mut results = match value {
        Some(v) => compile_expr_multi(v, bcx, vars, ctx),
        None => Vec::new(),
    };
    // An early exit: the result and each `mut` parameter's final value leave
    // the function, then every open frame is dropped.
    if let Some(v) = value {
        results = keep_vals(bcx, ctx, &v.item.ty, results);
        // Leaving every open `with Arena` on the way out, innermost first.
        for _ in 0..ctx.arena_marks.len() {
            results = arena_exit(bcx, ctx, &v.item.ty, results);
        }
    } else {
        for _ in 0..ctx.arena_marks.len() {
            call_rt(bcx, ctx, "frog_arena_evac");
            call_rt(bcx, ctx, "frog_arena_release");
        }
    }
    results.extend(mut_param_copyout(bcx, ctx));
    drop_all_frames(bcx, ctx);
    bcx.ins().return_(&results);
    // Cranelift requires every block to end in exactly one terminator, and
    // `return_` is one — so whatever IR follows this `Return` in the source
    // (there is always some: it sits inside a `Block`/`Conditional` whose
    // caller keeps building) needs a fresh block to land in. Nothing ever
    // jumps to it: the branch that contains an unconditional `return` has
    // `Type::Never`, and the `Conditional` join checks for exactly that.
    let dead = bcx.create_block();
    bcx.switch_to_block(dead);
    bcx.seal_block(dead);
    Vec::new()
}

/// Coerce `value` (a strict, narrower member type) up into an anonymous
/// union carrying `tag` — see `TypedExprKind::Widen`. `tag` is `value`'s
/// index in the union's normalized member list.
fn compile_widen(union_ty: &Type, value: &Spanned<TypedExpr>, tag: u32, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let members = match union_ty {
        Type::Union(members) => members.clone(),
        other => unreachable!("Widen target must be a union, got {}", other),
    };

    if union_is_inline(&members, ctx.structs) {
        // No allocation at all: the value's own leaves are written into the
        // union's columns and the member tag rides in slot 0. This is what
        // retires `roadmap.md`'s top perf item — an `Int` widened into
        // `Int | PricingError` no longer round-trips through the heap.
        let vals = compile_expr_multi(value, bcx, vars, ctx);
        let vals = keep_vals(bcx, ctx, &value.item.ty, vals);
        // A payload-less member contributes no leaves; `value` still
        // compiles (for its side effects, and because `None`'s own
        // single-slot form is not this union's representation of it).
        let leaf_vals: &[Value] = if matches!(value.item.ty, Type::None | Type::Never) { &[] } else { &vals };
        return pack_union_member(&members, &value.item.ty, member_tag(tag as usize), leaf_vals, bcx, ctx.structs);
    }

    // Boxed union (`union_is_inline` is false — too many members, or
    // self-referential). `tag` is the boxed representation's tag directly:
    // a payload-less member is an immediate, everything else a `FrogVariant`.
    //
    // Except into a variant's *own* nominal union: there the boxed tag is
    // the declaration index (`compile_variant_init`, which `IsVariant` /
    // `emit_is_variant` test against), not `tag`'s sorted member position.
    // `Tree.Branch(...)` retyped to its exact variant and then widened into
    // `Tree` (`TypeChecker::lower_expected`) must box exactly as a
    // `VariantInit` typed `Tree` would, or an `is` test on the last
    // declared variant reads the wrong tag.
    if let Some((decl_tag, unit)) = own_nominal_variant_tag(union_ty, &value.item.ty, ctx) {
        let flat_vals = compile_expr_multi(value, bcx, vars, ctx);
        let flat_vals = keep_vals(bcx, ctx, &value.item.ty, flat_vals);
        if unit {
            return vec![bcx.ins().iconst(types::I64, heap::immediate_variant(decl_tag))];
        }
        let flat_types: Vec<Type> = struct_fields(&value.item.ty, ctx.structs).into_iter().map(|(_, t)| t).collect();
        return vec![box_into_variant(decl_tag, &flat_vals, &flat_types, bcx, ctx)];
    }
    if value.item.ty == Type::None {
        // `None`'s own compiled form (`heap::IMMEDIATE_NONE`) isn't reused
        // directly: this union's own sorted member list may place `None` at
        // a different tag than the standalone unit value's encoding, so it
        // is re-encoded with *this* union's tag. Still compile `value`
        // first for any side effects (none today, but `Widen` shouldn't
        // assume that).
        let _ = compile_expr_multi(value, bcx, vars, ctx);
        return vec![bcx.ins().iconst(types::I64, heap::immediate_variant(tag))];
    }
    let flat_vals = compile_expr_multi(value, bcx, vars, ctx);
    let flat_vals = keep_vals(bcx, ctx, &value.item.ty, flat_vals);
    let flat_types: Vec<Type> = struct_fields(&value.item.ty, ctx.structs).into_iter().map(|(_, t)| t).collect();
    vec![box_into_variant(tag, &flat_vals, &flat_types, bcx, ctx)]
}

/// `compile_widen`'s boxed nominal case: if `member` is a variant `E.V`
/// and `union_ty` is `E`'s own union, `V`'s declaration index and whether
/// it carries no fields at all (an immediate, as in `compile_variant_init`).
fn own_nominal_variant_tag(union_ty: &Type, member: &Type, ctx: &Ctx) -> Option<(u32, bool)> {
    let Type::Named { name, args } = member else { return None };
    if !args.is_empty() { return None; }
    let (enum_name, variant) = name.rsplit_once('.')?;
    let def = ctx.unions.get(enum_name)?;
    if def.ty != *union_ty { return None; }
    let idx = def.variants.iter().position(|(n, _)| n == variant)?;
    Some((idx as u32, def.common.is_empty() && def.variants[idx].1.is_empty()))
}

/// The inverse of `compile_widen`: unbox `value` (a union-typed expression,
/// already known — from a preceding `TypeTag` test — to currently hold
/// `target_ty`) back out as a plain value of that type.
fn compile_narrow(target_ty: &Type, value: &Spanned<TypedExpr>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let members = match &value.item.ty {
        Type::Union(members) => members.clone(),
        other => unreachable!("Narrow source must be a union, got {}", other),
    };

    // `value`'s own leaves are read through, not duplicated: `Narrow`
    // returns the matched member's *own* fields (a fresh extraction,
    // handled — or not — by whatever binds them next, same as
    // `FieldAccess`/`VariantField`), never `value`'s raw pointer itself. A
    // `match` commonly re-reads its scrutinee this way from inside a loop,
    // so this must stay transient for the same reason `Index`'s target does
    // — see `compile_expr_transient`.
    if union_is_inline(&members, ctx.structs) {
        let slots = compile_expr_multi_transient(value, bcx, vars, ctx);
        if matches!(target_ty, Type::None | Type::Never) {
            // Nothing to read — the member carries no information beyond
            // its tag, already proven by the preceding `TypeTag`. One dummy
            // slot keeps arity consistent with `struct_fields`'s generic
            // one-leaf fallback for a non-struct type.
            return vec![bcx.ins().iconst(types::I64, 0)];
        }
        return unpack_union_member(&members, target_ty, &slots, bcx, ctx.structs);
    }

    if *target_ty == Type::None {
        // `value` here is an immediate, not a pointer.
        let _ = compile_expr_transient(value, bcx, vars, ctx);
        return vec![bcx.ins().iconst(types::I64, 0)];
    }
    let ptr = compile_expr_transient(value, bcx, vars, ctx);
    let leaf_types: Vec<Type> = struct_fields(target_ty, ctx.structs).into_iter().map(|(_, t)| t).collect();
    read_variant_slots(ptr, 0, &leaf_types, bcx, ctx)
}

fn compile_truthy(value: &Spanned<TypedExpr>, bcx: &mut FunctionBuilder, vars: &mut Vars, ctx: &mut Ctx) -> Vec<Value> {
    let v = compile_expr(value, bcx, vars, ctx);
    if value.item.ty.is_list() || value.item.ty.is_dict() {
        let len = if value.item.ty.is_list() {
            emit_list_len(bcx, v)
        } else {
            let callee = ctx.module.declare_func_in_func(ctx.func_ids["frog_dict_len"], bcx.func);
            let call   = bcx.ins().call(callee, &[v]);
            bcx.inst_results(call)[0]
        };
        let zero   = bcx.ins().iconst(types::I64, 0);
        let truthy = bcx.ins().icmp(IntCC::NotEqual, len, zero);
        return vec![truthy];
    }
    let truthy = match &value.item.ty {
        Type::Int | Type::Byte => bcx.ins().icmp_imm_s(IntCC::NotEqual, v, 0),
        Type::Float => {
            let zero = bcx.ins().f64const(0.0);
            bcx.ins().fcmp(FloatCC::NotEqual, v, zero)
        },
        // `None` is the immediate `1`, always falsey.
        Type::None => bcx.ins().iconst(types::I8, 0),
        Type::Str => {
            let id     = ctx.func_ids["frog_str_len"];
            let callee = ctx.module.declare_func_in_func(id, bcx.func);
            let call   = bcx.ins().call(callee, &[v]);
            let len    = bcx.inst_results(call)[0];
            let zero   = bcx.ins().iconst(types::I64, 0);
            bcx.ins().icmp(IntCC::NotEqual, len, zero)
        },
        other => unreachable!("Truthy on non-Truthy type {}", other),
    };
    vec![truthy]
}

/// Read `leaf_types.len()` consecutive payload slots starting at `offset`
/// out of the `FrogVariant` at `ptr`, converting each back from its
/// `i64`-wire representation. Each is a view of the variant's payload.
fn read_variant_slots(ptr: Value, offset: usize, leaf_types: &[Type], bcx: &mut FunctionBuilder, _ctx: &mut Ctx) -> Vec<Value> {
    let mut out = Vec::with_capacity(leaf_types.len());
    for (i, lty) in leaf_types.iter().enumerate() {
        // Only a variant that has payload slots to read is ever boxed, so
        // `ptr` here is always a real pointer, never an unboxed immediate.
        let raw = bcx.ins().load(types::I64, heap_mem(), ptr, variant_slot_offset(offset + i));
        out.push(from_i64_repr(bcx, lty, raw));
    }
    out
}

/// Locate field `field` within one enum's runtime payload layout: common
/// fields (declared order) first, then — if `variant` is given — that
/// variant's own fields (declared order) appended right after. Returns the
/// starting slot offset and the field's own flattened leaf types (len 1
/// for a scalar/heap-pointer field, >1 for a nested-struct field) — mirrors
/// `field_slice_range` for structs, generalized to the enum's two-part
/// (common, variant) layout. `variant: None` is used for an ordinary
/// common-field `FieldAccess` (the field must be common — enforced during
/// typeck); `variant: Some(v)` is used for a match-bound `VariantField`.
fn enum_field_leaf_types(enum_name: &str, variant: Option<&str>, field: &str, structs: &StructDefs, unions: &UnionDefs) -> (usize, Vec<Type>) {
    let def = unions.get(enum_name).expect("known enum in codegen");
    let mut offset = 0;
    for (fname, fty) in &def.common {
        let leaves = struct_fields(fty, structs);
        if fname == field {
            return (offset, leaves.into_iter().map(|(_, t)| t).collect());
        }
        offset += leaves.len();
    }
    if let Some(vname) = variant {
        if let Some((_, vfields)) = def.variants.iter().find(|(n, _)| n == vname) {
            for (fname, fty) in vfields {
                let leaves = struct_fields(fty, structs);
                if fname == field {
                    return (offset, leaves.into_iter().map(|(_, t)| t).collect());
                }
                offset += leaves.len();
            }
        }
    }
    panic!("field '{}' not found on enum {} in codegen", field, enum_name);
}

/// Locate field `field` within struct-typed `struct_ty`'s flattened leaf
/// layout, returning `(start, len)` — the slice of `struct_fields(struct_ty)`
/// (and, correspondingly, of `compile_expr_multi`'s output for any
/// expression of that type) that `field` occupies. `len` is `1` for a
/// scalar/heap-pointer field, >1 for a nested-struct field.
fn field_slice_range(struct_ty: &Type, field: &str, structs: &StructDefs) -> (usize, usize) {
    let name = struct_ty.as_struct_name()
        .unwrap_or_else(|| unreachable!("field_slice_range called on non-struct type {:?}", struct_ty));
    let decl_fields = structs.get(struct_ty).cloned().unwrap_or_default();
    let mut offset = 0;
    for (fname, fty) in &decl_fields {
        let leaf_count = struct_fields(fty, structs).len();
        if fname == field {
            return (offset, leaf_count);
        }
        offset += leaf_count;
    }
    panic!("field '{}' not found on struct {} in codegen", field, name);
}

/// The multi-level generalization of `field_slice_range`: the `(offset,
/// len)` range, within `ty`'s own `struct_fields` flattening, occupied by
/// the leaves under dotted path `dotted` (`"i.v"`, matching a nested
/// struct field, not just an immediate one). Used by `PlaceAssign`
/// codegen to find where a suffix field path (`xs[0].f = v`,
/// `xs[0].i.v = v`) lands within the indexed element's own layout —
/// `field_slice_range` itself isn't reusable there since it only compares
/// against one struct's *immediate* declared field names, not a dotted
/// path composed across several `.field` segments.
fn dotted_leaf_range(ty: &Type, dotted: &str, structs: &StructDefs) -> (usize, usize) {
    let leafs = struct_fields(ty, structs);
    let mut start = None;
    let mut count = 0;
    for (i, (path, _)) in leafs.iter().enumerate() {
        let matches = path == dotted || path.starts_with(&format!("{}.", dotted));
        if matches {
            if start.is_none() { start = Some(i); }
            count += 1;
        } else if start.is_some() {
            break;
        }
    }
    (
        start.unwrap_or_else(|| panic!("dotted field path '{}' not found on {:?} in codegen", dotted, ty)),
        count,
    )
}

/// Shared codegen for `for var in iterable (if cond)? body`, used by both
/// `TypedExprKind::ForLoop` (bare loop, `result_list: None`) and
/// `TypedExprKind::Comprehension` (`result_list: Some(list_ptr)`, into
/// which each `body` evaluation is pushed).
///
/// Uses Cranelift block params to carry the loop index across iterations
/// (the same pattern as the `Conditional`/short-circuit `and`/`or` merge
/// blocks above) rather than `Variable`/`declare_var`, which this codebase
/// doesn't otherwise use.
///
/// A loop's body runs once per iteration, so it is conditional code: one depth more.
#[allow(clippy::too_many_arguments)]
fn compile_for_loop(
    var: &str,
    iterable: &Spanned<TypedExpr>,
    iter_via: &Option<IterVia>,
    cond: &Option<Box<Spanned<TypedExpr>>>,
    body: &Spanned<TypedExpr>,
    output: LoopOutput,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Option<Value> {
    ctx.depth += 1;
    let result = compile_for_loop_inner(var, iterable, iter_via, cond, body, output, bcx, vars, ctx);
    ctx.depth -= 1;
    result
}

#[allow(clippy::too_many_arguments)]
fn compile_for_loop_inner(
    var: &str,
    iterable: &Spanned<TypedExpr>,
    iter_via: &Option<IterVia>,
    cond: &Option<Box<Spanned<TypedExpr>>>,
    body: &Spanned<TypedExpr>,
    output: LoopOutput,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Option<Value> {
    // The `Iterable<Item>` trait-dispatch fallback (`RANGES.md` Stage 2) —
    // `iterable`'s type is neither List- nor Range-shaped, so none of this
    // function's index/stride machinery applies at all; hand off entirely.
    if let Some(via) = iter_via {
        return compile_iterable_for_loop(var, iterable, via, cond, body, output, bcx, vars, ctx);
    }

    // A `Range` iterable needs none of this function's list machinery
    // (length, stride, slot addressing) — it's a plain counting
    // loop over two already-loaded `i64`s. Dispatch to a dedicated sibling
    // rather than threading a List/Range distinction through every step
    // below, most of which (stride/slot arithmetic, owning a copy of the
    // element) is genuinely List-specific and doesn't apply.
    if iterable.item.ty.is_range() {
        return compile_for_loop_range(var, iterable, cond, body, output, bcx, vars, ctx);
    }

    // Read-through, not a duplication: the loop walks this pointer directly
    // by index and never stores it into a new binding. See
    // `compile_expr_transient`.
    let list_val = compile_expr_transient(iterable, bcx, vars, ctx);
    let elem_ty = iterable.item.ty.as_list_elem().cloned()
        .unwrap_or_else(|| unreachable!("for-loop iterable must be a List after type checking, got {}", iterable.item.ty));
    let (elem_leafs, layout) = elem_layout(&elem_ty, ctx);
    let len_val = emit_list_len(bcx, list_val);

    // A comprehension's result list is allocated here rather than at the
    // `Comprehension` arm, so it can be sized from the iterable's length —
    // which is only known here.
    //
    // The loop pushes at most one element per iteration, so `len_val` is an
    // exact capacity when there is no filter and an upper bound when there
    // is. Starting at 1 and doubling instead (which is what this did) meant
    // a `realloc` plus a full `memmove` of the buffer at every power of two
    // — `log2(n)` of them per comprehension, and that copying dominated
    // `benches/orders.frog`, whose inner loop rebuilds a ~1300-element list
    // 2000 times.
    //
    // Over-allocating on a selective filter is bounded by the iterable's
    // own element count, so the transient waste is never worse than a
    // second copy of a list the program already has materialized — a range
    // iterable included, since `frog_range` builds a real list too.
    let result_list = match output {
        LoopOutput::Discard => None,
        LoopOutput::Collect(layout) => Some(emit_alloc_list(bcx, ctx, len_val, &layout)),
    };

    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    let exit_bb   = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);

    let zero = bcx.ins().iconst(types::I64, 0);
    bcx.ins().jump(header_bb, &[BlockArg::from(zero)]);

    // `header_bb` has a second predecessor — the back-edge jump emitted at
    // the end of this function — so it can't be sealed until that jump
    // exists. Its sole use of `switch_to_block` before that is fine;
    // sealing (not switching) is what Cranelift requires deferred.
    bcx.switch_to_block(header_bb);
    let i = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, i, len_val);
    bcx.ins().brif(in_range, body_bb, &[], exit_bb, &[]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);
    // Ownership: the loop variable is owned by this iteration, released at its end.
    push_frame(ctx, true);
    let scope = vars.open();

    // Read each leaf field of the current element (1 call for a scalar
    // element, one per leaf for a struct element) and bind `var`'s
    // corresponding `Variable`(s) — mirrors `Assign`'s multi-leaf binding.
    // `i` is an element index the loop header has already bounded by the
    // list's length, so — unlike a user-written `xs[i]`
    // (`emit_list_elem_addr`) — the read needs no bounds check.
    //
    // One address computation for the whole element rather than one per
    // leaf: nothing between these loads can reallocate the buffer (they all
    // happen before the body runs), so `data` is loaded once and each leaf is
    // a constant offset off it.
    let addr = list_elem_addr(bcx, list_val, i, &layout);
    let elem_vals = load_leaves(bcx, addr, &layout, 0, &elem_leafs);
    // The loop variable keeps its own copy of the element.
    let elem_vals = keep_vals(bcx, ctx, &elem_ty, elem_vals);
    for ((leaf_path, lty), elem_val) in elem_leafs.iter().zip(elem_vals) {
        let key = var_key(var, leaf_path);
        let var_id = declare_fresh_var(bcx, vars, &key, lty);
        if is_heap_ty(lty) {
            register_binding(ctx, var_id);
            ctx.owned_vars.insert(var_id);
        }
        bcx.def_var(var_id, elem_val);
    }

    // Optional `if` filter in the loop header: skip straight to the
    // increment (without running `body`) when it's false.
    if let Some(c) = cond {
        let do_bb   = bcx.create_block();
        let skip_bb = bcx.create_block();
        let cond_val = compile_expr(c, bcx, vars, ctx);
        bcx.ins().brif(cond_val, do_bb, &[], skip_bb, &[]);

        bcx.switch_to_block(skip_bb);
        bcx.seal_block(skip_bb);
        drop_top_frame_slots(bcx, ctx);
        let i_next = bcx.ins().iadd_imm_s(i, 1);
        bcx.ins().jump(header_bb, &[BlockArg::from(i_next)]);

        bcx.switch_to_block(do_bb);
        bcx.seal_block(do_bb);
    }

    compile_loop_body(bcx, vars, ctx, result_list, body);
    pop_frame(bcx, ctx);
    vars.close(scope);

    let i_next = bcx.ins().iadd_imm_s(i, 1);
    bcx.ins().jump(header_bb, &[BlockArg::from(i_next)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(exit_bb);
    bcx.seal_block(exit_bb);
    result_list
}

/// `compile_for_loop`'s Range case — a plain counting loop over two
/// already-loaded `i64`s (`start`, `end`), with none of the List version's
/// stride/slot arithmetic, length read, or per-element copy (a
/// range's element is always `Int`, never a pointer). The block
/// param carries the *current element value* directly (not a separate
/// `0..len` index), so advancing the loop and binding the loop variable are
/// the same value — no offset/index indirection at all.
#[allow(clippy::too_many_arguments)]
fn compile_for_loop_range(
    var: &str,
    iterable: &Spanned<TypedExpr>,
    cond: &Option<Box<Spanned<TypedExpr>>>,
    body: &Spanned<TypedExpr>,
    output: LoopOutput,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Option<Value> {
    let range_vals = compile_expr_multi(iterable, bcx, vars, ctx);
    let (start_val, end_val) = (range_vals[0], range_vals[1]);
    let elem_ty = iterable.item.ty.as_range_elem().cloned()
        .unwrap_or_else(|| unreachable!("for-loop iterable must be a Range after type checking, got {}", iterable.item.ty));
    let elem_leafs = struct_fields(&elem_ty, ctx.structs);

    // A comprehension's result list needs a capacity — a range's length is
    // a plain subtraction (clamped to 0, matching `frog_range`'s old
    // "end <= start means empty" convention), no runtime call needed.
    let zero64 = bcx.ins().iconst(types::I64, 0);
    let diff   = bcx.ins().isub(end_val, start_val);
    let is_neg = bcx.ins().icmp(IntCC::SignedLessThan, diff, zero64);
    let len_val = bcx.ins().select(is_neg, zero64, diff);

    let result_list = match output {
        LoopOutput::Discard => None,
        LoopOutput::Collect(layout) => Some(emit_alloc_list(bcx, ctx, len_val, &layout)),
    };

    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    let exit_bb   = bcx.create_block();
    bcx.append_block_param(header_bb, types::I64);

    bcx.ins().jump(header_bb, &[BlockArg::from(start_val)]);

    // Second predecessor is the back-edge below; sealed once that exists.
    bcx.switch_to_block(header_bb);
    let elem = bcx.block_params(header_bb)[0];
    let in_range = bcx.ins().icmp(IntCC::SignedLessThan, elem, end_val);
    bcx.ins().brif(in_range, body_bb, &[], exit_bb, &[]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);
    // Ownership: the loop variable is owned by this iteration, released at its end.
    push_frame(ctx, true);
    let scope = vars.open();

    for (leaf_path, lty) in elem_leafs.iter() {
        let key = var_key(var, leaf_path);
        let var_id = declare_fresh_var(bcx, vars, &key, lty);
        bcx.def_var(var_id, elem);
    }

    // Optional `if` filter: skip straight to the increment when false.
    if let Some(c) = cond {
        let do_bb   = bcx.create_block();
        let skip_bb = bcx.create_block();
        let cond_val = compile_expr(c, bcx, vars, ctx);
        bcx.ins().brif(cond_val, do_bb, &[], skip_bb, &[]);

        bcx.switch_to_block(skip_bb);
        bcx.seal_block(skip_bb);
        let elem_next = bcx.ins().iadd_imm_s(elem, 1);
        bcx.ins().jump(header_bb, &[BlockArg::from(elem_next)]);

        bcx.switch_to_block(do_bb);
        bcx.seal_block(do_bb);
    }

    compile_loop_body(bcx, vars, ctx, result_list, body);
    pop_frame(bcx, ctx);
    vars.close(scope);

    let elem_next = bcx.ins().iadd_imm_s(elem, 1);
    bcx.ins().jump(header_bb, &[BlockArg::from(elem_next)]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(exit_bb);
    bcx.seal_block(exit_bb);
    result_list
}

/// `compile_for_loop`'s `Iterable<Item>` trait-dispatch fallback
/// (`RANGES.md` Stage 2, `IterVia`'s own doc comment). Unlike the List/
/// Range cases, there is no index to bound the loop by — each iteration
/// calls `via.next_call` afresh and tag-tests its `Item?` result, exiting
/// on `None`. Every piece of that (the call itself, the tag test, the
/// unwrap) reuses existing codegen machinery directly — a `mut`-argument
/// call's ordinary copy-in/copy-out convention, and the same
/// `union_is_inline`/`emit_tag_test`/`compile_narrow` helpers
/// `TypedExprKind::TypeTag`/`Narrow` themselves call — so this function's
/// own job is only the loop's block wiring.
#[allow(clippy::too_many_arguments)]
fn compile_iterable_for_loop(
    var: &str,
    iterable: &Spanned<TypedExpr>,
    via: &IterVia,
    cond: &Option<Box<Spanned<TypedExpr>>>,
    body: &Spanned<TypedExpr>,
    output: LoopOutput,
    bcx: &mut FunctionBuilder,
    vars: &mut Vars,
    ctx: &mut Ctx,
) -> Option<Value> {
    // Bind `iterable`'s value into the internal `mut` place `next_call`'s
    // `Arg::Mut` receiver names — exactly like an ordinary `Assign`, once,
    // before the loop starts.
    // Ownership: the iterator variable owns the iterable's value for the whole
    // loop. Its frame is released after the loop, at `exit_bb`.
    push_frame(ctx, true);
    let scope = vars.open();
    let init_vals = compile_expr_multi(iterable, bcx, vars, ctx);
    let init_vals = keep_vals(bcx, ctx, &iterable.item.ty, init_vals);
    let iter_leafs = struct_fields(&iterable.item.ty, ctx.structs);
    for ((path, lty), v) in iter_leafs.iter().zip(init_vals.iter()) {
        let key = var_key(&via.iter_var, path);
        let var_id = declare_fresh_var(bcx, vars, &key, lty);
        if is_heap_ty(lty) {
            register_binding(ctx, var_id);
            ctx.owned_vars.insert(var_id);
        }
        bcx.def_var(var_id, *v);
    }

    // `Item?`'s member list — needed for the tag positions `Widen`/
    // `Narrow`/`TypeTag` already number every union by (`Type::normalize`'s
    // canonical order): `None`'s to test for loop exit, the other's (
    // `Item`'s) to unwrap.
    let opt_ty = via.next_call.item.ty.clone();
    let Type::Union(members) = &opt_ty else {
        unreachable!("Iterable::next always returns Item | None, got {}", opt_ty)
    };
    let none_tag = members.iter().position(|m| *m == Type::None)
        .expect("Item? always includes None") as u32;
    let item_ty = members.iter().find(|m| **m != Type::None).cloned()
        .expect("Item? always includes a non-None Item member");
    let opt_var = format!("{}$opt", via.iter_var);
    let opt_leafs = struct_fields(&opt_ty, ctx.structs);
    // A dummy span: this node exists only inside codegen, compiled once
    // and never diagnosed against — no codegen path reads `.span`.
    let dummy_span = Span::new((0, 0), (0, 0));
    let opt_var_node = Spanned::from(
        TypedExpr { id: 0, ty: opt_ty.clone(), kind: TypedExprKind::Var(opt_var.clone()) },
        dummy_span,
    );

    // Comprehension output has no length to preallocate from ahead of
    // time, unlike List/Range — start small and let `push_element`'s
    // existing growth handle the rest, same as any other unsized producer.
    let result_list = match output {
        LoopOutput::Discard => None,
        LoopOutput::Collect(layout) => {
            let cap = bcx.ins().iconst(types::I64, 1);
            Some(emit_alloc_list(bcx, ctx, cap, &layout))
        }
    };

    let header_bb = bcx.create_block();
    let body_bb   = bcx.create_block();
    let exit_bb   = bcx.create_block();
    bcx.ins().jump(header_bb, &[]);

    // Two predecessors (this jump, and the back edge below) — sealed only
    // once the back edge exists, same discipline every other loop header
    // in this file follows.
    bcx.switch_to_block(header_bb);
    // Ownership: this iteration's frame holds its option and its element copy.
    // It is released at the body's end, or on the none and filter-skip paths.
    push_frame(ctx, true);
    let opt_vals = compile_expr_multi(&via.next_call, bcx, vars, ctx);
    let opt_vals = keep_vals(bcx, ctx, &via.next_call.item.ty, opt_vals);
    for ((path, lty), v) in opt_leafs.iter().zip(opt_vals.iter()) {
        let key = var_key(&opt_var, path);
        let var_id = declare_fresh_var(bcx, vars, &key, lty);
        if is_heap_ty(lty) {
            register_binding(ctx, var_id);
            ctx.owned_vars.insert(var_id);
        }
        bcx.def_var(var_id, *v);
    }
    // Mirrors `TypedExprKind::TypeTag`'s own codegen arm exactly (see
    // codegen/mod.rs's `compile_expr_multi` match) — reading `opt_var_node`
    // twice (here and in the `Narrow` call below) is fine and re-executes
    // no side effect, since a plain `Var` read is pure. The read is a view, so
    // under ownership the option is not copied just to test its tag.
    let is_none_val = if union_is_inline(members, ctx.structs) {
        let slots = compile_expr_multi_transient(&opt_var_node, bcx, vars, ctx);
        emit_inline_tag_test(bcx, &slots, none_tag as usize)
    } else {
        let val = compile_expr_transient(&opt_var_node, bcx, vars, ctx);
        emit_tag_test(bcx, val, true, true, none_tag)
    };
    let none_bb = bcx.create_block();
    bcx.ins().brif(is_none_val, none_bb, &[], body_bb, &[]);
    bcx.switch_to_block(none_bb);
    bcx.seal_block(none_bb);
    drop_top_frame_slots(bcx, ctx);
    bcx.ins().jump(exit_bb, &[]);

    bcx.switch_to_block(body_bb);
    bcx.seal_block(body_bb);
    // Ownership: the loop variable is a copy of the element, owned by this iteration.
    let item_vals = compile_narrow(&item_ty, &opt_var_node, bcx, vars, ctx);
    let item_vals = keep_vals(bcx, ctx, &item_ty, item_vals);
    let elem_leafs = struct_fields(&item_ty, ctx.structs);
    for ((leaf_path, lty), elem_val) in elem_leafs.iter().zip(item_vals) {
        let key = var_key(var, leaf_path);
        let var_id = declare_fresh_var(bcx, vars, &key, lty);
        if is_heap_ty(lty) {
            register_binding(ctx, var_id);
            ctx.owned_vars.insert(var_id);
        }
        bcx.def_var(var_id, elem_val);
    }

    // Optional `if` filter: skip straight to the next `next()` call when
    // false — same shape as the List/Range loops' own filter.
    if let Some(c) = cond {
        let do_bb   = bcx.create_block();
        let skip_bb = bcx.create_block();
        let cond_val = compile_expr(c, bcx, vars, ctx);
        bcx.ins().brif(cond_val, do_bb, &[], skip_bb, &[]);

        bcx.switch_to_block(skip_bb);
        bcx.seal_block(skip_bb);
        drop_top_frame_slots(bcx, ctx);
        bcx.ins().jump(header_bb, &[]);

        bcx.switch_to_block(do_bb);
        bcx.seal_block(do_bb);
    }

    compile_loop_body(bcx, vars, ctx, result_list, body);
    pop_frame(bcx, ctx);

    bcx.ins().jump(header_bb, &[]);
    bcx.seal_block(header_bb);

    bcx.switch_to_block(exit_bb);
    bcx.seal_block(exit_bb);
    pop_frame(bcx, ctx);
    vars.close(scope);
    result_list
}

impl Default for Codegen<JITModule> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M: Module> Codegen<M> {
    /// Snapshot `func_ids` before a `compile_entry` call that might panic
    /// partway through (e.g. after Pass 1 has declared this entry's
    /// functions but before Pass 2 finishes defining them). Pair with
    /// `restore_func_ids` on failure so a half-declared entry's functions
    /// don't linger in the name→FuncId map pointing at undefined code.
    pub fn checkpoint_func_ids(&self) -> HashMap<String, FuncId> {
        self.func_ids.clone()
    }

    pub fn restore_func_ids(&mut self, snapshot: HashMap<String, FuncId>) {
        self.func_ids = snapshot;
    }

    /// Snapshot `source_map`'s length before a `compile_entry` call that
    /// might panic partway through — pair with `restore_source_map` on
    /// failure, same discipline as `checkpoint_func_ids`. Append-only, so a
    /// length is enough; no need to clone the whole `Vec`.
    pub fn checkpoint_source_map(&self) -> usize {
        self.source_map.len()
    }

    pub fn restore_source_map(&mut self, len: usize) {
        self.source_map.truncate(len);
    }

    /// The `plans/DATA.md` Stage 3 source map: every top-level `func`/lambda
    /// declared across every entry so far, in declaration order.
    pub fn source_map(&self) -> &[FnSourceInfo] {
        &self.source_map
    }

    /// The callee names that resolve to imported code: runtime primitives
    /// (`__repr_str`, `frog_read_*`, ...) and host functions. Neither takes
    /// ownership of its arguments, so `conventions::infer` treats every one as
    /// a borrower. A name a user function has since claimed is not imported.
    pub fn imported_callees(&self) -> std::collections::HashSet<String> {
        let decls = self.module.declarations();
        self.func_ids.iter()
            .filter(|(_, id)| decls.get_function_decl(**id).linkage == Linkage::Import)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Replace `builder_ctx` with a fresh one. `FunctionBuilder::new` asserts
    /// its `FunctionBuilderContext` is empty, and it's only ever emptied by
    /// `FunctionBuilder::finalize` — which a `compile_entry` call that panics
    /// (or otherwise aborts) partway through never reaches. Without this,
    /// the *next* compilation attempt on this `Codegen` would immediately
    /// hit that assertion, permanently breaking it. The half-built machine
    /// code left behind in `module`/`func_ids` is harmless dead weight (see
    /// `checkpoint_func_ids`/`restore_func_ids`) — cranelift-jit only
    /// finalizes functions that were actually *defined*, never ones merely
    /// declared, so an abandoned declaration is silently inert.
    pub fn reset_builder_ctx(&mut self) {
        self.builder_ctx = FunctionBuilderContext::new();
    }
}

impl Codegen<JITModule> {
    pub fn new() -> Self {
        // `hosts` is empty, so no name can collide with a runtime primitive.
        Self::new_with_hosts(&[]).expect("empty host list can't collide")
    }

    /// As `new`, but also registers `hosts` — every symbol and its uniform
    /// `(ctx, args, out)` import signature is declared here, before any
    /// frog type has been resolved, which is what lets `FrogStateBuilder`
    /// (`state.rs`) install their frog-visible names into the type checker
    /// afterward. See `plans/EMBEDDING.md`.
    ///
    /// Fails if a host function's name collides with a runtime primitive's
    /// `func_ids` key (e.g. `frog_clone`, `frog_str_len`) — registering one
    /// would silently overwrite that key, so later codegen that looks it up
    /// (`ctx.func_ids["frog_clone"]`, ...) would resolve to the host shim's
    /// `(ctx, args, out)` ABI instead, a wrong-ABI call rather than a
    /// diagnostic. Checked here, against the actual declared keys, rather
    /// than a hand-maintained name list that could drift from them.
    pub fn new_with_hosts(hosts: &[crate::host::HostFn]) -> Result<Self, String> {
        let mut flag_builder = settings::builder();
        flag_builder.set("is_pic", "false").expect("is_pic setting");
        // A struct/union return (plus `mut` copy-out values) flattens into
        // one return value per leaf (`make_sig`), which can exceed the
        // target's return registers: aarch64 has 8, x86_64 SysV only 2.
        // Let Cranelift spill the excess through an implicit return-area
        // pointer. Its layout is not the platform C ABI, which is fine: only
        // froglang-to-froglang calls return more than one value, both sides
        // built by this same ISA; host shims and entry points return at most
        // one value and are unaffected.
        flag_builder.set("enable_multi_ret_implicit_sret", "true").expect("enable_multi_ret_implicit_sret setting");
        // `opt_level` is deliberately left at Cranelift's default of
        // `none`. Measured at `speed` on 2026-08-29: orders 55.8 -> 56.1ms,
        // fib(32) 22.7 -> 23.5ms, both regressions — the extra compile time
        // (+1.3ms on orders) outweighs what GVN/LICM find, because froglang
        // programs are small and JIT compilation is on the critical path of
        // every run. Worth re-testing if whole-program compile time ever
        // stops being a per-run cost.
        let flags = settings::Flags::new(flag_builder);
        let isa = cranelift_native::builder()
            .expect("host machine not supported by Cranelift")
            .finish(flags)
            .expect("ISA builder failed");

        let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());

        // Register runtime symbol addresses so the JIT can resolve call targets.
        builder.symbol("frog_alloc_str",   ffi::frog_alloc_str   as *const u8);
        builder.symbol("frog_str_len",     ffi::frog_str_len     as *const u8);
        builder.symbol("frog_str_concat",  ffi::frog_str_concat  as *const u8);
        builder.symbol("frog_str_eq",      ffi::frog_str_eq      as *const u8);
        builder.symbol("frog_str_cmp",     ffi::frog_str_cmp     as *const u8);
        builder.symbol("frog_str_contains", ffi::frog_str_contains as *const u8);
        builder.symbol("frog_str_print",   ffi::frog_str_print   as *const u8);
        builder.symbol("frog_str_repr_print", ffi::frog_str_repr_print as *const u8);
        builder.symbol("frog_bytes_print", ffi::frog_bytes_print as *const u8);
        builder.symbol("frog_str_println", ffi::frog_str_println as *const u8);
        builder.symbol("frog_panic",       ffi::frog_panic       as *const u8);
        builder.symbol("frog_div_error",   ffi::frog_div_error   as *const u8);
        builder.symbol("frog_byte_overflow", ffi::frog_byte_overflow as *const u8);
        builder.symbol("frog_index_out_of_bounds", ffi::frog_index_out_of_bounds as *const u8);
        builder.symbol("frog_int_println", ffi::frog_int_println as *const u8);
        builder.symbol("frog_float_println", ffi::frog_float_println as *const u8);
        builder.symbol("frog_bool_println", ffi::frog_bool_println as *const u8);
        builder.symbol("frog_int_print", ffi::frog_int_print as *const u8);
        builder.symbol("frog_float_print", ffi::frog_float_print as *const u8);
        builder.symbol("frog_bool_print", ffi::frog_bool_print as *const u8);
        builder.symbol("frog_alloc_list",  ffi::frog_alloc_list  as *const u8);
        builder.symbol("frog_list_grow",   ffi::frog_list_grow   as *const u8);
        builder.symbol("frog_list_slice",  ffi::frog_list_slice  as *const u8);
        builder.symbol("frog_list_remove_at", ffi::frog_list_remove_at as *const u8);
        builder.symbol("frog_range",       ffi::frog_range       as *const u8);
        builder.symbol("frog_alloc_dict",     dict::frog_alloc_dict     as *const u8);
        builder.symbol("frog_dict_len",       dict::frog_dict_len       as *const u8);
        builder.symbol("frog_dict_find",      dict::frog_dict_find      as *const u8);
        builder.symbol("frog_dict_insert",    dict::frog_dict_insert    as *const u8);
        builder.symbol("frog_dict_slot",      dict::frog_dict_slot      as *const u8);
        builder.symbol("frog_dict_set_slot",  dict::frog_dict_set_slot  as *const u8);
        builder.symbol("frog_dict_remove",    dict::frog_dict_remove    as *const u8);
        builder.symbol("frog_dict_key_missing", dict::frog_dict_key_missing as *const u8);
        builder.symbol("frog_heap_dump",     ffi::frog_heap_dump     as *const u8);
        builder.symbol("frog_alloc_variant", ffi::frog_alloc_variant as *const u8);
        builder.symbol("frog_variant_tag", ffi::frog_variant_tag as *const u8);
        builder.symbol("frog_variant_get", ffi::frog_variant_get as *const u8);
        builder.symbol("frog_variant_set", ffi::frog_variant_set as *const u8);
        builder.symbol("frog_clone",       ffi::frog_clone       as *const u8);
        builder.symbol("frog_drop",        ffi::frog_drop        as *const u8);
        builder.symbol("frog_drop_shallow", ffi::frog_drop_shallow as *const u8);
        builder.symbol("frog_arena_enter", ffi::frog_arena_enter as *const u8);
        builder.symbol("frog_arena_evac", ffi::frog_arena_evac as *const u8);
        builder.symbol("frog_arena_release", ffi::frog_arena_release as *const u8);
        builder.symbol("frog_ctx_current", crate::runtime::host::frog_ctx_current as *const u8);
        // `repr` leaves (plans/DATA.md stage 5) — see `desugar_notation` in typeck.rs.
        builder.symbol("frog_int_repr",    ffi::frog_int_repr    as *const u8);
        builder.symbol("frog_float_repr",  ffi::frog_float_repr  as *const u8);
        builder.symbol("frog_bool_repr",   ffi::frog_bool_repr   as *const u8);
        builder.symbol("frog_str_repr",    ffi::frog_str_repr    as *const u8);
        builder.symbol("frog_str_join",    ffi::frog_str_join    as *const u8);
        // `read` (plans/DATA.md stage 5) — see `__read<T>` in frontend/prelude.frog.
        builder.symbol("frog_read_open",      crate::runtime::read::frog_read_open      as *const u8);
        builder.symbol("frog_read_close",     crate::runtime::read::frog_read_close     as *const u8);
        builder.symbol("frog_read_failed",    crate::runtime::read::frog_read_failed    as *const u8);
        builder.symbol("frog_read_offset",    crate::runtime::read::frog_read_offset    as *const u8);
        builder.symbol("frog_read_msg",       crate::runtime::read::frog_read_msg       as *const u8);
        builder.symbol("frog_read_is_int",    crate::runtime::read::frog_read_is_int    as *const u8);
        builder.symbol("frog_read_is_float",  crate::runtime::read::frog_read_is_float  as *const u8);
        builder.symbol("frog_read_is_bool",   crate::runtime::read::frog_read_is_bool   as *const u8);
        builder.symbol("frog_read_is_str",    crate::runtime::read::frog_read_is_str    as *const u8);
        builder.symbol("frog_read_is_none",   crate::runtime::read::frog_read_is_none   as *const u8);
        builder.symbol("frog_read_is_list",   crate::runtime::read::frog_read_is_list   as *const u8);
        builder.symbol("frog_read_is_dict",   crate::runtime::read::frog_read_is_dict   as *const u8);
        builder.symbol("frog_read_is_range",  crate::runtime::read::frog_read_is_range  as *const u8);
        builder.symbol("frog_read_is_struct", crate::runtime::read::frog_read_is_struct as *const u8);
        builder.symbol("frog_read_expect",    crate::runtime::read::frog_read_expect    as *const u8);
        builder.symbol("frog_read_int",       crate::runtime::read::frog_read_int       as *const u8);
        builder.symbol("frog_read_float",     crate::runtime::read::frog_read_float     as *const u8);
        builder.symbol("frog_read_bool",      crate::runtime::read::frog_read_bool      as *const u8);
        builder.symbol("frog_read_byte",      crate::runtime::read::frog_read_byte      as *const u8);
        builder.symbol("frog_read_str",       crate::runtime::read::frog_read_str       as *const u8);
        builder.symbol("frog_read_field",     crate::runtime::read::frog_read_field     as *const u8);
        builder.symbol("frog_read_arg",       crate::runtime::read::frog_read_arg       as *const u8);
        builder.symbol("frog_read_is_call",   crate::runtime::read::frog_read_is_call   as *const u8);
        builder.symbol("frog_read_list_len",  crate::runtime::read::frog_read_list_len  as *const u8);
        builder.symbol("frog_read_list_at",   crate::runtime::read::frog_read_list_at   as *const u8);
        builder.symbol("frog_read_dict_len",  crate::runtime::read::frog_read_dict_len  as *const u8);
        builder.symbol("frog_read_dict_key_at", crate::runtime::read::frog_read_dict_key_at as *const u8);
        builder.symbol("frog_read_dict_val_at", crate::runtime::read::frog_read_dict_val_at as *const u8);
        builder.symbol("frog_read_range_lo",  crate::runtime::read::frog_read_range_lo  as *const u8);
        builder.symbol("frog_read_range_hi",  crate::runtime::read::frog_read_range_hi  as *const u8);
        // `json` (plans/DATA.md stage 8) — the prelude's `__json_write` (serialize)
        // and `__json_read` (parse). `__repr_int`/`__repr_bool` are reused
        // as-is above: their output is already JSON-legal.
        builder.symbol("frog_json_escape",     crate::runtime::json::frog_json_escape     as *const u8);
        builder.symbol("frog_json_float_repr", crate::runtime::json::frog_json_float_repr as *const u8);
        builder.symbol("frog_json_open",       crate::runtime::json::frog_json_open       as *const u8);
        builder.symbol("frog_json_close",      crate::runtime::json::frog_json_close      as *const u8);
        builder.symbol("frog_json_failed",     crate::runtime::json::frog_json_failed     as *const u8);
        builder.symbol("frog_json_offset",     crate::runtime::json::frog_json_offset     as *const u8);
        builder.symbol("frog_json_msg",        crate::runtime::json::frog_json_msg        as *const u8);
        builder.symbol("frog_json_is_int",     crate::runtime::json::frog_json_is_int     as *const u8);
        builder.symbol("frog_json_is_float",   crate::runtime::json::frog_json_is_float   as *const u8);
        builder.symbol("frog_json_is_bool",    crate::runtime::json::frog_json_is_bool    as *const u8);
        builder.symbol("frog_json_is_str",     crate::runtime::json::frog_json_is_str     as *const u8);
        builder.symbol("frog_json_is_null",    crate::runtime::json::frog_json_is_null    as *const u8);
        builder.symbol("frog_json_is_array",   crate::runtime::json::frog_json_is_array   as *const u8);
        builder.symbol("frog_json_is_object",  crate::runtime::json::frog_json_is_object  as *const u8);
        builder.symbol("frog_json_is_number",  crate::runtime::json::frog_json_is_number  as *const u8);
        builder.symbol("frog_json_has",        crate::runtime::json::frog_json_has        as *const u8);
        builder.symbol("frog_json_expect",     crate::runtime::json::frog_json_expect     as *const u8);
        builder.symbol("frog_json_int",        crate::runtime::json::frog_json_int        as *const u8);
        builder.symbol("frog_json_float",      crate::runtime::json::frog_json_float      as *const u8);
        builder.symbol("frog_json_bool",       crate::runtime::json::frog_json_bool       as *const u8);
        builder.symbol("frog_json_byte",       crate::runtime::json::frog_json_byte       as *const u8);
        builder.symbol("frog_json_str",        crate::runtime::json::frog_json_str        as *const u8);
        builder.symbol("frog_json_get",        crate::runtime::json::frog_json_get        as *const u8);
        builder.symbol("frog_json_at",         crate::runtime::json::frog_json_at         as *const u8);
        builder.symbol("frog_json_len",        crate::runtime::json::frog_json_len        as *const u8);
        builder.symbol("frog_json_obj_len",    crate::runtime::json::frog_json_obj_len    as *const u8);
        builder.symbol("frog_json_key_at",     crate::runtime::json::frog_json_key_at     as *const u8);
        builder.symbol("frog_json_val_at",     crate::runtime::json::frog_json_val_at     as *const u8);

        // Host functions (`FrogStateBuilder::func`, `plans/EMBEDDING.md`).
        // Registered before any frog type is resolved — each shim's JIT
        // signature is the uniform `(ctx, args, out)` triple regardless of
        // its frog type, which is exactly what makes that ordering
        // possible. A duplicate `symbol` name here would make
        // `JITBuilder::symbol` non-deterministic about which address wins;
        // `FrogStateBuilder::build` is what actually rejects a colliding or
        // reserved name, so this loop trusts its caller.
        for host in hosts {
            builder.symbol(host.symbol, host.shim);
        }

        let mut module = JITModule::new(builder);
        let (func_ids, host_fns) = declare_runtime_imports(&mut module, hosts)?;

        Ok(Codegen {
            module,
            str_literals: StrLiterals::default(),
            func_ids,
            builder_ctx: FunctionBuilderContext::new(),
            host_fns,
            source_map: Vec::new(),
        })
    }
}

/// Declare the `Linkage::Import` signature of every runtime `frog_*` entry
/// point and every host shim into `module`, returning the `func_ids` name map
/// and the set of host-fn names. Shared by the JIT (`new_with_hosts`) and the
/// AOT object backend (`new_object`): both need identical import declarations,
/// and only *how* each symbol is resolved differs (the JIT bakes an address
/// via `JITBuilder::symbol`; the linker resolves it for an object). Errors if
/// a host name collides with a runtime primitive's `func_ids` key.
fn declare_runtime_imports(
    module: &mut dyn Module,
    hosts: &[crate::host::HostFn],
) -> Result<(HashMap<String, FuncId>, std::collections::HashSet<String>), String> {
    let mut func_ids = HashMap::<String, FuncId>::new();
    let mut host_fns = std::collections::HashSet::new();

    use types::I64;
    // Declare Cranelift import signatures for each runtime function.
    declare_rt(module, &mut func_ids, "frog_alloc_str",  "frog_alloc_str",  &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_len",    "frog_str_len",    &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_concat", "frog_str_concat", &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_eq",     "frog_str_eq",     &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_cmp",    "frog_str_cmp",    &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_contains", "frog_str_contains", &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_print",  "frog_str_print",  &[I64],           None);
    declare_rt(module, &mut func_ids, "frog_str_repr_print", "frog_str_repr_print", &[I64], None);
    declare_rt(module, &mut func_ids, "frog_bytes_print", "frog_bytes_print", &[I64, I64], None);
    // "print" in froglang calls frog_str_println (with newline).
    declare_rt(module, &mut func_ids, "frog_str_println","print",           &[I64],           None);
    // `panic` prints its message and exits the process from the runtime
    // side (`ffi::frog_panic`); it never returns. It used to be an alias
    // for `frog_str_println`, relying on the generic `Call` codegen's
    // `Type::Never` handling to emit a `trap` once the call came back —
    // but a `trap` is SIGILL, so `panic("boom")` printed its message and
    // then died with exit 132 instead of a clean 1. The `Never` trap
    // after the call is now dead code, which is exactly what it's for.
    declare_rt(module, &mut func_ids, "frog_panic",     "panic",           &[I64],           None);
    // `!`'s desugaring (`TypeChecker::build_unwrap_arms`) resolves to
    // this reserved alias, not `"panic"`, so it can't be redirected by
    // a user-defined `func panic(...)` (which would overwrite the
    // `"panic"` key above via the ordinary user-function registration
    // path) — see `UNWRAP_PANIC_NAME` in typeck.rs.
    declare_rt(module, &mut func_ids, "frog_panic",     "panic!builtin",   &[I64],           None);
    // Integer-division fault reporting — see `emit_int_div_guard`.
    declare_rt(module, &mut func_ids, "frog_div_error", "frog_div_error",  &[I64],           None);
    declare_rt(module, &mut func_ids, "frog_byte_overflow", "frog_byte_overflow", &[I64], None);
    declare_rt(module, &mut func_ids, "frog_index_out_of_bounds", "frog_index_out_of_bounds", &[I64, I64], None);
    declare_rt(module, &mut func_ids, "frog_int_println", "frog_int_println", &[I64],           None);
    declare_rt(module, &mut func_ids, "frog_float_println", "frog_float_println", &[types::F64], None);
    declare_rt(module, &mut func_ids, "frog_bool_println", "frog_bool_println", &[types::I8],  None);
    declare_rt(module, &mut func_ids, "frog_int_print", "frog_int_print", &[I64], None);
    declare_rt(module, &mut func_ids, "frog_float_print", "frog_float_print", &[types::F64], None);
    declare_rt(module, &mut func_ids, "frog_bool_print", "frog_bool_print", &[types::I8], None);
    declare_rt(module, &mut func_ids, "frog_alloc_list", "frog_alloc_list", &[I64, I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_list_grow",  "frog_list_grow",  &[I64],           None);
    declare_rt(module, &mut func_ids, "frog_list_slice", "frog_list_slice", &[I64, I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_list_remove_at", "frog_list_remove_at", &[I64, I64], None);
    declare_rt(module, &mut func_ids, "frog_range",      "frog_range",      &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_alloc_dict",       "frog_alloc_dict",       &[I64, I64, I64, I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_dict_len",         "frog_dict_len",         &[I64],                     Some(I64));
    declare_rt(module, &mut func_ids, "frog_dict_find",        "frog_dict_find",        &[I64, I64],                Some(I64));
    declare_rt(module, &mut func_ids, "frog_dict_insert",      "frog_dict_insert",      &[I64, I64],                Some(I64));
    declare_rt(module, &mut func_ids, "frog_dict_slot",        "frog_dict_slot",        &[I64, I64, I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_dict_set_slot",    "frog_dict_set_slot",    &[I64, I64, I64, I64],      None);
    declare_rt(module, &mut func_ids, "frog_dict_remove",      "frog_dict_remove",      &[I64, I64],                Some(I64));
    declare_rt(module, &mut func_ids, "frog_dict_key_missing", "frog_dict_key_missing", &[I64, I64],                None);
    declare_rt(module, &mut func_ids, "frog_heap_dump",    "heap_dump",         &[],               None);
    declare_rt(module, &mut func_ids, "frog_alloc_variant", "frog_alloc_variant", &[I64, I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_variant_tag", "frog_variant_tag", &[I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_variant_get", "frog_variant_get", &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_variant_set", "frog_variant_set", &[I64, I64, I64], None);
    // Ownership: a deep copy for a consumer that keeps a view (`own_vals`),
    // and the frees at a frame's end (`emit_drop_word`).
    declare_rt(module, &mut func_ids, "frog_clone",       "frog_clone",       &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_drop",        "frog_drop",        &[I64],           None);
    declare_rt(module, &mut func_ids, "frog_drop_shallow", "frog_drop_shallow", &[I64],         None);
    declare_rt(module, &mut func_ids, "frog_arena_enter", "frog_arena_enter", &[], None);
    declare_rt(module, &mut func_ids, "frog_arena_evac", "frog_arena_evac", &[], None);
    declare_rt(module, &mut func_ids, "frog_arena_release", "frog_arena_release", &[], None);
    // Fetches the `FrogCtx*` a host call passes as its own argument 0
    // — never an `iconst` of a host address (see `plans/EMBEDDING.md`,
    // "Getting the ctx pointer without baking an address").
    declare_rt(module, &mut func_ids, "frog_ctx_current", "frog_ctx_current", &[], Some(I64));
    // `repr` leaves (plans/DATA.md stage 5). `__repr_int`/`__repr_float`/
    // `__repr_bool`/`__repr_str`/`__str_join` are the `func_ids` keys
    // `desugar_notation` synthesizes `Var(...)` callables under — never
    // spellable in source, so they need no `compile_call` special case:
    // they go through the ordinary named-call path at the bottom of
    // `compile_call`, keyed by these aliases exactly like `"print"` is
    // an alias for `frog_str_println` above.
    declare_rt(module, &mut func_ids, "frog_int_repr",   "__repr_int",     &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_float_repr", "__repr_float",   &[types::F64],    Some(I64));
    declare_rt(module, &mut func_ids, "frog_bool_repr",  "__repr_bool",    &[types::I8],     Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_repr",   "__repr_str",     &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_str_join",   "__str_join",     &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_open",     "frog_read_open",     &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_close",    "frog_read_close",    &[],              None);
    declare_rt(module, &mut func_ids, "frog_read_failed",   "frog_read_failed",   &[],              Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_offset",   "frog_read_offset",   &[],              Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_msg",      "frog_read_msg",      &[],              Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_is_int",    "frog_read_is_int",    &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_float",  "frog_read_is_float",  &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_bool",   "frog_read_is_bool",   &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_str",    "frog_read_is_str",    &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_none",   "frog_read_is_none",   &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_list",   "frog_read_is_list",   &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_dict",   "frog_read_is_dict",   &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_range",  "frog_read_is_range",  &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_is_struct", "frog_read_is_struct", &[I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_expect",    "frog_read_expect",    &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_int",      "frog_read_int",      &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_float",    "frog_read_float",    &[I64],           Some(types::F64));
    declare_rt(module, &mut func_ids, "frog_read_bool",     "frog_read_bool",     &[I64],           Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_byte",     "frog_read_byte",     &[I64],           Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_str",      "frog_read_str",      &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_field",    "frog_read_field",    &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_arg",      "frog_read_arg",      &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_is_call",  "frog_read_is_call",  &[I64, I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_read_list_len", "frog_read_list_len", &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_list_at",  "frog_read_list_at",  &[I64, I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_dict_len", "frog_read_dict_len", &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_dict_key_at", "frog_read_dict_key_at", &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_dict_val_at", "frog_read_dict_val_at", &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_range_lo", "frog_read_range_lo", &[I64],           Some(I64));
    declare_rt(module, &mut func_ids, "frog_read_range_hi", "frog_read_range_hi", &[I64],           Some(I64));
    // `json` (plans/DATA.md stage 8) — `__json_write`'s two Tier-2 write
    // leaves, then `__json_read`'s accessors, which mirror `read`'s
    // above one for one. `__repr_int`/`__repr_bool` cover the other
    // scalars: their output is already JSON-legal.
    declare_rt(module, &mut func_ids, "frog_json_escape",     "__json_str",          &[I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_float_repr", "__json_float",        &[types::F64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_open",       "frog_json_open",      &[I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_close",      "frog_json_close",     &[],         None);
    declare_rt(module, &mut func_ids, "frog_json_failed",     "frog_json_failed",    &[],         Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_offset",     "frog_json_offset",    &[],         Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_msg",        "frog_json_msg",       &[],         Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_is_int",     "frog_json_is_int",    &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_is_float",   "frog_json_is_float",  &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_is_bool",    "frog_json_is_bool",   &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_is_str",     "frog_json_is_str",    &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_is_null",    "frog_json_is_null",   &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_is_array",   "frog_json_is_array",  &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_is_object",  "frog_json_is_object", &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_is_number",  "frog_json_is_number", &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_has",        "frog_json_has",       &[I64, I64], Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_expect",     "frog_json_expect",    &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_int",        "frog_json_int",       &[I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_float",      "frog_json_float",     &[I64],      Some(types::F64));
    declare_rt(module, &mut func_ids, "frog_json_bool",       "frog_json_bool",      &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_byte",       "frog_json_byte",      &[I64],      Some(types::I8));
    declare_rt(module, &mut func_ids, "frog_json_str",        "frog_json_str",       &[I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_get",        "frog_json_get",       &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_at",         "frog_json_at",        &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_len",        "frog_json_len",       &[I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_obj_len",    "frog_json_obj_len",   &[I64],      Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_key_at",     "frog_json_key_at",    &[I64, I64], Some(I64));
    declare_rt(module, &mut func_ids, "frog_json_val_at",     "frog_json_val_at",    &[I64, I64], Some(I64));

    // Every host function shares this one import signature — see
    // `Ctx`'s `host_fns` field and `compile_call`'s host-call arm.
    for host in hosts {
        if func_ids.contains_key(host.name) {
            return Err(format!(
                "host function '{}' collides with a runtime primitive of the same name",
                host.name
            ));
        }
        declare_rt(module, &mut func_ids, host.symbol, host.name, &[I64, I64, I64], None);
        host_fns.insert(host.name.to_string());
    }

    Ok((func_ids, host_fns))
}

/// The AOT-backed `Codegen` — emits a relocatable object linked against the
/// runtime staticlib, rather than running code in-process (`plans/AOT.md`).
pub type ObjectCodegen = Codegen<ObjectModule>;

impl Codegen<ObjectModule> {
    /// Build an AOT `Codegen`. Same runtime import declarations as the JIT
    /// (`declare_runtime_imports` — the linker resolves the `frog_*` symbols
    /// against `libfroglang_core.a`), but the ISA is position-independent
    /// (`is_pic`) because the object is linked into a PIE.
    pub fn new_object(hosts: &[crate::host::HostFn]) -> Result<Self, String> {
        let mut flag_builder = settings::builder();
        flag_builder.set("is_pic", "true").expect("is_pic setting");
        // A struct/union return (plus `mut` copy-out values) flattens into
        // one return value per leaf (`make_sig`), which can exceed the
        // target's return registers: aarch64 has 8, x86_64 SysV only 2.
        // Let Cranelift spill the excess through an implicit return-area
        // pointer. Its layout is not the platform C ABI, which is fine: only
        // froglang-to-froglang calls return more than one value, both sides
        // built by this same ISA; host shims and entry points return at most
        // one value and are unaffected.
        flag_builder.set("enable_multi_ret_implicit_sret", "true").expect("enable_multi_ret_implicit_sret setting");
        // Unlike the JIT (`new_with_hosts`, kept at `none` because its compile
        // time is on every run's critical path), AOT pays compilation once at
        // build time, so the GVN/LICM the optimizer buys is free at run time —
        // `plans/AOT.md`, G3.
        flag_builder.set("opt_level", "speed").expect("opt_level setting");
        let flags = settings::Flags::new(flag_builder);
        let isa = cranelift_native::builder()
            .expect("host machine not supported by Cranelift")
            .finish(flags)
            .expect("ISA builder failed");
        let builder = ObjectBuilder::new(isa, "frog_program", cranelift_module::default_libcall_names())
            .map_err(|e| format!("ObjectBuilder failed: {}", e))?;
        let mut module = ObjectModule::new(builder);
        let (mut func_ids, host_fns) = declare_runtime_imports(&mut module, hosts)?;
        // AOT-only: the run harness the emitted `main` calls — sets up the heap
        // and `FrogCtx`, runs `__frog_main` for side effects, discards the
        // result (`plans/AOT.md`, G5). `(entry_addr, out_ptr) -> exit_code`.
        declare_rt(&mut module, &mut func_ids, "frog_rt_main", "frog_rt_main", &[types::I64, types::I64], Some(types::I32));
        Ok(Codegen {
            module,
            str_literals: StrLiterals::default(),
            func_ids,
            builder_ctx: FunctionBuilderContext::new(),
            host_fns,
            source_map: Vec::new(),
        })
    }

    /// Compile one whole program and emit a relocatable object as bytes.
    ///
    /// G8 skeleton: also emits a C `main` that calls the entry with a
    /// stack out-buffer and returns the program's integer result as the
    /// process exit code — the observable signal for a program with no
    /// side effects. G5 will replace this with a runtime `frog_rt_main`
    /// that initializes the heap and runs the program for its side effects,
    /// discarding the final value (`plans/AOT.md`, decision (a)).
    pub fn build_object(
        mut self,
        typed: Spanned<TypedExpr>,
        structs: &StructDefs,
        unions: &UnionDefs,
    ) -> Vec<u8> {
        let (main_id, bindings, _names) = self.emit_entry(
            typed, 0, &HashMap::new(), &HashMap::new(), structs, unions,
        );
        let out_slots: usize = bindings.iter()
            .map(|(_, ty)| struct_fields(ty, structs).len())
            .sum::<usize>()
            .max(1);
        self.emit_c_main(main_id, out_slots);
        let product = self.module.finish();
        product.emit().expect("object emit failed")
    }

    /// Emit `int main(void)` (exported): hand `__frog_main`'s address and a stack out-buffer of `out_slots` i64s to
    /// the runtime harness `frog_rt_main`, which sets up the heap and
    /// `FrogCtx`, runs the program for side effects, and returns the process
    /// exit code (`plans/AOT.md`, G5). The entry stays `Linkage::Local` — its
    /// address is taken with `func_addr`, an intra-object reference.
    fn emit_c_main(&mut self, entry_func: FuncId, out_slots: usize) {
        let target_config = self.module.target_config();
        let mut sig = self.module.make_signature();
        sig.returns.push(AbiParam::new(types::I32));
        let main_id = self.module
            .declare_function("main", Linkage::Export, &sig)
            .expect("declare main failed");
        let rt_main_id = self.func_ids["frog_rt_main"];

        let mut ctx = self.module.make_context();
        ctx.func.signature = sig;
        {
            let mut bcx = FunctionBuilder::new(&mut ctx.func, &mut self.builder_ctx);
            let blk = bcx.create_block();
            bcx.switch_to_block(blk);
            bcx.seal_block(blk);

            let ss = bcx.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot, (out_slots * 8) as u32, 3,
            ));
            let out_addr = bcx.ins().stack_addr(types::I64, ss, 0);

            // `frog_rt_main(entry_addr, out_ptr) -> exit_code`.
            let entry_ref = self.module.declare_func_in_func(entry_func, bcx.func);
            let entry_addr = bcx.ins().func_addr(types::I64, entry_ref);
            let callee = self.module.declare_func_in_func(rt_main_id, bcx.func);
            let call = bcx.ins().call(callee, &[entry_addr, out_addr]);
            let code = bcx.inst_results(call)[0];
            bcx.ins().return_(&[code]);

            bcx.seal_all_blocks();
            bcx.finalize(target_config);
        }
        self.module.define_function(main_id, &mut ctx).expect("define main failed");
        self.module.clear_context(&mut ctx);
    }
}

impl<M: Module> Codegen<M> {
    /// A struct-typed param or return value expands to one `AbiParam` per
    /// flattened leaf field (`struct_fields`), in declared-field order —
    /// Cranelift signatures natively support multiple params/returns, so
    /// this is a direct extension of the pre-struct one-param-per-value
    /// signature shape (every non-struct type still contributes exactly one).
    fn make_sig(&self, params: &[(String, Type, bool)], return_type: &Type, structs: &StructDefs) -> cranelift_codegen::ir::Signature {
        let mut sig = self.module.make_signature();
        for (_, ty, _) in params {
            for (_, lty) in struct_fields(ty, structs) {
                sig.params.push(AbiParam::new(cl_type(&lty)));
            }
        }
        if *return_type != Type::None {
            for (_, lty) in struct_fields(return_type, structs) {
                sig.returns.push(AbiParam::new(cl_type(&lty)));
            }
        }
        // Each `mut` parameter's final value is appended as extra return
        // values, one per flattened leaf, in parameter order — the
        // copy-in/copy-out half of a `mut` parameter (`MUTABILITY.md`).
        // `compile_call` splits these off the call's results after the
        // ordinary return, matching this order exactly.
        for (_, ty, mutable) in params {
            if *mutable {
                for (_, lty) in struct_fields(ty, structs) {
                    sig.returns.push(AbiParam::new(cl_type(&lty)));
                }
            }
        }
        sig
    }

    fn build_func_body(
        name: &str,
        builder_ctx: &mut FunctionBuilderContext,
        cl_ctx: &mut Context,
        module: &mut dyn Module,
        func_ids: &HashMap<String, FuncId>,
        params: &[(String, Type, bool)],
        return_type: &Type,
        body: &Spanned<TypedExpr>,
        str_literals: &mut StrLiterals,
        structs: &StructDefs,
        unions: &UnionDefs,
        host_fns: &std::collections::HashSet<String>,
    ) {
        let target_config = module.target_config();
        let mut bcx = FunctionBuilder::new(&mut cl_ctx.func, builder_ctx);
        let entry = bcx.create_block();
        bcx.append_block_params_for_function_params(entry);
        bcx.switch_to_block(entry);
        bcx.seal_block(entry);

        let mut vars: Vars = Vars::new();
        let entry_params: Vec<Value> = bcx.block_params(entry).to_vec();
        // A struct-typed param consumes as many consecutive entry params as
        // it has flattened leaf fields — `make_sig` laid these out in the
        // exact same per-param `struct_fields` order.
        let mut cursor = 0usize;
        let mut mut_params: Vec<(String, Type)> = Vec::new();
        let mut mut_vars: Vec<Variable> = Vec::new();
        for (name, ty, mutable) in params {
            for (path, lty) in struct_fields(ty, structs) {
                let key = var_key(name, &path);
                declare_and_def_var(&mut bcx, &mut vars, &key, &lty, entry_params[cursor]);
                if *mutable { mut_vars.push(vars[&key]); }
                cursor += 1;
            }
            if *mutable {
                mut_params.push((name.clone(), ty.clone()));
            }
        }

        // A `mut` param's own copy-out (`mut_param_copyout`, consulted at
        // every `return_`) is the only thing this body's `Ownership` marks
        // must stay sound against — see `liveness::analyze_body`. Computed
        // unconditionally now: `Ctx::liveness` is a real codegen input (the
        // clone-on-`Copy` rule at the `Var` arm), not just a debug dump.
        let exit_live: liveness::NameSet = mut_params.iter().map(|(n, _)| n.clone()).collect();
        let body_liveness = liveness::analyze_body(body, &exit_live);
        if std::env::var_os("FROG_DUMP_LIVENESS").is_some() {
            liveness::dump_body(name, body, &body_liveness);
        }

        let mut ctx = Ctx {
            func_ids, module, str_literals, structs, unions,
            printing_unions: Vec::new(), comparing_unions: Vec::new(), mut_params, mut_vars,
            pinned: views::pinned(std::slice::from_ref(body), &body_liveness), liveness: body_liveness,
            host_fns,
            discard_next: false,
            frames: Vec::new(),
            temp_of: HashMap::new(),
            depth: 0,
            owned_vars: VarSet::default(),
            known: Vec::new(),
            arena_marks: Vec::new(),
            cur_span: Span::new((0, 0), (0, 0)),
        };
        // The function owns every parameter that is not borrowed, and its
        // `mut` parameters too. Those are dropped at its end, or handed back
        // as copy-out. A borrowed parameter is the caller's, so it is never
        // registered.
        push_frame(&mut ctx, true);
        for (i, (name, ty, is_mut)) in params.iter().enumerate() {
            if !*is_mut && crate::frontend::conventions::is_borrowed_param(body.item.id, i) {
                continue;
            }
            for (path, lty) in struct_fields(ty, structs) {
                if is_heap_ty(&lty) {
                    let var = vars[&var_key(name, &path)];
                    ctx.owned_vars.insert(var);
                    register_binding(&mut ctx, var);
                }
            }
        }
        // The body's declarations shadow the parameters; they never replace them.
        vars.open();
        let results = compile_expr_multi(body, &mut bcx, &mut vars, &mut ctx);
        // The result and each `mut` parameter's final value leave the
        // function. Then the parameters and bindings are dropped. The
        // copy-out is read here, before those slots clear.
        let results = keep_vals(&mut bcx, &mut ctx, &body.item.ty, results);
        let copyout = mut_param_copyout(&mut bcx, &mut ctx);
        pop_frame(&mut bcx, &mut ctx);

        if *return_type != Type::None {
            // If the body's own type is `Never`, it already returned
            // unconditionally (see `TypedExprKind::Return`'s codegen), and
            // `results` is the empty `Vec` that arm produces — we're now
            // positioned in the dead block it switched to. Cranelift still
            // verifies that block's own terminator against the function
            // signature even though nothing ever reaches it at runtime, so
            // it needs a value list of the right shape; the values
            // themselves are never observed. Same reasoning for the
            // appended `mut`-param placeholders below.
            let mut results = if body.item.ty == Type::Never {
                struct_fields(return_type, structs).iter()
                    .map(|(_, t)| placeholder_value(&mut bcx, cl_type(t)))
                    .collect()
            } else {
                results
            };
            if body.item.ty == Type::Never {
                for (_, ty) in &ctx.mut_params {
                    for (_, lty) in struct_fields(ty, structs) {
                        results.push(placeholder_value(&mut bcx, cl_type(&lty)));
                    }
                }
            } else {
                results.extend(copyout);
            }
            bcx.ins().return_(&results);
        } else if !ctx.mut_params.is_empty() {
            bcx.ins().return_(&copyout);
        } else {
            bcx.ins().return_(&[]);
        }

        bcx.seal_all_blocks();
        bcx.finalize(target_config);
    }

    /// Build the `__frog_main[_N]` body. The function takes one `i64` pointer
    /// parameter (`out_ptr`, unused if there are no top-level bindings) and
    /// writes each top-level `let`/`func`-free `Assign`'s value into
    /// `out_ptr`, back-to-back in source order — this is how the caller
    /// (`FrogState::eval`) learns the values of *every* binding made in this
    /// entry, not just the last one. A binding's width in `i64` slots is
    /// `struct_fields(ty, structs).len()` — 1 for every non-struct type, so
    /// nothing changes there; a struct-typed binding writes all of its
    /// flattened leaf values, not just a single slot. Returns the ordered
    /// `(name, type)` list so the caller can recompute each binding's slot
    /// range the same way and decode `out_ptr`'s contents.
    ///
    /// **Struct scope note**: only *named top-level bindings* (this
    /// function's `pre_env`/`out_ptr` protocol) and struct-typed
    /// params/returns/locals/list-elements round-trip correctly. The
    /// entry's own bare *final result* (`__frog_main`'s single-`i64` return
    /// value, decoded by `FrogValue::from_bits`) still only reports a
    /// struct's first flattened leaf — that's a separate, narrower gap
    /// (the JIT ABI's single scalar return, not the persistence layer) left
    /// as future work. Ending an entry with `some_struct` bare will show a
    /// truncated result in the REPL; `let x = some_struct` (then referring
    /// to `x`) is unaffected and round-trips fully.
    fn build_main_body(
        builder_ctx: &mut FunctionBuilderContext,
        cl_ctx: &mut Context,
        module: &mut dyn Module,
        func_ids: &HashMap<String, FuncId>,
        stmts: &[Spanned<TypedExpr>],
        str_literals: &mut StrLiterals,
        pre_env: &HashMap<String, Vec<i64>>,
        env_types: &HashMap<String, Type>,
        structs: &StructDefs,
        unions: &UnionDefs,
        host_fns: &std::collections::HashSet<String>,
    ) -> Vec<(String, Type)> {
        let target_config = module.target_config();
        let mut bcx = FunctionBuilder::new(&mut cl_ctx.func, builder_ctx);
        let entry = bcx.create_block();
        bcx.append_block_params_for_function_params(entry);
        bcx.switch_to_block(entry);
        bcx.seal_block(entry);
        let out_ptr = bcx.block_params(entry)[0];

        let mut vars: Vars = Vars::new();

        // Pre-seed vars from prior REPL entries as iconst values — one per
        // flattened leaf field, matching how `FrogState::eval` decoded them.
        for (name, bits) in pre_env {
            let ty = env_types.get(name).unwrap_or(&Type::Int);
            let leafs = struct_fields(ty, structs);
            for ((path, lty), &leaf_bits) in leafs.iter().zip(bits.iter()) {
                let val = match lty {
                    Type::Float => bcx.ins().f64const(f64::from_bits(leaf_bits as u64)),
                    Type::Bool | Type::Byte => bcx.ins().iconst(types::I8, leaf_bits),
                    _           => bcx.ins().iconst(types::I64, leaf_bits),
                };
                let key = var_key(name, path);
                declare_and_def_var(&mut bcx, &mut vars, &key, lty, val);
            }
        }
        let mut last_val = bcx.ins().iconst(types::I64, 0);
        let mut last_ty = &Type::Int;

        // Every prior entry's binding (`env_types`, since `FrogState::eval`
        // keeps all of `env` after every entry regardless of whether this
        // one touches it — see `liveness::analyze_entry`'s doc comment) plus
        // this entry's own top-level bindings: both end up in
        // `env`/`bindings` by the time this entry finishes, so both must be
        // treated as live through to the end. Over-including a name that
        // turns out `Never`-typed (skipped from the real `bindings` list
        // below) only costs precision, never soundness. Computed
        // unconditionally now — see `build_func_body`'s matching comment.
        let mut exit_live: liveness::NameSet = env_types.keys().cloned().collect();
        for s in stmts {
            if let TypedExprKind::Assign { name, value, .. } = &s.item.kind {
                if !matches!(value.item.kind, TypedExprKind::Function { .. }) {
                    exit_live.insert(name.clone());
                }
            }
        }
        let entry_liveness = liveness::analyze_entry(stmts, &exit_live);
        if std::env::var_os("FROG_DUMP_LIVENESS").is_some() {
            liveness::dump_entry("<entry>", stmts, &entry_liveness);
        }

        let mut ctx = Ctx {
            func_ids, module, str_literals, structs, unions,
            printing_unions: Vec::new(), comparing_unions: Vec::new(), mut_params: Vec::new(), mut_vars: Vec::new(),
            pinned: views::pinned(stmts, &entry_liveness), liveness: entry_liveness,
            host_fns,
            discard_next: false,
            frames: Vec::new(),
            temp_of: HashMap::new(),
            depth: 0,
            owned_vars: VarSet::default(),
            known: Vec::new(),
            arena_marks: Vec::new(),
            cur_span: Span::new((0, 0), (0, 0)),
        };

        let mut bindings: Vec<(String, Type)> = Vec::new();
        let is_func_decl = |s: &Spanned<TypedExpr>| matches!(&s.item.kind,
            TypedExprKind::Assign { value, .. } if matches!(value.item.kind, TypedExprKind::Function { .. }));
        // Only the last statement's value is the entry's result. Every other
        // statement's value is discarded (`Ctx::discard_next`).
        let result_idx = stmts.iter().rposition(|s| !is_func_decl(s));

        for (stmt_idx, stmt) in stmts.iter().enumerate() {
            if is_func_decl(stmt) {
                continue;
            }
            let is_result = Some(stmt_idx) == result_idx;
            // Ownership: each statement's temporaries end with it. Top-level
            // bindings register nothing, since the environment keeps them.
            push_frame(&mut ctx, false);
            ctx.discard_next = !is_result;
            let vals = compile_expr_multi(stmt, &mut bcx, &mut vars, &mut ctx);
            if vals.is_empty() {
                // `stmt` is `Never`-typed (e.g. a bare top-level `panic(...)`,
                // or `let x = panic(...)`): control never reaches here, and
                // later statements compile into the dead block the trap
                // switched to.
                if let TypedExprKind::Assign { name, value, decl } = &stmt.item.kind {
                    // Later (dead) statements may still reference `name`, so
                    // its leaf `vars` get placeholder zeros, or codegen would
                    // fail on an unbound variable. Not pushed to `bindings`:
                    // it has no real value, and nothing ever executes far
                    // enough to read or write its `out_ptr` slot.
                    for (path, lty) in struct_fields(&value.item.ty, structs) {
                        let key = var_key(name, &path);
                        let var = if *decl {
                            declare_fresh_var(&mut bcx, &mut vars, &key, &lty)
                        } else {
                            get_or_declare_var(&mut bcx, &mut vars, &key, &lty)
                        };
                        let zero = placeholder_value(&mut bcx, cl_type(&lty));
                        bcx.def_var(var, zero);
                    }
                }
                pop_frame(&mut bcx, &mut ctx);
                continue;
            }
            if let TypedExprKind::Assign { name, value, .. } = &stmt.item.kind {
                // Use `value.item.ty`, not `stmt.item.ty` (the Assign
                // expression's own — possibly annotation-widened — type):
                // `vals` was produced by flattening `value`, so its length
                // is exactly `struct_fields(value.item.ty).len()`, and the
                // `out_ptr` slots `FrogState::eval` (`state.rs`) reads back
                // are laid out from the same type.
                let leafs = struct_fields(&value.item.ty, structs);
                assert_eq!(vals.len(), leafs.len(), "compile_expr_multi produced {} values for {} leaf fields", vals.len(), leafs.len());
                // A name bound twice in one entry (`let x = 1` then `let x = "s"`)
                // is one binding, as the later declaration left it.
                bindings.retain(|(n, _)| n != name);
                bindings.push((name.clone(), value.item.ty.clone()));
                last_ty = &value.item.ty;
            } else {
                last_ty = &stmt.item.ty;
            }
            if is_result {
                // __frog_main[_N] returns only the result's first leaf (see
                // this function's doc comment), which leaves the entry: the
                // caller releases it after reading it, so it must be owned.
                let leaf0_ty = struct_fields(last_ty, structs).into_iter().next().map(|(_, t)| t).unwrap_or(Type::Int);
                last_val = keep_vals(&mut bcx, &mut ctx, &leaf0_ty, vec![vals[0]])[0];
            }
            pop_frame(&mut bcx, &mut ctx);
        }

        // The environment keeps each top-level binding's value as it stands at the
        // end of the entry: a later rebinding replaces an earlier one, so the value
        // written at its `let` can be stale.
        let mut out_cursor: usize = 0;
        for (name, ty) in &bindings {
            for (path, lty) in struct_fields(ty, structs) {
                let key = var_key(name, &path);
                let v = bcx.use_var(vars[&key]);
                let repr = to_i64_repr(&mut bcx, &lty, v);
                bcx.ins().store(MachMemFlags::new(), repr, out_ptr, (out_cursor * 8) as i32);
                out_cursor += 1;
            }
        }
        let leaf0_ty = struct_fields(last_ty, structs).into_iter().next().map(|(_, t)| t).unwrap_or(Type::Int);
        let last_val = to_i64_repr(&mut bcx, &leaf0_ty, last_val);

        bcx.ins().return_(&[last_val]);
        bcx.seal_all_blocks();
        bcx.finalize(target_config);

        bindings
    }

    /// Two-pass compilation of a top-level typed block.
    /// Returns the `FuncId` of `__frog_main` and the ordered list of
    /// top-level bindings it writes to its `out_ptr` parameter.
    /// Compile a single top-level program or REPL entry into a uniquely-named
    /// `__frog_main_N` function, pre-seeding the variable environment from
    /// prior entries (empty for a one-shot compile, e.g. `compile_and_run`).
    ///
    /// Backend-agnostic: it declares and *defines* every function into
    /// `self.module` (a `JITModule` or an `ObjectModule`) but does not
    /// finalize. Returns `__frog_main`'s `FuncId`, the ordered top-level
    /// bindings it writes to `out_ptr`, and each function's debug name, which
    /// the JIT files once addresses are known (`dump_jit_symbols`).
    #[allow(clippy::type_complexity)]
    pub fn emit_entry(
        &mut self,
        typed: Spanned<TypedExpr>,
        entry_id: usize,
        pre_env: &HashMap<String, Vec<i64>>,
        env_types: &HashMap<String, Type>,
        structs: &StructDefs,
        unions: &UnionDefs,
    ) -> (FuncId, Vec<(String, Type)>, Vec<(FuncId, String)>) {
        let stmts: Vec<Spanned<TypedExpr>> = match typed.item.kind {
            TypedExprKind::Block(s) => s,
            _ => vec![typed],
        };

        // ── Pass 1: Declare all top-level functions ───────────────────────────
        // Each entry's functions get a symbol unique to this entry (mangled
        // with `entry_id`), so redefining `func f` in a later REPL entry
        // never collides with `f`'s previous JIT symbol. `func_ids` stays
        // keyed by the plain source name and is simply overwritten, so any
        // subsequent call (in this or a later entry) resolves to the newest
        // definition — the old machine code stays resident but unreachable.
        for stmt in &stmts {
            if let TypedExprKind::Assign { name, value, .. } = &stmt.item.kind {
                if let TypedExprKind::Function { params, return_type, .. } = &value.item.kind {
                    let sig = self.make_sig(params, return_type, structs);
                    let mangled = format!("{}__frogfn{}", name, entry_id);
                    let func_id = self.module
                        .declare_function(&mangled, Linkage::Local, &sig)
                        .unwrap_or_else(|e| panic!("declare_function '{}' failed: {}", mangled, e));
                    self.func_ids.insert(name.clone(), func_id);
                    self.source_map.push(FnSourceInfo { name: name.clone(), span: stmt.span, entry_id });
                }
            }
        }

        // Names for the same functions, kept only when `FROG_JIT_SYMBOLS`
        // asks for a symbol dump — see `dump_jit_symbols`.
        let mut pending_names: Vec<(FuncId, String)> = Vec::new();

        // ── Pass 2: Define all function bodies ───────────────────────────────
        let func_defs: Vec<(String, FuncId, Vec<(String, Type, bool)>, Type, Box<Spanned<TypedExpr>>)> =
            stmts.iter().filter_map(|stmt| {
                if let TypedExprKind::Assign { name, value, .. } = &stmt.item.kind {
                    if let TypedExprKind::Function { params, return_type, body } = &value.item.kind {
                        return Some((
                            name.clone(),
                            self.func_ids[name],
                            params.clone(),
                            return_type.clone(),
                            body.clone(),
                        ));
                    }
                }
                None
            }).collect();

        for (dbgname, func_id, params, return_type, body) in &func_defs {
            let sig = self.make_sig(params, return_type, structs);
            let mut ctx = self.module.make_context();
            ctx.func.signature = sig;

            // `module` and `func_ids` are disjoint fields, so borrowing them
            // separately here (rather than cloning `func_ids` — O(n) per
            // function, O(n^2) per entry) is fine: `func_ids` is read-only
            // for the whole of Pass 2, only ever written during Pass 1 above.
            Self::build_func_body(
                dbgname,
                &mut self.builder_ctx,
                &mut ctx,
                &mut self.module,
                &self.func_ids,
                params,
                return_type,
                body,
                &mut self.str_literals,
                structs,
                unions,
                &self.host_fns,
            );

            dump_clif(&dbgname, &ctx);
            self.module
                .define_function(*func_id, &mut ctx)
                .unwrap_or_else(|e| panic!("define_function failed: {}", e));
            pending_names.push((*func_id, dbgname.clone()));
            self.module.clear_context(&mut ctx);
        }

        // ── Pass 3: Build __frog_main_N ───────────────────────────────────────
        let entry_name = format!("__frog_main_{}", entry_id);
        let mut main_sig = self.module.make_signature();
        main_sig.params.push(AbiParam::new(types::I64));  // out_ptr
        main_sig.returns.push(AbiParam::new(types::I64));
        let main_id = self.module
            .declare_function(&entry_name, Linkage::Local, &main_sig)
            .unwrap_or_else(|e| panic!("declare {} failed: {}", entry_name, e));

        let mut ctx = self.module.make_context();
        ctx.func.signature = main_sig;

        let bindings = Self::build_main_body(
            &mut self.builder_ctx,
            &mut ctx,
            &mut self.module,
            &self.func_ids,
            &stmts,
            &mut self.str_literals,
            pre_env,
            env_types,
            structs,
            unions,
            &self.host_fns,
        );

        dump_clif(&entry_name, &ctx);
        self.module
            .define_function(main_id, &mut ctx)
            .unwrap_or_else(|e| panic!("define {} failed: {}", entry_name, e));
        pending_names.push((main_id, entry_name.clone()));
        self.module.clear_context(&mut ctx);

        (main_id, bindings, pending_names)
    }
}

impl Codegen<JITModule> {
    /// The JIT driver over `emit_entry`: define every function, then finalize
    /// so they have addresses. Returns `__frog_main`'s `FuncId` and the ordered
    /// top-level bindings — the signature `FrogState::eval` and
    /// `compile_and_run` depend on.
    pub fn compile_entry(
        &mut self,
        typed: Spanned<TypedExpr>,
        entry_id: usize,
        pre_env: &HashMap<String, Vec<i64>>,
        env_types: &HashMap<String, Type>,
        structs: &StructDefs,
        unions: &UnionDefs,
    ) -> (FuncId, Vec<(String, Type)>) {
        let (main_id, bindings, pending_names) = self.emit_entry(
            typed, entry_id, pre_env, env_types, structs, unions,
        );

        self.module.finalize_definitions().expect("finalize_definitions failed");
        self.dump_jit_symbols(&pending_names);

        (main_id, bindings)
    }
}

/// `FROG_DUMP_CLIF` — print one function's finished Cranelift IR to stderr
/// just before it is compiled, and do nothing at all when that variable is
/// unset.
///
/// The sibling of `FROG_DUMP_LIVENESS` (which shows what codegen was told)
/// and `FROG_JIT_SYMBOLS` (which shows where the machine code landed): this
/// is the middle step, and the only view of what codegen actually emitted.
/// Cranelift's verifier reports a rejected function by panicking inside
/// itself, with a backtrace that names no froglang code at all, so without
/// this the emitting site has to be guessed. It is also how a claim like
/// "this match now costs one branch, not two" gets checked, since the
/// difference is invisible in a wall-clock measurement of a
/// perfectly-predicted branch.
fn dump_clif(name: &str, ctx: &cranelift_codegen::Context) {
    if std::env::var_os("FROG_DUMP_CLIF").is_none() { return; }
    eprintln!("=== {} ===\n{}", name, ctx.func.display());
}

impl Codegen<JITModule> {
    /// Append `start length name` for each just-finalized function to the
    /// file named by `FROG_JIT_SYMBOLS`, and do nothing at all when that
    /// variable is unset.
    ///
    /// A sampling profiler (macOS `sample`, `perf`) sees JIT-compiled code
    /// as bare addresses in an anonymous mapping, so a profile of a
    /// froglang program attributes essentially all of its time to `???`.
    /// This is the missing half: `benches/symbolize.py` joins these ranges
    /// against a profile's addresses to say which froglang function the
    /// time was actually in.
    fn dump_jit_symbols(&self, names: &[(FuncId, String)]) {
        let Some(path) = std::env::var_os("FROG_JIT_SYMBOLS") else { return };
        use std::io::Write;
        let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
            eprintln!("frog: could not open FROG_JIT_SYMBOLS file {:?}", path);
            return;
        };
        for (func_id, name) in names {
            let start = self.module.get_finalized_function(*func_id) as usize;
            // Cranelift does not hand back a finalized function's length, so
            // the next function's start is used as this one's end by the
            // symbolizer; a length of 0 here means "until the next symbol".
            let _ = writeln!(f, "{:#x} 0 {}", start, name);
        }
    }
}

/// Parse, type-check, compile, and run a froglang source string.
/// Returns the i64 result of the final expression.
pub fn compile_and_run(src: &str) -> i64 {
    use crate::frontend::parser::Parser;
    use crate::frontend::typeck::TypeChecker;

    let ast = Parser::parse(src).expect("parse error");
    let mut tc = TypeChecker::new();
    let mut typed = tc.check_and_lower(ast).expect("type error");
    let mut codegen = JitCodegen::new();
    // The same pipeline and conventions as `FrogState::eval_with_base`, so
    // codegen here is the codegen a real run gets.
    let mut borrowers = crate::frontend::conventions::builtin_borrowers();
    borrowers.extend(codegen.imported_callees());
    let conv = crate::frontend::pipeline::lower_checked(&mut tc, &mut typed, &Default::default(), &borrowers, &Default::default())
        .expect("type error");
    crate::frontend::conventions::publish(&conv);
    let result_ty = typed.item.ty.clone();
    let (main_id, bindings) = codegen.compile_entry(
        typed, 0, &HashMap::new(), &HashMap::new(), tc.struct_defs(), tc.union_defs(),
    );

    let ptr = codegen.module.get_finalized_function(main_id);
    let f: fn(i64) -> i64 = unsafe { std::mem::transmute(ptr) };
    // Each binding occupies `struct_fields(ty, structs).len()` i64 slots in
    // `out_ptr` (1 for every non-struct type) — see `build_main_body`'s doc
    // comment for the write side of this protocol.
    let total_slots: usize = bindings.iter()
        .map(|(_, ty)| struct_fields(ty, tc.struct_defs()).len())
        .sum();
    let mut out_buf: Vec<i64> = vec![0i64; total_slots];
    let live_before = heap::TASK_HEAP.with(|h| h.borrow().live_objects());
    let result = f(out_buf.as_mut_ptr() as i64);
    // The bindings are this call's to free, as in `FrogState`'s teardown.
    // The result is left live for the caller to read, so the leak check
    // allows exactly its objects.
    heap::TASK_HEAP.with(|h| {
        let mut heap = h.borrow_mut();
        let mut i = 0;
        for (_, ty) in &bindings {
            let leafs = struct_fields(ty, tc.struct_defs());
            for v in heap_leaves(&out_buf[i..i + leafs.len()], &leafs) {
                heap.drop_word(v);
            }
            i += leafs.len();
        }
        let result_leaf0 = struct_fields(&result_ty, tc.struct_defs());
        let result_objects: usize = heap_leaves(&[result], result_leaf0.get(..1).unwrap_or_default())
            .into_iter().map(|v| heap.tree_len(v)).sum();
        let leaked = heap.live_objects() - live_before - result_objects;
        if heap.leak_check_enabled() && leaked != 0 {
            panic!("leak: {leaked} heap object(s) still live after teardown");
        }
    });
    result
    // out_buf dropped here, after f() returns
}
