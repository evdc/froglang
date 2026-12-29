//! `frog build` end to end: compile, link against the runtime staticlib, run
//! the binary. Each program is also run through `frog run` and the two must
//! agree — the AOT path's specification is "behaves like the JIT".

use std::path::PathBuf;
use std::process::{Command, Output};

const FROG: &str = env!("CARGO_BIN_EXE_froglang-core");

/// `frog build` links `libfroglang_core.a` from next to the compiler binary,
/// but `cargo test` only rebuilds the rlib — so without this every test here
/// would silently exercise whatever runtime the last `cargo build` produced.
/// Rebuilt once per test binary; a no-op when it's already fresh.
fn ensure_runtime_lib() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let status = Command::new(cargo)
            .args(["build", "--lib", "-p", "froglang-core"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status().unwrap();
        assert!(status.success(), "building the runtime staticlib failed");
    });
}

/// A per-test scratch dir: named by test, so parallel tests never share one.
fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frog_build_cli_{}_{}", std::process::id(), test));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Build `src` and run the binary.
fn build_and_run(test: &str, src: &str) -> Output {
    ensure_runtime_lib();
    let dir = scratch(test);
    let out = dir.join("prog");
    let build = Command::new(FROG).arg("build").arg(src).arg("-o").arg(&out)
        .output().unwrap();
    assert!(build.status.success(), "build failed:\n{}{}",
        String::from_utf8_lossy(&build.stdout), String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&out).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    run
}

/// `src` must produce the same stdout, stderr and exit code built as run.
/// Programs here end in a `None`-valued expression, so `frog run` prints no
/// trailing result that a built binary (which discards it) wouldn't.
fn assert_aot_matches_jit(test: &str, src: &str) -> String {
    let jit = Command::new(FROG).arg("run").arg(src).output().unwrap();
    let aot = build_and_run(test, src);
    assert_eq!(String::from_utf8_lossy(&aot.stdout), String::from_utf8_lossy(&jit.stdout), "stdout differs");
    assert_eq!(String::from_utf8_lossy(&aot.stderr), String::from_utf8_lossy(&jit.stderr), "stderr differs");
    assert_eq!(aot.status.code(), jit.status.code(), "exit code differs");
    String::from_utf8(jit.stdout).unwrap()
}

/// `build` type-checks against the stdlib prelude (`IndexError`), not a bare
/// `TypeChecker::new()`.
#[test]
fn build_accepts_stdlib_prelude_types() {
    let out = assert_aot_matches_jit("prelude",
        "let xs = [1, 2, 3]\nlet r = xs.get(1)\nprint(if r is Int then \"ok\" else \"err\")");
    assert_eq!(out, "ok\n");
}

#[test]
fn check_accepts_stdlib_prelude_types() {
    let check = Command::new(FROG).arg("check").arg("let xs = [1, 2, 3]\nxs.get(1)")
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(check.status.success(), "check failed: {}", stdout);
    assert!(stdout.contains("IndexError"), "unexpected type: {}", stdout);
}

/// `check` renders a type error with a caret against the source, like `run`,
/// not `Spanned<TypeError>`'s `Debug` form.
#[test]
fn check_renders_type_errors_with_a_caret() {
    let check = Command::new(FROG).arg("check").arg("let a = 1\nlet x: Int = \"s\"")
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(!check.status.success(), "check accepted a type error: {stdout}");
    assert!(!stdout.contains("TypeError {"), "Debug form leaked: {stdout}");
    assert!(stdout.contains("error: Expected Int got Str"), "{stdout}");
    assert!(stdout.contains("--> <check>:2:14"), "{stdout}");
    assert!(stdout.contains("2 | let x: Int = \"s\""), "{stdout}");
    assert!(stdout.contains("|              ^^^"), "{stdout}");
}

/// The same for a file argument: the caret names the file and its line.
#[test]
fn check_renders_type_errors_against_a_file() {
    let dir = scratch("check_file_caret");
    let file = dir.join("bad.frog");
    std::fs::write(&file, "let a = 1\n\nlet y: Str = 3\n").unwrap();
    let check = Command::new(FROG).arg("check").arg(&file).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(!check.status.success(), "{stdout}");
    assert!(stdout.contains(&format!("--> {}:3:14", file.display())), "{stdout}");
    assert!(stdout.contains("3 | let y: Str = 3"), "{stdout}");
}

/// A stdlib host function links (its shim is exported under the name the
/// object imports) and runs with the AOT `FrogCtx`.
#[test]
fn build_calls_stdlib_host_function() {
    let out = assert_aot_matches_jit("slice_ok", "print(\"hello\".slice(1, 3)!)");
    assert_eq!(out, "el\n");
}

/// The error half of a host `Result` marshals into a catchable `ErrMsg`.
#[test]
fn build_catches_stdlib_host_error() {
    let out = assert_aot_matches_jit("slice_err",
        "print(slice(\"hello\", 3, 1) catch [e] -> e.msg)");
    assert!(out.contains("out of range"), "unexpected output: {}", out);
}

/// Host calls interleaved with allocation over many frames, under GC stress.
#[test]
fn build_host_calls_survive_collections() {
    let out = assert_aot_matches_jit("slice_loop",
        "func go(i: Int, acc: Str): Str = if i >= 2000 then acc else go(i + 1, slice(to_upper(acc + \"xy\"), 0, 4)!)\nprint(go(0, \"ab\"))");
    assert_eq!(out, "ABXY\n");
}

/// A built binary's `main` isn't Rust's, so nothing flushes stdout at exit
/// unless `frog_rt_main` does — output after the last newline would be lost.
#[test]
fn build_flushes_stdout_without_trailing_newline() {
    let run = build_and_run("flush", "write_stdout(\"no newline\")!");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "no newline");
}

/// `with Arena` end to end: the arena entry points are linked from the
/// staticlib, a `return` leaves the block, and the result is copied out.
#[test]
fn build_runs_arena_blocks() {
    let out = assert_aot_matches_jit("arena",
        "func pick(n: Int): Str = {\n  let keep = \"k\" + repr(n)\n  let r = with Arena {\n    let s = keep + \"-\" + repr(n * 2)\n    if n > 2 then return s + \"!\"\n    s\n  }\n  r + \".\"\n}\nfor i in 0..5 do { print(pick(i)) }");
    assert_eq!(out, "k0-0.\nk1-2.\nk2-4.\nk3-6!\nk4-8!\n");
}

/// `?` aborts a live `Abort` value in a native build too: the pass that fills
/// in the abort calls has to run on this path as well as the JIT's.
#[test]
fn build_runs_the_abort_calls_on_a_firing_question_mark() {
    let out = assert_aot_matches_jit("abort", r#"
error Bad(msg: Str)
data Res(id: Int) provides Linear, Abort {
    func abort(r: Res): None = print("abort ${r.id}")
}
func open(id: Int): Res = Res(id=id)
func close(r: Res): None = print("close ${r.id}")
func step(n: Int): Int | Bad = if n < 0 then Bad(msg="neg") else n
func f(n: Int): Int | Bad = {
    let r = open(1)
    let v = step(n)?
    close(r)
    v
}
let a = f(-1)
let b = f(2)
print("done")
"#);
    assert_eq!(out, "abort 1\nclose 1\ndone\n");
}

/// Every native path runs the same rejecting passes as `frog run`
/// (`frontend::pipeline`). A Linear value consumed on only one branch used
/// to pass `build`, `check` and `check --copies`, because they skipped
/// `linear::check`.
const LINEAR_LEAK: &str = "data Buf(x: Int) provides Linear, Abort { func abort(b: Buf): None = none }\n\
                           func consume(b: Buf): Int = b.x\n\
                           func f(c: Bool): Int = {\n\
                           let a = Buf(x=1)\n\
                           if c then consume(a) else 0\n\
                           }\n\
                           print(\"${f(true)}\")";

fn assert_rejects_linear_leak(args: &[&str]) {
    let dir = scratch(&format!("linear_{}", args.join("_").replace('-', "")));
    let mut cmd = Command::new(FROG);
    cmd.args(args).arg(LINEAR_LEAK);
    if args[0] == "build" { cmd.arg("-o").arg(dir.join("prog")); }
    let out = cmd.output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{:?} accepted a Linear leak:\n{stdout}", args);
    assert!(stdout.contains("consumed on only one branch"), "{:?}: {stdout}", args);
}

#[test]
fn run_rejects_a_linear_leak() { assert_rejects_linear_leak(&["run"]); }

#[test]
fn build_rejects_a_linear_leak() { assert_rejects_linear_leak(&["build"]); }

#[test]
fn check_rejects_a_linear_leak() { assert_rejects_linear_leak(&["check"]); }

#[test]
fn check_copies_rejects_a_linear_leak() { assert_rejects_linear_leak(&["check", "--copies"]); }

/// A function whose flattened return (struct leaves plus `mut` copy-out
/// values) exceeds the target's return registers — x86_64 SysV has two —
/// returns the excess through Cranelift's implicit return area. Compiled
/// with `opt_level=speed` here, unlike the JIT's tests of the same shape.
#[test]
fn build_returns_more_values_than_return_registers() {
    let out = assert_aot_matches_jit("wide_return", r#"
data Stats(n: Int, sum: Int, lo: Int, hi: Int, mean: Float)
func stats(xs: List<Int>, mut calls: Int): Stats = {
    calls = calls + 1
    mut lo = xs[0]
    mut hi = xs[0]
    mut sum = 0
    for x in xs do {
        sum = sum + x
        if x < lo then lo = x
        if x > hi then hi = x
    }
    Stats(n=len(xs), sum=sum, lo=lo, hi=hi, mean=0.5)
}
func pick(b: Bool): Int | Stats = {
    mut c = 0
    if b then stats([1, 2], mut c) else 7
}
mut calls = 0
let s = stats([3, 9, 1, 7], mut calls)
print("${s.n} ${s.sum} ${s.lo} ${s.hi} ${s.mean} ${calls}")
match pick(true) {
    is Int(n) then print(n)
    is Stats(t) then print(t.hi)
}
"#);
    assert_eq!(out, "4 20 1 9 0.5 1\n2\n");
}

/// A rebound function `let` needs a top-level entry's symbols, which `build`
/// once lowered without; and a failed narrowing must exit the same way.
#[test]
fn build_matches_on_rebound_functions_and_byte_narrowing() {
    let out = assert_aot_matches_jit("rebound",
        "let f = [x] -> x + 1\nprint(f(1))\nlet f = [x] -> x + 2\nprint(f(1))\n\
         let a: Byte = 200\nlet m: Byte = (a + 100) / 2\nprint(m)\nprint(\" 7 \".trim().Int()! + Int(a))\n\
         let z: Byte = a + a");
    assert_eq!(out, "2\n3\n150\n207\n");
}
