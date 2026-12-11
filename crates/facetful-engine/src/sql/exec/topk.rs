//! Bounded top-k: ORDER BY + a small LIMIT. Keep ~2·cap candidates with a
//! cheap first-key reject for most rows; scan only the ORDER BY columns;
//! after the scan, load the winners' select lanes and project just them
//! (true late materialization).

use super::*;

/// The candidates as parallel arrays — keys and (group, row) refs — so the
/// sort is the shared permutation sort over `&[Vec<Val>]`.
struct Cands {
    keys: Vec<Vec<Val>>,
    refs: Vec<(u32, u32)>,
}

impl Cands {
    fn len(&self) -> usize {
        self.keys.len()
    }
    /// Stable sort by key.
    fn sort(&mut self, order_by: &[(Bound, SortDir)]) {
        let mut perm: Vec<u32> = (0..self.keys.len() as u32).collect();
        sort_perm_keys(&mut perm, &self.keys, order_by);
        let mut keys: Vec<Option<Vec<Val>>> = self.keys.drain(..).map(Some).collect();
        let refs = std::mem::take(&mut self.refs);
        for &i in &perm {
            self.keys.push(keys[i as usize].take().unwrap());
            self.refs.push(refs[i as usize]);
        }
    }
    fn truncate(&mut self, n: usize) {
        self.keys.truncate(n);
        self.refs.truncate(n);
    }
}

pub(super) struct TopK {
    cap: usize,
    cands: Cands,
    /// full key of the current cutoff
    bound_key: Option<Vec<Val>>,
    /// cached (dict_weak, rank, perm) when primary ORDER BY is a dictionary
    dict_rank: Option<(std::rc::Weak<Vec<VStr>>, Vec<u32>, Vec<u32>)>,
}

#[inline]
fn bytes_reject(valid: bool, row_bytes: &[u8], bk: Option<&[u8]>, desc: bool) -> bool {
    let ord = match (valid, bk) {
        (false, None) => core::cmp::Ordering::Equal,
        (false, Some(_)) => core::cmp::Ordering::Less,
        (true, None) => core::cmp::Ordering::Greater,
        (true, Some(b)) => row_bytes.cmp(b),
    };
    let ord = if desc { ord.reverse() } else { ord };
    ord == core::cmp::Ordering::Greater
}

/// Passing rank range `(lo, hi, null_pass)` for dictionary primary ORDER BY
/// against `bk0`: a valid code `c` passes iff `rank[c] >= lo && rank[c] <= hi`.
/// O(log D) per flush via binary search on `perm`.
#[cfg_attr(feature = "small", optimize(size))]
fn dict_cutoff(dict: &[VStr], rank: &[u32], perm: &[u32], bk0: &Val, desc: bool) -> (u32, u32, bool) {
    match bk0 {
        Val::Null => {
            if desc { (0, u32::MAX, true) } else { (1, 0, true) }
        }
        Val::Text(s) => {
            let target = s.as_str();
            if desc {
                let lo = perm.partition_point(|&c| dict[c as usize].as_str() < target);
                if lo == perm.len() { (1, 0, false) } else { (rank[perm[lo] as usize], u32::MAX, false) }
            } else {
                let hi = perm.partition_point(|&c| dict[c as usize].as_str() <= target);
                if hi == 0 { (1, 0, true) } else { (0, rank[perm[hi - 1] as usize], true) }
            }
        }
        _ => (0, u32::MAX, true),
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_text_batch(
    pos: &mut usize,
    rows: usize,
    keep_all: bool,
    keep_bits: &[u8],
    bk_opt: Option<Option<&[u8]>>,
    desc0: bool,
    batch_cap: usize,
    pending: &mut Vec<u32>,
    at: impl Fn(usize) -> u32,
    blob: &[u8],
    valid: Option<&[u8]>,
) {
    while *pos < rows {
        let i = *pos;
        *pos += 1;
        if !keep_all && keep_bits[i] == 0 {
            continue;
        }
        if let Some(bk) = bk_opt {
            let ok = valid.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
            let rb = if ok { &blob[at(i) as usize..at(i + 1) as usize] } else { &[] };
            if bytes_reject(ok, rb, bk, desc0) {
                continue;
            }
        }
        pending.push(i as u32);
        if pending.len() >= batch_cap {
            break;
        }
    }
}

impl TopK {
    pub(super) fn new(cap: usize) -> TopK {
        TopK {
            cap,
            cands: Cands { keys: Vec::new(), refs: Vec::new() },
            bound_key: None,
            dict_rank: None,
        }
    }

    /// Materialize all ORDER BY keys for `pending` rows from group `g`, merge
    /// into `self.cands`, and tighten `self.bound_key` on the first time `cap`
    /// rows exist or once `2*cap + 16` candidates accumulate.
    #[cfg_attr(feature = "small", optimize(size))]
    #[allow(clippy::too_many_arguments)]
    fn flush<S: ReadAt>(
        &mut self,
        table: &mut Table<S>,
        sh: &Shared,
        g: usize,
        ctx: &GroupCtx,
        ord0: Option<&VV>,
        loaded_text0: Option<&(Vec<u32>, Vec<u8>, Option<Vec<u8>>)>,
        ord_rest: &mut [Option<VV>],
        pending: &mut Vec<u32>,
    ) -> Result<(), FormatError> {
        if pending.is_empty() {
            return Ok(());
        }
        let q = sh.q;
        let nk = q.order_by.len();
        let np = pending.len();
        let mut cols_vals: Vec<Vec<Val>> = Vec::with_capacity(nk);
        for k in 0..nk {
            if let Some(col) = sh.direct_text_ord[k] {
                let mut vals = vec![Val::Null; np];
                let fill = |vals: &mut [Val], at: &dyn Fn(usize) -> u32, blob: &[u8], valid: Option<&[u8]>| {
                    for (pi, &r) in pending.iter().enumerate() {
                        let i = r as usize;
                        if valid.is_some_and(|v| v[i / 8] >> (i % 8) & 1 == 0) {
                            continue;
                        }
                        let s = core::str::from_utf8(&blob[at(i) as usize..at(i + 1) as usize])
                            .expect("image text is utf8");
                        vals[pi] = Val::text(s);
                    }
                };
                if k == 0 {
                    if let Some((offs, blob, valid)) = loaded_text0 {
                        let at = |i: usize| offs[i];
                        fill(&mut vals, &at, blob, valid.as_deref());
                        cols_vals.push(vals);
                        continue;
                    }
                }
                let max_row = pending.iter().map(|&r| r as usize + 1).max().unwrap();
                with_texts(table, g, col, max_row, &mut |at, blob, valid| fill(&mut vals, at, blob, valid))?;
                cols_vals.push(vals);
            } else {
                let ty = sh.ord_tys[k];
                let vv: &VV = if k == 0 {
                    ord0.expect("non-text primary order lane")
                } else {
                    ord_rest[k - 1].get_or_insert_with(|| eval_vec(&q.order_by[k].0, ctx))
                };
                cols_vals.push(pending.iter().map(|&r| vv.val_at(r as usize, ty)).collect());
            }
        }
        for (pi, &r) in pending.iter().enumerate() {
            let mut key = Vec::with_capacity(nk);
            for k in 0..nk {
                key.push(core::mem::replace(&mut cols_vals[k][pi], Val::Null));
            }
            self.cands.keys.push(key);
            self.cands.refs.push((g as u32, r));
        }
        pending.clear();
        // Sort the first time `cap` rows exist so a bound is active immediately,
        // then wait for `2*cap + 16` candidates to avoid re-sorting on small flushes.
        if (self.bound_key.is_none() && self.cands.len() >= self.cap)
            || self.cands.len() >= self.cap * 2 + 16
        {
            self.cands.sort(&q.order_by);
            self.cands.truncate(self.cap);
            self.bound_key = self.cands.keys.last().cloned();
        }
        Ok(())
    }

    pub(super) fn scan_group<S: ReadAt>(
        &mut self,
        table: &mut Table<S>,
        sh: &Shared,
        g: usize,
        ctx: &GroupCtx,
        keep: Option<&[u8]>,
    ) -> Result<(), FormatError> {
        if self.cap == 0 {
            return Ok(());
        }
        let q = sh.q;
        let desc0 = q.order_by[0].1 == SortDir::Desc;
        let ty0 = sh.ord_tys[0];
        let batch_cap = self.cap * 2 + 16;
        let (keep_all, keep_bits) = (keep.is_none(), keep.unwrap_or(&[]));
        let kept = |i: usize| keep_all || keep_bits[i] != 0;
        let mut ord_rest: Vec<Option<VV>> = (1..q.order_by.len()).map(|_| None).collect();
        let mut pending: Vec<u32> = Vec::with_capacity(batch_cap.min(ctx.rows));

        // Direct plain-text primary key: compare raw byte slices straight off
        // the resident segments — zero blob copy, zero String allocation for
        // rejected rows. Under tiny cache budgets where segments aren't
        // resident, load the group's text once instead of once per batch.
        if let Some(col0) = sh.direct_text_ord[0] {
            let mut loaded: Option<(Vec<u32>, Vec<u8>, Option<Vec<u8>>)> = None;
            let mut pos = 0usize;
            while pos < ctx.rows {
                let bk_opt: Option<Option<&[u8]>> = self.bound_key.as_ref().map(|bk| match &bk[0] {
                    Val::Null => None,
                    Val::Text(s) => Some(s.as_bytes()),
                    _ => None,
                });
                if let Some((offs, blob, valid)) = &loaded {
                    scan_text_batch(
                        &mut pos, ctx.rows, keep_all, keep_bits, bk_opt, desc0, batch_cap,
                        &mut pending, |k| offs[k], blob, valid.as_deref(),
                    );
                } else {
                    let got = table.with_text_segments(g, col0, |offs, blob, valid| {
                        let at = |k: usize| u32::from_le_bytes(offs[k * 4..k * 4 + 4].try_into().unwrap());
                        scan_text_batch(
                            &mut pos, ctx.rows, keep_all, keep_bits, bk_opt, desc0, batch_cap,
                            &mut pending, at, blob, valid,
                        );
                    })?;
                    if got.is_none() {
                        let (offs, blob) = table.texts_raw(g, col0, ctx.rows)?;
                        let valid = table.validity(g, col0)?;
                        loaded = Some((offs, blob, valid));
                        continue;
                    }
                }
                if pending.len() >= batch_cap || pos >= ctx.rows {
                    self.flush(table, sh, g, ctx, None, loaded.as_ref(), &mut ord_rest, &mut pending)?;
                }
            }
            return Ok(());
        }

        let ord0 = eval_vec(&q.order_by[0].0, ctx);
        let valid = ord0.valid.as_deref().map(|v| v.as_slice());
        let is_num = matches!(
            (&ord0.data, ty0),
            (Data::F64(_), Ty::Float) | (Data::I64(_), Ty::Int | Ty::Date | Ty::Timestamp)
        );
        let dict_rc = match &ord0.data {
            Data::Codes { dict, .. } => Some(dict),
            _ => None,
        };
        if let Some(dict) = dict_rc {
            let same = self
                .dict_rank
                .as_ref()
                .is_some_and(|(w, _, _)| w.strong_count() > 0 && core::ptr::eq(w.as_ptr(), Rc::as_ptr(dict)));
            if !same {
                let (rank, perm) = dict_rank_perm(dict);
                self.dict_rank = Some((Rc::downgrade(dict), rank, perm));
            }
        }
        let mut bk_enc = is_num
            .then(|| self.bound_key.as_ref().map(|bk| encode_order_val(&bk[0], ty0, desc0)))
            .flatten();
        let mut d_cut = dict_rc.and_then(|d| {
            let (_, rank, perm) = self.dict_rank.as_ref()?;
            self.bound_key.as_ref().map(|bk| dict_cutoff(d, rank, perm, &bk[0], desc0))
        });
        for i in 0..ctx.rows {
            if !kept(i) {
                continue;
            }
            if let Some(bke) = bk_enc {
                let ok = valid.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
                let (v, k) = if !ok {
                    (0u8, 0u64)
                } else {
                    match &ord0.data {
                        Data::F64(xs) => (1, encode_f64_bits(xs[i])),
                        Data::I64(xs) => (1, encode_i64_bits(xs[i])),
                        _ => unreachable!(),
                    }
                };
                let enc = if desc0 { (1 - v, !k) } else { (v, k) };
                if enc > bke {
                    continue;
                }
            } else if let Some((lo, hi, null_pass)) = d_cut {
                let Data::Codes { codes, dict } = &ord0.data else { unreachable!() };
                let (_, rank, _) = self.dict_rank.as_ref().unwrap();
                let ok = valid.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
                let c = codes[i] as usize;
                let keep_row = if ok && c < dict.len() {
                    let r = rank[c];
                    r >= lo && r <= hi
                } else {
                    null_pass
                };
                if !keep_row {
                    continue;
                }
            } else if let Some(bk) = &self.bound_key {
                let k0 = ord0.val_at(i, ty0);
                let ord = k0.cmp_sql(&bk[0]);
                let ord = if desc0 { ord.reverse() } else { ord };
                if ord == core::cmp::Ordering::Greater {
                    continue;
                }
            }
            pending.push(i as u32);
            if pending.len() >= batch_cap {
                self.flush(table, sh, g, ctx, Some(&ord0), None, &mut ord_rest, &mut pending)?;
                if is_num {
                    bk_enc = self.bound_key.as_ref().map(|bk| encode_order_val(&bk[0], ty0, desc0));
                } else if let Some(d) = dict_rc {
                    let (_, rank, perm) = self.dict_rank.as_ref().unwrap();
                    d_cut = self.bound_key.as_ref().map(|bk| dict_cutoff(d, rank, perm, &bk[0], desc0));
                }
            }
        }
        self.flush(table, sh, g, ctx, Some(&ord0), None, &mut ord_rest, &mut pending)
    }

    pub(super) fn finish<S: ReadAt>(
        mut self,
        table: &mut Table<S>,
        sh: &Shared,
    ) -> Result<QueryResult, FormatError> {
        let q = sh.q;
        self.cands.sort(&q.order_by);
        let offset = q.offset.unwrap_or(0) as usize;
        let limit = q.limit.unwrap_or(0) as usize;
        // winners as (group, row) refs; keys are no longer needed
        let winners: Vec<(u32, u32)> = self.cands.refs.into_iter().skip(offset).take(limit).collect();

        // Plain-text columns selected directly are gathered per winner row
        // straight off the borrowed segments — loading the lane would copy
        // the whole blob up to the deepest winner for a handful of rows.
        let is_direct_text = |b: &Bound| -> Option<usize> {
            let Bound::Column { index, .. } = b else { return None };
            let def = &table.catalog().schema.columns[*index];
            (def.ty == ColumnType::Utf8 && !def.is_dict()).then_some(*index)
        };
        let mut direct_text: Vec<Option<usize>> =
            q.select.iter().map(|s| is_direct_text(&s.expr)).collect();
        // gathered[sel_idx][winner_idx]
        let mut gathered: ColMap<Vec<Val>> = ColMap::default();
        for (si, ci) in direct_text.clone().into_iter().enumerate() {
            let Some(ci) = ci else { continue };
            let mut vals = vec![Val::Null; winners.len()];
            let mut ok = true;
            // each winner's group once, ascending (a BTreeSet here was the
            // last thing in the build to pull in std's sort)
            let mut groups: Vec<u32> = winners.iter().map(|w| w.0).collect();
            crate::format::sort::sort_u32(&mut groups);
            groups.dedup();
            for g in groups {
                let got = table.with_text_segments(g as usize, ci, |offs, blob, valid| {
                    for (wi, &(wg, wrow)) in winners.iter().enumerate() {
                        if wg != g {
                            continue;
                        }
                        let i = wrow as usize;
                        if valid.is_some_and(|v| v[i / 8] >> (i % 8) & 1 == 0) {
                            continue; // stays Null
                        }
                        let at = |n: usize| {
                            u32::from_le_bytes(offs[n * 4..n * 4 + 4].try_into().unwrap()) as usize
                        };
                        let s = core::str::from_utf8(&blob[at(i)..at(i + 1)])
                            .expect("image text is utf8");
                        vals[wi] = Val::Text(Rc::new(s.to_string()));
                    }
                })?;
                if got.is_none() {
                    ok = false; // segments not resident: fall back to the lane path
                    break;
                }
            }
            if ok {
                gathered.insert(si, vals);
            } else {
                direct_text[si] = None;
            }
        }
        // lanes still needed: any select expr that isn't a gathered direct text
        let mut lane_cols = Vec::new();
        for (si, s) in q.select.iter().enumerate() {
            if direct_text[si].is_none() || !gathered.contains_key(&si) {
                collect_columns(&s.expr, &mut lane_cols);
            }
        }
        crate::sort_small(&mut lane_cols);
        lane_cols.dedup();

        // per group: lanes as deep as its deepest winner, then gathered at the
        // winners' rows so expressions evaluate over those rows only (a page
        // of 50 spread over 40 groups is 50 evaluations, not 40 groups' worth)
        let mut sel_cache: HashMap<u32, (HashMap<u32, u32>, Vec<Option<VV>>)> = HashMap::default();
        let mut rows: Vec<Vec<Val>> = Vec::with_capacity(winners.len());
        for (wi, &(cg, crow)) in winners.iter().enumerate() {
            if !sel_cache.contains_key(&cg) {
                let g = cg as usize;
                let rows_g: Vec<u32> = winners.iter().filter(|w| w.0 == cg).map(|w| w.1).collect();
                let cap = rows_g.iter().map(|&r| r as usize + 1).max().unwrap();
                let mut cols: Cols = ColMap::default();
                sh.load(table, g, &mut cols, &lane_cols, cap)?;
                let ctx = gather_ctx(&cols, &rows_g, &sh.search);
                let sel_vvs: Vec<Option<VV>> = q
                    .select
                    .iter()
                    .enumerate()
                    .map(|(si, s)| (!gathered.contains_key(&si)).then(|| eval_vec(&s.expr, &ctx)))
                    .collect();
                let pos: HashMap<u32, u32> = rows_g.iter().enumerate().map(|(i, &r)| (r, i as u32)).collect();
                sel_cache.insert(cg, (pos, sel_vvs));
            }
            let (pos, sel) = &sel_cache[&cg];
            let at = pos[&crow] as usize;
            rows.push(
                sel.iter()
                    .zip(&sh.sel_tys)
                    .enumerate()
                    .map(|(si, (v, t))| match v {
                        Some(v) => v.val_at(at, *t),
                        None => gathered[&si][wi].clone(),
                    })
                    .collect(),
            );
        }
        let n = rows.len();
        Ok(sh.result(table, rows, None, n))
    }
}
