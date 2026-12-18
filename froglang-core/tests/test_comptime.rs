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

#[test]
fn a_bare_bool_shorthand_survives_a_same_named_module_declaration() {
    let dir = std::env::temp_dir().join(format!("frog_comptime_bool_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lib.frog"), "annotation json(skip: Bool = false, name: Str = \"\")\nfunc skip(): Int = 1\ndata Q(a: Int #json(skip))\n").unwrap();
    std::fs::write(dir.join("main.frog"), "import \"./lib.frog\" as lib\nprint(1)\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_froglang-core"))
        .args(["run", dir.join("main.frog").to_str().unwrap()]).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1\n", "{}", String::from_utf8_lossy(&out.stderr));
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

#[test]
fn a_nested_function_does_not_clear_the_outer_functions_annotations() {
    let st = state("annotation tag(name: Str)\n#tag(\"outer\")\nfunc helper(x: Int): Int = x + 1\nfunc g(): Int = {\n    func helper(y: Int): Int = y * 2\n    helper(3)\n}\n1");
    let a = on(&st, AnnotationTarget::Function("helper".into()));
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].get("name"), Some(&s("outer")));
}

#[test]
fn same_named_nested_functions_do_not_collide() {
    let st = state("annotation tag(name: Str)\nfunc a(): Int = {\n    #tag(\"a\")\n    func h(): Int = 1\n    h()\n}\nfunc b(): Int = {\n    #tag(\"b\")\n    func h(): Int = 2\n    h()\n}\n1");
    let tagged: Vec<_> = st.tc.annotation_table().values().flatten().filter(|v| v.name == "tag").collect();
    assert_eq!(tagged.len(), 2);
    assert!(on(&st, AnnotationTarget::Function("h".into())).is_empty());
}

// ── stage 2: `const` declarations and constant evaluation ───────────────────

fn out(src: &str) -> String {
    let o = run_raw(src);
    assert_eq!(o.status, Some(0), "{src}\n=> {}", o.stdout);
    o.stdout
}

fn err(src: &str) -> String {
    let o = run_raw(src);
    assert_ne!(o.status, Some(0), "{src} should fail\n=> {}", o.stdout);
    o.stdout
}

#[test]
fn a_const_is_usable_anywhere_a_value_is() {
    assert_eq!(out("const LIMIT = 10 * 1024\nfunc f(x: Int): Int = x + LIMIT\nprint(LIMIT)\nprint(f(1))\nprint([LIMIT, 2])"),
        "10240\n10241\n[10240, 2]\n");
}

#[test]
fn const_arithmetic_follows_runtime_semantics() {
    assert_eq!(out("const A = 7 / 2\nconst B = 7 / 2.0\nconst C = -(3 - 5) * 2\nprint(A)\nprint(B)\nprint(C)"), "3\n3.5\n4\n");
}

#[test]
fn const_strings_comparisons_and_logic() {
    assert_eq!(out(r#"
const P = "app_"
const NAME = P + "users"
const BIG = 3 > 2 and not (1 == 2)
const LABEL = "${P}${10 * 2}"
print(NAME)
print(BIG)
print(LABEL)
"#), "app_users\ntrue\napp_20\n");
}

#[test]
fn consts_can_be_declared_in_any_order_within_a_block() {
    assert_eq!(out("const B = A + 1\nconst A = 1\nprint(B)"), "2\n");
}

#[test]
fn a_declared_type_is_checked_and_widens() {
    assert_eq!(out("const F: Float = 2\nconst O: Int? = 3\nprint(F)\nprint(O)"), "2.0\n3\n");
    assert!(err("const S: Str = 1\n1").contains("expected Str, got Int"));
}

#[test]
fn a_const_can_be_a_list_or_a_variant() {
    assert_eq!(out("data Case is snake | camel\nconst C = camel\nconst XS = [1, 2] + [3]\nprint(C)\nprint(XS)"),
        "Case.camel()\n[1, 2, 3]\n");
}

#[test]
fn a_const_names_an_annotation_argument_and_a_field_default() {
    let st = state(r#"
const PREFIX = "app_"
annotation column(name: Str)
data P(id: Int #column(PREFIX + "id"), n: Int = LIMIT - 1)
const LIMIT = 100
1
"#);
    assert_eq!(on(&st, AnnotationTarget::Field { owner: "P".into(), field: "id".into() })[0].get("name"), Some(&s("app_id")));
    assert_eq!(out("const LIMIT = 100\ndata P(n: Int = LIMIT - 1)\nprint(P().n)"), "99\n");
}

#[test]
fn a_function_local_const_is_scoped_to_its_body() {
    assert_eq!(out("func f(x: Int): Int = {\n    const STEP = 3\n    x * STEP\n}\nprint(f(2))"), "6\n");
    assert!(err("func f(): Int = {\n    const STEP = 3\n    STEP\n}\nprint(STEP)").contains("Unbound variable STEP"));
}

#[test]
fn a_parameter_shadows_a_const() {
    assert_eq!(out("const X = 1\nfunc f(X: Int): Int = X * 10\nprint(f(5))\nprint(X)"), "50\n1\n");
}

#[test]
fn a_const_is_not_reassignable() {
    assert!(err("const X = 1\nX = 2\n1").contains("'X' is a constant and can't be reassigned"));
}

#[test]
fn a_const_cannot_use_a_runtime_value_or_call_a_function() {
    assert!(err("let x = 3\nconst Y = x + 1\n1").contains("'x' is not a constant"));
    assert!(err("func f(): Int = 1\nconst Y = f()\n1").contains("function calls are not evaluated at compile time"));
}

#[test]
fn const_evaluation_errors() {
    assert!(err("const A = B + 1\nconst B = A\n1").contains("constant 'A' depends on itself"));
    assert!(err("const D = 1 / 0\n1").contains("division by zero in a constant"));
    assert!(err("const O = 9223372036854775807 + 1\n1").contains("integer overflow in a constant"));
    assert!(err("const M = 1 + \"a\"\n1").contains("can't apply `+` to the constants 1 and \"a\""));
    assert!(err("const X = 1\nconst X = 2\n1").contains("constant 'X' is declared twice"));
}

#[test]
fn a_const_persists_across_repl_entries() {
    let mut st = state("const LIMIT = 41\n1");
    let (v, _) = st.eval("LIMIT + 1").unwrap();
    assert_eq!(v.display_str(), "42");
    let (v, _) = st.eval("const MORE = LIMIT * 2\nMORE").unwrap();
    assert_eq!(v.display_str(), "82");
}

#[test]
fn a_const_is_importable() {
    let dir = std::env::temp_dir().join(format!("frog_comptime_const_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lib.frog"), "const LIMIT = 40\nconst PREFIX = \"p_\"\nfunc lim(): Int = LIMIT + 2\n").unwrap();
    std::fs::write(dir.join("main.frog"),
        "import \"./lib.frog\" { LIMIT, lim }\nimport \"./lib.frog\" as l\nconst MORE = LIMIT + 1\nprint(LIMIT)\nprint(lim())\nprint(l.PREFIX)\nprint(MORE)\n").unwrap();
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_froglang-core"))
        .args(["run", dir.join("main.frog").to_str().unwrap()]).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(String::from_utf8_lossy(&o.stdout), "40\n42\np_\n41\n");
}

// ── stage 3: `const if` / `const for`, reflection, `.[f]`, templates ────────

const PERSON: &str = r#"
annotation primary_key
annotation column(name: Str)
data Person(id: Int #primary_key, first: Str #column(name = "first_name"), age: Int)
"#;

fn with_person(src: &str) -> String { format!("{PERSON}{src}") }

#[test]
fn const_for_unrolls_over_fields_with_static_access() {
    assert_eq!(out(&with_person(r#"
func describe<T>(row: T): Str = {
    mut out = "${T.name}:"
    const for f in fields(T) do {
        const if f.has(#primary_key) then { out = out + " [pk]" } else { out = out + " ${f.name}=${row.[f]}" }
    }
    out
}
print(describe(Person(id = 1, first = "Ada", age = 36)))
"#)), "Person: [pk] first=Ada age=36\n");
}

#[test]
fn a_const_for_filter_and_annotation_values() {
    assert_eq!(out(&with_person(r#"
func column_name<T>(): List<Str> = {
    mut cols: List<Str> = []
    const for f in fields(T) if not f.has(#primary_key) do {
        const if f.has(#column) then cols.push(f.annotation(#column).name) else cols.push(f.name)
    }
    cols
}
print(column_name<Person>())
"#)), "[\"first_name\", \"age\"]\n");
}

#[test]
fn only_the_chosen_const_if_branch_is_type_checked() {
    // `row.[f] + 1` would not type-check for the `Str` field, and
    // `.len()` would not for the `Int` one.
    assert_eq!(out(r#"
data P(n: Int, s: Str, xs: List<Int>, o: Int?)
func kinds<T>(row: T): List<Str> = {
    mut out: List<Str> = []
    const for f in fields(T) do {
        const if f.type is Int then out.push("${f.name}: ${row.[f] + 1}")
        else if f.type is Str then out.push("${f.name}: ${row.[f].len()}")
        else if f.type is List then out.push("${f.name}: list")
        else out.push("${f.name}: other")
    }
    out
}
print(kinds(P(n = 1, s = "abc", xs = [], o = none)))
"#), "[\"n: 2\", \"s: 3\", \"xs: list\", \"o: other\"]\n");
}

#[test]
fn a_type_parameter_is_usable_in_type_positions_and_const_if() {
    assert_eq!(out(r#"
func zero_of<T>(): T = {
    let z: T = const if T is Int then 0 else ""
    z
}
print(zero_of<Int>() + 5)
print(zero_of<Str>() + "x")
"#), "5\nx\n");
}

#[test]
fn a_field_type_is_usable_as_a_type_argument() {
    // `show<f.type>(...)` instantiates a different instance per field type;
    // `T.name` is the declared name.
    assert_eq!(out(r#"
data Inner(a: Int, b: Str)
data Outer(name: Str, inner: Inner, count: Int)
func show<T>(x: T): Str = {
    const if T is Int then "${x}"
    else if T is Str then "\"${x}\""
    else {
        mut parts: List<Str> = []
        const for f in fields(T) do parts.push("${f.name}=${show<f.type>(x.[f])}")
        "${T.name}(${parts.join(", ")})"
    }
}
print(show(Outer(name = "o", inner = Inner(a = 1, b = "x"), count = 3)))
"#), "Outer(name=\"o\", inner=Inner(a=1, b=\"x\"), count=3)\n");
}

#[test]
fn recursion_calls_the_instance_instead_of_expanding_again() {
    assert_eq!(out(r#"
data Node(v: Int, next: Node?)
func depth<T>(x: T): Int = {
    mut d = 1
    const for f in fields(T) do {
        const if f.name == "next" then {
            let n = x.[f]
            if n is Node then { d = d + depth(n) } else { d = d }
        }
    }
    d
}
print(depth(Node(v = 1, next = Node(v = 2, next = Node(v = 3, next = none)))))
"#), "3\n");
}

#[test]
fn variants_reflects_a_nominal_union() {
    assert_eq!(out(r#"
annotation tag(name: Str)
data Shape is #tag("round") Circle(r: Float) | Rect(w: Int, h: Int) | Empty
func describe<T>(): List<Str> = {
    mut out: List<Str> = []
    const for v in variants(T) do {
        let tag = const if v.has(#tag) then v.annotation(#tag).name else "-"
        out.push("${v.name}/${fields(v.type).len}/${tag}")
    }
    out
}
print(describe<Shape>())
"#), "[\"Circle/1/round\", \"Rect/2/-\", \"Empty/0/-\"]\n");
}

#[test]
fn field_defaults_and_type_annotations_reflect() {
    assert_eq!(out(r#"
annotation table(name: Str)
#table("people")
data P(a: Int = 7, b: Str)
data Q(x: Int)
func table<T>(): Str = const if T.has(#table) then T.annotation(#table).name else T.name
func defaults<T>(): List<Int?> = {
    mut out: List<Int?> = []
    const for f in fields(T) do {
        const if f.type is Int then out.push(f.default) else out.push(none)
    }
    out
}
print(table<P>())
print(table<Q>())
print(defaults<P>())
"#), "people\nQ\n[7, none]\n");
}

#[test]
fn const_for_works_outside_a_template_on_a_concrete_type() {
    assert_eq!(out("data P(a: Int, b: Str)\nconst for f in fields(P) do print(f.name)\nfunc names(): List<Str> = {\n    mut out: List<Str> = []\n    const for f in fields(P) do out.push(f.name)\n    out\n}\nprint(names())"),
        "a\nb\n[\"a\", \"b\"]\n");
}

#[test]
fn const_for_over_a_constant_list() {
    assert_eq!(out("const SIZES = [1, 2, 3]\nmut total = 0\nconst for n in SIZES if n > 1 do { total = total + n * 10 }\nprint(total)"), "50\n");
}

#[test]
fn a_schema_builder_in_the_style_of_the_tool_harness() {
    assert_eq!(out(r#"
annotation describe(text: Str)
data ReadArgs(path: Str #describe("file to read"), limit: Int)
func json_type<T>(): Str = const if T is Int then "integer" else if T is Str then "string" else "object"
func schema<T>(): Dict<Str, Str> = {
    mut props: Dict<Str, Str> = [:]
    const for f in fields(T) do {
        props[f.name] = json_type<f.type>() + ": " + (const if f.has(#describe) then f.annotation(#describe).text else "")
    }
    props
}
let s = schema<ReadArgs>()
print(s["path"])
print(s["limit"])
"#), "string: file to read\ninteger: \n");
}

// ── explicit type arguments ─────────────────────────────────────────────────

#[test]
fn explicit_type_arguments_on_an_ordinary_generic() {
    assert_eq!(out("func id<T>(x: T): T = x\nprint(id<Int>(3))\nprint(id<Str>(\"s\"))"), "3\ns\n");
    assert!(err("func id<T>(x: T): T = x\nprint(id<Str>(3))").contains("type argument Str for 'T' of 'id' doesn't match this call, which uses Int"));
    assert!(err("func id<T>(x: T): T = x\nprint(id<Int, Str>(3))").contains("'id' takes 1 type argument(s), got 2"));
    assert!(err("func f(x: Int): Int = x\nprint(f<Int>(3))").contains("'f' declares no type parameters"));
}

#[test]
fn less_than_still_parses_as_comparison() {
    assert_eq!(out("let i = 3\nlet n = 4\nprint(i < n)\nprint(i<n)\nprint(i < n and n > i)\nfunc lt(a: Int, b: Int): Bool = a < b\nprint(lt(1, 2))"),
        "true\ntrue\ntrue\ntrue\n");
}

#[test]
fn comparisons_in_lists_and_arguments_are_not_type_arguments() {
    assert_eq!(out("let a = 1\nlet b = 2\nlet c = 3\nprint([a < b, c > (a)])"), "[true, true]\n");
    assert_eq!(out("func f(p: Bool, q: Bool): Bool = p and q\nlet x = 1\nlet y = 2\nlet z = 3\nlet w = 0\nprint(f(x < y, z > (w)))"), "true\n");
}

// ── errors ──────────────────────────────────────────────────────────────────

#[test]
fn an_error_inside_an_expansion_names_the_instance_and_the_field() {
    let e = err(r#"
data P(n: Int, s: Str)
func total<T>(row: T): Int = {
    mut t = 0
    const for f in fields(T) do {
        t = t + row.[f]
    }
    t
}
print(total(P(n = 1, s = "a")))
"#);
    assert!(e.contains("in `total<P>`, expansion for field `s`: Operator '+' requires Num, got Str"), "{e}");
    // The span is the source line inside the loop.
    assert!(e.contains(":6:"), "{e}");
}

#[test]
fn a_template_needs_a_declared_signature() {
    assert!(err("data P(a: Int)\nfunc n<T>(x): Int = fields(T).len\nprint(n<P>(1))").contains("so its parameters need types — 'x' has none"));
    assert!(err("data P(a: Int)\nfunc n<T>() = fields(T).len\nprint(n<P>())").contains("needs a declared return type"));
}

#[test]
fn an_uninferable_type_parameter_must_be_passed() {
    assert!(err("data P(a: Int)\nfunc n<T>(): Int = fields(T).len\nprint(n())").contains("can't tell which type 'T' of 'n' is at this call; pass it explicitly"));
}

#[test]
fn a_template_cannot_be_used_as_a_value() {
    let e = err("data P(a: Int)\nfunc n<T>(x: T): Int = fields(T).len\nfunc apply(f, x) = f(x)\nprint(apply(n, P(a=1)))");
    assert!(e.contains("can only be called directly"), "{e}");
}

#[test]
fn descriptors_have_no_runtime_value() {
    assert!(err("data P(a: Int)\nlet fs = fields(P)\n1").contains("exists only at compile time"));
    assert!(err("data P(a: Int)\nfunc f<T>(x: T): Int = { let t = T\n 1 }\nprint(f(P(a=1)))").contains("'T' is a type parameter"));
}

#[test]
fn const_if_and_const_for_need_constants() {
    assert!(err("func k<T>(): Int = const if 1 then 1 else 2\nprint(k<Int>())").contains("`const if` needs a constant Bool, not 1"));
    assert!(err("let xs = [1]\nconst for x in xs do print(x)").contains("`const for` needs a constant list: 'xs' is not a constant"));
    assert!(err("data P(a: Int)\nfunc k<T>(x: T): Int = x.[1]\nprint(k(P(a=1)))").contains("`.[f]` needs a field descriptor"));
}

#[test]
fn an_unknown_annotation_in_has_is_an_error() {
    assert!(err("data P(a: Int)\nfunc k<T>(): Int = const if T.has(#nope) then 1 else 2\nprint(k<P>())").contains("unknown annotation '#nope'"));
}

#[test]
fn reading_an_absent_annotation_is_an_error() {
    assert!(err("annotation t(name: Str)\ndata P(a: Int)\nfunc k<T>(): Str = T.annotation(#t).name\nprint(k<P>())").contains("can't read '.name' of none"));
}

#[test]
fn fields_of_a_non_struct_is_an_error() {
    assert!(err("func k<T>(): Int = fields(T).len\nprint(k<Int>())").contains("fields(T) needs a struct type"));
    assert!(err("data S is A | B\nfunc k<T>(): Int = fields(T).len\nprint(k<S>())").contains("it's a union: use variants(T)"));
}

#[test]
fn a_user_function_named_fields_shadows_reflection() {
    assert_eq!(out("func fields(x: Int): Int = x * 2\nprint(fields(21))"), "42\n");
}

// ── modules and the REPL ────────────────────────────────────────────────────

#[test]
fn a_template_and_its_annotations_work_across_modules() {
    let dir = std::env::temp_dir().join(format!("frog_comptime_tpl_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("db.frog"), r#"
annotation table(name: Str)
annotation primary_key
func table_name<T>(): Str = const if T.has(#table) then T.annotation(#table).name else T.name
func columns<T>(): List<Str> = {
    mut out: List<Str> = []
    const for f in fields(T) if not f.has(#primary_key) do out.push(f.name)
    out
}
data Local(x: Int)
"#).unwrap();
    std::fs::write(dir.join("main.frog"), r#"
import "./db.frog" as db
import "./db.frog" { table_name, Local }
#db.table("people")
data Person(id: Int #db.primary_key, name: Str)
print(table_name<Person>())
print(db.table_name<Local>())
print(db.columns<Person>())
"#).unwrap();
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_froglang-core"))
        .args(["run", dir.join("main.frog").to_str().unwrap()]).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    // `T.name` is the declared name, not the module-mangled one.
    assert_eq!(String::from_utf8_lossy(&o.stdout), "people\nLocal\n[\"name\"]\n");
}

#[test]
fn a_template_instance_is_reused_across_repl_entries() {
    let mut st = state(&with_person(r#"
func count<T>(): Int = fields(T).len
count<Person>()
"#));
    let (v, _) = st.eval("count<Person>() + 1").unwrap();
    assert_eq!(v.display_str(), "4");
    st.eval("data Q(a: Int)\n1").unwrap();
    let (v, _) = st.eval("count<Q>()").unwrap();
    assert_eq!(v.display_str(), "1");
}

#[test]
fn a_failed_instantiation_leaves_the_repl_usable() {
    let mut st = state("data P(n: Int, s: Str)\nfunc total<T>(row: T): Int = {\n    mut t = 0\n    const for f in fields(T) do { t = t + row.[f] }\n    t\n}\n1");
    assert!(st.eval("total(P(n = 1, s = \"a\"))").is_err());
    st.eval("data Q(a: Int, b: Int)\n1").unwrap();
    let (v, _) = st.eval("total(Q(a = 1, b = 2))").unwrap();
    assert_eq!(v.display_str(), "3");
}

#[test]
fn template_instances_record_body_annotations_once() {
    let mut st = state("annotation tag(name: Str)\ndata P(a: Int)\nfunc t<T>(x: T): Int = {\n  #tag(\"s\")\n  let q = 1\n  const for f in fields(T) do print(f.name)\n  q\n}\nt(P(a = 1))\n1");
    st.eval("data Q(b: Int)\nt(Q(b = 1))\n1").unwrap();
    let n: usize = st.tc.annotation_table().iter()
        .filter(|(k, _)| matches!(k, AnnotationTarget::Statement(_)))
        .map(|(_, v)| v.len()).sum();
    assert_eq!(n, 1);
}

#[test]
fn constant_equality_follows_runtime_typing() {
    let mut st = state("1");
    let e = st.eval("const A = 1 == 1.0\n1").unwrap_err().to_string();
    assert!(e.contains("incompatible types"), "{e}");
    assert!(st.eval("const B = \"a\" == 1\n1").is_err());
    st.eval("const C = 1 == 1\nconst D = \"a\" != \"b\"\nconst E = none == none\n1").unwrap();
    st.eval("data Q(b: Int)\nfunc g<T>(x: T): Int = {\n  const if T == Int then 1 else 2\n}\ng(1)").unwrap();
}

// ── stage 4: `functions(module, #a)`, descriptor calls, descriptor type
// arguments, `construct<T>` ─────────────────────────────────────────────────

fn in_dir(name: &str, files: &[(&str, &str)]) -> String {
    let dir = std::env::temp_dir().join(format!("frog_comptime_{}_{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (f, src) in files { std::fs::write(dir.join(f), src).unwrap(); }
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_froglang-core"))
        .args(["run", dir.join("main.frog").to_str().unwrap()]).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

const TOOLS: &str = r#"
annotation tool(description: Str)
annotation describe(text: Str)

data AddArgs(a: Int #describe("left operand"), b: Int)
data EchoArgs(text: Str)

#tool("Add two numbers")
func add(args: AddArgs): Int = args.a + args.b

func helper(x: Int): Int = x

#tool("Echo text")
func echo(args: EchoArgs): Str = args.text

func own_tools(): List<Str> = {
    mut out: List<Str> = []
    const for g in functions(#tool) do out.push(g.name)
    out
}
"#;

#[test]
fn functions_lists_a_modules_annotated_functions_in_order() {
    let main = r#"
import "./tools.frog" as tools
func names(): List<Str> = {
    mut out: List<Str> = []
    const for g in tools.functions(#tools.tool) do out.push("${g.name}: ${g.annotation(#tools.tool).description}")
    out
}
print(names())
print(tools.own_tools())
"#;
    assert_eq!(in_dir("fns", &[("tools.frog", TOOLS), ("main.frog", main)]),
        "[\"add: Add two numbers\", \"echo: Echo text\"]\n[\"add\", \"echo\"]\n");
}

#[test]
fn functions_takes_the_module_as_an_argument_too() {
    let main = r#"
import "./tools.frog" as tools
const for g in functions(tools, #tools.tool) do print(g.name)
"#;
    assert_eq!(in_dir("fns_arg", &[("tools.frog", TOOLS), ("main.frog", main)]), "add\necho\n");
}

#[test]
fn a_function_descriptor_is_called_directly() {
    let main = r#"
import "./tools.frog" as tools
func dispatch(name: Str, a: Int, b: Int): Str = {
    mut res = "unknown tool ${name}"
    const for g in tools.functions(#tools.tool) do {
        const if g.name == "add" then { if name == g.name then res = "${g(tools.AddArgs(a = a, b = b))}" }
    }
    res
}
print(dispatch("add", 2, 40))
print(dispatch("nope", 1, 1))
"#;
    assert_eq!(in_dir("dispatch", &[("tools.frog", TOOLS), ("main.frog", main)]), "42\nunknown tool nope\n");
}

#[test]
fn function_descriptors_expose_params_and_return_type() {
    assert_eq!(out(r#"
annotation tool
annotation doc(text: Str)
data Args(x: Int)
#tool
func f(#doc("the args") args: Args, n: Int): Str = "${args.x + n}"
const for g in functions(#tool) do {
    print(g.params.len)
    const for p in g.params do print(p.name)
    print(g.params[0].annotation(#doc).text)
    print(g.params[1].has(#doc))
    let r: g.returns = g(Args(x = 1), 2)
    print(r)
    print(fields(g.params[0].type).len)
}
"#), "2\nargs\nn\nthe args\nfalse\n3\n1\n");
}

#[test]
fn an_indexed_descriptor_path_works_in_type_positions() {
    assert_eq!(out(r#"
annotation tool
data Args(x: Int, y: Str)
#tool
func f(args: Args): Int = args.x
func count<T>(): Int = fields(T).len
const for g in functions(#tool) do print(count<g.params[0].type>())
"#), "2\n");
}

#[test]
fn a_descriptor_is_a_type_level_argument_to_a_template() {
    assert_eq!(out(&with_person(r#"
func column_name<f>(): Str = const if f.has(#column) then f.annotation(#column).name else f.name
func columns<T>(): List<Str> = {
    mut out: List<Str> = []
    const for f in fields(T) do out.push(column_name<f>())
    out
}
print(columns<Person>())
"#)), "[\"id\", \"first_name\", \"age\"]\n");
}

#[test]
fn a_descriptor_argument_to_an_ordinary_generic_is_an_error() {
    let e = err("data P(a: Int)\nfunc id<T>(x: T): T = x\nconst for f in fields(P) do print(id<f>(1))");
    assert!(e.contains("is a compile-time value, not a type"), "{e}");
}

#[test]
fn a_listed_function_declared_later_is_an_error() {
    let e = err("annotation tool\n#tool\nfunc a(x: Int): Int = x\nconst for g in functions(#tool) do print(g(1))\n#tool\nfunc b(x: Int): Int = x");
    assert!(e.contains("'b' carries #tool but is declared after this point"), "{e}");
}

#[test]
fn functions_needs_a_declared_annotation() {
    let e = err("const for g in functions(#nope) do print(1)");
    assert!(e.contains("unknown annotation '#nope'"), "{e}");
}

#[test]
fn a_constant_list_index_out_of_range_is_an_error() {
    let e = err("annotation tool\n#tool\nfunc a(x: Int): Int = x\nconst for g in functions(#tool) do print(g.params[3].name)");
    assert!(e.contains("index 3 is out of range"), "{e}");
}

#[test]
fn construct_builds_a_value_one_field_at_a_time() {
    assert_eq!(out(r#"
data Row(vals: Dict<Str, Int>)
error Missing(col: Str)
func col(r: Row, k: Str): Int | Missing = if k in r.vals then r.vals[k] else Missing(col = k)
data P(a: Int, b: Int)
data Shape is Circle(r: Int) | Sq(side: Int)
data Box<T>(item: T)
func load<T>(r: Row): T | Missing = construct<T>(f -> col(r, f.name)?)
print(load<P>(Row(vals = ["a": 1, "b": 2])))
print(load<P>(Row(vals = ["a": 1])))
print(construct<Shape.Circle>(f -> 5))
print(construct<Box<Int>>(f -> 7))
"#), "P(a=1, b=2)\nMissing(col=\"b\")\nShape.Circle(r=5)\nBox(item=7)\n");
}

#[test]
fn construct_reads_annotations_through_the_field_descriptor() {
    assert_eq!(out(&with_person(r#"
func defaults<T>(): T = construct<T>(f -> const if f.type is Int then 0 else const if f.has(#column) then f.annotation(#column).name else "?")
print(defaults<Person>())
"#)), "Person(id=0, first=\"first_name\", age=0)\n");
}

#[test]
fn construct_errors_name_the_field() {
    let e = err("data P(a: Int, b: Str)\nprint(construct<P>(f -> 1))");
    assert!(e.contains("in `construct<P>`, expansion for field `b`: Field 'b' of P expects Str, got Int"), "{e}");
    let e = err("data P(a: Int)\nprint(construct<P>(1))");
    assert!(e.contains("construct takes one type and a one-parameter lambda"), "{e}");
}

#[test]
fn functions_in_the_repl_sees_earlier_entries() {
    let mut st = state("annotation tool\n#tool\nfunc a(x: Int): Int = x + 1\n1");
    st.eval("#tool\nfunc b(x: Int): Int = x * 2\n1").unwrap();
    let (v, _) = st.eval("func run_all(n: Int): Int = {\n  mut t = 0\n  const for g in functions(#tool) do { t = t + g(n) }\n  t\n}\nrun_all(10)").unwrap();
    assert_eq!(v.display_str(), "31");
}

// ---- stage 6 language support: what the prelude JSON port leans on ----

#[test]
fn type_descriptors_report_their_kind_and_parts() {
    assert_eq!(out(r#"
data P(a: Int, b: Str)
data Q(Int, Str)
data U is A(x: Int) | B
func k<T>(): Str = T.kind
print(k<Int>() + k<Float>() + k<Bool>() + k<Str>() + k<None>())
print(k<List<Int>>() + k<Dict<Str, Int>>() + k<P>() + k<U>() + k<Int | Str>())
func first_arg<T>(): Str = T.args[0].name
print(first_arg<List<Bool>>())
func names<T>(): Str = {
  mut s = ""
  const for m in T.members do { s = s + m.name + ";" }
  s
}
print(names<U>())
print(names<Int | Str>())
func pos<T>(): Bool = T.positional
print(pos<P>())
print(pos<Q>())
func idx<T>(): Str = {
  mut s = ""
  const for f in fields(T) do { s = s + f.name + "@" + repr(f.index) + " " }
  s
}
print(idx<Q>())
"#), "intfloatboolstrnone\nlistdictstructunionanonymous_union\nBool\nU.A;U.B;\nInt;Str;\nfalse\ntrue\n0@0 1@1 \n");
}

#[test]
fn a_member_descriptor_works_as_an_is_pattern() {
    assert_eq!(out(r#"
data U is A(x: Int) | B(y: Str)
func describe<T>(v: T): Str = {
  mut s = "?"
  const for m in T.members do {
    if v is m then s = m.name else none
  }
  s
}
print(describe<U>(U.B(y = "q")))
print(describe<Int | Str>(3))
"#), "U.B\nInt\n");
}

#[test]
fn templates_can_be_mutually_recursive() {
    assert_eq!(out(r#"
func even<T>(n: Int): Bool = if n == 0 then true else odd<T>(n - 1)
func odd<T>(n: Int): Bool = if n == 0 then false else even<T>(n - 1)
print(even<Int>(10))
print(odd<Int>(7))
"#), "true\ntrue\n");
}

#[test]
fn compile_error_reports_at_expansion() {
    let e = err("func only_ints<T>(x: T): T = const if T.kind == \"int\" then x else compile_error(\"only Int, got \" + T.name)\nprint(only_ints<Str>(\"a\"))");
    assert!(e.contains("only Int, got Str"), "{e}");
    assert_eq!(out("func only_ints<T>(x: T): T = const if T.kind == \"int\" then x else compile_error(\"no\")\nprint(only_ints<Int>(4))"), "4\n");
}

#[test]
fn a_single_positional_annotation_argument_fills_the_first_field() {
    assert_eq!(out(r#"
annotation col(name: Str = "", primary: Bool = false)
data P(#col("ID") id: Int)
func n<T>(): Str = fields(T)[0].annotation(#col).name
print(n<P>())
"#), "ID\n");
}

#[test]
fn widening_a_nominal_union_into_a_larger_union() {
    assert_eq!(out(r#"
data U is A(x: Int) | B
func mk(i: Int): U = if i > 0 then U.A(x = i) else B
let v: U | Str = mk(3)
print(v)
let w: U | Str = mk(0)
print(w)
"#), "U.A(x=3)\nU.B()\n");
}

#[test]
fn comparing_two_none_values() {
    assert_eq!(out("func f(): None = none\nprint(f() == none)\nprint(f() != none)"), "true\nfalse\n");
}

#[test]
fn json_annotations_rename_skip_and_tag() {
    assert_eq!(out(r#"
data Person(#json("firstName") first: Str, #json(skip) cache: Int = 7, age: Int)
let p = Person(first = "Ann", cache = 1, age = 30)
print(json.to_str(p))
let back: Person | JsonError = json.parse("{\"firstName\": \"Bo\", \"age\": 4}")
print(back)
#json(tag = "type")
data Ev is Click(x: Int) | Key(code: Str)
print(json.to_str(Ev.Click(x = 2)))
let e: Ev | JsonError = json.parse("{\"type\": \"Key\", \"code\": \"k\"}")
print(e)
"#), "{\"firstName\":\"Ann\",\"age\":30}\nPerson(first=\"Bo\", cache=7, age=4)\n{\"type\":\"Click\",\"x\":2}\nEv.Key(code=\"k\")\n");
}

#[test]
fn an_internal_tag_on_a_positional_variant_is_an_error() {
    let e = err("#json(tag = \"t\")\ndata Ev is P(Int) | Q\nprint(json.to_str(Q))");
    assert!(e.contains("positional"), "{e}");
}

#[test]
fn the_json_prelude_type_holds_any_document() {
    assert_eq!(out(r#"
let j: Json | JsonError = json.parse("{\"a\": [1, true, null, \"s\"]}")
let d = j!
if d is JsonObject then print(d.fields.len()) else print("no")
print(json.to_str(d))
"#), "1\n{\"a\":[1.0,true,null,\"s\"]}\n");
}

// ---- stage 6: repr/read/Eq on the prelude ----

#[test]
fn malformed_input_for_a_recursive_type_is_an_error_not_a_hang() {
    // The readers' fallback after a mismatch builds a placeholder with
    // `__zero<T>` instead of re-reading fields off the bad node, which
    // never terminated for a recursive type.
    assert_eq!(out(r#"
data Tree is Branch(l: Tree, r: Tree) | Leaf
let a: Tree | ReadError = read("Tree.Nope()")
print(if a is ReadError then a.msg else "ok")
let b: Tree | JsonError = json.parse("{\"Nope\": 1}")
print(if b is JsonError then b.msg else "ok")
let c: (Int | Str) | ReadError = read("[1]")
print(if c is ReadError then "err" else "ok")
"#), "expected a variant of Tree\nexpected an object tagged with a variant of Tree\nerr\n");
}

#[test]
fn zero_member_picks_a_member_buildable_without_the_type_itself() {
    assert_eq!(out(r#"
data Tree is Branch(l: Tree, r: Tree) | Leaf
data Node(v: Int, kids: List<Node>)
data N2 is More(n: N2, k: Node) | Stop(k: Node)
func z<T>(): Str = T.zero_member.name
print(z<Tree>())
print(z<N2>())
print(z<Int | Str>())
"#), "Tree.Leaf\nN2.Stop\nInt\n");
}

#[test]
fn has_show_and_has_message_see_user_bodies() {
    assert_eq!(out(r#"
data Money(cents: Int) provides Show {
    func show(m: Money): Str = "$" + repr(m.cents)
}
data Plain(x: Int)
func f<T>(): Bool = T.has_show
print(f<Money>())
print(f<Plain>())
print("${[Money(cents=5)]}")
print(repr(Money(cents=5)))
"#), "true\nfalse\n[$5]\nMoney(cents=5)\n");
}

#[test]
fn structural_equality_reaches_every_compound_kind() {
    assert_eq!(out(r#"
data P(a: Int, b: List<Str>)
data U is A(p: P) | B
func same<T: Eq>(x: T, y: T): Bool = x == y
print(P(a=1, b=["x"]) == P(a=1, b=["x"]))
print(U.A(p=P(a=1, b=[])) != U.A(p=P(a=2, b=[])))
print(same(["k": [1]], ["k": [1]]))
print(same(B, B))
let o: P? = none
print(o == none)
"#), "true\ntrue\ntrue\ntrue\ntrue\n");
}
