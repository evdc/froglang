//! `TRAITS.md` Part 7: the `Linear` marker trait — a built-in `Trait`
//! variant for now (see `frontend::linear`'s own doc comment for why, and
//! for the future-prelude-declaration refactor path). Covers both checks:
//! rule 1 (no `Copy`-classified — i.e. aliasing — read of a `Linear` value),
//! rule 2 (a `Linear` binding consumed on one `if`/`match` branch must
//! be consumed on every branch or none) and rule 3 (it must be consumed on
//! every path that doesn't fail before it goes out of scope), plus the two exemptions from rule
//! 1 that make `mut self`-style usage actually usable: a function's own
//! `mut` parameter, and a `PlaceAssign`'s own root. Also how `match` consumes
//! a Linear subject: once, by taking it apart or by handing the narrowed
//! subject to the arm; that a value containing a Linear value is Linear
//! itself; and that reading a field inspects a value unless it is the
//! value's last use, which takes it apart.

use froglang_core::state::FrogState;

#[test]
fn a_type_without_provides_linear_is_unaffected() {
    let mut s = FrogState::new();
    let src = "data P(x: Int)\nlet a = P(x=1)\nlet b = a\na.x + b.x";
    let (v, _) = s.eval(src).unwrap();
    assert_eq!(format!("{:?}", v), "Int(2)");
}

#[test]
fn reading_a_linear_value_twice_inside_a_function_body_is_rejected() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func f(): Int = {\n\
               let a = Buf(x=1)\n\
               let b = a\n\
               a.x\n\
               }\n\
               f()";
    let err = s.eval(src).unwrap_err().to_string();
    assert!(err.contains("'a' is Linear"), "{err}");
    assert!(err.contains("aliased"), "{err}");
}

#[test]
fn moving_a_linear_value_into_a_new_binding_is_fine_when_never_read_again() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func f(): Int = {\n\
               let a = Buf(x=1)\n\
               let b = a\n\
               b.x\n\
               }\n\
               f()";
    let (v, _) = s.eval(src).unwrap();
    assert_eq!(format!("{:?}", v), "Int(1)");
}

#[test]
fn a_linear_value_consumed_on_only_one_branch_is_rejected() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func consume(b: Buf): Int = b.x\n\
               func f(): Int = {\n\
               let a = Buf(x=1)\n\
               if true then consume(a) else 0\n\
               }\n\
               f()";
    let err = s.eval(src).unwrap_err().to_string();
    assert!(err.contains("'a' is Linear"), "{err}");
    assert!(err.contains("consumed on only one branch"), "{err}");
}

#[test]
fn a_linear_value_consumed_on_every_branch_is_accepted() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func consume(b: Buf): Int = b.x\n\
               func f(): Int = {\n\
               let a = Buf(x=1)\n\
               if true then consume(a) else consume(a)\n\
               }\n\
               f()";
    let (v, _) = s.eval(src).unwrap();
    assert_eq!(format!("{:?}", v), "Int(1)");
}

#[test]
fn a_linear_value_never_consumed_on_any_path_is_rejected() {
    // `plans/NOGC.md` §3.6: consumed on every success path, not "every branch
    // or none" — consuming it on none of them leaks it.
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func f(): Int = {\n\
               let a = Buf(x=1)\n\
               if true then 1 else 0\n\
               }\n\
               f()";
    let err = s.eval(src).unwrap_err().to_string();
    assert!(err.contains("'a' is Linear and is not consumed on every path"), "{err}");
}

#[test]
fn an_unconsumed_linear_parameter_is_rejected() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func f(b: Buf): Int = 1\n\
               f(Buf(x=1))";
    let err = s.eval(src).unwrap_err().to_string();
    assert!(err.contains("'b' is Linear and is not consumed on every path"), "{err}");
}

#[test]
fn a_linear_value_declared_in_a_branch_must_be_consumed_there() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func consume(b: Buf): Int = b.x\n\
               func f(c: Bool): Int = if c then { let a = Buf(x=1); 0 } else 0\n\
               f(true)";
    let err = s.eval(src).unwrap_err().to_string();
    assert!(err.contains("'a' is Linear and is not consumed on every path"), "{err}");
}

#[test]
fn a_linear_value_that_ends_a_block_is_consumed_by_it() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func consume(b: Buf): Int = b.x\n\
               func f(): Int = consume({ let a = Buf(x=3); a })\n\
               f()";
    let (v, _) = s.eval(src).unwrap();
    assert_eq!(format!("{:?}", v), "Int(3)");
}

#[test]
fn a_mut_self_style_parameter_can_read_its_own_field_repeatedly() {
    // The realistic `Sink`/`mut self` shape (`TRAITS.md` Part 7, `DATA.md`
    // Stage 4): a `mut` parameter's copy-out forces every read of it to be
    // `Copy`-classified by `liveness.rs`'s own convention, which would
    // otherwise make this pattern impossible to write at all.
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func bump(mut b: Buf): Int = {\n\
               b.x = b.x + 1\n\
               b.x\n\
               }\n\
               func done(b: Buf): Int = b.x\n\
               func f(): Int = {\n\
               mut a = Buf(x=1)\n\
               let n = bump(mut a)\n\
               n * 10 + done(a)\n\
               }\n\
               f()";
    let (v, _) = s.eval(src).unwrap();
    assert_eq!(format!("{:?}", v), "Int(22)");
}

#[test]
fn place_assign_read_modify_write_on_its_own_root_is_not_aliasing() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func f(): Int = {\n\
               mut a = Buf(x=1)\n\
               a.x = a.x + 1\n\
               a.x\n\
               }\n\
               f()";
    let (v, _) = s.eval(src).unwrap();
    assert_eq!(format!("{:?}", v), "Int(2)");
}

#[test]
fn provides_linear_parses_alongside_error() {
    let mut s = FrogState::new();
    let (v, _) = s.eval("data E(msg: Str) provides Error, Linear, Abort { func abort(e: E): None = none }\n1").unwrap();
    assert_eq!(format!("{:?}", v), "Int(1)");
}

#[test]
fn an_unknown_trait_name_in_provides_is_still_rejected() {
    let mut s = FrogState::new();
    let err = s.eval("data X(n: Int) provides NotATrait\n1").unwrap_err().to_string();
    assert!(err.contains("Unknown trait 'NotATrait'"), "{err}");
}

#[test]
fn consuming_an_outer_value_before_a_same_named_inner_binding_still_counts() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func consume(b: Buf): Int = b.x\n\
               func f(c: Bool): Int = {\n\
               let x = Buf(x=1)\n\
               if c then { consume(x); let x = Buf(x=2); consume(x) } else 0\n\
               }\n\
               f(true)";
    let err = s.eval(src).unwrap_err().to_string();
    assert!(err.contains("consumed on only one branch"), "{err}");
}

const RES: &str = "data Res(id: Int) provides Linear, Abort { func abort(r: Res): None = none }\n\
                   func close(r: Res): Int = r.id\n\
                   data R is A(r: Res) | B(y: Int) provides Linear, Abort { func abort(u: R): None = none }\n";

fn eval(src: &str) -> Result<String, String> {
    let mut s = FrogState::new();
    s.eval(&format!("{RES}{src}")).map(|(v, _)| format!("{:?}", v)).map_err(|e| e.to_string())
}

#[test]
fn a_match_that_takes_a_linear_union_apart_consumes_it() {
    // The desugared match reads its subject once per arm; that used to be
    // reported as aliasing the subject's temporary.
    let v = eval("func f(u: R): Int = match u {\n\
                  is A(r) then close(r)\n\
                  is B(y) then y\n\
                  }\n\
                  f(A(r=Res(id=3))) + f(B(y=4))").unwrap();
    assert_eq!(v, "Int(7)");
}

#[test]
fn a_narrowed_linear_subject_must_be_consumed_in_every_arm() {
    let ok = eval("func done(u: R): Int = match u {\n\
                   is A(r) then close(r)\n\
                   is B(y) then y\n\
                   }\n\
                   func f(u: R): Int = match u {\n\
                   is A then done(u)\n\
                   is B then done(u) + 10\n\
                   }\n\
                   f(B(y=1))").unwrap();
    assert_eq!(ok, "Int(11)");
    let err = eval("func done(u: R): Int = match u {\n\
                   is A(r) then close(r)\n\
                   is B(y) then y\n\
                   }\n\
                    func f(u: R): Int = match u {\n\
                    is A then 0\n\
                    is B then done(u)\n\
                    }\n\
                    f(B(y=1))").unwrap_err();
    assert!(err.contains("'u' is Linear and is not consumed on every path"), "{err}");
}

#[test]
fn a_pattern_that_drops_a_linear_field_is_rejected() {
    let err = eval("func f(u: R): Int = match u {\n\
                    is A(_) then 0\n\
                    is B(y) then y\n\
                    }\n\
                    f(B(y=1))").unwrap_err();
    assert!(err.contains("this arm drops field 'r', which is Linear"), "{err}");
}

#[test]
fn a_bindless_arm_on_an_unnamed_linear_subject_is_rejected() {
    // Nothing holds the matched `Res` afterwards: no bind, and no name to narrow.
    let err = eval("func mk(): Res | None = Res(id=1)\n\
                    func f(): Int = match mk() {\n\
                    is Res then 1\n\
                    is None then 0\n\
                    }\n\
                    f()").unwrap_err();
    assert!(err.contains("this arm drops the matched value, which is Linear (Res)"), "{err}");
}

#[test]
fn a_guarded_arm_can_bind_a_linear_field() {
    let v = eval("func f(u: R): Int = match u {\n\
                  is A(r) and r.id > 5 then close(r)\n\
                  is A(r) then close(r) + 100\n\
                  is B(y) then y\n\
                  }\n\
                  f(A(r=Res(id=1))) + f(A(r=Res(id=9)))").unwrap();
    assert_eq!(v, "Int(110)");
}

// ── Linear is contained: a value holding a Linear value is Linear ──────────

const WRAP: &str = "data Keep(r: Res)\n\
                    data Two(a: Res, n: Int)\n\
                    data Box<T>(v: T)\n";

fn eval_wrap(src: &str) -> Result<String, String> { eval(&format!("{WRAP}{src}")) }

#[test]
fn a_struct_holding_a_linear_field_cannot_be_copied() {
    let err = eval_wrap("func f(): Int = {\n\
                         let k = Keep(r=Res(id=1))\n\
                         let k2 = k\n\
                         close(k.r) + close(k2.r)\n\
                         }\n\
                         f()").unwrap_err();
    assert!(err.contains("'k' is Linear"), "{err}");
}

#[test]
fn a_struct_holding_a_linear_field_must_be_consumed() {
    let err = eval_wrap("func f(): Int = {\n\
                         let k = Keep(r=Res(id=1))\n\
                         0\n\
                         }\n\
                         f()").unwrap_err();
    assert!(err.contains("'k' is Linear and is not consumed on every path"), "{err}");
    let ok = eval_wrap("func f(): Int = {\n\
                        let k = Keep(r=Res(id=4))\n\
                        close(k.r)\n\
                        }\n\
                        f()").unwrap();
    assert_eq!(ok, "Int(4)");
}

#[test]
fn a_generic_instantiated_with_a_linear_type_is_linear() {
    let err = eval_wrap("func f(): Int = {\n\
                         let b = Box(v=Res(id=1))\n\
                         let c = b\n\
                         close(b.v) + close(c.v)\n\
                         }\n\
                         f()").unwrap_err();
    assert!(err.contains("'b' is Linear"), "{err}");
}

#[test]
fn a_union_with_any_linear_member_is_linear() {
    // `Res | None` used to need *every* member to be Linear.
    let err = eval("func f(x: Res | None): Int = 0\nf(none)").unwrap_err();
    assert!(err.contains("'x' is Linear and is not consumed on every path"), "{err}");
}

#[test]
fn a_list_of_linear_values_cannot_be_copied() {
    let err = eval("func f(): Int = {\n\
                    let xs = [Res(id=1)]\n\
                    let ys = xs\n\
                    close(xs[0]) + close(ys[0])\n\
                    }\n\
                    f()").unwrap_err();
    assert!(err.contains("'xs' is Linear"), "{err}");
}

// ── Field reads: inspection, or taking the value apart at its last use ────

#[test]
fn reading_several_fields_of_a_linear_value_is_not_aliasing() {
    let mut s = FrogState::new();
    let src = "data Buf(x: Int, y: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
               func f(b: Buf): Int = b.x + b.y\n\
               f(Buf(x=1, y=2))";
    let (v, _) = s.eval(src).unwrap();
    assert_eq!(format!("{:?}", v), "Int(3)");
}

#[test]
fn reading_a_field_while_the_value_is_live_inspects_it() {
    let v = eval_wrap("func f(t: Two): Int = t.n + close(t.a)\n\
                       f(Two(a=Res(id=1), n=2))").unwrap();
    assert_eq!(v, "Int(3)");
}

#[test]
fn taking_a_value_apart_may_not_drop_a_linear_field() {
    let err = eval_wrap("func f(t: Two): Int = t.n\n\
                         f(Two(a=Res(id=1), n=2))").unwrap_err();
    assert!(err.contains("reading 't.n' at the last use of 't' takes it apart, which drops 't.a'"), "{err}");
}

#[test]
fn pulling_a_linear_field_out_of_a_live_value_is_aliasing() {
    let err = eval_wrap("func f(k: Keep): Int = close(k.r) + close(k.r)\n\
                         f(Keep(r=Res(id=1)))").unwrap_err();
    assert!(err.contains("'k' is Linear"), "{err}");
}

#[test]
fn a_question_mark_aborts_a_struct_that_is_linear_only_by_containment() {
    // `Keep` has no `abort` of its own; its derived abort aborts `k.r`.
    let ok = eval_wrap("error Bad(msg: Str)\n\
                         func step(n: Int): Int | Bad = if n < 0 then Bad(msg=\"neg\") else n\n\
                         func f(n: Int): Int | Bad = {\n\
                         let k = Keep(r=Res(id=1))\n\
                         let v = step(n)?\n\
                         close(k.r) + v\n\
                         }\n\
                         f(1)");
    assert!(ok.is_ok(), "{ok:?}");
}

// ── Moving out of a container (ticket 002) ──────────────────────────────────
//
// Indexing copies, so a Linear element leaves a container only when the
// container changes with it: `pop`/`remove` shrink it, `replace` puts
// something in its place, and a `for` loop consumes the whole container.
// These run under the leak oracle (`common::run`).

mod common;

const MOVE_PRELUDE: &str = r#"
data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = print("abort ${b.x}") }
func close(b: Buf): Int = { print("close ${b.x}"); b.x }
func drain(xs: List<Buf>): Int = { mut s = 0; for b in xs do { s = s + close(b) }; s }
"#;

fn mv(body: &str) -> String { format!("{}\n{}", MOVE_PRELUDE, body) }

fn mv_rejected(body: &str) -> String {
    let out = common::run_raw(&mv(body));
    assert_ne!(out.status, Some(0), "expected a compile error, but it ran:\n{}", out.stdout);
    format!("{}{}", out.stdout, out.stderr)
}

#[test]
fn pop_moves_the_last_element_out() {
    let out = common::run(&mv("func f(): Int = {\n  mut xs = [Buf(x=1), Buf(x=2), Buf(x=3)]\n  let b = pop(mut xs)!\n  close(b) + drain(xs)\n}\nprint(f())"));
    assert_eq!(out, "close 3\nclose 1\nclose 2\n6\n");
}

#[test]
fn pop_on_an_empty_list_is_an_index_error() {
    let out = common::run("mut xs: List<Int> = []\nprint(pop(mut xs))\npush(mut xs, 4)\nprint(xs.pop())\nprint(len(xs))");
    assert_eq!(out, "IndexError(index=-1, len=0)\n4\n0\n");
}

#[test]
fn remove_moves_an_element_out_and_shifts_the_rest() {
    let out = common::run(&mv("func f(): Int = {\n  mut xs = [Buf(x=1), Buf(x=2), Buf(x=3)]\n  let b = xs.remove(-3)!\n  print(len(xs))\n  close(b) + drain(xs)\n}\nprint(f())"));
    assert_eq!(out, "2\nclose 1\nclose 2\nclose 3\n6\n");
}

#[test]
fn remove_out_of_range_is_an_index_error_and_works_on_plain_lists() {
    let out = common::run("mut xs = [\"a\", \"b\", \"c\"]\nprint(remove(mut xs, 1))\nprint(remove(mut xs, 5))\nprint(xs)");
    assert_eq!(out, "\"b\"\nIndexError(index=5, len=2)\n[\"a\", \"c\"]\n");
}

#[test]
fn replace_exchanges_an_element_and_hands_back_the_old_one() {
    let out = common::run(&mv("func f(): Int = {\n  mut xs = [Buf(x=1), Buf(x=2)]\n  let old = replace(mut xs[0], Buf(x=9))\n  close(old) + drain(xs)\n}\nprint(f())"));
    assert_eq!(out, "close 1\nclose 9\nclose 2\n12\n");
}

#[test]
fn replace_with_none_takes_from_an_optional_slot() {
    let out = common::run(&mv("func f(): Int = {\n  mut xs: List<Buf | None> = [Buf(x=1), Buf(x=2)]\n  let t = replace(mut xs[0], none)\n  mut s = if t is Buf then close(t) else 0\n  for o in xs do { s = s + (if o is Buf then close(o) else 0) }\n  s\n}\nprint(f())"));
    assert_eq!(out, "close 1\nclose 2\n3\n");
}

#[test]
fn replace_works_on_a_struct_field_place() {
    let out = common::run("data P(name: Str, n: Int)\nmut p = P(name=\"a\", n=1)\nlet old = replace(mut p.name, \"b\")\nprint(old)\nprint(p)");
    assert_eq!(out, "a\nP(name=\"b\", n=1)\n");
}

#[test]
fn dict_remove_and_replace_move_linear_values_and_values_drains() {
    let out = common::run(&mv("func f(): Int = {\n  mut d = [\"a\": Buf(x=1), \"b\": Buf(x=2)]\n  let a = remove(mut d, \"a\")!\n  let o = replace(mut d[\"b\"], Buf(x=5))\n  let n = replace(mut d[\"c\"], Buf(x=6))\n  mut s = close(a) + (if o is Buf then close(o) else 0) + (if n is Buf then close(n) else 100)\n  print(len(d))\n  for b in values(d) do { s = s + close(b) }\n  s\n}\nprint(f())"));
    assert_eq!(out, "close 1\nclose 2\n2\nclose 5\nclose 6\n114\n");
}

#[test]
fn indexing_out_a_linear_element_is_rejected_with_the_ways_to_move_it() {
    let err = mv_rejected("func f(): Int = {\n  let xs = [Buf(x=1)]\n  close(xs[0])\n}\nprint(f())");
    assert!(err.contains("'xs[..]' is Linear"), "{err}");
    assert!(err.contains("pop(mut xs)") && err.contains("replace(mut xs[i], v)"), "{err}");
    let err = mv_rejected("func f(): Int = {\n  let xs = [Buf(x=1)]\n  let g = get(xs, 0)\n  drain(xs)\n}\nprint(f())");
    assert!(err.contains("'xs[..]' is Linear"), "{err}");
    let err = mv_rejected("func f(): Int = {\n  let d = [\"a\": Buf(x=1)]\n  close(d[\"a\"])\n}\nprint(f())");
    assert!(err.contains("'d[..]' is Linear"), "{err}");
}

#[test]
fn inspecting_a_linear_container_while_it_stays_live_is_fine() {
    let out = common::run(&mv("func f(): Int = {\n  let xs = [Buf(x=1), Buf(x=2)]\n  let n = len(xs) + xs[1].x\n  n + drain(xs)\n}\nprint(f())"));
    assert_eq!(out, "close 1\nclose 2\n7\n");
}

#[test]
fn inspecting_a_linear_container_at_its_last_use_is_rejected() {
    let err = mv_rejected("func f(): Int = {\n  let xs = [Buf(x=1)]\n  xs[0].x\n}\nprint(f())");
    assert!(err.contains("last use of 'xs'") && err.contains("would be dropped"), "{err}");
}

#[test]
fn overwriting_a_linear_element_is_rejected() {
    let err = mv_rejected("func f(): Int = {\n  mut xs = [Buf(x=1)]\n  xs[0] = Buf(x=2)\n  drain(xs)\n}\nprint(f())");
    assert!(err.contains("overwrites a Linear value") && err.contains("replace"), "{err}");
}

#[test]
fn a_consuming_loop_must_consume_each_linear_element() {
    let err = mv_rejected("func f(): Int = {\n  let xs = [Buf(x=1)]\n  mut s = 0\n  for b in xs do { s = s + 1 }\n  s\n}\nprint(f())");
    assert!(err.contains("'b' is Linear and is not consumed"), "{err}");
}

#[test]
fn a_filtered_loop_over_linear_elements_is_rejected() {
    let err = mv_rejected("func f(): List<Int> = {\n  let xs = [Buf(x=1)]\n  [for b in xs if b.x > 0 do close(b)]\n}\nprint(f())");
    assert!(err.contains("a filter drops the ones it skips"), "{err}");
}

// ── Loops: a value declared outside cannot be consumed inside ──────────────

#[test]
fn a_linear_value_consumed_inside_a_loop_but_declared_outside_is_rejected() {
    let err = eval("func f(): Int = {\n\
                    let r = Res(id=1)\n\
                    mut t = 0\n\
                    for i in 0..3 do { t = t + close(r) }\n\
                    t\n\
                    }\n\
                    f()").unwrap_err();
    assert!(err.contains("'r' is Linear"), "{err}");
}

#[test]
fn a_linear_value_conditionally_consumed_in_a_loop_is_rejected() {
    let err = eval("func f(): Int = {\n\
                    let r = Res(id=1)\n\
                    for i in 0..3 do { if i == 1 then close(r) else 0 }\n\
                    0\n\
                    }\n\
                    f()").unwrap_err();
    assert!(err.contains("'r' is Linear"), "{err}");
}

#[test]
fn a_linear_value_declared_and_consumed_inside_a_loop_is_accepted() {
    let v = eval("func f(): Int = {\n\
                  mut t = 0\n\
                  for i in 0..3 do { let r = Res(id=i)\n t = t + close(r) }\n\
                  t\n\
                  }\n\
                  f()").unwrap();
    assert_eq!(v, "Int(3)");
}

#[test]
fn a_loop_that_may_finish_without_consuming_its_outer_value_is_rejected() {
    let v = eval("func f(): Int = {\n\
                  let r = Res(id=7)\n\
                  for i in 0..3 do { if i == 1 then return close(r) else 0 }\n\
                  0\n\
                  }\n\
                  f()");
    assert!(v.unwrap_err().contains("'r' is Linear and is not consumed"));
}

// ── REPL / top level ───────────────────────────────────────────────────────

#[test]
fn a_linear_top_level_binding_is_rejected_where_declared() {
    for src in ["let r = Res(id=1)", "let r = Res(id=1)\nclose(r)"] {
        let mut s = FrogState::new();
        s.eval(RES).unwrap();
        let err = s.eval(src).unwrap_err().to_string();
        assert!(err.contains("'r' is Linear, so it cannot be a top-level binding"), "{err}");
    }
}

#[test]
fn a_rejected_top_level_linear_binding_leaves_the_session_usable() {
    let mut s = FrogState::new();
    s.eval(RES).unwrap();
    assert!(s.eval("let r = Res(id=1)").is_err());
    let (v, _) = s.eval("close(Res(id=5))").unwrap();
    assert_eq!(format!("{:?}", v), "Int(5)");
}

#[test]
fn an_unconsumed_linear_inside_a_top_level_block_is_rejected() {
    let err = eval("{\nlet r = Res(id=1)\n0\n}").unwrap_err();
    assert!(err.contains("'r' is Linear and is not consumed"), "{err}");
    assert_eq!(eval("{\nlet r = Res(id=2)\nclose(r)\n}").unwrap(), "Int(2)");
}
