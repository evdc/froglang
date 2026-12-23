//! `T(x)` and `x.T()`, for the builtin types (`TypeChecker::lower_conversion`).

mod common;
use common::run;
use froglang_core::state::FrogState;

fn error(src: &str) -> String {
    match FrogState::new().eval(src) {
        Ok((v, _)) => panic!("expected an error, got {v:?}\n{src}"),
        Err(e) => format!("{e:?}"),
    }
}

#[test]
fn both_forms_convert() {
    for (e, want) in [
        ("Int(\"3\")! + 1", "4"),
        ("\" 42 \".trim().Int()! + 1", "43"),
        ("Int(\"x\")", "ErrMsg(msg=\"\\\"x\\\" is not an Int\")"),
        ("\"x\".Int() catch 7", "7"),
        ("Float(\"2.5\")", "2.5"),
        ("Bool(\"true\")", "true"),
        ("Byte(200 + 55)", "255"),
        ("Byte(200 + 56)", "ErrMsg(msg=\"256 doesn't fit in a Byte\")"),
        // One that can't fail is not a union.
        ("Float(3) / 2.0", "1.5"),
        ("3.Float()", "3.0"),
        ("Int(Byte(7)) + 1", "8"),
        ("Byte(1) + Byte(2) == Byte(3)", "true"),
        ("Int(5) + Int(\"5\")!", "10"),
        ("[for s in [\"1\", \"z\"] do Int(s) catch 0]", "[1, 0]"),
    ] {
        assert_eq!(run(&format!("print({e})")).trim_end(), want, "{e}");
    }
}

/// `Str(x)` is `"${x}"`, so it takes anything with `Show`.
#[test]
fn str_converts_anything_that_prints() {
    let src = "data P(a: Int)\nfunc sh<T>(x: T): Str = Str(x)\n\
               print(Str(1.0) + Str(true) + Str([1, 2]) + Str(\"raw\") + 4.Str() + P(a=1).Str() + sh(\"q\") + sh(2))";
    assert_eq!(run(src), "1.0true[1, 2]raw4P(a=1)q2\n");
}

#[test]
fn a_conversion_that_does_not_exist_is_an_error() {
    for (src, want) in [
        ("Int(1.5)", "Int can't be made from Float"),
        ("[1].Int()", "Int can't be made from List<Int>"),
        ("Byte(300)", "300 doesn't fit in a Byte"),
        ("Int(1, 2)", "expected 1, got 2"),
        ("\"1\".Int(2)", "expected 0, got 1"),
        ("let f = [x] -> Int(x)", "cannot infer what Int is converting from"),
        ("to_int(\"3\")", "Unbound variable to_int"),
    ] {
        let e = error(src);
        assert!(e.contains(want), "{src}\n{e}");
    }
}

#[test]
fn a_function_named_like_a_type_shadows_the_conversion() {
    assert_eq!(run("func Int(s: Str): Int = 7\nprint(Int(\"3\"))\nprint(\"3\".Int())"), "7\n7\n");
}

/// The first of these used to panic in codegen.
#[test]
fn defining_a_function_twice_is_an_error() {
    for src in [
        "func f(x: Int): Int = 1\nfunc f(x: Str): Int = 2",
        "func f<T>(x: T): Int = 1\nfunc f<T>(x: T): Int = 2",
        "let f = [x] -> x + 1\nfunc f(x: Int): Int = 2",
        "func g(): Int = { func f(): Int = 1\n func f(): Int = 2\n f() }",
    ] {
        let e = error(src);
        assert!(e.contains("function 'f' is already defined"), "{src}\n{e}");
    }
    // A `let` shadows, here as anywhere. Each call means the `f` above it.
    for (src, want) in [
        ("let f = [x] -> x + 1\nprint(f(1))\nlet f = [x] -> x + 2\nprint(f(1))", "2\n3\n"),
        ("func f(x: Int): Int = 1\nfunc g(): Int = f(0)\nlet f = [x] -> x + 20\nprint(f(1))\nprint(g())", "21\n1\n"),
        ("let f: (Int -> Int) = [x] -> x + 1\nprint(f(1))\nlet f: (Int -> Int) = [x] -> f(x) * 10\nprint(f(1))", "2\n20\n"),
        ("let f = [x] -> x + 1\nlet f = [n] -> if n < 1 then 0 else n + f(n - 1)\nprint(f(4))", "10\n"),
    ] {
        assert_eq!(run(src), want, "{src}");
    }
    // An inner scope, or a later REPL entry, may still reuse the name.
    assert_eq!(run("func f(): Int = 1\nfunc g(): Int = { func f(): Int = 2\n f() }\nprint(g())\nprint(f())"), "2\n1\n");
    let mut s = FrogState::new();
    s.eval("func f(): Int = 1").unwrap();
    s.eval("func f(): Int = 2").unwrap();
    assert!(matches!(s.eval("f()").unwrap().0, froglang_core::state::FrogValue::Int(2)));
}
