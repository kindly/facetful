//! Full-table ORDER BY with no usable top-k bound: defer everything — keep
//! the ORDER BY lanes and kept rows per group, sort packed keys + row refs,
//! project only afterwards.

use super::*;

pub(super) struct FullSort {
    /// per scanned group: its ORDER BY lanes and the rows the WHERE kept
    groups: Vec<(Vec<VV>, Vec<u32>)>,
    srcs: Vec<Option<SelSrc>>,
    /// with a window: every scanned group's lanes (Rc clones), so select
    /// expressions run over the rows in the window only, after the sort
    ctxs: Option<Vec<Cols>>,
    /// row group behind each slot
    gids: Vec<usize>,
}

impl FullSort {
    pub(super) fn new(n_select: usize, defer: bool) -> FullSort {
        FullSort {
            groups: Vec::new(),
            srcs: (0..n_select).map(|_| None).collect(),
            ctxs: defer.then(Vec::new),
            gids: Vec::new(),
        }
    }

    pub(super) fn scan_group(&mut self, sh: &Shared, g: usize, ctx: &GroupCtx, keep: Option<&[u8]>) {
        sel_srcs_for_group(sh.q, ctx, &mut self.srcs, self.ctxs.is_some(), &sh.direct_text);
        if let Some(c) = &mut self.ctxs {
            c.push(ctx.cols.clone());
        }
        self.gids.push(g);
        let ord_vvs: Vec<VV> = sh.q.order_by.iter().map(|(e, _)| eval_vec(e, ctx)).collect();
        // a plain invariant bool unswitches out of the row loops more reliably
        // than matching the Option per row (measured 0.1 ms on 183K rows)
        let (keep_all, keep_bits) = (keep.is_none(), keep.unwrap_or(&[]));
        let kept = |i: usize| keep_all || keep_bits[i] != 0;
        let kept_rows: Vec<u32> = (0..ctx.rows).filter(|&i| kept(i)).map(|i| i as u32).collect();
        self.groups.push((ord_vvs, kept_rows));
    }

    pub(super) fn finish<S: ReadAt>(self, table: &mut Table<S>, sh: &Shared) -> Result<QueryResult, FormatError> {
        let q = sh.q;
        let order_refs = sort_refs(&self.groups, &q.order_by, &sh.ord_tys, false);

        let (offset, limit) = sh.window();
        let final_refs: Vec<(u32, u32)> = order_refs.into_iter().skip(offset).take(limit).collect();
        let cols = project(table, q, &sh.sel_tys, &self.srcs, &final_refs, &self.gids, self.ctxs.as_deref())?;
        Ok(sh.result(table, Vec::new(), Some(cols), final_refs.len()))
    }
}

/// The kept rows of every scanned group as (group slot, row) refs, in ORDER
/// BY order. `groups[slot]` = that group's ORDER BY lanes and kept rows.
/// With `by_row`, equal keys keep slot-then-row order (a retained result's
/// sort is then the same whatever order its rows were in before); without,
/// numeric ties fall where the unstable sort leaves them, which is faster.
pub(super) fn sort_refs(
    groups: &[(Vec<VV>, Vec<u32>)],
    order_by: &[(Bound, SortDir)],
    ord_tys: &[Ty],
    by_row: bool,
) -> Vec<(u32, u32)> {
    // flatten refs: (group slot, row)
    let total: usize = groups.iter().map(|(_, k)| k.len()).sum();
    let mut refs: Vec<(u32, u32)> = Vec::with_capacity(total);
    for (gslot, (_, kept_rows)) in groups.iter().enumerate() {
        for &r in kept_rows {
            refs.push((gslot as u32, r));
        }
    }
    let nk = order_by.len();
    // Each key is packable if numeric, or a dictionary column sharing one dict
    // across all scanned groups (ranked once, sorted as integers).
    let mut ranks: Vec<Option<Vec<u32>>> = Vec::with_capacity(nk);
    let mut packable = true;
    for ki in 0..nk {
        if matches!(ord_tys[ki], Ty::Int | Ty::Float | Ty::Date | Ty::Timestamp) {
            ranks.push(None);
        } else if let Some(first) = groups.first() {
            if let Data::Codes { dict: d0, .. } = &first.0[ki].data {
                if groups.iter().all(|(vvs, _)| matches!(&vvs[ki].data, Data::Codes { dict, .. } if Rc::ptr_eq(dict, d0))) {
                    ranks.push(Some(dict_ranks(d0)));
                    continue;
                }
            }
            packable = false;
            break;
        } else {
            ranks.push(None);
        }
    }

    if packable && nk == 1 {
        let (_, dir) = &order_by[0];
        let desc = *dir == SortDir::Desc;
        let ty = ord_tys[0];
        let rk = ranks[0].as_deref();
        // payload = index into refs, keeping the element at 16 bytes
        let mut keyed: Vec<(u8, u64, u32)> = refs
            .iter()
            .enumerate()
            .map(|(i, &(g, r))| {
                let (v, k) = encode_order(&groups[g as usize].0[0], r as usize, ty, desc, rk);
                (v, k, i as u32)
            })
            .collect();
        if by_row {
            sort_keyed3(&mut keyed);
        } else {
            sort_keyed2(&mut keyed);
        }
        keyed.into_iter().map(|t| refs[t.2 as usize]).collect()
    } else if packable {
        // by_row: the ref's index as one more key
        let width = nk + by_row as usize;
        let mut flat: Vec<(u8, u64)> = Vec::with_capacity(refs.len() * width);
        for (i, &(g, r)) in refs.iter().enumerate() {
            for (ki, (_, dir)) in order_by.iter().enumerate() {
                flat.push(encode_order(
                    &groups[g as usize].0[ki],
                    r as usize,
                    ord_tys[ki],
                    *dir == SortDir::Desc,
                    ranks[ki].as_deref(),
                ));
            }
            if by_row {
                flat.push((0, i as u64));
            }
        }
        let mut perm: Vec<u32> = (0..refs.len() as u32).collect();
        sort_perm_packed(&mut perm, &flat, width);
        perm.into_iter().map(|p| refs[p as usize]).collect()
    } else {
        // text keys: materialize the (small) key tuples, sort refs by them
        // (a stable sort: ties keep ref order either way)
        let keys: Vec<Vec<Val>> = refs
            .iter()
            .map(|&(g, r)| groups[g as usize].0.iter().zip(ord_tys).map(|(v, t)| v.val_at(r as usize, *t)).collect())
            .collect();
        let mut perm: Vec<u32> = (0..refs.len() as u32).collect();
        sort_perm_keys(&mut perm, &keys, order_by);
        perm.into_iter().map(|p| refs[p as usize]).collect()
    }
}
