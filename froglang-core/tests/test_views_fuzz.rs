//! Random expressions that read, write, rebind, lend and consume the same few
//! values, checked against a model of what they mean.
//!
//! In the model every value is a plain Rust value and every read is a clone, so
//! it has no views to get wrong. Codegen's views must give the same answers,
//! and must neither leak nor free twice: `common::run` checks both.
//! `test_views.rs` holds the cases worth naming.
//!
//! Programs depend only on their seed. A failure prints the seed and saves the
//! program. For a longer run: `FROG_FUZZ_PROGRAMS=2000 cargo test --test
//! test_views_fuzz`; for one seed: `FROG_FUZZ_SEED=17`.

mod common;
use common::run_with;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const PRELUDE: &str = r#"data P(name: Str, tags: List<Str>)
func mk(s: Str): Str = s + "."
func two(a: Str, b: Str): Str = a + b
func fst(a: Str, xs: List<Str>): Str = a + xs[0]
func eat(xs: List<Str>): Str = { mut k = xs
 k.push("q")
 k[0] }
func keep(a: Str, b: Str): Str = { let l = [a, b]
 l[0] }
func set(mut xs: List<Str>, v: Str): Str = { xs[0] = v
 v }
"#;

const DEFAULT_PROGRAMS: u64 = 120;
const FUNCS_PER_PROGRAM: usize = 12;
const DEPTH: u32 = 4;
/// Nested loops and doublings can blow a string up; such programs are skipped.
const MAX_LEN: usize = 4000;
const MAX_STEPS: u32 = 20_000;

/// SplitMix64. The suite has no other use for a `rand` dependency.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

/// An expression of type `Str`.
enum Expr {
    Head,
    S,
    Name,
    Tag,
    Lit,
    Add(Box<Expr>, Box<Expr>),
    Mk(Box<Expr>),
    Two(Box<Expr>, Box<Expr>),
    Keep(Box<Expr>, Box<Expr>),
    Fst(Box<Expr>),
    Eat,
    Set(Box<Expr>),
    If(Box<[Expr; 4]>),
    Block(Vec<Stmt>, Box<Expr>),
}

enum Stmt {
    SetHead(Expr),
    SetS(Expr),
    SetName(Expr),
    SetTag(Expr),
    NewList(Expr, Expr),
    Push(Expr),
    NewTags(Expr),
    /// `for w in xs do { let u = <expr>; s = w }`
    Loop(Expr),
}

fn expr(r: &mut Rng, depth: u32) -> Expr {
    if depth == 0 || r.below(100) < 15 {
        return match r.below(5) {
            0 => Expr::Head,
            1 => Expr::S,
            2 => Expr::Name,
            3 => Expr::Tag,
            _ => Expr::Lit,
        };
    }
    let d = depth - 1;
    let mut sub = || Box::new(expr(r, d));
    let (a, b) = (sub(), sub());
    match r.below(12) {
        0..=2 => Expr::Add(a, b),
        3 => Expr::Mk(a),
        4 => Expr::Two(a, b),
        5 => Expr::Keep(a, b),
        6 => Expr::Fst(a),
        7 => Expr::Eat,
        8 => Expr::Set(a),
        9 => Expr::If(Box::new([*a, *b, expr(r, d), expr(r, d)])),
        _ => {
            let n = 1 + r.below(2);
            Expr::Block((0..n).map(|_| stmt(r, d)).collect(), a)
        }
    }
}

fn stmt(r: &mut Rng, depth: u32) -> Stmt {
    let e = expr(r, depth);
    match r.below(8) {
        0 => Stmt::SetHead(e),
        1 => Stmt::SetS(e),
        2 => Stmt::SetName(e),
        3 => Stmt::SetTag(e),
        4 => Stmt::NewList(e, expr(r, depth)),
        5 => Stmt::Push(e),
        6 => Stmt::NewTags(e),
        _ => Stmt::Loop(e),
    }
}

impl Expr {
    fn source(&self, loops: &mut u32) -> String {
        let mut s = |e: &Expr| e.source(loops);
        match self {
            Expr::Head => "xs[0]".into(),
            Expr::S => "s".into(),
            Expr::Name => "p.name".into(),
            Expr::Tag => "p.tags[0]".into(),
            Expr::Lit => "\"k\"".into(),
            Expr::Add(a, b) => format!("({} + {})", s(a), s(b)),
            Expr::Mk(a) => format!("mk({})", s(a)),
            Expr::Two(a, b) => format!("two({}, {})", s(a), s(b)),
            Expr::Keep(a, b) => format!("keep({}, {})", s(a), s(b)),
            Expr::Fst(a) => format!("fst({}, xs)", s(a)),
            Expr::Eat => "eat(xs)".into(),
            Expr::Set(a) => format!("set(mut xs, {})", s(a)),
            Expr::If(e) => format!("(if {} == {} then {} else {})", s(&e[0]), s(&e[1]), s(&e[2]), s(&e[3])),
            Expr::Block(stmts, tail) => {
                let mut out = String::from("{ ");
                for st in stmts {
                    out += &st.source(loops);
                    out += "\n ";
                }
                out + &tail.source(loops) + " }"
            }
        }
    }
}

impl Stmt {
    fn source(&self, loops: &mut u32) -> String {
        let mut s = |e: &Expr| e.source(loops);
        match self {
            Stmt::SetHead(a) => format!("xs[0] = {}", s(a)),
            Stmt::SetS(a) => format!("s = {}", s(a)),
            Stmt::SetName(a) => format!("p.name = {}", s(a)),
            Stmt::SetTag(a) => format!("p.tags[0] = {}", s(a)),
            Stmt::NewList(a, b) => format!("xs = [{}, {}]", s(a), s(b)),
            Stmt::Push(a) => format!("xs.push({})", s(a)),
            Stmt::NewTags(a) => format!("p.tags = [{}]", s(a)),
            Stmt::Loop(a) => {
                *loops += 1;
                let n = *loops;
                format!("for w{n} in xs do {{ let u{n} = {}\n s = w{n} }}", a.source(loops))
            }
        }
    }
}

struct Model {
    xs: Vec<String>,
    s: String,
    name: String,
    tags: Vec<String>,
    steps: u32,
}

/// `None` once a program has grown past the limits.
type Eval<T> = Option<T>;

impl Model {
    fn new() -> Self {
        Model { xs: vec!["x1".into(), "x2".into()], s: "s1".into(), name: "n1".into(), tags: vec!["t1".into()], steps: 0 }
    }

    /// Operands left to right, each a value of its own from then on.
    fn eval(&mut self, e: &Expr) -> Eval<String> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return None;
        }
        let out = match e {
            Expr::Head => self.xs[0].clone(),
            Expr::S => self.s.clone(),
            Expr::Name => self.name.clone(),
            Expr::Tag => self.tags[0].clone(),
            Expr::Lit => "k".into(),
            Expr::Add(a, b) | Expr::Two(a, b) => self.eval(a)? + &self.eval(b)?,
            Expr::Mk(a) => self.eval(a)? + ".",
            Expr::Keep(a, b) => {
                let a = self.eval(a)?;
                self.eval(b)?;
                a
            }
            Expr::Fst(a) => self.eval(a)? + &self.xs[0],
            Expr::Eat => self.xs[0].clone(),
            Expr::Set(a) => {
                let v = self.eval(a)?;
                self.xs[0] = v.clone();
                v
            }
            Expr::If(e) => {
                let same = self.eval(&e[0])? == self.eval(&e[1])?;
                self.eval(&e[if same { 2 } else { 3 }])?
            }
            Expr::Block(stmts, tail) => {
                for s in stmts {
                    self.exec(s)?;
                }
                self.eval(tail)?
            }
        };
        (out.len() <= MAX_LEN).then_some(out)
    }

    fn exec(&mut self, s: &Stmt) -> Eval<()> {
        match s {
            Stmt::SetHead(a) => { let v = self.eval(a)?; self.xs[0] = v }
            Stmt::SetS(a) => self.s = self.eval(a)?,
            Stmt::SetName(a) => self.name = self.eval(a)?,
            Stmt::SetTag(a) => { let v = self.eval(a)?; self.tags[0] = v }
            Stmt::NewList(a, b) => self.xs = vec![self.eval(a)?, self.eval(b)?],
            Stmt::Push(a) => { let v = self.eval(a)?; self.xs.push(v) }
            Stmt::NewTags(a) => self.tags = vec![self.eval(a)?],
            Stmt::Loop(a) => {
                for w in self.xs.clone() {
                    self.eval(a)?;
                    self.s = w;
                }
            }
        }
        Some(())
    }
}

/// A program printing one line per function, and the lines it should print.
fn program(seed: u64) -> (String, Vec<String>) {
    let mut r = Rng(seed);
    let mut src = PRELUDE.to_string();
    let mut want = Vec::new();
    while want.len() < FUNCS_PER_PROGRAM {
        let e = expr(&mut r, DEPTH);
        let text = e.source(&mut 0);
        let mut m = Model::new();
        let Some(value) = m.eval(&e).filter(|_| text.len() < 900) else { continue };
        let i = want.len();
        // Every other function goes on using its values, so that the expression
        // holds their last use in half the cases and not in the others.
        let tail = if i % 2 == 0 {
            want.push(value);
            "o"
        } else {
            want.push([value, m.s, m.name, m.xs[0].clone(), m.tags[0].clone()].join("|"));
            r#"o + "|" + s + "|" + p.name + "|" + xs[0] + "|" + p.tags[0]"#
        };
        // Built at run time, so that each string is an object of its own.
        src += &format!(
            "func go{i}(): Str = {{ mut xs = [\"x\" + \"1\", \"x\" + \"2\"]\n mut s = \"s\" + \"1\"\n \
             mut p = P(name=\"n\" + \"1\", tags=[\"t\" + \"1\"])\n let o = {text}\n {tail} }}\nprint(go{i}())\n");
    }
    (src, want)
}

fn check(seed: u64) -> Result<(), String> {
    let (src, want) = program(seed);
    let out = run_with(&src, &[("FROG_LEAK_CHECK", "1")]);
    let got: Vec<&str> = out.stdout.lines().collect();
    if out.status == Some(0) && got == want {
        return Ok(());
    }
    let path = std::env::temp_dir().join(format!("frog_views_fuzz_{seed}.frog"));
    let _ = std::fs::write(&path, &src);
    let first = (0..want.len()).find(|&i| got.get(i) != Some(&want[i].as_str()));
    Err(format!(
        "seed {seed} ({}): status {:?}, first wrong: {}\n{}",
        path.display(),
        out.status,
        first.map_or("none".into(), |i| format!("go{i}, expected {:?}, got {:?}", want[i], got.get(i))),
        out.stderr.lines().take(4).collect::<Vec<_>>().join("\n"),
    ))
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().map(|v| v.parse().unwrap_or_else(|_| panic!("{name} must be a number")))
}

#[test]
fn random_expressions_agree_with_the_model() {
    if let Some(seed) = env_u64("FROG_FUZZ_SEED") {
        return check(seed).unwrap_or_else(|e| panic!("{e}"));
    }
    let programs = env_u64("FROG_FUZZ_PROGRAMS").unwrap_or(DEFAULT_PROGRAMS);
    let next = AtomicU64::new(0);
    let failures = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= programs {
                    break;
                }
                if let Err(e) = check(seed) {
                    failures.lock().unwrap().push(e);
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(
        failures.is_empty(),
        "{} of {programs} programs failed:\n{}",
        failures.len(),
        failures.iter().take(3).cloned().collect::<Vec<_>>().join("\n"),
    );
}
