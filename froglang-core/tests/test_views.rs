//! Operand views and what may disturb them (`plans/VIEWS.md` rule 1,
//! `frontend/views.rs`).
//!
//! An operand is a value: once evaluated, it keeps what it was, whatever the
//! rest of the expression does to where it came from. Codegen holds operands as
//! views, so each of these once read freed memory, saw the later write, or
//! wrote through a container that was already gone.

mod common;
use common::run;
use std::process::Command;

const PRELUDE: &str = r#"
func mk(s: Str): Str = s + "-made-at-runtime"
func eat(xs: List<Str>): Str = { mut k = xs
 k.push("q")
 "" }
func eats(s: Str): Str = { let k = [s]
 "" }
func look(xs: List<Str>): Str = ""
func two(a: Str, b: Str): Str = a + b
func rd(a: Str, b: Int): Int = a.len() + b
data P(name: Str, tags: List<Str>)
"#;

/// `(what is disturbed, program defining `go`, what `print(go())` shows)`.
/// The strings are built at run time, so that each is an object of its own.
const CASES: &[(&str, &str, &str)] = &[
    // Already owned by the statement, so there is nothing to copy (or free twice).
    ("an operand that is a temporary",
     r#"func go(): Str = { mut xs = [mk("a")]
 mk(xs[0]) + { xs[0] = mk("z")
 "" } }"#,
     "a-made-at-runtime-made-at-runtime"),
    ("a list literal of views and temporaries",
     r#"func go(): Bool = { mut xs = [mk("a")]
 [xs[0], mk(xs[0])] == { xs[0] = mk("z")
 [mk("a"), mk(mk("a"))] } }"#,
     "true"),
    ("a conditional's value",
     r#"func go(): Str = { mut xs = [mk("a")]
 (if xs.len() > 0 then xs[0] else "") + { xs = []
 "" } }"#,
     "a-made-at-runtime"),
    ("binary index",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[0] + { xs[0] = mk("z")
 "" } }"#,
     "a-made-at-runtime"),
    ("binary field",
     r#"func go(): Str = { mut p = P(name=mk("a"), tags=[])
 p.name + { p.name = mk("z")
 "" } }"#,
     "a-made-at-runtime"),
    ("var rebind",
     r#"func go(): Str = { mut s = mk("a")
 s + { s = mk("z")
 "" } }"#,
     "a-made-at-runtime"),
    ("root rebind",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[0] + { xs = [mk("z")]
 "" } }"#,
     "a-made-at-runtime"),
    ("root rebind, live after",
     r#"func go(): Str = { mut xs = [mk("a")]
 let r = xs[0] + { xs = [mk("z")]
 "" }
 r + xs[0] }"#,
     "a-made-at-runtimez-made-at-runtime"),
    ("consumed later",
     r#"func go(): Str = { let xs = [mk("a")]
 xs[0] + eat(xs) }"#,
     "a-made-at-runtime"),
    ("consumed var",
     r#"func go(): Str = { let s = mk("a")
 s + eats(s) }"#,
     "a-made-at-runtime"),
    ("read in block",
     r#"func go(): Str = { let xs = [mk("a")]
 xs[0] + { look(xs)
 mk("") } }"#,
     "a-made-at-runtime-made-at-runtime"),
    ("let in block",
     r#"func go(): Str = { let xs = [mk("a")]
 xs[0] + { let ys = xs
 mk("") } }"#,
     "a-made-at-runtime-made-at-runtime"),
    ("call arg",
     r#"func go(): Str = { mut xs = [mk("a")]
 two(xs[0], { xs[0] = mk("z")
 "" }) }"#,
     "a-made-at-runtime"),
    ("scalar call",
     r#"func go(): Str = { mut xs = [mk("a")]
 rd(xs[0], { xs[0] = "zz"
 0 }).int_to_str() }"#,
     "17"),
    ("host arg",
     r#"func go(): Bool = { mut xs = [mk("a")]
 xs[0].starts_with({ xs[0] = mk("z")
 "a" }) }"#,
     "true"),
    ("eq",
     r#"func go(): Bool = { mut xs = [mk("a")]
 xs[0] == { xs[0] = mk("z")
 mk("a") } }"#,
     "true"),
    ("eq list",
     r#"func go(): Bool = { mut xs = [mk("a")]
 xs == { xs[0] = mk("z")
 [mk("a")] } }"#,
     "true"),
    ("in",
     r#"func go(): Bool = { mut xs = [mk("a")]
 xs[0] in { xs[0] = mk("z")
 [mk("a")] } }"#,
     "true"),
    ("index target",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[{ xs = [mk("z")]
 0 }] }"#,
     "a-made-at-runtime"),
    ("index target elem",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[{ xs[0] = mk("z")
 0 }] }"#,
     "a-made-at-runtime"),
    ("slice target",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[{ xs = [mk("z")]
 0 }..1][0] }"#,
     "a-made-at-runtime"),
    ("dict key",
     r#"func go(): Int = { mut xs = [mk("a")]
 mut d = [mk("a"): 1]
 d[xs[0]] = { xs[0] = mk("z")
 5 }
 d[mk("a")] }"#,
     "5"),
    ("dict target",
     r#"func go(): Int = { mut d = ["a": 1]
 d[{ d = ["a": 2]
 "a" }] }"#,
     "1"),
    ("dict lit",
     r#"func go(): Str = { mut xs = [mk("a")]
 let d = [xs[0]: { xs[0] = mk("z")
 1 }]
 d.keys()[0] }"#,
     "a-made-at-runtime"),
    ("list lit",
     r#"func go(): Str = { mut xs = [mk("a")]
 [xs[0], { xs[0] = mk("z")
 "" }][0] }"#,
     "a-made-at-runtime"),
    ("struct lit",
     r#"func go(): Str = { mut xs = [mk("a")]
 P(name=xs[0], tags={ xs[0] = mk("z")
 [] }).name }"#,
     "a-made-at-runtime"),
    ("interp",
     r#"func go(): Str = { mut xs = [mk("a")]
 "${xs[0]}${ { xs[0] = mk("z")
 "" } }" }"#,
     "a-made-at-runtime"),
    ("for rebind",
     r#"func go(): Str = { mut xs = [mk("a"), mk("b")]
 mut o = ""
 for x in xs do { xs = []
 o = o + x }
 o }"#,
     "a-made-at-runtimeb-made-at-runtime"),
    ("for elem write",
     r#"func go(): Str = { mut xs = [mk("a"), mk("b")]
 mut o = ""
 for x in xs do { xs[1] = mk("z")
 o = o + x }
 o }"#,
     "a-made-at-runtimeb-made-at-runtime"),
    ("for push",
     r#"func go(): Int = { mut xs = [1, 2, 3]
 for x in xs do { xs.push(x) }
 xs.len() }"#,
     "6"),
    ("for nested",
     r#"func go(): Int = { mut g = [[1, 2, 3], [4]]
 mut t = 0
 for x in g[0] do { g[0] = []
 t = t + x }
 t }"#,
     "6"),
    ("for pop",
     r#"func go(): Int = { mut xs = [1, 2, 3]
 mut t = 0
 for x in xs do { xs = [9]
 t = t + x }
 t }"#,
     "6"),
    ("comp",
     r#"func go(): Int = { mut xs = [1, 2, 3]
 let ys = [for x in xs do { xs = [9]
 x }]
 ys[0] + ys[1] + ys[2] }"#,
     "6"),
    ("place rebind",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[0] = { xs = [mk("y"), mk("w")]
 mk("z") }
 xs[0] + xs[1] }"#,
     "z-made-at-runtimew-made-at-runtime"),
    ("place nested",
     r#"func go(): Int = { mut g = [[1], [2]]
 g[0][0] = { g[0] = [7, 8]
 5 }
 g[0][0] * 10 + g[0][1] }"#,
     "58"),
    ("dict place len",
     r#"func go(): Int = { mut d: Dict<Str, Int> = [:]
 d["a"] = d.len()
 d["a"] }"#,
     "0"),
    ("dict place rebind",
     r#"func go(): Int = { mut d = ["a": 1]
 d["b"] = { d = ["c": 3]
 7 }
 d["b"] + d.len() }"#,
     "9"),
    ("push self write",
     r#"func go(): Int = { mut xs = [1]
 xs.push({ xs = [5, 6]
 7 })
 xs.len() }"#,
     "3"),
    ("match",
     r#"data U is N(s: Str) | M(k: Int)
func go(): Str = { mut us = [N(s=mk("a"))]
 match us[0] { is N(s) then s + { us[0] = M(k=1)
 "" }
 is M(k) then "" } }"#,
     "a-made-at-runtime"),
    ("replace",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[0] + replace(mut xs[0], mk("z")) }"#,
     "a-made-at-runtimea-made-at-runtime"),
    ("same var",
     r#"func go(): Str = { let s = mk("a")
 s + s }"#,
     "a-made-at-runtimea-made-at-runtime"),
    ("mut call",
     r#"func set(mut xs: List<Str>): Str = { xs[0] = mk("z")
 "" }
func go(): Str = { mut xs = [mk("a")]
 xs[0] + set(mut xs) }"#,
     "a-made-at-runtime"),
    ("cond",
     r#"func go(): Str = { mut xs = [mk("a")]
 let c = true
 xs[0] + (if c then { xs[0] = mk("z")
 "" } else "") }"#,
     "a-made-at-runtime"),
    ("nested binary",
     r#"func go(): Str = { mut xs = [mk("a")]
 xs[0] + ("" + { xs[0] = mk("z")
 "" }) }"#,
     "a-made-at-runtime"),
    ("return edge",
     r#"func go(): Str = { mut xs = [mk("a")]
 let r = [xs[0], if xs.len() > 5 then return "no" else { xs[0] = mk("z")
 "" }]
 r[0] }"#,
     "a-made-at-runtime"),
    ("two mut places",
     r#"func f(mut a: List<Int>, mut b: List<Int>): None = { a.push(1)
 b.push(2) }
func go(): Int = { mut g = [[0]]
 mut h = [[0]]
 f(mut g[0], mut h[{ g = [[0, 0]]
 0 }])
 g[0].len() * 10 + h[0].len() }"#,
     "32"),
    ("mut + view",
     r#"func f(a: Str, mut b: List<Str>): Str = { b[0] = mk("z")
 a }
func go(): Str = { mut xs = [mk("a")]
 f(xs[0], mut xs) }"#,
     "a-made-at-runtime"),
    ("dict get key",
     r#"func go(): Int = { mut d = [mk("a"): 1]
 let ks = d.keys()
 let gone = d.remove(ks[0]) catch 0
 d.len() }"#,
     "0"),
    ("while-ish pop",
     r#"func go(): Int = { mut xs = [1, 2, 3]
 mut t = 0
 for i in 0..3 do { t = t * 10 + (xs.pop() catch 0) }
 t }"#,
     "321"),
    ("list of list",
     r#"func go(): Bool = { mut g = [[1], [2, 3]]
 (g[1] == { g[1] = []
 [2, 3] }) and g[1].len() == 0 }"#,
     "true"),
    ("struct view",
     r#"func nm(p: P, s: Str): Str = p.name + s
func go(): Str = { mut ps = [P(name=mk("a"), tags=[])]
 nm(ps[0], { ps[0].name = mk("z")
 "" }) }"#,
     "a-made-at-runtime"),
    ("for struct field",
     r#"func go(): Int = { mut p = P(name="", tags=["a", "b"])
 mut n = 0
 for t in p.tags do { p.tags = []
 n = n + t.len() }
 n }"#,
     "2"),
];

#[test]
fn an_operand_keeps_the_value_it_had_when_it_was_evaluated() {
    let mut wrong = Vec::new();
    for (name, def, want) in CASES {
        let got = run(&format!("{PRELUDE}\n{def}\nprint(go())\n"));
        if got.trim_end() != *want { wrong.push(format!("{name}: expected {want:?}, got {got:?}")); }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// Top-level bindings outlive their entry and are never moved, so they take a
/// different path through liveness.
#[test]
fn the_same_holds_for_top_level_bindings() {
    let src = r#"
mut xs = ["a" + "b"]
print(xs[0] + { xs[0] = "z" + "y"
 "" })
for x in xs do { xs = []
 print(x) }
xs = ["c" + "d"]
xs[0] = { xs = ["e" + "f", "g" + "h"]
 "i" + "j" }
print(xs)
"#;
    assert_eq!(run(src), "ab\nzy\n[\"ij\", \"gh\"]\n");
}

fn copies(body: &str) -> String {
    let src = format!("{PRELUDE}\n{body}\ngo()");
    let out = Command::new(env!("CARGO_BIN_EXE_froglang-core")).args(["check", "--copies", &src]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    text.lines().last().unwrap_or_default().to_string()
}

/// Only an operand something really disturbs is copied.
#[test]
fn undisturbed_operands_stay_views() {
    for body in [
        // The last use of `xs` reads through it, or is lent: neither ends it.
        "func go(): Str = { let xs = [mk(\"a\")]\n xs[0] + xs[0] }",
        "func go(): Str = { let xs = [mk(\"a\")]\n xs[0] + look(xs) }",
        "func go(): Str = { let s = mk(\"a\")\n s + s }",
        // A write to something else.
        "func go(): Int = { let xs = [mk(\"a\")]\n mut n = 0\n for x in xs do { n = n + x.len() }\n n }",
        // A scalar operand is no view.
        "func go(): Int = { mut xs = [1]\n xs[0] + { xs[0] = 2\n 1 } }",
    ] {
        // A `for` variable keeps its own copy of a heap element, as before.
        let want = if body.contains("for x") { "1 implicit copy" } else { "0 implicit copies" };
        assert_eq!(copies(body), want, "{body}");
    }
    assert_eq!(copies("func go(): Str = { mut xs = [mk(\"a\")]\n xs[0] + { xs[0] = \"\" + \"\"\n \"\" } }"), "1 implicit copy");
}

/// `Str in List<Str>` used to search the list object as if it were text.
#[test]
fn a_str_is_looked_up_in_a_list_of_strs() {
    assert_eq!(run(r#"print("a" in ["a", "b"])
print("c" in ["a", "b"])
print("ell" in ["hello"])
print("ell" in "hello")"#), "true\nfalse\nfalse\ntrue\n");
}
