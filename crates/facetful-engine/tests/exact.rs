//! DuckDB's answer or none: values at the edges of a double and of 64 bits,
//! tables with no rows, and statements run together or paged, which must say
//! what they say alone. (What a table read from CSV can show is in
//! facetful-cli's `edges.sql`, checked against DuckDB itself.)

use facetful_engine::format::compile::{compile, InCol};
use facetful_engine::sql::exec::{QueryResult, Val};
use facetful_engine::sql::{bind_params, run_batch, run_query};
use facetful_engine::Table;

/// k: a, a, b; g: 1, 1, 2; x: NaN, 1, 2; big: 5e18, 5e18, 1; s: '1', 'x', '3'
fn table() -> Table<Vec<u8>> {
    let texts = |v: &[&str]| InCol::Text { v: v.iter().map(|s| s.to_string()).collect(), valid: None };
    open(vec![
        ("k", texts(&["a", "a", "b"])),
        ("x", InCol::Float { v: vec![f64::NAN, 1.0, 2.0], valid: None }),
        ("big", InCol::Int { v: vec![5_000_000_000_000_000_000, 5_000_000_000_000_000_000, 1], valid: None }),
        ("s", texts(&["1", "x", "3"])),
        ("g", InCol::Int { v: vec![1, 1, 2], valid: None }),
        ("low", InCol::Int { v: vec![i64::MIN, 0, 1 << 53], valid: Some(vec![true, false, true]) }),
    ])
}

fn open(cols: Vec<(&str, InCol)>) -> Table<Vec<u8>> {
    let (names, cols): (Vec<String>, Vec<InCol>) = cols.into_iter().map(|(n, c)| (n.to_string(), c)).unzip();
    Table::open(compile(&names, cols, 1000).unwrap().0).unwrap()
}

fn text(mut r: QueryResult) -> String {
    r.ensure_rows();
    let cell = |v: &Val| match v {
        Val::Null => "NULL".into(),
        Val::Bool(b) => b.to_string(),
        Val::Int(i) => i.to_string(),
        Val::Float(f) => f.to_string(),
        Val::Text(s) => s.to_string(),
    };
    r.rows.iter().map(|row| row.iter().map(cell).collect::<Vec<_>>().join(",")).collect::<Vec<_>>().join(" ")
}

fn is(sql: &str, want: &str) {
    assert_eq!(text(run_query(&mut table(), sql).unwrap_or_else(|d| panic!("{}", d.render(sql)))), want, "{sql}");
}

/// No answer here, and one DuckDB is asked for.
fn passed_on(sql: &str) {
    let d = run_query(&mut table(), sql).err().unwrap_or_else(|| panic!("answered: {sql}"));
    assert!(d.unsupported, "{}", d.render(sql));
}

#[test]
fn nan_is_one_value_above_every_number() {
    // the statistics of a row group leave it out
    is("select count(*) from t where x > 100", "1");
    is("select count(*) from t where x >= 100", "1");
    is("select count(*) from t where 100 < x", "1");
    is("select count(*) from t where x < 100", "2");
    is("select count(*) from t where x between 100 and 200", "0");
    is("select count(*) from t where x = 100", "0");
    is("select x from t order by -x desc limit 1", "NaN");
    is("select -x = x from t where big > 1 limit 1", "true");
    #[cfg(feature = "write")]
    {
        is("select count(*) from t where x in (select x from t)", "3");
        is("select count(*) from t where x in (select x from t where big > 1)", "2");
        is("select count(*) from t where x not in (select x from t where big > 1)", "1");
    }
}

#[test]
fn whole_numbers_do_not_wrap_or_round() {
    for sql in [
        "select -low from t",
        "select abs(low) from t",
        "select low // -1 from t",
        "select max(low) from t",
        "select sum(big) from t",
        "select k, sum(big) from t group by k",
    ] {
        passed_on(sql);
    }
    is("select low = low + 1 from t where low > 0", "false");
    is("select min(big) from t where big < 10", "1");
}

#[test]
fn a_bad_cast_is_an_error_wherever_it_is() {
    passed_on("select count(*) from t where cast(s as int) > 0");
    passed_on("select k from t order by cast(s as int)");
    passed_on("select k, count(*) from t where cast(s as int) > 0 group by k");
    // not on a row another condition drops, whichever comes first
    is("select count(*) from t where cast(s as int) > 1 and s <> 'x'", "1");
    is("select count(*) from t where s <> 'x' and cast(s as int) > 1", "1");
    let mut t = table();
    let kept = "select count(*) from t where s <> 'x' and cast(s as int) > 0";
    let bad = "select count(*) from t where cast(s as int) > 0";
    for _ in 0..2 {
        assert_eq!(text(run_query(&mut t, kept).unwrap()), "2");
        // the condition's mask above knew nothing of the bad row
        assert!(run_query(&mut t, bad).is_err());
    }
}

#[test]
fn no_from_and_no_rows() {
    let mut t = open(vec![("x", InCol::Int { v: Vec::new(), valid: None })]);
    for sql in ["select 1", "select count(*)"] {
        assert!(run_query(&mut t, sql).err().is_some_and(|d| d.unsupported), "{sql}");
        assert!(run_batch(&mut t, &[sql]).remove(0).is_err_and(|d| d.unsupported), "{sql}");
        assert!(facetful_engine::sql::prepare(&mut t, sql).err().is_some_and(|d| d.unsupported), "{sql}");
    }
    is("select 1", "1");
    is("select count(*)", "1");
}

#[test]
fn a_batch_says_what_each_says_alone() {
    let sqls = ["select foo.k from t foo", "select k as \"K2\", count(*) from t foo group by k2", "select count(*) from t foo where foo.x > 100", "select nope from t", "select t from t"];
    let mut t = table();
    let together = run_batch(&mut t, &sqls);
    for (sql, r) in sqls.iter().zip(together) {
        match (run_query(&mut table(), sql), r) {
            (Ok(a), Ok(b)) => assert_eq!(text(a), text(b), "{sql}"),
            (Err(a), Err(b)) => assert_eq!((a.message, a.unsupported), (b.message, b.unsupported), "{sql}"),
            _ => panic!("differs: {sql}"),
        }
    }
}

#[test]
fn a_joined_star_is_the_tables_columns_in_order() {
    #[cfg(feature = "write")]
    {
        let r = |sql: &str| run_query(&mut table(), sql).unwrap_or_else(|d| panic!("{}", d.render(sql))).columns;
        let join = "from (select big, x from t) l join (select big, s, k from t where k = 'b') r using (big)";
        assert_eq!(r(&format!("select * {join}")), ["big", "x", "s", "k"]);
        assert_eq!(r(&format!("select * {join} where r.k = 'b' order by r.big")), ["big", "x", "s", "k"]);
        // a wider join in the cache leaves nothing of itself
        let mut t = table();
        let sql = format!("select r.k, r.s, r.big {join}");
        run_query(&mut t, &sql).unwrap();
        let sql = format!("select * {join}");
        assert_eq!(run_query(&mut t, &sql).unwrap().columns, ["big", "x", "s", "k"]);
        // one name on both sides is nobody's
        passed_on("select x from (select k, x from t) l join (select k, x from t) r using (k)");
    }
}

#[test]
fn parameters_in_what_only_duckdb_reads() {
    let p = |sql: &str, v: &[(&str, &str)]| bind_params(sql, v).map_err(|d| d.message);
    let two = [("1", "10"), ("2", "'x'"), ("n", "7"), ("b", "true")];
    assert_eq!(p("select x from t where b = :b", &two).unwrap(), "select x from t where b = true");
    assert_eq!(p("select [?, ?], ?1", &two).unwrap(), "select [10, 'x'], 10");
    assert_eq!(p("select {'a': ?} , [x, ?] from t where s = '?' -- ?\n", &two).unwrap(), "select {'a': 10} , [x, 'x'] from t where s = '?' -- ?\n");
    assert_eq!(p("select a[1:m], a[1:2], [:n] from t", &two).unwrap(), "select a[1:m], a[1:2], [7] from t");
    assert_eq!(p("select list_transform(l, x -> x ^ $n) from t", &two).unwrap(), "select list_transform(l, x -> x ^ 7) from t");
    assert!(p("select [?, ?, ?]", &two).unwrap_err().contains("no value for the parameter"));
    assert!(p("select ['a, ?]", &two).unwrap_err().contains("unterminated"));
}

#[cfg(feature = "facet-base")]
#[test]
fn a_facet_sum_past_64_bits_is_left_to_the_ordinary_way() {
    use facetful_engine::sql::{try_facets, NoCatalog};
    let mut t = table();
    for sql in ["select sum(big) from t", "select g, sum(big) from t group by g", "select sum(big) from t where g = 1"] {
        for single in [true, false] {
            assert!(try_facets(&mut t, &[sql], &mut NoCatalog, single).is_none(), "{sql}");
        }
        passed_on(sql);
    }
    assert!(try_facets(&mut t, &["select sum(big) from t where g = 2"], &mut NoCatalog, true).is_some());
}
