//! End-to-end SQL tests: parse -> bind -> execute against an in-code table.

use facetful_engine::format::write::{ColumnChunk, DictData, SegmentData, Writer};
use facetful_engine::format::{flags, ColumnDef, ColumnType, Schema};
use facetful_engine::sql::exec::Val;
use facetful_engine::sql::{run_batch, run_query};
use facetful_engine::Table;

/// 10 rows over 2 groups: region dict, capacity float (one null), year int16.
/// rows: (region, capacity, year)
///  eu 1.0 2000 | us 2.0 2001 | eu 3.0 2002 | asia 4.0 2003 | us NULL 2004
///  eu 6.0 2000 | us 7.0 2001 | eu 8.0 2002 | asia 9.0 2003 | eu 10.0 2004
fn table() -> Table<Vec<u8>> {
    let schema = Schema {
        columns: vec![
            ColumnDef {
                name: "region".into(),
                ty: ColumnType::Utf8,
                flags: flags::DICTIONARY | flags::CODES_U8,
            },
            ColumnDef { name: "capacity".into(), ty: ColumnType::Float64, flags: 0 },
            ColumnDef { name: "year".into(), ty: ColumnType::Int16, flags: 0 },
        ],
    };
    let (doff, dbytes) = {
        let mut offs = vec![0u32];
        let mut bytes = Vec::new();
        for s in ["eu", "us", "asia"] {
            bytes.extend_from_slice(s.as_bytes());
            offs.push(bytes.len() as u32);
        }
        (offs, bytes)
    };
    let dicts =
        vec![Some(DictData { offsets: doff, bytes: dbytes }), None, None];
    let mut w = Writer::new(schema, vec![], 5, &dicts);

    let groups: [(&[u8], &[f64], &[i16], Option<(&[u8], u32)>); 2] = [
        (&[0, 1, 0, 2, 1], &[1.0, 2.0, 3.0, 4.0, 0.0], &[2000, 2001, 2002, 2003, 2004], Some((&[0b0000_1111], 1))),
        (&[0, 1, 0, 2, 0], &[6.0, 7.0, 8.0, 9.0, 10.0], &[2000, 2001, 2002, 2003, 2004], None),
    ];
    for (codes, caps, years, validity) in groups {
        let cap_bytes: Vec<u8> = caps.iter().flat_map(|x| x.to_le_bytes()).collect();
        let year_bytes: Vec<u8> = years.iter().flat_map(|x| x.to_le_bytes()).collect();
        w.write_group(
            5,
            &[
                ColumnChunk { data: SegmentData::Codes8(codes), validity: None, null_count: 0 },
                ColumnChunk {
                    data: SegmentData::Fixed(&cap_bytes),
                    validity: validity.map(|(v, _)| v),
                    null_count: validity.map(|(_, n)| n).unwrap_or(0),
                },
                ColumnChunk { data: SegmentData::Fixed(&year_bytes), validity: None, null_count: 0 },
            ],
        );
    }
    Table::open(w.finish()).unwrap()
}

fn q(sql: &str) -> Vec<Vec<String>> {
    let mut t = table();
    let mut r = run_query(&mut t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
    r.ensure_rows();
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Val::Null => "NULL".into(),
                    Val::Bool(b) => b.to_string(),
                    Val::Int(i) => i.to_string(),
                    Val::Float(f) => format!("{f:.1}"),
                    Val::Text(s) => s.to_string(),
                })
                .collect()
        })
        .collect()
}

#[test]
fn group_by_with_null_skipping_sum() {
    let rows = q("select region, sum(capacity) as total, count(*) as n \
                  from t group by region order by total desc");
    assert_eq!(
        rows,
        vec![
            vec!["eu", "28.0", "5"],       // 1+3+6+8+10
            vec!["asia", "13.0", "2"],     // 4+9
            vec!["us", "9.0", "3"],        // 2+7, NULL skipped; count(*) still 3
        ]
    );
}

#[test]
fn where_idioms_and_projection() {
    let rows = q("select region, capacity from t \
                  where region in ('eu', 'us') and year between 2001 and 2002 \
                  order by capacity");
    assert_eq!(
        rows,
        vec![
            vec!["us", "2.0"],
            vec!["eu", "3.0"],
            vec!["us", "7.0"],
            vec!["eu", "8.0"],
        ]
    );
}

#[test]
fn null_comparisons_exclude_rows() {
    // capacity > 0 is NULL for the null row -> excluded; isnull finds it
    let rows = q("select count(*) from t where capacity > 0");
    assert_eq!(rows, vec![vec!["9"]]);
    let rows = q("select year from t where capacity is null");
    assert_eq!(rows, vec![vec!["2004"]]);
}

#[test]
fn aggregates_without_group_by() {
    let rows = q("select count(*), count(capacity), avg(capacity), min(year), max(year) from t");
    assert_eq!(rows, vec![vec!["10", "9", "5.6", "2000", "2004"]]); // avg over 9 non-null: 50/9? -> 50/9=5.55..
}

#[test]
fn count_distinct_and_case() {
    let rows = q("select count(distinct region), \
                  sum(case when region = 'eu' then 1 else 0 end) as eus from t");
    assert_eq!(rows, vec![vec!["3", "5"]]);
}

#[test]
fn nonnull_coalesce_preserves_column_planning() {
    let mut t = table();
    // Folding must happen before pruning, not just inside vector evaluation.
    let mut r = run_query(&mut t, "select count(*) from t where coalesce(year, 0) > 9000").unwrap();
    assert_eq!(r.scanned_groups, 0);
    r.ensure_rows();
    assert_eq!(r.rows, vec![vec![Val::Int(0)]]);
    for (wrapped, bare) in [
        ("select coalesce(region, 'other') from t order by coalesce(region, 'other') limit 3",
         "select region from t order by region limit 3"),
        ("select coalesce(region, 'other'), count(distinct coalesce(year, 0)) from t group by coalesce(region, 'other') order by coalesce(region, 'other')",
         "select region, count(distinct year) from t group by region order by region"),
        ("select count(distinct coalesce(coalesce(region, 'other'), 'last')) from t where coalesce(year, 0) + 1 > 2002",
         "select count(distinct region) from t where year + 1 > 2002"),
        ("select -ifnull(year, 0), ifnull(region, 'other') from t limit 3",
         "select -year, region from t limit 3"),
    ] {
        assert_eq!(qt(&mut t, wrapped), qt(&mut t, bare), "{wrapped}");
    }
    // One chunk has nulls and the other doesn't: only the latter can bypass
    // lane evaluation. Both fallback functions must still replace the null.
    assert_eq!(q("select sum(coalesce(capacity, 5)), sum(ifnull(capacity, 5)) from t"),
               vec![vec!["55.0", "55.0"]]);
    assert_eq!(q("select coalesce(null, 'fallback') from t limit 1"),
               vec![vec!["fallback"]]);
}

#[test]
fn dictionary_distinct_bitmaps_across_groups_filters_and_nulls() {
    for wide in [false, true] {
        let cardinality = if wide { 65536 } else { 256 };
        let top = (cardinality - 1) as u16;
        let mut offsets = vec![0];
        let mut bytes = Vec::new();
        for i in 0..cardinality {
            bytes.extend_from_slice(format!("value_{i}").as_bytes());
            offsets.push(bytes.len() as u32);
        }
        let schema = Schema { columns: vec![
            ColumnDef { name: "label".into(), ty: ColumnType::Utf8,
                        flags: flags::DICTIONARY | if wide { 0 } else { flags::CODES_U8 } },
            ColumnDef { name: "bucket".into(), ty: ColumnType::Int8, flags: 0 },
        ] };
        let dicts = vec![Some(DictData { offsets, bytes }), None];
        let mut w = Writer::new(schema, vec![], 9, &dicts);
        let groups = [
            ([0, 63, 64, 127, 128, top, top, 0, 0], None),
            ([top, 0, 64, 1, 1, 63, 2, 2, top], Some([0b0011_1111, 1])),
        ];
        let buckets = [0u8, 0, 1, 1, 0, 1, 1, 0, 2];
        for (codes, valid) in &groups {
            let narrow: Vec<u8> = codes.iter().map(|&c| c as u8).collect();
            w.write_group(9, &[
                ColumnChunk {
                    data: if wide { SegmentData::Codes16(codes) } else { SegmentData::Codes8(&narrow) },
                    validity: valid.as_ref().map(|v| v.as_slice()),
                    null_count: if valid.is_some() { 2 } else { 0 },
                },
                ColumnChunk { data: SegmentData::Fixed(&buckets), validity: None, null_count: 0 },
            ]);
        }
        let mut t = Table::open(w.finish()).unwrap();
        assert_eq!(qt(&mut t, "select count(distinct label) from t"), vec![vec!["7"]]);
        assert_eq!(qt(&mut t, "select count(distinct label) from t where bucket = 0"), vec![vec!["5"]]);
        assert_eq!(qt(&mut t, "select count(distinct label) from t where label is null"), vec![vec!["0"]]);
        assert_eq!(qt(&mut t, "select count(distinct label) from t where bucket > 9"), vec![vec!["0"]]);
        assert_eq!(qt(&mut t, "select bucket, count(distinct label) from t group by bucket order by bucket"),
                   vec![vec!["0", "5"], vec!["1", "5"], vec!["2", "2"]]);
        // Nulls occur only in the second chunk; metadata folding must retain
        // the fallback, even though the first chunk returns dictionary codes.
        assert_eq!(qt(&mut t, "select count(distinct coalesce(label, 'missing')) from t"), vec![vec!["8"]]);
        // Computed text still deduplicates values, never codes from a source
        // dictionary whose entries the expression could collapse together.
        assert_eq!(qt(&mut t, "select count(distinct substr(label, 1, 5)) from t"), vec![vec!["1"]]);
    }
}

#[test]
fn dictionary_distinct_ignores_out_of_range_codes() {
    for wide in [false, true] {
        for nullable in [false, true] {
            let schema = Schema { columns: vec![
                ColumnDef { name: "label".into(), ty: ColumnType::Utf8,
                            flags: flags::DICTIONARY | if wide { 0 } else { flags::CODES_U8 } },
                ColumnDef { name: "bucket".into(), ty: ColumnType::Int8, flags: 0 },
            ] };
            let dicts = vec![Some(DictData { offsets: vec![0, 1, 2, 3], bytes: b"abc".to_vec() }), None];
            let mut w = Writer::new(schema, vec![], 8, &dicts);
            // 90/200 exceed the bitmap allocation; 3/63 fall in its padding.
            let codes = [0u16, 1, 90, 200, 3, 63, 2, 0];
            let narrow: Vec<u8> = codes.iter().map(|&c| c as u8).collect();
            w.write_group(8, &[
                ColumnChunk {
                    data: if wide { SegmentData::Codes16(&codes) } else { SegmentData::Codes8(&narrow) },
                    validity: if nullable { Some(&[0b1011_1111]) } else { None },
                    null_count: if nullable { 1 } else { 0 },
                },
                ColumnChunk { data: SegmentData::Fixed(&[0, 0, 1, 1, 1, 1, 0, 0]), validity: None, null_count: 0 },
            ]);
            let mut t = Table::open(w.finish()).unwrap();
            let expected = if nullable { "2" } else { "3" };
            assert_eq!(qt(&mut t, "select count(distinct label) from t"), vec![vec![expected]]);
            assert_eq!(qt(&mut t, "select count(distinct label) from t where bucket = 1"), vec![vec!["0"]]);
            assert_eq!(qt(&mut t, "select bucket, count(distinct label) from t group by bucket order by bucket"),
                       vec![vec!["0", expected], vec!["1", "0"]]);
        }
    }
}

/// The last-seen filter in front of a distinct accumulator may only drop a
/// value the group saw on the row it kept immediately before. `eu` meets
/// 2000, then 2002, then 2000 again, and the repeat spans two row groups.
#[test]
fn numeric_distinct_counts_a_returning_value_once() {
    let mut t = table();
    let per_region = vec![vec!["asia", "1"], vec!["eu", "3"], vec!["us", "2"]];
    assert_eq!(
        qt(&mut t, "select region, count(distinct year) from t group by region order by region"),
        per_region
    );
    // the same shape through the text accumulator, which filters on Rc identity
    assert_eq!(
        qt(&mut t, "select region, count(distinct text(year)) from t group by region order by region"),
        per_region
    );
    assert_eq!(qt(&mut t, "select count(distinct year), count(distinct capacity) from t"),
               vec![vec!["5", "9"]]);
}

/// The (group, value) table has to survive its own rehashing, keep groups
/// apart under collisions, and carry state across row groups.
#[test]
fn numeric_distinct_table_resizes_and_keeps_groups_apart() {
    let schema = Schema { columns: vec![
        ColumnDef { name: "v".into(), ty: ColumnType::Int32, flags: 0 },
        ColumnDef { name: "bucket".into(), ty: ColumnType::Int8, flags: 0 },
    ] };
    let dicts = vec![None, None];
    let mut w = Writer::new(schema, vec![], 500, &dicts);
    // runs of three equal values (the filter fires), and a 5 that keeps
    // returning to a group it already counted (only the table can catch it)
    let value = |i: usize| if i % 17 == 0 { 5 } else { (((i / 3) * 37) % 301) as i32 };
    let bucket = |i: usize| ((i / 91) % 11) as u8;
    let null = |i: usize| i % 53 == 0;

    let mut pairs: std::collections::HashSet<(u8, i32)> = std::collections::HashSet::new();
    let mut values: std::collections::HashSet<i32> = std::collections::HashSet::new();
    for chunk in 0..2usize {
        let rows: Vec<usize> = (chunk * 500..chunk * 500 + 500).collect();
        let vals: Vec<u8> = rows.iter().flat_map(|&i| value(i).to_le_bytes()).collect();
        let buckets: Vec<u8> = rows.iter().map(|&i| bucket(i)).collect();
        let mut validity = vec![0u8; 63];
        let mut nulls = 0u32;
        for (j, &i) in rows.iter().enumerate() {
            if null(i) {
                nulls += 1;
            } else {
                validity[j / 8] |= 1 << (j % 8);
                pairs.insert((bucket(i), value(i)));
                values.insert(value(i));
            }
        }
        w.write_group(500, &[
            ColumnChunk { data: SegmentData::Fixed(&vals), validity: Some(&validity), null_count: nulls },
            ColumnChunk { data: SegmentData::Fixed(&buckets), validity: None, null_count: 0 },
        ]);
    }
    let mut t = Table::open(w.finish()).unwrap();

    let mut per_bucket = [0usize; 11];
    for (b, _) in &pairs {
        per_bucket[*b as usize] += 1;
    }
    let want: Vec<Vec<String>> = (0..11)
        .map(|b| vec![b.to_string(), per_bucket[b].to_string()])
        .collect();
    assert!(pairs.len() > 64, "must outgrow the initial table: {}", pairs.len());
    assert_eq!(qt(&mut t, "select bucket, count(distinct v) from t group by bucket order by bucket"), want);
    assert_eq!(qt(&mut t, "select count(distinct v) from t"), vec![vec![values.len().to_string()]]);
}

/// Multi-column grouping end to end, checked against an independent
/// computation over the same arrays: packed keys with null lanes, the
/// GroupMap path past the dense budget, ORDER BY on aggregates, float
/// expressions and text keys, LIMIT/OFFSET, and an expression key through
/// the hash path.
#[test]
fn multi_column_grouping_matches_reference() {
    use std::collections::BTreeMap;
    let labels = ["ash", "birch", "cedar"];
    let (offsets, bytes) = {
        let mut offs = vec![0u32];
        let mut b = Vec::new();
        for l in labels {
            b.extend_from_slice(l.as_bytes());
            offs.push(b.len() as u32);
        }
        (offs, b)
    };
    let schema = Schema { columns: vec![
        ColumnDef { name: "label".into(), ty: ColumnType::Utf8, flags: flags::DICTIONARY | flags::CODES_U8 },
        ColumnDef { name: "bucket".into(), ty: ColumnType::Int8, flags: 0 },
        ColumnDef { name: "wide".into(), ty: ColumnType::Int32, flags: 0 },
        ColumnDef { name: "v".into(), ty: ColumnType::Float64, flags: 0 },
    ] };
    let dicts = vec![Some(DictData { offsets, bytes }), None, None, None];
    let mut w = Writer::new(schema, vec![], 40, &dicts);
    // 120 rows over three row groups; every 7th label is NULL; `wide` spans
    // 0..6_000_000 so wide × anything exceeds the dense-lane budget
    let n = 120usize;
    let label = |i: usize| if i % 7 == 0 { None } else { Some((i * 5 % 3) as u8) };
    let bucket = |i: usize| ((i * 11) % 4) as u8;
    let wide = |i: usize| if i % 3 == 0 { 0i32 } else { 6_000_000 };
    let value = |i: usize| (i % 9) as f64 * 1.5;
    for chunk in 0..3 {
        let rows: Vec<usize> = (chunk * 40..chunk * 40 + 40).collect();
        let codes: Vec<u8> = rows.iter().map(|&i| label(i).unwrap_or(0)).collect();
        let mut validity = vec![0u8; 5];
        let mut nulls = 0;
        for (j, &i) in rows.iter().enumerate() {
            if label(i).is_some() { validity[j / 8] |= 1 << (j % 8) } else { nulls += 1 }
        }
        let buckets: Vec<u8> = rows.iter().map(|&i| bucket(i)).collect();
        let wides: Vec<u8> = rows.iter().flat_map(|&i| wide(i).to_le_bytes()).collect();
        let vals: Vec<u8> = rows.iter().flat_map(|&i| value(i).to_le_bytes()).collect();
        w.write_group(40, &[
            ColumnChunk { data: SegmentData::Codes8(&codes), validity: Some(&validity), null_count: nulls },
            ColumnChunk { data: SegmentData::Fixed(&buckets), validity: None, null_count: 0 },
            ColumnChunk { data: SegmentData::Fixed(&wides), validity: None, null_count: 0 },
            ColumnChunk { data: SegmentData::Fixed(&vals), validity: None, null_count: 0 },
        ]);
    }
    let mut t = Table::open(w.finish()).unwrap();
    // how the engine renders a NULL key, and what coalesce(label, '') yields
    let text = |l: Option<u8>| l.map(|c| labels[c as usize].to_string()).unwrap_or("NULL".into());
    let coalesced = |l: Option<u8>| l.map(|c| labels[c as usize].to_string()).unwrap_or_default();

    // label × bucket: (count, sum) per key, in ORDER BY count desc, label, bucket
    let mut ref_lb: BTreeMap<(Option<u8>, u8), (i64, f64)> = BTreeMap::new();
    for i in 0..n {
        let e = ref_lb.entry((label(i), bucket(i))).or_default();
        e.0 += 1;
        e.1 += value(i);
    }
    let mut rows: Vec<(String, String, String, String)> = ref_lb
        .iter()
        .map(|((l, b), (c, s))| (text(*l), b.to_string(), c.to_string(), format!("{:.1}", (s / 2.0 * 10.0).round() / 10.0)))
        .collect();
    // NULL label sorts first ascending, so it goes first among ties
    rows.sort_by(|a, b| b.2.parse::<i64>().unwrap().cmp(&a.2.parse::<i64>().unwrap()).then_with(|| a.0.cmp(&b.0)).then_with(|| a.1.cmp(&b.1)));
    let want: Vec<Vec<String>> = rows.iter().map(|r| vec![r.0.clone(), r.1.clone(), r.2.clone(), r.3.clone()]).collect();
    let got = qt(&mut t, "select label, bucket, count(*) as n, round(sum(v)/2.0, 1) as h from t group by label, bucket order by n desc, label, bucket");
    assert_eq!(got, want);
    // LIMIT/OFFSET slice the same order
    assert_eq!(qt(&mut t, "select label, bucket, count(*) as n, round(sum(v)/2.0, 1) as h from t group by label, bucket order by n desc, label, bucket limit 3 offset 2"), want[2..5].to_vec());
    // ordering by the float expression alone, descending, ties by discovery order
    let mut by_h: Vec<Vec<String>> = want.clone();
    let first_seen = |l: &str, b: &str| (0..n).position(|i| text(label(i)) == l && bucket(i).to_string() == b).unwrap();
    by_h.sort_by(|a, b| b[3].parse::<f64>().unwrap().partial_cmp(&a[3].parse::<f64>().unwrap()).unwrap().then_with(|| first_seen(&a[0], &a[1]).cmp(&first_seen(&b[0], &b[1]))));
    assert_eq!(qt(&mut t, "select label, bucket, count(*) as n, round(sum(v)/2.0, 1) as h from t group by label, bucket order by h desc"), by_h);

    // wide × label: product exceeds the dense budget -> GroupMap on the packed code
    let mut ref_wl: BTreeMap<(i32, Option<u8>), i64> = BTreeMap::new();
    for i in 0..n {
        *ref_wl.entry((wide(i), label(i))).or_default() += 1;
    }
    let want: Vec<Vec<String>> = ref_wl.iter().map(|((w, l), c)| vec![w.to_string(), text(*l), c.to_string()]).collect();
    // wide asc, then the label with NULL last; code order = alphabetical here
    let want = { let mut w = want; w.sort_by_key(|r| (r[0].parse::<i64>().unwrap(), r[1] == "NULL")); w };
    assert_eq!(qt(&mut t, "select wide, label, count(*) as n from t group by wide, label order by wide, label"), want);

    // an expression key takes the hash path; its output still comes through the group table
    let mut ref_expr: BTreeMap<String, i64> = BTreeMap::new();
    for i in 0..n {
        *ref_expr.entry(format!("{}-{}", coalesced(label(i)), bucket(i) % 2)).or_default() += 1;
    }
    let mut want: Vec<Vec<String>> = ref_expr.iter().map(|(k, c)| vec![k.clone(), c.to_string()]).collect();
    want.sort_by(|a, b| b[1].parse::<i64>().unwrap().cmp(&a[1].parse::<i64>().unwrap()).then_with(|| a[0].cmp(&b[0])));
    assert_eq!(qt(&mut t, "select coalesce(label, '') || '-' || text(bucket % 2) as k, count(*) as n from t group by coalesce(label, '') || '-' || text(bucket % 2) order by n desc, k"), want);
}

/// Plain-text keys (no dictionary) group through the blob-hashing plan:
/// text × int with NULL text, a lone text key, two text keys, ordering by
/// the text key itself, and LIMIT — all against a reference over the arrays.
#[test]
fn text_key_grouping_matches_reference() {
    use std::collections::BTreeMap;
    let names = ["Tolk", "Amos", "Bear Creek", "Dolet Hills", "Tolk"]; // Tolk repeats on purpose
    let tags = ["x", "yy"];
    let schema = Schema { columns: vec![
        ColumnDef { name: "name".into(), ty: ColumnType::Utf8, flags: 0 },
        ColumnDef { name: "tag".into(), ty: ColumnType::Utf8, flags: 0 },
        ColumnDef { name: "bucket".into(), ty: ColumnType::Int8, flags: 0 },
        ColumnDef { name: "v".into(), ty: ColumnType::Float64, flags: 0 },
    ] };
    let dicts = vec![None, None, None, None];
    let mut w = Writer::new(schema, vec![], 50, &dicts);
    let n = 150usize;
    let name = |i: usize| if i % 11 == 0 { None } else { Some(names[(i * 7) % 5]) };
    let tag = |i: usize| tags[(i / 3) % 2];
    let bucket = |i: usize| ((i * 13) % 3) as u8;
    let value = |i: usize| (i % 5) as f64 + 0.25;
    for chunk in 0..3 {
        let rows: Vec<usize> = (chunk * 50..chunk * 50 + 50).collect();
        let text_col = |f: &dyn Fn(usize) -> Option<&'static str>| {
            let mut offs = vec![0u32];
            let mut bytes = Vec::new();
            let mut valid = vec![0u8; 7];
            let mut nulls = 0;
            for (j, &i) in rows.iter().enumerate() {
                match f(i) {
                    Some(t) => {
                        bytes.extend_from_slice(t.as_bytes());
                        valid[j / 8] |= 1 << (j % 8);
                    }
                    None => nulls += 1,
                }
                offs.push(bytes.len() as u32);
            }
            (offs, bytes, valid, nulls)
        };
        let (noffs, nbytes, nvalid, nnulls) = text_col(&name);
        let (toffs, tbytes, _, _) = text_col(&|i| Some(tag(i)));
        let buckets: Vec<u8> = rows.iter().map(|&i| bucket(i)).collect();
        let vals: Vec<u8> = rows.iter().flat_map(|&i| value(i).to_le_bytes()).collect();
        w.write_group(50, &[
            ColumnChunk { data: SegmentData::Utf8 { offsets: &noffs, bytes: &nbytes }, validity: Some(&nvalid), null_count: nnulls },
            ColumnChunk { data: SegmentData::Utf8 { offsets: &toffs, bytes: &tbytes }, validity: None, null_count: 0 },
            ColumnChunk { data: SegmentData::Fixed(&buckets), validity: None, null_count: 0 },
            ColumnChunk { data: SegmentData::Fixed(&vals), validity: None, null_count: 0 },
        ]);
    }
    let mut t = Table::open(w.finish()).unwrap();
    let show = |s: Option<&str>| s.map(str::to_string).unwrap_or("NULL".into());

    // name × bucket, ordered by count desc then key (NULL first)
    let mut ref_nb: BTreeMap<(Option<&str>, u8), (i64, f64)> = BTreeMap::new();
    for i in 0..n {
        let e = ref_nb.entry((name(i), bucket(i))).or_default();
        e.0 += 1;
        e.1 += value(i);
    }
    let mut want: Vec<Vec<String>> = ref_nb
        .iter()
        // qt renders floats to one decimal, so the reference does too
        .map(|((nm, b), (c, s))| vec![show(*nm), b.to_string(), c.to_string(), format!("{:.1}", s)])
        .collect();
    want.sort_by(|a, b| b[2].parse::<i64>().unwrap().cmp(&a[2].parse::<i64>().unwrap()).then_with(|| {
        // BTreeMap order (None first, then bytes) is the SQL order; recover it
        let key = |r: &Vec<String>| (r[0] != "NULL", r[0].clone(), r[1].clone());
        key(a).cmp(&key(b))
    }));
    assert_eq!(qt(&mut t, "select name, bucket, count(*) as c, round(sum(v), 2) as s from t group by name, bucket order by c desc, name, bucket"), want);
    assert_eq!(qt(&mut t, "select name, bucket, count(*) as c, round(sum(v), 2) as s from t group by name, bucket order by c desc, name, bucket limit 4 offset 3"), want[3..7].to_vec());

    // the text key alone, ordered by itself
    let mut ref_n: BTreeMap<Option<&str>, i64> = BTreeMap::new();
    for i in 0..n {
        *ref_n.entry(name(i)).or_default() += 1;
    }
    let mut want: Vec<Vec<String>> = ref_n.iter().map(|(nm, c)| vec![show(*nm), c.to_string()]).collect();
    want.rotate_left(1); // NULL last
    assert_eq!(qt(&mut t, "select name, count(*) as c from t group by name order by name"), want);

    // two text keys
    let mut ref_nt: BTreeMap<(Option<&str>, &str), i64> = BTreeMap::new();
    for i in 0..n {
        *ref_nt.entry((name(i), tag(i))).or_default() += 1;
    }
    let mut want: Vec<Vec<String>> = ref_nt.iter().map(|((nm, tg), c)| vec![show(*nm), tg.to_string(), c.to_string()]).collect();
    want.sort_by_key(|r| r[0] == "NULL"); // NULL last
    assert_eq!(qt(&mut t, "select name, tag, count(*) as c from t group by name, tag order by name, tag"), want);
    // and the same groups counted without selecting the keys
    let mut counts: Vec<String> = ref_nt.values().map(|c| c.to_string()).collect();
    counts.sort();
    let mut got: Vec<String> = qt(&mut t, "select count(*) as c from t group by name, tag").into_iter().map(|r| r[0].clone()).collect();
    got.sort();
    assert_eq!(got, counts);
}

/// WITH and FROM (subquery) materialize into the table's derived cache: the
/// results equal the unfolded query, chained CTEs see earlier ones, an
/// identical body is a cache hit, and a CTE may shadow the table's name.
#[cfg(feature = "write")]
#[test]
fn ctes_and_subqueries_materialize_and_cache() {
    let mut t = table();
    let folded = qt(&mut t, "select region, count(*) as n, sum(capacity) as cap from t group by region order by cap desc");
    let with = "with r as (select region, count(*) as n, sum(capacity) as cap from t group by region) \
                select region, n, cap from r order by cap desc";
    assert_eq!(qt(&mut t, with), folded);
    let (entries, bytes, hits, misses) = t.derived_stats();
    assert_eq!((entries, hits, misses), (1, 0, 1));
    assert!(bytes > 0);
    // same body, different whitespace: a hit, no new entry
    let with2 = "with   r as ( select region,  count(*) as n, sum(capacity) as cap from t group by region )\n select region, n, cap from r order by cap desc";
    assert_eq!(qt(&mut t, with2), folded);
    assert_eq!(t.derived_stats().0, 1);
    assert_eq!(t.derived_stats().2, 1, "second run hits the cache");
    // FROM (subquery) is an anonymous CTE; an outer aggregate over it
    assert_eq!(
        qt(&mut t, "select sum(n) as rows, count(*) as regions from (select region, count(*) as n from t group by region) x"),
        vec![vec!["10", "3"]]
    );
    // chained: the second CTE reads the first; the final query reads the second
    assert_eq!(
        qt(&mut t, "with a as (select region, year, capacity from t where year >= 2002), \
                    b as (select region, count(*) as n from a group by region) \
                    select region, n from b order by n desc, region"),
        vec![vec!["eu", "3"], vec!["asia", "2"], vec!["us", "1"]]
    );
    // a CTE named like the table shadows it for the outer query
    assert_eq!(qt(&mut t, "with t as (select year from t where year = 2004) select count(*) from t"), vec![vec!["2"]]);
    // types survive: a CTE's float sum is still a float, its count an int
    let mut r = run_query(&mut t, with).unwrap();
    r.ensure_rows();
    assert!(matches!(r.rows[0][1], Val::Int(_)));
    assert!(matches!(r.rows[0][2], Val::Float(_)));
    // a bad column inside a CTE body is reported (spans are whole-text)
    let Err(err) = run_query(&mut t, "with r as (select nope from t) select * from r") else {
        panic!("an unknown column inside a CTE body must be an error")
    };
    assert!(err.render("").contains("nope"), "{}", err.render(""));
}

#[test]
fn scalar_functions_and_expressions() {
    let rows = q("select upper(region) || '-' || text(year) as tag from t \
                  where like(region, 'e%') and year = 2000 order by 1");
    assert_eq!(rows, vec![vec!["EU-2000"], vec!["EU-2000"]]);
}

#[test]
fn limit_offset_and_empty_aggregate() {
    let rows = q("select year from t order by year desc, capacity desc limit 3 offset 1");
    assert_eq!(rows, vec![vec!["2004"], vec!["2003"], vec!["2003"]]);
    let rows = q("select count(*), sum(capacity) from t where year > 3000");
    assert_eq!(rows, vec![vec!["0", "NULL"]]); // empty aggregate: count 0, sum NULL
}

#[test]
fn expression_over_aggregates() {
    let rows = q("select sum(capacity) / count(capacity) as manual_avg from t where region = 'eu'");
    assert_eq!(rows, vec![vec!["5.6"]]); // 28/5
}

#[test]
fn division() {
    let rows = q("select 7 / 2, 7.0 / 2, 7 / 0, 7 // 2, -7 // 2, 7 // 0 from t limit 1");
    assert_eq!(rows, vec![vec!["3.5", "3.5", "inf", "3", "-3", "NULL"]]);
}

#[test]
fn minmax_pruning_skips_groups_and_keeps_results() {
    // year lives in [2000, 2004] in BOTH groups (no pruning there), but a
    // year > 9000 filter prunes everything
    let mut t = table();
    let mut r = facetful_engine::sql::run_query(&mut t, "select count(*) from t where year > 9000").unwrap();
    r.ensure_rows();
    assert_eq!(r.scanned_groups, 0);
    assert_eq!(r.total_groups, 2);
    match &r.rows[0][0] {
        Val::Int(0) => {}
        v => panic!("expected 0, got {v:?}"),
    }
    // equality inside the range scans, and answers match the unpruned truth
    let mut r = facetful_engine::sql::run_query(&mut t, "select count(*) from t where year = 2001").unwrap();
    r.ensure_rows();
    assert_eq!(r.scanned_groups, 2);
    match &r.rows[0][0] {
        Val::Int(2) => {}
        v => panic!("expected 2, got {v:?}"),
    }
}

#[test]
fn like_fast_paths_match_general_matcher() {
    // plain-text (non-dict) column exercising every LIKE shape
    let schema = facetful_engine::format::Schema {
        columns: vec![
            ColumnDef { name: "note".into(), ty: ColumnType::Utf8, flags: 0 },
            ColumnDef { name: "id".into(), ty: ColumnType::Int8, flags: 0 },
        ],
    };
    let notes = ["Solar plant operating", "coal RETIRED early", "wind permit review",
        "operations resumed", "solar expansion", "gas peaker", "SOLAR", ""];
    let (mut offs, mut bytes) = (vec![0u32], Vec::new());
    for n in &notes {
        bytes.extend_from_slice(n.as_bytes());
        offs.push(bytes.len() as u32);
    }
    let ids: Vec<u8> = (0..notes.len() as i8).map(|i| i as u8).collect();
    let mut w = Writer::new(schema, vec![], 8, &[None, None]);
    w.write_group(
        notes.len() as u32,
        &[
            ColumnChunk {
                data: SegmentData::Utf8 { offsets: &offs, bytes: &bytes },
                validity: None,
                null_count: 0,
            },
            ColumnChunk { data: SegmentData::Fixed(&ids), validity: None, null_count: 0 },
        ],
    );
    let file = w.finish();
    let mut t = Table::open(file).unwrap();

    let count = |t: &mut Table<Vec<u8>>, pat: &str| -> i64 {
        let mut r = facetful_engine::sql::run_query(
            t,
            &format!("select count(*) from t where note ilike '{pat}'"),
        )
        .unwrap();
        r.ensure_rows();
        match r.rows[0][0] {
            Val::Int(n) => n,
            _ => panic!(),
        }
    };
    assert_eq!(count(&mut t, "%solar%"), 3); // contains, case-insensitive
    assert_eq!(count(&mut t, "solar%"), 3);  // prefix: Solar plant…, solar expansion, SOLAR
    assert_eq!(count(&mut t, "%review"), 1); // suffix
    assert_eq!(count(&mut t, "solar"), 1);   // exact (SOLAR)
    assert_eq!(count(&mut t, "%oper_ting%"), 1); // general path: underscore wildcard
    assert_eq!(count(&mut t, "%"), 8);       // degenerate: matches everything incl empty
}

#[test]
fn text_scalar_batch() {
    let rows = q("select trim('  x  ') as a, ltrim('xxay', 'x') as b, rtrim('ayxx', 'x') as c, \
                  replace('banana', 'a', 'o') as d, replace('abc', '', 'z') as e, \
                  instr('hello', 'll') as f, instr('hello', 'z') as g \
                  from t limit 1");
    assert_eq!(rows, vec![vec!["x", "ay", "ay", "bonono", "abc", "3", "0"]]);
}

#[test]
fn numeric_scalar_batch() {
    let rows = q("select sign(0 - 5) as a, sign(0) as b, sign(3.2) as c, \
                  sqrt(9) as d, pow(2, 10) as e, ln(1) as f, exp(0) as g, \
                  pow(0 - 1, 0.5) as h, sqrt(null) as i \
                  from t limit 1");
    assert_eq!(
        rows,
        vec![vec!["-1", "0", "1", "3.0", "1024.0", "0.0", "1.0", "NaN", "NULL"]]
    );
}

#[test]
fn nullif_and_ifnull() {
    let rows = q("select nullif(1, 1) as a, nullif(2, 3) as b, \
                  ifnull(capacity, 0.0) as c, nullif(region, 'us') as d \
                  from t where year = 2004 and capacity is null");
    assert_eq!(rows, vec![vec!["NULL", "2", "0.0", "NULL"]]);
}

#[test]
fn median_and_stddev() {
    // capacity: [1,2,3,4,6,7,8,9,10] valid; NULL skipped
    let rows = q("select median(capacity) as m, stddev(capacity) as s from t");
    assert_eq!(rows, vec![vec!["6.0", "3.2"]]);
    let rows = q("select region, median(capacity) as m from t group by region order by region");
    assert_eq!(
        rows,
        vec![vec!["asia", "6.5"], vec!["eu", "6.0"], vec!["us", "4.5"]] // even counts average
    );
    // n < 2 -> NULL; two equal values -> 0
    let rows = q("select stddev(capacity) as a from t where capacity = 1");
    assert_eq!(rows, vec![vec!["NULL"]]);
    let rows = q("select stddev(year) as a from t where year = 2000");
    assert_eq!(rows, vec![vec!["0.0"]]);
}

#[test]
fn group_concat_orders_and_skips_nulls() {
    let rows = q("select group_concat(region) as g from t");
    assert_eq!(rows, vec![vec!["eu,us,eu,asia,us,eu,us,eu,asia,eu"]]);
    let rows =
        q("select region, group_concat(year, '-') as g from t group by region order by region");
    assert_eq!(
        rows,
        vec![
            vec!["asia", "2003-2003"],
            vec!["eu", "2000-2002-2000-2002-2004"],
            vec!["us", "2001-2004-2001"],
        ]
    );
    // NULL capacity contributes nothing (row 5 is us/NULL)
    let rows = q("select group_concat(capacity) as g from t where region = 'us'");
    assert_eq!(rows, vec![vec!["2.0,7.0"]]);
}

#[test]
fn group_concat_separator_must_be_literal() {
    let mut t = table();
    let Err(err) =
        facetful_engine::sql::run_query(&mut t, "select group_concat(region, year) from t")
    else {
        panic!("expected a bind error");
    };
    assert!(err.render("").contains("separator must be a text literal"), "{}", err.render(""));
}

// ---------------- temporal columns ----------------

/// 6 rows: d (Date, one null), ts (Timestamp), n (int)
fn temporal_table() -> Table<Vec<u8>> {
    use facetful_engine::format::compile::{compile, InCol};
    use facetful_engine::format::time::{days_from_civil, MS_PER_DAY};
    let d = |y, m, dd| days_from_civil(y, m, dd) as i32;
    let days = vec![d(2020, 1, 15), d(2020, 3, 1), d(2021, 12, 31), 0, d(2021, 1, 1), d(2020, 1, 15)];
    let valid = Some(vec![true, true, true, false, true, true]);
    let ts: Vec<i64> = days
        .iter()
        .enumerate()
        .map(|(i, &dd)| dd as i64 * MS_PER_DAY + (i as i64) * 3_661_000) // +1h1m1s steps
        .collect();
    let (bytes, _) = compile(
        &["d".into(), "ts".into(), "n".into()],
        vec![
            InCol::Date { v: days, valid },
            InCol::Timestamp { v: ts, valid: None },
            InCol::Int { v: vec![1, 2, 3, 4, 5, 6], valid: None },
        ],
        4, // two groups
    )
    .unwrap();
    Table::open(bytes).unwrap()
}

fn tq(sql: &str) -> Vec<Vec<String>> {
    let mut t = temporal_table();
    let mut r = run_query(&mut t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
    r.ensure_rows();
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Val::Null => "NULL".into(),
                    Val::Bool(b) => b.to_string(),
                    Val::Int(i) => i.to_string(),
                    Val::Float(f) => format!("{f:.1}"),
                    Val::Text(s) => s.to_string(),
                })
                .collect()
        })
        .collect()
}

#[test]
fn temporal_extraction_and_grouping() {
    let rows = tq("select year(d) as y, count(*) as c from t where d is not null \
                   group by year(d) order by y");
    assert_eq!(rows, vec![vec!["2020", "3"], vec!["2021", "2"]]);
    let rows = tq("select month(d), day(d) from t where n = 2");
    assert_eq!(rows, vec![vec!["3", "1"]]);
    // timestamp parts: row n=3 has ts offset 2h2m2s past midnight
    let rows = tq("select hour(ts), minute(ts), second(ts) from t where n = 3");
    assert_eq!(rows, vec![vec!["2", "2", "2"]]);
    // year() works on timestamps too
    let rows = tq("select count(*) from t where year(ts) = 2020");
    assert_eq!(rows, vec![vec!["3"]]);
}

#[test]
fn temporal_literals_compare_and_prune() {
    let rows = tq("select n from t where d >= date('2021-01-01') order by n");
    assert_eq!(rows, vec![vec!["3"], vec!["5"]]);
    let rows = tq("select n from t where d = date('2020-01-15') order by n");
    assert_eq!(rows, vec![vec!["1"], vec!["6"]]);
    // between sugar over dates
    let rows = tq("select count(*) from t where d between date('2020-01-01') and date('2020-12-31')");
    assert_eq!(rows, vec![vec!["3"]]);
    // null date excluded everywhere
    let rows = tq("select count(d), count(*) from t");
    assert_eq!(rows, vec![vec!["5", "6"]]);
}

#[test]
fn temporal_formatting_and_aggregates() {
    let rows = tq("select strftime('%Y-%m-%d', d) from t where n = 1");
    assert_eq!(rows, vec![vec!["2020-01-15"]]);
    let rows = tq("select strftime('%Y-%m-%d %H:%M:%S', ts) from t where n = 3");
    assert_eq!(rows, vec![vec!["2021-12-31 02:02:02"]]);
    // min/max keep temporal typing (Val stays Int; col ty checked below)
    let mut t = temporal_table();
    let r = run_query(&mut t, "select min(d) as lo, max(ts) as hi from t").unwrap();
    use facetful_engine::sql::binder::Ty;
    assert_eq!(r.col_types, vec![Ty::Date, Ty::Timestamp]);
    // year over an aggregate (grouped-context temporal dispatch)
    let rows = tq("select year(min(d)) from t");
    assert_eq!(rows, vec![vec!["2020"]]);
    // constructors from raw ints and text
    let rows = tq("select year(date(18276)), year(timestamp('2021-06-01 12:00')) from t limit 1");
    assert_eq!(rows, vec![vec!["2020", "2021"]]);
}

#[test]
fn temporal_type_errors() {
    let mut t = temporal_table();
    for (sql, needle) in [
        ("select year(n) from t", "needs a date or timestamp"),
        ("select hour(n) from t", "needs a"),
        ("select strftime(d, d) from t", "format as a literal"),
    ] {
        let Err(e) = run_query(&mut t, sql) else { panic!("expected error: {sql}") };
        assert!(e.render(sql).contains(needle), "{sql}: {}", e.render(sql));
    }
}

#[test]
fn select_star_expands_to_all_columns() {
    let mut t = table();
    let mut r = run_query(&mut t, "select * from t where year = 2004 order by region").unwrap();
    r.ensure_rows();
    assert_eq!(r.columns, vec!["region", "capacity", "year"]);
    assert_eq!(r.rows.len(), 2);
    // star combined with expressions, SQLite-style
    let mut r = run_query(&mut t, "select *, capacity * 2 as dbl from t where capacity = 10").unwrap();
    r.ensure_rows();
    assert_eq!(r.columns, vec!["region", "capacity", "year", "dbl"]);
    match &r.rows[0][3] {
        Val::Float(f) => assert_eq!(*f, 20.0),
        v => panic!("expected 20.0, got {v:?}"),
    }
    // star still respects GROUP BY validation
    let Err(err) = run_query(&mut t, "select * from t group by region") else {
        panic!("expected GROUP BY error");
    };
    assert!(err.render("").contains("GROUP BY"), "{}", err.render(""));
    // and stays illegal outside the select list
    let Err(err) = run_query(&mut t, "select count(*) from t where *") else {
        panic!("expected star-position error");
    };
    assert!(err.render("").contains("select list"), "{}", err.render(""));
}

#[test]
fn group_by_alias_and_exponent_literal() {
    // GROUP BY through a select alias, filter written with an exponent literal
    let rows = q("select upper(region) as r, count(*) as n from t where capacity < 1e2 group by r order by r");
    let plain = q("select upper(region) as r, count(*) as n from t where capacity < 100 group by upper(region) order by r");
    assert_eq!(rows, plain);
    assert_eq!(rows[0][0], "ASIA");
}

// ---------------- mask cache ----------------

/// 10 rows over 2 groups with a plain (non-dict) text column and a null.
///  notes: "coal plant" | "Gas turbine" | "COAL and gas" | NULL | "wind farm"
///         "Coastal wind" | "coal" | "solar" | "gas coal" | "hydro"
///  year: 2000..2004 in each group
fn notes_table() -> Table<Vec<u8>> {
    let schema = Schema {
        columns: vec![
            ColumnDef { name: "notes".into(), ty: ColumnType::Utf8, flags: 0 },
            ColumnDef { name: "year".into(), ty: ColumnType::Int16, flags: 0 },
        ],
    };
    let mut w = Writer::new(schema, vec![], 5, &[None, None]);
    let groups: [(&[&str], Option<(&[u8], u32)>); 2] = [
        (&["coal plant", "Gas turbine", "COAL and gas", "", "wind farm"], Some((&[0b0001_0111], 1))),
        (&["Coastal wind", "coal", "solar", "gas coal", "hydro"], None),
    ];
    for (strs, validity) in groups {
        let mut offs = vec![0u32];
        let mut bytes = Vec::new();
        for s in strs {
            bytes.extend_from_slice(s.as_bytes());
            offs.push(bytes.len() as u32);
        }
        let years: Vec<u8> = (2000i16..2005).flat_map(|y| y.to_le_bytes()).collect();
        w.write_group(
            5,
            &[
                ColumnChunk {
                    data: SegmentData::Utf8 { offsets: &offs, bytes: &bytes },
                    validity: validity.map(|(v, _)| v),
                    null_count: validity.map(|(_, n)| n).unwrap_or(0),
                },
                ColumnChunk { data: SegmentData::Fixed(&years), validity: None, null_count: 0 },
            ],
        );
    }
    Table::open(w.finish()).unwrap()
}

fn qt(t: &mut Table<Vec<u8>>, sql: &str) -> Vec<Vec<String>> {
    let mut r = run_query(t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
    r.ensure_rows();
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Val::Null => "NULL".into(),
                    Val::Bool(b) => b.to_string(),
                    Val::Int(i) => i.to_string(),
                    Val::Float(f) => format!("{f:.1}"),
                    Val::Text(s) => s.to_string(),
                })
                .collect()
        })
        .collect()
}

#[test]
fn mask_cache_hits_on_repeat_and_composes_per_conjunct() {
    let mut t = notes_table();
    let sql = "select count(*) from t where notes ilike '%coal%' and year > 2000";
    assert_eq!(qt(&mut t, sql), vec![vec!["3"]]); // COAL and gas, coal, gas coal
    let (hits0, misses0) = (t.masks().hits, t.masks().misses);
    assert_eq!((hits0, misses0), (0, 4), "2 conjuncts x 2 groups, all misses");
    assert_eq!(t.masks().stats().0, 2);

    // identical filter: every conjunct/group is a hit, no filter columns touched
    assert_eq!(qt(&mut t, sql), vec![vec!["3"]]);
    assert_eq!((t.masks().hits, t.masks().misses), (4, 4));

    // reordered conjuncts + one new: the shared ones hit, only `year < 2004` misses
    let sql2 = "select count(*) from t where year > 2000 and year < 2004 and notes ilike '%coal%'";
    assert_eq!(qt(&mut t, sql2), vec![vec!["3"]]); // coal (2001), COAL and gas (2002), gas coal (2003)
    assert_eq!((t.masks().hits, t.masks().misses), (8, 6));
    assert_eq!(t.masks().stats().0, 3);
}

#[test]
fn mask_cache_like_narrowing_matches_full_scan() {
    let mut t = notes_table();
    // prefix chain as typed: co -> coa -> coal; each narrows through the last.
    // Compared against a cold table per needle (a plain blob scan).
    for needle in ["co", "coa", "coal", "COAL"] {
        let mut fresh = notes_table();
        let sql = format!("select year from t where notes ilike '%{needle}%' order by year, notes");
        assert_eq!(qt(&mut t, &sql), qt(&mut fresh, &sql), "{needle}");
    }
    // 'co' scanned; 'coa' and 'coal' narrowed (2 groups each); 'COAL' binds to
    // the same lowercase needle and hits the cache outright
    assert_eq!(t.masks().narrowed, 4);
    assert_eq!(qt(&mut t, "select count(*) from t where notes ilike '%coal%'"), vec![vec!["4"]]);
    // null note never matches on either path
    assert_eq!(qt(&mut t, "select count(*) from t where notes ilike '%%'"), vec![vec!["9"]]);
    // NOT LIKE is its own conjunct: nulls excluded, not the complement of a mask
    assert_eq!(qt(&mut t, "select count(*) from t where notes not ilike '%coal%'"), vec![vec!["5"]]);
}

#[test]
fn mask_cache_survives_eviction() {
    let mut t = notes_table();
    t.masks().set_budget(1); // one 1-byte bitmap at a time
    for _ in 0..2 {
        assert_eq!(qt(&mut t, "select count(*) from t where notes ilike '%gas%' and year > 2000"), vec![vec!["3"]]);
        assert_eq!(qt(&mut t, "select count(*) from t where year > 2000"), vec![vec!["8"]]);
    }
    assert!(t.masks().stats().1 <= 1, "budget respected: {:?}", t.masks().stats());
}

/// One dictionary column `s`, one row group per `groups` entry.
fn dict_table(dict: &[&str], groups: &[&[u8]]) -> Table<Vec<u8>> {
    let schema = Schema {
        columns: vec![ColumnDef { name: "s".into(), ty: ColumnType::Utf8, flags: flags::DICTIONARY | flags::CODES_U8 }],
    };
    let mut offs = vec![0u32];
    let mut bytes = Vec::new();
    for s in dict {
        bytes.extend_from_slice(s.as_bytes());
        offs.push(bytes.len() as u32);
    }
    let mut w = Writer::new(schema, vec![], groups[0].len() as u32, &[Some(DictData { offsets: offs, bytes })]);
    for codes in groups {
        w.write_group(codes.len() as u32, &[ColumnChunk { data: SegmentData::Codes8(codes), validity: None, null_count: 0 }]);
    }
    Table::open(w.finish()).unwrap()
}

fn count(t: &mut Table<Vec<u8>>, sql: &str) -> i64 {
    let mut r = run_query(t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
    r.ensure_rows();
    match r.rows[0][0] {
        Val::Int(n) => n,
        ref v => panic!("{v:?}"),
    }
}

#[test]
fn dictionary_like_tables_are_per_dictionary_and_pattern() {
    // the truth table is built once per (dictionary, pattern) and reused across
    // row groups and queries — never across dictionaries or patterns
    let mut a = dict_table(&["Solar Farm", "Wind", "Coal"], &[&[0, 1, 2], &[0, 0, 1], &[2, 2, 0]]);
    let mut b = dict_table(&["Wind", "Solar Park", "Hydro"], &[&[0, 1, 2], &[1, 1, 1]]);
    for _ in 0..2 {
        assert_eq!(count(&mut a, "select count(*) from t where s ilike '%solar%'"), 4);
        assert_eq!(count(&mut b, "select count(*) from t where s ilike '%solar%'"), 4);
        assert_eq!(count(&mut a, "select count(*) from t where s ilike 'wind'"), 2);
        assert_eq!(count(&mut b, "select count(*) from t where s ilike 'wind'"), 1);
        assert_eq!(count(&mut a, "select count(*) from t where s ilike '%SOLAR%' or s ilike 'c%'"), 7);
    }
    // a table dropped and another opened in its place: no stale table served
    drop(a);
    let mut c = dict_table(&["Coal", "Solar Farm", "Wind"], &[&[0, 0, 0]]);
    assert_eq!(count(&mut c, "select count(*) from t where s ilike '%solar%'"), 0);
    assert_eq!(count(&mut c, "select count(*) from t where s ilike 'c%'"), 3);
}

/// The same strings as a dictionary column `d` and a plain column `p`, split
/// over two row groups — LIKE takes different paths over each.
fn text_table(strs: &[&str]) -> Table<Vec<u8>> {
    let schema = Schema {
        columns: vec![
            ColumnDef { name: "d".into(), ty: ColumnType::Utf8, flags: flags::DICTIONARY | flags::CODES_U8 },
            ColumnDef { name: "p".into(), ty: ColumnType::Utf8, flags: 0 },
        ],
    };
    let pack = |ss: &[&str]| {
        let mut offs = vec![0u32];
        let mut bytes = Vec::new();
        for s in ss {
            bytes.extend_from_slice(s.as_bytes());
            offs.push(bytes.len() as u32);
        }
        (offs, bytes)
    };
    let (doffs, dbytes) = pack(strs);
    let half = strs.len().div_ceil(2);
    let mut w = Writer::new(schema, vec![], half as u32, &[Some(DictData { offsets: doffs, bytes: dbytes }), None]);
    for (g, part) in strs.chunks(half).enumerate() {
        let codes: Vec<u8> = (0..part.len()).map(|i| (g * half + i) as u8).collect();
        let (po, pb) = pack(part);
        w.write_group(part.len() as u32, &[
            ColumnChunk { data: SegmentData::Codes8(&codes), validity: None, null_count: 0 },
            ColumnChunk { data: SegmentData::Utf8 { offsets: &po, bytes: &pb }, validity: None, null_count: 0 },
        ]);
    }
    Table::open(w.finish()).unwrap()
}

#[test]
fn ilike_folds_unicode_case() {
    let strs = ["São Paulo", "SAO PAULO", "École Énergie", "école énergie", "München", "MUNCHEN", "Zürich", "\u{212A}elvin", "ΑΘΉΝΑ", "Αθήνα"];
    let mut t = text_table(&strs);
    let hits = |t: &mut Table<Vec<u8>>, col: &str, cond: &str| -> Vec<String> {
        let sql = format!("select {col} from t where {col} {cond} order by {col}");
        let mut r = run_query(t, &sql).unwrap_or_else(|d| panic!("{}", d.render(&sql)));
        r.ensure_rows();
        r.rows.iter().map(|row| match &row[0] { Val::Text(s) => s.to_string(), v => panic!("{v:?}") }).collect()
    };
    let cases: &[(&str, &[&str])] = &[
        ("ilike '%sao%'", &["SAO PAULO"]),                         // ASCII folds; ã is not a
        ("ilike '%SÃO%'", &["São Paulo"]),                         // non-ASCII letters fold now
        ("ilike '%são%'", &["São Paulo"]),
        ("ilike 'ÉCOLE%'", &["École Énergie", "école énergie"]),   // prefix
        ("ilike '%ÉNERGIE'", &["École Énergie", "école énergie"]), // suffix
        ("ilike 'MÜNCHEN'", &["München"]),                         // exact
        ("ilike '%unch%'", &["MUNCHEN"]),                          // no accent folding
        ("ilike 'm_nchen'", &["MUNCHEN", "München"]),              // general matcher: _ is one character
        ("ilike '_COLE %'", &["École Énergie", "école énergie"]),
        ("ilike 'z_r%'", &["Zürich"]),
        ("ilike '%kelvin%'", &["\u{212A}elvin"]),                    // the Kelvin sign is a K, as to DuckDB
        ("ilike '%\u{212A}elvin%'", &["\u{212A}elvin"]),
        ("like '%SÃO%'", &[]),                                    // LIKE minds case
        ("like '%São%'", &["São Paulo"]),
        ("like 'm_nchen'", &[]),
        ("like 'M_nchen'", &["München"]),
        ("not ilike '%A%'", &["École Énergie", "école énergie", "München", "MUNCHEN", "Zürich", "\u{212A}elvin", "ΑΘΉΝΑ", "Αθήνα"]),
        ("ilike '%θήν%'", &["ΑΘΉΝΑ", "Αθήνα"]),                   // no ASCII in the needle at all
        ("ilike 'αθήνα'", &["ΑΘΉΝΑ", "Αθήνα"]),
        ("ilike 'k%'", &["\u{212A}elvin"]),
    ];
    for col in ["d", "p"] {
        for (cond, want) in cases {
            let mut want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            want.sort();
            let mut got = hits(&mut t, col, cond);
            got.sort();
            assert_eq!(got, want, "{col} {cond}");
        }
    }
    // the function spelling, and case variants of one pattern served from one mask
    assert_eq!(count(&mut t, "select count(*) from t where ilike(p, 'münchen')"), 1);
    assert_eq!(count(&mut t, "select count(*) from t where p ilike '%ÜRICH'"), 1);
    assert_eq!(count(&mut t, "select count(*) from t where p ilike '%ürich'"), 1);
}

#[test]
fn cached_conjuncts_skip_groups_they_empty() {
    // every conjunct cached: groups whose ANDed masks keep nothing are skipped
    // on the packed words — including a group where each mask alone keeps rows
    let dict = ["Wind", "Coal", "Wood", "Solar"];
    let mut t = dict_table(&dict, &[&[0, 1, 1], &[2, 2, 1], &[3, 3, 3], &[0, 3, 2]]);
    let groups = |t: &mut Table<Vec<u8>>, sql: &str| -> Vec<(String, i64)> {
        let mut r = run_query(t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
        r.ensure_rows();
        r.rows.iter().map(|row| match (&row[0], &row[1]) {
            (Val::Text(s), Val::Int(n)) => (s.to_string(), *n),
            v => panic!("{v:?}"),
        }).collect()
    };
    let cases: &[(&str, i64)] = &[
        ("s ilike 'w%'", 5),                    // Wind, Wood: groups 0, 1, 3
        ("s ilike '%nd'", 2),                   // Wind: groups 0, 3
        ("s ilike 'w%' and s ilike '%nd'", 2),   // group 1 keeps rows for 'w%' alone, none ANDed
        ("s = 'Coal' and s ilike 'w%'", 0),     // empty in every group
    ];
    for round in ["building masks", "cached masks"] {
        for (w, n) in cases {
            assert_eq!(count(&mut t, &format!("select count(*) from t where {w}")), *n, "{round}: {w}");
            let g = groups(&mut t, &format!("select s, count(*) from t where {w} group by s order by s"));
            assert_eq!(g.iter().map(|(_, c)| c).sum::<i64>(), *n, "{round}: {w} grouped {g:?}");
        }
        // the fused batch reads the same masks (an empty group mask is "no rows")
        let sqls: Vec<String> = cases.iter().map(|(w, _)| format!("select s, count(*) from t where {w} group by s")).collect();
        let refs: Vec<&str> = sqls.iter().map(|s| s.as_str()).collect();
        for ((sql, res), (_, n)) in refs.iter().zip(run_batch(&mut t, &refs)).zip(cases) {
            let mut r = res.unwrap_or_else(|d| panic!("{}", d.render(sql)));
            r.ensure_rows();
            let total: i64 = r.rows.iter().map(|row| match row[1] { Val::Int(c) => c, ref v => panic!("{v:?}") }).sum();
            assert_eq!(total, *n, "{round}: batch {sql}");
        }
    }
}

/// date() of a date and timestamp() of a timestamp are the value itself
/// (a date facet groups by date(column)); date() of a timestamp still
/// truncates.
#[test]
fn date_of_a_date_is_the_date() {
    let by_fn = tq("select date(d) as v, count(*) as c from t where date(d) is not null group by date(d) order by c desc, v");
    let by_col = tq("select d as v, count(*) as c from t where d is not null group by d order by c desc, v");
    assert_eq!(by_fn, by_col);
    assert_eq!(tq("select count(*) from t where date(d) = d"), vec![vec!["5"]]);
    assert_eq!(tq("select count(*) from t where timestamp(ts) = ts"), vec![vec!["6"]]);
    assert_eq!(tq("select count(*) from t where date(ts) = d"), vec![vec!["5"]]);
    assert_eq!(tq("select count(*) from t where timestamp(d) = ts"), vec![vec!["1"]]);
}

#[test]
fn scalar_num_grouping_and_computed_buckets_preserve_nulls() {
    // computed integer bucket (count_only fused) and with sum
    assert_eq!(
        q("select (year // 2) * 2 as b, count(*) as n from t group by (year // 2) * 2 order by b"),
        vec![vec!["2000", "4"], vec!["2002", "4"], vec!["2004", "2"]]
    );
    assert_eq!(
        q("select (year // 2) * 2 as b, count(*) as n, sum(capacity) as s from t group by (year // 2) * 2 order by b"),
        vec![
            vec!["2000", "4", "16.0"],
            vec!["2002", "4", "24.0"],
            vec!["2004", "2", "10.0"],
        ]
    );
    // computed float bucket with NULL input -> NULL group kept
    assert_eq!(
        q("select floor(capacity / 5) * 5 as b, count(*) as n from t group by floor(capacity / 5) * 5 order by b"),
        vec![
            vec!["0.0", "4"],
            vec!["5.0", "4"],
            vec!["10.0", "1"],
            vec!["NULL", "1"],
        ]
    );
    // bare float column grouping with NULL
    assert_eq!(
        q("select capacity, count(*) as n from t where capacity is null or capacity >= 8 group by capacity order by capacity"),
        vec![
            vec!["8.0", "1"],
            vec!["9.0", "1"],
            vec!["10.0", "1"],
            vec!["NULL", "1"],
        ]
    );
    // boolean expression grouping with NULL
    assert_eq!(
        q("select capacity >= 5 as big, count(*) as n from t group by capacity >= 5 order by big"),
        vec![vec!["false", "4"], vec!["true", "5"], vec!["NULL", "1"]]
    );
    // multi-key computed expression (scratch Vec lookup)
    assert_eq!(
        q("select region, (year // 2) * 2 as b, count(*) as n from t group by region, (year // 2) * 2 order by region, b"),
        vec![
            vec!["asia", "2002", "2"],
            vec!["eu", "2000", "2"],
            vec!["eu", "2002", "2"],
            vec!["eu", "2004", "1"],
            vec!["us", "2000", "2"],
            vec!["us", "2004", "1"],
        ]
    );
}

#[test]
fn dict_scalar_dedup_handles_collisions_and_nulls() {
    // "Coal" and "coal" collapse under lower(); downstream '=' and IN must match both
    let mut t = text_table(&["Coal", "coal", "WIND", "Wind", "solar"]);
    assert_eq!(count(&mut t, "select count(*) from t where lower(d) = 'coal'"), 2);
    assert_eq!(count(&mut t, "select count(*) from t where lower(d) in ('coal', 'wind')"), 4);
    assert_eq!(count(&mut t, "select count(*) from t where upper(d) = 'SOLAR'"), 1);
    assert_eq!(count(&mut t, "select count(*) from t where length(d) = 4"), 4);
    // nullif turns matching dict entries into NULL
    assert_eq!(count(&mut t, "select count(*) from t where nullif(d, 'Coal') is null"), 1);
    assert_eq!(count(&mut t, "select count(*) from t where nullif(d, 'Coal') = 'coal'"), 1);

    // nullable dict column: nullif('Coal', d) must keep 'Coal' where d IS NULL
    let schema = Schema {
        columns: vec![ColumnDef {
            name: "d".into(),
            ty: ColumnType::Utf8,
            flags: flags::DICTIONARY | flags::CODES_U8,
        }],
    };
    let mut w = Writer::new(
        schema,
        vec![],
        10,
        &[Some(DictData { offsets: vec![0, 4, 8], bytes: b"CoalWind".to_vec() })],
    );
    // rows: [Some("Coal"), None, Some("Wind"), None]
    w.write_group(
        4,
        &[ColumnChunk { data: SegmentData::Codes8(&[0, 0, 1, 0]), validity: Some(&[0b0101]), null_count: 2 }],
    );
    let mut tn = Table::open(w.finish()).unwrap();
    assert_eq!(count(&mut tn, "select count(*) from t where nullif('Coal', d) = 'Coal'"), 3);
    assert_eq!(count(&mut tn, "select count(*) from t where nullif('Coal', d) is null"), 1);
    assert_eq!(count(&mut tn, "select count(*) from t where nullif('Other', d) = 'Other'"), 4);
    assert_eq!(count(&mut tn, "select count(*) from t where nullif(d, 'Coal') is null"), 3);
    assert_eq!(count(&mut tn, "select count(*) from t where nullif(d, 'Coal') = 'Wind'"), 1);
}

#[test]
fn topk_text_and_dict_orders_with_ties_and_nulls() {
    // plain text primary sort, tiebreaks, dict sort, LIMIT 0
    let mut t = text_table(&["delta", "alpha", "charlie", "bravo", "alpha", "echo"]);
    let strs = |t: &mut Table<Vec<u8>>, sql: &str| -> Vec<String> {
        let mut r = run_query(t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
        r.ensure_rows();
        r.rows.iter().map(|row| match &row[0] { Val::Text(s) => s.to_string(), v => panic!("{v:?}") }).collect()
    };
    assert_eq!(strs(&mut t, "select p from t order by p asc limit 3"), vec!["alpha", "alpha", "bravo"]);
    assert_eq!(strs(&mut t, "select p from t order by p desc limit 2"), vec!["echo", "delta"]);
    assert_eq!(strs(&mut t, "select d from t order by d asc limit 3"), vec!["alpha", "alpha", "bravo"]);
    assert_eq!(strs(&mut t, "select d from t order by d desc limit 2"), vec!["echo", "delta"]);
    assert!(strs(&mut t, "select p from t order by p asc limit 0").is_empty());
    // full sort on dict column (uses dict_ranks)
    assert_eq!(
        strs(&mut t, "select d from t order by d desc"),
        vec!["echo", "delta", "charlie", "bravo", "alpha", "alpha"]
    );
    // plain-text GROUP BY with count_only fused + single-arena move
    let mut r = run_query(&mut t, "select p, count(*) as n from t group by p").unwrap();
    r.ensure_rows();
    let mut pairs: Vec<(String, i64)> = r
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (Val::Text(s), Val::Int(n)) => (s.to_string(), *n),
            v => panic!("{v:?}"),
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("alpha".into(), 2),
            ("bravo".into(), 1),
            ("charlie".into(), 1),
            ("delta".into(), 1),
            ("echo".into(), 1),
        ]
    );
}

#[test]
fn fast_filters_case_and_const_div_edge_cases() {
    // BETWEEN: normal, inverted (empty), out-of-range, float with NULL
    assert_eq!(q("select count(*) from t where year between 2001 and 2003"), vec![vec!["6"]]);
    assert_eq!(q("select count(*) from t where year between 2003 and 2001"), vec![vec!["0"]]);
    assert_eq!(q("select count(*) from t where year between 3000 and 4000"), vec![vec!["0"]]);
    assert_eq!(q("select count(*) from t where capacity between 2.0 and 8.0"), vec![vec!["6"]]);
    // Numeric IN (with and without NULLs)
    assert_eq!(q("select count(*) from t where year in (2000, 2002, 2099)"), vec![vec!["4"]]);
    assert_eq!(q("select count(*) from t where capacity in (2.0, 7.0)"), vec![vec!["2"]]);
    assert_eq!(q("select count(*) from t where year not in (2000, null)"), vec![vec!["0"]]);
    // CASE: 2-arg without ELSE, int const branches with nullable condition
    assert_eq!(
        q("select sum(case when capacity > 5 then 1 else 0 end), sum(case when region = 'eu' then capacity end) from t"),
        vec![vec!["5", "28.0"]]
    );
    // a whole number over zero is NULL; `/` is a float's, and infinite
    assert_eq!(q("select count(year // 0), count(year % 0), count(year / 0) from t"), vec![vec!["0", "0", "10"]]);
}

#[test]
fn dict_scalar_65536_entries_and_small_groups() {
    // Full 65,536-entry u16 dictionary: entry 65,535 must never collide with a NULL sentinel.
    let schema = Schema {
        columns: vec![ColumnDef {
            name: "d".into(),
            ty: ColumnType::Utf8,
            flags: flags::DICTIONARY,
        }],
    };
    let n = 65_536usize;
    let mut doff = Vec::with_capacity(n + 1);
    doff.push(0u32);
    let mut dbytes = Vec::with_capacity(n * 6);
    for i in 0..n {
        use std::io::Write;
        write!(&mut dbytes, "v{i:05}").unwrap();
        doff.push(dbytes.len() as u32);
    }
    let mut w = Writer::new(schema, vec![], n as u32, &[Some(DictData { offsets: doff, bytes: dbytes })]);
    let codes: Vec<u16> = (0..n).map(|i| i as u16).collect();
    w.write_group(
        n as u32,
        &[ColumnChunk { data: SegmentData::Codes16(&codes), validity: None, null_count: 0 }],
    );
    let mut t = Table::open(w.finish()).unwrap();
    // Bijective: all 65,536 entries survive, including index 65,535
    assert_eq!(count(&mut t, "select count(upper(d)) from t"), 65_536);
    assert_eq!(count(&mut t, "select count(*) from t where upper(d) = 'V65535'"), 1);
    // Remapped with a NULL: 65,535 non-null entries, and index 65,535 stays non-null
    assert_eq!(count(&mut t, "select count(nullif(d, 'v00000')) from t"), 65_535);
    assert_eq!(count(&mut t, "select count(*) from t where nullif(d, 'v00000') = 'v65535'"), 1);

    // Reverse-sorted dict top-k across multiple flushes (exercises dict_cutoff ASC/DESC)
    let mut r = run_query(&mut t, "select d from t order by d desc limit 3").unwrap();
    r.ensure_rows();
    let top_desc: Vec<String> = r.rows.iter().map(|row| match &row[0] { Val::Text(s) => s.to_string(), v => panic!("{v:?}") }).collect();
    assert_eq!(top_desc, vec!["v65535", "v65534", "v65533"]);

    // Small group where dlen > rows bypasses eval_dict_scalar cleanly
    let mut small = dict_table(&["Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Zeta"], &[&[0, 1], &[2, 3]]);
    assert_eq!(count(&mut small, "select count(*) from t where lower(s) = 'gamma'"), 1);
}

#[test]
fn topk_plain_text_under_tiny_cache_and_reverse_dict_order() {
    // Plain-text Top-K with tiny segment cache (forces the non-resident single-load path)
    // and multiple flushes (reverse-ordered input).
    let strs: Vec<String> = (0..120).rev().map(|i| format!("row_{i:04}")).collect();
    let refs: Vec<&str> = strs.iter().map(|s| s.as_str()).collect();
    let schema = Schema {
        columns: vec![
            ColumnDef { name: "d".into(), ty: ColumnType::Utf8, flags: flags::DICTIONARY | flags::CODES_U8 },
            ColumnDef { name: "p".into(), ty: ColumnType::Utf8, flags: 0 },
        ],
    };
    let pack = |xs: &[&str]| {
        let mut offs = vec![0u32];
        let mut bytes = Vec::new();
        for s in xs {
            bytes.extend_from_slice(s.as_bytes());
            offs.push(bytes.len() as u32);
        }
        (offs, bytes)
    };
    let (doffs, dbytes) = pack(&refs);
    let mut w = Writer::new(schema, vec![], 40, &[Some(DictData { offsets: doffs, bytes: dbytes }), None]);
    for (g, part) in refs.chunks(40).enumerate() {
        let codes: Vec<u8> = (0..part.len()).map(|i| (g * 40 + i) as u8).collect();
        let (po, pb) = pack(part);
        w.write_group(part.len() as u32, &[
            ColumnChunk { data: SegmentData::Codes8(&codes), validity: None, null_count: 0 },
            ColumnChunk { data: SegmentData::Utf8 { offsets: &po, bytes: &pb }, validity: None, null_count: 0 },
        ]);
    }
    let img = w.finish();
    // Positional ReadAt wrapper with tiny cache budget (forces non-resident fallback)
    struct SliceAt(Vec<u8>);
    impl facetful_engine::format::read::ReadAt for SliceAt {
        fn len(&self) -> u64 { self.0.len() as u64 }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<(), facetful_engine::format::FormatError> {
            let s = off as usize;
            buf.copy_from_slice(&self.0[s..s + buf.len()]);
            Ok(())
        }
    }
    let mut t = Table::open(SliceAt(img)).unwrap();
    t.set_cache_budget(16);
    let run_s = |t: &mut Table<SliceAt>, sql: &str| -> Vec<String> {
        let mut r = run_query(t, sql).unwrap();
        r.ensure_rows();
        r.rows.iter().map(|row| match &row[0] { Val::Text(s) => s.to_string(), v => panic!("{v:?}") }).collect()
    };
    assert_eq!(run_s(&mut t, "select p from t order by p asc limit 5"), vec!["row_0000", "row_0001", "row_0002", "row_0003", "row_0004"]);
    assert_eq!(run_s(&mut t, "select p from t order by p desc limit 3"), vec!["row_0119", "row_0118", "row_0117"]);
    assert_eq!(run_s(&mut t, "select d from t order by d asc limit 5"), vec!["row_0000", "row_0001", "row_0002", "row_0003", "row_0004"]);
    assert_eq!(run_s(&mut t, "select d from t order by d desc limit 3"), vec!["row_0119", "row_0118", "row_0117"]);
}
