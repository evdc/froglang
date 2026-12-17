use crate::frontend::{expression::{AnnotationDeclExpr, AnnotationUse, DataDeclExpr, Expression, FieldDecl, ImportExpr, ImportKind, ImplDeclExpr, MatchArm, MatchExpr, Mutability, Parameter, Pattern, TraitDeclExpr, TraitMemberDecl, TypeParam, VariantDecl}, parser::{ParseError, ParseResult, Parser, Precedence}, tokens::{Span, Spanned, StrPart, Token}, type_expr::TypeExpr};

/// Result of parsing a type annotation. Parallel to `ParseResult`, but over
/// the type grammar (`crate::frontend::type_expr`) rather than `Expression`.
pub type TypeParseResult = Result<Spanned<TypeExpr>, Spanned<ParseError>>;

pub type PrefixFnType = fn(&mut Parser, Spanned<Token>) -> ParseResult;
pub type InfixFnType = fn(&mut Parser, Spanned<Token>, Spanned<Expression>, Precedence) -> ParseResult;

#[derive(Debug)]
pub struct ParseRule {
    /// `None` if this token cannot start an expression (a statement
    /// separator, a closing delimiter, EOF, or a keyword like `else`/`then`
    /// that only means something inside an enclosing construct).
    pub prefix: Option<PrefixFnType>,
    pub infix: InfixFnType,
    pub precedence: Precedence
}

pub struct Grammar { }

impl Grammar {
    pub fn prefix_error(_parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        Err(Spanned::new(ParseError::ExpectedExpression, token.span.start, token.span.end))
    }

    pub fn infix_error(_parser: &mut Parser, token: Spanned<Token>, _left: Spanned<Expression>, _precedence: Precedence) -> ParseResult {
        Err(Spanned::new(ParseError::ExpectedOperator, token.span.start, token.span.end))
    }

    pub fn literal(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        // a literal expression has the same span as its token
        let is_name = matches!(token.item, Token::Identifier(_));
        let lit = token.map(Expression::literal);
        if is_name { Self::try_type_args(parser, lit) } else { Ok(lit) }
    }

    /// `f<A, B>(...)` — explicit type arguments on a callee
    /// (`plans/COMPTIME.md` §8). `<` after a name is ambiguous with
    /// less-than, so this is speculative: it commits only when a complete
    /// `<types>` is followed directly by `(`, and otherwise rolls back and
    /// leaves `<` to the comparison operator. To keep `[a < b, c > (a)]`
    /// and `f(x < y, z > (w))` comparisons, both brackets must be written
    /// tight: no whitespace between the name and `<`, nor between `>` and `(`.
    fn try_type_args(parser: &mut Parser, callee: Spanned<Expression>) -> ParseResult {
        if !parser.check(&Token::Lt) { return Ok(callee); }
        if parser.current_token.span.start != callee.span.end { return Ok(callee); }
        let snapshot = parser.snapshot();
        let attempt = (|| -> Result<(Vec<Spanned<TypeExpr>>, Span), Spanned<ParseError>> {
            parser.advance()?;
            let mut args = vec![Self::type_expr(parser)?];
            while parser.check(&Token::Comma) {
                parser.advance()?;
                args.push(Self::type_expr(parser)?);
            }
            let close = Self::expect_close_angle(parser)?;
            if !parser.check(&Token::LeftParen) || parser.current_starts_joined_line()
                || parser.current_token.span.start != close.end {
                return Err(Spanned::from(ParseError::ExpectedExpression, close));
            }
            Ok((args, close))
        })();
        match attempt {
            Ok((args, close)) => Ok(Spanned::from(
                Expression::TypeArgs { target: Box::new(callee.clone()), args },
                callee.span.merge(close),
            )),
            Err(_) => { parser.restore(snapshot); Ok(callee) }
        }
    }

    /// `#name` in expression position — an annotation reference
    /// (`f.has(#primary_key)`), never a value. `plans/COMPTIME.md` §4.
    pub fn annotation_ref(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let (name, span) = Self::dotted_name(parser)?;
        Ok(Spanned::from(Expression::AnnotationRef(name), token.span.merge(span)))
    }

    /// `"a ${x} b"` — an interpolated string literal, which the lexer has
    /// already split into pieces (`StrPart`). Each `${...}` piece is parsed
    /// here, by re-entering the parser on its source: interpolation adds no
    /// expression grammar of its own, so anything legal in an expression is
    /// legal in a `${}`, including a nested interpolated string.
    ///
    /// Literal pieces become ordinary string literals, so `Expression::Interp`
    /// is a uniform list of expressions and the type checker's only job is
    /// deciding how each one becomes text.
    pub fn interp_string(_parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let span = token.span;
        let Token::InterpString(parts) = token.item else {
            unreachable!("Grammar::interp_string is only reachable from Token::InterpString")
        };
        let mut exprs = Vec::with_capacity(parts.len());
        for part in parts {
            exprs.push(match part {
                StrPart::Lit(s) => Spanned::from(Expression::literal(Token::String(s)), span),
                StrPart::Expr { src, start } => Parser::fragment(&src, start)?,
            });
        }
        Ok(Spanned::from(Expression::Interp(exprs), span))
    }

    pub fn unary(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let expr: Spanned<Expression> = parser.expression(Precedence::Unary)?;
        Ok(Spanned {
            span: token.span.merge(expr.span),
            item: Expression::unary(token.item, expr)
        })
    }

    pub fn binary(parser: &mut Parser, token: Spanned<Token>, left: Spanned<Expression>, precedence: Precedence) -> ParseResult {
        // Line joining, outside brackets: an expression cannot end in a
        // binary operator, so a newline after one continues the line.
        // (Inside `(`/`[` the lexer never emits the newline at all.)
        parser.skip_newlines();
        let right = parser.expression(precedence.next())?;
        Ok(Spanned {
            span: left.span.merge(right.span),
            item: Expression::binary(token.item, left, right)
        })
    }

    /// `x not in y` — the mirror of `x in y` (see `Token::In`'s infix
    /// rule), parsed by `Token::Not` seeing a trailing `in` in infix
    /// position. Desugars to `not (x in y)` rather than inventing a
    /// `NotIn` AST/token, so typeck and codegen need no changes beyond
    /// what `in` and `not` already handle individually.
    pub fn not_in(parser: &mut Parser, token: Spanned<Token>, left: Spanned<Expression>, precedence: Precedence) -> ParseResult {
        parser.consume(Token::In)?;
        parser.skip_newlines();  // required delimiter — see `arrow_func`
        let right = parser.expression(precedence.next())?;
        let in_expr = Spanned {
            span: left.span.merge(right.span),
            item: Expression::binary(Token::In, left, right)
        };
        Ok(Spanned {
            span: token.span.merge(in_expr.span),
            item: Expression::unary(Token::Not, in_expr)
        })
    }

    /// `let name = expr` / `mut name = expr` — a fresh declaration. Which
    /// keyword introduced this call decides the binding's `Mutability`
    /// (`token.item` is `Token::Let` or `Token::Mut`; see `MUTABILITY.md`).
    /// Continue parsing a declaration whose leading keyword (`token`) and
    /// name have already been consumed: an optional `: Type`, `=`, then an
    /// expression. Shared by `let_binding` (which always takes this path)
    /// and `mut_prefix` (which takes it only once it's seen this *is* a
    /// declaration, not a call-argument mutation marker).
    fn finish_declaration(parser: &mut Parser, token: &Spanned<Token>, name: Spanned<Token>, mutability: Mutability) -> ParseResult {
        let ty = if parser.check(&Token::Colon) {
            parser.advance()?;
            Some(Self::type_expr(parser)?)
        } else { None };
        parser.consume(Token::Assign)?;
        parser.skip_newlines();

        let expr: Spanned<Expression> = parser.expression(Precedence::Assign)?;
        Ok(Spanned {
            span: token.span.merge(expr.span),
            item: Expression::assign(
                name.map(Expression::literal),
                ty,
                expr,
                Some(mutability))
        })
    }

    /// `const NAME = expr` / `const NAME: T = expr` — `plans/COMPTIME.md`
    /// §3. Same shape as `let`; `TypeChecker` evaluates the value at
    /// compile time and inlines it at every reference.
    ///
    /// Also `const if C then A else B` and `const for x in E do body`
    /// (§3's expansion forms), which reuse the ordinary `if`/`for`
    /// grammar. An `else if` chained onto a `const if` is const too.
    pub fn const_prefix(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        if parser.check(&Token::If) {
            let if_tok = parser.advance()?;
            let parsed = Self::conditional(parser, if_tok)?;
            return Ok(Spanned::from(Self::make_const_if(parsed.item), token.span.merge(parsed.span)));
        }
        if parser.check(&Token::For) {
            let for_tok = parser.advance()?;
            let parsed = Self::for_expr(parser, for_tok)?;
            let Expression::ForLoop(fl) = parsed.item else { unreachable!("for_expr builds a ForLoop") };
            return Ok(Spanned::from(Expression::ConstFor(fl), token.span.merge(parsed.span)));
        }
        let name = parser.identifier()?;
        Self::finish_declaration(parser, &token, name, Mutability::Const)
    }

    fn make_const_if(e: Expression) -> Expression {
        match e {
            Expression::Conditional(mut c) => {
                if let Some(fb) = c.false_branch.take() {
                    let span = fb.span;
                    c.false_branch = Some(Box::new(match fb.item {
                        inner @ Expression::Conditional(_) => Spanned::from(Self::make_const_if(inner), span),
                        other => Spanned::from(other, span),
                    }));
                }
                Expression::ConstIf(c)
            }
            other => other,
        }
    }

    pub fn let_binding(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        // later(?) add destructuring assignment here
        let name = parser.identifier()?;
        Self::finish_declaration(parser, &token, name, Mutability::Immutable)
    }

    /// `mut name = expr` (a declaration) or `mut place` (marks the target
    /// of a `mut` parameter at a call site, `bump(mut a)` /
    /// `push(mut b.items, v)`) — see `MUTABILITY.md`. Disambiguated by what
    /// follows the identifier: `:` or `=` continues exactly like
    /// `let_binding`; anything else (`,`, `)`, a statement separator) means
    /// this is the call-argument form.
    ///
    /// That form takes a *place* — the same `.field` / `[index]` chain
    /// rooted at an identifier that an assignment target may be
    /// (`is_assignable_place`), parsed at `Precedence::Call` so the chain
    /// is picked up but the `,` or `)` ending the argument is not.
    /// Stage 8 widened this from a bare identifier; before it, the two
    /// mutations disagreed about what a root was, so `b.items[0] = v` was
    /// accepted while `push(mut b.items, v)` was a parse-level dead end.
    pub fn mut_prefix(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let name = parser.identifier()?;
        if parser.check(&Token::Colon) || parser.check(&Token::Assign) {
            return Self::finish_declaration(parser, &token, name, Mutability::Mutable);
        }
        let target = parser.continue_expression(name.map(Expression::literal), Precedence::Call)?;
        if !Self::is_assignable_place(&target.item) {
            return Err(target.to(ParseError::InvalidAssignmentTarget));
        }
        Ok(Spanned {
            span: token.span.merge(target.span),
            item: Expression::mut_arg(target),
        })
    }

    /// Valid targets: a bare identifier (`x = ...`), or a chain of `.field`
    /// and `[index]` steps rooted at one (`a.b.c = ...`, `xs[0] = ...`,
    /// `o.xs[0].f = ...`) — a *place*, in `MUTABILITY.md`'s terms. A
    /// non-identifier root (`foo().x = ...`) is rejected here; how many
    /// `[index]` steps a place may contain (today: at most one) is a
    /// semantic rule enforced by `TypeChecker::lower_assign`, not a
    /// syntactic one, so the parser accepts any depth and lets the checker
    /// give the precise error.
    fn is_assignable_place(expr: &Expression) -> bool {
        match expr {
            Expression::FieldAccess(fa) => Self::is_assignable_place(&fa.target.item),
            Expression::Index(idx) => Self::is_assignable_place(&idx.target.item),
            other => other.get_identifier().is_some(),
        }
    }

    pub fn assign(parser: &mut Parser, _token: Spanned<Token>, left: Spanned<Expression>, precedence: Precedence) -> ParseResult {
        if !Self::is_assignable_place(&left.item) {
            return Err(left.to(ParseError::InvalidAssignmentTarget));
        }
        let right = parser.expression(precedence)?;
        Ok(Spanned {
            span: left.span.merge(right.span),
            // `decl: None` — this is a plain `target = value`, resolved
            // by `TypeChecker::lower_assign` against an existing binding
            // rather than introducing one.
            item: Expression::assign(left, None, right, None)
        })
    }

    /// `(expr)` — an ordinary parenthesised group — or `(a, b, ...)`, which
    /// is only ever a lambda's parameter list (see `paren_params`).
    ///
    /// Newlines are insignificant between the parens, for the reason
    /// `Parser::expression_list` gives for `[...]` and call arguments: the
    /// terminator is unambiguous, so nothing in here could be mistaken for
    /// the start of a new statement. The lexer's line-joining rule
    /// (`Lexer::brackets`) now drops newlines inside parens altogether, so
    /// these `skip_newlines` calls only matter for a parser built some
    /// other way; they are kept as harmless belt-and-braces.
    pub fn grouping(parser: &mut Parser, t: Spanned<Token>) -> ParseResult {
        // Reset around a nested `(...)` group — see `Parser::colon_suppressed`'s
        // doc comment — so `["a": (x: Int)]` still parses `(x: Int)` as
        // type ascription rather than inheriting a `[...]` literal's
        // suppression.
        parser.with_colon_suppressed(false, move |parser| {
            parser.skip_newlines();
            // `()` is not an expression at all — the only thing it can be is a
            // zero-parameter lambda's parameter list, so `paren_params` demands
            // the `->` that makes it one.
            if parser.check(&Token::RightParen) {
                let closing = parser.advance()?;
                return Self::paren_params(parser, t, Vec::new(), closing);
            }

            let first = parser.expression(Precedence::Assign)?;
            parser.skip_newlines();
            if !parser.check(&Token::Comma) {
                parser.consume(Token::RightParen)?;
                return Ok(first);
            }

            let mut items = vec![first];
            while parser.check(&Token::Comma) {
                parser.advance()?;
                parser.skip_newlines();
                // A trailing comma, as `expression_list` allows for `[...]`.
                if parser.check(&Token::RightParen) { break; }
                items.push(parser.expression(Precedence::Assign)?);
                parser.skip_newlines();
            }
            let closing = parser.consume(Token::RightParen)?;
            Self::paren_params(parser, t, items, closing)
        })
    }

    /// The `(a, b, ...)` on the left of a `->`: a lambda's parameter list,
    /// handed on as an `Expression::Tuple` for `Grammar::arrow_func` to turn
    /// into `Parameter`s (it already has that branch — this is what was
    /// missing on the way in, so the `(x, y) -> x + y` the README documents
    /// used to fail with "expected `)`, found `,`").
    ///
    /// The `->` is *required* here rather than optional. `Expression::Tuple`
    /// is also the list literal's node, so letting one escape without an
    /// arrow would quietly make `(1, 2)` a synonym for `[1, 2]`; froglang
    /// has no tuple values, and the error says so — the same wording
    /// `Grammar::type_atom` uses for the type-level version.
    fn paren_params(
        parser: &mut Parser,
        open: Spanned<Token>,
        items: Vec<Spanned<Expression>>,
        closing: Spanned<Token>,
    ) -> ParseResult {
        if !parser.check(&Token::Arrow) {
            return Err(Spanned::new(
                ParseError::Other(
                    "Expected `->` after a parenthesised parameter list — tuple values are not supported".to_string()
                ),
                open.span.start, closing.span.end,
            ));
        }
        Ok(Spanned::new(Expression::Tuple(items), open.span.start, closing.span.end))
    }

    pub fn block_expr(parser: &mut Parser, t: Spanned<Token>) -> ParseResult {
        // Reset around a nested `{...}` block — see `Grammar::grouping`'s
        // comment on the same thing.
        parser.with_colon_suppressed(false, move |parser| {
        let mut stmts = vec![];
        // skip leading blank lines / semicolons
        while parser.check(&Token::Newline) || parser.check(&Token::Semicolon) {
            let _ = parser.advance();
        }
        while !parser.check(&Token::RightBrace) && !parser.check(&Token::EOF) {
            // Both halves of `plans/DATA.md` Stage 6's attachment rule,
            // exactly as `Parser::block`/`Parser::statement` apply them at
            // the top level: a leading `#ann` run forward-attaches to the
            // statement that follows, a same-line trailing run
            // backward-attaches to the one just parsed. `#` has no
            // expression-prefix rule of its own, so without peeling it off
            // here it is a hard parse error anywhere inside `{ }`.
            let leading = Self::leading_annotations(parser)?;
            let expr = parser.expression(Precedence::Assign)?;
            let trailing = Self::trailing_annotations(parser)?;
            stmts.push(Expression::decorate(leading, Expression::decorate(trailing, expr)));
            // stop if we see `}` next
            if parser.check(&Token::RightBrace) || parser.check(&Token::EOF) { break; }
            // require at least one separator (newline or `;`)
            if !parser.check(&Token::Newline) && !parser.check(&Token::Semicolon) {
                return Err(parser.current_token.clone()
                    .map(|t| ParseError::ExpectedButFound(Token::Newline, t)));
            }
            // consume all consecutive separators
            while parser.check(&Token::Newline) || parser.check(&Token::Semicolon) {
                let _ = parser.advance();
            }
        }
        let closing = parser.consume(Token::RightBrace)?;
        if stmts.is_empty() {
            return Err(Spanned::new(ParseError::ExpectedExpression, t.span.start, closing.span.end));
        }
        // A lone statement is normally handed back unwrapped — `{ e }` and
        // `e` mean the same thing. A *decorated* one can't be: its
        // `Decorated` wrapper is only ever stripped by
        // `TypeChecker::collect_annotations`, which runs over a
        // block's statement list, so unwrapping here would let it escape
        // into expression position, where nothing knows what to do with it.
        //
        // A lone `let`/`mut` is not handed back either: the braces are what
        // end its scope, so `{ mut n = 10 }` must not redeclare an outer `n`.
        let lone_declaration = matches!(&stmts[0].item, Expression::Assign(a) if a.decl.is_some());
        if stmts.len() == 1 && !lone_declaration && !matches!(stmts[0].item, Expression::Decorated(_)) {
            Ok(stmts.into_iter().next().unwrap())
        } else {
            Ok(Spanned { span: t.span.merge(closing.span), item: Expression::Block(stmts) })
        }
        })
    }

    pub fn conditional(parser: &mut Parser, t: Spanned<Token>) -> ParseResult {
        // TODO: we have the opportunity to map each ? to a more specific error here
        // e.g. "Missing conditional expression after `if`"
        let cond = parser.expression(Precedence::Assign)?;
        parser.skip_newlines();
        parser.consume(Token::Then)?;
        parser.skip_newlines();
        let true_branch = parser.expression(Precedence::Assign)?;
        // A newline after the true branch is ambiguous: it either continues
        // this `if` onto a line starting with `else`, or it ends an
        // `else`-less one and is the *statement separator* the enclosing
        // block is about to require. Skipping it unconditionally resolved
        // that the wrong way — `if c then f()` parsed only as the very last
        // expression in a file, and anywhere else swallowed the separator
        // and then choked on the next statement ("expected an operator").
        // `peek_past_newlines_is` commits to the skip only when an `else`
        // really does follow, and otherwise rolls back onto the newline.
        let false_branch = if parser.peek_past_newlines_is(&Token::Else) {
            parser.consume(Token::Else).unwrap(); // just checked it
            parser.skip_newlines();
            Some(parser.expression(Precedence::Assign)?)
        } else {
            None
        };
        let end = match &false_branch {
            Some(expr) => expr.span.end,
            None => true_branch.span.end
        };

        Ok(Spanned::new(
            Expression::conditional(cond, true_branch, false_branch),
            t.span.start,
            end
        ))
    }

    /// Parse a named function declaration: `func name(p1: T1, p2: T2, ...): RetType = body`
    /// Desugars to an assignment: `name = (p1, p2, ...) -> body`
    pub fn func_decl(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let (name_tok, type_params, params, return_type) = Self::func_signature(parser)?;

        parser.consume(Token::Assign)?;
        parser.skip_newlines();
        let body = parser.expression(Precedence::Assign)?;
        let body_span = body.span;

        let func_expr = Spanned::from(
            Expression::generic_function(params, body, return_type, type_params),
            body_span,
        );
        let name_expr = name_tok.map(Expression::literal);

        Ok(Spanned {
            span: token.span.merge(body_span),
            // A named `func` declaration binds like `let` — immutable, not
            // reassignable — matching an ordinary `let f = x -> ...`.
            item: Expression::assign(name_expr, None, func_expr, Some(Mutability::Immutable)),
        })
    }

    /// Everything of a `func` declaration up to (but not including) its
    /// `= body`: the name, the parenthesized parameter list, and the
    /// optional `: ReturnType`.
    ///
    /// Split out for `trait_decl`, whose members are exactly this with the
    /// body made optional (`TRAITS.md` Stage 5) — a member signature and a
    /// function declaration must not be allowed to drift apart in what they
    /// accept, since an impl's members are parsed by `func_decl` and checked
    /// against signatures parsed here.
    fn func_signature(parser: &mut Parser)
        -> Result<(Spanned<Token>, Vec<TypeParam>, Vec<Parameter>, Option<Spanned<TypeExpr>>), Spanned<ParseError>>
    {
        let name_tok = parser.identifier()?;
        // `func max<T: Ord>(...)` — binders sit between the name and the
        // parameter list, where nothing else can start, so no ambiguity.
        let type_params = if parser.check(&Token::Lt) {
            Self::type_param_list(parser)?.0
        } else {
            Vec::new()
        };
        parser.consume(Token::LeftParen)?;

        let mut params = Vec::new();
        // Newlines are insignificant inside the parens, exactly as they are
        // in a *call's* argument list (`Parser::expression_list`): the `)`
        // is an unambiguous terminator, so a wrapped declaration
        // (`func f(\n  a: Int,\n  b: Int\n): T`) reads the same as a wrapped
        // call. Only the declaration side was missing it.
        parser.skip_newlines();
        while !parser.check(&Token::RightParen) && !parser.check(&Token::EOF) {
            // `#a x: Int` — leading parameter annotations
            // (`plans/COMPTIME.md` §5). Newlines are insignificant inside
            // the parens, so one per line reads the same.
            let mut annotations = Self::leading_annotations(parser)?;
            // `mut name: T` — see `MUTABILITY.md`. `mut` binds the
            // parameter, not the type, matching a `mut`
            // declaration one level up.
            let mutable = if parser.check(&Token::Mut) {
                parser.advance()?;
                true
            } else {
                false
            };
            let param_tok = parser.identifier()?;
            let param_name = match &param_tok.item {
                Token::Identifier(s) => s.clone(),
                _ => unreachable!(),
            };
            let ty = if parser.check(&Token::Colon) {
                parser.advance()?;
                Some(Self::type_expr(parser)?)
            } else {
                None
            };
            annotations.extend(Self::trailing_annotations(parser)?);
            params.push(Parameter { name: param_name, ty, mutable, annotations });
            parser.skip_newlines();
            if parser.check(&Token::Comma) {
                parser.advance()?;
                parser.skip_newlines();
            }
        }
        parser.consume(Token::RightParen)?;

        let return_type = if parser.check(&Token::Colon) {
            parser.advance()?;
            Some(Self::type_expr(parser)?)
        } else {
            None
        };

        Ok((name_tok, type_params, params, return_type))
    }

    /// `trait Name { func a(s: Self): T ... }` — `TRAITS.md` Stage 5.
    ///
    /// The brace block is optional: `trait Marker` and `trait Marker { }`
    /// both declare a member-less marker, which is the shape `Error` and
    /// `Linear` have and the one most user traits start as. Unlike
    /// `block_expr`, an empty body is legal here for exactly that reason.
    ///
    /// Members are signatures, optionally with `= default_body`. Nothing but
    /// `func` may appear in the block — a trait is an interface, not a
    /// namespace for constants.
    pub fn trait_decl(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let name_tok = parser.identifier()?;
        let name = match &name_tok.item {
            Token::Identifier(s) => s.clone(),
            _ => unreachable!(),
        };
        let mut end = name_tok.span;

        // `trait Iterable<Item> { ... }` — a trait-level binder, parsed the
        // same way `data Name<A, B>`'s is (`RANGES.md` Stage 2). Distinct
        // from a member's own per-member binder list, which `func_signature`
        // rejects below — `Item` here is scoped once for the whole trait,
        // referenced by members as an already-bound name.
        let type_params = if parser.check(&Token::Lt) {
            let (params, closing) = Self::type_param_list(parser)?;
            end = closing;
            params
        } else {
            Vec::new()
        };

        let mut members = Vec::new();
        if parser.check(&Token::LeftBrace) {
            parser.advance()?;
            parser.skip_newlines_and_semicolons();
            while !parser.check(&Token::RightBrace) && !parser.check(&Token::EOF) {
                parser.consume(Token::Func)?;
                let (member_tok, member_binders, params, return_type) = Self::func_signature(parser)?;
                if !member_binders.is_empty() {
                    // A member is already generic over `Self`; a second
                    // binder would need per-member schemes that nothing
                    // downstream carries yet.
                    return Err(member_tok.map(|t| ParseError::ExpectedButFound(Token::LeftParen, t)));
                }
                let member_name = match &member_tok.item {
                    Token::Identifier(s) => s.clone(),
                    _ => unreachable!(),
                };
                let default = if parser.check(&Token::Assign) {
                    parser.advance()?;
                    parser.skip_newlines();
                    Some(Box::new(parser.expression(Precedence::Assign)?))
                } else {
                    None
                };
                members.push(TraitMemberDecl { name: member_name, params, return_type, default });
                parser.skip_newlines_and_semicolons();
            }
            end = parser.consume(Token::RightBrace)?.span;
        }

        Ok(Spanned {
            span: token.span.merge(end),
            item: Expression::TraitDecl(TraitDeclExpr { name, type_params, members }),
        })
    }

    /// `return`, or `return expr`. Whether a value follows is decided by
    /// asking the grammar table itself: if the next token has no prefix
    /// rule (can't start an expression — a statement separator, a closing
    /// delimiter, EOF, or a keyword like `else`/`then` that only means
    /// something as part of an enclosing construct), this is a bare
    /// `return`. This is more robust than a hand-maintained token list —
    /// every keyword that can legally follow a value-less `return` for the
    /// same reason (`if c then return else 0`, `return }`) is covered
    /// automatically, with no risk of the list drifting as tokens are added.
    pub fn return_expr(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let has_value = Self::get_parse_rule(&parser.current_token).prefix.is_some();
        if has_value {
            let value = parser.expression(Precedence::Assign)?;
            let span = token.span.merge(value.span);
            Ok(Spanned { span, item: Expression::return_value(Some(value)) })
        } else {
            Ok(Spanned { span: token.span, item: Expression::return_value(None) })
        }
    }

    pub fn arrow_func(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        let params = match &left.item {
            // `f : Int -> Int` — the annotation absorbed `f : Int`, now `->` fires with
            // `Annotated(f, Int)` as the left-hand side. Tell the user to add parens.
            Expression::Annotated(_) => {
                return Err(left.to(ParseError::FunctionTypeNeedsParens))
            },
            Expression::Literal(lit) => {
                match &lit.token {
                    Token::Identifier(name) => vec![name],
                    _ => {
                        let msg = format!("Expected identifier for argument, got {}", left.item);
                        return Err(left.to(ParseError::Other(msg)))
                    }
                }
            },
            Expression::Tuple(args) => {
                let mut res = vec![];
                for arg in args {
                    if let Expression::Literal(lit) = &arg.item {
                        match &lit.token {
                            Token::Identifier(name) => res.push(name),
                            _ => {
                                let msg = format!("Expected identifier for argument, got {}", lit.token);
                                return Err(Spanned::from(ParseError::Other(msg), arg.span))
                            }
                        }
                    } else {
                        let msg = format!("Expected identifier for argument, got {}", arg.item);
                        return Err(Spanned::from(ParseError::Other(msg), arg.span))
                    }
                }
                res
            },
            _ => {
                let msg = format!("Expected identifier for argument, got {}", left.item);
                return Err(left.to(ParseError::Other(msg)))
            }
        };
        let params = params.iter().map(|name| Parameter { name: name.to_string(), ty: None, mutable: false, annotations: Vec::new() }).collect();
        // `->` is a *required* delimiter: an expression must follow it, so a
        // newline here can never mean "the statement ended" and is always a
        // continuation. Same rule as `=`, `then`, `else` and `is`, which
        // already skipped; `->`, `do`, `in`, `catch` and `provides` were
        // simply overlooked. (Contrast a newline mid-expression — after a
        // binary operator, say — which really is ambiguous and still ends
        // the statement.)
        parser.skip_newlines();
        let body = parser.expression(Precedence::Assign)?;
        Ok(Spanned { 
            span: left.span.merge(body.span), 
            item: Expression::function(params, body)
        })
    }

    /// `with Arena { body }`: the only `with` form so far. The body must be a
    /// `{ }` block, so the region's extent is always visible in the source.
    pub fn with_expr(parser: &mut Parser, t: Spanned<Token>) -> ParseResult {
        let kind = parser.identifier()?;
        if kind.item != Token::Identifier("Arena".to_string()) {
            let msg = format!("unknown `with` form `{}`: only `with Arena {{ ... }}` exists", kind.item);
            return Err(kind.to(ParseError::Other(msg)));
        }
        if !parser.check(&Token::LeftBrace) {
            let found = parser.current_token.clone();
            return Err(found.map(|f| ParseError::ExpectedButFound(Token::LeftBrace, f)));
        }
        let body = parser.expression(Precedence::Assign)?;
        Ok(Spanned { span: t.span.merge(body.span), item: Expression::Arena(Box::new(body)) })
    }

    /// `e?` — postfix, no right operand to parse (mirrors `call`/`index`'s
    /// shape but consumes nothing further). See `TypeChecker::lower_try`.
    pub fn postfix_try(_parser: &mut Parser, t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        Ok(Spanned { span: left.span.merge(t.span), item: Expression::Try(Box::new(left)) })
    }

    /// `e!` — postfix, see `postfix_try` above and `TypeChecker::lower_unwrap`.
    pub fn postfix_unwrap(_parser: &mut Parser, t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        Ok(Spanned { span: left.span.merge(t.span), item: Expression::Unwrap(Box::new(left)) })
    }

    /// `value catch handler`. The handler is parsed at `Precedence::Assign`
    /// (not the incoming `catch`-relative precedence) specifically so a
    /// `[e] -> body` lambda handler — whose own `->` sits at `Precedence::Assign`
    /// — parses its body fully, the same way `let`'s value and `->`'s own
    /// body do (`let_binding`, `arrow_func`).
    pub fn catch_expr(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        parser.skip_newlines();  // required delimiter — see `arrow_func`
        let handler = parser.expression(Precedence::Assign)?;
        Ok(Spanned {
            span: left.span.merge(handler.span),
            item: Expression::Catch { value: Box::new(left), handler: Box::new(handler) }
        })
    }

    pub fn type_annotation(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, _p: Precedence) -> ParseResult {
        // Parse the type expression at TypeAnnotation precedence (one level above Assign).
        // This prevents `->` (Assign precedence) from firing here, so `f : Int -> Int`
        // is a parse error — the user must parenthesise: `f : (Int -> Int)`.
        // Parenthesised types work because `(` triggers grouping, which parses its
        // interior at Assign level where `->` fires normally.
        let ty = Self::type_expr(parser)?;
        Ok(Spanned { span: left.span.merge(ty.span), item: Expression::annotated(left, ty) })
    }

    // ── The type grammar ────────────────────────────────────────────────
    //
    // Types get their own hand-written recursive-descent parser rather than
    // riding the expression parse-rule table. Two reasons: a type is not an
    // expression (`|` means union here and nothing at all there), and the
    // annotation sites that need it most — `func` params, `func` return
    // types, `data` fields — never called `Parser::expression` in the first
    // place, they called `Parser::identifier` and accepted exactly one token.
    //
    // Loosest to tightest: union (`|`), postfix (`?`), atom (name, `Name(..)`
    // application, or a parenthesised group / function type).

    /// The entry point every annotation site uses. Rejects a trailing bare
    /// `->` so `f: Int -> Int` still reports `FunctionTypeNeedsParens`
    /// rather than silently annotating `f` as `Int`.
    pub fn type_expr(parser: &mut Parser) -> TypeParseResult {
        let ty = Self::type_union(parser)?;
        if parser.check(&Token::Arrow) {
            return Err(ty.to(ParseError::FunctionTypeNeedsParens));
        }
        Ok(ty)
    }

    /// `A | B | C`. A newline is allowed after each `|` so a long union can
    /// be written with trailing pipes, matching how `data ... is ...` already
    /// permits multi-line variant lists.
    fn type_union(parser: &mut Parser) -> TypeParseResult {
        let first = Self::type_postfix(parser)?;
        if !parser.check(&Token::Pipe) {
            return Ok(first);
        }
        let mut members = vec![first];
        while parser.check(&Token::Pipe) {
            parser.advance()?;
            parser.skip_newlines();
            members.push(Self::type_postfix(parser)?);
        }
        let span = members[0].span.merge(members[members.len() - 1].span);
        Ok(Spanned::from(TypeExpr::Union(members), span))
    }

    /// `T?`, `T??` (idempotent, but parsed rather than rejected here — the
    /// flattening is `normalize`'s job).
    fn type_postfix(parser: &mut Parser) -> TypeParseResult {
        let mut ty = Self::type_atom(parser)?;
        while parser.check(&Token::Question) {
            let q = parser.advance()?;
            let span = ty.span.merge(q.span);
            ty = Spanned::from(TypeExpr::Optional(Box::new(ty)), span);
        }
        Ok(ty)
    }

    /// Everything to the right of an `->` inside a function type. `->` is
    /// right-associative, so `(Int -> Int -> Int)` is
    /// `Int -> (Int -> Int)` — a curried function, matching how the
    /// expression-level `->` already associated.
    fn type_arrow_tail(parser: &mut Parser) -> TypeParseResult {
        let first = Self::type_union(parser)?;
        if !parser.check(&Token::Arrow) {
            return Ok(first);
        }
        parser.advance()?;
        let rest = Self::type_arrow_tail(parser)?;
        let span = first.span.merge(rest.span);
        Ok(Spanned::from(TypeExpr::Func(vec![first], Box::new(rest)), span))
    }

    /// Consume a closing `>` for a `<...>` binder/type-argument list,
    /// special-casing the no-space hazard `X<Y>=5` — the lexer reads its
    /// last two characters as one `Token::GtEq`, not `Gt` followed by
    /// `Assign`, since it can't know at lex time that a `>` is closing a
    /// bracket rather than being a comparison operator. When the current
    /// token is `GtEq`, this splits it in place: the closing `>`'s span is
    /// returned, and `parser.current_token` is overwritten in-place to
    /// become the leftover `=` (as `Token::Assign`), covering exactly the
    /// second character's span, so whoever parses next sees it as an
    /// ordinary token. `X<Y> = ...` (with a space) never hits this path —
    /// it already lexes as separate `Gt`/`Assign` tokens.
    fn expect_close_angle(parser: &mut Parser) -> Result<Span, Spanned<ParseError>> {
        if parser.check(&Token::Gt) {
            let t = parser.consume(Token::Gt)?;
            return Ok(t.span);
        }
        if parser.check(&Token::GtEq) {
            let old = parser.current_token.span;
            let split = crate::frontend::tokens::Position { line: old.start.line, col: old.start.col + 1 };
            let gt_span = Span { start: old.start, end: split };
            parser.current_token = Spanned { span: Span { start: split, end: old.end }, item: Token::Assign };
            return Ok(gt_span);
        }
        parser.consume(Token::Gt).map(|t| t.span)
    }

    /// `<A, B>` — a `data` declaration's type-parameter binder list, bare
    /// names only (no bounds syntax yet, e.g. `<T: Ord>` — a later stage
    /// per `TRAITS.md`'s "Bounds" section). Assumes the opening `<` has not
    /// yet been consumed; returns the names in declared order and the
    /// closing `>`'s span.
    fn type_param_list(parser: &mut Parser) -> Result<(Vec<TypeParam>, Span), Spanned<ParseError>> {
        parser.consume(Token::Lt)?;
        let mut params = Vec::new();
        loop {
            let tok = parser.identifier()?;
            let name = match &tok.item {
                Token::Identifier(s) => s.clone(),
                _ => unreachable!("Parser::identifier only returns Token::Identifier"),
            };
            // `T: Ord + Eq` — inline bounds, with `where` deliberately not
            // offered (`TRAITS.md` Part 4 keeps it as an overflow valve for
            // later, and nothing needs it yet).
            let mut bounds = Vec::new();
            if parser.check(&Token::Colon) {
                parser.advance()?;
                loop {
                    let b = parser.identifier()?;
                    match &b.item {
                        Token::Identifier(s) => bounds.push(s.clone()),
                        _ => unreachable!("Parser::identifier only returns Token::Identifier"),
                    }
                    if parser.check(&Token::Plus) { parser.advance()?; continue; }
                    break;
                }
            }
            params.push(TypeParam { name, bounds });
            if parser.check(&Token::Comma) {
                parser.advance()?;
                continue;
            }
            break;
        }
        let closing = Self::expect_close_angle(parser)?;
        Ok((params, closing))
    }

    /// `Name`, `Name<A, B>`, `(T)`, or `(A, B -> C)`.
    fn type_atom(parser: &mut Parser) -> TypeParseResult {
        if parser.check(&Token::LeftParen) {
            let open = parser.advance()?;
            let mut items = vec![Self::type_union(parser)?];
            while parser.check(&Token::Comma) {
                parser.advance()?;
                items.push(Self::type_union(parser)?);
            }
            if parser.check(&Token::Arrow) {
                parser.advance()?;
                let result = Self::type_arrow_tail(parser)?;
                let close = parser.consume(Token::RightParen)?;
                let span = open.span.merge(close.span);
                return Ok(Spanned::from(TypeExpr::Func(items, Box::new(result)), span));
            }
            let close = parser.consume(Token::RightParen)?;
            let span = open.span.merge(close.span);
            if items.len() != 1 {
                // `(Int, Str)` with no `->` — a tuple type, which doesn't
                // exist yet. Say so rather than silently dropping members.
                return Err(Spanned::from(
                    ParseError::Other("Expected `->` after a parenthesised parameter list — tuple types are not supported".to_string()),
                    span,
                ));
            }
            let inner = items.pop().expect("length checked above");
            // Re-span to include the parens, so a later error points at the
            // whole group rather than at its interior.
            return Ok(Spanned::from(inner.item, span));
        }

        let name_tok = parser.identifier()?;
        let mut name = match &name_tok.item {
            Token::Identifier(s) => s.clone(),
            _ => unreachable!("Parser::identifier only returns Token::Identifier"),
        };
        // Dotted names are kept as one string: `utils.Point` (a type reached
        // through a qualified import, collapsed by `frontend::modules` before
        // type checking) and, later, `Shape.Circle`. Resolution treats the
        // whole dotted string as the name.
        let mut name_span = name_tok.span;
        loop {
            if parser.check(&Token::Dot) {
                parser.advance()?;
                let part = parser.identifier()?;
                match &part.item {
                    Token::Identifier(s) => { name.push('.'); name.push_str(s); }
                    _ => unreachable!("Parser::identifier only returns Token::Identifier"),
                }
                name_span = name_span.merge(part.span);
            } else if parser.check(&Token::LeftBracket) && name.contains('.')
                && parser.current_token.span.start == name_span.end
            {
                // A compile-time descriptor path in a type position
                // (`plans/COMPTIME.md` §7): `g.params[0].type`. Only a
                // dotted name, with `[` touching it, so nothing that parsed
                // before changes meaning.
                parser.advance()?;
                let idx = parser.advance()?;
                let Token::Int(n) = idx.item else {
                    return Err(Spanned::from(ParseError::Other("expected an integer index in a type path, e.g. g.params[0].type".to_string()), idx.span));
                };
                let close = parser.consume(Token::RightBracket)?;
                name.push_str(&format!("[{}]", n));
                name_span = name_span.merge(close.span);
            } else {
                break;
            }
        }
        if parser.check(&Token::Lt) {
            parser.advance()?;
            let mut args = vec![Self::type_union(parser)?];
            while parser.check(&Token::Comma) {
                parser.advance()?;
                args.push(Self::type_union(parser)?);
            }
            let close_span = Self::expect_close_angle(parser)?;
            let span = name_span.merge(close_span);
            return Ok(Spanned::from(TypeExpr::Apply(name, args), span));
        }
        Ok(Spanned::from(TypeExpr::Name(name), name_span))
    }

    pub fn call(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        // Reset around call args — see `Grammar::grouping`'s comment on
        // the same thing, e.g. an ascribed argument inside a `[...]`
        // literal: `[f(x: Int)]`.
        parser.with_colon_suppressed(false, move |parser| {
            let args = parser.expression_list(&Token::Comma, &Token::RightParen);
            let closing = parser.consume(Token::RightParen)?;
            // Need to extend span by to include the closing paren
            Ok(Spanned { span: left.span.merge(closing.span), item: Expression::call(left, args) })
        })
    }

    pub fn index(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        // Parse each bound one level above `Range` precedence (where `..` is
        // registered) so a bare `..` here is left for us to see and handle
        // directly, rather than being swallowed by the generic `..` infix
        // rule (`Grammar::range`), which requires both operands.
        let start = if parser.check(&Token::DotDot) {
            None
        } else {
            Some(parser.expression(Precedence::Range.next())?)
        };

        if parser.check(&Token::DotDot) {
            parser.advance()?;
            let end = if parser.check(&Token::RightBracket) {
                None
            } else {
                Some(parser.expression(Precedence::Range.next())?)
            };
            let closing = parser.consume(Token::RightBracket)?;
            return Ok(Spanned {
                span: left.span.merge(closing.span),
                item: Expression::slice(left, start, end)
            });
        }

        let index = start.expect("no '..' seen, so the branch above must have parsed an index expression");
        let closing = parser.consume(Token::RightBracket)?;
        Ok(Spanned {
            span: left.span.merge(closing.span),
            item: Expression::index(left, index)
        })
    }

    /// `start..end` used as a standalone expression, e.g. `1..5`. Both
    /// operands are required here (unlike `target[start..end]` slicing,
    /// which allows either to be omitted — see `Grammar::index`) since an
    /// unbounded range has nothing to eagerly materialize into.
    pub fn range(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, precedence: Precedence) -> ParseResult {
        let right = parser.expression(precedence.next())?;
        Ok(Spanned {
            span: left.span.merge(right.span),
            item: Expression::range(left, right)
        })
    }

    /// `[...]` in prefix position: a list literal (`[1, 2, 3]`), a dict
    /// literal (`["a": 1, "b": 2]`, `[:]` empty), or a comprehension
    /// (`[for x in xs do ...]`).
    ///
    /// List vs dict is decided by whether a `:` follows the first
    /// element — both share this one entry point rather than a lookahead
    /// grammar split, since only after parsing the first element as an
    /// ordinary expression do we know which it is. `Parser::
    /// colon_suppressed` is what makes that parse stop cleanly at the
    /// `:` instead of `Grammar::type_annotation` swallowing it (see that
    /// field's doc comment) — active for this whole literal's element
    /// list, reset to `false` around any nested `(...)`/`{...}` group so
    /// `["a": (x: Int)]`-shaped ascription still works.
    pub fn tuple(parser: &mut Parser, t: Spanned<Token>) -> ParseResult {
        parser.with_colon_suppressed(true, move |parser| {
            // `[for x in xs ...]` is a list comprehension, not a list literal —
            // hand off to `for_expr` and wrap the result instead of falling
            // into the ordinary comma-separated element list below. Newlines
            // right after `[` are insignificant here (same as everywhere else
            // inside brackets, see `expression_list`), so skip them before the
            // `for` lookahead — otherwise `[\n for x in xs do ...]` silently
            // falls through to list-literal parsing instead of erroring or
            // being recognized as a comprehension.
            parser.skip_newlines();
            if parser.check(&Token::For) {
                let for_tok = parser.advance()?; // consume `for`
                let for_loop = Grammar::for_expr(parser, for_tok)?;
                parser.skip_newlines();
                let closing = parser.consume(Token::RightBracket)?;
                return Ok(Spanned {
                    span: t.span.merge(closing.span),
                    item: Expression::comprehension(for_loop)
                });
            }

            // `[:]` — the empty dict. Checked before the empty-list case
            // below since `[]` (no colon at all) means the empty list/tuple.
            if parser.check(&Token::Colon) {
                parser.advance()?; // consume `:`
                parser.skip_newlines();
                let closing = parser.consume(Token::RightBracket)?;
                return Ok(Spanned {
                    span: t.span.merge(closing.span),
                    item: Expression::dict_lit(Vec::new())
                });
            }

            if parser.check(&Token::RightBracket) {
                let closing = parser.advance()?;
                return Ok(Spanned { span: t.span.merge(closing.span), item: Expression::Tuple(Vec::new()) });
            }

            let first = parser.expression(Precedence::Assign)?;
            parser.skip_newlines();

            if parser.check(&Token::Colon) {
                parser.advance()?; // consume `:`
                parser.skip_newlines();
                let first_val = parser.expression(Precedence::Assign)?;
                let mut pairs = vec![(first, first_val)];
                parser.skip_newlines();
                while parser.check(&Token::Comma) {
                    parser.advance()?;
                    parser.skip_newlines();
                    if parser.check(&Token::RightBracket) { break; } // trailing comma
                    let k = parser.expression(Precedence::Assign)?;
                    parser.skip_newlines();
                    parser.consume(Token::Colon).map_err(|_| Spanned::new(
                        ParseError::Other(
                            "a Dict literal can't mix 'key: value' pairs with bare elements".to_string()
                        ),
                        k.span.start, k.span.end,
                    ))?;
                    parser.skip_newlines();
                    let v = parser.expression(Precedence::Assign)?;
                    pairs.push((k, v));
                    parser.skip_newlines();
                }
                let closing = parser.consume(Token::RightBracket)?;
                return Ok(Spanned {
                    span: t.span.merge(closing.span),
                    item: Expression::dict_lit(pairs)
                });
            }

            // Not a dict — an ordinary list/tuple literal, continuing from
            // `first`. `expression_list` can't be called directly since
            // `first` is already parsed; `continue_expression_list` picks up
            // its loop from there, preserving its per-element error recovery.
            //
            // n.b. a record expression [a=1, b=2, c=3] parses as a tuple of Assign expressions
            // but we can rewrite it into a record initializer in the compiler, if any of the exprs is an Assign
            // and, I suppose, error if we have a mix
            let exprs = parser.continue_expression_list(first, &Token::Comma, &Token::RightBracket);
            let closing = parser.consume(Token::RightBracket)?;
            Ok(Spanned {
                span: t.span.merge(closing.span),
                item: Expression::Tuple(exprs)
            })
        })
    }

    /// `for var in iterable (if cond)? do body`. Used both as a bare loop
    /// statement and (wrapped in `[...]`, see `Grammar::tuple`) as the body
    /// of a list comprehension. `do`, like `then` in `if`/`then`/`else`,
    /// is a required delimiter between the header and the body.
    pub fn for_expr(parser: &mut Parser, t: Spanned<Token>) -> ParseResult {
        // `t` (the `for` token) is already consumed by the time this runs —
        // both by the normal prefix-rule dispatch in `Parser::expression`,
        // and by `Grammar::tuple`'s special-cased call for `[for ...]`.
        let name_tok = parser.identifier()?;
        let var = match &name_tok.item {
            Token::Identifier(s) => s.clone(),
            _ => unreachable!(),
        };
        parser.consume(Token::In)?;
        parser.skip_newlines();  // required delimiter — see `arrow_func`
        let iterable = parser.expression(Precedence::Assign)?;
        let cond = if parser.check(&Token::If) {
            parser.advance()?;
            parser.skip_newlines();
            Some(parser.expression(Precedence::Assign)?)
        } else {
            None
        };
        // A newline *before* `do` is a continuation too — the header is
        // incomplete until `do` arrives, so there is nothing for the
        // newline to have ended. This is what lets a comprehension wrap:
        // `[for i in 0..3\n do i * 2]`.
        parser.skip_newlines();
        parser.consume(Token::Do)?;
        parser.skip_newlines();
        let body = parser.expression(Precedence::Assign)?;
        let body_span = body.span;
        Ok(Spanned {
            span: t.span.merge(body_span),
            item: Expression::for_loop(var, iterable, cond, body)
        })
    }

    /// `(name: Type, ...)` (named fields) or `(Type, ...)` (positional
    /// "tuple struct" fields, ERRORS.md's positional-args followup) —
    /// every field requires a type annotation (unlike function params,
    /// where it's optional). Shared by struct fields, enum common fields,
    /// and enum variant fields. Assumes the opening `(` has not yet been
    /// consumed; returns the field list and the closing paren's span.
    ///
    /// Which shape a given field is takes one token of lookahead past a
    /// leading identifier: `Foo(x: Int)`'s `x` is a field name (followed
    /// by `:`), but `Foo(Node)`'s `Node` is a bare type (not followed by
    /// `:`) — indistinguishable until that next token is seen, since a
    /// type name is itself an identifier. `Parser::snapshot`/`restore`
    /// resolves it: consume the identifier, check for `:`, and if it's
    /// absent, roll back and parse a type expression from scratch instead
    /// (needed for a positional field whose type is more than one token,
    /// e.g. `List[Int]` or `A | B`).
    ///
    /// A single field list must be all-named or all-positional — never
    /// mixed, per the same reasoning `Grammar::data_decl`'s positional
    /// story is built on: a field list's own calling convention (named
    /// args vs. positional args, see `TypeChecker::lower_record_args`)
    /// has to be unambiguous from the declaration alone.
    fn field_list(parser: &mut Parser) -> Result<(Vec<FieldDecl>, Span), Spanned<ParseError>> {
        parser.consume(Token::LeftParen)?;
        let mut fields = Vec::new();
        // Newlines insignificant inside the parens — see `func_signature`.
        parser.skip_newlines();
        while !parser.check(&Token::RightParen) && !parser.check(&Token::EOF) {
            // Leading `#ann` — own line(s), before the field it forward-
            // attaches to (`plans/DATA.md` Stage 6's attachment rule).
            let leading = Self::leading_annotations(parser)?;
            let snapshot = parser.snapshot();
            let name = if let Token::Identifier(s) = parser.current_token.item.clone() {
                parser.advance()?;
                if parser.check(&Token::Colon) {
                    parser.advance()?;
                    Some(s)
                } else {
                    parser.restore(snapshot);
                    None
                }
            } else {
                None
            };
            let ty = Self::type_expr(parser)?;
            let default = if parser.check(&Token::Assign) {
                // Reported before the `=` is consumed, and spanned on the
                // field's own type rather than `parser.current_token` —
                // the offending thing is the positional field, not the
                // value someone tried to give it a default of.
                if name.is_none() {
                    return Err(Spanned::from(
                        ParseError::Other("a positional field cannot have a default value — only a named field (`name: Type = default`) can".to_string()),
                        ty.span,
                    ));
                }
                parser.advance()?;
                Some(Box::new(parser.expression(Precedence::Assign)?))
            } else {
                None
            };
            // Trailing `#ann` — same line as the field just parsed
            // (backward attachment) — must be checked before the
            // separator/newline logic below consumes anything past it.
            let mut annotations = leading;
            annotations.extend(Self::trailing_annotations(parser)?);
            fields.push(FieldDecl { name, ty, default, annotations });
            parser.skip_newlines();
            if parser.check(&Token::Comma) {
                parser.advance()?;
                parser.skip_newlines();
            }
        }
        let closing = parser.consume(Token::RightParen)?;
        let named = fields.iter().filter(|f| f.name.is_some()).count();
        if named != 0 && named != fields.len() {
            return Err(Spanned::new(
                ParseError::Other("a field list must be all named (`x: T`) or all positional (`T`), not a mix".to_string()),
                closing.span.start, closing.span.end,
            ));
        }
        Ok((fields, closing.span))
    }

    /// `name` or `name.name.name` — an annotation's own declared name (which
    /// may be dotted, `db.model`) or a use site's. Kept as one `String`
    /// exactly the way a qualified enum variant name is (`grammar.rs`'s own
    /// precedent, see `resolve_variant_callee`) — annotations have no
    /// namespacing mechanism of their own, so a dot here is purely lexical.
    fn dotted_name(parser: &mut Parser) -> Result<(String, Span), Spanned<ParseError>> {
        let first = parser.identifier()?;
        let mut name = match &first.item { Token::Identifier(s) => s.clone(), _ => unreachable!() };
        let mut end = first.span;
        while parser.check(&Token::Dot) {
            parser.advance()?;
            let part = parser.identifier()?;
            name.push('.');
            match &part.item { Token::Identifier(s) => name.push_str(s), _ => unreachable!() };
            end = part.span;
        }
        Ok((name, first.span.merge(end)))
    }

    /// `#name`, `#name()`, or `#name(args)` — one annotation invocation.
    /// Assumes the `#` has not yet been consumed. `args` reuses the same
    /// comma-separated expression-list grammar a call's arguments do
    /// (`Grammar::call`), so `#json(name="x")`'s `name="x"` parses as an
    /// ordinary `Expression::Assign`, exactly like a struct constructor's
    /// named argument — `TypeChecker::validate_annotation_use` is what
    /// gives it its annotation-specific meaning.
    pub fn annotation_use(parser: &mut Parser) -> Result<Spanned<AnnotationUse>, Spanned<ParseError>> {
        let hash = parser.consume(Token::Hash)?;
        let (name, name_span) = Self::dotted_name(parser)?;
        let mut end = name_span;
        // An argument list must start on the annotation's own line: a `(` on
        // the next one (inside a field list, where the lexer emits no
        // `Newline`) begins whatever the annotation attaches to.
        let args = if parser.check(&Token::LeftParen) && !parser.current_starts_joined_line() {
            parser.advance()?;
            let args = parser.expression_list(&Token::Comma, &Token::RightParen);
            let closing = parser.consume(Token::RightParen)?;
            end = closing.span;
            args
        } else {
            Vec::new()
        };
        Ok(Spanned::from(AnnotationUse { name, args }, hash.span.merge(end)))
    }

    /// A run of `#ann` annotations, each on its own line, forward-attaching
    /// to whatever follows — the leading half of `plans/DATA.md` Stage 6's
    /// attachment rule. Returns an empty list (and leaves the parser
    /// untouched past any skipped blank lines) if the current token isn't
    /// `#`.
    pub fn leading_annotations(parser: &mut Parser) -> Result<Vec<AnnotationUse>, Spanned<ParseError>> {
        let mut anns = Vec::new();
        loop {
            parser.skip_newlines();
            if !parser.check(&Token::Hash) { break; }
            anns.push(Self::annotation_use(parser)?.item);
        }
        Ok(anns)
    }

    /// A run of `#ann` annotations immediately following — no newline
    /// between them and whatever was just parsed — backward-attaching to
    /// it. Since `Token::Newline` is an explicit token in this lexer (never
    /// auto-skipped), "the current token is `Hash`" already means "still on
    /// the same line": if a line break had occurred, `Newline` would be the
    /// current token instead. Returns an empty list if there's nothing to
    /// attach.
    pub fn trailing_annotations(parser: &mut Parser) -> Result<Vec<AnnotationUse>, Spanned<ParseError>> {
        let mut anns = Vec::new();
        // Inside `(`/`[` the lexer joins lines without a `Newline` token,
        // so "same line" has to be asked of the lexer there.
        while parser.check(&Token::Hash) && !parser.current_starts_joined_line() {
            anns.push(Self::annotation_use(parser)?.item);
        }
        Ok(anns)
    }

    /// `annotation name(field: Type = default, ...)` — declares an
    /// annotation usable as `#name(...)`. Fields reuse `field_list`
    /// wholesale (so `= default` and even a field's own — meaningless but
    /// harmless — `#ann` are parsed identically to a struct's), with no
    /// parens at all meaning no fields (`annotation primary_key()` ≡
    /// `annotation primary_key`).
    pub fn annotation_decl(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let (name, name_span) = Self::dotted_name(parser)?;
        let (fields, end_span) = if parser.check(&Token::LeftParen) {
            Self::field_list(parser)?
        } else {
            (Vec::new(), name_span)
        };
        Ok(Spanned {
            span: token.span.merge(end_span),
            item: Expression::AnnotationDecl(AnnotationDeclExpr { name, fields }),
        })
    }

    /// `data Name(field: Type, ...)` for a struct, or
    /// `data Name(common: Type, ...) is A(...) | B(...) | ...` for an enum
    /// (the common-field parens are optional in either form; empty ⇒ none).
    /// A multi-line variant list may use either a trailing `|` at the end
    /// of each line or a leading `|` at the start of the next (see
    /// `Parser::peek_past_newlines_is`, which disambiguates the latter from
    /// an ordinary statement-ending newline).
    pub fn data_decl(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        Self::data_decl_body(parser, token, false)
    }

    /// `error Name(...)` / `error Name(...) is A | B` — sugar for `data`
    /// with an implicit `provides Error`. An explicit trailing `provides`
    /// clause may still list additional traits alongside it.
    pub fn error_decl(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        Self::data_decl_body(parser, token, true)
    }

    fn data_decl_body(parser: &mut Parser, token: Spanned<Token>, implicit_error: bool) -> ParseResult {
        let name_tok = parser.identifier()?;
        let name = match &name_tok.item {
            Token::Identifier(s) => s.clone(),
            _ => unreachable!(),
        };

        let mut end = name_tok.span;
        let type_params = if parser.check(&Token::Lt) {
            let (names, closing) = Self::type_param_list(parser)?;
            end = closing;
            names
        } else {
            Vec::new()
        };
        let fields = if parser.check(&Token::LeftParen) {
            let (fields, closing) = Self::field_list(parser)?;
            end = closing;
            fields
        } else {
            Vec::new()
        };

        let mut variants = Vec::new();
        if parser.check(&Token::Is) {
            parser.advance()?;
            parser.skip_newlines();
            loop {
                // `#a Circle(...)` — a whole-variant annotation
                // (`plans/COMPTIME.md` §5), leading only: after a variant
                // a `#` would read as the start of the next statement.
                let mut variant_annotations = Vec::new();
                while parser.check(&Token::Hash) {
                    variant_annotations.push(Self::annotation_use(parser)?.item);
                    parser.skip_newlines();
                }
                let variant_name_tok = parser.identifier()?;
                let variant_name = match &variant_name_tok.item {
                    Token::Identifier(s) => s.clone(),
                    _ => unreachable!(),
                };
                end = variant_name_tok.span;
                let variant_fields = if parser.check(&Token::LeftParen) {
                    let (fields, closing) = Self::field_list(parser)?;
                    end = closing;
                    fields
                } else {
                    Vec::new()
                };
                variants.push(VariantDecl { name: variant_name, fields: variant_fields, annotations: variant_annotations });

                if parser.peek_past_newlines_is(&Token::Pipe) {
                    parser.advance()?;
                    parser.skip_newlines();
                    continue;
                }
                break;
            }
        }

        let mut provides = Vec::new();
        if parser.check(&Token::Provides) {
            parser.advance()?;
            parser.skip_newlines();  // required delimiter — see `arrow_func`
            loop {
                let trait_tok = parser.identifier()?;
                let trait_name = match &trait_tok.item {
                    Token::Identifier(s) => s.clone(),
                    _ => unreachable!(),
                };
                end = trait_tok.span;
                provides.push(trait_name);
                if parser.check(&Token::Comma) {
                    parser.advance()?;
                    continue;
                }
                break;
            }
        }
        if implicit_error && !provides.iter().any(|p| p == "Error") {
            provides.push("Error".to_string());
        }

        // The inline impl body — `data Circle(r: Float) provides Shape { ... }`.
        // Only meaningful after a `provides` clause; without one there is no
        // trait for the members to belong to, and a bare `{` would otherwise
        // be silently accepted here and then fail far away.
        let mut members = Vec::new();
        if parser.check(&Token::LeftBrace) {
            if provides.is_empty() {
                return Err(parser.current_token.clone()
                    .map(|t| ParseError::ExpectedButFound(Token::Provides, t)));
            }
            let (ms, closing) = Self::impl_body(parser)?;
            members = ms;
            end = closing;
        }

        Ok(Spanned {
            span: token.span.merge(end),
            item: Expression::DataDecl(DataDeclExpr { name, type_params, fields, variants, provides, members })
        })
    }

    /// `{ func a(...) = ..., func b(...) = ... }` — the member list shared by
    /// both impl positions. Members are parsed by `func_decl` verbatim, so an
    /// impl member and a top-level function are the same syntax; that is what
    /// lets `expand_impls` compile a member by simply renaming its `Assign`
    /// and letting the ordinary lowering path handle it.
    fn impl_body(parser: &mut Parser) -> Result<(Vec<Spanned<Expression>>, Span), Spanned<ParseError>> {
        parser.consume(Token::LeftBrace)?;
        parser.skip_newlines_and_semicolons();
        let mut members = Vec::new();
        while !parser.check(&Token::RightBrace) && !parser.check(&Token::EOF) {
            let func_tok = parser.consume(Token::Func)?;
            members.push(Self::func_decl(parser, func_tok)?);
            parser.skip_newlines_and_semicolons();
        }
        let closing = parser.consume(Token::RightBrace)?.span;
        Ok((members, closing))
    }

    /// `provides Trait for Type { ... }` — the standalone impl, for a type
    /// whose declaration you don't own (a primitive, or one from another
    /// module).
    ///
    /// Spelled with `provides` leading rather than `Int provides Shape {...}`
    /// so it can be a prefix rule: the alternative would need `provides` as
    /// an infix operator in expression position, where a bare type name is
    /// not an expression to begin with. `for` is reused positionally and
    /// needs no lexer change.
    pub fn impl_decl(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let mut traits = Vec::new();
        loop {
            let trait_tok = parser.identifier()?;
            match &trait_tok.item {
                Token::Identifier(s) => traits.push(s.clone()),
                _ => unreachable!(),
            }
            if parser.check(&Token::Comma) { parser.advance()?; continue; }
            break;
        }
        parser.consume(Token::For)?;
        let self_ty = Self::type_expr(parser)?;
        let (members, closing) = Self::impl_body(parser)?;
        Ok(Spanned {
            span: token.span.merge(closing),
            item: Expression::ImplDecl(ImplDeclExpr { traits, self_ty, members }),
        })
    }

    /// `Ident` or `Ident.Ident`, optionally followed by `(bind, bind, ...)`
    /// (`_` for a skipped field). Shared by `match` arms and the infix
    /// `is` operator. Returns the pattern and its own span.
    fn pattern(parser: &mut Parser) -> Result<(Pattern, Span), Spanned<ParseError>> {
        let first_tok = parser.identifier()?;
        let first_name = match &first_tok.item {
            Token::Identifier(s) => s.clone(),
            _ => unreachable!(),
        };
        let mut end = first_tok.span;

        let (path, variant) = if parser.check(&Token::Dot) {
            parser.advance()?;
            let variant_tok = parser.identifier()?;
            end = variant_tok.span;
            let variant_name = match &variant_tok.item {
                Token::Identifier(s) => s.clone(),
                _ => unreachable!(),
            };
            (Some(first_name), variant_name)
        } else {
            (None, first_name)
        };

        let mut binds = Vec::new();
        if parser.check(&Token::LeftParen) {
            parser.advance()?;
            while !parser.check(&Token::RightParen) && !parser.check(&Token::EOF) {
                let bind_tok = parser.identifier()?;
                let bind_name = match &bind_tok.item {
                    Token::Identifier(s) => s.clone(),
                    _ => unreachable!(),
                };
                binds.push(bind_name);
                if parser.check(&Token::Comma) {
                    parser.advance()?;
                }
            }
            let closing = parser.consume(Token::RightParen)?;
            end = closing.span;
        }

        Ok((Pattern { path, variant, binds, resolved_member: None }, Span { start: first_tok.span.start, end: end.end }))
    }

    /// `subject is Pattern` — infix on `is`. Legal anywhere as a `Bool`
    /// test; also recognized specially as the entire condition of an `if`
    /// (see `TypeChecker::check_and_lower`'s `Conditional` arm) to bind
    /// the pattern's fields into the `then` branch.
    pub fn is_pattern(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        let (pattern, pat_span) = Self::pattern(parser)?;
        Ok(Spanned {
            span: left.span.merge(pat_span),
            item: Expression::is_pattern(left, pattern)
        })
    }

    /// `match subject { is P1 (and guard)? then e1  ...  (else e_default)? }`.
    /// Arms must be newline-separated (a stray `is`/`else` on the same
    /// line as a previous arm's body would otherwise be swallowed by that
    /// body's own expression parsing).
    pub fn match_expr(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let subject = parser.expression(Precedence::Assign)?;
        parser.skip_newlines();
        parser.consume(Token::LeftBrace)?;
        parser.skip_newlines();

        let mut arms = Vec::new();
        let mut default = None;
        while !parser.check(&Token::RightBrace) && !parser.check(&Token::EOF) {
            if parser.check(&Token::Else) {
                parser.advance()?;
                parser.skip_newlines();
                let body = parser.expression(Precedence::Assign)?;
                default = Some(Box::new(body));
            } else {
                parser.consume(Token::Is)?;
                let (pattern, _) = Self::pattern(parser)?;
                let guard = if parser.check(&Token::And) {
                    parser.advance()?;
                    Some(Box::new(parser.expression(Precedence::Assign)?))
                } else {
                    None
                };
                parser.skip_newlines();
                parser.consume(Token::Then)?;
                parser.skip_newlines();
                let body = parser.expression(Precedence::Assign)?;
                arms.push(MatchArm { pattern, guard, body: Box::new(body) });
            }
            parser.skip_newlines();
        }
        let closing = parser.consume(Token::RightBrace)?;

        Ok(Spanned {
            span: token.span.merge(closing.span),
            item: Expression::Match(MatchExpr { subject: Box::new(subject), arms, default })
        })
    }

    /// `import "./path.frog" { a, b }` or `import "./path.frog" as alias`.
    /// See `frontend::modules` for how these are resolved and stripped
    /// before typeck ever runs.
    pub fn import_decl(parser: &mut Parser, token: Spanned<Token>) -> ParseResult {
        let path_tok = parser.advance()?;
        let path = match &path_tok.item {
            Token::String(s) => s.clone(),
            _ => {
                let err = path_tok.map(|_| ParseError::Other("expected a string literal module path after 'import'".to_string()));
                return Err(err);
            }
        };

        if parser.check(&Token::As) {
            parser.advance()?;
            let alias_tok = parser.identifier()?;
            let alias = match &alias_tok.item {
                Token::Identifier(s) => s.clone(),
                _ => unreachable!(),
            };
            return Ok(Spanned {
                span: token.span.merge(alias_tok.span),
                item: Expression::Import(ImportExpr { path, kind: ImportKind::Qualified(alias) }),
            });
        }

        let open = parser.consume(Token::LeftBrace)?;
        let mut names = Vec::new();
        loop {
            if parser.check(&Token::RightBrace) { break; }
            let name_tok = parser.identifier()?;
            match &name_tok.item {
                Token::Identifier(s) => names.push(s.clone()),
                _ => unreachable!(),
            };
            if parser.check(&Token::RightBrace) { break; }
            parser.consume(Token::Comma)?;
        }
        if names.is_empty() {
            let err = open.map(|_| ParseError::Other("import list must name at least one binding".to_string()));
            return Err(err);
        }
        let closing = parser.consume(Token::RightBrace)?;

        Ok(Spanned {
            span: token.span.merge(closing.span),
            item: Expression::Import(ImportExpr { path, kind: ImportKind::Named(names) }),
        })
    }

    /// `target.field` — infix on `.`.
    pub fn field_access(parser: &mut Parser, _t: Spanned<Token>, left: Spanned<Expression>, _prec: Precedence) -> ParseResult {
        // `row.[f]` — static field access (`plans/COMPTIME.md` §4).
        if parser.check(&Token::LeftBracket) {
            parser.advance()?;
            let field = parser.expression(Precedence::Assign)?;
            let closing = parser.consume(Token::RightBracket)?;
            return Ok(Spanned::from(
                Expression::StaticField { target: Box::new(left.clone()), field: Box::new(field) },
                left.span.merge(closing.span),
            ));
        }
        // `x.annotation(#a)` (`plans/COMPTIME.md` §4): a keyword is a
        // fine member name after `.`, where no declaration can start.
        let field_tok = if parser.check(&Token::Annotation) {
            parser.advance()?.map(|_| Token::Identifier("annotation".to_string()))
        } else {
            parser.identifier()?
        };
        let field = match &field_tok.item {
            Token::Identifier(s) => s.clone(),
            _ => unreachable!(),
        };
        let access = Spanned {
            span: left.span.merge(field_tok.span),
            item: Expression::field_access(left, field)
        };
        // `module.f<T>(...)`.
        Self::try_type_args(parser, access)
    }
}
