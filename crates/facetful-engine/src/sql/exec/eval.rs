//! Vectorized expression evaluation: arithmetic, comparisons, LIKE, function calls.

use super::*;

// ---------------- vector evaluation ----------------

pub(super) fn eval_vec(b: &Bound, ctx: &GroupCtx) -> VV {
    let rows = ctx.rows;
    match b {
        Bound::Number(n, is_float) => VV::const_val(if *is_float {
            Val::Float(*n)
        } else if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
            Val::Int(*n as i64)
        } else {
            Val::Float(*n)
        }),
        Bound::Str(s) => VV::const_val(Val::text(s.clone())),
        Bound::Bool(b) => VV::const_val(Val::Bool(*b)),
        Bound::Null => VV::const_val(Val::Null),
        Bound::Set(_) => unreachable!("a set is only ever the second argument of in_set / exists_set"),
        Bound::Column { index, .. } => ctx.column(*index),
        Bound::Unary { op, expr, ty } => {
            let a = eval_vec(expr, ctx);
            match op {
                UnOp::Neg => {
                    if let Data::Const(v) = &a.data {
                        return VV::const_val(match v {
                            Val::Int(i) => whole(i.checked_neg()),
                            Val::Float(f) => Val::Float(-f),
                            _ => Val::Null,
                        });
                    }
                    if matches!(ty, Ty::Int | Ty::Date | Ty::Timestamp) {
                        let out: Vec<i64> = (0..rows).map(|i| a.i64_at(i).wrapping_neg()).collect();
                        // the one number with no negative
                        if out.iter().enumerate().any(|(i, &x)| x == i64::MIN && a.is_valid(i)) {
                            overflow();
                        }
                        VV { data: Data::I64(Rc::new(out)), valid: a.valid.clone() }
                    } else {
                        let out: Vec<f64> = (0..rows).map(|i| -a.f64_at(i)).collect();
                        VV { data: Data::F64(Rc::new(out)), valid: a.valid.clone() }
                    }
                }
                UnOp::Not => {
                    let mut out = vec![0u8; rows];
                    let mut valid = vec![0u8; (rows + 7) / 8];
                    for i in 0..rows {
                        if let Some(x) = a.bool3_at(i) {
                            out[i] = !x as u8;
                            valid[i / 8] |= 1 << (i % 8);
                        }
                    }
                    VV { data: Data::Bool(Rc::new(out)), valid: Some(Rc::new(valid)) }
                }
            }
        }
        Bound::Binary { op, lhs, rhs, ty } => {
            let a = eval_vec(lhs, ctx);
            let b2 = eval_vec(rhs, ctx);
            eval_binary_vec(*op, a, b2, *ty, rows)
        }
        Bound::Call { func, args, ty } => match func.sig {
            Sig::Udf { id, strict, .. } => udf_call_vec(id, strict, args, *ty, ctx),
            _ => eval_call_vec(func.name, args, *ty, ctx),
        },
    }
}

pub(super) fn eval_binary_vec(op: BinOp, a: VV, b: VV, ty: Ty, rows: usize) -> VV {
    use BinOp::*;
    match op {
        And | Or => {
            if let (Data::Bool(ax), None, Data::Bool(bx), None) = (&a.data, &a.valid, &b.data, &b.valid) {
                let (ax, bx) = (&ax[..rows], &bx[..rows]);
                let mut out = vec![0u8; rows];
                if op == And {
                    for i in 0..rows {
                        out[i] = (ax[i] != 0 && bx[i] != 0) as u8;
                    }
                } else {
                    for i in 0..rows {
                        out[i] = (ax[i] != 0 || bx[i] != 0) as u8;
                    }
                }
                return VV::all_valid(Data::Bool(Rc::new(out)));
            }
            let mut out = vec![0u8; rows];
            let mut valid = vec![0u8; (rows + 7) / 8];
            for i in 0..rows {
                let (x, y) = (a.bool3_at(i), b.bool3_at(i));
                let r = if op == And {
                    match (x, y) {
                        (Some(false), _) | (_, Some(false)) => Some(false),
                        (Some(true), Some(true)) => Some(true),
                        _ => None,
                    }
                } else {
                    match (x, y) {
                        (Some(true), _) | (_, Some(true)) => Some(true),
                        (Some(false), Some(false)) => Some(false),
                        _ => None,
                    }
                };
                if let Some(r) = r {
                    out[i] = r as u8;
                    valid[i / 8] |= 1 << (i % 8);
                }
            }
            VV { data: Data::Bool(Rc::new(out)), valid: Some(Rc::new(valid)) }
        }
        Eq | Ne | Lt | Le | Gt | Ge => cmp_vec(op, a, b, rows),
        IntDiv => unreachable!("the binder makes it Div"),
        Add | Sub | Mul | Mod | Div => {
            let valid = valid_and(rows, &a, &b);
            if ty != Ty::Float {
                // Fast slice-vs-const int arithmetic: Add/Sub share one loop,
                // and non-zero const Div/Mod skip the bitmap clone & y==0 check.
                if let (Data::I64(xs), Data::Const(Val::Int(c))) = (&a.data, &b.data) {
                    let c = *c;
                    if !matches!(op, Div | Mod) || c != 0 {
                        let xs = &xs[..rows];
                        let mut out = vec![0i64; rows];
                        match op {
                            Add | Sub => {
                                let d = if op == Sub { c.wrapping_neg() } else { c };
                                let mut over = 0i64;
                                for i in 0..rows {
                                    let r = xs[i].wrapping_add(d);
                                    over |= (r ^ xs[i]) & (r ^ d);
                                    out[i] = r;
                                }
                                if over < 0 { overflow(); }
                            }
                            Mul => {
                                let most = i64::MAX / c.unsigned_abs().max(1).min(i64::MAX as u64) as i64;
                                let mut over = false;
                                for i in 0..rows {
                                    over |= (xs[i] > most) | (xs[i] < -most);
                                    out[i] = xs[i].wrapping_mul(c);
                                }
                                if over { overflow(); }
                            }
                            Div => {
                                for i in 0..rows { out[i] = xs[i].wrapping_div(c); }
                                if c == -1 && out.iter().enumerate().any(|(i, &x)| x == i64::MIN && bit(&valid, i)) {
                                    overflow();
                                }
                            }
                            Mod => for i in 0..rows { out[i] = xs[i].wrapping_rem(c); },
                            _ => unreachable!(),
                        }
                        return VV { data: Data::I64(Rc::new(out)), valid };
                    }
                }
                if op != Div && op != Mod {
                    let mut over = false;
                    let out: Vec<i64> = (0..rows)
                        .map(|i| {
                            let (x, y) = (a.i64_at(i), b.i64_at(i));
                            let (r, o) = match op {
                                Add => x.overflowing_add(y),
                                Sub => x.overflowing_sub(y),
                                Mul => x.overflowing_mul(y),
                                _ => unreachable!(),
                            };
                            over |= o && bit(&valid, i);
                            r
                        })
                        .collect();
                    if over {
                        overflow();
                    }
                    return VV { data: Data::I64(Rc::new(out)), valid };
                }
                // `//` truncates; // 0 and % 0 are NULL
                let mut v = to_bitmap(rows, &valid);
                let out: Vec<i64> = (0..rows)
                    .map(|i| {
                        let y = b.i64_at(i);
                        if y == 0 {
                            v[i / 8] &= !(1 << (i % 8));
                            0
                        } else if op == Div {
                            let (r, o) = a.i64_at(i).overflowing_div(y);
                            if o && v[i / 8] >> (i % 8) & 1 != 0 {
                                overflow();
                            }
                            r
                        } else {
                            a.i64_at(i).wrapping_rem(y)
                        }
                    })
                    .collect();
                VV { data: Data::I64(Rc::new(out)), valid: Some(Rc::new(v)) }
            } else {
                if let (Data::F64(xs), Data::Const(cv)) = (&a.data, &b.data) {
                    if let Some(c) = cv.as_f64() {
                        if op != Mod && (op != Div || c != 0.0) {
                            let xs = &xs[..rows];
                            let mut out = vec![0f64; rows];
                            match op {
                                Add | Sub => {
                                    let d = if op == Sub { -c } else { c };
                                    for i in 0..rows { out[i] = xs[i] + d; }
                                }
                                Mul => for i in 0..rows { out[i] = xs[i] * c; },
                                Div => for i in 0..rows { out[i] = xs[i] / c; },
                                _ => unreachable!(),
                            }
                            return VV { data: Data::F64(Rc::new(out)), valid };
                        }
                    }
                }
                if op != Div && op != Mod {
                    let out: Vec<f64> = (0..rows)
                        .map(|i| {
                            let (x, y) = (a.f64_at(i), b.f64_at(i));
                            match op {
                                Add => x + y,
                                Sub => x - y,
                                Mul => x * y,
                                _ => unreachable!(),
                            }
                        })
                        .collect();
                    return VV { data: Data::F64(Rc::new(out)), valid };
                }
                let out: Vec<f64> = (0..rows)
                    .map(|i| {
                        let (x, y) = (a.f64_at(i), b.f64_at(i));
                        let r = if op == Div { x / y } else { x % y };
                        // x/0 is infinite; 0/0 and x%0 the one NaN, which sorts last
                        if r.is_nan() { f64::NAN } else { r }
                    })
                    .collect();
                VV { data: Data::F64(Rc::new(out)), valid }
            }
        }
    }
}

/// A whole number, unless working it out overflowed.
pub(super) fn whole(x: Option<i64>) -> Val {
    x.map_or_else(|| { overflow(); Val::Null }, Val::Int)
}

#[cold]
fn overflow() {
    crate::udf::raise("whole-number arithmetic went past 64 bits".into());
}

pub(super) fn to_bitmap(rows: usize, valid: &Option<Rc<Vec<u8>>>) -> Vec<u8> {
    match valid {
        Some(v) => v.as_ref().clone(),
        None => vec![0xffu8; (rows + 7) / 8],
    }
}

pub(super) fn cmp_ord(op: BinOp, o: core::cmp::Ordering) -> bool {
    use BinOp::*;
    match op {
        Eq => o.is_eq(),
        Ne => !o.is_eq(),
        Lt => o.is_lt(),
        Le => o.is_le(),
        Gt => o.is_gt(),
        Ge => o.is_ge(),
        _ => unreachable!(),
    }
}

pub(super) fn cmp_vec(op: BinOp, a: VV, b: VV, rows: usize) -> VV {
    // fast path: dict codes vs string literal
    if let (Data::Codes { codes, dict }, Data::Const(Val::Text(lit))) = (&a.data, &b.data) {
        if matches!(op, BinOp::Eq | BinOp::Ne) {
            let code = dict.iter().position(|s| **s == **lit);
            let mut out = vec![0u8; rows];
            match code {
                Some(c) => {
                    let c = c as u16;
                    for i in 0..rows {
                        let hit = codes[i] == c;
                        out[i] = (if op == BinOp::Eq { hit } else { !hit }) as u8;
                    }
                }
                None => {
                    if op == BinOp::Ne {
                        out.fill(1);
                    }
                }
            }
            return VV { data: Data::Bool(Rc::new(out)), valid: a.valid.clone() };
        }
        // ordered comparison vs literal: per-code truth table
        let table: Vec<u8> =
            dict.iter().map(|s| cmp_ord(op, s.as_str().cmp(lit.as_str())) as u8).collect();
        let out: Vec<u8> = codes.iter().map(|&c| table.get(c as usize).copied().unwrap_or(0)).collect();
        return VV { data: Data::Bool(Rc::new(out)), valid: a.valid.clone() };
    }
    // numeric lane vs literal: specialized loops — the generic per-row
    // accessor path defeats auto-vectorization (measured ~10x slower)
    fn fill<T: Copy>(xs: &[T], f: impl Fn(T) -> bool) -> Vec<u8> {
        xs.iter().map(|&x| f(x) as u8).collect()
    }
    fn cmp_i64(op: BinOp, xs: &[i64], lit: i64) -> Vec<u8> {
        match op {
            BinOp::Eq => fill(xs, |x| x == lit),
            BinOp::Ne => fill(xs, |x| x != lit),
            BinOp::Lt => fill(xs, |x| x < lit),
            BinOp::Le => fill(xs, |x| x <= lit),
            BinOp::Gt => fill(xs, |x| x > lit),
            BinOp::Ge => fill(xs, |x| x >= lit),
            _ => unreachable!("cmp op"),
        }
    }
    // NaN is above every number: so `>` is "not `<=`"
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    fn cmp_f64<T: Copy>(op: BinOp, xs: &[T], lit: f64, f: impl Fn(T) -> f64) -> Vec<u8> {
        if lit.is_nan() {
            return fill(xs, |x| cmp_ord(op, canon(f(x)).total_cmp(&f64::NAN)));
        }
        match op {
            BinOp::Eq => fill(xs, |x| f(x) == lit),
            BinOp::Ne => fill(xs, |x| f(x) != lit),
            BinOp::Lt => fill(xs, |x| f(x) < lit),
            BinOp::Le => fill(xs, |x| f(x) <= lit),
            BinOp::Gt => fill(xs, |x| !(f(x) <= lit)),
            BinOp::Ge => fill(xs, |x| !(f(x) < lit)),
            _ => unreachable!("cmp op"),
        }
    }
    // literal on the left: mirror (lit < x  ==  x > lit)
    let (a, b, op) = if matches!(a.data, Data::Const(_)) {
        let m = match op {
            BinOp::Lt => BinOp::Gt,
            BinOp::Le => BinOp::Ge,
            BinOp::Gt => BinOp::Lt,
            BinOp::Ge => BinOp::Le,
            other => other,
        };
        (b, a, m)
    } else {
        (a, b, op)
    };
    if let Data::Const(cv) = &b.data {
        let out = match (&a.data, cv) {
            (Data::I64(xs), Val::Int(lit)) => Some(cmp_i64(op, xs, *lit)),
            (Data::I64(xs), Val::Float(lit)) if lit.fract() == 0.0 && lit.abs() < 9e15 => {
                Some(cmp_i64(op, xs, *lit as i64))
            }
            (Data::I64(xs), Val::Float(lit)) => Some(cmp_f64(op, xs, *lit, |x| x as f64)),
            (Data::F64(xs), Val::Int(lit)) => Some(cmp_f64(op, xs, *lit as f64, |x| x)),
            (Data::F64(xs), Val::Float(lit)) => Some(cmp_f64(op, xs, *lit, |x| x)),
            _ => None,
        };
        if let Some(out) = out {
            let valid = valid_and(rows, &a, &b);
            return VV { data: Data::Bool(Rc::new(out)), valid };
        }
    }
    // numeric path
    let numeric = |d: &Data| {
        matches!(d, Data::I64(_) | Data::F64(_))
            || matches!(d, Data::Const(v) if v.as_f64().is_some())
    };
    if numeric(&a.data) && numeric(&b.data) {
        let valid = valid_and(rows, &a, &b);
        // whole numbers as such: doubles run together past 2^53
        let ints = |d: &Data| matches!(d, Data::I64(_) | Data::Const(Val::Int(_)));
        let out: Vec<u8> = if ints(&a.data) && ints(&b.data) {
            (0..rows).map(|i| cmp_ord(op, a.i64_at(i).cmp(&b.i64_at(i))) as u8).collect()
        } else {
            (0..rows).map(|i| cmp_ord(op, canon(a.f64_at(i)).total_cmp(&canon(b.f64_at(i)))) as u8).collect()
        };
        return VV { data: Data::Bool(Rc::new(out)), valid };
    }
    // generic (text/text, codes/codes, …)
    let valid = valid_and(rows, &a, &b);
    let mut out = vec![0u8; rows];
    for i in 0..rows {
        if !bit(&valid, i) {
            continue;
        }
        let r = match (a.text_at(i), b.text_at(i)) {
            (Some(x), Some(y)) => cmp_ord(op, x.cmp(&y)),
            _ => cmp_ord(op, canon(a.f64_at(i)).total_cmp(&canon(b.f64_at(i)))),
        };
        out[i] = r as u8;
    }
    VV { data: Data::Bool(Rc::new(out)), valid }
}

/// LIKE's case folding, one character to one character: ASCII folds as
/// ASCII, anything else through its Unicode lowercase — unless that
/// lowercase contains ASCII (long s), which keeps the character as it is.
/// Only two characters fold onto ASCII, as DuckDB has them: dotted capital I
/// (`İzmir`) and the Kelvin sign. The byte kernels fold ASCII only, so a
/// needle with an `i` or a `k` needs `folds_oddly` asked of what they missed.
/// `%` and `_` fold to themselves.
#[inline]
pub(super) fn like_fold(c: char) -> char {
    match c {
        'İ' => return 'i',
        '\u{212A}' => return 'k',
        c if c.is_ascii() => return c.to_ascii_lowercase(),
        _ => {}
    }
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) if !x.is_ascii() => x,
        _ => c,
    }
}

/// Whether a match of ASCII `needle` in `text` may have been missed by a byte
/// kernel: the needle has an `i` or a `k`, the text what folds onto one.
pub(super) fn folds_oddly(needle: &[u8], text: &[u8]) -> bool {
    // (E2 84 also starts `™` and others, which costs a second look)
    needle.iter().any(|c| matches!(c, b'i' | b'k'))
        && text.windows(2).fold(false, |hit, w| hit | (w == [0xC4, 0xB0]) | (w == [0xE2, 0x84]))
}

/// ILIKE '%needle%' of bytes that are text, for an ASCII needle.
pub(super) fn contains_folded(b: &[u8], needle: &str) -> bool {
    crate::text::contains_ci(b, needle.as_bytes())
        || (folds_oddly(needle.as_bytes(), b) && core::str::from_utf8(b).is_ok_and(|s| like_fold_str(s).contains(needle)))
}

pub(super) fn like_fold_str(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    s.chars().map(like_fold).collect()
}

/// LIKE, which minds case: the shape's needle against the string.
pub(super) fn like_exact(shape: &LikeShape, s: &str, pattern: &str) -> bool {
    match shape {
        LikeShape::Contains(n) => s.contains(n.as_str()),
        LikeShape::Prefix(n) => s.starts_with(n.as_str()),
        LikeShape::Suffix(n) => s.ends_with(n.as_str()),
        LikeShape::Exact(n) => s == n,
        LikeShape::General => like_rec(&pattern.chars().collect::<Vec<_>>(), &s.chars().collect::<Vec<_>>()),
    }
}

/// ILIKE (%/_ wildcards, case-insensitive through like_fold)
pub(super) fn like_match(pattern: &str, s: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(like_fold).collect();
    let sc: Vec<char> = s.chars().map(like_fold).collect();
    like_rec(&p, &sc)
}

pub(super) fn like_rec(p: &[char], s: &[char]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some('%') => (0..=s.len()).any(|k| like_rec(&p[1..], &s[k..])),
        Some('_') => !s.is_empty() && like_rec(&p[1..], &s[1..]),
        Some(c) => !s.is_empty() && s[0] == unmark(*c) && like_rec(&p[1..], &s[1..]),
    }
}

/// An escaped wildcard of LIKE … ESCAPE (binder::LIKE_LIT_*) as the literal
/// character it matches.
#[inline]
pub(super) fn unmark(c: char) -> char {
    match c {
        crate::sql::binder::LIKE_LIT_PCT => '%',
        crate::sql::binder::LIKE_LIT_US => '_',
        c => c,
    }
}

/// GLOB: case-sensitive; `*` any run, `?` one character, `[…]` one
/// of a set (`a-z` ranges, `!` negates, a leading `]` is literal).
pub(super) fn glob_match(p: &[char], s: &[char]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some('*') => (0..=s.len()).any(|k| glob_match(&p[1..], &s[k..])),
        Some('?') => !s.is_empty() && glob_match(&p[1..], &s[1..]),
        Some('[') => {
            let Some(&c) = s.first() else { return false };
            let neg = p.get(1) == Some(&'!');
            let mut i = 1 + neg as usize;
            let (mut hit, mut first) = (false, true);
            loop {
                let Some(&x) = p.get(i) else { return false }; // unclosed: matches nothing
                if x == ']' && !first {
                    break;
                }
                first = false;
                match (p.get(i + 1), p.get(i + 2)) {
                    (Some('-'), Some(&y)) if y != ']' => {
                        hit |= (x..=y).contains(&c);
                        i += 3;
                    }
                    _ => {
                        hit |= x == c;
                        i += 1;
                    }
                }
            }
            hit != neg && glob_match(&p[i + 1..], &s[1..])
        }
        Some(&c) => s.first() == Some(&c) && glob_match(&p[1..], &s[1..]),
    }
}

thread_local! {
    /// Dictionary LIKE truth tables, most recent first. A dictionary is one
    /// table-level Rc shared by every row group, so (its address, the
    /// pattern) names a table; holding a Weak keeps that address from being
    /// reused by another dictionary while the entry lives.
    static DICT_LIKE: std::cell::RefCell<Vec<(std::rc::Weak<Vec<VStr>>, String, Rc<Vec<u8>>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}
const DICT_LIKE_ENTRIES: usize = 16;

/// `LIKE p` over every entry of `dict`, computed once and reused across row
/// groups and queries (grantnav: 24 row groups rebuilt a 65K-entry table 24x).
pub(super) fn dict_like_table(dict: &Rc<Vec<VStr>>, p: &str) -> Rc<Vec<u8>> {
    let hit = DICT_LIKE.with(|c| {
        let mut c = c.borrow_mut();
        let i = c.iter().position(|(d, q, _)| core::ptr::eq(d.as_ptr(), Rc::as_ptr(dict)) && q == p)?;
        let e = c.remove(i);
        let t = e.2.clone();
        c.insert(0, e);
        Some(t)
    });
    if let Some(t) = hit {
        return t;
    }
    let shape = classify_like(p);
    let t: Rc<Vec<u8>> = Rc::new(dict.iter().map(|s| like_shape_match(&shape, s, p) as u8).collect());
    DICT_LIKE.with(|c| {
        let mut c = c.borrow_mut();
        c.retain(|(d, _, _)| d.strong_count() > 0); // dictionaries of closed tables
        c.insert(0, (Rc::downgrade(dict), p.to_string(), t.clone()));
        c.truncate(DICT_LIKE_ENTRIES);
    });
    t
}

/// The literal shapes of a LIKE pattern (needles stored folded, like_fold_str).
pub(super) enum LikeShape {
    Contains(String),
    Prefix(String),
    Suffix(String),
    Exact(String),
    General,
}

impl LikeShape {
    /// Only shapes whose needle is ASCII (the byte kernels' domain); a
    /// non-ASCII needle becomes General, which routes through folding.
    pub(super) fn ascii(self) -> LikeShape {
        match &self {
            LikeShape::Contains(n) | LikeShape::Prefix(n) | LikeShape::Suffix(n) | LikeShape::Exact(n)
                if !n.is_ascii() =>
            {
                LikeShape::General
            }
            _ => self,
        }
    }
}

pub(super) fn classify_like(p: &str) -> LikeShape {
    classify(p, true)
}

/// `fold`: the needle folded, for ILIKE; as written for LIKE.
pub(super) fn classify(p: &str, fold: bool) -> LikeShape {
    let inner_has_wildcard = |s: &str| s.contains('%') || s.contains('_');
    let starts = p.starts_with('%');
    let ends = p.ends_with('%') && p.len() >= 2;
    let core: &str = match (starts, ends) {
        (true, true) if p.len() >= 2 => &p[1..p.len() - 1],
        (true, false) => &p[1..],
        (false, true) => &p[..p.len() - 1],
        _ => p,
    };
    if inner_has_wildcard(core) || core.is_empty() {
        return LikeShape::General;
    }
    // an escaped wildcard is its literal character in a needle
    let needle = if fold { like_fold_str(core) } else { core.to_string() }.chars().map(unmark).collect();
    match (starts, ends) {
        (true, true) => LikeShape::Contains(needle),
        (true, false) => LikeShape::Suffix(needle),
        (false, true) => LikeShape::Prefix(needle),
        (false, false) => LikeShape::Exact(needle),
    }
}

/// substr(s, start[, len]) by characters, as DuckDB counts: from 1; a
/// negative start from the end; a negative length to the left of the start.
pub(super) fn substr_str(s: &str, start: i64, len: Option<i64>) -> String {
    let (b0, b1) = substr_bounds(s, start, len);
    s[b0..b1].to_string()
}

/// Byte bounds of the char-based substring (empty range when out of bounds).
pub(super) fn substr_bounds(s: &str, start: i64, len: Option<i64>) -> (usize, usize) {
    let (start, len) = if start >= 1 && len.is_none_or(|l| l >= 0) {
        (start as usize - 1, len.map(|l| l as usize))
    } else {
        let n = s.chars().count() as i64;
        let at = if start > 0 { start - 1 } else if start < 0 { n.saturating_add(start) } else { -1 };
        if n > 0 && at > n && len.is_some_and(|l| l < 0) {
            // DuckDB counts from the end of the text or from `start`, by
            // whether any row of the column is not ASCII
            crate::udf::raise("substr: a negative length from past the end".into());
        }
        let (lo, hi) = match len {
            None => (at, n),
            Some(l) if l >= 0 => (at, at.saturating_add(l)),
            Some(l) => (at.saturating_add(l), at),
        };
        let (lo, hi) = (lo.clamp(0, n), hi.clamp(0, n));
        (lo as usize, Some((hi - lo).max(0) as usize))
    };
    let Some((b0, _)) = s.char_indices().nth(start) else {
        return (0, 0);
    };
    let end = match len {
        None => s.len(),
        Some(l) => s[b0..].char_indices().nth(l).map(|(b, _)| b0 + b).unwrap_or(s.len()),
    };
    (b0, end)
}

/// One string against a classified pattern (needles are folded). ASCII
/// needles run the byte kernels; a needle with non-ASCII letters folds the
/// string first — and can never match a pure-ASCII string, since a needle is
/// folded already.
pub(super) fn like_shape_match(shape: &LikeShape, s: &str, full_pattern: &str) -> bool {
    let b = s.as_bytes();
    let needle = match shape {
        LikeShape::Contains(n) | LikeShape::Prefix(n) | LikeShape::Suffix(n) | LikeShape::Exact(n) => n,
        LikeShape::General => return like_match(full_pattern, s),
    };
    let folded = || {
        let f = like_fold_str(s);
        return match shape {
            LikeShape::Contains(n) => f.contains(n.as_str()),
            LikeShape::Prefix(n) => f.starts_with(n.as_str()),
            LikeShape::Suffix(n) => f.ends_with(n.as_str()),
            _ => f == *needle,
        };
    };
    if !needle.is_ascii() {
        return !s.is_ascii() && folded();
    }
    let hit = match shape {
        LikeShape::Contains(n) => crate::text::contains_ci(b, n.as_bytes()),
        LikeShape::Prefix(n) => crate::text::prefix_ci(b, n.as_bytes()),
        LikeShape::Suffix(n) => crate::text::suffix_ci(b, n.as_bytes()),
        LikeShape::Exact(n) => crate::text::eq_ci(b, n.as_bytes()),
        LikeShape::General => like_match(full_pattern, s),
    };
    hit || (folds_oddly(needle.as_bytes(), b) && folded())
}

pub(super) fn eval_call_vec(name: &str, args: &[Bound], ty: Ty, ctx: &GroupCtx) -> VV {
    let rows = ctx.rows;
    match name {
        "in_set" | "exists_set" => {
            let Bound::Set(set) = &args[1] else { unreachable!("the binder checks the set argument") };
            in_set_vec(&args[0], set, name == "exists_set", ctx)
        }
        #[cfg(feature = "search")]
        "search" => super::search::eval_search(args, ctx),
        #[cfg(feature = "search")]
        "search_rank" => super::search::eval_rank(args, ctx),
        "rowid" => ctx.column(super::ROWID_LANE),
        "glob" => {
            let a = eval_vec(&args[0], ctx);
            let pat = eval_vec(&args[1], ctx);
            if let Data::Const(Val::Text(p)) = &pat.data {
                let p: Vec<char> = p.chars().collect();
                let matches = |s: &str| glob_match(&p, &s.chars().collect::<Vec<_>>()) as u8;
                if let Data::Codes { codes, dict } = &a.data {
                    let table: Vec<u8> = dict.iter().map(|s| matches(s)).collect();
                    let out: Vec<u8> = codes.iter().map(|&c| table.get(c as usize).copied().unwrap_or(0)).collect();
                    return VV { data: Data::Bool(Rc::new(out)), valid: a.valid.clone() };
                }
            }
            let valid = valid_and(rows, &a, &pat);
            let mut out = vec![0u8; rows];
            for (i, o) in out.iter_mut().enumerate() {
                if bit(&valid, i) {
                    if let (Some(s), Some(p)) = (a.text_at(i), pat.text_at(i)) {
                        *o = glob_match(&p.chars().collect::<Vec<_>>(), &s.chars().collect::<Vec<_>>()) as u8;
                    }
                }
            }
            VV { data: Data::Bool(Rc::new(out)), valid }
        }
        "isnull" => {
            let a = eval_vec(&args[0], ctx);
            let out: Vec<u8> = (0..rows).map(|i| !a.is_valid(i) as u8).collect();
            VV::all_valid(Data::Bool(Rc::new(out)))
        }
        "between" => {
            let x = eval_vec(&args[0], ctx);
            let lo = eval_vec(&args[1], ctx);
            let hi = eval_vec(&args[2], ctx);
            if let (Data::F64(xs), Data::Const(lo_c), Data::Const(hi_c)) = (&x.data, &lo.data, &hi.data) {
                if let (Some(lo_f), Some(hi_f)) = (lo_c.as_f64().filter(|x| !x.is_nan()), hi_c.as_f64().filter(|x| !x.is_nan())) {
                    let mut out = vec![0u8; rows];
                    for i in 0..rows {
                        out[i] = (xs[i] >= lo_f && xs[i] <= hi_f) as u8;
                    }
                    return VV { data: Data::Bool(Rc::new(out)), valid: x.valid.clone() };
                }
            }
            let ge = cmp_vec(BinOp::Ge, x.clone(), lo, rows);
            let le = cmp_vec(BinOp::Le, x, hi, rows);
            eval_binary_vec(BinOp::And, ge, le, Ty::Bool, rows)
        }
        "in" => {
            let needle = eval_vec(&args[0], ctx);
            // dict-aware: string list vs codes -> per-code membership table
            if let Data::Codes { codes, dict } = &needle.data {
                let lits: Option<Vec<&str>> = args[1..]
                    .iter()
                    .map(|a| match a {
                        Bound::Str(s) => Some(s.as_str()),
                        _ => None,
                    })
                    .collect();
                if let Some(lits) = lits {
                    let table: Vec<u8> = dict
                        .iter()
                        .map(|s| lits.iter().any(|l| *l == s.as_str()) as u8)
                        .collect();
                    let out: Vec<u8> = codes.iter().map(|&c| table.get(c as usize).copied().unwrap_or(0)).collect();
                    return VV { data: Data::Bool(Rc::new(out)), valid: needle.valid.clone() };
                }
            }
            // numeric literal lists without NULLs: scan the typed slice directly
            if let Data::I64(xs) = &needle.data {
                let lits: Option<Vec<i64>> = args[1..]
                    .iter()
                    .map(|a| match a {
                        Bound::Number(n, _) if n.fract() == 0.0 && n.abs() <= 9e15 => Some(*n as i64),
                        _ => None,
                    })
                    .collect();
                if let Some(lits) = lits {
                    let mut out = vec![0u8; rows];
                    for i in 0..rows {
                        out[i] = lits.contains(&xs[i]) as u8;
                    }
                    return VV { data: Data::Bool(Rc::new(out)), valid: needle.valid.clone() };
                }
            }
            if let Data::F64(xs) = &needle.data {
                let lits: Option<Vec<f64>> = args[1..]
                    .iter()
                    .map(|a| match a {
                        Bound::Number(n, _) => Some(*n),
                        _ => None,
                    })
                    .collect();
                if let Some(lits) = lits {
                    let mut out = vec![0u8; rows];
                    for i in 0..rows {
                        out[i] = lits.contains(&xs[i]) as u8; // (a literal is never NaN)
                    }
                    return VV { data: Data::Bool(Rc::new(out)), valid: needle.valid.clone() };
                }
            }
            // generic with SQL IN null semantics
            let items: Vec<VV> = args[1..].iter().map(|a| eval_vec(a, ctx)).collect();
            let mut out = vec![0u8; rows];
            let mut valid = vec![0u8; (rows + 7) / 8];
            for i in 0..rows {
                if !needle.is_valid(i) {
                    continue;
                }
                let nv = lane_val(&needle, i);
                let mut saw_null = false;
                let mut hit = false;
                for it in &items {
                    if !it.is_valid(i) {
                        saw_null = true;
                        continue;
                    }
                    if nv.eq_sql(&lane_val(it, i)) == Some(true) {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    out[i] = 1;
                    valid[i / 8] |= 1 << (i % 8);
                } else if !saw_null {
                    valid[i / 8] |= 1 << (i % 8);
                }
            }
            VV { data: Data::Bool(Rc::new(out)), valid: Some(Rc::new(valid)) }
        }
        "like" => {
            let a = eval_vec(&args[0], ctx);
            let pat = eval_vec(&args[1], ctx);
            if let Data::Const(Val::Text(p)) = &pat.data {
                let shape = classify(p, false);
                if let Data::Codes { codes, dict } = &a.data {
                    let table: Vec<u8> = dict.iter().map(|s| like_exact(&shape, s, p) as u8).collect();
                    let out: Vec<u8> = codes.iter().map(|&c| table.get(c as usize).copied().unwrap_or(0)).collect();
                    return VV { data: Data::Bool(Rc::new(out)), valid: a.valid.clone() };
                }
                if let Data::Text(texts) = &a.data {
                    let out: Vec<u8> = texts[..rows].iter().map(|s| like_exact(&shape, s, p) as u8).collect();
                    return VV { data: Data::Bool(Rc::new(out)), valid: a.valid.clone() };
                }
            }
            let valid = valid_and(rows, &a, &pat);
            let mut out = vec![0u8; rows];
            for (i, o) in out.iter_mut().enumerate() {
                if bit(&valid, i) {
                    if let (Some(s), Some(p)) = (a.text_at(i), pat.text_at(i)) {
                        *o = like_exact(&LikeShape::General, &s, &p) as u8;
                    }
                }
            }
            VV { data: Data::Bool(Rc::new(out)), valid }
        }
        "$checked" => {
            let v = eval_vec(&args[0], ctx);
            let range = match (args.get(3), args.get(4)) {
                (Some(Bound::Number(lo, _)), Some(Bound::Number(hi, _))) => Some((*lo as i64, *hi as i64)),
                _ => None,
            };
            if (v.valid.is_none() && !matches!(v.data, Data::Const(_)) && range.is_none()) || rows == 0 {
                return v;
            }
            // (its own source: only the range is asked about)
            let src = if matches!(args[1], Bound::Null) { v.clone() } else { eval_vec(&args[1], ctx) };
            let ok = |i: usize| v.is_valid(i) && range.is_none_or(|(lo, hi)| (lo..=hi).contains(&v.i64_at(i)));
            let bad = |i: usize| src.is_valid(i) && !ok(i);
            let used = |i: usize| match &ctx.raise {
                Raise::No => false,
                Raise::All => true,
                Raise::Kept(k) => k[i] != 0,
            };
            if let (Some(i), Bound::Str(what)) = ((0..rows).find(|&i| used(i) && bad(i)), &args[2]) {
                let shown = match lane_val(&src, i) {
                    Val::Text(s) => format!("'{s}'"),
                    Val::Int(x) => x.to_string(),
                    Val::Float(x) => crate::sql::binder::number_text(x, true),
                    _ => String::new(),
                };
                crate::udf::raise(format!("{what} {shown}"));
            }
            if range.is_none() || matches!(v.data, Data::Const(_)) {
                return v;
            }
            lanes_to_vv(rows, ty, &mut |i| if ok(i) { lane_val(&v, i) } else { Val::Null })
        }
        "ilike" => {
            // direct plain-text column vs constant contains-pattern: scan the
            // contiguous byte blob ONCE (SIMD on wasm), walking offsets along
            // the hits — no per-string calls, no String materialization
            if let (Bound::Column { index, .. }, Bound::Str(p)) = (&args[0], &args[1]) {
                if let Some((GroupCol::Text { offsets, bytes, .. }, validity)) =
                    ctx.cols.get(index)
                {
                    if let LikeShape::Contains(needle) = classify_like(p).ascii() {
                        let n = needle.as_bytes();
                        let blob = &bytes[..offsets[rows] as usize];
                        let mut out = vec![0u8; rows];
                        let mut row = 0usize;
                        let mut pos = 0usize;
                        while let Some(hit) = crate::text::find_ci(blob, pos, n) {
                            while (offsets[row + 1] as usize) <= hit {
                                row += 1;
                            }
                            let end = offsets[row + 1] as usize;
                            if hit + n.len() <= end {
                                out[row] = 1;
                                pos = end; // matched: skip the rest of this string
                            } else {
                                pos = hit + 1; // straddles a boundary: not a match
                            }
                        }
                        if folds_oddly(n, blob) {
                            for (r, o) in out.iter_mut().enumerate().filter(|(_, o)| **o == 0) {
                                *o = contains_folded(&blob[offsets[r] as usize..offsets[r + 1] as usize], &needle) as u8;
                            }
                        }
                        return VV { data: Data::Bool(Rc::new(out)), valid: validity.clone() };
                    }
                    // a literal needle with non-ASCII letters: every ASCII
                    // character of the folded needle must appear ASCII-folded
                    // in a match (`İ` and the Kelvin sign apart), so its
                    // longest ASCII run prefilters the blob scan and only the
                    // strings holding it are folded and checked
                    let shape = classify_like(p);
                    if let LikeShape::Contains(n) | LikeShape::Prefix(n) | LikeShape::Suffix(n) | LikeShape::Exact(n) = &shape {
                        if !n.is_ascii() {
                            let run = n.split(|c: char| !c.is_ascii()).max_by_key(|s| s.len()).unwrap_or("");
                            let blob = &bytes[..offsets[rows] as usize];
                            let s_at = |r: usize| {
                                core::str::from_utf8(&blob[offsets[r] as usize..offsets[r + 1] as usize]).unwrap_or("")
                            };
                            let mut out = vec![0u8; rows];
                            if run.is_empty() || folds_oddly(run.as_bytes(), blob) {
                                for (r, o) in out.iter_mut().enumerate() {
                                    *o = like_shape_match(&shape, s_at(r), p) as u8;
                                }
                            } else {
                                let rb = run.as_bytes();
                                let (mut row, mut pos) = (0usize, 0usize);
                                while let Some(hit) = crate::text::find_ci(blob, pos, rb) {
                                    while (offsets[row + 1] as usize) <= hit {
                                        row += 1;
                                    }
                                    let end = offsets[row + 1] as usize;
                                    if hit + rb.len() <= end {
                                        out[row] = like_shape_match(&shape, s_at(row), p) as u8;
                                        pos = end;
                                    } else {
                                        pos = hit + 1;
                                    }
                                }
                            }
                            return VV { data: Data::Bool(Rc::new(out)), valid: validity.clone() };
                        }
                    }
                }
            }
            let a = eval_vec(&args[0], ctx);
            let pat = eval_vec(&args[1], ctx);
            if let (Data::Codes { codes, dict }, Data::Const(Val::Text(p))) = (&a.data, &pat.data) {
                // pattern evaluated once per dictionary entry — and once per
                // dictionary, not per row group (dict_like_table)
                let table = dict_like_table(dict, p);
                let out: Vec<u8> = codes.iter().map(|&c| table.get(c as usize).copied().unwrap_or(0)).collect();
                return VV { data: Data::Bool(Rc::new(out)), valid: a.valid.clone() };
            }
            // string lanes vs constant pattern: literal fast paths (%x% / x% /
            // %x / exact); the general matcher only sees real wildcards
            if let (Data::Text(texts), Data::Const(Val::Text(p))) = (&a.data, &pat.data) {
                let shape = classify_like(p);
                let mut out = vec![0u8; rows];
                for i in 0..rows {
                    out[i] = like_shape_match(&shape, &texts[i], p) as u8;
                }
                return VV { data: Data::Bool(Rc::new(out)), valid: a.valid.clone() };
            }
            let valid = valid_and(rows, &a, &pat);
            let mut out = vec![0u8; rows];
            for i in 0..rows {
                if bit(&valid, i) {
                    if let (Some(s), Some(p)) = (a.text_at(i), pat.text_at(i)) {
                        out[i] = like_match(&p, &s) as u8;
                    }
                }
            }
            VV { data: Data::Bool(Rc::new(out)), valid }
        }
        "coalesce" | "ifnull" => {
            let first = eval_vec(&args[0], ctx);
            // A nullable column can still be all-present in this row group.
            // Keep its native vector (including dictionary codes) in that case.
            if first.valid.is_none() && !matches!(first.data, Data::Const(Val::Null)) {
                return first;
            }
            let items: Vec<VV> = std::iter::once(first)
                .chain(args[1..].iter().map(|a| eval_vec(a, ctx)))
                .collect();
            lanes_to_vv(rows, ty, &mut |i| {
                items.iter().find(|v| v.is_valid(i)).map(|v| lane_val(v, i)).unwrap_or(Val::Null)
            })
        }
        "if" | "case" => {
            let items: Vec<VV> = args.iter().map(|a| eval_vec(a, ctx)).collect();
            // numeric 1-condition fast path: `case when c then t [else e] end`
            if matches!(ty, Ty::Int | Ty::Float) && (items.len() == 2 || items.len() == 3) {
                let numeric_or_null = |v: &VV| {
                    matches!(v.data, Data::F64(_) | Data::I64(_))
                        || matches!(&v.data, Data::Const(Val::Null))
                        || matches!(&v.data, Data::Const(c) if c.as_f64().is_some())
                };
                let cond = &items[0];
                let then_v = &items[1];
                let else_null = VV::const_val(Val::Null);
                let else_v = items.get(2).unwrap_or(&else_null);
                if let Data::Bool(cb) = &cond.data {
                    let cv = cond.valid.as_deref().map(|v| v.as_slice());
                    // `case when c then const_i else const_i end` (conditional count):
                    // all-valid I64 lane, no bitmap allocation or bit writes
                    if let (Ty::Int, Data::Const(Val::Int(a)), Data::Const(Val::Int(b))) =
                        (ty, &then_v.data, &else_v.data)
                    {
                        let (a, b) = (*a, *b);
                        let mut out = vec![0i64; rows];
                        for i in 0..rows {
                            let c_true = cb[i] != 0 && cv.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
                            out[i] = if c_true { a } else { b };
                        }
                        return VV::all_valid(Data::I64(Rc::new(out)));
                    }
                    // (whole numbers stay so: doubles run together past 2^53)
                    if ty == Ty::Int && numeric_or_null(then_v) && numeric_or_null(else_v) {
                        let mut out = vec![0i64; rows];
                        let mut valid = vec![0u8; rows.div_ceil(8)];
                        for i in 0..rows {
                            let c_true = cb[i] != 0 && cv.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
                            let src = if c_true { then_v } else { else_v };
                            if src.is_valid(i) {
                                out[i] = src.i64_at(i);
                                valid[i / 8] |= 1 << (i % 8);
                            }
                        }
                        return VV { data: Data::I64(Rc::new(out)), valid: Some(Rc::new(valid)) };
                    }
                    if numeric_or_null(then_v) && numeric_or_null(else_v) {
                        let mut out = vec![0f64; rows];
                        let mut valid = vec![0u8; (rows + 7) / 8];
                        for i in 0..rows {
                            let c_true = cb[i] != 0 && cv.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
                            let src = if c_true { then_v } else { else_v };
                            if src.is_valid(i) {
                                out[i] = src.f64_at(i);
                                valid[i / 8] |= 1 << (i % 8);
                            }
                        }
                        return VV { data: Data::F64(Rc::new(out)), valid: Some(Rc::new(valid)) };
                    }
                }
            }
            lanes_to_vv(rows, ty, &mut |i| {
                let mut k = 0;
                while k + 1 < items.len() {
                    if items[k].bool3_at(i) == Some(true) {
                        return lane_val(&items[k + 1], i);
                    }
                    k += 2;
                }
                if items.len() % 2 == 1 {
                    lane_val(items.last().unwrap(), i)
                } else {
                    Val::Null
                }
            })
        }
        "floor" | "ceil" | "abs" | "round" if args.len() == 1 => {
            let a = eval_vec(&args[0], ctx);
            match (&a.data, name) {
                (Data::F64(xs), _) => {
                    let f: fn(f64) -> f64 = match name {
                        "floor" => f64::floor,
                        "ceil" => f64::ceil,
                        "abs" => f64::abs,
                        _ => f64::round,
                    };
                    let mut out = vec![0f64; rows];
                    for i in 0..rows {
                        out[i] = f(xs[i]);
                    }
                    VV { data: Data::F64(Rc::new(out)), valid: a.valid }
                }
                (Data::I64(_), "floor" | "ceil") => a,
                (Data::I64(xs), "abs") => {
                    let mut out = vec![0i64; rows];
                    for i in 0..rows {
                        out[i] = xs[i].wrapping_abs();
                    }
                    if out.iter().enumerate().any(|(i, &x)| x == i64::MIN && a.is_valid(i)) {
                        overflow();
                    }
                    VV { data: Data::I64(Rc::new(out)), valid: a.valid }
                }
                _ => {
                    let mut s = Vec::with_capacity(1);
                    lanes_to_vv(rows, ty, &mut |i| {
                        s.clear();
                        s.push(lane_val(&a, i));
                        scalar_fn(name, &s)
                    })
                }
            }
        }
        "substr" => {
            let a = eval_vec(&args[0], ctx);
            let start_lit = match &args[1] {
                Bound::Number(f, _) => Some(*f),
                _ => None,
            };
            // None = no len arg; Some(None) would be non-literal (fall back)
            let len_lit: Option<Option<f64>> = match args.get(2) {
                None => Some(None),
                Some(Bound::Number(f, _)) => Some(Some(*f)),
                _ => None,
            };
            if let (Some(sf), Some(lf)) = (start_lit, len_lit) {
                let start = sf as i64;
                let len = lf.map(|f| f as i64);
                // per-dictionary-entry, then per-row Rc clones
                if let Data::Codes { codes, dict } = &a.data {
                    let table: Vec<VStr> =
                        dict.iter().map(|s| Rc::new(substr_str(s, start, len))).collect();
                    let out: Vec<VStr> = codes.iter().map(|&c| table.get(c as usize).cloned().unwrap_or_default()).collect();
                    return VV { data: Data::Text(Rc::new(out)), valid: a.valid.clone() };
                }
                // straight over the string lane: one output allocation per row
                if let Data::Text(texts) = &a.data {
                    let out: Vec<VStr> =
                        texts.iter().map(|s| Rc::new(substr_str(s, start, len))).collect();
                    return VV { data: Data::Text(Rc::new(out)), valid: a.valid.clone() };
                }
            }
            let items: Vec<VV> =
                std::iter::once(a).chain(args[1..].iter().map(|e| eval_vec(e, ctx))).collect();
            let mut s = Vec::with_capacity(items.len());
            lanes_to_vv(rows, ty, &mut |i| {
                s.clear();
                for v in &items {
                    s.push(lane_val(v, i));
                }
                scalar_fn(name, &s)
            })
        }
        "int" | "float" => {
            let want_int = name == "int";
            // fused cast(substr(col, lit[, lit])): slice + parse straight out of
            // the column's byte blob — no substring materialization at all
            if let Bound::Call { func, args: sargs, .. } = &args[0] {
                if func.name == "substr" {
                    let start_lit = match sargs.get(1) {
                        Some(Bound::Number(f, _)) => Some(*f as i64),
                        _ => None,
                    };
                    let len_lit: Option<Option<i64>> = match sargs.get(2) {
                        None => Some(None),
                        Some(Bound::Number(f, _)) => Some(Some(*f as i64)),
                        _ => None,
                    };
                    if let (Bound::Column { index, .. }, Some(start), Some(len)) =
                        (&sargs[0], start_lit, len_lit)
                    {
                        if let Some((GroupCol::Text { offsets, bytes, .. }, validity)) =
                            ctx.cols.get(index)
                        {
                            let colvalid = validity.clone();
                            let cv = |i: usize| {
                                colvalid.as_deref().map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0)
                            };
                            let mut valid = vec![0u8; (rows + 7) / 8];
                            let mut outf = vec![0f64; rows];
                            let mut outi = vec![0i64; rows];
                            for i in 0..rows {
                                if !cv(i) {
                                    continue;
                                }
                                let cell =
                                    &bytes[offsets[i] as usize..offsets[i + 1] as usize];
                                let Ok(cs) = core::str::from_utf8(cell) else { continue };
                                let (b0, b1) = substr_bounds(cs, start, len);
                                let piece = cs[b0..b1].trim();
                                if want_int {
                                    if let Some(x) = text_int(piece) {
                                        outi[i] = x;
                                        valid[i / 8] |= 1 << (i % 8);
                                    }
                                } else if let Some(x) = text_float(piece) {
                                    outf[i] = x;
                                    valid[i / 8] |= 1 << (i % 8);
                                }
                            }
                            return if want_int {
                                VV { data: Data::I64(Rc::new(outi)), valid: Some(Rc::new(valid)) }
                            } else {
                                VV { data: Data::F64(Rc::new(outf)), valid: Some(Rc::new(valid)) }
                            };
                        }
                    }
                }
            }
            let a = eval_vec(&args[0], ctx);
            match &a.data {
                // parse straight from the string lane — no Val boxing, no Rc churn
                Data::Text(texts) => {
                    let mut valid = vec![0u8; (rows + 7) / 8];
                    if want_int {
                        let mut out = vec![0i64; rows];
                        for i in 0..rows {
                            if !a.is_valid(i) {
                                continue;
                            }
                            if let Some(x) = text_int(texts[i].trim()) {
                                out[i] = x;
                                valid[i / 8] |= 1 << (i % 8);
                            }
                        }
                        VV { data: Data::I64(Rc::new(out)), valid: Some(Rc::new(valid)) }
                    } else {
                        let mut out = vec![0f64; rows];
                        for i in 0..rows {
                            if !a.is_valid(i) {
                                continue;
                            }
                            if let Some(x) = text_float(&texts[i]) {
                                out[i] = x;
                                valid[i / 8] |= 1 << (i % 8);
                            }
                        }
                        VV { data: Data::F64(Rc::new(out)), valid: Some(Rc::new(valid)) }
                    }
                }
                // dictionary column: parse each distinct value once
                Data::Codes { codes, dict } if want_int => {
                    let table: Vec<Option<i64>> = dict.iter().map(|s| text_int(s.trim())).collect();
                    let mut valid = vec![0u8; rows.div_ceil(8)];
                    let mut out = vec![0i64; rows];
                    for i in 0..rows {
                        if let (true, Some(x)) = (a.is_valid(i), table.get(codes[i] as usize).copied().flatten()) {
                            out[i] = x;
                            valid[i / 8] |= 1 << (i % 8);
                        }
                    }
                    VV { data: Data::I64(Rc::new(out)), valid: Some(Rc::new(valid)) }
                }
                Data::Codes { codes, dict } => {
                    let table: Vec<Option<f64>> =
                        dict.iter().map(|s| text_float(s)).collect();
                    let mut valid = vec![0u8; (rows + 7) / 8];
                    let mut outf = vec![0f64; rows];
                    for i in 0..rows {
                        if !a.is_valid(i) {
                            continue;
                        }
                        if let Some(x) = table[codes[i] as usize] {
                            outf[i] = x;
                            valid[i / 8] |= 1 << (i % 8);
                        }
                    }
                    VV { data: Data::F64(Rc::new(outf)), valid: Some(Rc::new(valid)) }
                }
                Data::F64(v) if want_int => {
                    // half to even, as DuckDB's cast of a double
                    let out: Vec<i64> = v.iter().map(|&x| x.round_ties_even() as i64).collect();
                    let valid = if v.iter().all(|&x| fits_i64(x)) {
                        a.valid.clone()
                    } else {
                        let mut bits = to_bitmap(rows, &a.valid);
                        for (i, _) in v.iter().take(rows).enumerate().filter(|(_, x)| !fits_i64(**x)) {
                            bits[i / 8] &= !(1 << (i % 8));
                        }
                        Some(Rc::new(bits))
                    };
                    VV { data: Data::I64(Rc::new(out)), valid }
                }
                Data::I64(v) if !want_int => {
                    let out: Vec<f64> = v.iter().map(|&x| x as f64).collect();
                    VV { data: Data::F64(Rc::new(out)), valid: a.valid.clone() }
                }
                Data::I64(_) if want_int => a,
                Data::F64(_) if !want_int => a,
                _ => {
                    let mut s = Vec::with_capacity(1);
                    lanes_to_vv(rows, ty, &mut |i| {
                        s.clear();
                        s.push(lane_val(&a, i));
                        scalar_fn(name, &s)
                    })
                }
            }
        }
        _ if TEMPORAL_FNS.contains(&name) => {
            let aty = args[temporal_arg_index(name)].ty();
            let items: Vec<VV> = args.iter().map(|a| eval_vec(a, ctx)).collect();
            let mut s = Vec::with_capacity(items.len());
            lanes_to_vv(rows, ty, &mut |i| {
                s.clear();
                for v in &items {
                    s.push(lane_val(v, i));
                }
                temporal_fn(name, aty, &s)
            })
        }
        // remaining scalars through lanes (cold path)
        _ => {
            let items: Vec<VV> = args.iter().map(|a| eval_vec(a, ctx)).collect();
            // Dictionary fast path: one dict arg + constant other args, only
            // when the dictionary is no larger than the current batch (avoids
            // scanning a large dict for tiny tail groups or gathered pages).
            let dict_arg = items.iter().position(|v| matches!(v.data, Data::Codes { .. }));
            if let Some(d) = dict_arg.filter(|&d| {
                // `eval_dict_scalar` maps NULL rows in `items[d]` to NULL;
                // `nullif(x, y)` is not strict in its second argument.
                // concat(), greatest() and least() skip NULLs
                !(name == "nullif" && d != 0)
                    && !matches!(name, "concat" | "greatest" | "least")
                    && matches!(&items[d].data, Data::Codes { dict, .. } if dict.len() <= rows)
                    && items.iter().enumerate().all(|(i, v)| i == d || matches!(v.data, Data::Const(_)))
            }) {
                return eval_dict_scalar(name, &items, d, ty, rows);
            }
            let mut s = Vec::with_capacity(items.len());
            lanes_to_vv(rows, ty, &mut |i| {
                s.clear();
                for v in &items {
                    s.push(lane_val(v, i));
                }
                scalar_fn(name, &s)
            })
        }
    }
}

#[inline]
pub(super) fn fits_i64(x: f64) -> bool {
    (-9223372036854775808.0..9223372036854775808.0).contains(&x)
}

/// Text as a whole number: `'2.5'` is 3, `'1e3'` 1000.
pub(super) fn text_int(s: &str) -> Option<i64> {
    let n = s.parse::<i64>().ok().or_else(|| s.parse::<f64>().ok().map(f64::round).filter(|x| fits_i64(*x)).map(|x| x as i64));
    // (`9007199254740993.0`, read as a double, has been rounded)
    if n.is_none_or(|n| n.unsigned_abs() >= 1 << 53 && s.parse::<i64>().is_err()) && (n.is_some() || crate::sql::binder::odd_number(s)) {
        odd_text(s);
    }
    n
}

/// Text as a double.
pub(super) fn text_float(s: &str) -> Option<f64> {
    let n = s.trim().parse::<f64>().ok();
    if n.is_none() && crate::sql::binder::odd_number(s) {
        odd_text(s);
    }
    n
}

/// Text as a date or timestamp, in ms.
pub(super) fn text_when(s: &str) -> Option<i64> {
    let ms = crate::sql::binder::parse_when(s);
    if ms.is_none() && crate::sql::binder::odd_when(s) {
        odd_text(s);
    }
    ms
}

/// DuckDB reads it and this does not: no answer, rather than NULL.
#[cold]
fn odd_text(s: &str) {
    crate::udf::raise(format!("text not read here: '{s}'"));
}

#[inline(never)]
#[cfg_attr(feature = "small", optimize(size))]
fn eval_dict_scalar(name: &str, items: &[VV], d: usize, ty: Ty, rows: usize) -> VV {
    let Data::Codes { codes, dict } = &items[d].data else { unreachable!() };
    let dlen = dict.len();
    let mut scratch: Vec<Val> = items
        .iter()
        .map(|v| match &v.data {
            Data::Const(c) => c.clone(),
            _ => Val::Null,
        })
        .collect();
    let mut table: Vec<Val> = Vec::with_capacity(dlen);
    for entry in dict.iter() {
        scratch[d] = Val::Text(entry.clone());
        table.push(scalar_fn(name, &scratch));
    }
    if ty == Ty::Text {
        // Deduplicate results into a unique dictionary so downstream
        // =/IN/LIKE/GROUP BY stay on dictionary fast paths.
        let mut perm: Vec<u32> = (0..dlen as u32)
            .filter(|&c| matches!(table[c as usize], Val::Text(_)))
            .collect();
        crate::format::sort::sort_u32_by(&mut perm, &mut |a, b| {
            let (Val::Text(sa), Val::Text(sb)) = (&table[a as usize], &table[b as usize]) else {
                unreachable!()
            };
            sa.cmp(sb)
        });
        let mut unique: Vec<VStr> = Vec::with_capacity(perm.len());
        let mut remap = vec![u32::MAX; dlen];
        for &c in &perm {
            let Val::Text(s) = &table[c as usize] else { unreachable!() };
            let id = match unique.last() {
                Some(prev) if prev == s => (unique.len() - 1) as u32,
                _ => {
                    unique.push(s.clone());
                    (unique.len() - 1) as u32
                }
            };
            remap[c as usize] = id;
        }
        if unique.len() == dlen {
            let direct_dict: Vec<VStr> = table
                .into_iter()
                .map(|v| match v {
                    Val::Text(s) => s,
                    _ => unreachable!(),
                })
                .collect();
            return VV {
                data: Data::Codes { codes: codes.clone(), dict: Rc::new(direct_dict) },
                valid: items[d].valid.clone(),
            };
        }
        let mut out_codes = vec![0u16; rows];
        let mut valid = vec![0u8; rows.div_ceil(8)];
        let mut any_null = false;
        let dv = items[d].valid.as_deref().map(|v| v.as_slice());
        for i in 0..rows {
            let c = codes[i] as usize;
            let ok = dv.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0) && c < dlen;
            if ok && remap[c] != u32::MAX {
                out_codes[i] = remap[c] as u16;
                valid[i / 8] |= 1 << (i % 8);
            } else {
                any_null = true;
            }
        }
        return VV {
            data: Data::Codes { codes: Rc::new(out_codes), dict: Rc::new(unique) },
            valid: any_null.then(|| Rc::new(valid)),
        };
    }
    let dv = items[d].valid.as_deref().map(|v| v.as_slice());
    lanes_to_vv(rows, ty, &mut |i| {
        let c = codes[i] as usize;
        if dv.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0) && c < dlen {
            table[c].clone()
        } else {
            Val::Null
        }
    })
}

/// A user-defined function over whole lanes (crate::udf). Arguments are
/// evaluated as vectors and handed to the host as they are: numbers as f64,
/// text as offsets + bytes, literals broadcast. When one argument is a
/// dictionary column and every other is a literal, the call runs over the
/// dictionary and the result is gathered through the codes — a 4M-row
/// column costs one pass over its distinct values.
fn udf_call_vec(id: u32, strict: bool, args: &[Bound], ty: Ty, ctx: &GroupCtx) -> VV {
    use crate::udf::{Arg, Kind, Lane, Out, Output};
    let rows = ctx.rows;
    let items: Vec<VV> = args.iter().map(|a| eval_vec(a, ctx)).collect();
    // strict + a NULL literal: every row is NULL, the host is never called (a
    // literal carries no validity bitmap, so the null_any mask below misses it)
    if strict && items.iter().any(|v| matches!(v.data, Data::Const(Val::Null))) {
        return lanes_to_vv(rows, ty, &mut |_| Val::Null);
    }
    // the dictionary path
    let dict_arg = items.iter().position(|v| matches!(v.data, Data::Codes { .. }));
    let over_dict = dict_arg.is_some_and(|d| {
        items.iter().enumerate().all(|(i, v)| i == d || matches!(v.data, Data::Const(_)))
    });
    let len = if over_dict {
        match &items[dict_arg.unwrap()].data {
            Data::Codes { dict, .. } => dict.len(),
            _ => unreachable!(),
        }
    } else {
        rows
    };
    // owned buffers the lanes borrow from
    let mut nums: Vec<Vec<f64>> = Vec::new();
    let mut texts: Vec<(Vec<u32>, Vec<u8>)> = Vec::new();
    let mut valids: Vec<Vec<u8>> = Vec::new();
    let mut plan: Vec<(Kind, usize, Option<usize>, bool)> = Vec::new(); // (kind, buffer index, validity index, broadcast)
    let mut null_any: Option<Vec<u8>> = None; // strict: rows with any NULL input (row space)
    for (ai, v) in items.iter().enumerate() {
        let aty = args[ai].ty();
        let kind = Kind::of(aty);
        let mut broadcast = false;
        let valid_idx = match &v.data {
            Data::Const(Val::Null) => None,
            Data::Const(_) => None,
            _ if over_dict && Some(ai) != dict_arg => None,
            // the dictionary itself: an entry is present when a row that is
            // not NULL uses it (a NULL row's slot holds an entry — often "" —
            // that is no value, and the rows' bitmap is in row space)
            Data::Codes { codes, dict } if over_dict => {
                let mut used = vec![0u8; dict.len().div_ceil(8)];
                for (i, &c) in codes.iter().enumerate() {
                    if v.is_valid(i) && (c as usize) < dict.len() {
                        used[c as usize / 8] |= 1 << (c % 8);
                    }
                }
                valids.push(used);
                Some(valids.len() - 1)
            }
            _ => v.valid.as_ref().map(|b| {
                valids.push(b.to_vec());
                valids.len() - 1
            }),
        };
        if strict && !over_dict {
            if let Some(b) = &v.valid {
                let m = null_any.get_or_insert_with(|| vec![0u8; (rows + 7) / 8]);
                for (x, y) in m.iter_mut().zip(b.iter()) {
                    *x |= !y;
                }
            }
        }
        let buf = match &v.data {
            Data::I64(x) => {
                nums.push(x.iter().map(|&i| i as f64).collect());
                (Kind::of(aty), nums.len() - 1)
            }
            Data::F64(x) => {
                nums.push(x.to_vec());
                (Kind::Float, nums.len() - 1)
            }
            Data::Bool(x) => {
                nums.push(x.iter().map(|&b| b as f64).collect());
                (Kind::Bool, nums.len() - 1)
            }
            Data::Text(strs) => {
                texts.push(pack_text(strs.iter().map(|s| s.as_str())));
                (Kind::Text, texts.len() - 1)
            }
            Data::Codes { codes, dict } => {
                if over_dict {
                    texts.push(pack_text(dict.iter().map(|s| s.as_str())));
                } else {
                    texts.push(pack_text(codes.iter().map(|&c| dict.get(c as usize).map_or("", |s| s.as_str()))));
                }
                (Kind::Text, texts.len() - 1)
            }
            Data::Const(c) => {
                broadcast = true;
                match c {
                    Val::Text(s) => {
                        texts.push(pack_text(std::iter::once(s.as_str())));
                        (Kind::Text, texts.len() - 1)
                    }
                    Val::Null => {
                        // a NULL literal: one invalid value of the declared kind
                        valids.push(vec![0u8]);
                        let vi = valids.len() - 1;
                        if kind == Kind::Text {
                            texts.push((vec![0, 0], Vec::new()));
                            plan.push((Kind::Text, texts.len() - 1, Some(vi), true));
                        } else {
                            nums.push(vec![0.0]);
                            plan.push((kind, nums.len() - 1, Some(vi), true));
                        }
                        continue;
                    }
                    other => {
                        nums.push(vec![other.as_f64().unwrap_or(0.0)]);
                        (kind, nums.len() - 1)
                    }
                }
            }
        };
        plan.push((buf.0, buf.1, valid_idx, broadcast));
    }
    let lanes: Vec<Arg> = plan
        .iter()
        .map(|&(kind, bi, vi, broadcast)| Arg {
            kind,
            lane: match kind {
                Kind::Text => Lane::Text { offsets: &texts[bi].0, bytes: &texts[bi].1 },
                Kind::Bool => {
                    // bools travel as f64 too (one numeric view in JS)
                    Lane::Num(&nums[bi])
                }
                _ => Lane::Num(&nums[bi]),
            },
            valid: vi.map(|i| valids[i].as_slice()),
            broadcast,
        })
        .collect();
    let mut out = Output::new(Kind::of(ty), len);
    if let Err(e) = crate::udf::call(id, &lanes, len, &mut out) {
        // the binder accepted the call; a failing body is a runtime error the
        // driver cannot surface mid-scan yet — an all-NULL lane with the
        // message logged is the honest fallback (design.sv d49: revisit)
        crate::udf::note_error(e);
        out.valid.iter_mut().for_each(|b| *b = 0);
    }
    // back into a vector: dictionary results gather through the codes
    let gather: Option<&Rc<Vec<u16>>> = if over_dict {
        match &items[dict_arg.unwrap()].data {
            Data::Codes { codes, .. } => Some(codes),
            _ => None,
        }
    } else {
        None
    };
    let n = rows;
    let mut valid = vec![0u8; (n + 7) / 8];
    let bit_of = |bits: &[u8], i: usize| bits[i / 8] >> (i % 8) & 1 == 1;
    let src = |i: usize| -> Option<usize> {
        match gather {
            Some(codes) => {
                if items[dict_arg.unwrap()].is_valid(i) { Some(codes[i] as usize) } else { None }
            }
            None => Some(i),
        }
    };
    for i in 0..n {
        let ok = src(i).is_some_and(|s| bit_of(&out.valid, s))
            && null_any.as_ref().map_or(true, |m| !bit_of(m, i));
        if ok {
            valid[i / 8] |= 1 << (i % 8);
        }
    }
    let data = match out.out {
        Out::Num(v) => match ty {
            Ty::Float => Data::F64(Rc::new((0..n).map(|i| src(i).map_or(0.0, |s| v[s])).collect())),
            _ => Data::I64(Rc::new((0..n).map(|i| src(i).map_or(0, |s| v[s] as i64)).collect())),
        },
        Out::Bool(v) => Data::Bool(Rc::new((0..n).map(|i| src(i).map_or(0, |s| v[s])).collect())),
        Out::Text { offsets, bytes } => {
            let strs: Vec<VStr> = (0..len)
                .map(|s| {
                    let (a, b) = (offsets[s] as usize, offsets[s + 1] as usize);
                    Rc::new(String::from_utf8_lossy(&bytes[a.min(bytes.len())..b.min(bytes.len())]).into_owned())
                })
                .collect();
            let empty = Rc::new(String::new());
            Data::Text(Rc::new((0..n).map(|i| src(i).map_or_else(|| empty.clone(), |s| strs[s].clone())).collect()))
        }
    };
    VV { data, valid: Some(Rc::new(valid)) }
}

fn pack_text<'a>(it: impl Iterator<Item = &'a str>) -> (Vec<u32>, Vec<u8>) {
    let mut offsets = vec![0u32];
    let mut bytes = Vec::new();
    for s in it {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(bytes.len() as u32);
    }
    (offsets, bytes)
}

pub(super) fn lane_val(v: &VV, i: usize) -> Val {
    if !v.is_valid(i) {
        return Val::Null;
    }
    match &v.data {
        Data::I64(x) => Val::Int(x[i]),
        Data::F64(x) => Val::Float(x[i]),
        Data::Bool(x) => Val::Bool(x[i] != 0),
        Data::Codes { codes, dict } => {
            dict.get(codes[i] as usize).map(|s| Val::Text(s.clone())).unwrap_or(Val::Null)
        }
        Data::Text(x) => Val::Text(x[i].clone()),
        Data::Const(c) => c.clone(),
    }
}

/// Build a typed vector from a per-lane Val producer (cold-op path).
/// `dyn`: every `impl FnMut` caller was its own copy of the four typed loops.
pub(super) fn lanes_to_vv(rows: usize, ty: Ty, f: &mut dyn FnMut(usize) -> Val) -> VV {
    let mut valid = vec![0u8; (rows + 7) / 8];
    match ty {
        Ty::Int | Ty::Date | Ty::Timestamp => {
            let mut out = vec![0i64; rows];
            for i in 0..rows {
                match f(i) {
                    Val::Int(x) => {
                        out[i] = x;
                        valid[i / 8] |= 1 << (i % 8);
                    }
                    Val::Float(x) => {
                        out[i] = x as i64;
                        valid[i / 8] |= 1 << (i % 8);
                    }
                    _ => {}
                }
            }
            VV { data: Data::I64(Rc::new(out)), valid: Some(Rc::new(valid)) }
        }
        Ty::Float => {
            let mut out = vec![0f64; rows];
            for i in 0..rows {
                if let Some(x) = f(i).as_f64() {
                    out[i] = x;
                    valid[i / 8] |= 1 << (i % 8);
                }
            }
            VV { data: Data::F64(Rc::new(out)), valid: Some(Rc::new(valid)) }
        }
        Ty::Bool => {
            let mut out = vec![0u8; rows];
            for i in 0..rows {
                if let Val::Bool(b) = f(i) {
                    out[i] = b as u8;
                    valid[i / 8] |= 1 << (i % 8);
                }
            }
            VV { data: Data::Bool(Rc::new(out)), valid: Some(Rc::new(valid)) }
        }
        _ => {
            let empty = Rc::new(String::new());
            let mut out: Vec<VStr> = vec![empty; rows];
            for i in 0..rows {
                if let Val::Text(s) = f(i) {
                    out[i] = s;
                    valid[i / 8] |= 1 << (i % 8);
                }
            }
            VV { data: Data::Text(Rc::new(out)), valid: Some(Rc::new(valid)) }
        }
    }
}

/// `x IN <set>` over a lane: one lookup per row. With `exists`, EXISTS
/// semantics: a NULL `x` or a miss is FALSE, never NULL. Otherwise SQL's IN:
/// a NULL `x` is NULL, and so is a miss when the set holds a NULL.
fn in_set_vec(arg: &Bound, set: &crate::sql::keyset::KeySet, exists: bool, ctx: &GroupCtx) -> VV {
    let rows = ctx.rows;
    let mut out = vec![0u8; rows];
    // nothing is in an empty set, not even NULL
    if set.is_empty() && !set.has_null() {
        return VV::all_valid(Data::Bool(Rc::new(out)));
    }
    let valid_of = |i: usize, v: &Option<Rc<Vec<u8>>>| v.as_ref().map_or(true, |b| b[i / 8] >> (i % 8) & 1 != 0);
    // a plain text column: straight off the blob, no strings built
    let raw = match arg {
        Bound::Column { index, .. } => match ctx.cols.get(index) {
            Some((GroupCol::Text { offsets, bytes, .. }, validity)) => Some((offsets.clone(), bytes.clone(), validity.clone())),
            _ => None,
        },
        _ => None,
    };
    let needle_valid: Option<Rc<Vec<u8>>> = match raw {
        Some((offsets, bytes, validity)) => {
            for (i, o) in out.iter_mut().enumerate() {
                if valid_of(i, &validity) {
                    *o = set.contains_bytes(&bytes[offsets[i] as usize..offsets[i + 1] as usize]) as u8;
                }
            }
            validity
        }
        None => {
            let x = eval_vec(arg, ctx);
            match &x.data {
                Data::Codes { codes, dict } => {
                    // a membership table per dictionary entry; out-of-range codes are NULL
                    let hit: Vec<u8> = dict.iter().map(|s| set.contains_bytes(s.as_bytes()) as u8).collect();
                    for (o, &c) in out.iter_mut().zip(codes.iter()) {
                        *o = hit.get(c as usize).copied().unwrap_or(0);
                    }
                }
                Data::I64(v) => {
                    for (o, &x) in out.iter_mut().zip(v.iter()) {
                        *o = set.contains_i64(x) as u8;
                    }
                }
                Data::F64(v) => {
                    for (o, &x) in out.iter_mut().zip(v.iter()) {
                        *o = set.contains_f64(x) as u8;
                    }
                }
                Data::Bool(v) => {
                    for (o, &x) in out.iter_mut().zip(v.iter()) {
                        *o = set.contains_i64(x as i64) as u8;
                    }
                }
                Data::Text(v) => {
                    for (o, s) in out.iter_mut().zip(v.iter()) {
                        *o = set.contains_bytes(s.as_bytes()) as u8;
                    }
                }
                Data::Const(c) => {
                    let hit = match c {
                        Val::Null => false,
                        Val::Bool(b) => set.contains_i64(*b as i64),
                        Val::Int(i) => set.contains_i64(*i),
                        Val::Float(f) => set.contains_f64(*f),
                        Val::Text(s) => set.contains_bytes(s.as_bytes()),
                    };
                    out.fill(hit as u8);
                    if c.is_null() {
                        return if exists { VV::all_valid(Data::Bool(Rc::new(out))) } else { VV::const_val(Val::Null) };
                    }
                }
            }
            // a code past the dictionary is NULL too
            match &x.data {
                Data::Codes { codes, dict } if codes.iter().any(|&c| c as usize >= dict.len()) => {
                    let mut v = vec![0u8; rows.div_ceil(8)];
                    for (i, &c) in codes.iter().enumerate() {
                        if (c as usize) < dict.len() && x.is_valid(i) {
                            v[i / 8] |= 1 << (i % 8);
                        }
                    }
                    Some(Rc::new(v))
                }
                _ => x.valid.clone(),
            }
        }
    };
    if exists {
        // NULL needle rows already read 0 or must: clear them
        if let Some(v) = &needle_valid {
            for (i, o) in out.iter_mut().enumerate() {
                *o &= v[i / 8] >> (i % 8) & 1;
            }
        }
        return VV::all_valid(Data::Bool(Rc::new(out)));
    }
    if !set.has_null() {
        // a hit is TRUE, a miss FALSE; only a NULL needle is NULL
        return VV { data: Data::Bool(Rc::new(out)), valid: needle_valid };
    }
    // a miss against a set holding NULL is NULL
    let mut valid = vec![0u8; rows.div_ceil(8)];
    for (i, &o) in out.iter().enumerate() {
        if o != 0 && valid_of(i, &needle_valid) {
            valid[i / 8] |= 1 << (i % 8);
        }
    }
    VV { data: Data::Bool(Rc::new(out)), valid: Some(Rc::new(valid)) }
}
