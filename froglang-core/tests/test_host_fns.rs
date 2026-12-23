//! Regression/integration tests for the host-function embedding API
//! (`FrogState::builder()`, `#[frog_fn]`) — `plans/EMBEDDING.md`.
//!
//! These drive `FrogState` in-process like `test_state.rs`, since the
//! whole point is exercising the real GC/JIT path a `#[frog_fn]`-generated
//! shim runs under, not just that the Rust side compiles.

use froglang_core::frog_fn;
use froglang_core::state::{FrogState, FrogValue};

fn int(v: &FrogValue) -> i64 {
    match v {
        FrogValue::Int(n) => *n,
        other => panic!("expected Int, got {:?}", other),
    }
}

fn string(v: &FrogValue) -> String {
    match v {
        FrogValue::Str(s) => s.clone(),
        other => panic!("expected Str, got {:?}", other),
    }
}

#[frog_fn]
fn host_add(a: i64, b: i64) -> i64 {
    a + b
}

#[test]
fn scalar_args_and_return_round_trip() {
    let mut s = FrogState::builder().func(host_add_host()).build().unwrap();
    let (v, _) = s.eval("host_add(2, 3)").unwrap();
    assert_eq!(int(&v), 5);
}

#[frog_fn]
fn shout(s: String) -> String {
    format!("{}!", s.to_uppercase())
}

#[test]
fn str_arg_and_return_round_trip_and_persist_across_entries() {
    let mut s = FrogState::builder().func(shout_host()).build().unwrap();
    let (v, _) = s.eval("let r = shout(\"hi\")\nr").unwrap();
    assert_eq!(string(&v), "HI!");

    // The returned Str is owned by the binding `r`, so a later entry can
    // still read it.
    let (v2, _) = s.eval("r").unwrap();
    assert_eq!(string(&v2), "HI!");
}

#[frog_fn]
fn double_all(xs: Vec<i64>) -> Vec<i64> {
    xs.into_iter().map(|x| x * 2).collect()
}

#[test]
fn list_arg_and_return_round_trip() {
    let mut s = FrogState::builder().func(double_all_host()).build().unwrap();
    let (v, _) = s.eval("double_all([1, 2, 3])").unwrap();
    match v {
        FrogValue::List(items) => {
            assert_eq!(items.iter().map(int).collect::<Vec<_>>(), vec![2, 4, 6]);
        }
        other => panic!("expected List, got {:?}", other),
    }
}

#[frog_fn]
fn double_values(d: std::collections::HashMap<String, i64>) -> std::collections::HashMap<String, i64> {
    d.into_iter().map(|(k, v)| (k, v * 2)).collect()
}

#[test]
fn dict_arg_and_return_round_trip() {
    let mut s = FrogState::builder().func(double_values_host()).build().unwrap();
    let (v, _) = s.eval(r#"double_values(["a": 1, "b": 2])"#).unwrap();
    match v {
        FrogValue::Dict(pairs) => {
            let mut got: Vec<(String, i64)> = pairs.iter().map(|(k, v)| (string(k), int(v))).collect();
            got.sort();
            assert_eq!(got, vec![("a".to_string(), 2), ("b".to_string(), 4)]);
        }
        other => panic!("expected Dict, got {:?}", other),
    }
}

#[test]
fn dict_returned_from_a_host_fn_persists_across_entries() {
    let mut s = FrogState::builder().func(double_values_host()).build().unwrap();
    let (v, _) = s.eval(r#"let r = double_values(["a": 1])
r"#).unwrap();
    match &v {
        FrogValue::Dict(pairs) => assert_eq!(pairs.len(), 1),
        other => panic!("expected Dict, got {:?}", other),
    }
    let (v2, _) = s.eval("r").unwrap();
    match v2 {
        FrogValue::Dict(pairs) => {
            assert_eq!(pairs.len(), 1);
            assert_eq!(string(&pairs[0].0), "a");
            assert_eq!(int(&pairs[0].1), 2);
        }
        other => panic!("expected Dict, got {:?}", other),
    }
}

/// Registering a name the frontend already matches specially must fail at
/// `build()`, not silently shadow it or panic deep inside codegen.
#[test]
fn reserved_name_is_rejected_at_build() {
    #[frog_fn]
    fn host_print(_s: String) {}

    // `host_print_host()`'s frog name is "host_print", not reserved — swap
    // in a hand-built descriptor claiming "print" to hit the check.
    let mut host = host_print_host();
    host.name = "print";
    let err = match froglang_core::state::FrogState::builder().func(host).build() {
        Ok(_) => panic!("expected build() to reject the reserved name 'print'"),
        Err(e) => e,
    };
    assert!(format!("{}", err).contains("reserved"), "error should mention the reserved name: {}", err);
}

#[test]
fn duplicate_registration_is_rejected_at_build() {
    let err = match FrogState::builder().func(host_add_host()).func(host_add_host()).build() {
        Ok(_) => panic!("expected build() to reject a duplicate registration"),
        Err(e) => e,
    };
    assert!(format!("{}", err).contains("more than once"), "{}", err);
}

/// A host function called with the wrong argument type is an ordinary type
/// error at the call site, not a codegen panic.
#[test]
fn type_mismatch_is_a_clean_type_error() {
    let mut s = FrogState::builder().func(host_add_host()).build().unwrap();
    let err = s.eval("host_add(\"x\", 1)").unwrap_err();
    assert!(matches!(err, froglang_core::state::FrogError::Type(_)), "{:?}", err);
}

/// A host function that allocates several values before any of them is
/// written into `out` hands every one of them to the caller.
#[frog_fn]
fn build_three_strings(a: String, b: String, c: String) -> Vec<String> {
    vec![a, b, c]
}

#[test]
fn multiple_allocations_in_one_host_call_all_survive() {
    let mut s = FrogState::builder().func(build_three_strings_host()).build().unwrap();
    let (v, _) = s.eval(r#"build_three_strings("a", "b", "c")"#).unwrap();
    match v {
        FrogValue::List(items) => {
            assert_eq!(items.iter().map(string).collect::<Vec<_>>(), vec!["a", "b", "c"]);
        }
        other => panic!("expected List, got {:?}", other),
    }
}

/// A host function that returns `()` and takes further arguments after
/// another `()`-typed one must keep every argument's slot correctly
/// aligned — `FromFrog for ()`'s `SLOTS` used to disagree with codegen's
/// one-slot-per-`None`-arg layout, misaligning any argument after it.
#[frog_fn]
fn take_unit_then_int(_u: (), n: i64) -> i64 {
    n
}

#[test]
fn a_unit_argument_does_not_misalign_the_argument_after_it() {
    let mut s = FrogState::builder().func(take_unit_then_int_host()).build().unwrap();
    let (v, _) = s.eval("take_unit_then_int(heap_dump(), 42)").unwrap();
    assert_eq!(int(&v), 42);
}

/// A user `func` sharing a registered host function's name must be
/// rejected at typeck, not silently hijack the host call site (codegen
/// routes calls by name alone, ignoring what the name is actually bound
/// to).
#[test]
fn a_func_redefining_a_host_name_is_a_clean_type_error() {
    let mut s = FrogState::builder().func(host_add_host()).build().unwrap();
    let err = s.eval("func host_add(a: Int, b: Int): Int = a * b\nhost_add(3, 4)").unwrap_err();
    match &err {
        froglang_core::state::FrogError::Type(msg) => {
            assert!(msg.contains("host_add"), "{}", msg);
        }
        other => panic!("expected a clean Type error, got {:?}", other),
    }
}

// ── Borrowed arguments ───────────────────────────────────────────────────────
//
// `&str` reads the caller's `Str` in place, including through a `List` or a
// `Dict`, and a result may be built from what was borrowed.

#[frog_fn]
fn longest<'a>(xs: Vec<&'a str>, fallback: &'a str) -> &'a str {
    xs.into_iter().max_by_key(|s| s.len()).unwrap_or(fallback)
}

#[frog_fn]
fn halves(s: &str) -> Vec<&str> {
    let (a, b) = s.split_at(s.len() / 2);
    vec![a, b]
}

#[frog_fn]
fn total_for(d: std::collections::HashMap<&str, i64>, prefix: &str) -> i64 {
    d.iter().filter(|(k, _)| k.starts_with(prefix)).map(|(_, v)| v).sum()
}

#[test]
fn borrowed_str_arguments_round_trip_and_stay_owned_by_the_caller() {
    let mut s = FrogState::builder().func(longest_host()).func(halves_host()).build().unwrap();
    s.eval("let words = [\"a\", \"abc\", \"ab\"]\nlet w = longest(words, \"none\")").unwrap();
    assert_eq!(string(&s.eval("w").unwrap().0), "abc");
    // The argument was only lent: the list and its strings are intact.
    assert_eq!(string(&s.eval("words[1] + words[0]").unwrap().0), "abca");
    assert_eq!(string(&s.eval("longest(halves(\"\"), \"x\")").unwrap().0), "");
    assert_eq!(string(&s.eval("longest([], \"none\")").unwrap().0), "none");
    assert_eq!(string(&s.eval("halves(\"left\" + \"over\")[1]").unwrap().0), "over");
}

#[test]
fn borrowed_dict_keys_round_trip_including_an_empty_dict() {
    let mut s = FrogState::builder().func(total_for_host()).build().unwrap();
    assert_eq!(int(&s.eval("total_for([\"ab\": 1, \"ac\": 2, \"b\": 4], \"a\")").unwrap().0), 3);
    s.eval("mut d: Dict<Str, Int> = [\"a\": 1]\nd.remove(\"a\")").unwrap();
    assert_eq!(int(&s.eval("total_for(d, \"a\")").unwrap().0), 0);
    assert_eq!(int(&s.eval("let e: Dict<Str, Int> = [:]\ntotal_for(e, \"a\")").unwrap().0), 0);
}
