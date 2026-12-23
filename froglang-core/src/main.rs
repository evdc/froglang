use std::process;
use std::time::Instant;
use froglang_core::state::{FrogState, FrogValue};

use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

pub fn repl() {
    let mut rl = DefaultEditor::new().expect("Couldn't open rustyline");
    println!("🐸 froglang repl");

    let mut state = FrogState::with_stdlib().expect("FrogState::with_stdlib() failed to build");

    loop {
        let readline = rl.readline(">> ");
        match readline {
            Ok(line) => {
                let trimmed = line.trim().to_string();
                if trimmed.is_empty() { continue; }
                let _ = rl.add_history_entry(&line);

                // ── REPL meta-commands (`:cmd`) ───────────────────────────
                if trimmed.starts_with(':') {
                    match trimmed.as_str() {
                        ":heap" => {
                            state.heap.dump();
                        }
                        ":help" => {
                            println!("REPL commands:");
                            println!("  :heap  — print the live heap object count to stderr");
                            println!("  :help  — show this message");
                            println!("froglang builtins: print(s), heap_dump()");
                        }
                        other => {
                            println!("Unknown command '{}'. Try :help", other);
                        }
                    }
                    continue;
                }

                // nb. timing here includes compilation
                // (which is fine; for a JIT situation, compile time matters too)
                let t0 = Instant::now();
                let result = state.eval(&trimmed);
                let t1  = Instant::now();
                match result {
                    Err(e) => println!("{}", e),
                    Ok((value, ty)) => {
                        let value_str = value.display_str();
                        if value_str.is_empty() {
                            println!(":: {}", ty);
                        } else {
                            println!("{} :: {}", value_str, ty);
                        }
                    }
                }
                println!("({:?})", t1.duration_since(t0));
            },
            Err(ReadlineError::Interrupted) => { println!("^C"); continue; },
            Err(ReadlineError::Eof)         => { println!("Goodbye!"); break; },
            Err(err) => { eprintln!("Error: {}", err); break; },
        }
    }
}

/// The type checker `run` checks against, plus the host functions behind its
/// stdlib names. `check` and `build` start from this rather than a bare
/// `TypeChecker::new()`: the stdlib prelude declares `ErrMsg`/`IndexError`/
/// `KeyError` (which `get` returns) and its host functions add the `str`/`fs`
/// names, so without it they reject programs `frog run` accepts.
fn stdlib_checker() -> (froglang_core::frontend::typeck::TypeChecker, Vec<froglang_core::host::HostFn>) {
    let builder = froglang_core::stdlib::install(FrogState::builder());
    let hosts = builder.hosts().to_vec();
    match builder.build() {
        // `FrogState` releases its environment on drop, so the checker is swapped out, not moved.
        Ok(mut state) => (std::mem::replace(&mut state.tc, froglang_core::frontend::typeck::TypeChecker::new()), hosts),
        Err(e) => { println!("{}", e); process::exit(1); }
    }
}

fn check(src: &str, path: Option<&std::path::Path>) {
    use froglang_core::frontend::modules;
    use froglang_core::frontend::expression::Expression;
    use froglang_core::frontend::tokens::{Span, Spanned};

    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let base = path.map(|p| p.to_path_buf()).unwrap_or_else(|| cwd.join("<check>"));

    let stmts = match path {
        Some(p) => modules::resolve_file(p),
        None => modules::resolve_source(src, &base),
    };
    let stmts = match stmts {
        Ok(s) => s,
        Err(e) => { println!("Module error: {}", e); process::exit(1); }
    };
    let span = match (stmts.first(), stmts.last()) {
        (Some(first), Some(last)) => first.span.merge(last.span),
        _ => Span::new((0, 0), (0, 0)),
    };
    let ast = Spanned::from(Expression::Block(stmts), span);

    // `check` should not accept a program `run` rejects, so it runs every
    // rejecting pass `run` does, not just type-checking.
    let (mut tc, _) = stdlib_checker();
    let (typed, _) = lower_checked_or_exit(&mut tc, ast, &froglang_core::frontend::conventions::builtin_borrowers());
    println!(":: {}", typed.item.ty);
}

/// Type-check `ast` as a whole program and run `frontend::pipeline::
/// lower_checked`, the same passes `FrogState::eval_with_base` runs. Exits
/// the process on a type error. Returns the tree and its parameter conventions.
fn lower_checked_or_exit(
    tc: &mut froglang_core::frontend::typeck::TypeChecker,
    ast: froglang_core::frontend::tokens::Spanned<froglang_core::frontend::expression::Expression>,
    borrowers: &std::collections::HashSet<String>,
) -> (
    froglang_core::frontend::tokens::Spanned<froglang_core::frontend::typed_ast::TypedExpr>,
    froglang_core::frontend::conventions::Conventions,
) {
    let mut typed = match tc.check_and_lower_entry(ast) {
        Ok(typed) => typed,
        Err(e)    => { println!("Type error: {}", e); process::exit(1); }
    };
    match froglang_core::frontend::pipeline::lower_checked(tc, &mut typed, &Default::default(), borrowers, &Default::default()) {
        Ok(conv) => (typed, conv),
        Err(e) => { println!("Type error: {}", e); process::exit(1); }
    }
}

/// The lowering both native paths (`build`, `check --copies`) run before
/// object codegen: `lower_checked_or_exit`, then parameter conventions.
fn lower_for_object(
    ast: froglang_core::frontend::tokens::Spanned<froglang_core::frontend::expression::Expression>,
) -> (
    froglang_core::frontend::typeck::TypeChecker,
    froglang_core::frontend::tokens::Spanned<froglang_core::frontend::typed_ast::TypedExpr>,
    froglang_core::codegen::ObjectCodegen,
) {
    use froglang_core::codegen::ObjectCodegen;
    use froglang_core::frontend::conventions;

    let (mut tc, hosts) = stdlib_checker();
    let codegen = match ObjectCodegen::new_object(&hosts) {
        Ok(c) => c,
        Err(e) => { println!("{}", e); process::exit(1); }
    };
    let mut borrowers = conventions::builtin_borrowers();
    borrowers.extend(codegen.imported_callees());
    let (typed, conv) = lower_checked_or_exit(&mut tc, ast, &borrowers);
    conventions::publish(&conv);
    froglang_core::codegen::set_deny_copy_spans(tc.take_deny_copy_spans());
    (tc, typed, codegen)
}

/// Exit with an error for each implicit copy the object compile made inside a
/// `#deny(implicit-copy)` span.
fn exit_on_denied_copies(filename: &str, source: &str) {
    let denied = froglang_core::codegen::take_denied_copies();
    if denied.is_empty() { return; }
    for site in &denied {
        let msg = format!("implicit-copy denied: deep copy of a `{}` value (use `copy(..)` to make it explicit)", site.ty);
        println!("{}", froglang_core::diagnostics::render_span_as("error", filename, source, site.span, &msg));
    }
    process::exit(1);
}

/// `frog check --copies`: compile `src`/`path` to a native object (without
/// linking or running it) and list every implicit deep copy codegen made,
/// the `implicit-copy` lint of `plans/NOGC.md` §1.4.
fn check_copies(src: &str, path: Option<&std::path::Path>) {
    use froglang_core::frontend::modules;
    use froglang_core::frontend::expression::Expression;
    use froglang_core::frontend::tokens::{Span, Spanned};

    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let base = path.map(|p| p.to_path_buf()).unwrap_or_else(|| cwd.join("<check>"));
    let stmts = match path {
        Some(p) => modules::resolve_file(p),
        None => modules::resolve_source(src, &base),
    };
    let stmts = match stmts {
        Ok(s) => s,
        Err(e) => { println!("Module error: {}", e); process::exit(1); }
    };
    let span = match (stmts.first(), stmts.last()) {
        (Some(first), Some(last)) => first.span.merge(last.span),
        _ => Span::new((0, 0), (0, 0)),
    };
    let ast = Spanned::from(Expression::Block(stmts), span);

    let (tc, typed, codegen) = lower_for_object(ast);
    froglang_core::codegen::start_copy_log();
    let _ = codegen.build_object(typed, tc.struct_defs(), tc.union_defs());
    let sites = froglang_core::codegen::take_copy_log();

    let (filename, source) = match path {
        Some(p) => (p.display().to_string(), std::fs::read_to_string(p).unwrap_or_default()),
        None => ("<check>".to_string(), src.to_string()),
    };
    exit_on_denied_copies(&filename, &source);
    for site in &sites {
        let msg = format!("implicit-copy: deep copy of a `{}` value", site.ty);
        println!("{}", froglang_core::diagnostics::render_span_as("warning", &filename, &source, site.span, &msg));
    }
    println!("{} implicit cop{}", sites.len(), if sites.len() == 1 { "y" } else { "ies" });
}

/// AOT-compile `src`/`path` to a native executable at `out` (`plans/AOT.md`,
/// G8). Emits the object and links it with `cc` against the runtime staticlib
/// (`libfroglang_core.a`), which every program needs: the emitted `main` runs
/// the program through `frog_rt_main`.
fn build(src: &str, path: Option<&std::path::Path>, out: &std::path::Path) {
    use froglang_core::frontend::modules;
    use froglang_core::frontend::expression::Expression;
    use froglang_core::frontend::tokens::{Span, Spanned};

    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let base = path.map(|p| p.to_path_buf()).unwrap_or_else(|| cwd.join("<build>"));

    let stmts = match path {
        Some(p) => modules::resolve_file(p),
        None => modules::resolve_source(src, &base),
    };
    let stmts = match stmts {
        Ok(s) => s,
        Err(e) => { println!("Module error: {}", e); process::exit(1); }
    };
    let span = match (stmts.first(), stmts.last()) {
        (Some(first), Some(last)) => first.span.merge(last.span),
        _ => Span::new((0, 0), (0, 0)),
    };
    let ast = Spanned::from(Expression::Block(stmts), span);

    let (tc, typed, codegen) = lower_for_object(ast);
    let obj_bytes = codegen.build_object(typed, tc.struct_defs(), tc.union_defs());
    let source = match path {
        Some(p) => std::fs::read_to_string(p).unwrap_or_default(),
        None => src.to_string(),
    };
    exit_on_denied_copies(&path.map(|p| p.display().to_string()).unwrap_or_else(|| "<build>".to_string()), &source);

    let obj_path = out.with_extension("o");
    if let Err(e) = std::fs::write(&obj_path, &obj_bytes) {
        eprintln!("frog: could not write {}: {}", obj_path.display(), e);
        process::exit(1);
    }

    // Link. Every program needs the runtime staticlib, if only for
    // `frog_rt_main`. Its path is discovered relative to the compiler
    // binary's target dir; overridable with FROG_RUNTIME_LIB for out-of-tree
    // builds. Checked up front: without it `cc` fails with a wall of
    // undefined `frog_*` symbols that doesn't say what's actually missing.
    let runtime_lib = std::env::var_os("FROG_RUNTIME_LIB")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok().and_then(|exe| {
            exe.parent().map(|d| d.join("libfroglang_core.a"))
        }));
    let runtime_lib = match runtime_lib.filter(|p| p.exists()) {
        Some(lib) => lib,
        None => {
            eprintln!("frog: runtime library libfroglang_core.a not found next to the compiler; \
                       build it or set FROG_RUNTIME_LIB");
            process::exit(1);
        }
    };

    let mut cmd = std::process::Command::new("cc");
    cmd.arg(&obj_path).arg(&runtime_lib).arg("-o").arg(out);
    match cmd.status() {
        Ok(s) if s.success() => {
            println!("wrote {}", out.display());
        }
        Ok(s) => { eprintln!("frog: linker (cc) failed with status {}", s); process::exit(1); }
        Err(e) => { eprintln!("frog: could not run linker (cc): {}", e); process::exit(1); }
    }
}

fn run(src: &str, path: Option<&std::path::Path>) {
    let mut state = match FrogState::with_stdlib() {
        Ok(s) => s,
        Err(e) => { println!("{}", e); process::exit(1); }
    };
    let result = match path {
        Some(p) => state.eval_file(p),
        None => state.eval(src),
    };
    match result {
        Err(e) => { println!("{}", e); process::exit(1); }
        Ok((value, result_ty)) => {
            match &value {
                FrogValue::None => {},
                FrogValue::Str(s) => println!("{}", s),
                _ => {
                    let s = value.display_str();
                    if !s.is_empty() { println!("{}", s); }
                }
            }
            let _ = result_ty;
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    match args.as_slice() {
        // frog run <expr-or-file>
        [_, cmd, input] if cmd == "run" => {
            let path = std::path::Path::new(input);
            if path.is_file() {
                run("", Some(path));
            } else {
                run(input, None);
            }
        }
        // frog check --copies <expr-or-file>
        [_, cmd, flag, input] | [_, cmd, input, flag] if cmd == "check" && flag == "--copies" => {
            let path = std::path::Path::new(input);
            if path.is_file() {
                check_copies("", Some(path));
            } else {
                check_copies(input, None);
            }
        }
        // frog check <expr-or-file>
        [_, cmd, input] if cmd == "check" => {
            let path = std::path::Path::new(input);
            if path.is_file() {
                check("", Some(path));
            } else {
                check(input, None);
            }
        }
        // frog build <expr-or-file> [-o <out>]
        [_, cmd, input, rest @ ..] if cmd == "build" => {
            let path = std::path::Path::new(input);
            let is_file = path.is_file();
            let out = match rest {
                [flag, out] if flag == "-o" => std::path::PathBuf::from(out),
                [] => if is_file {
                    path.file_stem().map(std::path::PathBuf::from)
                        .unwrap_or_else(|| std::path::PathBuf::from("a.out"))
                } else {
                    std::path::PathBuf::from("a.out")
                },
                _ => {
                    eprintln!("Usage: frog build <expr|file> [-o <out>]");
                    process::exit(1);
                }
            };
            if is_file { build("", Some(path), &out); } else { build(input, None, &out); }
        }
        // unknown subcommand
        [_, cmd, ..] if !cmd.starts_with('-') && cmd != "check" && cmd != "run" && cmd != "build" => {
            eprintln!("Unknown subcommand '{}'. Usage: frog [check|run|build <expr|file>]", cmd);
            process::exit(1);
        }
        // no args → REPL
        _ => repl(),
    }
}

