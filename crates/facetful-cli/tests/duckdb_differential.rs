//! Differential correctness: the same data and the same SQL run through both
//! facetful and DuckDB. Three lists:
//!
//! - `QUERIES`, `GENERATED` and `EDGES`: facetful answers, and the answer is
//!   DuckDB's, cell for cell (floats to 1e-9 relative, NULL told from '').
//! - `REFUSED`: DuckDB answers and facetful does not, saying so with
//!   `Diagnostic::unsupported`, which is what sends a query up to DuckDB.
//!
//! What must never happen is the fourth case: both answer, differently.
//!
//! Skips (with a note) when duckdb isn't on PATH.

use facetful_engine::sql::binder::Ty;
use facetful_engine::sql::exec::Val;
use facetful_engine::materialize::materialize;
use facetful_engine::sql::{bind_params, run_query_with, TableSet};
use facetful_engine::Table;
use std::path::PathBuf;
use std::process::Command;

fn repo(p: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(p)
}

const QUERIES: &[&str] = &[
    // IN (select …), row values, NOT IN: a semi-join materialization here, DuckDB's own — same answers
    "select country, count(*) as n from t \
     where country in (select country from dim where country_rows > 500) group by country order by country",
    "select count(*) as n from t where (country, fuel) in (select country, fuel from t where capacity > 900)",
    "select count(*) as n from t where status not in (select status from t where capacity is null)",
    // EXISTS / NOT EXISTS: the correlation becomes the semi-join keys
    "select country, count(*) as n from t \
     where exists (select 1 from dim d where d.country = t.country and d.country_rows > 500) group by country order by country",
    // (correlated on the small dimension)
    "select fuel, count(*) as n from t where not exists (select 1 from dim d where d.country = t.country and d.country_mw > 100000) \
     group by fuel order by fuel",
    "select fuel, count(*) as n from t where (fuel, status) in (('fuel_0', 'status_0'), ('fuel_2', 'status_0')) \
     group by fuel order by fuel",
    // one-key IN / EXISTS: a value set tested per row (keyset.rs) — ints,
    // floats with NULLs in the set, text, an OR of two, an expression key,
    // a qualified own alias
    "select count(*) as n, sum(capacity) as mw from t where id in (select id from t where capacity > 250 and fuel = 'fuel_1')",
    "select fuel, count(*) as n from t where id not in (select id from t where capacity > 100) group by fuel order by fuel",
    "select count(*) as n from t where capacity in (select capacity from t where id < 500)",
    "select count(*) as n from t where capacity not in (select capacity from t where id < 500)",
    "select count(*) as n from t where capacity not in (select capacity from t where id < 500 and capacity is not null)",
    "select count(*) as n from t where country in (select country from dim where country_rows > 500) or id in (select id from t where capacity > 290)",
    "select count(*) as n from t where upper(country) in (select upper(country) from dim where country_rows > 500)",
    "select count(*) as n from t f where f.id in (select id from t where capacity > 290) and f.fuel <> 'fuel_0'",
    // any_value of what is one value in each group (DuckDB's threads may each see another first)
    "select t.country, any_value(d.country_rows) as r, any_value(d.country_mw) as mw, any_value(t.country) as c from t join dim d on t.country = d.country group by t.country order by t.country",
    // empty subqueries: IN / EXISTS are FALSE, NOT IN / NOT EXISTS TRUE
    "select count(*) as n from t where country in (select country from t where id < 0)",
    "select count(*) as n from t where country not in (select country from t where id < 0)",
    "select count(*) as n from t where (country, fuel) in (select country, fuel from t where id < 0)",
    "select count(*) as n from t where (country, fuel) not in (select country, fuel from t where id < 0)",
    "select count(*) as n from t where exists (select 1 from dim d where d.country = t.country and d.country_rows < 0)",
    "select count(*) as n from t where not exists (select 1 from dim d where d.country = t.country and d.country_rows < 0)",
    // long literal lists bind as sets too
    "select count(*) as n from t where id in (0, 3, 6, 9, 12, 15, 18, 21, 24, 27, 30, 33, 36, 39, 42, 45, 48, 51, 54, 57, 60)",
    "select count(*) as n from t where id not in (1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, null)",
    "select fuel, count(*) as n from t where country in ('country_0', 'country_2', 'country_4', 'country_6', 'country_8', 'country_10', 'country_12', 'country_14', 'country_16', 'country_18', 'country_20', 'country_22', 'country_24', 'country_26', 'country_28', 'country_30', 'country_32', 'country_34', 'country_36', 'country_38') group by fuel order by fuel",
    // text literals beside numbers, rowid, glob, like …
    // escape, typeof, nulls first, casts, a filtering FROM subquery
    "select count(*) as n from t where capacity > '250'",
    "select count(*) as n from t where id = '12' or id in ('13', 14)",
    "select count(*) as n from t where capacity between '100' and '200'",
    "select count(*) as n from t where country glob 'country_1*' and not fuel glob '*[0-3]'",
    "select count(*) as n from t where country like 'country\\_1%' escape '\\'",
    "select rowid, id from t where rowid between 1000 and 1004 order by rowid",
    "select typeof(id) as a, typeof(capacity) as b, typeof(country) as c from t where capacity is null limit 1",
    "select id, capacity from t order by capacity desc nulls first, id limit 3",
    "select id, capacity from t order by capacity nulls last, id limit 3 offset 199995",
    "select country as value, count(*) as count from (select * from t where capacity > 200) \
     where country is not null group by country order by count desc, value limit 5",
    "select count(*) as n from (select rowid, country, fuel from t where fuel = 'fuel_1') where country like '%1%'",
    "select cast('12.7' as integer) as a, cast('3' as double) as b, chr(72) as c from t limit 1",
    // a trailing ;, no FROM,
    // constants beside aggregates
    "select \"country\", fuel, count(*) as n from \"t\" where capacity > 250 group by all order by n desc, country, fuel limit 5;",
    "select 1 as a, 'x' || 'y' as b, 2 * 3 as c",
    "select 'all' as k, count(*) as n, 1 + 1 as two from t",
    // SELECT DISTINCT, and select aliases in WHERE (a facet suggestion's query)
    "select distinct status from t order by status",
    "select distinct country, fuel from t where capacity > 290 order by country, fuel limit 20",
    "select count(*) as n from (select distinct country, status from t where capacity > 100)",
    "select distinct typeof(capacity) as ty from t order by ty",
    "select fuel as value, count(*) as n from (select country, fuel, capacity from t) \
     where value is not null group by value order by n desc, value limit 31",
    "select capacity * 2 as c2, id from t where c2 > 595 order by c2 desc, id",
    // JOINs: a cached materialization here, a hash join in DuckDB — same answers
    "select t.country, d.country_rows, count(*) as n, sum(t.capacity) as mw \
     from t left join dim d on t.country = d.country \
     group by t.country, d.country_rows order by n desc, t.country limit 10",
    "select fuel, round(sum(capacity / d.country_mw), 4) as share \
     from t inner join dim d on t.country = d.country \
     where d.country_rows > 500 group by fuel order by fuel",
    "select count(*) as n, count(d.country_rows) as joined from t left join dim d using (country)",
    // CTEs and FROM subqueries: materialized here, inlined by DuckDB — same answers
    "with c as (select country, count(*) as n, sum(capacity) as total from t group by country) \
     select country, n, total from c where n > 100 order by total desc, country limit 10",
    "select fuel, sum(n) as rows, count(*) as groups from \
     (select fuel, status, count(*) as n from t group by fuel, status) s group by fuel order by fuel",
    "with a as (select id, country, capacity from t where capacity is not null), \
     b as (select country, max(capacity) as top from a group by country) \
     select country, top from b order by top desc, country limit 5",
    // counts, distinct, null-aware counting
    "select count(*), count(capacity), count(distinct country) from t",
    // group + aggregates + order + limit
    "select country, count(*) as n, sum(capacity) as total from t \
     group by country order by n desc, country limit 10",
    // filter idioms: IN + string BETWEEN
    "select fuel, avg(capacity) as a, min(capacity) as lo, max(capacity) as hi from t \
     where status in ('status_0', 'status_1') and year between 'year_10' and 'year_19' \
     group by fuel order by fuel",
    // IS NULL and IS NOT NULL
    "select id from t where capacity is null order by id limit 20",
    "select count(*) from t where capacity is not null",
    // string ops: || upper lower substr length
    "select upper(country) || '-' || lower(status) as tag, substr(owner, 1, 8), length(fuel) \
     from t where id < 50 order by id",
    // CASE WHEN with the expression repeated in GROUP BY
    "select case when capacity > 100 then 'big' when capacity > 10 then 'mid' else 'small' end as k, \
     count(*) from t \
     group by case when capacity > 100 then 'big' when capacity > 10 then 'mid' else 'small' end \
     order by k",
    // CAST + grouping on it
    "select cast(capacity as integer) as c, count(*) from t \
     where capacity is not null and capacity < 5 \
     group by cast(capacity as integer) order by c",
    // LIKE / NOT LIKE
    "select count(*) from t where country like 'country_1%' and owner not like '%7'",
    // arithmetic incl. truncating int division and modulo
    "select id, id * 3 + 1, id / 7, id % 7, capacity * 2 from t \
     where id between 100 and 120 order by id",
    // coalesce + round
    "select round(sum(coalesce(capacity, 0)), 1) from t where id < 1000",
    // three-valued logic: NOT over a null comparison
    "select count(*) from t where not (capacity > 50)",
    // NULL ordering (last, either way) with tiebreak
    "select capacity, id from t order by capacity, id limit 25",
    // windowed projection: select expressions evaluate for the window only
    // (d55) — the full-sort path (offset past the top-k bound), the plain
    // path, and top-k, each with computed columns and NULLs in the inputs
    "select upper(country) || ':' || status as tag, capacity * 2 as c2, coalesce(capacity, -1) as c \
     from t order by capacity desc, id limit 7 offset 150000",
    "select country || '-' || owner as co, id * 2 as d, capacity + 1 as c1 from t limit 5 offset 150003",
    "select substr(owner, 1, 6) as o, capacity * 10 as c10, length(status) as l from t \
     where capacity is null or capacity > 500 order by id limit 9 offset 40",
    // empty aggregate
    "select count(*), sum(capacity), avg(capacity) from t where id < 0",
    // expression over aggregates
    "select sum(capacity) / count(capacity) as manual_avg, count(*) from t \
     where country = 'country_3'",
    // text scalar batch: trim family (1- and 2-arg), replace, instr
    "select trim('  ' || status || '  ') as a, ltrim(country, 'country_') as b, \
     rtrim(owner, '0123456789') as c, replace(fuel, 'fuel', 'F') as d, \
     instr(owner, '_') as e from t where id between 40 and 60 order by id",
    // nullif / ifnull over real NULLs
    "select count(nullif(status, 'status_1')), round(sum(ifnull(capacity, 0)), 1), \
     count(*) from t where id < 2000",
    // math scalar batch
    "select id, sign(capacity - 100), round(sqrt(capacity), 4), round(pow(capacity, 0.5), 4), \
     round(ln(capacity + 1), 4), round(exp(1.0), 4) from t \
     where capacity is not null and id between 500 and 520 order by id",
    // select * expansion (schema order) incl. star alongside expressions
    "select * from t where id < 3 order by id",
    "select *, id * 2 from t where id between 10 and 12 order by id",
    // group_concat: default and explicit separator, scan order matches
    "select country, group_concat(status) as gs, group_concat(fuel, '|') as gf from t \
     where id < 300 group by country order by country",
    // computed numeric GROUP BY, bare float GROUP BY, CASE without ELSE, numeric IN, dict scalars, dict full sort
    "select (id / 50000) * 50000 as bucket, count(*) as n, round(sum(capacity), 1) as mw from t group by (id / 50000) * 50000 order by bucket",
    "select floor(capacity / 100) * 100 as b, count(*) as n from t group by floor(capacity / 100) * 100 order by b",
    "select status, sum(case when fuel = 'fuel_0' then 1 else 0 end) as f0_n, round(sum(case when fuel = 'fuel_0' then capacity end), 1) as f0_mw from t group by status order by status",
    "select count(*) as n from t where id in (0, 5, 10, 50, 100)",
    "select count(*) as n from t where lower(status) = 'status_0' and length(country) > 9",
    "select country, id from t where id < 500 order by country desc, id asc",
    "select id, owner, capacity from t where capacity is not null order by capacity desc, owner asc limit 25",
];

fn no_duckdb() -> bool {
    let Ok(out) = Command::new("duckdb").arg("--version").output() else {
        // (a job that compares nothing must not pass)
        assert!(std::env::var_os("CI").is_none(), "duckdb is not on PATH: scripts/duckdb-cli.sh fetches it");
        eprintln!("skipping: duckdb not on PATH");
        return true;
    };
    // other versions answer some of these otherwise (x // 0, round)
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(version.starts_with("v1.5."), "these tests need DuckDB 1.5, not {version}: scripts/duckdb-cli.sh fetches it");
    false
}

fn scratch(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("facetful-diff-{}-{name}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

#[test]
fn facetful_matches_duckdb() {
    let csv = repo("spikes/facet-spike/data-200000.csv");
    let facetful_file = repo("spikes/facet-spike/data-200000.facetful");
    if !csv.exists() || !facetful_file.exists() {
        eprintln!("skipping: spike dataset not generated");
        return;
    }
    if no_duckdb() {
        return;
    }
    let db = scratch("t.duckdb");
    duckdb_setup(&db, &format!(
        "create table t (country TEXT, status TEXT, fuel TEXT, region TEXT, owner TEXT, \
         year TEXT, capacity DOUBLE, id BIGINT);\n\
         copy t from '{}' (header);\n\
         create table dim as select country, count(*) as country_rows, sum(capacity) as country_mw from t group by country;",
        csv.display()
    ));
    let mut table = Table::open(std::fs::read(&facetful_file).unwrap()).unwrap();
    // the same dimension, materialized here and registered under the same name
    let dim_sql = "select country, count(*) as country_rows, sum(capacity) as country_mw from t group by country";
    let dim = Table::open(materialize(&mut table, dim_sql, 65_536).unwrap()).unwrap();
    let mut set = TableSet { tables: vec![("dim".to_string(), dim)] };
    let wrong: Vec<String> = QUERIES.iter().filter_map(|sql| agree(&mut table, &mut set, &db, sql).err()).collect();
    let _ = std::fs::remove_file(&db);
    report(wrong, QUERIES.len());
}

fn report(wrong: Vec<String>, of: usize) {
    assert!(wrong.is_empty(), "{} of {of} queries disagree with DuckDB\n\n{}", wrong.len(), wrong.join("\n\n"));
    eprintln!("differential: {of} queries agree with DuckDB");
}

fn duckdb(db: &std::path::Path, sql: &str) -> Result<Vec<Vec<String>>, String> {
    // one thread: rows in table order where the SQL leaves the order open
    let out = Command::new("duckdb")
        .args(["-readonly", "-csv", "-nullvalue", "<null>", "-cmd", "set threads = 1"])
        .arg(db)
        .arg("-c")
        .arg(sql)
        .output()
        .expect("run duckdb");
    match out.status.success() {
        true => Ok(parse_csv(&String::from_utf8_lossy(&out.stdout)).into_iter().skip(1).collect()),
        false => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
    }
}

/// Run `sql` through facetful (cold, then with the filter-mask cache primed
/// by the first run) and through duckdb on `db`; the answers must agree
/// cell for cell.
fn agree(
    table: &mut Table<Vec<u8>>, set: &mut TableSet<Vec<u8>>, db: &std::path::Path, sql: &str,
) -> Result<(), String> {
    table.masks().clear();
    let mut run = || -> Result<Vec<Vec<String>>, String> {
        let mut r = run_query_with(table, sql, set).map_err(|d| format!("facetful refused: {}", d.render(sql)))?;
        r.ensure_rows();
        Ok(r.rows.iter().map(|row| row.iter().zip(&r.col_types).map(|(v, ty)| match (ty, v) {
            (Ty::Date, Val::Int(d)) => facetful_engine::format::time::format_date(*d),
            (Ty::Timestamp, Val::Int(ms)) => facetful_engine::format::time::format_timestamp(*ms),
            _ => render_val(v),
        }).collect()).collect())
    };
    let ours = run()?;
    if run()? != ours {
        return Err(format!("mask-cached rerun differs on: {sql}"));
    }
    let theirs = duckdb(db, sql).map_err(|e| format!("DuckDB failed on: {sql}\n{e}"))?;
    if ours.len() != theirs.len() {
        return Err(format!("{} rows here, {} in DuckDB: {sql}", ours.len(), theirs.len()));
    }
    for (r, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        if a.len() != b.len() {
            return Err(format!("{} columns here, {} in DuckDB: {sql}", a.len(), b.len()));
        }
        for (c, (x, y)) in a.iter().zip(b).enumerate() {
            if !cells_equal(x, y) {
                return Err(format!("row {r} col {c}: '{x}' here, '{y}' in DuckDB: {sql}"));
            }
        }
    }
    Ok(())
}

fn duckdb_setup(db: &std::path::Path, script: &str) {
    let out = Command::new("duckdb").arg(db).arg("-c").arg(script).output().expect("run duckdb setup");
    assert!(out.status.success(), "duckdb setup failed: {}", String::from_utf8_lossy(&out.stderr));
}

/// The SQL a browsing UI over a table generates: names quoted (or
/// not, in any case) with spaces and punctuation, every filter value a text
/// parameter (so a number filter compares as the column's type),
/// LIKE-built contains/starts-with, facet counts over a filtered subquery,
/// date facets, keyset pagination on (sort column, rowid), and row pages.
/// Each entry is the SQL and its parameters, as SQL literals.
const GENERATED: &[(&str, &[(&str, &str)])] = &[
    // a table page: sorted, filtered, one row past the page
    (r#"select rowid, * from gip where "Type" = :p0 order by "Capacity (MW)" desc, rowid limit 21"#, &[("p0", "'coal'")]),
    (r#"select rowid, * from gip order by "Capacity (MW)" desc nulls last, rowid limit 21"#, &[]),
    (r#"select rowid, * from gip order by "Plant / Project name", rowid limit 21 offset 40"#, &[]),
    (r#"select rowid, "Plant / Project name", "Capacity (MW)" from gip where "Status" = :p0 and "Capacity (MW)" > :p1 order by rowid limit 21"#, &[("p0", "'operating'"), ("p1", "'500'")]),
    // the next page: keyset on the sort column and rowid, values as text
    (r#"select rowid, "Capacity (MW)" from gip where ("Capacity (MW)" < :p0 or ("Capacity (MW)" = :p0 and rowid > :p1)) order by "Capacity (MW)" desc, rowid limit 21"#, &[("p0", "'612.5'"), ("p1", "'100'")]),
    (r#"select rowid, "Start year" from gip where ("Start year" > :p0 or ("Start year" = :p0 and rowid > :p1)) order by "Start year", rowid limit 21"#, &[("p0", "'2010'"), ("p1", "'3000'")]),
    // the count, over the filtered table
    (r#"select count(*) from (select * from gip where "Region" = :p0 and "Capacity (MW)" >= :p1)"#, &[("p0", "'Asia'"), ("p1", "'100'")]),
    (r#"select count(*) from gip where "Start year" = :p0"#, &[("p0", "'2020'")]),
    // filter operators
    (r#"select count(*) from gip where "Plant / Project name" like '%' || :p0 || '%'"#, &[("p0", "'_7'")]),
    (r#"select count(*) from gip where "Plant / Project name" like :p0 || '%'"#, &[("p0", "'Solar'")]),
    (r#"select count(*) from gip where "Plant / Project name" like '%' || :p0"#, &[("p0", "'B'")]),
    (r#"select count(*) from gip where "Type" in (:p0, :p1) and "Status" != :p2"#, &[("p0", "'wind'"), ("p1", "'solar'"), ("p2", "'retired'")]),
    (r#"select count(*) from gip where "Capacity (MW)" is null"#, &[]),
    (r#"select count(*) from gip where ("Type" is not null and "Type" != '')"#, &[]),
    (r#"select count(*) from gip where date("Start date") = :p0"#, &[("p0", "'2011-04-25'")]),
    (r#"select count(*) from gip where "Start date" > :p0"#, &[("p0", "'2019-12-31'")]),
    (r#"select count(*) from gip where ("Start year" >= 2020) and ("Latitude" between -10 and 10)"#, &[]),
    // facets over the filtered table
    (r#"select "Type" as value, count(*) as count from (select * from gip where "Status" = :p0) where "Type" is not null group by "Type" order by count desc, value limit 31"#, &[("p0", "'operating'")]),
    (r#"select "Country/area" as value, count(*) as count from (select * from gip where "Capacity (MW)" > :p0) where "Country/area" is not null group by "Country/area" order by count desc, value limit 31"#, &[("p0", "'50'")]),
    (r#"select "Start year" as value, count(*) as count from (select * from gip) where "Start year" is not null group by "Start year" order by count desc, value limit 31"#, &[]),
    (r#"select date("Start date") as value, count(*) as count from (select * from gip where "Type" = :p0) where date("Start date") is not null group by date("Start date") order by date("Start date") desc limit 31"#, &[("p0", "'wind'")]),
    // facet suggestions: distinct counts, and whether a column looks like dates
    (r#"select count(distinct "Region") from (select * from gip)"#, &[]),
    (r#"select "Region" as value, count(*) as n from (select * from gip where "Type" = :p0) where value is not null group by value order by n desc, value limit 31"#, &[("p0", "'gas'")]),
    (r#"select date("Start date") from (select * from gip) where "Start date"::text glob '????-??-*' limit 100"#, &[]),
    // names in any case, unquoted
    (r#"select type, region, count(*) as n, sum("CAPACITY (MW)") as mw from gip where status = :p0 group by type, region order by n desc, type, region limit 10"#, &[("p0", "'construction'")]),
    // a row page
    (r#"select rowid, * from gip where rowid = :p0"#, &[("p0", "'1234'")]),
    (r#"select rowid, * from gip where rowid in (:p0, :p1, :p2) order by rowid"#, &[("p0", "'7'"), ("p1", "'4000'"), ("p2", "'99999'")]),
    // plain-text ORDER BY top-k, text tiebreak, BETWEEN (normal + inverted), computed decade
    (r#"select "Plant / Project name", "Capacity (MW)" from gip order by "Plant / Project name" asc, rowid limit 20"#, &[]),
    (r#"select "Plant / Project name", "Capacity (MW)" from gip where "Capacity (MW)" is not null order by "Capacity (MW)" desc, "Plant / Project name" asc limit 20"#, &[]),
    (r#"select "Status", count(*) as n from gip where "Start year" between 2000 and 2020 group by "Status" order by "Status""#, &[]),
    (r#"select count(*) as n from gip where "Start year" between 2020 and 2000"#, &[]),
    (r#"select ("Start year" / 10) * 10 as decade, count(*) as n from gip group by ("Start year" / 10) * 10 order by decade"#, &[]),
];

/// A deterministic GIP-like table: names with spaces and punctuation, text
/// that repeats (dictionaries) and does not, NULLs in every kind, dates.
fn generated_csv(rows: usize) -> String {
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = move |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    let types = ["coal", "gas", "wind", "solar", "hydro", "nuclear", ""];
    let statuses = ["operating", "construction", "announced", "retired", "mothballed"];
    let regions = ["Asia", "Europe", "Africa", "Americas", "Oceania"];
    let names = ["Solar", "Wind", "Coal", "Gas", "River", "Lake"];
    let mut out = String::from("Plant / Project name,Type,Status,Country/area,Region,Capacity (MW),Start year,Start date,Latitude,Longitude\n");
    for i in 0..rows {
        let region = regions[next(5) as usize];
        let cap = if next(20) == 0 { String::new() } else { format!("{}.{}", next(1500), next(10)) };
        let (year, date) = if next(10) == 0 {
            (String::new(), String::new())
        } else {
            let y = 1960 + next(66);
            (y.to_string(), format!("{y}-{:02}-{:02}", 1 + next(12), 1 + next(28)))
        };
        out += &format!(
            "{} {}_{} Unit {},{},{},{}-{},{},{},{},{},{:.4},{:.4}\n",
            names[next(6) as usize], i % 97, next(10), ["A", "B", "C"][next(3) as usize],
            types[next(7) as usize], statuses[next(5) as usize], region, next(12), region,
            cap, year, date,
            next(180_000) as f64 / 1000.0 - 90.0, next(360_000) as f64 / 1000.0 - 180.0,
        );
    }
    out
}

#[test]
fn generated_sql_matches_duckdb() {
    if no_duckdb() {
        return;
    }
    let csv = generated_csv(6000);
    let (csv_path, db) = (scratch("gen.csv"), scratch("gen.duckdb"));
    std::fs::write(&csv_path, &csv).unwrap();
    duckdb_setup(&db, &format!(
        "create table gip (\"Plant / Project name\" TEXT, \"Type\" TEXT, \"Status\" TEXT, \"Country/area\" TEXT, \
         \"Region\" TEXT, \"Capacity (MW)\" DOUBLE, \"Start year\" BIGINT, \"Start date\" DATE, \"Latitude\" DOUBLE, \"Longitude\" DOUBLE);\n\
         copy gip from '{}' (header);",
        csv_path.display()
    ));
    // small groups, so filters meet group statistics and several groups
    let (img, _) = facetful_engine::format::stream::convert_csv(csv.as_bytes(), 1024, 512).unwrap();
    let mut table = Table::open(img).unwrap();
    let mut set = TableSet { tables: Vec::new() };
    let wrong: Vec<String> = GENERATED
        .iter()
        .filter_map(|(sql, params)| {
            let bound = bind_params(sql, params).unwrap_or_else(|d| panic!("{}", d.render(sql)));
            agree(&mut table, &mut set, &db, &bound).err()
        })
        .collect();
    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_file(&csv_path);
    report(wrong, GENERATED.len());
}

/// `data/edges.csv` as table `t`, in both.
fn edges(name: &str) -> (PathBuf, Table<Vec<u8>>, TableSet<Vec<u8>>) {
    let data = repo("crates/facetful-cli/tests/data/edges.csv");
    let db = scratch(name);
    duckdb_setup(&db, &format!(
        "create table t (id BIGINT, name TEXT, kind TEXT, mw DOUBLE, n BIGINT, d DATE, ts TIMESTAMP);\n\
         copy t from '{}' (header);",
        data.display()
    ));
    let (img, _) = facetful_engine::format::stream::convert_csv(&std::fs::read(&data).unwrap(), 16, 8).unwrap();
    // under its own name too, for a join with itself
    let set = TableSet { tables: vec![("t".to_string(), Table::open(img.clone()).unwrap())] };
    (db, Table::open(img).unwrap(), set)
}

/// Queries from the file FACETFUL_SQL names (see `data/fuzz.py`): refusing
/// one is fine, and so is DuckDB failing on it; answering differently is not.
#[test]
fn random_sql() {
    let Ok(path) = std::env::var("FACETFUL_SQL") else { return };
    let (db, mut table, mut set) = edges("random.duckdb");
    let sqls = std::fs::read_to_string(path).unwrap();
    let (mut n, mut refused) = (0, 0);
    let mut wrong = Vec::new();
    for sql in sqls.lines() {
        n += 1;
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| agree(&mut table, &mut set, &db, sql)));
        match ran.unwrap_or_else(|_| Err(format!("panicked on: {sql}"))) {
            Err(e) if e.starts_with("facetful refused") => refused += 1,
            Err(e) => wrong.push(e),
            Ok(()) => {}
        }
    }
    let _ = std::fs::remove_file(&db);
    eprintln!("{refused} of {n} refused");
    report(wrong, n);
}

/// `data/edges.sql`: one query a line over `data/edges.csv`, on what engines
/// tend to differ over. After the line `-- refused`, the ones for DuckDB;
/// after `-- refused, and wrong in DuckDB too`, the ones it is left to it to
/// fail on; after `-- wrong`, the ones neither runs, which must not go up to it.
#[test]
fn edges_match_duckdb() {
    if no_duckdb() {
        return;
    }
    let (db, mut table, mut set) = edges("edges.duckdb");
    let (mut section, mut n) = ("", 0);
    let mut wrong = Vec::new();
    for sql in include_str!("data/edges.sql").lines().filter(|l| !l.is_empty()) {
        if sql.starts_with("--") {
            section = &sql[3..];
            continue;
        }
        n += 1;
        if section.is_empty() {
            wrong.extend(agree(&mut table, &mut set, &db, sql).err());
            continue;
        }
        match run_query_with(&mut table, sql, &mut set) {
            Ok(_) => wrong.push(format!("answered, but listed as refused: {sql}")),
            Err(d) if section == "wrong" => {
                if d.unsupported {
                    wrong.push(format!("passed on to DuckDB: {}", d.render(sql)));
                }
                if duckdb(&db, sql).is_ok() {
                    wrong.push(format!("DuckDB answers: {sql}"));
                }
            }
            Err(d) if !d.unsupported => wrong.push(format!("not passed on to DuckDB: {}", d.render(sql))),
            // the data may be at fault, or only a value DuckDB need not look at
            Err(_) if section.ends_with("in DuckDB too") => {
                if duckdb(&db, sql).is_ok() {
                    wrong.push(format!("DuckDB answers: {sql}"));
                }
            }
            Err(_) => wrong.extend(duckdb(&db, sql).err().map(|e| format!("DuckDB failed on: {sql}\n{e}"))),
        }
    }
    let _ = std::fs::remove_file(&db);
    report(wrong, n);
}

fn render_val(v: &Val) -> String {
    match v {
        Val::Null => "<null>".into(),
        Val::Bool(b) => b.to_string(),
        Val::Int(i) => i.to_string(),
        Val::Float(f) => f.to_string().to_lowercase(),
        Val::Text(s) => s.to_string(),
    }
}

fn cells_equal(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // the sign of a NaN is the processor's
    if a == "nan" && b == "-nan" {
        return true;
    }
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => (x - y).abs() <= x.abs().max(y.abs()) * 1e-9 + 1e-12,
        _ => false,
    }
}

/// Minimal CSV parse for duckdb -csv output (quotes only around strings that need them).
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = Vec::new();
        let mut field = String::new();
        let mut in_q = false;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_q {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_q = false;
                    }
                } else {
                    field.push(ch);
                }
            } else {
                match ch {
                    '"' => in_q = true,
                    ',' => row.push(std::mem::take(&mut field)),
                    '\r' => {}
                    _ => field.push(ch),
                }
            }
        }
        row.push(field);
        rows.push(row);
    }
    rows
}
