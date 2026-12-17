//! The `implicit-copy` lint (`plans/NOGC.md` §1.4, item 5): `frog check
//! --copies` compiles a program to a native object without running it and
//! lists every deep copy codegen made because a consumer kept a value that
//! something else still owns. Copies are implicit by design; this is how they
//! are made visible.

use std::process::Command;

const FROG: &str = env!("CARGO_BIN_EXE_froglang-core");

fn copies(src: &str) -> (String, bool) {
    let out = Command::new(FROG).args(["check", "--copies", src]).output().unwrap();
    (String::from_utf8_lossy(&out.stdout).into_owned(), out.status.success())
}

#[test]
fn a_function_that_only_reads_its_list_makes_no_copy() {
    let (out, ok) = copies(
        "func total(xs: List<Int>): Int = {\n mut t = 0\n for x in xs do t = t + x\n t\n}\n\
         func f(): Int = {\n let a = [1, 2, 3]\n total(a) + total(a)\n}\n\
         f()");
    assert!(ok, "{out}");
    assert!(out.contains("0 implicit copies"), "{out}");
}

#[test]
fn binding_a_live_list_to_a_second_name_is_reported_with_its_location() {
    let (out, ok) = copies(
        "func f(): Int = {\n let a = [1, 2, 3]\n let b = a\n a[0] + b[0]\n}\nf()");
    assert!(ok, "{out}");
    assert!(out.contains("warning: implicit-copy: deep copy of a `List<Int>` value"), "{out}");
    assert!(out.contains("<check>:3:"), "{out}");
    assert!(out.contains("1 implicit copy"), "{out}");
}

#[test]
fn moving_a_list_at_its_last_use_is_not_a_copy() {
    let (out, ok) = copies(
        "func f(): Int = {\n let a = [1, 2, 3]\n let b = a\n b[0]\n}\nf()");
    assert!(ok, "{out}");
    assert!(out.contains("0 implicit copies"), "{out}");
}

#[test]
fn pushing_a_list_that_is_still_in_use_is_a_copy() {
    let (out, ok) = copies(
        "func f(): Int = {\n let a = [1]\n mut s = [[0]]\n push(mut s, a)\n a[0] + s[1][0]\n}\nf()");
    assert!(ok, "{out}");
    assert!(out.contains("1 implicit copy"), "{out}");
}

#[test]
fn the_flag_may_follow_the_input_and_plain_check_is_unchanged() {
    let out = Command::new(FROG).args(["check", "1 + 1", "--copies"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("0 implicit copies"));
    let plain = Command::new(FROG).args(["check", "1 + 1"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&plain.stdout), ":: Int\n");
}

#[test]
fn a_type_error_is_still_reported_as_an_error() {
    let out = Command::new(FROG).args(["check", "--copies", "1 + \"a\""]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Type error"));
}

const DENIED: &str = "#deny(implicit_copy)\nfunc f(): Int = {\n let a = [1, 2, 3]\n let b = a\n a[0] + b[0]\n}\nf()";

#[test]
fn copy_makes_an_explicit_deep_copy_that_is_not_reported() {
    let (out, ok) = copies(
        "func f(): Int = {\n let a = [1, 2, 3]\n let b = copy(a)\n a[0] + b[0]\n}\nf()");
    assert!(ok, "{out}");
    assert!(out.contains("0 implicit copies"), "{out}");
}

#[test]
fn copy_is_independent_of_the_original() {
    let out = Command::new(FROG)
        .args(["run", "func f(): Int = {\n mut a = [1, 2, 3]\n let b = copy(a)\n a[0] = 9\n b[0] * 10 + a[0]\n}\nprint(\"${f()}\")"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "19");
}

#[test]
fn copy_works_on_strings_scalars_and_structs() {
    let out = Command::new(FROG)
        .args(["run", "data P(name: Str, n: Int)\nlet p = P(name=\"x\", n=2)\nlet q = copy(p)\ncopy(\"ab\") + q.name + \"${copy(3) + p.n}\""]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "abx5");
}

#[test]
fn deny_turns_an_implicit_copy_into_an_error_at_the_same_location() {
    let (out, ok) = copies(DENIED);
    assert!(!ok, "{out}");
    assert!(out.contains("error: implicit-copy denied: deep copy of a `List<Int>` value"), "{out}");
    assert!(out.contains("<check>:4:"), "{out}");
}

#[test]
fn deny_accepts_an_explicit_copy_and_leaves_other_functions_alone() {
    let (out, ok) = copies(
        "#deny(implicit_copy)\nfunc f(): Int = {\n let a = [1, 2, 3]\n let b = copy(a)\n a[0] + b[0]\n}\n\
         func g(): Int = {\n let a = [1]\n let b = a\n a[0] + b[0]\n}\nf() + g()");
    assert!(ok, "{out}");
    assert!(out.contains("1 implicit copy"), "{out}");
}

#[test]
fn deny_is_an_error_in_build_and_run() {
    let build = Command::new(FROG).args(["build", DENIED, "-o", "/tmp/frog_deny_test"]).output().unwrap();
    assert!(!build.status.success());
    assert!(String::from_utf8_lossy(&build.stdout).contains("implicit-copy denied"));
    let run = Command::new(FROG).args(["run", DENIED]).output().unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stdout).contains("implicit-copy denied"), "{}", String::from_utf8_lossy(&run.stdout));
}

#[test]
fn a_failed_denied_entry_leaves_the_state_usable() {
    use froglang_core::state::FrogState;
    let mut st = FrogState::with_stdlib().unwrap();
    assert!(st.eval(DENIED).is_err());
    let (v, _) = st.eval("func f(): Int = 7\nf()").unwrap();
    assert_eq!(v.display_str(), "7");
}

#[test]
fn an_unknown_lint_is_rejected() {
    let out = Command::new(FROG).args(["check", "#deny(nothing)\nfunc f(): Int = 1\nf()"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("'nothing' is not a constant"));
}

#[test]
fn the_old_dashed_lint_spelling_points_at_the_new_one() {
    let out = Command::new(FROG).args(["check", "#deny(implicit-copy)\nfunc f(): Int = 1\nf()"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("did you mean `implicit_copy`?"), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn deny_is_an_ordinary_prelude_annotation() {
    // Declared in the compiler prelude (`annotation deny(lints: List<Lint>)`),
    // so the explicit list form and a qualified-free variant both work, and
    // `Lint` is an ordinary type.
    let (out, ok) = copies(&DENIED.replace("#deny(implicit_copy)", "#deny(lints = [implicit_copy])"));
    assert!(!ok, "{out}");
    assert!(out.contains("implicit-copy denied"), "{out}");
    let out = Command::new(FROG).args(["run", "let l: Lint = implicit_copy\nprint(l)"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Lint.implicit_copy()");
}
