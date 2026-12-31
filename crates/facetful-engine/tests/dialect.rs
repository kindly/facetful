//! The dialect, which is DuckDB's: parameters, literals beside other types, rowid, LIKE … ESCAPE, GLOB, typeof, NULLS
//! FIRST/LAST, dates written as text and 'now', and the flattening of a
//! filtering FROM subquery into the outer query.

use facetful_engine::format::write::{ColumnChunk, DictData, SegmentData, Writer};
use facetful_engine::format::{flags, ColumnDef, ColumnType, Schema};
use facetful_engine::sql::exec::Val;
use facetful_engine::sql::{bind_params, run_query};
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


fn col(sql: &str) -> Vec<String> {
    q(sql).into_iter().map(|r| r.join(",")).collect()
}

fn n(where_: &str) -> String {
    q(&format!("select count(*) from t where {where_}"))[0][0].clone()
}

#[test]
fn parameters_become_literals() {
    let sql = "select count(*) from t where region = :r and year > ? and year > ?1";
    let bound = bind_params(sql, &[("r", "'eu'"), ("1", "2001")]).unwrap();
    assert_eq!(bound, "select count(*) from t where region = 'eu' and year > 2001 and year > 2001");
    assert_eq!(q(&bound)[0][0], "3");
    // a value that is not one literal never reaches the query
    assert!(bind_params("select :x from t", &[("x", "1) or (1")]).is_err());
    assert!(bind_params("select :x from t", &[]).unwrap_err().message.contains("no value"));
    assert_eq!(bind_params("select ':x', \":x\" from t -- :x", &[]).unwrap(), "select ':x', \":x\" from t -- :x");
    assert_eq!(bind_params("select @a + $b - ? from t", &[("a", "1"), ("b", "(-2)"), ("1", "3.5")]).unwrap(), "select 1 + (-2) - 3.5 from t");
}

#[test]
fn rowid_is_the_position() {
    assert_eq!(col("select rowid from t where region = 'asia'"), ["3", "8"]);
    assert_eq!(col("select rowid from t where rowid > 5 order by rowid desc limit 2"), ["9", "8"]);
    assert_eq!(col("select rowid, year from t where rowid = 5"), ["5,2000"]);
    assert_eq!(col("select rowid + 1 from t where rowid between 5 and 6"), ["6", "7"]);
}

#[test]
fn literals_take_the_type_they_are_compared_with() {
    assert_eq!(n("year = '2001'"), "2");
    assert_eq!(n("'2001' = year"), "2");
    assert_eq!(n("capacity > '5'"), "5");
    assert_eq!(n("year in ('2000', 2001)"), "4");
    assert_eq!(n("capacity between '3' and '9.5'"), "6");
    // text that is no number, or a number beside text: DuckDB's to judge
    for w in ["capacity = 'x'", "'x' > capacity", "year in ('x')", "region = 1", "year like '200%'"] {
        let sql = format!("select count(*) from t where {w}");
        assert!(run_query(&mut table(), &sql).is_err_and(|d| d.unsupported), "{w}");
    }
    assert_eq!(n("year::text like '200%'"), "10");
    assert_eq!(n("capacity in ('7', '7'::double)"), "1");
    assert_eq!(col("select cast('12.7' as integer), cast('3' as double), '3.5'::double, chr(72) from t limit 1"), ["13,3.0,3.5,H"]);
}

#[test]
fn like_escape_and_glob() {
    assert_eq!(
        col(r"select 'a_b' like 'a\_b' escape '\', 'axb' like 'a\_b' escape '\', '50%' like '50\%' escape '\', '501' like '50\%' escape '\' from t limit 1"),
        ["true,false,true,false"]
    );
    assert_eq!(n(r"region like 'e_' escape '\'"), "5");
    assert_eq!(n("region glob 'e*'"), "5");
    assert_eq!(n("region glob 'E*'"), "0");
    assert_eq!(n("region glob '[ae]*'"), "7");
    assert_eq!(n("region glob '[!ae]*'"), "3");
    assert_eq!(n("region not glob '?s*'"), "5");
}

#[test]
fn typeof_and_null_order() {
    assert_eq!(col("select typeof(year), typeof(capacity), typeof(region), typeof(null) from t where rowid = 1"), ["BIGINT,DOUBLE,VARCHAR,\"NULL\""]);
    assert_eq!(col("select typeof(capacity) from t where capacity is null"), ["DOUBLE"]);
    assert_eq!(col("select capacity from t order by capacity limit 1 offset 9"), ["NULL"]);
    assert_eq!(col("select capacity from t order by capacity nulls last limit 1 offset 9"), ["NULL"]);
    assert_eq!(col("select capacity from t order by capacity asc nulls first limit 1"), ["NULL"]);
    assert_eq!(col("select capacity from t order by capacity desc nulls first limit 1"), ["NULL"]);
    assert_eq!(col("select capacity from t order by capacity desc limit 1 offset 9"), ["NULL"]);
    // on a select alias, and on an aggregate's
    assert_eq!(col("select capacity as c from t order by c nulls last limit 1 offset 9"), ["NULL"]);
    assert_eq!(
        col("select region, max(case when capacity > 8 then capacity end) as m from t group by region order by m nulls last"),
        ["asia,9.0", "eu,10.0", "us,NULL"]
    );
}

#[test]
fn dates_written_as_text() {
    let r = q("select date('2021-03-04 10:11:12'), strftime('%Y-%m %H', '2021-03-04T10:11:12+02:00'), date('now') is not null, try_cast('nonsense' as date) from t limit 1");
    assert_eq!(r[0][1], "2021-03 08");
    assert_eq!(r[0][2], "true");
    assert_eq!(r[0][3], "NULL");
}

#[test]
fn a_filtering_subquery_flattens() {
    let sql = "select region as value, count(*) as count from (select * from t where capacity > 2) where region is not null group by region order by count desc, value";
    let mut t = table();
    let mut r = run_query(&mut t, sql).unwrap();
    r.ensure_rows();
    assert_eq!(r.rows.len(), 3);
    assert!(t.derived_keys().is_empty(), "nothing materialized");
    assert_eq!(col(sql), ["eu,4", "asia,2", "us,1"]);
    assert_eq!(col("select * from (select region, year from t where year > 2002) s where s.year < 2004"), ["asia,2003", "asia,2003"]);
    assert_eq!(col("select year from (select year from t where year >= 2003 order by year desc)"), ["2004", "2004", "2003", "2003"]);
    assert_eq!(col("select count(*) from (select rowid, * from t where region = 'eu')"), ["5"]);
    assert_eq!(col("select * from (select * from t where region = 'eu') limit 0"), Vec::<String>::new());
}

#[cfg(feature = "write")]
#[test]
fn a_subquery_that_is_more_than_a_filter_still_materializes() {
    let mut t = table();
    // a column the subquery does not select is not reachable through it
    assert!(run_query(&mut t, "select capacity from (select region from t)").is_err());
    let mut r = run_query(&mut t, "select count(*) from (select region from t limit 3)").unwrap();
    r.ensure_rows();
    assert!(matches!(r.rows[0][0], Val::Int(3)));
    assert!(!t.derived_keys().is_empty());
}

/// Quoted names, a trailing `;` and a select without FROM. A "double-quoted"
/// name is always a name.
#[test]
fn spellings() {
    assert_eq!(col("select \"region\", \"year\" from \"t\" where \"capacity\" > 9;"), ["eu,2004"]);
    assert_eq!(col("select count(*) from t;;  "), ["10"]);
    let sql = "select 1; select 2";
    let Err(d) = run_query(&mut table(), sql) else { panic!("two statements ran") };
    assert!(d.render(sql).contains("one statement at a time"), "{}", d.render(sql));
    // no FROM: one row, no columns in scope
    assert_eq!(col("select 1, 'a' || 'b', count(*)"), ["1,ab,1"]);
    assert_eq!(col("select 1 where 1 = 0"), Vec::<String>::new());
    assert_eq!(col("select cast(date('2024-03-05') as text) as d, cast(timestamp('2024-03-05 10:11:12') as text)"), ["2024-03-05,2024-03-05 10:11:12"]);
    for sql in ["select region", "select *", "select rowid"] {
        assert!(run_query(&mut table(), sql).is_err(), "{sql} ran without FROM");
    }
    assert_eq!(n("\"region\" = 'us'"), "3");
    // a misspelt name is an error, however it is quoted
    for sql in ["select count(*) from t where \"regoin\" = 'eu'", "select regoin from t", "select \"regoin\" from t"] {
        let Err(d) = run_query(&mut table(), sql) else { panic!("{sql} ran") };
        assert!(d.render(sql).contains("did you mean 'region'"), "{}", d.render(sql));
    }
    // a date-facet suggestion over a filtered table, which still flattens
    let sql = "select date(region) from (select region, year from t) where region glob '????-??-*' limit 100;";
    let mut t = table();
    let mut r = run_query(&mut t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
    r.ensure_rows();
    assert!(r.rows.is_empty() && t.derived_keys().is_empty());
}

/// A constant beside aggregates is the same in every group (DuckDB has it so too).
#[test]
fn constants_beside_aggregates() {
    assert_eq!(col("select 'all' as k, count(*), 1 + 1 from t"), ["all,10,2"]);
    assert_eq!(col("select 'x', region, count(*) as n from t group by region order by n desc, region"), ["x,eu,5", "x,us,3", "x,asia,2"]);
}

/// SELECT DISTINCT is GROUP BY the select list.
#[test]
fn select_distinct() {
    assert_eq!(col("select distinct region from t order by region"), ["asia", "eu", "us"]);
    assert_eq!(col("select distinct region, year > 2002 as late from t where region <> 'us' order by region, late"), ["asia,true", "eu,false", "eu,true"]);
    assert_eq!(col("select distinct typeof(capacity) as ty from t order by ty"), ["DOUBLE"]);
    // counting them groups inside a subquery: a derived table (not lite)
    #[cfg(feature = "write")]
    assert_eq!(col("select count(*) from (select distinct region, year from t)"), ["6"]);
    assert_eq!(q("select distinct * from t").len(), 10);
    // aggregates with no GROUP BY are one row already
    assert_eq!(col("select distinct count(*) from t"), ["10"]);
    let sql = "select distinct region from t group by region";
    let Err(d) = run_query(&mut table(), sql) else { panic!("{sql} ran") };
    assert!(d.render(sql).contains("DISTINCT together with GROUP BY"));
}

/// A select alias in WHERE is its expression, as in DuckDB; a column of the
/// same name wins.
#[test]
fn aliases_in_where() {
    assert_eq!(col("select region as value, count(*) as n from t where value is not null and value <> 'us' group by value order by n desc"), ["eu,5", "asia,2"]);
    assert_eq!(col("select capacity * 2 as c2 from t where c2 > 15 order by c2"), ["16.0", "18.0", "20.0"]);
    // `year` is a column: the alias does not hide it
    assert_eq!(col("select capacity as year from t where year = 2003 order by year"), ["4.0", "9.0"]);
    // a facet suggestion over a filtered table, flattened
    let sql = "select region as value, count(*) as n from (select region, capacity, year from t) where value is not null group by value limit 31";
    let mut t = table();
    let mut r = run_query(&mut t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
    r.ensure_rows();
    assert_eq!(r.rows.len(), 3);
    assert!(t.derived_keys().is_empty());
    let sql = "select count(*) as n from t where n > 1";
    let Err(d) = run_query(&mut table(), sql) else { panic!("{sql} ran") };
    assert!(d.render(sql).contains("not allowed in WHERE"), "{}", d.render(sql));
}

/// The same inside an ORDER BY expression, not only as a whole key.
#[test]
fn aliases_in_order_by_expressions() {
    assert_eq!(col("select region, count(*) as n from t group by region order by -n limit 2"), ["eu,5", "us,3"]);
    assert_eq!(col("select region, count(*) as n, sum(capacity) as mw from t group by all order by coalesce(n, 0) * 1000 + mw desc limit 1").len(), 1);
    // `year` is a column: inside an expression the alias does not hide it
    assert_eq!(
        col("select capacity as year from t order by year + 0"),
        col("select capacity from t order by t.year"),
    );
}

/// Column names match whatever their case, quoted or not, and the
/// output takes the table's spelling (`select type` reads column `Type`).
#[test]
fn column_names_ignore_case() {
    let csv = "Type,Country/area,Capacity (MW),kind,KIND\ncoal,India,10,a,x\nwind,Chile,2.5,b,y\ncoal,Chile,4,a,z\n";
    let (img, _) = facetful_engine::format::stream::convert_csv(csv.as_bytes(), 8, 64).unwrap();
    let run = |sql: &str| {
        let mut t = Table::open(img.clone()).unwrap();
        let mut r = run_query(&mut t, sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
        r.ensure_rows();
        let rows: Vec<String> = r.rows.iter().map(|row| row.iter().map(|v| match v {
            Val::Int(i) => i.to_string(),
            Val::Float(f) => f.to_string(),
            Val::Text(s) => s.to_string(),
            v => format!("{v:?}"),
        }).collect::<Vec<_>>().join(",")).collect();
        (r.columns, rows)
    };
    let (names, rows) = run("select type, TYPE, \"country/AREA\", sum(\"capacity (mw)\") as mw from t where TYPE = 'coal' group by tYpE, \"COUNTRY/area\" order by MW desc");
    assert_eq!(names, ["Type", "Type", "Country/area", "mw"]);
    assert_eq!(rows, ["coal,coal,India,10", "coal,coal,Chile,4"]);
    // two columns that differ only in case: each exact spelling reads its own,
    // another spelling is ambiguous and stays an error
    assert_eq!(run("select kind, \"KIND\" from t where \"KIND\" = 'y'").1, ["b,y"]);
    assert!(run_query(&mut Table::open(img.clone()).unwrap(), "select \"Kind\" from t").is_err());
    // a select alias wins over a column of another case
    assert_eq!(run("select Type as country from t order by country limit 1").1, ["coal"]);
}

/// What DuckDB adds for people writing SQL by hand.
#[test]
fn niceties() {
    assert_eq!(col("select region, count(*) as n, from t group by all having n > 2 order by all,".trim_end_matches(',')), ["eu,5", "us,3"]);
    assert_eq!(col("from t select region, year, where year = 2003"), ["asia,2003", "asia,2003"]);
    assert_eq!(q("from t").len(), 10);
    assert_eq!(q("select * exclude (capacity), from t limit 1")[0], ["eu", "2000"]);
    assert_eq!(col("select year + 1 as y, y * 2 as z, z + 1 as w from t limit 1"), ["2001,4002,4003"]);
    assert_eq!(col("select region, sum(year) filter (where capacity > 8) as s from t group by region order by region"), ["asia,2003", "eu,2004", "us,NULL"]);
    assert_eq!(col("select count(*) from t where capacity is distinct from 2"), ["9"]);
}

/// What it cannot do as DuckDB would, it does not do: the message says who may.
#[test]
fn refusals() {
    for sql in [
        "select region, row_number() over (order by year) from t",
        "select median(greatest(year, 2.5)) from t",
        "select 9223372036854775807",
        "select 0x1F",
        // DuckDB fails on these too, but not where it need not look
        "select sqrt(capacity - 5) from t",
        "select region::int from t",
        "select year + 'a' from t",
        "select list(year) from t",
        "select count(*) from t union all select 1",
    ] {
        let Err(d) = run_query(&mut table(), sql) else { panic!("{sql} ran") };
        assert!(d.unsupported, "{}", d.render(sql));
        assert!(d.render(sql).ends_with("note: DuckDB may run this\n"), "{}", d.render(sql));
    }
    // an error in the query, or in its data, is one in DuckDB too
    for sql in ["select nope from t", "select * from t where region = 'eu", "select region, year from t group by region"] {
        let Err(d) = run_query(&mut table(), sql) else { panic!("{sql} ran") };
        assert!(!d.unsupported, "{}", d.render(sql));
    }
}

/// The first value in row order that is not NULL, exactly: whole numbers do
/// not go through a double, and booleans are allowed.
#[test]
fn any_value_is_the_first_that_is_not_null() {
    let run = |sql: &str| {
        let mut r = run_query(&mut table(), sql).unwrap_or_else(|d| panic!("{}", d.render(sql)));
        r.ensure_rows();
        r.rows
    };
    assert_eq!(
        run("select region, any_value(year), any_value(capacity) from t group by region order by region"),
        [
            vec![Val::text("asia"), Val::Int(2003), Val::Float(4.0)],
            vec![Val::text("eu"), Val::Int(2000), Val::Float(1.0)],
            vec![Val::text("us"), Val::Int(2001), Val::Float(2.0)],
        ]
    );
    // the first row left has no capacity; the next is in another row group
    assert_eq!(run("select any_value(capacity), any_value(region) from t where year = 2004"), [[Val::Float(10.0), Val::text("us")]]);
    assert_eq!(run("select any_value(9007199254740992 + year - 2000), any_value(year > 2001) from t where year = 2001"), [[Val::Int(9007199254740993), Val::Bool(false)]]);
    assert_eq!(run("select any_value(year) from t where year < 0"), [[Val::Null]]);
}
