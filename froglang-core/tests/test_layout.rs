//! List elements packed by `ElemLayout` (`plans/LAYOUT.md` §2): whatever a
//! struct's fields are, and in whatever order, a list of them must behave as if
//! each field had a slot of its own.

mod common;
use common::{run, run_with};

/// SplitMix64, as in `test_views_fuzz.rs`.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

const TYPES: &[&str] = &["Bool", "Byte", "Int", "Float", "Str", "In", "Byte?", "Str?", "List<Byte>", "List<In>"];

/// A value of `ty`: how to write it, and how it prints.
fn value(r: &mut Rng, ty: &str) -> (String, String) {
    let same = |s: String| (s.clone(), s);
    let n = r.below(256);
    match ty {
        "Bool" => same((n % 2 == 0).to_string()),
        "Byte" => same(n.to_string()),
        "Int" => same((n as i64 * 1_000_000_007 - 99).to_string()),
        "Float" => same(format!("{n}.5")),
        // Built at run time, so that each is an object to own.
        "Str" => (format!("(\"s\" + \"{n}\")"), format!("\"s{n}\"")),
        "Byte?" | "Str?" if n % 3 == 0 => same("none".into()),
        "Byte?" => value(r, "Byte"),
        "Str?" => value(r, "Str"),
        "In" => {
            let (a, b, c) = (value(r, "Bool"), value(r, "Str"), value(r, "Byte"));
            (format!("In(a={}, b={}, c={})", a.0, b.0, c.0), format!("In(a={}, b={}, c={})", a.1, b.1, c.1))
        }
        "List<Byte>" => list((0..n % 4).map(|_| value(r, "Byte")).collect()),
        "List<In>" => list((0..1 + n % 2).map(|_| value(r, "In")).collect()),
        _ => unreachable!(),
    }
}

fn list(items: Vec<(String, String)>) -> (String, String) {
    let (src, shown): (Vec<_>, Vec<_>) = items.into_iter().unzip();
    (format!("[{}]", src.join(", ")), format!("[{}]", shown.join(", ")))
}

fn show(rows: &[Vec<String>]) -> String {
    let rows: Vec<_> = rows.iter().map(|row| {
        let fields: Vec<_> = row.iter().enumerate().map(|(i, v)| format!("f{i}={v}")).collect();
        format!("R({})", fields.join(", "))
    }).collect();
    format!("[{}]", rows.join(", "))
}

/// A struct of random fields, and a list of it put through random operations.
fn program(seed: u64) -> (String, Vec<String>) {
    let mut r = Rng(seed);
    let types: Vec<&str> = (0..1 + r.below(7)).map(|_| TYPES[r.below(TYPES.len())]).collect();
    let decl: Vec<_> = types.iter().enumerate().map(|(i, t)| format!("f{i}: {t}")).collect();
    let mut src = format!("data In(a: Bool, b: Str, c: Byte)\ndata R({})\nfunc go(): None = {{\nmut xs: List<R> = []\n", decl.join(", "));
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut want = Vec::new();

    let row = |r: &mut Rng| -> (String, Vec<String>) {
        let (src, shown): (Vec<_>, Vec<_>) = types.iter().map(|t| value(r, t)).unzip();
        let args: Vec<_> = src.iter().enumerate().map(|(i, v)| format!("f{i}={v}")).collect();
        (format!("R({})", args.join(", ")), shown)
    };
    for step in 0..30 {
        let op = if rows.is_empty() || step < 6 { 0 } else { r.below(8) };
        let at = r.below(rows.len().max(1));
        match op {
            0 | 1 => {
                let (s, v) = row(&mut r);
                src += &format!("xs.push({s})\n");
                rows.push(v);
            }
            2 => {
                let (s, v) = row(&mut r);
                src += &format!("xs[{at}] = {s}\n");
                rows[at] = v;
            }
            3 | 4 => {
                let f = r.below(types.len());
                let (s, v) = value(&mut r, types[f]);
                src += &format!("xs[{at}].f{f} = {s}\n");
                rows[at][f] = v;
            }
            5 => {
                src += "print([xs.pop()!])\n";
                want.push(show(&[rows.pop().unwrap()]));
            }
            6 => {
                src += &format!("xs = xs[{at}..{}]\n", rows.len());
                rows.drain(..at);
            }
            _ => {
                let f = r.below(types.len());
                src += &format!("mut c{step} = xs\nc{step}[{at}].f{f} = xs[0].f{f}\nxs = [for x in c{step} do x]\nprint(xs == c{step})\n");
                rows[at][f] = rows[0][f].clone();
                want.push("true".into());
            }
        }
        src += "print(xs)\n";
        want.push(show(&rows));
    }
    src += "print(xs.len())\nnone }\ngo()\n";
    want.push(rows.len().to_string());
    (src, want)
}

#[test]
fn lists_of_random_structs_agree_with_the_model() {
    std::thread::scope(|s| {
        for worker in 0..4u64 {
            s.spawn(move || for seed in (worker..60).step_by(4) {
                let (src, want) = program(seed);
                let out = run_with(&src, &[("FROG_LEAK_CHECK", "1")]);
                let got: Vec<&str> = out.stdout.lines().collect();
                let wrong = (0..want.len()).find(|&i| got.get(i) != Some(&want[i].as_str()));
                assert!(
                    out.status == Some(0) && got.len() == want.len() && wrong.is_none(),
                    "seed {seed}: line {wrong:?}: expected {:?}, got {:?}\n{}\n{src}",
                    wrong.map(|i| &want[i]), wrong.map(|i| got.get(i)), out.stderr,
                );
            });
        }
    });
}

#[test]
fn an_element_with_no_fields_takes_no_leaves_and_still_counts() {
    assert_eq!(run("data E()\nmut es = [E(), E()]\nes.push(E())\nprint(es)\nprint(es.pop()!)\nprint(es.len())"), "[E(), E(), E()]\nE()\n2\n");
}

/// The step from inline storage to `frog_list_grow`, at every size around it.
#[test]
fn one_byte_elements_survive_growth() {
    let src = "mut xs: List<Bool> = []\nfor i in 0..1000 do xs.push(i / 3 * 3 == i)\n\
               mut ok = xs.len() == 1000\nfor i in 0..1000 do if xs[i] != (i / 3 * 3 == i) then ok = false\nprint(ok)";
    assert_eq!(run(src), "true\n");
}
