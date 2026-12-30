//! GROUP BY and aggregates: assign each kept row a group id, feed the
//! accumulators a batch at a time, then run the output phase as a
//! vectorized pass over the group table.

use super::*;

/// How rows become group ids.
enum Grouping {
    /// no GROUP BY: one group, aggregated straight off the WHERE mask
    Ungrouped,
    /// dict/int keys packed into one code: dense lane or GroupMap
    Packed { plan: PackedGroups, codes: Vec<u64> },
    /// plain-text keys hashed off the blob into an arena
    Text(TextGroups),
    /// single numeric/bool expression (or float/wide-int column): hashed via GroupMap
    ScalarNum { map: GroupMap, null_gid: Option<u32>, vals: Vec<u64>, is_null: Vec<bool>, ty: Ty },
    /// multi-key or text expression keys: materialized tuples
    Expr { map: HashMap<Vec<Val>, usize>, keys: Vec<Vec<Val>> },
}

pub(super) struct Aggregate {
    /// the distinct aggregate calls, in first-seen order (SELECT then ORDER BY)
    calls: Vec<Bound>,
    accs: Vec<AggAcc>,
    grouping: Grouping,
    n_groups: usize,
    /// count(*)-only: the count fuses into the grouping loop, no gids pass
    count_only: bool,
}

impl Aggregate {
    pub(super) fn plan<S: ReadAt>(table: &mut Table<S>, sh: &Shared) -> Result<Aggregate, FormatError> {
        let q = sh.q;
        let mut calls = Vec::new();
        q.select.iter().for_each(|s| collect_aggs(&s.expr, &mut calls));
        q.having.iter().for_each(|h| collect_aggs(h, &mut calls));
        q.order_by.iter().for_each(|(e, _)| collect_aggs(e, &mut calls));
        let arg_dict_len = |call: &Bound| -> Option<usize> {
            let Bound::Call { args, .. } = call else { return None };
            let Bound::Column { index, .. } = &args[0] else { return None };
            sh.dicts.get(index).map(|dict| dict.len())
        };
        let clustered = table.catalog().clustered.clone();
        let arg_clustered = |call: &Bound| -> bool {
            let Bound::Call { args, .. } = call else { return false };
            let Bound::Column { index, .. } = &args[0] else { return false };
            clustered.get(*index).copied().unwrap_or(false)
        };
        let accs: Vec<AggAcc> = calls.iter().map(|c| AggAcc::new(c, arg_dict_len(c), arg_clustered(c))).collect();
        let count_only = accs.iter().all(|a| matches!(a, AggAcc::Count(_)))
            && calls.iter().all(|c| {
                let Bound::Call { args, .. } = c else { return false };
                matches!(args[0], Bound::Number(..) | Bound::Str(_))
            });
        let grouping = if q.group_by.is_empty() {
            Grouping::Ungrouped
        } else if let Some(plan) = packed_plan(table, &q.group_by) {
            Grouping::Packed { plan, codes: Vec::new() }
        } else if let Some(tg) = text_plan(table, &q.group_by) {
            Grouping::Text(tg)
        } else if q.group_by.len() == 1
            && matches!(q.group_by[0].ty(), Ty::Int | Ty::Float | Ty::Date | Ty::Timestamp | Ty::Bool)
        {
            Grouping::ScalarNum {
                map: GroupMap::new(),
                null_gid: None,
                vals: Vec::new(),
                is_null: Vec::new(),
                ty: q.group_by[0].ty(),
            }
        } else {
            Grouping::Expr { map: HashMap::default(), keys: Vec::new() }
        };
        Ok(Aggregate { calls, accs, grouping, n_groups: 0, count_only })
    }

    pub(super) fn scan_group(&mut self, sh: &Shared, ctx: &GroupCtx, keep: Option<&[u8]>) {
        let Aggregate { calls, accs, grouping, n_groups, count_only } = self;
        let count_only = *count_only;
        let rows = ctx.rows;
        // a plain invariant bool unswitches out of the row loops more reliably
        // than matching the Option per row (measured 0.1 ms on 183K rows)
        let (keep_all, keep_bits) = (keep.is_none(), keep.unwrap_or(&[]));
        let kept = |i: usize| keep_all || keep_bits[i] != 0;

        let gids: Option<Vec<u32>> = match grouping {
            Grouping::Ungrouped => {
                // one group, no gids vector — aggregate off the mask
                if *n_groups == 0 {
                    *n_groups = 1;
                    for a in accs.iter_mut() {
                        a.grow(1);
                    }
                }
                None
            }
            Grouping::Packed { plan: d, codes: group_codes } => {
                let code_cols: Vec<(VV, usize)> =
                    d.cols.iter().zip(&d.cards).map(|(&c, &card)| (ctx.column(c), card)).collect();
                // hoist raw lanes out of the row loop
                let fast = fast_dims(&code_cols, &d.dims);
                let mut gids = if count_only { Vec::new() } else { vec![u32::MAX; rows] };
                // fused counting goes through a plain local buffer (merged
                // below) — touching the accumulator enum per row is slower
                // than the gids pass it replaces
                let mut local_counts: Vec<i64> = if count_only { vec![0; *n_groups] } else { Vec::new() };
                // one loop body, specialized per lookup: testing the Option
                // inside the row loop measurably slowed the wasm build
                macro_rules! group_rows {
                    (|$composite:ident| $lookup:expr) => {
                        for i in 0..rows {
                            if !kept(i) {
                                continue;
                            }
                            let $composite = composite_of(&fast, i);
                            let gid: u32 = $lookup;
                            if gid as usize == *n_groups {
                                group_codes.push($composite);
                                *n_groups += 1;
                                if count_only {
                                    local_counts.push(0);
                                }
                            }
                            if count_only {
                                local_counts[gid as usize] += 1;
                            } else {
                                gids[i] = gid;
                            }
                        }
                    };
                }
                match &mut d.dense {
                    Some(dense) => group_rows!(|composite| {
                        let slot = &mut dense[composite as usize];
                        if *slot < 0 {
                            *slot = *n_groups as i32;
                        }
                        *slot as u32
                    }),
                    None => group_rows!(|composite| d.map.get_or_insert(composite, *n_groups as u32)),
                }
                // one growth per batch, not one per group
                for a in accs.iter_mut() {
                    a.grow(*n_groups);
                }
                if count_only {
                    merge_counts(accs, &local_counts);
                    return; // this group's aggregates are done
                }
                Some(gids)
            }
            Grouping::Text(tg) => {
                let code_cols: Vec<(VV, usize)> =
                    tg.pcols.iter().zip(&tg.pcards).map(|(&c, &card)| (ctx.column(c), card)).collect();
                let fast = fast_dims(&code_cols, &tg.pdims);
                // text dims: borrowed views of the blob, no strings
                struct TextLane<'a> {
                    offsets: &'a [u32],
                    bytes: &'a [u8],
                    valid: Option<&'a [u8]>,
                }
                let tlanes: Vec<TextLane> = tg
                    .dims
                    .iter()
                    .filter_map(|d| match d {
                        TextDim::Text(c) => Some(*c),
                        TextDim::Packed => None,
                    })
                    .map(|c| match &ctx.cols[&c] {
                        (GroupCol::Text { offsets, bytes, .. }, valid) => TextLane {
                            offsets,
                            bytes,
                            valid: valid.as_deref().map(|v| v.as_slice()),
                        },
                        _ => unreachable!("text plan over a plain Utf8 column"),
                    })
                    .collect();
                let mut texts: Vec<Option<&[u8]>> = vec![None; tlanes.len()];
                let mut gids = if count_only { Vec::new() } else { vec![u32::MAX; rows] };
                let mut local_counts: Vec<i64> = if count_only { vec![0; *n_groups] } else { Vec::new() };
                for i in 0..rows {
                    if !kept(i) {
                        continue;
                    }
                    let composite = composite_of(&fast, i);
                    let mut hash = composite.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    for (k, tl) in tlanes.iter().enumerate() {
                        let ok = tl.valid.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
                        let b = ok.then(|| &tl.bytes[tl.offsets[i] as usize..tl.offsets[i + 1] as usize]);
                        // a NULL key hashes as a constant no byte string maps to
                        hash = mix64(hash ^ b.map_or(0x4E55_4C4C, hash_bytes));
                        texts[k] = b;
                    }
                    let gid = tg.get_or_insert(hash, composite, &texts, *n_groups as u32);
                    if gid as usize == *n_groups {
                        *n_groups += 1;
                        if count_only {
                            local_counts.push(0);
                        }
                    }
                    if count_only {
                        local_counts[gid as usize] += 1;
                    } else {
                        gids[i] = gid;
                    }
                }
                for a in accs.iter_mut() {
                    a.grow(*n_groups);
                }
                if count_only {
                    merge_counts(accs, &local_counts);
                    return;
                }
                Some(gids)
            }
            Grouping::ScalarNum { map, null_gid, vals, is_null, ty } => {
                let vv = eval_vec(&sh.q.group_by[0], ctx);
                let ty = *ty;
                let valid = vv.valid.as_deref().map(|v| v.as_slice());
                let mut gids = if count_only { Vec::new() } else { vec![u32::MAX; rows] };
                let mut local_counts: Vec<i64> = if count_only { vec![0; *n_groups] } else { Vec::new() };
                let f64_key = |x: f64| if x == 0.0 { 0u64 } else { x.to_bits() };
                let const_key = match (&vv.data, ty) {
                    (Data::Const(Val::Null), _) => None,
                    (Data::Const(Val::Bool(b)), _) => Some(*b as u64),
                    (Data::Const(Val::Int(x)), Ty::Float) => Some(f64_key(*x as f64)),
                    (Data::Const(Val::Int(x)), _) => Some(*x as u64),
                    (Data::Const(Val::Float(x)), Ty::Float) => Some(f64_key(*x)),
                    (Data::Const(Val::Float(x)), _) => Some((*x as i64) as u64),
                    _ => None,
                };
                for i in 0..rows {
                    if !kept(i) {
                        continue;
                    }
                    let ok = valid.map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
                    let opt_key = if !ok {
                        None
                    } else {
                        match (&vv.data, ty) {
                            (Data::I64(xs), Ty::Float) => Some(f64_key(xs[i] as f64)),
                            (Data::I64(xs), _) => Some(xs[i] as u64),
                            (Data::F64(xs), Ty::Float) => Some(f64_key(xs[i])),
                            (Data::F64(xs), _) => Some((xs[i] as i64) as u64),
                            (Data::Bool(xs), _) => Some((xs[i] != 0) as u64),
                            (Data::Const(_), _) => const_key,
                            _ => None,
                        }
                    };
                    let gid: u32 = match opt_key {
                        None => match *null_gid {
                            Some(g) => g,
                            None => {
                                let g = *n_groups as u32;
                                *null_gid = Some(g);
                                vals.push(0);
                                is_null.push(true);
                                *n_groups += 1;
                                if count_only {
                                    local_counts.push(0);
                                }
                                g
                            }
                        },
                        Some(key) => {
                            let g = map.get_or_insert(key, *n_groups as u32);
                            if g as usize == *n_groups {
                                vals.push(key);
                                is_null.push(false);
                                *n_groups += 1;
                                if count_only {
                                    local_counts.push(0);
                                }
                            }
                            g
                        }
                    };
                    if count_only {
                        local_counts[gid as usize] += 1;
                    } else {
                        gids[i] = gid;
                    }
                }
                for a in accs.iter_mut() {
                    a.grow(*n_groups);
                }
                if count_only {
                    merge_counts(accs, &local_counts);
                    return;
                }
                Some(gids)
            }
            Grouping::Expr { map, keys } => {
                let key_vvs: Vec<VV> = sh.q.group_by.iter().map(|e| eval_vec(e, ctx)).collect();
                let mut scratch: Vec<Val> = Vec::with_capacity(key_vvs.len());
                let mut gids = vec![u32::MAX; rows];
                for i in 0..rows {
                    if !kept(i) {
                        continue;
                    }
                    scratch.clear();
                    for v in &key_vvs {
                        scratch.push(lane_val(v, i));
                    }
                    let gid = match map.get(scratch.as_slice()) {
                        Some(&g) => g,
                        None => {
                            let next = *n_groups;
                            let owned = scratch.clone();
                            keys.push(owned.clone());
                            map.insert(owned, next);
                            *n_groups += 1;
                            next
                        }
                    };
                    gids[i] = gid as u32;
                }
                for a in accs.iter_mut() {
                    a.grow(*n_groups);
                }
                Some(gids)
            }
        };

        let src = match &gids {
            Some(g) => RowsSrc::Gids(g),
            None => RowsSrc::Mask { keep, n: rows },
        };
        for (acc, call) in accs.iter_mut().zip(calls.iter()) {
            let Bound::Call { args, .. } = call else { unreachable!() };
            let arg = eval_vec(&args[0], ctx);
            acc.update_batch(src, &arg);
        }
    }

    /// The output phase is a vectorized pass over the GROUP TABLE — one row
    /// per group, aggregates and keys as columns under synthetic indices,
    /// select/order expressions rewritten onto them and run by the same
    /// kernels as the scan — not a per-group tree walk. Keys of a packed plan
    /// land as code lanes: no string is touched until the surviving rows are
    /// gathered.
    pub(super) fn finish<S: ReadAt>(mut self, table: &mut Table<S>, sh: &Shared) -> Result<QueryResult, FormatError> {
        let q = sh.q;
        if q.group_by.is_empty() && self.n_groups == 0 {
            self.n_groups = 1;
            for a in &mut self.accs {
                a.grow(1);
            }
        }
        let n_groups = self.n_groups;
        let base = table.catalog().schema.columns.len();
        let mut gcols: Cols = ColMap::default();
        for (i, (acc, call)) in self.accs.into_iter().zip(&self.calls).enumerate() {
            let vv = acc.finish_lane(n_groups, call.ty());
            gcols.insert(base + i, (GroupCol::Ready(vv), None));
        }
        let key_base = base + self.calls.len();
        match self.grouping {
            Grouping::Ungrouped => {}
            Grouping::Packed { plan, codes } => {
                let lanes = packed_key_lanes(&codes, &plan.cols, &plan.dims, &plan.cards, &sh.dicts);
                for (k, lane) in lanes.into_iter().enumerate() {
                    gcols.insert(key_base + k, lane);
                }
            }
            Grouping::Text(tg) => {
                let mut packed =
                    packed_key_lanes(&tg.codes, &tg.pcols, &tg.pdims, &tg.pcards, &sh.dicts).into_iter();
                let nt = tg.n_text();
                let TextGroups { dims, spans, arena, .. } = tg;
                let mut arena_opt = Some(arena);
                let mut tk = 0;
                for (k, dim) in dims.into_iter().enumerate() {
                    let lane = match dim {
                        TextDim::Packed => packed.next().unwrap(),
                        TextDim::Text(_) => {
                            let mut offsets = Vec::with_capacity(n_groups + 1);
                            offsets.push(0u32);
                            let mut valid = vec![0u8; n_groups.div_ceil(8)];
                            let bytes = if nt == 1 {
                                // Single text dim: `arena` is already contiguous in group order.
                                let mut pos = 0u32;
                                for g in 0..n_groups {
                                    let (_, len) = spans[g];
                                    if len != u32::MAX {
                                        pos += len;
                                        valid[g / 8] |= 1 << (g % 8);
                                    }
                                    offsets.push(pos);
                                }
                                arena_opt.take().unwrap()
                            } else {
                                let arena = arena_opt.as_ref().unwrap();
                                let mut bytes = Vec::new();
                                for g in 0..n_groups {
                                    let (start, len) = spans[g * nt + tk];
                                    if len != u32::MAX {
                                        bytes.extend_from_slice(&arena[start as usize..(start + len) as usize]);
                                        valid[g / 8] |= 1 << (g % 8);
                                    }
                                    offsets.push(bytes.len() as u32);
                                }
                                tk += 1;
                                bytes
                            };
                            (
                                GroupCol::Text {
                                    strs: std::cell::OnceCell::new(),
                                    offsets: Rc::new(offsets),
                                    bytes: Rc::new(bytes),
                                },
                                Some(Rc::new(valid)),
                            )
                        }
                    };
                    gcols.insert(key_base + k, lane);
                }
            }
            Grouping::ScalarNum { null_gid, vals, is_null, ty, .. } => {
                let valid = null_gid.map(|_| {
                    let mut v = vec![0u8; n_groups.div_ceil(8)];
                    for (g, &n) in is_null.iter().enumerate() {
                        if !n {
                            v[g / 8] |= 1 << (g % 8);
                        }
                    }
                    Rc::new(v)
                });
                let data = match ty {
                    Ty::Float => Data::F64(Rc::new(vals.into_iter().map(f64::from_bits).collect())),
                    Ty::Bool => Data::Bool(Rc::new(vals.into_iter().map(|x| (x != 0) as u8).collect())),
                    _ => Data::I64(Rc::new(vals.into_iter().map(|x| x as i64).collect())),
                };
                gcols.insert(key_base, (GroupCol::Ready(VV { data, valid }), None));
            }
            Grouping::Expr { keys, .. } => {
                for (k, g_expr) in q.group_by.iter().enumerate() {
                    let vv = lanes_to_vv(n_groups, g_expr.ty(), &mut |g| keys[g][k].clone());
                    gcols.insert(key_base + k, (GroupCol::Ready(vv), None));
                }
            }
        }
        // one row per output group: nothing lines up with the index
        let mut gctx = GroupCtx { cols: gcols, rows: n_groups, search: sh.search.clone(), raise: Raise::All };
        let rewrite = |b: &Bound| substitute_grouped(b, &q.group_by, &self.calls, base, key_base);
        let (offset, limit) = sh.window();
        // the groups HAVING keeps, in discovery order
        let kept: Option<Vec<u32>> = q.having.as_ref().map(|h| {
            let m = eval_vec(&rewrite(h), &gctx);
            (0..n_groups as u32).filter(|&g| m.bool3_at(g as usize) == Some(true)).collect()
        });
        let identity = kept.is_none() && q.order_by.is_empty() && offset == 0 && limit >= n_groups;

        // ORDER BY over every group; numeric/dict keys pack to u64 and sort as
        // integers, anything else compares through cmp_sql. Ties keep group
        // discovery order.
        let mut refs_opt: Option<Vec<(u32, u32)>> = if identity {
            None
        } else if let (true, Some(kept)) = (q.order_by.is_empty(), &kept) {
            Some(kept.iter().skip(offset).take(limit).map(|&g| (0, g)).collect())
        } else if q.order_by.is_empty() {
            let start = offset.min(n_groups);
            let end = start.saturating_add(limit).min(n_groups);
            Some((start..end).map(|g| (0, g as u32)).collect())
        } else {
            let ord_vvs: Vec<VV> = q.order_by.iter().map(|(e, _)| eval_vec(&rewrite(e), &gctx)).collect();
            let nk = ord_vvs.len();
            let mut ranks: Vec<Option<Vec<u32>>> = Vec::with_capacity(nk);
            let mut packable = true;
            for ki in 0..nk {
                if matches!(sh.ord_tys[ki], Ty::Int | Ty::Float | Ty::Date | Ty::Timestamp) {
                    ranks.push(None);
                } else if let Data::Codes { dict, .. } = &ord_vvs[ki].data {
                    ranks.push(Some(dict_ranks(dict)));
                } else {
                    packable = false;
                    break;
                }
            }
            let mut perm: Vec<u32> = kept.unwrap_or_else(|| (0..n_groups as u32).collect());
            if packable && nk == 1 {
                let (_, dir) = &q.order_by[0];
                let desc = *dir == SortDir::Desc;
                let rk = ranks[0].as_deref();
                // gid as the tiebreak: ties keep discovery order and the
                // sort can be unstable
                let mut keyed: Vec<(u8, u64, u32)> = perm
                    .iter()
                    .map(|&g| {
                        let (v, k) = encode_order(&ord_vvs[0], g as usize, sh.ord_tys[0], desc, rk);
                        (v, k, g)
                    })
                    .collect();
                sort_keyed3(&mut keyed);
                perm = keyed.into_iter().map(|t| t.2).collect();
            } else if packable {
                // the gid rides along as one more key: ties keep discovery
                // order, through the same sort as the row path
                let mut flat: Vec<(u8, u64)> = Vec::with_capacity(n_groups * (nk + 1));
                for g in 0..n_groups {
                    for (ki, (_, dir)) in q.order_by.iter().enumerate() {
                        flat.push(encode_order(
                            &ord_vvs[ki],
                            g,
                            sh.ord_tys[ki],
                            *dir == SortDir::Desc,
                            ranks[ki].as_deref(),
                        ));
                    }
                    flat.push((0, g as u64));
                }
                sort_perm_packed(&mut perm, &flat, nk + 1);
            } else {
                let keys: Vec<Vec<Val>> = (0..n_groups)
                    .map(|g| ord_vvs.iter().zip(&sh.ord_tys).map(|(v, t)| v.val_at(g, *t)).collect())
                    .collect();
                sort_perm_keys(&mut perm, &keys, &q.order_by);
            }
            Some(perm.into_iter().skip(offset).take(limit).map(|g| (0, g)).collect())
        };
        let rewritten: Vec<Bound> = q.select.iter().map(|s| rewrite(&s.expr)).collect();
        let mut col_uses: Vec<usize> = Vec::new();
        if identity {
            for e in &rewritten {
                collect_columns(e, &mut col_uses);
            }
        }
        // project only the survivors, straight into the columnar channel
        let cols: Vec<OutCol> = rewritten
            .iter()
            .zip(&sh.sel_tys)
            .map(|(expr, &ty)| {
                if identity {
                    if let Bound::Column { index, .. } = expr {
                        if col_uses.iter().filter(|&&c| c == *index).count() == 1 {
                            if let Some(out) = try_take_outcol(&mut gctx.cols, *index, ty, n_groups) {
                                return out;
                            }
                        }
                    }
                }
                let refs = refs_opt.get_or_insert_with(|| (0..n_groups as u32).map(|g| (0, g)).collect());
                // a text key selected as-is gathers off its raw lane: no
                // Rc<String> is ever built for it
                if let Bound::Column { index, ty: Ty::Text } = expr {
                    match gctx.cols.get(index) {
                        Some((GroupCol::Text { offsets, bytes, .. }, valid)) => {
                            let src = SelSrc::RawText(vec![(offsets.clone(), bytes.clone(), valid.clone())]);
                            return gather_outcol(&src, refs, ty);
                        }
                        // a dictionary key stays codes: the group table already holds them
                        Some((GroupCol::Dict { codes, dict }, valid)) => {
                            let src = SelSrc::Dict { groups: vec![(codes.clone(), valid.clone())], dict: dict.clone() };
                            return gather_outcol(&src, refs, ty);
                        }
                        _ => {}
                    }
                }
                gather_outcol(&SelSrc::Vv(vec![eval_vec(expr, &gctx)]), refs, ty)
            })
            .collect();
        let n = if identity { n_groups } else { refs_opt.as_ref().map_or(0, Vec::len) };
        Ok(sh.result(table, Vec::new(), Some(cols), n))
    }
}

fn merge_counts(accs: &mut [AggAcc], local_counts: &[i64]) {
    for a in accs.iter_mut() {
        let AggAcc::Count(c) = a else { unreachable!("count_only") };
        for (g, &n) in local_counts.iter().enumerate() {
            c[g] += n;
        }
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn try_take_outcol(cols: &mut Cols, index: usize, ty: Ty, n: usize) -> Option<OutCol> {
    let take_valid = |v: Option<Rc<Vec<u8>>>| match v {
        Some(b) => Rc::try_unwrap(b).unwrap_or_else(|r| (*r).clone()),
        None => {
            let mut bits = vec![0xffu8; n.div_ceil(8)];
            if n % 8 != 0 {
                *bits.last_mut().unwrap() = (1u8 << (n % 8)) - 1;
            }
            bits
        }
    };
    let (gc, gv) = cols.remove(&index)?;
    match (gc, ty) {
        (GroupCol::Text { offsets, bytes, .. }, Ty::Text) => Some(OutCol::Text {
            offsets: Rc::try_unwrap(offsets).unwrap_or_else(|r| (*r).clone()),
            bytes: Rc::try_unwrap(bytes).unwrap_or_else(|r| (*r).clone()),
            valid: take_valid(gv),
        }),
        (GroupCol::Dict { codes, dict }, Ty::Text) => Some(OutCol::Dict {
            codes: Rc::try_unwrap(codes).unwrap_or_else(|r| (*r).clone()),
            dict,
            valid: take_valid(gv),
        }),
        (GroupCol::Ready(VV { data: Data::I64(v), valid }), Ty::Int | Ty::Date | Ty::Timestamp) => {
            Some(OutCol::I64 { v: Rc::try_unwrap(v).unwrap_or_else(|r| (*r).clone()), valid: take_valid(valid) })
        }
        (GroupCol::Ready(VV { data: Data::F64(v), valid }), Ty::Float) => {
            Some(OutCol::F64 { v: Rc::try_unwrap(v).unwrap_or_else(|r| (*r).clone()), valid: take_valid(valid) })
        }
        (GroupCol::Ready(VV { data: Data::Bool(v), valid }), Ty::Bool) => {
            Some(OutCol::Bool { v: Rc::try_unwrap(v).unwrap_or_else(|r| (*r).clone()), valid: take_valid(valid) })
        }
        (gc, _) => {
            cols.insert(index, (gc, gv));
            None
        }
    }
}
