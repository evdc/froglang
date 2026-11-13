//! `Linear` enforcement — `TRAITS.md` Part 7, the prerequisite `DATA.md`
//! Stage 4 (`Sink`) needs. `Linear` itself is just a marker (`typeck::Trait::
//! Linear`, granted via `provides`, exactly like `Error`); this module is
//! the actual check: "a `Copy`-classified read of a `Linear` value is a type
//! error, not a silent clone", "a `Linear` binding must be consumed on
//! every branch of an `if`/`match` or none", and (`plans/NOGC.md` §3.6) it
//! must be consumed on every path that doesn't fail (`check_exits`).
//!
//! Deliberately isolated from `typeck.rs` and called as its own pass, from
//! `FrogState::eval_with_base`, right after `liveness::number_nodes` and
//! before codegen ever sees the tree — see `TRAITS.md` Part 7, "The check
//! itself": "Emitted at typeck, before codegen ever sees it." That placement
//! is also what keeps this module swappable later: the day `Trait::Linear`
//! becomes a prelude declaration (TRAITS.md Stage 5/6) instead of a built-in
//! enum variant, `check`'s signature and the two rules below don't change —
//! only where `TypeChecker::implements_linear` gets its answer from.
//!
//! No new analysis: both rules ride on `liveness::analyze_body`/
//! `analyze_entry`'s existing `Ownership::Copy`/`Move` classification, per
//! `TRAITS.md` Part 7's own "no new algorithm class" note. `walk` below is a
//! bottom-up fold — mirroring `liveness.rs`'s own `transfer`/`dump_walk_kind`
//! shape, one more entry in that file's five-way repetition of the same
//! `TypedExprKind` match — that both applies rule 1 at every `Var`
//! occurrence and returns the set of `Linear`-typed names it moved, so rule
//! 2 can just compare the two branches' returned sets at each `Conditional`
//! with no second traversal.
//!
//! One consequence of riding on `Ownership` for free: a `Linear` value read
//! outside the two exemptions below (`Ctx::mut_exempt`, `suppress`) is now
//! *only* ever `Move`-classified in a program this pass accepts — every
//! other `Copy`-classified occurrence is rejected before codegen runs. So
//! `codegen`'s clone-on-`Copy` rule (`compile_expr_multi`'s `Var` arm) can
//! never actually fire there, which is exactly `TRAITS.md` Part 7's "a
//! `Linear` value's GC representation can be a genuine identity handle" — it
//! falls out of this check, not a separate codegen change.
//!
//! **Top level (decided 2026-11-12)**: `FrogState` keeps every binding live
//! forever (NOGC.md Q6), so no read of a top-level name is ever a last use and
//! a `Linear` one could never be consumed. `check` therefore rejects a
//! top-level `let` of a `Linear` type where it is declared; inside a function
//! (the realistic `Sink`/`mut self` shape) both rules work. Blocks and loops
//! within an entry get the same scope-end check as function bodies.
//!
//! **Loops**: liveness gives a loop a back-edge, so a name declared outside
//! and read in the body is `Copy`-classified and rule 1 rejects it; `walk`'s
//! `ForLoop` arm backstops that for any outer name still moved in the body.
//!
//! **Open (design only)**: taking a granted-`Linear` value apart (a `match`
//! bind or last-use field read) is allowed from any module; Austral limits it
//! to the defining module. That needs a notion of a type's defining module
//! at check time and a per-module check at those two sites; types carry no
//! module today, so it is not built.

use std::collections::HashSet;
use std::hash::Hash;

use crate::frontend::conventions::Conventions;
use crate::frontend::liveness::{self, Liveness, NameSet, Ownership};
use crate::frontend::tokens::{Span, Spanned, Token};
use crate::frontend::typed_ast::{Arg, PlaceSeg, TypedExpr, TypedExprKind};
use crate::frontend::typeck::{is_match_subject, Type, TypeChecker, TypeError, ABORT_EDGE_NAME, MATCH_SUBJECT_PREFIX};

/// Read-only state threaded through every `walk` call.
struct Ctx<'a> {
    tc: &'a TypeChecker,
    /// Names exempt from rule 1 for the *whole* traversal — currently just
    /// the enclosing function's own `mut` parameter names (empty for the
    /// entry-level walk, which has no parameters). A `mut` parameter's
    /// final value is always copied out at every return
    /// (`liveness.rs`'s `analyze_body` doc comment), which makes
    /// `exit_live` include it unconditionally — so *every* read of it is
    /// `Copy`-classified by construction, not just an aliasing one. That is
    /// exactly the `mut self` pattern `TRAITS.md` Part 7 sanctions
    /// ("`mut` is already the language's spelling for an externally visible
    /// effect... what makes aliasing through it safe is `Linear`"), so it's
    /// exempted here rather than flagged — copy-in/copy-out is not a second
    /// live reference, it's the one binding threading through sequentially,
    /// and the existing `mut`-exclusivity check (`TypeChecker::lower_call`)
    /// already guarantees no other argument can alias it.
    mut_exempt: HashSet<String>,
}

/// Check every top-level `func`/lambda body, plus this entry's own main
/// body, for `Linear` violations. Mirrors the exact recursive shape
/// `codegen::Codegen::compile_entry`'s Pass 1 uses to find top-level
/// function bodies (only top-level `Assign { value: Function }` statements
/// — nested function literals aren't compiled as their own bodies today
/// either, so there's nothing more to recurse into), and
/// `build_main_body`'s own `exit_live` computation for the entry itself —
/// see the comment at that duplication below.
///
/// `prior_exit_live` is every name a previous entry bound (`FrogState::
/// env_types.keys()` at the call site) — the same set `build_main_body`
/// unions with this entry's own top-level bindings, since `FrogState::eval`
/// keeps every `env` binding after every entry regardless of whether
/// this entry's code touches it again. See this module's own doc comment
/// for what that means for a top-level `Linear` binding today.
pub fn check(
    stmts: &[Spanned<TypedExpr>],
    prior_exit_live: &NameSet,
    tc: &TypeChecker,
) -> Result<(), Spanned<TypeError>> {
    for stmt in stmts {
        if let TypedExprKind::Assign { name: fn_name, value, .. } = &stmt.item.kind {
            if let TypedExprKind::Function { params, body, .. } = &value.item.kind {
                let mut_exempt: HashSet<String> =
                    params.iter().filter(|(_, _, is_mut)| *is_mut).map(|(n, _, _)| n.clone()).collect();
                let body_liveness = liveness::analyze_body(body, &mut_exempt.iter().cloned().collect());
                let ctx = Ctx { tc, mut_exempt };
                walk(body, &body_liveness, &ctx, None)?;
                check_exits(fn_name, params, body, stmt.span, &body_liveness, tc)?;
            }
        }
    }

    // Same computation as `codegen::Codegen::build_main_body`'s `exit_live`
    // — kept in sync by hand since this pass runs before codegen exists to
    // ask. If that computation changes, this one needs to change with it.
    let mut exit_live = prior_exit_live.clone();
    for s in stmts {
        if let TypedExprKind::Assign { name, value, .. } = &s.item.kind {
            if !matches!(value.item.kind, TypedExprKind::Function { .. }) {
                exit_live.insert(name.clone());
            }
        }
    }
    let entry_liveness = liveness::analyze_entry(stmts, &exit_live);
    let ctx = Ctx { tc, mut_exempt: HashSet::new() };
    // A top-level binding lives in the `FrogState` heap until it is rebound or
    // the state is torn down (NOGC.md Q6), and the REPL can never know its
    // last use, so nothing could consume a Linear one: teardown would drop it
    // without its `abort`. Refuse it where it is declared, rather than on the
    // first read that happens to follow.
    for stmt in stmts {
        if let TypedExprKind::Assign { name, value, decl: true } = &stmt.item.kind {
            if !matches!(value.item.kind, TypedExprKind::Function { .. })
                && !is_match_subject(name)
                && tc.implements_linear(&value.item.ty)
            {
                return Err(Spanned::from(TypeError { msg: format!(
                    "'{}' is Linear, so it cannot be a top-level binding: top-level values live until the \
                     session ends and are never consumed. Declare it inside a function and consume it there",
                    name
                ) }, stmt.span));
            }
        }
    }
    let mut exits = Exits { tc, live: &entry_liveness, scope: Scope::new() };
    for stmt in stmts {
        walk(stmt, &entry_liveness, &ctx, None)?;
        if !matches!(&stmt.item.kind, TypedExprKind::Assign { value, .. } if matches!(value.item.kind, TypedExprKind::Function { .. })) {
            exits.go(stmt)?;
        }
    }
    Ok(())
}

pub(crate) fn alias_error(name: &str, span: Span) -> Spanned<TypeError> {
    Spanned::from(
        TypeError { msg: format!("'{}' is Linear; it can only be moved or passed `mut`, not aliased", name) },
        span,
    )
}

fn loop_move_error(name: &str, span: Span) -> Spanned<TypeError> {
    Spanned::from(
        TypeError {
            msg: format!(
                "'{}' is Linear and is declared outside this loop but consumed inside it — \
                 the next iteration would use it again; declare it inside the loop body",
                name
            ),
        },
        span,
    )
}

fn branch_join_error(name: &str, span: Span) -> Spanned<TypeError> {
    Spanned::from(
        TypeError {
            msg: format!(
                "'{}' is Linear and is consumed on only one branch of this if/match — \
                 it must be consumed on every branch or none",
                name
            ),
        },
        span,
    )
}

/// Union two moved-name sets. Never fails — kept as a plain function (not
/// `Result`-returning) so every call site composes without extra `?`
/// bookkeeping; `walk`'s own `Result` is only ever about a rule violation,
/// never about this.
fn union<T: Eq + Hash>(mut a: HashSet<T>, b: HashSet<T>) -> HashSet<T> {
    a.extend(b);
    a
}

fn fold(
    exprs: &[Spanned<TypedExpr>],
    liveness: &Liveness,
    ctx: &Ctx,
    suppress: Option<&str>,
) -> Result<HashSet<String>, Spanned<TypeError>> {
    let mut moved = HashSet::new();
    for e in exprs {
        moved = union(moved, walk(e, liveness, ctx, suppress)?);
    }
    Ok(moved)
}

/// Bottom-up fold over `e`: applies rule 1 (a `Copy`-classified read of a
/// `Linear` name is an error) at every `Var` occurrence it visits, and
/// returns the set of `Linear`-typed names `e` moved (had at least one
/// `Move`-classified read of, outside the two exemptions) — which is
/// exactly what a `Conditional` parent needs to check rule 2 without a
/// second walk. Child order doesn't matter here (unlike `liveness::
/// transfer`, this never computes a live-set), so children are visited in
/// whatever order is simplest to write.
///
/// `suppress`, when `Some(root)`, is `PlaceAssign`'s doing (see that arm):
/// a read of `root` found while walking *its own* `value`/index
/// subexpressions is exempted from rule 1, the same way `Ctx::mut_exempt`
/// exempts a `mut` parameter — see that field's doc comment. `o.x = o.x + 1`
/// reads `o` to compute the new value and immediately writes it back into
/// the same binding — read-modify-write on one name, not a second live
/// reference to it (`liveness.rs`'s own `PlaceAssign` arm makes the
/// identical judgment call: `root` is "never killed" rather than
/// read-then-rebound). Codegen still clones the whole value under the hood
/// to do this (`compile_place_assign` reads the full struct before
/// overwriting one leaf) — a pre-existing codegen characteristic this pass
/// doesn't change, just declines to flag here.
fn walk(
    e: &Spanned<TypedExpr>,
    liveness: &Liveness,
    ctx: &Ctx,
    suppress: Option<&str>,
) -> Result<HashSet<String>, Spanned<TypeError>> {
    match &e.item.kind {
        TypedExprKind::IntLit(_)
        | TypedExprKind::FloatLit(_)
        | TypedExprKind::BoolLit(_)
        | TypedExprKind::StrLit(_)
        | TypedExprKind::NoneLit => Ok(HashSet::new()),

        // A match subject's temporary is read once per arm (tag tests, field
        // extraction, narrowing); that is the match taking its subject apart,
        // not aliasing. The match's one consumption is the move into it.
        TypedExprKind::Var(name) => {
            if suppress == Some(name.as_str()) || ctx.mut_exempt.contains(name) || is_match_subject(name) {
                return Ok(HashSet::new());
            }
            if ctx.tc.implements_linear(&e.item.ty) {
                match liveness.ownership(e.item.id) {
                    Ownership::Copy => return Err(alias_error(name, e.span)),
                    Ownership::Move => {
                        let mut moved = HashSet::new();
                        moved.insert(name.clone());
                        return Ok(moved);
                    }
                }
            }
            Ok(HashSet::new())
        }

        // A tag test only inspects its target, whatever the target is.
        TypedExprKind::TypeTag { target, .. } | TypedExprKind::IsVariant { target, .. }
            if matches!(target.item.kind, TypedExprKind::Var(_)) => Ok(HashSet::new()),

        TypedExprKind::FieldAccess { .. } => match projection(e) {
            Some((root, path)) => project(e, root, &path, liveness, ctx, suppress),
            None => element_read(e, liveness, ctx, suppress),
        },

        TypedExprKind::Index { .. } => element_read(e, liveness, ctx, suppress),

        // `len(xs)`, `keys(d)` and `k in d` only inspect their container
        // (`keys` copies the keys, never the values), which may sit at the
        // end of a field/index path (`len(g.slots)`).
        TypedExprKind::Call { callable, args }
            if matches!(&callable.item.kind, TypedExprKind::Var(n) if n == "len" || n == "keys")
                && args.len() == 1 && args[0].value().is_some_and(|a| chain_root(a).is_some()) =>
        {
            inspect_chain(args[0].value().expect("checked just above"), liveness, ctx, suppress)
        }
        TypedExprKind::Binary { op: Token::In, left, right } if chain_root(right).is_some() =>
            Ok(union(inspect_chain(right, liveness, ctx, suppress)?, walk(left, liveness, ctx, suppress)?)),

        TypedExprKind::Unary { expr, .. }
        | TypedExprKind::Truthy(expr)
        | TypedExprKind::Coerce(expr)
        | TypedExprKind::Arena(expr)
        | TypedExprKind::Widen { value: expr, .. }
        | TypedExprKind::Narrow { value: expr, .. }
        | TypedExprKind::TypeTag { target: expr, .. }
        | TypedExprKind::IsVariant { target: expr, .. }
        | TypedExprKind::VariantField { target: expr, .. } => walk(expr, liveness, ctx, suppress),

        TypedExprKind::Binary { left, right, .. } =>
            Ok(union(walk(left, liveness, ctx, suppress)?, walk(right, liveness, ctx, suppress)?)),

        TypedExprKind::Slice { target, start, end } => {
            let mut moved = walk(target, liveness, ctx, suppress)?;
            if let Some(s) = start { moved = union(moved, walk(s, liveness, ctx, suppress)?); }
            if let Some(en) = end { moved = union(moved, walk(en, liveness, ctx, suppress)?); }
            Ok(moved)
        }

        TypedExprKind::Range { start, end } =>
            Ok(union(walk(start, liveness, ctx, suppress)?, walk(end, liveness, ctx, suppress)?)),

        TypedExprKind::List(elems) => fold(elems, liveness, ctx, suppress),

        TypedExprKind::Dict(pairs) => {
            let mut moved = HashSet::new();
            for (k, v) in pairs {
                moved = union(moved, walk(k, liveness, ctx, suppress)?);
                moved = union(moved, walk(v, liveness, ctx, suppress)?);
            }
            Ok(moved)
        }

        // A binding declared in a block is out of scope after it, so what the
        // block did to it cannot unbalance a branch join. Without this, a
        // Linear `let` inside one arm and consumed there reads as "consumed on
        // only one branch". Only reads *after* the declaration mean the inner
        // binding: a move of the name before it (or in its own initializer)
        // consumed the outer one, and still counts.
        TypedExprKind::Block(stmts) => {
            let mut moved = HashSet::new();
            let mut declared: HashSet<&str> = HashSet::new();
            for s in stmts {
                let mut m = walk(s, liveness, ctx, suppress)?;
                m.retain(|n| !declared.contains(n.as_str()));
                moved = union(moved, m);
                if let TypedExprKind::Assign { name, decl: true, .. } = &s.item.kind { declared.insert(name); }
            }
            Ok(moved)
        }

        TypedExprKind::StructInit { fields, .. } | TypedExprKind::VariantInit { fields, .. } => {
            let mut moved = HashSet::new();
            for (_, v) in fields { moved = union(moved, walk(v, liveness, ctx, suppress)?); }
            Ok(moved)
        }

        // A function-valued `Assign` is never compiled as an ordinary
        // binding (`func_ids`, not `vars` — see `liveness.rs`'s matching
        // arm), and its body gets its own, separate `check` call from the
        // top level above — so there's nothing to fold in here.
        TypedExprKind::Assign { value, .. } => {
            if matches!(value.item.kind, TypedExprKind::Function { .. }) { Ok(HashSet::new()) } else { walk(value, liveness, ctx, suppress) }
        }
        TypedExprKind::Function { .. } => Ok(HashSet::new()),

        TypedExprKind::PlaceAssign { place, value } => {
            let root = place.root.as_str();
            let mut moved = walk(value, liveness, ctx, Some(root))?;
            for seg in &place.path {
                if let PlaceSeg::Index { index, .. } = seg {
                    moved = union(moved, walk(index, liveness, ctx, Some(root))?);
                }
            }
            Ok(moved)
        }

        // `callable` names a `func_ids` entry, not a binding — never
        // visited, matching `liveness::transfer`'s `Call` arm.
        // A `mut` argument is a place, not a value: its root is written
        // back after the call rather than consumed, so only its `[index]`
        // subexpressions participate here — the same treatment
        // `PlaceAssign`'s own arm gives them.
        TypedExprKind::Call { args, .. } => {
            let mut moved = HashSet::new();
            for a in args.iter().flat_map(Arg::subexprs) {
                moved = union(moved, walk(a, liveness, ctx, suppress)?);
            }
            Ok(moved)
        }

        TypedExprKind::Return(value) => match value {
            Some(v) => walk(v, liveness, ctx, suppress),
            None => Ok(HashSet::new()),
        },

        // The loop variable shadows any outer binding of its name inside
        // `cond` and `body`, so moves of that name there are not the outer one's.
        TypedExprKind::ForLoop { var, iterable, cond, body, .. }
        | TypedExprKind::Comprehension { var, iterable, cond, body, .. } => {
            // A filter skips elements, and a skipped element is dropped.
            if let (Some(c), Some(elem)) = (cond, iterable.item.ty.as_list_elem()) {
                if ctx.tc.implements_linear(elem) {
                    return Err(Spanned::from(TypeError {
                        msg: format!(
                            "the elements of this loop are Linear ({}), and a filter drops the ones it skips — \
                             test inside the body and consume every element",
                            elem,
                        ),
                    }, c.span));
                }
            }
            // Iterating a `Dict` yields its keys, so it only inspects the
            // dict (its values are not handed to the loop).
            if iterable.item.ty.is_dict() && matches!(iterable.item.kind, TypedExprKind::Var(_)) {
                let mut inner = walk(body, liveness, ctx, suppress)?;
                if let Some(c) = cond { inner = union(inner, walk(c, liveness, ctx, suppress)?); }
                inner.remove(var);
                inspect(iterable, liveness, ctx, suppress)?;
                return Ok(inner);
            }
            let mut inner = walk(body, liveness, ctx, suppress)?;
            if let Some(c) = cond { inner = union(inner, walk(c, liveness, ctx, suppress)?); }
            inner.remove(var);
            // Whatever is left was declared outside the loop, so the next
            // iteration would use it again after this one consumed it.
            if let Some(name) = inner.iter().min() { return Err(loop_move_error(name, e.span)); }
            Ok(union(walk(iterable, liveness, ctx, suppress)?, inner))
        }

        // Rule 2. Both branches are walked in full regardless of which one
        // errors first below, so a real bug in one arm is never masked by
        // an asymmetric-consumption report about the other.
        TypedExprKind::Conditional { cond, true_branch, false_branch } => {
            let true_moved = walk(true_branch, liveness, ctx, suppress)?;
            let false_moved = match false_branch {
                Some(fb) => walk(fb, liveness, ctx, suppress)?,
                None => HashSet::new(),
            };
            // A branch that never falls through (`Never`: it ends in `return`,
            // as the error arm of `?` does) is not a path to the join, so what
            // it consumes cannot be unbalanced against the other branch. This
            // is what lets `?` abort a Linear value (see `insert_aborts`) while
            // the success path still has to consume it itself. Skipping it here
            // is sound because `Exits` checks every `return` on its own: a
            // diverging branch must have consumed everything by then. (One that
            // diverges by panicking is the resource table's, NOGC.md §3.8.)
            let t_diverges = true_branch.item.ty == Type::Never;
            let f_diverges = false_branch.as_ref().is_some_and(|fb| fb.item.ty == Type::Never);
            let (true_moved, false_moved) = match (t_diverges, f_diverges) {
                (true, false) => (false_moved.clone(), false_moved),
                (false, true) => (true_moved.clone(), true_moved),
                _ => (true_moved, false_moved),
            };
            if let Some(name) = true_moved.symmetric_difference(&false_moved).next() {
                return Err(branch_join_error(name, e.span));
            }
            let joined = union(true_moved, false_moved);
            Ok(union(joined, walk(cond, liveness, ctx, suppress)?))
        }
    }
}

/// `e` as a field path read out of a binding: `k.a.b` is `(k, [a, b])`.
fn projection(e: &Spanned<TypedExpr>) -> Option<(&Spanned<TypedExpr>, Vec<String>)> {
    match &e.item.kind {
        TypedExprKind::FieldAccess { target, field, .. } => {
            let (root, mut path) = projection(target)?;
            path.push(field.clone());
            Some((root, path))
        }
        TypedExprKind::Var(_) => Some((e, Vec::new())),
        _ => None,
    }
}

/// The binding at the bottom of a chain of field and index steps: `xs` in
/// `xs[i].a.b`, `o` in `o.items[0]`. `None` when the chain starts anywhere
/// else (a call, a literal).
fn chain_root(e: &Spanned<TypedExpr>) -> Option<&Spanned<TypedExpr>> {
    match &e.item.kind {
        TypedExprKind::FieldAccess { target, .. } | TypedExprKind::Index { target, .. } => chain_root(target),
        TypedExprKind::Var(_) => Some(e),
        _ => None,
    }
}

/// Walk the `[index]` subexpressions of a chain of field and index steps,
/// and whatever the chain starts from when that is not a binding.
fn chain_parts(e: &Spanned<TypedExpr>, liveness: &Liveness, ctx: &Ctx, suppress: Option<&str>) -> Result<HashSet<String>, Spanned<TypeError>> {
    match &e.item.kind {
        TypedExprKind::FieldAccess { target, .. } => chain_parts(target, liveness, ctx, suppress),
        TypedExprKind::Index { target, index } =>
            Ok(union(chain_parts(target, liveness, ctx, suppress)?, walk(index, liveness, ctx, suppress)?)),
        TypedExprKind::Var(_) => Ok(HashSet::new()),
        _ => walk(e, liveness, ctx, suppress),
    }
}

/// A read through a container: `e` is a chain of field and index steps with
/// at least one `[index]` (`xs[i]`, `xs[i].name`, `o.items[0].n`).
///
/// Indexing never moves anything out (a `List` or `Dict` stays whole), so a
/// read whose result is Linear would be a copy of something the container
/// still owns: rejected, with the ways to move an element out instead. A
/// read whose result is not Linear only inspects the container, which is fine
/// while the container stays live, and is not a way to consume it
/// (`inspect`).
fn element_read(e: &Spanned<TypedExpr>, liveness: &Liveness, ctx: &Ctx, suppress: Option<&str>) -> Result<HashSet<String>, Spanned<TypeError>> {
    // A pool's own templates read a whole slot value and project the field
    // afterwards (`g[id].f`); typeck already rejects a whole-element read of
    // a Linear pool (`reject_linear_pool_read`), so the slot read is exempt.
    if ctx.tc.implements_linear(&e.item.ty) && !through_pool_slot(e) {
        let root = chain_root(e).and_then(|r| match &r.item.kind {
            TypedExprKind::Var(n) => Some(n.as_str()),
            _ => None,
        });
        return Err(element_copy_error(root, &e.item.ty, e.span));
    }
    let moved = chain_parts(e, liveness, ctx, suppress)?;
    match chain_root(e) {
        Some(root) => { inspect(root, liveness, ctx, suppress)?; Ok(moved) }
        None => Ok(moved),
    }
}

/// Does the chain `e` index into a pool's slot list?
fn through_pool_slot(e: &Spanned<TypedExpr>) -> bool {
    match &e.item.kind {
        TypedExprKind::FieldAccess { target, .. } => through_pool_slot(target),
        TypedExprKind::Index { target, .. } =>
            matches!(&e.item.ty, Type::Named { name, .. } if name == crate::frontend::typeck::pool::SLOT_NAME)
                || through_pool_slot(target),
        _ => false,
    }
}

/// `e` (a chain rooted at a binding) is only inspected, whatever its type.
fn inspect_chain(e: &Spanned<TypedExpr>, liveness: &Liveness, ctx: &Ctx, suppress: Option<&str>) -> Result<HashSet<String>, Spanned<TypeError>> {
    let moved = chain_parts(e, liveness, ctx, suppress)?;
    inspect(chain_root(e).expect("caller checked"), liveness, ctx, suppress)?;
    Ok(moved)
}

/// Reading a whole Linear element (or a Linear part of one) out of a
/// container copies it. Worded like the pool's rejection (`alias_error`),
/// plus how to move it out instead.
pub(crate) fn element_copy_error(root: Option<&str>, ty: &Type, span: Span) -> Spanned<TypeError> {
    let (shown, xs) = match root {
        Some(r) => (format!("{r}[..]"), r.to_string()),
        None => ("this element".to_string(), "xs".to_string()),
    };
    Spanned::from(TypeError {
        msg: format!(
            "'{shown}' is Linear ({ty}); it can only be moved or passed `mut`, not aliased — \
             indexing copies the element and leaves it in the container. Move it out with \
             `pop(mut {xs})`, `remove(mut {xs}, i)`, `replace(mut {xs}[i], v)`, or a `for` loop that consumes the container",
        ),
    }, span)
}

/// A read of `root` (a `Var`) that only inspects it: `len(xs)`, `k in d`,
/// `xs[i].name`. Fine while `root` stays live. At its last use it would
/// consume `root` without handing its contents to anyone, which drops them,
/// so a Linear `root` is rejected there.
fn inspect(root: &Spanned<TypedExpr>, liveness: &Liveness, ctx: &Ctx, suppress: Option<&str>) -> Result<(), Spanned<TypeError>> {
    let TypedExprKind::Var(name) = &root.item.kind else { unreachable!("inspect takes a Var") };
    let exempt = suppress == Some(name.as_str()) || ctx.mut_exempt.contains(name) || is_match_subject(name);
    if exempt || !ctx.tc.implements_linear(&root.item.ty) { return Ok(()); }
    match liveness.ownership(root.item.id) {
        Ownership::Copy => Ok(()),
        Ownership::Move => Err(Spanned::from(TypeError {
            msg: format!(
                "this is the last use of '{}', which only reads from it, so its Linear contents would be dropped — \
                 consume them first (a `for` loop over it, `pop`, `remove`)",
                name,
            ),
        }, root.span)),
    }
}

/// Rule 1 for a field read `e` = `root.path` of a Linear `root`. While
/// `root` stays live (a `Copy`-classified read), reading a part that is not
/// Linear only inspects it; pulling a Linear part out would leave `root`
/// still holding it, which is aliasing. At `root`'s last use the read takes
/// `root` apart, which consumes it: allowed when nothing else Linear in it is
/// left behind. This is how a granted-Linear struct with no Linear fields is
/// consumed at all, like taking a union apart with `match`.
fn project(
    e: &Spanned<TypedExpr>,
    root: &Spanned<TypedExpr>,
    path: &[String],
    liveness: &Liveness,
    ctx: &Ctx,
    suppress: Option<&str>,
) -> Result<HashSet<String>, Spanned<TypeError>> {
    let TypedExprKind::Var(name) = &root.item.kind else { unreachable!() };
    let exempt = suppress == Some(name.as_str()) || ctx.mut_exempt.contains(name) || is_match_subject(name);
    if exempt || !ctx.tc.implements_linear(&root.item.ty) { return Ok(HashSet::new()); }
    match liveness.ownership(root.item.id) {
        Ownership::Copy if ctx.tc.implements_linear(&e.item.ty) => Err(alias_error(name, root.span)),
        Ownership::Copy => Ok(HashSet::new()),
        Ownership::Move => match ctx.tc.linear_left_behind(&root.item.ty, path) {
            Some(part) => Err(Spanned::from(TypeError {
                msg: format!(
                    "reading '{}.{}' at the last use of '{}' takes it apart, which drops '{}.{}', which is Linear — consume that first",
                    name, path.join("."), name, name, part,
                ),
            }, e.span)),
            None => Ok(HashSet::from([name.clone()])),
        },
    }
}

// ── Every path that doesn't fail consumes its Linear values (`plans/NOGC.md` §3.6) ──

/// Rule 3: "consumed on every *success* path" (§3.6). A `Linear` binding of
/// the function must be consumed before its scope ends: by the end of the
/// block that declares it, by the end of the body for a parameter, and
/// before every `return` for anything in scope there.
///
/// A plain `return` aborts nothing (§3.8: "linear values must be consumed
/// explicitly before it"). The `return` in `?`'s error arm sees the
/// `abort(x)` calls `insert_aborts` put before it, so a `?` that could not
/// abort a live value (shadowed, outside the enclosing `with Arena`, no single
/// `abort` impl) is rejected here instead of leaking it. A path that ends in
/// a panic is not checked: panics hand resources to the resource table
/// (§3.8), and a block that never falls through has no scope end to check.
///
/// Rule 2 is still needed alongside this. It reports the asymmetric branch at
/// the join, where the mistake is, instead of at the scope end.
///
/// `mut` parameters are exempt, as in rule 1: their value is copied out to
/// the caller at every return, so they are never left behind. So is the
/// argument of a type's own `abort`.
fn check_exits(
    fn_name: &str,
    params: &[(String, Type, bool)],
    body: &Spanned<TypedExpr>,
    fn_span: Span,
    live: &Liveness,
    tc: &TypeChecker,
) -> Result<(), Spanned<TypeError>> {
    let mut x = Exits { tc, live, scope: Scope::new() };
    for (name, ty, is_mut) in params {
        // A type's own `abort` is what consumes it, so its argument is not
        // owed a consumption: it is being destroyed, not left behind.
        let is_abort_self = tc.abort_symbol(ty).as_deref() == Some(fn_name);
        if !*is_mut && !is_abort_self { x.declare(name, ty, fn_span); }
    }
    x.go(body)?;
    if body.item.ty != Type::Never { x.scope_end(0)?; }
    Ok(())
}

/// Walks a function body forward. A binding's `info` is the span of its
/// declaration and its type when the type is `Linear`, and `None` otherwise.
struct Exits<'a> {
    tc: &'a TypeChecker,
    live: &'a Liveness,
    scope: Scope<Option<(Span, Type)>>,
}

impl Exits<'_> {
    fn declare(&mut self, name: &str, ty: &Type, span: Span) {
        let linear = self.tc.implements_linear(ty).then(|| (span, ty.clone()));
        self.scope.declare(name, linear);
    }

    /// The first `Linear` binding from `mark` up that is still owned.
    fn unconsumed(&self, mark: usize) -> Option<(usize, Span)> {
        let s = &self.scope;
        (mark..s.entries.len()).find_map(|i| s.entries[i].info.as_ref().filter(|_| !s.is_moved(i)).map(|(sp, _)| (i, *sp)))
    }

    /// The bindings from `mark` up go out of scope here, by falling through.
    fn scope_end(&self, mark: usize) -> Result<(), Spanned<TypeError>> {
        match self.unconsumed(mark) {
            Some((i, span)) => Err(unconsumed_error(&self.scope.entries[i].name, None, None, span)),
            None => Ok(()),
        }
    }

    fn go(&mut self, e: &Spanned<TypedExpr>) -> Result<(), Spanned<TypeError>> {
        match &e.item.kind {
            TypedExprKind::Var(name) => {
                if self.live.ownership(e.item.id) == Ownership::Move { self.scope.mark_moved(name); }
            }

            // Checked as its own body by `check`, if at all.
            TypedExprKind::Function { .. } => {}

            // The callee names a function, not a binding.
            TypedExprKind::Call { args, .. } => {
                for a in args.iter().flat_map(Arg::subexprs) { self.go(a)?; }
            }

            TypedExprKind::Assign { name, value, decl } => {
                self.go(value)?;
                // A match subject's temporary owes nothing: each arm takes it
                // apart, and what it binds (or the narrowed subject) owes in
                // its place.
                if *decl && is_match_subject(name) { self.scope.declare(name, None); }
                else if *decl { self.declare(name, &value.item.ty, e.span); } else { self.scope.mark_owned(name); }
            }

            TypedExprKind::Block(stmts) => {
                let mark = self.scope.mark();
                for s in stmts { self.go(s)?; }
                if e.item.ty != Type::Never { self.scope_end(mark)?; }
                self.scope.truncate(mark);
            }

            TypedExprKind::Conditional { cond, true_branch, false_branch } => {
                self.go(cond)?;
                let br = self.scope.begin_branch();
                self.go(true_branch)?;
                let t = self.scope.end_arm(&br, true_branch.item.ty == Type::Never);
                if let Some(fb) = false_branch { self.go(fb)?; }
                let f = self.scope.end_arm(&br, false_branch.as_ref().is_some_and(|fb| fb.item.ty == Type::Never));
                self.scope.join(t, f);
            }

            TypedExprKind::ForLoop { var, iterable, cond, body, .. }
            | TypedExprKind::Comprehension { var, iterable, cond, body, .. } => {
                self.go(iterable)?;
                let mark = self.scope.mark();
                // Each iteration binds a fresh element, which a consuming
                // loop over Linear elements must consume before the next.
                match iterable.item.ty.as_list_elem() {
                    Some(elem) => self.declare(var, elem, iterable.span),
                    None => self.scope.declare(var, None),
                }
                if let Some(c) = cond { self.go(c)?; }
                self.go(body)?;
                if body.item.ty != Type::Never { self.scope_end(mark)?; }
                self.scope.truncate(mark);
            }

            TypedExprKind::Return(value) => {
                if let Some(v) = value { self.go(v)?; }
                if let Some((i, _)) = self.unconsumed(0) {
                    let b = &self.scope.entries[i];
                    let unabortable = b.info.as_ref().map(|(_, ty)| ty).filter(|ty| self.tc.abort_symbol(ty).is_none());
                    return Err(unconsumed_error(&b.name, Some(self.scope.shadowed(i)), unabortable, e.span));
                }
            }

            _ => {
                for c in TypeChecker::children(e) { self.go(c)?; }
            }
        }
        Ok(())
    }
}

/// `at_return` is `Some(shadowed)` for a `return`, pointing at the `return`;
/// `None` for a scope end, pointing at the declaration. `unabortable` is the
/// value's type when it has no `abort` for a `?` to call.
fn unconsumed_error(name: &str, at_return: Option<bool>, unabortable: Option<&Type>, span: Span) -> Spanned<TypeError> {
    let msg = match at_return {
        Some(shadowed) => format!(
            "'{}' is Linear and is not consumed before this return{}{}",
            name,
            if shadowed { " (a later binding of the same name shadows it, so nothing can consume it by name)" } else { "" },
            match unabortable {
                Some(ty) => format!(" ({} has no `abort`, so a `?` here cannot abort it; give it an Abort impl)", ty),
                None => String::new(),
            },
        ),
        None => format!("'{}' is Linear and is not consumed on every path before it goes out of scope", name),
    };
    Spanned::from(TypeError { msg }, span)
}

// ── `?` aborts live values (`plans/NOGC.md` §3.8) ────────────────────────────

/// Replace every `abort!edge` placeholder (left by `?`, see
/// `TypeChecker::build_try_arms`) with `abort(x)` calls for the values that
/// are owned at that edge, innermost-declared first (reverse order of
/// acquisition). Run after `number_nodes`, because it reads liveness, and
/// followed by another `number_nodes`, because it adds nodes.
///
/// A value is aborted when its type provides `Abort`, it is a binding of the
/// enclosing function (a `let`/`mut`, or a non-`mut` parameter it owns) in scope at the
/// edge, and no earlier read of it was a `Move` (its last use: handed to
/// whoever took it). Moved values are the receiver's to abort or consume. For a
/// `Linear` value a move is exactly consumption; for a plain `Abort` type it is
/// the last use, so a value whose last use is the failing expression itself is
/// dropped rather than aborted. `catch`, `!` and a plain `return` leave their
/// values alone, and so does a panic (§3.8 sends panics to the resource table).
///
/// Limits, all conservative (the value is not aborted, never aborted twice):
/// a binding shadowed by a later declaration of the same name, a loop,
/// comprehension or union-typed binding, and anything declared outside the
/// enclosing `with Arena` block (outer places are frozen there).
///
/// Ownership follows the parameter conventions in `conv`, which must be
/// inferred on this same numbering, before the calls are added (they are
/// keyed by node id, and an inserted `abort(p)` would otherwise make a
/// borrowed `p` look consumed). A borrowed parameter is still its caller's,
/// so the callee does not abort it; a value passed to a borrowing position
/// is likewise not handed off, so its owner still aborts it. A `Linear`
/// value ignores both rules: it cannot be aliased, so whoever holds it after
/// a `Move` read is its only owner, whatever its memory convention.
pub fn insert_aborts(root: &mut Spanned<TypedExpr>, tc: &TypeChecker, conv: &Conventions) {
    sweep(root, tc, conv);
}

/// Find every function body in the tree, wherever it sits, and fix each one.
fn sweep(e: &mut Spanned<TypedExpr>, tc: &TypeChecker, conv: &Conventions) {
    if let TypedExprKind::Function { .. } = &e.item.kind {
        fix_function(e, tc, conv);
        return;
    }
    for c in TypeChecker::children_mut(e) { sweep(c, tc, conv); }
}

fn fix_function(f: &mut Spanned<TypedExpr>, tc: &TypeChecker, conv: &Conventions) {
    let TypedExprKind::Function { params, body, .. } = &mut f.item.kind else { return };
    let mut_names: NameSet = params.iter().filter(|(_, _, m)| *m).map(|(n, _, _)| n.clone()).collect();
    let live = liveness::analyze_body(body, &mut_names);
    let body_id = body.item.id;
    let mut fx = Aborts { tc, conv, live, scope: Scope::new(), floor: 0, fresh: 0 };
    for (i, (name, ty, is_mut)) in params.iter().enumerate() {
        if *is_mut { continue; }
        let owned = tc.implements_linear(ty) || !conv.is_borrowed_param(body_id, i);
        // Still declared when borrowed: it may shadow an outer binding.
        if owned { fx.declare(name, ty) } else { fx.scope.declare(name, None) }
    }
    fx.go(body);
}

/// The bindings in scope during a forward walk, one entry per declaration.
/// Resolving a name finds its innermost declaration, so once a shadowing
/// declaration goes out of scope the name means the outer binding again, and
/// a move of the inner binding is never charged to the outer one.
struct Scope<T> {
    entries: Vec<Binding<T>>,
    /// Declarations with a `Move`-classified read on the path to the current
    /// point. Ids are never reused, so ids of truncated entries are harmless.
    moved: HashSet<usize>,
    next_id: usize,
}

struct Binding<T> {
    name: String,
    id: usize,
    info: T,
}

impl<T> Scope<T> {
    fn new() -> Self { Scope { entries: Vec::new(), moved: HashSet::new(), next_id: 0 } }

    fn declare(&mut self, name: &str, info: T) {
        self.entries.push(Binding { name: name.to_string(), id: self.next_id, info });
        self.next_id += 1;
    }

    fn resolve(&self, name: &str) -> Option<usize> {
        self.entries.iter().rev().find(|b| b.name == name).map(|b| b.id)
    }

    fn mark_moved(&mut self, name: &str) {
        if let Some(id) = self.resolve(name) { self.moved.insert(id); }
    }

    /// A reassignment: the binding holds a fresh value, owned again.
    fn mark_owned(&mut self, name: &str) {
        if let Some(id) = self.resolve(name) { self.moved.remove(&id); }
    }

    /// Whether a later declaration in scope reuses `entries[i]`'s name, so
    /// it can no longer be reached by name.
    fn shadowed(&self, i: usize) -> bool {
        self.entries[i + 1..].iter().any(|b| b.name == self.entries[i].name)
    }

    fn is_moved(&self, i: usize) -> bool { self.moved.contains(&self.entries[i].id) }

    fn mark(&self) -> usize { self.entries.len() }

    fn truncate(&mut self, mark: usize) { self.entries.truncate(mark); }

    /// Start walking a conditional's arms: remembers the state before them.
    fn begin_branch(&self) -> Branch {
        Branch { before: self.moved.clone(), mark: self.mark() }
    }

    /// Finish one arm: drop what it declared and reset to the pre-branch
    /// state for the next arm, returning what this arm moved.
    fn end_arm(&mut self, br: &Branch, diverges: bool) -> Arm {
        self.truncate(br.mark);
        Arm { moved: std::mem::replace(&mut self.moved, br.before.clone()), diverges }
    }

    /// The state after the conditional. Only an arm that falls through (is
    /// not `Never`) reaches the join.
    fn join(&mut self, t: Arm, f: Arm) {
        self.moved = match (t.diverges, f.diverges) {
            (false, true) => t.moved,
            (true, false) => f.moved,
            _ => union(t.moved, f.moved),
        };
    }
}

struct Branch {
    before: HashSet<usize>,
    mark: usize,
}

struct Arm {
    moved: HashSet<usize>,
    diverges: bool,
}

/// What `insert_aborts` knows about a binding whose value can be aborted:
/// its type and how to abort it. `None` otherwise (still tracked, because
/// it may shadow one that can).
type AbortInfo = Option<(Type, AbortPlan)>;

/// How a `?` edge aborts a value of some type.
///
/// A type with its own `abort` impl is aborted by calling it. A type that is
/// Linear only because it contains Linear values has a *derived* abort
/// (ticket 002): abort each part that needs it, in declaration order, and
/// drop the rest. A `List` aborts its elements in order, a `Dict` its values,
/// a struct its fields. A Linear part with no way to abort it (a union whose
/// members disagree, a variant) means the whole value has none, and then a
/// `?` over it is rejected, as before.
#[derive(Clone)]
enum AbortPlan {
    /// `symbol(x)`, widening `x` into `param` (`TypeChecker::abort_target`).
    Call { symbol: String, param: Type },
    Each(Box<AbortPlan>),
    Values(Box<AbortPlan>),
    Fields(Vec<(String, Type, AbortPlan)>),
}

fn abort_plan(tc: &TypeChecker, ty: &Type) -> Option<AbortPlan> {
    abort_plan_rec(tc, ty, &mut Vec::new())
}

fn abort_plan_rec(tc: &TypeChecker, ty: &Type, seen: &mut Vec<Type>) -> Option<AbortPlan> {
    if let Some((symbol, param)) = tc.abort_target(ty) {
        return Some(AbortPlan::Call { symbol, param });
    }
    if !tc.implements_linear(ty) || seen.contains(ty) { return None; }
    seen.push(ty.clone());
    let plan = if let Some(elem) = ty.as_list_elem() {
        abort_plan_rec(tc, elem, seen).map(|p| AbortPlan::Each(Box::new(p)))
    } else if let Some((_, v)) = ty.as_dict_kv() {
        abort_plan_rec(tc, v, seen).map(|p| AbortPlan::Values(Box::new(p)))
    } else if let Some(fields) = tc.plain_struct_fields(ty) {
        let mut parts = Vec::new();
        let mut ok = true;
        for (name, fty) in fields {
            match abort_plan_rec(tc, &fty, seen) {
                Some(p) => parts.push((name, fty, p)),
                // A Linear field that cannot be aborted would be dropped.
                None if tc.implements_linear(&fty) => { ok = false; break; }
                None => {}
            }
        }
        (ok && !parts.is_empty()).then_some(AbortPlan::Fields(parts))
    } else {
        None
    };
    seen.pop();
    plan
}

/// The expression that aborts `value` (of type `ty`) by `plan`. `fresh`
/// numbers the loop variables and take-apart temporaries it introduces.
fn emit_abort(plan: &AbortPlan, value: Spanned<TypedExpr>, ty: &Type, span: Span, fresh: &mut usize) -> Spanned<TypedExpr> {
    let node = |ty: Type, kind: TypedExprKind| Spanned::from(TypedExpr { id: 0, ty, kind }, span);
    let var = |name: &str, ty: &Type| node(ty.clone(), TypedExprKind::Var(name.to_string()));
    let each = |iterable: Spanned<TypedExpr>, elem: &Type, inner: &AbortPlan, fresh: &mut usize| {
        *fresh += 1;
        let v = format!("__abort_e{}", *fresh);
        let body = emit_abort(inner, var(&v, elem), elem, span, fresh);
        node(Type::None, TypedExprKind::ForLoop { var: v, iterable: Box::new(iterable), cond: None, body: Box::new(body), iter_via: None })
    };
    match plan {
        AbortPlan::Call { symbol, param } => abort_call(value, ty, symbol, param, span),
        AbortPlan::Each(inner) => {
            let elem = ty.as_list_elem().expect("planned as a List").clone();
            each(value, &elem, inner, fresh)
        }
        AbortPlan::Values(inner) => {
            let (_, v) = ty.as_dict_kv().expect("planned as a Dict");
            let v = v.clone();
            let list = Type::list(v.clone());
            let callable = node(Type::Function { params: vec![ty.clone()], result: Box::new(list.clone()) }, TypedExprKind::Var("values".to_string()));
            let values = node(list, TypedExprKind::Call { callable: Box::new(callable), args: vec![Arg::Value(value)] });
            each(values, &v, inner, fresh)
        }
        // Taken apart once, through a match-subject temporary: its reads are
        // the value being taken apart, not aliases (`is_match_subject`).
        AbortPlan::Fields(parts) => {
            *fresh += 1;
            let subject = format!("{}abort{}", MATCH_SUBJECT_PREFIX, *fresh);
            let mut stmts = vec![node(ty.clone(), TypedExprKind::Assign { name: subject.clone(), value: Box::new(value), decl: true })];
            for (field, fty, p) in parts {
                let read = node(fty.clone(), TypedExprKind::FieldAccess { target: Box::new(var(&subject, ty)), field: field.clone(), enum_name: None });
                stmts.push(emit_abort(p, read, fty, span, fresh));
            }
            stmts.push(node(Type::None, TypedExprKind::NoneLit));
            node(Type::None, TypedExprKind::Block(stmts))
        }
    }
}

struct Aborts<'a> {
    tc: &'a TypeChecker,
    conv: &'a Conventions,
    live: Liveness,
    scope: Scope<AbortInfo>,
    /// Entries below this index belong to a scope the body may not touch.
    floor: usize,
    /// Numbers the names a derived abort introduces.
    fresh: usize,
}

impl Aborts<'_> {
    fn declare(&mut self, name: &str, ty: &Type) {
        let info = abort_plan(self.tc, ty).map(|plan| (ty.clone(), plan));
        self.scope.declare(name, info);
    }

    fn go(&mut self, e: &mut Spanned<TypedExpr>) {
        let (id, span) = (e.item.id, e.span);
        match &mut e.item.kind {
            // A last use hands the value off, unless it only lends it to a
            // borrowing parameter (see `insert_aborts`).
            TypedExprKind::Var(name) => {
                let handed_off = self.tc.implements_linear(&e.item.ty) || !self.conv.borrowed_args.contains(&id);
                if self.live.ownership(id) == Ownership::Move && handed_off { self.scope.mark_moved(name); }
            }

            TypedExprKind::Function { .. } => fix_function(e, self.tc, self.conv),

            TypedExprKind::Call { callable, args } => {
                if matches!(&callable.item.kind, TypedExprKind::Var(n) if n == ABORT_EDGE_NAME) {
                    e.item.kind = self.edge(span);
                    e.item.ty = Type::None;
                    return;
                }
                // The callee names a function, not a binding.
                for a in args.iter_mut().flat_map(Arg::subexprs_mut) { self.go(a); }
            }

            TypedExprKind::Assign { name, value, decl } => {
                let (name, decl) = (name.clone(), *decl);
                self.go(value);
                // A match subject's temporary is never aborted: inside an
                // arm, what the arm bound from it holds the value instead.
                if decl && is_match_subject(&name) {
                    self.scope.declare(&name, None);
                } else if decl {
                    let ty = value.item.ty.clone();
                    self.declare(&name, &ty);
                } else {
                    self.scope.mark_owned(&name);
                }
            }

            TypedExprKind::Block(stmts) => {
                let mark = self.scope.mark();
                for s in stmts.iter_mut() { self.go(s); }
                self.scope.truncate(mark.max(self.floor));
            }

            TypedExprKind::Conditional { cond, true_branch, false_branch } => {
                self.go(cond);
                let t_diverges = true_branch.item.ty == Type::Never;
                let f_diverges = false_branch.as_ref().is_some_and(|fb| fb.item.ty == Type::Never);
                let br = self.scope.begin_branch();
                self.go(true_branch);
                let t = self.scope.end_arm(&br, t_diverges);
                if let Some(fb) = false_branch { self.go(fb); }
                let f = self.scope.end_arm(&br, f_diverges);
                self.scope.join(t, f);
            }

            TypedExprKind::ForLoop { var, iterable, cond, body, .. }
            | TypedExprKind::Comprehension { var, iterable, cond, body, .. } => {
                self.go(iterable);
                let var = var.clone();
                let mark = self.scope.mark();
                self.declare(&var, &Type::None);
                if let Some(c) = cond { self.go(c); }
                self.go(body);
                self.scope.truncate(mark);
            }

            TypedExprKind::Arena(body) => {
                let (old_floor, mark) = (self.floor, self.scope.mark());
                self.floor = mark;
                self.go(body);
                self.floor = old_floor;
                self.scope.truncate(mark);
            }

            _ => {
                for c in TypeChecker::children_mut(e) { self.go(c); }
            }
        }
    }

    /// What the edge becomes: `abort(x)` for each owned, reachable `Abort`
    /// value in scope, newest first, or nothing.
    fn edge(&mut self, span: Span) -> TypedExprKind {
        let s = &self.scope;
        let mut fresh = self.fresh;
        let calls: Vec<Spanned<TypedExpr>> = (self.floor.min(s.entries.len())..s.entries.len())
            .rev()
            .filter(|&i| !s.shadowed(i) && !s.is_moved(i))
            .filter_map(|i| {
                let b = &s.entries[i];
                b.info.as_ref().map(|(ty, plan)| {
                    let value = Spanned::from(TypedExpr { id: 0, ty: ty.clone(), kind: TypedExprKind::Var(b.name.clone()) }, span);
                    emit_abort(plan, value, ty, span, &mut fresh)
                })
            })
            .collect();
        self.fresh = fresh;
        if calls.is_empty() { TypedExprKind::NoneLit } else { TypedExprKind::Block(calls) }
    }
}

/// `symbol(arg)`, widening `arg` (of type `ty`) into `param` when it is a
/// variant narrowed out of the union `param`.
fn abort_call(mut arg: Spanned<TypedExpr>, ty: &Type, symbol: &str, param: &Type, span: Span) -> Spanned<TypedExpr> {
    let callable = Spanned::from(TypedExpr {
        id: 0,
        ty: Type::Function { params: vec![param.clone()], result: Box::new(Type::None) },
        kind: TypedExprKind::Var(symbol.to_string()),
    }, span);
    if let Type::Union(members) = param {
        if let Some(tag) = members.iter().position(|m| m == ty) {
            arg = Spanned::from(TypedExpr {
                id: 0,
                ty: param.clone(),
                kind: TypedExprKind::Widen { value: Box::new(arg), tag: tag as u32 },
            }, span);
        }
    }
    Spanned::from(TypedExpr {
        id: 0,
        ty: Type::None,
        kind: TypedExprKind::Call { callable: Box::new(callable), args: vec![Arg::Value(arg)] },
    }, span)
}
