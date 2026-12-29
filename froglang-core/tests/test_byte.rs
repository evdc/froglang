//! The `Byte` type (`plans/LAYOUT.md` §4).

mod common;
use common::run;
use froglang_core::frog_fn;
use froglang_core::state::{FrogState, FrogValue};

/// Each program prints what `want` says.
fn check(cases: &[(&str, &str)]) {
    for (src, want) in cases {
        assert_eq!(run(src).trim_end(), *want, "\n{src}");
    }
}

fn error(src: &str) -> String {
    match FrogState::new().eval(src) {
        Ok((v, _)) => panic!("expected an error, got {v:?}\n{src}"),
        Err(e) => format!("{e:?}"),
    }
}

const B: &str = "let b: Byte = 200\nlet c: Byte = 100\n";

fn with_b(cases: &[(&str, &str)]) {
    for (e, want) in cases {
        assert_eq!(run(&format!("{B}print({e})")).trim_end(), *want, "{e}");
    }
}

#[test]
fn arithmetic_is_done_in_int() {
    with_b(&[
        ("b", "200"), ("b + b", "400"), ("c - b", "-100"), ("b * 2", "400"), ("-b", "-200"),
        ("b * 1.5", "300.0"), ("1 + b", "201"), ("\"${b}\"", "200"), ("repr(b)", "200"),
    ]);
}

#[test]
fn comparison_is_unsigned_and_by_value() {
    with_b(&[
        ("b > c", "true"), ("b < c", "false"), ("b == b", "true"), ("b == 200", "true"),
        ("200 == b", "true"), ("b != 200", "false"), ("b == 300", "false"), ("300 > b", "true"),
        ("b == 200.0", "true"), ("b > 150", "true"),
    ]);
}

#[test]
fn a_literal_is_a_byte_where_one_is_expected() {
    check(&[
        ("func f(): Byte = 65\nprint(f())", "65"),
        ("func f(x: Byte): Int = x + 1\nprint(f(255))", "256"),
        ("data P(k: Byte, j: Byte = 9)\nprint(P(k=1))", "P(k=1, j=9)"),
        ("data P(Byte)\nmut p = P(1)\nprint(p)", "P(1)"),
        ("mut xs: List<Byte> = []\nxs.push(255)\nxs[0] = 254\nprint(xs)", "[254]"),
        ("let xs: List<List<Byte>> = [[1], [], [2, 3]]\nprint(xs[2] == [2, 3])", "true"),
        ("let o: Byte? = 9\nprint(o == 9)\nprint(9 == o)", "true\ntrue"),
        ("let a: Byte = 5\nlet xs: List<Byte> = [1, a, 2]\nprint(xs)", "[1, 5, 2]"),
        ("let a: Byte = 5\nlet z: Byte = if a > 9 then a else 0\nprint(z)", "0"),
        ("let z: Byte = { let q = 1\n 7 }\nprint(z)", "7"),
    ]);
}

#[test]
fn a_literal_out_of_range_is_an_error() {
    for src in ["let b: Byte = 256", "let b: Byte = -1", "let xs: List<Byte> = [1, 300]",
                "func f(b: Byte): Int = 1\nf(999)", "mut xs: List<Byte> = []\nxs.push(256)",
                "data P(k: Byte)\nP(k=256)", "let b: Byte? = 256"] {
        let e = error(src);
        assert!(e.contains("doesn't fit in a Byte"), "{src}\n{e}");
    }
}

#[test]
fn an_int_does_not_narrow_by_itself() {
    for src in ["let n = 5\nlet b: Byte = n", "let b: Byte = 1\nlet n = 1\nlet c: Byte = b + n",
                "mut xs: List<Byte> = []\nlet n = 1\nxs.push(n)"] {
        let e = error(src);
        assert!(e.contains("Byte"), "{src}\n{e}");
    }
    check(&[("let n = 300\nprint(Byte(n))", "ErrMsg(msg=\"300 doesn't fit in a Byte\")"),
            ("let n = -1\nprint(Byte(n))", "ErrMsg(msg=\"-1 doesn't fit in a Byte\")"),
            ("let n = 255\nlet b: Byte = Byte(n)!\nprint(b)", "255")]);
}

#[test]
fn a_byte_widens_where_a_number_is_expected() {
    check(&[
        ("let b: Byte = 200\nlet n: Int = b\nlet f: Float = b\nprint(n)\nprint(f)", "200\n200.0"),
        ("func f(n: Int): Int = n\nlet b: Byte = 200\nprint(f(b))", "200"),
        ("let b: Byte = 1\nprint([7, 8, 9][b])\nprint([7, 8, 9][b..2])\nfor i in 0..b do print(i)", "8\n[8]\n0"),
        ("let b: Byte = 1\nmut xs = [7, 8]\nxs[b] = b\nprint(xs)\nprint(b in xs)", "[7, 1]\ntrue"),
        ("let b: Byte = 1\nlet d: Dict<Int, Str> = [1: \"x\"]\nprint(d[b])", "x"),
    ]);
}

#[test]
fn bytes_are_dict_keys_and_values() {
    check(&[(
        "mut d: Dict<Byte, Byte> = [1: 2, 200: 201]\nd[7] = 8\nprint(d)\nprint(d[200])\nprint(7 in d)\nprint(d.remove(1)!)\nprint(d.len())",
        "[1: 2, 200: 201, 7: 8]\n201\ntrue\n2\n2",
    )]);
}

#[test]
fn generic_code_takes_a_byte_for_ord_but_not_num() {
    let mx = "func mx<T: Ord>(a: T, b: T): T = if a > b then a else b\nlet a: Byte = 200\nlet b: Byte = 100\n";
    check(&[(&format!("{mx}let m: Byte = mx(b, a)\nprint(m)"), "200")]);
    let e = error("func ad<T: Num>(a: T, b: T): T = a + b\nlet a: Byte = 1\nad(a, a)");
    assert!(e.contains("Byte"), "{e}");
}

#[test]
fn read_and_json_check_the_range() {
    check(&[
        ("let xs: List<Byte> = [0, 255]\nlet back: List<Byte> | ReadError = read(repr(xs))\nprint(back == xs)", "true"),
        ("let b: Byte | ReadError = read(\"256\")\nprint(b)", "ReadError(msg=\"expected a Byte (0 to 255)\", offset=0)"),
        ("let xs: List<Byte> | JsonError = json.parse(\"[0, 255]\")\nprint(xs)", "[0, 255]"),
        ("let xs: List<Byte> | JsonError = json.parse(\"[0, -1]\")\nprint(xs)", "JsonError(msg=\"expected a Byte (0 to 255)\", offset=0)"),
        ("let xs: List<Byte> = [0, 255]\nprint(json.to_str(xs))", "[0,255]"),
    ]);
    for src in ["let x: Int | Byte | ReadError = read(\"1\")", "let x: Int | Byte | JsonError = json.parse(\"1\")"] {
        assert!(error(src).contains("number"), "{src}");
    }
}

#[test]
fn bytes_persist_across_repl_entries() {
    let mut s = FrogState::new();
    s.eval("mut b: Byte = 200").unwrap();
    s.eval("mut xs: List<Byte> = [1, 2]").unwrap();
    s.eval("b = 250\nxs.push(b)").unwrap();
    assert!(matches!(s.eval("b").unwrap().0, FrogValue::Byte(250)));
    assert!(matches!(s.eval("xs[2] + b").unwrap().0, FrogValue::Int(500)));
}

#[frog_fn]
fn double(b: u8) -> u8 { b.wrapping_mul(2) }

#[frog_fn]
fn total(bytes: &[u8]) -> i64 { bytes.iter().map(|b| *b as i64).sum() }

#[frog_fn]
fn reversed(mut bytes: Vec<u8>) -> Vec<u8> { bytes.reverse(); bytes }

#[frog_fn]
fn flags(on: Vec<bool>) -> Vec<bool> { on.into_iter().map(|b| !b).collect() }

#[test]
fn host_functions_take_and_return_bytes() {
    let mut s = FrogState::builder()
        .func(double_host()).func(total_host()).func(reversed_host()).func(flags_host())
        .build().unwrap();
    s.eval("let xs: List<Byte> = [1, 2, 255]").unwrap();
    for (src, want) in [
        ("double(100) == 200", true), ("total(xs) == 258", true), ("total([]) == 0", true),
        ("reversed(xs) == [255, 2, 1]", true), ("flags([true, false, true]) == [false, true, false]", true),
    ] {
        let v = s.eval(src).unwrap_or_else(|e| panic!("{src}: {e:?}")).0;
        assert!(matches!(v, FrogValue::Bool(b) if b == want), "{src}: {v:?}");
    }
}

/// Arithmetic on `Byte`s and literals goes into a declared `Byte`: exact until
/// the end, then checked.
#[test]
fn byte_arithmetic_narrows_into_a_byte_destination() {
    with_b(&[
        ("{ let m: Byte = (b + c) / 2\n m }", "150"),
        ("{ let m: Byte = b - c * 2\n m }", "0"),
        ("{ let m: Byte = if b > c then b else b + 1\n m }", "200"),
        ("{ let m: Byte = if b < c then b else b + 1\n m }", "201"),
        ("{ let m: Byte? = b + 5\n m }", "205"),
        ("{ let m: List<Byte> = [b, b + 1, 3]\n m }", "[200, 201, 3]"),
        ("{ mut v = c\n v = v + 1\n v }", "101"),
        ("{ mut xs = [b]\n xs.push(c + 1)\n xs[0] = c + 2\n xs }", "[102, 101]"),
        // With nowhere declared to go, it is an Int.
        ("{ let n = b + c\n n }", "300"),
    ]);
    check(&[
        ("func f(x: Byte): Byte = x + 1\nlet a: Byte = 1\nprint(f(a + 1))", "3"),
        ("data P(k: Byte)\nlet a: Byte = 1\nmut p = P(k=a + 1)\np.k = p.k * 3\nprint(p)", "P(k=6)"),
        ("let a: Byte = 1\nmut d: Dict<Byte, Str> = [:]\nd[a + 1] = \"x\"\nprint(d[a + 1])\nprint(d.get(2))\nprint(d.get(a + 1))", "x\n\"x\"\n\"x\""),
    ]);
}

#[test]
fn a_narrowing_that_does_not_fit_aborts() {
    for (e, n) in [("let m: Byte = b + c", "300"), ("let m: Byte = c - b", "-100"), ("mut xs = [b]\nxs.push(b + 56)", "256")] {
        let out = common::run_raw(&format!("{B}{e}\nprint(\"unreachable\")"));
        assert_ne!(out.status, Some(0), "{e}");
        assert!(out.stderr.contains(&format!("{n} doesn't fit in a Byte")), "{e}\n{}", out.stderr);
        assert!(!out.stdout.contains("unreachable"), "{e}");
    }
}

/// Nothing in the source of these says `Byte`, so none of them may abort.
#[test]
fn looking_for_a_number_among_bytes_never_narrows() {
    with_b(&[
        ("(b + c) in [b, c]", "false"), ("(c + c) in [b, c]", "true"), ("300 in [b, c]", "false"),
        ("b + c == b", "false"),
    ]);
    let e = error("func mx<T: Ord>(a: T, b: T): T = a\nlet a: Byte = 255\nmx(a, a + 1)");
    assert!(e.contains("Byte"), "{e}");
}
