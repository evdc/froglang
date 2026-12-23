//! String functions — `plans/STDLIB.md` Phase 3.
//!
//! The `__`-named functions are the fallible halves of the conversions
//! `Int(s)`, `Float(s)`, `Bool(s)` and `Byte(n)`, which
//! `TypeChecker::lower_conversion` picks between by the argument's type. The
//! infallible ones need no function: widening is a `Coerce`, and `Str(x)` is
//! the interpolation `"${x}"`.
//!
//! `Str` is UTF-8 and byte-indexed throughout (`len`, Phase 1, already
//! returns byte length — `runtime/heap.rs`'s `FrogStr.len`), consistently.
//! There is deliberately no `s[i]` indexing operator on `Str`: mixing a
//! byte-based `len`/`slice` with a codepoint- or grapheme-based `[]` would
//! make `s[len(s) - 1]` silently wrong on any non-ASCII input. `chars`
//! below is the character-level escape hatch, returning codepoints (not
//! grapheme clusters — full Unicode segmentation is out of scope for a
//! minimal stdlib) as a `List<Str>`.

use crate::frog_fn;
use crate::state::FrogStateBuilder;
use crate::stdlib::ErrMsg;

pub(super) fn install(builder: FrogStateBuilder) -> FrogStateBuilder {
    builder
        .func(slice_host())
        .func(split_host())
        .func(trim_host())
        .func(to_upper_host())
        .func(to_lower_host())
        .func(contains_host())
        .func(starts_with_host())
        .func(ends_with_host())
        .func(index_of_host())
        .func(chars_host())
        .func(join_host())
        .func(__str_to_int_host())
        .func(__str_to_float_host())
        .func(__str_to_bool_host())
        .func(__int_to_byte_host())
}

/// A byte-range slice, `[start, end)`. Fallible rather than panicking —
/// an out-of-range or non-char-boundary split would otherwise be a Rust
/// panic unwinding across the `extern "C"` shim boundary, which is UB (or,
/// with the default Rust 2021 `panic = "abort-on-unwind-across-extern-C"`
/// behavior, aborts the whole embedding process) rather than a catchable
/// frog error.
#[frog_fn]
fn slice(s: &str, start: i64, end: i64) -> Result<&str, ErrMsg> {
    if start < 0 || end < 0 {
        return Err(ErrMsg(format!("slice({}, {}): negative index", start, end)));
    }
    let (start, end) = (start as usize, end as usize);
    if start > end || end > s.len() || !s.is_char_boundary(start) || !s.is_char_boundary(end) {
        return Err(ErrMsg(format!("slice({}, {}) is out of range or splits a character", start, end)));
    }
    Ok(&s[start..end])
}

#[frog_fn]
fn split<'a>(s: &'a str, sep: &str) -> Vec<&'a str> {
    if sep.is_empty() {
        return vec![s];
    }
    s.split(sep).collect()
}

#[frog_fn]
fn trim(s: &str) -> &str {
    s.trim()
}

#[frog_fn]
fn to_upper(s: &str) -> String {
    s.to_uppercase()
}

#[frog_fn]
fn to_lower(s: &str) -> String {
    s.to_lowercase()
}

#[frog_fn]
fn contains(s: &str, pat: &str) -> bool {
    s.contains(pat)
}

#[frog_fn]
fn starts_with(s: &str, pat: &str) -> bool {
    s.starts_with(pat)
}

#[frog_fn]
fn ends_with(s: &str, pat: &str) -> bool {
    s.ends_with(pat)
}

/// The byte offset of `pat`'s first occurrence, or `Err` if absent — not
/// `Int?` (`Int | None`): `Result<T, ()>` isn't supported yet (see
/// `host.rs`'s `ToFrog for Result<T, E>` doc comment, precondition 4).
#[frog_fn]
fn index_of(s: &str, pat: &str) -> Result<i64, ErrMsg> {
    match s.find(pat) {
        Some(i) => Ok(i as i64),
        None => Err(ErrMsg(format!("{:?} not found", pat))),
    }
}

/// Codepoints, not grapheme clusters — see this module's doc comment.
#[frog_fn]
fn chars(s: &str) -> Vec<&str> {
    s.char_indices().map(|(i, c)| &s[i..i + c.len_utf8()]).collect()
}

#[frog_fn]
fn join(items: Vec<&str>, sep: &str) -> String {
    items.join(sep)
}

#[frog_fn]
fn __str_to_int(s: &str) -> Result<i64, ErrMsg> {
    s.trim().parse::<i64>().map_err(|_| ErrMsg(format!("{:?} is not an Int", s)))
}

#[frog_fn]
fn __str_to_float(s: &str) -> Result<f64, ErrMsg> {
    s.trim().parse::<f64>().map_err(|_| ErrMsg(format!("{:?} is not a Float", s)))
}

#[frog_fn]
fn __str_to_bool(s: &str) -> Result<bool, ErrMsg> {
    match s.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ErrMsg(format!("{:?} is not a Bool", s))),
    }
}

#[frog_fn]
fn __int_to_byte(n: i64) -> Result<u8, ErrMsg> {
    u8::try_from(n).map_err(|_| ErrMsg(format!("{} doesn't fit in a Byte", n)))
}
