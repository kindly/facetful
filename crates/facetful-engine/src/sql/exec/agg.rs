//! Aggregate accumulators and their batch update loops.

use super::*;

/// A sum of whole numbers past 64 bits. DuckDB carries on in 128, so this is
/// one to pass on to it.
pub(in crate::sql) const SUM_OVERFLOW: &str = "a sum of whole numbers went past 64 bits";

/// Is `x` the better minimum (maximum)? NaN is above every number.
#[inline(always)]
fn beats(x: f64, than: f64, is_min: bool) -> bool {
    if is_min { x < than || (than.is_nan() && !x.is_nan()) } else { x > than || (x.is_nan() && !than.is_nan()) }
}

/// A minimum or maximum of whole numbers, kept as a double: past 2^53 it may
/// be a rounded one, so there is no answer here.
fn exact_int(x: f64) -> i64 {
    if x.abs() >= 9_007_199_254_740_992.0 {
        crate::udf::raise("the smallest or largest of whole numbers past 2^53".into());
    }
    x as i64
}

#[inline(always)]
pub(super) fn add(to: &mut i64, x: i64, over: &mut bool) {
    let (r, o) = to.overflowing_add(x);
    *to = r;
    *over |= o;
}

pub(super) enum AggAcc {
    Count(Vec<i64>),
    /// One bitmap per SQL group; dictionary codes are file-global.
    DistinctCodes { bits: Vec<Vec<u64>>, words: usize },
    /// Boxed: inline it and `AggAcc` grows by half, which measurably slows the
    /// bitmap arms sharing this match.
    DistinctNum(Box<DistinctU64>),
    DistinctStr { sets: Vec<std::collections::HashSet<VStr, FxBuild>>, last: Vec<Option<VStr>> },
    /// Over a clustered column (`layout::CLUSTERED`): every value is one run
    /// in file order, and so in the kept rows of any group, which arrive in
    /// file order too. A value differing from its group's last one is new,
    /// so a count and the last value per group are the whole state.
    DistinctRuns { last: Vec<u64>, n: Vec<i64> },
    SumI { v: Vec<i64>, any: Vec<bool> },
    SumF { v: Vec<f64>, any: Vec<bool> },
    Avg { sum: Vec<f64>, n: Vec<i64> },
    MinMaxNum { v: Vec<f64>, seen: Vec<bool>, is_min: bool, int: bool },
    MinMaxStr { v: Vec<Option<VStr>>, is_min: bool },
    /// The first value of each group that is not NULL, in row order.
    First(Vec<Val>),
    /// keeps every value; finish() selects — memory is O(group rows)
    Median(Vec<Vec<f64>>),
    /// sample stddev via (n, Σx, Σx²)
    Stddev { n: Vec<i64>, sum: Vec<f64>, sumsq: Vec<f64> },
    GroupConcat { v: Vec<Option<String>>, sep: String },
}

/// Row source for one aggregation pass: explicit per-row group ids, or (for
/// ungrouped queries) the raw keep mask with the row count.
#[derive(Clone, Copy)]
pub(super) enum RowsSrc<'a> {
    Gids(&'a [u32]),
    Mask { keep: Option<&'a [u8]>, n: usize },
}

impl AggAcc {
    /// `dict_len`: cardinality when the argument is a direct dictionary column;
    /// `clustered`: the argument is a direct column flagged clustered.
    pub(super) fn new(call: &Bound, dict_len: Option<usize>, clustered: bool) -> AggAcc {
        let Bound::Call { func, args, .. } = call else { unreachable!() };
        let aty = args[0].ty();
        match func.name {
            "count" => AggAcc::Count(Vec::new()),
            "count_distinct" => {
                if clustered {
                    AggAcc::DistinctRuns { last: Vec::new(), n: Vec::new() }
                } else if let Some(len) = dict_len {
                    AggAcc::DistinctCodes { bits: Vec::new(), words: (len + 63) / 64 }
                } else if matches!(aty, Ty::Int | Ty::Float | Ty::Bool | Ty::Date | Ty::Timestamp) {
                    AggAcc::DistinctNum(Box::new(DistinctU64::new()))
                } else {
                    AggAcc::DistinctStr { sets: Vec::new(), last: Vec::new() }
                }
            }
            "sum" => {
                if matches!(aty, Ty::Int | Ty::Date | Ty::Timestamp) {
                    AggAcc::SumI { v: Vec::new(), any: Vec::new() }
                } else {
                    AggAcc::SumF { v: Vec::new(), any: Vec::new() }
                }
            }
            "avg" => AggAcc::Avg { sum: Vec::new(), n: Vec::new() },
            "any_value" => AggAcc::First(Vec::new()),
            "median" => AggAcc::Median(Vec::new()),
            "stddev" => AggAcc::Stddev { n: Vec::new(), sum: Vec::new(), sumsq: Vec::new() },
            "group_concat" | "string_agg" => {
                // binder guarantees the separator is a text literal
                let sep = match args.get(1) {
                    Some(Bound::Str(s)) => s.clone(),
                    _ => ",".to_string(),
                };
                AggAcc::GroupConcat { v: Vec::new(), sep }
            }
            "min" | "max" => {
                let is_min = func.name == "min";
                if aty == Ty::Text {
                    AggAcc::MinMaxStr { v: Vec::new(), is_min }
                } else {
                    AggAcc::MinMaxNum {
                        v: Vec::new(),
                        seen: Vec::new(),
                        is_min,
                        int: matches!(aty, Ty::Int | Ty::Date | Ty::Timestamp),
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    pub(super) fn grow(&mut self, n: usize) {
        // Dense bitmaps win for few groups, but a large dictionary crossed
        // with many tiny groups would waste memory. Cap them at 8 MiB per
        // aggregate, then retain only observed codes in the sparse fallback.
        if let AggAcc::DistinctCodes { bits, words } = self {
            if n > (1 << 20) / (*words).max(1) {
                let mut set = DistinctU64::new();
                set.grow(bits.len());
                for (g, bitmap) in bits.iter().enumerate() {
                    for (word_index, &word) in bitmap.iter().enumerate() {
                        let mut remaining = word;
                        while remaining != 0 {
                            let code = word_index * 64 + remaining.trailing_zeros() as usize;
                            set.insert_unfiltered(g as u32, code as u64);
                            remaining &= remaining - 1;
                        }
                    }
                }
                *self = AggAcc::DistinctNum(Box::new(set));
            }
        }
        match self {
            AggAcc::Count(v) => v.resize(n, 0),
            AggAcc::DistinctCodes { bits, words } => bits.resize_with(n, || vec![0; *words]),
            AggAcc::DistinctNum(v) => v.grow(n),
            AggAcc::DistinctRuns { last, n: c } => {
                last.resize(n, 0);
                c.resize(n, 0);
            }
            AggAcc::DistinctStr { sets, last } => {
                sets.resize_with(n, Default::default);
                last.resize(n, None);
            }
            AggAcc::SumI { v, any } => {
                v.resize(n, 0);
                any.resize(n, false);
            }
            AggAcc::SumF { v, any } => {
                v.resize(n, 0.0);
                any.resize(n, false);
            }
            AggAcc::Avg { sum, n: c } => {
                sum.resize(n, 0.0);
                c.resize(n, 0);
            }
            AggAcc::MinMaxNum { v, seen, .. } => {
                v.resize(n, 0.0);
                seen.resize(n, false);
            }
            AggAcc::MinMaxStr { v, .. } => v.resize(n, None),
            AggAcc::First(v) => v.resize(n, Val::Null),
            AggAcc::Median(v) => v.resize_with(n, Default::default),
            AggAcc::Stddev { n: c, sum, sumsq } => {
                c.resize(n, 0);
                sum.resize(n, 0.0);
                sumsq.resize(n, 0.0);
            }
            AggAcc::GroupConcat { v, .. } => v.resize(n, None),
        }
    }

    /// One pass over the group: specialized loops per (accumulator, arg shape).
    /// `src` is either per-row group ids or (for ungrouped queries) the raw
    /// keep mask — the latter never materializes a gids vector.
    /// (RowsSrc is defined just above `impl AggAcc`.)
    pub(super) fn update_batch(&mut self, src: RowsSrc<'_>, arg: &VV) {
        macro_rules! for_kept {
            (|$i:ident, $g:ident| $body:expr) => {
                match src {
                    RowsSrc::Gids(gids) => {
                        for $i in 0..gids.len() {
                            let $g = gids[$i];
                            if $g == u32::MAX {
                                continue;
                            }
                            let $g = $g as usize;
                            $body
                        }
                    }
                    RowsSrc::Mask { keep: None, n } => {
                        for $i in 0..n {
                            let $g = 0usize;
                            $body
                        }
                    }
                    RowsSrc::Mask { keep: Some(k), n } => {
                        for $i in 0..n {
                            if k[$i] == 0 {
                                continue;
                            }
                            let $g = 0usize;
                            $body
                        }
                    }
                }
            };
        }
        match (&mut *self, &arg.data) {
            (AggAcc::Count(c), Data::Const(v)) => {
                if !v.is_null() {
                    // ungrouped count(*): the mask popcount is the answer
                    if let RowsSrc::Mask { keep, n } = src {
                        c[0] += match keep {
                            None => n as i64,
                            Some(k) => k.iter().map(|&b| b as u64).sum::<u64>() as i64,
                        };
                        return;
                    }
                    for_kept!(|i, g| {
                        let _ = i;
                        c[g] += 1
                    });
                }
            }
            (AggAcc::Count(c), _) => match &arg.valid {
                None => for_kept!(|i, g| {
                    let _ = i;
                    c[g] += 1
                }),
                Some(vb) => for_kept!(|i, g| {
                    c[g] += (vb[i / 8] >> (i % 8) & 1) as i64;
                }),
            },
            (AggAcc::SumF { v, any }, Data::F64(x)) => match &arg.valid {
                None => for_kept!(|i, g| {
                    v[g] += x[i];
                    any[g] = true;
                }),
                Some(vb) => for_kept!(|i, g| {
                    if vb[i / 8] >> (i % 8) & 1 != 0 {
                        v[g] += x[i];
                        any[g] = true;
                    }
                }),
            },
            (AggAcc::SumF { v, any }, Data::I64(x)) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    v[g] += x[i] as f64;
                    any[g] = true;
                }
            }),
            (AggAcc::SumI { v, any }, Data::I64(x)) => {
                let mut over = false;
                match &arg.valid {
                None => for_kept!(|i, g| {
                    add(&mut v[g], x[i], &mut over);
                    any[g] = true;
                }),
                Some(vb) => for_kept!(|i, g| {
                    if vb[i / 8] >> (i % 8) & 1 != 0 {
                        add(&mut v[g], x[i], &mut over);
                        any[g] = true;
                    }
                }),
            }
                if over {
                    crate::udf::raise(SUM_OVERFLOW.into());
                }
            }
            (AggAcc::Avg { sum, n }, Data::F64(x)) => match &arg.valid {
                None => for_kept!(|i, g| {
                    sum[g] += x[i];
                    n[g] += 1;
                }),
                Some(vb) => for_kept!(|i, g| {
                    if vb[i / 8] >> (i % 8) & 1 != 0 {
                        sum[g] += x[i];
                        n[g] += 1;
                    }
                }),
            },
            (AggAcc::Avg { sum, n }, Data::I64(x)) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    sum[g] += x[i] as f64;
                    n[g] += 1;
                }
            }),
            (AggAcc::MinMaxNum { v, seen, is_min, .. }, Data::F64(_) | Data::I64(_)) => {
                let is_min = *is_min;
                for_kept!(|i, g| {
                    if arg.is_valid(i) {
                        let x = arg.f64_at(i);
                        if !seen[g] || beats(x, v[g], is_min) {
                            v[g] = x;
                            seen[g] = true;
                        }
                    }
                });
            }
            (AggAcc::DistinctCodes { bits, .. }, Data::Codes { codes, dict }) => match &arg.valid {
                None => for_kept!(|i, g| {
                    let code = codes[i] as usize;
                    // Invalid codes are NULL, including codes in bitmap padding.
                    if code < dict.len() {
                        bits[g][code / 64] |= 1u64 << (code % 64);
                    }
                }),
                Some(vb) => for_kept!(|i, g| {
                    if vb[i / 8] >> (i % 8) & 1 != 0 {
                        let code = codes[i] as usize;
                        if code < dict.len() {
                            bits[g][code / 64] |= 1u64 << (code % 64);
                        }
                    }
                }),
            },
            (AggAcc::DistinctNum(sets), Data::Codes { codes, dict }) => for_kept!(|i, g| {
                if arg.is_valid(i) && (codes[i] as usize) < dict.len() {
                    sets.insert(g, codes[i] as u64);
                }
            }),
            (AggAcc::DistinctNum(sets), Data::I64(x)) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    sets.insert(g, x[i] as u64);
                }
            }),
            (AggAcc::DistinctNum(sets), Data::F64(x)) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    sets.insert(g, canon(x[i]).to_bits());
                }
            }),
            // n == 0 doubles as "no value yet", so `last` needs no flag
            (AggAcc::DistinctRuns { last, n }, Data::I64(x)) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    let v = x[i] as u64;
                    // branchless: a new run starts too often to predict
                    n[g] += (n[g] == 0 || last[g] != v) as i64;
                    last[g] = v;
                }
            }),
            (AggAcc::DistinctRuns { last, n }, Data::Codes { codes, dict }) => for_kept!(|i, g| {
                if arg.is_valid(i) && (codes[i] as usize) < dict.len() {
                    let v = codes[i] as u64;
                    // branchless: a new run starts too often to predict
                    n[g] += (n[g] == 0 || last[g] != v) as i64;
                    last[g] = v;
                }
            }),
            (AggAcc::DistinctStr { sets, last }, _) => for_kept!(|i, g| {
                if let Some(t) = arg.text_at(i) {
                    // dictionary lanes hand back the same Rc on every row, so
                    // the repeat check is a pointer compare before it is a
                    // string compare
                    if let Some(prev) = &last[g] {
                        if Rc::ptr_eq(prev, &t) || **prev == *t {
                            continue;
                        }
                    }
                    last[g] = Some(t.clone());
                    sets[g].insert(t);
                }
            }),
            (AggAcc::First(v), _) => for_kept!(|i, g| {
                if v[g].is_null() {
                    v[g] = lane_val(arg, i);
                }
            }),
            (AggAcc::Median(vs), _) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    vs[g].push(arg.f64_at(i));
                }
            }),
            (AggAcc::Stddev { n, sum, sumsq }, _) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    let x = arg.f64_at(i);
                    n[g] += 1;
                    sum[g] += x;
                    sumsq[g] += x * x;
                }
            }),
            (AggAcc::GroupConcat { v, sep }, _) => for_kept!(|i, g| {
                if arg.is_valid(i) {
                    let piece = match lane_val(arg, i) {
                        Val::Text(s) => s.to_string(),
                        _ => continue, // the binder made it text
                    };
                    match &mut v[g] {
                        Some(acc) => {
                            acc.push_str(sep);
                            acc.push_str(&piece);
                        }
                        None => v[g] = Some(piece),
                    }
                }
            }),
            // generic fallbacks (consts, computed vectors, text min/max)
            (acc, _) => {
                for_kept!(|i, g| {
                    if !arg.is_valid(i) {
                        continue;
                    }
                    match acc {
                        AggAcc::SumI { v, any } => {
                            let mut over = false;
                            add(&mut v[g], arg.i64_at(i), &mut over);
                            if over {
                                crate::udf::raise(SUM_OVERFLOW.into());
                            }
                            any[g] = true;
                        }
                        AggAcc::SumF { v, any } => {
                            v[g] += arg.f64_at(i);
                            any[g] = true;
                        }
                        AggAcc::Avg { sum, n } => {
                            sum[g] += arg.f64_at(i);
                            n[g] += 1;
                        }
                        AggAcc::MinMaxNum { v, seen, is_min, .. } => {
                            let x = arg.f64_at(i);
                            if !seen[g] || beats(x, v[g], *is_min) {
                                v[g] = x;
                                seen[g] = true;
                            }
                        }
                        AggAcc::MinMaxStr { v, is_min } => {
                            if let Some(t) = arg.text_at(i) {
                                let better = match &v[g] {
                                    None => true,
                                    Some(cur) => {
                                        if *is_min { t < *cur } else { t > *cur }
                                    }
                                };
                                if better {
                                    v[g] = Some(t);
                                }
                            }
                        }
                        AggAcc::DistinctNum(sets) => {
                            let bits = match lane_val(arg, i) {
                                Val::Int(x) => x as u64,
                                Val::Float(x) => canon(x).to_bits(),
                                Val::Bool(b) => b as u64,
                                _ => continue,
                            };
                            sets.insert(g, bits);
                        }
                        AggAcc::DistinctRuns { last, n } => {
                            let v = match lane_val(arg, i) {
                                Val::Int(x) => x as u64,
                                Val::Bool(b) => b as u64,
                                _ => continue,
                            };
                            if n[g] == 0 || last[g] != v {
                                n[g] += 1;
                                last[g] = v;
                            }
                        }
                        AggAcc::Count(c) => c[g] += 1,
                        // these have shape-generic arms above the fallback
                        AggAcc::DistinctCodes { .. }
                        | AggAcc::DistinctStr { .. }
                        | AggAcc::First(_)
                        | AggAcc::Median(_)
                        | AggAcc::Stddev { .. }
                        | AggAcc::GroupConcat { .. } => unreachable!(),
                    }
                });
            }
        }
    }

    /// The finished values of all `n` groups as one typed lane — this
    /// aggregate's column in the group table. Consumes `self` to move
    /// accumulator buffers directly without cloning.
    pub(super) fn finish_lane(self, n: usize, ty: Ty) -> VV {
        fn bools(b: &[bool], n: usize) -> Option<Rc<Vec<u8>>> {
            let mut v = vec![0u8; n.div_ceil(8)];
            for (i, &ok) in b[..n].iter().enumerate() {
                if ok {
                    v[i / 8] |= 1 << (i % 8);
                }
            }
            Some(Rc::new(v))
        }
        let ints = |mut v: Vec<i64>| {
            v.truncate(n);
            VV { data: Data::I64(Rc::new(v)), valid: None }
        };
        match self {
            AggAcc::Count(c) => ints(c),
            AggAcc::DistinctCodes { bits, .. } => {
                ints(bits[..n].iter().map(|b| b.iter().map(|w| w.count_ones() as i64).sum()).collect())
            }
            AggAcc::DistinctNum(d) => ints(d.counts),
            AggAcc::DistinctRuns { n: c, .. } => ints(c),
            AggAcc::DistinctStr { sets, .. } => ints(sets[..n].iter().map(|s| s.len() as i64).collect()),
            AggAcc::SumI { mut v, any } => {
                v.truncate(n);
                VV { data: Data::I64(Rc::new(v)), valid: bools(&any, n) }
            }
            AggAcc::SumF { mut v, any } => {
                v.truncate(n);
                VV { data: Data::F64(Rc::new(v)), valid: bools(&any, n) }
            }
            AggAcc::Avg { mut sum, n: cnt } => {
                let mut valid = vec![0u8; n.div_ceil(8)];
                sum.truncate(n);
                for g in 0..n {
                    if cnt[g] == 0 {
                        sum[g] = 0.0;
                    } else {
                        sum[g] /= cnt[g] as f64;
                        valid[g / 8] |= 1 << (g % 8);
                    }
                }
                VV { data: Data::F64(Rc::new(sum)), valid: Some(Rc::new(valid)) }
            }
            AggAcc::MinMaxNum { mut v, seen, int, .. } => {
                let valid = bools(&seen, n);
                if int {
                    VV { data: Data::I64(Rc::new(v[..n].iter().zip(&seen).map(|(&x, &s)| if s { exact_int(x) } else { 0 }).collect())), valid }
                } else {
                    v.truncate(n);
                    VV { data: Data::F64(Rc::new(v)), valid }
                }
            }
            other @ (AggAcc::MinMaxStr { .. } | AggAcc::First(_) | AggAcc::Median(_) | AggAcc::Stddev { .. } | AggAcc::GroupConcat { .. }) => {
                lanes_to_vv(n, ty, &mut |g| other.finish(g))
            }
        }
    }

    pub(super) fn finish(&self, gid: usize) -> Val {
        match self {
            AggAcc::Count(v) => Val::Int(v[gid]),
            AggAcc::DistinctCodes { bits, .. } => {
                Val::Int(bits[gid].iter().map(|word| word.count_ones() as i64).sum())
            }
            AggAcc::DistinctNum(v) => Val::Int(v.counts[gid]),
            AggAcc::DistinctRuns { n, .. } => Val::Int(n[gid]),
            AggAcc::DistinctStr { sets, .. } => Val::Int(sets[gid].len() as i64),
            AggAcc::SumI { v, any } => {
                if any[gid] { Val::Int(v[gid]) } else { Val::Null }
            }
            AggAcc::SumF { v, any } => {
                if any[gid] { Val::Float(v[gid]) } else { Val::Null }
            }
            AggAcc::Avg { sum, n } => {
                if n[gid] == 0 { Val::Null } else { Val::Float(sum[gid] / n[gid] as f64) }
            }
            AggAcc::MinMaxNum { v, seen, int, .. } => {
                if !seen[gid] {
                    Val::Null
                } else if *int {
                    Val::Int(exact_int(v[gid]))
                } else {
                    Val::Float(v[gid])
                }
            }
            AggAcc::MinMaxStr { v, .. } => {
                v[gid].as_ref().map(|s| Val::Text(s.clone())).unwrap_or(Val::Null)
            }
            AggAcc::First(v) => v[gid].clone(),
            AggAcc::Median(vs) => {
                let src = &vs[gid];
                if src.is_empty() {
                    return Val::Null;
                }
                // through the shared (u8, u64, u32, u32) sort: order-preserving
                // bits, then read the values back
                let mut keyed: Vec<(u8, u64, u32)> = src
                    .iter()
                    .map(|x| {
                        let b = canon(*x).to_bits();
                        (0u8, if b >> 63 == 1 { !b } else { b | (1u64 << 63) }, 0)
                    })
                    .collect();
                sort_keyed2(&mut keyed);
                let v: Vec<f64> = keyed
                    .into_iter()
                    .map(|t| f64::from_bits(if t.1 >> 63 == 1 { t.1 & !(1u64 << 63) } else { !t.1 }))
                    .collect();
                let m = v.len() / 2;
                Val::Float(if v.len() % 2 == 1 { v[m] } else { (v[m - 1] + v[m]) / 2.0 })
            }
            AggAcc::Stddev { n, sum, sumsq } => {
                let c = n[gid];
                if c < 2 {
                    return Val::Null;
                }
                let mean = sum[gid] / c as f64;
                let var = (sumsq[gid] - sum[gid] * mean) / (c - 1) as f64;
                Val::Float(var.max(0.0).sqrt())
            }
            AggAcc::GroupConcat { v, .. } => {
                v[gid].as_ref().map(|s| Val::text(s.clone())).unwrap_or(Val::Null)
            }
        }
    }
}
