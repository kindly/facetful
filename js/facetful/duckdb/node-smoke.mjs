// The DuckDB binding driven directly (no workers), and the same queries
// through both engines over one image: node js/facetful/duckdb/node-smoke.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { instantiate } from "../core.js";
import { udfs } from "../udfs.js";
import { DuckDB, DuckDBError } from "./worker.js";

const root = new URL("../../../", import.meta.url);
const facetful = await instantiate(readFileSync(new URL("js/facetful/facetful_wasm.wasm", root)));
const { handle } = facetful.openTable(readFileSync(new URL("spikes/facet-spike/data-200000.facetful", root)));
let t0 = performance.now();
const duckdb = await DuckDB.start();
duckdb.exec("select 1");
console.log(`DuckDB up in ${(performance.now() - t0).toFixed(0)} ms`);

const dec = new TextDecoder();
const cell = (c, i) =>
  !((c.validity[i >> 3] >> (i & 7)) & 1) ? null
  : c.codes ? dec.decode(c.dict.bytes.subarray(c.dict.offsets[c.codes[i]], c.dict.offsets[c.codes[i] + 1]))
  : c.kind === "text" ? dec.decode(c.bytes.subarray(c.offsets[i], c.offsets[i + 1]))
  : c.kind === "bool" ? !!c.values[i] : c.values[i];
const rows = (r) => Array.from({ length: r.rowCount }, (_, i) => r.columns.map((c) => cell(c, i)));

// which columns a query reads, said by DuckDB's planner
const columns = facetful.schema(handle);
const schemas = [{ name: "t", version: "1", columns }];
const all = columns.map((c) => c.name);
const reads = (sql) => duckdb.columns(sql, schemas).t;
for (const [sql, want] of [
  ["select country, row_number() over (order by capacity) from t", ["capacity", "country"]],
  ["select count(*) from t", []],
  ["select * from t", all],
  ["from t limit 1", all],
  ["select * exclude (owner) from t", all.filter((c) => c !== "owner")],
  ["select columns('c.*') from t", all.filter((c) => c.startsWith("c"))],
  ["select t from t limit 1", all],
  ["with a as (select * from t) select max(id) from a", ["id"]],
  ["select x.id from t x where x.fuel = 'a' and exists (from t y where y.id = x.id and y.year > '1')", ["fuel", "id", "year"]],
  ["select 'country' as owner, \"ID\" from t -- capacity", ["id"]],
  ["select count(*) from t natural join (select 1 as id)", ["id"]],
]) assert.deepEqual([...reads(sql)].sort(), [...want].sort(), sql);
assert.throws(() => reads("select nope from t"), DuckDBError);

t0 = performance.now();
const copy = facetful.query(handle, `select ${all.map((c) => `"${c}"`).join(", ")} from t`, { dictText: true });
const t1 = performance.now();
duckdb.createTable("t", copy.rowCount, copy.columns);
console.log(`8 columns x 200,000 rows: out ${(t1 - t0).toFixed(0)} ms, in ${(performance.now() - t1).toFixed(0)} ms`);

// the copy is the table: every cell, in order, and rowid too
assert.deepEqual(rows(duckdb.query("select rowid, * from t")), rows(facetful.query(handle, "select rowid, * from t")));

let n = 0;
for (const sql of [
  "select country, count(*) as n, sum(capacity) as mw from t group by country order by n desc, country limit 10",
  "select fuel, status, avg(capacity) as a, median(capacity) as m, from t group by all having a > 1 order by all",
  "select id, capacity from t order by capacity desc nulls first, id limit 9",
  "select capacity > 100 as big, count(*) filter (where fuel ilike '%_1') as n from t group by all order by all",
  "select substr(owner, -3) as o, count(distinct country) as c from t group by o order by c desc, o limit 20",
  "select owner, capacity / 0, id // 7, id % 7, round(capacity, -1) from t where id < 40 order by id",
]) {
  assert.deepEqual(rows(duckdb.query(sql)), rows(facetful.query(handle, sql)), sql);
  n++;
}
console.log(`${n} queries, the same in both`);

// the ready-made functions of DuckDB's names, over a column and over a
// literal; one the browser would read otherwise is left to DuckDB
for (const u of udfs) facetful.registerFunction(u.name, u.signature, u.fn);
let left = 0;
for (const f of [
  ...["'\\1'", "'[\\1]'", "'[\\2]'", "'\\0\\0'", "'\\\\1'", "'x'", "''", "'\\'", "'\\q'"].flatMap((r) => ["'(_)'", "'_'", "'(_)(z)?'", "'(?:_)'"].flatMap((p) => ["", ", 'g'"].map((g) => `regexp_replace(#, ${p}, ${r}${g})`))),
  ...["", "i", "c", "ic", "ci", "ici", "s", "x"].map((o) => `regexp_matches(#, 'COUNTRY', '${o}')`),
  "regexp_extract(#, '_(1)(z)?', 1)", "regexp_extract(#, '_(1)(z)?', 2)", "regexp_extract(#, '_(1)')", "regexp_extract(#, 'z')",
]) for (const x of ["country", "'country_1_1'"]) {
  const sql = `select id, ${f.replace("#", x)} as v from t where id < 40 order by id`;
  let own;
  try { own = facetful.query(handle, sql); } catch (e) { assert.ok(e.unsupported, `${sql}: ${e.message}`); left++; continue; }
  assert.deepEqual(rows(own), rows(duckdb.query(sql)), sql);
}
// JSON, which both read
for (const doc of ["{\"a\": 1, \"b\": [true, null, \"x\"], \"c\": {\"d\": 1.50}}", "[1, -2, 3.0]", "\"s\"", "null", "{}", " 12 ", "{\"a\": \"q\\\"\\u00e9\"}", "{\"a\": 1e3}", "{\"a.b\": 1}"]) {
  for (const path of ["$", "$.a", "$.b", "$.b[0]", "$.b[1]", "$.b[2]", "$.c", "$.c.d", "$[0]", "$[1]", "$[2]", "$[9]", "$.zz"]) {
    for (const f of ["json_extract_string", "json_type"]) {
      const sql = `select id, ${f}('${doc}', '${path}') as v from t where id < 2 order by id`;
      let own;
      try { own = facetful.query(handle, sql); } catch (e) { assert.ok(e.unsupported, `${sql}: ${e.message}`); left++; continue; }
      assert.deepEqual(rows(own), rows(duckdb.query(sql)), sql);
    }
  }
}
assert.ok(left > 0 && left < 60, `${left} left to DuckDB`);
for (const [f, want] of [["unaccent('Zürich')", "Zurich"], ["country_name('de')", "Germany"], ["format_number(1234.5, 'en-US')", "1,234.5"], ["json_extract_string('{\"a\": 1}', '$.a')", "1"], ["to_tz(timestamp '2020-01-01 00:00:00', 'UTC')", "2020-01-01 00:00:00"]]) {
  assert.deepEqual(rows(facetful.query(handle, `select id, ${f} as v from t where id < 3 order by id`)), [[0, want], [1, want], [2, want]], f);
}

// what DuckDB has and facetful does not, and how its types leave
const r = duckdb.query(`select 1::hugeint as h, 1.5::decimal(9, 2) as d, [1, 2] as l, {'a': 1} as s, interval 1 day as i, time '10:00' as t,
  timestamp '1969-12-31 23:59:59.9995' as ts, timestamptz '2020-01-01 00:00:00+00' as tz, date '2020-01-01' as dd, true as b, null as n, sum(9007199254740993) as big, 'a'::enum('a') as e`);
assert.deepEqual(rows(r)[0], [1, 1.5, "[1, 2]", "{'a': 1}", "1 day", "10:00:00", -1, 1577836800000, 18262, true, null, 9007199254740992, "a"]);
assert.deepEqual(r.columns.filter((c) => c.inexact).map((c) => c.name), ["big"]);
assert.equal(duckdb.query("select 1 where false").rowCount, 0);
assert.equal(duckdb.query("select * from (values ('a', 1), ('b', 2)) v(k, n) union all select 'c', 3").rowCount, 3);
assert.equal(duckdb.query("pivot t on fuel using count(*) group by status").rowCount, duckdb.query("select count(distinct status) from t").columns[0].values[0]);

// only queries: the copy stays what facetful holds
for (const sql of ["create table z as pivot t on fuel using count(*)", "explain analyze create table z as pivot t on fuel using count(*)", "copy (pivot t on fuel using count(*)) to '/x'", "explain analyze delete from t", "explain delete from t", "delete from t", "drop table t", "create table x as select 1", "update t set id = 0", "select 1; select 2", "attach 'x' as y", "copy t to '/x.csv'", "set threads = 1"]) {
  assert.throws(() => duckdb.query(sql), DuckDBError, sql);
}
assert.equal(duckdb.query("select count(*) from t").columns[0].values[0], 200000);

// a copy of some columns: every name binds, and one that is not there is
// never NULL
duckdb.createTable("part", copy.rowCount, copy.columns.filter((c) => c.name === "id"), columns);
assert.equal(duckdb.query("select max(id) from (select id, owner, capacity from part)").columns[0].values[0], 199999);
assert.equal(duckdb.query("with a as (from part) select count(*) from a").columns[0].values[0], 200000);
assert.equal(duckdb.query("select max(rowid) from part").columns[0].values[0], 199999);
for (const sql of ["select owner from part limit 1", "select count(capacity) from part", "from part limit 1", "select part from part limit 1", "select id from part where fuel is null"]) {
  assert.throws(() => duckdb.query(sql), /not copied/, sql);
}

// empty tables, empty dictionaries, NULL in every kind
const none = { validity: new Uint8Array([0]) };
duckdb.createTable("e", 0, [{ name: "a", kind: "text", validity: new Uint8Array(0), codes: new Uint16Array(0), dict: { offsets: new Uint32Array([0]), bytes: new Uint8Array(0) } }]);
assert.equal(duckdb.query("from e").rowCount, 0);
duckdb.createTable('we"ird', 2, [
  { name: 'a "b"', kind: "text", ...none, codes: new Uint16Array(2), dict: { offsets: new Uint32Array([0]), bytes: new Uint8Array(0) } },
  { name: "f", kind: "float", ...none, values: new Float64Array(2) },
  { name: "d", kind: "date", ...none, values: new Float64Array(2) },
  { name: "b", kind: "bool", validity: new Uint8Array([2]), values: new Uint8Array([0, 1]) },
]);
assert.deepEqual(rows(duckdb.query('select * from "we""ird"')), [[null, null, null, null], [null, null, null, true]]);
console.log("DuckDB binding: OK");
