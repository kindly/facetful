//! Min/max pruning, WHERE conjuncts as mask-cache units, bit packing.

use super::*;

// ---------------- pruning ----------------

pub(super) type Range = (usize, Option<f64>, Option<f64>);

pub(super) fn collect_ranges(f: &Bound) -> Vec<Range> {
    let mut out = Vec::new();
    walk_and(f, &mut out);
    out
}

pub(super) fn walk_and(b: &Bound, out: &mut Vec<Range>) {
    match b {
        Bound::Binary { op: BinOp::And, lhs, rhs, .. } => {
            walk_and(lhs, out);
            walk_and(rhs, out);
        }
        Bound::Binary { op, lhs, rhs, .. } => {
            let (col, lit, flipped) = match (&**lhs, &**rhs) {
                (Bound::Column { index, .. }, Bound::Number(n, _)) => (*index, *n, false),
                (Bound::Number(n, _), Bound::Column { index, .. }) => (*index, *n, true),
                _ => return,
            };
            let op = if flipped {
                match op {
                    BinOp::Lt => BinOp::Gt,
                    BinOp::Le => BinOp::Ge,
                    BinOp::Gt => BinOp::Lt,
                    BinOp::Ge => BinOp::Le,
                    o => *o,
                }
            } else {
                *op
            };
            match op {
                BinOp::Eq => out.push((col, Some(lit), Some(lit))),
                BinOp::Lt | BinOp::Le => out.push((col, None, Some(lit))),
                BinOp::Gt | BinOp::Ge => out.push((col, Some(lit), None)),
                _ => {}
            }
        }
        // a value set's numeric range (an empty set keeps no row at all)
        Bound::Call { func, args, .. } if matches!(func.name, "in_set" | "exists_set") => {
            if let (Bound::Column { index, .. }, Bound::Set(set)) = (&args[0], &args[1]) {
                match set.range() {
                    Some((lo, hi)) => out.push((*index, Some(lo), Some(hi))),
                    None if set.is_empty() => out.push((*index, Some(f64::INFINITY), Some(f64::NEG_INFINITY))),
                    None => {}
                }
            }
        }
        Bound::Call { func, args, .. } if func.name == "between" => {
            if let (Bound::Column { index, .. }, Bound::Number(lo, _), Bound::Number(hi, _)) =
                (&args[0], &args[1], &args[2])
            {
                out.push((*index, Some(*lo), Some(*hi)));
            }
        }
        _ => {}
    }
}

pub(super) fn group_prunable<S: ReadAt>(table: &Table<S>, g: usize, constraints: &[Range]) -> bool {
    use crate::format::Stats;
    for (col, lo, hi) in constraints {
        let stats = &table.catalog().groups[g].cols[*col].stats;
        // a NaN is above every number and not in the statistics: a group may
        // hold one, which only an upper bound keeps out
        let (smin, smax) = match stats {
            Stats::Int { min, max } => (*min as f64, *max as f64),
            Stats::Float { min, max } => (*min, if hi.is_some_and(|h| !h.is_nan()) { *max } else { f64::NAN }),
            Stats::None => continue,
        };
        if lo.map_or(false, |l| smax < l) || hi.map_or(false, |h| smin > h) {
            return true;
        }
    }
    false
}

// ---------------- filter conjuncts (mask cache units) ----------------

/// One top-level AND operand of the WHERE clause, with what the mask cache
/// needs to key, load and (for contains-LIKE) narrow it.
pub(super) struct Conjunct {
    pub(super) expr: Bound,
    /// Canonical key: the bound tree's Debug form — names are resolved to
    /// column indices, literals are typed, function identity is by def. Two
    /// spellings of the same predicate bind to the same tree.
    pub(super) key: String,
    pub(super) cols: Vec<usize>,
    pub(super) like: Option<LikeKey>,
    /// search(): evaluated word by word through the mask cache (search.rs)
    #[cfg(feature = "search")]
    pub(super) search: Option<super::search::Spec>,
}

/// `in_set` / `exists_set` over a stored integer column: the mask can test
/// the raw segment against the set without widening the lane. Only TRUE
/// sets a mask bit, so the two forms are the same test here.
pub(super) fn int_in_set<S: ReadAt>(table: &Table<S>, b: &Bound) -> Option<(usize, Rc<crate::sql::keyset::KeySet>)> {
    let Bound::Call { func, args, .. } = b else { return None };
    if !matches!(func.name, "in_set" | "exists_set") {
        return None;
    }
    match (&args[0], &args[1]) {
        (Bound::Column { index, ty: Ty::Int | Ty::Date | Ty::Timestamp }, Bound::Set(set))
            if !table.catalog().schema.columns[*index].is_dict() =>
        {
            Some((*index, set.clone()))
        }
        _ => None,
    }
}

/// `col <cmp> integral-literal` (either side) or `col between lo and hi` over
/// a stored integer column, as an inclusive range test plus an invert flag (Ne).
/// The filter fast path compares straight off the raw narrow segment with this.
pub(super) fn int_cmp_lit(b: &Bound) -> Option<(usize, i64, i64, bool)> {
    if let Bound::Call { func, args, .. } = b {
        if func.name == "between" {
            if let (Bound::Column { index, ty }, Bound::Number(lo, _), Bound::Number(hi, _)) =
                (&args[0], &args[1], &args[2])
            {
                if matches!(ty, Ty::Int | Ty::Date | Ty::Timestamp)
                    && lo.fract() == 0.0
                    && hi.fract() == 0.0
                    && lo.abs() <= 9e15
                    && hi.abs() <= 9e15
                {
                    return Some((*index, *lo as i64, *hi as i64, false));
                }
            }
        }
        return None;
    }
    let Bound::Binary { op, lhs, rhs, .. } = b else { return None };
    let (col, lit, op) = match (&**lhs, &**rhs) {
        (Bound::Column { index, ty }, Bound::Number(n, _))
            if matches!(ty, Ty::Int | Ty::Date | Ty::Timestamp) && n.fract() == 0.0 =>
        {
            (*index, *n, *op)
        }
        (Bound::Number(n, _), Bound::Column { index, ty })
            if matches!(ty, Ty::Int | Ty::Date | Ty::Timestamp) && n.fract() == 0.0 =>
        {
            // mirror: lit < x  ==  x > lit
            let m = match op {
                BinOp::Lt => BinOp::Gt,
                BinOp::Le => BinOp::Ge,
                BinOp::Gt => BinOp::Lt,
                BinOp::Ge => BinOp::Le,
                other => *other,
            };
            (*index, *n, m)
        }
        _ => return None,
    };
    if lit.abs() > 9e15 {
        return None; // not exactly representable — leave to the general path
    }
    let lit = lit as i64;
    Some(match op {
        BinOp::Eq => (col, lit, lit, false),
        BinOp::Ne => (col, lit, lit, true),
        BinOp::Lt => (col, i64::MIN, lit.checked_sub(1)?, false),
        BinOp::Le => (col, i64::MIN, lit, false),
        BinOp::Gt => (col, lit.checked_add(1)?, i64::MAX, false),
        BinOp::Ge => (col, lit, i64::MAX, false),
        _ => return None,
    })
}

pub(super) fn split_conjuncts(b: &Bound, out: &mut Vec<Bound>) {
    match b {
        Bound::Binary { op: BinOp::And, lhs, rhs, .. } => {
            split_conjuncts(lhs, out);
            split_conjuncts(rhs, out);
        }
        _ => out.push(b.clone()),
    }
}

pub(super) fn conjuncts_of<S: ReadAt>(table: &Table<S>, filter: Option<&Bound>) -> Vec<Conjunct> {
    let mut parts = Vec::new();
    if let Some(f) = filter {
        split_conjuncts(f, &mut parts);
    }
    parts
        .into_iter()
        .map(|expr| {
            let mut cols = Vec::new();
            collect_columns(&expr, &mut cols);
            crate::sort_small(&mut cols);
            cols.dedup();
            // contains-ILIKE over a plain text column: narrowable through a
            // cached superset (dict columns are already ~free per row)
            let like = match &expr {
                Bound::Call { func, args, .. } if func.name == "ilike" => match (&args[0], &args[1]) {
                    (Bound::Column { index, .. }, Bound::Str(p))
                        if !table.catalog().schema.columns[*index].is_dict() =>
                    {
                        // ASCII needles only: the narrowing rescan is the byte kernel
                        match classify_like(p).ascii() {
                            LikeShape::Contains(n) => Some(LikeKey { col: *index, needle: n }),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                _ => None,
            };
            // ILIKE is case-insensitive, so `%Coal%` and `%coal%` are one
            // mask: key those on the folded needle rather than the literal
            let key = match &like {
                Some(lk) => format!("like:{}:{}", lk.col, lk.needle),
                None => {
                    let mut k = String::from("e:");
                    expr.write_key(&mut k);
                    k
                }
            };
            #[cfg(feature = "search")]
            {
                // keyed on the folded words: `Mental Health` and `health mental`
                // are one mask. With the word index, typos are corrected, so
                // its answer is keyed apart from the scan's
                let search = super::search::spec_of(&expr);
                let key = match &search {
                    Some(s) => {
                        let ix = table.search_index().is_some_and(|i| i.cols == s.cols);
                        let mut k = format!("search:{}:", s.scope);
                        for it in &s.items {
                            it.write_key(&mut k);
                        }
                        if ix {
                            k.push_str("#ix");
                        }
                        k
                    }
                    None => key,
                };
                Conjunct { key, expr, cols, like, search }
            }
            #[cfg(not(feature = "search"))]
            Conjunct { key, expr, cols, like }
        })
        .collect()
}

pub(super) fn pack_bits(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; bytes.len().div_ceil(8)];
    let mut chunks = bytes.chunks_exact(8);
    for (o, ch) in out.iter_mut().zip(&mut chunks) {
        // branchless byte-at-a-time pack — the bit-indexed loop was a
        // read-modify-write with a data-dependent branch per row
        *o = (ch[0] != 0) as u8
            | ((ch[1] != 0) as u8) << 1
            | ((ch[2] != 0) as u8) << 2
            | ((ch[3] != 0) as u8) << 3
            | ((ch[4] != 0) as u8) << 4
            | ((ch[5] != 0) as u8) << 5
            | ((ch[6] != 0) as u8) << 6
            | ((ch[7] != 0) as u8) << 7;
    }
    for (i, &b) in chunks.remainder().iter().enumerate() {
        if b != 0 {
            let n = bytes.len() / 8 * 8 + i;
            out[n / 8] |= 1 << (n % 8);
        }
    }
    out
}

fn and_bitmap(dst: &mut [u8], bits: &[u8]) {
    for (chunk, &b) in dst.chunks_mut(8).zip(bits.iter()) {
        for (j, k) in chunk.iter_mut().enumerate() {
            *k &= (b >> j) & 1;
        }
    }
}
/// Words past the end of `bits` are cleared.
pub(super) fn and_words(words: &mut [u64], bits: &[u8]) {
    let mut chunks = bits.chunks_exact(8);
    let mut n = 0;
    for (w, c) in words.iter_mut().zip(&mut chunks) {
        *w &= u64::from_le_bytes(c.try_into().unwrap());
        n += 1;
    }
    let rest = chunks.remainder();
    if let Some(w) = words.get_mut(n).filter(|_| !rest.is_empty()) {
        let mut b = [0u8; 8];
        b[..rest.len()].copy_from_slice(rest);
        *w &= u64::from_le_bytes(b);
        n += 1;
    }
    let len = words.len();
    words[n.min(len)..].iter_mut().for_each(|w| *w = 0);
}

/// The WHERE mask for row group `g`, per conjunct: from the mask cache when
/// present, else evaluated and cached. One byte per row (1 = kept); `None`
/// when there is no WHERE; an EMPTY vector when every conjunct was cached
/// and no row survives — callers treat that as "skip the group" (`all(== 0)`
/// holds). Columns a conjunct had to load stay in `cols` for the strategy
/// to reuse.
pub(super) fn where_mask<S: ReadAt>(
    table: &mut Table<S>,
    g: usize,
    rows: usize,
    conjuncts: &[Conjunct],
    dicts: &Dicts,
    cols: &mut Cols,
    search: &SearchCtx,
) -> Result<Option<Vec<u8>>, FormatError> {
    if conjuncts.is_empty() {
        return Ok(None);
    }
    let mut cached: Vec<Rc<Vec<u8>>> = Vec::new();
    let mut pending: Vec<&Conjunct> = Vec::new();
    for c in conjuncts {
        match table.masks().get(&c.key, g) {
            Some(bits) => cached.push(bits),
            None => pending.push(c),
        }
    }
    if pending.is_empty() {
        // every conjunct cached: check if empty without unpacking per row
        if cached.len() == 1 {
            let bits = &cached[0];
            let full_bytes = rows / 8;
            let rem = rows % 8;
            let any = bits[..full_bytes].iter().any(|&b| b != 0)
                || (rem != 0 && (bits[full_bytes] & ((1u8 << rem) - 1)) != 0);
            if !any {
                return Ok(Some(Vec::new()));
            }
        } else {
            // AND the packed masks word by word first, so a group that keeps
            // nothing is skipped without a per-row mask
            let nw = rows.div_ceil(64);
            let mut words = vec![u64::MAX; nw];
            for bits in &cached {
                and_words(&mut words, bits);
            }
            if rows % 64 != 0 {
                words[nw - 1] &= (1u64 << (rows % 64)) - 1;
            }
            if words.iter().all(|&w| w == 0) {
                return Ok(Some(Vec::new())); // nothing kept (see the contract above)
            }
        }
    }
    let mut keep = vec![1u8; rows];
    for bits in &cached {
        and_bitmap(&mut keep, bits);
    }
    if !pending.is_empty() {
        evaluate_pending(table, g, rows, pending, dicts, cols, search, MaskTarget::Bytes(&mut keep))?;
    }
    Ok(Some(keep))
}

fn dict_equality(expr: &Bound) -> Option<(usize, &str)> {
    let Bound::Binary { op: BinOp::Eq, lhs, rhs, .. } = expr else { return None };
    let (Bound::Column { index, .. }, Bound::Str(lit)) = (&**lhs, &**rhs) else { return None };
    Some((*index, lit))
}

// These predicates have a complete implementation over decoded lanes,
// independent of a particular row group's encoding or cache state.
#[cfg(feature = "facet-base")]
enum FacetTest<'a> {
    In(usize, &'a [Bound]),
    Range(usize, i64, i64, bool),
}

#[cfg(feature = "facet-base")]
fn facet_test<'a>(expr: &'a Bound, schema: &crate::format::Schema) -> Option<FacetTest<'a>> {
    if let Bound::Call { func, args, .. } = expr {
        if let ("in", [Bound::Column { index, .. }, choices @ ..]) = (func.name, args.as_slice()) {
            if schema.columns[*index].is_dict() && choices.iter().all(|b| matches!(b, Bound::Str(_))) {
                return Some(FacetTest::In(*index, choices));
            }
        }
    }
    let (col, lo, hi, invert) = int_cmp_lit(expr)?;
    Some(FacetTest::Range(col, lo, hi, invert))
}

#[cfg(feature = "facet-base")]
pub(super) fn facet_filter(expr: &Bound, schema: &crate::format::Schema) -> bool {
    match expr {
        Bound::Binary { op: BinOp::And, lhs, rhs, .. } => facet_filter(lhs, schema) && facet_filter(rhs, schema),
        #[cfg(feature = "search")]
        _ if super::search::literal_search(expr).is_some() => true,
        _ => dict_equality(expr).is_some_and(|(col, _)| schema.columns[col].is_dict())
            || facet_test(expr, schema).is_some(),
    }
}

#[cfg(feature = "facet-base")]
fn extra_facet_bits<S: ReadAt>(
    c: &Conjunct, table: &mut Table<S>, g: usize, rows: usize, sh: &Shared, cols: &mut Cols,
) -> Result<Option<Vec<u8>>, FormatError> {
    // A literal search can use the scan or index mask without the general
    // evaluator. Share its cache key and packed representation with SQL.
    #[cfg(feature = "search")]
    if let Some(spec) = &c.search {
        let mask = super::search::group_mask(table, g, rows, spec, &sh.dicts)?;
        return Ok(Some(pack_bits(&mask)));
    }
    let Some(test) = facet_test(&c.expr, &table.catalog().schema) else { return Ok(None) };
    let col = match test { FacetTest::In(c, _) | FacetTest::Range(c, ..) => c };
    sh.load(table, g, cols, &[col], rows)?;
    let (lane, valid) = &cols[&col];
    let mut bits = vec![0u8; rows.div_ceil(8)];
    match (test, lane) {
        (FacetTest::In(_, choices), GroupCol::Dict { codes, dict }) => {
            let hits: Vec<_> = dict.iter().map(|s| {
                choices.iter().any(|b| matches!(b, Bound::Str(lit) if s.as_str() == lit)) as u8
            }).collect();
            for (i, &code) in codes.iter().enumerate() {
                bits[i / 8] |= hits.get(code as usize).copied().unwrap_or(0) << (i % 8);
            }
        }
        (FacetTest::Range(_, lo, hi, inv), GroupCol::I64(vals)) => {
            for (i, &v) in vals.iter().enumerate() {
                bits[i / 8] |= (((lo <= v && v <= hi) != inv) as u8) << (i % 8);
            }
        }
        _ => unreachable!("validated facet column"),
    }
    if let Some(valid) = valid {
        for (b, v) in bits.iter_mut().zip(valid.iter()) {
            *b &= v;
        }
    }
    Ok(Some(bits))
}

/// Pack dictionary equality directly into the cache representation. A
/// missing literal matches nothing, and NULLs never pass the comparison.
fn dict_eq_bits(codes: &[u16], code: Option<usize>, valid: Option<&[u8]>) -> Vec<u8> {
    let mut bits = vec![0u8; codes.len().div_ceil(8)];
    let Some(code) = code else { return bits };
    let code = code as u16;
    let mut chunks = codes.chunks_exact(8);
    for (byte, c) in bits.iter_mut().zip(&mut chunks) {
        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        {
            use core::arch::wasm32::*;
            let v = u16x8(c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]);
            *byte = u16x8_bitmask(u16x8_eq(v, u16x8_splat(code)));
        }
        #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
        for (j, &x) in c.iter().enumerate() {
            *byte |= ((x == code) as u8) << j;
        }
    }
    for (j, &x) in chunks.remainder().iter().enumerate() {
        bits[codes.len() / 8] |= ((x == code) as u8) << j;
    }
    if let Some(valid) = valid {
        for (b, v) in bits.iter_mut().zip(valid) {
            *b &= v;
        }
    }
    bits
}

/// The grouped-count kernel walks set bits. Combine the very same packed
/// masks we cache, even on a miss or with a zero-byte cache budget.
pub(super) fn keep_words<S: ReadAt>(
    table: &mut Table<S>,
    g: usize,
    rows: usize,
    sh: &Shared,
    cols: &mut Cols,
) -> Result<Vec<u64>, FormatError> {
    let mut words = vec![u64::MAX; rows.div_ceil(64)];
    let mut pending = Vec::new();
    for c in &sh.conjuncts {
        match table.masks().get(&c.key, g) {
            Some(bits) => and_words(&mut words, &bits),
            None => {
                let bits = if let Some((col, lit)) = dict_equality(&c.expr).filter(|(col, _)| sh.dicts.contains_key(col)) {
                    sh.load(table, g, cols, &[col], rows)?;
                    let (GroupCol::Dict { codes, dict }, valid) = &cols[&col] else { unreachable!() };
                    let code = dict.iter().position(|s| s.as_str() == lit);
                    dict_eq_bits(codes, code, valid.as_deref().map(Vec::as_slice))
                } else {
                    #[cfg(feature = "facet-base")]
                    let extra = extra_facet_bits(c, table, g, rows, sh, cols)?;
                    #[cfg(not(feature = "facet-base"))]
                    let extra: Option<Vec<u8>> = None;
                    let Some(bits) = extra else {
                        pending.push(c);
                        continue;
                    };
                    bits
                };
                and_words(&mut words, &bits);
                let groups = table.group_count();
                table.masks().put(&c.key, g, groups, Rc::new(bits), None);
            }
        }
    }
    if !pending.is_empty() {
        evaluate_pending(table, g, rows, pending, &sh.dicts, cols, &sh.search, MaskTarget::Words(&mut words))?;
    }
    if rows % 64 != 0 {
        *words.last_mut().unwrap() &= (1u64 << (rows % 64)) - 1;
    }
    Ok(words)
}

enum MaskTarget<'a> {
    Bytes(&'a mut [u8]),
    Words(&'a mut [u64]),
}

impl MaskTarget<'_> {
    /// One byte per row, 1 where it is still kept.
    fn bytes(&self, rows: usize) -> Vec<u8> {
        match self {
            MaskTarget::Bytes(b) => b.to_vec(),
            MaskTarget::Words(w) => (0..rows).map(|i| (w[i / 64] >> (i % 64) & 1) as u8).collect(),
        }
    }
}

#[cfg_attr(feature = "facet-base", inline(never))]
fn evaluate_pending<S: ReadAt>(
    table: &mut Table<S>,
    g: usize,
    rows: usize,
    pending: Vec<&Conjunct>,
    dicts: &Dicts,
    cols: &mut Cols,
    search: &SearchCtx,
    mut keep: MaskTarget,
) -> Result<(), FormatError> {
    let n_groups = table.group_count();
    let store = |table: &mut Table<S>, c: &Conjunct, m: &[u8], reuse: bool, keep: &mut MaskTarget| {
        let bits = pack_bits(m);
        match keep {
            MaskTarget::Words(words) => and_words(words, &bits),
            MaskTarget::Bytes(bytes) => {
                for (k, &b) in bytes.iter_mut().zip(m) {
                    *k &= b;
                }
            }
        }
        if reuse {
            table.masks().put(&c.key, g, n_groups, Rc::new(bits), c.like.clone());
        }
    };
    // contains-LIKE extending a cached needle: verify only the rows the
    // superset admits, straight off the image — no blob scan, no column copy
    let mut full: Vec<&Conjunct> = Vec::new();
    for c in pending {
        #[cfg(feature = "search")]
        if let Some(spec) = &c.search {
            let m = super::search::group_mask(table, g, rows, spec, dicts)?;
            store(table, c, &m, true, &mut keep);
            continue;
        }
        let narrowed = c.like.as_ref().and_then(|lk| {
            let sup = table.masks().like_superset(lk.col, &lk.needle, g)?;
            table
                .with_text_segments(g, lk.col, |offs, blob, valid| {
                    let off = |i: usize| {
                        u32::from_le_bytes(offs[i * 4..i * 4 + 4].try_into().unwrap()) as usize
                    };
                    let mut m = vec![0u8; rows];
                    for (i, mi) in m.iter_mut().enumerate() {
                        if sup[i / 8] >> (i % 8) & 1 == 0
                            || valid.is_some_and(|v| v[i / 8] >> (i % 8) & 1 == 0)
                        {
                            continue;
                        }
                        let s = &blob[off(i)..off(i + 1)];
                        *mi = contains_folded(s, &lk.needle) as u8;
                    }
                    m
                })
                .ok()
                .flatten()
        });
        if let Some(m) = narrowed {
            store(table, c, &m, true, &mut keep);
            continue;
        }
        // integer comparison straight off the raw narrow segment — widening
        // the lane into Vec<i64> costs more than the compare
        let int_fast = int_cmp_lit(&c.expr).and_then(|(col, lo, hi, inv)| {
            table
                .with_fixed_segments(g, col, |vals, w, valid| {
                    let mut m = vec![0u8; rows];
                    // Bounds are clamped to the stored width so the compare
                    // runs at that width — verified in the wasm disassembly:
                    // i64 bounds forced an extend-to-i64x2 chain (2 lanes/op);
                    // clamped i16 bounds compare as i16x8 (8 lanes/op).
                    macro_rules! sweep {
                        ($t:ty, $w:expr, |$i:ident, $ch:ident| $x:expr) => {{
                            if lo > <$t>::MAX as i64 || hi < <$t>::MIN as i64 {
                                m.fill(inv as u8); // empty range
                            } else {
                                let lo = lo.max(<$t>::MIN as i64) as $t;
                                let hi = hi.min(<$t>::MAX as i64) as $t;
                                for ($i, $ch) in vals[..rows * $w].chunks_exact($w).enumerate() {
                                    let x: $t = $x;
                                    m[$i] = ((x >= lo && x <= hi) != inv) as u8;
                                }
                            }
                        }};
                    }
                    match w {
                        1 => sweep!(i8, 1, |i, ch| ch[0] as i8),
                        2 => sweep!(i16, 2, |i, ch| i16::from_le_bytes([ch[0], ch[1]])),
                        4 => sweep!(i32, 4, |i, ch| i32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]])),
                        _ => sweep!(i64, 8, |i, ch| i64::from_le_bytes([
                            ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7]
                        ])),
                    }
                    if let Some(vb) = valid {
                        for (i, mi) in m.iter_mut().enumerate() {
                            *mi &= vb[i / 8] >> (i % 8) & 1;
                        }
                    }
                    m
                })
                .ok()
                .flatten()
        });
        let int_fast = int_fast.or_else(|| {
            let (col, set) = int_in_set(table, &c.expr)?;
            table
                .with_fixed_segments(g, col, |vals, w, valid| {
                    let mut m = vec![0u8; rows];
                    macro_rules! sweep {
                        ($w:expr, |$ch:ident| $x:expr) => {
                            for (mi, $ch) in m.iter_mut().zip(vals[..rows * $w].chunks_exact($w)) {
                                *mi = set.contains_i64($x) as u8;
                            }
                        };
                    }
                    match w {
                        1 => sweep!(1, |ch| ch[0] as i8 as i64),
                        2 => sweep!(2, |ch| i16::from_le_bytes([ch[0], ch[1]]) as i64),
                        4 => sweep!(4, |ch| i32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]) as i64),
                        _ => sweep!(8, |ch| i64::from_le_bytes([ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7]])),
                    }
                    if let Some(vb) = valid {
                        for (i, mi) in m.iter_mut().enumerate() {
                            *mi &= vb[i / 8] >> (i % 8) & 1;
                        }
                    }
                    m
                })
                .ok()
                .flatten()
        });
        match int_fast {
            Some(m) => store(table, c, &m, true, &mut keep),
            None => full.push(c),
        }
    }
    if !full.is_empty() {
        let mut full_cols: Vec<usize> = full.iter().flat_map(|c| c.cols.iter().copied()).collect();
        crate::sort_small(&mut full_cols);
        full_cols.dedup();
        load_columns(table, g, dicts, cols, &full_cols, usize::MAX)?;
        // a condition that may fail (a cast, ln()) comes last, and fails only
        // on a row the others keep: `x > 0 and ln(x) > 1`
        let (sure, may_fail): (Vec<_>, Vec<_>) = full.into_iter().partition(|c| !can_fail(&c.expr));
        for (c, fails) in sure.into_iter().map(|c| (c, false)).chain(may_fail.into_iter().map(|c| (c, true))) {
            let mut raise = Raise::No;
            let mut whole = true;
            if fails {
                let kept: Vec<u8> = keep.bytes(rows);
                whole = kept.iter().all(|&k| k != 0);
                raise = Raise::Kept(Rc::new(kept));
            }
            let fctx = GroupCtx { cols: core::mem::take(cols), rows, search: search.in_group(g, None), raise };
            let v = eval_vec(&c.expr, &fctx);
            *cols = fctx.cols;
            let m: Vec<u8> = match v.data {
                Data::Bool(b) => {
                    let mut out = Rc::try_unwrap(b).unwrap_or_else(|r| (*r).clone());
                    // Every Data::Bool producer emits strictly 0 or 1 bytes, so
                    // `out` can be ANDed directly into `keep` and packed.
                    debug_assert!(out.iter().all(|&x| x <= 1), "Data::Bool lane contains non-0/1 byte");
                    if let Some(vb) = &v.valid {
                        and_bitmap(&mut out, vb);
                    }
                    out
                }
                _ => (0..rows).map(|i| (v.bool3_at(i) == Some(true)) as u8).collect(),
            };
            // (one that looked at some of the rows only is no mask to reuse)
            store(table, c, &m, whole, &mut keep);
        }
    }
    Ok(())
}

/// Whether evaluating this may raise an error: `$checked` is what does.
fn can_fail(b: &Bound) -> bool {
    match b {
        Bound::Call { func, args, .. } => func.name == "$checked" || args.iter().any(can_fail),
        Bound::Unary { expr, .. } => can_fail(expr),
        Bound::Binary { lhs, rhs, .. } => can_fail(lhs) || can_fail(rhs),
        _ => false,
    }
}
