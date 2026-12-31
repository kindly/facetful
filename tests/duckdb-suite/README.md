# DuckDB's tests, against facetful

DuckDB's own test files hold about 23,000 usable queries. facetful must give
DuckDB's answer to each, or refuse it so that DuckDB runs it.

```bash
git clone --depth 1 --branch v1.5.4 https://github.com/duckdb/duckdb
node tests/duckdb-suite/run.mjs duckdb/test                 # facetful beside DuckDB
node tests/duckdb-suite/run.mjs duckdb/test sql/join        # one folder
node tests/duckdb-suite/run.mjs duckdb/test --small         # the small DuckDB
```

It needs both wasm builds (`scripts/build-modules.sh`, and `duckdb.wasm` in
`js/facetful/duckdb`), and takes about a minute.

**facetful.** The small DuckDB runs a file's setup. Its tables are copied into
facetful in the types facetful has (whole numbers, doubles, text, dates,
timestamps to the ms), and copied back so that both hold the same data. Then
both answer each query. The answers in the files are not used here.

| result | |
|---|---|
| match | the same answer; rows in another order only where there is no `ORDER BY` |
| refused | facetful hands the query to DuckDB |
| both refuse | an error in DuckDB too |
| answers an error | DuckDB raises an error and facetful answers |
| wrong | another answer, or an error that does not hand the query on |
| skipped | random, or reads files, catalogs, several connections |

**The small DuckDB** is held to the answers in the files. `refused` there is
mostly a function that was cut.

The run exits 1 for a wrong answer that is not in `known.txt` (or
`known-small.txt`), which hold the accepted ones and why. `--update` rewrites
them and marks new ones `?`. `--out FILE` writes every result as a JSON line.

One file always stops: `test_row_comparison_any_all.test`. DuckDB crashes on
comparing whole-number literals with BIGINT columns in a row, and v1.5.5 does
too: `select (0, 0) < any(select a, b from t)`.
