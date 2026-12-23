//! Which operands may not stay views (`plans/VIEWS.md` rule 1).
//!
//! Codegen reads heap values in place: `xs[0]` is a *view* of the string
//! `xs` owns, and nothing is copied until a consumer keeps it. That holds only
//! while `xs` is left alone. An expression that evaluates several operands
//! holds the earlier ones while it runs the later ones, and a later one may
//! write to, rebind or give away what an earlier one is a view of:
//!
//! ```text
//! xs[0] + { xs[0] = "z"; "" }      // the write drops the string being held
//! xs[0] + eat(xs)                  // `eat` consumes `xs`, and frees it
//! for x in xs do { xs = [] }       // the loop holds `xs` across its body
//! ```
//!
//! `pinned` finds those operands. Codegen makes each one owned as soon as it is
//! evaluated (`codegen::pin_vals`), so it keeps the value it had then. That is
//! also what the language promises: an operand is a value, not a name for
//! whatever its source holds later.
//!
//! The analysis is by name and conservative. "Reads" is every name mentioned
//! in an operand, whether or not its result can view it; a wrong "yes" costs one
//! copy, and only if the operand really was a view.

use std::collections::HashSet;

use crate::frontend::conventions::is_borrowed_arg;
use crate::frontend::liveness::{Liveness, Ownership};
use crate::frontend::tokens::{Spanned, Token};
use crate::frontend::typed_ast::{Arg, NodeId, TypedExpr, TypedExprKind as K};

/// The operands in `body` whose value a later sibling's evaluation could
/// disturb. `body` is one function's body, or an entry's statement list, that
/// `live` was computed for; nested functions are analysed as bodies of their own.
pub fn pinned(body: &[Spanned<TypedExpr>], live: &Liveness) -> HashSet<NodeId> {
    let mut p = Pins { live, out: HashSet::new() };
    for stmt in body { p.visit(stmt, Use::Keeps); }
    p.out
}

/// What evaluating an expression does to bindings outside it.
#[derive(Default)]
struct Effects<'a> {
    reads: HashSet<&'a str>,
    /// Written, rebound or given away: a view of it taken before is now bad.
    ends: HashSet<&'a str>,
    /// Moved into the enclosing statement by a last use that only reads it.
    /// It lives until that statement's frame ends, so it is safe for siblings
    /// in the same frame and an `end` for anything outside it.
    moved: HashSet<&'a str>,
}

impl<'a> Effects<'a> {
    fn absorb(&mut self, other: Effects<'a>) {
        merge(&mut self.reads, other.reads);
        merge(&mut self.ends, other.ends);
        merge(&mut self.moved, other.moved);
    }

    /// The expression ran in a frame of its own, which has now ended.
    fn close_frame(mut self) -> Self {
        merge(&mut self.ends, std::mem::take(&mut self.moved));
        self
    }
}

/// Union into `into`, inserting the smaller set into the larger.
fn merge<'a>(into: &mut HashSet<&'a str>, mut from: HashSet<&'a str>) {
    if from.len() > into.len() { std::mem::swap(into, &mut from); }
    into.extend(from);
}

/// How a node uses the value of a child that is a bare variable.
#[derive(Clone, Copy)]
enum Use {
    /// Reads through it (`compile_expr_transient`): the binding keeps its value
    /// even on its last use.
    Looks,
    /// Reads its value: a last use moves it into the statement.
    Reads,
    /// May keep it, so a last use gives it away.
    Keeps,
}

struct Pins<'l> {
    live: &'l Liveness,
    out:  HashSet<NodeId>,
}

impl Pins<'_> {
    fn visit<'a>(&mut self, e: &'a Spanned<TypedExpr>, how: Use) -> Effects<'a> {
        match &e.item.kind {
            K::Var(name) => {
                let mut fx = Effects::default();
                fx.reads.insert(name);
                if self.live.ownership(e.item.id) == Ownership::Move {
                    match how {
                        Use::Looks => {}
                        Use::Reads => { fx.moved.insert(name); }
                        Use::Keeps => { fx.ends.insert(name); }
                    }
                }
                fx
            }

            // Compiled, and analysed, on its own. It captures nothing by reference.
            K::Function { .. } => Effects::default(),

            // No statement's value is held while the next one runs.
            K::Block(stmts) => {
                let mut fx = Effects::default();
                for s in stmts { fx.absorb(self.visit(s, Use::Keeps).close_frame()); }
                fx
            }
            // Nor is a condition, which is a `Bool` by the time a branch runs.
            K::Conditional { cond, true_branch, false_branch } => {
                let mut fx = self.visit(cond, Use::Reads);
                fx.absorb(self.visit(true_branch, Use::Keeps).close_frame());
                if let Some(b) = false_branch { fx.absorb(self.visit(b, Use::Keeps).close_frame()); }
                fx
            }
            K::Arena(body) => self.visit(body, Use::Keeps).close_frame(),

            K::Assign { name, value, decl } => {
                let mut fx = self.visit(value, Use::Keeps);
                if !decl { fx.ends.insert(name); }
                fx
            }
            // The place is resolved after its indices and the value are evaluated.
            K::PlaceAssign { place, value } => {
                let operands = place.index_exprs().map(|i| (i, Use::Reads)).chain([(&**value, Use::Keeps)]);
                self.operands(operands.collect(), [place.root.as_str()].into())
            }
            // The callee writes through its `mut` arguments while it still
            // holds all the others, so those roots end for every operand.
            K::Call { args, .. } => {
                let roots = args.iter().filter_map(|a| match a {
                    Arg::Mut(p) => Some(p.root.as_str()),
                    Arg::Value(_) => None,
                });
                let operands = args.iter().flat_map(|a| {
                    let how = match a {
                        Arg::Value(v) if !is_borrowed_arg(v.item.id) => Use::Keeps,
                        _ => Use::Reads,
                    };
                    a.subexprs().map(move |e| (e, how))
                });
                self.operands(operands.collect(), roots.collect())
            }

            // The iterable is held for the whole loop.
            K::ForLoop { iterable, cond, body, iter_via, .. }
            | K::Comprehension { iterable, cond, body, iter_via, .. } => {
                let mut run = self.visit(body, Use::Keeps);
                if let Some(c) = cond { run.absorb(self.visit(c, Use::Reads)); }
                if let Some(via) = iter_via { run.absorb(self.visit(&via.next_call, Use::Keeps)); }
                let run = run.close_frame();
                let how = if iter_via.is_some() { Use::Keeps } else { Use::Looks };
                let mut fx = self.visit(iterable, how);
                self.pin_if_disturbed(iterable, &fx, &run.ends);
                fx.absorb(run);
                fx
            }

            // The right operand may not run, so it is compiled as a branch.
            K::Binary { op: Token::And | Token::Or, left, right } => {
                let mut fx = self.visit(left, Use::Reads);
                fx.absorb(self.visit(right, Use::Reads).close_frame());
                fx
            }
            K::Binary { left, right, .. } =>
                self.operands(vec![(left, Use::Reads), (right, Use::Reads)], HashSet::new()),
            K::Unary { expr, .. } => self.visit(expr, Use::Reads),
            K::Truthy(value) => self.visit(value, Use::Reads),

            K::Index { target, index } =>
                self.operands(vec![(target, Use::Looks), (index, Use::Reads)], HashSet::new()),
            K::Slice { target, start, end } => {
                let bounds = start.iter().chain(end).map(|b| (&**b, Use::Reads));
                self.operands([(&**target, Use::Looks)].into_iter().chain(bounds).collect(), HashSet::new())
            }
            K::FieldAccess { target, .. } | K::VariantField { target, .. }
            | K::IsVariant { target, .. } | K::TypeTag { target, .. } => self.visit(target, Use::Looks),
            K::Narrow { value, .. } => self.visit(value, Use::Looks),

            // Everything else puts its operands into a value of its own.
            _ => {
                let children = crate::frontend::typeck::TypeChecker::children(e);
                self.operands(children.into_iter().map(|c| (c, Use::Keeps)).collect(), HashSet::new())
            }
        }
    }

    /// `operands` are evaluated in order and all held until the last is done.
    /// `ends` starts as what happens after that, while they are still held.
    fn operands<'a>(&mut self, operands: Vec<(&'a Spanned<TypedExpr>, Use)>, ends: HashSet<&'a str>) -> Effects<'a> {
        let mut after = Effects { ends, ..Effects::default() };
        for (e, how) in operands.into_iter().rev() {
            let fx = self.visit(e, how);
            self.pin_if_disturbed(e, &fx, &after.ends);
            after.absorb(fx);
        }
        after
    }

    fn pin_if_disturbed(&mut self, e: &Spanned<TypedExpr>, fx: &Effects, later_ends: &HashSet<&str>) {
        if !later_ends.is_disjoint(&fx.reads) { self.out.insert(e.item.id); }
    }
}
