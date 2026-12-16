//! `plans/COMPTIME.md` — compile-time code.
//!
//! Stage 1 (§5): validated annotations are kept in one table, keyed by what
//! they're attached to (type, field, variant, function, parameter); variant
//! and parameter placements; arguments are constants that can be lists and
//! fieldless variants; `#deny` is an ordinary prelude annotation.

mod common;
use common::run_raw;

use froglang_core::frontend::typeck::{AnnotationTarget, AnnotationValue, ConstValue};
use froglang_core::state::FrogState;

fn state(src: &str) -> FrogState {
    let mut st = FrogState::with_stdlib().unwrap();
    if let Err(e) = st.eval(src) { panic!("{src}\n=> {e}"); }
    st
}

fn on(st: &FrogState, target: AnnotationTarget) -> Vec<AnnotationValue> {
    st.tc.annotations_on(&target).to_vec()
}

fn s(v: &str) -> ConstValue { ConstValue::Str(v.to_string()) }

fn variant(union: &str, v: &str) -> ConstValue {
    ConstValue::Variant { union: union.to_string(), variant: v.to_string() }
}

const DB: &str = r#"
annotation table(name: Str)
annotation column(name: Str, nullable: Bool = false)
annotation primary_key
#table("people")
data Person(
    id: Int        #primary_key
    first: Str     #column(name = "first_name")
    note: Str?     #column(name = "note", nullable)
)
1
"#;

#[test]
fn a_type_annotation_is_recorded_on_the_type() {
    let st = state(DB);
    let anns = on(&st, AnnotationTarget::Type("Person".into()));
    assert_eq!(anns, vec![AnnotationValue { name: "table".into(), fields: vec![("name".into(), s("people"))] }]);
}

#[test]
fn field_annotations_are_recorded_per_field_with_defaults_filled_in() {
    let st = state(DB);
    let field = |f: &str| on(&st, AnnotationTarget::Field { owner: "Person".into(), field: f.into() });
    assert_eq!(field("id"), vec![AnnotationValue { name: "primary_key".into(), fields: vec![] }]);
    assert_eq!(field("first")[0].fields, vec![("name".into(), s("first_name")), ("nullable".into(), ConstValue::Bool(false))]);
    assert_eq!(field("note")[0].get("nullable"), Some(&ConstValue::Bool(true)));
}

#[test]
fn an_unannotated_declaration_has_no_entries() {
    let st = state("data P(x: Int)\n1");
    assert!(on(&st, AnnotationTarget::Type("P".into())).is_empty());
    assert!(on(&st, AnnotationTarget::Field { owner: "P".into(), field: "x".into() }).is_empty());
}

#[test]
fn a_whole_variant_annotation_is_recorded_on_the_variant() {
    let st = state("annotation tag(name: Str)\ndata Block is #tag(\"text\") Text(text: Str) | #tag(\"image\") Image(url: Str) | Empty\n1");
    let v = |n: &str| on(&st, AnnotationTarget::Variant { union: "Block".into(), variant: n.into() });
    assert_eq!(v("Text")[0].get("name"), Some(&s("text")));
    assert_eq!(v("Image")[0].get("name"), Some(&s("image")));
    assert!(v("Empty").is_empty());
}

#[test]
fn a_variant_annotation_can_lead_its_own_line() {
    let st = state("annotation tag(name: Str)\ndata Block is\n    #tag(\"text\")\n    Text(text: Str)\n  | Empty\n1");
    assert_eq!(on(&st, AnnotationTarget::Variant { union: "Block".into(), variant: "Text".into() }).len(), 1);
}

#[test]
fn variant_field_annotations_are_keyed_by_the_variant() {
    let st = state("annotation describe(text: Str)\ndata S(id: Int #describe(\"common\")) is A(x: Int #describe(\"an x\")) | B\n1");
    let f = |owner: &str, field: &str| on(&st, AnnotationTarget::Field { owner: owner.into(), field: field.into() });
    assert_eq!(f("S.A", "x")[0].get("text"), Some(&s("an x")));
    // Common fields belong to every variant.
    assert_eq!(f("S.A", "id")[0].get("text"), Some(&s("common")));
    assert_eq!(f("S.B", "id")[0].get("text"), Some(&s("common")));
}

#[test]
fn function_and_parameter_annotations_are_recorded() {
    let st = state(r#"
annotation tool(description: Str)
annotation describe(text: Str)
#tool("Add two numbers")
func add(#describe("left") a: Int, b: Int #describe("right")): Int = a + b
add(1, 2)
"#);
    assert_eq!(on(&st, AnnotationTarget::Function("add".into()))[0].get("description"), Some(&s("Add two numbers")));
    let p = |n: &str| on(&st, AnnotationTarget::Param { function: "add".into(), param: n.into() });
    assert_eq!(p("a")[0].get("text"), Some(&s("left")));
    assert_eq!(p("b")[0].get("text"), Some(&s("right")));
}

#[test]
fn a_parameter_annotation_does_not_change_the_function() {
    let out = run_raw("annotation unit(name: Str)\nfunc f(\n    #unit(\"m\") x: Int,\n    y: Int #unit(\"s\")\n): Int = x * y\nprint(f(6, 7))");
    assert_eq!(out.stdout, "42\n");
}

#[test]
fn trait_and_impl_member_parameters_are_keyed_by_owner() {
    let st = state(r#"
annotation note(text: Str)
trait Greet { func greet(#note("who") g: Self): Str }
data P(name: Str) provides Greet { func greet(#note("impl") p: P): Str = "hi ${p.name}" }
1
"#);
    let p = |f: &str, n: &str| on(&st, AnnotationTarget::Param { function: f.into(), param: n.into() });
    assert_eq!(p("Greet.greet", "g")[0].get("text"), Some(&s("who")));
    assert_eq!(p("P.greet", "p")[0].get("text"), Some(&s("impl")));
}

#[test]
fn an_unknown_annotation_on_a_parameter_is_an_error() {
    let out = run_raw("func f(#nope x: Int): Int = x\nf(1)");
    assert_ne!(out.status, Some(0));
    assert!(out.stdout.contains("unknown annotation '#nope'"), "{}", out.stdout);
}

#[test]
fn an_unknown_annotation_on_a_variant_is_an_error() {
    let out = run_raw("data S is #nope A | B\n1");
    assert_ne!(out.status, Some(0));
    assert!(out.stdout.contains("unknown annotation '#nope'"), "{}", out.stdout);
}

// ── constant arguments: lists and fieldless variants ────────────────────────

#[test]
fn an_annotation_argument_can_be_a_fieldless_variant() {
    let st = state("data Case is snake | camel\nannotation rename(case: Case)\n#rename(camel)\ndata P(x: Int)\n1");
    assert_eq!(on(&st, AnnotationTarget::Type("P".into()))[0].get("case"), Some(&variant("Case", "camel")));
}

#[test]
fn an_annotation_field_can_be_typed_by_a_union_declared_after_it() {
    // Annotation declarations are resolved after every `data` of the block.
    let st = state("annotation rename(case: Case)\n#rename(snake)\ndata P(x: Int)\ndata Case is snake | camel\n1");
    assert_eq!(on(&st, AnnotationTarget::Type("P".into()))[0].get("case"), Some(&variant("Case", "snake")));
}

#[test]
fn a_variant_of_the_wrong_union_is_a_type_error() {
    let out = run_raw("data Case is snake | camel\ndata Other is thing\nannotation rename(case: Case)\n#rename(thing)\ndata P(x: Int)\n1");
    assert_ne!(out.status, Some(0));
    assert!(out.stdout.contains("got Other.thing"), "{}", out.stdout);
}

#[test]
fn a_variant_with_fields_is_not_a_constant() {
    let out = run_raw("data Case is snake | custom(sep: Str)\nannotation rename(case: Case)\n#rename(custom)\ndata P(x: Int)\n1");
    assert_ne!(out.status, Some(0));
    assert!(out.stdout.contains("variant 'custom' has fields"), "{}", out.stdout);
}

#[test]
fn a_list_argument_takes_a_list_literal_or_positional_elements() {
    let st = state(r#"
annotation tags(names: List<Str>)
#tags(["a", "b"])
data P(x: Int)
#tags("c", "d")
data Q(x: Int)
#tags(names = [])
data R(x: Int)
1
"#);
    let names = |t: &str| on(&st, AnnotationTarget::Type(t.into()))[0].get("names").cloned();
    assert_eq!(names("P"), Some(ConstValue::List(vec![s("a"), s("b")])));
    assert_eq!(names("Q"), Some(ConstValue::List(vec![s("c"), s("d")])));
    assert_eq!(names("R"), Some(ConstValue::List(vec![])));
}

#[test]
fn a_list_of_the_wrong_element_type_is_a_type_error() {
    let out = run_raw("annotation tags(names: List<Str>)\n#tags(1, 2)\ndata P(x: Int)\n1");
    assert_ne!(out.status, Some(0));
    assert!(out.stdout.contains("expected List<Str>, got List<Int>"), "{}", out.stdout);
}

#[test]
fn a_struct_field_default_can_be_a_variant_or_a_list() {
    let out = run_raw("data Case is snake | camel\ndata P(c: Case = camel, xs: List<Int> = [1, 2])\nlet p = P()\nprint(p.c)\nprint(p.xs)");
    assert_eq!(out.stdout, "Case.camel()\n[1, 2]\n", "{}", out.stdout);
}

#[test]
fn a_variant_argument_declared_in_an_imported_module_resolves() {
    let dir = std::env::temp_dir().join(format!("frog_comptime_mod_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lib.frog"), "data Case is snake | camel\nannotation rename(case: Case)\n#rename(camel)\ndata P(x: Int)\n").unwrap();
    std::fs::write(dir.join("main.frog"), "import \"./lib.frog\" as lib\nprint(lib.P(x = 1).x)\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_froglang-core"))
        .args(["run", dir.join("main.frog").to_str().unwrap()]).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1\n");
}

// ── REPL behaviour ──────────────────────────────────────────────────────────

#[test]
fn a_redeclared_function_replaces_its_annotations() {
    let mut st = state("annotation tool(description: Str)\n#tool(\"first\")\nfunc f(#tool(\"p\") x: Int): Int = x\n1");
    st.eval("#tool(\"second\")\nfunc f(x: Int): Int = x\n1").unwrap();
    assert_eq!(on(&st, AnnotationTarget::Function("f".into())).len(), 1);
    assert_eq!(on(&st, AnnotationTarget::Function("f".into()))[0].get("description"), Some(&s("second")));
    assert!(on(&st, AnnotationTarget::Param { function: "f".into(), param: "x".into() }).is_empty());
}

#[test]
fn a_failed_entry_records_nothing() {
    let mut st = state("annotation tool(description: Str)\n1");
    assert!(st.eval("#tool(\"t\")\nfunc f(x: Int): Int = x + \"a\"\n1").is_err());
    assert!(on(&st, AnnotationTarget::Function("f".into())).is_empty());
}
