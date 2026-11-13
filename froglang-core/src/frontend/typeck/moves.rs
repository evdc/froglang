//! Moving a value out of a container (`plans/NOGC.md` step 6, "Moving out").
//!
//! Under value semantics `xs[i]` is a copy, and `Linear` forbids copies, so
//! an element can leave a container only if the container changes with it:
//! either it shrinks (`pop`, `remove`) or something takes the element's
//! place (`replace`). Consuming the container whole (a `for` loop) is the
//! third way and needs nothing here.
//!
//! - `pop(mut xs)` / `xs.pop()` — `T | IndexError`, the last element.
//! - `remove(mut xs, i)` / `xs.remove(i)` — `T | IndexError`, shifting the
//!   rest down. The `List` twin of `Dict`'s `remove(mut d, k)`.
//! - `replace(mut place, v)` — the place's old value, `v` stored in its
//!   place. Any place: `xs[i]`, `s.f`, `o.items[0].f`. On a `Dict` entry
//!   (`d[k]`, bare root) it inserts when `k` is absent, so its result is
//!   `V | None`. With an optional element type, `replace(mut xs[i], none)`
//!   is a take.
//!
//! All three move without copying: `__list_take` (an internal builtin) and
//! `replace` are `compile_call` arms that read the old leaves and hand them
//! to the caller instead of dropping them.

use super::*;
use super::pool::fill;

/// `{g}` is the receiver (a bare `mut` binding), `{a}` the bound argument.
const POP: &str = "if len({g}) > 0 then { __list_take(mut {g}, len({g}) - 1) } else { IndexError(index=-1, len=0) }";
const REMOVE: &str = "{\n\
    let __mv_n = len({g})\n\
    let __mv_r = if {a} < 0 then __mv_n + {a} else {a}\n\
    if __mv_r >= 0 and __mv_r < __mv_n then { __list_take(mut {g}, __mv_r) } else { IndexError(index={a}, len=__mv_n) }\n\
}";

impl TypeChecker {
    /// Is `name` one of the move builtins `lower_call` hands to `lower_move_call`?
    /// A user binding of the same name wins for the public ones.
    pub(super) fn is_move_builtin(&self, name: &str) -> bool {
        match name {
            "__list_take" => true,
            "pop" | "replace" => self.ctx.get(name).is_none(),
            _ => false,
        }
    }

    pub(super) fn lower_move_call(
        &mut self,
        name: &str,
        args: Vec<Spanned<Expression>>,
        callee_span: Span,
        span: Span,
    ) -> Result<Spanned<TypedExpr>, Spanned<TypeError>> {
        let want = if name == "pop" { 1 } else { 2 };
        if args.len() != want {
            return Err(Spanned::from(TypeError {
                msg: format!("Wrong number of arguments, expected {}, got {}", want, args.len())
            }, callee_span));
        }
        let mut it = args.into_iter();
        let recv = it.next().expect("arity checked");
        let recv_span = recv.span;
        let inner = match recv.item {
            Expression::MutArg(inner) => *inner,
            _ => return Err(Spanned::from(TypeError {
                msg: format!("{name}'s first argument must be marked 'mut'")
            }, recv_span)),
        };
        let (place, leaf_ty) = self.lower_place(inner, recv_span)?;
        match name {
            "pop" => self.finish_pop(place, leaf_ty, recv_span, span),
            "replace" => self.finish_replace(place, leaf_ty, recv_span, it.next().expect("arity checked"), span),
            _ => self.finish_list_take(place, leaf_ty, recv_span, it.next().expect("arity checked"), span),
        }
    }

    fn list_receiver(&self, place: &Place, leaf_ty: &Type, what: &str, span: Span) -> Result<Type, Spanned<TypeError>> {
        let ty = self.lookup(leaf_ty);
        let Some(elem) = ty.as_list_elem() else {
            return Err(Spanned::from(TypeError {
                msg: format!("{what}'s first argument must be a List, got {}", ty)
            }, span));
        };
        if !place.path.is_empty() {
            return Err(Spanned::from(TypeError {
                msg: format!("{what} doesn't yet support a receiver with a field/index path — \
                              bind the List to its own 'mut' variable first")
            }, span));
        }
        Ok(elem.clone())
    }

    /// `pop(mut xs)` — `T | IndexError`.
    pub(super) fn finish_pop(&mut self, place: Place, leaf_ty: Type, recv_span: Span, span: Span) -> Result<Spanned<TypedExpr>, Spanned<TypeError>> {
        self.list_receiver(&place, &leaf_ty, "pop", recv_span)?;
        let body = Self::parse_template(&fill(POP, &place.root), span)?;
        self.check_and_lower(body).map_err(|e| Spanned::from(e.item, span))
    }

    /// `remove(mut xs, i)` on a `List` — `T | IndexError`.
    pub(super) fn finish_list_remove(&mut self, place: Place, leaf_ty: Type, recv_span: Span, i_arg: Spanned<Expression>, span: Span) -> Result<Spanned<TypedExpr>, Spanned<TypeError>> {
        self.list_receiver(&place, &leaf_ty, "remove", recv_span)?;
        let template = fill(REMOVE, &place.root);
        self.bind_and_lower(i_arg, |t, got, sp| {
            if t.unify(got, &Type::Int) { Ok(()) } else {
                Err(Spanned::from(TypeError { msg: format!("List index must be Int, got {}", t.lookup(got)) }, sp))
            }
        }, &template, span)
    }

    /// `__list_take(mut xs, i)` — element `i`, moved out. Internal: only the
    /// `pop`/`remove` templates spell it, after their own bounds check.
    fn finish_list_take(&mut self, place: Place, leaf_ty: Type, recv_span: Span, i_arg: Spanned<Expression>, span: Span) -> Result<Spanned<TypedExpr>, Spanned<TypeError>> {
        let xs_ty = self.lookup(&leaf_ty);
        let elem = self.list_receiver(&place, &leaf_ty, "__list_take", recv_span)?;
        let i = self.check_and_lower(i_arg)?;
        if !self.unify(&i.item.ty, &Type::Int) {
            return Err(Spanned::from(TypeError { msg: "internal: __list_take index is not an Int".to_string() }, span));
        }
        let elem = self.lookup(&elem);
        Ok(Self::builtin_call("__list_take", vec![xs_ty, Type::Int], elem, vec![Arg::Mut(place), Arg::Value(i)], recv_span, span))
    }

    fn builtin_call(name: &str, params: Vec<Type>, result: Type, args: Vec<Arg>, callee_span: Span, span: Span) -> Spanned<TypedExpr> {
        let callable = Spanned::from(TypedExpr {
            id: 0,
            ty: Type::Function { params, result: Box::new(result.clone()) },
            kind: TypedExprKind::Var(name.to_string()),
        }, callee_span);
        Spanned::from(TypedExpr { id: 0, ty: result, kind: TypedExprKind::Call { callable: Box::new(callable), args } }, span)
    }

    /// `replace(mut place, v)` — the old value; on a `Dict` entry, `V | None`.
    fn finish_replace(&mut self, place: Place, leaf_ty: Type, recv_span: Span, v_arg: Spanned<Expression>, span: Span) -> Result<Spanned<TypedExpr>, Spanned<TypeError>> {
        if v_arg.item.get_identifier().is_some_and(|n| n == place.root) {
            return Err(Spanned::from(TypeError {
                msg: format!("'{}' can't be passed 'mut' and also appear as another argument in the same call", place.root)
            }, v_arg.span));
        }
        let ty = self.lookup(&leaf_ty);
        let v = self.lower_expected(v_arg, &ty)?;
        let dict_leaf = matches!(place.path.last(), Some(PlaceSeg::Index { is_dict: true, .. }));
        if !dict_leaf {
            return Ok(Self::builtin_call("replace", vec![ty.clone(), ty.clone()], ty, vec![Arg::Mut(place), Arg::Value(v)], recv_span, span));
        }

        // `d[k]` may be vacant. Evaluate `k` and `v` once, then exchange when
        // `k` is present and insert (handing back `none`) when it is not.
        if place.path.len() != 1 {
            return Err(Spanned::from(TypeError {
                msg: "replace on a Dict entry doesn't yet support a path before the key — \
                      bind the Dict to its own 'mut' variable first".to_string()
            }, recv_span));
        }
        let root = place.root.clone();
        let Some(PlaceSeg::Index { index, elem_ty, is_dict }) = place.path.into_iter().next() else { unreachable!() };
        let d_ty = self.lookup(&self.ctx.get(&root).cloned().expect("lower_place resolved the root"));
        let key_ty = index.item.ty.clone();
        let result_ty = Type::Union(vec![ty.clone(), Type::None]).normalize();
        let n = self.next_id;
        self.next_id += 1;
        let (k_name, v_name) = (format!("__rp_k${n}"), format!("__rp_v${n}"));
        let var = |name: &str, t: &Type| Spanned::from(TypedExpr { id: 0, ty: t.clone(), kind: TypedExprKind::Var(name.to_string()) }, span);
        let decl = |name: &str, value: Spanned<TypedExpr>| Spanned::from(TypedExpr {
            id: 0, ty: value.item.ty.clone(),
            kind: TypedExprKind::Assign { name: name.to_string(), value: Box::new(value), decl: true },
        }, span);
        let key_place = || Place {
            root: root.clone(),
            path: vec![PlaceSeg::Index { index: Box::new(var(&k_name, &key_ty)), elem_ty: elem_ty.clone(), is_dict }],
        };
        let has_key = Spanned::from(TypedExpr {
            id: 0, ty: Type::Bool,
            kind: TypedExprKind::Binary { op: Token::In, left: Box::new(var(&k_name, &key_ty)), right: Box::new(var(&root, &d_ty)) },
        }, span);
        let exchange = Self::builtin_call("replace", vec![ty.clone(), ty.clone()], ty.clone(),
            vec![Arg::Mut(key_place()), Arg::Value(var(&v_name, &ty))], recv_span, span);
        let exchange = self.lower_widen(exchange, &result_ty)?;
        let insert = Spanned::from(TypedExpr {
            id: 0, ty: Type::None,
            kind: TypedExprKind::PlaceAssign { place: key_place(), value: Box::new(var(&v_name, &ty)) },
        }, span);
        let none = self.lower_widen(Spanned::from(TypedExpr { id: 0, ty: Type::None, kind: TypedExprKind::NoneLit }, span), &result_ty)?;
        let vacant = Spanned::from(TypedExpr { id: 0, ty: result_ty.clone(), kind: TypedExprKind::Block(vec![insert, none]) }, span);
        let cond = Spanned::from(TypedExpr {
            id: 0, ty: result_ty.clone(),
            kind: TypedExprKind::Conditional { cond: Box::new(has_key), true_branch: Box::new(exchange), false_branch: Some(Box::new(vacant)) },
        }, span);
        Ok(Spanned::from(TypedExpr {
            id: 0, ty: result_ty,
            kind: TypedExprKind::Block(vec![decl(&k_name, *index), decl(&v_name, v), cond]),
        }, span))
    }
}
